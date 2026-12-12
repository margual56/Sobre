<script lang="ts">
  import { TriangleAlert } from "@lucide/svelte";
  import { api, type Outgoing, type StuckChange } from "$lib/api";
  import { app, ask, attempt, editOutgoing, refreshUnfinished } from "$lib/app.svelte";

  const outgoing = $derived(app.outbox.filter((m) => m.stage === "failed" || m.attempts > 0));

  const settle = (work: () => Promise<void>) =>
    attempt(async () => {
      await work();
      await refreshUnfinished();
    });
  async function dismiss(change: StuckChange) {
    if (await ask(`${change.what} did not work. Stop trying?`, "Stop trying")) await settle(() => api.dismissChange(change.id));
  }
  const state = (m: Outgoing) => ({ failed: "was not sent.", waiting: "is waiting to be sent.", sending: "is being sent." })[m.stage];
</script>

{#each outgoing as m (m.id)}
  <div class="unfinished" role="alert">
    <TriangleAlert size={16} />
    <span class="selectable"><b>“{m.subject || "(no subject)"}” {state(m)}</b> {m.account}: {m.error}</span>
    {#if m.stage !== "sending"}
      <button class="btn small" onclick={() => settle(() => api.sendNow(m.id))}>{m.stage === "failed" ? "Send again" : "Try now"}</button>
      <button class="btn small" onclick={() => attempt(() => editOutgoing(m.id))}>Edit</button>
    {/if}
  </div>
{/each}
{#each app.stuck as change (change.id)}
  <div class="unfinished" role="alert">
    <TriangleAlert size={16} />
    <span class="selectable"><b>{change.what} did not work.</b> {change.account}: {change.error}</span>
    <button class="btn small" onclick={() => settle(() => api.retryChange(change.id))}>Try again</button>
    <button class="btn small" onclick={() => dismiss(change)}>Dismiss</button>
  </div>
{/each}

<style>
  .unfinished {
    display: flex; align-items: center; gap: 10px; padding: 7px 14px; font-size: 13px;
    background: var(--warn-soft); border-bottom: 1px solid var(--line);
  }
  .unfinished > :global(svg) { flex: none; color: var(--warn); }
  span { flex: 1; min-width: 0; overflow-wrap: anywhere; }
</style>
