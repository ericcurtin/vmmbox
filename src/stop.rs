//! Powering a VM off within a hard time budget.
//!
//! Ask the guest to power off (QMP, or SSH where there is none) and wait
//! `GRACEFUL_WAIT`, or up to `SHUTDOWN_WAIT` if it is shutting down; then QMP
//! `quit`, SIGTERM and SIGKILL (TerminateProcess on Windows), each with a short
//! wait; then remove the virtio-fs server, the sockets and the pid in
//! `vm.json`. A per-VM lock makes concurrent stops of one VM take turns.

use crate::fsd;
use crate::paths::Paths;
use crate::proc;
use crate::qmp::Endpoint;
use crate::util::open_lock_file;
use crate::vm::{self, Vm};
use anyhow::{Context, Result, bail};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A stop must be over by then, on every platform, unless the guest is still
/// shutting down.
pub const STOP_BUDGET: Duration = Duration::from_secs(30);
/// How long the guest gets to power itself off before QEMU is stopped by force.
pub const GRACEFUL_WAIT: Duration = Duration::from_secs(15);
/// The same for a guest that is shutting down: 2 min for its services and
/// sessions, then the 5 min ostree allows itself to write a staged update.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(7 * 60);
/// How often a guest that is shutting down is checked for having changed its mind.
const SHUTDOWN_CHECK: Duration = Duration::from_secs(5);
/// After QMP `quit`, before SIGTERM.
pub const QUIT_WAIT: Duration = Duration::from_secs(3);
/// After SIGTERM, before SIGKILL.
pub const TERM_WAIT: Duration = Duration::from_secs(3);
/// After SIGKILL, for the kernel to finish the process.
pub const KILL_WAIT: Duration = Duration::from_secs(2);
/// How long the virtio-fs server gets to exit once QEMU is gone, and again once killed.
pub const HELPER_WAIT: Duration = Duration::from_secs(1);
/// For an Android guest, after QEMU is gone: how long its last threads get to finish.
pub const EXIT_WAIT: Duration = Duration::from_secs(120);
/// How long a stop waits for another stop of the same VM.
pub const LOCK_WAIT: Duration = Duration::from_secs(SHUTDOWN_WAIT.as_secs() + 35);
const POLL: Duration = Duration::from_millis(100);

/// The limits for one stop; tests use short ones.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub budget: Duration,
    pub graceful_wait: Duration,
    pub shutdown_wait: Duration,
    pub shutdown_check: Duration,
    pub quit_wait: Duration,
    pub term_wait: Duration,
    pub kill_wait: Duration,
    pub helper_wait: Duration,
    pub lock_wait: Duration,
    pub poll: Duration,
}

impl Timing {
    pub const STANDARD: Timing = Timing {
        budget: STOP_BUDGET,
        graceful_wait: GRACEFUL_WAIT,
        shutdown_wait: SHUTDOWN_WAIT,
        shutdown_check: SHUTDOWN_CHECK,
        quit_wait: QUIT_WAIT,
        term_wait: TERM_WAIT,
        kill_wait: KILL_WAIT,
        helper_wait: HELPER_WAIT,
        lock_wait: LOCK_WAIT,
        poll: POLL,
    };

    /// The longest the steps can take when each runs to its limit and the guest
    /// is not shutting down.
    pub fn worst_case(&self) -> Duration {
        self.graceful_wait + self.quit_wait + self.term_wait + self.kill_wait + self.helper_wait * 2
    }
}

/// What a stop did.
#[derive(Debug)]
pub struct Stopped {
    /// A running VM was stopped, by this call or by a concurrent one it waited for.
    pub stopped: bool,
    /// QEMU did not power off in time and was ended by force.
    pub forced: bool,
    /// How long the power-off took, not counting any wait for another stop.
    pub elapsed: Duration,
}

/// What `vmmbox stop` says when the guest did not power off in time.
pub fn forced_message(waited: Duration) -> String {
    format!(
        "VM did not power off in {} s, stopped it forcibly",
        waited.as_secs()
    )
}

/// What it says when the guest needs longer than usual.
fn waiting_message(name: &str, limit: Duration) -> String {
    format!(
        "{name} is still shutting down; waiting up to {} s for it. `vmmbox stop --force {name}` \
         stops it now, but can lose data or a staged update",
        limit.as_secs()
    )
}

/// How a stop talks to the guest.
pub struct Guest<'a> {
    /// Asks it to power off, given the time it has.
    pub request: &'a dyn Fn(&Vm, Duration) -> Result<()>,
    /// Whether it seems to be shutting down, so that it gets `SHUTDOWN_WAIT`.
    pub shutting_down: &'a dyn Fn(&Vm) -> bool,
}

/// An exclusive lock on one VM's stop, released on drop or when the process dies.
pub struct StopLock {
    _file: File,
}

impl StopLock {
    /// Take the lock for the VM in `dir`, waiting up to `wait`; the flag says
    /// whether it had to wait.
    pub fn acquire(dir: &Path, name: &str, wait: Duration, poll: Duration) -> Result<(Self, bool)> {
        let path = dir.join("stop.lock");
        let file = open_lock_file(&path)?;
        let until = Instant::now() + wait;
        let mut waited = false;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok((Self { _file: file }, waited)),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => {
                    return Err(e).with_context(|| format!("locking {}", path.display()));
                }
            }
            if !waited {
                eprintln!("Another vmmbox is stopping {name}; waiting for it...");
                waited = true;
            }
            if Instant::now() >= until {
                bail!(
                    "another vmmbox has been stopping {name} for more than {} s",
                    wait.as_secs()
                );
            }
            std::thread::sleep(poll);
        }
    }
}

