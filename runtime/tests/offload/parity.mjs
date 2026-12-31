// Offload regression and timing on this Mac.
//
//   node parity.mjs [--qemu PATH] [--only REGEX] [--reps N] [--timing]
//
// Boots Embedded/Build/LinuxTools under QEMU with a scratch workspace, installs the guest stand-in
// (.build/offload/.../dsh-offload) into the workspace and starts the engine's offload server
// (engine/offload.mjs) with the native side as a command (.build/search-mac/release/dsh-offload-native).
// Every case runs twice in the guest's bash: with NO_OFFLOAD=1 (the real program) and offloaded.
// Exit code, stdout and stderr must be identical, and cases marked native must really have run
// natively (the server's log says so). --timing prints the median time of both for each case.
import { spawn, execFileSync } from 'node:child_process';
import { cpSync, mkdirSync, rmSync, writeFileSync, existsSync, copyFileSync } from 'node:fs';
import { boot } from './guest.mjs';
import { tmpdir } from 'node:os';
import { createOffload } from '../../engine/offload.mjs';

const repo = new URL('../../../', import.meta.url).pathname;
const args = process.argv.slice(2);
const opt = (name, fallback) => { const i = args.indexOf(name); return i < 0 ? fallback : args[i + 1]; };
const qemu = opt('--qemu', 'qemu-system-aarch64');
const only = opt('--only') && new RegExp(opt('--only'));
const reps = Number(opt('--reps', 1));
const timing = args.includes('--timing');
// --installed: use the stand-ins in the image (/opt/dsh-tools/offload, first on PATH) instead of a copy.
const installed = args.includes('--installed');
const images = opt('--images', `${repo}Embedded/Build/LinuxTools`);
// Outside any git checkout: ripgrep looks for .git and ignore files above the workspace, and on
// the phone there are none there.
const scratch = opt('--scratch', `${tmpdir()}/dsh-offload-test`);
const workspace = `${scratch}/ws/Documents/workspace`;
const wrapper = `${repo}.build/offload/aarch64-unknown-linux-musl/release/dsh-offload`;
const nativeTool = `${repo}.build/search-mac/release/dsh-offload-native`;
for (const file of [wrapper, nativeTool]) if (!existsSync(file)) throw Error('build first: ' + file);

// The corpus: real sources plus the awkward cases. What only the guest can make (links, nodes)
// is made from inside it below.
rmSync(`${scratch}/ws`, { recursive: true, force: true });
const t = `${workspace}/t`;
mkdirSync(`${t}/sub/deep`, { recursive: true });
mkdirSync(`${t}/.hidden`, { recursive: true });
mkdirSync(`${t}/node_modules/pkg`, { recursive: true });
mkdirSync(`${t}/empty-dir`, { recursive: true });
cpSync(`${repo}Embedded/engine`, `${t}/src/engine`, { recursive: true });
cpSync(`${repo}Embedded/native`, `${t}/src/native`, { recursive: true, filter: p => !p.includes('/target') });
for (const f of ['ChatSteps.swift', 'Conversation.swift', 'MessageBubble.swift', 'Transcript.swift']) copyFileSync(`${repo}App/${f}`, `${t}/src/${f}`);
writeFileSync(`${t}/a.txt`, 'hello world\nfoo bar\nHello World\nfunc main() {}\n  TODO: fix\nfoofoo\nbar foo baz\n\nlast line\n');
writeFileSync(`${t}/noeol.txt`, 'one foo\ntwo\nthree foo');
writeFileSync(`${t}/crlf.txt`, 'foo\r\nbar\r\nfoo bar\r\n');
writeFileSync(`${t}/empty.txt`, '');
writeFileSync(`${t}/with space.txt`, 'foo in a spaced name\n');
writeFileSync(`${t}/sub/deep/x.md`, '# Title\nfoo\nimport x from "y"\n');
writeFileSync(`${t}/sub/b.TXT`, 'FOO upper\n');
writeFileSync(`${t}/.hidden/h.txt`, 'foo hidden\n');
writeFileSync(`${t}/node_modules/pkg/index.js`, 'module.exports = "foo";\nrequire("bar");\n');
writeFileSync(`${t}/.gitignore`, 'node_modules/\n*.log\n');
writeFileSync(`${t}/debug.log`, 'foo in a log\n');
writeFileSync(`${t}/bin.dat`, Buffer.concat([Buffer.from('foo\n'), Buffer.alloc(8), Buffer.from('more foo\n')]));
writeFileSync(`${t}/bin-nomatch.dat`, Buffer.concat([Buffer.from('nothing\n'), Buffer.alloc(8)]));
writeFileSync(`${t}/名字.txt`, 'unicode name foo\n');
writeFileSync(`${t}/ctx.txt`, Array.from({ length: 40 }, (_, i) => (i % 7 === 3 ? `match ${i}` : `line ${i}`)).join('\n') + '\n');
writeFileSync(`${t}/regex.txt`, 'abc\naaab\nab+c\na.c\naXc\n123\n12\n(ab)\nabab\nx$y\n*star\nend$\n^caret\nfoo_bar foo-bar\nword wordy\n');
execFileSync('/bin/sh', ['-c', `head -c 20000000 /dev/urandom > '${workspace}/big.bin'`]);
mkdirSync(`${workspace}/.dsh-offload`, { recursive: true });
copyFileSync(wrapper, `${workspace}/.dsh-offload/dsh-offload`);

