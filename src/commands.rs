//! Implementations of the `vmmbox` subcommands.

use crate::android;
use crate::bundle;
use crate::distro::{self, ImageRef};
use crate::fsd;
use crate::gui::{self, Gui};
use crate::host::{self, Accel, Arch, Platform};
use crate::http::Http;
use crate::image::{Images, Pulled};
use crate::paths::Paths;
use crate::qemu::{self, Audio, Gpu, Launch, Qemu, WhpxMode, WhpxProfile};
use crate::qmp::Endpoint;
use crate::resources;
use crate::share::{self, Transport};
use crate::ssh::{self, Ssh};
use crate::stop;
use crate::timing;
use crate::util::{
    dir_size, format_ago, format_bytes, format_duration, now_secs, sh_quote, table, tail_lines,
};
use crate::vm::{self, Vm};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::io::IsTerminal;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Child;
use std::time::{Duration, Instant};

/// How long to wait for a guest to accept SSH after QEMU starts.
const BOOT_TIMEOUT: Duration = Duration::from_secs(300);
/// How often the console log is searched for a kernel panic while booting.
const PANIC_CHECK_EVERY: Duration = Duration::from_secs(2);
/// Wait (300 s at most) for cloud-init, unless the image has switched it off
/// with its marker file after the first boot.
const CLOUD_INIT_WAIT: &str =
    "[ -e /etc/cloud/cloud-init.disabled ] || sudo -n timeout 300 cloud-init status --wait";
/// Lines at the end of QEMU's log searched for a WHPX error.
const WHPX_LOG_LINES: usize = 50;
/// The longest the power-off request may take through QMP and through SSH.
const QMP_REQUEST_LIMIT: Duration = Duration::from_secs(5);
const SSH_REQUEST_LIMIT: Duration = Duration::from_secs(10);
/// How long a guest's sshd gets to show that the guest is not shutting down.
const GREETING_LIMIT: Duration = Duration::from_secs(1);

/// `vmmbox setup`: install the QEMU build vmmbox ships for this machine.
pub fn setup() -> Result<()> {
    let platform = Platform::current()?;
    let paths = Paths::discover()?;
    let plan = bundle::plan(platform)?;
    match bundle::ensure(&paths, &plan, Http::new)? {
        bundle::Outcome::NoBundle => println!("{}", plan.note()),
        bundle::Outcome::Installed => println!("Installed into {}", paths.bin().display()),
        bundle::Outcome::UpToDate => println!("Already up to date ({})", paths.bin().display()),
    }
    Ok(())
}

/// Find the QEMU to run, installing vmmbox's own first where one is pinned. A
/// failed pinned install falls back to the system QEMU; a failed
/// `VMMBOX_QEMU_ARCHIVE` install is an error.
pub(crate) fn prepare_qemu(paths: &Paths, platform: Platform) -> Result<Qemu> {
    let plan = bundle::plan(platform)?;
    if let Err(e) = bundle::ensure(paths, &plan, Http::new) {
        if plan.is_strict() {
            return Err(e);
        }
        eprintln!(
            "warning: could not install vmmbox's QEMU ({e:#}); using the QEMU on this system"
        );
    }
    Qemu::locate(platform, paths, plan.search())
}

pub fn pull(image: &ImageRef, accept_license: bool) -> Result<()> {
    let platform = Platform::current()?;
    let paths = Paths::discover()?;
    let version = image.version_or_default();
    let http = Http::new()?;
    if image.distro.family == distro::Family::Android {
        android::check_host(platform)?;
        let (m, downloaded) = android::pull(&paths, &http, platform.arch, accept_license)?;
        if downloaded {
            println!(
                "Pulled {} ({}, {})",
                m.reference(),
                m.arch,
                format_bytes(m.size)
            );
        } else {
            println!("{} is up to date ({})", m.reference(), m.arch);
        }
        return Ok(());
    }
    if accept_license {
        bail!("--accept-license only applies to android");
    }
    match Images::new(&paths).pull(&http, image.distro, &version, platform.arch)? {
        Pulled::Downloaded(m) => println!(
            "Pulled {} ({}, {})",
            m.reference(),
            m.arch,
            format_bytes(m.size)
        ),
        Pulled::UpToDate(m) => println!("{} is up to date ({})", m.reference(), m.arch),
    }
    Ok(())
}

pub fn images() -> Result<()> {
    let paths = Paths::discover()?;
    let images = Images::new(&paths).list()?;
    if images.is_empty() {
        println!(
            "No images. Pull one with `vmmbox pull <distro>` (available: {}).",
            distro::known_names()
        );
        return Ok(());
    }
    let mut rows = vec![vec![
        "IMAGE".into(),
        "ARCH".into(),
        "SIZE".into(),
        "PULLED".into(),
    ]];
    for m in images {
        rows.push(vec![
            m.reference(),
            m.arch.clone(),
            format_bytes(m.size),
            format_ago(m.pulled_at),
        ]);
    }
    print!("{}", table(&rows));
    Ok(())
}

pub fn rmi(r: &ImageRef) -> Result<()> {
    let platform = Platform::current()?;
    let paths = Paths::discover()?;
    // The Android VM's disks are overlays on the image: without it they are empty shells.
    if r.distro.family == distro::Family::Android && vm::load(&paths, r.distro.name)?.is_some() {
        bail!(
            "the android VM's disks are overlays on this image; remove the VM first with \
             `vmmbox rm android`, then the image"
        );
    }
    let freed = remove_image(&paths, r, platform.arch)?;
    println!(
        "{}:{} removed ({} freed)",
        r.distro.name,
        r.version_or_default(),
        format_bytes(freed)
    );
    Ok(())
}

/// Delete a pulled image, returning the bytes freed. Refuses while a VM's
/// overlay disk stands on it.
fn remove_image(paths: &Paths, r: &ImageRef, arch: Arch) -> Result<u64> {
    let images = Images::new(paths);
    let version = r.version_or_default();
    match images.remove(r.distro.name, &version, arch)? {
        Some(freed) => Ok(freed),
        None => {
            let name = r.distro.name;
            let others: Vec<String> = images
                .list()?
                .into_iter()
                .filter(|m| m.distro == name && m.arch == arch.as_str())
                .map(|m| m.version)
                .collect();
            if others.is_empty() {
                bail!("no image {name}:{version}; see `vmmbox images`")
            }
            bail!(
                "no image {name}:{version} (pulled: {}); name the version to remove, \
                 e.g. `vmmbox rmi {name}:{}`",
                others.join(", "),
                others[0]
            )
        }
    }
}

/// One VM as `ps --json` and `ls --json` print it: keys are only ever added.
/// Paths are absolute, and invalid UTF-8 in them becomes U+FFFD.
#[derive(Debug, Serialize)]
struct VmJson {
    name: String,
    image: String,
    distro: String,
    version: String,
    arch: String,
    status: &'static str,
    pid: Option<u32>,
    /// Unix seconds.
    started_at: Option<u64>,
    ssh_host: &'static str,
    ssh_port: Option<u16>,
    user: String,
    uid: u32,
    gid: u32,
    guest_home: String,
    host_home: String,
    home_shared: bool,
    key: String,
    known_hosts: String,
    /// Null when the VM has never started.
    cpus: Option<u32>,
    memory_bytes: Option<u64>,
    /// Virtual size of the disk.
    disk_bytes: u64,
    /// Size of the disk file; null when it cannot be read, not 0.
    disk_used_bytes: Option<u64>,
    /// Android guests: `adb connect` this host and port. Null for the others, and for
    /// an Android guest that is not running. (`ssh_port` is null for an Android guest.)
    adb_host: &'static str,
    adb_port: Option<u16>,
}

fn disk_used(vm: &Vm) -> Option<u64> {
    // An Android VM's own disk is its /data; the others are the system's overlays.
    let disk = if vm.state.distro == android::NAME {
        vm.dir.join("data.qcow2")
    } else {
        vm.disk()
    };
    std::fs::metadata(disk).ok().map(|m| m.len())
}

fn absolute_lossy(path: &std::path::Path) -> Result<String> {
    let abs = std::path::absolute(path).with_context(|| format!("resolving {}", path.display()))?;
    Ok(abs.to_string_lossy().into_owned())
}

impl VmJson {
    fn new(vm: &Vm) -> Result<Self> {
        let s = &vm.state;
        let pid = vm.running_pid();
        let running = pid.is_some();
        Ok(Self {
            name: s.name.clone(),
            image: vm.reference(),
            distro: s.distro.clone(),
            version: s.version.clone(),
            arch: s.arch.clone(),
            status: if running { "running" } else { "stopped" },
            pid,
            started_at: s.started_at.filter(|_| running),
            ssh_host: "127.0.0.1",
            ssh_port: (running && s.adb_port == 0).then_some(s.ssh_port),
            user: s.user.clone(),
            uid: s.uid,
            gid: s.gid,
            guest_home: s.guest_home.clone(),
            host_home: s.host_home.clone(),
            home_shared: s.home_shared,
            key: absolute_lossy(&vm.key())?,
            known_hosts: absolute_lossy(&vm.known_hosts())?,
            cpus: (s.cpus > 0).then_some(s.cpus),
            memory_bytes: (s.memory_bytes > 0).then_some(s.memory_bytes),
            disk_bytes: s.disk_bytes,
            disk_used_bytes: disk_used(vm),
            adb_host: "127.0.0.1",
            adb_port: (running && s.adb_port != 0).then_some(s.adb_port),
        })
    }
}

