import { randomBytes } from 'node:crypto';
import net from 'node:net';

/**
 * Commands in the Linux guest's bash that the app runs natively (guest/offload stands in for
 * them). Each shell command is given a callback for as long as it runs:
 * DSH_OFFLOAD=10.0.2.2:<port>/<token>. 10.0.2.2 is how the guest reaches this device's loopback
 * through QEMU. The token only lets that command have the app read what it can read itself (the
 * workspace), and the native side declines everything it does not reproduce exactly, after which
 * the stand-in runs the real program.
 *
 * `run(requestJson, cancel)` is the native side: resolves to the encoded answer (a Buffer).
 */
export function createOffload({ run, host = '10.0.2.2', log = () => {} }) {
  const grants = new Map();
  let server, listening;

  function listen() {
    listening ??= new Promise((resolve, reject) => {
      server = net.createServer(serve);
      server.on('error', error => { listening = undefined; reject(error); });
      server.listen(0, '127.0.0.1', () => resolve(server.address().port));
      server.unref();
    });
    return listening;
  }

  function serve(socket) {
    socket.setNoDelay(true);
    socket.on('error', () => {});
    let pending = Buffer.alloc(0);
    socket.on('data', function read(chunk) {
      pending = Buffer.concat([pending, chunk]);
      const end = pending.indexOf(10);
      if (end < 0) {
        if (pending.length > 1 << 20) socket.destroy();
        return;
      }
      socket.off('data', read);
      answer(socket, pending.subarray(0, end)).catch(error => {
        log('offload failed', error);
        socket.destroy();
      });
    });
  }

  function frame(kind, body) {
    const head = Buffer.alloc(5);
    head[0] = kind.charCodeAt(0);
    head.writeUInt32BE(body.length, 1);
    return Buffer.concat([head, body]);
  }

  async function answer(socket, line) {
    let request;
    try { request = JSON.parse(line.toString('utf8')); } catch { return socket.end(frame('D', Buffer.from('bad request'))); }
    const grant = typeof request.token === 'string' && grants.get(request.token);
    if (!grant) return socket.end(frame('D', Buffer.from('unknown token')));
    const cancel = new Uint8Array(1);
    socket.on('close', () => { cancel[0] = 1; });
    const started = performance.now();
    const native = { ...request, token: undefined, roots: grant.roots, limit: grant.limit };
    const encoded = await run(JSON.stringify(native), cancel);
    const ms = Math.round(performance.now() - started);
    if (encoded[0] === 0x44 /* D */) {
      log(`offload ${request.tool} declined in ${ms} ms: ${encoded.subarray(1).toString()}`);
      return socket.end(frame('D', encoded.subarray(1)));
    }
    const code = encoded.readInt32BE(1);
    const outLength = encoded.readUInt32BE(5);
    const stdout = encoded.subarray(9, 9 + outLength), stderr = encoded.subarray(9 + outLength);
    log(`offload ${request.tool} ran in ${ms} ms, exit ${code}, ${stdout.length} bytes`);
    for (let at = 0; at < stdout.length; at += 1 << 20) socket.write(frame('1', stdout.subarray(at, at + (1 << 20))));
    if (stderr.length) socket.write(frame('2', stderr));
    const status = Buffer.alloc(4);
    status.writeInt32BE(code);
    socket.end(frame('X', status));
  }

  return {
    /**
     * A callback for one command, valid until `revoke`. `workspace` is the phone's path of the
     * folder the guest mounts at /root/workspace; the guest also reaches it under that same path
     * (and its /private twin), which are links there.
     */
    async grant(workspace, { limit = 8 << 20 } = {}) {
      const port = await listen();
      const token = randomBytes(16).toString('hex');
      const twin = workspace.startsWith('/private/') ? workspace.slice('/private'.length) : '/private' + workspace;
      grants.set(token, { roots: [['/root/workspace', workspace], [workspace, workspace], [twin, workspace]], limit });
      return { value: `${host}:${port}/${token}`, revoke: () => grants.delete(token) };
    },
    relisten() {
      const previous = server;
      server = undefined;
      listening = undefined;
      if (previous) {
        try { previous.close(); } catch {}
        listen().catch(() => {});
      }
    },
    close() { server?.close(); },
  };
}
