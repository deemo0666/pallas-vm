// The Linux machine: the guide loaded with bash, and command results (shell-client.mjs). See index.cjs.
module.exports = {
  system: 'Bash runs inside this app in emulated Ubuntu 24.04 (aarch64, glibc, about 1 GB RAM). The workspace and /root are writable and kept; /tmp may be empty again at the next command, so keep scripts and data in /root. Leave the system disk read-only. Install in ~/.local with npm install -g or pip install --user. Prefer the installed Python libraries pandas, numpy, polars, duckdb, pyarrow, matplotlib, python-docx, python-pptx, openpyxl, XlsxWriter, pypdf, lxml, requests and beautifulsoup4. Python that needs none of the compiled ones runs several times faster with the python tool. Large installs take minutes. Use run_in_background, explain the wait, check completion and verify the program runs before claiming success.',
  // After a command with full access met the read-only system disk.
  readOnly: '\n[The Linux system disk is mounted read-only. Writable: the workspace, /tmp, and the home folder /root, ' +
  'which is kept between starts: install programs there (npm install -g and pip install --user go to ~/.local, ' +
  'whose bin is on PATH; installers that use ~/.local/bin work as they are). Only to change system files, ' +
  'run `mount -o remount,rw /` first; that makes the next Linux start slow.]\n',
  // After a command during which Linux ended a process for want of memory.
  outOfMemory: '\n[Linux ran out of memory during this command and the kernel killed a process, so the command ' +
  'did not finish what it was doing even if its exit code says otherwise. Tell the person; a smaller install or ' +
  'running fewer things at once may fit.]\n',
  // Linux cannot start again in this app process.
  restartRequired: 'guest_restart_required: Linux cannot run commands until the app is closed and opened again. ' +
    'Searching, reading and writing files in the workspace still work.',
  // Why Linux did not do what was asked: what the guest service names (guest/service/src/main.rs), with what it is about.
  errors: {
    // It unmounted the workspace to renew it and could not mount it again.
    guest_workspace_unmounted: () => 'guest_workspace_unmounted: Linux could not reach the workspace folder, so the command did ' +
      'not run. Running it again may work. Searching, reading and writing files in the workspace still work.',
    guest_no_folder: folder => `The command did not run: Linux has no folder ${folder}.`,
    guest_not_started: why => `The command did not run: ${why}. One command can hold about 120 KB: put longer text in a file first.`,
    guest_sandbox_failed: why => `The command did not run, because its sandbox did not start: ${why}`,
    guest_writable_folder: folder => `The command did not run: the folder it may write to, ${folder}, does not exist or is a link.`,
    guest_bad_request: name => `The command did not run: ${name} is not valid.`,
    FS_NOT_FOUND: path => `cannot read ${path}: there is no such file`,
    FS_NOT_REGULAR_FILE: path => `cannot read ${path}: it is not a file`,
    FS_READ_FAILED: path => `cannot read ${path}`,
  },
};
