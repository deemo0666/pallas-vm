// Boots the guest like bench.mjs (cold start, /resume) and hands a script module the command runner:
//   node exp.mjs <images> <scratch> <script.mjs> [bench.mjs options]
// script.mjs: export default async (run, { workspace, fs, sleep }) => { await run('cmd', 'danger-full-access') }
import { spawn, execFileSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, rmSync, writeFileSync, appendFileSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { setTimeout as sleep } from 'node:timers/promises';

const [images, scratch, script, ...rest] = process.argv.slice(2);
const opt = { before: '', only: '', cache: '', cpu: 'cortex-a72', smp: '2', thread: 'multi', append: 'rdinit=/dsh-init panic=0', reps: '5', json: '', mem: '1024', qemu: 'qemu-system-aarch64', loads: '3' };
for (let i = 0; i < rest.length; i += 2) opt[rest[i].replace(/^--/, '')] = rest[i + 1];

function qmp(path) {
  const socket = net.connect(path);
  let buffer = '';
  const waiting = [];
  const lines = [];
  socket.on('data', chunk => {
    buffer += chunk;
    let end;
    while ((end = buffer.indexOf('\n')) >= 0) {
      const line = buffer.slice(0, end); buffer = buffer.slice(end + 1);
      const json = JSON.parse(line);
      if (json.return !== undefined || json.error) waiting.shift()?.(json);
      else lines.push(json);
    }
  });
  return {
    ready: new Promise(done => socket.once('data', () => done())),
    ask(command) {
      return new Promise(done => { waiting.push(done); socket.write(JSON.stringify(command) + '\n'); });
    },
    close() { socket.destroy(); },
  };
}

async function job(m, execute, name) {
  const answer = await m.ask({ execute, arguments: { 'job-id': name, tag: 'machine', vmstate: 'state', devices: ['state'] } });
  if (answer.error) throw Error(execute + ' ' + JSON.stringify(answer.error));
  for (;;) {
    const jobs = await m.ask({ execute: 'query-jobs' });
    const it = jobs.return.find(j => j.id === name);
    if (it?.status === 'concluded') {
      await m.ask({ execute: 'job-dismiss', arguments: { id: name } });
      if (it.error) throw Error(execute + ' ' + it.error);
      return;
    }
    await sleep(5);
  }
}

const workspace = `${scratch}/Documents/workspace`;
const running = new Set();
process.on('exit', () => { for (const p of running) p.kill('SIGKILL'); });
function start(state) {
  const key = randomBytes(32).toString('hex');
  const port = 20000 + Math.floor(Math.random() * 20000);
  const monitor = `${tmpdir()}/gs${port}.sock`;
  const args = ['-nodefaults', '-no-user-config', '-machine', 'virt', '-cpu', opt.cpu, '-smp', opt.smp,
    '-accel', `tcg,thread=${opt.thread},tb-size=192`, '-m', opt.mem, '-display', 'none', '-monitor', 'none', '-serial', `file:${scratch}/serial.log`,
    '-kernel', `${images}/vmlinuz-virt`, '-initrd', `${images}/shell-initrd`, '-append', opt.append,
    '-fw_cfg', `name=opt/dsh.local/key,string=${key}`,
    '-device', 'virtio-rng-device', '-device', 'virtio-balloon-device,free-page-reporting=on',
    '-drive', `if=none,id=root,format=qcow2,file=${scratch}/root.qcow2`, '-device', 'virtio-blk-device,drive=root,serial=dsh-system',
    '-drive', `if=none,id=tools,readonly=on,format=qcow2,file=${images}/tools.qcow2`, '-device', 'virtio-blk-device,drive=tools,serial=dsh-tools',
    '-fsdev', `local,id=files,path=${workspace},security_model=mapped-xattr`, '-device', 'virtio-9p-device,fsdev=files,mount_tag=workspace',
    '-netdev', `user,id=n,hostfwd=tcp:127.0.0.1:${port}-10.0.2.15:3080`, '-device', 'virtio-net-device,netdev=n',
    '-drive', `if=none,id=home,format=qcow2,werror=report,rerror=report,file=${scratch}/home.qcow2`, '-device', 'virtio-blk-device,drive=home,serial=dsh-home',
    '-qmp', `unix:${monitor},server=on,wait=off`, '-S',
    '-blockdev', `driver=qcow2,node-name=state,file.driver=file,file.filename=${state}`];
  const t0 = performance.now();
  const proc = spawn(opt.qemu, args, { stdio: ['ignore', 'inherit', 'inherit'] });
  running.add(proc);
  proc.once('exit', () => running.delete(proc));
  return { proc, key, port, monitor, t0, url: `http://127.0.0.1:${port}` };
}

async function connect(vm) {
  for (let i = 0; i < 200; i++) {
    if (existsSync(vm.monitor)) break;
    await sleep(5);
  }
  const m = qmp(vm.monitor);
  await m.ready;
  await m.ask({ execute: 'qmp_capabilities' });
  return m;
}

async function status(vm, key, path = '/ready') {
  try {
    const r = await fetch(vm.url + path, { headers: { authorization: 'Bearer ' + key }, signal: AbortSignal.timeout(1200) });
    await r.body?.cancel();
    return r.status;
  } catch { return 0; }
}

async function waitFor(vm, key, wanted) {
  for (;;) {
    if (vm.proc.exitCode !== null) throw Error('qemu exited');
    const s = await status(vm, key);
    if (s === wanted) return;
    await sleep(10);
  }
}

async function resume(vm, auth, key) {
  const r = await fetch(vm.url + '/resume', { method: 'POST', headers: { authorization: 'Bearer ' + auth, 'content-type': 'application/json' },
    body: JSON.stringify({ key, time: Date.now() / 1000, workspace, seed: randomBytes(32).toString('hex') }) });
  const text = await r.text();
  if (r.status !== 200) throw Error('resume ' + r.status + ' ' + text);
  return JSON.parse(text);
}

async function sh(vm, key, command, mode = 'workspace-write') {
  const t0 = performance.now();
  const res = await fetch(vm.url + '/shell', { method: 'POST', headers: { authorization: 'Bearer ' + key, 'content-type': 'application/json' },
    body: JSON.stringify({ command, workdir: workspace, timeoutMs: 900000, stdoutMaxBytes: 1 << 20, sandboxPolicy: { mode, workspaceRoot: workspace } }) });
  const text = await res.text();
  let result;
  for (const line of text.split('\n').filter(Boolean)) {
    const row = JSON.parse(line);
    if (row.result) result = row.result;
    if (row.error) throw Error(row.message);
  }
  return { ms: performance.now() - t0, exitCode: result?.exitCode, stdout: result?.stdout?.text ?? '', stderr: result?.stderr?.text ?? '' };
}

const median = xs => [...xs].sort((a, b) => a - b)[Math.floor(xs.length / 2)];
const r1 = x => Math.round(x);


rmSync(scratch, { recursive: true, force: true });
mkdirSync(workspace, { recursive: true });
execFileSync('qemu-img', ['create', '-q', '-f', 'qcow2', '-F', 'qcow2', '-b', `${images}/dsh.qcow2`, `${scratch}/root.qcow2`]);
copyFileSync(`${images}/home-empty.qcow2`, `${scratch}/home.qcow2`);
copyFileSync(`${images}/machine-empty.qcow2`, `${scratch}/state.qcow2`);
for (let d = 0; d < 10; d++) {
  mkdirSync(`${workspace}/tree/d${d}`, { recursive: true });
  for (let f = 0; f < 30; f++) writeFileSync(`${workspace}/tree/d${d}/f${f}.txt`, 'x'.repeat(200 + f));
}
const vm = start(`${scratch}/state.qcow2`);
const m = await connect(vm);
await m.ask({ execute: 'cont' });
await waitFor(vm, vm.key, 409);
await resume(vm, vm.key, vm.key);
// The script: a module exporting async (run, host) => {...}
const fs = await import('node:fs');
const { default: steps } = await import(script);
const run = async (command, mode = 'workspace-write') => {
  const r = await sh(vm, vm.key, command, mode);
  return { ms: Math.round(r.ms), code: r.exitCode, out: (r.stdout + (r.stderr ? '\n[err] ' + r.stderr : '')).trim() };
};
try { await steps(run, { workspace, fs, sleep }); } finally { vm.proc.kill('SIGKILL'); }
process.exit(0);
