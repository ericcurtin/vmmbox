#!/usr/bin/env bash
# Install what build.sh needs on Debian or Ubuntu (run as root, e.g. in the
# ubuntu:22.04 container the Linux bundles are built in).
#
#   packaging/qemu/deps-linux.sh
#
# bundle-linux.sh copies the libraries these -dev packages provide into the
# bundle, so what is bundled is what was linked. libfdt: aarch64 guests only.
# The rest is for gfx.sh: gfxstream's headers, clang and CMake for SwiftShader,
# Rust for rutabaga_gfx, and a Meson newer than 22.04's.
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
	binutils build-essential ca-certificates curl file git ninja-build patchelf pkg-config \
	python3 python3-pip python3-tomli python3-venv xz-utils \
	libfdt-dev libglib2.0-dev libpixman-1-dev libpulse-dev libslirp-dev libzstd-dev \
	clang libdrm-dev libegl-dev libgl-dev libgles-dev libglm-dev libstb-dev libvulkan-dev libx11-dev libxcb1-dev \
	python3-mako python3-yaml
pip3 install --quiet --break-system-packages meson==1.5.2 cmake==3.31.6 2>/dev/null || pip3 install --quiet meson==1.5.2 cmake==3.31.6
if ! command -v cargo >/dev/null 2>&1 && [ ! -x "$HOME/.cargo/bin/cargo" ]; then
	curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.88.0
fi
git config --global --add safe.directory '*'
