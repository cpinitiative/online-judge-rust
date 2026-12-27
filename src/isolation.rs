//! Keeps the runs of different users apart.
//!
//! Lambda handles one request after the other in the same container, and the judge runs all programs
//! as the same user as itself. So between two requests, nothing of a program may stay behind: no
//! process that could read the next user's code, and no file that could change their result.
//!
//! Programs also get no network. Otherwise they could ask Lambda's runtime API, which is at
//! 127.0.0.1:9001, for the requests of the next users, and answer them.

use std::{
    collections::BTreeMap,
    env, fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{exit, Command},
    sync::Mutex,
};

use axum::{extract::Request, middleware::Next, response::Response};
use nix::{
    sys::{
        signal::{kill, Signal},
        wait::wait,
    },
    unistd::Pid,
};

/// The only thing in /tmp that outlives a request, because it takes seconds to make.
pub const HEADERS_DIR: &str = "/tmp/precompiled-headers";

/// Everything that compilers and programs get to see of our environment. The rest includes the
/// credentials of the Lambda's role.
const ENVIRONMENT: [&str; 5] = ["PATH", "LD_LIBRARY_PATH", "LANG", "TZ", "JAVA_HOME"];

/// Inode, size and time of the last change (ctime) of each file and directory. A program can change
/// the precompiled headers, but it can't set their ctime back.
type Snapshot = BTreeMap<PathBuf, (u64, u64, i64, i64)>;

/// The precompiled headers as we made them.
static TRUSTED_HEADERS: Mutex<Snapshot> = Mutex::new(BTreeMap::new());

/// Use this instead of `Command::new`, also for our own tools: a program that is still running in the
/// background can read their environment.
pub fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command.env_clear().envs(
        ENVIRONMENT
            .iter()
            .filter_map(|name| Some((name, env::var_os(name)?))),
    );
    command
}

/// Makes `command` and everything that it starts unable to open network connections. Opening a socket
/// fails with "Permission denied".
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn forbid_network(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    use nix::libc::*;

    const fn step(code: u32, value: u32, if_true: u8, if_false: u8) -> sock_filter {
        sock_filter {
            code: code as u16,
            jt: if_true,
            jf: if_false,
            k: value,
        }
    }
    const LOAD: u32 = BPF_LD | BPF_W | BPF_ABS;
    const IS_EQUAL: u32 = BPF_JMP | BPF_JEQ | BPF_K;
    const IS_AT_LEAST: u32 = BPF_JMP | BPF_JGE | BPF_K;
    const RETURN: u32 = BPF_RET | BPF_K;
    const X86_64: u32 = 0xC000_003E;
    const X32: u32 = 0x4000_0000;

    // The last two numbers of each step say how many steps to skip if it is true or false.
    static FILTER: [sock_filter; 9] = [
        step(LOAD, 4, 0, 0), // The architecture
        step(IS_EQUAL, X86_64, 0, 6),
        step(LOAD, 0, 0, 0), // The number of the system call
        step(IS_AT_LEAST, X32, 4, 0),
        step(IS_EQUAL, SYS_socket as u32, 2, 0),
        step(IS_EQUAL, SYS_io_uring_setup as u32, 1, 0), // It can open sockets, too.
        step(RETURN, SECCOMP_RET_ALLOW, 0, 0),
        step(RETURN, SECCOMP_RET_ERRNO | EACCES as u32, 0, 0),
        // The same system calls have other numbers there, and compilers don't make such programs.
        step(RETURN, SECCOMP_RET_KILL_PROCESS, 0, 0),
    ];

    // SAFETY: between fork and exec, this only makes two system calls and allocates nothing.
    unsafe {
        command.pre_exec(|| {
            let program = sock_fprog {
                len: FILTER.len() as u16,
                filter: FILTER.as_ptr().cast_mut(),
            };
            if prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &program) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub fn forbid_network(_: &mut Command) {}

fn take_snapshot(path: &Path) -> io::Result<Snapshot> {
    fn add(path: &Path, snapshot: &mut Snapshot) -> io::Result<()> {
        let data = fs::symlink_metadata(path)?;
        snapshot.insert(
            path.to_owned(),
            (data.ino(), data.size(), data.ctime(), data.ctime_nsec()),
        );
        if data.is_dir() {
            for entry in fs::read_dir(path)? {
                add(&entry?.path(), snapshot)?;
            }
        }
        Ok(())
    }
    let mut snapshot = Snapshot::new();
    add(path, &mut snapshot)?;
    Ok(snapshot)
}

/// Call this after changing the precompiled headers, and before running anything of a user.
pub fn trust_headers() -> io::Result<()> {
    *TRUSTED_HEADERS.lock().unwrap() = take_snapshot(Path::new(HEADERS_DIR))?;
    Ok(())
}

/// Removes a file or directory, whatever a program did to make that hard.
fn remove(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return fs::remove_file(path);
    }
    // This fails for directories without permissions, and if there are too many inside each other.
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    command("chmod").arg("-R").arg("u+rwX").arg(path).status()?;
    if command("rm").arg("-rf").arg(path).status()?.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("Failed to remove {path:?}")))
    }
}

