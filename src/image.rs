//! The local image store: pulled cloud images, one per (distro, version, arch).

use crate::checksum::{Algo, find_checksum};
use crate::distro::Distro;
use crate::host::Arch;
use crate::http::Http;
use crate::paths::Paths;
use crate::util::{dir_size, format_bytes, now_secs};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageMeta {
    pub distro: String,
    pub version: String,
    pub arch: String,
    pub file_name: String,
    pub url: String,
    pub algo: Algo,
    /// Hex digest of the downloaded file, as published by the distro.
    pub sha: String,
    pub size: u64,
    pub pulled_at: u64,
    /// The kernel stored beside the disk as `vmlinuz`, for images that boot
    /// directly. Records from before kernels were pulled have none.
    #[serde(default)]
    pub kernel: Option<KernelMeta>,
}

/// What was pulled besides the disk of an image that boots a kernel directly.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KernelMeta {
    pub file_name: String,
    pub url: String,
    /// Hex SHA-256 of the file, as published beside it.
    pub sha: String,
    pub size: u64,
}

impl ImageMeta {
    /// `ubuntu:24.04`
    pub fn reference(&self) -> String {
        format!("{}:{}", self.distro, self.version)
    }

    /// Bytes on disk: the disk image and the kernel, if there is one.
    pub fn total_size(&self) -> u64 {
        self.size + self.kernel.as_ref().map_or(0, |k| k.size)
    }

    /// What the image holds, for `images` and `pull`.
    pub fn contents(&self) -> &'static str {
        if self.kernel.is_some() {
            "disk + kernel"
        } else {
            "disk"
        }
    }
}

pub enum Pulled {
    Downloaded(ImageMeta),
    UpToDate(ImageMeta),
}

pub struct Images<'a> {
    paths: &'a Paths,
}

impl<'a> Images<'a> {
    pub fn new(paths: &'a Paths) -> Self {
        Self { paths }
    }

    fn dir(&self, distro: &str, version: &str, arch: Arch) -> PathBuf {
        self.paths.image_dir(distro, version, arch.as_str())
    }

    pub fn disk_path(&self, distro: &str, version: &str, arch: Arch) -> PathBuf {
        self.dir(distro, version, arch).join("disk.qcow2")
    }

    /// The kernel of an image that boots directly (it may not exist).
    pub fn kernel_path(&self, distro: &str, version: &str, arch: Arch) -> PathBuf {
        self.dir(distro, version, arch).join("vmlinuz")
    }

    /// The local image, if it has been fully pulled.
    pub fn find(&self, distro: &str, version: &str, arch: Arch) -> Option<ImageMeta> {
        let dir = self.dir(distro, version, arch);
        let meta = read_meta(&dir)?;
        is_complete(&dir, &meta).then_some(meta)
    }

    pub fn list(&self) -> Result<Vec<ImageMeta>> {
        let mut out = Vec::new();
        for distro in subdirs(&self.paths.images()) {
            for version in subdirs(&distro) {
                for arch in subdirs(&version) {
                    if let Some(meta) = read_meta(&arch)
                        && is_complete(&arch, &meta)
                    {
                        out.push(meta);
                    }
                }
            }
        }
        out.sort_by(|a, b| (&a.distro, &a.version, &a.arch).cmp(&(&b.distro, &b.version, &b.arch)));
        Ok(out)
    }

