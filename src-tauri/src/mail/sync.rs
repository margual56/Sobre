use std::{
    collections::HashSet,
    convert::Infallible,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use anyhow::{anyhow, bail, Result};
use async_imap::extensions::idle::IdleResponse;
use futures::TryStreamExt;
use serde::Serialize;
use tokio::sync::{
    mpsc::{unbounded_channel, UnboundedReceiver},
    watch,
};

use super::{
    imap::{self, Conn, Failure},
    ops, outbox, parse,
};
use crate::{
    accounts::{login_for, SignInRejected},
    db::{
        self,
        store::{self, Account, Folder, NewMessage},
    },
    memory, pgp,
    state::{AppState, Event, SyncCmd, Syncer, Trouble},
    trust::{self, blocklist},
};

const SEARCH_PAGE: usize = 200;
const PREFETCH_MAX: u32 = 256 * 1024;
const HEADER_CHUNK: usize = 100;
const BODY_CHUNK: usize = 10;
// Scattered UIDs make long FETCH commands.
const FLAG_CHUNK: usize = 500;

pub fn start(state: &Arc<AppState>, account_id: i64) {
    if state.is_demo() {
        return;
    }
    let (commands, rx) = unbounded_channel();
    let (reconnect, reconnects) = watch::channel(());
    let syncer = Syncer {
        commands,
        reconnect,
    };
    state.syncers.lock().unwrap().insert(account_id, syncer);
    tokio::spawn(run_account(state.clone(), account_id, rx, reconnects));
}

pub fn start_all(state: &Arc<AppState>) {
    state.outbox_changed.notify_one();
    for account in state.with_db(store::accounts).unwrap_or_default() {
        start(state, account.id);
    }
}

pub fn stop(state: &AppState, account_id: i64) {
    clear_trouble(state, account_id);
    state.syncers.lock().unwrap().remove(&account_id);
}

fn status(state: &AppState, account_id: i64, s: &str, detail: impl Into<String>) {
    state.emit(Event::SyncStatus {
        account_id,
        state: s.into(),
        detail: detail.into(),
    });
}

fn report_trouble(state: &AppState, account_id: i64, error: &anyhow::Error) {
    let trouble = Trouble {
        text: format!("{error:#}"),
        sign_in: error.is::<SignInRejected>(),
    };
    let known = state
        .troubles
        .lock()
        .unwrap()
        .insert(account_id, trouble.clone());
    if known.as_ref() != Some(&trouble) {
        state.emit(Event::Trouble {
            account_id,
            problem: Some(trouble.text),
            sign_in: trouble.sign_in && !known.is_some_and(|k| k.sign_in),
        });
    }
}

fn clear_trouble(state: &AppState, account_id: i64) {
    if state.troubles.lock().unwrap().remove(&account_id).is_some() {
        state.emit(Event::Trouble {
            account_id,
            problem: None,
            sign_in: false,
        });
    }
}

const FIRST_RETRY: u64 = 15;

#[derive(Default)]
struct History {
    ever_synced: bool,
    failed_before: bool,
}

async fn run_account(
    state: Arc<AppState>,
    account_id: i64,
    mut rx: UnboundedReceiver<SyncCmd>,
    mut reconnects: watch::Receiver<()>,
) {
    let mut history = History::default();
    loop {
        tokio::select! {
            biased;
            asked = reconnects.changed() => {
                if asked.is_err() {
                    return;
                }
                // What was saved before the interruption has not been announced.
                state.emit(Event::MailChanged { account_id });
            }
            () = stay_connected(&state, account_id, &mut rx, &mut history) => return,
        }
    }
}

/// Can be dropped at any point, which is the same as losing the connection.
async fn stay_connected(
    state: &Arc<AppState>,
    account_id: i64,
    rx: &mut UnboundedReceiver<SyncCmd>,
    history: &mut History,
) {
    let mut backoff = FIRST_RETRY;
    while let Ok(Some(account)) = state.with_db(|c| store::account(c, account_id)) {
        let Err(e) = session(state, &account, rx, history).await;
        log::warn!("sync for account {account_id} stopped: {e:#}");
        status(state, account_id, "error", format!("{e:#}"));
        // One failure is common, for instance while the network comes back.
        if history.failed_before {
            report_trouble(state, account_id, &e);
        } else {
            backoff = FIRST_RETRY;
        }
        history.failed_before = true;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(backoff)) => backoff = (backoff * 2).min(300),
            Some(_) = rx.recv() => backoff = FIRST_RETRY,
        }
    }
}

