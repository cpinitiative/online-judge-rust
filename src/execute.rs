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
    pub wall_time: String, // time format is 0:00.00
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

fn truncate_if_needed(mut str: String, max_len: usize) -> String {
    if str.len() > max_len {
        // `String::truncate` panics if the index isn't on a char boundary, which happens when
        // `max_len` lands in the middle of a multi-byte character. Back up to the previous boundary.
        let mut end = max_len;
        while !str.is_char_boundary(end) {
            end -= 1;
        }
        str.truncate(end);
        str += "\n[Truncated]";
    }
    str
}

fn truncate_response(mut response: ExecuteResponse) -> ExecuteResponse {
    let mut remaining_len: usize = 5_000_000;

    response.file_output = response.file_output.map(|str| {
        truncate_if_needed(
            str,
            max(
                remaining_len / 3,
                remaining_len - min(response.stdout.len() + response.stderr.len(), remaining_len),
            ),
        )
    });
    // The "[Truncated]" suffix can push the output slightly over its share, so don't underflow.
    remaining_len =
        remaining_len.saturating_sub(response.file_output.as_ref().map(|x| x.len()).unwrap_or(0));

    response.stderr = truncate_if_needed(
        response.stderr,
        max(
            remaining_len / 2,
            remaining_len - min(response.stdout.len(), remaining_len),
        ),
    );
    remaining_len = remaining_len.saturating_sub(response.stderr.len());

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

    if let Some(ref name) = payload.options.file_io_name {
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

    let file_output = if let Some(name) = payload.options.file_io_name {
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

    let json_str = serde_json::to_string(&response)?;
    if json_str.len() > 5_500_000 {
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

    const MARKER: &str = "\n[Truncated]";

    fn response(stdout: &str, stderr: &str, file_output: Option<&str>) -> ExecuteResponse {
        ExecuteResponse {
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            file_output: file_output.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn truncate_if_needed_leaves_short_strings_alone() {
        assert_eq!(truncate_if_needed("hello".to_string(), 10), "hello");
        assert_eq!(truncate_if_needed("hello".to_string(), 5), "hello");
        assert_eq!(truncate_if_needed(String::new(), 0), "");
    }

    #[test]
    fn truncate_if_needed_truncates_long_strings() {
        assert_eq!(
            truncate_if_needed("hello world".to_string(), 5),
            format!("hello{MARKER}")
        );
        assert_eq!(truncate_if_needed("hello".to_string(), 0), MARKER);
    }

    #[test]
    fn truncate_if_needed_does_not_split_multi_byte_characters() {
        // "é" is 2 bytes, "€" is 3 bytes and "🐄" is 4 bytes.
        assert_eq!(
            truncate_if_needed("ééé".to_string(), 3),
            format!("é{MARKER}")
        );
        assert_eq!(
            truncate_if_needed("€€".to_string(), 5),
            format!("€{MARKER}")
        );
        assert_eq!(
            truncate_if_needed("🐄🐄".to_string(), 7),
            format!("🐄{MARKER}")
        );
        // The first character doesn't fit at all.
        assert_eq!(truncate_if_needed("🐄".to_string(), 3), MARKER);
        assert_eq!(truncate_if_needed("🐄".to_string(), 0), MARKER);
        // A character that fits exactly is kept.
        assert_eq!(
            truncate_if_needed("ééé".to_string(), 4),
            format!("éé{MARKER}")
        );
    }

    #[test]
    fn truncate_response_leaves_small_responses_alone() {
        let truncated = truncate_response(response("out", "err", Some("file")));
        assert_eq!(truncated.stdout, "out");
        assert_eq!(truncated.stderr, "err");
        assert_eq!(truncated.file_output.as_deref(), Some("file"));
    }

    #[test]
    fn truncate_response_gives_stdout_everything_when_it_is_the_only_output() {
        let truncated = truncate_response(response(&"a".repeat(6_000_000), "", None));
        assert_eq!(truncated.stdout.len(), 5_000_000 + MARKER.len());
        assert!(truncated.stdout.ends_with(MARKER));
        assert_eq!(truncated.file_output, None);
    }

    #[test]
    fn truncate_response_splits_the_limit_between_stdout_and_stderr() {
        let truncated = truncate_response(response(
            &"a".repeat(6_000_000),
            &"b".repeat(6_000_000),
            None,
        ));
        // stderr gets half. The marker counts against the rest, which is what stdout gets.
        assert_eq!(truncated.stderr.len(), 2_500_000 + MARKER.len());
        assert_eq!(truncated.stdout.len(), 2_500_000);
    }

    #[test]
    fn truncate_response_keeps_a_short_stderr_whole() {
        let truncated = truncate_response(response(&"a".repeat(6_000_000), "short", None));
        assert_eq!(truncated.stderr, "short");
        assert_eq!(
            truncated.stdout.len(),
            5_000_000 - "short".len() + MARKER.len()
        );
    }

    #[test]
    fn truncate_response_gives_file_output_a_third_when_everything_is_large() {
        let truncated = truncate_response(response(
            &"a".repeat(6_000_000),
            &"b".repeat(6_000_000),
            Some(&"c".repeat(6_000_000)),
        ));
        assert_eq!(
            truncated.file_output.as_ref().unwrap().len(),
            5_000_000 / 3 + MARKER.len()
        );
        assert!(truncated.stderr.ends_with(MARKER));
        assert!(truncated.stdout.ends_with(MARKER));
    }

    #[test]
    fn truncate_response_handles_a_file_output_larger_than_the_limit() {
        // The truncation marker pushes the file output slightly over 5 MB when nothing else was
        // printed. This used to underflow when working out how much room is left.
        let truncated = truncate_response(response("", "", Some(&"c".repeat(6_000_000))));
        assert!(truncated.file_output.unwrap().ends_with(MARKER));
    }

    #[test]
    fn truncate_response_survives_multi_byte_output() {
        let truncated = truncate_response(response(
            &"🐄".repeat(2_000_000),
            &"€".repeat(3_000_000),
            Some(&"é".repeat(4_000_000)),
        ));
        assert!(truncated.stdout.ends_with(MARKER));
        assert!(truncated.stderr.ends_with(MARKER));
        assert!(truncated.file_output.unwrap().ends_with(MARKER));
    }
}
