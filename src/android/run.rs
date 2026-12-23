//! Creating, booting and reaching an Android VM.

use super::adb::{self, Adb};
use super::console::Console;
use super::initrd;
use super::launch::{self, Launch, Render, VmFiles};
use super::{ImageFiles, NAME};
use crate::commands::{free_port, guest_panic, prepare_qemu};
use crate::host::{Arch, Os, Platform};
use crate::paths::Paths;
use crate::qemu::{self, Qemu, WhpxProfile};
use crate::qmp::Endpoint;
use crate::resources;
use crate::stop;
use crate::util::{format_bytes, now_secs, tail_lines};
use crate::vm::{self, Vm, VmState};
use anyhow::{Context, Result, bail};
use std::time::{Duration, Instant};

/// The longest a boot may take to reach `sys.boot_completed`; the first decompresses
/// about 2 GB of APEXes.
const FIRST_BOOT_LIMIT: Duration = Duration::from_secs(20 * 60);
const BOOT_LIMIT: Duration = Duration::from_secs(8 * 60);
/// What a QEMU that cannot start the GPU prints.
const RENDERER_FAILURES: &[&str] = &[
    "Failed to init rutabaga",
    "Failed to initialize renderer",
    "Could not open EGL library",
    "Could not open GL library",
];

/// What the host must have, for a renderer that did not start.
pub fn renderer_help(render: Render) -> String {
    match render {
        Render::Software => "The guest's graphics are rendered on the host with gfxstream: the \
            Vulkan side by SwiftShader, which vmmbox's QEMU bundle carries, and the OpenGL ES \
            side by the host's libEGL and libGLESv2 (Mesa, in the libegl1 and libgles2 packages \
            on Debian and Ubuntu, mesa-libEGL and mesa-libGLES on Fedora). No GPU, display or \
            window system is needed."
            .to_string(),
        Render::Host => "VMMBOX_ANDROID_RENDER=host renders with the host's own Vulkan driver \
            (libvulkan and an ICD) and libEGL/libGLESv2; unset it to use the software renderer."
            .to_string(),
    }
}

fn state_for(arch: Arch, version: &str) -> VmState {
    VmState {
        name: NAME.to_string(),
        distro: NAME.to_string(),
        version: version.to_string(),
        arch: arch.as_str().to_string(),
        created_at: now_secs(),
        disk_bytes: super::DATA_BYTES,
        // The shell user's identity: there is no user to mirror and no home to share.
        user: "shell".to_string(),
        uid: 2000,
        gid: 2000,
        guest_home: "/sdcard".to_string(),
        host_home: String::new(),
        home_shared: false,
        home_transport: Default::default(),
        fsd_pid: None,
        booted_before: false,
        whpx_profile: None,
        // `rmi` guards the Android images itself.
        overlay: false,
        pid: None,
        ssh_port: 0,
        adb_port: 0,
        started_at: None,
        cpus: 0,
        memory_bytes: 0,
    }
}

/// Create the VM's directory with its disks, all or nothing.
fn create(paths: &Paths, qemu: &Qemu, arch: Arch, version: &str) -> Result<Vm> {
    let image = ImageFiles::new(&super::image_dir(paths, arch));
    let final_dir = paths.vm_dir(NAME);
    let scratch = paths.vms().join(format!(".{NAME}.creating"));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).with_context(|| format!("creating {}", scratch.display()))?;
    let built = (|| -> Result<VmState> {
        let files = VmFiles {
            dir: scratch.clone(),
        };
        super::create_disks(qemu, &image, &files)?;
        let state = state_for(arch, version);
        std::fs::write(scratch.join("vm.json"), serde_json::to_vec_pretty(&state)?)?;
        Ok(state)
    })();
    let state = match built {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&scratch);
            return Err(e);
        }
    };
    std::fs::rename(&scratch, &final_dir).with_context(|| {
        let _ = std::fs::remove_dir_all(&scratch);
        format!("creating {}", final_dir.display())
    })?;
    Ok(Vm {
        dir: final_dir,
        state,
    })
}

/// Why a QEMU without the rutabaga GPU cannot run the Android image, and what to do.
fn missing_gpu_device(os: Os, qemu: &std::path::Path) -> String {
    let device = launch::GPU_DEVICE;
    match os {
        Os::Linux => format!(
            "{} has no {device} (rutabaga with gfxstream), which the Android image's graphics \
             need. vmmbox's own QEMU bundle (revision 4 and later) has it: run `vmmbox setup`, \
             and do not set VMMBOX_QEMU=system",
            qemu.display()
        ),
        _ => format!(
            "{} has no {device} (rutabaga with gfxstream), which the Android image's graphics \
             need, and vmmbox's own QEMU bundle for {} does not have it: its OpenGL ES side \
             needs EGL and GLES libraries built from ANGLE, which the bundle recipe does not \
             build (see packaging/qemu/gfx.sh). A QEMU built with rutabaga and those \
             libraries next to it works (VMMBOX_QEMU_ARCHIVE)",
            qemu.display(),
            os.name()
        ),
    }
}

