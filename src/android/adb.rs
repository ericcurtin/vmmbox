//! The host's adb: finding it, the key the guest trusts, and the commands vmmbox runs.
//! The guest's adbd is reached through a forward to 127.0.0.1, so its serial is
//! `127.0.0.1:<port>`.

use crate::tools::{exe_name, find_binary};
use crate::util::sh_quote;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

pub const HELP: &str = "install Android's platform-tools \
(https://developer.android.com/tools/releases/platform-tools) and put adb on PATH, \
or point ADB at it";

pub struct Adb {
    path: PathBuf,
}

/// Where platform-tools usually is, beside `PATH`.
fn sdk_dirs(home: Option<&Path>, sdk_env: &[Option<PathBuf>]) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = sdk_env
        .iter()
        .flatten()
        .map(|d| d.join("platform-tools"))
        .collect();
    if let Some(h) = home {
        dirs.push(h.join("Android/Sdk/platform-tools"));
        dirs.push(h.join("Library/Android/sdk/platform-tools"));
        dirs.push(h.join("AppData/Local/Android/Sdk/platform-tools"));
    }
    dirs
}

pub fn serial(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

/// The public-key file of the first `ADB_VENDOR_KEYS` entry that has one: an
/// entry is a private key file (its `.pub` beside it) or a directory.
fn vendor_pubkey(keys: &str) -> Option<PathBuf> {
    for entry in std::env::split_paths(keys) {
        let candidates = if entry.is_dir() {
            vec![entry.join("adbkey.pub")]
        } else {
            vec![PathBuf::from(format!("{}.pub", entry.display()))]
        };
        if let Some(p) = candidates.into_iter().find(|p| p.is_file()) {
            return Some(p);
        }
    }
    None
}

/// The first line of a `.pub` file: `<base64 key> <user@host>`.
fn read_pubkey(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading adb key {}", path.display()))?;
    let line = text.lines().next().unwrap_or("").trim().to_string();
    if line.is_empty() || line.contains('"') {
        bail!("{} is not an adb public key", path.display());
    }
    Ok(line)
}

impl Adb {
    pub fn locate() -> Result<Self> {
        if let Some(p) = std::env::var_os("ADB").filter(|p| !p.is_empty()) {
            let p = PathBuf::from(p);
            if p.is_file() {
                return Ok(Self { path: p });
            }
            bail!("ADB is {} but that is not a file", p.display());
        }
        let sdk = [
            std::env::var_os("ANDROID_HOME").map(PathBuf::from),
            std::env::var_os("ANDROID_SDK_ROOT").map(PathBuf::from),
        ];
        let fallback = sdk_dirs(dirs::home_dir().as_deref(), &sdk);
        match find_binary("adb", &[], &fallback) {
            Some(path) => Ok(Self { path }),
            None => bail!("adb ({}) was not found: {HELP}", exe_name("adb")),
        }
    }

    fn command(&self) -> Command {
        Command::new(&self.path)
    }

    fn run(&self, args: &[&str], limit: Duration) -> Result<Output> {
        let mut child = self
            .command()
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .with_context(|| format!("running {}", self.path.display()))?;
        let deadline = Instant::now() + limit;
        loop {
            if child.try_wait()?.is_some() {
                return Ok(child.wait_with_output()?);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("adb {} did not finish within {limit:?}", args.join(" "));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The public key the guest is told to trust: the user's adb key, made if missing,
    /// so adb needs no authorisation prompt on a headless guest.
    pub fn public_key(&self) -> Result<String> {
        if let Some(keys) = std::env::var_os("ADB_VENDOR_KEYS")
            && let Some(p) = vendor_pubkey(&keys.to_string_lossy())
        {
            return read_pubkey(&p);
        }
        let dir = dirs::home_dir()
            .context("no home directory to keep an adb key in")?
            .join(".android");
        let pub_path = dir.join("adbkey.pub");
        if !pub_path.is_file() {
            std::fs::create_dir_all(&dir)?;
            let key = dir.join("adbkey");
            let out = self.run(&["keygen", &key.to_string_lossy()], Duration::from_secs(60))?;
            if !out.status.success() || !pub_path.is_file() {
                bail!(
                    "adb keygen did not make {}: {}",
                    pub_path.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
        }
        read_pubkey(&pub_path)
    }

    /// `adb connect`; true when it reports a connection.
    pub fn connect(&self, serial: &str) -> bool {
        self.run(&["connect", serial], Duration::from_secs(20))
            .map(|o| {
                let text = String::from_utf8_lossy(&o.stdout);
                text.contains("connected to") || text.contains("already connected")
            })
            .unwrap_or(false)
    }

    pub fn disconnect(&self, serial: &str) {
        let _ = self.run(&["disconnect", serial], Duration::from_secs(10));
    }

    /// The device's `getprop`, or `None` while adb cannot reach it.
    pub fn getprop(&self, serial: &str, prop: &str) -> Option<String> {
        let out = self
            .run(
                &["-s", serial, "shell", "getprop", prop],
                Duration::from_secs(20),
            )
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Whether Android reports no default network; false when it cannot be told.
    pub fn has_no_default_network(&self, serial: &str) -> bool {
        self.run(
            &["-s", serial, "shell", "dumpsys", "connectivity"],
            Duration::from_secs(20),
        )
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("Active default network: none"))
    }

    /// Run `command` (words, quoted for the guest's shell) and pass its output and
    /// exit status through.
    pub fn shell_passthrough(&self, serial: &str, command: &[String]) -> Result<i32> {
        let line = command
            .iter()
            .map(|w| sh_quote(w))
            .collect::<Vec<_>>()
            .join(" ");
        let status = self
            .command()
            .args(["-s", serial, "shell", &line])
            .status()
            .with_context(|| format!("running {}", self.path.display()))?;
        Ok(status.code().unwrap_or(1))
    }

    /// Ask the guest to power off.
    pub fn power_off(&self, serial: &str, limit: Duration) -> Result<()> {
        let out = self.run(&["-s", serial, "shell", "reboot", "-p"], limit)?;
        if !out.status.success() {
            bail!(
                "adb reboot -p failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_serial_is_the_forwarded_loopback_port() {
        assert_eq!(serial(15555), "127.0.0.1:15555");
    }

    #[test]
    fn sdk_directories_come_from_the_environment_then_the_usual_places() {
        let dirs = sdk_dirs(
            Some(Path::new("/home/u")),
            &[Some(PathBuf::from("/opt/sdk")), None],
        );
        assert_eq!(dirs[0], Path::new("/opt/sdk/platform-tools"));
        assert!(dirs.contains(&PathBuf::from("/home/u/Android/Sdk/platform-tools")));
        assert!(dirs.contains(&PathBuf::from("/home/u/Library/Android/sdk/platform-tools")));
    }

    #[test]
    fn a_vendor_key_is_a_file_or_a_directory() {
        let d = crate::testutil::temp_dir("adb-keys");
        std::fs::write(d.join("adbkey.pub"), "QAAA user@host\n").unwrap();
        let other = d.join("other");
        std::fs::write(&other, "private").unwrap();
        std::fs::write(d.join("other.pub"), "QBBB u@h\n").unwrap();
        assert_eq!(
            vendor_pubkey(&d.to_string_lossy()),
            Some(d.join("adbkey.pub"))
        );
        assert_eq!(
            vendor_pubkey(&other.to_string_lossy()),
            Some(d.join("other.pub"))
        );
        let list = std::env::join_paths([d.join("missing"), other.clone()]).unwrap();
        assert_eq!(
            vendor_pubkey(&list.to_string_lossy()),
            Some(d.join("other.pub"))
        );
        assert_eq!(vendor_pubkey(&d.join("missing").to_string_lossy()), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_public_key_is_one_line_without_quotes() {
        let d = crate::testutil::temp_dir("adb-pub");
        let p = d.join("k.pub");
        std::fs::write(&p, "QAAAA+/= me@box\nsecond line\n").unwrap();
        assert_eq!(read_pubkey(&p).unwrap(), "QAAAA+/= me@box");
        std::fs::write(&p, "bad\"key\n").unwrap();
        assert!(read_pubkey(&p).is_err());
        std::fs::write(&p, "\n").unwrap();
        assert!(read_pubkey(&p).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    fn fake_adb(dir: &Path, body: &str) -> Adb {
        Adb {
            path: crate::testutil::write_ready_script(dir, "adb", body),
        }
    }

    #[cfg(unix)]
    #[test]
    fn connect_and_getprop_read_adbs_output() {
        let d = crate::testutil::temp_dir("adb-cmds");
        let adb = fake_adb(
            &d,
            r#"case "$1" in
connect) echo "connected to $2";;
-s) echo 1;;
esac"#,
        );
        assert!(adb.connect("127.0.0.1:1"));
        assert_eq!(
            adb.getprop("127.0.0.1:1", "sys.boot_completed").as_deref(),
            Some("1")
        );
        let bad = fake_adb(&d, "echo 'failed to connect to x'; exit 1");
        assert!(!bad.connect("127.0.0.1:1"));
        assert_eq!(bad.getprop("127.0.0.1:1", "x"), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_hung_adb_is_killed_at_its_limit() {
        let d = crate::testutil::temp_dir("adb-hang");
        let adb = fake_adb(&d, "sleep 30");
        let e = adb
            .run(&["devices"], Duration::from_millis(300))
            .unwrap_err();
        assert!(e.to_string().contains("did not finish"), "{e}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn shell_words_are_quoted_and_the_exit_status_passes_through() {
        let d = crate::testutil::temp_dir("adb-sh");
        let log = d.join("args");
        let adb = fake_adb(
            &d,
            &format!("printf '%s\\n' \"$@\" > {}; exit 7", log.display()),
        );
        let code = adb
            .shell_passthrough("127.0.0.1:5", &["echo".into(), "a b".into(), "it's".into()])
            .unwrap();
        assert_eq!(code, 7);
        let got = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            got.lines().collect::<Vec<_>>(),
            ["-s", "127.0.0.1:5", "shell", "echo 'a b' 'it'\\''s'"]
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}
