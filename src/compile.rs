use std::{
    fs::{self, File},
    io::Write,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::ExitStatus,
};

use anyhow::{anyhow, Context, Result};
use axum::Json;
use base64::{prelude::BASE64_STANDARD, Engine};
use bytes::Bytes;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tempfile::tempdir;

use crate::{
    error::AppError,
    isolation::{command, trust_headers, HEADERS_DIR},
    run_command::{run_command, CommandOptions, CommandOutput},
    types::{Executable, Language},
};

#[derive(Deserialize)]
pub struct CompileRequest {
    pub source_code: String,
    pub compiler_options: String,
    pub language: Language,
}

#[derive(Serialize)]
pub struct CompileResponse {
    /// None if the compilation did not succeed.
    pub executable: Option<Executable>,

    /// Process output of the compilation command.
    pub compile_output: CommandOutput,
}

/// The IDE uses C++23 by default. The contest IDE uses C++17, like usaco.org.
const PRECOMPILED_CPP_VERSIONS: [&str; 2] = ["17", "23"];

/// The C++ version whose precompiled bits/stdc++.h the program can use, if any.
fn version_to_precompile(compile_request: &CompileRequest) -> Option<&'static str> {
    let options = &compile_request.compiler_options;
    if compile_request.language != Language::Cpp
        || !options.contains("-O2")
        || !compile_request
            .source_code
            .contains("#include <bits/stdc++.h>")
    {
        return None;
    }
    PRECOMPILED_CPP_VERSIONS
        .into_iter()
        .find(|version| options.contains(&format!("-std=c++{version}")))
}

/// Precompile bits/stdc++.h.
///
/// Building bits/stdc++.h can be very slow. We can substantially speed this up by precompiling
/// headers: https://gcc.gnu.org/onlinedocs/gcc/Precompiled-Headers.html
///
/// However, precompiling headers is slow (~6s for C++23, less for C++17), so we only do this for the
/// C++ versions that our sites use. The headers go to /tmp when a container first needs them, so
/// they don't make the image bigger. There, they take ~100 MB for C++17 and ~120 MB for C++23.
///
/// I believe flags like -Wall are ignored, but flags like -std, -O2, and -fsanitize=address must
/// match the flags used to precompile the header.
///
/// We don't do this precompilation in the dockerfile because lambda disk read speeds are abysmally
/// slow (~6 MB/s empirically), and the precompiled headers are quite large.
fn precompile_headers(compile_request: &CompileRequest) -> Result<()> {
    let Some(cpp_version) = version_to_precompile(compile_request) else {
        return Ok(());
    };

    // GCC picks the file in this directory that matches the flags.
    let precompiled_header_dir = format!("{HEADERS_DIR}/bits/stdc++.h.gch");
    let precompiled_header_path = format!("{precompiled_header_dir}/{cpp_version}");

    if Path::new(&precompiled_header_path).exists() {
        return Ok(());
    }
    fs::create_dir_all(precompiled_header_dir)?;

    // todo: disable in local development
    if !command("g++")
        .arg("-o")
        .arg(precompiled_header_path)
        .arg(format!("-std=c++{cpp_version}"))
        .arg("-O2")
        .arg("/usr/include/c++/11/x86_64-amazon-linux/bits/stdc++.h")
        .status()
        .with_context(|| format!("Failed to precompile header"))?
        .success()
    {
        return Err(anyhow!(
            "Command to precompile header exited with nonzero exit code"
        ));
    }
    trust_headers()?;

    Ok(())
}

/// Finds the name of the public top-level class, record, enum or interface. javac requires the file
/// to have the same name.
///
/// Nested types don't count: a program can have public records and enums inside a class that isn't
/// public itself.
fn java_public_type(source_code: &str) -> Option<&str> {
    // Comments and literals are matched to skip the braces and declarations in them.
    let token_re = Regex::new(
        r#"(?x)
        //.* | /\*(?s:.*?)\*/
        | """(?s:\\.|[^\\])*?""" | "(?:\\.|[^"\\\n])*" | '(?:\\.|[^'\\\n])*'
        | [{}]
        | \bpublic\s+(?:(?:abstract|final|non-sealed|sealed|strictfp)\s+)*
          (?:class|enum|interface|record)\s+(\w+)
        "#,
    )
    .unwrap();

    let mut depth: usize = 0;
    for captures in token_re.captures_iter(source_code) {
        match (&captures[0], captures.get(1)) {
            ("{", _) => depth += 1,
            ("}", _) => depth = depth.saturating_sub(1),
            (_, Some(name)) if depth == 0 => return Some(name.as_str()),
            _ => {}
        }
    }
    None
}

