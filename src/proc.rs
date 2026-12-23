//! Process liveness and termination, by pid.

use anyhow::{Context, Result};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use sysinfo::{
    Pid, Process, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, Signal, System, UpdateKind,
};

/// Start `cmd` detached from this process: it must outlive vmmbox and must not
/// die with the terminal. Its output goes to `log`.
pub fn spawn_detached(cmd: &mut Command, log: &Path) -> Result<Child> {
    let out = std::fs::File::create(log).with_context(|| format!("creating {}", log.display()))?;
    let err = out.try_clone()?;
    cmd.stdin(Stdio::null()).stdout(out).stderr(err);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and the closure touches no
        // shared state, as required between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    #[cfg(windows)]
    let _private = StdHandlesPrivate::new();
    cmd.spawn()
        .with_context(|| format!("starting {}", cmd.get_program().to_string_lossy()))
}

/// While alive, a child does not inherit our stdin, stdout and stderr. Windows
/// passes every inheritable handle on, so a detached child that outlives vmmbox
/// would hold the pipe that captures our output open for ever.
#[cfg(windows)]
struct StdHandlesPrivate(Vec<(windows_sys::Win32::Foundation::HANDLE, u32)>);

#[cfg(windows)]
impl StdHandlesPrivate {
    fn new() -> Self {
        use windows_sys::Win32::Foundation::{
            GetHandleInformation, HANDLE_FLAG_INHERIT, SetHandleInformation,
        };
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        let mut saved = Vec::new();
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: plain queries and flag changes on this process's own handles.
            unsafe {
                let h = GetStdHandle(which);
                let mut flags = 0;
                if !h.is_null()
                    && h != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
                    && GetHandleInformation(h, &mut flags) != 0
                    && flags & HANDLE_FLAG_INHERIT != 0
                    && SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) != 0
                {
                    saved.push((h, flags));
                }
            }
        }
        Self(saved)
    }
}

#[cfg(windows)]
impl Drop for StdHandlesPrivate {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        for (h, flags) in &self.0 {
            // SAFETY: restores the flag this struct cleared on a handle that is still open.
            unsafe {
                SetHandleInformation(*h, HANDLE_FLAG_INHERIT, flags & HANDLE_FLAG_INHERIT);
            }
        }
    }
}

