//! Locating QEMU, building its command line, and launching it detached.
//!
//! Guests are always hardware-accelerated (KVM / HVF / WHPX) and always the
//! host's own architecture; there is no TCG fallback.

use crate::host::{Accel, Arch, Os, Platform};
use crate::paths::Paths;
use crate::qmp::Endpoint;
use crate::share::HOME_TAG;
use crate::tools::{exe_name, find_binary};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// Escape a value for QEMU's `key=value,key=value` option syntax,
/// where a literal comma is written `,,`.
pub fn escape(s: &str) -> String {
    s.replace(',', ",,")
}

/// The `-audiodev` options for QEMU's PulseAudio backend, or `None` when there
/// is no server for it to reach.
///
/// Without `server=` QEMU requires `<runtime dir>/pulse/pid`, which a server
/// started on demand (PipeWire's, usually) has not written yet. Naming its
/// socket lets QEMU connect and start it. A set `PULSE_SERVER` is passed on.
fn pulse_backend(
    server: Option<&str>,
    runtime_dir: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> Option<String> {
    if let Some(server) = server {
        return Some(format!("pa,server={}", escape(server)));
    }
    let pulse = runtime_dir?.join("pulse");
    if exists(&pulse.join("pid")) {
        return Some("pa".to_string());
    }
    let socket = pulse.join("native");
    if !exists(&socket) {
        return None;
    }
    // A lossy path would name another socket.
    Some(format!("pa,server=unix:{}", escape(socket.to_str()?)))
}

fn host_pulse_backend() -> Option<String> {
    let server = std::env::var("PULSE_SERVER").ok().filter(|s| !s.is_empty());
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from);
    pulse_backend(server.as_deref(), runtime_dir.as_deref(), |p| p.exists())
}

/// Where package managers put QEMU when it isn't on PATH.
fn well_known_dirs(os: Os) -> Vec<PathBuf> {
    match os {
        Os::Mac => ["/opt/homebrew/bin", "/opt/local/bin"]
            .map(PathBuf::from)
            .to_vec(),
        Os::Linux => ["/usr/bin", "/usr/local/bin", "/usr/libexec"]
            .map(PathBuf::from)
            .to_vec(),
        Os::Windows => {
            let mut dirs = Vec::new();
            for var in ["ProgramFiles", "ProgramW6432"] {
                if let Some(p) = std::env::var_os(var) {
                    dirs.push(PathBuf::from(p).join("qemu"));
                }
            }
            if let Some(p) = std::env::var_os("LOCALAPPDATA") {
                dirs.push(PathBuf::from(p).join("Programs").join("qemu"));
            }
            if let Some(p) = std::env::var_os("USERPROFILE") {
                dirs.push(PathBuf::from(p).join("scoop/apps/qemu/current"));
            }
            dirs
        }
    }
}

fn install_hint(os: Os, arch: Arch) -> String {
    match os {
        Os::Mac => "brew install qemu".into(),
        Os::Linux => match arch {
            Arch::X86_64 => "install QEMU, e.g. `sudo apt install qemu-system-x86 qemu-utils`, \
                             `sudo dnf install qemu-system-x86-core qemu-img` (Fedora) or \
                             `sudo dnf install qemu-kvm` (RHEL family)"
                .into(),
            Arch::Aarch64 => {
                "install qemu-system-aarch64 and qemu-img (RHEL family: qemu-kvm)".into()
            }
        },
        Os::Windows => "winget install SoftwareFreedomConservancy.QEMU".into(),
    }
}

/// What the emulator is called, best name first. RHEL-family distros install it
/// only as `/usr/libexec/qemu-kvm`.
fn system_names(os: Os, arch: Arch) -> Vec<String> {
    let mut names = vec![format!("qemu-system-{}", arch.as_str())];
    if os == Os::Linux {
        names.push("qemu-kvm".into());
    }
    names
}

/// The first of `names` found, trying every directory for one name before the
/// next. Absolute, because QEMU is started in the VM's directory.
fn find_first(names: &[String], own: &[PathBuf], extra: &[PathBuf]) -> Option<PathBuf> {
    let found = names.iter().find_map(|n| find_binary(n, own, extra))?;
    Some(std::path::absolute(&found).unwrap_or(found))
}

pub struct Qemu {
    pub system: PathBuf,
    pub img: PathBuf,
    /// Put on `PATH` for QEMU and qemu-img only: the bundle's `bin/` on Windows, for its DLLs.
    path_dir: Option<PathBuf>,
    devices: std::cell::OnceCell<String>,
}

/// Where [`Qemu::locate`] looks for QEMU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Search {
    /// vmmbox's own `bin/`, then the system.
    OwnThenSystem,
    /// Only vmmbox's own `bin/` (`VMMBOX_QEMU_ARCHIVE`).
    OwnOnly,
    /// Only the system (`VMMBOX_QEMU=system`).
    SystemOnly,
}

/// The directory to put on `PATH` for a QEMU at `system`: vmmbox's own `bin/`
/// on Windows, for the DLLs beside the programs. Other bundles use relative run paths.
fn path_dir_for(os: Os, system: &Path, own_bin: &Path) -> Option<PathBuf> {
    let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    (os == Os::Windows && system.parent().is_some_and(|d| same(d, own_bin)))
        .then(|| own_bin.to_path_buf())
}

/// `PATH` with `dir` in front of `current`.
fn path_with(dir: &Path, current: Option<std::ffi::OsString>) -> std::ffi::OsString {
    let mut dirs = vec![dir.to_path_buf()];
    if let Some(current) = current {
        dirs.extend(std::env::split_paths(&current));
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| dir.as_os_str().to_os_string())
}

/// How guest audio reaches the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Audio {
    /// QEMU `-audiodev` options without the id, e.g. `coreaudio`.
    pub backend: String,
    /// virtio-sound if the QEMU build has it, otherwise an Intel HDA codec.
    pub virtio: bool,
}

/// A paravirtual GPU: backed by the host's real one (virtio-gpu with
/// virglrenderer; Linux hosts only, elsewhere upstream QEMU cannot give a
/// Linux guest an accelerated GPU), or a plain display on any host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gpu {
    /// The DRM render node QEMU draws on, e.g. `/dev/dri/renderD128`; `None`
    /// for a plain, unaccelerated display.
    pub render_node: Option<PathBuf>,
    /// Vulkan (Venus) as well as OpenGL (virgl).
    pub vulkan: bool,
}

impl Gpu {
    pub fn describe(&self) -> String {
        let Some(node) = &self.render_node else {
            return "2D display, not accelerated".into();
        };
        format!(
            "{} via {}",
            if self.vulkan {
                "Vulkan and OpenGL"
            } else {
                "OpenGL"
            },
            node.display()
        )
    }
}

/// What the host and its QEMU can do for a GPU; see [`plan_gpu`].
#[derive(Debug, Default)]
struct GpuHost {
    /// [`plain_gpu_device`] exists; only looked up for [`GpuMode::Plain`].
    plain_device: bool,
    /// `virtio-gpu-gl-pci` exists (QEMU was built with virglrenderer).
    gl_device: bool,
    /// The `egl-headless` display exists.
    egl_headless: bool,
    /// The GL device has the `venus` option (virglrenderer 1.0 or newer).
    venus_option: bool,
    /// Host kernel (major, minor).
    kernel: Option<(u32, u32)>,
    /// Render nodes this user can open for reading and writing.
    render_nodes: Vec<PathBuf>,
}

/// The oldest kernel on which virglrenderer can pass Vulkan through (host
/// blob memory), per the QEMU documentation.
const VENUS_MIN_KERNEL: (u32, u32) = (6, 13);

/// How to treat the GPU, from `VMMBOX_GPU`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GpuMode {
    Auto,
    /// `none`: no GPU device.
    Off,
    /// `opengl`: no Vulkan, e.g. if Venus misbehaves on this host.
    OpenGl,
    /// `2d`: a plain display without acceleration, on any host.
    Plain,
}

fn gpu_mode(value: Option<&str>) -> GpuMode {
    match value {
        Some("none") => GpuMode::Off,
        Some("opengl") => GpuMode::OpenGl,
        Some("2d") => GpuMode::Plain,
        _ => GpuMode::Auto,
    }
}

/// The warning for a `VMMBOX_GPU` that [`gpu_mode`] does not know.
fn gpu_mode_warning(value: Option<&str>) -> Option<String> {
    match value {
        None | Some("" | "none" | "opengl" | "2d") => None,
        Some(other) => Some(format!(
            "warning: VMMBOX_GPU is '{other}', which is ignored; it can be one of: none, opengl, 2d"
        )),
    }
}

/// The unaccelerated GPU. On Arm not the PCI one: it is never the boot display
/// there, and GDM waits 10 s for a better one before it shows a login screen.
fn plain_gpu_device(arch: Arch) -> &'static str {
    match arch {
        Arch::Aarch64 => "virtio-gpu-device",
        Arch::X86_64 => "virtio-gpu-pci",
    }
}

/// `6.13.0-generic` -> (6, 13).
fn parse_kernel(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    let minor: String = parts
        .next()?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Some((major, minor.parse().ok()?))
}

