<script lang="ts">
  import { TriangleAlert } from "@lucide/svelte";
  import { api, type StuckChange } from "$lib/api";
  import { app, ask, attempt } from "$lib/app.svelte";

  async function settle(change: StuckChange, how: (id: number) => Promise<void>) {
    await attempt(async () => {
      await how(change.id);
      app.stuck = await api.stuckChanges();
    });
  }
  async function dismiss(change: StuckChange) {
    if (await ask(`${change.what} did not work. Stop trying?`, "Stop trying")) await settle(change, api.dismissChange);
  }
</script>

{#each app.stuck as change (change.id)}
  <div class="stuck" role="alert">
    <TriangleAlert size={16} />
    <span class="selectable"><b>{change.what} did not work.</b> {change.account}: {change.error}</span>
    <button class="btn small" onclick={() => settle(change, api.retryChange)}>Try again</button>
    <button class="btn small" onclick={() => dismiss(change)}>Dismiss</button>
  </div>
{/each}

<style>
  .stuck {
    display: flex; align-items: center; gap: 10px; padding: 7px 14px; font-size: 13px;
    background: var(--warn-soft); border-bottom: 1px solid var(--line);
  }
  .stuck > :global(svg) { flex: none; color: var(--warn); }
  span { flex: 1; min-width: 0; overflow-wrap: anywhere; }
</style>
