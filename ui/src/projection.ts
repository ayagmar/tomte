export const sections = [
  'now',
  'work',
  'waits',
  'why',
  'evidence',
  'budgets',
  'permits',
] as const;
export type Section = (typeof sections)[number];
export interface Decision {
  id: string;
  attempt: string;
  version: number;
  remaining_ms: number;
}
export interface Cordon {
  host: string;
  capability: string;
  cause: string;
  state: string;
  version: number;
}
export interface Incident {
  id: string;
  kind: string;
  severity: string;
  entity: string;
  status: string;
  version: number;
}
export interface Task {
  id: string;
  lane: string | null;
  reason: string | null;
  dependencies: string[] | null;
}
export interface Attempt {
  id: string;
  task: string;
  workers: number[];
  state: string;
  terminal: boolean;
  generation: number;
  version: number;
}
interface Room {
  decisions: Decision[];
  incidents: Incident[];
  cordons: Cordon[];
  tasks: Task[];
  attempts: Attempt[];
  sample_age_ms: number | null;
  fresh_for_ms: number;
  receipts: {
    id: string;
    task: string;
    spec: string;
    state: string;
    launches: number;
    reworks: number;
    evidence: { binding: unknown; verdict: unknown; seat: unknown }[];
    pr: number | null;
    head: string | null;
    landed: string | null;
    incidents: string[];
    decisions: string[];
  }[];
  steering: {
    attempt: string;
    generation: number;
    choice: string;
    state: 'pending' | 'bound';
  }[];
}
export interface Snapshot {
  epoch: string;
  cursor: number;
  activity: Record<Section, string[]>;
  room: Room;
}
export function snapshot(value: Snapshot): Snapshot {
  if (
    !/^[a-f0-9]{32}$/.test(value?.epoch) ||
    !Number.isSafeInteger(value.cursor) ||
    value.cursor < 0
  )
    throw Error('Invalid watermark');
  for (const key of sections)
    if (
      !Array.isArray(value.activity?.[key]) ||
      !value.activity[key].every((v) => typeof v === 'string')
    )
      throw Error('Invalid activity');
  for (const key of [
    'decisions',
    'incidents',
    'cordons',
    'tasks',
    'attempts',
    'receipts',
    'steering',
  ] as const)
    if (!Array.isArray(value.room?.[key])) throw Error('Invalid room');
  return value;
}
export const watermark = (s: Snapshot) => `${s.epoch}:${s.cursor}`;
export function neighbors(tasks: Task[], id: string) {
  return {
    before: tasks.find((t) => t.id === id)?.dependencies,
    after: tasks.filter((t) => t.dependencies?.includes(id)).map((t) => t.id),
  };
}
export const canClear = (c: Cordon) =>
  c.state === 'manual' && !c.cause.startsWith('auto:');
export const capabilities = [
  'heavy',
  'browser',
  'forge',
  'runtime-claude',
  'runtime-pi',
] as const;
export const fleetCauses = (
  cordons: Cordon[],
  host: string,
  capability: string,
) =>
  cordons.filter(
    (c) =>
      c.host === host &&
      (c.capability === 'all' || c.capability === capability),
  );
export const queued = (room: Room, a: Attempt) =>
  room.steering.find(
    (p) => p.attempt === a.id && p.generation === a.generation,
  );
export const secondsLeft = (ms: number, elapsed: number) =>
  Math.max(0, Math.ceil((ms - elapsed) / 1000));
// Deltas invalidate the projection. Coalesce a burst by fetching one new snapshot
// and reconnecting after its watermark, not the last invalidation in the burst.
export async function invalidation(
  body: ReadableStream<Uint8Array>,
  s: Snapshot,
) {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let pending = '';
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) throw Error('Disconnected');
      pending += decoder.decode(value, { stream: true });
      let end;
      while ((end = pending.indexOf('\n\n')) !== -1) {
        const lines = pending.slice(0, end).split('\n');
        pending = pending.slice(end + 2);
        if (lines.every((l) => l.startsWith(':'))) continue;
        if (
          lines.includes('event: delta') &&
          lines.includes(`id: ${s.epoch}:${s.cursor + 1}`)
        )
          return 'delta';
        return 'reset';
      }
      if (pending.length > 8192) return 'reset';
    }
  } finally {
    await reader.cancel();
  }
}
