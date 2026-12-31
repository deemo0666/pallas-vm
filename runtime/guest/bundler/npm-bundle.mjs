// Makes npm one file. An ordinary command loads three hundred modules, and under the phone's
// interpreter finding them (path arithmetic, stat, package.json lookups) costs about as much as
// running them. The npm folder stays on the tool volume beside the bundle: lifecycle scripts,
// node-gyp, the help pages and `npm_execpath` still use it.
//   node npm-bundle.mjs <npm folder> <output file> <folder npm has in the guest>
import { build } from 'esbuild';
import { readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, relative } from 'node:path';

const [root, outfile, installed] = process.argv.slice(2);
// Files that look for something beside themselves on disk. They are told where they were.
const PLACED = [
  'lib/npm.js',
  'node_modules/@npmcli/arborist/lib/debug.js',
  'node_modules/@npmcli/run-script/lib/set-path.js',
  'node_modules/init-package-json/lib/init-package-json.js',
  'node_modules/write-file-atomic/lib/index.js',
];
// Every line that depends on where its file is. A new npm that adds one must be looked at.
const KNOWN = {
  'bin/npx-cli.js': ["require.resolve('./npm-cli.js')"],
  'lib/cli.js': ["resolve(__dirname, 'cli/entry.js')"],
  'lib/npm.js': ['npmRoot = dirname(__dirname)'],
  'node_modules/@npmcli/arborist/lib/debug.js': ["resolve(__dirname, '..')"],
  'node_modules/@npmcli/config/lib/definitions/definitions.js': ["require.resolve('node-gyp/bin/node-gyp.js')"],
  'node_modules/@npmcli/run-script/lib/make-spawn-args.js': ["require.resolve('node-gyp/bin/node-gyp.js')"],
  'node_modules/@npmcli/run-script/lib/set-path.js': ["resolve(__dirname, '../lib/node-gyp-bin')"],
  'node_modules/init-package-json/lib/init-package-json.js': ["require.resolve('./default-input.js')"],
  // A sandbox for the questions `npm init` asks: these are its own variables, set from a file name.
  'node_modules/promzard/lib/index.js': ['this.#ctx.__filename = this.#file', 'this.#ctx.__dirname = dirname(this.#file)',
    'this.#ctx.require.resolve = (p) => Module._resolveFilename(p, mod)'],
  'node_modules/write-file-atomic/lib/index.js': ['.update(__filename)'],
};
const SENSITIVE = /[^\n]*(?:__dirname|__filename|require\.resolve|import\.meta|require\.main|module\.parent|process\.mainModule|require\.cache|module\.paths)[^\n]*/g;
// Computed requires. The commands are bundled by pattern; the other reads npm's own package.json by its full path.
const COMPUTED = /(?<![\w.$])(?:require|import)\(\s*(?!['")])[^)\n]*\)/g;
const EXPECTED_COMPUTED = {
  'lib/cli.js': ['require(cliEntry)'],
  'lib/npm.js': ['require(`./commands/${command}`)'],
  'node_modules/@npmcli/config/lib/index.js': ["require(join(this.npmPath, 'package.json')"],
};
const seen = { placed: new Set(), computed: new Set() };

/** Replaces the one occurrence of `from`, or stops the build. */
function swap(source, from, to, file) {
  if (source.split(from).length !== 2) throw Error(`Expected exactly one ${JSON.stringify(from)} in ${file}`);
  return source.replace(from, to);
}

const result = await build({
  stdin: {
    // npx is npm with its arguments rearranged; the wrapper scripts name which one they are.
    contents: "if (process.argv[2] === '--dsh-npx') {\n  process.argv.splice(2, 1)\n  require('./npx-cli.js')\n} else {\n  require('./npm-cli.js')\n}\n",
    resolveDir: join(root, 'bin'),
    sourcefile: 'dsh-entry.js',
  },
  // Module names in the output are relative to this, not to wherever the build happens to run.
  absWorkingDir: root,
  outfile,
  bundle: true,
  platform: 'node',
  format: 'cjs',
  target: 'node24',
  logLevel: 'warning',
  logOverride: { 'require-resolve-not-external': 'silent' },
  metafile: true,
  plugins: [{
    name: 'npm',
    setup(build) {
      build.onLoad({ filter: /\.[cm]?js$/ }, args => {
        const file = relative(root, args.path);
        let source = readFileSync(args.path, 'utf8');
        const known = KNOWN[file] ?? [];
        const stray = (source.match(SENSITIVE) ?? []).filter(line => line.length < 400 && !known.some(part => line.includes(part)));
        if (stray.length) throw Error(`${file} depends on its place on disk in a way the bundle does not know:\n${stray.join('\n')}`);
        const computed = (source.match(COMPUTED) ?? []).filter(call => !/^(?:require|import)\(\s*\/\*/.test(call));
        const expected = EXPECTED_COMPUTED[file] ?? [];
        const unknown = computed.filter(call => !expected.some(start => call.startsWith(start)));
        if (unknown.length && !file.includes('.min.')) throw Error(`${file} loads a module by a computed name: ${unknown.join(', ')}`);
        if (expected.length) seen.computed.add(file);
        if (file === 'lib/cli.js') {
          source = swap(source, "const cliEntry = require('node:path').resolve(__dirname, 'cli/entry.js')\n", '', file);
          source = swap(source, 'require(cliEntry)', "require('./cli/entry.js')", file);
        }
        // esbuild bundles a pattern only with the extension spelled out.
        if (file === 'lib/npm.js') source = swap(source, 'require(`./commands/${command}`)', 'require(`./commands/${command}.js`)', file);
        if (file === 'bin/npx-cli.js') source = swap(source, "require.resolve('./npm-cli.js')", JSON.stringify(join(installed, 'bin/npm-cli.js')), file);
        if (file === 'node_modules/init-package-json/lib/init-package-json.js') {
          source = swap(source, "require.resolve('./default-input.js')", "require('node:path').join(__dirname, 'default-input.js')", file);
        }
        if (PLACED.includes(file)) {
          seen.placed.add(file);
          const place = join(installed, file);
          // On one line, so that line numbers in stack traces stay those of the file.
          source = `var __filename = ${JSON.stringify(place)}, __dirname = ${JSON.stringify(dirname(place))}; ` + source;
        }
        return source === readFileSync(args.path, 'utf8') ? undefined : { contents: source, loader: 'js' };
      });
    },
  }],
});
for (const file of PLACED) if (!seen.placed.has(file)) throw Error(`${file} is no longer part of npm; update npm-bundle.mjs`);
for (const file of Object.keys(EXPECTED_COMPUTED)) if (!seen.computed.has(file)) throw Error(`${file} is no longer part of npm; update npm-bundle.mjs`);
// esbuild escapes everything outside ASCII except in the comments it keeps. Without those few
// characters V8 holds the source at one byte a character instead of two.
writeFileSync(outfile, readFileSync(outfile, 'utf8').replace(/[^\x00-\x7f]/g, '?'));
const inputs = Object.keys(result.metafile.inputs);
if (!inputs.some(name => name.endsWith('lib/commands/install.js')) || !inputs.some(name => name.endsWith('lib/commands/ci.js'))) {
  throw Error('The npm commands were not bundled');
}
