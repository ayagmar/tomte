export const sections = ['now', 'work', 'waits', 'why', 'evidence', 'budgets', 'permits'] as const;
export type Section = typeof sections[number];
export type Snapshot = Record<Section, string[]>;

export function snapshot(value: unknown): Snapshot {
  if (!value || typeof value !== 'object') throw Error('Missing snapshot');
  for (const key of sections) {
    const rows: unknown = Reflect.get(value, key);
    if (!Array.isArray(rows) || !rows.every(row => typeof row === 'string')) throw Error('Invalid snapshot');
  }
  return value as Snapshot;
}

// The daemon sends only LF-delimited full snapshots. Never apply a partial frame.
export async function consume(body: ReadableStream<Uint8Array>, apply: (rows: Snapshot) => void) {
  const decoder = new TextDecoder();
  const reader = body.getReader();
  let pending = '';
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) return;
      pending += decoder.decode(value, { stream: true });
      let end;
      while ((end = pending.indexOf('\n\n')) !== -1) {
        const frame = pending.slice(0, end).split('\n');
        pending = pending.slice(end + 2);
        const data = frame.find(line => line.startsWith('data: '));
        if (frame.includes('event: snapshot') && data) apply(snapshot(JSON.parse(data.slice(6))));
      }
    }
  } finally { await reader.cancel(); }
}