/// The JSON array `ps --json` prints: the running VMs, or all of them.
fn ps_json(vms: &[Vm], all: bool) -> Result<String> {
    let mut list = Vec::new();
    for vm in vms {
        let item = VmJson::new(vm)?;
        if all || item.status == "running" {
            list.push(item);
        }
    }
    Ok(serde_json::to_string(&list)?)
}

pub fn ps(all: bool, json: bool) -> Result<()> {
    let paths = Paths::discover()?;
    let vms = vm::list(&paths)?;
    if json {
        println!("{}", ps_json(&vms, all)?);
        return Ok(());
    }
    let mut rows = vec![
        [
            "NAME", "IMAGE", "STATUS", "CPUS", "MEMORY", "DISK", "SSH/ADB",
        ]
        .map(String::from)
        .to_vec(),
    ];
    let mut shown = 0;
    for vm in &vms {
        let running = vm.is_running();
        if !running && !all {
            continue;
        }
        shown += 1;
        let s = &vm.state;
        let status = match (running, s.started_at) {
            (true, Some(t)) => format!("Up {}", format_duration(now_secs().saturating_sub(t))),
            (true, None) => "Up".into(),
            (false, _) => "Stopped".into(),
        };
        let used = disk_used(vm).unwrap_or(0);
        let started = s.started_at.is_some();
        rows.push(vec![
            s.name.clone(),
            vm.reference(),
            status,
            if started {
                s.cpus.to_string()
            } else {
                "-".into()
            },
            if started {
                format_bytes(s.memory_bytes)
            } else {
                "-".into()
            },
            format!("{} / {}", format_bytes(used), format_bytes(s.disk_bytes)),
            if running {
                // Android has no SSH: its endpoint is adb's.
                format!(
                    "127.0.0.1:{}",
                    if s.adb_port != 0 {
                        s.adb_port
                    } else {
                        s.ssh_port
                    }
                )
            } else {
                "-".into()
            },
        ]);
    }
    if shown == 0 {
        if vms.is_empty() {
            println!("No VMs. Create one with `vmmbox run <distro>`.");
        } else {
            println!("No running VMs. Use `vmmbox ls` to list stopped ones.");
        }
        return Ok(());
    }
    print!("{}", table(&rows));
    Ok(())
}

/// Resolve a reference to an existing VM, checking any version given.
fn existing_vm(paths: &Paths, r: &ImageRef) -> Result<Vm> {
    let name = r.distro.name;
    let vm = vm::load(paths, name)?
        .with_context(|| format!("no VM named '{name}'; create it with `vmmbox run {name}`"))?;
    check_version(&vm, r)?;
    Ok(vm)
}

fn check_version(vm: &Vm, r: &ImageRef) -> Result<()> {
    if let Some(v) = &r.version
        && *v != vm.state.version
    {
        bail!(
            "the '{name}' VM is {}, not {}:{v}. Only one VM per distro is supported; to use a \
             different version, remove it first with `vmmbox rm {name}`",
            vm.reference(),
            r.distro.name,
            name = vm.state.name
        );
    }
    Ok(())
}

/// What booting a VM did, for the summary `run` prints without a command.
struct Booted {
    elapsed: Duration,
    gpu: std::result::Result<Gpu, String>,
}

/// Make sure the VM for `r` is running: pull its image, create the VM and boot
/// it, whichever of those is still to do. The boot report is `None` if it was
/// already running. Everything this prints goes to stderr, so a command run
/// through `run` keeps its stdout to itself.
fn ensure_running(paths: &Paths, platform: Platform, r: &ImageRef) -> Result<(Vm, Option<Booted>)> {
    let name = r.distro.name;

    let existing = match vm::load(paths, name)? {
        Some(mut vm) => {
            check_version(&vm, r)?;
            // A stop under way must finish first.
            if stop::wait_for_stop(&vm.dir, name, &stop::Timing::STANDARD)?
                && let Some(fresh) = vm::load(paths, name)?
            {
                vm = fresh;
            }
            if vm.running_pid().is_some() {
                return Ok((vm, None));
            }
            // What a crashed or forced stop left behind.
            stop::clear_leftovers(paths, &mut vm)?;
            Some(vm)
        }
        None => None,
    };

    // Check every prerequisite up front, before downloading gigabytes.
    platform.check_accel()?;
    Ssh::require_client()?;

    let (qemu, mut vm) = match existing {
        Some(vm) => {
            let qemu = qemu_ready(paths, platform)?;
            timing::mark("resolve qemu");
            (qemu, vm)
        }
        None => {
            let user = host::current_user()?;
            let version = r.version_or_default();
            let images = Images::new(paths);
            // Fetched at the same time, each with its own progress line.
            let (qemu, image) = std::thread::scope(|s| {
                let image = s.spawn(|| -> Result<_> {
                    let image = images.ensure(&Http::new()?, r.distro, &version, platform.arch)?;
                    timing::mark("ensure image");
                    Ok(image)
                });
                let qemu = qemu_ready(paths, platform);
                timing::mark("resolve qemu");
                let image = image
                    .join()
                    .unwrap_or_else(|_| bail!("the image download panicked"));
                (qemu, image)
            });
            let (qemu, image) = (qemu?, image?);
            eprintln!("Creating VM '{name}' from {}...", image.reference());
            let base = images.disk_path(&image.distro, &image.version, platform.arch);
            let vm = vm::create(paths, platform, &qemu, &user, &image, &base)?;
            timing::mark("create VM");
            (qemu, vm)
        }
    };
    let booted = boot(paths, platform, &qemu, &mut vm)?;
    Ok((vm, Some(booted)))
}

/// QEMU for this run, installed if need be, able to accelerate.
fn qemu_ready(paths: &Paths, platform: Platform) -> Result<Qemu> {
    let qemu = prepare_qemu(paths, platform)?;
    qemu.require_accel(platform.accel())?;
    Ok(qemu)
}

pub(crate) fn free_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).context("finding a free local port")?;
    Ok(listener.local_addr()?.port())
}

/// The guest kernel's panic message, if the console log has one. Read as bytes:
/// the console carries escape sequences that a strict UTF-8 read would reject.
pub(crate) fn guest_panic(console: &std::path::Path) -> Option<String> {
    let bytes = std::fs::read(console).ok()?;
    find_panic(&String::from_utf8_lossy(&bytes))
}

/// The first "Kernel panic" line of console output, minus its `[  2.7]` stamp.
fn find_panic(text: &str) -> Option<String> {
    let line = text
        .lines()
        .find(|l| l.contains("Kernel panic - not syncing"))?
        .trim();
    Some(match line.split_once("] ") {
        Some((stamp, rest)) if stamp.starts_with('[') => rest.trim().to_string(),
        _ => line.to_string(),
    })
}

/// Whether the guest has crashed and stays down: a kernel panic is the last thing
/// on its console. QEMU starts the log afresh, but a guest can restart within one
/// QEMU, so a panic with anything after it may be an earlier boot's.
fn ends_in_panic(console: &std::path::Path) -> bool {
    std::fs::read(console).is_ok_and(|bytes| {
        String::from_utf8_lossy(&bytes)
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .is_some_and(|l| find_panic(l).is_some())
    })
}

/// The optional devices QEMU can be started without.
#[derive(Debug, PartialEq, Eq)]
enum OptionalDevice {
    Audio,
    Gpu,
}

/// Which optional device to restart QEMU without after it exited at start-up.
/// With both, the GPU is blamed unless the log is about sound; if that was
/// wrong, the next exit drops the other one too.
fn device_to_drop(has_audio: bool, has_gpu: bool, qemu_log: &str) -> Option<OptionalDevice> {
    match (has_audio, has_gpu) {
        (false, false) => None,
        (true, false) => Some(OptionalDevice::Audio),
        (false, true) => Some(OptionalDevice::Gpu),
        (true, true) if mentions_audio(qemu_log) => Some(OptionalDevice::Audio),
        (true, true) => Some(OptionalDevice::Gpu),
    }
}

fn mentions_audio(log: &str) -> bool {
    let log = log.to_ascii_lowercase();
    ["audio", "sound", "wasapi", "pulse", "pipewire", "alsa"]
        .iter()
        .any(|w| log.contains(w))
}

/// Replace the virtio-fs server of a QEMU that has gone; it ends with its QEMU.
fn restart_fsd(
    paths: &Paths,
    vm: &mut Vm,
    host_home: &std::path::Path,
    platform: Platform,
    guard: &mut FsdGuard,
) -> Result<()> {
    if let Some(pid) = vm.state.fsd_pid.take() {
        fsd::stop(pid);
    }
    let (pid, socket) = fsd::start(paths, vm, host_home, platform.os)?;
    guard.started = Some((pid, socket));
    vm.state.fsd_pid = Some(pid);
    Ok(())
}

