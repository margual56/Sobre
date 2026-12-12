<script lang="ts">
  import { api, type Account, type PgpStatus } from "$lib/api";
  import { app, ask, attempt, loadEverything, toast } from "$lib/app.svelte";
  import { groupedFingerprint } from "$lib/format";

  let { account, onremoved }: { account: Account; onremoved: () => void } = $props();

  // svelte-ignore state_referenced_locally
  let signature = $state(account.signature);
  let pgp = $state<PgpStatus | null>(null);
  let creating = $state(false);

  const loadKey = () => attempt(async () => (pgp = await api.pgpStatus(account.email, [])));
  void loadKey();

  const saveSignature = () =>
    attempt(async () => {
      await api.setSignature(account.id, signature);
      app.accounts = await api.accounts();
      toast("Signature saved.");
    });

  async function createKey() {
    creating = true;
    await attempt(() => api.pgpCreateKey(account.id));
    await loadKey();
    creating = false;
  }
  async function exportKey() {
    const path = await attempt(() => api.pgpExportKey(account.email));
    if (path) toast(`Saved to ${path}`);
  }

  async function remove() {
    if (!(await ask(`Remove ${account.email} from this computer? Mail stays on the server.`, "Remove"))) return;
    const removed = await attempt(async () => {
      await api.removeAccount(account.id);
      return true;
    });
    if (removed) onremoved();
    await loadEverything();
  }
</script>

{#if app.troubles[account.id]}<p class="error selectable">{app.troubles[account.id]}</p>{/if}
<div class="group">
  <div class="setting">
    <span>Signs in with</span>
    <span class="muted">{account.auth_kind === "oauth" ? "your browser" : "a password"}</span>
  </div>
  {#if app.sync[account.id]}
    <div class="setting"><span>Status</span><span class="muted">{app.sync[account.id]}</span></div>
  {/if}
</div>

<h3>Signature</h3>
<textarea bind:value={signature} onchange={saveSignature} rows="4" aria-label="Signature" placeholder="Added to the end of mail you write from this account"></textarea>

<h3>PGP key</h3>
<div class="group">
  <div class="setting">
    {#if !pgp}
      <span class="muted">Loading…</span>
    {:else if !pgp.available}
      <span class="muted">Install <code>gnupg</code> to sign and encrypt messages.</span>
    {:else if pgp.own_key}
      <span class="selectable fingerprint">{groupedFingerprint(pgp.own_key.fingerprint)}</span>
      <button class="btn small" onclick={exportKey}>Save public key…</button>
    {:else}
      <span>No key yet<small>You need one to sign messages and to read encrypted ones.</small></span>
      <button class="btn small" disabled={creating} onclick={createKey}>{creating ? "Creating…" : "Create key"}</button>
    {/if}
  </div>
</div>

<button class="btn small danger remove" onclick={remove}>Remove this account…</button>

<style>
  textarea { width: 100%; resize: vertical; }
  .fingerprint { font-family: ui-monospace, monospace; font-size: 12px; }
  .remove { margin-top: 20px; }
</style>
