// A real PouchDB client against rouchdb-server. See "PouchDB Client Tests" in
// docs/book/src/contributing/testing.md.
//
// `db` is always PouchDB's HTTP client. What a test expects of the server is
// also checked with plain requests (`request`) where the client could hide a
// failure: for example, `destroy()` resolves when the server answers 404.

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { test } from 'node:test';

import httpAdapter from 'pouchdb-adapter-http';
import memoryAdapter from 'pouchdb-adapter-memory';
import PouchDB from 'pouchdb-core';
import find from 'pouchdb-find';
import replication from 'pouchdb-replication';

import { startServer } from './server.mjs';

PouchDB.plugin(httpAdapter).plugin(memoryAdapter).plugin(replication).plugin(find);

const TIMEOUT = 60_000;
const scenario = (name, run) => test(name, { timeout: TIMEOUT }, run);

/** A server with an empty database, and PouchDB's client for it. */
async function remote(t) {
  const server = await startServer(t);
  return { url: `${server}/db`, db: new PouchDB(`${server}/db`) };
}

let locals = 0;

/** A local PouchDB. Its data is shared by name in the process. */
function local(t) {
  const db = new PouchDB(`local-${++locals}`, { adapter: 'memory' });
  t.after(() => db.destroy());
  return db;
}

/** A request without PouchDB: `[status, JSON body]`. */
async function request(method, url, body) {
  const response = await fetch(url, {
    method,
    headers: { 'content-type': 'application/json' },
    body: body && JSON.stringify(body),
  });
  return [response.status, await response.json()];
}

/** The number of documents and the sequence the server reports. */
async function state(url) {
  const [status, info] = await request('GET', url);
  assert.equal(status, 200);
  return [info.doc_count, info.doc_del_count, info.update_seq];
}

/** Asserts that a promise rejects with this status and error name. */
function rejects(promise, status, name) {
  return assert.rejects(promise, (error) => {
    assert.deepEqual([error.status, error.name], [status, name], error.stack);
    return true;
  });
}

const md5 = (data) => `md5-${createHash('md5').update(data).digest('base64')}`;
const generation = (rev) => Number(rev.split('-')[0]);

/** Resolves with the first `event` of an emitter, or rejects with its error. */
function next(emitter, event) {
  return new Promise((resolve, reject) => {
    emitter.once(event, resolve);
    emitter.once('error', reject);
  });
}

/** Cancels a feed or a replication, and waits until it has ended. */
async function cancel(emitter) {
  const complete = next(emitter, 'complete');
  emitter.cancel();
  return complete;
}

scenario('setup: info of a new server', async (t) => {
  const { url, db } = await remote(t);
  const info = await db.info();
  assert.equal(info.db_name, 'db');
  assert.equal(info.adapter, 'http');
  assert.equal(info.host, `${url}/`);
  assert.deepEqual([info.doc_count, info.doc_del_count], [0, 0]);
});

scenario('documents: put, get, update, conflict and remove', async (t) => {
  const { url, db } = await remote(t);
  const paths = {
    a: 'a',
    'a/b': 'a%2Fb',
    'x/': 'x%2F',
    'ñandú 雪?&#+%': encodeURIComponent('ñandú 雪?&#+%'),
    '_design/d': '_design/d',
    '_local/l': '_local/l',
  };
  for (const [id, path] of Object.entries(paths)) {
    const isLocal = id.startsWith('_local/');
    const first = await db.put({ _id: id, v: 1 });
    assert.deepEqual([first.ok, first.id], [true, id]);
    assert.equal(generation(first.rev), isLocal ? 0 : 1, id);
    assert.deepEqual(await db.get(id), { _id: id, _rev: first.rev, v: 1 });

    const second = await db.put({ _id: id, _rev: first.rev, v: 2 });
    assert.equal(generation(second.rev), isLocal ? 0 : 2, id);
    const updated = { _id: id, _rev: second.rev, v: 2 };
    assert.deepEqual(await request('GET', `${url}/${path}`), [200, updated]);

    if (!isLocal) {
      await rejects(db.put({ _id: id, v: 3 }), 409, 'conflict');
      await rejects(db.put({ _id: id, _rev: first.rev, v: 3 }), 409, 'conflict');
      await rejects(db.remove(id, first.rev), 409, 'conflict');
      const old = await db.get(id, { rev: first.rev });
      assert.deepEqual(old, { _id: id, _rev: first.rev, v: 1 });
    }
    assert.deepEqual(await db.get(id), updated);

    const removed = await db.remove(updated);
    assert.deepEqual([removed.ok, removed.id], [true, id]);
    await rejects(db.get(id), 404, 'not_found');
    const [status, { reason }] = await request('GET', `${url}/${path}`);
    assert.deepEqual([status, reason], [404, isLocal ? 'missing' : 'deleted']);
  }
  const [docs, deleted] = await state(url);
  assert.deepEqual([docs, deleted], [0, 5]);
});