fn boot(paths: &Paths, platform: Platform, qemu: &Qemu, vm: &mut Vm) -> Result<Booted> {
    let name = vm.state.name.clone();
    let compute = resources::compute();
    let ssh_port = free_port()?;
    let endpoint = Endpoint::for_vm(paths, &name)?;
    endpoint.cleanup();

    let efi = if platform.arch == Arch::Aarch64 {
        Some(qemu.firmware(platform.os)?.code)
    } else {
        None
    };
    let efi_vars = vm.efi_vars();
    let disk = vm.disk();
    let seed = vm.seed();
    let console_log = vm.console_log();
    let host_home = PathBuf::from(&vm.state.host_home);
    // For a virtio-fs share the server must be listening before QEMU starts, and
    // must not be left behind if the start fails.
    let mut fsd = FsdGuard::new();
    let vfs_socket: PathBuf;
    let share = if !vm.state.home_shared {
        None
    } else {
        if !qemu.supports_virtiofs(platform.os) || !fsd::available(platform) {
            bail!(
                "{name} shares your home over virtio-fs, which this machine cannot serve \
                 with {}: {}",
                qemu.system.display(),
                fsd::install_hint(platform.os)
            );
        }
        let (pid, socket) = fsd::start(paths, vm, &host_home, platform.os)?;
        fsd.started = Some((pid, socket.clone()));
        vm.state.fsd_pid = Some(pid);
        vfs_socket = socket;
        Some(vfs_socket.as_path())
    };
    timing::mark("start virtiofs");
    let mut audio = qemu.audio(platform.os);
    let mut gpu = qemu.gpu(platform);

    // Only x86_64 guests under WHPX have a choice of profile.
    let whpx_x86 = platform.arch == Arch::X86_64 && platform.accel() == Accel::Whpx;
    let mode = if whpx_x86 {
        WhpxMode::from_env()?
    } else {
        WhpxMode::Auto
    };
    let mut profile = mode.first_choice(vm.state.whpx_profile);

    let args_for = |gpu: Option<&Gpu>, audio: Option<&Audio>, profile: WhpxProfile| {
        qemu::build_args(&Launch {
            name: &name,
            platform,
            cpus: compute.cpus,
            memory_mib: compute.memory_bytes >> 20,
            disk: &disk,
            seed: &seed,
            efi: efi.as_deref().map(|code| (code, efi_vars.as_path())),
            ssh_port,
            share,
            console_log: &console_log,
            qmp: &endpoint,
            audio,
            gpu,
            whpx_profile: profile,
        })
    };
    let args = args_for(gpu.as_ref().ok(), audio.as_ref(), profile)?;
    // QEMU connects to the virtio-fs server first, and the server exits with it.
    let relaunch = |vm: &mut Vm, fsd: &mut FsdGuard, args: Vec<String>| -> Result<Child> {
        endpoint.cleanup();
        if share.is_some() {
            restart_fsd(paths, vm, &host_home, platform, fsd)?;
        }
        let child = qemu::spawn(qemu, &args, &vm.dir, &vm.qemu_log())?;
        vm.state.pid = Some(child.id());
        Ok(child)
    };

    let first_boot = !vm.state.booted_before;
    let started = Instant::now();
    eprintln!(
        "Starting {name}: {} CPUs, {} memory, {} accelerated",
        compute.cpus,
        format_bytes(compute.memory_bytes),
        platform.accel().name().to_uppercase()
    );
    let mut child = qemu::spawn(qemu, &args, &vm.dir, &vm.qemu_log())?;
    timing::mark("spawn qemu");

    vm.state.pid = Some(child.id());
    vm.state.ssh_port = ssh_port;
    vm.state.started_at = Some(now_secs());
    vm.state.cpus = compute.cpus;
    vm.state.memory_bytes = compute.memory_bytes;
    vm.save()?;

    let ssh = Ssh::for_vm(vm)?;
    eprintln!("Waiting for {name} to boot...");
    let mut last_panic_check = Instant::now();
    let mut last_blind_login: Option<Instant> = None;
    let mut qmp_seen = !timing::enabled();
    let mut port_seen: Option<Instant> = None;
    let quick_ready: Option<i32>;
    let mut watch = ssh::BannerWatch::new(ssh_port);
    loop {
        if let Some(status) = child.try_wait()? {
            // WHPX refused the CPU model: start again with the other profile,
            // before blaming sound or the GPU.
            if whpx_x86
                && mode == WhpxMode::Auto
                && qemu::retry_with_compat(
                    profile,
                    true,
                    &tail_lines(&vm.qemu_log(), WHPX_LOG_LINES),
                )
            {
                eprintln!(
                    "QEMU failed with a WHPX CPUID/VP exit error on this CPU, retrying with the \
                     Haswell CPU model and the default interrupt controller"
                );
                profile = WhpxProfile::Compat;
                let args = args_for(gpu.as_ref().ok(), audio.as_ref(), profile)?;
                child = relaunch(vm, &mut fsd, args)?;
                vm.state.started_at = Some(now_secs());
                vm.save()?;
                continue;
            }
            // Sound or a GPU the host cannot drive must not stop the VM booting:
            // say why and start again without it. (QEMU checks that an audio
            // backend is built in, not that there is a device to play on.)
            let log = tail_lines(&vm.qemu_log(), 5);
            let dropped = match device_to_drop(audio.is_some(), gpu.is_ok(), &log) {
                Some(OptionalDevice::Audio) => {
                    audio.take().map(|a| format!("sound ({})", a.backend))
                }
                Some(OptionalDevice::Gpu) => {
                    std::mem::replace(&mut gpu, Err("none (QEMU would not start with it)".into()))
                        .ok()
                        .map(|g| format!("the GPU ({})", g.describe()))
                }
                None => None,
            };
            if let Some(what) = dropped {
                let why = tail_lines(&vm.qemu_log(), 1);
                let why = why.trim();
                eprintln!(
                    "warning: QEMU could not start with {what}{}; starting without it",
                    if why.is_empty() {
                        String::new()
                    } else {
                        format!(": {why}")
                    }
                );
                let args = args_for(gpu.as_ref().ok(), audio.as_ref(), profile)?;
                child = relaunch(vm, &mut fsd, args)?;
                vm.save()?;
                continue;
            }
            vm.mark_stopped()?;
            let log = tail_lines(&vm.qemu_log(), 15);
            bail!(
                "QEMU exited during start-up ({status}){}\nlog: {}",
                if log.is_empty() {
                    String::new()
                } else {
                    format!(":\n{log}")
                },
                vm.qemu_log().display()
            );
        }
        // A guest that has panicked will never answer SSH: fail now, not at the
        // timeout. Every few seconds only: the console log can be large.
        if last_panic_check.elapsed() >= PANIC_CHECK_EVERY {
            last_panic_check = Instant::now();
            if let Some(panic) = guest_panic(&vm.console_log()) {
                let _ = child.kill();
                let _ = child.wait();
                endpoint.cleanup();
                vm.mark_stopped()?;
                bail!(
                    "the guest kernel panicked during boot ({panic}); see {}",
                    vm.console_log().display()
                );
            }
        }
        if !qmp_seen && endpoint.is_up() {
            qmp_seen = true;
            timing::mark("QMP up");
        }
        // Look for sshd's banner without a process (QEMU listens from the
        // start, so a bare connection says nothing); log in once it answers.
        let banner = port_seen.is_some() || watch.ready();
        if banner && port_seen.is_none() {
            port_seen = Some(Instant::now());
            timing::mark("ssh port open");
        }
        let next = ssh::next_step(
            banner,
            started.elapsed(),
            last_blind_login.map(|t| t.elapsed()),
        );
        if next == ssh::Next::Wait {
            if started.elapsed() > BOOT_TIMEOUT {
                bail!(
                    "{name} is running but its SSH server did not answer within {}s; see {}",
                    BOOT_TIMEOUT.as_secs(),
                    vm.console_log().display()
                );
            }
            std::thread::sleep(ssh::PORT_POLL);
            continue;
        }
        if !banner {
            last_blind_login = Some(Instant::now());
        }
        // Log in until the guest lets us (its user may not exist yet). On a later
        // boot the same login can check readiness too, if cloud-init is off.
        let probed = if first_boot {
            ssh.probe_detail().map(|()| None)
        } else {
            ssh.probe_command(&quick_ready_command(&vm.state))
                .map(|code| (code != QUICK_READY_NOT_APPLICABLE).then_some(code))
        };
        let last_ssh_error = match probed {
            Ok(code) => {
                timing::mark("ssh command ok");
                quick_ready = code;
                break;
            }
            Err(e) => e,
        };
        if started.elapsed() > BOOT_TIMEOUT {
            bail!(
                "{name} is running but did not accept SSH within {}s (ssh said: {last_ssh_error}); see {}",
                BOOT_TIMEOUT.as_secs(),
                vm.console_log().display()
            );
        }
        if let Some(since) = port_seen {
            // An overlay VM is new enough to be seeded with the exemption.
            std::thread::sleep(ssh::login_retry(vm.state.overlay, since.elapsed()));
        } else {
            std::thread::sleep(ssh::PORT_POLL);
        }
    }

    // An explicit profile says nothing about this VM.
    if whpx_x86 && mode == WhpxMode::Auto && vm.state.whpx_profile != Some(profile) {
        vm.state.whpx_profile = Some(profile);
        vm.save()?;
    }

    // SSH is up as soon as the user exists; first-boot configuration (growing
    // the filesystem, installing the audio stack) may still be finishing.
    // Run as root: cloud-init's status command can't read its own state as an
    // ordinary user on some distros (Fedora), and then never sees completion.
    if first_boot {
        eprintln!("First boot: installing packages and configuring the guest...");
    }
    // One login for the wait and the share check, unless the share is migrated.
    let migrate = needs_home_migration(&vm.state);
    let mounted = if migrate {
        let _ = ssh.run_quiet(CLOUD_INIT_WAIT);
        None
    } else if quick_ready.is_some() {
        quick_ready
    } else {
        Some(ssh.run_quiet(&ready_command(&vm.state))?)
    };
    vm.state.booted_before = true;
    vm.save()?;
    // A VM made when 9p was offered has a 9p line in its fstab: it was just
    // started with a virtio-fs device instead, so switch the line over.
    if migrate && let Err(e) = migrate_home(vm, &ssh) {
        eprintln!("warning: could not switch the shared home to virtio-fs: {e:#}");
    }
    if let Some(path) = vm.state.shared_home_path() {
        let code = match mounted {
            Some(code) => code,
            None => ssh.run_quiet(&mount_check(path))?,
        };
        if code != 0 {
            eprintln!(
                "warning: the host home is not mounted at {path} in the guest; the guest kernel \
                 may lack virtio-fs support (see {})",
                vm.console_log().display()
            );
        }
    }

    fsd.disarm();
    Ok(Booted {
        elapsed: started.elapsed(),
        gpu,
    })
}

