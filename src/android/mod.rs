//! `vmmbox run android`: Google's SDK system image on QEMU.
//!
//! The unmodified `google_apis` SDK system image (`system-images;android-36.1;google_apis;<abi>`)
//! boots with a kernel and initrd (initrd.rs), virtio disks in the order its fstab wants
//! (launch.rs), gfxstream rendering through virtio-gpu, and what it cannot find supplied
//! through the guest's shell after boot (console.rs).

pub mod adb;
pub mod console;
pub mod initrd;
pub mod launch;
pub mod repo;
pub mod run;

use crate::checksum::{Algo, Hasher};
use crate::host::{Arch, Os, Platform};
use crate::http::Http;
use crate::image::{ImageMeta, Images};
use crate::paths::Paths;
use crate::qemu::Qemu;
use crate::util::{dir_size, now_secs};
use anyhow::{Context, Result, bail};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The API level vmmbox runs: the one the boot recipe was tested with.
pub const API_LEVEL: &str = "36.1";
/// Name of the distro in the catalog and of its VM.
pub const NAME: &str = "android";
/// The SDK repository index that lists the system images, their checksums and licences.
pub const REPOSITORY_URL: &str =
    "https://dl.google.com/android/repository/sys-img/google_apis/sys-img2-3.xml";
const DOWNLOAD_BASE: &str = "https://dl.google.com/android/repository/sys-img/google_apis/";
/// Where Google publishes the licence terms in prose.
pub const TERMS_URL: &str = "https://developer.android.com/studio/terms";
/// `/data`, fixed at creation: the guest's own ext4 (the template's size).
pub const DATA_BYTES: u64 = 8 << 30;
/// Guest memory: what a vmmbox guest would get, within what Android runs well in.
const MIN_MEMORY: u64 = 2 << 30;
const MAX_MEMORY: u64 = 4 << 30;
const MAX_CPUS: u32 = 4;

/// The pre-made ext4 `/data` (see packaging/android/data-template.sh), a zlib-deflated qcow2.
const DATA_TEMPLATE: &[u8] = include_bytes!("data-template.qcow2.z");

/// Archive files the guest does not use: the vendor partition is inside `super`, and
/// `userdata.img` is a template for the emulator's own formatting.
const SKIPPED: &[&str] = &["vendor.img", "userdata.img"];

/// Hosts where the Android guest has been made to work.
const SUPPORTED: &[(Os, Arch)] = &[
    (Os::Linux, Arch::X86_64),
    (Os::Linux, Arch::Aarch64),
    (Os::Mac, Arch::Aarch64),
];

/// Fail, with the reason, unless this host runs the Android guest.
pub fn check_host(platform: Platform) -> Result<()> {
    if SUPPORTED.contains(&(platform.os, platform.arch)) {
        return Ok(());
    }
    let why = match platform.os {
        Os::Linux => "only Linux x86_64 and aarch64 hosts".to_string(),
        Os::Mac => "macOS on Intel: only Apple silicon, which has no Intel guests, is supported"
            .to_string(),
        Os::Windows => "Windows: gfxstream, the renderer the image's graphics need, has not been \
                        built into vmmbox's Windows QEMU bundle (nothing there has been shown to \
                        work yet)"
            .to_string(),
    };
    bail!(
        "`vmmbox run android` is not supported on {} {} ({why}); it boots Android with KVM on \
         Linux x86_64 and aarch64 and with HVF on macOS Apple silicon",
        platform.os.name(),
        platform.arch.as_str()
    )
}

// ---------------------------------------------------------------- licence

fn license_file(paths: &Paths, id: &str) -> PathBuf {
    paths.root().join("licenses").join(id)
}

/// The record that the user accepted licence `l`: the SHA-256 of the text they
/// were pointed at, so a licence that changes asks again.
pub fn license_digest(l: &repo::License) -> String {
    let mut h = Hasher::new(Algo::Sha256);
    h.update(l.text.as_bytes());
    h.finish_hex()
}