enum Wake {
    NewData,
    Timeout,
    Cmd(SyncCmd),
}

async fn wait(mut conn: Conn, rx: &mut UnboundedReceiver<SyncCmd>) -> Result<(Conn, Wake)> {
    let inbox = conn.session.select("INBOX").await?;
    if conn.synced_inbox != Some(imap::size(&inbox)) {
        return Ok((conn, Wake::NewData));
    }
    if !conn.can_idle {
        let wake = tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(60)) => Wake::Timeout,
            Some(cmd) = rx.recv() => Wake::Cmd(cmd),
        };
        return Ok((conn, wake));
    }
    let mut idle = conn.session.idle();
    idle.init().await?;
    conn.idling.set(true);
    let wake = {
        let (fut, _interrupt) = idle.wait_with_timeout(Duration::from_secs(9 * 60));
        tokio::pin!(fut);
        tokio::select! {
            r = &mut fut => match r? {
                IdleResponse::NewData(_) => Wake::NewData,
                _ => Wake::Timeout,
            },
            Some(cmd) = rx.recv() => Wake::Cmd(cmd),
        }
    };
    conn.idling.set(false);
    conn.session = idle.done().await?;
    Ok((conn, wake))
}

async fn connect(state: &Arc<AppState>, account: &Account) -> Result<Conn> {
    let login = login_for(state, account).await?;
    imap::connect(
        &account.imap_host,
        account.imap_port,
        &account.username,
        &login,
    )
    .await
}

async fn session(
    state: &Arc<AppState>,
    account: &Account,
    rx: &mut UnboundedReceiver<SyncCmd>,
    history: &mut History,
) -> Result<Infallible> {
    status(state, account.id, "connecting", "");
    let mut conn = connect(state, account).await?;
    // The full pass below covers everything asked for while connecting.
    while rx.try_recv().is_ok() {}

    status(state, account.id, "syncing", "");
    let folders = imap::list_folders(&mut conn).await?;
    state.with_db(|c| store::sync_folders(c, account.id, &folders))?;
    ops::run_pending(state, account, &mut conn).await?;
    full_pass(state, account, &mut conn, history.ever_synced).await?;
    *history = History {
        ever_synced: true,
        failed_before: false,
    };
    clear_trouble(state, account.id);
    outbox::retry_waiting(state);

    loop {
        status(state, account.id, "idle", "");
        memory::return_unused();
        let wake;
        (conn, wake) = wait(conn, rx).await?;
        status(state, account.id, "syncing", "");
        match wake {
            Wake::NewData => {
                ops::run_pending(state, account, &mut conn).await?;
                if let Some(inbox) =
                    state.with_db(|c| store::folder_by_role(c, account.id, "inbox"))?
                {
                    sync_folder(state, account, &mut conn, &inbox, true).await?;
                    backfill_bodies(state, account, &mut conn, &inbox, 50).await?;
                }
            }
            Wake::Cmd(SyncCmd::Flush) => {
                ops::run_pending(state, account, &mut conn).await?;
            }
            Wake::Timeout | Wake::Cmd(SyncCmd::Poke) => {
                ops::run_pending(state, account, &mut conn).await?;
                full_pass(state, account, &mut conn, true).await?;
            }
        }
    }
}

async fn full_pass(
    state: &Arc<AppState>,
    account: &Account,
    conn: &mut Conn,
    notify: bool,
) -> Result<()> {
    let folders = state.with_db(|c| store::folders(c, Some(account.id)))?;
    for folder in &folders {
        sync_folder(state, account, conn, folder, notify).await?;
    }
    for folder in &folders {
        let budget = if folder.role == "inbox" { 200 } else { 40 };
        backfill_bodies(state, account, conn, folder, budget).await?;
    }
    Ok(())
}

struct Arrival {
    id: i64,
    uid: u32,
    from: String,
    subject: String,
}

