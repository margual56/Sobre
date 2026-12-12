<script lang="ts">
  import { getVersion } from "@tauri-apps/api/app";
  import { ChartColumn, HardDriveDownload, Signature, Trash2, X } from "@lucide/svelte";
  import { groupedFingerprint } from "$lib/format";
  import { api, type InstallStatus, type PgpStatus, type Settings } from "$lib/api";
  import { app, applyTheme, ask, attempt, loadEverything, loadMessages, refreshStatus, toast } from "$lib/app.svelte";

  let settings = $state<Settings | null>(null);
  let blocked = $state<string[]>([]);
  let newBlock = $state("");
  let passphrase = $state("");
  let passphrase2 = $state("");
  let working = $state(false);
  let version = $state("");
  void getVersion().then((v) => (version = v)).catch(() => {});

  void attempt(async () => {
    settings = await api.settings();
    blocked = await api.blocked();
  });

  let install = $state<InstallStatus | null>(null);
  void api.installStatus().then((s) => (install = s)).catch(() => {});

  async function installApp() {
    working = true;
    const done = await attempt(api.installApp);
    working = false;
    if (done) {
      install = done;
      toast("Sobre is installed. You will find it in your application menu.");
    }
  }
  async function uninstall() {
    if (!(await ask("Remove Sobre from the application menu and delete the installed program? Your mail and settings stay.", "Uninstall"))) return;
    const done = await attempt(api.uninstallApp);
    if (done) {
      install = done;
      toast("Sobre was uninstalled. Your mail and settings were kept.");
    }
  }

  const save = () => attempt(() => api.setSettings($state.snapshot(settings!)));

  async function saveGrouping() {
    await save();
    app.grouped = settings!.conversations;
    app.conversation = [];
    await attempt(loadMessages);
  }

  let editingSignatureOf = $state<number | null>(null);
  let signature = $state("");
  function editSignature(id: number, current: string) {
    editingSignatureOf = editingSignatureOf === id ? null : id;
    signature = current;
  }
  async function saveSignature(id: number) {
    await attempt(async () => {
      await api.setSignature(id, signature);
      app.accounts = await api.accounts();
      editingSignatureOf = null;
    });
  }

  let keys = $state<Record<number, PgpStatus>>({});
  async function loadKeys() {
    for (const a of app.accounts) keys[a.id] = await api.pgpStatus(a.email, []);
  }
  void attempt(loadKeys);
  async function createKey(id: number) {
    working = true;
    await attempt(() => api.pgpCreateKey(id));
    await attempt(loadKeys);
    working = false;
  }
  async function importKeys() {
    const names = await attempt(api.pgpImportFile);
    if (!names?.length) return;
    toast(`Imported the key of ${names.join(", ")}.`);
    await attempt(loadKeys);
  }
  async function exportKey(email: string) {
    const path = await attempt(() => api.pgpExportKey(email));
    if (path) toast(`Saved to ${path}`);
  }

  async function removeAccount(id: number, email: string) {
    if (!(await ask(`Remove ${email} from this computer? Mail stays on the server.`, "Remove"))) return;
    await attempt(() => api.removeAccount(id));
    await loadEverything();
  }
  async function addBlock() {
    const added = await attempt(() => api.block(newBlock));
    if (added) {
      newBlock = "";
      blocked = await api.blocked();
    }
  }
  async function unblock(pattern: string) {
    await attempt(() => api.unblock(pattern));
    blocked = await api.blocked();
  }
  async function switchMode(mode: "wallet" | "passphrase") {
    if (mode === "passphrase" && passphrase !== passphrase2) return toast("The two passphrases do not match.");
    working = true;
    const ok = await attempt(async () => {
      await api.setKeyMode(mode, mode === "passphrase" ? passphrase : null);
      return true;
    });
    working = false;
    if (ok) {
      passphrase = passphrase2 = "";
      await refreshStatus();
      toast(mode === "passphrase" ? "The mail store is now protected by your passphrase." : "The key is now kept in the system wallet.");
    }
  }
</script>