/// Decide whether the guest gets a GPU. `Err` carries the reason it does not,
/// which `vmmbox run <distro>` shows.
///
/// A GPU QEMU cannot use is worse than none: without a usable render node QEMU
/// refuses to start at all. So every requirement is checked up front.
fn plan_gpu(platform: Platform, mode: GpuMode, host: &GpuHost) -> std::result::Result<Gpu, String> {
    let os = platform.os;
    if mode == GpuMode::Plain {
        if !host.plain_device {
            return Err(format!(
                "none (this QEMU has no {})",
                plain_gpu_device(platform.arch)
            ));
        }
        return Ok(Gpu {
            render_node: None,
            vulkan: false,
        });
    }
    if os != Os::Linux {
        return Err(format!(
            "none (QEMU cannot give a Linux guest an accelerated GPU on {})",
            os.name()
        ));
    }
    if mode == GpuMode::Off {
        return Err("none (disabled by VMMBOX_GPU)".into());
    }
    if !host.gl_device {
        return Err("none (this QEMU was built without virglrenderer)".into());
    }
    if !host.egl_headless {
        return Err("none (this QEMU has no egl-headless display)".into());
    }
    let Some(node) = host.render_nodes.first() else {
        return Err(
            "none (no usable /dev/dri/renderD*; is your user in the 'render' group?)".into(),
        );
    };
    let vulkan = mode == GpuMode::Auto
        && host.venus_option
        && host.kernel.is_some_and(|k| k >= VENUS_MIN_KERNEL);
    Ok(Gpu {
        render_node: Some(node.clone()),
        vulkan,
    })
}

fn usable_render_nodes() -> Vec<PathBuf> {
    let Ok(dir) = std::fs::read_dir("/dev/dri") else {
        return Vec::new();
    };
    let mut nodes: Vec<PathBuf> = dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("renderD"))
        })
        .filter(|p| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(p)
                .is_ok()
        })
        .collect();
    nodes.sort();
    nodes
}

pub struct Firmware {
    pub code: PathBuf,
    pub vars_template: PathBuf,
}

impl Qemu {
    pub(crate) fn new(system: PathBuf, img: PathBuf, path_dir: Option<PathBuf>) -> Self {
        Self {
            system,
            img,
            path_dir,
            devices: std::cell::OnceCell::new(),
        }
    }

    /// A command that runs `program` (QEMU or qemu-img) with `path_dir` on `PATH`.
    fn command(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        if let Some(dir) = &self.path_dir {
            cmd.env("PATH", path_with(dir, std::env::var_os("PATH")));
        }
        cmd
    }

    /// Find QEMU where `search` says; the system means `PATH`, then the usual
    /// package-manager locations.
    pub fn locate(platform: Platform, paths: &Paths, search: Search) -> Result<Self> {
        let own_bin = paths.bin();
        let names = system_names(platform.os, platform.arch);
        let own: &[PathBuf] = if search == Search::SystemOnly {
            &[]
        } else {
            std::slice::from_ref(&own_bin)
        };
        let extra = well_known_dirs(platform.os);
        let system = match search {
            Search::OwnOnly => names
                .iter()
                .map(|n| own_bin.join(exe_name(n)))
                .find(|p| p.is_file())
                .with_context(|| {
                    format!(
                        "{} is not in {}; run `vmmbox setup` to install it",
                        names[0],
                        own_bin.display()
                    )
                })?,
            Search::OwnThenSystem | Search::SystemOnly => find_first(&names, own, &extra)
                .with_context(|| {
                    format!(
                        "{} not found on PATH. Install QEMU: {}",
                        names[0],
                        install_hint(platform.os, platform.arch)
                    )
                })?,
        };
        // Prefer the qemu-img shipped next to the emulator.
        let img = system
            .parent()
            .map(|d| d.join(exe_name("qemu-img")))
            .filter(|p| p.is_file());
        let img = match (img, search) {
            (Some(img), _) => img,
            (None, Search::OwnOnly) => bail!("qemu-img is not in {}", own_bin.display()),
            (None, _) => find_binary("qemu-img", own, &extra).with_context(|| {
                format!(
                    "qemu-img not found. Install QEMU: {}",
                    install_hint(platform.os, platform.arch)
                )
            })?,
        };
        let path_dir = path_dir_for(platform.os, &system, &own_bin);
        Ok(Self::new(system, img, path_dir))
    }

    fn run_help(&self, args: &[&str]) -> String {
        self.command(&self.system)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map(|o| {
                let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
                s.push_str(&String::from_utf8_lossy(&o.stderr));
                s
            })
            .unwrap_or_default()
    }

    /// Ensure this QEMU build can use the host's hardware accelerator.
    pub fn require_accel(&self, accel: Accel) -> Result<()> {
        let out = self.run_help(&["-accel", "help"]);
        if out.lines().any(|l| l.trim() == accel.name()) {
            Ok(())
        } else if out.trim().is_empty() {
            // Some third-party Windows builds print nothing: broken, not unaccelerated.
            bail!(
                "{} printed nothing for `-accel help`: this QEMU build is broken; install a \
                 working one",
                self.system.display()
            )
        } else {
            bail!(
                "this QEMU build ({}) does not support the {} accelerator",
                self.system.display(),
                accel.name().to_uppercase()
            )
        }
    }

    pub fn has_device(&self, name: &str) -> bool {
        self.devices
            .get_or_init(|| self.run_help(&["-device", "help"]))
            .lines()
            .any(|l| l.starts_with(&format!("name \"{name}\"")))
    }

    /// Whether this build can attach a virtio-fs device (vhost-user and a shareable RAM backend).
    pub fn supports_virtiofs(&self, os: Os) -> bool {
        let backend = ram_backend(os);
        self.has_device("vhost-user-fs-pci")
            && self
                .run_help(&["-object", "help"])
                .lines()
                .any(|l| l.trim() == backend)
    }

    /// How to give the guest a host-accelerated GPU, or why it gets none.
    /// `VMMBOX_GPU=none` turns it off; `VMMBOX_GPU=opengl` leaves out Vulkan;
    /// `VMMBOX_GPU=2d` is a plain display instead.
    pub fn gpu(&self, platform: Platform) -> std::result::Result<Gpu, String> {
        let value = std::env::var_os("VMMBOX_GPU").map(|v| v.to_string_lossy().into_owned());
        let mode = gpu_mode(value.as_deref());
        if let Some(warning) = gpu_mode_warning(value.as_deref()) {
            eprintln!("{warning}");
        }
        if mode == GpuMode::Plain {
            let host = GpuHost {
                plain_device: self.has_device(plain_gpu_device(platform.arch)),
                ..GpuHost::default()
            };
            return plan_gpu(platform, mode, &host);
        }
        // Don't ask QEMU anything on hosts that can never have one.
        if platform.os != Os::Linux || mode == GpuMode::Off {
            return plan_gpu(platform, mode, &GpuHost::default());
        }
        let gl_device = self.has_device("virtio-gpu-gl-pci");
        let host = GpuHost {
            plain_device: false,
            gl_device,
            egl_headless: self
                .run_help(&["-display", "help"])
                .lines()
                .any(|l| l.trim() == "egl-headless"),
            venus_option: gl_device
                && self
                    .run_help(&["-device", "virtio-gpu-gl-pci,help"])
                    .contains("venus="),
            kernel: std::fs::read_to_string("/proc/sys/kernel/osrelease")
                .ok()
                .and_then(|r| parse_kernel(&r)),
            render_nodes: usable_render_nodes(),
        };
        plan_gpu(platform, mode, &host)
    }

    /// Pick how to give the guest sound: the host OS's native audio backend
    /// that this QEMU build includes, with `VMMBOX_AUDIO` as an override
    /// (`none` disables sound; anything else is raw `-audiodev` options such as
    /// `wav,path=/tmp/out.wav`).
    pub fn audio(&self, os: Os) -> Option<Audio> {
        let backend = match std::env::var("VMMBOX_AUDIO") {
            Ok(v) if v == "none" => return None,
            Ok(v) if !v.is_empty() => v,
            _ => {
                let available = self.run_help(&["-audiodev", "help"]);
                let available: Vec<&str> = available.lines().map(str::trim).collect();
                let preferred: &[&str] = match os {
                    Os::Mac => &["coreaudio"],
                    Os::Linux => &["pipewire", "pa", "alsa"],
                    Os::Windows => &["wasapi", "dsound"],
                };
                preferred
                    .iter()
                    .filter(|b| available.contains(b))
                    .find_map(|&b| match b {
                        "pa" => host_pulse_backend(),
                        other => Some(other.to_string()),
                    })?
            }
        };
        let virtio = self.has_device("virtio-sound-pci");
        if !virtio && !self.has_device("hda-duplex") {
            return None;
        }
        Some(Audio { backend, virtio })
    }

