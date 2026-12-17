//! vmmbox's own build of QEMU, installed into `<data>/bin`.
//!
//! Built by `packaging/qemu/build.sh` and published as a GitHub release; the
//! version, revision and SHA-256 of each archive are pinned in `qemu_pins.rs`.
//! A target with no pin (Windows on Arm, an unsupported OS) uses the system QEMU. `VMMBOX_QEMU=system` forces that,
//! and `VMMBOX_QEMU_ARCHIVE=<file>` installs a local archive with no pin check.
//!
//! The archive unpacks into the data directory: `bin/` and `share/qemu/`
//! everywhere, `lib/` on macOS and Linux, DLLs in `bin/` on Windows. A manifest
//! of what it installed lets an upgrade remove stale files.

use crate::checksum::{Algo, Hasher};
use crate::host::{Arch, Os, Platform};
use crate::http::Http;
use crate::paths::Paths;
use crate::qemu::Search;
use crate::qemu_pins::{MIN_GLIBC, MIN_MACOS, PINS, REV, VERSION};
use crate::tools::find_binary;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

const RELEASE_REPO: &str = "ericcurtin/vmmbox";

/// `VMMBOX_QEMU=system`: use the QEMU on the system, never vmmbox's own.
pub const ENV_QEMU: &str = "VMMBOX_QEMU";
/// `VMMBOX_QEMU_ARCHIVE=<file>`: install this bundle archive, with no pin check.
pub const ENV_ARCHIVE: &str = "VMMBOX_QEMU_ARCHIVE";

/// The only top-level entries an archive may install; the rest is the user's.
const TOP_DIRS: &[&str] = &["bin", "lib", "share", "licenses"];
const TOP_FILES: &[&str] = &["COPYING", "COPYING.LIB", "NOTICE.txt"];

/// What was installed, recorded so an upgrade can clean up after it.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub version: String,
    pub rev: u32,
    pub target: String,
    /// Paths relative to the data directory, with `/` separators.
    pub files: Vec<String>,
    /// SHA-256 of the archive, for a bundle installed from `VMMBOX_QEMU_ARCHIVE`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_sha256: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// vmmbox's own QEMU is not in use here; the system QEMU is.
    NoBundle,
    UpToDate,
    Installed,
}

/// Where QEMU comes from on this run.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// `VMMBOX_QEMU=system`: only the system's QEMU, whatever is installed.
    ForcedSystem,
    /// No pinned bundle for this machine: the system QEMU is used.
    Fallback { why: String },
    /// The bundle pinned in this release, downloaded if need be.
    Pinned {
        target: &'static str,
        sha256: &'static str,
    },
    /// `VMMBOX_QEMU_ARCHIVE`: install this local file, with no pin check.
    Archive { path: PathBuf, target: &'static str },
}

impl Plan {
    /// Where to look for QEMU once the plan has been carried out.
    pub fn search(&self) -> Search {
        match self {
            Plan::ForcedSystem => Search::SystemOnly,
            Plan::Fallback { .. } | Plan::Pinned { .. } => Search::OwnThenSystem,
            // Running another QEMU would defeat asking for this one.
            Plan::Archive { .. } => Search::OwnOnly,
        }
    }

    /// Whether an install failure must stop vmmbox instead of falling back to the system QEMU.
    pub fn is_strict(&self) -> bool {
        matches!(self, Plan::Archive { .. })
    }

    /// For `vmmbox setup`: what is in use when nothing is installed.
    pub fn note(&self) -> String {
        match self {
            Plan::ForcedSystem => {
                format!("{ENV_QEMU}=system: the QEMU on your system is used, not vmmbox's own")
            }
            Plan::Fallback { why } => why.clone(),
            Plan::Pinned { .. } | Plan::Archive { .. } => String::new(),
        }
    }
}

/// The two environment overrides, read once so tests can set them.
#[derive(Debug, Default, Clone)]
pub struct Overrides {
    pub qemu: Option<String>,
    pub archive: Option<PathBuf>,
}

impl Overrides {
    pub fn from_env() -> Self {
        Self::from_values(std::env::var_os(ENV_QEMU), std::env::var_os(ENV_ARCHIVE))
    }

    /// An empty or blank value is the same as none.
    fn from_values(qemu: Option<std::ffi::OsString>, archive: Option<std::ffi::OsString>) -> Self {
        let text = |v: Option<std::ffi::OsString>| {
            v.map(|v| v.to_string_lossy().trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Self {
            qemu: text(qemu),
            archive: text(archive).map(PathBuf::from),
        }
    }
}

/// The bundle target for this host, published or not. Intel Macs and Windows on
/// Arm have none: QEMU does not build with MSYS2's CLANGARM64 toolchain.
fn host_target(platform: Platform) -> Option<&'static str> {
    match (platform.os, platform.arch) {
        (Os::Mac, Arch::Aarch64) => Some("aarch64-apple-darwin"),
        (Os::Linux, Arch::X86_64) => Some("x86_64-unknown-linux-musl"),
        (Os::Linux, Arch::Aarch64) => Some("aarch64-unknown-linux-musl"),
        (Os::Windows, Arch::X86_64) => Some("x86_64-pc-windows-msvc"),
        (Os::Mac, Arch::X86_64) | (Os::Windows, Arch::Aarch64) => None,
    }
}

fn pinned_sha(pins: &[(&'static str, &'static str)], target: &str) -> Option<&'static str> {
    pins.iter().find(|(t, _)| *t == target).map(|(_, h)| *h)
}

/// `15.0.1` or `2.35` as (major, minor); a missing minor is 0.
fn version_pair(v: &str) -> Option<(u32, u32)> {
    let mut parts = v.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = match parts.next() {
        Some(m) => m.parse().ok()?,
        None => 0,
    };
    Some((major, minor))
}

/// The oldest macOS release or glibc the bundle runs on; Windows has no floor.
fn floor(os: Os) -> Option<(u32, u32)> {
    match os {
        Os::Mac => Some((MIN_MACOS, 0)),
        Os::Linux => Some(MIN_GLIBC),
        Os::Windows => None,
    }
}

/// Whether this host can run the bundle: `os_version` is the macOS release or
/// the glibc version, and an unknown one (no glibc, as on Alpine) is too old.
fn os_supported(os: Os, os_version: Option<&str>) -> bool {
    match floor(os) {
        None => true,
        Some(min) => os_version.and_then(version_pair).is_some_and(|v| v >= min),
    }
}

