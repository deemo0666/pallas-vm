import { randomBytes } from 'node:crypto';
import { appendFileSync } from 'node:fs';
import http from 'node:http';
import { homedir } from 'node:os';
import { setTimeout as sleep } from 'node:timers/promises';
import { createOffload } from './offload.mjs';
import P from './prompts/linux.cjs';

function sliceUtf8Safe(buffer, offset) {
  let start = Math.max(0, offset);
  // Skip any leading UTF-8 continuation bytes (10xxxxxx) left behind by truncation.
  let skipped = 0;
  while (start < buffer.length && skipped < 3 && (buffer[start] & 0xc0) === 0x80) {
    start += 1;
    skipped += 1;
  }
  return buffer.subarray(start);
}

function output(limit) {
  let bytes = Buffer.alloc(0);
  let end = 0;
  return {
    append(chunk) {
      const data = Buffer.from(chunk.text);
      bytes = chunk.lossy ? data : Buffer.concat([bytes, data]);
      if (bytes.length > limit) bytes = sliceUtf8Safe(bytes, bytes.length - limit);
      end = chunk.nextOffset;
    },
    readFrom(offset) {
      const start = end - bytes.length;
      return { text: sliceUtf8Safe(bytes, offset - start).toString('utf8'), nextOffset: end, lossy: offset < start };
    },
  };
}

// DSH_IOS_BENCH=1: when a command asked for the machine, got it and ended, beside start.cjs's marks.
const timingFile = process.env.DSH_IOS_BENCH === '1' ? homedir() + '/Library/Caches/dsh-engine-times' : undefined;
function mark(stage) {
  if (timingFile) try { appendFileSync(timingFile, Date.now() + ' ' + stage + '\n', { mode: 0o600 }); } catch {}
}

// What the model reads about Linux after a command: prompts/linux.cjs.
const { readOnly: READ_ONLY, outOfMemory: OUT_OF_MEMORY } = P;

/** An error row from the guest service, said in full where the model needs to know what to do. */
function guestError({ error, subject }) {
  return Object.assign(new Error(P.errors[error]?.(subject) ?? error), { code: error });
}
let resuming;
let guestReady;
let guestStarted = false;

/**
 * Races an unowned promise against a caller's AbortSignal without aborting the shared operation
 * for other waiters.
 */
function awaitWithSignal(promise, signal) {
  if (!signal) return promise;
  if (signal.aborted) return Promise.reject(signal.reason);
  return new Promise((resolve, reject) => {
    const onAbort = () => reject(signal.reason);
    signal.addEventListener('abort', onAbort, { once: true });
    promise.then(
      value => { signal.removeEventListener('abort', onAbort); resolve(value); },
      error => { signal.removeEventListener('abort', onAbort); reject(error); },
    );
  });
}

/**
 * The guest service's first request. It waits for it with nothing of this start in it, which is
 * the point where the machine is saved for later starts; the request then gives it this start's
 * key, the time, where the workspace is and fresh randomness.
 */
async function resume(url, { key, workspace }) {
  const signal = AbortSignal.timeout(120000);
  let known;
  while ((known = system().guestState('wait')) === 'saving') await sleep(50, undefined, { signal });
  // The key it knows until then: this start's own, or the one in the machine that was loaded.
  const headers = { authorization: 'Bearer ' + known, 'content-type': 'application/json' };
  const response = await fetch(url + '/resume', { method: 'POST', headers, signal,
    body: JSON.stringify({ key, time: Date.now() / 1000, workspace, seed: randomBytes(32).toString('hex') }) });
  if (response.status === 200) {
    // The guest had to write to its system disk: a saved machine no longer matches it.
    if ((await response.json()).stale) system().guestState('drop');
    return true;
  }
  await response.body?.cancel();
  return false;
}

/**
 * The status of GET /ready. Not through fetch: Node 24's fetch sets IP_TOS on each new connection, iOS
 * refuses that with EINVAL once QEMU's forward has reset the connection (the guest is not listening
 * yet), and the error escapes fetch as an uncaught exception that ends the engine.
 */
function readyStatus(guest, signal) {
  return new Promise((done, failed) => {
    http.get(guest.url + '/ready', { headers: guest.headers, agent: false, signal }, response => {
      response.resume();
      done(response.statusCode);
    }).on('error', failed);
  });
}

