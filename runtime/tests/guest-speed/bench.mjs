// Measures the phone's Linux guest on this Mac the way the app starts it (guest.m): a cold start, then
// a start from a saved machine (QMP snapshot-save / snapshot-load into a separate state image), then
// a few workloads through the shell service.
//   node bench.mjs <images> <scratch> [--cpu cortex-a72] [--smp 2] [--thread multi] [--append "..."] [--reps 5] [--json out]
import { spawn, execFileSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, rmSync, writeFileSync, appendFileSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { setTimeout as sleep } from 'node:timers/promises';

const [images, scratch, ...rest] = process.argv.slice(2);
const opt = { before: '', only: '', pause: '0', cache: '', cpu: 'cortex-a72', smp: '2', thread: 'multi', append: 'rdinit=/dsh-init panic=0', reps: '5', json: '', mem: '1024', qemu: 'qemu-system-aarch64', loads: '3' };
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
// A small tree in the workspace for the 9p workloads.
for (let d = 0; d < 10; d++) {
  mkdirSync(`${workspace}/tree/d${d}`, { recursive: true });
  for (let f = 0; f < 30; f++) writeFileSync(`${workspace}/tree/d${d}/f${f}.txt`, 'x'.repeat(200 + f));
}
const out = { opt: { pause: opt.pause, cpu: opt.cpu, smp: opt.smp, thread: opt.thread, append: opt.append, cache: opt.cache, images } };

// Cold start, then save the machine where the service waits for its first request.
let coldKey;
{
  const vm = start(`${scratch}/state.qcow2`);
  const m = await connect(vm);
  await m.ask({ execute: 'cont' });
  await waitFor(vm, vm.key, 409);
  out.coldReadyMs = r1(performance.now() - vm.t0);
  const t = performance.now();
  await job(m, 'snapshot-save', 'save1');
  out.saveMs = r1(performance.now() - t);
  const t2 = performance.now();
  await resume(vm, vm.key, vm.key);
  out.coldResumeMs = r1(performance.now() - t2);
  coldKey = vm.key;
  m.close();
  vm.proc.kill('SIGKILL');
  await new Promise(done => vm.proc.once('exit', done));
}

// Starts from the saved machine: QEMU start, load, cont, first answer, /resume, first command.
out.loads = [];
let vm;
for (let i = 0; i < Number(opt.loads); i++) {
  if (vm) { vm.proc.kill('SIGKILL'); await new Promise(done => vm.proc.once('exit', done)); }
  vm = start(`${scratch}/state.qcow2`);
  const m = await connect(vm);
  const tConnected = performance.now();
  await job(m, 'snapshot-load', 'load' + i);
  const tLoaded = performance.now();
  await m.ask({ execute: 'cont' });
  m.close();
  await waitFor(vm, coldKey, 409);
  const tAnswered = performance.now();
  const resumed = await resume(vm, coldKey, vm.key);
  const tResumed = performance.now();
  const first = await sh(vm, vm.key, 'true');
  out.loads.push({ toMonitor: r1(tConnected - vm.t0), load: r1(tLoaded - tConnected), toService: r1(tAnswered - tLoaded),
    resume: r1(tResumed - tAnswered), firstCommand: r1(first.ms), total: r1(performance.now() - vm.t0), stale: resumed.stale });
}

// Another 9p cache policy for the workloads: mounted again from a command with full access.
if (opt.cache) {
  const r = await sh(vm, vm.key, `umount -l /root/workspace && mount -t 9p -o trans=virtio,version=9p2000.L,cache=${opt.cache},msize=524288 workspace /root/workspace && grep 9p /proc/mounts`, 'danger-full-access');
  if (r.exitCode !== 0) throw Error('remount ' + r.stderr);
  out.mount = r.stdout.trim();
}
// What the host changes in the workspace is seen in the guest by the next command, and what the
// guest writes is on the host when its command returns.
{
  const { readFileSync, statSync, utimesSync, renameSync } = await import('node:fs');
  const checks = {};
  const file = `${workspace}/tree/d0/f0.txt`;
  await sh(vm, vm.key, 'cat tree/d0/f0.txt >/dev/null; ls tree/d0 >/dev/null; stat tree/d0/f0.txt >/dev/null');
  writeFileSync(file, 'changed on the host');
  writeFileSync(`${workspace}/tree/d0/new.txt`, 'new');
  let seen = await sh(vm, vm.key, 'cat tree/d0/f0.txt; echo; ls tree/d0 | grep -c new.txt');
  checks.changedAndNew = seen.stdout.trim() === 'changed on the host\n1';
  // Same size, modification time kept (a copy that keeps dates, or two writes in one second): 9p's
  // version of the file (mtime seconds, size) does not change.
  const kept = `${workspace}/tree/d1/f1.txt`;
  const before = statSync(kept);
  await sh(vm, vm.key, 'cat tree/d1/f1.txt >/dev/null; stat -c %s tree/d1/f1.txt >/dev/null');
  writeFileSync(kept, 'y'.repeat(before.size));
  utimesSync(kept, before.atime, before.mtime);
  seen = await sh(vm, vm.key, 'head -c 5 tree/d1/f1.txt');
  checks.sameVersion = seen.stdout === 'yyyyy';
  // A different size and a modification time 256 s off that still give the same version
  // (mtime ^ size << 8).
  const shifted = `${workspace}/tree/d1/f2.txt`;
  const was = statSync(shifted);
  await sh(vm, vm.key, 'cat tree/d1/f2.txt >/dev/null');
  writeFileSync(shifted, 'z'.repeat(was.size ^ 1));
  const t = Math.floor(was.mtimeMs / 1000) ^ 256;
  utimesSync(shifted, t, t);
  seen = await sh(vm, vm.key, 'head -c 5 tree/d1/f2.txt; echo; stat -c %s tree/d1/f2.txt');
  checks.versionCollision = seen.stdout.trim() === 'zzzzz\n' + (was.size ^ 1);
  // Removed and renamed on the host after the guest looked.
  await sh(vm, vm.key, 'stat tree/d2/f3.txt tree/d2/f4.txt >/dev/null');
  rmSync(`${workspace}/tree/d2/f3.txt`);
  renameSync(`${workspace}/tree/d2/f4.txt`, `${workspace}/tree/d2/moved.txt`);
  seen = await sh(vm, vm.key, 'test -e tree/d2/f3.txt; echo $?; test -e tree/d2/f4.txt; echo $?; cat tree/d2/moved.txt | wc -c');
  checks.removedRenamed = seen.stdout.trim().split('\n').join(',') === '1,1,' + (200 + 4);
  // A command left running (a server) sees a host change within a few seconds.
  const watcher = sh(vm, vm.key, 'for i in $(seq 40); do head -c 4 tree/d3/f0.txt; echo; sleep 0.5; done');
  await sleep(13000);
  writeFileSync(`${workspace}/tree/d3/f0.txt`, 'live' + 'x'.repeat(196));
  const changedAt = Date.now();
  // Meanwhile another command starts and must see it at once.
  seen = await sh(vm, vm.key, 'head -c 4 tree/d3/f0.txt');
  checks.whileOtherRuns = seen.stdout === 'live';
  const lines = (await watcher).stdout.trim().split('\n');
  const firstLive = lines.indexOf('live');
  checks.runningSeesChange = firstLive >= 0;
  out.runningLagLines = firstLive >= 0 ? lines.slice(0, firstLive).filter(l => l !== 'live').length : -1;
  // Written in the guest: on the host when the command returns.
  await sh(vm, vm.key, 'echo from-guest > tree/d0/g.txt; echo more >> tree/d1/f1.txt; mkdir tree/gdir; mv tree/d2/moved.txt tree/gdir/');
  checks.writeThrough = readFileSync(`${workspace}/tree/d0/g.txt`, 'utf8') === 'from-guest\n' &&
    readFileSync(kept, 'utf8').endsWith('more\n') && existsSync(`${workspace}/tree/gdir/moved.txt`);
  out.checks = checks;
  out.coherent = checks.changedAndNew && checks.sameVersion && checks.versionCollision && checks.removedRenamed && checks.whileOtherRuns && checks.runningSeesChange;
  out.writeThrough = checks.writeThrough;
  // Back to the tree the workloads expect.
  rmSync(`${workspace}/tree`, { recursive: true, force: true });
  for (let d = 0; d < 10; d++) {
    mkdirSync(`${workspace}/tree/d${d}`, { recursive: true });
    for (let f = 0; f < 30; f++) writeFileSync(`${workspace}/tree/d${d}/f${f}.txt`, 'x'.repeat(200 + f));
  }
}
// The bare round trip to the service: QEMU's forward, the guest's network, the service.
{
  const times = [];
  for (let i = 0; i < 20; i++) {
    const t = performance.now();
    await status(vm, vm.key);
    times.push(performance.now() - t);
  }
  out.readyRoundTripMs = Math.round(median(times) * 10) / 10;
}
const work = {
  'true': 'true',
  'true read-only': ['true', 'read-only'],
  'true x20': 'for i in $(seq 20); do /bin/true; done',
  'python3 import json': 'python3 -c "import json"',
  'node -e 0': 'node -e 0',
  'python3 loop 2e6': 'python3 -c "s=0\nfor i in range(2000000): s+=i"',
  'stat 300 ws': 'NO_OFFLOAD=1 find tree -type f | xargs stat -c %s >/dev/null',
  'cat 300 ws': 'cat tree/*/* >/dev/null',
  'write 50 ws': 'for i in $(seq 50); do echo $i > tree/w$i; done; rm tree/w*',
  'git status ws': 'cd tree && git init -q && git -c safe.directory="*" add -A && git -c safe.directory="*" status --porcelain | wc -l && rm -rf .git',
};
out.work = {};
for (const [name, command] of Object.entries(work)) {
  if (opt.only && !opt.only.split(',').includes(name)) continue;
  const times = [];
  for (let i = 0; i < Number(opt.reps); i++) {
    const [text, mode] = Array.isArray(command) ? command : [command];
    // Not timed: run with full access before every repetition (drop_caches, say).
    if (opt.before) await sh(vm, vm.key, opt.before, 'danger-full-access');
    // The model's turn between two commands.
    if (Number(opt.pause)) await sleep(Number(opt.pause));
    const r = await sh(vm, vm.key, text, mode);
    if (r.exitCode !== 0) throw Error(name + ' exit ' + r.exitCode + ' ' + r.stderr);
    times.push(r.ms);
  }
  out.work[name] = r1(median(times));
}
out.uname = (await sh(vm, vm.key, 'uname -r; cat /proc/cmdline; nproc')).stdout.trim().split('\n');
// How the service renewed the workspace (guest/service/src/workspace.rs): per kind and answer, count, last and longest ms.
try { out.renew = JSON.parse((await sh(vm, vm.key, 'cat /run/dsh-renew', 'danger-full-access')).stdout); } catch {}
vm.proc.kill('SIGKILL');
console.log(JSON.stringify(out));
if (opt.json) appendFileSync(opt.json, JSON.stringify(out) + '\n');
process.exit(0);
