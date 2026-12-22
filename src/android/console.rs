//! The guest's shell on virtio-console hvc0, and what vmmbox types into it.
//!
//! The SDK image expects Google's emulator: its sensors HAL needs a goldfish pipe, and
//! Android's connectivity service is set up not to use eth0. After each boot vmmbox
//! fixes both with commands in the image's own console shell (`su` is the
//! userdebug build's), without changing the image.

use anyhow::{Result, bail};
use std::time::Duration;
#[cfg(unix)]
use {
    anyhow::Context,
    std::io::{Read, Write},
    std::time::Instant,
};

/// Address and routing for eth0, so adb is answered until the framework is up. netd
/// removes the rule while the framework starts, so this is repeated; it is safe to.
#[cfg(unix)]
pub const NETWORK: &[&str] = &[
    "i=0; while [ ! -d /sys/class/net/eth0 ] && [ $i -lt 120 ]; do sleep 1; i=$((i+1)); done",
    "su 0 ip addr replace 10.0.2.15/24 dev eth0",
    "su 0 ip link set eth0 up",
    "su 0 ip route replace default via 10.0.2.2",
    "su 0 ip rule del pref 99",
    "su 0 ip rule add pref 99 from 10.0.2.15 lookup main",
];

/// Makes Android's own connectivity service manage eth0, by two bind mounts that
/// must exist before `system_server` starts, so only `provision` runs them, once:
/// the vendor's `wifi.direct.xml` with the `android.hardware.ethernet` feature added
/// (starts the Ethernet service), and the emulator's static overlay, which makes eth0
/// a restricted network, replaced by an empty file. `chmod 644`: the shell's umask is
/// 077 and `system_server` is not root.
#[cfg(unix)]
pub const CONNECTIVITY: &[&str] = &[
    "su 0 sh -c 'grep -v \"</permissions>\" /vendor/etc/permissions/android.hardware.wifi.direct.xml > /dev/vmmbox-features.xml'",
    "su 0 sh -c \"echo '<feature name=\\\"android.hardware.ethernet\\\" /></permissions>' >> /dev/vmmbox-features.xml\"",
    "su 0 chmod 644 /dev/vmmbox-features.xml",
    "su 0 chcon u:object_r:vendor_configs_file:s0 /dev/vmmbox-features.xml",
    "su 0 mount -o bind /dev/vmmbox-features.xml /vendor/etc/permissions/android.hardware.wifi.direct.xml",
    "su 0 sh -c ': > /dev/vmmbox-empty.apk'",
    "su 0 chmod 644 /dev/vmmbox-empty.apk",
    "su 0 chcon u:object_r:vendor_overlay_file:s0 /dev/vmmbox-empty.apk",
    "su 0 mount -o bind /dev/vmmbox-empty.apk /vendor/overlay/goldfish_overlay_connectivity_google.apk",
];

/// The sensors HAL gets an empty `hals.conf` (in /dev, which exists from the first
/// second) over the real one, and is restarted.
#[cfg(unix)]
pub const SENSORS: &[&str] = &[
    "su 0 sh -c ': > /dev/hals.conf'",
    "su 0 chcon u:object_r:vendor_configs_file:s0 /dev/hals.conf",
    "su 0 mount -o bind /dev/hals.conf /vendor/etc/sensors/hals.conf",
    "su 0 stop vendor.sensors-hal-multihal",
    "su 0 start vendor.sensors-hal-multihal",
];

/// The lines that run `cmd` and then print a marker that only the output contains,
/// not the shell's echo of the line (`''` is empty in the shell). A line of its own,
/// so a command that fails or aborts its line does not hide it.
#[cfg(unix)]
pub fn marked(cmd: &str, n: u32) -> (String, String) {
    (
        format!("{cmd}\necho VMMBOX''DONE{n}"),
        format!("VMMBOXDONE{n}"),
    )
}

/// The marker alone on a line: the echo of the command has `''` in it.
#[cfg(unix)]
fn has_line(output: &str, marker: &str) -> bool {
    output.lines().any(|l| l.trim() == marker)
}

/// Whether `output` shows a shell waiting for input: a prompt ends in `$ ` or `# `.
#[cfg(unix)]
pub fn at_prompt(output: &str) -> bool {
    let tail: String = output
        .chars()
        .rev()
        .take(200)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    tail.lines()
        .rev()
        .map(str::trim_end)
        .find(|l| !l.is_empty())
        .is_some_and(|l| l.ends_with('$') || l.ends_with('#'))
}

#[cfg(unix)]
pub struct Console {
    stream: std::os::unix::net::UnixStream,
    seen: String,
    n: u32,
}