scenario('bulk: bulkDocs, allDocs and bulkGet', async (t) => {
  const { db } = await remote(t);
  const ids = ['a', 'b', 'c/d', 'e'];
  const written = await db.bulkDocs(ids.map((_id) => ({ _id, v: _id })));
  assert.deepEqual(
    written.map(({ ok, id }) => [ok, id]),
    ids.map((id) => [true, id]),
  );
  const revs = Object.fromEntries(written.map(({ id, rev }) => [id, rev]));

  const results = await db.bulkDocs([
    { _id: 'a', v: 'conflict' },
    { _id: 'b', _rev: revs.b, v: 'B' },
    { _id: 'e', _rev: revs.e, _deleted: true },
  ]);
  assert.deepEqual(
    [results[0].id, results[0].status, results[0].name, results[0].error],
    ['a', 409, 'conflict', 'conflict'],
  );
  assert.deepEqual([results[1].ok, results[1].id], [true, 'b']);
  assert.deepEqual([results[2].ok, results[2].id], [true, 'e']);
  revs.b = results[1].rev;

  const row = (id, doc) => ({
    id,
    key: id,
    value: { rev: revs[id] },
    ...(doc && { doc: { _id: id, _rev: revs[id], ...doc } }),
  });
  const all = await db.allDocs();
  assert.equal(all.total_rows, 3);
  assert.deepEqual(all.rows, [row('a'), row('b'), row('c/d')]);
  const range = await db.allDocs({ startkey: 'b', endkey: 'c/\ufff0', include_docs: true });
  assert.deepEqual(range.rows, [row('b', { v: 'B' }), row('c/d', { v: 'c/d' })]);
  const keyed = await db.allDocs({ keys: ['c/d', 'missing', 'e', 'a'] });
  assert.deepEqual(keyed.rows, [
    row('c/d'),
    { key: 'missing', error: 'not_found' },
    { id: 'e', key: 'e', value: { rev: results[2].rev, deleted: true } },
    row('a'),
  ]);

  const missing = `9-${'0'.repeat(32)}`;
  const got = await db.bulkGet({
    docs: [{ id: 'b', rev: revs.b }, { id: 'a', rev: missing }, { id: 'nope' }],
  });
  assert.deepEqual(got.results[0], {
    id: 'b',
    docs: [{ ok: { _id: 'b', _rev: revs.b, v: 'B' } }],
  });
  assert.deepEqual(
    got.results.slice(1).map(({ id, docs }) => [id, docs.length, docs[0].error.error]),
    [
      ['a', 1, 'not_found'],
      ['nope', 1, 'not_found'],
    ],
  );
});

