<script lang="ts">
  import { HardDriveDownload } from "@lucide/svelte";
  import { api, type InstallStatus, type Settings } from "$lib/api";
  import { app, ask, attempt, toast } from "$lib/app.svelte";
  import Toggle from "./Toggle.svelte";

  let { settings = $bindable(), save, version }: {
    settings: Settings; save: () => Promise<unknown>; version: string;
  } = $props();

  let install = $state<InstallStatus | null>(null);
  let installing = $state(false);
  void api.installStatus().then((s) => (install = s)).catch(() => {});

  async function installApp() {
    installing = true;
    const done = await attempt(api.installApp);
    installing = false;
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
</script>

<div class="group">
  <div class="setting"><span>Version</span><span class="muted selectable">{version}</span></div>
  <Toggle label="Look for updates at start" hint="Only when you use the AppImage." bind:checked={settings.check_updates} onchange={save} />
</div>

{#if install && (install.available || install.installed)}
  <h3>Installation</h3>
  {#if install.installed}
    <p>Sobre is in your application menu and lives at <code class="selectable">{install.program}</code>.
      {#if install.available && !install.running_installed}This window is still running from the downloaded file. Quit and start Sobre from the menu; after that you can delete the download.{/if}
    </p>
    <button class="btn small danger" onclick={uninstall}>Uninstall…</button>
  {:else}
    <p>You are running the downloaded file. Installing copies it to <code class="selectable">{install.program}</code> and adds it to your application menu.</p>
    <button class="btn small primary" disabled={installing} onclick={installApp}><HardDriveDownload size={14} />Install</button>
  {/if}
{/if}

<h3>Demo mailbox</h3>
{#if app.demo}
  <p>You are looking at made-up mail. Your own accounts are closed and untouched.</p>
  <button class="btn small" onclick={() => attempt(api.leaveDemo)}>Back to my mail</button>
{:else}
  <p>Shows made-up mail instead of yours, for trying things out or taking screenshots. Your accounts are closed meanwhile and nothing in them changes.</p>
  <button class="btn small" onclick={() => attempt(api.enterDemo)}>Open the demo mailbox</button>
{/if}
