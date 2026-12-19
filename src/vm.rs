//! VM records on disk, and VM creation.
//!
//! A VM is named after its distro (one VM per distro) and lives in
//! `<root>/vms/<name>/`. Its disk is a thin qcow2 overlay with the pulled image
//! as its read-only backing file, made in milliseconds whatever the image's
//! size. Such an image cannot be removed or replaced while its VM exists
//! (`using_image`), and removing the VM never touches the image. Where an
//! overlay cannot be made (an image that is not qcow2, or a QEMU that cannot
//! read the backing file) the disk is an independent copy of the image instead,
//! and re-pulling or deleting the image never affects that VM.

use crate::cloudinit::Seed;
use crate::fsd;
use crate::host::{HostUser, Platform};
use crate::image::ImageMeta;
use crate::paths::Paths;
use crate::qemu::{self, Qemu};
use crate::resources;
use crate::share::Transport;
use crate::ssh;
use crate::util::now_secs;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VmState {
    pub name: String,
    pub distro: String,
    pub version: String,
    pub arch: String,
    pub created_at: u64,
    /// Virtual size of the disk. The qcow2 file grows on demand up to this.
    pub disk_bytes: u64,
    pub user: String,
    pub uid: u32,
    pub gid: u32,
    /// The user's home directory in the guest.
    pub guest_home: String,
    /// The host's home directory path. When shared it is mounted at this same
    /// path in the guest. That mount is `guest_home` itself only if the two
    /// match; otherwise `guest_home` is a plain directory on the VM's disk.
    pub host_home: String,
    pub home_shared: bool,
    /// What the guest's fstab mounts the shared home with. Records from before
    /// virtio-fs have none, and mean 9p: such a VM is switched at its next start.
    #[serde(default)]
    pub home_transport: Transport,
    /// The virtio-fs server's pid while it runs.
    #[serde(default)]
    pub fsd_pid: Option<u32>,
    /// Whether the VM has been up before. First boot installs packages, so it
    /// is slower and says so. VMs recorded before this field existed have run.
    #[serde(default = "yes")]
    pub booted_before: bool,
    /// The WHPX profile this VM has reached SSH with; `None` until one has.
    #[serde(default)]
    pub whpx_profile: Option<qemu::WhpxProfile>,
    /// The disk is an overlay on the pulled image, which must stay where it is.
    /// VMs recorded before this existed have a copy of the image.
    #[serde(default)]
    pub overlay: bool,

    // Runtime state, updated on start/stop.
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub ssh_port: u16,
    #[serde(default)]
    pub started_at: Option<u64>,
    #[serde(default)]
    pub cpus: u32,
    #[serde(default)]
    pub memory_bytes: u64,
}

fn yes() -> bool {
    true
}

impl VmState {
    /// Where the shared host home is mounted in the guest (its host path), or
    /// `None` if the home is not shared.
    pub fn shared_home_path(&self) -> Option<&str> {
        self.home_shared.then_some(self.host_home.as_str())
    }
}

pub struct Vm {
    pub dir: PathBuf,
    pub state: VmState,
}

impl Vm {
    pub fn disk(&self) -> PathBuf {
        self.dir.join("disk.qcow2")
    }
    pub fn seed(&self) -> PathBuf {
        self.dir.join("seed.img")
    }
    pub fn efi_vars(&self) -> PathBuf {
        self.dir.join("efi-vars.fd")
    }
    pub fn key(&self) -> PathBuf {
        self.dir.join("id_ed25519")
    }
    pub fn known_hosts(&self) -> PathBuf {
        self.dir.join("known_hosts")
    }
    pub fn console_log(&self) -> PathBuf {
        self.dir.join("console.log")
    }
    pub fn qemu_log(&self) -> PathBuf {
        self.dir.join("qemu.log")
    }

    /// `ubuntu:24.04`
    pub fn reference(&self) -> String {
        format!("{}:{}", self.state.distro, self.state.version)
    }

    /// The pid of the running QEMU process, if the VM is up.
    pub fn running_pid(&self) -> Option<u32> {
        self.state.pid.filter(|&p| crate::proc::is_qemu(p))
    }

    pub fn is_running(&self) -> bool {
        self.running_pid().is_some()
    }

    /// Record that QEMU is no longer running, and with it the virtio-fs server.
    pub fn mark_stopped(&mut self) -> Result<()> {
        self.state.pid = None;
        self.state.fsd_pid = None;
        self.state.started_at = None;
        self.save()
    }

