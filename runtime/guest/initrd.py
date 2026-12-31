"""Build the guest's initramfs: busybox, the C library it needs, the boot scripts and kernel modules.

Written uncompressed. The guest kernel would unpack a compressed one under emulation, and the vendor
initramfs carries some 20 MB of drivers and tools that this machine never uses.
"""
import gzip
import pathlib
import subprocess
import sys

here = pathlib.Path(__file__).resolve().parent
vendor, output, modloop = sys.argv[1:4]
# In load order: guest-init inserts them one by one.
MODULES = ["drivers/virtio/virtio_mmio", "drivers/block/virtio_blk", "net/core/failover", "drivers/net/net_failover",
           "drivers/net/virtio_net", "crypto/crc32c_generic", "lib/crc16", "fs/mbcache", "fs/jbd2/jbd2", "fs/ext4/ext4",
           "fs/netfs/netfs", "net/9p/9pnet", "net/9p/9pnet_virtio", "fs/9p/9p",
           # Loaded for one read of the launch key, then removed.
           "drivers/firmware/qemu_fw_cfg"]
OPTIONAL_MODULES = ["drivers/char/hw_random/rng-core", "drivers/char/hw_random/virtio-rng", "drivers/virtio/virtio_balloon"]
BUSYBOX = ["bin/busybox", "lib/ld-musl-aarch64.so.1"]


def vendor_files(names):
    """The named regular files from the vendor's newc archive."""
    data = gzip.decompress(pathlib.Path(vendor).read_bytes())
    found, offset = {}, 0
    while True:
        if data[offset:offset + 6] != b"070701":
            raise ValueError("Unexpected initramfs format")
        fields = [int(data[offset + 6 + i * 8:offset + 14 + i * 8], 16) for i in range(13)]
        size, name_size = fields[6], fields[11]
        name = data[offset + 110:offset + 110 + name_size - 1].decode()
        start = (offset + 110 + name_size + 3) & ~3
        if name == "TRAILER!!!":
            break
        if name in names:
            found[name] = data[start:start + size]
        offset = (start + size + 3) & ~3
    missing = set(names) - set(found)
    if missing:
        raise ValueError(f"Vendor initramfs lacks {sorted(missing)}")
    return found


DIRECTORY, FILE, LINK = 0o040755, 0o100755, 0o120777
members = [(name, DIRECTORY, b"") for name in ["bin", "lib", "dev", "proc", "sys", "newroot"]]
members += [(name, FILE, data) for name, data in vendor_files(BUSYBOX).items()]
members.append(("bin/sh", LINK, b"busybox"))
# busybox's switch_root refuses to leave a root that has no /init.
members += [("init", FILE, b"#!/bin/sh\nexec /dsh-init\n"), ("dsh-init", FILE, (here / "guest-init").read_bytes()),
            ("dsh-start", FILE, (here / "guest-shell-start").read_bytes())]
for module in MODULES:
    path = f"modules/6.12.115-0-virt/kernel/{module}.ko"
    members.append((module.split("/")[-1] + ".ko", FILE, subprocess.check_output(["unsquashfs", "-cat", modloop, path])))
for module in OPTIONAL_MODULES:
    path = f"modules/6.12.115-0-virt/kernel/{module}.ko"
    res = subprocess.run(["unsquashfs", "-cat", modloop, path], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    if res.returncode == 0 and res.stdout:
        members.append((module.split("/")[-1] + ".ko", FILE, res.stdout))
members.append(("TRAILER!!!", 0, b""))

archive = bytearray()
for ino, (name, mode, data) in enumerate(members, start=1):
    fields = [ino, mode, 0, 0, 2 if mode == DIRECTORY else 1, 0, len(data), 0, 0, 0, 0, len(name) + 1, 0]
    archive.extend(("070701" + "".join(f"{v:08x}" for v in fields) + name + "\0").encode())
    archive.extend(bytes(-len(archive) % 4))
    archive.extend(data)
    archive.extend(bytes(-len(archive) % 4))
pathlib.Path(output).write_bytes(archive)
