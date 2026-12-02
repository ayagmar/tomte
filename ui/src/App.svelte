<script lang="ts">
  import { onMount } from 'svelte';
  import {
    login,
    lockTab,
    csrfSlot,
    authMismatch,
    reauthenticate,
    read,
    mutation,
    type Action,
  } from './session';
  import { Button } from 'bits-ui';
  import {
    invalidation,
    sections,
    snapshot,
    watermark,
    neighbors,
    canClear,
    secondsLeft,
    fleetCauses,
    capabilities,
    queued,
    type Snapshot,
  } from './projection';
  type Connection =
    | 'locked'
    | 'connecting'
    | 'live'
    | 'retrying'
    | 'locking'
    | 'retry-lock'
    | 'reauthenticate';
  let token = $state(''),
    connection = $state<Connection>('locked'),
    message = $state('');
  let rows = $state<Snapshot>(),
    received = $state(0),
    tick = $state(0),
    selected = $state('');
  let session: AbortController | undefined;
  let busy = $state(false);
  function disconnect() {
    session?.abort();
    session = undefined;
    rows = undefined;
    token = '';
    busy = false;
    message = '';
  }
  function requireLogin() {
    disconnect();
    connection = reauthenticate.state;
    message = reauthenticate.message;
  }
  onMount(() => {
    if (sessionStorage.getItem(csrfSlot)) void observe(begin());
    const timer = setInterval(() => (tick = performance.now()), 500);
    return () => {
      session?.abort();
      clearInterval(timer);
    };
  });
  function begin() {
    session?.abort();
    session = new AbortController();
    connection = 'connecting';
    message = '';
    return session;
  }
  async function lock() {
    if (connection === 'locking') return;
    disconnect();
    connection = 'locking';
    const outcome = await lockTab(sessionStorage);
    connection = outcome.state;
    message = outcome.message;
  }
  async function signIn(e: SubmitEvent) {
    e.preventDefault();
    const controller = begin();
    const exchange = login(token, controller.signal);
    token = '';
    try {
      const r = await exchange;
      if (controller.signal.aborted) return;
      const csrf = r.headers.get('X-Tomte-CSRF') ?? '';
      if (!r.ok || !csrf) throw Error();
      sessionStorage.setItem(csrfSlot, csrf);
    } catch {
      if (controller.signal.aborted) return;
      disconnect();
      connection = 'locked';
      message = 'Sign-in failed. Check the current dashboard.token.';
      return;
    }
    await observe(controller);
  }
  async function observe(controller: AbortController) {
    const signal = controller.signal;
    while (!signal.aborted) {
      try {
        const csrf = sessionStorage.getItem(csrfSlot) ?? '';
        if (!csrf) {
          requireLogin();
          return;
        }
        const r = await read('/api/snapshot', signal, undefined, csrf);
        if (authMismatch(r.status)) {
          if (!signal.aborted) requireLogin();
          return;
        }
        if (!r.ok) throw Error();
        const next = snapshot(await r.json());
        if (signal.aborted) return;
        rows = next;
        received = tick = performance.now();
        connection = 'live';
        const stream = await read('/api/events', signal, watermark(next), csrf);
        if (authMismatch(stream.status)) {
          if (!signal.aborted) requireLogin();
          return;
        }
        if (!stream.ok || !stream.body) throw Error();
        await invalidation(stream.body, next);
      } catch {
        if (signal.aborted) return;
        connection = 'retrying';
        await new Promise((resolve) => setTimeout(resolve, 1000));
      }
    }
  }
  async function send(
    action: Action,
    version: number,
    fields: Record<string, unknown>,
  ) {
    if (!session || busy || connection !== 'live') return;
    const signal = session.signal;
    busy = true;
    message = '';
    const submit = mutation(
      action,
      version,
      fields,
      sessionStorage.getItem(csrfSlot) ?? '',
      signal,
      requireLogin,
    );
    try {
      let response;
      try {
        response = await submit();
      } catch {
        if (signal.aborted) return;
        response = await submit();
      }
      if (signal.aborted) return;
      message = response.ok
        ? 'Recorded.'
        : response.status === 409
          ? 'Refused. Check the current state before trying again.'
          : 'Request refused. Sign in again if your session expired.';
    } catch {
      if (!signal.aborted)
        message = 'Outcome unknown. Check the current state.';
    } finally {
      if (!signal.aborted) busy = false;
    }
  }
  function form(e: SubmitEvent) {
    e.preventDefault();
    return new FormData(e.currentTarget as HTMLFormElement);
  }
  let elapsed = $derived(Math.max(0, tick - received));
</script>