/// `glibc 2.35` (the output of `getconf GNU_LIBC_VERSION`) as `2.35`.
fn parse_glibc(output: &str) -> Option<String> {
    let v = output.trim().strip_prefix("glibc ")?.trim();
    version_pair(v).map(|_| v.to_string())
}

/// What `os_supported` compares with the floor, for this machine.
fn host_os_version(os: Os) -> Option<String> {
    match os {
        Os::Mac => sysinfo::System::os_version(),
        Os::Linux => {
            let out = Command::new("getconf")
                .arg("GNU_LIBC_VERSION")
                .output()
                .ok()?;
            parse_glibc(&String::from_utf8_lossy(&out.stdout))
        }
        Os::Windows => None,
    }
}

/// The bundle target for this host, if it is pinned and this machine can run it.
fn target_for(
    platform: Platform,
    os_version: Option<&str>,
    pins: &[(&'static str, &'static str)],
) -> Option<&'static str> {
    if !os_supported(platform.os, os_version) {
        return None;
    }
    let target = host_target(platform)?;
    pinned_sha(pins, target).map(|_| target)
}

/// Why there is no bundle for this host, for `vmmbox setup` to say.
fn why_none(platform: Platform, os_version: Option<&str>) -> String {
    if !os_supported(platform.os, os_version) {
        return match platform.os {
            Os::Mac => format!(
                "vmmbox's QEMU needs macOS {MIN_MACOS} or newer; the QEMU on your system is used"
            ),
            _ => {
                let have = match os_version {
                    Some(v) => format!("this system has glibc {v}"),
                    None => "this system does not use glibc".to_string(),
                };
                format!(
                    "vmmbox's QEMU needs glibc {}.{} or newer ({have}); the QEMU on your system \
                     is used",
                    MIN_GLIBC.0, MIN_GLIBC.1
                )
            }
        };
    }
    match host_target(platform) {
        Some(target) => format!(
            "this vmmbox release has no pinned QEMU {VERSION} build for {target}; the QEMU on \
             your system is used"
        ),
        None => {
            "there is no vmmbox build of QEMU for this machine (Intel Macs and Windows on Arm); \
             the QEMU on your system is used"
                .into()
        }
    }
}

/// Decide where QEMU comes from; every input is an argument, for tests.
fn plan_with(
    platform: Platform,
    ov: &Overrides,
    os_version: Option<&str>,
    pins: &[(&'static str, &'static str)],
) -> Result<Plan> {
    let force_system = match ov.qemu.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None => false,
        Some("system") => true,
        Some(other) => bail!("{ENV_QEMU} is '{other}'; the only value it takes is 'system'"),
    };
    if let Some(archive) = &ov.archive {
        if force_system {
            bail!("{ENV_QEMU}=system and {ENV_ARCHIVE} are both set; they ask for opposite things");
        }
        if !archive.is_file() {
            bail!(
                "{ENV_ARCHIVE} is {}, which is not a file",
                archive.display()
            );
        }
        let target = host_target(platform).with_context(|| {
            format!("{ENV_ARCHIVE} is set, but vmmbox has no QEMU bundle for this machine")
        })?;
        let path = std::path::absolute(archive).unwrap_or_else(|_| archive.clone());
        return Ok(Plan::Archive { path, target });
    }
    if force_system {
        return Ok(Plan::ForcedSystem);
    }
    Ok(match target_for(platform, os_version, pins) {
        Some(target) => Plan::Pinned {
            target,
            sha256: pinned_sha(pins, target).context("no pinned checksum")?,
        },
        None => Plan::Fallback {
            why: why_none(platform, os_version),
        },
    })
}

/// Where QEMU comes from on this machine and run.
pub fn plan(platform: Platform) -> Result<Plan> {
    plan_with(
        platform,
        &Overrides::from_env(),
        host_os_version(platform.os).as_deref(),
        PINS,
    )
}

fn archive_name(target: &str, version: &str, rev: u32) -> String {
    format!("vmmbox-qemu-{version}-r{rev}-{target}.tar.xz")
}

fn archive_url(target: &str) -> String {
    format!(
        "https://github.com/{RELEASE_REPO}/releases/download/qemu-{VERSION}-r{REV}/{}",
        archive_name(target, VERSION, REV)
    )
}

pub fn installed(paths: &Paths) -> Option<Installed> {
    serde_json::from_slice(&std::fs::read(paths.bundle_manifest()).ok()?).ok()
}

fn files_present(paths: &Paths, i: &Installed) -> bool {
    !i.files.is_empty() && i.files.iter().all(|f| paths.root().join(f).exists())
}

/// Whether the pinned bundle for `target` is what is installed.
fn is_current(paths: &Paths, target: &str) -> bool {
    installed(paths).is_some_and(|i| {
        i.version == VERSION
            && i.rev == REV
            && i.target == target
            && i.archive_sha256.is_none()
            && files_present(paths, &i)
    })
}

/// Whether the bundle installed is this very archive.
fn is_current_archive(paths: &Paths, target: &str, sha256: &str) -> bool {
    installed(paths).is_some_and(|i| {
        i.target == target
            && i.archive_sha256.as_deref() == Some(sha256)
            && files_present(paths, &i)
    })
}

fn file_sha256(path: &Path) -> Result<String> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut hasher = Hasher::new(Algo::Sha256);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hasher.finish_hex());
        }
        hasher.update(&buf[..n]);
    }
}

/// Carry out `plan`; `http` is only called when a download is needed.
pub fn ensure(paths: &Paths, plan: &Plan, http: impl FnOnce() -> Result<Http>) -> Result<Outcome> {
    match plan {
        Plan::ForcedSystem | Plan::Fallback { .. } => Ok(Outcome::NoBundle),
        Plan::Pinned { target, sha256 } => {
            if is_current(paths, target) {
                return Ok(Outcome::UpToDate);
            }
            crate::http::note(&format!(
                "Installing QEMU {VERSION} into {} (one time)...",
                paths.bin().display()
            ));
            install_from(
                paths,
                &http()?,
                &archive_url(target),
                sha256,
                target,
                VERSION,
                REV,
            )?;
            Ok(Outcome::Installed)
        }
        Plan::Archive { path, target } => {
            eprintln!(
                "warning: {ENV_ARCHIVE} is set: using the QEMU bundle in {} with NO checksum or \
                 version check. Unset it to use the QEMU this vmmbox release pins.",
                path.display()
            );
            let sha = file_sha256(path)?;
            if is_current_archive(paths, target, &sha) {
                return Ok(Outcome::UpToDate);
            }
            install_archive(paths, path, target, "archive", 0, Some(&sha))
                .with_context(|| format!("installing {}", path.display()))?;
            Ok(Outcome::Installed)
        }
    }
}

