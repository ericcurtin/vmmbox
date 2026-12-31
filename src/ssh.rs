//! SSH access to guests, using the system OpenSSH client.
//!
//! Guests are reached through QEMU's user-mode port forward on 127.0.0.1 with a
//! per-VM ed25519 key. A real `ssh` gives a proper terminal (resizing, job
//! control, signals) on every host OS for free.

use crate::vm::Vm;
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Where to look for ssh tools, best first. On Windows that is the system's own
/// OpenSSH, which vmmbox's arguments are written for, before `PATH`: Git for
/// Windows' MSYS ssh, often ahead of it there, mis-parses them.
fn tool_dirs(windows: bool, path: Option<OsString>, system_root: Option<OsString>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if windows {
        // The optional "OpenSSH Client" feature installs here.
        let root = system_root.unwrap_or_else(|| r"C:\Windows".into());
        dirs.push(PathBuf::from(root).join("System32").join("OpenSSH"));
    }
    if let Some(path) = path {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs
}

fn find_tool(name: &str) -> Result<PathBuf> {
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let dirs = tool_dirs(
        cfg!(windows),
        std::env::var_os("PATH"),
        std::env::var_os("SystemRoot"),
    );
    dirs.iter()
        .map(|d| d.join(&file))
        .find(|p| p.is_file())
        .with_context(|| {
            format!(
                "{name} not found. vmmbox needs the OpenSSH client{}",
                if cfg!(windows) {
                    " (Settings > Optional features > OpenSSH Client)"
                } else {
                    ""
                }
            )
        })
}

/// Create the VM's keypair in `dir` and return the public key line.
pub fn generate_keypair(dir: &Path) -> Result<String> {
    let keygen = find_tool("ssh-keygen")?;
    let key = dir.join("id_ed25519");
    let out = Command::new(keygen)
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "vmmbox", "-f"])
        .arg(&key)
        .stdin(Stdio::null())
        .output()
        .context("running ssh-keygen")?;
    if !out.status.success() {
        bail!(
            "ssh-keygen failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let public = std::fs::read_to_string(dir.join("id_ed25519.pub"))?;
    Ok(public.trim().to_string())
}

/// How often a forwarded port that has not answered yet is looked at again.
pub const PORT_POLL: Duration = Duration::from_millis(20);
/// Wait between logins once sshd has answered but not let us in yet.
pub const LOGIN_RETRY: Duration = Duration::from_millis(500);
/// The same just after sshd's first answer: it is up a moment before pam_nologin
/// lets anybody in.
const LOGIN_RETRY_EARLY: Duration = Duration::from_millis(100);
const LOGIN_RETRY_EARLY_FOR: Duration = Duration::from_secs(5);

/// The wait before the next login, `up_for` after sshd first answered. Only an
/// `exempt` VM gets the short one: four refused logins in a row make any other
/// sshd 9.8+ shut us out for a while (PerSourcePenalties).
pub fn login_retry(exempt: bool, up_for: Duration) -> Duration {
    if exempt && up_for < LOGIN_RETRY_EARLY_FOR {
        LOGIN_RETRY_EARLY
    } else {
        LOGIN_RETRY
    }
}

/// How long an unanswered connection is kept, early in the boot and later.
const RECYCLE_AFTER: Duration = Duration::from_millis(500);
const RECYCLE_LATER_AFTER: Duration = Duration::from_secs(2);
const RECYCLE_LATER_FROM: Duration = Duration::from_secs(30);

/// Watches the forwarded `port` for the guest's sshd banner, without starting
/// a process. QEMU listens from the start, so only the banner proves sshd is up.
///
/// A connection made before the guest is reachable is not refused: QEMU holds
/// it (and a descriptor) for minutes and answers only when it retries seconds
/// later. So an unanswered connection is replaced every 0.5 s (2 s after 30 s).
/// A guest that is up but has no sshd yet refuses at once, and the next look
/// reconnects.
pub struct BannerWatch {
    port: u16,
    conn: Option<(std::net::TcpStream, Instant)>,
    seen: Vec<u8>,
    began: Instant,
}

impl BannerWatch {
    pub fn new(port: u16) -> Self {
        Self {
            port,
            conn: None,
            seen: Vec::new(),
            began: Instant::now(),
        }
    }

    /// How long an unanswered connection is kept, `up_for` into the start.
    fn recycle_after(up_for: Duration) -> Duration {
        if up_for >= RECYCLE_LATER_FROM {
            RECYCLE_LATER_AFTER
        } else {
            RECYCLE_AFTER
        }
    }

    /// Whether sshd has greeted on the connection, opening one if there is
    /// none (or the one there has waited long enough).
    pub fn ready(&mut self) -> bool {
        use std::net::{SocketAddr, TcpStream};
        let keep = Self::recycle_after(self.began.elapsed());
        let (mut conn, since) = match self.conn.take() {
            Some((c, since)) if since.elapsed() < keep => (c, since),
            _ => {
                let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
                let Ok(c) = TcpStream::connect_timeout(&addr, Duration::from_millis(200)) else {
                    return false;
                };
                if c.set_nonblocking(true).is_err() {
                    return false;
                }
                self.seen.clear();
                (c, Instant::now())
            }
        };
        let mut buf = [0u8; 16];
        match conn.read(&mut buf) {
            Ok(0) => false,
            Ok(n) => {
                self.seen.extend_from_slice(&buf[..n]);
                if self.seen.len() < 4 {
                    self.conn = Some((conn, since));
                    false
                } else {
                    self.seen.starts_with(b"SSH-")
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                self.conn = Some((conn, since));
                false
            }
            Err(_) => false,
        }
    }
}

/// Whether sshd on the forwarded `port` greets within `limit`.
pub fn greets(port: u16, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    let mut watch = BannerWatch::new(port);
    loop {
        if watch.ready() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(PORT_POLL);
    }
}

/// With no banner by now, try a login anyway, seldom: a login that times out
/// can leave a connection that counts against us in sshd, so there is never
/// more than one (the connect timeout is shorter than the interval).
const BLIND_LOGIN_AFTER: Duration = Duration::from_secs(30);
const BLIND_LOGIN_EVERY: Duration = Duration::from_secs(10);

/// What the readiness loop does next.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    /// Try a login now.
    Login,
    /// Look at the port again after [`PORT_POLL`].
    Wait,
}

/// Decide from what the port shows: `banner` says sshd answered just now,
/// `up_for` is how long the VM has been starting, `since_blind` how long ago a
/// login was last tried without a banner.
pub fn next_step(banner: bool, up_for: Duration, since_blind: Option<Duration>) -> Next {
    let blind = up_for >= BLIND_LOGIN_AFTER && since_blind.is_none_or(|t| t >= BLIND_LOGIN_EVERY);
    if banner || blind {
        Next::Login
    } else {
        Next::Wait
    }
}

pub struct Ssh {
    ssh: PathBuf,
    key: PathBuf,
    known_hosts: PathBuf,
    port: u16,
    user: String,
}

impl Ssh {
    /// Fail early, with an actionable message, if the OpenSSH client is missing.
    pub fn require_client() -> Result<()> {
        find_tool("ssh")?;
        find_tool("ssh-keygen")?;
        Ok(())
    }

    pub fn for_vm(vm: &Vm) -> Result<Self> {
        Ok(Self {
            ssh: find_tool("ssh")?,
            key: vm.key(),
            known_hosts: vm.known_hosts(),
            port: vm.state.ssh_port,
            user: vm.state.user.clone(),
        })
    }

    /// The ssh options that precede the destination: our private key and known
    /// hosts, no user config, and the forwarded port.
    pub fn args(&self) -> Vec<OsString> {
        // ssh splits `-o` values on whitespace, so quote the path. Forward
        // slashes keep Windows paths free of escape sequences.
        let known_hosts = self.known_hosts.to_string_lossy().replace('\\', "/");
        // `-F`: ignore the user's own ssh config.
        let mut a: Vec<OsString> = ["-F", NULL_DEVICE, "-i"].map(OsString::from).to_vec();
        a.push(self.key.clone().into_os_string());
        a.extend(
            [
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "PreferredAuthentications=publickey",
                "-o",
                "PasswordAuthentication=no",
                // Lookups that only slow the handshake of a forwarded localhost port.
                "-o",
                "GSSAPIAuthentication=no",
                "-o",
                "CheckHostIP=no",
                "-o",
                "VerifyHostKeyDNS=no",
                "-o",
                "ControlMaster=no",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "-o",
                "LogLevel=ERROR",
                "-o",
                "ServerAliveInterval=30",
            ]
            .map(OsString::from),
        );
        a.push("-o".into());
        a.push(format!("UserKnownHostsFile=\"{known_hosts}\"").into());
        a.push("-p".into());
        a.push(self.port.to_string().into());
        a
    }

    /// An `ssh` command with our options applied; the caller adds the rest.
    pub fn command(&self) -> Command {
        let mut c = Command::new(&self.ssh);
        c.args(self.args());
        c
    }

    pub fn target(&self) -> String {
        format!("{}@127.0.0.1", self.user)
    }

    /// Whether the guest accepts our key right now.
    pub fn probe(&self) -> bool {
        self.probe_detail().is_ok()
    }

    /// Like `probe`, but says what ssh complained about if the guest does not
    /// accept us, for the error shown when a VM never becomes reachable.
    pub fn probe_detail(&self) -> std::result::Result<(), String> {
        match self.run_capped("true", 5, Duration::from_secs(20)) {
            Ok((0, _)) => Ok(()),
            Ok((_, said)) if !said.is_empty() => Err(said),
            Ok((code, _)) => Err(format!("ssh exited with status {code}")),
            Err(e) => Err(format!("{e:#}")),
        }
    }

    /// Log in once running `remote` (which must not block) and return its exit
    /// code. `Err` says what ssh complained about.
    pub fn probe_command(&self, remote: &str) -> std::result::Result<i32, String> {
        match self.run_capped(remote, 5, Duration::from_secs(20)) {
            Ok((255, said)) if !said.is_empty() => Err(said),
            Ok((255, _)) => Err("ssh exited with status 255".to_string()),
            Ok((code, _)) => Ok(code),
            Err(e) => Err(format!("{e:#}")),
        }
    }

    /// Run a non-interactive command and return its exit code.
    pub fn run_quiet(&self, remote: &str) -> Result<i32> {
        let status = self
            .command()
            .args(["-o", "BatchMode=yes"])
            .arg(self.target())
            .arg(remote)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("running ssh")?;
        Ok(exit_code(status))
    }

    /// Ask the guest to power itself off: how a VM with no QEMU control channel
    /// (Windows) is stopped. `--no-block` makes systemd answer at once, so a
    /// request that was accepted is an exit status of 0.
    pub fn power_off(&self, limit: Duration) -> Result<()> {
        let (code, said) = self.run_capped("sudo -n systemctl poweroff --no-block", 10, limit)?;
        let detail = if said.is_empty() {
            String::new()
        } else {
            format!(": {said}")
        };
        match code {
            0 => Ok(()),
            // The guest can be gone before the answer to the request is.
            255 if said.contains("closed by remote host") => Ok(()),
            255 => bail!("could not reach the guest over SSH{detail}"),
            _ => {
                bail!("the guest did not accept the power-off request (exit status {code}){detail}")
            }
        }
    }

    /// Run `remote` without a terminal and return its exit code and stderr,
    /// killing ssh if it takes longer than `limit`.
    fn run_capped(
        &self,
        remote: &str,
        connect_timeout: u32,
        limit: Duration,
    ) -> Result<(i32, String)> {
        self.run_capped_via(remote, connect_timeout, limit, cfg!(windows))
    }

    /// `run_capped`, with the client's stderr going through a file if `spooled`.
    fn run_capped_via(
        &self,
        remote: &str,
        connect_timeout: u32,
        limit: Duration,
        spooled: bool,
    ) -> Result<(i32, String)> {
        let mut spool = Spool::new(&self.dir(), "err", spooled)?;
        let mut child = self
            .command()
            .args(["-o", "BatchMode=yes", "-o"])
            .arg(format!("ConnectTimeout={connect_timeout}"))
            .arg(self.target())
            .arg(remote)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(spool.stdio())
            .spawn()
            .context("running ssh")?;
        let deadline = Instant::now() + limit;
        // Poll fast at first so a quick ssh is not slowed, then back off.
        let mut pause = Duration::from_millis(1);
        let status = loop {
            if let Some(status) = child.try_wait().context("waiting for ssh")? {
                break status;
            }
            let full = spool.check_size();
            if full.is_err() || Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                full.context("ssh wrote too much")?;
                bail!("timed out waiting for ssh");
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(20));
        };
        // A remote command's status is ssh's own, so a signal is a local kill.
        if let Some(sig) = local_signal(status) {
            bail!("ssh was terminated by signal {sig}");
        }
        // ssh may have written past the limit and exited between two polls.
        spool.check_size().context("ssh wrote too much")?;
        // ssh has exited, so all it wrote is there already.
        let mut said = spool.rest();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut said);
        }
        Ok((exit_code(status), said.trim().to_string()))
    }

    /// Run `remote` and return its exit code; its output reaches our stdout and
    /// stderr as it arrives.
    pub fn run_interactive(&self, remote: &str, tty: bool) -> Result<i32> {
        let mut c = self.command();
        if tty {
            c.arg("-t");
        }
        c.arg(self.target()).arg(remote);
        // Windows: a client writing to a pipe never exits, so pipes are relayed
        // through a file; terminals, files and NUL are inherited.
        let relay = cfg!(windows) && !tty;
        self.run_relayed(
            c,
            (relay && is_pipe(&std::io::stdout())).then(|| Box::new(std::io::stdout()) as Dest),
            (relay && is_pipe(&std::io::stderr())).then(|| Box::new(std::io::stderr()) as Dest),
        )
    }

    /// Runs `c`, relaying its stdout and stderr to `out` and `err` through files;
    /// a stream with no writer is left alone.
    fn run_relayed(&self, mut c: Command, out: Option<Dest>, err: Option<Dest>) -> Result<i32> {
        if out.is_none() && err.is_none() {
            return Ok(exit_code(c.status().context("running ssh")?));
        }
        let mut out_spool = Spool::new(&self.dir(), "out", out.is_some())?.with_pump(out);
        let mut err_spool = Spool::new(&self.dir(), "err", err.is_some())?.with_pump(err);
        if out_spool.active() {
            c.stdout(out_spool.stdio());
        }
        if err_spool.active() {
            c.stderr(err_spool.stdio());
        }
        let mut child = c.spawn().context("running ssh")?;
        let mut pause = Duration::from_millis(1);
        let status = loop {
            if let Err(e) = relay_both(&mut out_spool, &mut err_spool) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e).context("relaying ssh output");
            }
            if let Some(status) = child.try_wait().context("waiting for ssh")? {
                break status;
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(20));
        };
        while !relay_both(&mut out_spool, &mut err_spool).context("relaying ssh output")? {
            std::thread::sleep(Duration::from_millis(1));
        }
        out_spool.finish().context("relaying ssh output")?;
        err_spool.finish().context("relaying ssh output")?;
        Ok(exit_code(status))
    }

    /// A directory of ours for the files that carry the client's output.
    fn dir(&self) -> PathBuf {
        self.key
            .parent()
            .map_or_else(std::env::temp_dir, Path::to_path_buf)
    }
}