scenario('attachments: put, get and remove', async (t) => {
  const { url, db } = await remote(t);
  const bytes = Buffer.from([0, 1, 2, 253, 254, 255]);
  const name = 'dir/año 1.bin';
  const type = 'application/octet-stream';

  const { rev } = await db.put({ _id: 'x/y', v: 1 });
  const put = await db.putAttachment('x/y', name, rev, bytes, type);
  assert.deepEqual([put.ok, put.id, generation(put.rev)], [true, 'x/y', 2]);

  const stub = { content_type: type, digest: md5(bytes), length: 6, revpos: 2, stub: true };
  const doc = { _id: 'x/y', _rev: put.rev, v: 1, _attachments: { [name]: stub } };
  assert.deepEqual(await db.get('x/y'), doc);
  const got = await db.getAttachment('x/y', name);
  assert.deepEqual([got.type, Buffer.from(got)], [type, bytes]);
  const raw = await fetch(`${url}/x%2Fy/${encodeURIComponent(name)}`);
  assert.equal(raw.headers.get('content-type'), type);
  assert.deepEqual(Buffer.from(await raw.arrayBuffer()), bytes);

  // Inline, in a document that keeps the first one as a stub.
  const text = Buffer.from('hola');
  const inline = { content_type: 'text/plain', data: text.toString('base64') };
  const both = await db.put({ ...doc, _attachments: { [name]: stub, t: inline } });
  const full = await db.get('x/y', { attachments: true });
  assert.deepEqual(full._attachments, {
    [name]: { content_type: type, digest: md5(bytes), revpos: 2, data: bytes.toString('base64') },
    t: { ...inline, digest: md5(text), revpos: 3 },
  });

  // Also in the documents of allDocs and changes.
  const stubs = (await db.get('x/y'))._attachments;
  const embedded = async (attachments) => {
    const opts = { include_docs: true, attachments };
    const { rows } = await db.allDocs(opts);
    const { results } = await db.changes(opts);
    return [rows[0].doc._attachments, results[0].doc._attachments];
  };
  assert.deepEqual(await embedded(false), [stubs, stubs]);
  for (const atts of await embedded(true)) {
    assert.deepEqual([atts[name].data, atts.t.data], [bytes.toString('base64'), inline.data]);
  }

  const removed = await db.removeAttachment('x/y', name, both.rev);
  assert.equal(generation(removed.rev), 4);
  // PouchDB rejects with the response itself.
  await assert.rejects(db.getAttachment('x/y', name), { status: 404 });
  assert.deepEqual(Object.keys((await db.get('x/y'))._attachments), ['t']);
});

scenario('changes: a live feed receives a later write', async (t) => {
  const { db } = await remote(t);
  await db.put({ _id: 'before' });
  const feed = db.changes({ live: true, since: 'now', include_docs: true });
  try {
    const first = next(feed, 'change');
    const { rev } = await db.put({ _id: 'later', v: 1 });
    const change = await first;
    assert.deepEqual(
      [change.id, change.changes, change.doc],
      ['later', [{ rev }], { _id: 'later', _rev: rev, v: 1 }],
    );
    // The feed goes on after the first change.
    const second = next(feed, 'change');
    const removed = await db.remove('later', rev);
    const deletion = await second;
    assert.deepEqual([deletion.id, deletion.deleted], ['later', true]);
    assert.deepEqual(deletion.changes, [{ rev: removed.rev }]);
  } finally {
    await cancel(feed);
  }
  const all = await db.changes({ since: 0 });
  assert.deepEqual(all.results.map(({ id }) => id), ['before', 'later']);
});

/** Every live document in full: revision, body and attachments with data. */
async function contents(db) {
  const { rows } = await db.allDocs();
  const docs = rows.map(({ id, value }) => ({ id, rev: value.rev }));
  const { results } = await db.bulkGet({ docs, attachments: true });
  return results.map(({ docs: [{ ok: doc }] }) => {
    for (const attachment of Object.values(doc._attachments ?? {})) {
      // Redundant next to `data`; only some servers send them.
      delete attachment.length;
      delete attachment.stub;
    }
    return doc;
  });
}

/** Asserts that two databases have the same live documents. */
async function sameContents(actual, expected) {
  const [found, wanted] = [await contents(actual), await contents(expected)];
  const ids = (docs) => docs.map(({ _id }) => _id);
  assert.deepEqual(ids(found), ids(wanted));
  // One by one, so that a failure shows the document and not all of them.
  found.forEach((doc, i) => assert.deepEqual(doc, wanted[i]));
  return found;
}

