import { listen } from "@tauri-apps/api/event";
import { api, type Theme, type Account, type BackendEvent, type Folder, type KeyMode, type MessageDetail, type MessageRow, type ServerMatches, type Stage, type Outgoing, type StuckChange } from "./api";
import { errorText } from "./format";
import { domainOf } from "./services";

export interface ComposeInit {
  accountId: number | null;
  to: string;
  cc: string;
  subject: string;
  body: string;
  inReplyTo: string | null;
  references: string | null;
  bcc?: string;
  quote?: string;
  markdown?: boolean;
  files?: string[];
  draftId?: string | null;
  unsaved?: boolean;
  sign?: boolean;
  encrypt?: boolean;
  quotesEncrypted?: boolean;
}

const PAGE = 200;

export interface Toast {
  id: number;
  text: string;
  undo?: () => Promise<unknown>;
}

export const app = $state({
  stage: "loading" as Stage,
  keyMode: null as KeyMode | null,
  hasTray: false,
  demo: false,
  trayProblem: null as string | null,
  accounts: [] as Account[],
  folders: [] as Folder[],
  messages: [] as MessageRow[],
  selectedId: null as number | null,
  picked: [] as number[],
  detail: null as MessageDetail | null,
  conversation: [] as MessageRow[],
  grouped: true,
  detailError: "",
  loadingDetail: false,
  filter: { accountId: null as number | null, role: "inbox", folderId: null as number | null, search: "" },
  listLimit: PAGE,
  serverMatches: null as ServerMatches | null,
  searchingServer: false,
  sync: {} as Record<number, string>,
  troubles: {} as Record<number, string>,
  stuck: [] as StuckChange[],
  outbox: [] as Outgoing[],
  toasts: [] as Toast[],
  compose: null as ComposeInit | null,
  dialog: null as null | "settings" | "account" | "stats",
  link: null as string | null,
  theme: "system" as Theme,
  dark: false,
  question: null as null | { text: string; ok: string; answer: (yes: boolean) => void },
});

// The webview's confirm() returns at once without waiting for an answer.
export function ask(text: string, ok = "OK"): Promise<boolean> {
  return new Promise((resolve) => {
    app.question = {
      text,
      ok,
      answer: (yes) => {
        app.question = null;
        resolve(yes);
      },
    };
  });
}

const systemDark = typeof matchMedia === "function" ? matchMedia("(prefers-color-scheme: dark)") : null;

export function applyTheme(theme: Theme) {
  app.theme = theme;
  app.dark = theme === "dark" || (theme === "system" && !!systemDark?.matches);
  if (theme === "system") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = theme;
}

export async function loadDisplay() {
  try {
    const settings = await api.settings();
    applyTheme(settings.theme);
    app.grouped = settings.conversations;
  } catch {
    applyTheme("system");
  }
}

if (systemDark) {
  app.dark = systemDark.matches;
  systemDark.addEventListener("change", () => applyTheme(app.theme));
}

let nextToast = 0;

const TOAST_MS = 5000;
// The backend waits a little longer than this before it acts.
const UNDO_MS = 9000;

export function toast(text: string, undo?: () => Promise<unknown>) {
  const id = nextToast++;
  app.toasts.push({ id, text, undo });
  setTimeout(() => dropToast(id), undo ? UNDO_MS : TOAST_MS);
}

const dropToast = (id: number) => (app.toasts = app.toasts.filter((t) => t.id !== id));

/** The last message, and the last one that can be undone. */
export function shownToasts(): Toast[] {
  const undoable = app.toasts.findLast((t) => t.undo);
  const plain = app.toasts.findLast((t) => !t.undo);
  return [undoable, plain].filter((t) => t !== undefined);
}

export function undoLast() {
  const last = app.toasts.findLast((t) => t.undo);
  if (!last?.undo) return;
  dropToast(last.id);
  void attempt(last.undo);
}

export async function attempt<T>(work: () => Promise<T>): Promise<T | undefined> {
  try {
    return await work();
  } catch (e) {
    toast(errorText(e));
    return undefined;
  }
}

export async function refreshStatus() {
  const status = await api.status();
  app.stage = status.stage;
  app.keyMode = status.key_mode;
  app.hasTray = status.has_tray;
  app.demo = status.demo;
  app.trayProblem = status.tray_problem;
  if (status.stage === "ready") {
    await loadDisplay();
    await loadEverything();
  }
}

const refreshOutbox = async () => (app.outbox = await api.outbox());
const refreshStuck = async () => (app.stuck = await api.stuckChanges());

async function refreshLists() {
  app.folders = await api.folders();
  await loadMessages();
}