    /// Download (or confirm up to date) the image for `distro:version` on `arch`.
    pub fn pull(&self, http: &Http, distro: &Distro, version: &str, arch: Arch) -> Result<Pulled> {
        let reference = format!("{}:{version}", distro.name);
        let source = distro.resolve(version, arch, http)?;

        // The checksum files are small: fetch them together.
        let fetch = |url: &str, file: &str, algo: Algo| -> Result<String> {
            let sums = http.get_text(url).with_context(|| {
                format!(
                    "could not fetch checksums for {reference} on {} (does that version exist?)",
                    arch.as_str()
                )
            })?;
            find_checksum(&sums, file, algo)
                .with_context(|| format!("{file} is not listed in {url}"))
        };
        let (expected, kernel_expected) = std::thread::scope(|s| {
            let kernel = source
                .kernel
                .as_ref()
                .map(|k| s.spawn(|| fetch(&k.checksum_url, &k.file_name, Algo::Sha256)));
            let disk = fetch(
                &source.checksum_url,
                &source.file_name,
                source.checksum_algo,
            );
            let kernel = kernel.map(|t| {
                t.join()
                    .unwrap_or_else(|_| bail!("checksum fetch panicked"))
            });
            (disk, kernel.transpose())
        });
        let expected = expected?;
        let kernel_expected = kernel_expected?;

        if let Some(local) = self.find(distro.name, version, arch)
            && local.sha == expected
            && local.algo == source.checksum_algo
            && local.kernel.as_ref().map(|k| &k.sha) == kernel_expected.as_ref()
        {
            return Ok(Pulled::UpToDate(local));
        }

        // A VM made from this image reads its disk from the image: replacing
        // the file under it would corrupt the VM.
        if self.find(distro.name, version, arch).is_some()
            && let Some(vm) = crate::vm::using_image(self.paths, distro.name, version, arch)?
        {
            bail!(
                "{reference} is the base of the VM '{vm}', so it cannot be replaced by a newer \
                 one; remove the VM first with `vmmbox rm {vm}`"
            );
        }

        let dir = self.dir(distro.name, version, arch);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let part = dir.join("disk.qcow2.part");
        let kernel_part = dir.join("vmlinuz.part");

        let result = (|| -> Result<ImageMeta> {
            // The disk and the kernel come down side by side.
            let (disk, kernel) = std::thread::scope(|s| {
                let kernel = source.kernel.as_ref().map(|k| {
                    let label = format!("{reference} kernel");
                    let part = &kernel_part;
                    s.spawn(move || http.download(&k.url, part, Algo::Sha256, &label))
                });
                let disk = http.download(&source.url, &part, source.checksum_algo, &reference);
                let kernel = kernel.map(|t| {
                    t.join()
                        .unwrap_or_else(|_| bail!("the kernel download panicked"))
                });
                (disk, kernel.transpose())
            });
            let dl = disk?;
            let kernel_dl = kernel?;
            if dl.digest != expected {
                bail!(
                    "checksum mismatch for {}: expected {expected}, got {}",
                    source.file_name,
                    dl.digest
                );
            }
            verify_qcow2(&part)?;
            let mut kernel_meta = None;
            if let (Some(k), Some(kdl), Some(want)) = (&source.kernel, &kernel_dl, &kernel_expected)
            {
                if &kdl.digest != want {
                    bail!(
                        "checksum mismatch for {}: expected {want}, got {}",
                        k.file_name,
                        kdl.digest
                    );
                }
                verify_kernel(&kernel_part, arch)?;
                kernel_meta = Some(KernelMeta {
                    file_name: k.file_name.clone(),
                    url: k.url.clone(),
                    sha: want.clone(),
                    size: kdl.size,
                });
            }
            // Both files are good: put them in place, the record last.
            if kernel_meta.is_some() {
                std::fs::rename(&kernel_part, dir.join("vmlinuz"))
                    .context("installing the downloaded kernel")?;
            }
            std::fs::rename(&part, dir.join("disk.qcow2"))
                .context("installing downloaded image")?;
            let meta = ImageMeta {
                distro: distro.name.to_string(),
                version: version.to_string(),
                arch: arch.as_str().to_string(),
                file_name: source.file_name.clone(),
                url: source.url.clone(),
                algo: source.checksum_algo,
                sha: expected.clone(),
                size: dl.size,
                pulled_at: now_secs(),
                kernel: kernel_meta,
            };
            write_meta(&dir, &meta)?;
            Ok(meta)
        })();

        match result {
            Ok(meta) => Ok(Pulled::Downloaded(meta)),
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                let _ = std::fs::remove_file(&kernel_part);
                Err(e)
            }
        }
    }

    /// Delete the pulled image and return the bytes freed, or `None` if there
    /// is no such image. A VM that has its own copy of the disk is unaffected;
    /// one made on top of the image (see `vm.rs`) makes this refuse.
    ///
    /// A partly downloaded image is removed too. Every directory on the way
    /// down from the store must be a real one, so that a symlink cannot lead
    /// the delete somewhere else.
    pub fn remove(&self, distro: &str, version: &str, arch: Arch) -> Result<Option<u64>> {
        if let Some(vm) = crate::vm::using_image(self.paths, distro, version, arch)? {
            bail!(
                "{distro}:{version} is the base of the VM '{vm}' and cannot be removed while \
                 that VM exists; remove the VM first with `vmmbox rm {vm}`"
            );
        }
        let mut dir = self.paths.images();
        for part in [distro, version, arch.as_str()] {
            dir.push(part);
            match std::fs::symlink_metadata(&dir) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => bail!("refusing to remove {}: not a directory", dir.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
            }
        }
        let size = dir_size(&dir);
        std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
        // Tidy up the version and distro directories once nothing is left in
        // them; `remove_dir` leaves them alone if something is.
        for _ in 0..2 {
            if !dir.pop() || std::fs::remove_dir(&dir).is_err() {
                break;
            }
        }
        Ok(Some(size))
    }

    /// The local image, pulling it first if it is not present.
    pub fn ensure(
        &self,
        http: &Http,
        distro: &Distro,
        version: &str,
        arch: Arch,
    ) -> Result<ImageMeta> {
        if let Some(meta) = self.find(distro.name, version, arch) {
            return Ok(meta);
        }
        crate::http::note(&format!(
            "Image {}:{version} not found locally, pulling it",
            distro.name
        ));
        match self.pull(http, distro, version, arch)? {
            Pulled::Downloaded(m) | Pulled::UpToDate(m) => {
                crate::http::note(&format!(
                    "Pulled {} ({})",
                    m.reference(),
                    format_bytes(m.total_size())
                ));
                Ok(m)
            }
        }
    }
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect()
}

