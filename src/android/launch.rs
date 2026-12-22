//! The QEMU command line and environment of an Android guest.
//!
//! The image's vendor `fstab.ranchu` fixes the disk order: system first, `/data` third
//! (`/dev/block/vdc`), metadata where `androidboot.boot_devices` (initrd.rs) says,
//! with null-block fillers between. x86_64 slots are PCI addresses; on aarch64 they are
//! virtio-mmio transports, assigned downwards from 0xa003e00 in creation order.

use crate::host::{Arch, Os, Platform};
use crate::paths::Paths;
use crate::qemu::{WhpxProfile, escape, machine_accel_cpu};
use crate::qmp::Endpoint;
use anyhow::Result;
use std::path::{Path, PathBuf};

/// Address space the guest may map host-visible GPU memory into; nothing is
/// allocated for it.
const HOSTMEM: &str = "4G";
/// The device's name in `-device help`, which tells a QEMU built with rutabaga.
pub const GPU_DEVICE: &str = "virtio-gpu-rutabaga-pci";

pub struct Launch<'a> {
    pub name: &'a str,
    pub platform: Platform,
    pub cpus: u32,
    pub memory_mib: u64,
    pub kernel: &'a Path,
    pub initrd: &'a Path,
    /// qcow2 overlays on the image's `system.img` and `encryptionkey.img`.
    pub system: &'a Path,
    pub metadata: &'a Path,
    /// qcow2, a pre-made ext4 file system.
    pub data: &'a Path,
    pub adb_port: u16,
    pub console_log: &'a Path,
    pub logcat_log: &'a Path,
    /// Unix socket of the guest's shell on virtio-console hvc0 (see console.rs).
    pub console_socket: &'a Path,
    pub shell_log: &'a Path,
    pub qmp: &'a Endpoint,
    /// Only used for x86_64 guests under WHPX.
    pub whpx_profile: WhpxProfile,
}

struct Args(Vec<String>);

impl Args {
    fn kv(&mut self, flag: &str, value: impl Into<String>) {
        self.0.push(flag.to_string());
        self.0.push(value.into());
    }
}

/// A zero-filled 64 MiB block device that holds a slot.
fn filler(a: &mut Args, id: &str, device: &str) {
    a.kv(
        "-blockdev",
        format!("driver=null-co,node-name={id},size=67108864,read-zeroes=on"),
    );
    a.kv("-device", format!("{device},drive={id}"));
}

fn file_drive(a: &mut Args, id: &str, path: &str, format: &str, device: &str) {
    a.kv(
        "-drive",
        format!("file={path},if=none,id={id},format={format}"),
    );
    a.kv("-device", format!("{device},drive={id}"));
}