pub fn license_accepted(paths: &Paths, l: &repo::License) -> bool {
    std::fs::read_to_string(license_file(paths, &l.id)).is_ok_and(|s| s.trim() == license_digest(l))
}

pub fn record_acceptance(paths: &Paths, l: &repo::License) -> Result<()> {
    let f = license_file(paths, &l.id);
    std::fs::create_dir_all(f.parent().expect("licence files have a directory"))
        .with_context(|| format!("creating the licence directory for {}", f.display()))?;
    std::fs::write(&f, format!("{}\n", license_digest(l)))
        .with_context(|| format!("recording acceptance in {}", f.display()))
}

/// Where the licence text is written for the user to read before accepting.
fn license_text_file(paths: &Paths, id: &str) -> PathBuf {
    paths.root().join("licenses").join(format!("{id}.txt"))
}

/// What to tell a user who has not accepted the licence yet.
pub fn license_prompt(paths: &Paths, l: &repo::License, size: u64) -> Result<String> {
    let text = license_text_file(paths, &l.id);
    std::fs::create_dir_all(text.parent().expect("licence files have a directory"))
        .and_then(|()| std::fs::write(&text, &l.text))
        .with_context(|| format!("writing the licence text to {}", text.display()))?;
    Ok(format!(
        "The Android system image ({}) is licensed by Google under the '{}' terms.\n\
         Read them in {} (also {TERMS_URL}), then accept them to download the image:\n\n    \
         vmmbox pull android --accept-license\n",
        crate::util::format_bytes(size),
        l.id,
        text.display()
    ))
}

// ---------------------------------------------------------------- image store

pub fn image_dir(paths: &Paths, arch: Arch) -> PathBuf {
    paths.image_dir(NAME, API_LEVEL, arch.as_str())
}

/// The files of a pulled image that boot needs.
pub struct ImageFiles {
    pub kernel: PathBuf,
    pub ramdisk: PathBuf,
    pub system: PathBuf,
    pub metadata: PathBuf,
}

impl ImageFiles {
    pub fn new(dir: &Path) -> Self {
        Self {
            kernel: dir.join("kernel-ranchu"),
            ramdisk: dir.join("ramdisk.img"),
            system: dir.join("system.img"),
            metadata: dir.join("encryptionkey.img"),
        }
    }

    pub fn missing(&self) -> Option<&Path> {
        [&self.kernel, &self.ramdisk, &self.system, &self.metadata]
            .into_iter()
            .map(PathBuf::as_path)
            .find(|p| !p.is_file())
    }
}

