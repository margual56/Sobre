use std::collections::HashSet;

use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use futures::TryStreamExt;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::{
    imap::{self, Conn},
    parse,
};
use crate::{
    db::{
        self,
        store::{self, Account, PendingOp},
    },
    state::{AppState, Event, SyncCmd},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Flag {
        folder: String,
        #[serde(default)]
        validity: Option<i64>,
        uids: Vec<u32>,
        flag: String,
        on: bool,
    },
    Move {
        folder: String,
        #[serde(default)]
        validity: Option<i64>,
        uids: Vec<u32>,
        to_role: String,
    },
    Expunge {
        folder: String,
        #[serde(default)]
        validity: Option<i64>,
        uids: Vec<u32>,
    },
    Append {
        role: String,
        raw: String,
    },
    SaveDraft {
        message_id: String,
        raw: String,
        replaces: Vec<String>,
    },
    DiscardDraft {
        message_ids: Vec<String>,
    },
}

const MAX_ATTEMPTS: i64 = 6;

#[derive(Debug, Serialize)]
pub struct Stuck {
    id: i64,
    account: String,
    what: String,
    error: String,
}

pub fn stuck(conn: &Connection) -> Result<Vec<Stuck>> {
    Ok(store::stuck_ops(conn)?
        .into_iter()
        .filter_map(|op| {
            Some(Stuck {
                id: op.id,
                account: op.account,
                what: describe(&serde_json::from_str(&op.payload).ok()?),
                error: op.error,
            })
        })
        .collect())
}

fn raw_envelope(raw: &str) -> Option<parse::Envelope> {
    let bytes = STANDARD.decode(raw).ok()?;
    Some(parse::envelope(&parse::parse(&bytes)?))
}

fn describe(op: &Op) -> String {
    let messages = |uids: &[u32]| match uids.len() {
        1 => "a message".to_string(),
        n => format!("{n} messages"),
    };
    let subject = |raw: &str| {
        raw_envelope(raw)
            .map(|e| e.subject)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(no subject)".into())
    };
    match op {
        Op::Flag { folder, uids, .. } => format!("Marking {} in {folder}", messages(uids)),
        Op::Move {
            folder,
            uids,
            to_role,
            ..
        } => {
            let to = match to_role.as_str() {
                "junk" => "spam",
                role => role,
            };
            format!("Moving {} from {folder} to {to}", messages(uids))
        }
        Op::Expunge { folder, uids, .. } => format!("Deleting {} from {folder}", messages(uids)),
        Op::Append { role, raw } => format!("Saving “{}” in {role}", subject(raw)),
        Op::SaveDraft { raw, .. } => format!("Uploading the draft “{}”", subject(raw)),
        Op::DiscardDraft { .. } => "Deleting a draft".into(),
    }
}

pub fn enqueue(state: &AppState, account_id: i64, op: &Op) -> Result<()> {
    state.with_db(|conn| store::push_op(conn, account_id, &serde_json::to_string(op)?, 0))?;
    state.send_to_syncer(
        account_id,
        match op {
            Op::SaveDraft { .. } | Op::DiscardDraft { .. } => SyncCmd::Flush,
            _ => SyncCmd::Poke,
        },
    );
    Ok(())
}

pub fn append_op(role: &str, raw: &[u8]) -> Op {
    Op::Append {
        role: role.into(),
        raw: STANDARD.encode(raw),
    }
}

/// Messages whose move or deletion has not reached the server yet.
pub fn leaving(conn: &Connection, account_id: i64, from: &str) -> Result<HashSet<u32>> {
    let mut out = HashSet::new();
    for pending in store::pending_ops(conn, account_id)? {
        if let Ok(Op::Move { folder, uids, .. } | Op::Expunge { folder, uids, .. }) =
            serde_json::from_str(&pending.payload)
        {
            if folder == from {
                out.extend(uids);
            }
        }
    }
    Ok(out)
}

fn imap_flag(flag: &str) -> &'static str {
    match flag {
        "flagged" => "\\Flagged",
        "answered" => "\\Answered",
        _ => "\\Seen",
    }
}