pub fn build_args(l: &Launch) -> Result<Vec<String>> {
    let path = |p: &Path| escape(&p.to_string_lossy());
    let arch = l.platform.arch;
    let (machine, accel, cpu) = machine_accel_cpu(l.platform, l.whpx_profile)?;
    let mut a = Args(Vec::new());

    a.kv("-name", format!("vmmbox-{}", l.name));
    a.kv("-machine", machine);
    a.kv("-accel", accel);
    a.kv("-cpu", cpu);
    a.kv("-smp", l.cpus.to_string());
    a.kv("-m", l.memory_mib.to_string());
    a.0.push("-nodefaults".into());
    // Headless: gfxstream renders on the host and nothing is shown.
    a.kv("-display", "none");

    a.kv("-kernel", path(l.kernel));
    a.kv("-initrd", path(l.initrd));
    a.kv("-append", super::initrd::kernel_cmdline(arch));

    let (system, data, meta) = (path(l.system), path(l.data), path(l.metadata));
    match arch {
        Arch::X86_64 => {
            // vda: system, vdb: filler, vdc: /data, vdd: metadata (00:06.0), vde: filler.
            a.kv(
                "-drive",
                format!("file={system},if=none,id=system,format=qcow2"),
            );
            a.kv("-device", "virtio-blk-pci,drive=system,addr=0x3");
            a.kv(
                "-blockdev",
                "driver=null-co,node-name=pad0,size=67108864,read-zeroes=on",
            );
            a.kv("-device", "virtio-blk-pci,drive=pad0,addr=0x4");
            a.kv(
                "-drive",
                format!("file={data},if=none,id=data,format=qcow2"),
            );
            a.kv("-device", "virtio-blk-pci,drive=data,addr=0x5");
            a.kv(
                "-drive",
                format!("file={meta},if=none,id=meta,format=qcow2"),
            );
            a.kv("-device", "virtio-blk-pci,drive=meta,addr=0x6");
            a.kv(
                "-blockdev",
                "driver=null-co,node-name=pad1,size=67108864,read-zeroes=on",
            );
            a.kv("-device", "virtio-blk-pci,drive=pad1,addr=0x7");
            a.kv(
                "-netdev",
                format!("user,id=net0,hostfwd=tcp:127.0.0.1:{}-:5555", l.adb_port),
            );
            a.kv("-device", "virtio-net-pci,netdev=net0,addr=0x8");
            a.kv("-device", "virtio-rng-pci,addr=0x9");
            a.kv("-device", "virtio-serial-pci,addr=0xa");
        }
        Arch::Aarch64 => {
            // Creation order is address order: system, metadata, /data, two fillers.
            file_drive(&mut a, "system", &system, "qcow2", "virtio-blk-device");
            file_drive(&mut a, "meta", &meta, "qcow2", "virtio-blk-device");
            file_drive(&mut a, "data", &data, "qcow2", "virtio-blk-device");
            filler(&mut a, "pad0", "virtio-blk-device");
            filler(&mut a, "pad1", "virtio-blk-device");
            a.kv(
                "-netdev",
                format!("user,id=net0,hostfwd=tcp:127.0.0.1:{}-:5555", l.adb_port),
            );
            a.kv("-device", "virtio-net-pci,netdev=net0");
            a.kv("-device", "virtio-rng-device");
            a.kv("-device", "virtio-serial-device");
        }
    }

    // hvc0: the guest's shell (androidboot.console); hvc1: its logcat (androidboot.logcat).
    a.kv(
        "-chardev",
        // logfile: what the guest's shell printed, for a provisioning that fails.
        format!(
            "socket,id=hvc0,path={},server=on,wait=off,logfile={}",
            path(l.console_socket),
            path(l.shell_log)
        ),
    );
    a.kv("-device", "virtconsole,chardev=hvc0");
    a.kv(
        "-chardev",
        format!("file,id=logcat,path={}", path(l.logcat_log)),
    );
    a.kv("-device", "virtconsole,chardev=logcat");

    // Without a keyboard `monkey` (used by the guest's tests) refuses to run.
    a.kv("-device", "virtio-keyboard-pci");

    a.kv(
        "-device",
        format!(
            "{GPU_DEVICE},gfxstream-vulkan=on,x-gfxstream-gles=on,x-gfxstream-composer=on,\
             hostmem={HOSTMEM},wsi=headless"
        ),
    );

    a.kv(
        "-chardev",
        format!("file,id=console,path={}", path(l.console_log)),
    );
    a.kv("-serial", "chardev:console");
    if let Some(chardev) = l.qmp.chardev() {
        a.kv("-chardev", chardev);
        a.kv("-qmp", "chardev:qmp");
    }
    Ok(a.0)
}

/// How the guest's graphics are rendered on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Render {
    /// SwiftShader (bundled) for Vulkan and Mesa's software rasteriser for
    /// OpenGL ES: needs no GPU, and is the same on every host. The default.
    Software,
    /// The host's own Vulkan and OpenGL drivers.
    Host,
}

pub const RENDER_ENV: &str = "VMMBOX_ANDROID_RENDER";

impl Render {
    pub fn parse(value: Option<&str>) -> Result<Self> {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("" | "software") => Ok(Render::Software),
            Some("host") => Ok(Render::Host),
            Some(other) => {
                anyhow::bail!("{RENDER_ENV} is '{other}'; it must be one of: software, host")
            }
        }
    }

    pub fn from_env() -> Result<Self> {
        match std::env::var(RENDER_ENV) {
            Ok(v) => Self::parse(Some(&v)),
            Err(std::env::VarError::NotPresent) => Self::parse(None),
            Err(_) => anyhow::bail!("{RENDER_ENV} is not valid UTF-8"),
        }
    }
}

/// What the host environment looks like to the renderer.
pub struct Host<'a> {
    pub os: Os,
    pub has_display: bool,
    /// Whether the variable named is already set by the user: theirs wins.
    pub is_set: &'a dyn Fn(&str) -> bool,
    /// Mesa's EGL vendor file, where glvnd keeps one.
    pub mesa_egl_vendor: Option<PathBuf>,
}

