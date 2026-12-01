import assert from 'node:assert/strict';
import test from 'node:test';
import { login, logout, read } from '../src/session.ts';

test('only the exchange carries a bearer, including after a stream reconnect', async t => {
  const network = t.mock.method(globalThis, 'fetch', async () => new Response());
  const signal = new AbortController().signal;
  await login('test-credential', signal);
  for (let connection = 0; connection < 2; connection++) {
    await read('/api/snapshot', signal);
    await read('/api/events', signal);
  }
  await logout();
  const [exchange, ...rest] = network.mock.calls.map(call => call.arguments);
  assert.equal(exchange[0], '/auth/session');
  assert.equal(exchange[1].method, 'POST');
  assert.equal(exchange[1].headers.Authorization, 'Bearer test-credential');
  for (const [, options] of [exchange, ...rest]) {
    assert.equal(options.credentials, 'same-origin');
    assert.equal(options.redirect, 'error');
  }
  assert.ok(rest.every(([, options]) => !new Headers(options.headers).has('Authorization')));
  assert.equal(rest.at(-1)[1].method, 'DELETE');
});
