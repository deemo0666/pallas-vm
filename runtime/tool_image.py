"""Build the replaceable Linux tool volume, including upgrades for existing guest disks."""
import hashlib
import io
import json
import os
import re
import shutil
from pathlib import PurePosixPath
import subprocess
import tarfile
import zipfile

from guest_vm import ext4_from_tar

# Tk needs a display, and its Python side is the largest part of the standard library nobody can use here.
UNUSABLE = ("python/lib/python3.12/idlelib/", "python/lib/python3.12/tkinter/", "python/lib/python3.12/turtledemo/",
            "python/lib/tcl", "python/lib/tk", "python/lib/itcl", "python/lib/thread")
# npm keeps its bytecode in the temporary folder, which every sandboxed command gets empty.
# No --max-opt=0 here: it changes V8's flag hash, and Node then throws away the code cache built
# into it for its own modules, of which an npm command loads a hundred.
# Asking for the version is how scripts and models check that npm is there, and under the phone's
# interpreter starting npm to answer takes seconds; npm prints the same line.
NPM = """#!/bin/sh
case "$#:$1" in 1:--version|1:-v) echo %(version)s; exit 0 ;; esac
NODE_COMPILE_CACHE="${NODE_COMPILE_CACHE:-/opt/dsh-tools/bytecode}" exec /opt/node/bin/node /opt/dsh-tools/npm/node_modules/.dsh/npm.cjs%(entry)s "$@"
"""
# The update check loads npm's whole registry client and downloads the list of npm's own releases
# on the first command in every project; the copy on the tool volume cannot be updated anyway.
NPMRC = "update-notifier=false\n"
# pip compiles every file of a package while installing it, and under the phone's interpreter that is most
# of the wait (yt-dlp in this machine on a Mac: 19 s with, 5 to 7 without; 65 s without on an iPhone 15). Python compiles what a program
# loads the first time it runs, and keeps it. pip here cannot be updated, so it does not look for a newer one.
PIP_CONF = """[global]
disable-pip-version-check = true
root-user-action = ignore
[install]
compile = false
"""


def owned_by_root(entry):
    entry.uid = entry.gid = 0
    entry.uname = entry.gname = "root"
    return entry


def bundle_npm(src, temp, tree):
    """npm as one file, made with the esbuild the lock file names; `tree` is the patched npm folder."""
    bundler = temp / "bundler"
    shutil.copytree(src / "guest/bundler", bundler, ignore=shutil.ignore_patterns("node_modules"))
    subprocess.run(["npm", "ci", "--no-fund", "--no-audit"], cwd=bundler, check=True)
    output = temp / "npm.cjs"
    subprocess.run(["node", bundler / "npm-bundle.mjs", tree, output, "/opt/dsh-tools/npm"], check=True)
    return output


def guest_program(src, name):
    """One of the guest's own Rust programs (guest/service, guest/offload), linked statically."""
    target = src.parent / ".build" / name
    subprocess.run(["cargo", "build", "--locked", "--release", "--target", "aarch64-unknown-linux-musl"], cwd=src / "guest" / name, check=True,
                   env={**os.environ, "CARGO_TARGET_DIR": str(target), "RUSTFLAGS": "-C linker=rust-lld"})
    return (target / "aarch64-unknown-linux-musl/release" / ("dsh-" + name)).read_bytes()


# The commands guest/offload stands in for; it runs the real one whenever the app declines.
OFFLOADED = ["rg", "grep", "find", "sha256sum", "sha1sum", "sha512sum", "md5sum"]


def system_dirs(ubuntu):
    """Directories and other paths the Ubuntu Base system disk already has."""
    dirs, others = set(), set()
    with tarfile.open(ubuntu, "r|*") as tar:
        for entry in tar:
            name = entry.name.removeprefix("./").rstrip("/")
            if name:
                (dirs if entry.isdir() else others).add(name)
    return dirs, others


# Package parts the guest never reads; each package's copyright notice stays.
DEB_UNUSED = ("usr/share/man/", "usr/share/lintian/", "usr/share/bash-completion/", "usr/share/gitweb/", "usr/share/perl5/",
              "usr/share/locale/", "usr/share/git-core/contrib/", "usr/share/doc-base/", "usr/share/bug/", "usr/share/zsh/",
              "etc/bash_completion.d/")