/// Download `url`, verify it against `sha256`, and install it.
fn install_from(
    paths: &Paths,
    http: &Http,
    url: &str,
    sha256: &str,
    target: &str,
    version: &str,
    rev: u32,
) -> Result<()> {
    let dir = paths.root().join(".download");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let part = dir.join(format!("{}.part", archive_name(target, version, rev)));

    let result = (|| -> Result<()> {
        let dl = http.download(url, &part, Algo::Sha256, &format!("QEMU {version}"))?;
        if dl.digest != sha256 {
            bail!(
                "checksum mismatch for {url}: expected {sha256}, got {}; refusing to install it",
                dl.digest
            );
        }
        install_archive(paths, &part, target, version, rev, None)
    })();
    let _ = std::fs::remove_file(&part);
    result
}

fn tar_binary() -> Result<PathBuf> {
    // On Windows the system's bsdtar comes first: a GNU tar on PATH (Git for
    // Windows) mishandles Windows paths.
    let mut system = Vec::new();
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        system.push(PathBuf::from(root).join("System32"));
    }
    let found = find_binary("tar", &system, &[]).context(
        "tar not found; vmmbox needs it to unpack QEMU (it ships with macOS and Windows 10+)",
    )?;
    // Absolute: tar runs in the archive's directory.
    Ok(std::path::absolute(&found).unwrap_or(found))
}

/// `tar` run beside the archive and given `./name`: GNU tar reads `host:file`
/// as a remote file.
fn tar_command(archive: &Path) -> Result<Command> {
    let dir = archive.parent().filter(|d| !d.as_os_str().is_empty());
    let name = archive
        .file_name()
        .context("the archive has no file name")?;
    let mut cmd = Command::new(tar_binary()?);
    cmd.current_dir(dir.unwrap_or_else(|| Path::new(".")));
    cmd.arg("-f");
    let mut rel = std::ffi::OsString::from("./");
    rel.push(name);
    cmd.arg(rel);
    Ok(cmd)
}