/// Wait until a stop of the VM in `dir` that is under way has finished. True if
/// there was one: the caller's view of the VM is then out of date.
pub fn wait_for_stop(dir: &Path, name: &str, t: &Timing) -> Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    let (_lock, waited) = StopLock::acquire(dir, name, t.lock_wait, t.poll)?;
    Ok(waited)
}

/// Poll `done` until it is true or `until` passes. True if it became true.
fn wait_until(until: Instant, poll: Duration, done: impl Fn() -> bool) -> bool {
    loop {
        if done() {
            return true;
        }
        let now = Instant::now();
        if now >= until {
            return false;
        }
        std::thread::sleep(poll.min(until - now));
    }
}

fn wait_gone(pid: u32, until: Instant, poll: Duration) -> bool {
    wait_until(until, poll, || !proc::is_qemu(pid))
}

/// `want` from now, but not past `deadline`.
fn within(want: Duration, deadline: Instant) -> Instant {
    (Instant::now() + want).min(deadline)
}

/// Ask the guest to power off, wait for QEMU to go, and end it by force if it
/// does not. A failed request is reported but the wait still happens: the guest
/// may be powering off already. Returns how long it had if it was forced.
fn power_off(
    vm: &Vm,
    pid: u32,
    endpoint: &Endpoint,
    guest: &Guest,
    t: &Timing,
) -> Result<Option<Duration>> {
    let started = Instant::now();
    if let Err(e) = (guest.request)(vm, t.graceful_wait) {
        eprintln!("warning: could not ask the guest to shut down: {e:#}");
    }
    if wait_gone(pid, started + t.graceful_wait, t.poll) {
        return Ok(None);
    }
    // Checked again and again: a guest that was still booting may have missed
    // the request, and one that restarts is not going to power off.
    let shutdown_end = started + t.shutdown_wait;
    let mut told = false;
    while Instant::now() < shutdown_end && (guest.shutting_down)(vm) {
        if !told && proc::is_qemu(pid) {
            eprintln!("{}", waiting_message(&vm.state.name, t.shutdown_wait));
            told = true;
        }
        if wait_gone(pid, within(t.shutdown_check, shutdown_end), t.poll) {
            return Ok(None);
        }
    }
    let waited = started.elapsed();
    end_qemu(pid, endpoint, t)?;
    Ok(Some(waited))
}

/// End QEMU by force, whatever the guest is doing.
fn end_qemu(pid: u32, endpoint: &Endpoint, t: &Timing) -> Result<()> {
    let deadline = Instant::now() + t.budget.saturating_sub(t.graceful_wait);
    if endpoint.available() {
        let until = within(t.quit_wait, deadline);
        // No answer means nothing to wait for.
        let asked = endpoint
            .execute("quit", until.saturating_duration_since(Instant::now()))
            .is_ok();
        if asked && wait_gone(pid, until, t.poll) {
            return Ok(());
        }
    }
    proc::terminate_qemu(pid);
    if wait_gone(pid, within(t.term_wait, deadline), t.poll) {
        return Ok(());
    }
    // Always sent, whatever is left of the budget.
    proc::kill_qemu(pid);
    if wait_gone(pid, Instant::now() + t.kill_wait, t.poll) {
        return Ok(());
    }
    bail!(
        "could not stop QEMU (pid {pid}): it is still running after SIGKILL, which usually means it \
         is stuck in the kernel (waiting for a disk, say)"
    )
}

/// The control and console sockets and the virtio-fs server's socket and pid file.
#[cfg(unix)]
fn leftover_files(paths: &Paths, name: &str, endpoint: &Endpoint) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Endpoint::Unix(p) = endpoint {
        files.push(p.clone());
    }
    files.extend(endpoint.console());
    if let Ok(socket) = fsd::socket_path(paths, name) {
        let mut pid_file = socket.clone().into_os_string();
        pid_file.push(".pid");
        files.push(socket);
        files.push(pid_file.into());
    }
    files
}

/// Windows has no sockets of ours to remove.
#[cfg(not(unix))]
fn leftover_files(_paths: &Paths, _name: &str, _endpoint: &Endpoint) -> Vec<PathBuf> {
    Vec::new()
}

/// With QEMU gone: end the virtio-fs server (it normally exits by itself),
/// remove the sockets, and record the VM as stopped.
fn clean_up(paths: &Paths, vm: &mut Vm, endpoint: &Endpoint, t: &Timing) -> Result<()> {
    if let Some(fsd_pid) = vm.state.fsd_pid.take() {
        let gone = || !fsd::is_running(fsd_pid);
        if !wait_until(Instant::now() + t.helper_wait, t.poll, gone) {
            fsd::stop(fsd_pid);
            wait_until(Instant::now() + t.helper_wait, t.poll, gone);
        }
    }
    for file in leftover_files(paths, &vm.state.name, endpoint) {
        let _ = std::fs::remove_file(file);
    }
    vm.mark_stopped()
}