async fn fetch_headers(
    state: &Arc<AppState>,
    account: &Account,
    conn: &mut Conn,
    folder: &Folder,
    uids: &[u32],
    blocked: &[String],
) -> Result<Vec<Arrival>> {
    let junk = state.with_db(|c| store::folder_by_role(c, account.id, "junk"))?;
    let mut arrived = Vec::new();
    let mut to_junk = Vec::new();

    for chunk in uids.chunks(HEADER_CHUNK) {
        let fetched: Vec<_> = conn
            .session
            .uid_fetch(
                imap::uid_set(chunk),
                "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER])",
            )
            .await?
            .try_collect()
            .await?;
        state.with_db(|c| {
            let tx = c.unchecked_transaction()?;
            for f in &fetched {
                let (Some(uid), Some(header)) = (f.uid, f.header()) else {
                    continue;
                };
                let Some(msg) = parse::parse(header) else {
                    continue;
                };
                let envelope = parse::envelope(&msg);
                if folder.role == "inbox"
                    && junk.is_some()
                    && blocklist::is_blocked(blocked, &envelope.from.addr)
                {
                    to_junk.push(uid);
                    continue;
                }
                let flags = imap::read_flags(f.flags());
                let new = NewMessage {
                    account_id: account.id,
                    folder_id: folder.id,
                    uid,
                    size: f.size.unwrap_or(0),
                    seen: flags.seen,
                    flagged: flags.flagged,
                    answered: flags.answered,
                    received: f.internal_date().map_or(envelope.date, |d| d.timestamp()),
                    envelope: &envelope,
                };
                let Some(id) = store::insert_message(c, &new)? else {
                    continue;
                };
                if !flags.seen {
                    let from = if envelope.from.name.is_empty() {
                        envelope.from.addr.clone()
                    } else {
                        envelope.from.name.clone()
                    };
                    arrived.push(Arrival {
                        id,
                        uid,
                        from,
                        subject: envelope.subject.clone(),
                    });
                }
            }
            tx.commit()?;
            Ok(())
        })?;
    }
    if let (false, Some(junk)) = (to_junk.is_empty(), junk) {
        imap::move_uids(conn, &to_junk, &junk.name).await?;
    }
    Ok(arrived)
}

fn oldest_kept(folder: &Folder) -> i64 {
    if folder.role == "drafts" {
        0
    } else {
        store::recent_since()
    }
}

async fn sync_folder(
    state: &Arc<AppState>,
    account: &Account,
    conn: &mut Conn,
    folder: &Folder,
    notify: bool,
) -> Result<()> {
    let mailbox = match conn
        .session
        .select(&folder.name)
        .await
        .map_err(Failure::from)
    {
        Ok(m) => m,
        Err(Failure::Lost(e)) => return Err(e.into()),
        Err(_) => return Ok(()),
    };
    if folder.role == "inbox" {
        conn.synced_inbox = Some(imap::size(&mailbox));
    }
    let validity = mailbox.uid_validity.map(i64::from);
    if imap::renumbered(folder.uidvalidity, &mailbox) {
        state.with_db(|c| store::clear_downloaded(c, folder.id))?;
    }

    let since = oldest_kept(folder);
    let query = format!(
        "{} {}",
        imap::listing_query(conn.is_gmail, &folder.role),
        imap::since_query(since)
    );
    let server: HashSet<u32> = if mailbox.exists == 0 {
        HashSet::new()
    } else {
        conn.session.uid_search(query).await?
    };
    let local = state.with_db(|c| store::downloaded(c, folder.id))?;
    let (held, gone): (Vec<_>, Vec<_>) = local
        .iter()
        .filter(|m| m.received >= since)
        .map(|m| (m.id, m.uid))
        .partition(|(_, uid)| server.contains(uid));
    let gone: Vec<i64> = gone.into_iter().map(|(id, _)| id).collect();
    let mut changed = !gone.is_empty();
    state.with_db(|c| store::delete_messages(c, &gone))?;

    let known: HashSet<u32> = local.iter().map(|m| m.uid).collect();
    let newest_known = known.iter().max().copied().unwrap_or(0);
    let mut wanted: Vec<u32> = server
        .into_iter()
        .filter(|uid| !known.contains(uid))
        .collect();
    wanted.sort_unstable_by(|a, b| b.cmp(a));

    let mut arrived = Vec::new();
    if !wanted.is_empty() {
        let blocked = state.with_db(store::blocked)?;
        arrived = fetch_headers(state, account, conn, folder, &wanted, &blocked).await?;
        arrived.retain(|a| a.uid > newest_known);
        changed = true;
    }
    if let Some(v) = validity {
        state.with_db(|c| store::set_uidvalidity(c, folder.id, v))?;
    }
    let first_sync = folder.uidvalidity != validity;
    if notify && !first_sync && folder.role == "inbox" {
        if let Some(newest) = arrived.first() {
            state.emit(Event::NewMail {
                account_id: account.id,
                from: newest.from.clone(),
                subject: newest.subject.clone(),
                message_id: newest.id,
                count: arrived.len(),
            });
        }
    }
    changed |= refresh_flags(state, conn, folder.id, &held).await?;

    if changed {
        state.emit(Event::MailChanged {
            account_id: account.id,
        });
    }
    Ok(())
}