#[cfg(windows)]
fn is_pipe(h: &impl std::os::windows::io::AsRawHandle) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
    // SAFETY: the handle is valid for the borrow.
    unsafe { GetFileType(h.as_raw_handle()) == FILE_TYPE_PIPE }
}

#[cfg(not(windows))]
fn is_pipe<T>(_: &T) -> bool {
    false
}

/// Relays both streams; true once neither has anything left to take.
fn relay_both(out: &mut Spool, err: &mut Spool) -> std::io::Result<bool> {
    let out_drained = out.relay()?;
    let err_drained = err.relay()?;
    Ok(out_drained && err_drained)
}

type Dest = Box<dyn Write + Send>;

/// Writes relayed output on its own thread, so a stalled reader cannot block us.
struct Pump {
    tx: Option<mpsc::Sender<Vec<u8>>>,
    done: Arc<AtomicU64>,
    thread: Option<JoinHandle<std::io::Result<()>>>,
}

impl Pump {
    fn new(mut to: Dest) -> Self {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let done = Arc::new(AtomicU64::new(0));
        let count = done.clone();
        let thread = std::thread::spawn(move || {
            for chunk in rx {
                to.write_all(&chunk)?;
                to.flush()?;
                count.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
            Ok(())
        });
        Self {
            tx: Some(tx),
            done,
            thread: Some(thread),
        }
    }

    /// Bytes the destination has taken.
    fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    /// Why the writer stopped.
    fn failure(&mut self) -> std::io::Error {
        self.finish()
            .err()
            .unwrap_or_else(|| std::io::ErrorKind::BrokenPipe.into())
    }

    /// Fails once the writer has stopped, though more may still be sent.
    fn check(&mut self) -> std::io::Result<()> {
        if self.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            return Err(self.failure());
        }
        Ok(())
    }

