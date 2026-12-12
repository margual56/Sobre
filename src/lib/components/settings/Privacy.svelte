<script lang="ts">
  import { api, type Settings } from "$lib/api";
  import { attempt } from "$lib/app.svelte";
  import Toggle from "./Toggle.svelte";

  let { settings = $bindable(), save }: { settings: Settings; save: () => Promise<unknown> } = $props();

  let blocked = $state<string[]>([]);
  let newBlock = $state("");

  const loadBlocked = () => attempt(async () => (blocked = await api.blocked()));
  void loadBlocked();

  async function block() {
    if (await attempt(() => api.block(newBlock))) newBlock = "";
    await loadBlocked();
  }
  async function unblock(pattern: string) {
    await attempt(() => api.unblock(pattern));
    await loadBlocked();
  }
</script>

<div class="group">
  <Toggle label="Show sender icons" hint="Fetched from the senders' websites." bind:checked={settings.fetch_icons} onchange={save} />
  <Toggle label="Move suspicious mail to Spam" hint="Mail whose sender fails verification." bind:checked={settings.auto_junk_failed} onchange={save} />
</div>

<h3>Blocked senders</h3>
<form class="row" onsubmit={(e) => { e.preventDefault(); void block(); }}>
  <input bind:value={newBlock} placeholder="Address or domain" aria-label="Address or domain to block" spellcheck="false" />
  <button class="btn" disabled={!newBlock.trim()}>Block</button>
</form>
{#if blocked.length}
  <div class="group">
    {#each blocked as pattern (pattern)}
      <div class="setting"><span class="selectable">{pattern}</span><button class="btn small" onclick={() => unblock(pattern)}>Unblock</button></div>
    {/each}
  </div>
{:else}
  <p class="muted">Nobody is blocked.</p>
{/if}

<style>
  form { margin-bottom: 10px; }
  input { flex: 1; min-width: 0; }
</style>
