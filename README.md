# vmmbox

Accelerated Linux VMs (Ubuntu, Debian, Fedora, AgenticLinux) on QEMU, with your user and `$HOME`.

```
brew install ericcurtin/tap/vmmbox                                   # macOS, Linux
scoop bucket add vmmbox https://github.com/ericcurtin/scoop-bucket   # Windows
scoop install vmmbox
```

Supported hosts: macOS on Apple silicon, Linux and Windows on x86_64 or aarch64.
On Windows, x86_64 guests start with the `legacy` WHPX profile (`-cpu max`). If QEMU exits with "WHPX: Unexpected VP exit code", vmmbox retries once with `compat` (Haswell, WHPX's interrupt controller) and remembers the profile that reached SSH. `VMMBOX_WHPX_PROFILE=legacy|compat|auto` forces one or restores this.

```
vmmbox run ubuntu bash    # pulls, creates and starts the VM as needed
                          # (or ubuntu:24.04, fedora:44)
vmmbox run fedora         # no command: just start the VM
vmmbox run agenticlinux   # a bootc OS (or agenticlinux:kde)
vmmbox ls                 # also: ps, images, pull, stop, rm, rmi
vmmbox ls --json          # (or ps --json) one JSON array, for scripts
```

In the JSON, an unknown value is `null`: `cpus` and `memory_bytes` before the
first start, `disk_used_bytes` when the disk file cannot be read.

AgenticLinux boots as a small cloud image and stages the full OS in the
background (`journalctl -fu agenticlinux-stage` in the VM). Once `bootc status`
shows it staged, `vmmbox stop agenticlinux` and run it again.

## QEMU

vmmbox ships unmodified upstream QEMU, one version on every bundled platform (`packaging/qemu/VERSION`), built by CI from the release tarball. It downloads the bundle for your machine on first use (or `vmmbox setup`), checks it against a SHA-256 pinned in the binary, and installs it under its data directory only.

| Host | QEMU |
| --- | --- |
| macOS, Apple silicon (macOS 15 or newer) | `aarch64-apple-darwin` bundle |
| Linux x86_64, aarch64 (glibc 2.35 or newer; no GPU passthrough; with rutabaga and gfxstream for `android`) | `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` bundle |
| Windows x86_64 (Windows 10 or newer) | `x86_64-pc-windows-msvc` bundle |
| Windows arm64 (QEMU does not build with MSYS2's CLANGARM64 toolchain), Alpine, glibc older than 2.35, macOS older than 15 | the system's QEMU |

The recipe is at revision 4 (`qemu-11.0.5-r4`, which adds rutabaga_gfx, gfxstream and SwiftShader to the Linux bundles for `android`). Until that release is published and `src/qemu_pins.rs` pins it, vmmbox has no pinned bundle and uses the system QEMU, which cannot run `android`.

```
VMMBOX_QEMU=system                 # never use vmmbox's QEMU
VMMBOX_QEMU_ARCHIVE=/path/vmmbox-qemu-<version>-r<rev>-<target>.tar.xz
```

`VMMBOX_QEMU_ARCHIVE` installs a local bundle (try one from `packaging/qemu/build.sh <target>`) with no pin check, warns each time, and fails rather than fall back. Setting both is an error.

To bump QEMU: edit `packaging/qemu/VERSION` and `qemu-tarballs.sha256`, push the tag `qemu-<version>-r<rev>`, run `packaging/qemu/pin.sh`, commit `src/qemu_pins.rs`. A recipe-only change bumps `BUNDLE_REV`. The shared version is 11.0.5; 11.1.x breaks virtio-fs on macOS (see `VERSION`), so re-check that before pinning newer. The tag for the current recipe is `qemu-11.0.5-r4`, not yet published.

## Android

```
vmmbox pull android --accept-license   # Google's SDK system image, once
vmmbox run android                     # boots it and prints the adb endpoint
vmmbox run android pm list packages    # a command: runs through `adb shell`
vmmbox ps --json                       # "adb_host" and "adb_port" of the running guest
vmmbox stop android                    # also: ls, images, rm, rmi
```

`android` is Google's `system-images;android-36.1;google_apis;<abi>` image (revision 4), unmodified, run on QEMU with KVM, with no TCG fallback. It boots to a usable Android (`sys.boot_completed`, a launcher you can screenshot, `adb install`, `adb shell input`, `adb push`) on **Linux x86_64 and aarch64** with vmmbox's QEMU bundle. On **macOS** Apple silicon the same code boots it under HVF when the QEMU has rutabaga and gfxstream and the EGL and OpenGL ES libraries gfxstream loads beside it; vmmbox's macOS bundle does not have them (they would have to be built from ANGLE), so there `vmmbox run android` stops with a message saying so. On **Windows** it is not supported: `vmmbox run android` says so.

- **Licence.** The image is under Google's SDK terms. `vmmbox pull android` writes the text to `<data>/licenses/<id>.txt`, prints where to read it, and stops until you pass `--accept-license` once; it is never accepted for you, and it asks again if the terms change. The download is checked against the SHA-1 Google's index publishes.
- **adb.** Install Android's platform-tools; vmmbox needs `adb` on `PATH` (or `ADB=/path/adb`, or `$ANDROID_HOME/platform-tools`). The guest trusts your adb key (`~/.android/adbkey.pub`, made with `adb keygen` if you have none). The endpoint is `127.0.0.1:<port>`, a forward to the guest's adbd; `vmmbox run android` prints it and `ps --json` reports it as `adb_host`/`adb_port` (`ssh_port` is null: there is no SSH).
- **Size.** Up to 4 vCPUs and 4 GiB (at least 2 GiB), and an 8 GiB sparse `/data`. The image is 4.4 GB; the VM's `system`/`metadata` disks are qcow2 overlays on it, so `vmmbox rmi android` refuses while the VM exists. The first boot decompresses about 2 GB of APEXes and takes several minutes; a boot that does not finish in 20 minutes (8 later) is an error that names the logs in the VM directory.
- **No windows.** `--gui`, `--no-gui` and `--x11` are rejected.
- **Graphics.** The image only knows Google's gfxstream, which renders on the host. vmmbox's QEMU bundle (revision 4 and later) is built with rutabaga_gfx and gfxstream (`virtio-gpu-rutabaga`) and carries SwiftShader, a software Vulkan driver, and the Vulkan loader. The OpenGL ES side uses the host's `libEGL.so.1` and `libGLESv2.so.2` (Mesa: `libegl1 libgles2` on Debian and Ubuntu, `mesa-libEGL mesa-libGLES` on Fedora). **No GPU, display or window system is needed**: on a headless host vmmbox selects Mesa's surfaceless EGL and its software rasteriser. Without libEGL/libGLESv2 the renderer does not start and `vmmbox run android` says what to install. `VMMBOX_ANDROID_RENDER=host` uses the host's own GPU drivers instead (proprietary drivers have crashed gfxstream; the default does not depend on the GPU).
- **Network.** The guest has QEMU's user-mode (slirp) network on `eth0` and Android's own connectivity service manages it: `dumpsys connectivity` shows an active default network (Ethernet, validated against Google's connectivity check when the host has internet), and apps get outbound IPv4 TCP and UDP to the internet, DNS from QEMU's resolver at `10.0.2.3`, and the host at `10.0.2.2` (a server listening on the host's loopback is `10.0.2.2:<port>` in the guest). Nothing reaches the guest from outside except the one adb forward on `127.0.0.1`. There is no IPv6 to the internet, no Wi-Fi (`wlan0` has no carrier: Google's emulator provides the access point on the host, upstream QEMU does not) and no cellular (no modem simulator). Android still stops an app that is not running, or is cached, from using the network (its background firewall); that is Android's policy, not a missing network.
- **What vmmbox does to the running guest.** The image is built for Google's emulator, which supplies goldfish pipes and a network behind Android's connectivity service. Upstream QEMU has neither, so after each boot vmmbox types a few commands into the guest's own shell (virtio-console `hvc0`). For the network: the image ships the Ethernet service switched off (no `android.hardware.ethernet` feature) and, for the emulator, an overlay that makes `eth0` a *restricted* network that no app may use, so vmmbox bind-mounts over the vendor's feature file a copy with that feature added and over the overlay an empty file, before the framework starts; Android then runs DHCP on `eth0` against QEMU and makes it the default network. It also gives `eth0` the user-mode network's address plus a routing rule so that adb answers while the framework starts. For sensors: it bind-mounts an empty `hals.conf` over the sensors HAL's, so the framework does not wait for ever for a sensors service (the guest then has no sensors). Nothing on the image is changed.

## Power off

`vmmbox stop` ends within 30 seconds on every platform:

1. The guest is asked to power off (ACPI power button through QEMU's monitor, or over SSH on Windows) and gets 15 seconds.
2. Otherwise QEMU is stopped by force: monitor `quit`, SIGTERM (3 s), SIGKILL (TerminateProcess on Windows). The virtio-fs server, sockets and the pid in `vm.json` are cleaned up.
3. It says so: `VM did not power off in 15 s, stopped it forcibly` on stderr. Unflushed guest disk writes are lost, and so are shared-home writes the guest had not yet flushed, but files already written to the shared home stay.

For `android` the guest is asked over adb (`reboot -p`), and `stop` returns only once the QEMU process has gone, which can take a while more as the kernel releases the guest's memory. After 120 seconds `stop` warns on stderr that QEMU is still releasing it, cleans up and succeeds.

A second `vmmbox stop` of the same VM waits for the first. The limits are at the top of `src/stop.rs`.

Apache-2.0, see [LICENSE](LICENSE).
