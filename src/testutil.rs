//! Shared helpers for tests.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;

use crate::share::Transport;
use crate::vm::VmState;

/// A stopped, never-run VM record called `name`; tests override what they need.
pub fn vm_state(name: &str) -> VmState {
    VmState {
        name: name.into(),
        distro: name.into(),
        version: "1".into(),
        arch: "aarch64".into(),
        created_at: 1,
        disk_bytes: 1 << 30,
        user: "me".into(),
        uid: 501,
        gid: 20,
        guest_home: "/home/me".into(),
        host_home: "/Users/me".into(),
        home_shared: true,
        home_transport: Transport::VirtioFs,
        fsd_pid: None,
        booted_before: true,
        whpx_profile: None,
        overlay: false,
        pid: None,
        ssh_port: 2222,
        adb_port: 0,
        started_at: None,
        cpus: 4,
        memory_bytes: 1 << 30,
    }
}

/// An empty directory `vmmbox-<tag>-<pid>` under the system temp directory.
pub fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vmmbox-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Write the executable `#!/bin/sh` script `dir/name` and return its path.
#[cfg(unix)]
pub fn write_script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Spawn `cmd`, retrying while a script just written fails with "Text file
/// busy" because another test's fork still holds it open for writing.
#[cfg(unix)]
pub fn spawn_retrying(cmd: &mut std::process::Command) -> std::process::Child {
    for _ in 0..100 {
        match cmd.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            other => return other.unwrap(),
        }
    }
    panic!("could not start {:?}", cmd.get_program());
}

/// [`write_script`], then run it once where "Text file busy" is retried, so the
/// test's own runs of it cannot hit that error from another test's fork.
#[cfg(unix)]
pub fn write_ready_script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
    use std::process::Stdio;
    let path = write_script(dir, name, body);
    let mut child = spawn_retrying(
        std::process::Command::new(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
    let _ = child.kill();
    let _ = child.wait();
    path
}

/// A tiny HTTP server for tests: serves `routes` (path -> body), supports GET
/// and HEAD, answers `/redir` with a redirect to `/file`, and returns 404 for
/// anything else. Returns the port; the server thread lives for the test run.
pub fn serve(routes: Vec<(String, Vec<u8>)>) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let mut parts = request_line.split_whitespace();
            let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            let out = reader.get_mut();
            if path == "/redir" {
                let _ = write!(
                    out,
                    "HTTP/1.1 302 Found\r\nLocation: /file\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            } else if let Some((_, body)) = routes.iter().find(|(p, _)| p == path) {
                let _ = write!(
                    out,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if method != "HEAD" {
                    let _ = out.write_all(body);
                }
            } else {
                let _ = write!(
                    out,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        }
    });
    port
}