/// Whether `vm.json` records a pid or a virtio-fs server left by a crash or an
/// interrupted stop.
fn has_leftovers(vm: &Vm) -> bool {
    vm.state.pid.is_some() || vm.state.fsd_pid.is_some()
}

/// Before a boot, clear what an earlier run left behind for a VM that is not running.
pub fn clear_leftovers(paths: &Paths, vm: &mut Vm) -> Result<()> {
    if vm.is_running() || !has_leftovers(vm) {
        return Ok(());
    }
    // Not while a forced stop is still tidying up: the boot reuses the sockets.
    let _lock = StopLock::acquire(&vm.dir, &vm.state.name, LOCK_WAIT, POLL)?;
    let endpoint = Endpoint::for_vm(paths, &vm.state.name)?;
    clean_up(paths, vm, &endpoint, &Timing::STANDARD)
}

/// Android's QEMU can take a while to release a 4 GiB guest after it has "exited":
/// the process is a zombie while its other threads still run. Past the wait the
/// stop still succeeds; the memory is freed in the background.
fn wait_released(vm: &Vm, pid: u32, t: &Timing) {
    if vm.state.distro == crate::android::NAME
        && !wait_until(Instant::now() + EXIT_WAIT, t.poll, || !proc::exiting(pid))
    {
        eprintln!("warning: QEMU (pid {pid}) is still releasing the guest's memory");
    }
}

/// Read the record again, under the stop lock: a stop and a restart may have run
/// since the caller loaded it.
fn reload(paths: &Paths, vm: &mut Vm) -> Result<()> {
    if let Some(fresh) = vm::load(paths, &vm.state.name)? {
        vm.state = fresh.state;
    }
    Ok(())
}

/// Stop the VM without asking the guest. QEMU is ended before the stop lock is
/// taken: a stop that is waiting for the guest holds it, and is then done too.
/// A VM started since is left alone, and `vm` is then that one.
pub fn force_stop(paths: &Paths, vm: &mut Vm, endpoint: &Endpoint, t: &Timing) -> Result<Stopped> {
    let started = Instant::now();
    let ended = vm.running_pid();
    if let Some(pid) = ended {
        eprintln!("Stopping {} by force...", vm.state.name);
        end_qemu(pid, endpoint, t)?;
        wait_released(vm, pid, t);
    }
    let (_lock, joined) = StopLock::acquire(&vm.dir, &vm.state.name, t.lock_wait, t.poll)?;
    reload(paths, vm)?;
    // The one that was ended is gone, so one that runs is a new one.
    if !vm.is_running() && has_leftovers(vm) {
        clean_up(paths, vm, endpoint, t)?;
    }
    Ok(Stopped {
        stopped: ended.is_some() || joined,
        forced: ended.is_some(),
        elapsed: started.elapsed(),
    })
}

/// Stop a VM that is about to be deleted. Another stop that is waiting for the
/// guest gets `graceful_wait` to finish, then QEMU is ended. As in `force_stop`,
/// a VM started since is left alone.
pub fn stop_for_removal(
    paths: &Paths,
    vm: &mut Vm,
    endpoint: &Endpoint,
    guest: &Guest,
    t: &Timing,
) -> Result<Stopped> {
    let pid = vm.state.pid;
    let lock = StopLock::acquire(&vm.dir, &vm.state.name, t.graceful_wait, t.poll);
    let Ok((_lock, joined)) = lock else {
        return force_stop(paths, vm, endpoint, t);
    };
    reload(paths, vm)?;
    if vm.is_running() && vm.state.pid != pid {
        return Ok(Stopped {
            stopped: joined,
            forced: false,
            elapsed: Duration::ZERO,
        });
    }
    stop_locked(paths, vm, endpoint, guest, t, joined)
}

/// Stop the VM within `t.budget` once it holds the stop lock, or later if the
/// guest is still shutting down. A VM that is not running is only tidied, and a
/// stop of the same VM already under way is waited for, not repeated.
pub fn stop_vm(
    paths: &Paths,
    vm: &mut Vm,
    endpoint: &Endpoint,
    guest: &Guest,
    t: &Timing,
) -> Result<Stopped> {
    let (_lock, joined) = StopLock::acquire(&vm.dir, &vm.state.name, t.lock_wait, t.poll)?;
    reload(paths, vm)?;
    stop_locked(paths, vm, endpoint, guest, t, joined)
}