/// [`quick_ready_command`]'s status for a guest with cloud-init still on.
const QUICK_READY_NOT_APPLICABLE: i32 = 99;

/// The check of [`ready_command`] without the cloud-init wait, if cloud-init is off.
fn quick_ready_command(state: &vm::VmState) -> String {
    let check = match state.shared_home_path() {
        Some(path) => mount_check(path),
        None => "true".to_string(),
    };
    format!("[ -e /etc/cloud/cloud-init.disabled ] || exit {QUICK_READY_NOT_APPLICABLE}; {check}")
}

fn mount_check(path: &str) -> String {
    format!("mountpoint -q {}", sh_quote(path))
}

/// Wait for cloud-init (its result does not matter), then check the shared home;
/// the status is the check's.
fn ready_command(state: &vm::VmState) -> String {
    match state.shared_home_path() {
        Some(path) => format!("{CLOUD_INIT_WAIT}; {}", mount_check(path)),
        None => CLOUD_INIT_WAIT.to_string(),
    }
}

/// Whether the guest still mounts the shared home with 9p, which vmmbox no
/// longer offers: its VM was made before virtio-fs.
fn needs_home_migration(state: &vm::VmState) -> bool {
    state.home_shared && state.home_transport == Transport::NineP
}

/// Switch a running guest's fstab entry for the shared home from 9p to virtio-fs,
/// and mount it. Once it has worked, the VM is recorded as switched.
fn migrate_home(vm: &mut Vm, ssh: &Ssh) -> Result<()> {
    let Some(mount_point) = vm.state.shared_home_path() else {
        return Ok(());
    };
    eprintln!(
        "Switching {}'s shared home from 9p to virtio-fs (once)...",
        vm.state.name
    );
    let script = share::migration_script(mount_point);
    let code = ssh.run_quiet(&format!("sudo -n sh -c {}", sh_quote(&script)))?;
    if code != 0 {
        bail!("the guest could not mount the share with virtio-fs (exit status {code})");
    }
    vm.state.home_transport = Transport::VirtioFs;
    vm.save()
}

fn print_summary(paths: &Paths, platform: Platform, vm: &Vm, booted: &Booted) {
    let s = &vm.state;
    let name = &s.name;
    println!(
        "Started {name} ({}) in {}s",
        vm.reference(),
        booted.elapsed.as_secs()
    );
    println!("  CPUs:   {}", s.cpus);
    println!("  Memory: {}", format_bytes(s.memory_bytes));
    println!("  Disk:   {} (grows on demand)", format_bytes(s.disk_bytes));
    match &booted.gpu {
        Ok(g) => println!("  GPU:    {}", g.describe()),
        Err(why) => println!("  GPU:    {why}"),
    }
    println!("  User:   {} (uid {}, gid {})", s.user, s.uid, s.gid);
    if s.home_shared && s.guest_home == s.host_home {
        println!(
            "  Home:   {} (shared with the host over virtio-fs)",
            s.guest_home
        );
    } else if s.home_shared {
        println!(
            "  Home:   {} (on the VM); your host home is mounted at {} over virtio-fs",
            s.guest_home, s.host_home
        );
    } else {
        println!("  Home:   {}", s.guest_home);
    }
    match Gui::detect(platform, paths) {
        Ok(_) => println!("  GUI:    ready (windows open on your desktop)"),
        Err(e) => println!("  GUI:    unavailable: {e}"),
    }
    println!("Run `vmmbox run {name} bash` for a shell.");
}

/// The virtio-fs server started for a boot, until QEMU has connected to it: if
/// the boot fails before that, dropping this stops the server instead of
/// leaving it to wait for a connection that will never come.
struct FsdGuard {
    /// The server's pid and socket, until QEMU has connected.
    started: Option<(u32, PathBuf)>,
}

impl FsdGuard {
    fn new() -> Self {
        Self { started: None }
    }

    /// QEMU has the server's socket now, and the server ends with QEMU.
    fn disarm(&mut self) {
        self.started = None;
    }
}

impl Drop for FsdGuard {
    fn drop(&mut self) {
        if let Some((pid, socket)) = self.started.take() {
            fsd::stop(pid);
            // Killed before it could remove its own socket.
            let _ = std::fs::remove_file(socket);
        }
    }
}

/// Ask the guest to shut down within `limit`: the ACPI power button through
/// QMP, or SSH where there is no QMP (Windows) or it fails.
fn request_shutdown(vm: &Vm, endpoint: &Endpoint, limit: Duration) -> Result<()> {
    let started = Instant::now();
    if endpoint.available() {
        match endpoint.execute("system_powerdown", limit.min(QMP_REQUEST_LIMIT)) {
            Ok(()) => return Ok(()),
            Err(e) => {
                eprintln!("warning: the power button request failed ({e:#}); asking over SSH")
            }
        }
    }
    let left = limit.saturating_sub(started.elapsed());
    Ssh::for_vm(vm)?.power_off(left.min(SSH_REQUEST_LIMIT))
}

/// How `stop_vm` treats the guest.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StopMode {
    /// Give a guest that is shutting down the time it needs.
    Patient,
    /// Its disk is about to be deleted: only the usual wait.
    Removal,
    /// Do not ask it at all.
    Force,
}

/// Power a VM off (see stop.rs).
fn stop_vm(paths: &Paths, vm: &mut Vm, mode: StopMode) -> Result<stop::Stopped> {
    let endpoint = Endpoint::for_vm(paths, &vm.state.name)?;
    // Android ignores the ACPI power button and has no SSH: its own way to power off.
    let android = vm.state.distro == android::NAME;
    let guest = stop::Guest {
        request: &|vm, limit| {
            if android {
                android::run::request_shutdown(vm, limit)
            } else {
                request_shutdown(vm, &endpoint, limit)
            }
        },
        // systemd ends sshd as soon as a shutdown begins; so does a crash.
        shutting_down: &|vm| {
            mode == StopMode::Patient
                && !android
                && !ends_in_panic(&vm.console_log())
                && !ssh::greets(vm.state.ssh_port, GREETING_LIMIT)
        },
    };
    let t = &stop::Timing::STANDARD;
    match mode {
        StopMode::Patient => stop::stop_vm(paths, vm, &endpoint, &guest, t),
        StopMode::Removal => stop::stop_for_removal(paths, vm, &endpoint, &guest, t),
        StopMode::Force => stop::force_stop(paths, vm, &endpoint, t),
    }
}

pub fn stop(r: &ImageRef, force: bool) -> Result<()> {
    let paths = Paths::discover()?;
    let mut vm = existing_vm(&paths, r)?;
    let name = vm.state.name.clone();
    let mode = if force {
        StopMode::Force
    } else {
        StopMode::Patient
    };
    let out = stop_vm(&paths, &mut vm, mode)?;
    if out.stopped {
        let forced = if out.forced { " (forced)" } else { "" };
        println!("{name} stopped in {} s{forced}", out.elapsed.as_secs());
    } else {
        println!("{name} is not running");
    }
    Ok(())
}

pub fn rm(r: &ImageRef, force: bool) -> Result<()> {
    let paths = Paths::discover()?;
    let freed = remove_vm(&paths, r, force)?;
    println!("{} removed ({} freed)", r.distro.name, format_bytes(freed));
    Ok(())
}

/// Delete a VM and its disk, returning the bytes freed. The pulled image it was
/// made from is kept, and so is everything in the shared host home: that is
/// mounted from the host, not stored in the VM directory.
fn remove_vm(paths: &Paths, r: &ImageRef, force: bool) -> Result<u64> {
    let name = r.distro.name;
    let dir = paths.vm_dir(name);
    let mut vm = match vm::load(paths, name) {
        Ok(Some(vm)) => {
            check_version(&vm, r)?;
            vm
        }
        Ok(None) => bail!("no VM named '{name}'"),
        // A VM whose record is unreadable cannot be inspected, but it can still
        // be removed on request.
        Err(e) if force && dir.is_dir() => {
            eprintln!("warning: {e:#}; removing it anyway");
            return delete_vm_dir(paths, &dir);
        }
        Err(e) => return Err(e.context(format!("use `vmmbox rm -f {name}` to remove it anyway"))),
    };
    if vm.is_running() {
        if !force {
            bail!(
                "{name} is running; stop it first with `vmmbox stop {name}`, or use `vmmbox rm -f {name}`"
            );
        }
        stop_vm(paths, &mut vm, StopMode::Removal)?;
        if vm.is_running() {
            bail!("{name} was started again in the meantime; not removed");
        }
    }
    delete_vm_dir(paths, &vm.dir)
}