async fn apply(
    state: &AppState,
    account: &Account,
    conn: &mut Conn,
    op: &Op,
) -> Result<(), async_imap::error::Error> {
    let role_folder = |role: &str| {
        state
            .with_db(|c| store::folder_by_role(c, account.id, role))
            .ok()
            .flatten()
            .map(|f| f.name)
            .ok_or_else(|| {
                async_imap::error::Error::No(format!("this account has no {role} folder"))
            })
    };
    match op {
        Op::Flag {
            folder,
            validity,
            uids,
            flag,
            on,
        } => {
            select_unchanged(conn, folder, *validity).await?;
            let sign = if *on { '+' } else { '-' };
            conn.session
                .uid_store(
                    imap::uid_set(uids),
                    format!("{sign}FLAGS.SILENT ({})", imap_flag(flag)),
                )
                .await?
                .try_collect::<Vec<_>>()
                .await?;
        }
        Op::Move {
            folder,
            validity,
            uids,
            to_role,
        } => {
            let target = role_folder(to_role)?;
            select_unchanged(conn, folder, *validity).await?;
            imap::move_uids(conn, uids, &target)
                .await
                .map_err(to_imap_error)?;
        }
        Op::Expunge {
            folder,
            validity,
            uids,
        } => {
            select_unchanged(conn, folder, *validity).await?;
            imap::delete_uids(conn, uids).await.map_err(to_imap_error)?;
        }
        Op::Append { role, raw } => {
            let target = role_folder(role)?;
            let bytes = STANDARD
                .decode(raw)
                .map_err(|e| async_imap::error::Error::No(e.to_string()))?;
            // A retry after a lost connection must not upload it twice.
            conn.session.select(&target).await?;
            let id = raw_envelope(raw).and_then(|e| e.message_id);
            if let Some(id) = id {
                if !find_message(conn, &id).await?.is_empty() {
                    return Ok(());
                }
            }
            conn.session
                .append(&target, Some("(\\Seen)"), None, bytes)
                .await?;
        }
        Op::SaveDraft {
            message_id,
            raw,
            replaces,
        } => {
            let target = role_folder("drafts")?;
            let bytes = STANDARD
                .decode(raw)
                .map_err(|e| async_imap::error::Error::No(e.to_string()))?;
            conn.session.select(&target).await?;
            let mut uid = find_message(conn, message_id).await?.first().copied();
            if uid.is_none() {
                conn.session
                    .append(&target, Some("(\\Draft \\Seen)"), None, bytes)
                    .await?;
                conn.session.select(&target).await?;
                uid = find_message(conn, message_id).await?.first().copied();
            }
            state
                .with_db(|c| store::draft_uploaded(c, account.id, message_id, uid))
                .map_err(|e| log::warn!("updating the uploaded draft: {e:#}"))
                .ok();
            remove_drafts(conn, &target, replaces, role_folder("trash").ok()).await?;
        }
        Op::DiscardDraft { message_ids } => {
            let target = role_folder("drafts")?;
            remove_drafts(conn, &target, message_ids, role_folder("trash").ok()).await?;
        }
    }
    Ok(())
}

/// Fails if the server has renumbered the messages since `validity`.
async fn select_unchanged(
    conn: &mut Conn,
    folder: &str,
    validity: Option<i64>,
) -> Result<(), async_imap::error::Error> {
    let mailbox = conn.session.select(folder).await?;
    if validity.is_some() && validity != mailbox.uid_validity.map(i64::from) {
        return Err(async_imap::error::Error::No(format!(
            "the server renumbered the messages in {folder}, so nothing was changed. \
             Dismiss this and do it again."
        )));
    }
    Ok(())
}

async fn find_message(
    conn: &mut Conn,
    message_id: &str,
) -> Result<Vec<u32>, async_imap::error::Error> {
    if message_id
        .chars()
        .any(|c| c.is_control() || c == '"' || c == '\\')
    {
        return Ok(Vec::new());
    }
    let found = conn
        .session
        .uid_search(format!("HEADER Message-ID \"{message_id}\""))
        .await?;
    Ok(found.into_iter().collect())
}

async fn remove_drafts(
    conn: &mut Conn,
    drafts: &str,
    message_ids: &[String],
    trash: Option<String>,
) -> Result<(), async_imap::error::Error> {
    if message_ids.is_empty() {
        return Ok(());
    }
    conn.session.select(drafts).await?;
    for id in message_ids {
        let uids = find_message(conn, id).await?;
        if uids.is_empty() {
            continue;
        }
        match &trash {
            // Gmail may archive expunged messages instead of deleting them.
            Some(trash) if conn.is_gmail => imap::move_uids(conn, &uids, trash).await,
            _ => imap::delete_uids(conn, &uids).await,
        }
        .map_err(to_imap_error)?;
    }
    Ok(())
}

fn to_imap_error(e: anyhow::Error) -> async_imap::error::Error {
    match e.downcast::<async_imap::error::Error>() {
        Ok(e) => e,
        Err(other) => async_imap::error::Error::No(other.to_string()),
    }
}

pub async fn run_pending(state: &AppState, account: &Account, conn: &mut Conn) -> Result<bool> {
    let mut pending = state.with_db(|c| store::pending_ops(c, account.id))?;
    pending.retain(|op| op.due <= db::now());
    let ran = !pending.is_empty();
    for PendingOp {
        id,
        payload,
        attempts,
        ..
    } in pending
    {
        let Ok(op) = serde_json::from_str::<Op>(&payload) else {
            state.with_db(|c| store::finish_op(c, id))?;
            continue;
        };
        match apply(state, account, conn, &op).await {
            Ok(()) => state.with_db(|c| store::finish_op(c, id))?,
            Err(async_imap::error::Error::No(why)) | Err(async_imap::error::Error::Bad(why)) => {
                log::warn!("server refused a queued change: {why}");
                state.with_db(|c| match op {
                    // The next sync shows the flags the server has.
                    Op::Flag { .. } => store::finish_op(c, id),
                    _ => store::fail_op(c, id, &imap::refusal(&why), true),
                })?;
                state.emit(Event::MailChanged {
                    account_id: account.id,
                });
            }
            Err(e) => {
                let stuck = attempts + 1 >= MAX_ATTEMPTS;
                state.with_db(|c| store::fail_op(c, id, &e.to_string(), stuck))?;
                return Err(e.into());
            }
        }
    }
    Ok(ran)
}

