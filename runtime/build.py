"""Builds Build/LinuxTools, everything the Linux machine starts from: kernel, initramfs and disks.

    python3 runtime/build.py

Needs macOS with Xcode's command line tools, Python 3.11+, Node.js 24.9+, npm 11+, Rust with the target
aarch64-unknown-linux-musl, and Homebrew's qemu, zstd and e2fsprogs. Downloads are pinned by SHA-256 and kept in
~/Library/Caches/dsh-local-runtime.
"""
from pathlib import Path
import tempfile

from downloads import src
from linux_tools import linux_tools

if __name__ == "__main__":
    out = src / "Build/LinuxTools"
    out.parent.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".assemble-", dir=src) as work:
        temp = Path(work)
        linux_tools(temp, temp / "stage/LinuxTools")
        if out.exists():
            out.rename(temp / "previous")
        (temp / "stage/LinuxTools").rename(out)
    print("Built", out)