const log = [];
const offload = createOffload({
  host: '10.0.2.2',
  log: line => log.push(line),
  run: (request, cancel) => new Promise((resolve, reject) => {
    const child = spawn(nativeTool, [], { stdio: ['pipe', 'pipe', 'inherit'] });
    const chunks = [];
    child.stdout.on('data', c => chunks.push(c));
    child.on('error', reject);
    child.on('exit', () => resolve(Buffer.concat(chunks)));
    child.stdin.end(request);
  }),
});

const vm = await boot({ qemu, images, workspace, scratch: `${scratch}/vm` });
console.log(`guest ready in ${Math.round(vm.ready)} ms (${qemu})`);
const setup = await vm.sh(installed ? `cd t && ln -s a.txt link.txt && ln -s sub linkdir && mkfifo fifo && echo ok && ls /opt/dsh-tools/offload >&2` : `cd .dsh-offload && for n in rg grep find sha256sum sha1sum sha512sum md5sum; do ln -sf dsh-offload $n; done &&
  cd ../t && ln -s a.txt link.txt && ln -s sub linkdir && mkfifo fifo && echo ok`);
if (!setup.stdout.includes('ok')) throw Error('setup failed: ' + setup.stderr);

const N = 'native', A = 'any';
const cases = [
  // find
  [N, 'find .'], [N, 'find . -name "*.js"'], [N, 'find src -maxdepth 1 -type d'], [N, 'find . -iname "*.txt"'],
  [N, 'find . -path "*node_modules*" -prune -o -type f -name "*.js" -print'], [N, 'find . -type l'], [N, 'find . -empty'],
  [N, 'find nonexistent'], [N, 'find . -name a.txt -o -name x.md'], [N, 'find . \\( -name "*.cjs" -o -name "*.mjs" \\) -print0 | tr "\\0" "\\n"'],
  [N, 'find "$PWD/sub" -name "*.md"'], [N, 'find . -mindepth 2 -name "*.txt"'], [N, 'find . -depth -name "*.md"'], [N, 'find . ! -name "*.txt" -type f'],
  [N, 'find sub src/native -type f | head -3'], [N, 'find . -not -path "./src/*" -type f -name "*.txt"'], [N, 'find .. -maxdepth 1 -name t'],
  [N, 'find . -name "*.swift" -quit'], [N, 'find . -type f -name "[ab]*"'], [A, 'find . -name "*.txt" -maxdepth 1'], [A, 'find . -newer a.txt'],
  [A, 'find / -maxdepth 1 -name tmp'], [A, 'find . -exec echo {} \\;'], [N, 'find . -type f -name fifo'], [N, 'find . -type d -name "empty*" -empty'], [N, 'find link.txt linkdir -maxdepth 1'], [N, 'find linkdir/ -name "*.md"'], [N, 'find sub/ -name sub'], [N, 'find sub// -type f'], [N, 'find ./ -maxdepth 1 -name "*.txt"'], [N, 'sha256sum link.txt'], [N, 'grep -n foo linkdir/../a.txt'],
  // grep
  [N, 'grep -r foo .'], [N, 'grep -rn foo'], [N, 'grep -rl import src'], [N, 'grep -rc TODO .'], [N, 'grep -ri "hello world" .'],
  [N, 'grep -rw foo .'], [N, 'grep -rE "foo|bar" a.txt sub'], [N, 'grep -rF ".*" .'], [N, 'grep -rn --include="*.swift" "struct "'],
  [N, 'grep -r --exclude-dir=node_modules require'], [N, 'grep -v foo a.txt'], [N, 'grep -n -C2 match ctx.txt'], [N, 'grep -m2 -A3 match ctx.txt'],
  [N, 'grep -B1 -n match ctx.txt a.txt'], [N, 'grep foo a.txt noeol.txt crlf.txt'], [N, 'grep foo sub'], [N, 'grep foo missing.txt a.txt'],
  [N, 'grep -rh foo sub'], [N, 'grep -rL foo .'], [N, 'grep -q foo a.txt; echo $?'], [N, 'grep "a\\+b" regex.txt'], [N, 'grep "\\(ab\\)*c" regex.txt'],
  [N, 'grep "[[:digit:]]\\{3\\}" regex.txt'], [N, 'grep "^a" regex.txt'], [N, 'grep "y$" regex.txt'], [N, 'grep -e abc -e 12 regex.txt'],
  [N, 'grep -E "^(ab)+$" regex.txt'], [N, 'grep -E "a{2,}" regex.txt'], [N, 'grep "x\\$y" regex.txt'], [N, 'grep "*star" regex.txt'],
  [N, 'grep -x abc regex.txt'], [N, 'grep -w word regex.txt'], [N, 'grep -wi FOO a.txt'], [N, 'grep "\\<foo" regex.txt'], [N, 'grep "\\bbar\\b" regex.txt'],
  [N, 'grep -c "" a.txt noeol.txt empty.txt'], [N, 'grep -r foo bin-nomatch.dat a.txt'], [N, 'grep -r foo bin.dat'], [N, 'grep -c foo bin.dat a.txt'], [N, 'grep -l more bin.dat'], [N, 'grep -rI foo .'], [N, 'grep -v zzz bin.dat'], [N, 'grep -r foo . > /dev/null; echo $?'], [N, 'grep -a foo bin.dat | od -c | head -3'], [N, 'grep --binary-files=without-match -c foo bin.dat'], [N, 'grep -rn foo "with space.txt" 名字.txt'],
  [N, 'grep -rn func src | head -3'], [A, 'grep -rn foo . > out.txt; echo $?; cat out.txt | wc -l; rm out.txt'], [A, 'grep -o foo a.txt'],
  [A, 'echo foo | grep foo'], [A, 'grep "\\(a\\)\\1" regex.txt'], [N, 'grep -rn "fo[o]" --include=*.txt'], [N, 'grep -rl --include="*.swift" import src'], [N, 'grep -r --exclude="*.txt" foo sub .hidden'], [A, 'grep -r --exclude-dir=deep foo sub'], [A, 'grep --include="*.md" foo a.txt'], [N, 'grep -s foo missing.txt; echo $?'],
  [N, 'grep foo link.txt a.txt'], [N, 'grep -r foo linkdir'], [N, 'grep -i "[A-Z]oo" a.txt'], [N, 'grep "fo." /root/workspace/t/a.txt'],
  [N, 'grep -n "" crlf.txt'], [A, 'grep -rlZ foo . | tr "\\0" "\\n"'],
  // rg (S: parallel, compared line by line in sorted order)
  ['S', 'rg foo'], ['S', 'rg -n foo'], ['S', 'rg -i hello'], ['S', 'rg -l import'], ['S', 'rg -c foo'], ['S', 'rg -w foo'],
  ['S', 'rg -F ".*"'], ['S', 'rg -t js require'], ['S', 'rg -g "*.txt" foo'], ['S', 'rg --files'], ['S', 'rg --hidden foo'],
  ['S', 'rg --no-ignore foo'], ['S', 'rg -uu foo'], ['S', 'rg foo sub a.txt'], [N, 'rg -C1 match ctx.txt'], [N, 'rg -A2 -m2 match ctx.txt'],
  [N, 'rg foo missing.txt a.txt'], [N, 'rg -e foo -e bar a.txt'], [N, 'rg -o "fo+" a.txt'], [N, 'rg -r X foo a.txt'], ['S', 'rg --count-matches foo'],
  [N, 'rg -v foo a.txt'], [N, 'rg foo link.txt'], ['S', 'rg foo linkdir'], [A, 'rg -L foo'], [A, 'rg -P "foo(?=bar)" a.txt'], [A, 'echo foo | rg foo'],
  [N, 'rg foo /root/workspace/t/a.txt'], ['S', 'rg -S Foo'], [N, 'rg --sort path foo'], [N, 'rg foo bin.dat'], [N, 'rg -a foo bin.dat | od -c | head -2'],
  ['S', 'rg --binary foo'], [A, 'rg -z foo'], [N, 'rg --type-list | head -3'], [N, 'rg -j1 foo'], ['S', 'rg foo > out.txt; echo $?; sort out.txt; rm out.txt'],
  ['S', 'rg --heading foo'], ['S', 'rg -N foo'], ['S', 'rg --max-depth 1 foo'], ['S', 'rg foo .'], ['S', 'rg foo ./sub'], [N, 'rg zzzz_nothing; echo $?'],
  [N, 'rg -q foo; echo $?'], ['S', 'rg --files -g "*.md"'], ['S', 'rg --files sub src/native'], [N, 'rg "\\bfoo\\b" regex.txt'], [N, 'rg "(" a.txt'],
  [N, 'rg --json foo a.txt | grep -c "\"type\":\"match\""'], ['S', 'rg -l "" --files-without-match'], ['S', 'rg --vimgrep foo'], [A, 'rg --version'],
  [N, 'rg foo .. --max-depth 0'], ['S', 'rg -g "!*.js" require'], ['S', 'rg -tswift "struct "'], [N, 'cd sub && rg foo'], ['S', 'rg 名字 . ; rg foo 名字.txt'],
  // hashes
  [N, 'sha256sum ../big.bin a.txt'], [N, 'sha256sum missing a.txt; echo $?'], [N, 'md5sum -b a.txt noeol.txt'], [N, 'sha1sum --tag a.txt'],
  [N, 'sha512sum sub/deep/x.md'], [N, 'sha256sum sub'], [N, 'sha256sum -z a.txt | tr "\\0" "\\n"'], [A, 'cat a.txt | sha256sum'], [A, 'sha256sum -c /dev/null'],
  [N, 'sha256sum "with space.txt"'],
];

