#!/usr/bin/env bash
# Install what build.sh needs on Debian or Ubuntu (run as root, e.g. in the
# ubuntu:22.04 container the Linux bundles are built in).
#
#   packaging/qemu/deps-linux.sh
#
# bundle-linux.sh copies the libraries these -dev packages provide into the
# bundle, so what is bundled is what was linked. libfdt: aarch64 guests only.
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
	binutils build-essential ca-certificates curl file git ninja-build patchelf pkg-config \
	python3 python3-pip python3-tomli python3-venv xz-utils \
	libfdt-dev libglib2.0-dev libpixman-1-dev libpulse-dev libslirp-dev libzstd-dev
