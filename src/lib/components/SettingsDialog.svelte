<script lang="ts">
  import { getVersion } from "@tauri-apps/api/app";
  import { ArrowLeft, AtSign, ChartColumn, ChevronRight, Info, Lock, Plus, ShieldCheck, SlidersHorizontal, X } from "@lucide/svelte";
  import { api, type Settings } from "$lib/api";
  import { app, attempt } from "$lib/app.svelte";
  import About from "./settings/About.svelte";
  import AccountPage from "./settings/Account.svelte";
  import Encryption from "./settings/Encryption.svelte";
  import General from "./settings/General.svelte";
  import Privacy from "./settings/Privacy.svelte";
  import Statistics from "./settings/Statistics.svelte";

  type Page = "menu" | "general" | "accounts" | "account" | "privacy" | "encryption" | "statistics" | "about";

  let page = $state<Page>("menu");
  let accountId = $state(0);
  let settings = $state<Settings | null>(null);
  let version = $state("");

  void getVersion().then((v) => (version = v)).catch(() => {});
  void attempt(async () => (settings = await api.settings()));

  const account = $derived(app.accounts.find((a) => a.id === accountId));
  const inTrouble = $derived(app.accounts.some((a) => app.troubles[a.id]));

  const menu = $derived([
    { page: "general", icon: SlidersHorizontal, title: "General", about: "Appearance, notifications, start at login" },
    {
      page: "accounts", icon: AtSign, title: "Accounts", bad: inTrouble,
      about: inTrouble ? "An account needs attention" : app.accounts.map((a) => a.email).join(", ") || "None yet",
    },
    { page: "privacy", icon: ShieldCheck, title: "Privacy and spam", about: "Sender icons, suspicious mail, blocked senders" },
    {
      page: "encryption", icon: Lock, title: "Encryption",
      about: app.keyMode === "wallet" ? "Key in the system wallet, PGP" : "Protected by your passphrase, PGP",
    },
    { page: "statistics", icon: ChartColumn, title: "Statistics and storage", about: "Space used, mail received and sent" },
    { page: "about", icon: Info, title: "About Sobre", about: "Version, updates, demo mailbox" },
  ] satisfies { page: Page; icon: typeof Info; title: string; about: string; bad?: boolean }[]);

  const title = $derived(
    page === "menu" ? "Settings" : page === "account" ? (account?.email ?? "") : menu.find((m) => m.page === page)!.title,
  );

  const save = () => attempt(() => api.setSettings($state.snapshot(settings!)));
  const back = () => (page = page === "account" ? "accounts" : "menu");
  const close = () => (app.dialog = null);

  function keys(e: KeyboardEvent) {
    if (e.key !== "Escape" || app.question) return;
    const target = e.target as HTMLElement;
    if (target.matches("textarea, input:not([type=checkbox])")) target.blur();
    else if (page === "menu") close();
    else back();
  }
</script>

<svelte:window onkeydown={keys} />

<div class="overlay">
  <div class="modal settings" role="dialog" aria-label="Settings">
    <header>
      {#if page !== "menu"}<button class="x" title="Back" onclick={back}><ArrowLeft size={18} /></button>{/if}
      <h2>{title}</h2>
      <button class="x" title="Close" onclick={close}><X size={18} /></button>
    </header>

    {#key page}
      <div class="page">
        {#if page === "menu"}
          <div class="group">
            {#each menu as item (item.page)}
              <button class="setting" onclick={() => (page = item.page)}>
                <item.icon size={18} />
                <span>{item.title}<small class:bad={item.bad}>{item.about}</small></span>
                <ChevronRight size={16} />
              </button>
            {/each}
          </div>
          {#if app.demo}
            <button class="btn" onclick={() => attempt(api.leaveDemo)}>Leave the demo and go back to my mail</button>
          {/if}
        {:else if page === "accounts"}
          {#if app.accounts.length}
            <div class="group">
              {#each app.accounts as a (a.id)}
                <button class="setting" onclick={() => { accountId = a.id; page = "account"; }}>
                  <span>{a.email}{#if app.troubles[a.id]}<small class="bad">{app.troubles[a.id]}</small>{/if}</span>
                  <ChevronRight size={16} />
                </button>
              {/each}
            </div>
          {/if}
          <button class="btn" onclick={() => (app.dialog = "account")}><Plus size={15} />Add account…</button>
        {:else if page === "account"}
          {#if account}<AccountPage {account} onremoved={back} />{/if}
        {:else if page === "encryption"}<Encryption />
        {:else if page === "statistics"}<Statistics />
        {:else if settings}
          {#if page === "general"}<General bind:settings {save} />
          {:else if page === "privacy"}<Privacy bind:settings {save} />
          {:else if page === "about"}<About bind:settings {save} {version} />{/if}
        {/if}
      </div>
    {/key}
  </div>
</div>

<style>
  .settings { height: min(560px, calc(100vh - 48px)); padding: 0; overflow: hidden; display: flex; flex-direction: column; }
  header { flex: none; display: flex; align-items: center; gap: 8px; padding: 12px 12px 12px 20px; border-bottom: 1px solid var(--line); }
  header:has(.x:first-child) { padding-left: 12px; }
  h2 { flex: 1; min-width: 0; margin: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .x { flex: none; border: 0; background: none; border-radius: 6px; width: 30px; height: 30px; display: grid; place-items: center; }
  .x:hover { background: var(--hover); }
  .page { flex: 1; min-height: 0; overflow: auto; padding: 18px 20px 22px; }
  .bad { color: var(--bad); }

  .page :global {
    h3:first-child { margin-top: 0; }
    p { margin: 8px 0; }
    .group { border: 1px solid var(--line); border-radius: 10px; overflow: hidden; margin-bottom: 14px; }
    .setting {
      width: 100%; min-height: 46px; padding: 9px 14px; border: 0; background: none; text-align: left;
      display: flex; align-items: center; gap: 12px;
    }
    .setting + .setting { border-top: 1px solid var(--line); }
    .setting > span { min-width: 0; overflow-wrap: anywhere; }
    .setting > span:first-of-type { flex: 1; }
    .setting > :is(svg, .btn, input) { flex: none; }
    .setting > svg { color: var(--muted); }
    .setting small { display: block; font-size: 12.5px; color: var(--muted); }
    .setting small.bad { color: var(--bad); }
    button.setting:hover, label.setting:hover { background: var(--hover); }
    button.setting:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
  }
</style>
