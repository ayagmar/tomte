<script lang="ts">
  import { onDestroy } from 'svelte';
  import { Button } from 'bits-ui';
  import { consume, sections, snapshot, type Snapshot, type Section } from './projection';

  let token = $state('');
  let connection = $state<'locked' | 'connecting' | 'live' | 'retrying'>('locked');
  let error = $state('');
  let rows = $state<Snapshot>();
  let updated = $state('');
  let session: AbortController | undefined;
  const empty: Record<Section, string> = {now:'No live launches.', work:'No tasks.', waits:'No recorded waits.', why:'No attempts to explain.', evidence:'No review or CI observations.', budgets:'No journaled budgets.', permits:'No reserved permits.'};
  function close() {
    session?.abort(); session = undefined;
    token = ''; rows = undefined; updated = ''; connection = 'locked';
  }
  onDestroy(close);
  async function signIn(event: SubmitEvent) {
    event.preventDefault();
    const controller = new AbortController();
    session = controller;
    const options: RequestInit = { headers: { Authorization: `Bearer ${token.trim()}` }, signal: controller.signal, redirect:'error', credentials:'omit', cache:'no-store' };
    token = ''; error = ''; connection = 'connecting';
    function apply(next: Snapshot) {
      if (controller.signal.aborted) return;
      rows = next; updated = new Date().toLocaleTimeString(); connection = 'live';
    }
    while (!controller.signal.aborted) {
      try {
        for (const path of ['/api/snapshot', '/api/events']) {
          const response = await fetch(path, options);
          if (response.status === 401) { close(); error = 'Token refused. Use the token from this daemon session.'; return; }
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
  {:else}
    <div class="heading"><h1>Activity</h1><Button.Root onclick={close}>Lock dashboard</Button.Root></div>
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
