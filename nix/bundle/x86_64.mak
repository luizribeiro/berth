# The devices that berth asks for. `just conformance qemu` fails when one is missing, and the check
# `qemu-parts` when there is one more. Names are in the files Kconfig of QEMU.
#
# What is planned needs:
#   passing devices through     VFIO_PCI, IOMMUFD
#   TPM                         TPM_CRB, TPM_EMULATOR, and --enable-tpm in qemu.nix
#   screen over VNC             VIRTIO_VGA, VIRTIO_INPUT, and --enable-vnc, --enable-pixman and pixman
#                               in qemu.nix, and the directory share/qemu/keymaps
#   Windows                     HYPERV, and VGA_PCI, USB_XHCI_PCI and USB_HID for its installer
#   snapshots of running VMs    VHOST_VSOCK, and --enable-vhost-kernel in qemu.nix, because QEMU can
#   and live migration          neither save nor move a VM with VHOST_USER_VSOCK
CONFIG_PCIE_PORT=y
CONFIG_PVPANIC_PCI=y
CONFIG_Q35=y
CONFIG_VHOST_USER_VSOCK=y
CONFIG_VIRTIO_BLK=y
CONFIG_VIRTIO_NET=y
CONFIG_VIRTIO_PCI=y
CONFIG_VIRTIO_RNG=y