#[cfg(unix)]
impl Console {
    /// Connect to QEMU's chardev socket, waiting for it to appear.
    pub fn connect(path: &std::path::Path, wait: Duration) -> Result<Self> {
        let deadline = Instant::now() + wait;
        let stream = loop {
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(s) => break s,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("connecting to {}", path.display()));
                }
            }
        };
        stream.set_read_timeout(Some(Duration::from_millis(200)))?;
        Ok(Self {
            stream,
            seen: String::new(),
            n: 0,
        })
    }

    /// Read what the guest has printed, for up to `slice` or until `done` is true of it.
    fn read_some(&mut self, slice: Duration, done: impl Fn(&str) -> bool) -> Result<()> {
        let end = Instant::now() + slice;
        let mut buf = [0u8; 4096];
        while Instant::now() < end {
            match self.stream.read(&mut buf) {
                Ok(0) => bail!("the guest's console closed"),
                Ok(n) => {
                    self.seen.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if done(&self.seen) {
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e).context("reading the guest's console"),
            }
        }
        Ok(())
    }

    /// Press enter until the shell shows a prompt.
    pub fn wait_for_prompt(&mut self, limit: Duration) -> Result<()> {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            self.seen.clear();
            self.stream.write_all(b"\n")?;
            self.read_some(Duration::from_millis(800), at_prompt)?;
            if at_prompt(&self.seen) {
                return Ok(());
            }
        }
        bail!("the guest's shell did not appear on its console within {limit:?}")
    }

    /// Run `cmd` and wait for it to finish; returns what it printed.
    pub fn run(&mut self, cmd: &str, limit: Duration) -> Result<String> {
        self.n += 1;
        let (line, marker) = marked(cmd, self.n);
        self.seen.clear();
        self.stream.write_all(line.as_bytes())?;
        self.stream.write_all(b"\n")?;
        let deadline = Instant::now() + limit;
        loop {
            self.read_some(Duration::from_millis(400), |s| has_line(s, &marker))?;
            if has_line(&self.seen, &marker) {
                return Ok(self.seen.clone());
            }
            if Instant::now() >= deadline {
                bail!("`{cmd}` did not finish on the guest's console within {limit:?}");
            }
        }
    }

    fn run_all(&mut self, cmds: &[&str]) -> Result<()> {
        for cmd in cmds {
            self.run(cmd, Duration::from_secs(150))
                .with_context(|| format!("provisioning the guest: {cmd}"))?;
        }
        Ok(())
    }

    /// The provisioning commands, once the shell is there.
    pub fn provision(&mut self) -> Result<()> {
        self.wait_for_prompt(Duration::from_secs(120))?;
        self.run_all(CONNECTIVITY)?;
        self.run_all(NETWORK)?;
        self.run_all(SENSORS)
    }

    /// The network commands again, for after the framework has reset the routing.
    pub fn reapply_network(&mut self) -> Result<()> {
        self.run_all(NETWORK)
    }
}

/// Android is refused on Windows before a console is needed: no values.
#[cfg(not(unix))]
pub enum Console {}

#[cfg(not(unix))]
impl Console {
    pub fn connect(_path: &std::path::Path, _wait: Duration) -> Result<Self> {
        bail!("the Android guest's console is not supported on this host")
    }

    pub fn provision(&mut self) -> Result<()> {
        match *self {}
    }