<header><strong>Tomte</strong><span>Local control room</span></header>
<main>
  {#if connection === 'locked' || connection === 'reauthenticate'}<h1>
      Open the control room
    </h1>
    <form onsubmit={signIn}>
      <label
        >Token from <code>dashboard.token</code>
        <input
          type="password"
          required
          autocomplete="off"
          bind:value={token}
        /></label
      ><Button.Root type="submit">Sign in</Button.Root>
    </form>
  {:else}<div class="heading">
      <h1>Control room</h1>
      <Button.Root
        onclick={lock}
        disabled={connection === 'locking' || connection === 'connecting'}
        >Lock dashboard</Button.Root
      >
    </div>
    <p role="status">{connection}</p>{/if}
  {#if message}<p role="status">{message}</p>{/if}
  {#if rows}{@const room = rows.room}
    <section>
      <h2>Fleet</h2>
      <p>
        Local telemetry: {room.sample_age_ms === null
          ? 'unknown'
          : room.sample_age_ms + elapsed > room.fresh_for_ms
            ? 'stale'
            : 'fresh'}
      </p>
      {#each new Set(['local', ...room.cordons.map((c) => c.host)]) as host}<h3>
          {host}
        </h3>
        <dl>
          {#each capabilities as capability}<dt>{capability}</dt>
            <dd>
              {fleetCauses(room.cordons, host, capability)
                .map((c) => c.cause)
                .join(', ') || 'No cordon'}
            </dd>{/each}
        </dl>{/each}
      {#each room.cordons as c}<p>
          {c.host} / {c.capability}: {c.cause} ({c.state}) {#if canClear(c)}<button
              disabled={busy}
              onclick={() =>
                send('clear-cause', c.version, {
                  host: c.host,
                  capability: c.capability,
                  cause: c.cause,
                })}>Clear cause</button
            >{/if}
        </p>{:else}<p>No active cordons.</p>{/each}
    </section>
    <section>
      <h2>Blocker neighborhood</h2>
      <label
        >Task <select bind:value={selected}
          ><option value="">Select a task</option>{#each room.tasks as t}<option
              value={t.id}>{t.id} ({t.lane ?? 'unknown lane'})</option
            >{/each}</select
        ></label
      >
      {#if selected}{@const n = neighbors(room.tasks, selected)}
        <p>
          {room.tasks.find((t) => t.id === selected)?.reason ??
            'No attempt recorded.'}
        </p>
        <p>
          Depends on: {n.before?.join(', ') || (n.before ? 'none' : 'unknown')}
        </p>
        <p>Required by: {n.after.join(', ') || 'none'}</p>{/if}
    </section>
    <section>
      <h2>Decision inbox</h2>
      {#each room.decisions as d (d.id + ':' + d.version)}<form
          onsubmit={(e) =>
            send('answer-decision', d.version, {
              decision: d.id,
              choice: form(e).get('choice'),
            })}
        >
          <p>
            {d.id} · {d.attempt} · {secondsLeft(d.remaining_ms, elapsed)} s until
            park
          </p>
          <label>Answer <input required name="choice" maxlength="256" /></label
          ><button disabled={busy}>Answer decision</button>
        </form>{:else}<p>No open decisions.</p>{/each}
    </section>
    <section>
      <h2>Incidents</h2>
      {#each room.incidents.filter((i) => i.status !== 'resolved') as i (i.id + ':' + i.version)}<form
          onsubmit={(e) => {
            const text = form(e).get('reason');
            return i.status === 'open'
              ? send('acknowledge', i.version, { incident: i.id, note: text })
              : send('resolve', i.version, {
                  incident: i.id,
                  resolution: text,
                });
          }}
        >
          <p>{i.severity}: {i.kind} · {i.entity} · {i.status}</p>
          <label>Reason <input name="reason" required maxlength="256" /></label
          ><button disabled={busy}
            >{i.status === 'open' ? 'Acknowledge' : 'Resolve'}</button
          >
        </form>{:else}<p>No open incidents.</p>{/each}
    </section>
    <section>
      <h2>Attempts and next-turn steering</h2>
      {#each room.attempts as a (a.id + ':' + a.version)}<p>
          {a.task} / {a.id} · {a.state} · workers {a.workers.join(', ') ||
            'unassigned'}
        </p>
        {#each room.steering.filter((p) => p.attempt === a.id && p.state === 'bound') as turn}<p
          >
            {turn.choice} bound to generation {turn.generation}; waiting for
            runtime dispatch.
          </p>{/each}
        {#if queued(room, a)}<p>
            {queued(room, a)?.choice} queued for generation {a.generation}.
          </p>
        {:else if !a.terminal}<form
            onsubmit={(e) => {
              const f = form(e);
              return send('steer', a.version, {
                attempt: a.id,
                next_generation: a.generation,
                choice: f.get('choice'),
                note: f.get('note') || null,
              });
            }}
          >
            <label
              >Next turn <select name="choice"
                ><option value="explain_blocker">Explain the blocker</option
                ><option value="summarize_evidence">Summarize evidence</option
                ><option value="verify_assumptions">Verify assumptions</option
                ></select
              ></label
            ><label
              >Optional untrusted note <input
                name="note"
                maxlength="256"
              /></label
            ><button disabled={busy}>Queue for generation {a.generation}</button
            >
          </form>{/if}{:else}<p>No attempts.</p>{/each}
    </section>
    <section>
      <h2>Outcome receipts</h2>
      {#each room.receipts as r}<p>
          {r.id}: {r.task} · {r.state} · {r.launches} launches, {r.reworks} reworks
          · {r.spec}
        </p>
        <p>
          {r.evidence.length} evidence records · PR {r.pr ?? 'none'} · landed {r.landed ??
            'not recorded'}
        </p>
        <p>
          Open decisions: {r.decisions.join(', ') || 'none'} · Incidents: {r.incidents.join(
            ', ',
          ) || 'none'}
        </p>
        {#if r.evidence.length}<details>
            <summary>Evidence bindings and verdicts</summary
            >{#each r.evidence as entry}<pre>{JSON.stringify(
                  entry,
                  null,
                  2,
                )}</pre>{/each}
          </details>{/if}{:else}<p>No receipts.</p>{/each}
    </section>
    {#each sections as key}{#if rows.activity[key].length}<section>
          <h2>{key}</h2>
          <ul>
            {#each rows.activity[key] as row}<li>{row}</li>{/each}
          </ul>
        </section>{/if}{/each}
  {/if}
</main>
