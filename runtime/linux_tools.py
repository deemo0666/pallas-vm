"""Build Embedded/Build/LinuxTools: the guest's kernel, initramfs and disks."""
import os
from pathlib import Path
import shutil
import sys
import tarfile

from downloads import fetch, run, src
from guest_vm import ext4_from_tar, prime_guest
from tool_image import build_tools

# curl and git for the guest, from Ubuntu 24.04 (noble, noble-updates and noble-security, arm64), with
# the libraries Ubuntu Base lacks. perl and git-man are left out: only git's rarely used perl
# subcommands need them. They go on the tool disk (phones keep their first system disk) and are
# linked into the system paths at boot (guest-shell-start).
# The rolling ports mirror removes superseded packages. Pin the archive as well as each hash.
UBUNTU_SNAPSHOT = "https://snapshot.ubuntu.com/ubuntu/20261114T120000Z/"
GUEST_DEBS = [
    ("pool/main/c/curl/curl_8.5.0-2ubuntu10.16_arm64.deb", "b3f66040e895d5a2bb9eb3fca5d98766997348080e445c209a29b1819a9a7d60"),
    ("pool/main/c/curl/libcurl4t64_8.5.0-2ubuntu10.16_arm64.deb", "41fa5964da7f422e0729d2355317254e3ee1a28eda9eba70423ed43f77cc7477"),
    ("pool/main/b/brotli/libbrotli1_1.1.0-2ubuntu0.1_arm64.deb", "911411fb6fdfb4ab91dd4242f5a0a5e1f47b38e003a25c8dc7730238cb323e18"),
    ("pool/main/k/krb5/libgssapi-krb5-2_1.20.1-6ubuntu2.10_arm64.deb", "7a13651d117e3b8f06139f4aac2184d4efaa8b5d375954b5229f0a332b3d6aeb"),
    ("pool/main/k/krb5/libkrb5-3_1.20.1-6ubuntu2.10_arm64.deb", "0ba099c96bfe18c168e0c12f92408c7a389566692db959be4afc88bd23466963"),
    ("pool/main/k/krb5/libkrb5support0_1.20.1-6ubuntu2.10_arm64.deb", "62d276c37b371c0d48de636d14f55d12f93aa18164ffe16d6fa66a81caeacf74"),
    ("pool/main/k/krb5/libk5crypto3_1.20.1-6ubuntu2.10_arm64.deb", "f05865643982afcec53b08c20e5e69be364f632dd63342009eec99f2ceb180c9"),
    ("pool/main/k/keyutils/libkeyutils1_1.6.3-3build1_arm64.deb", "d141e94ed3b32ea6540f2e927a83b3d42cd4378256a1aad60cda583ffdbd78af"),
    ("pool/main/o/openldap/libldap2_2.6.10+dfsg-0ubuntu0.24.04.1_arm64.deb", "60893ca2782c2e52dc3b7b192be0169228beb91f7c87e93abaeca5871c5f16ee"),
    ("pool/main/c/cyrus-sasl2/libsasl2-2_2.1.28+dfsg1-5ubuntu3.1_arm64.deb", "05da24adf2b95285ce7eaf9a2ea902fbf4f756a796c8adbfd221d746035df44b"),
    ("pool/main/c/cyrus-sasl2/libsasl2-modules-db_2.1.28+dfsg1-5ubuntu3.1_arm64.deb", "ee8237dfd0d26df4d5fbfd3a9b132ae9f34f05b4508176b8bd1839f12739d94c"),
    ("pool/main/n/nghttp2/libnghttp2-14_1.59.0-1ubuntu0.4_arm64.deb", "ec812e0b82dfb315b140020f4c8434191a89cf42c49dbb82605d0892b6783b59"),
    ("pool/main/libp/libpsl/libpsl5t64_0.21.2-1.1build1_arm64.deb", "886d485c74567b855bcd19b6f353a769a08b58c111b2d8275a908a469c15d4bf"),
    ("pool/main/r/rtmpdump/librtmp1_2.4+20151223.gitfa8646d.1-2build7_arm64.deb", "fb771b2743120d9d44ee9989fd485205680976f7bf89f2f1ac5df50238ea1db7"),
    ("pool/main/libs/libssh/libssh-4_0.10.6-2ubuntu0.5_arm64.deb", "f1b8da917a3d65ca77918027206b55b69d62795df2676c39828d4439bc97e68f"),
    ("pool/main/g/git/git_2.43.0-1ubuntu7.4_arm64.deb", "b46ef5ad7292f8ae69a7ec18c05e5b40f6c1fca837df2ce4b05b05bd46c9dc2b"),
    ("pool/main/c/curl/libcurl3t64-gnutls_8.5.0-2ubuntu10.16_arm64.deb", "057490ffc9901df7fe09913e381442fc7615bb972a1dc4198e38bcf840447e77"),
    ("pool/main/e/expat/libexpat1_2.6.1-2ubuntu0.6_arm64.deb", "9782206e359ccd50dd5686c2fd5182ed87c777a6d76b0269e38e89dbaac9f3b2"),
]

