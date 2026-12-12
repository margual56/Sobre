<script lang="ts">
  import type { Settings } from "$lib/api";
  import { app, applyTheme, attempt, loadMessages } from "$lib/app.svelte";
  import Toggle from "./Toggle.svelte";

  let { settings = $bindable(), save }: { settings: Settings; save: () => Promise<unknown> } = $props();

  const themes = [["system", "System"], ["light", "Light"], ["dark", "Dark"]] as const;

  function setTheme(theme: Settings["theme"]) {
    settings.theme = theme;
    applyTheme(theme);
    void save();
  }

  async function saveGrouping() {
    await save();
    app.grouped = settings.conversations;
    app.conversation = [];
    await attempt(loadMessages);
  }
</script>

<div class="group">
  <div class="setting">
    <span>Appearance</span>
    <div class="themes">
      {#each themes as [value, label]}
        <button class:on={settings.theme === value} aria-pressed={settings.theme === value} onclick={() => setTheme(value)}>{label}</button>
      {/each}
    </div>
  </div>
  <Toggle label="Group messages into conversations" bind:checked={settings.conversations} onchange={saveGrouping} />
</div>

<div class="group">
  <Toggle label="Notify me about new mail" bind:checked={settings.notifications} onchange={save} />
  <Toggle label="Start when I log in" hint="Sobre waits in the tray without opening its window." bind:checked={settings.autostart} onchange={save} />
</div>
{#if !app.hasTray}
  <p class="muted">No tray icon: install <code>libayatana-appindicator</code> and restart. Until then, closing the window quits the app.</p>
{/if}

<style>
  .themes { display: flex; border: 1px solid var(--line); border-radius: 7px; overflow: hidden; flex: none; }
  .themes button { border: 0; background: none; padding: 5px 14px; color: var(--muted); }
  .themes button + button { border-left: 1px solid var(--line); }
  .themes button.on { background: var(--accent-soft); color: var(--text); font-weight: 600; }
</style>
