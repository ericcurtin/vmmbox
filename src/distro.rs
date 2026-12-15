//! The distro catalog and `distro[:version]` references.
//!
//! Each distro publishes a generic cloud image in qcow2 format. A [`Source`]
//! says where to fetch it and where to find its checksum.

use crate::checksum::Algo;
use crate::host::Arch;
use crate::http::Http;
use anyhow::{Context, Result, bail};
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Ubuntu,
    Debian,
    Fedora,
    /// Red Hat Enterprise Linux and its rebuilds: AlmaLinux, Rocky Linux and
    /// CentOS Stream. Their kernels have no 9p, which is why they were once
    /// dropped; the host home is shared over virtio-fs, which every kernel has.
    Rhel,
    /// AgenticLinux, a bootc OS: its root is read-only, so nothing is installed
    /// at first boot; the image has what the guest needs.
    AgenticLinux,
}

#[derive(Debug)]
pub struct Distro {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub family: Family,
    /// Version used when none is given (`vmmbox pull ubuntu`). Bump when a new
    /// release becomes the sensible default.
    pub default_version: &'static str,
}

pub const DISTROS: &[Distro] = &[
    Distro {
        name: "ubuntu",
        aliases: &[],
        family: Family::Ubuntu,
        default_version: "26.04",
    },
    Distro {
        name: "debian",
        aliases: &[],
        family: Family::Debian,
        default_version: "13",
    },
    Distro {
        name: "fedora",
        aliases: &[],
        family: Family::Fedora,
        default_version: "44",
    },
    Distro {
        name: "almalinux",
        aliases: &["alma"],
        family: Family::Rhel,
        default_version: "10",
    },
    Distro {
        name: "rocky",
        aliases: &["rockylinux"],
        family: Family::Rhel,
        default_version: "10",
    },
    Distro {
        name: "centos-stream",
        aliases: &["centos"],
        family: Family::Rhel,
        default_version: "10",
    },
    Distro {
        name: "agenticlinux",
        aliases: &[],
        family: Family::AgenticLinux,
        default_version: "base",
    },
];

/// RHEL major versions with published generic cloud images.
const RHEL_VERSIONS: &[&str] = &["9", "10"];

/// The AgenticLinux variants with a qcow2 in its releases: cloud-init disks,
/// and `desktop`, a disk with a kernel beside it that boots without firmware.
const AGENTICLINUX_VARIANTS: &[&str] = &[
    "base",
    "desktop",
    "kde",
    "gnome",
    "sway",
    "cosmic",
    "xfce",
    "budgie",
    "fedora44-base",
    "fedora44-kde",
    "fedora44-gnome",
    "fedora44-sway",
    "fedora44-cosmic",
    "fedora44-xfce",
    "fedora44-budgie",
    "centos-base",
    "centos-kde",
    "centos-gnome",
];

/// Debian release number -> suite name used in cloud.debian.org paths.
const DEBIAN_SUITES: &[(&str, &str)] = &[("12", "bookworm"), ("13", "trixie")];

pub fn lookup(name: &str) -> Option<&'static Distro> {
    let name = name.to_ascii_lowercase();
    DISTROS
        .iter()
        .find(|d| d.name == name || d.aliases.contains(&name.as_str()))
}