/// Make sure the Android VM is running, creating and booting it if need be.
/// `Some(elapsed)` if this call booted it.
pub fn ensure_running(paths: &Paths, platform: Platform) -> Result<(Vm, Option<Duration>)> {
    super::check_host(platform)?;
    let existing = match vm::load(paths, NAME)? {
        Some(mut vm) => {
            if stop::wait_for_stop(&vm.dir, NAME, &stop::Timing::STANDARD)?
                && let Some(fresh) = vm::load(paths, NAME)?
            {
                vm = fresh;
            }
            if vm.running_pid().is_some() {
                return Ok((vm, None));
            }
            stop::clear_leftovers(paths, &mut vm)?;
            Some(vm)
        }
        None => None,
    };

    platform.check_accel()?;
    let adb = Adb::locate()?;
    let render = Render::from_env()?;
    let qemu = prepare_qemu(paths, platform)?;
    qemu.require_accel(platform.accel())?;
    if !qemu.has_device(launch::GPU_DEVICE) {
        bail!("{}", missing_gpu_device(platform.os, &qemu.system));
    }
    if render == Render::Software
        && let Some(dir) = qemu.system.parent()
        && !launch::swiftshader_icd(dir).is_file()
    {
        bail!(
            "{} has no SwiftShader ({} is missing), the software Vulkan driver; use vmmbox's \
             own QEMU bundle, or set VMMBOX_ANDROID_RENDER=host to render with this host's GPU \
             drivers",
            qemu.system.display(),
            launch::swiftshader_icd(dir).display()
        );
    }

    let image_dir = super::image_dir(paths, platform.arch);
    let version = super::API_LEVEL;
    if ImageFiles::new(&image_dir).missing().is_some() {
        bail!(
            "the Android {version} image is not pulled: run `vmmbox pull android` (it asks you to \
             accept Google's licence once)"
        );
    }
    let mut vm = match existing {
        Some(vm) => vm,
        None => {
            eprintln!("Creating the Android VM from android:{version}...");
            create(paths, &qemu, platform.arch, version)?
        }
    };
    let elapsed = boot(paths, platform, &qemu, &adb, render, &mut vm)?;
    Ok((vm, Some(elapsed)))
}

