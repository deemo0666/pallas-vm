// node compare.mjs <corpus dir> <guest service port> <dsh-search binary> [key]
// Runs every line of queries.txt through the guest's ripgrep (POST /ripgrep) and through the
// native search, and reports where exit code, file list or match records differ.
import { execFileSync, spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
const [corpus, port, binary, key = '0123456789abcdef'.repeat(4)] = process.argv.slice(2);
const headers = { authorization: 'Bearer ' + key, 'content-type': 'application/json' };
const guest = async argv => {
  const r = await fetch(`http://127.0.0.1:${port}/ripgrep`, { method: 'POST', headers,
    body: JSON.stringify({ argv, cwd: corpus, stdoutMaxBytes: 4e6, stderrMaxBytes: 64000, graceMs: 1000 }) });
  const row = JSON.parse(await r.text());
  return { code: row.outcome.exitCode, stdout: row.stdout.text, stderr: row.stderr.text };
};
const native = argv => {
  const r = spawnSync(binary, argv, { cwd: corpus, encoding: 'utf8', maxBuffer: 1e8 });
  return { code: r.status, stdout: r.stdout, stderr: r.stderr };
};
// Match records only, in a stable order: ripgrep searches files in parallel, and timings differ.
const records = text => text.split('\n').filter(Boolean).map(line => JSON.parse(line)).filter(row => row.type === 'match')
  .map(row => JSON.stringify(row.data)).sort().join('\n');
let different = 0, n = 0;
for (const line of readFileSync(new URL('queries.txt', import.meta.url), 'utf8').split('\n').filter(Boolean)) {
  const argv = line.split('\t').map(arg => arg.replace(/^ABS/, corpus));
  const [a, b] = [await guest(argv), native(argv.slice(1))];
  const json = argv.includes('--json');
  const same = a.code === b.code && (json ? records(a.stdout) === records(b.stdout) : a.stdout === b.stdout) &&
    (a.code !== 2 || a.stderr.split('\n')[0] === b.stderr.split('\n')[0]);
  n += 1;
  if (same) continue;
  different += 1;
  console.log(`DIFFERENT: ${argv.slice(1).join(' ')}\n  guest  ${a.code} ${JSON.stringify((json ? records(a.stdout) : a.stdout).slice(0, 600))} ${JSON.stringify(a.stderr.slice(0, 300))}\n  native ${b.code} ${JSON.stringify((json ? records(b.stdout) : b.stdout).slice(0, 600))} ${JSON.stringify(b.stderr.slice(0, 300))}`);
}
console.log(`${n - different} of ${n} queries agree`);
process.exit(different ? 1 : 0);