/** Waits until the guest runs commands, and returns where it is reached: the forward can move meanwhile. */
async function ready(guest, signal) {
  const end = Date.now() + 120000;
  let failures = 0;
  while (Date.now() < end) {
    signal.throwIfAborted();
    // Said in full, like the engine's other tool errors: the model passes it on in the person's language.
    if (system().guestState('check') === 'unusable') throw Error(P.restartRequired);
    try {
      const status = await readyStatus(guest, AbortSignal.any([signal, AbortSignal.timeout(1200)]));
      failures = 0;
      if (status === 204) {
        guestReady = guest;
        return guest;
      }
      // 409: up and waiting for its first request. 403: the same, in a machine loaded with another key.
      if (status === 409 || status === 403) {
        const task = (resuming ??= resume(guest.url, guest).finally(() => { resuming = undefined; }));
        // Accepted: the service runs commands from here on, no need to ask again.
        if (await awaitWithSignal(task, signal)) {
          guestReady = guest;
          return guest;
        }
      }
    } catch (error) {
      signal.throwIfAborted();
      // Asking again also has a forward that iOS took away made anew.
      if (++failures % 50 === 0) guest = endpoint();
    }
    // Short: a saved machine answers a few tenths of a second after QEMU starts.
    await sleep(50, undefined, { signal });
  }
  throw Error('guest_start_timeout');
}

async function ensureReady(signal) {
  if (guestReady && system().guestState('check') !== 'unusable') return guestReady;
  return ready(endpoint(), signal);
}

/** Fetches a guest endpoint, retrying once after refreshing the cached forward if the connection dropped. */
async function guestFetch(path, init, signal) {
  let guest = await ensureReady(signal);
  try {
    return { guest, response: await fetch(guest.url + path, { ...init, headers: guest.headers, signal }) };
  } catch (error) {
    signal?.throwIfAborted();
    if (!guestReady) throw error;
    guestReady = undefined;
    guest = await ready(endpoint(), signal);
    return { guest, response: await fetch(guest.url + path, { ...init, headers: guest.headers, signal }) };
  }
}

export function onResume() {
  offload?.relisten();
  guestReady = undefined;
  if (guestStarted) syncClock();
}

export function syncClock() {
  if (!guestStarted) return;
  const signal = AbortSignal.timeout(5000);
  ready(endpoint(), signal).then(guest =>
    fetch(guest.url + '/time', { method: 'POST', headers: guest.headers, body: JSON.stringify({ time: Date.now() / 1000 }), signal })
      .then(r => r.body?.cancel())
  ).catch(() => {});
}

let offload;
/** Native runs of commands typed in the guest, asked for by its stand-ins (guest/offload). */
function offloads() {
  return offload ??= createOffload({ run: (request, cancel) => system().offload(request, cancel),
    log: line => { if (process.env.DSH_OFFLOAD_LOG) console.log('DSHOffload ' + line); } });
}

let native;
/** The app's native module. */
function system() {
  if (!native) {
    native = { exports: {} };
    process.dlopen(native, process.env.DSH_SYSTEM_FRAMEWORK);
  }
  return native.exports;
}

/**
 * Starts the guest ahead of its first use when that start will be the long one: with a saved
 * machine it takes a second or two, and a conversation that runs no command starts none.
 */
export function warm() {
  if (system().guestState('saved') === 'saved') return;
  return ready(endpoint(), new AbortController().signal).catch(() => {});
}

let preparing;
/**
 * The model has begun a bash call: start or load the machine now, while the call's arguments are
 * still arriving, rather than once the call is complete.
 */
export function prepare() {
  if (guestReady || preparing || system().guestState('check') === 'unusable') return;
  mark('guest-prepare');
  preparing = ready(endpoint(), AbortSignal.timeout(130000)).catch(() => {}).finally(() => { preparing = undefined; });
}

function endpoint() {
  guestStarted = true;
  const { port, key, workspace } = system().startGuest();
  return { url: 'http://127.0.0.1:' + port, headers: { authorization: 'Bearer ' + key, 'content-type': 'application/json' }, key, workspace };
}