    fn send(&mut self, chunk: Vec<u8>) -> std::io::Result<()> {
        if self.tx.as_ref().is_some_and(|tx| tx.send(chunk).is_ok()) {
            return Ok(());
        }
        Err(self.failure())
    }

    /// Waits for everything sent to be written.
    fn finish(&mut self) -> std::io::Result<()> {
        self.tx = None;
        self.thread.take().map_or(Ok(()), |t| {
            t.join()
                .unwrap_or_else(|_| Err(std::io::Error::other("output writer panicked")))
        })
    }
}

/// A file standing in for a pipe to the client's output. OpenSSH for Windows
/// never exits after writing to a pipe, so whoever waits for the pipe to close
/// would wait for ever. An inactive spool leaves the stream as it was.
struct Spool {
    path: PathBuf,
    active: bool,
    writer: Option<File>,
    reader: Option<File>,
    /// Our handle on the file the client writes, to free what has been relayed.
    trim: Option<File>,
    pump: Option<Pump>,
    /// Whether the volume can give space back; if not, the file only grows.
    sparse: bool,
    sent: u64,
    freed: u64,
}

/// Most output that may wait for its reader, and relayed output kept before its space is freed.
const SPOOL_KEEP: u64 = 1 << 20;

/// The most disk the spool may hold; past it the command is stopped.
const SPOOL_MAX: u64 = 256 << 20;

