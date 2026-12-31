//! Provides a function to run a command and return the output.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Output, Stdio};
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

    /// Of a longer stdout or stderr, only the beginning and the end are returned.
    pub max_output_len: usize,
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

/// Reads a pipe or file to its end, but if that is more than `max_len` bytes, returns only the
/// beginning and the end.
///
/// So a program that prints forever can't use up the Lambda's memory, and runs until its time is up
/// like any other endless loop.
pub fn read_output(mut source: impl Read, max_len: usize) -> io::Result<Vec<u8>> {
    const PART_LEN: usize = 100_000;

    let mut output = Vec::new();
    source
        .by_ref()
        .take(max_len as u64)
        .read_to_end(&mut output)?;

    // `time` writes its statistics at the end of stderr, so always keep that in one piece.
    let mut end = output.split_off(output.len().saturating_sub(PART_LEN));
    let mut too_long = false;
    while source
        .by_ref()
        .take(PART_LEN as u64)
        .read_to_end(&mut end)?
        > 0
    {
        too_long = true;
        end.drain(..end.len().saturating_sub(PART_LEN));
    }
    if too_long {
        output.truncate(PART_LEN);
        output.extend_from_slice(b"\n[Truncated]\n");
    }
    output.append(&mut end);
    Ok(output)
}

/// `Child::wait_with_output` with a limit for the length of each output.
fn wait_with_output(mut process: Child, max_output_len: usize) -> io::Result<Output> {
    let stdout_pipe = process.stdout.take().expect("Failed to open stdout");
    let stderr_pipe = process.stderr.take().expect("Failed to open stderr");
    let (stdout, stderr) = std::thread::scope(|scope| {
        let stdout = scope.spawn(|| read_output(stdout_pipe, max_output_len));
        let stderr = read_output(stderr_pipe, max_output_len);
        (stdout.join().expect("Failed to read stdout"), stderr)
    });
    Ok(Output {
        status: process.wait()?,
        stdout: stdout?,
        stderr: stderr?,
    })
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

/// Formats a timeout for GNU `timeout`, keeping millisecond precision (e.g. 1500 -> "1.500s").
fn format_timeout(timeout_ms: u32) -> String {
    format!("{}.{:03}s", timeout_ms / 1000, timeout_ms % 1000)
}

pub fn run_command(
    command: &str,
    working_dir: &Path,
    options: CommandOptions,
) -> Result<CommandOutput> {
    let mut process = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "{} {} {command}",
            if cfg!(target_os = "macos") {
                // ulimit -s unlimited does not work on mac os
                // use `brew install gtime` to install linux time on mac os
                // use `brew install timeout` to install linux timeout on mac os
                "gtime -v timeout"
            } else {
                "ulimit -c 0 && ulimit -s unlimited && /usr/bin/time -v /usr/bin/timeout"
            },
            format_timeout(options.timeout_ms)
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

    let process = wait_with_output(process, options.max_output_len)?;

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

    fn parse_wall_time(elapsed: &str) -> Result<String> {
        parse_timing_stderr(&timing_output(elapsed, "3456")).map(|output| output.wall_time)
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
    fn fails_if_the_wall_time_is_not_a_time() {
        for elapsed in ["?", "0:", "0:x1.50"] {
            assert!(parse_wall_time(elapsed).is_err(), "{elapsed}");
        }
    }

    /// Numbered lines, so that any missing or repeated part is noticed.
    fn long_output(len: usize) -> Vec<u8> {
        let mut output: Vec<u8> = (0..len / 2)
            .flat_map(|i| format!("{i}\n").into_bytes())
            .collect();
        output.truncate(len);
        output
    }

    #[test]
    fn returns_all_of_an_output_up_to_the_limit() {
        for len in [0, 1, 99_999, 100_000, 100_001, 299_999, 300_000] {
            let output = long_output(len);
            assert!(
                read_output(&output[..], 300_000).unwrap() == output,
                "{len}"
            );
        }
    }

    #[test]
    fn returns_beginning_and_end_of_a_longer_output() {
        let marker = b"\n[Truncated]\n";
        for len in [300_001, 399_999, 400_000, 400_001, 1_000_000] {
            let output = long_output(len);
            let expected = [&output[..100_000], marker, &output[len - 100_000..]].concat();
            assert!(
                read_output(&output[..], 300_000).unwrap() == expected,
                "{len}"
            );
        }
    }

    #[test]
    fn finds_statistics_after_a_long_stderr() {
        let statistics = "\tCommand being timed: \"./run\"\n\
                          \tElapsed (wall clock) time (h:mm:ss or m:ss): 0:05.00\n\
                          \tMaximum resident set size (kbytes): 3456\n";
        // Also with the limit in the middle of the statistics
        for len in (299_800..=300_010).chain([1_000_000]) {
            let stderr = "x".repeat(len) + statistics;
            let stderr = read_output(stderr.as_bytes(), 300_000).unwrap();
            let output = parse_timing_stderr(str::from_utf8(&stderr).unwrap()).unwrap();
            assert_eq!(output.wall_time, "5.00");
        }
    }

    #[test]
    fn limits_both_outputs_of_a_process() {
        let process = Command::new("sh")
            .arg("-c")
            .arg("head -c 1000000 /dev/zero; head -c 1000000 /dev/zero >&2; echo end >&2; exit 3")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = wait_with_output(process, 300_000).unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert!(output.stdout.len() < 300_000);
        assert!(output.stderr.len() < 300_000);
        assert!(output.stderr.ends_with(b"end\n"));
    }

    #[test]
    fn format_timeout_keeps_millisecond_precision() {
        assert_eq!(format_timeout(1500), "1.500s");
        assert_eq!(format_timeout(2000), "2.000s");
        assert_eq!(format_timeout(20), "0.020s");
        assert_eq!(format_timeout(0), "0.000s");
    }
}