#[derive(Default, Serialize)]
pub struct Found {
    ids: Vec<i64>,
    more: bool,
    failed: Vec<String>,
}

/// Looks on the server for what is too old to be kept here.
pub async fn search(
    state: &Arc<AppState>,
    account_id: Option<i64>,
    folder_id: Option<i64>,
    text: &str,
) -> Result<Found> {
    let turn = state.search_turn.fetch_add(1, Ordering::Relaxed) + 1;
    if state.is_demo() || store::search_terms(text).is_empty() {
        return Ok(Found::default());
    }
    let folders: Vec<Folder> = state
        .with_db(|c| store::folders(c, account_id))?
        .into_iter()
        .filter(|f| match folder_id {
            Some(id) => f.id == id,
            None => !matches!(f.role.as_str(), "junk" | "trash"),
        })
        .collect();
    let accounts = state.with_db(store::accounts)?;
    let searches = accounts.iter().filter_map(|account| {
        let own: Vec<&Folder> = folders
            .iter()
            .filter(|f| f.account_id == account.id)
            .collect();
        (!own.is_empty()).then_some(async move {
            (
                account,
                search_account(state, account, &own, text, turn).await,
            )
        })
    });
    let mut all = Found::default();
    for (account, result) in futures::future::join_all(searches).await {
        match result {
            Ok((ids, more)) => {
                all.ids.extend(ids);
                all.more |= more;
            }
            Err(e) => {
                log::warn!("searching account {}: {e:#}", account.id);
                all.failed.push(account.email.clone());
            }
        }
    }
    Ok(all)
}

async fn search_account(
    state: &Arc<AppState>,
    account: &Account,
    folders: &[&Folder],
    text: &str,
    turn: u64,
) -> Result<(Vec<i64>, bool)> {
    let mut conn = connect(state, account).await?;
    let mut ids = Vec::new();
    let mut more = false;
    for folder in folders {
        if state.search_turn.load(Ordering::Relaxed) != turn {
            break;
        }
        more |= search_folder(state, account, &mut conn, folder, text, &mut ids).await?;
    }
    conn.session.logout().await.ok();
    Ok((ids, more))
}

/// Returns whether there were too many matches to fetch them all.
async fn search_folder(
    state: &Arc<AppState>,
    account: &Account,
    conn: &mut Conn,
    folder: &Folder,
    text: &str,
    ids: &mut Vec<i64>,
) -> Result<bool> {
    let mailbox = match conn
        .session
        .examine(&folder.name)
        .await
        .map_err(Failure::from)
    {
        Ok(m) => m,
        Err(Failure::Lost(e)) => return Err(e.into()),
        Err(_) => return Ok(false),
    };
    if mailbox.exists == 0 || imap::renumbered(folder.uidvalidity, &mailbox) {
        return Ok(false);
    }

    let hits = conn
        .session
        .uid_search(imap::text_query(
            imap::listing_query(conn.is_gmail, &folder.role),
            &store::search_terms(text),
            conn.can_send_literals,
        ))
        .await?;

    // Regular syncs skip old mail, so it may have changed since the last search.
    let old = state.with_db(|c| store::old_matches(c, folder.id, text))?;
    refresh_flags(state, conn, folder.id, &old).await?;

    let held: HashSet<u32> = state
        .with_db(|c| store::downloaded(c, folder.id))?
        .iter()
        .map(|m| m.uid)
        .collect();
    let mut missing: Vec<u32> = hits.difference(&held).copied().collect();
    missing.sort_unstable_by(|a, b| b.cmp(a));
    let more = missing.len() > SEARCH_PAGE;
    missing.truncate(SEARCH_PAGE);
    fetch_headers(state, account, conn, folder, &missing, &[]).await?;

    ids.extend(
        state
            .with_db(|c| store::downloaded(c, folder.id))?
            .iter()
            .filter(|m| hits.contains(&m.uid))
            .map(|m| m.id),
    );
    Ok(more)
}

