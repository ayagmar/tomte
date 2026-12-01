<script lang="ts">
  import { onMount } from 'svelte';
  import { login, logout, read } from './session';
  import { Button } from 'bits-ui';
  import { consume, sections, snapshot, type Snapshot, type Section } from './projection';

  let token = $state('');
  let connection = $state<'locked' | 'connecting' | 'live' | 'retrying' | 'locking'>('locked');
  let error = $state('');
  let rows = $state<Snapshot>();
  let updated = $state('');
  let session: AbortController | undefined;
  const empty: Record<Section, string> = {now:'No live launches.', work:'No tasks.', waits:'No recorded waits.', why:'No attempts to explain.', evidence:'No review or CI observations.', budgets:'No journaled budgets.', permits:'No reserved permits.'};
  function close() {
    session?.abort(); session = undefined;
    token = ''; rows = undefined; updated = ''; connection = 'locked';
  }
  onMount(() => {
    const controller = begin();
    void observe(controller);
    return close;
  });
  function begin() {
    session = new AbortController();
    error = ''; connection = 'connecting';
    return session;
  }
  async function lock() {
    close();
    connection = 'locking';
    try {
      if (!(await logout()).ok) throw Error();
    } catch { error = 'Could not clear the browser cookie. Restart the daemon to invalidate it.'; }
    connection = 'locked';
  }
  async function signIn(event: SubmitEvent) {
    event.preventDefault();
    const controller = begin();
    const exchange = login(token, controller.signal);
    token = '';
    try {
      const response = await exchange;
      if (!response.ok) throw Error();
    } catch {
      if (!controller.signal.aborted) { close(); error = 'Sign-in failed. Check the daemon and its current token.'; }
      return;
    }
    await observe(controller);
  }
  async function observe(controller: AbortController) {
    function apply(next: Snapshot) {
      if (controller.signal.aborted) return;
      rows = next; updated = new Date().toLocaleTimeString(); connection = 'live';
    }
    while (!controller.signal.aborted) {
      try {
        for (const path of ['/api/snapshot', '/api/events'] as const) {
          const response = await read(path, controller.signal);
          if (controller.signal.aborted) return;
          if (response.status === 401) { close(); return; }
          if (!response.ok || !response.body) throw Error('Projection unavailable');
          if (path === '/api/snapshot') apply(snapshot(await response.json()));
          else await consume(response.body, apply);
        }
      } catch { /* Dropped connections restart from a full snapshot. */ }
      if (controller.signal.aborted) return;
      connection = 'retrying';
      await new Promise(resolve => setTimeout(resolve, 1500));
    }
  }
</script>
<header><strong>Tomte</strong><span>Local dashboard</span></header>
<main>
  {#if connection === 'locked'}
    <h1>Open your dashboard</h1>
    <p>Use the token in <code>dashboard.token</code> in your daemon’s state directory.</p>
    <form onsubmit={signIn}>
      <label for="token">Session token</label>
      <input id="token" type="password" autocomplete="off" required bind:value={token} />
      <Button.Root type="submit">Sign in</Button.Root>
    </form>
    {#if error}<p role="alert">{error}</p>{/if}
  {:else if connection === 'locking'}
    <p role="status">Clearing session…</p>
  {:else}
    <div class="heading"><h1>Activity</h1><Button.Root onclick={lock}>Lock dashboard</Button.Root></div>
    <p><span role="status">{connection === 'live' ? 'Connected' : connection === 'connecting' ? 'Connecting…' : 'Disconnected. Retrying…'}</span>{updated ? ` · Last snapshot ${updated}` : ''}</p>
    {#if rows}
      {#each sections as key}
        <section><h2>{key}</h2>
          {#if rows[key].length}<ul>{#each rows[key] as row}<li>{row}</li>{/each}</ul>
          {:else}<p>{empty[key]}</p>{/if}
        </section>
      {/each}
    {/if}
  {/if}
</main>