/// Remove one VM directory, refusing anything that is not a real directory
/// directly inside the VM store (a symlink there must not lead the delete
/// somewhere else).
fn delete_vm_dir(paths: &Paths, dir: &std::path::Path) -> Result<u64> {
    let meta =
        std::fs::symlink_metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
    if !meta.is_dir() || dir.parent() != Some(paths.vms().as_path()) {
        bail!("refusing to remove {}: not a VM directory", dir.display());
    }
    let size = dir_size(dir);
    std::fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))?;
    Ok(size)
}

/// Whether `run` forwards windows for a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuiMode {
    /// Forward windows when the command is a GUI application.
    Auto,
    /// Always forward windows (`--gui`).
    Always,
    /// Never (`--no-gui`).
    Never,
}

pub fn run(r: &ImageRef, command: &[String], mode: GuiMode, x11: bool) -> Result<i32> {
    let paths = Paths::discover()?;
    let platform = Platform::current()?;
    if r.distro.family == distro::Family::Android {
        // No windows, and the shell is adb's: reject what would be silently ignored.
        if mode != GuiMode::Auto || x11 {
            bail!(
                "android has no windows to forward: --gui, --no-gui and --x11 do not apply; \
                 drive it over adb (`vmmbox run android` prints the endpoint)"
            );
        }
        if r.version
            .as_deref()
            .is_some_and(|v| v != android::API_LEVEL)
        {
            bail!("only android:{} is available", android::API_LEVEL);
        }
        return android::run::run(&paths, platform, command);
    }
    // The VM is pulled, created and started first if that is still to do.
    let (vm, booted) = ensure_running(&paths, platform, r)?;
    let name = &vm.state.name;
    if command.is_empty() {
        match (&booted, vm.running_pid()) {
            (Some(b), _) => print_summary(&paths, platform, &vm, b),
            (None, Some(pid)) => println!("{name} is already running (pid {pid})"),
            (None, None) => {}
        }
        return Ok(0);
    }
    let ssh = Ssh::for_vm(&vm)?;
    match booted {
        Some(b) => eprintln!("Started {name} in {}s", b.elapsed.as_secs()),
        None => await_ssh(&ssh, &vm, BOOT_TIMEOUT.as_secs())?,
    }
    let cwd = guest_cwd(&vm);
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();

    // GUI apps go through waypipe. Plain commands do not, so terminal use stays
    // as fast and as simple as ssh: a GUI-ness check (one short ssh call) only
    // runs for commands that could plausibly be GUI apps.
    let gui = Gui::detect(platform, &paths);
    // What this command would actually run: itself, or what is inside a
    // `bash -c "..."` or behind `env`/`sudo`.
    let candidates = gui::gui_candidates(command);
    // Software with no Wayland support needs an X server as well; it is a GUI
    // app whether or not it has a launcher file.
    let x11_only = gui::needs_x11(&candidates);
    let use_gui = match (&mode, &gui) {
        (GuiMode::Never, _) => false,
        (GuiMode::Always, Err(e)) => bail!("{e}"),
        (GuiMode::Always, Ok(_)) => true,
        (GuiMode::Auto, Ok(_)) => {
            x11_only
                || (!candidates.is_empty()
                    && ssh.run_quiet(&gui::gui_check_script(&candidates))? == 0)
        }
        (GuiMode::Auto, Err(_)) => false,
    };

    if use_gui && let Ok(gui) = &gui {
        return gui.run(&paths, &ssh, tty, cwd.as_deref(), command, x11 || x11_only);
    }

    let remote = remote_command(cwd.as_deref(), command);
    let code = ssh.run_interactive(&remote, tty)?;
    timing::mark("command finished");
    // The command failed and this host can't show windows: if it was a GUI app,
    // say why it did not open.
    if code != 0
        && mode == GuiMode::Auto
        && let Err(reason) = &gui
        && !candidates.is_empty()
        && ssh
            .run_quiet(&gui::gui_check_script(&candidates))
            .unwrap_or(1)
            == 0
    {
        eprintln!("vmmbox: this looks like a GUI app, but {reason}");
    }
    Ok(code)
}

/// Another `vmmbox` may be booting this VM right now, which makes it "running"
/// before it answers on SSH. If it was started recently, wait for it rather
/// than fail. A VM that has been up a while is not probed: that would cost a
/// connection on every command.
fn await_ssh(ssh: &Ssh, vm: &Vm, limit: u64) -> Result<()> {
    let Some(since) = vm
        .state
        .started_at
        .filter(|&t| now_secs().saturating_sub(t) < limit)
    else {
        return Ok(());
    };
    if ssh.probe() {
        return Ok(());
    }
    eprintln!("Waiting for {} to finish booting...", vm.state.name);
    while !ssh.probe() {
        if now_secs().saturating_sub(since) >= limit {
            bail!(
                "{} is running but did not accept SSH within {limit}s; see {}",
                vm.state.name,
                vm.console_log().display()
            );
        }
        std::thread::sleep(ssh::LOGIN_RETRY);
    }
    Ok(())
}