/// The stop itself, with the lock held and the record fresh; `joined` says
/// whether another stop was waited for.
fn stop_locked(
    paths: &Paths,
    vm: &mut Vm,
    endpoint: &Endpoint,
    guest: &Guest,
    t: &Timing,
    joined: bool,
) -> Result<Stopped> {
    debug_assert!(t.worst_case() < t.budget);
    let started = Instant::now();

    let Some(pid) = vm.running_pid() else {
        if has_leftovers(vm) {
            clean_up(paths, vm, endpoint, t)?;
        }
        return Ok(Stopped {
            stopped: joined,
            forced: false,
            elapsed: started.elapsed(),
        });
    };

    eprintln!("Stopping {}...", vm.state.name);
    let forced_after = power_off(vm, pid, endpoint, guest, t)?;
    wait_released(vm, pid, t);
    clean_up(paths, vm, endpoint, t)?;
    if let Some(waited) = forced_after {
        eprintln!("{}", forced_message(waited));
    }
    Ok(Stopped {
        stopped: true,
        forced: forced_after.is_some(),
        elapsed: started.elapsed(),
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::testutil::{spawn_retrying, temp_dir, vm_state, write_script};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Short limits, in the same proportions as the real ones.
    fn quick() -> Timing {
        Timing {
            budget: Duration::from_secs(8),
            graceful_wait: Duration::from_millis(1500),
            shutdown_wait: Duration::from_secs(4),
            shutdown_check: Duration::from_millis(100),
            quit_wait: Duration::from_millis(500),
            term_wait: Duration::from_millis(500),
            kill_wait: Duration::from_secs(2),
            helper_wait: Duration::from_millis(500),
            lock_wait: Duration::from_secs(12),
            poll: Duration::from_millis(20),
        }
    }

    /// For tests that must finish well before the graceful wait, whatever the load.
    fn patient() -> Timing {
        Timing {
            graceful_wait: Duration::from_secs(10),
            shutdown_wait: Duration::from_secs(20),
            budget: Duration::from_secs(30),
            ..quick()
        }
    }

    struct Scratch {
        paths: Paths,
        root: PathBuf,
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn scratch(tag: &str) -> Scratch {
        let root = temp_dir(&format!("stop-{tag}"));
        std::fs::create_dir_all(root.join("vms")).unwrap();
        Scratch {
            paths: Paths::with_root(root.clone()),
            root,
        }
    }

    /// A VM record on disk, as the VM `name` with the given pids.
    fn vm_with(s: &Scratch, name: &str, pid: Option<u32>, fsd_pid: Option<u32>) -> Vm {
        let dir = s.paths.vm_dir(name);
        std::fs::create_dir_all(&dir).unwrap();
        let state = vm::VmState {
            pid,
            fsd_pid,
            started_at: pid.map(|_| 1),
            ..vm_state(name)
        };
        let vm = Vm { dir, state };
        vm.save().unwrap();
        vm
    }

    /// Run the script `body` as a process called `file`; it gets the scratch
    /// directory as `$D`.
    fn run_script(s: &Scratch, file: &str, body: &str) -> Child {
        let path = write_script(&s.root, file, body);
        spawn_retrying(
            Command::new(&path)
                .env("D", &s.root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
    }

    const EXITS_ON_POWEROFF: &str = r#"while [ ! -e "$D/poweroff" ]; do sleep 0.05; done"#;
    /// Never powers off by itself; SIGTERM (the default action) ends it.
    const NEVER_POWERS_OFF: &str = r#"while [ ! -e "$D/quit" ]; do sleep 0.05; done"#;
    /// Ignores SIGTERM like a wedged QEMU, and never powers off by itself.
    const IGNORES_TERM: &str = r#"trap '' TERM; while [ ! -e "$D/quit" ]; do sleep 0.05; done"#;
    /// A virtio-fs server that does not exit when QEMU does.
    const STAYS_UP: &str = r#"while :; do sleep 0.05; done"#;

    fn touch(s: &Scratch, file: &str) {
        std::fs::write(s.root.join(file), b"").unwrap();
    }

    fn no_request(_: &Vm, _: Duration) -> Result<()> {
        Ok(())
    }

    /// A guest request that counts itself in `asked`, then runs `then`.
    fn asking<'a>(
        asked: &'a AtomicUsize,
        then: impl Fn() + 'a,
    ) -> impl Fn(&Vm, Duration) -> Result<()> + 'a {
        move |_, _| {
            asked.fetch_add(1, Ordering::SeqCst);
            then();
            Ok(())
        }
    }

    /// A guest that takes `request` and is not shutting down.
    fn up(request: &dyn Fn(&Vm, Duration) -> Result<()>) -> Guest<'_> {
        Guest {
            request,
            shutting_down: &|_| false,
        }
    }

    /// `stop_vm` with no guest request.
    fn stop(s: &Scratch, vm: &mut Vm, endpoint: &Endpoint, t: &Timing) -> Stopped {
        stop_vm(&s.paths, vm, endpoint, &up(&no_request), t).unwrap()
    }

    /// A control channel that records each command and, for the ones that make
    /// a real QEMU exit, makes the fake one exit.
    fn fake_qmp(
        path: PathBuf,
        s_root: PathBuf,
        connections: usize,
    ) -> std::thread::JoinHandle<Vec<String>> {
        let listener = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..connections {
                let (stream, _) = listener.accept().unwrap();
                let mut r = BufReader::new(stream);
                r.get_mut()
                    .write_all(b"{\"QMP\": {\"version\": {}, \"capabilities\": []}}\n")
                    .unwrap();
                for i in 0..2 {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let cmd = v["execute"].as_str().unwrap().to_string();
                    if i == 1 {
                        match cmd.as_str() {
                            "quit" => std::fs::write(s_root.join("quit"), b"").unwrap(),
                            "system_powerdown" => {
                                std::fs::write(s_root.join("poweroff"), b"").unwrap()
                            }
                            _ => {}
                        }
                        seen.push(cmd);
                    }
                    r.get_mut().write_all(b"{\"return\": {}}\n").unwrap();
                }
            }
            seen
        })
    }

    fn qmp_path(tag: &str) -> PathBuf {
        PathBuf::from(format!(
            "/tmp/vmmbox-stop-{}-{tag}.sock",
            std::process::id()
        ))
    }

    #[test]
    fn the_budget_covers_every_step_with_room_to_spare() {
        assert_eq!(STOP_BUDGET, Duration::from_secs(30));
        assert_eq!(GRACEFUL_WAIT, Duration::from_secs(15));
        let t = Timing::STANDARD;
        assert!(t.graceful_wait < t.budget);
        // Every step at its limit still ends well inside the budget.
        assert!(
            t.worst_case() + Duration::from_secs(3) <= t.budget,
            "{:?}",
            t.worst_case()
        );
        assert!(t.term_wait >= Duration::from_secs(3));
        // ostree's own limit for a staged update, and the services before it.
        assert!(t.shutdown_wait >= Duration::from_secs(300 + 90));
        // A second stop waits for the first rather than starting its own.
        assert!(t.lock_wait > t.shutdown_wait + t.budget);
        assert!(quick().worst_case() < quick().budget);
    }

    #[test]
    fn the_forced_message_names_the_graceful_wait() {
        assert_eq!(
            forced_message(GRACEFUL_WAIT),
            "VM did not power off in 15 s, stopped it forcibly"
        );
    }

    #[test]
    fn a_guest_that_powers_off_in_time_is_not_forced() {
        let s = scratch("graceful");
        let mut qemu = run_script(&s, "qemu-fake", EXITS_ON_POWEROFF);
        let mut vm = vm_with(&s, "g", Some(qemu.id()), None);
        let asked = AtomicUsize::new(0);
        let request = asking(&asked, || {
            std::thread::sleep(Duration::from_millis(300));
            touch(&s, "poweroff");
        });
        let out = stop_vm(
            &s.paths,
            &mut vm,
            &Endpoint::Unavailable,
            &up(&request),
            &patient(),
        )
        .unwrap();
        assert!(out.stopped && !out.forced, "{out:?}");
        assert!(out.elapsed < patient().graceful_wait, "{:?}", out.elapsed);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        qemu.wait().unwrap();
        assert_eq!(vm.state.pid, None);
        // And the record on disk says so too.
        assert_eq!(vm::load(&s.paths, "g").unwrap().unwrap().state.pid, None);
    }

    #[test]
    fn the_waiting_message_says_how_long_and_how_to_stop_now() {
        let said = waiting_message("fedora", SHUTDOWN_WAIT);
        assert!(said.contains("up to 420 s"), "{said}");
        assert!(said.contains("`vmmbox stop --force fedora`"), "{said}");
    }

    #[test]
    fn a_guest_that_is_shutting_down_gets_longer() {
        let s = scratch("staged");
        let mut qemu = run_script(&s, "qemu-fake", EXITS_ON_POWEROFF);
        let mut vm = vm_with(&s, "st", Some(qemu.id()), None);
        let looks = AtomicUsize::new(0);
        let guest = Guest {
            request: &no_request,
            // Done some time after the graceful wait.
            shutting_down: &|_| {
                if looks.fetch_add(1, Ordering::SeqCst) == 3 {
                    touch(&s, "poweroff");
                }
                true
            },
        };
        let t = Timing {
            shutdown_wait: Duration::from_secs(60),
            ..quick()
        };
        let out = stop_vm(&s.paths, &mut vm, &Endpoint::Unavailable, &guest, &t).unwrap();
        assert!(out.stopped && !out.forced, "{out:?}");
        assert!(out.elapsed >= t.graceful_wait, "{:?}", out.elapsed);
        assert!(qemu.wait().unwrap().success());
    }

    #[test]
    fn a_shutdown_that_never_ends_is_stopped_by_force() {
        let s = scratch("endless");
        let mut qemu = run_script(&s, "qemu-fake", NEVER_POWERS_OFF);
        let mut vm = vm_with(&s, "en", Some(qemu.id()), None);
        let guest = Guest {
            request: &no_request,
            shutting_down: &|_| true,
        };
        let t = quick();
        let out = stop_vm(&s.paths, &mut vm, &Endpoint::Unavailable, &guest, &t).unwrap();
        assert!(out.forced, "{out:?}");
        assert!(out.elapsed >= t.shutdown_wait, "{:?}", out.elapsed);
        assert_eq!(qemu.wait().unwrap().signal(), Some(15));
    }

    #[test]
    fn a_guest_that_comes_back_up_gets_no_more_time() {
        let s = scratch("back");
        let mut qemu = run_script(&s, "qemu-fake", NEVER_POWERS_OFF);
        let mut vm = vm_with(&s, "bk", Some(qemu.id()), None);
        let looks = AtomicUsize::new(0);
        let guest = Guest {
            request: &no_request,
            shutting_down: &|_| looks.fetch_add(1, Ordering::SeqCst) < 2,
        };
        let t = Timing {
            shutdown_wait: Duration::from_secs(60),
            ..quick()
        };
        let out = stop_vm(&s.paths, &mut vm, &Endpoint::Unavailable, &guest, &t).unwrap();
        assert!(out.forced, "{out:?}");
        assert!(out.elapsed < t.shutdown_wait, "{:?}", out.elapsed);
        assert_eq!(looks.load(Ordering::SeqCst), 3);
        qemu.wait().unwrap();
    }

    #[test]
    fn a_forced_stop_asks_nothing_and_ends_one_that_is_waiting() {
        let s = scratch("force");
        let mut qemu = run_script(&s, "qemu-fake", NEVER_POWERS_OFF);
        let mut first = vm_with(&s, "f", Some(qemu.id()), None);
        let mut second = vm::load(&s.paths, "f").unwrap().unwrap();
        let t = patient();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let ep = Endpoint::Unavailable;
                stop_vm(&s.paths, &mut first, &ep, &up(&no_request), &t).unwrap()
            });
            std::thread::sleep(Duration::from_millis(300));
            let out = force_stop(&s.paths, &mut second, &Endpoint::Unavailable, &t).unwrap();
            assert!(out.stopped && out.forced, "{out:?}");
            assert!(out.elapsed < t.graceful_wait, "{:?}", out.elapsed);
            // Reaped here: until then it is a zombie, which counts as gone.
            assert_eq!(qemu.wait().unwrap().signal(), Some(15));
            assert!(!waiting.join().unwrap().forced);
        });
        assert_eq!(vm::load(&s.paths, "f").unwrap().unwrap().state.pid, None);
        // Nothing left to stop.
        let out = force_stop(&s.paths, &mut second, &Endpoint::Unavailable, &t).unwrap();
        assert!(!out.stopped && !out.forced, "{out:?}");
    }

    #[test]
    fn a_vm_started_since_is_left_alone() {
        let s = scratch("replaced");
        let asked = AtomicUsize::new(0);
        let request = asking(&asked, || {});
        let ep = Endpoint::Unavailable;
        let t = quick();
        let mut old = run_script(&s, "qemu-fake", NEVER_POWERS_OFF);
        let mut forced = vm_with(&s, "r", Some(old.id()), None);
        let mut removed = vm::load(&s.paths, "r").unwrap().unwrap();
        // Another stop and a restart, after both have read the record.
        let mut new = run_script(&s, "qemu-new", NEVER_POWERS_OFF);
        vm_with(&s, "r", Some(new.id()), None);

        let out = force_stop(&s.paths, &mut forced, &ep, &t).unwrap();
        assert!(out.stopped && out.forced, "{out:?}");
        assert_eq!(old.wait().unwrap().signal(), Some(15));
        let out = stop_for_removal(&s.paths, &mut removed, &ep, &up(&request), &t).unwrap();
        assert!(!out.forced, "{out:?}");

        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert!(proc::is_qemu(new.id()));
        // `rm -f` tells by this that it must not delete the VM.
        assert!(forced.is_running() && removed.is_running());
        let on_disk = vm::load(&s.paths, "r").unwrap().unwrap().state;
        assert_eq!(on_disk.pid, Some(new.id()));
        new.kill().unwrap();
        new.wait().unwrap();
    }

    #[test]
    fn a_removal_does_not_sit_out_a_long_shutdown() {
        let s = scratch("removal");
        let mut qemu = run_script(&s, "qemu-fake", NEVER_POWERS_OFF);
        let mut first = vm_with(&s, "rm", Some(qemu.id()), None);
        let mut second = vm::load(&s.paths, "rm").unwrap().unwrap();
        let ep = Endpoint::Unavailable;
        let t = Timing {
            shutdown_wait: Duration::from_secs(60),
            lock_wait: Duration::from_secs(90),
            ..quick()
        };
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let guest = Guest {
                    request: &no_request,
                    shutting_down: &|_| true,
                };
                stop_vm(&s.paths, &mut first, &ep, &guest, &t).unwrap()
            });
            std::thread::sleep(Duration::from_millis(300));
            let started = Instant::now();
            let out = stop_for_removal(&s.paths, &mut second, &ep, &up(&no_request), &t).unwrap();
            assert!(out.stopped && out.forced, "{out:?}");
            // The guest still gets its usual time, but no more.
            assert!(started.elapsed() >= t.graceful_wait);
            assert!(started.elapsed() < t.shutdown_wait);
            assert_eq!(qemu.wait().unwrap().signal(), Some(15));
            assert!(!waiting.join().unwrap().forced);
        });
        assert!(!second.is_running());
        assert_eq!(vm::load(&s.paths, "rm").unwrap().unwrap().state.pid, None);
    }

    #[test]
    fn a_slow_guest_is_stopped_by_force_inside_the_budget() {
        let s = scratch("slow");
        let mut qemu = run_script(&s, "qemu-fake", NEVER_POWERS_OFF);
        let mut vm = vm_with(&s, "slow", Some(qemu.id()), None);
        let t = quick();
        let out = stop(&s, &mut vm, &Endpoint::Unavailable, &t);
        assert!(out.stopped && out.forced, "{out:?}");
        // Not before the guest had its time, and not past the budget.
        assert!(out.elapsed >= t.graceful_wait, "{:?}", out.elapsed);
        assert!(out.elapsed < t.budget, "{:?}", out.elapsed);
        assert!(!proc::is_qemu(qemu.id()));
        // SIGTERM was enough: it was not killed.
        assert_eq!(qemu.wait().unwrap().signal(), Some(15));
        assert_eq!(vm.state.pid, None);
        assert_eq!(vm.state.started_at, None);
    }

    #[test]
    fn a_qemu_that_ignores_sigterm_is_killed() {
        let s = scratch("ignore");
        let mut qemu = run_script(&s, "qemu-fake", IGNORES_TERM);
        let mut vm = vm_with(&s, "ig", Some(qemu.id()), None);
        let t = quick();
        let out = stop(&s, &mut vm, &Endpoint::Unavailable, &t);
        assert!(out.forced, "{out:?}");
        // The graceful wait, then the SIGTERM wait, then SIGKILL.
        assert!(
            out.elapsed >= t.graceful_wait + t.term_wait,
            "{:?}",
            out.elapsed
        );
        assert!(out.elapsed < t.budget, "{:?}", out.elapsed);
        assert_eq!(qemu.wait().unwrap().signal(), Some(9));
        assert_eq!(vm.state.pid, None);
    }

    #[test]
    fn qmp_quit_is_tried_first_when_there_is_a_monitor() {
        let s = scratch("quit");
        let mut qemu = run_script(&s, "qemu-fake", NEVER_POWERS_OFF);
        let mut vm = vm_with(&s, "q", Some(qemu.id()), None);
        let sock = qmp_path("quit");
        let server = fake_qmp(sock.clone(), s.root.clone(), 1);
        let t = Timing {
            quit_wait: Duration::from_secs(5),
            budget: Duration::from_secs(20),
            ..quick()
        };
        let out = stop(&s, &mut vm, &Endpoint::Unix(sock.clone()), &t);
        assert!(out.forced, "{out:?}");
        assert_eq!(server.join().unwrap(), ["quit"]);
        // Gone by `quit`, not by a signal.
        assert!(qemu.wait().unwrap().signal().is_none());
        // The stale control socket is removed.
        assert!(!sock.exists());
    }

    #[test]
    fn a_stuck_monitor_does_not_delay_the_signals() {
        let s = scratch("deadmon");
        let mut qemu = run_script(&s, "qemu-fake", IGNORES_TERM);
        let mut vm = vm_with(&s, "dm", Some(qemu.id()), None);
        // A socket file nobody listens on: QMP fails at once.
        let sock = qmp_path("deadmon");
        let _ = std::fs::remove_file(&sock);
        std::fs::write(&sock, b"").unwrap();
        let t = Timing {
            quit_wait: Duration::from_secs(20),
            budget: Duration::from_secs(60),
            ..quick()
        };
        let out = stop(&s, &mut vm, &Endpoint::Unix(sock.clone()), &t);
        assert!(out.forced, "{out:?}");
        // No wait for a `quit` that was never delivered.
        assert!(out.elapsed < t.quit_wait, "{:?}", out.elapsed);
        qemu.wait().unwrap();
        assert!(!sock.exists());
    }

    #[test]
    fn a_monitor_that_never_answers_costs_at_most_the_quit_wait() {
        let s = scratch("hungmon");
        let mut qemu = run_script(&s, "qemu-fake", IGNORES_TERM);
        let mut vm = vm_with(&s, "hm", Some(qemu.id()), None);
        let sock = qmp_path("hungmon");
        let listener = UnixListener::bind(&sock).unwrap();
        let hold = std::thread::spawn(move || {
            let conn = listener.accept();
            std::thread::sleep(Duration::from_secs(4));
            drop(conn);
        });
        let t = quick();
        let out = stop(&s, &mut vm, &Endpoint::Unix(sock), &t);
        assert!(out.forced, "{out:?}");
        assert!(
            out.elapsed >= t.graceful_wait + t.quit_wait,
            "{:?}",
            out.elapsed
        );
        assert!(out.elapsed < t.budget, "{:?}", out.elapsed);
        assert_eq!(qemu.wait().unwrap().signal(), Some(9));
        hold.join().unwrap();
    }

    #[test]
    fn the_virtiofs_server_and_the_sockets_do_not_outlive_a_forced_stop() {
        let s = scratch("helper");
        let mut qemu = run_script(&s, "qemu-fake", IGNORES_TERM);
        let mut fsd = run_script(&s, "virtiofsd", STAYS_UP);
        let mut vm = vm_with(&s, "hlp", Some(qemu.id()), Some(fsd.id()));
        let vfs = fsd::socket_path(&s.paths, "hlp").unwrap();
        std::fs::write(&vfs, b"").unwrap();
        let out = stop(&s, &mut vm, &Endpoint::Unavailable, &quick());
        assert!(out.forced, "{out:?}");
        assert!(!fsd::is_running(fsd.id()));
        fsd.wait().unwrap();
        qemu.wait().unwrap();
        assert!(!vfs.exists());
        assert_eq!(vm.state.fsd_pid, None);
        let on_disk = vm::load(&s.paths, "hlp").unwrap().unwrap().state;
        assert_eq!((on_disk.pid, on_disk.fsd_pid), (None, None));
    }

    #[test]
    fn a_second_stop_joins_the_first_instead_of_starting_another() {
        let s = scratch("concurrent");
        let mut qemu = run_script(&s, "qemu-fake", EXITS_ON_POWEROFF);
        let pid = qemu.id();
        let asked = AtomicUsize::new(0);
        let request = asking(&asked, || {
            std::thread::sleep(Duration::from_millis(700));
            touch(&s, "poweroff");
        });
        let mut first = vm_with(&s, "c", Some(pid), None);
        let started = Instant::now();
        let t = quick();
        let (a, b) = std::thread::scope(|scope| {
            let first_run = scope.spawn(|| {
                stop_vm(
                    &s.paths,
                    &mut first,
                    &Endpoint::Unavailable,
                    &up(&request),
                    &t,
                )
                .unwrap()
            });
            std::thread::sleep(Duration::from_millis(250));
            let second_run = scope.spawn(|| {
                // Its own view, read before the first stop finished.
                let mut second = vm::load(&s.paths, "c").unwrap().unwrap();
                assert_eq!(second.state.pid, Some(pid));
                stop_vm(
                    &s.paths,
                    &mut second,
                    &Endpoint::Unavailable,
                    &up(&request),
                    &t,
                )
                .unwrap()
            });
            (first_run.join().unwrap(), second_run.join().unwrap())
        });
        assert!(a.stopped && !a.forced, "{a:?}");
        assert!(b.stopped && !b.forced, "{b:?}");
        assert_eq!(asked.load(Ordering::SeqCst), 1, "only one shutdown request");
        assert!(started.elapsed() < quick().budget);
        qemu.wait().unwrap();
    }

    #[test]
    fn a_stop_that_cannot_get_the_lock_gives_up_instead_of_hanging() {
        let s = scratch("locked");
        let vm = vm_with(&s, "l", None, None);
        let acquire = |wait_ms| {
            StopLock::acquire(
                &vm.dir,
                "l",
                Duration::from_millis(wait_ms),
                Duration::from_millis(20),
            )
        };
        let (_held, waited) = acquire(1000).unwrap();
        assert!(!waited);
        let started = Instant::now();
        let err = acquire(300)
            .err()
            .expect("must not get a lock that is held");
        assert!(format!("{err:#}").contains("another vmmbox"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn stopping_a_stopped_vm_is_quick_and_asks_nothing() {
        let s = scratch("idle");
        let mut vm = vm_with(&s, "idle", None, None);
        let asked = AtomicUsize::new(0);
        let request = asking(&asked, || {});
        for round in 0..2 {
            let out = stop_vm(
                &s.paths,
                &mut vm,
                &Endpoint::Unavailable,
                &up(&request),
                &patient(),
            )
            .unwrap();
            // A fork in another test can hold the first round's lock a moment after it
            // was released, which makes the second round count as having waited.
            assert!(!out.forced && (round > 0 || !out.stopped), "{out:?}");
            assert!(out.elapsed < patient().graceful_wait, "{:?}", out.elapsed);
        }
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_dead_qemu_is_tidied_without_waiting() {
        let s = scratch("dead");
        // QEMU that exited at once (and has been reaped, so its pid is stale),
        // with a server still running that nobody ended.
        let mut qemu = run_script(&s, "qemu-fake", "exit 0");
        let pid = qemu.id();
        qemu.wait().unwrap();
        let mut fsd = run_script(&s, "virtiofsd", STAYS_UP);
        let mut vm = vm_with(&s, "dead", Some(pid), Some(fsd.id()));
        let sock = qmp_path("dead");
        let console = sock.with_extension("tty");
        std::fs::write(&sock, b"").unwrap();
        std::fs::write(&console, b"").unwrap();
        let asked = AtomicUsize::new(0);
        let request = asking(&asked, || {});
        let out = stop_vm(
            &s.paths,
            &mut vm,
            &Endpoint::Unix(sock.clone()),
            &up(&request),
            &quick(),
        )
        .unwrap();
        assert!(!out.stopped && !out.forced, "{out:?}");
        // No graceful wait: only the helper's short grace.
        assert!(out.elapsed < patient().graceful_wait, "{:?}", out.elapsed);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert!(!fsd::is_running(fsd.id()));
        fsd.wait().unwrap();
        assert!(!sock.exists() && !console.exists());
        assert_eq!(vm.state.pid, None);
        assert_eq!(vm.state.fsd_pid, None);
    }

    #[test]
    fn a_process_that_has_exited_but_is_not_reaped_does_not_count_as_running() {
        let s = scratch("zombie");
        let mut qemu = run_script(&s, "qemu-fake", EXITS_ON_POWEROFF);
        assert!(proc::is_qemu(qemu.id()));
        touch(&s, "poweroff");
        // Exited, still in the process table until waited for.
        assert!(wait_gone(
            qemu.id(),
            Instant::now() + Duration::from_secs(60),
            POLL
        ));
        qemu.wait().unwrap();
    }

    #[test]
    fn a_boot_after_a_crash_starts_from_a_clean_slate() {
        let s = scratch("leftovers");
        let mut fsd = run_script(&s, "virtiofsd", STAYS_UP);
        let mut vm = vm_with(&s, "lo", Some(u32::MAX - 1), Some(fsd.id()));
        clear_leftovers(&s.paths, &mut vm).unwrap();
        assert!(!fsd::is_running(fsd.id()));
        fsd.wait().unwrap();
        assert_eq!((vm.state.pid, vm.state.fsd_pid), (None, None));
        // A VM with nothing recorded is left alone.
        clear_leftovers(&s.paths, &mut vm).unwrap();
    }

    #[test]
    fn waiting_for_a_stop_that_is_not_there_returns_at_once() {
        let s = scratch("nowait");
        let vm = vm_with(&s, "nw", None, None);
        assert!(!wait_for_stop(&vm.dir, "nw", &quick()).unwrap());
        assert!(!wait_for_stop(&s.root.join("vms/missing"), "x", &quick()).unwrap());
    }
}
