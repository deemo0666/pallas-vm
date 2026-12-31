// node mac-bench.mjs --qemu PATH --corpus DIR [--reps N]
// Runs phone-bench.sh (the same script used on the phone) in the guest booted on this Mac, with the
// engine's offload server and the native side as a command, and prints phone-bench.txt.
import { spawn } from 'node:child_process';
import { cpSync, copyFileSync, mkdirSync, rmSync, readFileSync, existsSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { boot } from './guest.mjs';
import { createOffload } from '../../engine/offload.mjs';

const repo = new URL('../../../', import.meta.url).pathname;
const args = process.argv.slice(2);
const opt = (name, fallback) => { const i = args.indexOf(name); return i < 0 ? fallback : args[i + 1]; };
const qemu = opt('--qemu', 'qemu-system-aarch64');
const corpus = opt('--corpus');
const reps = opt('--reps', '3');
const scratch = `${tmpdir()}/dsh-offload-bench`;
const workspace = `${scratch}/ws/Documents/workspace`;
const nativeTool = `${repo}.build/search-mac/release/dsh-offload-native`;
rmSync(`${scratch}/ws`, { recursive: true, force: true });
mkdirSync(workspace, { recursive: true });
cpSync(corpus, `${workspace}/corpus`, { recursive: true });
execFileSync('/bin/sh', ['-c', `head -c 20000000 /dev/urandom > '${workspace}/big.bin'`]);
copyFileSync(new URL('phone-bench.sh', import.meta.url).pathname, `${workspace}/phone-bench.sh`);
const offload = createOffload({
  run: (request) => new Promise((resolve, reject) => {
    const child = spawn(nativeTool, [], { stdio: ['pipe', 'pipe', 'inherit'] });
    const chunks = [];
    child.stdout.on('data', c => chunks.push(c));
    child.on('error', reject);
    child.on('exit', () => resolve(Buffer.concat(chunks)));
    child.stdin.end(request);
  }),
});
const vm = await boot({ qemu, images: `${repo}Embedded/Build/LinuxTools`, workspace, scratch: `${scratch}/vm` });
console.log(`ready ${Math.round(vm.ready)} ms`);
const grant = await offload.grant(workspace);
for (const part of ['step1', 'linux', 'native']) {
  const r = await vm.sh(`bash phone-bench.sh ${reps} ${part}`, { env: { DSH_OFFLOAD: grant.value }, timeoutMs: 1800000 });
  if (r.exitCode !== 0) console.log(part, 'exit', r.exitCode, r.stderr.slice(-500));
}
console.log(readFileSync(`${workspace}/phone-bench.txt`, 'utf8'));
vm.stop();
offload.close();
