use std::{
    cmp::{max, min},
    fs::{self, File},
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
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
    run_command::{run_command, CommandOptions},
    types::Executable,
    AppState,
};
use base64::{prelude::BASE64_STANDARD, Engine};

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
    ///
    /// The IDE sends an empty string if file I/O is off.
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
    /// The output URL is a presigned S3 URL that contians the full output.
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

/// Number of bytes that `c` takes up in the response that Lambda sends, which can't be over 6 MB.
///
/// Our JSON body is a string inside Lambda's own JSON, so everything in it gets escaped twice.
fn char_len_in_response(c: char) -> usize {
    match c {
        '"' | '\\' => 4,                           // \\\" and \\\\
        '\n' | '\r' | '\t' | '\x08' | '\x0c' => 3, // such as \\n
        '\0'..='\x1f' => 7,                        // such as \\u0000
        _ => c.len_utf8(),
    }
}

fn len_in_response(str: &str) -> usize {
    str.chars().map(char_len_in_response).sum()
}

fn truncate_if_needed(mut str: String, max_len: usize) -> String {
    let mut len = 0;
    let end = str.char_indices().find_map(|(index, c)| {
        len += char_len_in_response(c);
        (len > max_len).then_some(index)
    });
    if let Some(end) = end {
        str.truncate(end);
        str += "\n[Truncated]";
    }
    str
}

fn truncate_response(mut response: ExecuteResponse) -> ExecuteResponse {
    let mut remaining_len: usize = 5_000_000;
    let stdout_len = len_in_response(&response.stdout);
    let stderr_len = len_in_response(&response.stderr);

    response.file_output = response.file_output.map(|str| {
        truncate_if_needed(
            str,
            max(
                remaining_len / 3,
                remaining_len - min(stdout_len + stderr_len, remaining_len),
            ),
        )
    });
    remaining_len =
        remaining_len.saturating_sub(response.file_output.as_deref().map_or(0, len_in_response));

    response.stderr = truncate_if_needed(
        response.stderr,
        max(
            remaining_len / 2,
            remaining_len - min(stdout_len, remaining_len),
        ),
    );
    remaining_len = remaining_len.saturating_sub(len_in_response(&response.stderr));

    response.stdout = truncate_if_needed(response.stdout, remaining_len);

    response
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

        object.body.collect().await.map(|data| data.into_bytes())?
    } else {
        Bytes::from(payload.options.stdin.ok_or(HTTPError(
            StatusCode::BAD_REQUEST,
            "Either stdin or stdin_id must be provided".to_string(),
        ))?)
    };

    let file_io_name = payload.options.file_io_name.filter(|name| !name.is_empty());
    if let Some(ref name) = file_io_name {
        if !name.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(anyhow!(
                "Invalid file I/O name. It must be alphanumeric, like \"cowdating\"."
            ));
        }
        let mut stdin_file = File::create(tmp_dir.path().join(name).with_extension("in"))?;
        stdin_file.write_all(&stdin)?;
    }

    let command_options = CommandOptions {
        stdin,
        timeout_ms: payload.options.timeout_ms,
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
        let output_file_path = tmp_dir.path().join(name).with_extension("out");
        if Path::exists(&output_file_path) {
            Some(String::from_utf8_lossy(&fs::read(output_file_path)?).into_owned())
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

    // Leaves some of the 6 MB for the compiler's output and the other fields.
    if len_in_response(&response.stdout)
        + len_in_response(&response.stderr)
        + response.file_output.as_deref().map_or(0, len_in_response)
        > 5_500_000
    {
        let json_str = serde_json::to_string(&response)?;
        let id = Uuid::new_v4();
        s3_client
            .put_object()
            .bucket("online-judge-rust-data")
            .key(format!("outputs/{id}.json"))
            .body(ByteStream::from(Bytes::from(json_str)))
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
        return Ok(truncate_response(response));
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

    /// Size of our JSON as a string inside Lambda's JSON.
    fn len_in_lambda_json(json: &str) -> usize {
        serde_json::to_string(json).unwrap().len()
    }

    #[test]
    fn char_len_in_response_matches_serde_json() {
        for c in ('\0'..='\u{ff}').chain(['€', '🐄']) {
            let json = serde_json::to_string(&c.to_string()).unwrap();
            // Without the quotes around `c`, which take 2 bytes each, and the ones around `json`
            assert_eq!(
                char_len_in_response(c),
                len_in_lambda_json(&json) - 6,
                "{c:?}"
            );
        }
    }

    #[test]
    fn truncated_response_fits_in_lambda_response() {
        for text in ["x", "1\n", "\"", "\0", "€"] {
            let output = text.repeat(6_000_000 / len_in_response(text));
            for response in [
                ExecuteResponse {
                    stdout: output.clone(),
                    ..Default::default()
                },
                ExecuteResponse {
                    stdout: output.clone(),
                    stderr: output.clone(),
                    file_output: Some(output),
                    ..Default::default()
                },
            ] {
                let json = serde_json::to_string(&truncate_response(response)).unwrap();
                let len = len_in_lambda_json(&json);
                assert!((4_900_000..5_100_000).contains(&len), "{text:?}: {len}");
            }
        }
    }
}