def add_debs(out, ensure_dir, temp, debs, ubuntu):
    """Unpacks the packages under `sysroot/` and writes `sysroot.list`: the paths the system disk lacks,
    each the topmost one whose parent the system disk has, for guest-shell-start to link."""
    dirs, others = system_dirs(ubuntu)
    seen, links = set(), []
    for deb in debs:
        member = next(name for name in subprocess.run(["ar", "t", deb], check=True, capture_output=True, text=True).stdout.split()
                      if name.startswith("data.tar"))
        packed = temp / ("deb-" + member)
        with packed.open("wb") as dest:
            subprocess.run(["ar", "p", deb, member], check=True, stdout=dest)
        mode = "r:xz" if member.endswith(".xz") else "r"
        if member.endswith(".zst"):
            plain = temp / "deb-data.tar"
            subprocess.run(["zstd", "-q", "-f", "-d", packed, "-o", plain], check=True)
            packed = plain
        with tarfile.open(packed, mode) as tar:
            for entry in tar:
                name = entry.name.removeprefix("./").rstrip("/")
                # Ubuntu 24.04 merges /bin, /sbin and /lib into /usr.
                for merged in ("bin/", "sbin/", "lib/"):
                    if name.startswith(merged):
                        name = "usr/" + name
                if name in ("", ".") or name in seen or (name + "/").startswith(DEB_UNUSED):
                    continue
                if name.startswith("usr/share/doc/") and not name.endswith("/copyright") and not entry.isdir():
                    continue
                if name in others:
                    raise ValueError(f"{deb.name} would replace /{name} of the system disk")
                seen.add(name)
                if entry.isdir():
                    if name not in dirs:
                        ensure_dir("sysroot/" + name)
                elif entry.isfile() or entry.issym():
                    ensure_dir("sysroot/" + str(PurePosixPath(name).parent))
                    if entry.issym() and entry.linkname.startswith("/"):
                        raise ValueError(f"{deb.name}: absolute link /{name}")
                    entry.name = "sysroot/" + name
                    entry.uid = entry.gid = 0
                    entry.uname = entry.gname = "root"
                    out.addfile(entry, tar.extractfile(entry) if entry.isfile() else None)
                else:
                    raise ValueError(f"{deb.name}: special file /{name}")
                parent = str(PurePosixPath(name).parent)
                if name not in dirs and (parent in dirs or parent == "."):
                    links.append(name)
    return "".join(link + "\n" for link in sorted(links)).encode()