/// Unpack the archive's `<abi>/` directory into `dest`. Zero blocks of the
/// large raw images are left as holes, so the 4.4 GB `system.img` takes what is in it.
pub fn extract(zip_path: &Path, abi: &str, dest: &Path) -> Result<()> {
    let file =
        std::fs::File::open(zip_path).with_context(|| format!("opening {}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file).context("the download is not a zip archive")?;
    let prefix = format!("{abi}/");
    let mut found = 0;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let Some(name) = entry.enclosed_name() else {
            bail!(
                "the archive has an unsafe path ({}); it may be corrupt",
                entry.name().unwrap_or_default()
            );
        };
        let Ok(rel) = name.strip_prefix(&prefix) else {
            continue;
        };
        if entry.is_dir() || rel.as_os_str().is_empty() {
            continue;
        }
        if SKIPPED.iter().any(|s| rel == Path::new(s)) {
            continue;
        }
        let out = dest.join(rel);
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        write_sparse(&mut entry, &out).with_context(|| format!("unpacking {}", out.display()))?;
        found += 1;
    }
    if found == 0 {
        bail!("the archive has no {prefix} directory");
    }
    Ok(())
}

/// Copy `from` to `out`, leaving the all-zero blocks unwritten.
fn write_sparse(from: &mut impl Read, out: &Path) -> Result<()> {
    const BLOCK: usize = 64 * 1024;
    let mut f = std::fs::File::create(out)?;
    let mut buf = vec![0u8; BLOCK];
    let mut len = 0u64;
    loop {
        let mut n = 0;
        while n < BLOCK {
            let r = from.read(&mut buf[n..])?;
            if r == 0 {
                break;
            }
            n += r;
        }
        if n == 0 {
            break;
        }
        if buf[..n].iter().all(|&b| b == 0) {
            f.seek(SeekFrom::Current(n as i64))?;
        } else {
            f.write_all(&buf[..n])?;
        }
        len += n as u64;
        if n < BLOCK {
            break;
        }
    }
    f.set_len(len)?;
    Ok(())
}

/// `vmmbox pull android`: fetch the index, check the licence, download, verify
/// the SHA-1, unpack. The licence is never accepted for the user.
pub fn pull(
    paths: &Paths,
    http: &Http,
    arch: Arch,
    accept_license: bool,
) -> Result<(ImageMeta, bool)> {
    let xml = http
        .get_text(REPOSITORY_URL)
        .with_context(|| format!("fetching Google's SDK index {REPOSITORY_URL}"))?;
    let (package, license) = repo::find_package(&xml, arch)?;
    let dir = image_dir(paths, arch);

    if let Some(local) = Images::new(paths).find(NAME, API_LEVEL, arch)
        && local.sha == package.sha1
    {
        return Ok((local, false));
    }
    if !license_accepted(paths, &license) {
        if !accept_license {
            bail!("{}", license_prompt(paths, &license, package.size)?);
        }
        license_prompt(paths, &license, package.size)?;
        record_acceptance(paths, &license)?;
    }

    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let part = dir.join("image.zip.part");
    let url = format!("{DOWNLOAD_BASE}{}", package.url);
    let label = format!("Android {API_LEVEL} {}", package.abi);
    let result = (|| -> Result<ImageMeta> {
        let dl = http.download(&url, &part, Algo::Sha1, &label)?;
        if dl.digest != package.sha1 {
            bail!(
                "checksum mismatch for {}: expected {}, got {}",
                package.url,
                package.sha1,
                dl.digest
            );
        }
        let staging = dir.join(".unpacking");
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging)
            .with_context(|| format!("creating {}", staging.display()))?;
        extract(&part, &package.abi, &staging)?;
        let _ = std::fs::remove_file(dir.join("meta.json"));
        for entry in std::fs::read_dir(&staging)? {
            let entry = entry?;
            let to = dir.join(entry.file_name());
            if to.is_dir() {
                std::fs::remove_dir_all(&to)?;
            }
            std::fs::rename(entry.path(), &to)
                .with_context(|| format!("installing {}", to.display()))?;
        }
        let _ = std::fs::remove_dir_all(&staging);
        if let Some(p) = ImageFiles::new(&dir).missing() {
            bail!(
                "the archive has no {}",
                p.file_name().unwrap_or_default().to_string_lossy()
            );
        }
        let meta = ImageMeta {
            distro: NAME.to_string(),
            version: API_LEVEL.to_string(),
            arch: arch.as_str().to_string(),
            file_name: package.url.clone(),
            url,
            algo: Algo::Sha1,
            sha: package.sha1.clone(),
            size: dir_size(&dir).saturating_sub(std::fs::metadata(&part).map_or(0, |m| m.len())),
            pulled_at: now_secs(),
        };
        std::fs::write(dir.join("meta.json"), serde_json::to_vec_pretty(&meta)?)?;
        Ok(meta)
    })();
    let _ = std::fs::remove_file(&part);
    match result {
        Ok(m) => Ok((m, true)),
        Err(e) => {
            let _ = std::fs::remove_dir_all(dir.join(".unpacking"));
            Err(e)
        }
    }
}

// ---------------------------------------------------------------- VM disks

