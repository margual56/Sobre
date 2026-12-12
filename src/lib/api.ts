import { invoke } from "@tauri-apps/api/core";

export type KeyMode = "wallet" | "passphrase";
export type Stage = "loading" | "new" | "locked" | "ready";

export interface Status {
  stage: Exclude<Stage, "loading">;
  key_mode: KeyMode | null;
  has_tray: boolean;
  demo: boolean;
  tray_problem: string | null;
}

export interface ServerConfig {
  imap_host: string;
  imap_port: number;
  smtp_host: string;
  smtp_port: number;
  smtp_starttls: boolean;
  oauth_provider: string | null;
  source: string;
}

export interface Account {
  id: number;
  email: string;
  display_name: string;
  imap_host: string;
  auth_kind: string;
  oauth_provider: string | null;
  signature: string;
}

export interface Folder {
  id: number;
  account_id: number;
  name: string;
  role: string;
}

export type Verdict = "verified" | "unverified" | "failed";

export interface MessageRow {
  id: number;
  account_id: number;
  folder_id: number;
  folder_role: string;
  subject: string;
  from_name: string;
  from_addr: string;
  date: number;
  seen: boolean;
  flagged: boolean;
  answered: boolean;
  has_attachments: boolean;
  preview: string;
  auth_verdict: Verdict | null;
  thread: number;
  thread_count: number;
  thread_unread: number;
}

export interface Contact {
  name: string;
  addr: string;
}

export interface AuthReport {
  verdict: Verdict;
  from_domain: string;
  dkim: { domain: string; selector: string; result: string; detail: string; aligned: boolean }[];
  dmarc_policy: string | null;
  provider: { authserv_id: string; spf: string | null; dkim: string | null; dmarc: string | null } | null;
  warnings: string[];
  summary: string;
}

export interface Attachment {
  index: number;
  name: string;
  mime: string;
  size: number;
}

export interface PgpKey {
  fingerprint: string;
  name: string;
  verified: boolean;
}

export interface PgpStatus {
  available: boolean;
  own_key: PgpKey | null;
  missing: string[];
  unverified: string[];
}

export interface PgpInfo {
  encrypted: boolean;
  error: string | null;
  signature: { state: "good" | "other_sender" | "bad" | "unknown_key" | "invalid"; signer: string; fingerprint: string; verified: boolean } | null;
}

export interface MessageDetail {
  row: MessageRow;
  extra: {
    to: Contact[];
    cc: Contact[];
    reply_to: string | null;
    message_id: string | null;
    references: string | null;
    size: number;
  };
  attachments: Attachment[];
  auth: AuthReport | null;
  first_time_sender: boolean;
  sender_blocked: boolean;
  images_trusted: boolean;
  kind: "html" | "markdown" | "plain";
  blocked_images: number;
  deceptive_links: string[];
  unsubscribe: { method: "one_click" | "mail" | "link"; target: string } | null;
  pgp: PgpInfo | null;
  body_url: string;
}

export interface ListQuery {
  account_id: number | null;
  folder_id: number | null;
  role: string;
  search: string | null;
  found: number[];
  conversations: boolean;
  offset?: number;
  limit?: number;
}

export interface Draft {
  account_id: number;
  to: string[];
  cc: string[];
  bcc: string[];
  subject: string;
  body: string;
  markdown: boolean;
  in_reply_to: string | null;
  references: string | null;
  attachments: string[];
  reply_to_id: number | null;
  draft_id: string | null;
  sign: boolean;
  encrypt: boolean;
}

export type Theme = "system" | "light" | "dark";

export interface Settings {
  notifications: boolean;
  fetch_icons: boolean;
  auto_junk_failed: boolean;
  autostart: boolean;
  check_updates: boolean;
  conversations: boolean;
  theme: Theme;
}

export interface Stats {
  version: string;
  disk_bytes: number;
  messages: number;
  unread: number;
  downloaded: number;
  mail_bytes: number;
  image_count: number;
  image_bytes: number;
  icon_count: number;
  icon_bytes: number;
  blocked: number;
  periods: { label: string; received: number; sent: number; spam: number }[];
  top_senders: [string, string, number][];
  verdicts: [string, number][];
  accounts: [string, number][];
}

export interface InstallStatus {
  available: boolean;
  installed: boolean;
  running_installed: boolean;
  program: string;
}

export interface OAuthClient {
  provider: string;
  client_id: string;
  client_secret: string;
}

export type BackendEvent =
  | { type: "mail_changed"; account_id: number }
  | { type: "message_updated"; id: number }
  | { type: "new_mail"; account_id: number; from: string; subject: string; count: number }
  | { type: "sync_status"; account_id: number; state: string; detail: string }
  | { type: "trouble"; account_id: number; problem: string | null }
  | { type: "queued"; id: number }
  | { type: "outbox_changed" }
  | { type: "not_sent" }
  | { type: "sent" }
  | { type: "theme_changed" }
  | { type: "reset" }
  | { type: "locked" };

export interface ServerMatches {
  ids: number[];
  more: boolean;
  failed: string[];
}

export interface Change {
  id: number;
  account_id: number;
}

export interface Outgoing {
  id: number;
  account: string;
  subject: string;
  stage: "waiting" | "sending" | "failed";
  attempts: number;
  error: string;
}

export interface StuckChange {
  id: number;
  account: string;
  what: string;
  error: string;
}