/// The host working directory as seen from the guest, if it is inside the
/// shared home (the same absolute path there).
fn guest_cwd(vm: &Vm) -> Option<String> {
    if !vm.state.home_shared {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    if !cwd.starts_with(&vm.state.host_home) {
        return None;
    }
    cwd.to_str().map(String::from)
}

/// Build the shell line the guest runs: enter the working directory (best
/// effort), then replace the shell with the command so its exit status and
/// signals pass straight through.
fn remote_command(cwd: Option<&str>, command: &[String]) -> String {
    let mut s = String::new();
    if let Some(dir) = cwd {
        s.push_str(&format!("cd {} 2>/dev/null; ", sh_quote(dir)));
    }
    s.push_str("exec");
    for word in command {
        s.push(' ');
        s.push_str(&sh_quote(word));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kernel_panic_is_found_and_a_healthy_boot_has_none() {
        let panicked = "[    2.745203] BUG: kernel NULL pointer dereference\n\
                        [    2.746195] Kernel panic - not syncing: Attempted to kill the idle task!\n\
                        [    2.746195] ---[ end Kernel panic - not syncing: Attempted to kill the idle task! ]---\n";
        assert_eq!(
            find_panic(panicked).as_deref(),
            Some("Kernel panic - not syncing: Attempted to kill the idle task!")
        );
        let healthy =
            "[    0.000000] Linux version 7.0.0-34-generic\n\u{1b}[?7hUbuntu 26.04.1 LTS ttyS0\n";
        assert_eq!(find_panic(healthy), None);
    }

    /// The console has escape sequences and sometimes bytes that are not UTF-8.
    #[test]
    fn a_panic_is_found_in_a_console_that_is_not_valid_utf8() {
        let path = std::env::temp_dir().join(format!("vmmbox-console-{}", std::process::id()));
        let mut bytes = b"[    1.0] boot\n\xff\xfe garbage\n".to_vec();
        bytes.extend_from_slice(b"[    2.7] Kernel panic - not syncing: boom\n");
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(
            guest_panic(&path).as_deref(),
            Some("Kernel panic - not syncing: boom")
        );
        assert_eq!(guest_panic(std::path::Path::new("/no/such/log")), None);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn only_a_panic_that_ends_the_console_means_the_guest_is_down() {
        let path = std::env::temp_dir().join(format!("vmmbox-crash-{}", std::process::id()));
        let ends = |text: &str| {
            std::fs::write(&path, text).unwrap();
            ends_in_panic(&path)
        };
        let panic = "[    2.7] Kernel panic - not syncing: boom\r\n[    2.7] Call Trace:\r\n";
        let halted = format!("{panic}[    2.8] ---[ end Kernel panic - not syncing: boom ]---\r\n");
        assert!(ends(&halted));
        // Restarting by itself, and up again after a panic.
        assert!(!ends(&format!(
            "{panic}[    2.8] Rebooting in 10 seconds..\r\n"
        )));
        assert!(!ends(&format!("{halted}BdsDxe: starting Boot0001\r\n")));
        assert!(!ends("[  OK  ] Stopped sshd.service\r\n"));
        assert!(!ends(""));
        let _ = std::fs::remove_file(&path);
        assert!(!ends_in_panic(&path));
    }

    #[test]
    fn the_device_to_drop_follows_the_qemu_log() {
        let no_sound = "qemu-system-x86_64.exe: Could not initialize DirectSound: No sound driver is available";
        let gpu = "qemu-system-x86_64: egl: no render node available";
        // One device: that one. None: the failure is real.
        assert_eq!(
            device_to_drop(true, false, gpu),
            Some(OptionalDevice::Audio)
        );
        assert_eq!(
            device_to_drop(false, true, no_sound),
            Some(OptionalDevice::Gpu)
        );
        assert_eq!(device_to_drop(false, false, no_sound), None);
        // Both: the log names the culprit, and the GPU is blamed by default.
        assert_eq!(
            device_to_drop(true, true, no_sound),
            Some(OptionalDevice::Audio)
        );
        assert_eq!(device_to_drop(true, true, gpu), Some(OptionalDevice::Gpu));
    }

    #[test]
    fn remote_command_quotes_every_word() {
        let cmd = ["bash".to_string()];
        assert_eq!(remote_command(None, &cmd), "exec bash");
        let cmd = ["sh", "-c", "echo $HOME; ls 'x y'"].map(String::from);
        assert_eq!(
            remote_command(Some("/Users/me/my proj"), &cmd),
            "cd '/Users/me/my proj' 2>/dev/null; exec sh -c 'echo $HOME; ls '\\''x y'\\'''"
        );
    }

    use crate::vm::VmState;

    fn scratch(tag: &str) -> (Paths, PathBuf) {
        let root = crate::testutil::temp_dir(&format!("rm-{tag}"));
        std::fs::create_dir_all(root.join("vms")).unwrap();
        (Paths::with_root(root.clone()), root)
    }

    /// A stopped VM on disk: a record plus a disk file of `disk` bytes.
    fn fake_vm(paths: &Paths, name: &str, version: &str, disk: usize, pid: Option<u32>) -> PathBuf {
        let dir = paths.vm_dir(name);
        std::fs::create_dir_all(&dir).unwrap();
        let state = VmState {
            version: version.into(),
            pid,
            ..crate::testutil::vm_state(name)
        };
        std::fs::write(dir.join("vm.json"), serde_json::to_vec(&state).unwrap()).unwrap();
        std::fs::write(dir.join("disk.qcow2"), vec![0u8; disk]).unwrap();
        dir
    }

    fn rref(s: &str) -> ImageRef {
        s.parse().unwrap()
    }

    /// A pulled image on disk: a record plus a disk file of `size` bytes.
    fn fake_image(paths: &Paths, distro: &str, version: &str, size: usize) -> PathBuf {
        let dir = paths.image_dir(distro, version, "aarch64");
        std::fs::create_dir_all(&dir).unwrap();
        let meta = crate::image::ImageMeta {
            distro: distro.into(),
            version: version.into(),
            arch: "aarch64".into(),
            file_name: "disk.img".into(),
            url: "https://example.invalid/disk.img".into(),
            algo: crate::checksum::Algo::Sha256,
            sha: "0".repeat(64),
            size: size as u64,
            pulled_at: 1,
        };
        std::fs::write(dir.join("meta.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
        std::fs::write(dir.join("disk.qcow2"), vec![0u8; size]).unwrap();
        dir
    }

    /// A stopped VM loaded back from disk, whose SSH port nothing listens on.
    fn closed_port_vm(paths: &Paths, started_secs_ago: u64) -> Vm {
        fake_vm(paths, "ubuntu", "26.04", 10, None);
        let mut vm = vm::load(paths, "ubuntu").unwrap().unwrap();
        vm.state.ssh_port = free_port().unwrap();
        vm.state.started_at = Some(now_secs() - started_secs_ago);
        vm
    }

    #[test]
    fn only_a_shared_vm_from_the_9p_days_needs_its_home_switched() {
        let (paths, root) = scratch("migrate");
        fake_vm(&paths, "ubuntu", "26.04", 10, None);
        let mut vm = vm::load(&paths, "ubuntu").unwrap().unwrap();
        assert!(
            !needs_home_migration(&vm.state),
            "a new VM is already virtio-fs"
        );
        vm.state.home_transport = Transport::NineP;
        assert!(needs_home_migration(&vm.state));
        // No share, nothing to switch.
        vm.state.home_shared = false;
        assert!(!needs_home_migration(&vm.state));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn run_does_not_probe_a_vm_that_has_been_up_a_while() {
        let (paths, root) = scratch("await-old");
        let vm = closed_port_vm(&paths, 10_000);
        let Ok(ssh) = Ssh::for_vm(&vm) else { return };
        // Nothing is listening, so a probe would fail; it must not even try.
        let began = Instant::now();
        assert!(await_ssh(&ssh, &vm, 300).is_ok());
        assert!(began.elapsed() < Duration::from_secs(3));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn run_waits_for_a_vm_that_is_still_booting_then_gives_up() {
        let (paths, root) = scratch("await-new");
        let vm = closed_port_vm(&paths, 1);
        let Ok(ssh) = Ssh::for_vm(&vm) else { return };
        let began = Instant::now();
        let err = await_ssh(&ssh, &vm, 2).unwrap_err().to_string();
        assert!(err.contains("did not accept SSH within 2s"), "{err}");
        // The limit is in whole seconds, so how long this took depends on where in
        // a second it started; all that can be said is that it gave up.
        assert!(began.elapsed() < Duration::from_secs(10));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn records_from_before_booted_before_existed_count_as_booted() {
        let (paths, root) = scratch("booted-default");
        let dir = fake_vm(&paths, "ubuntu", "26.04", 10, None);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("vm.json")).unwrap()).unwrap();
        json.as_object_mut().unwrap().remove("booted_before");
        std::fs::write(dir.join("vm.json"), serde_json::to_vec(&json).unwrap()).unwrap();
        let vm = vm::load(&paths, "ubuntu").unwrap().unwrap();
        assert!(
            vm.state.booted_before,
            "an old VM must not claim a first boot"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_whpx_profile_is_remembered_in_the_vm_record() {
        let (paths, root) = scratch("whpx-profile-roundtrip");
        fake_vm(&paths, "ubuntu", "26.04", 10, None);
        let mut vm = vm::load(&paths, "ubuntu").unwrap().unwrap();
        assert_eq!(vm.state.whpx_profile, None);
        for profile in [WhpxProfile::Compat, WhpxProfile::Legacy] {
            vm.state.whpx_profile = Some(profile);
            vm.save().unwrap();
            let again = vm::load(&paths, "ubuntu").unwrap().unwrap();
            assert_eq!(again.state.whpx_profile, Some(profile));
        }
        let json = std::fs::read_to_string(vm.dir.join("vm.json")).unwrap();
        assert!(json.contains("\"whpx_profile\": \"legacy\""), "{json}");
        assert!(!json.contains("whpx_irqchip"), "{json}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Edit the `vm.json` that `fake_vm` wrote in `dir`.
    fn edit_record(
        dir: &std::path::Path,
        edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
    ) {
        let path = dir.join("vm.json");
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        edit(json.as_object_mut().unwrap());
        std::fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    }

    /// Edit the record `fake_vm` wrote and load it again.
    fn load_edited(
        name: &str,
        edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
    ) -> Option<WhpxProfile> {
        let (paths, root) = scratch(name);
        let dir = fake_vm(&paths, "ubuntu", "26.04", 10, None);
        edit_record(&dir, edit);
        let vm = vm::load(&paths, "ubuntu").unwrap().unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        vm.state.whpx_profile
    }

    #[test]
    fn records_with_no_whpx_field_load_with_no_profile() {
        let profile = load_edited("whpx-profile-none", |m| {
            m.remove("whpx_profile");
            assert!(!m.contains_key("whpx_irqchip"));
        });
        assert_eq!(profile, None);
    }

    #[test]
    fn records_with_the_earlier_whpx_irqchip_key_still_load() {
        for old in ["default", "off"] {
            let profile = load_edited("whpx-profile-old-key", |m| {
                m.remove("whpx_profile");
                m.insert("whpx_irqchip".into(), old.into());
            });
            assert_eq!(profile, None, "{old}");
        }
    }

    #[test]
    fn rmi_deletes_the_image_and_reports_the_space() {
        let (paths, root) = scratch("rmi-ok");
        let image = fake_image(&paths, "ubuntu", "24.04", 7000);
        let other_version = fake_image(&paths, "ubuntu", "26.04", 10);
        let other_distro = fake_image(&paths, "debian", "13", 10);
        // A VM with its own disk copy does not hold the image.
        let vm = fake_vm(&paths, "ubuntu", "24.04", 20, None);

        let freed = remove_image(&paths, &rref("ubuntu:24.04"), Arch::Aarch64).unwrap();
        assert!(freed >= 7000, "freed {freed}");
        assert!(!image.exists());
        assert!(other_version.join("disk.qcow2").exists());
        assert!(other_distro.join("disk.qcow2").exists());
        assert!(vm.join("disk.qcow2").exists(), "VMs are untouched");
        // The version directory went with it; the distro's other version stays.
        assert!(!paths.images().join("ubuntu/24.04").exists());
        assert!(paths.images().join("ubuntu/26.04").is_dir());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// An overlay VM on the (aarch64) image `ubuntu:24.04`, and the image.
    fn overlay_vm(paths: &Paths) -> (PathBuf, PathBuf) {
        let image = fake_image(paths, "ubuntu", "24.04", 100);
        let dir = paths.vm_dir("ubuntu");
        std::fs::create_dir_all(&dir).unwrap();
        let state = VmState {
            version: "24.04".into(),
            overlay: true,
            ..crate::testutil::vm_state("ubuntu")
        };
        std::fs::write(dir.join("vm.json"), serde_json::to_vec(&state).unwrap()).unwrap();
        std::fs::write(dir.join("disk.qcow2"), vec![0u8; 7]).unwrap();
        (image, dir)
    }

    #[test]
    fn rmi_of_an_image_under_a_vm_refuses_and_keeps_everything() {
        let (paths, root) = scratch("rmi-busy");
        let (image, vm) = overlay_vm(&paths);
        let err = remove_image(&paths, &rref("ubuntu:24.04"), Arch::Aarch64)
            .unwrap_err()
            .to_string();
        assert!(err.contains("base of the VM 'ubuntu'"), "{err}");
        assert!(err.contains("vmmbox rm ubuntu"), "{err}");
        assert!(image.join("disk.qcow2").is_file() && image.join("meta.json").is_file());
        assert!(vm.join("vm.json").is_file());

        // Removing the VM never touches the image; then the image can go.
        remove_vm(&paths, &rref("ubuntu"), false).unwrap();
        assert!(!vm.exists());
        assert!(image.join("disk.qcow2").is_file() && image.join("meta.json").is_file());
        let freed = remove_image(&paths, &rref("ubuntu:24.04"), Arch::Aarch64).unwrap();
        assert!(freed >= 100, "freed {freed}");
        assert!(!image.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_the_image_under_the_vm_is_held() {
        let (paths, root) = scratch("rmi-other");
        overlay_vm(&paths);
        let other = fake_image(&paths, "ubuntu", "26.04", 10);
        // Another version, or another architecture, is not under the VM.
        assert!(remove_image(&paths, &rref("ubuntu:26.04"), Arch::Aarch64).is_ok());
        assert!(!other.exists());
        assert!(remove_image(&paths, &rref("ubuntu:24.04"), Arch::X86_64).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_wait_after_login_checks_the_share_in_the_same_login() {
        let mut s = crate::testutil::vm_state("ubuntu");
        s.home_shared = true;
        s.host_home = "/home/it's me".into();
        assert_eq!(
            ready_command(&s),
            "[ -e /etc/cloud/cloud-init.disabled ] || sudo -n timeout 300 cloud-init status --wait; mountpoint -q '/home/it'\\''s me'"
        );
        s.home_shared = false;
        assert_eq!(
            ready_command(&s),
            "[ -e /etc/cloud/cloud-init.disabled ] || sudo -n timeout 300 cloud-init status --wait"
        );
    }

    #[test]
    fn a_later_boot_asks_the_readiness_in_the_login_that_proves_ssh_works() {
        let mut s = crate::testutil::vm_state("ubuntu");
        s.home_shared = true;
        s.host_home = "/home/it's me".into();
        assert_eq!(
            quick_ready_command(&s),
            "[ -e /etc/cloud/cloud-init.disabled ] || exit 99; mountpoint -q '/home/it'\\''s me'"
        );
        s.home_shared = false;
        assert_eq!(
            quick_ready_command(&s),
            "[ -e /etc/cloud/cloud-init.disabled ] || exit 99; true"
        );
    }

    #[test]
    fn rmi_prunes_directories_left_empty_but_not_others() {
        let (paths, root) = scratch("rmi-prune");
        fake_image(&paths, "debian", "13", 10);
        remove_image(&paths, &rref("debian"), Arch::Aarch64).unwrap();
        assert!(!paths.images().join("debian").exists());
        assert!(paths.images().is_dir(), "the store itself stays");
        assert!(Images::new(&paths).list().unwrap().is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rmi_without_a_version_means_the_default_one() {
        let (paths, root) = scratch("rmi-default");
        let default = rref("ubuntu").version_or_default();
        let other = if default == "24.04" { "26.04" } else { "24.04" };
        let image = fake_image(&paths, "ubuntu", &default, 10);
        let kept = fake_image(&paths, "ubuntu", other, 10);
        remove_image(&paths, &rref("ubuntu"), Arch::Aarch64).unwrap();
        assert!(!image.exists());
        assert!(kept.join("disk.qcow2").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rmi_of_an_image_that_is_not_there_says_what_is() {
        let (paths, root) = scratch("rmi-missing");
        let err = remove_image(&paths, &rref("fedora:44"), Arch::Aarch64)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no image fedora:44") && err.contains("vmmbox images"),
            "{err}"
        );

        fake_image(&paths, "fedora", "43", 10);
        let err = remove_image(&paths, &rref("fedora:44"), Arch::Aarch64)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no image fedora:44")
                && err.contains("pulled: 43")
                && err.contains("rmi fedora:43"),
            "{err}"
        );
        assert!(paths.image_dir("fedora", "43", "aarch64").is_dir());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rmi_removes_an_image_whose_variant_is_no_longer_offered() {
        let (paths, root) = scratch("rmi-dropped");
        let image = fake_image(&paths, "agenticlinux", "dropped-kde", 10);
        let r = ImageRef::existing("agenticlinux:dropped-kde").unwrap();
        remove_image(&paths, &r, Arch::Aarch64).unwrap();
        assert!(!image.exists());
        // no way out of the store, and no alias of another directory
        for bad in ["..", ".", "", "a/b", "a\\b", "C:", "BASE", "base."] {
            assert!(
                ImageRef::existing(&format!("agenticlinux:{bad}")).is_err(),
                "{bad:?}"
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rmi_removes_a_partial_download() {
        let (paths, root) = scratch("rmi-partial");
        let dir = paths.image_dir("ubuntu", "24.04", "aarch64");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("disk.qcow2.part"), vec![0u8; 3000]).unwrap();
        let freed = remove_image(&paths, &rref("ubuntu:24.04"), Arch::Aarch64).unwrap();
        assert!(freed >= 3000, "freed {freed}");
        assert!(!dir.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rmi_never_follows_a_symlink_out_of_the_store() {
        let (paths, root) = scratch("rmi-symlink");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("24.04/aarch64")).unwrap();
        std::fs::write(elsewhere.join("24.04/aarch64/precious.txt"), b"keep me").unwrap();
        std::fs::create_dir_all(paths.images()).unwrap();

        // The distro directory is a symlink...
        std::os::unix::fs::symlink(&elsewhere, paths.images().join("ubuntu")).unwrap();
        let err = remove_image(&paths, &rref("ubuntu:24.04"), Arch::Aarch64)
            .unwrap_err()
            .to_string();
        assert!(err.contains("refusing"), "{err}");
        assert!(elsewhere.join("24.04/aarch64/precious.txt").exists());
        std::fs::remove_file(paths.images().join("ubuntu")).unwrap();

        // ...and so is the image directory itself.
        std::fs::create_dir_all(paths.images().join("debian/13")).unwrap();
        std::os::unix::fs::symlink(
            elsewhere.join("24.04/aarch64"),
            paths.images().join("debian/13/aarch64"),
        )
        .unwrap();
        assert!(remove_image(&paths, &rref("debian:13"), Arch::Aarch64).is_err());
        assert!(elsewhere.join("24.04/aarch64/precious.txt").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rm_deletes_the_vm_and_reports_the_space() {
        let (paths, root) = scratch("ok");
        let dir = fake_vm(&paths, "ubuntu", "26.04", 5000, None);
        // A pulled image and a neighbouring VM must survive.
        let image = paths.image_dir("ubuntu", "26.04", "aarch64");
        std::fs::create_dir_all(&image).unwrap();
        std::fs::write(image.join("disk.qcow2"), b"image").unwrap();
        let other = fake_vm(&paths, "debian", "13", 10, None);

        let freed = remove_vm(&paths, &rref("ubuntu"), false).unwrap();
        assert!(freed >= 5000, "freed {freed}");
        assert!(!dir.exists());
        assert!(image.join("disk.qcow2").exists(), "the image is kept");
        assert!(other.join("vm.json").exists(), "other VMs are untouched");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rm_unknown_vm_and_wrong_version() {
        let (paths, root) = scratch("unknown");
        let err = remove_vm(&paths, &rref("ubuntu"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no VM named 'ubuntu'"), "{err}");

        let dir = fake_vm(&paths, "ubuntu", "24.04", 10, None);
        let err = remove_vm(&paths, &rref("ubuntu:26.04"), false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ubuntu:24.04") && err.contains("vmmbox rm ubuntu"),
            "{err}"
        );
        assert!(dir.exists(), "a version mismatch must not delete anything");
        // Naming the right version works.
        remove_vm(&paths, &rref("ubuntu:24.04"), false).unwrap();
        assert!(!dir.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rm_unreadable_record_needs_force() {
        let (paths, root) = scratch("corrupt");
        let dir = paths.vm_dir("fedora");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("vm.json"), b"{ not json").unwrap();
        std::fs::write(dir.join("disk.qcow2"), vec![0u8; 100]).unwrap();

        let err = format!(
            "{:#}",
            remove_vm(&paths, &rref("fedora"), false).unwrap_err()
        );
        assert!(err.contains("rm -f fedora"), "{err}");
        assert!(dir.exists());

        assert!(remove_vm(&paths, &rref("fedora"), true).unwrap() >= 100);
        assert!(!dir.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Run only by `fake_qemu`: a process that just sits there.
    #[cfg(unix)]
    #[test]
    #[ignore = "helper process for the rm tests, not a test"]
    fn fake_qemu_sleeper() {
        std::thread::sleep(Duration::from_secs(60));
    }

    /// A long-running process whose name contains "qemu", so vmmbox takes it
    /// for the VM. It is a copy of this test executable (a system binary such as
    /// `sleep` cannot be copied and run on macOS), sent to sleep.
    #[cfg(unix)]
    fn fake_qemu(root: &std::path::Path) -> std::process::Child {
        use std::process::Stdio;
        let bin = root.join("qemu-fake");
        std::fs::copy(std::env::current_exe().unwrap(), &bin).unwrap();
        let mut cmd = std::process::Command::new(&bin);
        cmd.args(["--ignored", "--exact", "commands::tests::fake_qemu_sleeper"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Another test forking while the copy was still open for writing makes
        // the first exec fail with "Text file busy". That passes in moments.
        let mut tries = 0;
        let mut child = loop {
            match cmd.spawn() {
                Ok(child) => break child,
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 200 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => panic!("starting the fake qemu: {e}"),
            }
        };
        // Wait until vmmbox itself recognises it.
        for _ in 0..100 {
            if crate::proc::is_qemu(child.id()) {
                return child;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("the fake qemu never showed up as a qemu process");
    }

    #[cfg(unix)]
    #[test]
    fn rm_refuses_a_running_vm_without_force() {
        let (paths, root) = scratch("running");
        let mut child = fake_qemu(&root);
        let dir = fake_vm(&paths, "ubuntu", "26.04", 10, Some(child.id()));

        let err = remove_vm(&paths, &rref("ubuntu"), false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("is running") && err.contains("rm -f ubuntu"),
            "{err}"
        );
        assert!(
            dir.join("disk.qcow2").exists(),
            "a running VM must not be touched"
        );
        let _ = child.kill();
        let _ = child.wait();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rm_never_follows_a_symlink_out_of_the_store() {
        let (paths, root) = scratch("symlink");
        // vms/ubuntu is a symlink to a directory elsewhere that has a valid
        // record, so loading succeeds; deleting must still be refused.
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let real = fake_vm(&paths, "debian", "13", 10, None);
        std::fs::copy(real.join("vm.json"), elsewhere.join("vm.json")).unwrap();
        std::fs::write(elsewhere.join("precious.txt"), b"keep me").unwrap();
        std::fs::remove_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&elsewhere, paths.vm_dir("debian")).unwrap();

        let err = remove_vm(&paths, &rref("debian"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a VM directory"), "{err}");
        assert!(
            elsewhere.join("precious.txt").exists(),
            "target of the symlink survived"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    const JSON_KEYS: [&str; 24] = [
        "name",
        "image",
        "distro",
        "version",
        "arch",
        "status",
        "pid",
        "started_at",
        "ssh_host",
        "ssh_port",
        "user",
        "uid",
        "gid",
        "guest_home",
        "host_home",
        "home_shared",
        "key",
        "known_hosts",
        "cpus",
        "memory_bytes",
        "disk_bytes",
        "disk_used_bytes",
        "adb_host",
        "adb_port",
    ];

    fn parse_list(json: &str) -> Vec<serde_json::Value> {
        // `from_str` rejects anything after the array, so this also proves
        // there is no trailing text.
        match serde_json::from_str(json).unwrap() {
            serde_json::Value::Array(list) => list,
            other => panic!("not an array: {other}"),
        }
    }

    #[test]
    fn json_of_a_stopped_vm() {
        let (paths, root) = scratch("json-stopped");
        fake_vm(&paths, "agenticlinux", "base", 4096, None);
        let vms = vm::list(&paths).unwrap();
        let out = ps_json(&vms, true).unwrap();
        let list = parse_list(&out);
        assert_eq!(list.len(), 1);
        let dir = root.join("vms").join("agenticlinux");
        let want = serde_json::json!({
            "name": "agenticlinux",
            "image": "agenticlinux:base",
            "distro": "agenticlinux",
            "version": "base",
            "arch": "aarch64",
            "status": "stopped",
            "pid": null,
            "started_at": null,
            "ssh_host": "127.0.0.1",
            "ssh_port": null,
            "user": "me",
            "uid": 501,
            "gid": 20,
            "guest_home": "/home/me",
            "host_home": "/Users/me",
            "home_shared": true,
            "key": dir.join("id_ed25519").to_str().unwrap(),
            "known_hosts": dir.join("known_hosts").to_str().unwrap(),
            "cpus": 4,
            "memory_bytes": 1u64 << 30,
            "disk_bytes": 1u64 << 30,
            "disk_used_bytes": 4096,
            "adb_host": "127.0.0.1",
            "adb_port": null,
        });
        assert_eq!(list[0], want);
        let mut keys: Vec<&str> = list[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut documented = JSON_KEYS.to_vec();
        keys.sort_unstable();
        documented.sort_unstable();
        assert_eq!(keys, documented, "exactly the documented keys");
        assert!(out.contains(r#""pid":null"#), "{out}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn json_keys_come_out_in_the_documented_order() {
        let (paths, root) = scratch("json-order");
        fake_vm(&paths, "ubuntu", "26.04", 10, None);
        let vms = vm::list(&paths).unwrap();
        let out = ps_json(&vms, true).unwrap();
        let mut at = 0;
        for key in JSON_KEYS {
            let found = out[at..]
                .find(&format!("\"{key}\":"))
                .unwrap_or_else(|| panic!("{key} missing or out of order in {out}"));
            at += found + key.len();
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn json_of_a_running_vm() {
        let (paths, root) = scratch("json-running");
        let mut child = fake_qemu(&root);
        fake_vm(&paths, "ubuntu", "26.04", 10, Some(child.id()));
        let mut vm = vm::load(&paths, "ubuntu").unwrap().unwrap();
        vm.state.started_at = Some(1_700_000_000);
        vm.save().unwrap();
        let vms = vm::list(&paths).unwrap();

        // Running VMs show with and without `--all`.
        for all in [false, true] {
            let list = parse_list(&ps_json(&vms, all).unwrap());
            assert_eq!(list.len(), 1);
            let v = &list[0];
            assert_eq!(v["status"], "running");
            assert_eq!(v["pid"], child.id());
            assert_eq!(v["started_at"], 1_700_000_000u64);
            assert_eq!(v["ssh_host"], "127.0.0.1");
            assert_eq!(v["ssh_port"], 2222);
            assert_eq!(v["image"], "ubuntu:26.04");
            assert_eq!(v["disk_used_bytes"], 10);
        }
        let _ = child.kill();
        let _ = child.wait();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn json_lists_stopped_vms_only_with_all_and_nulls_what_never_ran() {
        let (paths, root) = scratch("json-all");
        fake_vm(&paths, "ubuntu", "26.04", 10, None);
        let dir = fake_vm(&paths, "debian", "13", 10, None);
        edit_record(&dir, |m| {
            m.insert("cpus".into(), 0.into());
            m.insert("memory_bytes".into(), 0.into());
        });
        let vms = vm::list(&paths).unwrap();

        assert_eq!(ps_json(&vms, false).unwrap(), "[]");
        let list = parse_list(&ps_json(&vms, true).unwrap());
        let names: Vec<_> = list.iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["debian", "ubuntu"]);
        assert!(list[0]["cpus"].is_null() && list[0]["memory_bytes"].is_null());
        assert_eq!(list[1]["cpus"], 4);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn json_disk_used_is_null_when_the_disk_cannot_be_read() {
        let (paths, root) = scratch("json-no-disk");
        let dir = fake_vm(&paths, "ubuntu", "26.04", 10, None);
        std::fs::remove_file(dir.join("disk.qcow2")).unwrap();
        let vms = vm::list(&paths).unwrap();
        let out = ps_json(&vms, true).unwrap();
        let list = parse_list(&out);
        assert!(list[0]["disk_used_bytes"].is_null(), "{out}");
        assert!(out.contains(r#""disk_used_bytes":null"#), "{out}");
        assert_eq!(list[0]["disk_bytes"], 1u64 << 30);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn json_of_no_vms_is_an_empty_array_and_nothing_else() {
        let (paths, root) = scratch("json-empty");
        let vms = vm::list(&paths).unwrap();
        for all in [false, true] {
            let out = ps_json(&vms, all).unwrap();
            assert_eq!(out, "[]");
            assert!(parse_list(&out).is_empty());
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn json_output_is_one_line_without_human_text() {
        let (paths, root) = scratch("json-clean");
        fake_vm(&paths, "ubuntu", "26.04", 10, None);
        let vms = vm::list(&paths).unwrap();
        for all in [false, true] {
            let out = ps_json(&vms, all).unwrap();
            assert!(out.starts_with('[') && out.ends_with(']'), "{out}");
            assert!(!out.contains('\n'), "{out}");
            for hint in ["No VMs", "No running", "Create one", "vmmbox ls"] {
                assert!(!out.contains(hint), "{out}");
            }
            parse_list(&out);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn json_paths_are_absolute_and_survive_spaces_and_bad_utf8() {
        let rel = VmJson::new(&Vm {
            dir: PathBuf::from("rel dir/vms/ubuntu"),
            state: VmState {
                cpus: 0,
                ..crate::testutil::vm_state("ubuntu")
            },
        })
        .unwrap();
        assert!(std::path::Path::new(&rel.key).is_absolute(), "{}", rel.key);
        assert!(
            std::path::Path::new(&rel.key).ends_with("rel dir/vms/ubuntu/id_ed25519"),
            "{}",
            rel.key
        );
        assert!(rel.known_hosts.ends_with("known_hosts"));
        assert_eq!(rel.status, "stopped");
        assert_eq!(rel.cpus, None);

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bad = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\xff dir"));
            let out = absolute_lossy(bad).unwrap();
            assert_eq!(out, "/tmp/\u{fffd} dir");
        }
    }

    #[test]
    fn free_port_is_usable() {
        // The port is released before it is returned, so another test binding
        // port 0 can take it in between. That race is inherent in picking a free
        // port; a few tries make the test about the function, not the race.
        let usable = (0..10).any(|_| {
            let p = free_port().unwrap();
            p > 0 && TcpListener::bind(("127.0.0.1", p)).is_ok()
        });
        assert!(usable);
    }
}
