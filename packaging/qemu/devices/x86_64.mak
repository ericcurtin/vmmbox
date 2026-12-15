# Devices of the x86_64 system emulator: only what vmmbox starts (src/qemu.rs).
# build.sh uses this with --without-default-devices, so a device that is not
# here or selected by something here is not built. check-devices.sh checks the
# result against what src/qemu.rs asks for.
#
# The board: q35, which selects its chipset, ACPI, SMBIOS, serial port and
# firmware plumbing (the BIOS, linuxboot_dma.bin).
CONFIG_Q35=y

# virtio-blk-pci, virtio-net-pci, virtio-rng-pci, virtio-sound-pci
CONFIG_VIRTIO_PCI=y
CONFIG_VIRTIO_BLK=y
CONFIG_VIRTIO_NET=y
CONFIG_VIRTIO_RNG=y
CONFIG_VIRTIO_SND=y

# QEMU's ACPI tables for these boards call into the CXL code, which Kconfig
# builds by default but not with --without-default-devices. CXL needs the
# others here, or the link or start fails.
CONFIG_PXB=y
CONFIG_PCIE_PORT=y
CONFIG_CXL=y
CONFIG_CXL_MEM_DEVICE=y