impl Spool {
    fn new(dir: &Path, tag: &str, active: bool) -> Result<Self> {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("ssh-{}-{n}-{tag}.tmp", std::process::id()));
        let (mut writer, mut reader, mut trim) = (None, None, None);
        let mut sparse = false;
        if active {
            let file =
                File::create(&path).with_context(|| format!("creating {}", path.display()))?;
            // exFAT and FAT32 have no sparse files.
            sparse = mark_sparse(&file).is_ok();
            trim = Some(file.try_clone().context("duplicating the spool handle")?);
            writer = Some(file);
            reader =
                Some(File::open(&path).with_context(|| format!("opening {}", path.display()))?);
        }
        Ok(Self {
            path,
            active,
            writer,
            reader,
            trim,
            pump: None,
            sparse,
            sent: 0,
            freed: 0,
        })
    }

    /// Relays what the client writes to `to`, if there is one.
    fn with_pump(mut self, to: Option<Dest>) -> Self {
        self.pump = to.map(Pump::new);
        self
    }

    fn active(&self) -> bool {
        self.active
    }

    /// Where the client writes, when active: the file.
    fn stdio(&mut self) -> Stdio {
        self.writer.take().map_or_else(Stdio::piped, Stdio::from)
    }

    /// Hands on what was written since the last call, as far as the reader
    /// keeps up. True once the file is read to its end.
    fn relay(&mut self) -> std::io::Result<bool> {
        let (Some(r), Some(pump)) = (self.reader.as_mut(), self.pump.as_mut()) else {
            return Ok(true);
        };
        let mut buf = [0; 64 * 1024];
        let mut drained = false;
        pump.check()?;
        while self.sent - pump.done() < SPOOL_KEEP {
            let n = r.read(&mut buf)?;
            if n == 0 {
                drained = true;
                break;
            }
            pump.send(buf[..n].to_vec())?;
            self.sent += n as u64;
        }
        if let Some(t) = &self.trim {
            let done = pump.done();
            if self.sparse && done - self.freed >= SPOOL_KEEP {
                if free_range(t, done).is_ok() {
                    self.freed = done;
                } else {
                    self.sparse = false;
                }
            }
        }
        self.check_size()?;
        Ok(drained)
    }

    /// Fails once more than `SPOOL_MAX` is held.
    fn check_size(&self) -> std::io::Result<()> {
        match &self.trim {
            Some(t) if t.metadata()?.len() - self.freed > SPOOL_MAX => {
                Err(std::io::Error::other("the output spool is full"))
            }
            _ => Ok(()),
        }
    }

    /// Waits for the reader to take everything.
    fn finish(&mut self) -> std::io::Result<()> {
        self.pump.take().map_or(Ok(()), |mut p| p.finish())
    }

    /// Everything not yet taken, as text.
    fn rest(&mut self) -> String {
        let mut text = Vec::new();
        if let Some(r) = self.reader.as_mut() {
            let _ = r.read_to_end(&mut text);
        }
        String::from_utf8_lossy(&text).into_owned()
    }
}

