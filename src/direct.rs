//! Direct kernel boot: images that ship a kernel next to their disk and no
//! bootloader, initrd or cloud-init.
//!
//! What the guest needs is one systemd credential, `vmmbox.setup`: a POSIX sh
//! script that the image's `vmmbox-setup.service` runs as root at every boot,
//! before sshd. It does what `cloudinit.rs` does for cloud images (see the
//! design notes there): the guest user has the host's login name, uid and gid,
//! sshd reads its key from `/etc/ssh/vmmbox_authorized_keys` (the home may be
//! the host's), sudo needs no password, and the host home is shared over
//! virtio-fs. Then it sources `/usr/lib/vmmbox/setup.d/*.sh` with
//! `VMMBOX_USER`, `VMMBOX_UID`, `VMMBOX_GID` and `VMMBOX_HOME` exported.
//!
//! The script is idempotent and, once the user exists, forks as little as it can.
//!
//! Where the credential travels:
//! * SMBIOS (`-smbios type=11`, an OEM string). Needs firmware that publishes
//!   the tables to the guest: SeaBIOS on x86_64. All the OEM strings together
//!   must fit the 64 KiB of an SMBIOS structure table; this one is under 2 KiB.
//! * The kernel command line (`systemd.set_credential_binary=`). aarch64 has no
//!   firmware on a direct boot, so the guest sees no SMBIOS data there. The
//!   kernel's command line is 2048 bytes at most, so the script has to be small.

use crate::host::{Arch, HostUser};
use crate::share::HOME_TAG;
use crate::util::sh_quote;
use anyhow::{Result, bail};

/// The credential's name, as the image's `vmmbox-setup.service` imports it.
pub const CREDENTIAL: &str = "vmmbox.setup";

/// What the kernel stores of the command line: `COMMAND_LINE_SIZE`, with the
/// terminating NUL, on both x86_64 and arm64.
pub const CMDLINE_LIMIT: usize = 2048;

/// The boot command line on x86_64. The root is the whole disk, ext4,
/// read-write, and the console is the one serial port, written to a file.
/// What is left of it each helps, measured in a boot to sshd (see the README):
/// * `TERM=dumb`: without it systemd's first act is to ask the console what
///   terminal it is and wait for an answer that never comes, about 1 s.
/// * `init_on_alloc=0`: the kernel's zeroing of every allocation, about 60 ms.
/// * `quiet loglevel=3 systemd.show_status=0`: nothing for the slow console to
///   print. `selinux=0`: the image has no policy. `audit=0`: no audit records
///   to produce at run time (not a boot-time gain).
const CMDLINE_X86_64: &str = "root=/dev/vda rootfstype=ext4 rw console=ttyS0 quiet loglevel=3 \
    selinux=0 audit=0 systemd.show_status=0 TERM=dumb init_on_alloc=0";

/// The boot command line on aarch64: the PL011 console of `virt`. Not run
/// anywhere yet: the options are those of x86_64.
const CMDLINE_AARCH64: &str = "root=/dev/vda rootfstype=ext4 rw console=ttyAMA0 quiet loglevel=3 \
    selinux=0 audit=0 systemd.show_status=0 TERM=dumb init_on_alloc=0";

/// Whether this architecture takes the credential on the kernel command line.
fn credential_on_cmdline(arch: Arch) -> bool {
    arch == Arch::Aarch64
}

/// What QEMU is given to boot the kernel.
#[derive(Debug, PartialEq, Eq)]
pub struct BootPlan {
    /// For `-append`, hostname and (on aarch64) credential included.
    pub cmdline: String,
    /// The base64 credential for `-smbios`, where it goes there.
    pub smbios_credential: Option<String>,
}