# Data analysis and document packages, unpacked on the tools disk: installing them with pip on the phone
# takes 8-15 minutes (resolving, unpacking and compiling are all interpreted). duckdb, pyarrow and polars
# have no 32-bit or musl builds. The set is what pip resolves for duckdb, pyarrow, polars, pandas and
# matplotlib, and for python-docx, python-pptx and pypdf (the Office skills in engine/prompts/office-skills
# use the first two; the phone has no Office converter), and for requests and beautifulsoup4, which a script
# that reads web pages imports without asking first; on aarch64 glibc, Python 3.12. Add a package's own
# dependencies with it (certifi comes separately, for its certificates).
PYTHON_WHEELS = [
    ("beautifulsoup4-4.15.0-py3-none-any.whl",
     "88/c6/92fcd42f1ba33e1184263f25bfabf3d27c383410470f169e4b8163bf9c17",
     "d6f88de62e1d4e38ecb1077eb9724cd0eff29d2a08ca16a401e9b9e93f117cf9"),
    ("charset_normalizer-3.5.3-cp312-cp312-manylinux2014_aarch64.manylinux_2_17_aarch64.manylinux_2_28_aarch64.whl",
     "12/9b/2e28514323a452c444c0c0f27a6aae1d6d74a5b255e2cb6d09dbea3c06c5",
     "70f65dd0c2ed79ea2d9776096e9c7d25e398c2c03eb31877753598d201d91784"),
    ("contourpy-1.4.0-cp312-cp312-manylinux_2_26_aarch64.manylinux_2_28_aarch64.whl",
     "0f/cc/cb989599eec12fda312e127eb8e04a8b21a7a6c94bf7ff1bc68273334a42",
     "43c3ccbb32c6294b183dcc8e8c46dacf5ecef809497e3d48a5be298eef185ad0"),
    ("cycler-0.12.1-py3-none-any.whl",
     "e7/05/c19819d5e3d95294a6f5947fb9b9629efb316b96de511b418c53d245aae6",
     "85cef7cff222d8644161529808465972e51340599459b8ac3ccbac5a854e0d30"),
    ("duckdb-2.0.1-cp312-abi3-manylinux_2_26_aarch64.manylinux_2_28_aarch64.whl",
     "2c/d2/65e72713f60b02d93798f012faedf364e9cbc5e6b7ef123392872f779dfe",
     "ba06918b64d4061bd9ed722dc10adf66f9a10f96426e2403db93a36f590ba3dc"),
    ("fonttools-4.68.0-cp312-cp312-manylinux2014_aarch64.manylinux_2_17_aarch64.manylinux_2_28_aarch64.whl",
     "21/94/b125c7a6d154d17f4f699150ef3abebd9d8ad0f7eddce9dad649a9e5c1d8",
     "b41e71b2657c9843b2327b4e3c116db1757dc8cd05d978cd47cb5061272d4997"),
    ("idna-3.22-py3-none-any.whl",
     "30/a7/caf58945e4b58d65a2e1600a58874c054186ed409c4ea39de423a0862dcb",
     "31a31af1332d71003834bba75d6ace36b5c68932a27e803d745d3fb0e78988e4"),
    ("kiwisolver-1.5.1-cp312-cp312-manylinux_2_24_aarch64.manylinux_2_28_aarch64.whl",
     "6f/35/09c58daac34e6f6ea5c6dee0094b422118e5a7c265586008a95fd135ac5f",
     "d27c2123977cb9269c30a49ba45f03a4323017ef693e19db4ec9dbe1299a3002"),
    ("lxml-6.2.1-cp312-cp312-manylinux_2_26_aarch64.manylinux_2_28_aarch64.whl",
     "88/da/6ea354cb584939749f11e05eb0a4410ff493dce96733f38a062f63568f1c",
     "b9f181f15e04b7e06730c87d437a0b97fbc38d11c46ccf38fdf29af5185bdc7b"),
    ("matplotlib-3.11.2-cp312-cp312-manylinux_2_26_aarch64.manylinux_2_28_aarch64.whl",
     "f4/84/32549e7a462dc311aed2ab62e5d2538028840b5c53a8be0195c789937c3d",
     "1b9a7ad579856284135e401ecc918c5f8a017ee30539298862a109f51b971710"),
    ("numpy-2.5.5-cp312-cp312-manylinux_2_27_aarch64.manylinux_2_28_aarch64.whl",
     "c2/22/82184e9a5b50a4a298e9f8fe0bd8cfc483672dbfea8a3b57c78e2376b139",
     "a0750f2156d53446caca85663d0b65d67214e1664b9050454a731ea1418d176a"),
    ("packaging-26.4-py3-none-any.whl",
     "ba/7b/5504f91c9c2733f693d7759e50ede5d27119d4da7e5836c46d3b5ff81d56",
     "81383611a09c1bc0b08b76e0fd5829d7c6824c65b27a6aee339da133f4233ea2"),
    ("pandas-3.1.1-cp312-cp312-manylinux_2_24_aarch64.manylinux_2_28_aarch64.whl",
     "e4/f4/ef17ed877969e869a673a6506bb3ebb038b071af434a99e9bb610bb0bd97",
     "0f628bb9a4681695da1dcc04efef86bc8c67095300d8da928b9886259cb0dada"),
    ("pillow-13.0.0-cp312-cp312-manylinux_2_27_aarch64.manylinux_2_28_aarch64.whl",
     "3b/bb/9e30e8ed18c20800ee327a12107d5249ad8dc444867b3adfcc21654e3c71",
     "8bf295fe459343bc6093c8e5e0df60bfa189e0fcb775a22e2c2488fdeccc6c0d"),
    ("polars-2.2.0-py3-none-any.whl",
     "03/bd/f7e92f928be51649fb5ab5b230a5a1ff86c43402836b8989d16c6491fe75",
     "892770de126ceb0233e7dee9084c69bd49dd3c8939f90c4a53eb7b5dc735d60f"),
    ("polars_runtime_32-2.2.0-cp311-abi3-manylinux_2_17_aarch64.manylinux2014_aarch64.whl",
     "53/f9/539a01f4088bb874ac2288e9252d05b841c7c41ba2e40c160cbf56f54b66",
     "ea23b6151a3b87e575f5ede4cddbc2068d5a08ad371fbe3025ea9445389c8d74"),
    ("pyarrow-26.0.1-cp312-cp312-manylinux_2_28_aarch64.whl",
     "ab/7e/da9831bfcaaa908ae6d5d049c04c2233a5a7e216d6b961e22861056ef3fd",
     "6c18167774fb599d42444b7ac558a893d49e750fb14232b538955e6f0d1d51ea"),
    ("pyparsing-3.3.3-py3-none-any.whl",
     "38/bb/d215ee7c73b61497b28a5503f9f53523f294fcc936762b7caf90e0c1c2b5",
     "ece8c00a69cf01b45d0b1dedabb469c90d8caf996d4fda40f147627a122849a4"),
    ("pypdf-7.3.1-py3-none-any.whl",
     "0c/27/855f823c6d03844599493065fe6128070150f623bd009eb1cb6c5aa9f7b3",
     "2068a8b29c28e498eb1c1fe531c53ef8f9be323252cb42fb9b3d1d3190ea91c3"),
    ("python_dateutil-4.0.0-py3-none-any.whl",
     "2f/a9/52b89563d154433d79b51ed1eb4842bf7334cb2696891a7fe135618853d7",
     "a5e246f79eb80475e691bf93862cead98decd8a498cf53ba0516fcdc0f50dc1c"),
    ("python_docx-1.2.0-py3-none-any.whl",
     "d0/00/1e03a4989fa5795da308cd774f05b704ace555a70f9bf9d3be057b680bcf",
     "3fd478f3250fbbbfd3b94fe1e985955737c145627498896a8a6bf81f4baf66c7"),
    ("python_pptx-1.0.2-py3-none-any.whl",
     "d9/4f/00be2196329ebbff56ce564aa94efb0fbc828d00de250b1980de1a34ab49",
     "160838e0b8565a8b1f67947675886e9fea18aa5e795db7ae531606d68e785cba"),
    ("requests-2.34.2-py3-none-any.whl",
     "a0/f4/c67b0b3f1b9245e8d266f0f112c500d50e5b4e83cb6f3b71b6528104182a",
     "2a0d60c172f83ac6ab31e4554906c0f3b3588d37b5cb939b1c061f4907e278e0"),
    ("soupsieve-4.1.6-py3-none-any.whl",
     "68/61/738a07f9d9db838bb0b81d3c99f3e0c812cbff141863174fcd6d5dea5517",
     "85558f511c7d71e6695637939f3ff5997d54100abeca44df0d02903fe9368808"),
    ("typing_extensions-4.16.0-py3-none-any.whl",
     "49/d3/b8441a820a491ddfc024b0b0cf0393375b75ea13866d9c66727e54c2fc80",
     "481caa481374e813c1b176ada14e97f1f67a4539ce9cfeb3f350d78d6370c2e8"),
    ("tzdata-2026.6-py2.py3-none-any.whl",
     "0a/66/9a06c2227fedfd4919f0eaaa8b94377d9730882a7e4f95823c9a331ab5e1",
     "0a10eec6e13ef16b627fabed9a5f2ba61a62b1c67f327305f4e7e412a70b4aec"),
    ("urllib3-2.8.1-py3-none-any.whl",
     "2a/6c/4df62db7d535c9b55abf7dfc92f86f15234eb82f7f45ce9ffc2be9f70743",
     "12e17a1ecf5a4b92c85b50e43c624b039033bf0ffadb98f77cd8e53fa57b0435"),
    ("xlsxwriter-3.3.5-py3-none-any.whl",
     "a8/30/c896baec721610b0c594ff3660387c21227c8fa0ed05610cae036c90447e",
     "655bd84020f3edbff5b5b6bd188d0b9865064c999aafccdae63e44d3f9dadf7e"),
]

