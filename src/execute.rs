use std::{
    fs::File,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{anyhow, Context, Result};
use aws_sdk_s3::{presigning::PresigningConfig, primitives::ByteStream};
use axum::{extract::State, http::StatusCode, Json};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tempfile::{tempdir, NamedTempFile};
use uuid::Uuid;

use crate::{
    error::{AppError, HTTPError},
    run_command::{read_output, run_command, CommandOptions},
    types::Executable,
    AppState,
};
use base64::{prelude::BASE64_STANDARD, Engine};

/// Limits for the input and for each output, in bytes. Larger inputs are refused, and of larger
/// outputs only the beginning and the end are kept.
const MAX_INPUT_LEN: i64 = 200_000_000;
const MAX_OUTPUT_LEN: usize = 200_000_000;

/// Limit for the JSON with the full output, in bytes. Some outputs get much longer there: a zero
/// byte, for example, is \u0000. Uploading the JSON takes up to three times as much memory.
const MAX_JSON_LEN: usize = 400_000_000;

#[derive(Deserialize)]
pub struct ExecuteRequest {
    pub executable: Executable,
    pub options: ExecuteOptions,
}

#[derive(Deserialize)]
pub struct ExecuteOptions {
    pub stdin: Option<String>,
    pub stdin_id: Option<String>,
    pub timeout_ms: u32,

    /// Alphanumeric string if you want file I/O to be supported, such as "cowdating".
    ///
    /// Will create the files `file_io_name`.in and read `file_io_name`.out.
    pub file_io_name: Option<String>,
}

#[derive(Serialize)]
pub enum Verdict {
    #[serde(rename = "accepted")]
    Accepted,
    #[serde(rename = "wrong_answer")]
    #[allow(dead_code)]
    WrongAnswer,
    #[serde(rename = "time_limit_exceeded")]
    TimeLimitExceeded,
    #[serde(rename = "runtime_error")]
    RuntimeError,
}

impl Default for Verdict {
    fn default() -> Self {
        Self::Accepted
    }
}

#[derive(Serialize, Default)]
pub struct ExecuteResponse {
    pub stdout: String,

    /// Only if `file_io_name`.out exists.
    pub file_output: Option<String>,

    pub stderr: String,
    pub wall_time: String, // in seconds, such as 1.50 or 12.34
    pub memory_usage: String,

    /// The underlying raw wait status. Note that this is different from an exit status.
    pub exit_code: i32,
    pub exit_signal: Option<String>,

    pub verdict: Verdict,

    /// If the output is too large, this will be Some(output_url).
    /// The output URL is a presigned S3 URL that contains this response with the full output.
    /// If the output is too large even for that, this will be None.
    pub full_output_url: Option<String>,
}

fn extract_zip(dir: &Path, base64_zip: &str) -> Result<()> {
    let mut tmp_file = NamedTempFile::new()?;
    tmp_file.write_all(&BASE64_STANDARD.decode(base64_zip)?)?;
    if !Command::new("tar")
        .arg("xf")
        .arg(tmp_file.path().to_str().unwrap())
        .arg("-C")
        .arg(dir.to_str().unwrap())
        .status()?
        .success()
    {
        Err(anyhow!("Failed to extract base64 .tar.gz file"))
    } else {
        Ok(())
    }
}

/// Keeps the beginning of an output, so that three of them always fit into the answer.
fn truncate(output: &mut String) {
    let mut max_len = 250_000;
    if output.len() > max_len {
        while !output.is_char_boundary(max_len) {
            max_len -= 1;
        }
        output.truncate(max_len);
        output.push_str("\n[Truncated]");
    }
}

/// Like `serde_json::to_vec`, but returns None if the JSON is longer than `max_len` bytes.
fn to_json(response: &ExecuteResponse, max_len: usize) -> Option<Vec<u8>> {
    let mut json = vec![0; max_len];
    let mut unused = json.as_mut_slice();
    serde_json::to_writer(&mut unused, response).ok()?;
    let len = max_len - unused.len();
    json.truncate(len);
    Some(json)
}

/// The file I/O name to use, if any.
///
/// The IDE sends "" when file I/O isn't being used. Treat that the same as no file I/O: joining an
/// empty name onto the temp dir and setting an extension produces `/tmp/.tmpXXXX.in`, a sibling of
/// the temp dir that is never cleaned up.
fn file_io_name(name: &Option<String>) -> Option<&str> {
    name.as_deref().filter(|name| !name.is_empty())
}

/// Where `{name}.{extension}` goes inside the temp dir.
fn file_io_path(dir: &Path, name: &str, extension: &str) -> PathBuf {
    dir.join(name).with_extension(extension)
}

pub async fn execute(
    payload: ExecuteRequest,
    s3_client: aws_sdk_s3::Client,
) -> Result<ExecuteResponse> {
    let tmp_dir = tempdir()?;

    extract_zip(tmp_dir.path(), &payload.executable.files)?;

    let stdin = if let Some(stdin_id) = payload.options.stdin_id {
        if Uuid::parse_str(&stdin_id).is_err() {
            return Err(HTTPError(StatusCode::BAD_REQUEST, "Invalid stdin_id".to_string()).into());
        }

        let object = s3_client
            .get_object()
            .bucket("online-judge-rust-data")
            .key(format!("inputs/{stdin_id}.txt"))
            .send()
            .await?;
        if object
            .content_length()
            .is_some_and(|len| len > MAX_INPUT_LEN)
        {
            return Err(HTTPError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "The input is too large. The limit is 200 MB.".to_string(),
            )
            .into());
        }

        object.body.collect().await.map(|data| data.into_bytes())?
    } else {
        Bytes::from(payload.options.stdin.ok_or(HTTPError(
            StatusCode::BAD_REQUEST,
            "Either stdin or stdin_id must be provided".to_string(),
        ))?)
    };

    let file_io_name = file_io_name(&payload.options.file_io_name);

    if let Some(name) = file_io_name {
        if !name.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(anyhow!(
                "Invalid file I/O name. It must be alphanumeric, like \"cowdating\"."
            ));
        }
        let mut stdin_file = File::create(file_io_path(tmp_dir.path(), name, "in"))?;
        stdin_file.write_all(&stdin)?;
    }

    let command_options = CommandOptions {
        stdin,
        timeout_ms: payload.options.timeout_ms,
        max_output_len: MAX_OUTPUT_LEN,
    };

    // Run the command in a file to get messages like
    // ./run: line 1:   308 Segmentation fault      ./prog
    // I don't know why we don't get these messages normally.
    let mut run_file = File::create(tmp_dir.path().join("run"))?;
    run_file.write_all(payload.executable.run_command.as_bytes())?;
    let mut run_file_permissions = run_file.metadata()?.permissions();
    run_file_permissions.set_mode(0o755);
    run_file.set_permissions(run_file_permissions)?;
    drop(run_file);

    let command_output = run_command("./run", tmp_dir.path(), command_options)?;

    let verdict = match command_output.exit_code {
        // timeout exits with status 124. command_output.exit_code is a wait status.
        // exit status 124 corresponds to wait status (124 << 8).
        31744 => Verdict::TimeLimitExceeded,
        0 => Verdict::Accepted,
        _ => Verdict::RuntimeError,
    };

    let file_output = if let Some(name) = file_io_name {
        let output_file_path = file_io_path(tmp_dir.path(), name, "out");
        if Path::exists(&output_file_path) {
            let output = read_output(File::open(output_file_path)?, MAX_OUTPUT_LEN)?;
            Some(String::from_utf8_lossy(&output).into_owned())
        } else {
            None
        }
    } else {
        None
    };

    let mut response = ExecuteResponse {
        stdout: command_output.stdout,
        file_output,
        stderr: command_output.stderr,
        wall_time: command_output.wall_time,
        memory_usage: command_output.memory_usage,
        exit_code: command_output.exit_code,
        exit_signal: command_output.exit_signal,
        verdict,
        full_output_url: None,
    };

    let json = to_json(&response, MAX_JSON_LEN);
    // Lambda allows 6 MB per answer. It puts this JSON into another one, where each quotation mark
    // and backslash takes two bytes. So a line break in an output, which is \n here, takes three.
    let fits_in_answer = json.as_ref().is_some_and(|json| {
        json.len() + json.iter().filter(|b| matches!(b, b'"' | b'\\')).count() <= 5_500_000
    });
    if !fits_in_answer {
        if let Some(json) = json {
            let id = Uuid::new_v4();
            s3_client
                .put_object()
                .bucket("online-judge-rust-data")
                .key(format!("outputs/{id}.json"))
                .body(ByteStream::from(json))
                .content_type("application/json")
                .send()
                .await?;

            let presigned_url = s3_client
                .get_object()
                .bucket("online-judge-rust-data")
                .key(format!("outputs/{id}.json"))
                .presigned(PresigningConfig::expires_in(
                    std::time::Duration::from_secs(60 * 60 * 24),
                )?)
                .await?;

            response.full_output_url = Some(presigned_url.uri().to_string());
        }
        truncate(&mut response.stdout);
        truncate(&mut response.stderr);
        if let Some(output) = &mut response.file_output {
            truncate(output);
        }
    }

    Ok(response)
}