/// The command line and credential delivery for a guest named `hostname`.
pub fn boot_plan(arch: Arch, hostname: &str, script: &str) -> Result<BootPlan> {
    let base = match arch {
        Arch::X86_64 => CMDLINE_X86_64,
        Arch::Aarch64 => CMDLINE_AARCH64,
    };
    let mut cmdline = format!("{base} systemd.hostname={hostname}");
    let credential = base64(script.as_bytes());
    let smbios_credential = if credential_on_cmdline(arch) {
        cmdline.push_str(&format!(
            " systemd.set_credential_binary={CREDENTIAL}:{credential}"
        ));
        None
    } else {
        Some(credential)
    };
    if cmdline.len() >= CMDLINE_LIMIT {
        bail!(
            "the kernel command line would be {} bytes, over the kernel's limit of {} \
             (the setup script is {} bytes, {} as base64); a shorter user name or full \
             name helps",
            cmdline.len(),
            CMDLINE_LIMIT - 1,
            script.len(),
            base64(script.as_bytes()).len()
        );
    }
    Ok(BootPlan {
        cmdline,
        smbios_credential,
    })
}

/// The QEMU `-smbios` value that carries a credential.
pub fn smbios_value(credential_b64: &str) -> String {
    format!("type=11,value=io.systemd.credential.binary:{CREDENTIAL}={credential_b64}")
}

/// What the setup script is made from.
pub struct Setup<'a> {
    pub hostname: &'a str,
    pub user: &'a HostUser,
    pub ssh_public_key: &'a str,
    /// The user's home directory in the guest, `/home/<user>`.
    pub guest_home: &'a str,
    /// The host's home directory path; shared at this path when `share_home`.
    pub host_home: &'a str,
    pub share_home: bool,
}