#[cfg(test)]
mod tests {
    use super::super::fake_server::{Client, FakeServer};
    use super::*;
    use crate::db::now;

    #[test]
    fn ops_survive_serialisation() {
        let ops = [
            Op::Flag {
                folder: "INBOX".into(),
                validity: Some(3),
                uids: vec![1, 2],
                flag: "seen".into(),
                on: true,
            },
            Op::Move {
                folder: "INBOX".into(),
                validity: Some(3),
                uids: vec![7],
                to_role: "junk".into(),
            },
            Op::Expunge {
                folder: "Trash".into(),
                validity: None,
                uids: vec![9],
            },
            append_op("sent", b"Subject: x\r\n\r\nbody"),
            Op::SaveDraft {
                message_id: "b@x".into(),
                raw: String::new(),
                replaces: vec!["a@x".into()],
            },
            Op::DiscardDraft {
                message_ids: vec!["b@x".into()],
            },
        ];
        for op in ops {
            let json = serde_json::to_string(&op).unwrap();
            assert_eq!(serde_json::from_str::<Op>(&json).unwrap(), op);
        }
    }

    fn stuck_now(client: &Client) -> Vec<Stuck> {
        client.state.with_db(stuck).unwrap()
    }

    #[tokio::test]
    async fn refused_changes_wait_for_the_user() {
        let server = FakeServer::start().await;
        server.deliver("kept");
        let client = Client::new(&server);
        client.sync().await;

        server.contents().refuse = Some("UID MOVE");
        let id = client.list("inbox")[0].id;
        crate::actions::move_messages(&client.state, &[id], "archive").unwrap();
        assert!(client.subjects("inbox").is_empty());
        client
            .until("the message to come back", || {
                client.subjects("inbox") == ["kept"]
            })
            .await;
        assert_eq!(
            stuck_now(&client)[0].what,
            "Moving a message from INBOX to archive"
        );

        server.contents().refuse = None;
        let failed = stuck_now(&client)[0].id;
        let account = client
            .state
            .with_db(|c| store::retry_op(c, failed))
            .unwrap();
        assert_eq!(account, Some(client.account.id));
        client.state.poke(client.account.id);
        client
            .until("the move", || client.subjects("archive") == ["kept"])
            .await;
        assert!(stuck_now(&client).is_empty());
    }

    #[tokio::test]
    async fn a_sent_copy_survives_lost_connections() {
        let server = FakeServer::start().await;
        let client = Client::new(&server);
        client.sync().await;

        server.contents().hang_up_on = Some("APPEND");
        let copy = append_op("sent", b"Message-ID: <copy@x>\r\nSubject: hi\r\n\r\nbody");
        enqueue(&client.state, client.account.id, &copy).unwrap();
        client
            .until("every attempt", || {
                client.state.poke(client.account.id);
                !stuck_now(&client).is_empty()
            })
            .await;
        let failed = stuck_now(&client);
        assert_eq!(failed[0].what, "Saving “hi” in sent");
        assert_eq!(server.contents().count("APPEND"), MAX_ATTEMPTS as usize);

        server.contents().hang_up_on = None;
        for _ in 0..2 {
            client
                .state
                .with_db(|c| {
                    store::push_op(c, client.account.id, &serde_json::to_string(&copy)?, 0)
                })
                .unwrap();
        }
        client.state.poke(client.account.id);
        client
            .until("the copy", || client.subjects("sent") == ["hi"])
            .await;
        assert_eq!(server.contents().mailbox("Sent").messages.len(), 1);
    }

    #[tokio::test]
    async fn renumbered_messages_are_left_alone() {
        let server = FakeServer::start().await;
        for subject in ["first", "second", "third"] {
            server.contents().mailbox("Trash").deliver(subject, now());
        }
        let client = Client::new(&server);
        client.sync().await;
        let first = client
            .list("trash")
            .into_iter()
            .find(|m| m.subject == "first")
            .unwrap();

        server.contents().mailbox("Trash").renumber();
        crate::actions::move_messages(&client.state, &[first.id], "trash").unwrap();
        client
            .until("the refusal", || !stuck_now(&client).is_empty())
            .await;
        client.until_idle().await;
        assert_eq!(server.contents().mailbox("Trash").messages.len(), 3);
        assert_eq!(client.list("trash").len(), 3);
        assert!(stuck_now(&client)[0].error.contains("renumbered"));
    }
}
