// Run a project entry point with its locked dependencies, in this same Node process.
const fs = require('node:fs');
const path = require('node:path');
const { createHash } = require('node:crypto');
const { spawnSync } = require('node:child_process');

const modules = 'node_modules';
const receipt = '.dsh-install-v1';
const stamp = path.join(modules, receipt);
const prefix = path.dirname(path.dirname(process.execPath));
// The tool volume's launcher: it loads npm from the bytecode made with the image.
const npm = '/opt/dsh-tools/bin/npm';

function optional(file) {
  try {
    return fs.readFileSync(file, 'utf8');
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
    return '';
  }
}

function inputs() {
  const manifest = fs.readFileSync('package.json', 'utf8');
  const lockName = fs.existsSync('npm-shrinkwrap.json') ? 'npm-shrinkwrap.json' : 'package-lock.json';
  const lock = fs.readFileSync(lockName, 'utf8');
  const packages = JSON.parse(lock).packages;
  const project = JSON.parse(manifest);
  const config = Object.entries(process.env).filter(([key]) => /^npm_config_/i.test(key)).sort();
  const rc = ['.npmrc', path.join(process.env.HOME, '.npmrc'), path.join(prefix, 'etc/npmrc'),
    path.join(prefix, 'lib/node_modules/npm/npmrc')].map(optional);
  // Local dependencies, lifecycle scripts and custom installation profiles can
  // depend on state outside the lock and installed tree. Let npm handle them.
  const simple = packages && !project.workspaces &&
    !Object.keys(project.scripts || {}).some(k => /^(predependencies|postdependencies|preinstall|install|postinstall|prepublish|preprepare|prepare|postprepare|dependencies)$/.test(k)) &&
    Object.entries(packages).every(([name, p]) => !name ||
      (/^https:\/\//.test(p.resolved) && p.integrity && !p.link && !p.hasInstallScript)) &&
    config.every(([k]) => /^npm_config_(cache|offline|audit|fund)$/i.test(k)) &&
    rc.every(s => s.split(/\r?\n/).every(line => /^\s*(?:$|[#;]|(?:cache|prefix|registry|update-notifier|fund|audit)\s*=)/.test(line)));
  const profile = [manifest, lockName, lock, process.version, process.arch, process.platform,
    process.env.NODE_ENV, process.env.NODE_OPTIONS, rc, config,
    optional(path.join(prefix, 'lib/node_modules/npm/package.json'))];
  return simple ? createHash('sha256').update(JSON.stringify(profile)).digest('hex') : null;
}

function tree() {
  const hash = createHash('sha256');
  function visit(dir) {
    for (const name of fs.readdirSync(dir).sort()) {
      if (dir === modules && name === receipt) continue;
      const file = path.join(dir, name);
      const stat = fs.lstatSync(file);
      hash.update(JSON.stringify([file, stat.mode]));
      if (stat.isDirectory()) visit(file);
      else if (stat.isFile()) hash.update(createHash('sha256').update(fs.readFileSync(file)).digest());
      else if (stat.isSymbolicLink()) hash.update(JSON.stringify(fs.readlinkSync(file)));
      else throw new Error('Unsupported installed file: ' + file);
    }
  }
  visit(modules);
  return hash.digest('hex');
}

function run() {
  if (!process.argv[2]) throw new Error('Usage: dsh-node <script> [args...]');
  const key = inputs();
  const saved = optional(stamp).split('\n');
  if (!key || saved[0] !== key || saved[1] !== tree()) {
    fs.rmSync(stamp, { force: true });
    const install = spawnSync(npm, ['ci'], { stdio: 'inherit' });
    if (install.error) throw install.error;
    if (install.status !== 0) process.exit(install.status ?? 1);
    if (inputs() !== key) throw new Error('Dependency inputs changed during npm ci');
    if (key && fs.existsSync(modules)) fs.writeFileSync(stamp, key + '\n' + tree());
  }
  process.argv.splice(1, 1);
  process.argv[1] = path.resolve(process.argv[1]);
  require('node:module').runMain();
}
run();