pub fn known_names() -> String {
    DISTROS
        .iter()
        .map(|d| d.name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A parsed `distro[:version]`.
#[derive(Clone, Debug)]
pub struct ImageRef {
    pub distro: &'static Distro,
    pub version: Option<String>,
}

impl FromStr for ImageRef {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let (name, version) = match s.split_once(':') {
            Some((n, v)) => (n, Some(v)),
            None => (s, None),
        };
        let distro = lookup(name)
            .with_context(|| format!("unknown distro '{name}' (available: {})", known_names()))?;
        let version = match version {
            Some("") => bail!("empty version in '{s}'"),
            Some(v) => {
                distro.family.validate_version(v)?;
                Some(v.to_string())
            }
            None => None,
        };
        Ok(Self { distro, version })
    }
}

impl ImageRef {
    pub fn version_or_default(&self) -> String {
        self.version
            .clone()
            .unwrap_or_else(|| self.distro.default_version.to_string())
    }
}

impl Family {
    /// Guest packages for sound: PipeWire with its PulseAudio server (what
    /// browsers and most desktop apps speak), WirePlumber as session manager,
    /// and the ALSA bridge for older apps.
    pub fn audio_packages(self) -> &'static [&'static str] {
        match self {
            Family::Ubuntu | Family::Debian => &[
                "pipewire",
                "pipewire-bin",
                "pipewire-pulse",
                "wireplumber",
                "pipewire-alsa",
                "libpulse0",
            ],
            Family::Fedora => &[
                "pipewire",
                "pipewire-utils",
                "pipewire-pulseaudio",
                "wireplumber",
                "pipewire-alsa",
                "pulseaudio-libs",
            ],
            // Sound and windows are not offered on these yet: the packages are
            // in EPEL rather than the base repositories, and the kernels' sound
            // support is untested. Home sharing and the shell work.
            Family::Rhel => &[],
            Family::AgenticLinux => &[], // in the image
        }
    }

    /// Guest packages for GUI apps: waypipe (carries Wayland to the host), a
    /// font (cloud images have none, so text would not render), Mesa's
    /// software OpenGL plus Vulkan drivers (the latter includes the Venus driver
    /// that talks to the host GPU when the host QEMU provides one), and
    /// Xwayland, an X server for the apps that cannot speak Wayland (VLC 3's
    /// interface, for one). It only runs while such an app does; see gui.rs.
    pub fn gui_packages(self) -> &'static [&'static str] {
        match self {
            Family::Ubuntu | Family::Debian => &[
                "waypipe",
                "fonts-dejavu-core",
                "libgl1-mesa-dri",
                "mesa-vulkan-drivers",
                "xwayland",
            ],
            Family::Fedora => &[
                "waypipe",
                "dejavu-sans-fonts",
                "mesa-dri-drivers",
                "mesa-vulkan-drivers",
                "xorg-x11-server-Xwayland",
            ],
            Family::Rhel => &[],
            Family::AgenticLinux => &[], // in the image
        }
    }

    /// Shell command that installs the kernel modules the guest needs for
    /// virtio sound, for the *running* kernel. Cloud images ship a minimal
    /// module set (sound drivers live in `linux-modules-extra` on Ubuntu and
    /// `kernel-modules` on Fedora). `None` where the stock modules suffice.
    pub fn kernel_modules_cmd(self) -> Option<&'static str> {
        match self {
            Family::Ubuntu => Some(
                "export DEBIAN_FRONTEND=noninteractive; apt-get update -qq && \\
                 apt-get install -y -qq \"linux-modules-extra-$(uname -r)\"",
            ),
            Family::Fedora => Some("dnf install -y -q \"kernel-modules-$(uname -r)\""),
            Family::Debian | Family::Rhel | Family::AgenticLinux => None,
        }
    }

    fn validate_version(self, v: &str) -> Result<()> {
        let all_digits =
            |s: &str| !s.is_empty() && s.len() <= 3 && s.bytes().all(|b| b.is_ascii_digit());
        let ok = match self {
            Family::Ubuntu => {
                matches!(v.split_once('.'), Some((y, m)) if y.len() == 2 && m.len() == 2 && all_digits(y) && all_digits(m))
            }
            Family::Debian => DEBIAN_SUITES.iter().any(|(n, _)| *n == v),
            Family::Fedora => all_digits(v),
            Family::Rhel => RHEL_VERSIONS.contains(&v),
            Family::AgenticLinux => AGENTICLINUX_VARIANTS.contains(&v),
        };
        if ok {
            return Ok(());
        }
        match self {
            Family::Ubuntu => bail!("invalid Ubuntu version '{v}' (expected e.g. 24.04 or 26.04)"),
            Family::Debian => bail!(
                "unsupported Debian version '{v}' (available: {})",
                DEBIAN_SUITES
                    .iter()
                    .map(|(n, _)| *n)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Family::Rhel => bail!(
                "unsupported version '{v}' (available: {})",
                RHEL_VERSIONS.join(", ")
            ),
            Family::Fedora => bail!("invalid version '{v}' (expected a release number such as 44)"),
            Family::AgenticLinux => bail!(
                "unknown AgenticLinux variant '{v}' (available: {})",
                AGENTICLINUX_VARIANTS.join(", ")
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub url: String,
    pub file_name: String,
    pub checksum_url: String,
    pub checksum_algo: Algo,
    /// The kernel that boots the disk directly, for images that ship one.
    pub kernel: Option<KernelSource>,
}

/// Where an image's kernel is, beside its disk; the checksum is SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelSource {
    pub url: String,
    pub file_name: String,
    pub checksum_url: String,
}

impl Distro {
    /// Work out where to download `version` of this distro for `arch`.
    /// Only Fedora needs the network here (to learn the current build id).
    pub fn resolve(&self, version: &str, arch: Arch, http: &Http) -> Result<Source> {
        match self.family {
            Family::Fedora => {
                let base = fedora_base(version, arch);
                let listing = http.get_text(&base).with_context(|| {
                    format!(
                        "Fedora {version} cloud images were not found for {}",
                        arch.as_str()
                    )
                })?;
                fedora_source(&listing, &base, version, arch)
            }
            Family::Rhel => rhel_source(self.name, version, arch),
            Family::AgenticLinux => Ok(agenticlinux_source(version, arch)),
            family => static_source(family, version, arch),
        }
    }
}

/// AlmaLinux, Rocky and CentOS Stream each publish a "latest" generic cloud
/// image per major version, and list its checksum in a file beside it.
fn rhel_source(distro: &str, v: &str, arch: Arch) -> Result<Source> {
    let a = arch.as_str();
    Ok(match distro {
        "almalinux" => simple(
            &format!("https://repo.almalinux.org/almalinux/{v}/cloud/{a}/images/"),
            &format!("AlmaLinux-{v}-GenericCloud-latest.{a}.qcow2"),
            "CHECKSUM",
            Algo::Sha256,
        ),
        "rocky" => simple(
            &format!("https://dl.rockylinux.org/pub/rocky/{v}/images/{a}/"),
            &format!("Rocky-{v}-GenericCloud-Base.latest.{a}.qcow2"),
            "CHECKSUM",
            Algo::Sha256,
        ),
        // One checksum file per image here, named after it.
        "centos-stream" => {
            let file = format!("CentOS-Stream-GenericCloud-{v}-latest.{a}.qcow2");
            let sums = format!("{file}.SHA256SUM");
            simple(
                &format!("https://cloud.centos.org/centos/{v}-stream/{a}/images/"),
                &file,
                &sums,
                Algo::Sha256,
            )
        }
        other => bail!("no cloud image source for '{other}'"),
    })
}

const AGENTICLINUX_RELEASES: &str =
    "https://github.com/agenticlinux/agenticlinux/releases/latest/download/";

/// The variants that ship a kernel beside the disk.
const AGENTICLINUX_KERNEL_VARIANTS: &[&str] = &["desktop"];

// Testing hook, not a feature: `VMMBOX_AGENTICLINUX_URL` replaces the release
// base URL, e.g. `http://127.0.0.1:8000/` for a directory served by
// `python3 -m http.server`, so an image can be tried before it is released.
fn agenticlinux_base() -> String {
    match std::env::var("VMMBOX_AGENTICLINUX_URL") {
        Ok(u) if !u.trim().is_empty() => {
            let mut u = u.trim().to_string();
            if !u.ends_with('/') {
                u.push('/');
            }
            u
        }
        _ => AGENTICLINUX_RELEASES.to_string(),
    }
}

/// A small cloud-init disk per variant and architecture (the full image is over
/// a release asset's 2 GiB) that stages the full OS for the next boot, with its
/// checksum in a file beside it. `desktop` is a whole small OS on a plain ext4
/// disk with its kernel as a second file, each with its own checksum file.
fn agenticlinux_source(variant: &str, arch: Arch) -> Source {
    agenticlinux_source_at(&agenticlinux_base(), variant, arch)
}

fn agenticlinux_source_at(base: &str, variant: &str, arch: Arch) -> Source {
    let file = format!("agenticlinux-{variant}-{}.qcow2", arch.as_str());
    let mut source = simple(base, &file, &format!("{file}.sha256"), Algo::Sha256);
    if AGENTICLINUX_KERNEL_VARIANTS.contains(&variant) {
        let kernel = format!("agenticlinux-{variant}-{}.vmlinuz", arch.as_str());
        source.kernel = Some(KernelSource {
            url: format!("{base}{kernel}"),
            checksum_url: format!("{base}{kernel}.sha256"),
            file_name: kernel,
        });
    }
    source
}

fn simple(url_dir: &str, file: &str, sums: &str, algo: Algo) -> Source {
    Source {
        url: format!("{url_dir}{file}"),
        file_name: file.to_string(),
        checksum_url: format!("{url_dir}{sums}"),
        checksum_algo: algo,
        kernel: None,
    }
}

/// Sources whose URLs follow a fixed template.
pub fn static_source(family: Family, v: &str, arch: Arch) -> Result<Source> {
    Ok(match family {
        Family::Ubuntu => simple(
            &format!("https://cloud-images.ubuntu.com/releases/{v}/release/"),
            &format!("ubuntu-{v}-server-cloudimg-{}.img", arch.deb_name()),
            "SHA256SUMS",
            Algo::Sha256,
        ),
        Family::Debian => {
            let suite = DEBIAN_SUITES
                .iter()
                .find(|(n, _)| *n == v)
                .map(|(_, s)| *s)
                .with_context(|| format!("unsupported Debian version '{v}'"))?;
            // "generic", not "genericcloud": the latter ships a trimmed-down
            // cloud kernel without modules the guest needs (virtio sound).
            simple(
                &format!("https://cloud.debian.org/images/cloud/{suite}/latest/"),
                &format!("debian-{v}-generic-{}.qcow2", arch.deb_name()),
                "SHA512SUMS",
                Algo::Sha512,
            )
        }
        Family::Fedora => bail!("Fedora sources are resolved from the release listing"),
        Family::Rhel => bail!("RHEL-family sources depend on the distro, not just the family"),
        Family::AgenticLinux => bail!("AgenticLinux sources are not a template of a version"),
    })
}

fn fedora_base(v: &str, arch: Arch) -> String {
    format!(
        "https://dl.fedoraproject.org/pub/fedora/linux/releases/{v}/Cloud/{}/images/",
        arch.as_str()
    )
}

/// Pick the Generic cloud qcow2 (and its CHECKSUM file) out of a Fedora
/// directory listing. File names embed a build id (`44-1.7`) that changes with
/// respins, so they can't be templated.
pub fn fedora_source(listing: &str, base: &str, v: &str, arch: Arch) -> Result<Source> {
    let hrefs = extract_hrefs(listing);
    let suffix = format!(".{}.qcow2", arch.as_str());
    let generic = format!("Fedora-Cloud-Base-Generic-{v}-");
    let legacy = format!("Fedora-Cloud-Base-{v}-");
    let file = hrefs
        .iter()
        .find(|h| (h.starts_with(&generic) || h.starts_with(&legacy)) && h.ends_with(&suffix))
        .with_context(|| format!("no Fedora {v} cloud image listed at {base}"))?;
    let sums = hrefs
        .iter()
        .find(|h| h.starts_with("Fedora-Cloud-") && h.ends_with("-CHECKSUM"))
        .with_context(|| format!("no checksum file listed at {base}"))?;
    Ok(Source {
        url: format!("{base}{file}"),
        file_name: file.to_string(),
        checksum_url: format!("{base}{sums}"),
        checksum_algo: Algo::Sha256,
        kernel: None,
    })
}

/// Extract `href="..."` targets from an HTML directory index.
fn extract_hrefs(html: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find("href=\"") {
        rest = &rest[i + 6..];
        if let Some(j) = rest.find('"') {
            out.push(&rest[..j]);
            rest = &rest[j..];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<ImageRef> {
        s.parse()
    }

    #[test]
    fn parses_refs() {
        let r = parse("ubuntu").unwrap();
        assert_eq!(r.distro.name, "ubuntu");
        assert_eq!(r.version, None);
        assert_eq!(r.version_or_default(), "26.04");

        let r = parse("ubuntu:24.04").unwrap();
        assert_eq!(r.version.as_deref(), Some("24.04"));
        assert_eq!(parse("fedora:44").unwrap().version.as_deref(), Some("44"));
        assert_eq!(parse("Debian:13").unwrap().distro.name, "debian");
    }

    #[test]
    fn rejects_bad_refs() {
        assert!(
            parse("nosuchdistro")
                .unwrap_err()
                .to_string()
                .contains("available:")
        );
        assert!(parse("ubuntu:").is_err());
        assert!(parse("ubuntu:noble").is_err());
        assert!(parse("ubuntu:24").is_err());
        assert!(parse("debian:99").is_err());
        assert!(parse("fedora:rawhide").is_err());
        assert!(parse("almalinux:8").is_err());
        assert!(parse("rocky:11").is_err());
        assert!(parse("centos-stream:rawhide").is_err());
    }

    #[test]
    fn rhel_family_references() {
        for (text, name, version) in [
            ("almalinux", "almalinux", "10"),
            ("alma:9", "almalinux", "9"),
            ("rocky", "rocky", "10"),
            ("Rocky:9", "rocky", "9"),
            ("centos", "centos-stream", "10"),
            ("centos-stream:9", "centos-stream", "9"),
        ] {
            let r = parse(text).unwrap();
            assert_eq!(r.distro.name, name, "{text}");
            assert_eq!(r.version_or_default(), version, "{text}");
            assert_eq!(r.distro.family, Family::Rhel);
        }
        assert!(
            parse("alma:8").is_err(),
            "8 is not one of the published versions"
        );
    }

    #[test]
    fn rhel_family_urls() {
        let alma = rhel_source("almalinux", "10", Arch::Aarch64).unwrap();
        assert_eq!(
            alma.url,
            "https://repo.almalinux.org/almalinux/10/cloud/aarch64/images/AlmaLinux-10-GenericCloud-latest.aarch64.qcow2"
        );
        assert_eq!(
            alma.checksum_url,
            "https://repo.almalinux.org/almalinux/10/cloud/aarch64/images/CHECKSUM"
        );
        let rocky = rhel_source("rocky", "9", Arch::X86_64).unwrap();
        assert_eq!(
            rocky.url,
            "https://dl.rockylinux.org/pub/rocky/9/images/x86_64/Rocky-9-GenericCloud-Base.latest.x86_64.qcow2"
        );
        assert_eq!(
            rocky.checksum_url,
            "https://dl.rockylinux.org/pub/rocky/9/images/x86_64/CHECKSUM"
        );
        let centos = rhel_source("centos-stream", "10", Arch::Aarch64).unwrap();
        assert_eq!(
            centos.url,
            "https://cloud.centos.org/centos/10-stream/aarch64/images/CentOS-Stream-GenericCloud-10-latest.aarch64.qcow2"
        );
        // CentOS publishes one checksum file per image.
        assert_eq!(centos.checksum_url, format!("{}.SHA256SUM", centos.url));
        assert!(rhel_source("fedora", "10", Arch::Aarch64).is_err());
    }

    #[test]
    fn rhel_checksum_files_are_found_in_their_real_formats() {
        use crate::checksum::find_checksum;
        let h = |c: char| c.to_string().repeat(64);
        // AlmaLinux: coreutils lines, many images, dated and "latest".
        let alma = format!(
            "{a}  AlmaLinux-10-GenericCloud-10.2-20260817.0.aarch64.qcow2\n\
             {b}  AlmaLinux-10-GenericCloud-ext4-latest.aarch64.qcow2\n\
             {c}  AlmaLinux-10-GenericCloud-latest.aarch64.qcow2\n",
            a = h('a'),
            b = h('b'),
            c = h('c')
        );
        let want = "AlmaLinux-10-GenericCloud-latest.aarch64.qcow2";
        assert_eq!(find_checksum(&alma, want, Algo::Sha256), Some(h('c')));
        // Rocky: BSD lines, the EC2 image beside the generic one.
        let rocky = format!(
            "SHA256 (Rocky-9-EC2-Base.latest.aarch64.qcow2) = {a}\n\
             SHA256 (Rocky-9-GenericCloud-Base.latest.aarch64.qcow2) = {b}\n",
            a = h('a'),
            b = h('b')
        );
        let want = "Rocky-9-GenericCloud-Base.latest.aarch64.qcow2";
        assert_eq!(find_checksum(&rocky, want, Algo::Sha256), Some(h('b')));
        // CentOS Stream: a comment line, then one BSD line.
        let centos = format!(
            "# CentOS-Stream-GenericCloud-10-latest.aarch64.qcow2: 884736000 bytes\n\
             SHA256 (CentOS-Stream-GenericCloud-10-latest.aarch64.qcow2) = {a}\n",
            a = h('d')
        );
        let want = "CentOS-Stream-GenericCloud-10-latest.aarch64.qcow2";
        assert_eq!(find_checksum(&centos, want, Algo::Sha256), Some(h('d')));
    }

    #[test]
    fn agenticlinux_references() {
        let r = parse("agenticlinux").unwrap();
        assert_eq!(r.distro.family, Family::AgenticLinux);
        assert_eq!(r.version_or_default(), "base");
        for v in ["kde", "fedora44-gnome", "centos-base"] {
            let r = parse(&format!("agenticlinux:{v}")).unwrap();
            assert_eq!(r.version.as_deref(), Some(v));
        }
        for bad in [
            "agenticlinux:45",
            "agenticlinux:fedora45-kde",
            "agenticlinux:centos-sway",
            "agenticlinux:16k-kde",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(
            parse("agenticlinux:nope")
                .unwrap_err()
                .to_string()
                .contains("fedora44-kde")
        );
    }

    #[test]
    fn agenticlinux_urls() {
        let s = agenticlinux_source("kde", Arch::X86_64);
        assert_eq!(
            s.url,
            "https://github.com/agenticlinux/agenticlinux/releases/latest/download/agenticlinux-kde-x86_64.qcow2"
        );
        assert_eq!(s.checksum_url, format!("{}.sha256", s.url));
        assert_eq!(s.file_name, "agenticlinux-kde-x86_64.qcow2");
        let s = agenticlinux_source("fedora44-base", Arch::Aarch64);
        assert!(s.url.ends_with("/agenticlinux-fedora44-base-aarch64.qcow2"));
        // The release's `.sha256` is `sha256sum`'s output: hash, two spaces, name.
        let line = format!("{}  {}\n", "a".repeat(64), s.file_name);
        assert_eq!(
            crate::checksum::find_checksum(&line, &s.file_name, Algo::Sha256),
            Some("a".repeat(64))
        );
        // Nothing is installed on its read-only root at first boot.
        assert!(Family::AgenticLinux.audio_packages().is_empty());
        assert!(Family::AgenticLinux.gui_packages().is_empty());
        assert_eq!(Family::AgenticLinux.kernel_modules_cmd(), None);
    }

    #[test]
    fn the_desktop_variant_has_a_kernel_beside_its_disk() {
        let r = parse("agenticlinux:desktop").unwrap();
        assert_eq!(r.version.as_deref(), Some("desktop"));
        let base = "http://127.0.0.1:8000/";
        let s = agenticlinux_source_at(base, "desktop", Arch::X86_64);
        assert_eq!(
            s.url,
            "http://127.0.0.1:8000/agenticlinux-desktop-x86_64.qcow2"
        );
        assert_eq!(s.checksum_url, format!("{}.sha256", s.url));
        let k = s.kernel.unwrap();
        assert_eq!(k.file_name, "agenticlinux-desktop-x86_64.vmlinuz");
        assert_eq!(
            k.url,
            "http://127.0.0.1:8000/agenticlinux-desktop-x86_64.vmlinuz"
        );
        assert_eq!(k.checksum_url, format!("{}.sha256", k.url));
        let k = agenticlinux_source_at(base, "desktop", Arch::Aarch64)
            .kernel
            .unwrap();
        assert!(k.url.ends_with("/agenticlinux-desktop-aarch64.vmlinuz"));
        // The other variants are a disk and nothing else.
        assert!(
            agenticlinux_source_at(base, "kde", Arch::X86_64)
                .kernel
                .is_none()
        );
        assert!(agenticlinux_source("base", Arch::X86_64).kernel.is_none());
    }

    #[test]
    fn ubuntu_urls() {
        let s = static_source(Family::Ubuntu, "24.04", Arch::Aarch64).unwrap();
        assert_eq!(
            s.url,
            "https://cloud-images.ubuntu.com/releases/24.04/release/ubuntu-24.04-server-cloudimg-arm64.img"
        );
        assert_eq!(
            s.checksum_url,
            "https://cloud-images.ubuntu.com/releases/24.04/release/SHA256SUMS"
        );
        let s = static_source(Family::Ubuntu, "26.04", Arch::X86_64).unwrap();
        assert!(s.url.ends_with("ubuntu-26.04-server-cloudimg-amd64.img"));
    }

    #[test]
    fn debian_urls() {
        let s = static_source(Family::Debian, "13", Arch::Aarch64).unwrap();
        assert_eq!(
            s.url,
            "https://cloud.debian.org/images/cloud/trixie/latest/debian-13-generic-arm64.qcow2"
        );
        assert_eq!(s.checksum_algo, Algo::Sha512);
        let s = static_source(Family::Debian, "12", Arch::X86_64).unwrap();
        assert!(
            s.url
                .contains("/bookworm/latest/debian-12-generic-amd64.qcow2")
        );
    }

    #[test]
    fn fedora_listing() {
        let listing = r#"<a href="?C=N;O=D">Name</a>
<a href="Fedora-Cloud-44-1.7-aarch64-CHECKSUM">x</a>
<a href="Fedora-Cloud-Base-AmazonEC2-44-1.7.aarch64.raw.xz">x</a>
<a href="Fedora-Cloud-Base-Generic-44-1.7.aarch64.qcow2">x</a>
<a href="Fedora-Cloud-Base-UEFI-UKI-44-1.7.aarch64.qcow2">x</a>"#;
        let base = "https://example.org/images/";
        let s = fedora_source(listing, base, "44", Arch::Aarch64).unwrap();
        assert_eq!(
            s.file_name,
            "Fedora-Cloud-Base-Generic-44-1.7.aarch64.qcow2"
        );
        assert_eq!(
            s.url,
            "https://example.org/images/Fedora-Cloud-Base-Generic-44-1.7.aarch64.qcow2"
        );
        assert_eq!(
            s.checksum_url,
            "https://example.org/images/Fedora-Cloud-44-1.7-aarch64-CHECKSUM"
        );
        // Wrong arch / version find nothing rather than the wrong image.
        assert!(fedora_source(listing, base, "44", Arch::X86_64).is_err());
        assert!(fedora_source(listing, base, "43", Arch::Aarch64).is_err());
    }
}