fn boot(
    paths: &Paths,
    platform: Platform,
    qemu: &Qemu,
    adb: &Adb,
    render: Render,
    vm: &mut Vm,
) -> Result<Duration> {
    let compute = resources::compute();
    let (cpus, memory) = super::size_guest(compute.cpus, compute.memory_bytes)?;
    let image = ImageFiles::new(&super::image_dir(paths, platform.arch));
    let files = VmFiles::new(paths, NAME);
    let adb_port = free_port()?;
    let serial = adb::serial(adb_port);
    let endpoint = Endpoint::for_vm(paths, NAME)?;
    endpoint.cleanup();

    let ramdisk = std::fs::read(&image.ramdisk)
        .with_context(|| format!("reading {}", image.ramdisk.display()))?;
    let params = initrd::params(&initrd::Params {
        arch: platform.arch,
        serial: &super::serial_number(NAME),
        adb_pubkey: &adb.public_key()?,
        gles_version: GLES_3_1,
    });
    std::fs::write(files.initrd(), initrd::build(&ramdisk, &params))
        .with_context(|| format!("writing {}", files.initrd().display()))?;

    let console_socket = vm.dir.join("console.sock");
    let _ = std::fs::remove_file(&console_socket);
    let (console_log, logcat) = (files.console_log(), files.logcat());
    let (system, metadata, data, initrd_path) = (
        files.system(),
        files.metadata(),
        files.data(),
        files.initrd(),
    );
    let args = launch::build_args(&Launch {
        name: NAME,
        platform,
        cpus,
        memory_mib: memory >> 20,
        kernel: &image.kernel,
        initrd: &initrd_path,
        system: &system,
        metadata: &metadata,
        data: &data,
        adb_port,
        console_log: &console_log,
        logcat_log: &logcat,
        console_socket: &console_socket,
        shell_log: &files.shell_log(),
        qmp: &endpoint,
        whpx_profile: WhpxProfile::Legacy,
    })?;
    let _ = std::fs::write(vm.dir.join("qemu-args.txt"), args.join(" ") + "\n");
    let env = launch::render_env(
        render,
        &launch::Host {
            os: platform.os,
            has_display: std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
                || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()),
            is_set: &|k| std::env::var_os(k).is_some(),
            mesa_egl_vendor: launch::find_mesa_egl_vendor(),
        },
    );

    let first_boot = !vm.state.booted_before;
    let started = Instant::now();
    eprintln!(
        "Starting Android: {cpus} CPUs, {} memory, {} accelerated, {} rendering",
        format_bytes(memory),
        platform.accel().name().to_uppercase(),
        match render {
            Render::Software => "software",
            Render::Host => "host GPU",
        }
    );
    let mut child = qemu::spawn_with_env(qemu, &args, &vm.dir, &vm.qemu_log(), &env)?;
    vm.state.pid = Some(child.id());
    vm.state.adb_port = adb_port;
    vm.state.started_at = Some(now_secs());
    vm.state.cpus = cpus;
    vm.state.memory_bytes = memory;
    vm.save()?;

    let fail = |vm: &mut Vm, endpoint: &Endpoint, msg: String| -> anyhow::Error {
        crate::proc::terminate_qemu(vm.state.pid.unwrap_or(0));
        endpoint.cleanup();
        let _ = vm.mark_stopped();
        anyhow::anyhow!(msg)
    };

    let mut console = match Console::connect(&console_socket, Duration::from_secs(20)) {
        Ok(c) => c,
        Err(e) => {
            let log = early_exit_report(vm, &mut child, render);
            return Err(fail(vm, &endpoint, format!("{e:#}{log}")));
        }
    };
    eprintln!(
        "Waiting for Android to boot{}...",
        if first_boot {
            " (the first boot takes a few minutes)"
        } else {
            ""
        }
    );
    if let Err(e) = console.provision() {
        let log = early_exit_report(vm, &mut child, render);
        return Err(fail(vm, &endpoint, format!("{e:#}{log}")));
    }

    let limit = if first_boot {
        FIRST_BOOT_LIMIT
    } else {
        BOOT_LIMIT
    };
    let mut polls = 0u32;
    let mut said = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            let log = early_exit_report(vm, &mut child, render);
            let _ = vm.mark_stopped();
            bail!("QEMU exited while Android was booting{log}");
        }
        polls += 1;
        if polls.is_multiple_of(10)
            && let Some(panic) = guest_panic(&console_log)
        {
            return Err(fail(
                vm,
                &endpoint,
                format!(
                    "the guest kernel panicked during boot ({panic}); see {}",
                    console_log.display()
                ),
            ));
        }
        if adb.connect(&serial)
            && adb.getprop(&serial, "sys.boot_completed").as_deref() == Some("1")
        {
            break;
        }
        // The framework removes the routing rule adb's replies need.
        if polls.is_multiple_of(3)
            && let Err(e) = console.reapply_network()
        {
            eprintln!("warning: could not restore the guest's network ({e:#})");
        }
        if started.elapsed() > limit {
            return Err(fail(
                vm,
                &endpoint,
                format!(
                    "Android did not finish booting within {} s (sys.boot_completed was never 1); \
                     see {} and {}",
                    limit.as_secs(),
                    logcat.display(),
                    console_log.display()
                ),
            ));
        }
        if said.elapsed() > Duration::from_secs(60) {
            eprintln!("  still booting ({} s)...", started.elapsed().as_secs());
            said = Instant::now();
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    vm.state.booted_before = true;
    vm.save()?;
    let booted = started.elapsed();
    warn_without_network(adb, &serial);
    Ok(booted)
}

