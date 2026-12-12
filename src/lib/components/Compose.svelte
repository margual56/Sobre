<script lang="ts">
  import { ExternalLink, Paperclip, Send, Trash2, X } from "@lucide/svelte";
  import { api, type Draft } from "$lib/api";
  import { app, ask, attempt, signatureBlock, toast, type ComposeInit } from "$lib/app.svelte";
  import { untrack } from "svelte";
  import { errorText } from "$lib/format";
  import RecipientInput from "./RecipientInput.svelte";

  // `standalone` is the compose window: it fills the window and closes it when done.
  let props: { init: ComposeInit; standalone?: boolean; onclose: () => void } = $props();
  const standalone = untrack(() => props.standalone ?? false);
  // The parent re-creates this component per draft, so the first value is the only one.
  const init = untrack(() => props.init);

  let accountId = $state(init.accountId ?? app.accounts[0]?.id ?? 0);
  // Addresses arrive as one string; "Name <address>" keeps its spaces.
  const list = (text: string | undefined) => (text ?? "").split(/[,;\n]/).map((x) => x.trim()).filter(Boolean);
  let to = $state(list(init.to));
  let cc = $state(list(init.cc));
  let bcc = $state(list(init.bcc));
  let showCopies = $state(init.cc !== "" || !!init.bcc);
  let subject = $state(init.subject);
  let body = $state(init.body);
  let markdown = $state(init.markdown ?? false);
  let files = $state<string[]>(init.files ?? []);
  let sending = $state(false);
  let error = $state("");
  let bodyBox = $state<HTMLTextAreaElement>();

  $effect(() => {
    // Replies start typing above the quote; new mail starts at the recipient.
    if (!bodyBox) return;
    bodyBox.setSelectionRange(0, 0);
    if (init.to) {
      bodyBox.focus();
    }
  });

  // Changing the sender swaps the signature, unless it was edited.
  let signature = signatureBlock(untrack(() => accountId));
  function senderChanged() {
    const next = signatureBlock(accountId);
    if (!signature) body += next;
    else if (body.includes(signature)) body = body.replace(signature, () => next);
    if (!signature || body.includes(next)) signature = next;
  }

  const message = (): Draft => ({
    account_id: accountId,
    to: $state.snapshot(to),
    cc: $state.snapshot(cc),
    bcc: $state.snapshot(bcc),
    subject,
    body,
    markdown,
    in_reply_to: init.inReplyTo,
    references: init.references,
    attachments: $state.snapshot(files),
    reply_to_id: init.replyToId,
    draft_id: draftId,
  });
  const content = () => JSON.stringify([accountId, to, cc, bcc, subject, body, markdown, files]);

  const AUTOSAVE_MS = 20_000;
  // Every save uploads the attachments again.
  const AUTOSAVE_FILES_MS = 120_000;
  let draftId = init.draftId ?? null;
  let draftAccount = untrack(() => accountId);
  let saved = init.unsaved ? "" : untrack(content);
  let lastSave = Date.now();
  let saving: Promise<void> = Promise.resolve();
  let savedAt = $state("");
  let done = false;

  /** A draft saved under another sender is in the wrong mailbox; remove it there. */
  async function dropForeignDraft() {
    if (draftId === null || draftAccount === accountId) return;
    await api.discardDraft(draftAccount, draftId);
    draftId = null;
  }

  /** Save to the drafts folder if anything changed. Saves run one at a time. */
  function save(): Promise<void> {
    const next = saving.then(async () => {
      const now = content();
      if (done || now === saved) return;
      await dropForeignDraft();
      const draft = message();
      draftId = await api.saveDraft(draft, draftId);
      draftAccount = draft.account_id;
      saved = now;
      lastSave = Date.now();
      savedAt = new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
    });
    saving = next.catch(() => {});
    return next;
  }

  $effect(() => {
    const timer = setInterval(() => {
      if (sending || (files.length && Date.now() - lastSave < AUTOSAVE_FILES_MS)) return;
      save().catch((e) => (error = `The draft could not be saved: ${errorText(e)}`));
    }, AUTOSAVE_MS);
    return () => clearInterval(timer);
  });

  function finish() {
    done = true;
    props.onclose();
  }

  async function close() {
    if (sending) return;
    const before = draftId;
    try {
      await save();
    } catch (e) {
      if (!(await ask(`The draft could not be saved: ${errorText(e)} Close anyway and lose it?`, "Close"))) return;
    }
    if (draftId !== before) toast("Saved in Drafts.");
    finish();
  }

  async function discard() {
    if (sending) return;
    if ((content() !== saved || draftId) && !(await ask("Discard this message?", "Discard"))) return;
    await saving;
    if (draftId) await attempt(() => api.discardDraft(draftAccount, draftId!));
    finish();
  }

  /** Continue this draft in a window of its own. */
  async function popOut() {
    try {
      await save().catch(() => {});
      await api.openComposeWindow({ ...init, draftId, unsaved: content() !== saved, accountId, to: to.join(", "), cc: cc.join(", "), bcc: bcc.join(", "), subject, body, markdown, files: $state.snapshot(files) });
      finish();
    } catch (e) {
      error = errorText(e);
    }
  }

  async function attach() {
    try {
      files = [...new Set([...files, ...(await api.pickFiles())])];
    } catch (e) {
      error = errorText(e);
    }
  }

  async function send() {
    error = "";
    if (to.length + cc.length + bcc.length === 0) return void (error = "Add at least one recipient.");
    if (!subject.trim() && !(await ask("Send without a subject?", "Send"))) return;
    sending = true;
    try {
      await saving;
      await dropForeignDraft();
      await api.send(message());
      finish();
    } catch (e) {
      error = errorText(e);
    } finally {
      sending = false;
    }
  }

  function keys(e: KeyboardEvent) {
    if (app.question) return;
    if (e.key === "Escape" && !standalone) void close();
    if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) void send();
  }
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class={standalone ? "window" : "overlay"} onkeydown={keys}>
  <div class="compose" class:standalone>
    {#if !standalone}
      <header>
        <b>{init.draftId ? "Draft" : init.replyToId ? "Reply" : init.subject.startsWith("Fwd:") ? "Forward" : "New message"}</b>
        <span class="row">
          <button class="x" title="Open in a new window" onclick={popOut}><ExternalLink size={16} /></button>
          <button class="x" title="Save and close (Esc)" onclick={close}><X size={18} /></button>
        </span>
      </header>
    {/if}
    <div class="line">
      <span>From</span>
      <select bind:value={accountId} onchange={senderChanged}>
        {#each app.accounts as a}<option value={a.id}>{a.display_name ? `${a.display_name} <${a.email}>` : a.email}</option>{/each}
      </select>
    </div>
    <div class="line">
      <span>To</span>
      <!-- svelte-ignore a11y_autofocus -->
      <RecipientInput bind:value={to} autofocus={!init.to} placeholder="name@example.com" />
      {#if !showCopies}<button class="link" onclick={() => (showCopies = true)}>Cc/Bcc</button>{/if}
    </div>
    {#if showCopies}
      <div class="line"><span>Cc</span><RecipientInput bind:value={cc} /></div>
      <div class="line"><span>Bcc</span><RecipientInput bind:value={bcc} /></div>
    {/if}
    <div class="line"><span>Subject</span><input bind:value={subject} /></div>
    <textarea bind:this={bodyBox} bind:value={body} placeholder="Write your message…" spellcheck="true"></textarea>
    {#if files.length}
      <div class="files">
        {#each files as f}
          <span class="chip">{f.split("/").pop()}<button title="Remove" onclick={() => (files = files.filter((x) => x !== f))}><X size={12} /></button></span>
        {/each}
      </div>
    {/if}
    {#if error}<p class="error selectable">{error}</p>{/if}
    <footer>
      <button class="btn primary" disabled={sending || !accountId} onclick={send}><Send size={15} />{sending ? "Sending…" : "Send"}</button>
      <button class="btn" onclick={attach}><Paperclip size={15} />Attach</button>
      <label class="md" title="Also sends a formatted HTML version rendered from the markdown you typed">
        <input type="checkbox" bind:checked={markdown} /> Format as markdown
      </label>
      <span class="muted hint">{savedAt ? `Draft saved at ${savedAt}` : "Ctrl+Enter to send"}</span>
      <button class="x" title="Discard" onclick={discard}><Trash2 size={16} /></button>
    </footer>
  </div>
</div>

<style>
  .compose {
    background: var(--panel); border: 1px solid var(--line); border-radius: 12px; box-shadow: var(--shadow);
    width: min(760px, calc(100vw - 32px)); height: min(640px, calc(100vh - 48px)); display: flex; flex-direction: column;
  }
  .window { height: 100vh; }
  .compose.standalone { width: 100%; height: 100%; border: 0; border-radius: 0; box-shadow: none; }
  header .row { gap: 2px; }
  header { display: flex; align-items: center; justify-content: space-between; padding: 10px 10px 10px 16px; border-bottom: 1px solid var(--line); }
  .x { border: 0; background: none; border-radius: 6px; width: 30px; height: 30px; display: grid; place-items: center; }
  .x:hover { background: var(--hover); }
  .line { display: flex; align-items: center; min-height: 39px; gap: 8px; padding: 0 16px; border-bottom: 1px solid var(--line); }
  .line > span { width: 56px; color: var(--muted); font-size: 13px; flex: none; }
  .line > input, .line select { flex: 1; border: 0; background: none; padding: 9px 0; border-radius: 0; min-width: 0; }
  .link { border: 0; background: none; color: var(--accent); font-size: 12.5px; }
  textarea { flex: 1; border: 0; border-radius: 0; resize: none; padding: 14px 16px; line-height: 1.5; min-height: 0; background: none; }
  .files { display: flex; flex-wrap: wrap; gap: 6px; padding: 8px 16px 0; }
  .chip { display: inline-flex; align-items: center; gap: 5px; border: 1px solid var(--line); border-radius: 7px; padding: 3px 5px 3px 9px; font-size: 13px; }
  .chip button { border: 0; background: none; display: grid; place-items: center; padding: 2px; border-radius: 4px; }
  .chip button:hover { background: var(--hover); }
  .error { padding: 0 16px; }
  footer { display: flex; align-items: center; gap: 10px; padding: 12px 16px; border-top: 1px solid var(--line); }
  .md { display: flex; align-items: center; gap: 6px; font-size: 13px; }
  .hint { margin-left: auto; font-size: 12px; }
</style>