/// The names in `archive`, from its table of contents.
fn list_archive(archive: &Path) -> Result<Vec<String>> {
    let out = tar_command(archive)?
        .arg("-t")
        .output()
        .context("running tar")?;
    if !out.status.success() {
        bail!(
            "could not read {} (an .tar.xz needs xz installed): {}",
            archive.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect())
}

/// Whether `name`, an archive entry or an installed path, stays inside the
/// directory it is unpacked into.
fn is_safe_path(name: &str) -> bool {
    !name.starts_with('/') && !name.contains(['\\', ':']) && !name.split('/').any(|c| c == "..")
}

fn check_names(names: &[String]) -> Result<()> {
    match names.iter().find(|n| !is_safe_path(n)) {
        Some(bad) => bail!("the QEMU archive contains an unsafe path: {bad}"),
        None => Ok(()),
    }
}

/// Unpack `archive` into the data directory, replacing any earlier bundle.
/// Nothing there is touched until the archive has unpacked and been checked.
fn install_archive(
    paths: &Paths,
    archive: &Path,
    target: &str,
    version: &str,
    rev: u32,
    archive_sha256: Option<&str>,
) -> Result<()> {
    let root = paths.root();
    let staging = root.join(".qemu-extract");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;

    let result = (|| -> Result<()> {
        check_names(&list_archive(archive)?)?;
        let status = tar_command(archive)?
            .arg("-x")
            .arg("-C")
            .arg(&staging)
            .status()
            .context("running tar")?;
        if !status.success() {
            bail!("could not unpack {}", archive.display());
        }

        let mut files = Vec::new();
        collect_files(&staging, &staging, &mut files)?;
        check_links(&staging, &files)?;
        validate(&files, target)?;

        // Remove the previous bundle's files so an upgrade leaves none stale.
        if let Some(old) = installed(paths) {
            for f in &old.files {
                let _ = std::fs::remove_file(root.join(f));
            }
            for f in &old.files {
                remove_empty_parents(root, &root.join(f));
            }
        }
        remove_asides(&paths.bin());

        for rel in &files {
            put_file(&staging.join(rel), &root.join(rel))?;
        }

        let manifest = Installed {
            version: version.to_string(),
            rev,
            target: target.to_string(),
            files,
            archive_sha256: archive_sha256.map(str::to_string),
        };
        let tmp = root.join("qemu-bundle.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&manifest)?)?;
        std::fs::rename(&tmp, paths.bundle_manifest())?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// Marks a file moved out of the way because Windows would not delete it.
const ASIDE: &str = ".vmmbox-old";

/// Move `from` to `to`, replacing what is there. Windows will not delete a
/// running program (a VM's QEMU) but lets it be renamed, so the old file is
/// moved aside and removed on a later install.
fn put_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::remove_file(to).is_err() && std::fs::symlink_metadata(to).is_ok() {
        let mut name = to.file_name().unwrap_or_default().to_os_string();
        name.push(format!("{ASIDE}-{}", std::process::id()));
        std::fs::rename(to, to.with_file_name(name)).with_context(|| {
            format!(
                "replacing {}: is a VM still running with it? Stop it and retry",
                to.display()
            )
        })?;
    }
    if std::fs::rename(from, to).is_err() {
        std::fs::copy(from, to).with_context(|| format!("installing {}", to.display()))?;
    }
    Ok(())
}

/// Delete files an earlier install moved aside (see `put_file`).
fn remove_asides(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().contains(ASIDE) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Regular files and symlinks under `dir`, as paths relative to `base`.
fn collect_files(base: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_files(base, &path, out)?;
        } else {
            let rel = path.strip_prefix(base)?;
            let parts: Vec<_> = rel.iter().map(|c| c.to_string_lossy()).collect();
            out.push(parts.join("/"));
        }
    }
    out.sort();
    Ok(())
}

/// A symlink may only point inside the bundle: relative, with no `..`.
fn check_links(base: &Path, files: &[String]) -> Result<()> {
    for rel in files {
        let path = base.join(rel);
        let is_link = std::fs::symlink_metadata(&path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if !is_link {
            continue;
        }
        let target = std::fs::read_link(&path)?;
        let t = target.to_string_lossy();
        if target.is_absolute() || !is_safe_path(&t.replace('\\', "/")) {
            bail!("the QEMU archive has a link that leaves the bundle: {rel} -> {t}");
        }
    }
    Ok(())
}

/// Whether this target's programs carry the `.exe` suffix.
fn is_windows_target(target: &str) -> bool {
    target.contains("-windows-")
}

/// A bundle must hold the emulator for its architecture, qemu-img and QEMU's
/// data files, and install only where a bundle may.
fn validate(files: &[String], target: &str) -> Result<()> {
    check_names(files)?;
    for f in files {
        let top = f.split('/').next().unwrap_or("");
        let allowed = if f.contains('/') {
            TOP_DIRS.contains(&top)
        } else {
            TOP_FILES.contains(&top)
        };
        if !allowed {
            bail!(
                "the QEMU archive would install {f}, which a QEMU bundle may not (it holds {} and {})",
                TOP_DIRS.join("/, ") + "/",
                TOP_FILES.join(", ")
            );
        }
    }
    let exe = if is_windows_target(target) {
        ".exe"
    } else {
        ""
    };
    let arch = target.split('-').next().unwrap_or("");
    let system = format!("bin/qemu-system-{arch}{exe}");
    let img = format!("bin/qemu-img{exe}");
    for want in [&system, &img] {
        if !files.contains(want) {
            bail!("the QEMU archive is missing {want}: it is not a bundle for {target}");
        }
    }
    if !files.iter().any(|f| f.starts_with("share/qemu/")) {
        bail!("the QEMU archive is missing share/qemu (QEMU's firmware and data files)");
    }
    Ok(())
}

/// Remove now-empty directories above `path`, up to but not including `root`.
fn remove_empty_parents(root: &Path, path: &Path) {
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) {
            break;
        }
        // remove_dir only succeeds on an empty directory.
        if std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: Platform = Platform {
        os: Os::Mac,
        arch: Arch::Aarch64,
    };
    const LINUX: Platform = Platform {
        os: Os::Linux,
        arch: Arch::X86_64,
    };
    const LINUX_ARM: Platform = Platform {
        os: Os::Linux,
        arch: Arch::Aarch64,
    };
    const WINDOWS: Platform = Platform {
        os: Os::Windows,
        arch: Arch::X86_64,
    };
    const WINDOWS_ARM: Platform = Platform {
        os: Os::Windows,
        arch: Arch::Aarch64,
    };
    const INTEL_MAC: Platform = Platform {
        os: Os::Mac,
        arch: Arch::X86_64,
    };
    const MAC_TARGET: &str = "aarch64-apple-darwin";
    const LINUX_TARGET: &str = "x86_64-unknown-linux-musl";
    const WINDOWS_TARGET: &str = "x86_64-pc-windows-msvc";

    const H: &str = "0000000000000000000000000000000000000000000000000000000000000001";
    const ALL_PINS: &[(&str, &str)] = &[
        (MAC_TARGET, H),
        (LINUX_TARGET, H),
        ("aarch64-unknown-linux-musl", H),
        (WINDOWS_TARGET, H),
    ];

    #[test]
    fn the_os_must_be_new_enough_for_the_bundle() {
        assert!(os_supported(Os::Mac, Some("15.0")));
        assert!(os_supported(Os::Mac, Some("26.0.1")));
        assert!(os_supported(Os::Mac, Some("15")));
        assert!(!os_supported(Os::Mac, Some("14.7.1")));
        // Not knowing is not good enough to install a binary that may not run.
        assert!(!os_supported(Os::Mac, None));
        assert!(!os_supported(Os::Mac, Some("sequoia")));
        let (major, minor) = MIN_GLIBC;
        assert!(os_supported(Os::Linux, Some(&format!("{major}.{minor}"))));
        assert!(os_supported(
            Os::Linux,
            Some(&format!("{major}.{}", minor + 4))
        ));
        assert!(os_supported(Os::Linux, Some(&format!("{}.0", major + 1))));
        assert!(!os_supported(
            Os::Linux,
            Some(&format!("{major}.{}", minor - 1))
        ));
        assert!(!os_supported(Os::Linux, Some("2.9")));
        assert!(!os_supported(Os::Linux, None), "musl has no glibc");
        assert!(os_supported(Os::Windows, None));
    }

    #[test]
    fn glibc_version_from_getconf() {
        assert_eq!(parse_glibc("glibc 2.35\n").as_deref(), Some("2.35"));
        assert_eq!(parse_glibc("glibc 2.17").as_deref(), Some("2.17"));
        assert_eq!(parse_glibc(""), None);
        assert_eq!(parse_glibc("musl 1.2"), None);
        assert_eq!(parse_glibc("glibc x.y"), None);
    }

    #[test]
    fn every_host_has_its_own_target() {
        assert_eq!(host_target(MAC), Some(MAC_TARGET));
        assert_eq!(host_target(LINUX), Some(LINUX_TARGET));
        assert_eq!(host_target(LINUX_ARM), Some("aarch64-unknown-linux-musl"));
        assert_eq!(host_target(WINDOWS), Some(WINDOWS_TARGET));
        assert_eq!(host_target(WINDOWS_ARM), None);
        assert_eq!(host_target(INTEL_MAC), None);
    }

    #[test]
    fn target_for_needs_a_pin_and_a_new_enough_os() {
        let new_glibc = Some("2.39");
        assert_eq!(target_for(MAC, Some("15.1"), ALL_PINS), Some(MAC_TARGET));
        assert_eq!(target_for(LINUX, new_glibc, ALL_PINS), Some(LINUX_TARGET));
        assert_eq!(
            target_for(LINUX_ARM, new_glibc, ALL_PINS),
            Some("aarch64-unknown-linux-musl")
        );
        assert_eq!(target_for(WINDOWS, None, ALL_PINS), Some(WINDOWS_TARGET));
        // Windows on Arm has no target at all, so no pin can name one.
        assert_eq!(target_for(WINDOWS_ARM, None, ALL_PINS), None);
        assert_eq!(target_for(LINUX, new_glibc, &[]), None);
        assert_eq!(target_for(WINDOWS, None, &[(MAC_TARGET, H)]), None);
        assert_eq!(target_for(LINUX, new_glibc, &[(MAC_TARGET, H)]), None);
        assert_eq!(target_for(MAC, Some("14.0"), ALL_PINS), None);
        assert_eq!(target_for(LINUX, Some("2.31"), ALL_PINS), None);
        assert_eq!(target_for(LINUX, None, ALL_PINS), None);
    }

    #[test]
    fn why_none_says_which_reason() {
        let mac = why_none(MAC, Some("14.0"));
        assert!(mac.contains(&format!("macOS {MIN_MACOS}")), "{mac}");
        let old = why_none(LINUX, Some("2.31"));
        assert!(old.contains("glibc") && old.contains("glibc 2.31"), "{old}");
        let musl = why_none(LINUX, None);
        assert!(musl.contains("does not use glibc"), "{musl}");
        let unpinned = why_none(WINDOWS, None);
        assert!(
            unpinned.contains("no pinned QEMU") && unpinned.contains(WINDOWS_TARGET),
            "{unpinned}"
        );
        for platform in [INTEL_MAC, WINDOWS_ARM] {
            let none = why_none(platform, Some("15.0"));
            assert!(none.contains("no vmmbox build"), "{none}");
            assert!(none.contains("Windows on Arm"), "{none}");
        }
    }

    fn scratch(tag: &str) -> (Paths, PathBuf) {
        let root = crate::testutil::temp_dir(&format!("bundle-{tag}"));
        (Paths::with_root(root.clone()), root)
    }

    /// Write (relative path, contents) pairs under a fresh `dir/<name>-src`.
    fn write_tree(dir: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let src = dir.join(format!("{name}-src"));
        let _ = std::fs::remove_dir_all(&src);
        for (rel, body) in files {
            let p = src.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
        }
        src
    }

    /// Build a .tar.xz from the pairs with the system tar.
    fn make_archive(dir: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
        tar_up(dir, name, &write_tree(dir, name, files))
    }

    fn tar_up(dir: &Path, name: &str, src: &Path) -> PathBuf {
        let archive = dir.join(format!("{name}.tar.xz"));
        let status = Command::new("tar")
            .arg("-cJf")
            .arg(&archive)
            .arg("-C")
            .arg(src)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success());
        archive
    }

    // The three layouts, as build.sh makes them.
    const MAC_BUNDLE: &[(&str, &str)] = &[
        ("bin/qemu-system-aarch64", "emulator v1"),
        ("bin/qemu-img", "img v1"),
        ("lib/libglib.dylib", "glib v1"),
        ("share/qemu/edk2-aarch64-code.fd", "fw v1"),
        ("NOTICE.txt", "n"),
        ("licenses/glib/COPYING", "l"),
    ];
    const LINUX_BUNDLE: &[(&str, &str)] = &[
        ("bin/qemu-system-x86_64", "emulator v1"),
        ("bin/qemu-img", "img v1"),
        ("lib/libglib-2.0.so.0", "glib v1"),
        ("share/qemu/bios-256k.bin", "fw v1"),
        ("COPYING", "c"),
        ("COPYING.LIB", "c"),
    ];
    const WINDOWS_BUNDLE: &[(&str, &str)] = &[
        ("bin/qemu-system-x86_64.exe", "emulator v1"),
        ("bin/qemu-img.exe", "img v1"),
        ("bin/libglib-2.0-0.dll", "glib v1"),
        ("share/qemu/bios-256k.bin", "fw v1"),
        ("NOTICE.txt", "n"),
    ];

    #[test]
    fn installs_each_layout_and_records_a_manifest() {
        for (tag, target, files, system) in [
            ("mac", MAC_TARGET, MAC_BUNDLE, "bin/qemu-system-aarch64"),
            (
                "linux",
                LINUX_TARGET,
                LINUX_BUNDLE,
                "bin/qemu-system-x86_64",
            ),
            (
                "windows",
                WINDOWS_TARGET,
                WINDOWS_BUNDLE,
                "bin/qemu-system-x86_64.exe",
            ),
        ] {
            let (paths, root) = scratch(&format!("install-{tag}"));
            let archive = make_archive(&root, "a", files);
            install_archive(&paths, &archive, target, "9.9.9", 1, None).unwrap();

            assert_eq!(
                std::fs::read_to_string(root.join(system)).unwrap(),
                "emulator v1",
                "{tag}"
            );
            for (rel, body) in files {
                assert_eq!(
                    std::fs::read_to_string(root.join(rel)).unwrap(),
                    *body,
                    "{tag}: {rel}"
                );
            }
            let m = installed(&paths).unwrap();
            assert_eq!((m.version.as_str(), m.rev), ("9.9.9", 1));
            assert_eq!(m.target, target);
            assert_eq!(m.archive_sha256, None);
            assert!(m.files.contains(&system.to_string()), "{m:?}");
            assert!(
                !root.join(".qemu-extract").exists(),
                "staging is cleaned up"
            );
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn a_bundle_for_another_layout_is_refused() {
        let (paths, root) = scratch("wrong-layout");
        let linux = make_archive(&root, "linux", LINUX_BUNDLE);
        let windows = make_archive(&root, "windows", WINDOWS_BUNDLE);
        let mac = make_archive(&root, "mac", MAC_BUNDLE);
        let err = |archive: &Path, target: &str| {
            install_archive(&paths, archive, target, "1", 1, None)
                .unwrap_err()
                .to_string()
        };
        assert!(err(&windows, LINUX_TARGET).contains("missing bin/qemu-system-x86_64"));
        assert!(err(&linux, WINDOWS_TARGET).contains("missing bin/qemu-system-x86_64.exe"));
        assert!(err(&mac, LINUX_TARGET).contains("missing bin/qemu-system-x86_64"));
        assert!(err(&linux, MAC_TARGET).contains("missing bin/qemu-system-aarch64"));
        assert!(installed(&paths).is_none());
        assert!(!paths.bin().exists(), "nothing was installed");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn upgrade_replaces_files_and_removes_stale_ones() {
        let (paths, root) = scratch("upgrade");
        let v1 = make_archive(&root, "v1", MAC_BUNDLE);
        install_archive(&paths, &v1, MAC_TARGET, "1.0.0", 1, None).unwrap();
        // Things that are not the bundle's must survive an upgrade.
        std::fs::create_dir_all(root.join("vms/ubuntu")).unwrap();
        std::fs::write(root.join("vms/ubuntu/disk.qcow2"), "my vm").unwrap();

        // v2 drops the library, renames the firmware and changes the emulator.
        let v2 = make_archive(
            &root,
            "v2",
            &[
                ("bin/qemu-system-aarch64", "emulator v2"),
                ("bin/qemu-img", "img v2"),
                ("share/qemu/edk2-new.fd", "fw v2"),
            ],
        );
        install_archive(&paths, &v2, MAC_TARGET, "2.0.0", 1, None).unwrap();

        assert_eq!(
            std::fs::read_to_string(paths.bin().join("qemu-system-aarch64")).unwrap(),
            "emulator v2"
        );
        assert!(
            !root.join("lib/libglib.dylib").exists(),
            "stale library removed"
        );
        assert!(!root.join("lib").exists(), "and its empty directory");
        assert!(!root.join("licenses").exists(), "and the licences");
        assert!(!root.join("NOTICE.txt").exists());
        assert!(!root.join("share/qemu/edk2-aarch64-code.fd").exists());
        assert!(root.join("share/qemu/edk2-new.fd").exists());
        assert_eq!(installed(&paths).unwrap().version, "2.0.0");
        assert_eq!(
            std::fs::read_to_string(root.join("vms/ubuntu/disk.qcow2")).unwrap(),
            "my vm",
            "user data is never touched"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_upgrade_across_targets_leaves_nothing_of_the_old_layout() {
        // e.g. a data directory shared between machines through a synced home.
        let (paths, root) = scratch("across");
        let win = make_archive(&root, "win", WINDOWS_BUNDLE);
        install_archive(&paths, &win, WINDOWS_TARGET, "1.0.0", 1, None).unwrap();
        let linux = make_archive(&root, "linux", LINUX_BUNDLE);
        install_archive(&paths, &linux, LINUX_TARGET, "1.0.0", 1, None).unwrap();
        assert!(!paths.bin().join("qemu-system-x86_64.exe").exists());
        assert!(!paths.bin().join("libglib-2.0-0.dll").exists());
        assert!(paths.bin().join("qemu-system-x86_64").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rejects_archives_that_are_not_a_qemu_bundle() {
        let (paths, root) = scratch("invalid");
        let archive = make_archive(&root, "bad", &[("bin/other", "x")]);
        let err = install_archive(&paths, &archive, MAC_TARGET, "1", 1, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing bin/qemu-system-aarch64"), "{err}");
        assert!(installed(&paths).is_none());
        assert!(!paths.bin().exists(), "nothing was installed");

        // The emulator and qemu-img are there, but not the firmware.
        let no_data = make_archive(
            &root,
            "nodata",
            &[("bin/qemu-system-aarch64", "x"), ("bin/qemu-img", "x")],
        );
        let err = install_archive(&paths, &no_data, MAC_TARGET, "1", 1, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("share/qemu"), "{err}");

        let ok = |extra: &str| {
            validate(
                &[
                    "bin/qemu-system-aarch64".into(),
                    "bin/qemu-img".into(),
                    "share/qemu/fw".into(),
                    extra.into(),
                ],
                MAC_TARGET,
            )
        };
        assert!(ok("lib/x.dylib").is_ok());
        assert!(ok("../evil").is_err());
        assert!(ok("bin/../../evil").is_err());
        assert!(ok("/etc/x").is_err());
        assert!(ok("C:/Windows/x").is_err());
        assert!(ok("bin\\..\\x").is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_archive_may_not_write_outside_the_bundle_directories() {
        let (paths, root) = scratch("escape");
        for evil in [
            "vms/ubuntu/disk.qcow2",
            "images/x",
            "qemu-bundle.json",
            "id_ed25519",
        ] {
            let mut files = LINUX_BUNDLE.to_vec();
            files.push((evil, "boom"));
            let archive = make_archive(&root, "evil", &files);
            let err = install_archive(&paths, &archive, LINUX_TARGET, "1", 1, None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("may not"), "{evil}: {err}");
            assert!(!paths.bin().exists(), "nothing was installed for {evil}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn links_that_leave_the_bundle_are_refused() {
        let (paths, root) = scratch("links");
        for (tag, link_target) in [("abs", "/etc/passwd"), ("up", "../../../etc/passwd")] {
            let src = write_tree(&root, tag, LINUX_BUNDLE);
            std::os::unix::fs::symlink(link_target, src.join("lib/escape.so")).unwrap();
            let archive = tar_up(&root, tag, &src);
            let err = install_archive(&paths, &archive, LINUX_TARGET, "1", 1, None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("leaves the bundle"), "{tag}: {err}");
            assert!(!paths.bin().exists());
        }
        let src = write_tree(&root, "ok", LINUX_BUNDLE);
        std::os::unix::fs::symlink("libglib-2.0.so.0", src.join("lib/libglib-2.0.so")).unwrap();
        let archive = tar_up(&root, "ok", &src);
        install_archive(&paths, &archive, LINUX_TARGET, "1", 1, None).unwrap();
        assert!(root.join("lib/libglib-2.0.so").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failed_validation_leaves_the_existing_install_alone() {
        let (paths, root) = scratch("keep");
        let good = make_archive(&root, "good", LINUX_BUNDLE);
        install_archive(&paths, &good, LINUX_TARGET, "1.0.0", 1, None).unwrap();
        let bad = make_archive(&root, "bad", &[("bin/other", "x")]);
        assert!(install_archive(&paths, &bad, LINUX_TARGET, "2.0.0", 1, None).is_err());
        assert_eq!(installed(&paths).unwrap().version, "1.0.0");
        assert!(paths.bin().join("qemu-system-x86_64").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_file_that_cannot_be_deleted_is_moved_aside_and_cleaned_up_later() {
        let (paths, root) = scratch("aside");
        let to = root.join("bin/qemu-img");
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(&to, "old").unwrap();
        let from = root.join("new");
        std::fs::write(&from, "new").unwrap();
        put_file(&from, &to).unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");

        // What put_file leaves behind when a delete fails is removed next time.
        let aside = root.join(format!("bin/qemu-img{ASIDE}-1"));
        std::fs::write(&aside, "old").unwrap();
        remove_asides(&paths.bin());
        assert!(!aside.exists());
        assert!(to.exists(), "the live file is not touched");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn downloads_verifies_and_installs() {
        let Ok(http) = Http::new() else {
            return;
        };
        let (paths, root) = scratch("download");
        let archive = make_archive(&root, "dl", LINUX_BUNDLE);
        let body = std::fs::read(&archive).unwrap();
        let port = crate::testutil::serve(vec![("/file".into(), body)]);
        let url = format!("http://127.0.0.1:{port}/file");

        // The wrong hash must refuse to install anything.
        let err = install_from(
            &paths,
            &http,
            &url,
            &"0".repeat(64),
            LINUX_TARGET,
            "1.0.0",
            1,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(installed(&paths).is_none());
        assert!(!paths.bin().exists());
        assert!(
            !root
                .join(format!(
                    ".download/vmmbox-qemu-1.0.0-r1-{LINUX_TARGET}.tar.xz.part"
                ))
                .exists()
        );

        // The right one installs, following a redirect.
        let sha = file_sha256(&archive).unwrap();
        let url = format!("http://127.0.0.1:{port}/redir");
        install_from(&paths, &http, &url, &sha, LINUX_TARGET, "1.0.0", 1).unwrap();
        assert!(paths.bin().join("qemu-img").exists());
        assert_eq!(installed(&paths).unwrap().version, "1.0.0");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn current_means_pinned_version_and_files_present() {
        let (paths, root) = scratch("current");
        let archive = make_archive(&root, "c", MAC_BUNDLE);
        assert!(!is_current(&paths, MAC_TARGET), "nothing installed yet");
        install_archive(&paths, &archive, MAC_TARGET, VERSION, REV, None).unwrap();
        assert!(is_current(&paths, MAC_TARGET));
        assert!(!is_current(&paths, LINUX_TARGET), "other target");
        std::fs::remove_file(paths.bin().join("qemu-img")).unwrap();
        assert!(
            !is_current(&paths, MAC_TARGET),
            "a deleted file triggers a reinstall"
        );

        install_archive(&paths, &archive, MAC_TARGET, "0.0.1", REV, None).unwrap();
        assert!(
            !is_current(&paths, MAC_TARGET),
            "an older version is not current"
        );
        install_archive(&paths, &archive, MAC_TARGET, VERSION, REV + 1, None).unwrap();
        assert!(
            !is_current(&paths, MAC_TARGET),
            "another revision is not current"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn manifests_of_the_old_shape_still_load() {
        // Written before archive installs existed: no archive_sha256.
        let (paths, root) = scratch("oldshape");
        std::fs::write(
            paths.bundle_manifest(),
            r#"{"version":"10.0.0","rev":2,"target":"aarch64-apple-darwin","files":["bin/qemu-img"]}"#,
        )
        .unwrap();
        let m = installed(&paths).unwrap();
        assert_eq!(m.version, "10.0.0");
        assert_eq!(m.archive_sha256, None);
        assert!(
            !is_current(&paths, MAC_TARGET),
            "a different version is replaced"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `qemu_pins.rs` is generated from `packaging/qemu/VERSION` by pin.sh.
    #[test]
    fn the_pins_file_matches_the_version_file() {
        let version = include_str!("../packaging/qemu/VERSION");
        let value = |key: &str| {
            version
                .lines()
                .find_map(|l| l.strip_prefix(&format!("{key}=")))
                .unwrap_or_else(|| panic!("VERSION has no {key}"))
                .to_string()
        };
        assert_eq!(value("QEMU_VERSION"), crate::qemu_pins::VERSION);
        assert_eq!(value("BUNDLE_REV"), crate::qemu_pins::REV.to_string());
        // And the tarball it names has a checksum.
        let sums = include_str!("../packaging/qemu/qemu-tarballs.sha256");
        let tarball = format!("qemu-{}.tar.xz", crate::qemu_pins::VERSION);
        assert!(
            sums.lines()
                .any(|l| l.split_whitespace().nth(1) == Some(tarball.as_str())),
            "no checksum for {tarball}"
        );
    }

    /// Changing the shared version is a decision (see VERSION), so a test says so.
    #[test]
    fn the_shared_version_is_11_0_5() {
        assert_eq!(crate::qemu_pins::VERSION, "11.0.5");
        const {
            assert!(
                crate::qemu_pins::REV >= 3,
                "r1 and r2 are macOS-only releases"
            )
        };
    }

    #[test]
    fn urls_and_names() {
        assert_eq!(
            archive_name(MAC_TARGET, "11.0.5", 3),
            "vmmbox-qemu-11.0.5-r3-aarch64-apple-darwin.tar.xz"
        );
        for target in [MAC_TARGET, LINUX_TARGET, WINDOWS_TARGET] {
            let u = archive_url(target);
            assert!(
                u.starts_with("https://github.com/ericcurtin/vmmbox/releases/download/qemu-"),
                "{u}"
            );
            assert!(u.ends_with(&format!("-{target}.tar.xz")), "{u}");
            assert!(u.contains(&format!("/qemu-{VERSION}-r{REV}/")), "{u}");
        }
    }

    #[test]
    fn the_environment_values_are_trimmed_and_blank_means_unset() {
        let v = |s: &str| Some(std::ffi::OsString::from(s));
        let ov = Overrides::from_values(v(" system "), v("/tmp/q.tar.xz"));
        assert_eq!(ov.qemu.as_deref(), Some("system"));
        assert_eq!(ov.archive, Some(PathBuf::from("/tmp/q.tar.xz")));
        let ov = Overrides::from_values(v(""), v("  "));
        assert_eq!((ov.qemu, ov.archive), (None, None));
        let ov = Overrides::from_values(None, None);
        assert_eq!((ov.qemu, ov.archive), (None, None));
    }

    fn overrides(qemu: Option<&str>, archive: Option<&Path>) -> Overrides {
        Overrides {
            qemu: qemu.map(str::to_string),
            archive: archive.map(Path::to_path_buf),
        }
    }

    #[test]
    fn no_override_follows_the_pins() {
        let plan = plan_with(LINUX, &overrides(None, None), Some("2.39"), ALL_PINS).unwrap();
        assert_eq!(
            plan,
            Plan::Pinned {
                target: LINUX_TARGET,
                sha256: H
            }
        );
        assert_eq!(plan.search(), Search::OwnThenSystem);
        assert!(!plan.is_strict());
        let plan = plan_with(LINUX, &overrides(None, None), Some("2.39"), &[]).unwrap();
        assert!(matches!(&plan, Plan::Fallback { why } if why.contains("no pinned QEMU")));
        assert_eq!(plan.search(), Search::OwnThenSystem);
        assert!(plan.note().contains("system"));
        let plan = plan_with(LINUX, &overrides(None, None), Some("2.31"), ALL_PINS).unwrap();
        assert!(matches!(&plan, Plan::Fallback { why } if why.contains("glibc")));
    }

    #[test]
    fn vmmbox_qemu_system_forces_the_system_qemu() {
        for platform in [MAC, LINUX, WINDOWS] {
            let plan = plan_with(
                platform,
                &overrides(Some("system"), None),
                Some("15.0"),
                ALL_PINS,
            )
            .unwrap();
            assert_eq!(plan, Plan::ForcedSystem);
            assert_eq!(plan.search(), Search::SystemOnly);
            assert!(plan.note().contains("VMMBOX_QEMU=system"));
        }
        // Case and spaces do not matter; other words are an error, not a guess.
        let plan = plan_with(
            LINUX,
            &overrides(Some("SYSTEM"), None),
            Some("2.39"),
            ALL_PINS,
        )
        .unwrap();
        assert_eq!(plan, Plan::ForcedSystem);
        let err = plan_with(
            LINUX,
            &overrides(Some("bundle"), None),
            Some("2.39"),
            ALL_PINS,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("VMMBOX_QEMU") && err.contains("'bundle'"),
            "{err}"
        );
        let (paths, root) = scratch("forced");
        let out = ensure(&paths, &Plan::ForcedSystem, || panic!("no download")).unwrap();
        assert_eq!(out, Outcome::NoBundle);
        assert!(!paths.bin().exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_archive_override_is_checked_before_it_is_used() {
        let (_, root) = scratch("archive-plan");
        let archive = make_archive(&root, "a", LINUX_BUNDLE);

        // Every host with a target takes it, with no pin and any glibc.
        for (platform, target) in [
            (MAC, MAC_TARGET),
            (LINUX, LINUX_TARGET),
            (LINUX_ARM, "aarch64-unknown-linux-musl"),
            (WINDOWS, WINDOWS_TARGET),
        ] {
            let plan = plan_with(platform, &overrides(None, Some(&archive)), None, &[]).unwrap();
            let Plan::Archive { path, target: t } = &plan else {
                panic!("{plan:?}");
            };
            assert_eq!(*t, target);
            assert!(path.is_absolute());
            assert_eq!(plan.search(), Search::OwnOnly);
            assert!(plan.is_strict(), "an archive that fails must not fall back");
        }

        let err = plan_with(
            LINUX,
            &overrides(None, Some(&root.join("missing.tar.xz"))),
            Some("2.39"),
            ALL_PINS,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("VMMBOX_QEMU_ARCHIVE") && err.contains("not a file"),
            "{err}"
        );
        let err = plan_with(LINUX, &overrides(None, Some(&root)), Some("2.39"), ALL_PINS)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a file"), "a directory: {err}");

        let err = plan_with(
            LINUX,
            &overrides(Some("system"), Some(&archive)),
            Some("2.39"),
            ALL_PINS,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("both set"), "{err}");

        for platform in [INTEL_MAC, WINDOWS_ARM] {
            let err = plan_with(platform, &overrides(None, Some(&archive)), None, ALL_PINS)
                .unwrap_err()
                .to_string();
            assert!(err.contains("no QEMU bundle for this machine"), "{err}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_archive_is_installed_once_and_again_when_it_changes() {
        let (paths, root) = scratch("archive-install");
        let archive = make_archive(&root, "a", LINUX_BUNDLE);
        let plan = Plan::Archive {
            path: archive.clone(),
            target: LINUX_TARGET,
        };
        let no_http = || -> Result<Http> { panic!("an archive needs no download") };

        assert_eq!(ensure(&paths, &plan, no_http).unwrap(), Outcome::Installed);
        let m = installed(&paths).unwrap();
        assert_eq!(m.target, LINUX_TARGET);
        assert_eq!(
            m.archive_sha256.as_deref(),
            Some(file_sha256(&archive).unwrap().as_str())
        );
        // No pin was consulted: the version is not the pinned one.
        assert_ne!((m.version.as_str(), m.rev), (VERSION, REV));
        assert_eq!(ensure(&paths, &plan, no_http).unwrap(), Outcome::UpToDate);

        // A different file at the same path is installed over it.
        let mut changed = LINUX_BUNDLE.to_vec();
        changed[0] = ("bin/qemu-system-x86_64", "emulator v2");
        let again = make_archive(&root, "a", &changed);
        assert_eq!(again, archive);
        assert_eq!(ensure(&paths, &plan, no_http).unwrap(), Outcome::Installed);
        assert_eq!(
            std::fs::read_to_string(paths.bin().join("qemu-system-x86_64")).unwrap(),
            "emulator v2"
        );

        // It is not "current" for the pinned plan, which replaces it.
        assert!(!is_current(&paths, LINUX_TARGET));

        // A broken archive is an error, and leaves the install alone.
        let bad = make_archive(&root, "bad", &[("bin/other", "x")]);
        let bad_plan = Plan::Archive {
            path: bad,
            target: LINUX_TARGET,
        };
        let err = format!("{:#}", ensure(&paths, &bad_plan, no_http).unwrap_err());
        assert!(err.contains("missing bin/qemu-system-x86_64"), "{err}");
        assert!(paths.bin().join("qemu-system-x86_64").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_pinned_plan_downloads_only_when_it_must() {
        let (paths, root) = scratch("pinned-ensure");
        let archive = make_archive(&root, "a", MAC_BUNDLE);
        install_archive(&paths, &archive, MAC_TARGET, VERSION, REV, None).unwrap();
        let plan = Plan::Pinned {
            target: MAC_TARGET,
            sha256: H,
        };
        let out = ensure(&paths, &plan, || panic!("must not download")).unwrap();
        assert_eq!(out, Outcome::UpToDate);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
