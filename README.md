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
vmmbox run agenticlinux:desktop   # a small headless variant, for fast starts
vmmbox ls                 # also: ps, images, pull, stop, rm, rmi
vmmbox ls --json          # (or ps --json) one JSON array, for scripts
```

In the JSON, an unknown value is `null`: `cpus` and `memory_bytes` before the
first start, `disk_used_bytes` when the disk file cannot be read.

AgenticLinux boots as a small cloud image and stages the full OS in the
background (`journalctl -fu agenticlinux-stage` in the VM). Once `bootc status`
shows it staged, `vmmbox stop agenticlinux` and run it again.

AgenticLinux variants: `base`, `desktop`, `kde`, `gnome`, `sway`, `cosmic`, `xfce`, `budgie`,
`fedora44-<variant>` (base, kde, gnome, sway, cosmic, xfce, budgie) and `centos-<variant>` (base, kde, gnome).
Each is a cloud-init qcow2 in the AgenticLinux releases, `agenticlinux-<variant>-<arch>.qcow2` with a
`.sha256` beside it.

## Overlay disks

A VM's disk is a thin qcow2 overlay with the pulled image as its read-only backing file, so creating a
VM takes milliseconds whatever the image's size, and the VM's disk file holds only what the guest wrote.
The overlay has the virtual size a copy would have had (the guest grows its filesystem at first boot),
and `ls` and `ps` show the overlay's own size.

* The image cannot be removed (`vmmbox rmi`) or replaced by a newer pull while its VM exists; both say
  which VM to remove first. `vmmbox rm` removes the VM and never touches the image.
* Where an overlay cannot be made (an image that is not qcow2, or a QEMU that cannot read the backing
  file) the disk is a full copy of the image, as before, and the image can be removed freely.
* VMs made before this keep their own copy of the image.

`VMMBOX_TIMING=1` prints one line per phase on stderr with the milliseconds since the command began
(ensure image, resolve qemu, create VM, start virtiofs, spawn qemu, QMP up, ssh port open, ssh command ok).
Without it nothing is measured or printed.

While a guest boots, vmmbox looks at the forwarded SSH port every few milliseconds, so it logs in as soon as
the guest's sshd greets, and its other waits are short. New VMs are seeded so that sshd 9.8 or newer does not
count those looks as misbehaviour of the host's address (`PerSourcePenaltyExemptList 10.0.2.2`, written only
where the guest's OpenSSH has that option); a VM made before this may be refused for a few seconds
after a slow boot instead.

After the login, vmmbox waits for cloud-init (`cloud-init status --wait`) and checks the shared home, in the
same login. An image that switches cloud-init off once its first boot has been seeded (it creates cloud-init's
documented `/etc/cloud/cloud-init.disabled`; the AgenticDesktop image does) is not waited for: on every later
boot of such a VM the login that proves ssh works also checks the home, one login in all. A guest without the marker
is waited for as before. The seed of a VM is written once, when it is created, so a VM never boots with a seed that
differs from the one it was first booted with.

The QEMU bundle and the image are downloaded at the same time on first use, each with its own progress line.

## QEMU

vmmbox ships unmodified upstream QEMU, one version on every bundled platform (`packaging/qemu/VERSION`), built by CI from the release tarball. It downloads the bundle for your machine on first use (or `vmmbox setup`), checks it against a SHA-256 pinned in the binary, and installs it under its data directory only.

| Host | QEMU |
| --- | --- |
| macOS, Apple silicon (macOS 15 or newer) | `aarch64-apple-darwin` bundle |
| Linux x86_64, aarch64 (glibc 2.35 or newer; no GPU passthrough) | `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` bundle |
| Windows x86_64 (Windows 10 or newer) | `x86_64-pc-windows-msvc` bundle |
| Windows arm64 (QEMU does not build with MSYS2's CLANGARM64 toolchain), Alpine, glibc older than 2.35, macOS older than 15 | the system's QEMU |

The bundles are pinned to the `qemu-11.0.5-r3` release.

```
VMMBOX_QEMU=system                 # never use vmmbox's QEMU
VMMBOX_QEMU_ARCHIVE=/path/vmmbox-qemu-<version>-r<rev>-<target>.tar.xz
```

`VMMBOX_QEMU_ARCHIVE` installs a local bundle (try one from `packaging/qemu/build.sh <target>`) with no pin check, warns each time, and fails rather than fall back. Setting both is an error.

To bump QEMU: edit `packaging/qemu/VERSION` and `qemu-tarballs.sha256`, push the tag `qemu-<version>-r<rev>`, run `packaging/qemu/pin.sh`, commit `src/qemu_pins.rs`. A recipe-only change bumps `BUNDLE_REV`. The shared version is 11.0.5; 11.1.x breaks virtio-fs on macOS (see `VERSION`), so re-check that before pinning newer. The next free tag is `qemu-11.0.5-r4`.

## Power off

`vmmbox stop` ends within 30 seconds on every platform:

1. The guest is asked to power off (ACPI power button through QEMU's monitor, or over SSH on Windows) and gets 15 seconds.
2. Otherwise QEMU is stopped by force: monitor `quit`, SIGTERM (3 s), SIGKILL (TerminateProcess on Windows). The virtio-fs server, sockets and the pid in `vm.json` are cleaned up.
3. It says so: `VM did not power off in 15 s, stopped it forcibly` on stderr. Unflushed guest disk writes are lost, and so are shared-home writes the guest had not yet flushed, but files already written to the shared home stay.

A second `vmmbox stop` of the same VM waits for the first. The limits are at the top of `src/stop.rs`.

Apache-2.0, see [LICENSE](LICENSE).
