//! Provides a function to run a command and return the output.

use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::{os::unix::process::ExitStatusExt, process::Command, str};

use anyhow::Result;
use anyhow::{anyhow, Context};
use bytes::Bytes;
use nix::sys::signal::Signal;
use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub struct CommandOptions {
    pub stdin: Bytes,
    pub timeout_ms: u32,
}

#[derive(Serialize)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub wall_time: String, // in seconds, such as 1.50 or 12.34
    pub memory_usage: String,

    /// The underlying raw wait status. Note that this is different from an exit status.
    pub exit_code: i32,
    pub exit_signal: Option<String>,
}

struct TimingOutput {
    stderr: String,
    wall_time: String,
    memory_usage: String,
}

/// Converts the elapsed time printed by `time -v` to seconds, keeping its decimals as they are.
///
/// The format is m:ss.cc, so 0:01.50 gives 1.50, 0:12.34 gives 12.34 and 1:02.50 gives 62.50. From
/// one hour on it is h:mm:ss, without decimals.
fn elapsed_to_seconds(elapsed: &str) -> Result<String> {
    let (whole, decimals) = elapsed.split_at(elapsed.find('.').unwrap_or(elapsed.len()));
    let mut seconds = 0;
    for part in whole.split(':') {
        let part: u64 = part
            .parse()
            .with_context(|| format!("Failed to parse wall time: {elapsed}"))?;
        seconds = seconds * 60 + part;
    }
    Ok(format!("{seconds}{decimals}"))
}

fn parse_timing_stderr(stderr: &str) -> Result<TimingOutput> {
    let start_index = stderr.rfind("\tCommand being timed:");
    if start_index.is_none() {
        return Err(anyhow!(
            "Failed to parse timing output: Couldn't find \"Command being timed\""
        ));
    }
    let start_index = start_index.unwrap();
    let rest_of_string = stderr[..start_index].to_string();
    let time_output = &stderr[start_index..];

    let wall_time_re =
        Regex::new(r"\tElapsed \(wall clock\) time \(h:mm:ss or m:ss\): (.+)").unwrap();
    let memory_usage_re = Regex::new(r"\tMaximum resident set size \(kbytes\): (.+)").unwrap();

    let wall_time = wall_time_re
        .captures(time_output)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or(anyhow!("Failed to parse wall time: Couldn't match regex"))?;

    let memory_usage = memory_usage_re
        .captures(time_output)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or(anyhow!(
            "Failed to parse memory usage: Couldn't match regex"
        ))?;

    Ok(TimingOutput {
        stderr: rest_of_string,
        wall_time: elapsed_to_seconds(&wall_time)?,
        memory_usage,
    })
}

pub fn run_command(
    command: &str,
    working_dir: &Path,
    options: CommandOptions,
) -> Result<CommandOutput> {
    let mut process = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "{} {}s {command}",
            if cfg!(target_os = "macos") {
                // ulimit -s unlimited does not work on mac os
                // use `brew install gtime` to install linux time on mac os
                // use `brew install timeout` to install linux timeout on mac os
                "gtime -v timeout"
            } else {
                "ulimit -c 0 && ulimit -s unlimited && /usr/bin/time -v /usr/bin/timeout"
            },
            options.timeout_ms / 1000
        ))
        .current_dir(working_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to spawn command {command}"))?;

    let mut stdin_pipe = process.stdin.take().expect("Failed to open stdin");
    std::thread::spawn(move || {
        // Note: This may be due to a broken pipe if the program closes their stdin pipe.
        // This thread panicing does not crash the main thread.
        let _ = stdin_pipe.write_all(&options.stdin);
    });

    let process = process.wait_with_output()?;

    let timing_output = parse_timing_stderr(String::from_utf8_lossy(&process.stderr).as_ref())?;

    Ok(CommandOutput {
        exit_code: process.status.into_raw(),
        exit_signal: process.status.signal().map(|signal| {
            Signal::try_from(signal).map_or(format!("Unknown signal {signal}"), |signal| {
                signal.to_string()
            })
        }),
        stdout: String::from_utf8_lossy(&process.stdout).into_owned(),
        stderr: timing_output.stderr,
        wall_time: timing_output.wall_time,
        memory_usage: timing_output.memory_usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_wall_time(elapsed: &str) -> Result<String> {
        let stderr = format!(
            "program's stderr\n\
             \tCommand being timed: \"/usr/bin/timeout 5s ./run\"\n\
             \tPercent of CPU this job got: 99%\n\
             \tElapsed (wall clock) time (h:mm:ss or m:ss): {elapsed}\n\
             \tMaximum resident set size (kbytes): 3456\n\
             \tExit status: 0\n"
        );
        parse_timing_stderr(&stderr).map(|output| output.wall_time)
    }

    #[test]
    fn wall_time_is_in_seconds() {
        for (elapsed, seconds) in [
            ("0:00.00", "0.00"),
            ("0:01.50", "1.50"),
            ("0:09.99", "9.99"),
            ("0:12.34", "12.34"),
            ("1:02.50", "62.50"),
            ("10:00.07", "600.07"),
            ("1:02:03", "3723"),
        ] {
            assert_eq!(parse_wall_time(elapsed).unwrap(), seconds);
        }
    }

    #[test]
    fn unexpected_wall_time_is_an_error() {
        assert!(parse_wall_time("?").is_err());
    }
}