async fn refresh_flags(
    state: &Arc<AppState>,
    conn: &mut Conn,
    folder_id: i64,
    messages: &[(i64, u32)],
) -> Result<bool> {
    let mut changed = false;
    for chunk in messages.chunks(FLAG_CHUNK) {
        // A min:max range would cover most of "All Mail" for a Gmail archive.
        let uids: Vec<u32> = chunk.iter().map(|(_, uid)| *uid).collect();
        let fetched: Vec<_> = conn
            .session
            .uid_fetch(imap::uid_set(&uids), "(UID FLAGS)")
            .await?
            .try_collect()
            .await?;
        let present: HashSet<u32> = fetched.iter().filter_map(|f| f.uid).collect();
        let gone: Vec<i64> = chunk
            .iter()
            .filter(|(_, uid)| !present.contains(uid))
            .map(|(id, _)| *id)
            .collect();
        changed |= !gone.is_empty();
        state.with_db(|c| {
            let tx = c.unchecked_transaction()?;
            store::delete_messages(c, &gone)?;
            for f in &fetched {
                if let Some(uid) = f.uid {
                    let flags = imap::read_flags(f.flags());
                    changed |= store::set_flags(
                        c,
                        folder_id,
                        uid,
                        flags.seen,
                        flags.flagged,
                        flags.answered,
                    )?;
                }
            }
            tx.commit()?;
            Ok(())
        })?;
    }
    Ok(changed)
}

pub fn process_body(state: &Arc<AppState>, account: &Account, id: i64, raw: &[u8]) -> Result<()> {
    let summary = parse::parse(raw)
        .map(|m| parse::summary(&m))
        .unwrap_or_default();
    state.with_db(|c| store::store_body(c, id, raw, &summary))?;
    state.emit(Event::MessageUpdated { id });
    spawn_verify(state.clone(), account.clone(), id, raw.to_vec());
    Ok(())
}

pub fn spawn_verify(state: Arc<AppState>, account: Account, id: i64, raw: Vec<u8>) {
    tokio::spawn(async move {
        match state.with_db(|c| store::message(c, id)) {
            Ok(Some(row)) if !matches!(row.folder_role.as_str(), "sent" | "drafts") => {}
            _ => return,
        }
        let Ok(_permit) = state.verify_slots.clone().acquire_owned().await else {
            return;
        };
        let Some(resolver) = state.resolver() else {
            return;
        };
        let report = trust::auth::verify(&resolver, &raw, &account.imap_host).await;
        let failed = report.verdict == trust::auth::Verdict::Failed;
        let Ok(detail) = serde_json::to_string(&report) else {
            return;
        };
        if state
            .with_db(|c| store::set_auth(c, id, report.verdict.as_str(), &detail))
            .is_err()
        {
            return;
        }
        state.emit(Event::MessageUpdated { id });

        let auto = state
            .with_db(|c| db::get_setting(c, "auto_junk_failed"))
            .ok()
            .flatten()
            .as_deref()
            == Some("1");
        if failed && auto {
            if let Ok(Some(row)) = state.with_db(|c| store::message(c, id)) {
                if row.folder_role == "inbox" {
                    let _ = crate::actions::move_messages(&state, &[id], "junk");
                }
            }
        }
    });
}

async fn backfill_bodies(
    state: &Arc<AppState>,
    account: &Account,
    conn: &mut Conn,
    folder: &Folder,
    budget: u32,
) -> Result<()> {
    let (missing, validity) = state.with_db(|c| {
        let missing =
            store::missing_bodies(c, folder.id, oldest_kept(folder), PREFETCH_MAX, budget)?;
        // `folder` may be older than the last sync.
        let validity = store::folder(c, folder.id)?.and_then(|f| f.uidvalidity);
        Ok((missing, validity))
    })?;
    if missing.is_empty() {
        return Ok(());
    }
    let mailbox = conn.session.select(&folder.name).await?;
    if imap::renumbered(validity, &mailbox) {
        state.poke(account.id);
        return Ok(());
    }
    for chunk in missing.chunks(BODY_CHUNK) {
        let uids: Vec<u32> = chunk.iter().map(|(_, uid)| *uid).collect();
        let fetched: Vec<_> = conn
            .session
            .uid_fetch(imap::uid_set(&uids), "(UID BODY.PEEK[])")
            .await?
            .try_collect()
            .await?;
        for f in &fetched {
            let (Some(uid), Some(body)) = (f.uid, f.body()) else {
                continue;
            };
            if let Some((id, _)) = chunk.iter().find(|(_, u)| *u == uid) {
                process_body(state, account, *id, body)?;
            }
        }
    }
    state.emit(Event::MailChanged {
        account_id: account.id,
    });
    Ok(())
}