export const api = {
  status: () => invoke<Status>("app_status"),
  createStore: (passphrase: string | null) => invoke<void>("create_store", { passphrase }),
  unlock: (passphrase: string | null) => invoke<void>("unlock", { passphrase }),
  lock: () => invoke<void>("lock"),
  setKeyMode: (mode: KeyMode, passphrase: string | null) => invoke<void>("set_key_mode", { mode, passphrase }),

  discover: (email: string) => invoke<ServerConfig>("discover_account", { email }),
  addAccount: (account: {
    email: string;
    display_name: string;
    username: string | null;
    config: ServerConfig;
    password: string | null;
  }) => invoke<Account>("add_account", { account }),
  accounts: () => invoke<Account[]>("list_accounts"),
  setSignature: (id: number, signature: string) => invoke<void>("set_signature", { id, signature }),
  removeAccount: (id: number) => invoke<void>("remove_account", { id }),
  getOAuthClient: (provider: string) => invoke<OAuthClient>("get_oauth_client", { provider }),
  setOAuthClient: (client: OAuthClient) => invoke<void>("set_oauth_client", { client }),

  folders: () => invoke<Folder[]>("list_folders", { accountId: null }),
  messages: (query: ListQuery) => invoke<MessageRow[]>("list_messages", { query }),
  message: (id: number) => invoke<MessageDetail>("get_message", { id }),
  conversation: (id: number) => invoke<MessageRow[]>("get_conversation", { id }),
  conversationIds: (id: number) => invoke<number[]>("conversation_ids", { id }),
  quoteText: (id: number) => invoke<string>("quote_text", { id }),
  unsubscribe: (id: number) => invoke<string | null>("unsubscribe", { id }),
  senderIcon: (domain: string, verified: boolean) => invoke<string | null>("sender_icon", { domain, verified }),

  setFlag: (ids: number[], flag: "seen" | "flagged", on: boolean) => invoke<void>("set_flag", { ids, flag, on }),
  move: (ids: number[], role: "trash" | "junk" | "archive" | "inbox") => invoke<Change[]>("move_messages", { ids, role }),
  undoMove: (changes: Change[]) => invoke<void>("undo_move", { changes }),
  block: (pattern: string) => invoke<string>("block_sender", { pattern }),
  unblock: (pattern: string) => invoke<void>("unblock_sender", { pattern }),
  blocked: () => invoke<string[]>("list_blocked"),
  trustImages: (addr: string, trusted: boolean) => invoke<void>("trust_images", { addr, trusted }),
  syncNow: () => invoke<void>("sync_now"),
  searchServer: (accountId: number | null, folderId: number | null, text: string) => invoke<ServerMatches>("search_server", { accountId, folderId, text }),
  troubles: () => invoke<Record<number, string>>("account_troubles"),
  stuckChanges: () => invoke<StuckChange[]>("stuck_changes"),
  retryChange: (id: number) => invoke<void>("retry_change", { id }),
  dismissChange: (id: number) => invoke<void>("dismiss_change", { id }),
  openLink: (url: string) => invoke<void>("open_link", { url }),

  saveAttachment: (id: number, index: number) => invoke<string | null>("save_attachment", { id, index }),
  openAttachment: (id: number, index: number) => invoke<void>("open_attachment", { id, index }),
  pickFiles: () => invoke<string[]>("pick_files"),
  openComposeWindow: (draft: unknown) => invoke<void>("open_compose_window", { draft }),
  takeComposeDraft: <T>(id: number) => invoke<T | null>("take_compose_draft", { id }),
  closeWindow: () => invoke<void>("close_window"),
  setWindowBusy: (busy: boolean) => invoke<void>("set_window_busy", { busy }),
  pgpStatus: (email: string, recipients: string[]) => invoke<PgpStatus>("pgp_status", { email, recipients }),
  pgpCreateKey: (accountId: number) => invoke<void>("pgp_create_key", { accountId }),
  pgpImportFile: () => invoke<string[]>("pgp_import_file"),
  pgpImportAttachment: (id: number, index: number) => invoke<string[]>("pgp_import_attachment", { id, index }),
  pgpExportKey: (email: string) => invoke<string | null>("pgp_export_key", { email }),
  pgpMarkVerified: (fingerprint: string) => invoke<void>("pgp_mark_verified", { fingerprint }),
  pgpRetry: () => invoke<void>("pgp_retry"),
  saveDraft: (draft: Draft) => invoke<string>("save_draft", { draft }),
  discardDraft: (accountId: number, draftId: string) => invoke<void>("discard_draft", { accountId, draftId }),
  openDraft: <T>(id: number) => invoke<T>("open_draft", { id }),
  outbox: () => invoke<Outgoing[]>("list_outbox"),
  sendNow: (id: number) => invoke<void>("send_now", { id }),
  withdraw: (id: number) => invoke<{ draft: Draft; lost_files: string[] }>("withdraw_message", { id }),
  send: (draft: Draft) => invoke<void>("send_message", { draft }),

  stats: () => invoke<Stats>("get_stats"),
  clearStorage: (what: "images" | "mail") => invoke<number>("clear_storage", { what }),
  checkUpdate: (force = false) => invoke<{ version: string; notes: string; size: number } | null>("check_update", { force }),
  installUpdate: () => invoke<string>("install_update"),
  restart: () => invoke<void>("restart_app"),
  enterDemo: () => invoke<void>("enter_demo"),
  leaveDemo: () => invoke<void>("leave_demo"),
  installStatus: () => invoke<InstallStatus>("install_status"),
  installApp: () => invoke<InstallStatus>("install_app"),
  uninstallApp: () => invoke<InstallStatus>("uninstall_app"),
  settings: () => invoke<Settings>("get_settings"),
  setSettings: (settings: Settings) => invoke<void>("set_settings", { settings }),
};
