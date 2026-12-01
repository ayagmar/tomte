import test from 'node:test';
import assert from 'node:assert/strict';
import {consume, sections, snapshot} from '../src/projection.ts';
const empty = Object.fromEntries(sections.map(k => [k, []]));
test('reject non-text rows and incomplete snapshots', () => {
  assert.throws(() => snapshot({...empty, work: [{}]}));
  assert.throws(() => snapshot({now: []}));
});
test('split and coalesced frames replace rows; disconnect drops the truncated frame', async () => {
  const frame = data => `id: 1\nevent: snapshot\ndata: ${JSON.stringify(data)}\n\n`;
  const work = {...empty, work: ['Task #4: Active']};
  const wire = frame(work) + frame(empty) + frame(work).slice(0,-1);
  const stream = new ReadableStream({start(c) {
    for (const part of [wire.slice(0, 20), wire.slice(20)]) c.enqueue(new TextEncoder().encode(part));
    c.close();
  }});
  const seen = [];
  await consume(stream, s => seen.push(s));
  assert.deepEqual(seen,[work,empty]);
});