    pub fn reapply_network(&mut self) -> Result<()> {
        match *self {}
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn the_marker_is_in_the_output_but_not_in_the_echo() {
        let (line, marker) = marked("id", 7);
        assert_eq!(line, "id\necho VMMBOX''DONE7");
        assert_eq!(marker, "VMMBOXDONE7");
        assert!(!line.contains(&marker));
    }

    #[test]
    fn prompts_are_recognised() {
        assert!(at_prompt("\nconsole:/ $ "));
        assert!(at_prompt("generic_x86_64:/ # "));
        assert!(at_prompt("[  1.0] noise\nconsole:/ $"));
        assert!(!at_prompt("[   2.0] init: starting service 'console'..."));
        assert!(!at_prompt(""));
    }

    #[test]
    fn provisioning_covers_the_sensors_hal_and_the_network() {
        let all = [CONNECTIVITY, NETWORK, SENSORS].concat().join("\n");
        for needle in [
            "android.hardware.ethernet",
            "/vendor/etc/permissions/android.hardware.wifi.direct.xml",
            "/vendor/overlay/goldfish_overlay_connectivity_google.apk",
            "ip addr replace 10.0.2.15/24 dev eth0",
            "ip rule add pref 99 from 10.0.2.15 lookup main",
            "/vendor/etc/sensors/hals.conf",
            "mount -o bind",
            "stop vendor.sensors-hal-multihal",
            "start vendor.sensors-hal-multihal",
        ] {
            assert!(all.contains(needle), "missing {needle}");
        }
        let both = [NETWORK, SENSORS].concat();
        let at = |s: &str| both.iter().position(|c| c.contains(s)).unwrap();
        assert!(at("/sys/class/net/eth0") < at("ip addr replace"));
        assert!(at("ip rule del") < at("ip rule add"));
        assert!(at(": > /dev/hals.conf") < at("chcon") && at("chcon") < at("mount -o bind"));
        assert!(at("mount -o bind") < at("start vendor"));
    }

    #[test]
    fn the_connectivity_mounts_come_first_and_are_never_repeated() {
        let all = [CONNECTIVITY, NETWORK, SENSORS].concat();
        let at = |s: &str| all.iter().position(|c| c.contains(s)).unwrap();
        assert!(at("echo '<feature") < at("mount -o bind /dev/vmmbox-features.xml"));
        assert!(at("mount -o bind /dev/vmmbox-features.xml") < at("/sys/class/net/eth0"));
        assert!(at("goldfish_overlay_connectivity_google.apk") < at("/sys/class/net/eth0"));
        assert!(at("grep -v") < at("echo '<feature") && at("echo '<feature") < at("chcon"));
        for file in ["vmmbox-features.xml", "vmmbox-empty.apk"] {
            let chmod = at(&format!("chmod 644 /dev/{file}"));
            assert!(chmod < at(&format!("mount -o bind /dev/{file}")), "{file}");
        }
        assert!(
            !NETWORK
                .iter()
                .chain(SENSORS)
                .any(|c| c.contains("vmmbox-features") || c.contains("overlay"))
        );
        assert!(
            CONNECTIVITY
                .iter()
                .any(|c| c.contains(": > /dev/vmmbox-empty.apk"))
        );
        assert!(
            CONNECTIVITY.iter().any(
                |c| c.contains("chcon u:object_r:vendor_overlay_file:s0 /dev/vmmbox-empty.apk")
            )
        );
    }

    #[test]
    fn the_feature_file_is_the_vendors_with_one_more_line() {
        let echo = CONNECTIVITY
            .iter()
            .find(|c| c.contains("echo '<feature"))
            .unwrap();
        assert!(
            echo.starts_with(
                "su 0 sh -c \"echo '<feature name=\\\"android.hardware.ethernet\\\" />"
            )
        );
        assert!(echo.ends_with("</permissions>' >> /dev/vmmbox-features.xml\""));
        let grep = CONNECTIVITY.iter().find(|c| c.contains("grep -v")).unwrap();
        assert!(grep.contains("grep -v \"</permissions>\""));
        assert!(grep.contains("> /dev/vmmbox-features.xml"));
    }

    /// A shell stand-in: echoes each line and runs `echo X''Y` as a shell would.
    fn fake_guest(path: &std::path::Path) -> std::thread::JoinHandle<Vec<String>> {
        let listener = UnixListener::bind(path).unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = Vec::new();
            let mut b = [0u8; 1];
            s.write_all(b"[    2.0] init: starting service 'console'...\n")
                .unwrap();
            while let Ok(1) = s.read(&mut b) {
                if b[0] != b'\n' {
                    buf.push(b[0]);
                    continue;
                }
                let line = String::from_utf8_lossy(&buf).to_string();
                buf.clear();
                if line.is_empty() {
                    s.write_all(b"\nconsole:/ $ ").unwrap();
                    continue;
                }
                s.write_all(format!("{line}\n").as_bytes()).unwrap();
                if let Some((_, rest)) = line.split_once("echo VMMBOX''DONE") {
                    s.write_all(format!("VMMBOXDONE{rest}\nconsole:/ $ ").as_bytes())
                        .unwrap();
                }
                got.push(line);
            }
            got
        })
    }

    #[test]
    fn provisioning_types_every_command_and_waits_for_each() {
        let dir = crate::testutil::temp_dir("android-console");
        let sock = dir.join("c.sock");
        let guest = fake_guest(&sock);
        let mut console = Console::connect(&sock, Duration::from_secs(5)).unwrap();
        console.provision().unwrap();
        drop(console);
        let got: Vec<String> = guest
            .join()
            .unwrap()
            .into_iter()
            .filter(|l| !l.starts_with("echo VMMBOX"))
            .collect();
        let all = [CONNECTIVITY, NETWORK, SENSORS].concat();
        assert_eq!(got.len(), all.len());
        for (line, cmd) in got.iter().zip(all) {
            assert!(line.starts_with(cmd), "{line} vs {cmd}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_command_that_never_finishes_times_out_with_its_name() {
        let dir = crate::testutil::temp_dir("android-console-t");
        let sock = dir.join("c.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let _server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            // Closing with the command unread would reset the connection.
            let mut buf = [0u8; 256];
            loop {
                match s.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        let mut console = Console::connect(&sock, Duration::from_secs(5)).unwrap();
        let e = console
            .run("sleep 99", Duration::from_millis(600))
            .unwrap_err();
        assert!(format!("{e:#}").contains("sleep 99"), "{e:#}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn connecting_to_a_missing_socket_gives_up() {
        let e = Console::connect(
            std::path::Path::new("/nonexistent/vmmbox.sock"),
            Duration::from_millis(300),
        )
        .map(|_| ())
        .unwrap_err();
        assert!(e.to_string().contains("connecting to"), "{e}");
    }
}
