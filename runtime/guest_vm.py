"""Build-time boots of the guest: filling a disk from an archive, and warming the tool volume's caches."""
import subprocess
from threading import Timer


def boot(guest, flag, drives, done, seconds, network=False):
    """Boots the shipped kernel and initrd with `flag` on the command line and waits for the `done` line."""
    args = ["qemu-system-aarch64", "-nodefaults", "-machine", "virt", "-cpu", "cortex-a72",
            "-accel", "tcg,thread=single,tb-size=192", "-m", "384", "-display", "none",
            "-monitor", "none", "-serial", "stdio", "-kernel", guest / "vmlinuz-virt",
            "-initrd", guest / "shell-initrd", "-append", f"console=ttyAMA0 rdinit=/dsh-init {flag}"]
    for serial, options in drives.items():
        args += ["-drive", f"if=none,id={serial},{options}", "-device", f"virtio-blk-device,drive={serial},serial={serial}"]
    if network:
        args += ["-netdev", "user,id=n,restrict=on", "-device", "virtio-net-device,netdev=n"]
    seen = []
    with subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE) as proc:
        timeout = Timer(seconds, proc.kill)
        timeout.start()
        try:
            for line in proc.stdout:
                seen.append(line)
                if line.strip() == done.encode():
                    break
                if b"DSH_BOOT_FAILED" in line or b"Kernel panic" in line:
                    break
            else:
                line = b""
            if line.strip() != done.encode():
                tail = b"".join(seen[-15:]).decode(errors="replace")
                raise RuntimeError(f"Guest did not reach {done}:\n{tail}")
        finally:
            timeout.cancel()
            proc.terminate()


def ext4_from_tar(guest, archive, raw, size, mke2fs):
    """Makes an ext4 image holding the archive's files, with their owners, links and modes.

    mke2fs can read an archive itself only when built with libarchive, which Homebrew's is not;
    the guest's own tar unpacks it instead.
    """
    subprocess.run([mke2fs, "-q", "-F", "-t", "ext4", "-b", "4096", "-m", "0", raw, size], check=True)
    boot(guest, "dsh_populate=1", {
        "dsh-target": f"format=raw,file={raw}",
        "dsh-archive": f"format=raw,readonly=on,file={archive}",
    }, "DSH_POPULATED", 900)


def prime_guest(guest):
    """Fills the tool volume's Node and Python bytecode caches with the guest's own interpreters."""
    tools = guest / "tools.qcow2"
    boot(guest, "dsh_prime=1", {
        "dsh-system": f"snapshot=on,format=qcow2,file={guest / 'dsh.qcow2'}",
        "dsh-tools": f"format=qcow2,file={tools}",
    }, "DSH_CACHE_READY", 1800, network=True)
    subprocess.run(["qemu-img", "check", tools], check=True)
    # The guest writes the caches uncompressed; compressing them again saves ~50 MB on the phone.
    packed = tools.with_suffix(".packed")
    subprocess.run(["qemu-img", "convert", "-c", "-O", "qcow2", tools, packed], check=True)
    packed.replace(tools)
