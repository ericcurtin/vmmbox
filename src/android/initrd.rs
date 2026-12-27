//! The initrd an SDK system image needs to boot on plain QEMU.
//!
//! Google's emulator passes the fstab (device tree) and `androidboot.*` parameters
//! (kernel command line) in ways plain QEMU lacks, so both travel in the initrd:
//! `/fstab.ranchu` in an uncompressed `newc` cpio ahead of the SDK's `ramdisk.img`,
//! and a bootconfig trailer (enabled by the `bootconfig` kernel argument).

use crate::host::Arch;

/// The first-stage fstab: the vendor `fstab.ranchu` minus the encrypted `/data`, without
/// AVB flags (the guest runs in the "orange" verified-boot state).
pub const FIRST_STAGE_FSTAB: &str = "\
system   /system     ext4    ro,barrier=1     wait,logical,first_stage_mount
system_dlkm /system_dlkm erofs ro wait,logical,first_stage_mount
system_ext  /system_ext  ext4   ro,barrier=1   wait,logical,first_stage_mount
product  /product    ext4    ro,barrier=1     wait,logical,first_stage_mount
vendor   /vendor     ext4    ro,barrier=1     wait,logical,first_stage_mount
";

const BOOTCONFIG_MAGIC: &[u8] = b"#BOOTCONFIG\n";

/// One file of a `newc` cpio archive.
fn newc_entry(out: &mut Vec<u8>, ino: u32, name: &str, mode: u32, data: &[u8]) {
    let name = [name.as_bytes(), &[0]].concat();
    out.extend_from_slice(b"070701");
    for v in [
        ino,
        mode,
        0, // uid
        0, // gid
        1, // nlink
        0, // mtime
        data.len() as u32,
        0, // devmajor
        0, // devminor
        0, // rdevmajor
        0, // rdevminor
        name.len() as u32,
        0, // check
    ] {
        out.extend_from_slice(format!("{v:08X}").as_bytes());
    }
    out.extend_from_slice(&name);
    pad(out, 4);
    out.extend_from_slice(data);
    pad(out, 4);
}

fn pad(out: &mut Vec<u8>, to: usize) {
    while !out.len().is_multiple_of(to) {
        out.push(0);
    }
}

/// A `newc` archive of regular files `(name, mode, data)`, padded to 512 bytes
/// so that what follows it starts on a boundary the kernel's unpacker accepts.
pub fn cpio(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, (name, mode, data)) in files.iter().enumerate() {
        newc_entry(&mut out, i as u32 + 2, name, *mode, data);
    }
    newc_entry(&mut out, 1, "TRAILER!!!", 0, &[]);
    pad(&mut out, 512);
    out
}

/// The bootconfig block for `params` (key, value): the text, a size and a
/// checksum of it, and the magic. Values are quoted.
pub fn bootconfig(params: &[(String, String)]) -> Vec<u8> {
    let mut text = Vec::new();
    for (k, v) in params {
        text.extend_from_slice(format!("{k}=\"{v}\"\n").as_bytes());
    }
    text.push(0);
    pad(&mut text, 4);
    let sum = text.iter().fold(0u32, |s, &b| s.wrapping_add(u32::from(b)));
    let mut out = text.clone();
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(&sum.to_le_bytes());
    out.extend_from_slice(BOOTCONFIG_MAGIC);
    out
}

/// The whole initrd: our cpio, the SDK's ramdisk, then the bootconfig.
pub fn build(ramdisk: &[u8], params: &[(String, String)]) -> Vec<u8> {
    let mut out = cpio(&[("fstab.ranchu", 0o100640, FIRST_STAGE_FSTAB.as_bytes())]);
    out.extend_from_slice(ramdisk);
    out.extend_from_slice(&bootconfig(params));
    out
}

/// What the guest is told about itself and its hardware.
pub struct Params<'a> {
    pub arch: Arch,
    pub serial: &'a str,
    /// The adb public key (one line of `adb keygen`'s `.pub` file).
    pub adb_pubkey: &'a str,
    /// OpenGL ES version the guest may use, as the emulator encodes it (3.1).
    pub gles_version: u32,
}

/// The bootconfig keys, in the order they are written.
pub fn params(p: &Params) -> Vec<(String, String)> {
    let boot_devices = match p.arch {
        Arch::X86_64 => "pci0000:00/0000:00:03.0 pci0000:00/0000:00:06.0",
        Arch::Aarch64 => "a003e00.virtio_mmio a003c00.virtio_mmio",
    };
    let kv = |k: &str, v: &str| (k.to_string(), v.to_string());
    vec![
        kv("androidboot.hardware", "ranchu"),
        kv("androidboot.boot_devices", boot_devices),
        kv("androidboot.qemu", "1"),
        kv("androidboot.serialno", p.serial),
        kv("androidboot.verifiedbootstate", "orange"),
        // init starts a shell here for provisioning (console.rs); on aarch64 /dev/ttyAMA0
        // does not exist yet when the console service starts.
        kv("androidboot.console", "hvc0"),
        kv("androidboot.logcat", "*:V"),
        // gfxstream over virtio-gpu with minigbm; goldfish's pipe and address space do not exist.
        kv("androidboot.hardware.gltransport", "virtio-gpu-pipe"),
        kv("androidboot.hardware.gralloc", "minigbm"),
        // Without it the Vulkan loader does not look for vulkan.ranchu.so.
        kv("androidboot.hardware.vulkan", "ranchu"),
        kv("androidboot.opengles.version", &p.gles_version.to_string()),
        kv("androidboot.qemu.adb.pubkey", p.adb_pubkey),
    ]
}