    pub fn save(&self) -> Result<()> {
        let tmp = self.dir.join("vm.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&self.state)?)?;
        std::fs::rename(&tmp, self.dir.join("vm.json"))
            .with_context(|| format!("saving {}", self.dir.display()))
    }
}

pub fn load(paths: &Paths, name: &str) -> Result<Option<Vm>> {
    let dir = paths.vm_dir(name);
    let bytes = match std::fs::read(dir.join("vm.json")) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let state = serde_json::from_slice(&bytes)
        .with_context(|| format!("{} is corrupt", dir.join("vm.json").display()))?;
    Ok(Some(Vm { dir, state }))
}

/// The backing file an overlay stores, relative to the VM's directory (and so
/// to the scratch directory it is built in, a sibling), so that moving the
/// whole store keeps it valid.
fn overlay_backing(image: &ImageMeta) -> String {
    format!(
        "../../images/{}/{}/{}/disk.qcow2",
        image.distro, image.version, image.arch
    )
}

/// The VM whose disk is an overlay on the pulled image `distro:version` for
/// `arch`, if there is one.
pub fn using_image(
    paths: &Paths,
    distro: &str,
    version: &str,
    arch: crate::host::Arch,
) -> Result<Option<String>> {
    // A VM is named after its distro: there is at most one to look at.
    Ok(load(paths, distro)?
        .filter(|vm| {
            vm.state.overlay && vm.state.version == version && vm.state.arch == arch.as_str()
        })
        .map(|vm| vm.state.name))
}

/// Make the VM's `disk` of `bytes` from `image`: an overlay where that works,
/// else a copy grown to size. Says whether it is an overlay.
fn make_disk(
    qemu: &Qemu,
    image: &ImageMeta,
    base_disk: &Path,
    disk: &Path,
    bytes: u64,
) -> Result<bool> {
    if let Some(virtual_size) = crate::image::qcow2_virtual_size(base_disk)
        && virtual_size > bytes
    {
        bail!(
            "the {} image needs a disk of {virtual_size} bytes, but the VM disk would be only \
             {bytes}; free space on the volume that holds the VM store",
            image.distro
        );
    }
    if crate::image::is_qcow2(base_disk) {
        match qemu.create_overlay(&overlay_backing(image), disk, bytes) {
            Ok(()) => return Ok(true),
            Err(e) => {
                eprintln!(
                    "note: could not make an overlay disk ({e:#}); copying the image instead"
                );
                let _ = std::fs::remove_file(disk);
            }
        }
    }
    std::fs::copy(base_disk, disk)
        .with_context(|| format!("copying {} to {}", base_disk.display(), disk.display()))?;
    qemu.resize(disk, bytes)?;
    Ok(false)
}

pub fn list(paths: &Paths) -> Result<Vec<Vm>> {
    let mut vms = Vec::new();
    let Ok(rd) = std::fs::read_dir(paths.vms()) else {
        return Ok(vms);
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Skip in-progress creations (".name.creating").
        if name.starts_with('.') {
            continue;
        }
        if let Some(vm) = load(paths, &name)? {
            vms.push(vm);
        }
    }
    vms.sort_by(|a, b| a.state.name.cmp(&b.state.name));
    Ok(vms)
}

/// Create the VM for `image`, built in a scratch directory and moved into place
/// only when complete so a failure never leaves a half-made VM behind.
pub fn create(
    paths: &Paths,
    platform: Platform,
    qemu: &Qemu,
    user: &HostUser,
    image: &ImageMeta,
    base_disk: &Path,
) -> Result<Vm> {
    // The image must stay as it is until the VM that stands on it is published.
    let _lock = crate::image::lock(paths)?;
    let name = image.distro.clone();
    let final_dir = paths.vm_dir(&name);
    let scratch = paths.vms().join(format!(".{name}.creating"));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).with_context(|| format!("creating {}", scratch.display()))?;

    let built = build(paths, platform, qemu, user, image, base_disk, &scratch);
    let state = match built {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&scratch);
            return Err(e);
        }
    };
    if let Err(e) = std::fs::rename(&scratch, &final_dir) {
        let _ = std::fs::remove_dir_all(&scratch);
        return Err(e).with_context(|| format!("creating {}", final_dir.display()));
    }
    Ok(Vm {
        dir: final_dir,
        state,
    })
}

