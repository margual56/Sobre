use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};

use super::imap::{self, Conn};
use crate::{
    db::store::{self, Account},
    state::AppState,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Flag {
        folder: String,
        uids: Vec<u32>,
        flag: String,
        on: bool,
    },
    Move {
        folder: String,
        uids: Vec<u32>,
        to_role: String,
    },
    Expunge {
        folder: String,
        uids: Vec<u32>,
    },
    Append {
        role: String,
        raw: String,
    },
    /// Upload a draft, then remove the older versions named in `replaces`.
    SaveDraft {
        message_id: String,
        raw: String,
        replaces: Vec<String>,
    },
    DiscardDraft {
        message_ids: Vec<String>,
    },
}

pub fn enqueue(state: &AppState, account_id: i64, op: &Op) -> Result<()> {
    state.with_db(|conn| store::push_op(conn, account_id, &serde_json::to_string(op)?))?;
    state.poke(account_id);
    Ok(())
}

pub fn append_op(role: &str, raw: &[u8]) -> Op {
    Op::Append {
        role: role.into(),
        raw: STANDARD.encode(raw),
    }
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
            uids,
            flag,
            on,
        } => {
            conn.session.select(folder).await?;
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
            uids,
            to_role,
        } => {
            let target = role_folder(to_role)?;
            conn.session.select(folder).await?;
            imap::move_uids(conn, uids, &target)
                .await
                .map_err(to_imap_error)?;
        }
        Op::Expunge { folder, uids } => {
            conn.session.select(folder).await?;
            imap::delete_uids(conn, uids).await.map_err(to_imap_error)?;
        }
        Op::Append { role, raw } => {
            let target = role_folder(role)?;
            let bytes = STANDARD
                .decode(raw)
                .map_err(|e| async_imap::error::Error::No(e.to_string()))?;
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
            // A retry after a lost connection must not upload it twice.
            conn.session.select(&target).await?;
            if find_message(conn, message_id).await?.is_empty() {
                conn.session
                    .append(&target, Some("(\\Draft \\Seen)"), None, bytes)
                    .await?;
            }
            // The next sync downloads the uploaded copy.
            state
                .with_db(|c| {
                    let rows =
                        store::find_by_message_id(c, account.id, Some("drafts"), message_id)?;
                    let local: Vec<i64> = rows
                        .into_iter()
                        .filter(|(_, uid)| *uid >= store::LOCAL_UID)
                        .map(|(id, _)| id)
                        .collect();
                    store::delete_messages(c, &local)
                })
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

/// Find messages by Message-ID in the selected folder.
async fn find_message(
    conn: &mut Conn,
    message_id: &str,
) -> Result<Vec<u32>, async_imap::error::Error> {
    // The id goes into a quoted string.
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
    let pending = state.with_db(|c| store::pending_ops(c, account.id))?;
    let ran = !pending.is_empty();
    for (id, payload, attempts) in pending {
        let Ok(op) = serde_json::from_str::<Op>(&payload) else {
            state.with_db(|c| store::finish_op(c, id))?;
            continue;
        };
        match apply(state, account, conn, &op).await {
            Ok(()) => state.with_db(|c| store::finish_op(c, id))?,
            Err(async_imap::error::Error::No(why)) | Err(async_imap::error::Error::Bad(why)) => {
                log::warn!("server refused a queued change: {why}");
                state.with_db(|c| store::finish_op(c, id))?;
            }
            Err(e) => {
                state.with_db(|c| {
                    if attempts >= 5 {
                        store::finish_op(c, id)
                    } else {
                        store::fail_op(c, id, &e.to_string())
                    }
                })?;
                return Err(e.into());
            }
        }
    }
    Ok(ran)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ops_survive_serialisation() {
        let ops = [
            Op::Flag {
                folder: "INBOX".into(),
                uids: vec![1, 2],
                flag: "seen".into(),
                on: true,
            },
            Op::Move {
                folder: "INBOX".into(),
                uids: vec![7],
                to_role: "junk".into(),
            },
            Op::Expunge {
                folder: "Trash".into(),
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
}
