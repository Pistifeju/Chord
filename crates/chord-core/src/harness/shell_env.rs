use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use crate::lock;

pub type ShellEnv = Vec<(OsString, OsString)>;

const MARK: &[u8] = b"__CHORD_ENV__";
const READ_LIMIT: Duration = Duration::from_secs(5);
const SESSION_VARS: [&[u8]; 8] = [
    b"PWD",
    b"OLDPWD",
    b"SHLVL",
    b"_",
    b"TERM",
    b"TERM_PROGRAM",
    b"TERM_PROGRAM_VERSION",
    b"TERM_SESSION_ID",
];

static READ: Mutex<Option<Option<ShellEnv>>> = Mutex::new(None);

pub fn shell_env() -> Option<ShellEnv> {
    lock(&READ).get_or_insert_with(read_from_shell).clone()
}

pub fn read_shell_env_early() {
    thread::spawn(|| {
        shell_env();
    });
}

pub fn reread_shell_env() {
    if let Some(env) = read_from_shell() {
        *lock(&READ) = Some(Some(env));
    }
}

fn read_from_shell() -> Option<ShellEnv> {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.is_empty())?;
    let mark = String::from_utf8_lossy(MARK);
    let mut child = Command::new(shell)
        .args([
            "-l",
            "-i",
            "-c",
            &format!("printf '{mark}'; /usr/bin/env -0; printf '{mark}'"),
        ])
        .env("TERM", "dumb")
        .env_remove("TERM_PROGRAM")
        .env_remove("TERM_PROGRAM_VERSION")
        .env_remove("TERM_SESSION_ID")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let printed = child
        .stdout
        .take()
        .and_then(|stdout| read_marked(File::from(OwnedFd::from(stdout))));
    stop_group(&mut child);
    let env = parse_env(&printed?);
    env.iter().any(|(name, _)| name == "PATH").then_some(env)
}

fn read_marked(mut stdout: File) -> Option<Vec<u8>> {
    let deadline = Instant::now() + READ_LIMIT;
    let mut printed = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        if !has_output(&stdout, left)? {
            return None;
        }
        match stdout.read(&mut chunk) {
            Ok(0) => return None,
            Ok(read) => printed.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
        if let Some(marked) = between_marks(&printed) {
            return Some(marked.to_vec());
        }
    }
}

fn has_output(stdout: &File, left: Duration) -> Option<bool> {
    let mut poll = libc::pollfd {
        fd: stdout.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = i32::try_from(left.as_millis()).unwrap_or(i32::MAX).max(1);
    loop {
        match unsafe { libc::poll(&mut poll, 1, timeout) } {
            -1 if io::Error::last_os_error().kind() == ErrorKind::Interrupted => {}
            -1 => return None,
            0 => return Some(false),
            _ => return Some(true),
        }
    }
}

fn stop_group(child: &mut Child) {
    if let Ok(group) = i32::try_from(child.id()) {
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    let _ = child.wait();
}

fn between_marks(printed: &[u8]) -> Option<&[u8]> {
    let start = find(printed, MARK)? + MARK.len();
    let length = find(&printed[start..], MARK)?;
    Some(&printed[start..start + length])
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_env(printed: &[u8]) -> ShellEnv {
    printed
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let equals = entry.iter().position(|byte| *byte == b'=')?;
            let (name, value) = (&entry[..equals], &entry[equals + 1..]);
            (!name.is_empty() && !SESSION_VARS.contains(&name)).then(|| {
                (
                    OsString::from_vec(name.to_vec()),
                    OsString::from_vec(value.to_vec()),
                )
            })
        })
        .collect()
}
