use std::env;
use std::ffi::{CString, OsStr, OsString, c_char, c_int, c_short};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use chord_core::Error;

use crate::console::{self, ConsoleTone};
use crate::plist;
use crate::process;
use crate::simulator_kit::symbol;

type Disclaim = unsafe extern "C" fn(*mut libc::posix_spawnattr_t, bool) -> c_int;

unsafe extern "C" {
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: c_int,
    ) -> c_int;
}

pub(crate) fn launch(
    app: &Path,
    register: &dyn Fn(u32),
    launched: &dyn Fn(),
    console: &dyn Fn(String, ConsoleTone),
) -> Result<Option<i32>, Error> {
    let executable = plist::value(
        &app.join("Contents/Info.plist"),
        "CFBundleExecutable",
        register,
    )?;
    let (pid, terminal) = spawn(app, &executable, &[], None)?;
    register(pid);
    let lines = process::read_lines(terminal);
    console::pump(&lines, None, None, launched, console, || {});
    Ok(exit_code(pid)?)
}

pub(crate) fn spawn(
    app: &Path,
    executable: &str,
    variables: &[(&str, &OsStr)],
    inherited: Option<RawFd>,
) -> Result<(u32, File), Error> {
    let (terminal, output) = chord_core::terminal::open_pty(200, 50)?;
    let pid = spawn_responsible(
        &app.join("Contents/MacOS").join(executable),
        app.parent().unwrap_or(app),
        &[
            [("OS_ACTIVITY_DT_MODE", OsStr::new("YES"))].as_slice(),
            variables,
        ]
        .concat(),
        output.as_raw_fd(),
        inherited,
    )?;
    Ok((pid as u32, terminal))
}

fn spawn_responsible(
    program: &Path,
    directory: &Path,
    variables: &[(&str, &OsStr)],
    output: RawFd,
    inherited: Option<RawFd>,
) -> io::Result<libc::pid_t> {
    let path = CString::new(program.as_os_str().as_bytes())?;
    let directory = CString::new(directory.as_os_str().as_bytes())?;
    let environment = env::vars_os()
        .filter(|(key, _)| !variables.iter().any(|(name, _)| key == *name))
        .chain(
            variables
                .iter()
                .map(|(name, value)| (OsString::from(name), value.to_os_string())),
        )
        .map(|(key, value)| CString::new([key.as_bytes(), b"=", value.as_bytes()].concat()))
        .collect::<Result<Vec<_>, _>>()?;
    let arguments = [path.as_ptr().cast_mut(), ptr::null_mut()];
    let environment: Vec<*mut c_char> = environment
        .iter()
        .map(|variable| variable.as_ptr().cast_mut())
        .chain([ptr::null_mut()])
        .collect();
    let disclaim = unsafe { symbol::<Disclaim>(c"responsibility_spawnattrs_setdisclaim") };
    let mut attributes: libc::posix_spawnattr_t = ptr::null_mut();
    let mut actions: libc::posix_spawn_file_actions_t = ptr::null_mut();
    let mut pid = 0;
    unsafe {
        succeeded(libc::posix_spawnattr_init(&mut attributes))?;
        if let Err(error) = succeeded(libc::posix_spawn_file_actions_init(&mut actions)) {
            libc::posix_spawnattr_destroy(&mut attributes);
            return Err(error);
        }
        let spawned = (|| {
            let flags = libc::POSIX_SPAWN_SETPGROUP
                | libc::POSIX_SPAWN_SETSIGDEF
                | libc::POSIX_SPAWN_CLOEXEC_DEFAULT;
            succeeded(libc::posix_spawnattr_setflags(
                &mut attributes,
                flags as c_short,
            ))?;
            succeeded(libc::posix_spawnattr_setpgroup(&mut attributes, 0))?;
            let mut defaults: libc::sigset_t = 0;
            libc::sigemptyset(&mut defaults);
            libc::sigaddset(&mut defaults, libc::SIGPIPE);
            succeeded(libc::posix_spawnattr_setsigdefault(
                &mut attributes,
                &defaults,
            ))?;
            if let Some(disclaim) = disclaim {
                succeeded(disclaim(&mut attributes, true))?;
            }
            succeeded(libc::posix_spawn_file_actions_addopen(
                &mut actions,
                0,
                c"/dev/null".as_ptr(),
                libc::O_RDONLY,
                0,
            ))?;
            succeeded(libc::posix_spawn_file_actions_adddup2(
                &mut actions,
                output,
                1,
            ))?;
            succeeded(libc::posix_spawn_file_actions_adddup2(
                &mut actions,
                output,
                2,
            ))?;
            if let Some(inherited) = inherited {
                succeeded(posix_spawn_file_actions_addinherit_np(
                    &mut actions,
                    inherited,
                ))?;
            }
            succeeded(libc::posix_spawn_file_actions_addchdir_np(
                &mut actions,
                directory.as_ptr(),
            ))?;
            succeeded(libc::posix_spawn(
                &mut pid,
                path.as_ptr(),
                &actions,
                &attributes,
                arguments.as_ptr(),
                environment.as_ptr(),
            ))
        })();
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attributes);
        spawned?;
    }
    Ok(pid)
}

fn succeeded(code: c_int) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code))
    }
}

pub(crate) fn exit_code(pid: u32) -> io::Result<Option<i32>> {
    let mut status = 0;
    while unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) } == -1 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status)))
}