export async function loadEverything() {
  app.accounts = await api.accounts();
  app.troubles = await api.troubles();
  await Promise.all([refreshLists(), refreshOutbox(), refreshStuck()]);
  if (app.accounts.length === 0 && app.dialog === null) app.dialog = "account";
}

let listToken = 0;

const listQuery = (offset: number, limit: number) => ({
  account_id: app.filter.accountId,
  folder_id: app.filter.folderId,
  role: app.filter.role,
  search: app.filter.search.trim() || null,
  found: app.serverMatches?.ids ?? [],
  conversations: app.grouped,
  offset,
  limit,
});

export async function loadMessages() {
  const token = ++listToken;
  const rows = await api.messages(listQuery(0, app.listLimit));
  if (token !== listToken) return;
  app.messages = rows;
  app.picked = app.picked.filter((id) => rows.some((r) => r.id === id));
  if (app.selectedId !== null && !rows.some((r) => r.id === app.selectedId)) {
    const thread = app.detail?.row.thread;
    const row = app.grouped ? rows.find((r) => r.thread === thread) : undefined;
    app.selectedId = row?.id ?? null;
    if (!row) app.detail = null;
    else if (row.folder_role === "drafts") return open(row.id);
  }
  if (app.detail) await loadConversation(app.detail.row.id);
}

let loadingMore = false;

export async function showMore() {
  if (loadingMore || app.messages.length < app.listLimit) return;
  loadingMore = true;
  const token = listToken;
  try {
    const rows = await api.messages(listQuery(app.messages.length, PAGE));
    if (token !== listToken) return;
    const shown = new Set(app.messages.map((m) => m.id));
    app.listLimit += PAGE;
    app.messages.push(...rows.filter((r) => !shown.has(r.id)));
  } finally {
    loadingMore = false;
  }
}

let searchToken = 0;
let searchTimer: ReturnType<typeof setTimeout> | undefined;

async function searchServer(token: number) {
  const { accountId, folderId, search } = app.filter;
  try {
    const matches = await api.searchServer(accountId, folderId, search.trim());
    if (token !== searchToken) return;
    app.serverMatches = matches;
    await loadMessages();
  } catch (e) {
    if (token === searchToken) toast(errorText(e));
  } finally {
    if (token === searchToken) app.searchingServer = false;
  }
}

function resetSearch() {
  searchToken++;
  clearTimeout(searchTimer);
  app.listLimit = PAGE;
  app.serverMatches = null;
  app.searchingServer = false;
}

export async function applyFilter() {
  resetSearch();
  const token = searchToken;
  app.searchingServer = app.filter.search.trim().length > 2 && !app.demo;
  if (app.searchingServer) searchTimer = setTimeout(() => searchServer(token), 600);
  await loadMessages();
}

async function loadConversation(id: number) {
  const rows = app.grouped ? await api.conversation(id) : [];
  if (app.detail?.row.id === id) app.conversation = rows;
}

let openToken = 0;

export async function open(id: number) {
  const token = ++openToken;
  app.detailError = "";
  app.link = null;
  app.loadingDetail = true;
  try {
    const detail = await api.message(id);
    if (token !== openToken) return;
    app.detail = detail;
    await loadConversation(id);
    if (!detail.row.seen) {
      for (const row of [...app.messages, ...app.conversation]) {
        if (row.id === id) row.seen = true;
        if (row.folder_id === detail.row.folder_id && row.thread === detail.row.thread && row.thread_unread > 0) row.thread_unread -= 1;
      }
      await api.setFlag([id], "seen", true);
    }
  } catch (e) {
    if (token === openToken) {
      app.detail = null;
      app.detailError = errorText(e);
    }
  } finally {
    if (token === openToken) app.loadingDetail = false;
  }
}

export async function select(id: number | null) {
  app.picked = [];
  app.selectedId = id;
  if (id !== null) return open(id);
  openToken++;
  app.detail = null;
  app.detailError = "";
  app.link = null;
  app.loadingDetail = false;
}

export async function openFromOutside(id: number) {
  app.filter = { accountId: null, role: "inbox", folderId: null, search: "" };
  await attempt(applyFilter);
  await select(id);
}

export const isUnread = (row: MessageRow) => !row.seen || (showsConversations() && row.thread_unread > 0);

export const showsConversations = () => app.grouped && !app.filter.search.trim();

async function targets(rows: MessageRow[]): Promise<number[]> {
  const ids = rows.map((r) => r.id);
  return showsConversations() ? api.conversationIds(ids) : ids;
}

export function selectedRow(): MessageRow | null {
  return app.messages.find((m) => m.id === app.selectedId) ?? null;
}

/** The picked messages, or the open one when none are picked. */
export function chosenRows(): MessageRow[] {
  const ids = app.picked.length ? app.picked : [app.selectedId];
  return app.messages.filter((m) => ids.includes(m.id));
}