/// Warn if the console's bind mounts lost the race with `system_server`: no network.
fn warn_without_network(adb: &Adb, serial: &str) {
    for _ in 0..6 {
        if !adb.has_no_default_network(serial) {
            return;
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    eprintln!(
        "warning: Android has no default network, so apps cannot reach the internet; \
         `vmmbox stop android` and `vmmbox run android` again to retry"
    );
}

/// OpenGL ES 3.1, as the emulator encodes `androidboot.opengles.version`.
const GLES_3_1: u32 = 196_609;

/// QEMU's log tail for an error, and what the host must provide if the GPU did not start.
fn early_exit_report(vm: &Vm, child: &mut std::process::Child, render: Render) -> String {
    let _ = child.try_wait();
    let log = tail_lines(&vm.qemu_log(), 12);
    let mut out = String::new();
    if !log.trim().is_empty() {
        out.push_str(&format!(
            "\nQEMU's log ({}):\n{log}",
            vm.qemu_log().display()
        ));
    }
    if RENDERER_FAILURES.iter().any(|f| log.contains(f)) {
        out.push_str(&format!("\n{}", renderer_help(render)));
    }
    out
}

/// Ask the guest to power off: adb's `reboot -p`.
pub fn request_shutdown(vm: &Vm, limit: Duration) -> Result<()> {
    let adb = Adb::locate()?;
    let serial = adb::serial(vm.state.adb_port);
    adb.connect(&serial);
    adb.power_off(&serial, limit)
}

/// `vmmbox run android [command]`.
pub fn run(paths: &Paths, platform: Platform, command: &[String]) -> Result<i32> {
    let (vm, booted) = ensure_running(paths, platform)?;
    let adb = Adb::locate()?;
    let serial = adb::serial(vm.state.adb_port);
    if !adb.connect(&serial)
        && let Ok(mut console) =
            Console::connect(&vm.dir.join("console.sock"), Duration::from_secs(5))
        && console.reapply_network().is_ok()
    {
        adb.disconnect(&serial);
    }
    if !adb.connect(&serial) {
        bail!(
            "Android is running but adb cannot reach it at {serial}; see {}",
            vm.console_log().display()
        );
    }
    if command.is_empty() {
        print_summary(&vm, booted);
        return Ok(0);
    }
    adb.shell_passthrough(&serial, command)
}

fn print_summary(vm: &Vm, booted: Option<Duration>) {
    let serial = adb::serial(vm.state.adb_port);
    match booted {
        Some(t) => println!(
            "Android {} ({}) booted in {} s",
            vm.state.version,
            vm.state.arch,
            t.as_secs()
        ),
        None => println!(
            "Android {} ({}) is running",
            vm.state.version, vm.state.arch
        ),
    }
    println!("  adb:    {serial}   (adb connect {serial}; adb -s {serial} shell)");
    println!("  screen: adb -s {serial} exec-out screencap -p > screen.png");
    println!("  logs:   {}", vm.dir.display());
    println!(
        "Run `vmmbox run android <command>` for a shell command, `vmmbox stop android` to power it off."
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn a_linux_host_without_rutabaga_is_told_to_use_vmmboxs_bundle() {
        let m = missing_gpu_device(Os::Linux, Path::new("/usr/bin/qemu-system-x86_64"));
        assert!(
            m.contains("virtio-gpu-rutabaga-pci") && m.contains("vmmbox setup"),
            "{m}"
        );
        assert!(m.contains("/usr/bin/qemu-system-x86_64"), "{m}");
    }

    #[test]
    fn a_mac_without_rutabaga_is_told_why_the_bundle_has_none() {
        let m = missing_gpu_device(Os::Mac, Path::new("/m/bin/qemu-system-aarch64"));
        assert!(m.contains("ANGLE") && m.contains("macOS"), "{m}");
        assert!(!m.contains("vmmbox setup"), "{m}");
    }

    #[test]
    fn the_renderer_help_names_what_each_mode_needs() {
        assert!(renderer_help(Render::Software).contains("libEGL"));
        assert!(renderer_help(Render::Software).contains("No GPU, display or window system"));
        assert!(renderer_help(Render::Host).contains("VMMBOX_ANDROID_RENDER=host"));
    }

    #[test]
    fn a_new_android_vm_has_no_ssh_no_home_share_and_the_shell_user() {
        let s = state_for(Arch::Aarch64, "36.1");
        assert_eq!(
            (s.name.as_str(), s.distro.as_str(), s.arch.as_str()),
            ("android", "android", "aarch64")
        );
        assert_eq!((s.ssh_port, s.adb_port, s.home_shared), (0, 0, false));
        assert_eq!(
            (s.user.as_str(), s.uid, s.disk_bytes),
            ("shell", 2000, 8 << 30)
        );
        assert!(!s.booted_before && s.pid.is_none());
    }

    #[test]
    fn the_renderer_failures_are_the_ones_qemu_prints() {
        let printed = "qemu-system-x86_64: [egl_os_api_egl.cpp(173)] EglOsEglDispatcher: Could not \
            open EGL library libEGL.so [libEGL.so: cannot open shared object file]\n\
            qemu-system-x86_64: [egl_os_api_egl.cpp(251)] EglOsGlLibrary: Could not open GL \
            library libGLESv2.so [libGLESv2.so: cannot open shared object file]\n\
            qemu: [virtio_gpu_gfxstream_renderer.cpp(236)] Failed to initialize renderer.\n\
            Failed to init rutabaga: ...";
        for f in RENDERER_FAILURES {
            assert!(printed.contains(f), "{f}");
        }
    }
}