def build_tools(src, temp, guest, node, python, wheels, certificates, ripgrep, mke2fs, debs, ubuntu):
    patches = src / "npm-patches"
    patch = "defer-optional-install-modules.diff"
    pins = json.loads((patches / "pins.json").read_text())["patches"][patch]["11.19.1"]
    npm = "node-v24.22.1-linux-arm64/lib/node_modules/npm/"
    staged = temp / "npm-patch"
    tree = temp / "npm-tree"
    with tarfile.open(temp / "tools.tar", "w", format=tarfile.GNU_FORMAT) as out:
        directories = set()
        def ensure_dir(name):
            if name == "." or name in directories:
                return
            ensure_dir(str(PurePosixPath(name).parent))
            directories.add(name)
            directory = tarfile.TarInfo(name)
            directory.type = tarfile.DIRTYPE
            directory.mode = 0o755
            out.addfile(directory)
        def add_bytes(name, data, mode=0o644):
            ensure_dir(str(PurePosixPath(name).parent))
            entry = tarfile.TarInfo(name)
            entry.size = len(data)
            entry.mode = mode
            out.addfile(entry, io.BytesIO(data))
        for name in ["npm", "python", "shell", "bin"]:
            ensure_dir(name)
        with tarfile.open(python, "r|gz") as entries:
            for entry in entries:
                if entry.name.startswith(UNUSABLE):
                    continue
                if entry.name.startswith("python/") and entry.name.rstrip("/") != "python":
                    if entry.isdir():
                        ensure_dir(entry.name.rstrip("/"))
                        continue
                    ensure_dir(str(PurePosixPath(entry.name).parent))
                    out.addfile(owned_by_root(entry), entries.extractfile(entry) if entry.isfile() else None)
        with tarfile.open(node, "r|xz") as entries:
            for entry in entries:
                if not entry.name.startswith(npm):
                    continue
                name = entry.name[len(npm):]
                if not name:
                    continue
                data = entries.extractfile(entry).read() if entry.isfile() else None
                if data is not None:
                    # A copy on this side as well, for the bundler.
                    copy = tree / name
                    copy.parent.mkdir(parents=True, exist_ok=True)
                    copy.write_bytes(data)
                if name in pins:
                    if hashlib.sha256(data).hexdigest() != pins[name]["before"]:
                        raise ValueError(f"Unexpected npm input: {name}")
                    target = staged / name
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_bytes(data)
                else:
                    entry.name = "npm/" + name
                    if entry.isdir():
                        ensure_dir(entry.name.rstrip("/"))
                        continue
                    ensure_dir(str(PurePosixPath(entry.name).parent))
                    out.addfile(owned_by_root(entry), io.BytesIO(data) if entry.isfile() else None)
        subprocess.run(["patch", "--batch", "-p1", "-i", patches / patch], cwd=staged, check=True)
        for name, hashes in pins.items():
            target = staged / name
            if hashlib.sha256(target.read_bytes()).hexdigest() != hashes["after"]:
                raise ValueError(f"Unexpected patched npm module: {name}")
            out.add(target, arcname="npm/" + name, filter=owned_by_root)
            shutil.copy(target, tree / name)
        add_bytes("npm/node_modules/.dsh/npm.cjs", bundle_npm(src, temp, tree).read_bytes())
        add_bytes("npm/npmrc", NPMRC.encode())
        # Beside bin and lib of this Python: the site-wide file pip reads.
        add_bytes("python/pip.conf", PIP_CONF.encode())
        version = json.loads((tree / "package.json").read_text())["version"]
        # Unpacked, so that the image build can compile them: a module inside a wheel is compiled on every import.
        site = "python/lib/python3.12/site-packages/"
        for wheel in [*wheels, certificates]:
            with zipfile.ZipFile(wheel) as archive:
                for item in archive.infolist():
                    # Packages' own test suites and C headers are never used here (there is no compiler).
                    if not item.is_dir() and not re.search(r"/tests/|/include/", item.filename):
                        add_bytes(site + item.filename, archive.read(item))
        with zipfile.ZipFile(certificates) as archive:
            add_bytes("etc/ssl/cert.pem", archive.read("certifi/cacert.pem"))
        with tarfile.open(ripgrep, "r:gz") as archive:
            add_bytes("bin/rg", archive.extractfile("package/bin/rg").read(), 0o755)
            add_bytes("share/licenses/ripgrep/LICENSE", archive.extractfile("package/LICENSE").read())
        for tool, entry in [("npm", ""), ("npx", " --dsh-npx")]:
            add_bytes("bin/" + tool, (NPM % {"version": version, "entry": entry}).encode(), 0o755)
        add_bytes("sysroot.list", add_debs(out, ensure_dir, temp, debs, ubuntu))
        add_bytes("bin/dsh-service", guest_program(src, "service"), 0o755)
        add_bytes("offload/dsh-offload", guest_program(src, "offload"), 0o755)
        for name in OFFLOADED:
            link = tarfile.TarInfo("offload/" + name)
            link.type = tarfile.SYMTYPE
            link.linkname = "dsh-offload"
            out.addfile(link)
        out.add(src / "guest/dsh-node", arcname="bin/dsh-node", filter=owned_by_root)
        out.add(src / "guest/project-node.cjs", arcname="shell/project-node.cjs", filter=owned_by_root)
    raw = temp / "tools.raw"
    ext4_from_tar(guest, temp / "tools.tar", raw, "1G", mke2fs)
    image = guest / "tools.qcow2"
    subprocess.run(["qemu-img", "convert", "-c", "-O", "qcow2", raw, image], check=True)
    subprocess.run(["qemu-img", "check", image], check=True)