scenario('replication: local to server and back', async (t) => {
  const { url, db } = await remote(t);
  const source = local(t);
  // More than two of PouchDB's batches of 100.
  const count = 230;
  const docs = Array.from({ length: count }, (_, i) => ({
    _id: `doc/${String(i).padStart(3, '0')}`,
    i,
  }));
  const written = await source.bulkDocs(docs);
  const gone = await source.remove(written[7].id, written[7].rev);
  const bytes = Buffer.from('attachment ñ');
  const { id, rev } = written[150];
  await source.putAttachment(id, 'a/b.txt', rev, bytes, 'text/plain');

  const push = await source.replicate.to(db);
  assert.deepEqual(
    [push.ok, push.docs_read, push.docs_written, push.doc_write_failures, push.errors],
    [true, count, count, 0, []],
  );
  assert.deepEqual((await state(url)).slice(0, 2), [count - 1, 1]);
  const pushed = await sameContents(db, source);
  assert.equal(pushed.length, count - 1);
  const { _attachments: sent } = pushed.find((doc) => doc._id === id);
  assert.equal(sent['a/b.txt'].data, bytes.toString('base64'));
  const [, tombstone] = await request(
    'GET',
    `${url}/${encodeURIComponent(gone.id)}?rev=${gone.rev}`,
  );
  assert.deepEqual(tombstone, { _id: gone.id, _rev: gone.rev, _deleted: true });

  // The checkpoint: nothing is read again.
  const again = await source.replicate.to(db);
  assert.deepEqual([again.ok, again.docs_read, again.docs_written], [true, 0, 0]);
  await source.put({ _id: 'one more' });
  const more = await source.replicate.to(db);
  assert.deepEqual([more.ok, more.docs_read, more.docs_written], [true, 1, 1]);

  const target = local(t);
  const pull = await target.replicate.from(db);
  assert.deepEqual(
    [pull.ok, pull.docs_read, pull.docs_written, pull.doc_write_failures],
    [true, count + 1, count + 1, 0],
  );
  await sameContents(target, source);
  await rejects(target.get(gone.id), 404, 'not_found');
  const attachment = await target.getAttachment(id, 'a/b.txt');
  assert.deepEqual(Buffer.from(attachment), bytes);
  const pullAgain = await target.replicate.from(db);
  assert.deepEqual([pullAgain.ok, pullAgain.docs_read], [true, 0]);
});

scenario('conflicts: both sides agree after a sync', async (t) => {
  const { db } = await remote(t);
  const other = local(t);
  const { rev } = await other.put({ _id: 'a/b', v: 0 });
  await other.replicate.to(db);
  const ours = await other.put({ _id: 'a/b', _rev: rev, v: 'local' });
  const theirs = await db.put({ _id: 'a/b', _rev: rev, v: 'server' });
  assert.notEqual(ours.rev, theirs.rev);

  const sync = await other.sync(db);
  assert.deepEqual([sync.push.ok, sync.push.docs_written], [true, 1]);
  assert.deepEqual([sync.pull.ok, sync.pull.docs_written], [true, 1]);

  // The same generation: the greater hash wins.
  const [loser, winner] = [ours.rev, theirs.rev].sort();
  const expected = {
    _id: 'a/b',
    _rev: winner,
    _conflicts: [loser],
    v: winner === ours.rev ? 'local' : 'server',
  };
  for (const side of [db, other]) {
    assert.deepEqual(await side.get('a/b', { conflicts: true }), expected);
    const leaves = await side.get('a/b', { open_revs: 'all' });
    assert.deepEqual(leaves.map(({ ok }) => ok._rev).sort(), [loser, winner]);
  }

  // The conflict is solved on one side.
  await db.remove('a/b', loser);
  await other.sync(db);
  delete expected._conflicts;
  for (const side of [db, other]) {
    assert.deepEqual(await side.get('a/b', { conflicts: true }), expected);
  }
});

scenario('live replication: later writes arrive in both directions', async (t) => {
  const { db } = await remote(t);
  const other = local(t);
  await db.put({ _id: 'first' });
  const sync = other.sync(db, { live: true });
  try {
    await next(sync.pull, 'change');
    assert.equal((await other.get('first'))._id, 'first');

    const pulled = next(sync.pull, 'change');
    const down = await db.put({ _id: 'down', v: 1 });
    await pulled;
    assert.deepEqual(await other.get('down'), { _id: 'down', _rev: down.rev, v: 1 });

    const arrived = db.changes({ live: true, since: 'now' });
    try {
      const change = next(arrived, 'change');
      const up = await other.put({ _id: 'up', v: 2 });
      assert.equal((await change).id, 'up');
      assert.deepEqual(await db.get('up'), { _id: 'up', _rev: up.rev, v: 2 });
    } finally {
      await cancel(arrived);
    }
  } finally {
    await cancel(sync);
  }
});