    /// Directories QEMU searches for firmware and data files.
    fn data_dirs(&self, os: Os) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self
            .run_help(&["-L", "help"])
            .lines()
            .map(|l| PathBuf::from(l.trim()))
            .filter(|p| p.is_dir())
            .collect();
        if let Some(bin) = self
            .system
            .canonicalize()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            dirs.push(bin.join("../share/qemu"));
            dirs.push(bin.join("share")); // Windows installer layout
        }
        match os {
            Os::Mac => dirs.extend(["/opt/homebrew/share/qemu"].map(PathBuf::from)),
            Os::Linux => dirs.extend(
                [
                    "/usr/share/qemu",
                    "/usr/share/AAVMF",
                    "/usr/share/edk2/aarch64",
                    "/usr/share/qemu-efi-aarch64",
                ]
                .map(PathBuf::from),
            ),
            Os::Windows => {}
        }
        dirs
    }

    /// UEFI firmware (code image + variable-store template) for aarch64 guests.
    /// x86_64 guests boot with QEMU's bundled SeaBIOS and need none.
    pub fn firmware(&self, os: Os) -> Result<Firmware> {
        const PAIRS: &[(&str, &str)] = &[
            ("edk2-aarch64-code.fd", "edk2-arm-vars.fd"),
            ("AAVMF_CODE.fd", "AAVMF_VARS.fd"),
            ("QEMU_EFI-pflash.raw", "vars-template-pflash.raw"),
        ];
        for dir in self.data_dirs(os) {
            for (code, vars) in PAIRS {
                let (c, v) = (dir.join(code), dir.join(vars));
                if c.is_file() && v.is_file() {
                    return Ok(Firmware {
                        code: c,
                        vars_template: v,
                    });
                }
            }
        }
        bail!(
            "UEFI firmware for aarch64 guests (edk2-aarch64-code.fd) was not found; is QEMU fully installed?"
        )
    }

    /// Make `disk`, a qcow2 holding only what the guest writes, on `backing` (a
    /// `format` image, never written; a relative path is relative to `disk`'s
    /// directory). `bytes` is the virtual size, the backing image's if `None`.
    pub fn create_overlay(
        &self,
        backing: &Path,
        format: &str,
        disk: &Path,
        bytes: Option<u64>,
    ) -> Result<()> {
        let out = self
            .command(&self.img)
            .args(overlay_args(backing, format, disk, bytes))
            .output()
            .context("running qemu-img")?;
        if !out.status.success() {
            bail!(
                "qemu-img create failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Grow a qcow2 image's virtual size. The file itself stays small: qcow2
    /// only allocates clusters as the guest writes them.
    pub fn resize(&self, disk: &Path, bytes: u64) -> Result<()> {
        let out = self
            .command(&self.img)
            .args(["resize", "-f", "qcow2"])
            .arg(disk)
            .arg(bytes.to_string())
            .output()
            .context("running qemu-img")?;
        if !out.status.success() {
            bail!(
                "qemu-img resize failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}

/// The `qemu-img` arguments that make a qcow2 overlay of `bytes` on `backing`.
fn overlay_args(
    backing: &Path,
    format: &str,
    disk: &Path,
    bytes: Option<u64>,
) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = ["create", "-q", "-f", "qcow2", "-b"]
        .map(Into::into)
        .to_vec();
    a.extend([backing.into(), "-F".into(), format.into(), disk.into()]);
    a.extend(bytes.map(|b| b.to_string().into()));
    a
}

/// Copy a UEFI variable-store template, padding it to the 64 MiB flash size
/// that the aarch64 `virt` machine requires.
pub fn prepare_efi_vars(template: &Path, dest: &Path) -> Result<()> {
    const FLASH_SIZE: u64 = 64 << 20;
    std::fs::copy(template, dest)
        .with_context(|| format!("copying {} to {}", template.display(), dest.display()))?;
    let f = std::fs::OpenOptions::new().write(true).open(dest)?;
    if f.metadata()?.len() < FLASH_SIZE {
        f.set_len(FLASH_SIZE)?;
    }
    Ok(())
}

/// The QEMU object that makes guest RAM shareable with the virtio-fs server.
fn ram_backend(os: Os) -> &'static str {
    match os {
        Os::Linux => "memory-backend-memfd",
        _ => "memory-backend-shm",
    }
}

/// Overrides which WHPX profile is used.
pub const WHPX_PROFILE_ENV: &str = "VMMBOX_WHPX_PROFILE";

/// What WHPX prints when the CPU model it was given cannot be virtualised.
const WHPX_VP_EXIT_ERROR: &str = "WHPX: Unexpected VP exit code";

/// The machine, accelerator and CPU model of an x86_64 guest under WHPX; which
/// one boots depends on the host, so the one that reached SSH is recorded per VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WhpxProfile {
    /// `-cpu max` with QEMU's interrupt controller; tried first.
    Legacy,
    /// Haswell with WHPX's interrupt controller.
    Compat,
}

impl WhpxProfile {
    /// The `(machine, accelerator, cpu)` of the profile.
    fn parts(self) -> (&'static str, &'static str, &'static str) {
        match self {
            WhpxProfile::Legacy => ("q35", "whpx,kernel-irqchip=off", "max"),
            WhpxProfile::Compat => ("q35", "whpx", "Haswell"),
        }
    }
}

/// `VMMBOX_WHPX_PROFILE`: pin the profile, or let vmmbox choose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhpxMode {
    /// The remembered profile or `Legacy`, then `Compat` after a WHPX VP exit error.
    Auto,
    Legacy,
    Compat,
}

impl WhpxMode {
    pub fn parse(value: Option<&str>) -> Result<Self> {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("" | "auto") => Ok(WhpxMode::Auto),
            Some("legacy") => Ok(WhpxMode::Legacy),
            Some("compat") => Ok(WhpxMode::Compat),
            Some(other) => {
                bail!("{WHPX_PROFILE_ENV} is '{other}'; it must be one of: auto, legacy, compat")
            }
        }
    }

    pub fn from_env() -> Result<Self> {
        match std::env::var(WHPX_PROFILE_ENV) {
            Ok(v) => Self::parse(Some(&v)),
            Err(std::env::VarError::NotPresent) => Self::parse(None),
            Err(std::env::VarError::NotUnicode(_)) => {
                bail!(
                    "{WHPX_PROFILE_ENV} is not valid UTF-8; it must be one of: auto, legacy, compat"
                )
            }
        }
    }

    /// The profile for the first launch; an explicit mode beats the remembered one.
    pub fn first_choice(self, remembered: Option<WhpxProfile>) -> WhpxProfile {
        match self {
            WhpxMode::Legacy => WhpxProfile::Legacy,
            WhpxMode::Compat => WhpxProfile::Compat,
            WhpxMode::Auto => remembered.unwrap_or(WhpxProfile::Legacy),
        }
    }
}

/// Whether to start QEMU again with `Compat`: it exited under `Legacy` with a
/// WHPX VP exit error (any code). Nothing else is retried.
pub fn retry_with_compat(in_use: WhpxProfile, qemu_exited: bool, log: &str) -> bool {
    in_use == WhpxProfile::Legacy && qemu_exited && log.contains(WHPX_VP_EXIT_ERROR)
}

/// Everything needed to describe one VM boot.
pub struct Launch<'a> {
    pub name: &'a str,
    pub platform: Platform,
    pub cpus: u32,
    pub memory_mib: u64,
    pub disk: &'a Path,
    pub seed: &'a Path,
    /// (code, vars) pflash images; required for aarch64 guests.
    pub efi: Option<(&'a Path, &'a Path)>,
    pub ssh_port: u16,
    /// Socket of the virtio-fs server that shares the host home, if it is shared.
    /// The server must already be listening on it.
    pub share: Option<&'a Path>,
    pub console_log: &'a Path,
    pub qmp: &'a Endpoint,
    pub audio: Option<&'a Audio>,
    pub gpu: Option<&'a Gpu>,
    /// Only used for x86_64 guests under WHPX.
    pub whpx_profile: WhpxProfile,
}

#[derive(Default)]
struct Args(Vec<String>);

impl Args {
    fn flag(&mut self, flag: &str) {
        self.0.push(flag.to_string());
    }

    fn kv(&mut self, flag: &str, value: String) {
        self.0.push(flag.to_string());
        self.0.push(value);
    }
}

/// The machine, accelerator and CPU model for a guest of the host's own
/// architecture. Never TCG: a host without an accelerator is unsupported.
pub fn machine_accel_cpu(
    platform: Platform,
    whpx_profile: WhpxProfile,
) -> Result<(&'static str, &'static str, &'static str)> {
    Ok(match (platform.arch, platform.accel()) {
        (Arch::Aarch64, Accel::Hvf) => ("virt", "hvf", "host"),
        (Arch::Aarch64, Accel::Kvm) => ("virt", "kvm", "host"),
        // QEMU's WHPX documentation launches arm64 guests with `-M virt -cpu host`.
        (Arch::Aarch64, Accel::Whpx) => ("virt", "whpx", "host"),
        (Arch::X86_64, Accel::Kvm) => ("q35", "kvm", "host"),
        // No CPU model works on every WHPX host: `max` fails on some CPUs, Haswell
        // hangs under nested virtualization. See `retry_with_compat`.
        (Arch::X86_64, Accel::Whpx) => whpx_profile.parts(),
        (arch, accel) => bail!(
            "no accelerated machine configuration for {} guests under {}",
            arch.as_str(),
            accel.name()
        ),
    })
}

