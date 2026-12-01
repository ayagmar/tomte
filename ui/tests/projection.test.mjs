import test from 'node:test';
import assert from 'node:assert/strict';
import {
  invalidation,
  queued,
  fleetCauses,
  snapshot,
  sections,
  watermark,
  canClear,
  neighbors,
  secondsLeft,
} from '../src/projection.ts';
const s = { epoch: 'a'.repeat(32), cursor: 17 };
for (const [reason, input, result] of [
  ['next', `id: ${s.epoch}:18\nevent: delta`, 'delta'],
  ['gap', `id: ${s.epoch}:19\nevent: delta`, 'reset'],
  ['epoch', 'event: reset', 'reset'],
])
  test(`resynchronize on ${reason}`, async () => {
    const stream = new ReadableStream({
      start(c) {
        for (const chunk of [': heartbeat\n\n', input, '\ndata: {}\n', '\n'])
          c.enqueue(new TextEncoder().encode(chunk));
      },
    });
    assert.equal(watermark(s), `${s.epoch}:17`);
    assert.equal(await invalidation(stream, s), result);
  });
test('validate watermark before subscribing; never queue a previous generation or hide an all-capability cause', () => {
  const room = {
    attempts: [],
    cordons: [],
    incidents: [],
    decisions: [],
    receipts: [],
    tasks: [],
    steering: [{ attempt: 'a', generation: 2 }],
  };
  const state = {
    ...s,
    activity: Object.fromEntries(sections.map((k) => [k, []])),
    room,
  };
  assert.equal(snapshot(state), state);
  assert.throws(() => snapshot({ ...state, cursor: -1 }));
  assert.equal(queued(room, { id: 'a', generation: 3 }), undefined);
  assert.ok(queued(room, { id: 'a', generation: 2 }));
  const all = { host: 'local', capability: 'all' };
  assert.deepEqual(
    fleetCauses(
      [all, { host: 'other', capability: 'heavy' }],
      'local',
      'heavy',
    ),
    [all],
  );
});
test('do not offer manual clearance for an automatic hazard or negative deadline time', () => {
  assert.equal(canClear({ state: 'cooling', cause: 'auto:infra' }), false);
  assert.equal(secondsLeft(999, 1000), 0);
  assert.equal(secondsLeft(1001, 0), 2);
  assert.deepEqual(
    neighbors(
      [
        { id: 'a', dependencies: [] },
        { id: 'b', dependencies: ['a'] },
      ],
      'a',
    ),
    { before: [], after: ['b'] },
  );
});