/// Write the empty `/data` file system to `dest`.
pub fn write_data_disk(dest: &Path) -> Result<()> {
    let mut qcow2 = Vec::new();
    flate2::read::ZlibDecoder::new(DATA_TEMPLATE)
        .read_to_end(&mut qcow2)
        .context("unpacking the /data template")?;
    if qcow2.get(..4) != Some(b"QFI\xfb") {
        bail!("the /data template is not a qcow2 image");
    }
    std::fs::write(dest, qcow2).with_context(|| format!("writing {}", dest.display()))
}

/// The disks of a new Android VM in `dir`: overlays on the image's system and
/// metadata disks, and a fresh `/data`.
pub fn create_disks(qemu: &Qemu, image: &ImageFiles, files: &launch::VmFiles) -> Result<()> {
    qemu.create_overlay(&image.system, "raw", &files.system(), None)?;
    qemu.create_overlay(&image.metadata, "raw", &files.metadata(), None)?;
    write_data_disk(&files.data())
}

// ---------------------------------------------------------------- sizing

/// vCPUs and memory for an Android guest on a host with `cpus` and `memory`
/// available to guests (see resources.rs): at most 4 and 4 GiB, the most the
/// emulator itself uses by default.
pub fn size_guest(cpus: u32, memory_bytes: u64) -> Result<(u32, u64)> {
    let memory = memory_bytes.min(MAX_MEMORY);
    if memory < MIN_MEMORY {
        bail!(
            "an Android guest needs at least {} of memory, and this host would give it {}",
            crate::util::format_bytes(MIN_MEMORY),
            crate::util::format_bytes(memory_bytes)
        );
    }
    Ok((cpus.clamp(2, MAX_CPUS), memory))
}