scenario('mango: createIndex and find', async (t) => {
  const { db } = await remote(t);
  const ages = { ana: 31, bob: 25, eva: 47, leo: 25, zoe: 18 };
  await db.bulkDocs(Object.entries(ages).map(([_id, age]) => ({ _id, age, type: 'person' })));
  await db.put({ _id: 'cat', type: 'pet' });

  const index = { fields: ['age'], name: 'by-age', ddoc: 'people' };
  const created = await db.createIndex({ index });
  assert.deepEqual(created, { result: 'created', id: '_design/people', name: 'by-age' });
  assert.equal((await db.createIndex({ index })).result, 'exists');
  const { indexes, total_rows: total } = await db.getIndexes();
  assert.equal(total, 2);
  assert.deepEqual(
    indexes.map(({ ddoc, name, type }) => [ddoc, name, type]),
    [
      [null, '_all_docs', 'special'],
      ['_design/people', 'by-age', 'json'],
    ],
  );

  const query = {
    selector: { age: { $gte: 25 } },
    fields: ['_id', 'age'],
    sort: [{ age: 'desc' }],
    use_index: ['people', 'by-age'],
  };
  const ids = (result) => result.docs.map(({ _id }) => _id);
  const found = await db.find(query);
  assert.deepEqual(found.docs, [
    { _id: 'eva', age: 47 },
    { _id: 'ana', age: 31 },
    { _id: 'leo', age: 25 },
    { _id: 'bob', age: 25 },
  ]);
  assert.equal((await db.explain(query)).index.name, 'by-age');
  assert.deepEqual(ids(await db.find({ ...query, skip: 1, limit: 2 })), ['ana', 'leo']);

  // Without an index.
  const scan = await db.find({ selector: { type: 'pet' } });
  assert.deepEqual(ids(scan), ['cat']);

  // The index follows the documents.
  await db.put({ _id: 'max', age: 99 });
  assert.deepEqual(ids(await db.find({ ...query, limit: 1 })), ['max']);
  assert.deepEqual(await db.deleteIndex(indexes[1]), { ok: true });
  assert.equal((await db.getIndexes()).total_rows, 1);
});

scenario('authentication: Basic credentials, and 401 for others', async (t) => {
  // Test values for a server that only this test can reach.
  const auth = { username: 'admin', password: 'p@ss:w/rd' };
  const server = await startServer(t, '--admin', `${auth.username}:${auth.password}`);
  const url = `${server}/db`;
  const db = new PouchDB(url, { auth });
  const { rev } = await db.put({ _id: 'a', v: 1 });
  assert.deepEqual(await db.get('a'), { _id: 'a', _rev: rev, v: 1 });

  // Credentials in the URL.
  const user = Object.values(auth).map(encodeURIComponent).join(':');
  const inUrl = new PouchDB(url.replace('://', `://${user}@`));
  assert.equal((await inUrl.get('a'))._rev, rev);

  const wrong = new PouchDB(url, { auth: { ...auth, password: 'wrong' } });
  for (const client of [new PouchDB(url, { skip_setup: true }), wrong]) {
    await rejects(client.get('a'), 401, 'unauthorized');
    await rejects(client.put({ _id: 'b' }), 401, 'unauthorized');
    await rejects(client.allDocs(), 401, 'unauthorized');
  }
  assert.equal((await fetch(url)).status, 401);
  assert.equal((await db.info()).doc_count, 1);

  const other = local(t);
  assert.equal((await other.replicate.from(db)).docs_written, 1);
});

scenario('deletion: destroy, re-creation, and remove without an id', async (t) => {
  const { url, db } = await remote(t);
  const { rev } = await db.put({ _id: 'a', v: 1 });
  const before = await state(url);

  // PouchDB sends these to `DELETE /db/?rev=...`, the URL of the database.
  await rejects(db.remove('', rev), 400, 'bad_request');
  await rejects(db.remove({ _id: '', _rev: rev }), 400, 'bad_request');
  assert.deepEqual(await state(url), before);
  assert.deepEqual(await db.get('a'), { _id: 'a', _rev: rev, v: 1 });

  const destroyed = await db.destroy();
  assert.deepEqual([destroyed.ok, destroyed.status], [true, 200]);
  assert.equal((await request('GET', `${url}/a`))[0], 404);

  // The client creates the database again.
  const recreated = new PouchDB(url);
  assert.equal((await recreated.info()).doc_count, 0);
  await rejects(recreated.get('a'), 404, 'not_found');
  const again = await recreated.put({ _id: 'a', v: 2 });
  assert.equal(generation(again.rev), 1);
  assert.deepEqual((await state(url)).slice(0, 2), [1, 0]);
});