/// The Dockerfile sets it to 1. On a developer's computer, `clean_up` would end all of their programs.
fn is_enabled() -> bool {
    env::var_os("ISOLATE_RUNS").is_some_and(|value| value == "1")
}

/// Ends all processes but this one, and empties /tmp except for intact precompiled headers.
fn clean_up() -> io::Result<()> {
    // -1 stands for all processes that we may signal, except for ourselves and process 1, which is
    // Lambda's. They all end at once, so none can escape by forking.
    let _ = kill(Pid::from_raw(-1), Signal::SIGKILL);
    while wait().is_ok() {}

    let headers_dir = Path::new(HEADERS_DIR);
    let headers_are_intact = take_snapshot(headers_dir)
        .is_ok_and(|snapshot| snapshot == *TRUSTED_HEADERS.lock().unwrap());
    for entry in fs::read_dir("/tmp")? {
        let path = entry?.path();
        if path != headers_dir || !headers_are_intact {
            remove(&path)?;
        }
    }
    Ok(())
}

/// Without a clean container we must not go on. Lambda starts the judge again.
fn clean_up_or_exit() {
    if let Err(err) = clean_up() {
        println!("Error: Failed to clean up: {err}");
        exit(1);
    }
}

/// To be called once, before the first request.
pub fn start() -> io::Result<()> {
    // By default, processes of the same user can read and write each other's memory and environment.
    #[cfg(target_os = "linux")]
    nix::sys::prctl::set_dumpable(false)?;

    if is_enabled() {
        // Processes whose parent has ended become our children, so that `clean_up` can wait for them.
        #[cfg(target_os = "linux")]
        nix::sys::prctl::set_child_subreaper(true)?;

        // After a timeout, Lambda starts the judge again, but keeps /tmp.
        clean_up_or_exit();
    }
    Ok(())
}

pub async fn isolate(request: Request, next: Next) -> Response {
    if !is_enabled() {
        return next.run(request).await;
    }
    // Also before the request, in case that the last one panicked
    clean_up_or_exit();
    let response = next.run(request).await;
    clean_up_or_exit();
    response
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn commands_only_get_harmless_variables() {
        // Cargo sets several variables for tests, such as this one
        assert!(env::var_os("CARGO_MANIFEST_DIR").is_some());
        let output = command("env").output().unwrap();
        assert!(output.status.success());
        for line in String::from_utf8(output.stdout).unwrap().lines() {
            let name = line.split('=').next().unwrap();
            assert!(ENVIRONMENT.contains(&name), "{line}");
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn programs_have_no_network() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let connect = format!(
            "exec 3<>/dev/tcp/127.0.0.1/{}",
            server.local_addr().unwrap().port()
        );
        let mut bash = command("bash");
        bash.arg("-c").arg(&connect);
        assert!(bash.status().unwrap().success());

        // Also in the processes that it starts
        let mut bash = command("bash");
        bash.arg("-c").arg(format!("bash -c '{connect}'; echo $?"));
        forbid_network(&mut bash);
        let output = bash.output().unwrap();
        assert_eq!(output.stdout, b"1\n");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("Permission denied"), "{stderr}");
    }

    #[test]
    fn notices_changed_headers() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("17");
        fs::write(&file, "good").unwrap();
        let original = take_snapshot(dir.path()).unwrap();
        assert!(take_snapshot(dir.path()).unwrap() == original);

        // The same size and modification time
        std::thread::sleep(std::time::Duration::from_millis(20));
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        fs::write(&file, "evil").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let changed = take_snapshot(dir.path()).unwrap();
        assert!(changed != original);

        // A new file
        fs::write(dir.path().join("iostream"), "").unwrap();
        assert!(take_snapshot(dir.path()).unwrap() != changed);
    }

    #[test]
    fn removes_whatever_a_program_leaves() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, "").unwrap();

        let locked = dir.path().join("locked");
        fs::create_dir_all(locked.join("a/b")).unwrap();
        for path in [locked.join("a"), locked.clone()] {
            fs::set_permissions(path, fs::Permissions::from_mode(0)).unwrap();
        }

        // Deeper than a path can be long
        let deep = dir.path().join("deep");
        fs::create_dir(&deep).unwrap();
        let script =
            "i=0; while [ $i -lt 1200 ]; do mkdir d && cd -P d || exit 1; i=$((i+1)); done";
        assert!(command("sh")
            .arg("-c")
            .arg(script)
            .current_dir(&deep)
            .status()
            .unwrap()
            .success());

        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        for path in [locked, deep, link] {
            remove(&path).unwrap();
            assert!(fs::symlink_metadata(&path).is_err(), "{path:?}");
        }
        assert!(outside.exists());
    }
}