export function pick(id: number) {
  const picked = app.picked.length || app.selectedId === null || app.selectedId === id ? app.picked : [app.selectedId];
  app.picked = picked.includes(id) ? picked.filter((p) => p !== id) : [...picked, id];
}

export function pickThrough(id: number) {
  const ids = app.messages.map((m) => m.id);
  const from = Math.max(0, ids.indexOf(app.picked.at(-1) ?? app.selectedId ?? id));
  const to = ids.indexOf(id);
  const range = ids.slice(Math.min(from, to), Math.max(from, to) + 1);
  app.picked = [...app.picked.filter((p) => !range.includes(p)), ...(from <= to ? range : range.reverse())];
}

export function extendPick(delta: number) {
  const last = app.picked.at(-1) ?? app.selectedId;
  const next = app.messages[app.messages.findIndex((m) => m.id === last) + delta];
  if (next) pickThrough(next.id);
}

export function pickAll() {
  app.picked = app.messages.map((m) => m.id);
}

export function step(delta: number) {
  const i = app.messages.findIndex((m) => m.id === app.selectedId);
  const next = app.messages[i < 0 ? 0 : i + delta];
  if (next) void select(next.id);
}

const MOVED = { trash: "Moved to Trash", archive: "Archived", junk: "Moved to Spam", inbox: "Moved to Inbox" };

async function moveSelected(role: keyof typeof MOVED) {
  const rows = chosenRows();
  if (!rows.length) return;
  const many = rows.length > 1;
  const forever = role === "trash" && rows[0].folder_role === "trash";
  if (forever && !(await ask(many ? `Delete these ${rows.length} forever?` : "Delete this forever?", "Delete"))) return;
  const ids = rows.map((r) => r.id);
  const rest = app.messages.slice(app.messages.indexOf(rows[0])).find((m) => !ids.includes(m.id));
  const changes = await attempt(async () => api.move(await targets(rows), role));
  if (!changes) return;
  app.messages = app.messages.filter((m) => !ids.includes(m.id));
  const next = many ? null : (rest ?? app.messages.at(-1));
  await select(next?.id ?? null);
  // A draft that was never uploaded is deleted at once.
  if (!changes.length) return;
  toast(`${forever ? "Deleted" : MOVED[role]}${many ? ` (${rows.length})` : ""}.`, async () => {
    await api.undoMove(changes);
    await loadMessages();
    if (!many && app.messages.some((m) => m.id === ids[0])) await select(ids[0]);
  });
}

export const actions = {
  toggleRead: () =>
    attempt(async () => {
      const rows = chosenRows();
      const seen = rows.some(isUnread);
      const ids = seen ? await targets(rows) : rows.map((r) => r.id);
      for (const row of rows) {
        row.seen = seen;
        row.thread_unread = seen ? 0 : 1;
      }
      await api.setFlag(ids, "seen", seen);
    }),
  toggleStar: () =>
    attempt(async () => {
      const rows = chosenRows();
      const flagged = rows.some((r) => !r.flagged);
      for (const row of rows) row.flagged = flagged;
      await api.setFlag(rows.map((r) => r.id), "flagged", flagged);
    }),
  remove: () => moveSelected("trash"),
  archive: () => moveSelected("archive"),
  spam: () => moveSelected("junk"),
  notSpam: () => moveSelected("inbox"),
  block: async (domain: boolean) => {
    const row = app.detail?.row ?? selectedRow();
    if (!row) return;
    const pattern = domain ? domainOf(row.from_addr) : row.from_addr;
    const blocked = await attempt(() => api.block(pattern));
    if (blocked) {
      toast(`Blocked ${blocked}. Its mail now goes to Spam.`);
      app.selectedId = null;
      app.detail = null;
      await loadMessages();
    }
  },
};

function ownAddresses(): string[] {
  return app.accounts.map((a) => a.email.toLowerCase());
}

function quoted(text: string): string {
  return text.trimEnd().split("\n").map((line) => (line.startsWith(">") ? ">" + line : "> " + line)).join("\n");
}

export function signatureBlock(accountId: number | null): string {
  const text = app.accounts.find((a) => a.id === accountId)?.signature ?? "";
  return text.trim() ? `\n\n-- \n${text}` : "";
}

