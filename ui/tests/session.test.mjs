import assert from 'node:assert/strict';
import test from 'node:test';
import {
  login,
  logout,
  read,
  mutation,
  lockTab,
  csrfSlot,
  reauthenticate,
} from '../src/session.ts';

test('a tab retains its token until revocation and leaves live mode on a shared-cookie mismatch', async (t) => {
  const values = new Map([[csrfSlot, 'first-tab']]);
  const storage = {
    getItem: (k) => values.get(k),
    removeItem: (k) => values.delete(k),
  };
  let finish;
  t.mock.method(
    globalThis,
    'fetch',
    async () =>
      new Promise((resolve) => {
        finish = resolve;
      }),
  );
  const pending = lockTab(storage);
  assert.equal(storage.getItem(csrfSlot), 'first-tab');
  finish(new Response(null, { status: 503 }));
  assert.equal((await pending).state, 'retry-lock');
  assert.equal(storage.getItem(csrfSlot), 'first-tab');
  const signal = new AbortController().signal;
  let state = 'live';
  const submit = mutation('steer', 1, {}, 'first-tab', signal, () => {
    state = reauthenticate.state;
  });
  for (const status of [401, 403]) {
    state = 'live';
    const req = submit();
    finish(new Response(null, { status }));
    await req;
    assert.equal(state, 'reauthenticate');
  }
  const stale = lockTab(storage);
  finish(new Response(null, { status: 403 }));
  assert.equal((await stale).state, 'reauthenticate');
  assert.equal(storage.getItem(csrfSlot), 'first-tab');
  const retry = lockTab(storage);
  finish(new Response(null, { status: 204 }));
  assert.equal((await retry).state, 'locked');
  assert.equal(storage.getItem(csrfSlot), undefined);
});

test('only the exchange carries a bearer, including after a stream reconnect', async (t) => {
  const network = t.mock.method(
    globalThis,
    'fetch',
    async () => new Response(),
  );
  const signal = new AbortController().signal;
  await login('test-credential', signal);
  for (let connection = 0; connection < 2; connection++) {
    await read('/api/snapshot', signal);
    await read('/api/events', signal, 'epoch:7');
  }
  await logout('session-csrf');
  const [exchange, ...rest] = network.mock.calls.map((call) => call.arguments);
  assert.equal(exchange[0], '/auth/session');
  assert.equal(exchange[1].method, 'POST');
  assert.equal(exchange[1].headers.Authorization, 'Bearer test-credential');
  for (const [, options] of [exchange, ...rest]) {
    assert.equal(options.credentials, 'same-origin');
    assert.equal(options.redirect, 'error');
  }
  assert.ok(
    rest.every(
      ([, options]) => !new Headers(options.headers).has('Authorization'),
    ),
  );
  assert.equal(rest.at(-1)[1].method, 'POST');
  assert.equal(rest.at(-1)[0], '/auth/logout');
  assert.equal(rest[1][1].headers['Last-Event-ID'], 'epoch:7');
  const send = mutation(
    'steer',
    3,
    { attempt: 'a', next_generation: 3, choice: 'explain_blocker' },
    'session-csrf',
    signal,
    () => assert.fail('successful mutation requested reauthentication'),
  );
  await send();
  await send();
  const [first, second] = network.mock.calls.slice(-2).map((c) => c.arguments);
  assert.deepEqual(first, second);
  assert.equal(first[0], '/api/steer');
  assert.equal(first[1].method, 'POST');
  assert.equal(first[1].headers['X-Tomte-CSRF'], 'session-csrf');
  assert.ok(first[1].headers['Idempotency-Key']);
  assert.equal(JSON.parse(first[1].body).expected_version, 3);
});