/// The kernel command line. `printk.devkmsg=on` keeps init's messages from
/// being rate limited away; the x86 flags are the image's own `kernel_cmdline.txt`.
pub fn kernel_cmdline(arch: Arch) -> String {
    match arch {
        Arch::X86_64 => {
            "bootconfig console=ttyS0 8250.nr_uarts=1 clocksource=pit loglevel=7 printk.devkmsg=on"
        }
        Arch::Aarch64 => {
            "bootconfig console=ttyAMA0 earlycon=pl011,mmio,0x9000000 8250.nr_uarts=1 loglevel=7 \
             printk.devkmsg=on"
        }
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn cpio_has_newc_headers_aligned_names_and_a_trailer() {
        let c = cpio(&[("fstab.ranchu", 0o100640, b"abc")]);
        assert_eq!(&c[..6], b"070701");
        assert_eq!(&c[6..14], b"00000002");
        assert_eq!(&c[14..22], b"000081A0");
        // File size field is the 7th, at 6 + 6*8.
        assert_eq!(&c[54..62], b"00000003");
        // Name length includes the NUL: 13.
        assert_eq!(&c[94..102], b"0000000D");
        // 110-byte header, name, padded to 4, then the data.
        let name_end: usize = 110 + 13;
        let data_at = name_end.div_ceil(4) * 4;
        assert_eq!(&c[110..name_end - 1], b"fstab.ranchu");
        assert_eq!(&c[data_at..data_at + 3], b"abc");
        assert!(c.windows(10).any(|w| w == b"TRAILER!!!"));
        assert_eq!(c.len() % 512, 0);
    }

    #[test]
    fn bootconfig_trailer_has_size_checksum_and_magic() {
        let b = bootconfig(&[("androidboot.a".into(), "x y".into())]);
        let n = b.len();
        assert_eq!(&b[n - 12..], BOOTCONFIG_MAGIC);
        let size = u32_at(&b, n - 20) as usize;
        let sum = u32_at(&b, n - 16);
        let text = &b[..size];
        assert_eq!(b.len(), size + 8 + 12);
        assert_eq!(size % 4, 0);
        assert!(text.starts_with(b"androidboot.a=\"x y\"\n\0"));
        let expect: u32 = text.iter().map(|&c| u32::from(c)).sum();
        assert_eq!(sum, expect);
    }

    #[test]
    fn the_initrd_is_cpio_then_ramdisk_then_bootconfig() {
        let ramdisk = b"RAMDISK-BYTES";
        let rd = build(ramdisk, &[("k".into(), "v".into())]);
        let cpio_len = cpio(&[("fstab.ranchu", 0o100640, FIRST_STAGE_FSTAB.as_bytes())]).len();
        assert_eq!(&rd[cpio_len..cpio_len + ramdisk.len()], ramdisk);
        assert!(rd.ends_with(BOOTCONFIG_MAGIC));
        assert_eq!(&rd[..6], b"070701");
    }

    fn params_for(arch: Arch) -> Vec<(String, String)> {
        params(&Params {
            arch,
            serial: "VMMBOX0001",
            adb_pubkey: "QAAAAK key user@host",
            gles_version: 196_609,
        })
    }

    fn get<'a>(p: &'a [(String, String)], k: &str) -> &'a str {
        &p.iter().find(|(key, _)| key == k).unwrap().1
    }

    #[test]
    fn boot_devices_follow_the_disk_layout_of_each_architecture() {
        let x = params_for(Arch::X86_64);
        assert_eq!(
            get(&x, "androidboot.boot_devices"),
            "pci0000:00/0000:00:03.0 pci0000:00/0000:00:06.0"
        );
        assert_eq!(get(&x, "androidboot.console"), "hvc0");
        let a = params_for(Arch::Aarch64);
        assert_eq!(
            get(&a, "androidboot.boot_devices"),
            "a003e00.virtio_mmio a003c00.virtio_mmio"
        );
        assert_eq!(get(&a, "androidboot.console"), "hvc0");
    }

    #[test]
    fn graphics_and_adb_keys_are_set_for_both_architectures() {
        for arch in [Arch::X86_64, Arch::Aarch64] {
            let p = params_for(arch);
            assert_eq!(
                get(&p, "androidboot.hardware.gltransport"),
                "virtio-gpu-pipe"
            );
            assert_eq!(get(&p, "androidboot.hardware.gralloc"), "minigbm");
            assert_eq!(get(&p, "androidboot.hardware.vulkan"), "ranchu");
            assert_eq!(get(&p, "androidboot.opengles.version"), "196609");
            assert_eq!(
                get(&p, "androidboot.qemu.adb.pubkey"),
                "QAAAAK key user@host"
            );
            assert_eq!(get(&p, "androidboot.verifiedbootstate"), "orange");
        }
    }

    #[test]
    fn kernel_command_lines_ask_for_bootconfig_and_the_right_console() {
        let x = kernel_cmdline(Arch::X86_64);
        assert!(x.starts_with("bootconfig ") && x.contains("console=ttyS0"));
        assert!(x.contains("clocksource=pit") && x.contains("printk.devkmsg=on"));
        let a = kernel_cmdline(Arch::Aarch64);
        assert!(a.starts_with("bootconfig ") && a.contains("console=ttyAMA0"));
        assert!(a.contains("earlycon=pl011,mmio,0x9000000"));
    }

    #[test]
    fn the_first_stage_fstab_lists_the_five_logical_partitions() {
        let parts: Vec<&str> = FIRST_STAGE_FSTAB
            .lines()
            .map(|l| l.split_whitespace().next().unwrap())
            .collect();
        assert_eq!(
            parts,
            ["system", "system_dlkm", "system_ext", "product", "vendor"]
        );
        assert!(
            FIRST_STAGE_FSTAB
                .lines()
                .all(|l| l.contains("first_stage_mount"))
        );
    }
}