pub async fn execute_handler(
    State(state): State<AppState>,
    Json(payload): Json<ExecuteRequest>,
) -> Result<Json<ExecuteResponse>, AppError> {
    Ok(Json(execute(payload, state.s3_client).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_is_limited() {
        let response = ExecuteResponse {
            stdout: "\0".repeat(1000),
            ..Default::default()
        };
        let json = serde_json::to_vec(&response).unwrap();
        assert_eq!(to_json(&response, 1_000_000), Some(json.clone()));
        assert_eq!(to_json(&response, json.len()), Some(json.clone()));
        assert_eq!(to_json(&response, json.len() - 1), None);
    }

    #[test]
    fn truncated_outputs_fit_in_lambda_response() {
        // Some of the characters that take up the most space in JSON, and one of three bytes
        for text in ["1\n", "\"", "\0", "€"] {
            let mut output = text.repeat(1_000_000);
            truncate(&mut output);
            let response = ExecuteResponse {
                stdout: output.clone(),
                stderr: output.clone(),
                file_output: Some(output),
                ..Default::default()
            };
            // Lambda puts our JSON into another one
            let json = serde_json::to_string(&serde_json::to_string(&response).unwrap()).unwrap();
            assert!(json.len() < 5_500_000, "{text:?}: {}", json.len());
        }
    }

    #[test]
    fn no_file_io_name_means_no_file_io() {
        assert_eq!(file_io_name(&None), None);
    }

    #[test]
    fn empty_file_io_name_means_no_file_io() {
        // This is what the IDE sends when file I/O isn't in use.
        assert_eq!(file_io_name(&Some(String::new())), None);
    }

    #[test]
    fn file_io_name_is_used_when_given() {
        assert_eq!(
            file_io_name(&Some("cowdating".to_string())),
            Some("cowdating")
        );
    }

    #[test]
    fn file_io_files_are_inside_the_temp_dir() {
        let dir = tempdir().unwrap();
        for extension in ["in", "out"] {
            let path = file_io_path(dir.path(), "cowdating", extension);
            assert_eq!(path.parent(), Some(dir.path()));
            assert_eq!(
                path.file_name().unwrap().to_str().unwrap(),
                format!("cowdating.{extension}")
            );
        }
    }

    #[test]
    fn an_empty_name_would_put_the_file_outside_the_temp_dir() {
        // This is the leak that treating "" as no file I/O avoids.
        let dir = tempdir().unwrap();
        let path = file_io_path(dir.path(), "", "in");
        assert_ne!(path.parent(), Some(dir.path()));
    }
}