pub async fn read_message(state: &Arc<AppState>, message_id: i64) -> Result<Arc<pgp::Opened>> {
    pgp::readable(state, fetch_body_now(state, message_id).await?).await
}

pub async fn fetch_body_now(state: &Arc<AppState>, message_id: i64) -> Result<Vec<u8>> {
    if let Some(raw) = state.with_db(|c| store::body(c, message_id))? {
        return Ok(raw);
    }
    let row = state
        .with_db(|c| store::message(c, message_id))?
        .ok_or_else(|| anyhow!("message not found"))?;
    let account = state
        .with_db(|c| store::account(c, row.account_id))?
        .ok_or_else(|| anyhow!("account not found"))?;
    let folder = state
        .with_db(|c| store::folder(c, row.folder_id))?
        .ok_or_else(|| anyhow!("folder not found"))?;
    let mut conn = connect(state, &account).await?;
    let mailbox = conn.session.examine(&folder.name).await?;
    if imap::renumbered(folder.uidvalidity, &mailbox) {
        state.poke(account.id);
        bail!("the server renumbered this folder; try again in a moment");
    }
    let fetched: Vec<_> = conn
        .session
        .uid_fetch(row.uid.to_string(), "(UID BODY.PEEK[])")
        .await?
        .try_collect()
        .await?;
    conn.session.logout().await.ok();
    let raw = fetched
        .iter()
        .find_map(|f| f.body().map(<[u8]>::to_vec))
        .ok_or_else(|| anyhow!("the server no longer has this message"))?;
    process_body(state, &account, message_id, &raw)?;
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::super::fake_server::{Client, FakeServer};
    use super::*;

    #[tokio::test]
    async fn new_mail_arrives_while_waiting() {
        let server = FakeServer::start().await;
        server.deliver("first");
        let client = Client::new(&server);
        client.sync().await;
        assert_eq!(client.subjects("inbox"), ["first"]);

        server.deliver("second");
        client
            .until("a notification", || {
                client.saw(|e| matches!(e, Event::NewMail { subject, .. } if subject == "second"))
            })
            .await;
        assert_eq!(client.subjects("inbox"), ["second", "first"]);
    }

    #[tokio::test]
    async fn a_silent_server_is_given_up_on() {
        let server = FakeServer::start().await;
        let client = Client::new(&server);
        client.sync().await;

        server.contents().silent = true;
        client.state.poke(client.account.id);
        client
            .until("the connection to fail", || {
                client.saw(|e| {
                    matches!(e, Event::SyncStatus { detail, .. } if detail.contains("stopped answering"))
                })
            })
            .await;

        server.contents().silent = false;
        server.deliver("meanwhile");
        client.state.poke(client.account.id);
        client
            .until("a notification", || {
                client
                    .saw(|e| matches!(e, Event::NewMail { subject, .. } if subject == "meanwhile"))
            })
            .await;
    }

    #[tokio::test]
    async fn reconnecting_does_not_wait_for_the_old_connection() {
        let server = FakeServer::start().await;
        let client = Client::new(&server);
        client.sync().await;
        client
            .until("IDLE", || server.contents().count("IDLE") == 1)
            .await;
        client.state.reconnect_all();
        client
            .until("a second IDLE", || server.contents().count("IDLE") == 2)
            .await;
        assert_eq!(server.contents().count("DONE"), 0);
        assert_eq!(server.contents().count("LOGIN"), 2);
        assert!(!client.saw(|e| matches!(e, Event::SyncStatus { state, .. } if state == "error")));
    }

    #[tokio::test]
    async fn reconnecting_interrupts_whatever_is_going_on() {
        let server = FakeServer::start().await;
        let client = Client::new(&server);
        client.sync().await;

        server.contents().silent = true;
        let before = server.contents().log.len();
        client.state.poke(client.account.id);
        client
            .until("a command without answer", || {
                server.contents().log.len() > before
            })
            .await;
        server.contents().silent = false;
        server.deliver("meanwhile");
        client.state.reconnect_all();
        client
            .until("a notification", || {
                client
                    .saw(|e| matches!(e, Event::NewMail { subject, .. } if subject == "meanwhile"))
            })
            .await;
        assert!(!client.saw(|e| matches!(e, Event::SyncStatus { state, .. } if state == "error")));
    }

    #[tokio::test]
    async fn stopping_closes_the_connection_at_once() {
        let server = FakeServer::start().await;
        let client = Client::new(&server);
        client.sync().await;
        let state = Arc::downgrade(&client.state);
        let held = state.strong_count();
        stop(&client.state, client.account.id);
        client
            .until("the task to end", || state.strong_count() < held)
            .await;
        client.state.poke(client.account.id);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(server.contents().count("LOGIN"), 1);
    }

    #[tokio::test]
    async fn a_revoked_password_is_reported_until_it_works_again() {
        let server = FakeServer::start().await;
        let client = Client::new(&server);
        client.sync().await;
        let retry = || client.state.poke(client.account.id);
        let troubled = || !client.state.troubles.lock().unwrap().is_empty();

        server.contents().refuse = Some("LOGIN");
        client.state.reconnect_all();
        client
            .until("the first failure", || {
                client.saw(|e| matches!(e, Event::SyncStatus { state, .. } if state == "error"))
            })
            .await;
        assert!(!troubled());
        retry();
        client.until("the report", troubled).await;
        assert!(client.saw(|e| matches!(e, Event::Trouble { sign_in: true, .. })));

        server.contents().refuse = None;
        retry();
        client.until("the all-clear", || !troubled()).await;
        assert!(client.saw(|e| matches!(e, Event::Trouble { problem: None, .. })));
    }

    #[tokio::test]
    async fn a_revoked_password_is_noticed_after_other_trouble() {
        let server = FakeServer::start().await;
        let client = Client::new(&server);
        let report = |e: anyhow::Error| report_trouble(&client.state, client.account.id, &e);
        let notices = || client.count(|e| matches!(e, Event::Trouble { sign_in: true, .. }));
        let rejected = |reason: &str| {
            SignInRejected {
                host: "example.invalid".into(),
                reason: reason.into(),
            }
            .into()
        };
        report(anyhow!("no network"));
        assert_eq!(notices(), 0);
        report(rejected("wrong password"));
        report(rejected("still wrong"));
        assert_eq!(notices(), 1);
    }

    const DAY: i64 = 86_400;

    #[tokio::test]
    async fn only_recent_mail_is_kept_and_search_finds_the_rest() {
        let server = FakeServer::start().await;
        for (subject, days) in [("recent", 1), ("jamón", 100), ("ancient", 400)] {
            let received = db::now() - days * DAY;
            server
                .contents()
                .mailbox("INBOX")
                .deliver(subject, received);
        }
        server
            .contents()
            .mailbox("Drafts")
            .deliver("old draft", db::now() - 400 * DAY);
        let client = Client::new(&server);
        client.sync().await;
        assert_eq!(client.subjects("inbox"), ["recent"]);
        assert_eq!(client.subjects("drafts"), ["old draft"]);

        let find = async |text: &str| {
            let found = search(&client.state, None, None, text).await.unwrap();
            assert!(found.failed.is_empty());
            found.ids.len()
        };
        assert_eq!(find("ancient").await, 1);
        assert_eq!(find("jamón").await, 1);
        assert_eq!(find("\"quoted\" nonsense").await, 0);
        assert_eq!(find("text of").await, 4);
        assert_eq!(client.subjects("inbox"), ["recent"]);
    }

    #[tokio::test]
    async fn changes_made_elsewhere_show_up() {
        let server = FakeServer::start().await;
        for subject in ["deleted", "read", "untouched"] {
            server.deliver(subject);
        }
        let client = Client::new(&server);
        client.sync().await;
        let ids = || -> Vec<i64> { client.list("inbox").iter().map(|m| m.id).collect() };
        let before = ids();

        {
            let mut contents = server.contents();
            let messages = &mut contents.mailbox("INBOX").messages;
            messages.remove(0);
            messages[0].flags.push("\\Seen".into());
        }
        client.state.poke(client.account.id);
        client
            .until("the deletion", || client.list("inbox").len() == 2)
            .await;
        client
            .until("the flag", || {
                client
                    .list("inbox")
                    .iter()
                    .any(|m| m.subject == "read" && m.seen)
            })
            .await;
        assert_eq!(ids(), before[..2]);
    }

    #[tokio::test]
    async fn actions_here_reach_the_server() {
        let server = FakeServer::start().await;
        server.deliver("hello");
        let client = Client::new(&server);
        client.sync().await;
        let id = client.list("inbox")[0].id;
        crate::actions::set_flag(&client.state, &[id], "flagged", true).unwrap();
        crate::actions::move_messages(&client.state, &[id], "archive").unwrap();
        client
            .until("the move", || client.subjects("archive") == ["hello"])
            .await;
        assert!(client.list("archive")[0].flagged);
        assert!(server.contents().mailbox("INBOX").messages.is_empty());

        let id = client.list("archive")[0].id;
        crate::actions::move_messages(&client.state, &[id], "trash").unwrap();
        client
            .until("the deletion", || client.subjects("trash") == ["hello"])
            .await;
        let id = client.list("trash")[0].id;
        crate::actions::move_messages(&client.state, &[id], "trash").unwrap();
        client
            .until("the purge", || {
                server.contents().mailbox("Trash").messages.is_empty()
            })
            .await;
    }

    #[tokio::test]
    async fn a_renumbered_folder_is_fetched_again() {
        let server = FakeServer::start().await;
        for subject in ["one", "two", "three"] {
            server.deliver(subject);
        }
        let client = Client::new(&server);
        client.sync().await;
        server.contents().mailbox("INBOX").renumber();
        client.state.poke(client.account.id);
        let matches = || {
            let local = client.list("inbox");
            let contents = &mut server.contents();
            let remote = contents.mailbox("INBOX");
            local.len() == 3
                && local.iter().all(|m| {
                    let i = remote.messages.iter().position(|r| r.uid == m.uid);
                    i.is_some_and(|i| remote.subjects()[i] == m.subject)
                })
        };
        client.until("the new numbers", matches).await;
    }

    #[tokio::test]
    async fn text_is_not_stored_under_old_numbers() {
        let server = FakeServer::start().await;
        server.deliver("one");
        server.deliver("two");
        let client = Client::new(&server);
        client.sync().await;
        stop(&client.state, client.account.id);
        let (state, account) = (&client.state, &client.account);
        let bodies = || {
            let count = "SELECT count(*) FROM bodies";
            state
                .with_db(|c| Ok(c.query_row(count, [], |r| r.get::<_, i64>(0))?))
                .unwrap()
        };
        let inbox = state
            .with_db(|c| {
                c.execute("DELETE FROM bodies", [])?;
                store::folder_by_role(c, account.id, "inbox")
            })
            .unwrap()
            .unwrap();
        let mut conn = connect(state, account).await.unwrap();
        server.contents().mailbox("INBOX").renumber();
        backfill_bodies(state, account, &mut conn, &inbox, 50)
            .await
            .unwrap();
        assert_eq!(bodies(), 0);
        sync_folder(state, account, &mut conn, &inbox, false)
            .await
            .unwrap();
        backfill_bodies(state, account, &mut conn, &inbox, 50)
            .await
            .unwrap();
        assert_eq!(bodies(), 2);
    }

    #[tokio::test]
    async fn drafts_are_uploaded_once() {
        let server = FakeServer::start().await;
        let client = Client::new(&server);
        client.sync().await;
        let mut replaces = None;
        for body in ["first version", "second version"] {
            let draft = crate::mail::smtp::Draft {
                account_id: client.account.id,
                subject: "plan".into(),
                body: body.into(),
                ..Default::default()
            };
            let raw =
                crate::mail::smtp::build_draft(&client.account, &draft, &pgp::Gpg::default(), None)
                    .unwrap()
                    .formatted();
            replaces = client
                .state
                .with_db(|c| {
                    crate::mail::drafts::save(c, &client.account, &raw, replaces.as_deref())
                })
                .ok();
            client
                .state
                .send_to_syncer(client.account.id, SyncCmd::Flush);
            client
                .until("the upload", || {
                    let mut contents = server.contents();
                    let messages = &contents.mailbox("Drafts").messages;
                    messages.len() == 1 && messages[0].raw.contains(body)
                })
                .await;
        }
        assert_eq!(client.subjects("drafts"), ["plan"]);
    }
}
