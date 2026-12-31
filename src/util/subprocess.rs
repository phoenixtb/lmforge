//! Subprocess helpers. On Windows, console tools spawned from a windowless
//! process (the hidden daemon, the tray UI) each allocate a visible conhost
//! window unless CREATE_NO_WINDOW is set — the sysinfo poll alone would flash
//! one every 2 seconds. On Unix this is a plain `Command`.

use std::ffi::OsStr;
use std::process::Command;

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Build a `Command` that never allocates a visible console window.
pub fn hidden(program: impl AsRef<OsStr>) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new(program);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    Command::new(program)
}

/// Async variant of [`hidden`] for tokio-spawned subprocesses.
pub fn hidden_tokio(program: impl AsRef<OsStr>) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut cmd = tokio::process::Command::new(program);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    tokio::process::Command::new(program)
}

/// Start a program that outlives this one, without a window or console.
pub fn spawn_detached(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    use std::process::Stdio;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
        keep_own_output_from_children();
    }
    cmd.spawn()
}

/// Windows gives a child every inheritable handle, also when its own output is
/// `NUL`. A daemon that holds our output pipe keeps it open, and whoever reads it
/// (`lmforge start | Out-Null`) waits for as long as the daemon runs.
#[cfg(windows)]
fn keep_own_output_from_children() {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    const HANDLE_FLAG_INHERIT: u32 = 1;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    }
    for handle in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        if !handle.is_null() {
            // SAFETY: a handle of this process that stays open; only a flag changes.
            // A failure leaves it inheritable, as before.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        }
    }
}