/// Keep `cmd`'s process from dumping guest RAM in a crash: RLIMIT_CORE=0, and on
/// Linux also an empty coredump filter, since a piped handler (systemd-coredump)
/// ignores the limit. A no-op on Windows.
pub fn disable_core_dumps(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setrlimit, open, write and close are async-signal-safe and
        // the closure touches no shared state.
        unsafe {
            cmd.pre_exec(|| {
                let none = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_CORE, &none) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                {
                    // Best effort: absent without CONFIG_ELF_CORE.
                    let fd = libc::open(
                        c"/proc/self/coredump_filter".as_ptr(),
                        libc::O_WRONLY | libc::O_CLOEXEC,
                    );
                    if fd >= 0 {
                        libc::write(fd, b"0".as_ptr().cast(), 1);
                        libc::close(fd);
                    }
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

fn with_process<T>(pid: u32, f: impl FnOnce(&sysinfo::Process) -> T) -> Option<T> {
    let pid = Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    sys.process(pid).map(f)
}

fn with_cmd<T>(pid: u32, f: impl FnOnce(&Process) -> T) -> Option<T> {
    let pid = Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );
    sys.process(pid).map(f)
}

/// A zombie (exited, not yet reaped) runs nothing and holds no sockets.
fn running(p: &Process) -> bool {
    p.status() != ProcessStatus::Zombie
}

/// The `Threads:` line of /proc/<pid>/status.
#[cfg(any(target_os = "linux", test))]
fn threads_in(status: &str) -> u32 {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Threads:"))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(1)
}

/// `virtiofsd` (Linux) or `vmmbox virtiofsd` (macOS); the command line is
/// checked for the latter so a pid reused by another `vmmbox` is left alone.
fn is_virtiofsd_process(p: &Process) -> bool {
    let name = p.name().to_string_lossy();
    let ours = name.contains("vmmbox") && p.cmd().iter().any(|a| a == "virtiofsd");
    name == "virtiofsd" || ours
}

/// Terminate `pid` if it is a virtio-fs server.
pub fn kill_virtiofsd(pid: u32) -> bool {
    with_cmd(pid, |p| is_virtiofsd_process(p) && p.kill()).unwrap_or(false)
}

/// Whether `pid` is a live virtio-fs server.
pub fn is_virtiofsd(pid: u32) -> bool {
    with_cmd(pid, |p| running(p) && is_virtiofsd_process(p)).unwrap_or(false)
}

fn is_qemu_process(p: &Process) -> bool {
    p.name()
        .to_string_lossy()
        .to_ascii_lowercase()
        .contains("qemu")
}

/// Whether `pid` is a live QEMU process; the name check guards against pid reuse.
pub fn is_qemu(pid: u32) -> bool {
    with_process(pid, |p| running(p) && is_qemu_process(p)).unwrap_or(false)
}

/// Whether `pid` has exited (a zombie) while other threads of it still run: the
/// kernel is still releasing its memory and devices. Linux only; false elsewhere.
pub fn exiting(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
        let zombie = status.lines().any(|l| l.starts_with("State:\tZ"));
        return zombie && threads_in(&status) > 1;
    }
    let _ = pid;
    false
}

/// SIGTERM `pid` if it is QEMU (on Windows, end the process).
pub fn terminate_qemu(pid: u32) -> bool {
    with_process(pid, |p| {
        is_qemu_process(p) && p.kill_with(Signal::Term).unwrap_or_else(|| p.kill())
    })
    .unwrap_or(false)
}

/// SIGKILL `pid` (TerminateProcess on Windows) if it is QEMU.
pub fn kill_qemu(pid: u32) -> bool {
    with_process(pid, |p| is_qemu_process(p) && p.kill()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_thread_count_is_read_from_proc_status() {
        assert_eq!(
            threads_in("Name:\tqemu\nState:\tZ (zombie)\nThreads:\t5\n"),
            5
        );
        assert_eq!(threads_in("Name:\tqemu\n"), 1);
    }

    #[test]
    fn current_process_is_not_qemu() {
        assert!(!is_qemu(std::process::id()));
        assert!(!kill_qemu(std::process::id()));
    }

    #[cfg(unix)]
    fn stdout_of(cmd: &mut Command) -> String {
        let out = cmd.stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[cfg(unix)]
    #[test]
    fn disable_core_dumps_zeroes_the_childs_limits() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo $(ulimit -Sc) $(ulimit -Hc)"]);
        disable_core_dumps(&mut cmd);
        assert_eq!(stdout_of(&mut cmd), "0 0");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disable_core_dumps_clears_the_filter_across_exec() {
        // What limits a dump piped to a handler, where RLIMIT_CORE is ignored.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "cat /proc/self/coredump_filter"]);
        disable_core_dumps(&mut cmd);
        assert_eq!(stdout_of(&mut cmd), "00000000");
    }

    #[cfg(unix)]
    #[test]
    fn spawn_detached_keeps_the_core_limit_and_the_directory() {
        let dir = crate::testutil::temp_dir("proc");
        let log = dir.join("out.log");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo $(ulimit -Sc) $(pwd -P)"]);
        cmd.current_dir(&dir);
        disable_core_dumps(&mut cmd);
        spawn_detached(&mut cmd, &log).unwrap().wait().unwrap();
        let out = std::fs::read_to_string(&log).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let (limit, cwd) = out.trim().split_once(' ').unwrap();
        assert_eq!(limit, "0");
        assert!(cwd.contains("vmmbox-proc-"), "{cwd}");
    }

    #[test]
    fn dead_pid_is_not_qemu() {
        assert!(!is_qemu(u32::MAX - 1));
    }
}
