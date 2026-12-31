// The Linux machine's service (Embedded/guest/service) at work: boots the guest on this Mac as the app does and asks
// for everything the engine asks for, the awkward cases included.
//   node service.mjs <images> [--qemu qemu-system-aarch64] [--only REGEX] [--print]
// --print writes what every case answered, one JSON row each, to compare two builds.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

const [folder, ...rest] = process.argv.slice(2), images = resolve(folder);
const option = (name, fallback) => rest.includes(name) ? rest[rest.indexOf(name) + 1] : fallback;
const only = new RegExp(option('--only', '')), print = rest.includes('--print');
const root = mkdtempSync(join(tmpdir(), 'dsh-service-'));
const workspace = join(root, 'Documents/workspace');
mkdirSync(workspace, { recursive: true });
execFileSync('qemu-img', ['create', '-q', '-f', 'qcow2', '-F', 'qcow2', '-b', `${images}/dsh.qcow2`, `${root}/root.qcow2`]);
copyFileSync(`${images}/home-empty.qcow2`, `${root}/home.qcow2`);
const port = 20000 + Math.floor(Math.random() * 20000), url = `http://127.0.0.1:${port}`;
let key = randomBytes(32).toString('hex');
const first = key;
const vm = spawn(option('--qemu', 'qemu-system-aarch64'), ['-nodefaults', '-no-user-config', '-machine', 'virt', '-cpu', 'cortex-a72', '-smp', '2',
  '-accel', 'tcg,thread=multi,tb-size=192', '-m', '1024', '-display', 'none', '-monitor', 'none', '-serial', `file:${root}/serial.log`,
  '-kernel', `${images}/vmlinuz-virt`, '-initrd', `${images}/shell-initrd`, '-append', 'console=ttyAMA0 rdinit=/dsh-init panic=0',
  '-fw_cfg', `name=opt/dsh.local/key,string=${key}`, '-device', 'virtio-rng-device', '-device', 'virtio-balloon-device,free-page-reporting=on',
  '-drive', `if=none,id=root,format=qcow2,file=${root}/root.qcow2`, '-device', 'virtio-blk-device,drive=root,serial=dsh-system',
  '-drive', `if=none,id=tools,readonly=on,format=qcow2,file=${images}/tools.qcow2`, '-device', 'virtio-blk-device,drive=tools,serial=dsh-tools',
  '-fsdev', `local,id=files,path=${workspace},security_model=mapped-xattr`, '-device', 'virtio-9p-device,fsdev=files,mount_tag=workspace',
  '-netdev', `user,id=n,hostfwd=tcp:127.0.0.1:${port}-10.0.2.15:3080`, '-device', 'virtio-net-device,netdev=n',
  '-drive', `if=none,id=home,format=qcow2,file=${root}/home.qcow2`, '-device', 'virtio-blk-device,drive=home,serial=dsh-home'],
{ stdio: ['ignore', 'inherit', 'inherit'] });
process.on('exit', () => { vm.kill('SIGKILL'); rmSync(root, { recursive: true, force: true }); });

const post = (path, body, more = {}) => fetch(url + path, { method: 'POST', body: typeof body === 'string' ? body : JSON.stringify(body),
  ...more, headers: { authorization: 'Bearer ' + key, 'content-type': 'application/json', ...more.headers } });
const status = async (path, options = {}) => {
  const response = await fetch(url + path, { headers: { authorization: 'Bearer ' + key }, ...options });
  await response.arrayBuffer();
  return response.status;
};
/** Every row of one answer, and when each came. */
async function rows(path, body, options) {
  const response = await post(path, body, options), started = Date.now(), found = [];
  if (response.status !== 200) return [{ status: response.status }];
  let pending = '';
  for await (const text of response.body.pipeThrough(new TextDecoderStream())) {
    pending += text;
    for (let end; (end = pending.indexOf('\n')) >= 0; pending = pending.slice(end + 1)) found.push({ ...JSON.parse(pending.slice(0, end)), at: Date.now() - started });
  }
  return found;
}
const policy = (mode = 'workspace-write', more) => ({ mode, workspaceRoot: workspace, ...more });
/** One command: its result with what the app saw of it on the way. */
async function sh(command, { mode, options, ...more } = {}) {
  const all = await rows('/shell', { command, workdir: workspace, stdoutMaxBytes: 64000, sandboxPolicy: policy(mode), ...more }, options);
  const last = all.at(-1) ?? {}, seen = { stdout: '', stderr: '' };
  for (const row of all) if (row.stream) seen[row.stream] = row.lossy ? row.text : seen[row.stream] + row.text;
  return { ...last.result, ...last, seen, rows: all, out: last.result?.stdout.text, err: last.result?.stderr.text };
}
const until = async (check, seconds = 60) => {
  for (const end = Date.now() + seconds * 1000; Date.now() < end; await sleep(20)) try { if (await check()) return true; } catch {}
  return false;
};