fn build(
    paths: &Paths,
    platform: Platform,
    qemu: &Qemu,
    user: &HostUser,
    image: &ImageMeta,
    base_disk: &Path,
    dir: &Path,
) -> Result<VmState> {
    let name = &image.distro;
    let created_at = now_secs();

    // Disk: the largest power of two below the host volume's capacity, sparse.
    let disk_bytes = resources::disk_for(resources::volume_capacity(paths.root())?);
    let disk = dir.join("disk.qcow2");
    let overlay = make_disk(qemu, image, base_disk, &disk, disk_bytes)?;

    let family = crate::distro::lookup(&image.distro)
        .map(|d| d.family)
        .with_context(|| format!("unknown distro '{}'", image.distro))?;

    // Share the host home over virtio-fs where this machine can serve it, and
    // warn rather than fail where it can't: the VM is still useful without it.
    let home_shared = if !platform.supports_home_share() {
        eprintln!(
            "warning: sharing the host home directory is not supported on {}; the VM will \
             have its own /home/{}",
            platform.os.name(),
            user.name
        );
        false
    } else if !qemu.supports_virtiofs(platform.os) || !fsd::available(platform) {
        eprintln!(
            "warning: this machine cannot share the host home directory with {} ({}); the VM \
             will have its own /home/{}",
            qemu.system.display(),
            fsd::install_hint(platform.os),
            user.name
        );
        false
    } else {
        true
    };
    // The account's home is /home/<user>, whatever the host's layout. The host
    // home is shared at its own host path, and is the guest home only when that
    // path is the same (see cloudinit.rs).
    let guest_home = format!("/home/{}", user.name);
    let host_home = user
        .home
        .to_str()
        .with_context(|| format!("home directory {} is not valid UTF-8", user.home.display()))?
        .to_string();

    let public_key = ssh::generate_keypair(dir)?;

    if platform.arch == crate::host::Arch::Aarch64 {
        // aarch64 guests need UEFI; each VM gets its own variable store.
        let fw = qemu.firmware(platform.os)?;
        qemu::prepare_efi_vars(&fw.vars_template, &dir.join("efi-vars.fd"))?;
    }

    let packages: Vec<&str> = family
        .audio_packages()
        .iter()
        .chain(family.gui_packages())
        .copied()
        .collect();
    let instance_id = format!("vmmbox-{name}-{created_at}");
    Seed {
        hostname: name,
        instance_id: &instance_id,
        user,
        ssh_public_key: &public_key,
        guest_home: &guest_home,
        host_home: &host_home,
        share_home: home_shared,
        packages: &packages,
        kernel_modules_cmd: family.kernel_modules_cmd(),
    }
    .write_image(&dir.join("seed.img"))?;

    let state = VmState {
        name: name.clone(),
        distro: image.distro.clone(),
        version: image.version.clone(),
        arch: image.arch.clone(),
        created_at,
        disk_bytes,
        user: user.name.clone(),
        uid: user.uid,
        gid: user.gid,
        guest_home,
        host_home,
        home_shared,
        // New VMs always mount with virtio-fs, shared or not; only older ones
        // have anything to switch.
        home_transport: Transport::VirtioFs,
        fsd_pid: None,
        pid: None,
        ssh_port: 0,
        booted_before: false,
        whpx_profile: None,
        overlay,
        started_at: None,
        cpus: 0,
        memory_bytes: 0,
    };
    std::fs::write(dir.join("vm.json"), serde_json::to_vec_pretty(&state)?)?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::Arch;

    fn image(distro: &str, version: &str) -> ImageMeta {
        ImageMeta {
            distro: distro.into(),
            version: version.into(),
            arch: "x86_64".into(),
            file_name: String::new(),
            url: String::new(),
            algo: crate::checksum::Algo::Sha256,
            sha: String::new(),
            size: 0,
            pulled_at: 0,
        }
    }

    #[test]
    fn the_backing_path_is_relative_and_reaches_the_image() {
        let root = crate::testutil::temp_dir("overlay-path");
        let paths = Paths::with_root(root.clone());
        let backing = overlay_backing(&image("agenticlinux", "desktop"));
        assert!(!backing.starts_with('/'));
        // From the VM's directory, and from the scratch directory it is made in.
        let want = paths
            .image_dir("agenticlinux", "desktop", "x86_64")
            .join("disk.qcow2");
        std::fs::create_dir_all(want.parent().unwrap()).unwrap();
        std::fs::write(&want, b"x").unwrap();
        for dir in [
            paths.vm_dir("agenticlinux"),
            paths.vms().join(".agenticlinux.creating"),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
            assert_eq!(
                std::fs::canonicalize(dir.join(&backing)).unwrap(),
                std::fs::canonicalize(&want).unwrap()
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn only_an_overlay_vm_of_that_image_uses_it() {
        let root = crate::testutil::temp_dir("using-image");
        let paths = Paths::with_root(root.clone());
        let write = |state: &VmState| {
            let dir = paths.vm_dir(&state.name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("vm.json"), serde_json::to_vec(state).unwrap()).unwrap();
        };
        assert_eq!(using_image(&paths, "x", "1", Arch::Aarch64).unwrap(), None);
        let mut s = crate::testutil::vm_state("x");
        write(&s);
        assert_eq!(using_image(&paths, "x", "1", Arch::Aarch64).unwrap(), None);
        s.overlay = true;
        write(&s);
        assert_eq!(
            using_image(&paths, "x", "1", Arch::Aarch64)
                .unwrap()
                .as_deref(),
            Some("x")
        );
        assert_eq!(using_image(&paths, "x", "2", Arch::Aarch64).unwrap(), None);
        assert_eq!(using_image(&paths, "x", "1", Arch::X86_64).unwrap(), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn records_from_before_overlays_still_load_as_copies() {
        let mut v = serde_json::to_value(crate::testutil::vm_state("x")).unwrap();
        v.as_object_mut().unwrap().remove("overlay");
        let s: VmState = serde_json::from_value(v).unwrap();
        assert!(!s.overlay);
    }

    /// A `qemu-img` that logs its arguments to `calls` and makes the file that
    /// `create` is asked for, or fails `create` when `fail_create` is set.
    #[cfg(unix)]
    fn fake_qemu_img(dir: &Path, fail_create: bool) -> Qemu {
        let body = format!(
            "echo \"$@\" >> '{}/calls'\n\
             if [ \"$1\" = create ]; then\n\
               if {fail_create}; then echo 'cannot open the backing file' >&2; exit 1; fi\n\
               for a; do prev=$last; last=$a; done\n\
               : > \"$prev\"\n\
             fi",
            dir.display()
        );
        let img = crate::testutil::write_script(dir, "qemu-img", &body);
        Qemu::new(PathBuf::from("qemu"), img, None)
    }

    #[cfg(unix)]
    fn calls(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn a_qcow2_image_gets_an_overlay_of_the_size_and_is_not_copied() {
        let dir = crate::testutil::temp_dir("make-overlay");
        let qemu = fake_qemu_img(&dir, false);
        let base = dir.join("base.qcow2");
        std::fs::write(&base, b"QFI\xfb rest").unwrap();
        let disk = dir.join("disk.qcow2");
        let img = image("ubuntu", "24.04");
        assert!(make_disk(&qemu, &img, &base, &disk, 1 << 39).unwrap());
        assert_eq!(
            calls(&dir),
            [format!(
                "create -q -f qcow2 -b ../../images/ubuntu/24.04/x86_64/disk.qcow2 -F qcow2 {} 549755813888",
                disk.display()
            )]
        );
        // The disk is what qemu-img made, not a copy of the image.
        assert_eq!(std::fs::metadata(&disk).unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_qemu_that_cannot_make_the_overlay_gets_a_copy_grown_to_size() {
        let dir = crate::testutil::temp_dir("make-copy");
        let qemu = fake_qemu_img(&dir, true);
        let base = dir.join("base.qcow2");
        std::fs::write(&base, b"QFI\xfb rest").unwrap();
        let disk = dir.join("disk.qcow2");
        let img = image("ubuntu", "24.04");
        assert!(!make_disk(&qemu, &img, &base, &disk, 1 << 30).unwrap());
        let calls = calls(&dir);
        assert!(calls[0].starts_with("create "), "{calls:?}");
        assert_eq!(
            calls[1],
            format!("resize -f qcow2 {} 1073741824", disk.display())
        );
        assert_eq!(std::fs::read(&disk).unwrap(), b"QFI\xfb rest");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn an_image_larger_than_the_disk_is_refused() {
        let dir = crate::testutil::temp_dir("make-small");
        let qemu = fake_qemu_img(&dir, false);
        let base = dir.join("base.qcow2");
        let mut header = b"QFI\xfb".to_vec();
        header.resize(24, 0);
        header.extend_from_slice(&(2u64 << 30).to_be_bytes());
        std::fs::write(&base, header).unwrap();
        let disk = dir.join("disk.qcow2");
        let img = image("ubuntu", "24.04");
        let err = make_disk(&qemu, &img, &base, &disk, 1 << 30).unwrap_err();
        assert!(
            format!("{err:#}").contains("needs a disk of 2147483648"),
            "{err:#}"
        );
        assert!(calls(&dir).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn an_image_that_is_not_qcow2_is_copied_without_trying_an_overlay() {
        let dir = crate::testutil::temp_dir("make-raw");
        let qemu = fake_qemu_img(&dir, false);
        let base = dir.join("base.img");
        std::fs::write(&base, b"raw disk").unwrap();
        let disk = dir.join("disk.qcow2");
        let img = image("ubuntu", "24.04");
        assert!(!make_disk(&qemu, &img, &base, &disk, 1 << 30).unwrap());
        let calls = calls(&dir);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].starts_with("resize "), "{calls:?}");
        assert_eq!(std::fs::read(&disk).unwrap(), b"raw disk");
        let _ = std::fs::remove_dir_all(dir);
    }
}