#[cfg(windows)]
fn ioctl(f: &File, code: u32, input: *const std::ffi::c_void, len: usize) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let mut got = 0;
    // SAFETY: the handle is valid for the borrow and `input` points at `len` bytes.
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            code,
            input,
            len as u32,
            std::ptr::null_mut(),
            0,
            &mut got,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Lets `free_range` give back disk space.
#[cfg(windows)]
fn mark_sparse(f: &File) -> std::io::Result<()> {
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    ioctl(f, FSCTL_SET_SPARSE, std::ptr::null(), 0)
}

/// Gives back the disk space of the first `end` bytes, which keep reading as zeros.
#[cfg(windows)]
fn free_range(f: &File, end: u64) -> std::io::Result<()> {
    use windows_sys::Win32::System::Ioctl::{FILE_ZERO_DATA_INFORMATION, FSCTL_SET_ZERO_DATA};
    let range = FILE_ZERO_DATA_INFORMATION {
        FileOffset: 0,
        BeyondFinalZero: end as i64,
    };
    ioctl(
        f,
        FSCTL_SET_ZERO_DATA,
        (&raw const range).cast(),
        size_of::<FILE_ZERO_DATA_INFORMATION>(),
    )
}

// Only Windows spools a pipe.
#[cfg(not(windows))]
fn mark_sparse(_: &File) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
fn free_range(_: &File, _: u64) -> std::io::Result<()> {
    Ok(())
}