const median = list => [...list].sort((a, b) => a - b)[Math.floor(list.length / 2)];
let failures = 0, nativeCount = 0, timed = [];
const env = { DSH_OFFLOAD: '' };
for (const [expect, command] of cases) {
  if (only && !only.test(command)) continue;
  const grant = await offload.grant(workspace);
  const run = async extra => {
    const times = [];
    let r;
    for (let i = 0; i < reps; i++) {
      r = await vm.sh(`${installed ? (extra ? 'export ' + extra : '') : `export PATH=${workspace}/.dsh-offload:$PATH ${extra}`}\ns=$(date +%s%N)\n${command}\nst=$?\ne=$(date +%s%N); echo "@@$(( (e - s) / 1000000 ))" >&2; exit $st`,
        { workdir: t, env: { DSH_OFFLOAD: grant.value } });
      times.push(Number((r.stderr.match(/@@(\d+)\n?$/) ?? [])[1]));
      r.stderr = r.stderr.replace(/@@\d+\n?$/, '');
    }
    return { ...r, ms: median(times) };
  };
  const real = await run('NO_OFFLOAD=1');
  const mark = log.length;
  const fast = await run('');
  grant.revoke();
  const lines = log.slice(mark);
  const ran = lines.some(l => / ran in /.test(l));
  const sorted = text => text.split('\n').sort().join('\n');
  const same = real.exitCode === fast.exitCode && real.stderr === fast.stderr &&
    (expect === 'S' || (expect === A && command.startsWith('rg')) ? sorted(real.stdout) === sorted(fast.stdout) : real.stdout === fast.stdout);
  const ok = same && (expect === A || ran);
  if (ran) nativeCount += 1;
  if (!ok) failures += 1;
  const label = `${ok ? 'ok  ' : 'FAIL'} ${ran ? 'native ' : 'linux  '} ${command}`;
  console.log(timing ? `${label}  [${real.ms} ms -> ${fast.ms} ms]` : label);
  if (timing) timed.push({ command, linux: real.ms, offloaded: fast.ms, native: ran });
  if (!ok) {
    if (!same) {
      console.log(`  exit ${real.exitCode} vs ${fast.exitCode}`);
      if (real.stdout !== fast.stdout) console.log('  stdout linux:\n' + real.stdout.slice(0, 800) + '\n  stdout offloaded:\n' + fast.stdout.slice(0, 800));
      if (real.stderr !== fast.stderr) console.log('  stderr linux:\n' + real.stderr.slice(0, 500) + '\n  stderr offloaded:\n' + fast.stderr.slice(0, 500));
    }
    for (const l of lines) console.log('  ' + l);
  }
}
console.log(`${failures} failed, ${nativeCount} ran natively`);
if (timing) writeFileSync(`${scratch}/timing.json`, JSON.stringify(timed, null, 1));
vm.stop();
offload.close();
process.exit(failures ? 1 : 0);
