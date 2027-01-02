//! Deciding whether the process a PID file names may be killed.
//!
//! PID files outlive a crash or a power cut, and PIDs are reused. After a
//! reboot the recorded PID can belong to anything the user runs, or to the
//! reading daemon itself, because services started at boot get nearly the same
//! PIDs every time. So the file alone is never a reason to kill.

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use tracing::warn;

use super::port_owner::{is_owned_command, process_command_line};

/// Process start times are whole seconds, on some systems derived from the
/// boot time; allow for rounding when comparing with the file's timestamp.
const START_TIME_SLACK: Duration = Duration::from_secs(2);

/// The PID in `pid_file`, if that process is running and belongs to this
/// LMForge instance: it is not the caller, it already ran when the file was
/// written, and [`is_owned_command`] recognises its command line.
///
/// The file is left in place; removing it is up to the caller.
pub fn owned_process(pid_file: &Path, owned_roots: &[PathBuf], owned_exes: &[&str]) -> Option<u32> {
    let pid: u32 = std::fs::read_to_string(pid_file)
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if pid == std::process::id() {
        return None;
    }
    let started = process_start_time(pid)?;
    let written = std::fs::metadata(pid_file)
        .and_then(|m| m.modified())
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?;
    let cmd = process_command_line(pid).unwrap_or_default();
    if started > written + START_TIME_SLACK || !is_owned_command(&cmd, owned_roots, owned_exes) {
        warn!(
            pid,
            path = %pid_file.display(),
            "Stale PID file names a process this instance does not own; leaving it alone"
        );
        return None;
    }
    Some(pid)
}

/// Start time of a running process since the epoch; `None` when it is gone.
fn process_start_time(pid: u32) -> Option<Duration> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    system
        .process(pid)
        .map(|p| Duration::from_secs(p.start_time()))
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::process::{Child, Command, Stdio};

    /// A long-running helper process, killed when dropped.
    pub struct Helper(pub Child);

    impl Helper {
        /// A process LMForge has nothing to do with.
        pub fn unrelated() -> Self {
            #[cfg(unix)]
            let mut cmd = Command::new("sleep");
            #[cfg(unix)]
            cmd.arg("60");
            #[cfg(windows)]
            let mut cmd = Command::new("ping");
            #[cfg(windows)]
            cmd.args(["-n", "60", "127.0.0.1"]);
            Self::spawn(cmd)
        }

        /// A process with `arg` on its command line, like an engine that was
        /// given a path in the data dir.
        #[cfg(unix)]
        pub fn with_argument(arg: &std::path::Path) -> Self {
            let mut cmd = Command::new("sh");
            // Waits itself, as a child of the shell would outlive it.
            cmd.args(["-c", "read _"]).arg(arg);
            Self::spawn(cmd)
        }

        fn spawn(mut cmd: Command) -> Self {
            Self(
                cmd.stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        }

        pub fn is_running(&mut self) -> bool {
            self.0.try_wait().unwrap().is_none()
        }
    }

    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::Helper;
    use super::*;

    fn pid_file(dir: &Path, pid: u32) -> PathBuf {
        let path = dir.join("engine.pid");
        std::fs::write(&path, pid.to_string()).unwrap();
        path
    }

    #[test]
    fn a_recorded_process_with_a_foreign_command_line_is_not_owned() {
        let dir = tempfile::tempdir().unwrap();
        let helper = Helper::unrelated();
        let file = pid_file(dir.path(), helper.0.id());
        let roots = [dir.path().to_path_buf()];
        assert_eq!(owned_process(&file, &roots, &["llama-server"]), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_recorded_process_using_the_data_dir_is_owned() {
        let dir = tempfile::tempdir().unwrap();
        let helper = Helper::with_argument(&dir.path().join("models"));
        let file = pid_file(dir.path(), helper.0.id());
        let roots = [dir.path().to_path_buf()];
        assert_eq!(owned_process(&file, &roots, &[]), Some(helper.0.id()));
    }

    /// The PID was reused: same number, even an LMForge-looking command line,
    /// but the process is younger than the file.
    #[cfg(unix)]
    #[test]
    fn a_process_started_after_the_file_was_written_is_not_owned() {
        let dir = tempfile::tempdir().unwrap();
        let helper = Helper::with_argument(&dir.path().join("models"));
        let file = pid_file(dir.path(), helper.0.id());
        let an_hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(an_hour_ago)
            .unwrap();
        let roots = [dir.path().to_path_buf()];
        assert_eq!(owned_process(&file, &roots, &[]), None);
    }

    /// Boot-time PIDs repeat, so a stale file can name the reader itself.
    #[test]
    fn the_calling_process_is_never_returned() {
        let dir = tempfile::tempdir().unwrap();
        let file = pid_file(dir.path(), std::process::id());
        let own_exe = std::env::current_exe().unwrap();
        let roots = [own_exe.parent().unwrap().to_path_buf()];
        assert_eq!(owned_process(&file, &roots, &[]), None);
    }

    #[test]
    fn missing_malformed_and_dead_pid_files_name_nobody() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(owned_process(&dir.path().join("none.pid"), &[], &[]), None);
        let file = dir.path().join("bad.pid");
        std::fs::write(&file, "not a pid").unwrap();
        assert_eq!(owned_process(&file, &[], &[]), None);
        let mut helper = Helper::unrelated();
        helper.0.kill().unwrap();
        helper.0.wait().unwrap();
        let file = pid_file(dir.path(), helper.0.id());
        assert_eq!(owned_process(&file, &[], &["sleep", "ping"]), None);
    }
}
