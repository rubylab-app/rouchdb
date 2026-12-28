// Starts the rouchdb-server binary for a test.

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';

const BIN =
  process.env.ROUCHDB_SERVER_BIN ??
  fileURLToPath(new URL('../../../../target/debug/rouchdb-server', import.meta.url));

const START_TIMEOUT = 20_000;

const running = new Set();
// Each test stops its server; this is for a process that ends before.
process.on('exit', () => running.forEach((server) => server.kill('SIGKILL')));

/**
 * Starts a server with an empty database named `db`, in a temporary
 * directory, and returns its URL. The server and the directory are gone when
 * the test `t` ends, whether it passes or not.
 */
export async function startServer(t, ...args) {
  const dir = await mkdtemp(join(tmpdir(), 'rouchdb-pouchdb-'));
  // The options are `args` alone, not those of the caller's environment.
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([name]) => !name.startsWith('ROUCHDB_')),
  );
  const file = join(dir, 'db.redb');
  const server = spawn(BIN, [file, '--port', '0', '--db-name', 'db', ...args], {
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  running.add(server);

  let stderr = '';
  server.stderr.setEncoding('utf8').on('data', (text) => {
    stderr += text;
  });
  let failure = null;
  const closed = new Promise((resolve) => {
    server.on('error', (error) => {
      failure = error.message;
      resolve();
    });
    server.on('close', (code, signal) => {
      failure ??= `it exited with ${code ?? signal}`;
      resolve();
    });
  }).then(() => running.delete(server));

  t.after(async () => {
    const early = failure;
    server.kill('SIGKILL');
    await closed;
    await rm(dir, { recursive: true, force: true });
    assert.equal(early, null, `the server stopped during the test\n${stderr}`);
    assert.doesNotMatch(stderr, /panicked/);
  });

  let timer;
  const url = await Promise.race([
    new Promise((resolve) => {
      // The other lines are read too, so the pipe never fills up.
      createInterface({ input: server.stdout }).on('line', (line) => {
        const match = /^RouchDB server listening on (http:\S+)$/.exec(line);
        if (match) resolve(match[1]);
      });
    }),
    closed.then(() => null),
    new Promise((resolve) => {
      timer = setTimeout(resolve, START_TIMEOUT, null);
    }),
  ]);
  clearTimeout(timer);
  assert.ok(url, `${BIN} did not start: ${failure ?? 'timeout'}\n${stderr}`);
  return url;
}
