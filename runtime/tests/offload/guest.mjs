// Boots the phone's Linux image on this Mac (Embedded/Build/LinuxTools) under a given QEMU and
// talks to its shell service the way the engine does. Used by the offload tests.
import { spawn, execFileSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, rmSync } from 'node:fs';
import net from 'node:net';
import { setTimeout as sleep } from 'node:timers/promises';

export async function boot({ qemu = 'qemu-system-aarch64', images, workspace, scratch, accel = 'tcg,thread=multi,tb-size=192', smp = 2 }) {
  const key = randomBytes(32).toString('hex');
  rmSync(scratch, { recursive: true, force: true });
  mkdirSync(scratch, { recursive: true });
  execFileSync('qemu-img', ['create', '-q', '-f', 'qcow2', '-F', 'qcow2', '-b', `${images}/dsh.qcow2`, `${scratch}/root.qcow2`]);
  // The home folder disk, as guest.m attaches it when the image has one.
  const home = existsSync(`${images}/home-empty.qcow2`);
  if (home) copyFileSync(`${images}/home-empty.qcow2`, `${scratch}/home.qcow2`);
  const port = 20000 + Math.floor(Math.random() * 20000);
  const monitor = `${scratch}/monitor.sock`;
  const proc = spawn(qemu, ['-nodefaults', '-no-user-config', '-machine', 'virt', '-cpu', 'cortex-a72', '-smp', String(smp),
    '-accel', accel, '-m', '384', '-display', 'none', '-serial', `file:${scratch}/serial.log`,
    '-kernel', `${images}/vmlinuz-virt`, '-initrd', `${images}/shell-initrd`, '-append', 'rdinit=/dsh-init panic=0',
    '-fw_cfg', `name=opt/dsh.local/key,string=${key}`,
    '-drive', `if=none,id=root,format=qcow2,file=${scratch}/root.qcow2`, '-device', 'virtio-blk-device,drive=root,serial=dsh-system',
    '-drive', `if=none,id=tools,readonly=on,format=qcow2,file=${images}/tools.qcow2`, '-device', 'virtio-blk-device,drive=tools,serial=dsh-tools',
    '-fsdev', `local,id=files,path=${workspace},security_model=mapped-xattr`, '-device', 'virtio-9p-device,fsdev=files,mount_tag=workspace',
    '-netdev', `user,id=n,hostfwd=tcp:127.0.0.1:${port}-10.0.2.15:3080`, '-device', 'virtio-net-device,netdev=n',
    '-monitor', `unix:${monitor},server,nowait`,
    ...(home ? ['-drive', `if=none,id=home,format=qcow2,werror=report,rerror=report,file=${scratch}/home.qcow2`, '-device', 'virtio-blk-device,drive=home,serial=dsh-home'] : [])], { stdio: ['ignore', 'inherit', 'inherit'] });
  const url = `http://127.0.0.1:${port}`;
  const headers = { authorization: 'Bearer ' + key, 'content-type': 'application/json' };
  const started = performance.now();
  for (;;) {
    if (proc.exitCode !== null) throw Error('qemu exited ' + proc.exitCode);
    try {
      const r = await fetch(url + '/ready', { headers, signal: AbortSignal.timeout(1000) });
      await r.body?.cancel();
      if (r.status === 409) break;
    } catch {}
    await sleep(100);
  }
  const ready = performance.now() - started;
  const r = await fetch(url + '/resume', { method: 'POST', headers,
    body: JSON.stringify({ key, time: Date.now() / 1000, workspace, seed: randomBytes(32).toString('hex') }) });
  if (r.status !== 200) throw Error('resume ' + r.status);
  await r.text();
  return {
    ready, workspace,
    /** Runs a command like the bash tool does; resolves to {ms, exitCode, stdout, stderr}. */
    async sh(command, { mode = 'workspace-write', workdir = workspace, env, timeoutMs = 900000 } = {}) {
      const t0 = performance.now();
      const res = await fetch(url + '/shell', { method: 'POST', headers,
        body: JSON.stringify({ command, workdir, env, timeoutMs, stdoutMaxBytes: 64 << 20, sandboxPolicy: { mode, workspaceRoot: workspace } }) });
      const text = await res.text();
      const ms = performance.now() - t0;
      let result;
      for (const line of text.split('\n').filter(Boolean)) {
        const row = JSON.parse(line);
        if (row.result) result = row.result;
        if (row.error) throw Error(row.message);
      }
      return { ms, exitCode: result?.exitCode, stdout: result?.stdout?.text ?? '', stderr: result?.stderr?.text ?? '' };
    },
    hmp(command) {
      return new Promise((done, fail) => {
        const s = net.connect(monitor);
        let buf = '';
        s.on('data', d => {
          buf += d;
          const parts = buf.split('(qemu)');
          if (parts.length > 2) { s.end(); done(parts.slice(1, -1).join('').replace(/^ ?[^\n]*\n/, '').replace(/\x1b\[[0-9;]*[A-Za-z]/g, '')); }
        });
        s.on('error', fail);
        s.write(command + '\n');
      });
    },
    stop() { proc.kill('SIGKILL'); },
  };
}