/// Build the QEMU argument list.
pub fn build_args(l: &Launch) -> Result<Vec<String>> {
    let mut a = Args::default();
    let path = |p: &Path| escape(&p.to_string_lossy());

    a.kv("-name", format!("vmmbox-{}", l.name));

    let (machine, accel, cpu) = machine_accel_cpu(l.platform, l.whpx_profile)?;
    // The virtio-fs server maps guest RAM, so it must be a shareable object.
    let shared_ram = l.share.is_some();
    a.kv(
        "-machine",
        if shared_ram {
            format!("{machine},memory-backend=mem0")
        } else {
            machine.to_string()
        },
    );
    a.kv("-accel", accel.to_string());
    a.kv("-cpu", cpu.to_string());
    a.kv("-smp", l.cpus.to_string());
    a.kv("-m", l.memory_mib.to_string());

    // No default devices: everything the guest sees is listed here.
    a.flag("-nodefaults");
    match l.gpu.and_then(|g| g.render_node.as_ref()) {
        // Headless, but with an EGL context on the host GPU for virglrenderer.
        Some(node) => a.kv(
            "-display",
            format!("egl-headless,rendernode={}", path(node)),
        ),
        // A plain GPU's screen is still there for QMP's `screendump`.
        None => a.kv("-display", "none".into()),
    }

    if let Some((code, vars)) = l.efi {
        a.kv(
            "-drive",
            format!(
                "if=pflash,format=raw,unit=0,readonly=on,file={}",
                path(code)
            ),
        );
        a.kv(
            "-drive",
            format!("if=pflash,format=raw,unit=1,file={}", path(vars)),
        );
        // No 5 s wait for a key: EDK2 only reads the time with the menu on, and
        // still boots by bootindex. Not for SeaBIOS, which would show a prompt.
        a.kv("-boot", "menu=on,splash-time=0".into());
    }

    a.kv(
        "-drive",
        format!(
            "file={},if=none,id=disk0,format=qcow2,discard=unmap",
            path(l.disk)
        ),
    );
    a.kv("-device", "virtio-blk-pci,drive=disk0,bootindex=0".into());
    a.kv(
        "-drive",
        format!(
            "file={},if=none,id=seed0,format=raw,readonly=on",
            path(l.seed)
        ),
    );
    a.kv("-device", "virtio-blk-pci,drive=seed0".into());

    a.kv(
        "-netdev",
        format!("user,id=net0,hostfwd=tcp:127.0.0.1:{}-:22", l.ssh_port),
    );
    a.kv("-device", "virtio-net-pci,netdev=net0".into());
    a.kv("-device", "virtio-rng-pci".into());

    if let Some(socket) = l.share {
        // memfd on Linux, POSIX shm on macOS.
        a.kv(
            "-object",
            format!(
                "{},id=mem0,size={}M,share=on",
                ram_backend(l.platform.os),
                l.memory_mib
            ),
        );
        a.kv("-chardev", format!("socket,id=vfs,path={}", path(socket)));
        a.kv(
            "-device",
            format!("vhost-user-fs-pci,chardev=vfs,tag={HOME_TAG}"),
        );
    }

    if let Some(audio) = l.audio {
        a.kv("-audiodev", format!("{},id=snd0", audio.backend));
        if audio.virtio {
            a.kv("-device", "virtio-sound-pci,audiodev=snd0".into());
        } else {
            a.kv("-device", "intel-hda".into());
            a.kv("-device", "hda-duplex,audiodev=snd0".into());
        }
    }

    if let Some(gpu) = l.gpu {
        let mut device = if gpu.render_node.is_some() {
            String::from("virtio-gpu-gl-pci")
        } else {
            if l.platform.arch == Arch::Aarch64 {
                // Linux's driver refuses the pre-1.0 transport, QEMU's default here.
                a.kv("-global", "virtio-mmio.force-legacy=false".into());
            }
            String::from(plain_gpu_device(l.platform.arch))
        };
        if gpu.vulkan {
            // Host-visible memory and blob resources are what Venus needs; the
            // window is address space, not memory taken from the host.
            device.push_str(",hostmem=4G,blob=true,venus=true");
        }
        a.kv("-device", device);
    }

    // Logged either way; as a socket it can also be typed into.
    let console = match l.qmp.console() {
        Some(socket) => format!(
            "socket,id=console,path={},server=on,wait=off,logfile={},logappend=off",
            path(&socket),
            path(l.console_log)
        ),
        None => format!("file,id=console,path={}", path(l.console_log)),
    };
    a.kv("-chardev", console);
    a.kv("-serial", "chardev:console".into());

    // The control channel, where there is one (not on Windows: see qmp.rs).
    if let Some(chardev) = l.qmp.chardev() {
        a.kv("-chardev", chardev);
        a.kv("-qmp", "chardev:qmp".into());
    }

    Ok(a.0)
}

/// Start QEMU detached, in the VM's directory `dir` and unable to write a core
/// file; its output goes to `log`.
pub fn spawn(qemu: &Qemu, args: &[String], dir: &Path, log: &Path) -> Result<Child> {
    spawn_with_env(qemu, args, dir, log, &[])
}

