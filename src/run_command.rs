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
    pub wall_time: String, // time format is 0:00.00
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

    let wall_time = if wall_time.len() > 3 {
        wall_time[3..].to_string()
    } else {
        return Err(anyhow!(
            "Failed to parse wall time: matched regex length less than expected"
        ));
    };

    Ok(TimingOutput {
        stderr: rest_of_string,
        wall_time,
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

    /// What GNU `time -v` appends to stderr, after the program's own stderr.
    fn timing_output(wall_time: &str, max_rss_kb: &str) -> String {
        format!(
            "\tCommand being timed: \"/usr/bin/timeout 2s ./run\"\n\
             \tUser time (seconds): 0.00\n\
             \tSystem time (seconds): 0.00\n\
             \tPercent of CPU this job got: 85%\n\
             \tElapsed (wall clock) time (h:mm:ss or m:ss): {wall_time}\n\
             \tAverage shared text size (kbytes): 0\n\
             \tMaximum resident set size (kbytes): {max_rss_kb}\n\
             \tExit status: 0\n"
        )
    }

    #[test]
    fn parses_wall_time_and_memory_usage() {
        let output = parse_timing_stderr(&timing_output("0:01.23", "3456")).unwrap();
        assert_eq!(output.wall_time, "1.23");
        assert_eq!(output.memory_usage, "3456");
        assert_eq!(output.stderr, "");
    }

    #[test]
    fn keeps_the_programs_own_stderr() {
        let stderr = format!(
            "warning: something\nsecond line\n{}",
            timing_output("0:00.05", "10")
        );
        let output = parse_timing_stderr(&stderr).unwrap();
        assert_eq!(output.stderr, "warning: something\nsecond line\n");
        assert_eq!(output.wall_time, "0.05");
        assert_eq!(output.memory_usage, "10");
    }

    #[test]
    fn uses_the_last_timing_block_if_the_program_prints_the_marker() {
        let stderr = format!(
            "\tCommand being timed: fake\n\tElapsed (wall clock) time (h:mm:ss or m:ss): 9:99.99\n\
             \tMaximum resident set size (kbytes): 1\n{}",
            timing_output("0:00.50", "777")
        );
        let output = parse_timing_stderr(&stderr).unwrap();
        assert_eq!(output.wall_time, "0.50");
        assert_eq!(output.memory_usage, "777");
        assert!(output.stderr.contains("fake"));
    }

    #[test]
    fn fails_without_the_timing_block() {
        let err = parse_timing_stderr("just the program's stderr\n")
            .err()
            .expect("should fail");
        assert!(err.to_string().contains("Command being timed"));
        assert!(parse_timing_stderr("").is_err());
    }

    #[test]
    fn fails_if_the_wall_time_is_missing() {
        let stderr = "\tCommand being timed: \"./run\"\n\tMaximum resident set size (kbytes): 5\n";
        let err = parse_timing_stderr(stderr).err().expect("should fail");
        assert!(err.to_string().contains("wall time"));
    }

    #[test]
    fn fails_if_the_memory_usage_is_missing() {
        let stderr = "\tCommand being timed: \"./run\"\n\
                      \tElapsed (wall clock) time (h:mm:ss or m:ss): 0:00.01\n";
        let err = parse_timing_stderr(stderr).err().expect("should fail");
        assert!(err.to_string().contains("memory usage"));
    }

    #[test]
    fn fails_if_the_wall_time_is_too_short() {
        assert!(parse_timing_stderr(&timing_output("0:0", "5")).is_err());
    }
}