def home_image(temp, guest):
    """An empty ext4 home folder for the phone to copy once and keep (the guest service mounts it at /root).

    The system disk stays read-only, so this is where installed programs, npm's global packages and
    tools' settings live. Sparse: the copy grows only with what is written to it. Inode tables are left
    uninitialised and the guest mounts it with noinit_itable, so they are never written out as zeros.
    """
    mke2fs = os.environ.get("MKE2FS", "/opt/homebrew/opt/e2fsprogs/sbin/mke2fs")
    raw = temp / "home.raw"
    run(mke2fs, "-q", "-F", "-t", "ext4", "-b", "4096", "-m", "0", "-i", "65536", "-L", "dsh-home",
        "-E", "lazy_itable_init=1,lazy_journal_init=1,root_owner=0:0", raw, "16G")
    run("qemu-img", "convert", "-c", "-O", "qcow2", raw, guest / "home-empty.qcow2")
    raw.unlink()

def guest_image(temp, guest):
    mke2fs = os.environ.get("MKE2FS", "/opt/homebrew/opt/e2fsprogs/sbin/mke2fs")
    ubuntu = fetch("ubuntu-base.tar.gz", "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/ubuntu-base-24.04.5-base-arm64.tar.gz",
                   "a91d5a93010193712d346d761372b7c9db6dfcf093893161c64ca107f05914f2")
    node = fetch("node-linux.tar.xz", "https://nodejs.org/dist/v24.22.1/node-v24.22.1-linux-arm64.tar.xz",
                 "dbabf7a1cbf947e6059ffad2c27b80041db97dea1e553b62afdee7f13fca336e")
    bwrap = fetch("bubblewrap.deb", UBUNTU_SNAPSHOT + "pool/main/b/bubblewrap/bubblewrap_0.9.0-1ubuntu0.3_arm64.deb",
                  "dce3a2e5f0302eab717a64fe9c9411fe2d40469e2a7946e0f2ce1420a61025c3")
    python_name = "cpython-3.12.15+20261021-aarch64-unknown-linux-gnu-install_only_stripped.tar.gz"
    python = fetch(python_name, "https://github.com/astral-sh/python-build-standalone/releases/download/20261021/" + python_name,
                   "b4567aa5a11f51b540c4dfd9e082ebf23e554f8ac17b85caa6cea23e83693394")
    openpyxl = fetch("openpyxl-3.1.5-py2.py3-none-any.whl",
                     "https://files.pythonhosted.org/packages/c0/da/977ded879c29cbd04de313843e76868e6e13408a94ed6b987245dc7c8506/openpyxl-3.1.5-py2.py3-none-any.whl",
                     "5282c12b107bffeef825f4617dc029afaf41d0ea60823bbb665ef3079dc79de2")
    et_xmlfile = fetch("et_xmlfile-2.0.0-py3-none-any.whl",
                       "https://files.pythonhosted.org/packages/c1/8b/5fe2cc11fee489817272089c4203e679c63b570a5aaeb18d852ae3cbba6a/et_xmlfile-2.0.0-py3-none-any.whl",
                       "7a91720bc756843502c3b7504c77b8fe44217c85c537d85037f0f536151b2caa")
    certifi = fetch("certifi-2026.10.23-py3-none-any.whl",
                    "https://files.pythonhosted.org/packages/32/d1/a3652fe2c19134d0d15922177821d863cbd7e842d53a21bbe7e8e3a1b5ac/certifi-2026.10.23-py3-none-any.whl",
                    "e9b54de76e530bb6cf0ccd036787103acb58fd42ba930ea8bf948ddbaa2f61d1")
    # The same package the engine's lock file names for its glob and grep tools.
    ripgrep = fetch("ripgrep-linux-arm64-1.18.0.tgz", "https://registry.npmjs.org/@vscode/ripgrep-linux-arm64/-/ripgrep-linux-arm64-1.18.0.tgz",
                    "2d65504a71ea421d1c457177ebefcbe0d2d3a1f60f9709b6337f1d933553064b")
    debs = [fetch(Path(path).name, UBUNTU_SNAPSHOT + path, digest) for path, digest in GUEST_DEBS]
    analysis = [fetch(name, f"https://files.pythonhosted.org/packages/{path}/{name}", digest)
                for name, path, digest in PYTHON_WHEELS]
    build_tools(src, temp, guest, node, python, [openpyxl, et_xmlfile, *analysis], certifi, ripgrep, mke2fs, debs, ubuntu)
    # Create the root filesystem without materializing Linux devices or symlinks on macOS.
    with (temp / "wrap.zst").open("wb") as dest:
        run("ar", "p", bwrap, "data.tar.zst", stdout=dest)
    with (temp / "wrap.tar").open("wb") as dest:
        run("zstd", "-dc", temp / "wrap.zst", stdout=dest)
    with tarfile.open(temp / "root.tar", "w", format=tarfile.GNU_FORMAT) as out:
        for archive in [ubuntu, temp / "wrap.tar", node]:
            if archive == node:
                for name in ["opt/node", "opt/node/bin", "opt/dsh"]:
                    directory = tarfile.TarInfo(name)
                    directory.type = tarfile.DIRTYPE
                    directory.mode = 0o755
                    out.addfile(directory)
            with tarfile.open(archive, "r|*") as tar:
                for entry in tar:
                    if archive == node:
                        relative = entry.name.partition("/")[2]
                        if relative not in {"bin/node", "LICENSE"}:
                            continue
                        entry.name = "opt/node/" + relative
                    if entry.name in {".", "./"}:
                        continue
                    out.addfile(entry, tar.extractfile(entry) if entry.isfile() else None)

    raw = temp / "disk.raw"
    ext4_from_tar(guest, temp / "root.tar", raw, "1024M", mke2fs)
    run("qemu-img", "convert", "-c", "-O", "qcow2", raw, guest / "dsh.qcow2")
    run("qemu-img", "check", guest / "dsh.qcow2")