export async function* readText(path, signal = new AbortController().signal) {
  const { response } = await guestFetch('/read', { method: 'POST', body: JSON.stringify({ path }) }, signal);
  if (!response.ok) throw Error('guest_read_http_' + response.status);
  let pending = '';
  for await (const text of response.body.pipeThrough(new TextDecoderStream())) {
    pending += text;
    let newline;
    while ((newline = pending.indexOf('\n')) >= 0) {
      const row = JSON.parse(pending.slice(0, newline));
      pending = pending.slice(newline + 1);
      if (row.error) throw guestError(row);
      if (row.done) return;
      yield row.text;
    }
  }
  throw Error('guest_read_disconnected');
}

export function execute(spec) {
  const controller = new AbortController();
  const signal = spec.signal ? AbortSignal.any([spec.signal, controller.signal]) : controller.signal;
  const observed = { stdout: output(spec.stdoutMaxBytes), stderr: output(64000) };
  const cursor = { stdout: 0, stderr: 0 };
  let revoke = () => {};
  async function run() {
    mark('guest-command');
    let guest = await ensureReady(signal);
    mark('guest-ready');
    const { signal: unused, ...request } = spec;
    // While it runs, the command may have the app run rg, grep, find ... natively (offload.mjs).
    const grant = await offloads().grant(guest.workspace);
    revoke = grant.revoke;
    request.env = { ...request.env, DSH_OFFLOAD: grant.value };
    let response;
    try {
      response = await fetch(guest.url + '/shell', { method: 'POST', headers: guest.headers, body: JSON.stringify(request), signal });
    } catch (error) {
      signal.throwIfAborted();
      if (!guestReady) throw error;
      guestReady = undefined;
      guest = await ready(endpoint(), signal);
      response = await fetch(guest.url + '/shell', { method: 'POST', headers: guest.headers, body: JSON.stringify(request), signal });
    }
    if (!response.ok) throw Error('guest_shell_http_' + response.status);
    let pending = '';
    for await (const text of response.body.pipeThrough(new TextDecoderStream())) {
      pending += text;
      let newline;
      while ((newline = pending.indexOf('\n')) >= 0) {
        const row = JSON.parse(pending.slice(0, newline));
        pending = pending.slice(newline + 1);
        if (row.error) throw guestError(row);
        if (row.stream) observed[row.stream].append(row);
        if (row.result) {
          // The guest's system disk was made writable: a saved machine no longer matches it.
          if (row.systemWritable) system().guestState('drop');
          else if (spec.sandboxPolicy?.mode === 'danger-full-access' && row.result.stderr &&
              /Read-only file system/.test(row.result.stdout?.text + row.result.stderr.text)) row.result.stderr.text += READ_ONLY;
          if (row.outOfMemory && row.result.stderr) row.result.stderr.text += OUT_OF_MEMORY;
          mark('guest-result');
          return row.result;
        }
      }
    }
    throw Error('guest_shell_disconnected');
  }
  const result = run();
  result.then(() => revoke(), () => revoke());
  const handle = {
    status: 'running', exitCode: null, signal: null, observed,
    done: result.then(value => {
      Object.assign(handle, { status: value.signal ? 'killed' : 'completed', exitCode: value.exitCode,
        signal: value.signal, sandbox: value.sandbox });
    }, () => { handle.status = 'killed'; }),
    result: () => result,
    kill: () => {
      if (handle.status !== 'running') return false;
      controller.abort(); handle.status = 'killed'; return true;
    },
    readOutput() {
      const stdout = observed.stdout.readFrom(cursor.stdout), stderr = observed.stderr.readFrom(cursor.stderr);
      cursor.stdout = stdout.nextOffset; cursor.stderr = stderr.nextOffset;
      return { delta: stdout.text + (stderr.text ? '\n[stderr]\n' + stderr.text : ''), lossy: stdout.lossy || stderr.lossy };
    },
  };
  return handle;
}

export async function searchGuest(request, signal) {
  const { response } = await guestFetch('/ripgrep', { method: 'POST', body: JSON.stringify(request) }, signal);
  if (!response.ok) throw Error('guest_search_http_' + response.status);
  const row = JSON.parse(await response.text());
  if (row.error) throw guestError(row);
  return row;
}

export { ripgrep } from './search.mjs';