pub fn compile(compile_request: CompileRequest) -> Result<CompileResponse> {
    let tmp_dir = tempdir()?;
    let tmp_out_dir = tempdir()?;

    let program_filename: PathBuf = match compile_request.language {
        Language::Cpp => "program.cpp".into(),
        Language::Java21 => {
            // If nothing is public, any file name works, and the main class is most likely Main.
            let name = java_public_type(&compile_request.source_code).unwrap_or("Main");
            format!("{name}.java").into()
        }
        Language::Py12 => "program.py".into(),
    };

    let mut source_file = File::create(tmp_dir.path().join(&program_filename))?;
    source_file.write_all(compile_request.source_code.as_bytes())?;
    drop(source_file);

    if let Err(err) = precompile_headers(&compile_request) {
        println!("Warning: Failed to precompile headers: {err}");
    }

    let compile_command = match compile_request.language {
        Language::Cpp => format!(
            "g++ -I{HEADERS_DIR} -o {} {} {}",
            tmp_out_dir
                .path()
                .join(program_filename.clone().with_extension(""))
                .as_os_str()
                .to_str()
                .unwrap(),
            compile_request.compiler_options,
            program_filename.as_os_str().to_str().unwrap(),
        ),
        Language::Java21 => format!(
            "javac -d {} {} {}",
            tmp_out_dir.path().as_os_str().to_str().unwrap(),
            compile_request.compiler_options,
            program_filename.as_os_str().to_str().unwrap(),
        ),
        Language::Py12 => format!(
            "cp {} {}",
            tmp_dir
                .path()
                .join(&program_filename)
                .as_os_str()
                .to_str()
                .unwrap(),
            tmp_out_dir
                .path()
                .join(&program_filename)
                .as_os_str()
                .to_str()
                .unwrap(),
        ),
    };
    let compile_output = run_command(
        &compile_command,
        tmp_dir.path(),
        CommandOptions {
            stdin: Bytes::new(),
            timeout_ms: 20000,
            // The response has to fit in 6 MB, together with up to 5.5 MB from the program.
            max_output_len: 500_000,
        },
    )?;

    // If the Lambda's 1769 MB of memory are used up, Lambda kills the judge too. So C++ and Python
    // programs get at most 1 GB, which also stops endless recursion. The rest is for the judge,
    // which keeps the input and outputs in memory. Java has limits of its own.
    let run_command = match compile_request.language {
        // Sanitizers reserve terabytes of address space, so with them only the stack is limited.
        Language::Cpp if compile_request.compiler_options.contains("-fsanitize=") => {
            "ulimit -s 1000000; ./program".to_owned()
        }
        Language::Cpp => "ulimit -v 1000000; ./program".to_owned(),
        Language::Java21 => format!(
            "java {}",
            program_filename.file_stem().unwrap().to_str().unwrap()
        ),
        Language::Py12 => "ulimit -v 1000000; python3.12 program.py".to_owned(),
    };

    let base64_files = if ExitStatus::from_raw(compile_output.exit_code).success() {
        if !command("sh")
            .arg("-c")
            .arg("tar czf executable.tar.gz *")
            .current_dir(tmp_out_dir.path())
            .status()?
            .success()
        {
            return Err(anyhow!("Failed to tar executable file"));
        }
        Some(BASE64_STANDARD.encode(fs::read(tmp_out_dir.path().join("executable.tar.gz"))?))
    } else {
        None
    };

    let response = CompileResponse {
        executable: base64_files.map(|files| Executable { files, run_command }),
        compile_output,
    };

    tmp_dir.close()?;

    Ok(response)
}

pub async fn compile_handler(
    Json(payload): Json<CompileRequest>,
) -> Result<Json<CompileResponse>, AppError> {
    Ok(Json(compile(payload)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precompiles_only_for_our_cpp_versions() {
        let version = |options: &str, source_code: &str| {
            version_to_precompile(&CompileRequest {
                source_code: source_code.to_owned(),
                compiler_options: options.to_owned(),
                language: Language::Cpp,
            })
        };
        let source_code = "#include <bits/stdc++.h>\nint main() {}";
        assert_eq!(version("-std=c++17 -O2 -Wall", source_code), Some("17"));
        assert_eq!(version("-O2 -std=c++23", source_code), Some("23"));
        assert_eq!(version("-O2 -std=c++11", source_code), None);
        assert_eq!(version("-std=c++17", source_code), None);
        assert_eq!(version("-O2 -std=c++17", "#include <iostream>"), None);
    }

    #[test]
    fn finds_java_public_type() {
        for declaration in [
            "public class Solution {",
            "public final class Solution {",
            "public abstract class Solution {",
            "public strictfp class Solution {",
            "public abstract strictfp class Solution {",
            "public sealed class Solution permits A {",
            "final public class Solution {",
            "public\n  final\tclass\n  Solution<T> {",
            "public record Solution(int x) {",
            "public enum Solution {",
            "public interface Solution {",
        ] {
            let source_code = format!("import java.util.*;\n\n{declaration}\n}}\n");
            assert_eq!(
                java_public_type(&source_code),
                Some("Solution"),
                "{declaration}"
            );
        }
    }

    #[test]
    fn falls_back_without_java_public_type() {
        for source_code in [
            "class Main {}",
            "class Main { public record Point(int x, int y) {} }",
            "class Main { public enum Color { RED } }",
            "class Main { public final class Node {} public static class Edge {} }",
            "// public class Comment\nclass Main {}",
            "/* public class Comment\n */ class Main {}",
        ] {
            assert_eq!(java_public_type(source_code), None, "{source_code}");
        }
    }

    #[test]
    fn skips_nested_types_comments_and_literals() {
        for before in [
            "class Graph { public record Edge(int to, int cost) {} }",
            "// Every public class needs a file, {",
            "/* public class Comment {\n * it's */",
            r#"class A { String s = "{\"{"; char c = '{', d = '\'', e = '"'; }"#,
            "class A { String s = \"\"\"\n  { \"quoted\" \\\"\"\" {\n  \"\"\"; }",
            r#"@SuppressWarnings({"unchecked", "rawtypes"})"#,
        ] {
            let source_code = format!("{before}\npublic class Solution {{}}\n");
            assert_eq!(java_public_type(&source_code), Some("Solution"), "{before}");
        }
    }
}