export async function startCompose(kind: "new" | "reply" | "replyAll" | "forward") {
  const detail = app.detail;
  if (kind === "new" || !detail) {
    const accountId = app.filter.accountId ?? app.accounts[0]?.id ?? null;
    app.compose = { accountId, to: "", cc: "", subject: "", body: "", quote: "", inReplyTo: null, references: null };
    return;
  }
  const { row, extra } = detail;
  const text = (await attempt(() => api.quoteText(row.id))) ?? "";
  const when = new Date(row.date * 1000).toLocaleString();
  const who = row.from_name ? `${row.from_name} <${row.from_addr}>` : row.from_addr;
  const encrypted = detail.pgp?.encrypted ?? false;
  const secrecy = { sign: encrypted, encrypt: encrypted, quotesEncrypted: encrypted };
  const bare = row.subject.replace(/^((re|fwd?|rv|fw)\s*:\s*)+/i, "");

  if (kind === "forward") {
    const header = `---------- Forwarded message ----------\nFrom: ${who}\nDate: ${when}\nSubject: ${row.subject}\nTo: ${extra.to.map((c) => c.addr).join(", ")}\n\n`;
    app.compose = { accountId: row.account_id, to: "", cc: "", subject: `Fwd: ${bare}`, body: "", quote: `\n\n${header}${text}`, inReplyTo: null, references: null, ...secrecy };
    return;
  }
  const mine = ownAddresses();
  const primary = extra.reply_to ?? row.from_addr;
  const others = kind === "replyAll" ? [...extra.to, ...extra.cc].map((c) => c.addr).filter((a) => !mine.includes(a.toLowerCase()) && a.toLowerCase() !== primary.toLowerCase()) : [];
  app.compose = {
    accountId: row.account_id,
    to: primary,
    cc: [...new Set(others)].join(", "),
    subject: `Re: ${bare}`,
    body: "",
    quote: `\n\nOn ${when}, ${who} wrote:\n${quoted(text)}\n`,
    inReplyTo: extra.message_id,
    references: extra.references,
    ...secrecy,
  };
}

export async function editDraft(id: number) {
  const init = await attempt(() => api.openDraft<ComposeInit>(id));
  if (init) app.compose = init;
}

export async function editOutgoing(id: number) {
  const { draft, files_lost } = await api.withdraw(id);
  const init: ComposeInit = {
    accountId: draft.account_id,
    to: draft.to.join(", "),
    cc: draft.cc.join(", "),
    bcc: draft.bcc.join(", "),
    subject: draft.subject,
    body: draft.body,
    inReplyTo: draft.in_reply_to,
    references: draft.references,
    markdown: draft.markdown,
    files: draft.attachments,
    sign: draft.sign,
    encrypt: draft.encrypt,
    quotesEncrypted: draft.encrypt,
    unsaved: true,
  };
  if (app.compose) await api.openComposeWindow(init);
  else app.compose = init;
  if (files_lost) toast("Its attachments are no longer there. Attach them again.");
}

let reloadTimer: ReturnType<typeof setTimeout> | undefined;

function scheduleReload() {
  clearTimeout(reloadTimer);
  reloadTimer = setTimeout(async () => {
    if (app.stage !== "ready") return;
    await attempt(refreshLists);
  }, 250);
}

export async function startListening() {
  await listen<BackendEvent>("backend", ({ payload }) => {
    switch (payload.type) {
      case "mail_changed":
        scheduleReload();
        break;
      case "message_updated":
        scheduleReload();
        if (payload.id === app.detail?.row.id && !app.detail.auth) {
          void api.message(payload.id).then((d) => {
            if (app.detail?.row.id === payload.id) app.detail = d;
          });
        }
        break;
      case "sync_status":
        app.sync[payload.account_id] = payload.state;
        break;
      case "trouble":
        if (payload.problem) app.troubles[payload.account_id] = payload.problem;
        else delete app.troubles[payload.account_id];
        break;
      case "theme_changed":
        void loadDisplay();
        break;
      case "queued":
        toast("Sending…", () => editOutgoing(payload.id));
        break;
      case "stuck_changed":
        if (app.stage === "ready") void attempt(refreshStuck);
        break;
      case "outbox_changed":
      case "not_sent":
        if (app.stage === "ready") void attempt(refreshOutbox);
        break;
      case "sent":
        toast("Message sent.");
        if (app.stage === "ready") void attempt(refreshOutbox);
        break;
      case "reset":
        app.messages = [];
        app.detail = null;
        app.selectedId = null;
        app.compose = null;
        app.dialog = null;
        app.sync = {};
        app.toasts = [];
        app.filter = { accountId: null, role: "inbox", folderId: null, search: "" };
        resetSearch();
        void refreshStatus();
        break;
      case "locked":
        app.stage = "locked";
        app.toasts = [];
        app.messages = [];
        app.detail = null;
        app.selectedId = null;
        app.compose = null;
        break;
    }
  });
  await listen<string>("link-clicked", ({ payload }) => (app.link = payload));
  await listen<number>("open-message", ({ payload }) => app.stage === "ready" && openFromOutside(payload));
  await listen("compose", () => app.stage === "ready" && startCompose("new"));
}