impl Drop for Spool {
    fn drop(&mut self) {
        if self.active {
            drop(self.reader.take());
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The signal that ended `status`, if one did.
fn local_signal(status: std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

pub fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    // OpenSSH for Windows exits with -1 where others exit with 255.
    match status.code() {
        Some(-1) | None => 255,
        Some(code) => code,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// An `Ssh` whose "ssh" is the shell script `body`, which gets ssh's real
    /// arguments, so what vmmbox runs on the guest can be checked.
    fn fake(tag: &str, body: &str) -> (Ssh, PathBuf) {
        let dir = std::env::temp_dir().join(format!("vmmbox-ssh-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = crate::testutil::write_ready_script(&dir, "ssh", body);
        let ssh = Ssh {
            ssh: script,
            key: dir.join("key"),
            known_hosts: dir.join("known_hosts"),
            port: 2222,
            user: "me".into(),
        };
        (ssh, dir)
    }

    /// Call `f` until it is true, for as long as a loaded machine may need.
    fn eventually(mut f: impl FnMut() -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(30);
        while Instant::now() < until {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn the_banner_is_what_says_the_server_is_up() {
        use std::io::Write;
        use std::net::TcpListener;
        // A listener that accepts and says nothing (QEMU before the guest's
        // sshd is up): one connection is kept, not one per look.
        let quiet = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = quiet.local_addr().unwrap().port();
        let mut w = BannerWatch::new(port);
        for _ in 0..20 {
            assert!(!w.ready());
        }
        let (mut first, _) = quiet.accept().unwrap();
        quiet.set_nonblocking(true).unwrap();
        assert!(quiet.accept().is_err(), "a second connection was opened");
        // The greeting arrives in pieces, as it may over the forward.
        first.write_all(b"SS").unwrap();
        for _ in 0..10 {
            assert!(!w.ready());
        }
        first.write_all(b"H-2.0-OpenSSH_9.9\r\n").unwrap();
        assert!(eventually(|| w.ready()));
    }

    #[test]
    fn an_unanswered_connection_is_replaced_and_a_refused_one_at_once() {
        use std::io::Write;
        use std::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let mut w = BannerWatch::new(port);
        assert!(!w.ready());
        let (_waiting, _) = l.accept().unwrap();
        // Nothing answers it: after its time it is replaced by a new one.
        std::thread::sleep(RECYCLE_AFTER + Duration::from_millis(50));
        assert!(!w.ready());
        let (second, _) = l.accept().unwrap();
        // The guest hangs up on this one (a closed port): the next look that
        // sees it opens another, with no wait.
        drop(second);
        l.set_nonblocking(true).unwrap();
        let mut third = None;
        assert!(eventually(|| {
            assert!(!w.ready());
            third = l.accept().ok();
            third.is_some()
        }));
        third.unwrap().0.write_all(b"SSH-2.0-test\r\n").unwrap();
        assert!(eventually(|| w.ready()));
    }

    #[test]
    fn a_stranger_is_not_taken_for_sshd_and_a_closed_port_is_not_ready() {
        use std::io::Write;
        use std::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let mut w = BannerWatch::new(port);
        assert!(!w.ready());
        let (mut c, _) = l.accept().unwrap();
        c.write_all(b"HTTP/1.1 400\r\n").unwrap();
        // Once it has been read and turned down, the next look connects afresh.
        l.set_nonblocking(true).unwrap();
        assert!(eventually(|| {
            assert!(!w.ready());
            l.accept().is_ok()
        }));
        // Nothing listening at all.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        assert!(!BannerWatch::new(port).ready());
    }

    #[test]
    fn the_time_an_unanswered_connection_is_kept_grows_with_the_boot() {
        assert_eq!(BannerWatch::recycle_after(Duration::ZERO), RECYCLE_AFTER);
        assert_eq!(
            BannerWatch::recycle_after(Duration::from_secs(29)),
            RECYCLE_AFTER
        );
        assert_eq!(
            BannerWatch::recycle_after(Duration::from_secs(30)),
            RECYCLE_LATER_AFTER
        );
    }

    #[test]
    fn the_loop_waits_for_the_banner_and_logs_in_blind_only_late() {
        let s = Duration::from_secs;
        // Quiet port early on: keep looking, no login.
        assert_eq!(next_step(false, s(0), None), Next::Wait);
        assert_eq!(next_step(false, s(29), None), Next::Wait);
        // The banner is the cue, at any time.
        assert_eq!(
            next_step(true, Duration::from_millis(300), None),
            Next::Login
        );
        assert_eq!(next_step(true, s(100), Some(s(0))), Next::Login);
        // Much later with nothing seen: one login now, then one every 10 s.
        assert_eq!(next_step(false, s(30), None), Next::Login);
        assert_eq!(next_step(false, s(35), Some(s(5))), Next::Wait);
        assert_eq!(next_step(false, s(40), Some(s(10))), Next::Login);
        // The poll is tight and the login retry is not.
        assert!(PORT_POLL <= Duration::from_millis(20) && LOGIN_RETRY > PORT_POLL);
    }

    #[test]
    fn logins_are_retried_fast_only_at_first_and_only_where_sshd_exempts_us() {
        let ms = Duration::from_millis;
        assert_eq!(login_retry(true, ms(0)), ms(100));
        assert_eq!(login_retry(true, ms(4900)), ms(100));
        assert_eq!(login_retry(true, ms(5000)), ms(500));
        assert_eq!(login_retry(false, ms(0)), ms(500));
    }

    #[test]
    fn only_a_server_that_greets_counts_as_up() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Accepted by the kernel, but silent: QEMU with no sshd behind it.
        assert!(!greets(port, Duration::from_millis(100)));
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let _ = conn.write_all(b"SSH-2.0-x\r\n");
            }
        });
        assert!(greets(port, Duration::from_secs(30)));
    }

    #[test]
    fn the_handshake_options_skip_lookups() {
        let (ssh, dir) = fake("opts", "true");
        let args: Vec<String> = ssh
            .args()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for o in [
            "GSSAPIAuthentication=no",
            "PreferredAuthentications=publickey",
            "PasswordAuthentication=no",
            "StrictHostKeyChecking=accept-new",
            "CheckHostIP=no",
            "VerifyHostKeyDNS=no",
            "ControlMaster=no",
        ] {
            assert!(
                args.windows(2).any(|w| w[0] == "-o" && w[1] == o),
                "-o {o} in {args:?}"
            );
        }
        // Security is not traded for speed: no checking turned off, and the
        // ciphers and key exchange are the defaults.
        assert!(!args.iter().any(|a| {
            a.contains("StrictHostKeyChecking=no")
                || a.starts_with("Ciphers")
                || a.starts_with("KexAlgorithms")
        }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn windows_prefers_its_own_openssh_over_one_on_the_path() {
        let path = Some(std::env::join_paths(["/git/usr/bin", "/other"]).unwrap());
        let dirs = tool_dirs(true, path.clone(), Some(r"D:\Win".into()));
        assert_eq!(
            dirs[0],
            PathBuf::from(r"D:\Win").join("System32").join("OpenSSH")
        );
        assert_eq!(
            &dirs[1..],
            [PathBuf::from("/git/usr/bin"), PathBuf::from("/other")]
        );
        // Without SystemRoot, the usual place.
        let dirs = tool_dirs(true, None, None);
        assert_eq!(
            dirs,
            [PathBuf::from(r"C:\Windows")
                .join("System32")
                .join("OpenSSH")]
        );
    }

    #[test]
    fn elsewhere_only_the_path_is_searched() {
        let path = Some(std::env::join_paths(["/usr/bin", "/usr/local/bin"]).unwrap());
        let dirs = tool_dirs(false, path, Some("ignored".into()));
        assert_eq!(
            dirs,
            [PathBuf::from("/usr/bin"), PathBuf::from("/usr/local/bin")]
        );
        assert!(tool_dirs(false, None, None).is_empty());
    }

    #[test]
    fn a_failed_probe_says_what_ssh_complained_about() {
        let (ssh, dir) = fake(
            "probe",
            "echo 'Permission denied (publickey).' >&2; exit 255",
        );
        assert!(!ssh.probe());
        assert_eq!(
            ssh.probe_detail().unwrap_err(),
            "Permission denied (publickey)."
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_probe_that_succeeds_has_nothing_to_report() {
        let (ssh, dir) = fake("probe-ok", "exit 0");
        assert!(ssh.probe());
        assert!(ssh.probe_detail().is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_killed_ssh_is_an_error_but_a_remote_137_is_an_exit_code() {
        let (ssh, dir) = fake("killed", "kill -9 $$");
        let err = ssh.probe_command("true").unwrap_err();
        assert!(err.contains("terminated by signal 9"), "{err}");
        assert!(!ssh.probe());
        let (ssh, dir2) = fake("remote-137", "exit 137");
        assert_eq!(ssh.probe_command("true"), Ok(137));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn power_off_asks_the_guest_to_power_off() {
        let (ssh, dir) = fake("ok", r#"printf '%s\n' "$@" > "$(dirname "$0")/args""#);
        ssh.power_off(Duration::from_secs(10)).unwrap();
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert!(args.contains(&"BatchMode=yes"), "{args:?}");
        assert!(args.contains(&"me@127.0.0.1"), "{args:?}");
        // `sudo -n`: never wait for a password.
        assert_eq!(
            args.last().copied(),
            Some("sudo -n systemctl poweroff --no-block")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn power_off_reports_an_unreachable_guest() {
        let (ssh, dir) = fake("down", "echo 'Connection refused' >&2; exit 255");
        let err = ssh.power_off(Duration::from_secs(10)).unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("could not reach the guest"), "{err}");
        assert!(err.contains("Connection refused"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_guest_that_goes_down_before_it_answers_is_a_success() {
        let (ssh, dir) = fake(
            "gone",
            "echo 'Connection to 127.0.0.1 closed by remote host.' >&2; exit 255",
        );
        ssh.power_off(Duration::from_secs(10)).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn power_off_reports_a_refusal() {
        let (ssh, dir) = fake("sudo", "echo 'sudo: a password is required' >&2; exit 1");
        let err = format!("{:#}", ssh.power_off(Duration::from_secs(10)).unwrap_err());
        assert!(err.contains("did not accept"), "{err}");
        assert!(err.contains("a password is required"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A guest that stops answering must not hang `vmmbox stop`.
    #[test]
    fn power_off_gives_up_on_a_wedged_guest() {
        let (ssh, dir) = fake("hang", "sleep 30");
        let started = Instant::now();
        let err = ssh.power_off(Duration::from_millis(400)).unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A writer the test can read back.
    #[derive(Clone, Default)]
    struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Sink {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    #[test]
    fn relayed_output_reaches_its_writers_and_leaves_no_file() {
        let (ssh, dir) = fake("relay", "echo out-line; echo err-line >&2; exit 3");
        let (out, err) = (Sink::default(), Sink::default());
        let code = ssh
            .run_relayed(
                ssh.command(),
                Some(Box::new(out.clone())),
                Some(Box::new(err.clone())),
            )
            .unwrap();
        assert_eq!(code, 3);
        assert_eq!(out.text(), "out-line\n");
        assert_eq!(err.text(), "err-line\n");
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn relayed_output_arrives_while_the_client_still_runs() {
        // The client holds back its second line until the test has seen the first.
        let (ssh, dir) = fake(
            "relay-live",
            r#"echo first; while [ ! -e "$(dirname "$0")/go" ]; do sleep 0.01; done; echo second"#,
        );
        let out = Sink::default();
        let seen = out.clone();
        let go = dir.join("go");
        let watcher = std::thread::spawn(move || {
            let got = eventually(|| seen.text().contains("first"));
            std::fs::write(go, b"").unwrap();
            got
        });
        ssh.run_relayed(ssh.command(), Some(Box::new(out.clone())), None)
            .unwrap();
        assert!(watcher.join().unwrap(), "the first line never arrived");
        assert_eq!(out.text(), "first\nsecond\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_writer_that_fails_with_a_full_queue_stops_the_command() {
        struct Closes(Instant);
        impl Write for Closes {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                while Instant::now() < self.0 {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (ssh, dir) = fake("relay-closed", "head -c 3000000 /dev/zero; exit 0");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_millis(500);
            let r = ssh.run_relayed(ssh.command(), Some(Box::new(Closes(until))), None);
            let _ = tx.send(r.is_err());
        });
        let failed = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the command hung");
        assert!(failed);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stream_with_no_writer_is_left_alone() {
        let (ssh, dir) = fake("relay-none", "exit 0");
        assert_eq!(ssh.run_relayed(ssh.command(), None, None).unwrap(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_spool_past_its_limit_is_refused() {
        let dir = crate::testutil::temp_dir("spool-max");
        let spool = Spool::new(&dir, "err", true).unwrap();
        assert!(spool.check_size().is_ok());
        spool.trim.as_ref().unwrap().set_len(SPOOL_MAX + 1).unwrap();
        assert!(spool.check_size().is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_probe_that_wrote_too_much_and_exited_is_refused() {
        let (ssh, dir) = fake(
            "probe-big",
            "exec 3>&2 2>/dev/null; dd if=/dev/zero of=/dev/fd/3 bs=1048576 seek=300 count=1 conv=notrunc",
        );
        let err = ssh
            .run_capped_via("true", 5, Duration::from_secs(20), true)
            .unwrap_err();
        assert!(format!("{err:#}").contains("too much"), "{err:#}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_probe_through_a_file_still_says_what_ssh_complained_about() {
        let (ssh, dir) = fake("probe-spool", "echo 'no route' >&2; exit 255");
        let mut spool = Spool::new(&dir, "err", true).unwrap();
        let st = ssh.command().stderr(spool.stdio()).status().unwrap();
        assert_eq!(exit_code(st), 255);
        assert_eq!(spool.rest().trim(), "no route");
        let _ = std::fs::remove_dir_all(dir);
    }
}