<div class="overlay">
  <div class="modal">
    <div class="title"><h2>Settings</h2><button class="x" onclick={() => (app.dialog = null)}><X size={18} /></button></div>

    <h3>Accounts</h3>
    {#each app.accounts as a}
      <div class="item">
        <span class="selectable">{a.email} <span class="muted">· {a.auth_kind === "oauth" ? "browser sign-in" : "password"}{#if app.sync[a.id]} · {app.sync[a.id].state}{/if}</span></span>
        <span class="buttons">
          <button class="btn small" onclick={() => editSignature(a.id, a.signature)}><Signature size={14} />Signature</button>
          <button class="btn small danger" onclick={() => removeAccount(a.id, a.email)}><Trash2 size={14} />Remove</button>
        </span>
      </div>
      {#if editingSignatureOf === a.id}
        <div class="signature">
          <!-- svelte-ignore a11y_autofocus -->
          <textarea bind:value={signature} rows="4" autofocus placeholder="Added to the end of mail you write from this account"></textarea>
          <button class="btn small primary" onclick={() => saveSignature(a.id)}>Save</button>
          <button class="btn small" onclick={() => (editingSignatureOf = null)}>Cancel</button>
        </div>
      {/if}
      {#if app.sync[a.id]?.state === "error"}<p class="error selectable">{app.sync[a.id].detail}</p>{/if}
    {/each}
    <button class="btn small" onclick={() => (app.dialog = "account")}>Add account…</button>

    {#if settings}
      <h3>General</h3>
      <div class="theme">
        <span>Appearance</span>
        <div class="seg">
          {#each [["system", "System"], ["light", "Light"], ["dark", "Dark"]] as const as [value, label]}
            <button class:on={settings.theme === value} onclick={() => { settings!.theme = value; applyTheme(value); void save(); }}>{label}</button>
          {/each}
        </div>
      </div>
      <label class="check"><input type="checkbox" bind:checked={settings.conversations} onchange={saveGrouping} /> Group messages into conversations</label>
      <label class="check"><input type="checkbox" bind:checked={settings.notifications} onchange={save} /> Notify me about new mail</label>
      <label class="check"><input type="checkbox" bind:checked={settings.autostart} onchange={save} /> Start in the background when I log in</label>
      <label class="check"><input type="checkbox" bind:checked={settings.check_updates} onchange={save} /> Check for a new version when the app starts (AppImage only)</label>
      <label class="check"><input type="checkbox" bind:checked={settings.fetch_icons} onchange={save} /> Fetch sender icons from their websites</label>
      <label class="check"><input type="checkbox" bind:checked={settings.auto_junk_failed} onchange={save} /> Move mail that fails verification to Spam automatically</label>
      {#if !app.hasTray}
        <p class="muted">No tray icon: install <code>libayatana-appindicator</code> and restart. Until then, closing the window quits the app.</p>
      {/if}
    {/if}

    <h3>Blocked senders</h3>
    {#each blocked as pattern}
      <div class="item"><span class="selectable">{pattern}</span><button class="btn small" onclick={() => unblock(pattern)}>Unblock</button></div>
    {:else}
      <p class="muted">Nobody is blocked.</p>
    {/each}
    <form class="row" onsubmit={(e) => { e.preventDefault(); void addBlock(); }}>
      <input bind:value={newBlock} placeholder="address or domain" style="flex:1" spellcheck="false" />
      <button class="btn small" disabled={!newBlock.trim()}>Block</button>
    </form>

    <h3>Encryption</h3>
    <p>Everything this app stores is in one encrypted database.
      {#if app.keyMode === "wallet"}
        Its key is kept in your system wallet, so the app opens by itself. Other programs running as you could ask the wallet for that key.
      {:else}
        Its key comes from your passphrase and is stored nowhere. Nothing else on this computer can read your mail.
      {/if}
    </p>
    {#if app.keyMode === "wallet"}
      <div class="row">
        <input type="password" bind:value={passphrase} placeholder="New passphrase (8+ characters)" style="flex:1" />
        <input type="password" bind:value={passphrase2} placeholder="Repeat it" style="flex:1" />
      </div>
      <p><button class="btn small" disabled={working || passphrase.length < 8} onclick={() => switchMode("passphrase")}>{working ? "Re-encrypting…" : "Protect with a passphrase"}</button></p>
      <p class="muted">A forgotten passphrase cannot be recovered; you would add your accounts again and re-download your mail.</p>
    {:else}
      <div class="row">
        <button class="btn small" onclick={() => attempt(api.lock)}>Lock now</button>
        <button class="btn small" disabled={working} onclick={() => switchMode("wallet")}>Keep the key in the system wallet instead</button>
      </div>
    {/if}

    <h3>PGP</h3>
    {#if Object.values(keys).some((k) => !k.available)}
      <p class="muted">Install <code>gnupg</code> to sign and encrypt messages.</p>
    {:else}
      <p>Sign and encrypt messages with the keys in your GnuPG keyring. To write to someone encrypted, import their public key first.</p>
      {#each app.accounts as a}
        {@const own = keys[a.id]?.own_key}
        <div class="item">
          <span class="selectable">{a.email}<br /><span class="muted">{own ? groupedFingerprint(own.fingerprint) : "No key"}</span></span>
          {#if own}<button class="btn small" onclick={() => exportKey(a.email)}>Save public key…</button>
          {:else}<button class="btn small" disabled={working} onclick={() => createKey(a.id)}>{working ? "Creating…" : "Create key"}</button>{/if}
        </div>
      {/each}
      <button class="btn small" onclick={importKeys}>Import key…</button>
    {/if}

    {#if install && (install.available || install.installed)}
      <h3>Installation</h3>
      {#if install.installed}
        <p>Sobre is installed: it is in your application menu and lives at <code class="selectable">{install.program}</code>.
          {#if install.available && !install.running_installed}This window is still running from the downloaded file. Quit and start Sobre from the menu; after that you can delete the download.{/if}
        </p>
        <button class="btn small danger" onclick={uninstall}>Uninstall</button>
      {:else}
        <p>You are running Sobre straight from the downloaded file. Installing copies it to <code class="selectable">{install.program}</code> and adds it, with its icon, to your application menu.</p>
        <button class="btn small primary" disabled={working} onclick={installApp}><HardDriveDownload size={14} />Install</button>
      {/if}
    {/if}

    <h3>Demo mailbox</h3>
    {#if app.demo}
      <p>You are looking at made-up mail. Your own accounts are closed and untouched.</p>
      <button class="btn small" onclick={() => attempt(api.leaveDemo)}>Back to my mail</button>
    {:else}
      <p>Swap your mail for a made-up account with sample messages, so you can take screenshots without showing anything private. Your accounts are closed while it is open and nothing in them changes.</p>
      <button class="btn small" onclick={() => attempt(api.enterDemo)}>Open the demo mailbox</button>
    {/if}

    <div class="about">
      <span class="muted">Sobre {version}</span>
      <button class="btn small" onclick={() => (app.dialog = "stats")}><ChartColumn size={14} />Statistics and storage…</button>
    </div>
  </div>
</div>

<style>
  .theme { display: flex; align-items: center; justify-content: space-between; padding: 2px 0 8px; }
  .seg { display: flex; border: 1px solid var(--line); border-radius: 7px; overflow: hidden; }
  .seg button { border: 0; background: none; padding: 5px 14px; color: var(--muted); }
  .seg button + button { border-left: 1px solid var(--line); }
  .seg button.on { background: var(--accent-soft); color: var(--text); font-weight: 600; }
  .about { display: flex; justify-content: space-between; align-items: center; margin-top: 22px; padding-top: 14px; border-top: 1px solid var(--line); }
  .title { display: flex; justify-content: space-between; align-items: flex-start; }
  .x { border: 0; background: none; border-radius: 6px; width: 30px; height: 30px; display: grid; place-items: center; }
  .x:hover { background: var(--hover); }
  .item { display: flex; justify-content: space-between; align-items: center; gap: 10px; padding: 6px 0; border-bottom: 1px solid var(--line); margin-bottom: 8px; }
  .item span { min-width: 0; overflow-wrap: anywhere; }
  .item .buttons { display: flex; gap: 6px; flex: none; }
  .signature { margin-bottom: 12px; }
  .signature textarea { width: 100%; resize: vertical; margin-bottom: 6px; }
  .check { display: flex; gap: 8px; align-items: center; padding: 4px 0; }
  p { margin: 8px 0; }
</style>