const cases = {
  async 'before the first request'() {
    assert.equal(await status('/ready'), 409);
    assert.equal(await status('/ready', { headers: { authorization: 'Bearer ' + 'f'.repeat(64) } }), 403);
    assert.equal(await status('/ready', { headers: {} }), 403);
    assert.equal((await post('/shell', { command: 'true' })).status, 409);
    assert.equal((await post('/resume', { key: 'short', time: 1, workspace })).status, 500);
    assert.equal(await status('/ready'), 409);
  },
  async 'the first request'() {
    const next = randomBytes(32).toString('hex');
    const response = await post('/resume', { key: next, time: Date.now() / 1000, workspace, seed: randomBytes(32).toString('hex') });
    assert.equal(response.status, 200);
    assert.equal(typeof (await response.json()).stale, 'boolean');
    assert.equal(await status('/ready'), 403, 'the launch key is over');
    key = next;
    assert.equal(await status('/ready'), 204);
    assert.equal((await post('/resume', { key: next, time: 1, workspace })).status, 404);
  },
  async 'a command and its result'() {
    const r = await sh('echo out; echo err >&2; exit 3');
    assert.deepEqual([r.exitCode, r.signal, r.timedOut, r.aborted, r.out, r.err], [3, null, false, false, 'out\n', 'err\n']);
    assert.deepEqual(r.sandbox, { mode: 'workspace-write', denied: false, enforcement: 'full' });
    assert.deepEqual([r.systemWritable, r.outOfMemory, r.rows[0].started], [false, false, true]);
    assert.deepEqual(r.seen, { stdout: 'out\n', stderr: 'err\n' });
    return [r.result, Object.keys(r.rows.at(-1)).sort()];
  },
  async 'where it runs, and with what'() {
    const r = await sh('pwd; echo "$PWD"; env | grep -vE "^(SHLVL|_|PWD|OLDPWD)=" | sort; id -u; umask; ls /proc | grep -c "^[0-9]"; tr "\\0" " " < /proc/1/cmdline | cut -c1-20; cat /proc/self/status | grep -E "^(CapEff|SigIgn|SigBlk)"; cat < /dev/stdin | wc -c');
    assert.match(r.out, /\nNO_COLOR=1\n/);
    assert.ok(!/DSH_|[0-9a-f]{64}/.test(r.out), r.out);
    return r.out.replaceAll(root, 'ROOT');
  },
  async 'its own environment and input'() {
    const r = await sh('echo "$A|$DSH_X|$TERM"; cat', { env: { A: 'ä b', TERM: 'xterm' }, dshEnv: { DSH_X: 'y' }, stdin: 'one\ntwo 中' });
    assert.equal(r.out, 'ä b|y|xterm\none\ntwo 中');
    const long = 'x'.repeat(300000);
    assert.equal((await sh('wc -c', { stdin: long })).out.trim(), '300000');
    assert.equal((await sh('true', { stdin: long })).exitCode, 0);
  },
  async 'what the modes allow'() {
    const tries = 'for f in ./w /root/w /tmp/w /etc/w /opt/dsh-tools/w; do (echo x > $f) 2>/dev/null && echo "yes $f" || echo "no $f"; done; rm -f ./w /root/w';
    const seen = {};
    for (const mode of ['read-only', 'workspace-write', 'danger-full-access']) seen[mode] = (await sh(tries, { mode })).out.trim().split('\n').map(line => line.split(' ')[0]).join(' ');
    assert.deepEqual(seen, { 'read-only': 'no no yes no no', 'workspace-write': 'yes yes yes no no', 'danger-full-access': 'yes yes yes no no' });
    const denied = await sh('touch /etc/w', { mode: 'workspace-write' });
    assert.deepEqual([denied.exitCode, denied.sandbox.denied], [1, true]);
    assert.equal((await sh('touch /etc/w; true')).sandbox.denied, false);
    assert.deepEqual((await sh('touch /etc/w', { mode: 'danger-full-access' })).sandbox, { mode: 'danger-full-access', denied: false });
    assert.equal((await sh('mount -o remount,rw / 2>&1; echo $?')).out.trim().split('\n').at(-1), '32');
    return (await sh('for p in /proc/[0-9]*; do cat $p/environ 2>/dev/null | tr "\\0" "\\n" | grep -c KEY; done | sort | uniq -c')).out;
  },
  async 'a sandbox that cannot be had'() {
    const wrong = await sh('true', { sandboxPolicy: { mode: 'everything' } });
    assert.equal(wrong.status, 400);
    const folder = await sh('true', { sandboxPolicy: policy('workspace-write', { additionalWritableRoots: ['/no/such'] }) });
    const gone = await sh('true', { workdir: '/no/such' });
    const failed = await sh('echo "bwrap: it broke" >&2; exit 1');
    for (const r of [folder, gone, failed]) assert.ok(r.error, JSON.stringify(r));
    return [folder, gone, failed, await sh('true', { workdir: '/no/such', mode: 'danger-full-access' })].map(({ error, message, subject }) => ({ error, message, subject }));
  },
  async 'long output keeps its end'() {
    const r = await sh('seq 1 60000', { stdoutMaxBytes: 1000 });
    assert.equal(r.result.stdout.truncated, true);
    assert.equal(r.out.length, 1000);
    assert.ok(r.out.endsWith('59999\n60000\n') && r.seen.stdout.endsWith('60000\n'));
    const err = await sh('seq 1 60000 >&2');
    assert.deepEqual([err.result.stderr.truncated, err.err.length], [true, 64000]);
    return [r.result, err.result.stderr.truncated];
  },
  async 'characters stay whole'() {
    const r = await sh('for i in $(seq 40); do printf "中文😀é"; printf "\\xe4"; sleep 0.03; printf "\\xb8\\xad"; done; printf "\\xff\\xe4\\xb8"');
    assert.equal(r.out, '中文😀é中'.repeat(40) + '\ufffd\ufffd');
    if (!print) assert.equal(r.seen.stdout, r.out);
  },
  async 'output comes while it runs'() {
    const r = await sh('echo a; sleep 1; echo b; sleep 1; echo c');
    const times = r.rows.filter(row => row.stream).map(row => row.at);
    assert.equal(times.length, 3);
    assert.ok(times[1] - times[0] > 700 && times[2] - times[1] > 700, String(times));
  },
  async 'its time is up'() {
    let began = Date.now();
    let r = await sh('echo begun; sleep 30', { timeoutMs: 700 });
    assert.deepEqual([r.timedOut, r.aborted, r.out], [true, false, 'begun\n']);
    assert.ok(Date.now() - began < 3000);
    const first = [r.exitCode, r.signal];
    began = Date.now();
    r = await sh('trap "" TERM; echo begun; while :; do sleep 0.2; done', { timeoutMs: 700, mode: 'danger-full-access' });
    assert.deepEqual([r.timedOut, r.signal, r.exitCode], [true, 'SIGKILL', null]);
    assert.ok(Date.now() - began > 3000 && Date.now() - began < 6500, String(Date.now() - began));
    r = await sh('sleep 1.5; echo done', { timeoutMs: 700, onExpiry: 'none' });
    assert.deepEqual([r.timedOut, r.out], [false, 'done\n']);
    assert.ok((await sh('true', { timeoutMs: -1 })).error);
    return first;
  },
  async 'the app hangs up'() {
    for (const mode of ['workspace-write', 'danger-full-access']) {
      const abort = new AbortController();
      const running = sh('echo $$ > pid; sleep 77 & sleep 77; echo late > late', { mode, options: { signal: abort.signal } }).catch(error => error.name);
      assert.ok(await until(() => readFileSync(`${workspace}/pid`, 'utf8').trim()));
      abort.abort();
      assert.equal(await running, 'AbortError');
      assert.ok(await until(async () => (await sh('pgrep -xc sleep', { mode: 'danger-full-access' })).out.trim() === '0', 8), mode);
      rmSync(`${workspace}/pid`);
    }
  },
  async 'what a command leaves running'() {
    const began = Date.now();
    let r = await sh('sleep 60 & echo back');
    const inside = Date.now() - began;
    assert.deepEqual([r.out, r.exitCode], ['back\n', 0]);
    assert.ok(inside < 2500, 'ends with its sandbox: ' + inside);
    r = await sh('nohup sleep 5 >/dev/null 2>&1 & echo back', { mode: 'danger-full-access' });
    assert.equal(r.out, 'back\n');
    assert.equal((await sh('pgrep -xc sleep', { mode: 'danger-full-access' })).out.trim(), '1');
    const held = Date.now();
    r = await sh('sleep 6 & echo back', { mode: 'danger-full-access' });
    assert.equal(r.out, 'back\n');
    assert.ok(Date.now() - held > 2500 && Date.now() - held < 5000, 'output held open: ' + (Date.now() - held));
    await sleep(4500);
    await sh('true');
    if (!print) assert.equal((await sh('ps -eo stat= | grep -c Z', { mode: 'danger-full-access' })).out.trim(), '0', 'zombies');
  },
  async 'many at once'() {
    // Begun one after the other: QEMU's forward keeps only one connection waiting.
    const all = await Promise.all(Array.from({ length: 8 }, (_, i) => sleep(i * 60).then(() => sh(`for k in 1 2 3; do echo ${i}; sleep 0.1; done; seq ${i * 1000}`))));
    all.forEach((r, i) => assert.equal(r.out, `${i}\n`.repeat(3) + Array.from({ length: i * 1000 }, (_, k) => k + 1 + '\n').join('')));
  },
  async 'odd commands'() {
    assert.equal((await sh('kill -SEGV $$', { mode: 'danger-full-access' })).signal, 'SIGSEGV');
    const { exitCode, signal } = await sh('kill -SEGV $$');
    const big = await sh('echo ' + 'x'.repeat(100000) + ' | wc -c');
    assert.equal(big.out.trim(), '100001');
    const huge = await sh(': ' + 'x'.repeat(200000));
    assert.ok(huge.error);
    const zero = await sh('echo a\u0000b');
    assert.ok(zero.error);
    const half = await rows('/shell', `{"command":"printf '\\ud83d'","workdir":${JSON.stringify(workspace)},"sandboxPolicy":${JSON.stringify(policy())}}`);
    assert.equal(half.at(-1).result.stdout.text, '\ufffd');
    return [exitCode, signal, ...[huge, zero].map(({ error, message, subject }) => ({ error, message, subject }))];
  },
  async 'reading a file'() {
    const text = '中文 line\n'.repeat(30000);
    writeFileSync(`${workspace}/long.txt`, text);
    writeFileSync(`${workspace}/empty.txt`, '');
    writeFileSync(`${workspace}/cut.txt`, Buffer.from([0x61, 0xe4, 0xb8]));
    const read = async path => { const all = await rows('/read', { path }); return [all.map(row => row.text ?? '').join(''), all.at(-1).done ?? all.at(-1).error]; };
    assert.deepEqual(await read(`${workspace}/long.txt`), [text, true]);
    assert.deepEqual(await read(`${workspace}/empty.txt`), ['', true]);
    assert.deepEqual(await read(`${workspace}/cut.txt`), ['a\ufffd', true]);
    assert.deepEqual(await read('/no/such'), ['', 'FS_NOT_FOUND']);
    assert.deepEqual(await read('/etc'), ['', 'FS_NOT_REGULAR_FILE']);
    assert.match((await read('/etc/os-release'))[0], /Ubuntu 24\.04/);
    const abort = new AbortController(), response = await post('/read', { path: `${workspace}/long.txt` }, { signal: abort.signal });
    await response.body.getReader().read();
    abort.abort();
    assert.ok(await until(async () => (await sh('pgrep -xc cat', { mode: 'danger-full-access' })).out.trim() === '0', 8));
  },
  async 'searching'() {
    writeFileSync(`${workspace}/a.txt`, 'needle 中\nhay\n');
    const find = argv => rows('/ripgrep', { argv, cwd: workspace, stdoutMaxBytes: 4096, stderrMaxBytes: 4096, graceMs: 1000 });
    const [hit] = await find(['needle', '-n', 'a.txt']);
    assert.deepEqual([hit.outcome, hit.stdout.text, hit.stdout.lossy], [{ exitCode: 0, signal: null }, '1:needle 中\n', false]);
    assert.equal((await find(['nothing-like-it', 'a.txt']))[0].outcome.exitCode, 1);
    const [usage] = await find(['--no-such-flag']);
    assert.equal(usage.outcome.exitCode, 2);
    return [Object.keys(hit).sort(), hit.stdout, usage.stderr.text];
  },
  async 'the clock'() {
    assert.equal((await post('/time', { time: 1900000000.5 })).status, 204);
    assert.equal((await sh('date +%s')).out.trim().slice(0, 9), '190000000');
    for (const time of [-1, 'x', undefined]) assert.equal((await post('/time', { time })).status, 400);
    assert.equal((await post('/time', { time: Date.now() / 1000 })).status, 204);
  },
  async 'requests that are none'() {
    assert.equal(await status('/shell'), 404);
    assert.equal((await post('/nothing', {})).status, 404);
    assert.equal((await post('/shell', 'x'.repeat(1100000))).status, 413);
    const raw = text => new Promise(done => {
      const socket = net.connect(port, '127.0.0.1', () => socket.write(text));
      let got = '';
      socket.on('data', chunk => { got += chunk; }).on('error', () => {}).on('close', () => done(got.split('\r\n')[0]));
      setTimeout(() => socket.destroy(), 3000);
    });
    assert.match(await raw(`POST /shell HTTP/1.1\r\nAuthorization: Bearer ${key}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n`), / 413 /);
    assert.equal(await raw('x'.repeat(20000)), '');
    await raw('GET /ready HTTP/1.1\r\n');
    assert.equal(await status('/ready'), 204);
    // From inside the machine nobody gets an answer, the key in hand or not.
    const inside = await sh(`curl -s -m 3 -o /dev/null -w '%{http_code}' -H 'Authorization: Bearer ${key}' http://10.0.2.15:3080/ready`, { mode: 'danger-full-access' });
    assert.equal(inside.out, '000');
  },
  async 'what the phone changes is seen'() {
    writeFileSync(`${workspace}/live.txt`, 'before');
    assert.equal((await sh('cat live.txt')).out, 'before');
    writeFileSync(`${workspace}/live.txt`, 'after!');
    assert.equal((await sh('cat live.txt; echo guest > guest.txt')).out, 'after!');
    assert.equal(readFileSync(`${workspace}/guest.txt`, 'utf8'), 'guest\n');
    assert.ok(JSON.parse((await sh('cat /run/dsh-renew', { mode: 'danger-full-access' })).out).ff.count > 0);
  },
  async 'a system disk made writable is said'() {
    const r = await sh('mount -o remount,rw / && echo ok; mount -o remount,ro /; mount -o remount,rw /', { mode: 'danger-full-access' });
    assert.deepEqual([r.out, r.systemWritable], ['ok\n', true]);
    assert.equal((await sh('mount -o remount,ro /', { mode: 'danger-full-access' })).systemWritable, false);
  },
  async 'out of memory is said'() {
    const r = await sh(`python3 -c "x = []
while True: x.append(b'x' * (40 << 20))"`);
    assert.equal(r.outOfMemory, true, JSON.stringify(r.result));
    assert.equal((await sh('echo still here')).out, 'still here\n');
  },
};

const booted = Date.now();
assert.ok(await until(async () => await status('/ready') === 409), 'the service did not come up:\n' + readFileSync(`${root}/serial.log`, 'utf8').slice(-2000));
console.error(`up after ${Date.now() - booted} ms`);
let failed = 0;
for (const [name, run] of Object.entries(cases)) {
  if (!only.test(name) && !/first request/.test(name)) continue;
  const began = Date.now();
  try {
    const said = await run();
    if (print) console.log(JSON.stringify([name, said ?? null]));
    console.error(`ok   ${name} (${Date.now() - began} ms)`);
  } catch (error) {
    failed++;
    if (print) console.log(JSON.stringify([name, 'failed']));
    console.error(`FAIL ${name}\n${String(error.message).slice(0, 1200)}`);
  }
}
if (failed) console.error(readFileSync(`${root}/serial.log`, 'utf8').split('\n').filter(line => /DSH_|panic/.test(line)).slice(-12).join('\n'));
process.exit(failed ? 1 : 0);