/// The line the account database keeps for a name: no `:` or line breaks.
fn passwd_field(s: &str) -> String {
    s.chars()
        .map(|c| {
            if matches!(c, ':' | '\n' | '\r') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

impl Setup<'_> {
    /// The path of the host home inside the guest, for `VMMBOX_HOME`.
    fn guest_view_of_home(&self) -> &str {
        if self.share_home {
            self.host_home
        } else {
            self.guest_home
        }
    }

    pub fn script(&self) -> String {
        let u = self.user;
        let mut s = format!(
            "# vmmbox: set up the guest for the host account (idempotent, as root, every boot)\n\
             umask 022\n\
             u={user} i={uid} g={gid} h={home} d={guest_home}\n\
             getent group \"$u\" >/dev/null || groupadd -o -g \"$g\" \"$u\"\n\
             if ! id -u \"$u\" >/dev/null 2>&1; then\n\
             G=\n\
             for x in audio video render; do getent group $x >/dev/null && G=$G,$x; done\n\
             useradd -o -M -u \"$i\" -g \"$g\" -d \"$d\" -s /bin/bash -c {gecos} -G \"${{G#,}}\" \"$u\"\n\
             fi\n",
            user = sh_quote(&u.name),
            uid = u.uid,
            gid = u.gid,
            home = sh_quote(self.guest_view_of_home()),
            guest_home = sh_quote(self.guest_home),
            gecos = sh_quote(&passwd_field(&u.full_name)),
        );
        // The home is /home/<user>: the host home itself when the two paths
        // are the same, otherwise a directory on the VM's disk.
        if !(self.share_home && self.guest_home == self.host_home) {
            s.push_str("[ -d \"$d\" ] || install -d -o \"$i\" -g \"$g\" -m 0700 \"$d\"\n");
        }
        if self.share_home {
            s.push_str(&format!(
                "mkdir -p \"$h\"\n\
                 mountpoint -q \"$h\" || mount -t virtiofs {HOME_TAG} \"$h\" || \
                 {{ echo \"vmmbox: failed to mount the host home at $h\" >&2; exit 1; }}\n"
            ));
        }
        s.push_str(&format!(
            "k={key}\n\
             f=/etc/ssh/vmmbox_authorized_keys\n\
             c=; read -r c 2>/dev/null < $f; [ \"$c\" = \"$k\" ] || printf '%s\\n' \"$k\" > $f\n\
             k=\"$u ALL=(ALL) NOPASSWD:ALL\"\n\
             f=/etc/sudoers.d/vmmbox\n\
             c=; read -r c 2>/dev/null < $f; [ \"$c\" = \"$k\" ] || (umask 227; printf '%s\\n' \"$k\" > $f)\n\
             c=; read -r c < /proc/sys/kernel/hostname; [ \"$c\" = {host} ] || hostname {host}\n\
             VMMBOX_USER=$u VMMBOX_UID=$i VMMBOX_GID=$g VMMBOX_HOME=$h\n\
             export VMMBOX_USER VMMBOX_UID VMMBOX_GID VMMBOX_HOME\n\
             for f in /usr/lib/vmmbox/setup.d/*.sh; do if [ -r \"$f\" ]; then . \"$f\"; fi; done\n",
            key = sh_quote(self.ssh_public_key.trim()),
            host = sh_quote(self.hostname),
        ));
        s
    }
}

/// Standard base64 with padding.
pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn base64_known_values() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), coded);
        }
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    fn user() -> HostUser {
        HostUser {
            name: "ecurtin".into(),
            uid: 1000,
            gid: 1000,
            full_name: "Eric Curtin".into(),
            home: PathBuf::from("/home/ecurtin"),
        }
    }

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPb3Y0kz0xUQzdxGq1ArXz1J7gXnE0RkP9x0yXnJm3q2 vmmbox";

    fn setup<'a>(u: &'a HostUser, share: bool, host_home: &'a str) -> Setup<'a> {
        Setup {
            hostname: "agenticlinux",
            user: u,
            ssh_public_key: KEY,
            guest_home: "/home/ecurtin",
            host_home,
            share_home: share,
        }
    }

    #[test]
    fn the_script_is_posix_sh_and_hands_the_variables_to_the_hooks() {
        let u = user();
        let s = setup(&u, true, "/var/home/ecurtin").script();
        assert!(s.contains("groupadd -o -g \"$g\" \"$u\""), "{s}");
        assert!(s.contains("mount -t virtiofs vmmhome \"$h\""), "{s}");
        assert!(
            s.contains("failed to mount the host home at $h\" >&2; exit 1"),
            "{s}"
        );
        assert!(s.contains("/etc/ssh/vmmbox_authorized_keys"));
        assert!(s.contains("/etc/sudoers.d/vmmbox"));
        assert!(s.contains("NOPASSWD:ALL"));
        assert!(s.contains("audio video render"));
        assert!(s.contains("hostname agenticlinux"));
        assert!(s.contains("export VMMBOX_USER VMMBOX_UID VMMBOX_GID VMMBOX_HOME"));
        assert!(s.contains("/usr/lib/vmmbox/setup.d/*.sh"));
        // VMMBOX_HOME is the host home's path in the guest.
        assert!(s.contains("h=/var/home/ecurtin "), "{s}");
        // The hooks come last.
        assert!(s.trim_end().ends_with("fi; done"), "{s}");
    }

    #[test]
    fn without_a_share_there_is_no_mount_and_the_home_is_the_guests() {
        let u = user();
        let s = setup(&u, false, "/var/home/ecurtin").script();
        assert!(!s.contains("virtiofs"), "{s}");
        assert!(s.contains("h=/home/ecurtin "), "{s}");
        assert!(s.contains("install -d"), "{s}");
    }

    #[test]
    fn a_host_home_at_the_guest_home_is_mounted_there_and_not_created() {
        let u = user();
        let s = setup(&u, true, "/home/ecurtin").script();
        assert!(s.contains("mount -t virtiofs"));
        assert!(!s.contains("install -d"), "{s}");
    }

    #[test]
    fn awkward_names_are_quoted() {
        let mut u = user();
        u.name = "o'brien".into();
        u.full_name = "Sean: O'Brien\n".into();
        let s = setup(&u, true, "/home/o'brien").script();
        assert!(s.contains("u='o'\\''brien'"), "{s}");
        assert!(s.contains("-c 'Sean  O'\\''Brien '"), "{s}");
    }

    #[test]
    fn the_script_parses_as_sh() {
        let u = user();
        for (share, home) in [
            (true, "/var/home/ecurtin"),
            (true, "/home/ecurtin"),
            (false, "/x"),
        ] {
            let script = setup(&u, share, home).script();
            let dir = crate::testutil::temp_dir("direct-sh");
            let file = dir.join("setup");
            std::fs::write(&file, &script).unwrap();
            let out = std::process::Command::new("sh")
                .arg("-n")
                .arg(&file)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}\n{script}",
                String::from_utf8_lossy(&out.stderr)
            );
            // shellcheck, where it is installed.
            if let Ok(out) = std::process::Command::new("shellcheck")
                .args(["-s", "sh", "-e", "SC1090,SC1091"])
                .arg(&file)
                .output()
            {
                assert!(
                    out.status.success(),
                    "{}\n{script}",
                    String::from_utf8_lossy(&out.stdout)
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Run the script with a scratch directory standing in for the guest: its
    /// absolute paths are pointed there, and the account and mount tools are
    /// stubs that log what they are asked.
    #[cfg(unix)]
    fn run_in_scratch(script: &str, dir: &std::path::Path) -> (bool, String, String) {
        use std::os::unix::fs::PermissionsExt;
        let root = dir.to_str().unwrap();
        let bin = dir.join("stubs");
        std::fs::create_dir_all(&bin).unwrap();
        // getent knows a group once groupadd made it, id a user once useradd ran.
        for (name, body) in [
            ("getent", "[ \"$1\" = group ] && [ -e \"$LOG.group.$2\" ]"),
            ("id", "[ -e \"$LOG.user\" ]"),
            ("useradd", "touch \"$LOG.user\""),
            ("groupadd", "for a; do :; done; touch \"$LOG.group.$a\""),
            ("mount", ":"),
            ("mountpoint", "exit 1"),
            ("hostname", "echo \"$1\" > \"$LOG.hostname\""),
        ] {
            let p = bin.join(name);
            std::fs::write(
                &p,
                format!("#!/bin/sh\necho \"{name} $*\" >> \"$LOG\"\n{body}\n"),
            )
            .unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for d in [
            "etc/ssh",
            "etc/sudoers.d",
            "usr/lib/vmmbox/setup.d",
            "proc/sys/kernel",
        ] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        if !dir.join("proc/sys/kernel/hostname").exists() {
            std::fs::write(dir.join("proc/sys/kernel/hostname"), "localhost\n").unwrap();
        }
        std::fs::write(
            dir.join("usr/lib/vmmbox/setup.d/10-a.sh"),
            "echo \"a $VMMBOX_USER $VMMBOX_UID $VMMBOX_GID $VMMBOX_HOME\" >> \"$LOG\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("usr/lib/vmmbox/setup.d/20-b.sh"),
            "echo \"b\" >> \"$LOG\"\n",
        )
        .unwrap();
        // One marker first: the scratch path itself may contain "/home/".
        let script = script
            .replace("/etc/", "@R@/etc/")
            .replace("/usr/lib/", "@R@/usr/lib/")
            .replace("/proc/", "@R@/proc/")
            .replace("/home/", "@R@/home/")
            .replace("@R@", root);
        let log = dir.join("log");
        let _ = std::fs::remove_file(&log);
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("LOG", &log)
            .output()
            .unwrap();
        (
            out.status.success(),
            std::fs::read_to_string(&log).unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn the_script_does_its_work_in_a_scratch_guest_and_a_second_run_does_less() {
        use std::os::unix::fs::PermissionsExt;
        let u = user();
        let script = setup(&u, true, "/home/ecurtin").script();
        let dir = crate::testutil::temp_dir("direct-run");
        let (ok, log, err) = run_in_scratch(&script, &dir);
        assert!(ok, "{err}\n{log}");
        let keys = std::fs::read_to_string(dir.join("etc/ssh/vmmbox_authorized_keys")).unwrap();
        assert_eq!(keys, format!("{KEY}\n"));
        let sudoers = std::fs::read_to_string(dir.join("etc/sudoers.d/vmmbox")).unwrap();
        assert_eq!(sudoers, "ecurtin ALL=(ALL) NOPASSWD:ALL\n");
        let mode = |p: &str| std::fs::metadata(dir.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("etc/sudoers.d/vmmbox"), 0o440);
        assert_eq!(mode("etc/ssh/vmmbox_authorized_keys"), 0o644);
        assert!(log.contains("groupadd -o -g 1000 ecurtin"), "{log}");
        assert!(log.contains("useradd -o -M -u 1000 -g 1000"), "{log}");
        assert!(log.contains("-c Eric Curtin"), "{log}");
        assert!(log.contains("mount -t virtiofs vmmhome"), "{log}");
        assert!(log.contains("hostname agenticlinux"), "{log}");
        // Both hooks ran, in order, with the variables.
        let a = log.find("a ecurtin 1000 1000 ").expect(&log);
        assert!(a < log.find("\nb\n").expect(&log));
        let tail = log.lines().find(|l| l.starts_with("a ")).unwrap();
        assert!(tail.ends_with("/home/ecurtin"), "{tail}");
        assert!(dir.join("home/ecurtin").is_dir());

        // Second run: the user exists, the files are right, the hostname is set.
        std::fs::write(dir.join("proc/sys/kernel/hostname"), "agenticlinux\n").unwrap();
        let (ok, log2, err) = run_in_scratch(&script, &dir);
        assert!(ok, "{err}\n{log2}");
        assert!(!log2.contains("useradd"), "{log2}");
        assert!(!log2.contains("groupadd"), "{log2}");
        assert!(!log2.contains("hostname agenticlinux"), "{log2}");
        assert!(log2.contains("\nb\n"), "hooks run every boot: {log2}");
        assert_eq!(
            std::fs::read_to_string(dir.join("etc/ssh/vmmbox_authorized_keys")).unwrap(),
            keys
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_script_fits_the_limits_with_room_to_spare() {
        let u = user();
        let script = setup(&u, true, "/var/home/ecurtin").script();
        // x86_64: one SMBIOS string; the kernel line stays short.
        let plan = boot_plan(Arch::X86_64, "agenticlinux", &script).unwrap();
        assert!(plan.cmdline.len() < 512, "{}", plan.cmdline.len());
        assert!(plan.smbios_credential.is_some());
        assert!(!plan.cmdline.contains("set_credential"));
        // aarch64: the credential is on the command line, which has to fit.
        let plan = boot_plan(Arch::Aarch64, "agenticlinux", &script).unwrap();
        assert!(plan.smbios_credential.is_none());
        assert!(
            plan.cmdline
                .contains("systemd.set_credential_binary=vmmbox.setup:")
        );
        assert!(
            plan.cmdline.len() < CMDLINE_LIMIT - 100,
            "{} bytes of {CMDLINE_LIMIT}",
            plan.cmdline.len()
        );
    }

    #[test]
    fn a_command_line_over_the_kernels_limit_is_an_error_that_says_so() {
        let script = "x".repeat(1400);
        let err = boot_plan(Arch::Aarch64, "agenticlinux", &script).unwrap_err();
        let err = err.to_string();
        assert!(err.contains("2047"), "{err}");
        assert!(err.contains("1400 bytes"), "{err}");
        // The same script is no problem where the credential is not on the line.
        assert!(boot_plan(Arch::X86_64, "agenticlinux", &script).is_ok());
        // Right at the edge: 2047 characters pass, 2048 do not.
        let base = boot_plan(Arch::Aarch64, "h", "").unwrap().cmdline.len();
        let fits = |n: usize| boot_plan(Arch::Aarch64, "h", &"x".repeat(n)).is_ok();
        let room = (CMDLINE_LIMIT - 1 - base) / 4 * 3;
        assert!(fits(room));
        assert!(!fits(room + 3));
    }

    #[test]
    fn the_smbios_argument_names_the_credential() {
        assert_eq!(
            smbios_value("QUJD"),
            "type=11,value=io.systemd.credential.binary:vmmbox.setup=QUJD"
        );
    }

    #[test]
    fn command_lines_name_the_vm_and_the_right_console() {
        let x = boot_plan(Arch::X86_64, "box", "").unwrap().cmdline;
        assert!(x.starts_with("root=/dev/vda rootfstype=ext4 rw console=ttyS0 quiet"));
        assert!(x.ends_with("systemd.hostname=box"));
        assert!(x.contains(" TERM=dumb "));
        let a = boot_plan(Arch::Aarch64, "box", "").unwrap().cmdline;
        assert!(a.contains("console=ttyAMA0"));
        assert!(!a.contains("ttyS0"));
        assert!(a.contains("systemd.hostname=box"));
    }
}
