<script lang="ts">
  import { api } from "$lib/api";
  import { app, attempt, refreshStatus, toast } from "$lib/app.svelte";

  let passphrase = $state("");
  let repeated = $state("");
  let working = $state(false);

  async function switchMode(mode: "wallet" | "passphrase") {
    if (mode === "passphrase" && passphrase !== repeated) return toast("The two passphrases do not match.");
    working = true;
    const ok = await attempt(async () => {
      await api.setKeyMode(mode, mode === "passphrase" ? passphrase : null);
      return true;
    });
    working = false;
    if (ok) {
      passphrase = repeated = "";
      await refreshStatus();
      toast(mode === "passphrase" ? "The mail store is now protected by your passphrase." : "The key is now kept in the system wallet.");
    }
  }

  async function importKeys() {
    const names = await attempt(api.pgpImportFile);
    if (names?.length) toast(`Imported the key of ${names.join(", ")}.`);
  }
</script>

<h3>Stored mail</h3>
{#if app.keyMode === "wallet"}
  <p>Your mail is encrypted on this computer. The key is in your system wallet, so Sobre opens by itself, but other programs running as you could ask for it.</p>
  <details>
    <summary>Use a passphrase instead</summary>
    <p class="muted">You type it every time Sobre starts. If you forget it, you have to add your accounts and download your mail again.</p>
    <form onsubmit={(e) => { e.preventDefault(); void switchMode("passphrase"); }}>
      <input type="password" bind:value={passphrase} placeholder="New passphrase (8+ characters)" aria-label="New passphrase" />
      <input type="password" bind:value={repeated} placeholder="Repeat it" aria-label="Repeat the passphrase" />
      <button class="btn" disabled={working || passphrase.length < 8}>{working ? "Re-encrypting…" : "Protect with this passphrase"}</button>
    </form>
  </details>
{:else}
  <p>Your mail is encrypted on this computer with your passphrase, which is stored nowhere.</p>
  <div class="row">
    <button class="btn small" onclick={() => attempt(api.lock)}>Lock now</button>
    <button class="btn small" disabled={working} onclick={() => switchMode("wallet")}>{working ? "Re-encrypting…" : "Keep the key in the system wallet instead"}</button>
  </div>
{/if}

<h3>Encrypted messages (PGP)</h3>
<p>To write to someone encrypted, import their public key first. Your own keys are under Accounts.</p>
<button class="btn small" onclick={importKeys}>Import a key…</button>

<style>
  summary { color: var(--accent); cursor: pointer; width: fit-content; }
  form { display: flex; flex-direction: column; align-items: flex-start; gap: 8px; }
  input { width: 100%; }
</style>