/// [`spawn`] with extra environment variables for QEMU.
pub fn spawn_with_env(
    qemu: &Qemu,
    args: &[String],
    dir: &Path,
    log: &Path,
    env: &[(String, String)],
) -> Result<Child> {
    let mut cmd = qemu.command(&qemu.system);
    cmd.args(args)
        .current_dir(dir)
        .envs(env.iter().map(|(k, v)| (k, v)));
    crate::proc::disable_core_dumps(&mut cmd);
    crate::proc::spawn_detached(&mut cmd, log)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_overlay_is_a_qcow2_on_a_qcow2_of_the_size_asked() {
        let args: Vec<String> = overlay_args(
            Path::new("../../images/ubuntu/24.04/x86_64/disk.qcow2"),
            "qcow2",
            Path::new("/data/vms/.ubuntu.creating/disk.qcow2"),
            Some(549755813888),
        )
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
        assert_eq!(
            args,
            [
                "create",
                "-q",
                "-f",
                "qcow2",
                "-b",
                "../../images/ubuntu/24.04/x86_64/disk.qcow2",
                "-F",
                "qcow2",
                "/data/vms/.ubuntu.creating/disk.qcow2",
                "549755813888"
            ]
        );
    }

    /// With a real `qemu-img` (skipped without one): size, backing path, and the
    /// backing file untouched.
    #[test]
    fn a_real_overlay_has_the_size_and_the_backing_file() {
        let Some(img) = find_binary("qemu-img", &[], &[]) else {
            eprintln!("qemu-img not installed; skipping");
            return;
        };
        let root = crate::testutil::temp_dir("overlay-real");
        let (images, vms) = (root.join("images/d/1/x86_64"), root.join("vms/.d.creating"));
        std::fs::create_dir_all(&images).unwrap();
        std::fs::create_dir_all(&vms).unwrap();
        let base = images.join("disk.qcow2");
        let made = Command::new(&img)
            .args(["create", "-q", "-f", "qcow2"])
            .arg(&base)
            .arg("8M")
            .status()
            .unwrap();
        assert!(made.success());
        let before = std::fs::read(&base).unwrap();

        let qemu = Qemu::new(PathBuf::from("qemu"), img.clone(), None);
        let disk = vms.join("disk.qcow2");
        qemu.create_overlay(
            Path::new("../../images/d/1/x86_64/disk.qcow2"),
            "qcow2",
            &disk,
            Some(64 << 20),
        )
        .unwrap();
        let info = Command::new(&img)
            .args(["info", "--output=json"])
            .arg(&disk)
            .output()
            .unwrap();
        let info: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
        assert_eq!(info["virtual-size"], 64 << 20);
        assert_eq!(info["format"], "qcow2");
        assert_eq!(
            info["backing-filename"],
            "../../images/d/1/x86_64/disk.qcow2"
        );
        assert!(std::fs::metadata(&disk).unwrap().len() < 1 << 20);
        assert_eq!(std::fs::read(&base).unwrap(), before);

        // A missing backing file is an error.
        let bad = vms.join("bad.qcow2");
        assert!(
            qemu.create_overlay(Path::new("../../nope.qcow2"), "qcow2", &bad, Some(64 << 20))
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    const WINDOWS_X86: Platform = Platform {
        os: Os::Windows,
        arch: Arch::X86_64,
    };

    #[cfg(unix)]
    fn launch<'a>(
        platform: Platform,
        endpoint: &'a Endpoint,
        share: Option<&'a Path>,
    ) -> Launch<'a> {
        Launch {
            name: "ubuntu",
            platform,
            cpus: 10,
            memory_mib: 32768,
            disk: Path::new("/data/vms/ubuntu/disk.qcow2"),
            seed: Path::new("/data/vms/ubuntu/seed.img"),
            efi: Some((
                Path::new("/fw/code.fd"),
                Path::new("/data/vms/ubuntu/efi-vars.fd"),
            )),
            ssh_port: 2222,
            share,
            console_log: Path::new("/data/vms/ubuntu/console.log"),
            qmp: endpoint,
            audio: None,
            gpu: None,
            whpx_profile: WhpxProfile::Legacy,
        }
    }

    #[cfg(unix)]
    #[test]
    fn pulse_backend_follows_what_the_host_has() {
        let dir = Path::new("/run/user/1000");
        let only = |names: &'static [&'static str]| {
            move |p: &Path| names.iter().any(|n| p == dir.join("pulse").join(n))
        };
        // A running server: the backend as before.
        assert_eq!(
            pulse_backend(None, Some(dir), only(&["pid", "native"])).as_deref(),
            Some("pa")
        );
        assert_eq!(
            pulse_backend(None, Some(dir), only(&["pid"])).as_deref(),
            Some("pa")
        );
        // A socket without a pidfile: name the socket.
        assert_eq!(
            pulse_backend(None, Some(dir), only(&["native"])).as_deref(),
            Some("pa,server=unix:/run/user/1000/pulse/native")
        );
        // Nothing of PulseAudio, or nowhere to look: no sound is asked for.
        assert_eq!(pulse_backend(None, Some(dir), only(&[])), None);
        assert_eq!(pulse_backend(None, None, only(&["pid", "native"])), None);
        // A configured server wins over whatever the default paths hold.
        assert_eq!(
            pulse_backend(Some("unix:/x/native"), Some(dir), only(&["native"])).as_deref(),
            Some("pa,server=unix:/x/native")
        );
        assert_eq!(
            pulse_backend(Some("host,1"), None, only(&[])).as_deref(),
            Some("pa,server=host,,1")
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_pulse_socket_is_not_guessed() {
        use std::os::unix::ffi::OsStrExt;
        let dir = Path::new(std::ffi::OsStr::from_bytes(b"/run/user/\xff"));
        assert_eq!(
            pulse_backend(None, Some(dir), |p| p.ends_with("native")),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn pulse_socket_paths_are_escaped_for_the_option() {
        let dir = Path::new("/run/user/a,b");
        let socket_only = |p: &Path| p.ends_with("native");
        assert_eq!(
            pulse_backend(None, Some(dir), socket_only).as_deref(),
            Some("pa,server=unix:/run/user/a,,b/pulse/native")
        );
    }

    #[cfg(unix)]
    fn has_pair(args: &[String], flag: &str, value: &str) -> bool {
        args.windows(2).any(|w| w[0] == flag && w[1] == value)
    }

    #[cfg(unix)]
    #[test]
    fn the_serial_console_is_a_logged_socket_beside_the_control_one() {
        let ep = Endpoint::Unix("/tmp/vmmbox-501/ubuntu.sock".into());
        let platform = Platform {
            os: Os::Linux,
            arch: Arch::Aarch64,
        };
        let args = build_args(&launch(platform, &ep, None)).unwrap();
        assert!(has_pair(
            &args,
            "-chardev",
            "socket,id=console,path=/tmp/vmmbox-501/ubuntu.tty,server=on,wait=off,\
             logfile=/data/vms/ubuntu/console.log,logappend=off"
        ));
        assert!(has_pair(&args, "-serial", "chardev:console"));

        let args = build_args(&launch(platform, &Endpoint::Unavailable, None)).unwrap();
        assert!(has_pair(
            &args,
            "-chardev",
            "file,id=console,path=/data/vms/ubuntu/console.log"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn macos_arm_args() {
        let ep = Endpoint::Unix("/tmp/vmmbox-501/ubuntu.sock".into());
        let platform = Platform {
            os: Os::Mac,
            arch: Arch::Aarch64,
        };
        let share = Path::new("/tmp/vmmbox-501/ubuntu.vfs.sock");
        let args = build_args(&launch(platform, &ep, Some(share))).unwrap();
        assert!(has_pair(&args, "-machine", "virt,memory-backend=mem0"));
        assert!(has_pair(&args, "-accel", "hvf"));
        assert!(has_pair(&args, "-cpu", "host"));
        assert!(has_pair(&args, "-qmp", "chardev:qmp"));
        assert!(has_pair(&args, "-smp", "10"));
        assert!(has_pair(&args, "-m", "32768"));
        assert!(has_pair(
            &args,
            "-netdev",
            "user,id=net0,hostfwd=tcp:127.0.0.1:2222-:22"
        ));
        assert!(has_pair(
            &args,
            "-device",
            "vhost-user-fs-pci,chardev=vfs,tag=vmmhome"
        ));
        assert!(
            args.iter()
                .any(|a| a.starts_with("if=pflash,format=raw,unit=0,readonly=on"))
        );
        // Hardware acceleration only: never TCG.
        assert!(!args.iter().any(|a| a.contains("tcg")));
    }

    #[cfg(unix)]
    #[test]
    fn uefi_does_not_wait_in_its_boot_menu() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        for os in [Os::Mac, Os::Linux, Os::Windows] {
            let platform = Platform {
                os,
                arch: Arch::Aarch64,
            };
            let args = build_args(&launch(platform, &ep, None)).unwrap();
            assert!(has_pair(&args, "-boot", "menu=on,splash-time=0"));
            assert_eq!(args.iter().filter(|a| *a == "-boot").count(), 1);
            // The disk still comes first.
            assert!(has_pair(
                &args,
                "-device",
                "virtio-blk-pci,drive=disk0,bootindex=0"
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn x86_args_use_accel_and_no_firmware_args_needed() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Linux,
            arch: Arch::X86_64,
        };
        let mut l = launch(platform, &ep, None);
        l.efi = None;
        let args = build_args(&l).unwrap();
        assert!(has_pair(&args, "-machine", "q35"));
        assert!(has_pair(&args, "-accel", "kvm"));
        assert!(!args.iter().any(|a| a.contains("pflash")));
        // SeaBIOS does not wait, and would show a prompt with the menu on.
        assert!(!args.iter().any(|a| a == "-boot"));
    }

    #[cfg(unix)]
    #[test]
    fn audio_devices() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Mac,
            arch: Arch::Aarch64,
        };
        let virtio = Audio {
            backend: "coreaudio".into(),
            virtio: true,
        };
        let mut l = launch(platform, &ep, None);
        l.audio = Some(&virtio);
        let args = build_args(&l).unwrap();
        assert!(has_pair(&args, "-audiodev", "coreaudio,id=snd0"));
        assert!(has_pair(&args, "-device", "virtio-sound-pci,audiodev=snd0"));

        let hda = Audio {
            backend: "wav,path=/tmp/o.wav".into(),
            virtio: false,
        };
        l.audio = Some(&hda);
        let args = build_args(&l).unwrap();
        assert!(has_pair(&args, "-audiodev", "wav,path=/tmp/o.wav,id=snd0"));
        assert!(has_pair(&args, "-device", "hda-duplex,audiodev=snd0"));
        assert!(args.iter().any(|a| a == "intel-hda"));

        // No audio configured: no audio devices at all.
        assert!(
            !build_args(&launch(platform, &ep, None))
                .unwrap()
                .iter()
                .any(|a| a.contains("audiodev"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_virtiofs_share_uses_shared_ram_and_a_vhost_user_device() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Mac,
            arch: Arch::Aarch64,
        };
        let share = Path::new("/tmp/vmmbox-501/ubuntu.vfs.sock");
        let args = build_args(&launch(platform, &ep, Some(share))).unwrap();
        // The server maps guest RAM, so the RAM must be a shareable object, and
        // it must be the machine's RAM, of the same size as -m.
        assert!(has_pair(&args, "-machine", "virt,memory-backend=mem0"));
        assert!(has_pair(
            &args,
            "-object",
            "memory-backend-shm,id=mem0,size=32768M,share=on"
        ));
        assert!(has_pair(
            &args,
            "-chardev",
            "socket,id=vfs,path=/tmp/vmmbox-501/ubuntu.vfs.sock"
        ));
        assert!(has_pair(
            &args,
            "-device",
            "vhost-user-fs-pci,chardev=vfs,tag=vmmhome"
        ));
        assert!(has_pair(&args, "-m", "32768"));
        // And none of 9p.
        assert!(!args.iter().any(|a| a.contains("9p") || a.contains("fsdev")));
    }

    #[cfg(unix)]
    #[test]
    fn on_linux_the_shared_ram_is_memfd() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Linux,
            arch: Arch::X86_64,
        };
        let share = Path::new("/run/user/1000/vmmbox/ubuntu.vfs.sock");
        let mut l = launch(platform, &ep, Some(share));
        l.efi = None;
        let args = build_args(&l).unwrap();
        assert!(has_pair(&args, "-machine", "q35,memory-backend=mem0"));
        assert!(has_pair(
            &args,
            "-object",
            "memory-backend-memfd,id=mem0,size=32768M,share=on"
        ));
        assert!(!args.iter().any(|a| a.contains("memory-backend-shm")));
    }

    #[cfg(unix)]
    #[test]
    fn no_share_leaves_ram_alone_and_there_is_no_9p() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Mac,
            arch: Arch::Aarch64,
        };
        let args = build_args(&launch(platform, &ep, None)).unwrap();
        assert!(has_pair(&args, "-machine", "virt"));
        assert!(!args.iter().any(|a| a.contains("memory-backend")));
        assert!(!args.iter().any(|a| a.contains("vhost-user")));
        assert!(!args.iter().any(|a| a.contains("9p") || a.contains("fsdev")));
    }

    #[cfg(unix)]
    #[test]
    fn no_gpu_means_no_gpu_device() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Mac,
            arch: Arch::Aarch64,
        };
        let args = build_args(&launch(platform, &ep, None)).unwrap();
        assert!(has_pair(&args, "-display", "none"));
        assert!(!args.iter().any(|a| a.contains("virtio-gpu")));
    }

    #[cfg(unix)]
    #[test]
    fn vulkan_gpu_args() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Linux,
            arch: Arch::X86_64,
        };
        let gpu = Gpu {
            render_node: Some("/dev/dri/renderD128".into()),
            vulkan: true,
        };
        let mut l = launch(platform, &ep, None);
        l.gpu = Some(&gpu);
        let args = build_args(&l).unwrap();
        assert!(has_pair(
            &args,
            "-display",
            "egl-headless,rendernode=/dev/dri/renderD128"
        ));
        assert!(has_pair(
            &args,
            "-device",
            "virtio-gpu-gl-pci,hostmem=4G,blob=true,venus=true"
        ));
        // One display, not two.
        assert_eq!(args.iter().filter(|a| *a == "-display").count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn opengl_gpu_args_leave_out_venus() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Linux,
            arch: Arch::X86_64,
        };
        let gpu = Gpu {
            render_node: Some("/dev/dri/renderD129".into()),
            vulkan: false,
        };
        let mut l = launch(platform, &ep, None);
        l.gpu = Some(&gpu);
        let args = build_args(&l).unwrap();
        assert!(has_pair(&args, "-device", "virtio-gpu-gl-pci"));
        assert!(!args.iter().any(|a| a.contains("venus")));
    }

    #[cfg(unix)]
    #[test]
    fn plain_gpu_args_follow_the_architecture() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let gpu = Gpu {
            render_node: None,
            vulkan: false,
        };
        for (os, arch, device) in [
            (Os::Mac, Arch::Aarch64, "virtio-gpu-device"),
            (Os::Linux, Arch::Aarch64, "virtio-gpu-device"),
            (Os::Linux, Arch::X86_64, "virtio-gpu-pci"),
            (Os::Windows, Arch::X86_64, "virtio-gpu-pci"),
        ] {
            let mut l = launch(Platform { os, arch }, &ep, None);
            l.gpu = Some(&gpu);
            let args = build_args(&l).unwrap();
            assert!(has_pair(&args, "-display", "none"));
            assert!(has_pair(&args, "-device", device));
            assert_eq!(
                has_pair(&args, "-global", "virtio-mmio.force-legacy=false"),
                arch == Arch::Aarch64
            );
            assert_eq!(args.iter().filter(|a| *a == "-display").count(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn whpx_args() {
        let platform = Platform {
            os: Os::Windows,
            arch: Arch::X86_64,
        };
        let args = build_args(&launch(platform, &Endpoint::Unavailable, None)).unwrap();
        assert!(has_pair(&args, "-accel", "whpx,kernel-irqchip=off"));
        assert!(has_pair(&args, "-cpu", "max"));
    }

    #[test]
    fn whpx_profiles_pick_the_cpu_and_the_interrupt_controller() {
        for (profile, accel, cpu) in [
            (WhpxProfile::Legacy, "whpx,kernel-irqchip=off", "max"),
            (WhpxProfile::Compat, "whpx", "Haswell"),
        ] {
            let mut l = launch(WINDOWS_X86, &Endpoint::Unavailable, None);
            l.whpx_profile = profile;
            let args = build_args(&l).unwrap();
            assert!(has_pair(&args, "-machine", "q35"));
            assert!(has_pair(&args, "-accel", accel), "{profile:?}");
            assert!(has_pair(&args, "-cpu", cpu), "{profile:?}");
            assert_eq!(args.iter().filter(|a| *a == "-accel").count(), 1);
            assert_eq!(args.iter().filter(|a| *a == "-cpu").count(), 1);
        }
    }

    /// The profile is for x86_64 WHPX only: every other arm is left alone.
    #[test]
    fn whpx_profile_does_not_touch_other_launches() {
        for (os, arch) in [
            (Os::Linux, Arch::X86_64),
            (Os::Linux, Arch::Aarch64),
            (Os::Mac, Arch::Aarch64),
            (Os::Windows, Arch::Aarch64),
        ] {
            let ep = Endpoint::Unix("/tmp/s.sock".into());
            let platform = Platform { os, arch };
            let mut l = launch(platform, &ep, None);
            l.whpx_profile = WhpxProfile::Legacy;
            let legacy = build_args(&l).unwrap();
            l.whpx_profile = WhpxProfile::Compat;
            let compat = build_args(&l).unwrap();
            assert_eq!(legacy, compat);
            assert!(!compat.iter().any(|a| a.contains("irqchip")));
            assert!(!compat.iter().any(|a| a == "Haswell"));
        }
    }

    /// Windows gets no control channel (see qmp.rs), not a pipe QEMU would wait on.
    #[test]
    fn no_control_channel_means_no_qmp_arguments() {
        let args = build_args(&launch(WINDOWS_X86, &Endpoint::Unavailable, None)).unwrap();
        assert!(!args.iter().any(|a| a == "-qmp"));
        assert!(!args.iter().any(|a| a.contains("id=qmp")));
        assert!(!args.iter().any(|a| a.starts_with("pipe,")));
        // The rest of the machine is still there.
        assert!(has_pair(&args, "-accel", "whpx,kernel-irqchip=off"));
    }

    #[test]
    fn a_unix_socket_endpoint_gets_the_control_channel() {
        let ep = Endpoint::Unix("/tmp/vmmbox-501/ubuntu.sock".into());
        let platform = Platform {
            os: Os::Linux,
            arch: Arch::X86_64,
        };
        let args = build_args(&launch(platform, &ep, None)).unwrap();
        assert!(has_pair(&args, "-qmp", "chardev:qmp"));
        assert!(has_pair(
            &args,
            "-chardev",
            "socket,id=qmp,path=/tmp/vmmbox-501/ubuntu.sock,server=on,wait=off"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn linux_arm_args() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Linux,
            arch: Arch::Aarch64,
        };
        let share = Path::new("/tmp/s.vfs.sock");
        let args = build_args(&launch(platform, &ep, Some(share))).unwrap();
        assert!(has_pair(&args, "-machine", "virt,memory-backend=mem0"));
        assert!(has_pair(&args, "-accel", "kvm"));
        assert!(has_pair(&args, "-cpu", "host"));
        // aarch64 guests need UEFI, and Linux shares RAM as memfd.
        assert!(args.iter().any(|a| a.starts_with("if=pflash,")));
        assert!(
            args.iter()
                .any(|a| a.starts_with("memory-backend-memfd,id=mem0"))
        );
        assert!(!args.iter().any(|a| a.contains("tcg")));
    }

    #[cfg(unix)]
    #[test]
    fn whpx_arm_args() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Windows,
            arch: Arch::Aarch64,
        };
        let args = build_args(&launch(platform, &ep, None)).unwrap();
        assert!(has_pair(&args, "-machine", "virt"));
        assert!(has_pair(&args, "-accel", "whpx"));
        assert!(has_pair(&args, "-cpu", "host"));
        assert!(args.iter().any(|a| a.starts_with("if=pflash,")));
        assert!(!args.iter().any(|a| a.contains("tcg")));
    }

    #[cfg(unix)]
    #[test]
    fn intel_macs_are_not_supported() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Mac,
            arch: Arch::X86_64,
        };
        let err = build_args(&launch(platform, &ep, None)).unwrap_err();
        assert!(err.to_string().contains("no accelerated machine"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn commas_in_paths_are_escaped() {
        let ep = Endpoint::Unix("/tmp/s.sock".into());
        let platform = Platform {
            os: Os::Mac,
            arch: Arch::Aarch64,
        };
        let mut l = launch(platform, &ep, None);
        l.disk = Path::new("/data/a,b/disk.qcow2");
        let args = build_args(&l).unwrap();
        assert!(
            args.iter()
                .any(|a| a.starts_with("file=/data/a,,b/disk.qcow2,"))
        );
    }
}

#[cfg(test)]
mod gpu_tests {
    use super::*;

    fn on(os: Os) -> Platform {
        Platform {
            os,
            arch: Arch::X86_64,
        }
    }

    fn capable() -> GpuHost {
        GpuHost {
            plain_device: true,
            gl_device: true,
            egl_headless: true,
            venus_option: true,
            kernel: Some((6, 14)),
            render_nodes: vec!["/dev/dri/renderD128".into(), "/dev/dri/renderD129".into()],
        }
    }

    #[test]
    fn a_capable_linux_host_gets_vulkan_on_its_first_render_node() {
        let gpu = plan_gpu(on(Os::Linux), GpuMode::Auto, &capable()).unwrap();
        assert_eq!(
            gpu.render_node.as_deref(),
            Some(Path::new("/dev/dri/renderD128"))
        );
        assert!(gpu.vulkan);
        assert_eq!(gpu.describe(), "Vulkan and OpenGL via /dev/dri/renderD128");
    }

    #[test]
    fn macos_and_windows_never_get_one() {
        for os in [Os::Mac, Os::Windows] {
            let why = plan_gpu(on(os), GpuMode::Auto, &capable()).unwrap_err();
            assert!(why.contains(os.name()), "{why}");
        }
    }

    #[test]
    fn an_old_kernel_or_old_virglrenderer_falls_back_to_opengl() {
        let old_kernel = GpuHost {
            kernel: Some((6, 12)),
            ..capable()
        };
        assert!(
            !plan_gpu(on(Os::Linux), GpuMode::Auto, &old_kernel)
                .unwrap()
                .vulkan
        );
        let unknown_kernel = GpuHost {
            kernel: None,
            ..capable()
        };
        assert!(
            !plan_gpu(on(Os::Linux), GpuMode::Auto, &unknown_kernel)
                .unwrap()
                .vulkan
        );
        let no_venus = GpuHost {
            venus_option: false,
            ..capable()
        };
        let gpu = plan_gpu(on(Os::Linux), GpuMode::Auto, &no_venus).unwrap();
        assert!(!gpu.vulkan);
        assert_eq!(gpu.describe(), "OpenGL via /dev/dri/renderD128");
        // Exactly 6.13 is new enough; a newer major is too.
        for k in [(6, 13), (7, 0)] {
            let h = GpuHost {
                kernel: Some(k),
                ..capable()
            };
            assert!(
                plan_gpu(on(Os::Linux), GpuMode::Auto, &h).unwrap().vulkan,
                "{k:?}"
            );
        }
    }

    #[test]
    fn missing_pieces_are_reported_not_half_enabled() {
        // QEMU refuses to start with a GL GPU and no render node, so none of
        // these may produce a device.
        for (host, needle) in [
            (
                GpuHost {
                    gl_device: false,
                    ..capable()
                },
                "virglrenderer",
            ),
            (
                GpuHost {
                    egl_headless: false,
                    ..capable()
                },
                "egl-headless",
            ),
            (
                GpuHost {
                    render_nodes: vec![],
                    ..capable()
                },
                "render",
            ),
        ] {
            let why = plan_gpu(on(Os::Linux), GpuMode::Auto, &host).unwrap_err();
            assert!(why.starts_with("none"), "{why}");
            assert!(why.contains(needle), "{why}");
        }
    }

    #[test]
    fn the_environment_can_turn_it_off_or_drop_vulkan() {
        assert_eq!(gpu_mode(None), GpuMode::Auto);
        assert_eq!(gpu_mode(Some("")), GpuMode::Auto);
        assert_eq!(gpu_mode(Some("none")), GpuMode::Off);
        assert_eq!(gpu_mode(Some("opengl")), GpuMode::OpenGl);

        let why = plan_gpu(on(Os::Linux), GpuMode::Off, &capable()).unwrap_err();
        assert!(why.contains("VMMBOX_GPU"), "{why}");
        let gpu = plan_gpu(on(Os::Linux), GpuMode::OpenGl, &capable()).unwrap();
        assert!(!gpu.vulkan);
    }

    #[test]
    fn an_unknown_gpu_value_is_warned_about() {
        for known in [None, Some(""), Some("none"), Some("opengl"), Some("2d")] {
            assert_eq!(gpu_mode_warning(known), None, "{known:?}");
        }
        for unknown in ["2D", "vulkan", " none"] {
            assert_eq!(gpu_mode(Some(unknown)), GpuMode::Auto);
            let warning = gpu_mode_warning(Some(unknown)).unwrap();
            assert!(warning.contains(&format!("'{unknown}'")), "{warning}");
            assert!(warning.contains("none, opengl, 2d"), "{warning}");
        }
    }

    #[test]
    fn a_plain_display_is_asked_for_and_works_on_every_host() {
        assert_eq!(gpu_mode(Some("2d")), GpuMode::Plain);
        let only_plain = GpuHost {
            plain_device: true,
            ..GpuHost::default()
        };
        for os in [Os::Mac, Os::Linux, Os::Windows] {
            // Never accelerated, even where the host could.
            for host in [&only_plain, &capable()] {
                let gpu = plan_gpu(on(os), GpuMode::Plain, host).unwrap();
                assert_eq!(gpu.render_node, None);
                assert!(!gpu.vulkan);
                assert_eq!(gpu.describe(), "2D display, not accelerated");
            }
            let why = plan_gpu(on(os), GpuMode::Plain, &GpuHost::default()).unwrap_err();
            assert!(why.starts_with("none"), "{why}");
            assert!(why.contains("virtio-gpu-pci"), "{why}");
            let arm = Platform {
                os,
                arch: Arch::Aarch64,
            };
            let why = plan_gpu(arm, GpuMode::Plain, &GpuHost::default()).unwrap_err();
            assert!(why.contains("virtio-gpu-device"), "{why}");
            // Not without being asked for.
            assert!(plan_gpu(on(os), GpuMode::Auto, &only_plain).is_err());
        }
    }

    #[test]
    fn kernel_release_strings() {
        assert_eq!(parse_kernel("6.13.0-generic\n"), Some((6, 13)));
        assert_eq!(parse_kernel("6.8.0-45-generic"), Some((6, 8)));
        assert_eq!(parse_kernel("6.14-rc2"), Some((6, 14)));
        assert_eq!(
            parse_kernel("5.15.167.4-microsoft-standard-WSL2"),
            Some((5, 15))
        );
        assert_eq!(parse_kernel(""), None);
        assert_eq!(parse_kernel("garbage"), None);
    }
}

#[cfg(test)]
mod locate_tests {
    use super::*;

    #[test]
    fn only_linux_falls_back_to_qemu_kvm() {
        assert_eq!(
            system_names(Os::Linux, Arch::Aarch64),
            ["qemu-system-aarch64", "qemu-kvm"]
        );
        assert_eq!(
            system_names(Os::Mac, Arch::Aarch64),
            ["qemu-system-aarch64"]
        );
        assert_eq!(
            system_names(Os::Windows, Arch::X86_64),
            ["qemu-system-x86_64"]
        );
    }

    #[test]
    fn the_first_name_wins_anywhere_and_the_next_is_the_fallback() {
        let root = crate::testutil::temp_dir("qemu-find");
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let names = [
            "vmmbox-test-system".to_string(),
            "vmmbox-test-kvm".to_string(),
        ];
        let (system, kvm) = (exe_name(&names[0]), exe_name(&names[1]));
        let (own, extra) = (std::slice::from_ref(&a), std::slice::from_ref(&b));

        // Only the fallback exists.
        std::fs::write(b.join(&kvm), b"").unwrap();
        assert_eq!(find_first(&names, &[], extra), Some(b.join(&kvm)));
        // The preferred name wins even in a later directory.
        std::fs::write(a.join(&kvm), b"").unwrap();
        std::fs::write(b.join(&system), b"").unwrap();
        assert_eq!(find_first(&names, own, extra), Some(b.join(&system)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn qemu_starts_in_the_vm_directory_with_core_dumps_off() {
        let dir = crate::testutil::temp_dir("qemu-spawn");
        let log = dir.join("qemu.log");
        // A shell stands in for QEMU and reports what it was started with.
        let fake = Qemu::new(PathBuf::from("sh"), PathBuf::new(), None);
        let args = [
            "-c".to_string(),
            "echo $(ulimit -Sc) $(ulimit -Hc) $(pwd -P)".to_string(),
        ];
        spawn(&fake, &args, &dir, &log).unwrap().wait().unwrap();
        let out = std::fs::read_to_string(&log).unwrap();
        let want = format!("0 0 {}", dir.canonicalize().unwrap().display());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.trim(), want);
    }

    #[cfg(unix)]
    #[test]
    fn qemu_found_through_a_relative_path_entry_still_starts() {
        // A directory relative to the working directory, as a relative PATH
        // entry would name it.
        let rel = PathBuf::from(format!("vmmbox-qemu-rel-{}", std::process::id()));
        std::fs::create_dir_all(&rel).unwrap();
        let name = "vmmbox-test-relative-qemu".to_string();
        crate::testutil::write_ready_script(&rel, &name, "echo started");
        let found = find_first(std::slice::from_ref(&name), std::slice::from_ref(&rel), &[]);

        let vm_dir = crate::testutil::temp_dir("qemu-rel-vm");
        let log = vm_dir.join("qemu.log");
        let status = found.clone().map(|system| {
            let fake = Qemu::new(system, PathBuf::new(), None);
            spawn(&fake, &[], &vm_dir, &log).unwrap().wait().unwrap()
        });
        let out = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&rel);
        let _ = std::fs::remove_dir_all(&vm_dir);

        let found = found.expect("found in the relative directory");
        assert!(found.is_absolute(), "{}", found.display());
        assert!(status.unwrap().success());
        assert_eq!(out.trim(), "started");
    }
}

#[cfg(test)]
mod bundle_locate_tests {
    use super::*;

    const LINUX: Platform = Platform {
        os: Os::Linux,
        arch: Arch::X86_64,
    };

    fn scratch(tag: &str) -> (Paths, PathBuf) {
        let root = crate::testutil::temp_dir(&format!("locate-{tag}"));
        std::fs::create_dir_all(root.join("bin")).unwrap();
        (Paths::with_root(root.clone()), root)
    }

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(exe_name(name));
        std::fs::write(&p, b"").unwrap();
        p
    }

    #[test]
    fn a_bundle_asked_for_by_name_is_found_only_in_its_own_directory() {
        let (paths, root) = scratch("own-only");
        let err = Qemu::locate(LINUX, &paths, Search::OwnOnly)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("vmmbox setup"), "{err}");

        touch(&paths.bin(), "qemu-system-x86_64");
        let err = Qemu::locate(LINUX, &paths, Search::OwnOnly)
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.contains("qemu-img"),
            "an emulator alone is not a bundle: {err}"
        );

        let img = touch(&paths.bin(), "qemu-img");
        let q = Qemu::locate(LINUX, &paths, Search::OwnOnly).unwrap();
        assert_eq!(q.system, paths.bin().join(exe_name("qemu-system-x86_64")));
        assert_eq!(q.img, img);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn own_directory_comes_first_unless_the_system_is_forced() {
        let (paths, root) = scratch("order");
        let system = touch(&paths.bin(), "qemu-system-x86_64");
        touch(&paths.bin(), "qemu-img");
        let q = Qemu::locate(LINUX, &paths, Search::OwnThenSystem).unwrap();
        assert_eq!(q.system, system);
        // Whatever the machine has, an installed bundle is not what
        // VMMBOX_QEMU=system finds.
        if let Ok(q) = Qemu::locate(LINUX, &paths, Search::SystemOnly) {
            assert!(!q.system.starts_with(paths.bin()), "{}", q.system.display());
            assert!(!q.img.starts_with(paths.bin()), "{}", q.img.display());
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_bundles_directory_is_put_on_path_only_on_windows() {
        let (paths, root) = scratch("pathdir");
        let bin = paths.bin();
        let qemu = bin.join("qemu-system-x86_64.exe");
        assert_eq!(path_dir_for(Os::Windows, &qemu, &bin), Some(bin.clone()));
        // A system QEMU keeps the environment it was given.
        let elsewhere = root.join("elsewhere").join("qemu-system-x86_64.exe");
        assert_eq!(path_dir_for(Os::Windows, &elsewhere, &bin), None);
        // macOS and Linux bundles find their libraries by relative run paths.
        assert_eq!(path_dir_for(Os::Linux, &qemu, &bin), None);
        assert_eq!(path_dir_for(Os::Mac, &qemu, &bin), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn path_gets_the_directory_in_front() {
        let joined = std::env::join_paths(["/usr/bin", "/bin"]).unwrap();
        let out = path_with(Path::new("/own/bin"), Some(joined));
        let dirs: Vec<PathBuf> = std::env::split_paths(&out).collect();
        assert_eq!(
            dirs,
            [
                PathBuf::from("/own/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin")
            ]
        );
        let out = path_with(Path::new("/own/bin"), None);
        assert_eq!(
            std::env::split_paths(&out).collect::<Vec<_>>(),
            [PathBuf::from("/own/bin")]
        );
    }

    /// A script that has been run once, so a "Text file busy" is behind it.
    #[cfg(unix)]
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = crate::testutil::write_script(dir, name, body);
        let mut cmd = Command::new(&p);
        let child = crate::testutil::spawn_retrying(cmd.stdin(Stdio::null()).stdout(Stdio::null()));
        child.wait_with_output().unwrap();
        p
    }

    #[cfg(unix)]
    #[test]
    fn the_extra_path_directory_reaches_qemu_and_only_qemu() {
        let (paths, root) = scratch("env");
        let sh = script(&paths.bin(), "fake-qemu", "echo $PATH");
        let q = Qemu::new(sh.clone(), sh.clone(), Some(paths.bin()));
        let out = q.command(&q.system).output().unwrap();
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(
            path.starts_with(&format!("{}:", paths.bin().display())),
            "{path}"
        );
        // Without one, QEMU gets this process's PATH untouched.
        let q = Qemu::new(sh.clone(), sh, None);
        let out = q.command(&q.system).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            std::env::var("PATH").unwrap()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_qemu_that_prints_nothing_is_called_broken_not_unsupported() {
        let (paths, root) = scratch("silent");
        let bin = paths.bin();
        // A QEMU that exits 0 and says nothing.
        let silent = script(&bin, "silent", "exit 0");
        let q = Qemu::new(silent, PathBuf::new(), None);
        let err = q.require_accel(Accel::Whpx).unwrap_err().to_string();
        assert!(
            err.contains("printed nothing") && err.contains("broken"),
            "{err}"
        );

        let working = script(
            &bin,
            "working",
            "printf 'Accelerators supported in QEMU binary:\\ntcg\\nwhpx\\n'",
        );
        let q = Qemu::new(working, PathBuf::new(), None);
        q.require_accel(Accel::Whpx).unwrap();
        let err = q.require_accel(Accel::Kvm).unwrap_err().to_string();
        assert!(
            err.contains("does not support the KVM accelerator"),
            "{err}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod whpx_profile_tests {
    use super::*;

    #[test]
    fn any_vp_exit_code_is_recognised_whichever_qemu_printed_it() {
        // The bundle runs by absolute path; the system QEMU by name.
        for prog in [
            r"qemu-system-x86_64.exe",
            r"C:\Users\me\AppData\Local\vmmbox\bin\qemu-system-x86_64.exe",
            "/home/me/.local/share/vmmbox/bin/qemu-system-x86_64",
        ] {
            for code in [4, 5] {
                let log = format!("{prog}: WHPX: Unexpected VP exit code {code}\n");
                assert!(retry_with_compat(WhpxProfile::Legacy, true, &log), "{log}");
            }
        }
    }

    #[test]
    fn mode_parses_the_environment_value() {
        assert_eq!(WhpxMode::parse(None).unwrap(), WhpxMode::Auto);
        assert_eq!(WhpxMode::parse(Some("")).unwrap(), WhpxMode::Auto);
        assert_eq!(WhpxMode::parse(Some("auto")).unwrap(), WhpxMode::Auto);
        assert_eq!(WhpxMode::parse(Some("legacy")).unwrap(), WhpxMode::Legacy);
        assert_eq!(WhpxMode::parse(Some(" COMPAT ")).unwrap(), WhpxMode::Compat);
        let err = WhpxMode::parse(Some("off")).unwrap_err().to_string();
        assert!(
            err.contains("VMMBOX_WHPX_PROFILE") && err.contains("'off'"),
            "{err}"
        );
    }

    #[test]
    fn auto_starts_with_what_worked_before_else_legacy() {
        assert_eq!(WhpxMode::Auto.first_choice(None), WhpxProfile::Legacy);
        assert_eq!(
            WhpxMode::Auto.first_choice(Some(WhpxProfile::Legacy)),
            WhpxProfile::Legacy
        );
        assert_eq!(
            WhpxMode::Auto.first_choice(Some(WhpxProfile::Compat)),
            WhpxProfile::Compat
        );
    }

    #[test]
    fn an_explicit_mode_beats_the_remembered_profile() {
        for remembered in [None, Some(WhpxProfile::Legacy), Some(WhpxProfile::Compat)] {
            assert_eq!(
                WhpxMode::Legacy.first_choice(remembered),
                WhpxProfile::Legacy
            );
            assert_eq!(
                WhpxMode::Compat.first_choice(remembered),
                WhpxProfile::Compat
            );
        }
    }

    #[test]
    fn profile_is_written_as_a_word() {
        assert_eq!(
            serde_json::to_string(&WhpxProfile::Compat).unwrap(),
            "\"compat\""
        );
        assert_eq!(
            serde_json::from_str::<WhpxProfile>("\"legacy\"").unwrap(),
            WhpxProfile::Legacy
        );
    }

    const VP_EXIT: &str = "qemu-system-x86_64.exe: WHPX: Unexpected VP exit code 4";

    #[test]
    fn a_vp_exit_error_from_legacy_is_retried_with_compat() {
        assert!(retry_with_compat(WhpxProfile::Legacy, true, VP_EXIT));
        let log = format!("warning: something\n{VP_EXIT}\nRAX=0000\n");
        assert!(retry_with_compat(WhpxProfile::Legacy, true, &log));
    }

    #[test]
    fn nothing_else_is_retried() {
        // Compat is already the fallback.
        assert!(!retry_with_compat(WhpxProfile::Compat, true, VP_EXIT));
        // QEMU is still running: a log line alone is no reason.
        assert!(!retry_with_compat(WhpxProfile::Legacy, false, VP_EXIT));
        // Other failures.
        assert!(!retry_with_compat(WhpxProfile::Legacy, true, ""));
        assert!(!retry_with_compat(
            WhpxProfile::Legacy,
            true,
            "qemu-system-x86_64.exe: -accel whpx: failed to initialize whpx: Invalid argument"
        ));
        assert!(!retry_with_compat(
            WhpxProfile::Legacy,
            true,
            "WHPX: Failed to emulate MMIO access"
        ));
    }
}