/// The disk (and the kernel, if the record says there is one) are in place.
fn is_complete(dir: &Path, meta: &ImageMeta) -> bool {
    dir.join("disk.qcow2").is_file() && (meta.kernel.is_none() || dir.join("vmlinuz").is_file())
}

fn read_meta(dir: &Path) -> Option<ImageMeta> {
    serde_json::from_slice(&std::fs::read(dir.join("meta.json")).ok()?).ok()
}

fn write_meta(dir: &Path, meta: &ImageMeta) -> Result<()> {
    let tmp = dir.join("meta.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(meta)?)?;
    std::fs::rename(&tmp, dir.join("meta.json"))?;
    Ok(())
}

/// Cloud images are qcow2; refuse anything else (e.g. an HTML error page).
fn verify_qcow2(path: &Path) -> Result<()> {
    let mut magic = [0u8; 4];
    std::fs::File::open(path)?
        .read_exact(&mut magic)
        .context("downloaded file is too short to be a disk image")?;
    if &magic != b"QFI\xfb" {
        bail!("downloaded file is not a qcow2 image");
    }
    Ok(())
}

/// A kernel `-kernel` can load, not an error page: x86_64 bzImage has `HdrS` at
/// 0x202, an arm64 `Image` has `ARM\x64` at 56.
fn verify_kernel(path: &Path, arch: Arch) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    let (offset, magic): (u64, &[u8]) = match arch {
        Arch::X86_64 => (0x202, b"HdrS"),
        Arch::Aarch64 => (56, b"ARM\x64"),
    };
    let mut got = vec![0u8; magic.len()];
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    if f.read_exact(&mut got).is_err() || got != magic {
        bail!(
            "downloaded kernel is not a {} Linux kernel image",
            arch.as_str()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_records_have_no_kernel_and_new_ones_round_trip() {
        let old = r#"{"distro":"ubuntu","version":"26.04","arch":"x86_64","file_name":"f",
            "url":"u","algo":"sha256","sha":"aa","size":5,"pulled_at":1}"#;
        let m: ImageMeta = serde_json::from_str(old).unwrap();
        assert!(m.kernel.is_none());
        assert_eq!((m.total_size(), m.contents()), (5, "disk"));
        let mut m = m;
        m.kernel = Some(KernelMeta {
            file_name: "k".into(),
            url: "u".into(),
            sha: "bb".into(),
            size: 7,
        });
        let back: ImageMeta = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!((back.total_size(), back.contents()), (12, "disk + kernel"));
    }

    #[test]
    fn an_image_with_a_kernel_is_not_found_without_its_file() {
        let root = crate::testutil::temp_dir("image-kernel");
        let paths = Paths::with_root(root.clone());
        let dir = paths.image_dir("agenticlinux", "desktop", "x86_64");
        std::fs::create_dir_all(&dir).unwrap();
        let meta = ImageMeta {
            distro: "agenticlinux".into(),
            version: "desktop".into(),
            arch: "x86_64".into(),
            file_name: "f".into(),
            url: "u".into(),
            algo: Algo::Sha256,
            sha: "aa".into(),
            size: 1,
            pulled_at: 1,
            kernel: Some(KernelMeta {
                file_name: "k".into(),
                url: "u".into(),
                sha: "bb".into(),
                size: 1,
            }),
        };
        write_meta(&dir, &meta).unwrap();
        std::fs::write(dir.join("disk.qcow2"), b"x").unwrap();
        let images = Images::new(&paths);
        assert!(
            images
                .find("agenticlinux", "desktop", Arch::X86_64)
                .is_none()
        );
        assert!(images.list().unwrap().is_empty());
        std::fs::write(dir.join("vmlinuz"), b"x").unwrap();
        assert!(
            images
                .find("agenticlinux", "desktop", Arch::X86_64)
                .is_some()
        );
        assert_eq!(images.list().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn kernel_images_are_recognised_by_their_magic() {
        let dir = crate::testutil::temp_dir("kernel-magic");
        std::fs::create_dir_all(&dir).unwrap();
        let mut x86 = vec![0u8; 0x300];
        x86[0x202..0x206].copy_from_slice(b"HdrS");
        let mut arm = vec![0u8; 0x100];
        arm[56..60].copy_from_slice(b"ARM\x64");
        let (x, a) = (dir.join("x"), dir.join("a"));
        std::fs::write(&x, &x86).unwrap();
        std::fs::write(&a, &arm).unwrap();
        assert!(verify_kernel(&x, Arch::X86_64).is_ok());
        assert!(verify_kernel(&a, Arch::Aarch64).is_ok());
        assert!(verify_kernel(&x, Arch::Aarch64).is_err());
        assert!(verify_kernel(&a, Arch::X86_64).is_err());
        let page = dir.join("page");
        std::fs::write(&page, b"<html>404</html>").unwrap();
        assert!(verify_kernel(&page, Arch::X86_64).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qcow2_magic() {
        let dir = std::env::temp_dir().join(format!("vmmbox-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good");
        std::fs::write(&good, b"QFI\xfb\0\0\0\x03rest").unwrap();
        assert!(verify_qcow2(&good).is_ok());
        let bad = dir.join("bad");
        std::fs::write(&bad, b"<html>404</html>").unwrap();
        assert!(verify_qcow2(&bad).is_err());
        let short = dir.join("short");
        std::fs::write(&short, b"QF").unwrap();
        assert!(verify_qcow2(&short).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