/// Environment variables for the QEMU process (never overriding the user's).
///
/// gfxstream loads Vulkan and EGL/GLES drivers at run time: headless hosts get Mesa's
/// surfaceless platform, and software drivers are chosen so the GPU does not matter.
pub fn render_env(render: Render, h: &Host) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    let mut set = |k: &str, v: String| {
        if !(h.is_set)(k) {
            env.push((k.to_string(), v));
        }
    };
    if render == Render::Software {
        set("ANDROID_EMU_VK_ICD", "swiftshader".into());
    }
    if h.os == Os::Linux {
        if !h.has_display {
            set("EGL_PLATFORM", "surfaceless".into());
        }
        if render == Render::Software {
            set("LIBGL_ALWAYS_SOFTWARE", "1".into());
            if let Some(vendor) = &h.mesa_egl_vendor {
                set(
                    "__EGL_VENDOR_LIBRARY_FILENAMES",
                    vendor.to_string_lossy().into_owned(),
                );
            }
        }
    }
    env
}

/// glvnd's Mesa vendor file on the usual distributions.
pub fn find_mesa_egl_vendor() -> Option<PathBuf> {
    [
        "/usr/share/glvnd/egl_vendor.d/50_mesa.json",
        "/etc/glvnd/egl_vendor.d/50_mesa.json",
        "/usr/local/share/glvnd/egl_vendor.d/50_mesa.json",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.is_file())
}

/// Where the software Vulkan driver must be for gfxstream to find it: beside
/// the QEMU program, `lib64/vulkan/` (the layout Google's emulator uses).
pub fn swiftshader_icd(qemu_dir: &Path) -> PathBuf {
    qemu_dir
        .join("lib64")
        .join("vulkan")
        .join("vk_swiftshader_icd.json")
}

/// Files of the Android guest in its VM directory.
pub struct VmFiles {
    pub dir: PathBuf,
}