def linux_tools(temp, guest):
    guest.mkdir(parents=True)
    alpine = "alpine-netboot-3.22.8-aarch64.tar.gz"
    boot = fetch(alpine, "https://dl-cdn.alpinelinux.org/alpine/v3.22/releases/aarch64/" + alpine,
                 "619d568696faf045b63b459259ebe4c347553320a0217a1658e5d277c3d3e1d1")
    with tarfile.open(boot, "r|gz") as tar:
        for entry in tar:
            if entry.name in {"boot/vmlinuz-virt", "boot/initramfs-virt", "boot/modloop-virt"}:
                with (temp / Path(entry.name).name).open("wb") as out:
                    shutil.copyfileobj(tar.extractfile(entry), out)
    shutil.copy(src.parent / "README.md", guest / "Sources.md")
    shutil.copy(temp / "vmlinuz-virt", guest)
    # The disks are filled by booting this kernel and initramfs.
    run(sys.executable, src / "guest/initrd.py", temp / "initramfs-virt", guest / "shell-initrd", temp / "modloop-virt")
    # An empty image for the phone to save the started machine's state into.
    run("qemu-img", "create", "-q", "-f", "qcow2", guest / "machine-empty.qcow2", "1G")
    home_image(temp, guest)
    guest_image(temp, guest)
    prime_guest(guest)
