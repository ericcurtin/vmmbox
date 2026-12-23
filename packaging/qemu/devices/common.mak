# Devices of both architectures: what vmmbox starts (src/qemu.rs, src/android/).
# build.sh passes the list with --without-default-devices, so a device that is
# not here or selected by something here is not built. check-devices.sh checks
# the build against what src/ asks for.

# virtio-blk-pci, virtio-net-pci, virtio-rng-pci, virtio-sound-pci
CONFIG_VIRTIO_PCI=y
CONFIG_VIRTIO_BLK=y
CONFIG_VIRTIO_NET=y
CONFIG_VIRTIO_RNG=y
CONFIG_VIRTIO_SND=y

# Android guest: virtio-serial and virtconsole, virtio-keyboard-pci and, where
# rutabaga is built, virtio-gpu-rutabaga-pci.
CONFIG_VIRTIO_SERIAL=y
CONFIG_VIRTIO_INPUT=y
CONFIG_VIRTIO_GPU=y

# QEMU's ACPI tables call into the CXL code, which --without-default-devices
# leaves out; CXL needs the rest of these.
CONFIG_PXB=y
CONFIG_PCIE_PORT=y
CONFIG_CXL=y
CONFIG_CXL_MEM_DEVICE=y