/// The ports and serial a guest is given.
pub fn serial_number(name: &str) -> String {
    let tail: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(10)
        .collect();
    format!("VMMBOX{}", tail.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_zip(path: &Path, files: &[(&str, &[u8])]) {
        let f = std::fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, data) in files {
            z.start_file(*name, opts).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn linux_and_apple_silicon_are_supported_and_the_others_get_a_reason() {
        for arch in [Arch::X86_64, Arch::Aarch64] {
            assert!(
                check_host(Platform {
                    os: Os::Linux,
                    arch
                })
                .is_ok()
            );
        }
        assert!(
            check_host(Platform {
                os: Os::Mac,
                arch: Arch::Aarch64
            })
            .is_ok()
        );
        let e = check_host(Platform {
            os: Os::Mac,
            arch: Arch::X86_64,
        })
        .unwrap_err()
        .to_string();
        assert!(e.contains("not supported on macOS"), "{e}");
        let e = check_host(Platform {
            os: Os::Windows,
            arch: Arch::X86_64,
        })
        .unwrap_err()
        .to_string();
        assert!(e.contains("not supported on Windows"), "{e}");
    }

    #[test]
    fn the_data_template_is_a_qcow2_of_the_documented_size() {
        let d = crate::testutil::temp_dir("android-data");
        let f = d.join("data.qcow2");
        write_data_disk(&f).unwrap();
        let bytes = std::fs::read(&f).unwrap();
        assert_eq!(&bytes[..4], b"QFI\xfb");
        // Header: version (4), then the virtual size at offset 24.
        assert_eq!(u32::from_be_bytes(bytes[4..8].try_into().unwrap()), 3);
        assert_eq!(
            u64::from_be_bytes(bytes[24..32].try_into().unwrap()),
            DATA_BYTES
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn extraction_takes_only_the_abi_directory_and_skips_unused_images() {
        let d = crate::testutil::temp_dir("android-extract");
        let zipf = d.join("a.zip");
        make_zip(
            &zipf,
            &[
                ("x86_64/kernel-ranchu", b"kernel"),
                ("x86_64/system.img", b"system"),
                ("x86_64/vendor.img", b"vendor"),
                ("x86_64/data/empty_data_disk", b""),
                ("arm64-v8a/kernel-ranchu", b"wrong"),
                ("README", b"top"),
            ],
        );
        let out = d.join("out");
        std::fs::create_dir_all(&out).unwrap();
        extract(&zipf, "x86_64", &out).unwrap();
        assert_eq!(std::fs::read(out.join("kernel-ranchu")).unwrap(), b"kernel");
        assert_eq!(std::fs::read(out.join("system.img")).unwrap(), b"system");
        assert!(!out.join("vendor.img").exists());
        assert!(out.join("data/empty_data_disk").is_file());
        assert!(!out.join("README").exists());
        let e = extract(&zipf, "nope", &out).unwrap_err().to_string();
        assert!(e.contains("nope/"), "{e}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn extraction_refuses_a_path_that_climbs_out() {
        let d = crate::testutil::temp_dir("android-evil");
        let zipf = d.join("a.zip");
        make_zip(&zipf, &[("x86_64/../../escape", b"x")]);
        assert!(extract(&zipf, "x86_64", &d).is_err());
        assert!(!d.parent().unwrap().join("escape").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn zero_blocks_become_holes_and_the_length_is_kept() {
        let d = crate::testutil::temp_dir("android-sparse");
        let mut data = vec![0u8; 3 * 65536 + 10];
        data[65536 + 5] = 9; // one non-zero block in the middle
        let out = d.join("f");
        write_sparse(&mut Cursor::new(data.clone()), &out).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), data);
        // Trailing zeros are kept too: the length is set, not written.
        let zeros = vec![0u8; 65536 * 2];
        write_sparse(&mut Cursor::new(zeros.clone()), &out).unwrap();
        assert_eq!(std::fs::metadata(&out).unwrap().len(), zeros.len() as u64);
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn lic(text: &str) -> repo::License {
        repo::License {
            id: "android-sdk-license".into(),
            text: text.into(),
        }
    }

    #[test]
    fn a_licence_is_accepted_only_after_it_is_recorded_and_only_for_that_text() {
        let d = crate::testutil::temp_dir("android-licence");
        let paths = Paths::with_root(d.clone());
        assert!(!license_accepted(&paths, &lic("v1")));
        record_acceptance(&paths, &lic("v1")).unwrap();
        assert!(license_accepted(&paths, &lic("v1")));
        assert!(!license_accepted(&paths, &lic("v2")));
        let other = repo::License {
            id: "android-sdk-arm-dbt-license".into(),
            text: "v1".into(),
        };
        assert!(!license_accepted(&paths, &other));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_licence_prompt_names_the_text_the_terms_and_the_flag() {
        let d = crate::testutil::temp_dir("android-prompt");
        let paths = Paths::with_root(d.clone());
        let msg = license_prompt(&paths, &lic("All the terms"), 1_933_985_844).unwrap();
        assert!(msg.contains("--accept-license"), "{msg}");
        assert!(msg.contains(TERMS_URL), "{msg}");
        assert!(msg.contains("android-sdk-license.txt"), "{msg}");
        assert!(msg.contains("1.8 GiB"), "{msg}");
        let written = std::fs::read_to_string(d.join("licenses/android-sdk-license.txt")).unwrap();
        assert_eq!(written, "All the terms");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn guests_get_two_to_four_cpus_and_two_to_four_gib() {
        assert_eq!(size_guest(16, 32 << 30).unwrap(), (4, 4 << 30));
        assert_eq!(size_guest(1, 3 << 30).unwrap(), (2, 3 << 30));
        assert!(size_guest(8, 1 << 30).is_err());
    }

    #[test]
    fn the_serial_number_is_alphanumeric_and_stable() {
        assert_eq!(serial_number("android"), "VMMBOXANDROID");
        assert_eq!(serial_number("a-b_c"), "VMMBOXABC");
    }

    #[test]
    fn the_image_files_needed_to_boot_are_checked() {
        let d = crate::testutil::temp_dir("android-files");
        let f = ImageFiles::new(&d);
        assert_eq!(f.missing(), Some(f.kernel.as_path()));
        for p in [&f.kernel, &f.ramdisk, &f.system, &f.metadata] {
            std::fs::write(p, b"x").unwrap();
        }
        assert_eq!(f.missing(), None);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