impl VmFiles {
    pub fn new(paths: &Paths, name: &str) -> Self {
        Self {
            dir: paths.vm_dir(name),
        }
    }
    pub fn system(&self) -> PathBuf {
        self.dir.join("system.qcow2")
    }
    pub fn metadata(&self) -> PathBuf {
        self.dir.join("metadata.qcow2")
    }
    pub fn data(&self) -> PathBuf {
        self.dir.join("data.qcow2")
    }
    pub fn initrd(&self) -> PathBuf {
        self.dir.join("initrd.img")
    }
    pub fn logcat(&self) -> PathBuf {
        self.dir.join("logcat.log")
    }
    pub fn shell_log(&self) -> PathBuf {
        self.dir.join("shell.log")
    }
    pub fn console_log(&self) -> PathBuf {
        self.dir.join("console.log")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::Os;

    fn launch<'a>(
        platform: Platform,
        profile: WhpxProfile,
        qmp: &'a Endpoint,
        p: &'a Path,
    ) -> Launch<'a> {
        Launch {
            name: "android",
            platform,
            cpus: 4,
            memory_mib: 3072,
            kernel: p,
            initrd: p,
            system: p,
            metadata: p,
            data: p,
            adb_port: 15555,
            console_log: p,
            logcat_log: p,
            console_socket: p,
            shell_log: p,
            qmp,
            whpx_profile: profile,
        }
    }

    fn args(os: Os, arch: Arch, profile: WhpxProfile) -> Vec<String> {
        let p = Path::new("/vm/f");
        let qmp = Endpoint::Unavailable;
        build_args(&launch(Platform { os, arch }, profile, &qmp, p)).unwrap()
    }

    fn pair(a: &[String], flag: &str, value: &str) -> bool {
        a.windows(2).any(|w| w[0] == flag && w[1] == value)
    }

    fn values<'a>(a: &'a [String], flag: &str) -> Vec<&'a str> {
        a.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].as_str())
            .collect()
    }

    /// Every pair has the properties the guest depends on, whatever the host.
    fn common(a: &[String]) {
        assert!(a.contains(&"-nodefaults".to_string()));
        assert!(pair(a, "-display", "none"));
        assert!(pair(a, "-smp", "4") && pair(a, "-m", "3072"));
        assert!(pair(a, "-kernel", "/vm/f") && pair(a, "-initrd", "/vm/f"));
        assert!(values(a, "-append")[0].starts_with("bootconfig "));
        let gpu = values(a, "-device")
            .into_iter()
            .find(|d| d.starts_with(GPU_DEVICE))
            .expect("no rutabaga device");
        for part in [
            "gfxstream-vulkan=on",
            "x-gfxstream-gles=on",
            "x-gfxstream-composer=on",
            "hostmem=4G",
            "wsi=headless",
        ] {
            assert!(gpu.contains(part), "{gpu} lacks {part}");
        }
        assert!(
            values(a, "-netdev")[0].contains("hostfwd=tcp:127.0.0.1:15555-:5555"),
            "{a:?}"
        );
        assert!(!a.iter().any(|x| x.contains("tcg")));
        assert!(
            values(a, "-chardev")
                .contains(&"socket,id=hvc0,path=/vm/f,server=on,wait=off,logfile=/vm/f")
        );
        assert!(values(a, "-device").contains(&"virtio-keyboard-pci"));
        assert_eq!(
            values(a, "-device")
                .iter()
                .filter(|d| d.starts_with("virtconsole"))
                .count(),
            2
        );
        assert!(a.contains(&"-serial".to_string()));
    }

    /// `cargo test print_command_lines -- --ignored --nocapture`: the argument lists, for
    /// the documentation.
    #[test]
    #[ignore]
    fn print_command_lines() {
        for (os, arch) in [
            (Os::Linux, Arch::X86_64),
            (Os::Linux, Arch::Aarch64),
            (Os::Mac, Arch::Aarch64),
            (Os::Windows, Arch::X86_64),
        ] {
            let a = args(os, arch, WhpxProfile::Legacy);
            println!(
                "{os:?} {arch:?}: qemu-system-{} {}",
                arch.as_str(),
                a.join(" ")
            );
        }
    }

    #[test]
    fn x86_64_kvm() {
        let a = args(Os::Linux, Arch::X86_64, WhpxProfile::Legacy);
        common(&a);
        assert!(
            pair(&a, "-machine", "q35") && pair(&a, "-accel", "kvm") && pair(&a, "-cpu", "host")
        );
        let devs = values(&a, "-device");
        // system at 03.0, /data at 05.0, metadata at 06.0: what boot_devices names.
        assert!(devs.contains(&"virtio-blk-pci,drive=system,addr=0x3"));
        assert!(devs.contains(&"virtio-blk-pci,drive=data,addr=0x5"));
        assert!(devs.contains(&"virtio-blk-pci,drive=meta,addr=0x6"));
        assert!(devs.contains(&"virtio-blk-pci,drive=pad0,addr=0x4"));
        assert!(devs.contains(&"virtio-blk-pci,drive=pad1,addr=0x7"));
        assert!(!devs.iter().any(|d| d.contains("-device,")));
    }

    #[test]
    fn x86_64_whpx_follows_the_profile() {
        let legacy = args(Os::Windows, Arch::X86_64, WhpxProfile::Legacy);
        common(&legacy);
        assert!(pair(&legacy, "-accel", "whpx,kernel-irqchip=off") && pair(&legacy, "-cpu", "max"));
        let compat = args(Os::Windows, Arch::X86_64, WhpxProfile::Compat);
        common(&compat);
        assert!(pair(&compat, "-accel", "whpx") && pair(&compat, "-cpu", "Haswell"));
        assert!(pair(&compat, "-machine", "q35"));
    }

    #[test]
    fn aarch64_kvm_hvf_and_whpx_share_the_mmio_layout() {
        for (os, accel) in [(Os::Linux, "kvm"), (Os::Mac, "hvf"), (Os::Windows, "whpx")] {
            let a = args(os, Arch::Aarch64, WhpxProfile::Legacy);
            common(&a);
            assert!(
                pair(&a, "-machine", "virt")
                    && pair(&a, "-accel", accel)
                    && pair(&a, "-cpu", "host")
            );
            // virtio-mmio transports, created in the order system, metadata, data, fillers.
            let mmio: Vec<&str> = values(&a, "-device")
                .into_iter()
                .filter(|d| d.starts_with("virtio-blk-device"))
                .collect();
            assert_eq!(
                mmio,
                [
                    "virtio-blk-device,drive=system",
                    "virtio-blk-device,drive=meta",
                    "virtio-blk-device,drive=data",
                    "virtio-blk-device,drive=pad0",
                    "virtio-blk-device,drive=pad1",
                ]
            );
            assert!(
                !values(&a, "-device")
                    .iter()
                    .any(|d| d.starts_with("virtio-blk-pci"))
            );
            assert!(values(&a, "-append")[0].contains("console=ttyAMA0"));
        }
    }

    #[test]
    fn unsupported_pairs_have_no_machine() {
        let p = Path::new("/vm/f");
        let qmp = Endpoint::Unavailable;
        let l = launch(
            Platform {
                os: Os::Mac,
                arch: Arch::X86_64,
            },
            WhpxProfile::Legacy,
            &qmp,
            p,
        );
        assert!(build_args(&l).is_err());
    }

    #[test]
    fn paths_with_commas_are_escaped() {
        let p = Path::new("/vm/a,b");
        let qmp = Endpoint::Unavailable;
        let l = launch(
            Platform {
                os: Os::Linux,
                arch: Arch::X86_64,
            },
            WhpxProfile::Legacy,
            &qmp,
            p,
        );
        let a = build_args(&l).unwrap();
        assert!(values(&a, "-drive")[0].starts_with("file=/vm/a,,b,"));
    }

    #[cfg(unix)]
    #[test]
    fn a_control_channel_is_added_where_there_is_one() {
        let p = Path::new("/vm/f");
        let qmp = Endpoint::Unix(PathBuf::from("/run/x/android.sock"));
        let l = launch(
            Platform {
                os: Os::Linux,
                arch: Arch::Aarch64,
            },
            WhpxProfile::Legacy,
            &qmp,
            p,
        );
        let a = build_args(&l).unwrap();
        assert!(pair(&a, "-qmp", "chardev:qmp"));
        assert!(
            values(&a, "-chardev")
                .iter()
                .any(|c| c.starts_with("socket,id=qmp"))
        );
    }

    fn env_of(
        render: Render,
        os: Os,
        display: bool,
        set: &[&str],
        vendor: bool,
    ) -> Vec<(String, String)> {
        let set: Vec<String> = set.iter().map(|s| s.to_string()).collect();
        let is_set = move |k: &str| set.iter().any(|s| s == k);
        render_env(
            render,
            &Host {
                os,
                has_display: display,
                is_set: &is_set,
                mesa_egl_vendor: vendor
                    .then(|| PathBuf::from("/usr/share/glvnd/egl_vendor.d/50_mesa.json")),
            },
        )
    }

    fn has(env: &[(String, String)], k: &str, v: &str) -> bool {
        env.iter().any(|(a, b)| a == k && b == v)
    }

    #[test]
    fn a_headless_linux_host_gets_surfaceless_egl_and_software_drivers() {
        let e = env_of(Render::Software, Os::Linux, false, &[], true);
        assert!(has(&e, "ANDROID_EMU_VK_ICD", "swiftshader"));
        assert!(has(&e, "EGL_PLATFORM", "surfaceless"));
        assert!(has(&e, "LIBGL_ALWAYS_SOFTWARE", "1"));
        assert!(has(
            &e,
            "__EGL_VENDOR_LIBRARY_FILENAMES",
            "/usr/share/glvnd/egl_vendor.d/50_mesa.json"
        ));
    }

    #[test]
    fn a_host_with_a_display_keeps_its_window_system() {
        let e = env_of(Render::Software, Os::Linux, true, &[], false);
        assert!(!e.iter().any(|(k, _)| k == "EGL_PLATFORM"));
        assert!(has(&e, "LIBGL_ALWAYS_SOFTWARE", "1"));
    }

    #[test]
    fn host_rendering_leaves_the_drivers_to_the_host() {
        let e = env_of(Render::Host, Os::Linux, false, &[], true);
        assert_eq!(e, [("EGL_PLATFORM".to_string(), "surfaceless".to_string())]);
    }

    #[test]
    fn the_users_own_settings_are_never_overridden() {
        let e = env_of(
            Render::Software,
            Os::Linux,
            false,
            &["EGL_PLATFORM", "ANDROID_EMU_VK_ICD"],
            false,
        );
        assert!(
            !e.iter()
                .any(|(k, _)| k == "EGL_PLATFORM" || k == "ANDROID_EMU_VK_ICD")
        );
    }

    #[test]
    fn other_hosts_only_select_the_vulkan_driver() {
        for os in [Os::Mac, Os::Windows] {
            let e = env_of(Render::Software, os, false, &[], true);
            assert_eq!(
                e,
                [("ANDROID_EMU_VK_ICD".to_string(), "swiftshader".to_string())]
            );
        }
    }

    #[test]
    fn render_mode_parses() {
        assert_eq!(Render::parse(None).unwrap(), Render::Software);
        assert_eq!(Render::parse(Some("")).unwrap(), Render::Software);
        assert_eq!(Render::parse(Some(" Host ")).unwrap(), Render::Host);
        assert!(Render::parse(Some("gpu")).is_err());
    }

    #[test]
    fn swiftshader_is_looked_for_beside_the_program() {
        assert_eq!(
            swiftshader_icd(Path::new("/r/bin")),
            Path::new("/r/bin/lib64/vulkan/vk_swiftshader_icd.json")
        );
    }
}
