use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::{
    db::{
        self,
        store::{self, MessageRow},
        undo,
    },
    mail::{
        drafts,
        ops::{self, Op},
    },
    state::{AppState, Event},
    trust::blocklist,
};

#[derive(Default)]
struct Group {
    validity: Option<i64>,
    rows: Vec<MessageRow>,
}

fn grouped(state: &AppState, ids: &[i64]) -> Result<BTreeMap<(i64, String), Group>> {
    let mut groups: BTreeMap<(i64, String), Group> = BTreeMap::new();
    state.with_db(|c| {
        for id in ids {
            if let Some(row) = store::message(c, *id)? {
                if let Some(folder) = store::folder(c, row.folder_id)? {
                    let group = groups.entry((row.account_id, folder.name)).or_default();
                    group.validity = folder.uidvalidity;
                    group.rows.push(row);
                }
            }
        }
        Ok(())
    })?;
    Ok(groups)
}

fn changed(state: &AppState, accounts: impl IntoIterator<Item = i64>) {
    let mut seen = Vec::new();
    for account_id in accounts {
        if !seen.contains(&account_id) {
            seen.push(account_id);
            state.emit(Event::MailChanged { account_id });
        }
    }
}

pub fn set_flag(state: &AppState, ids: &[i64], flag: &str, on: bool) -> Result<()> {
    if !matches!(flag, "seen" | "flagged" | "answered") {
        bail!("unknown flag {flag}");
    }
    let groups = grouped(state, ids)?;
    for ((account_id, folder), Group { validity, rows }) in &groups {
        state.with_db(|c| {
            for r in rows {
                let (seen, flagged, answered) = match flag {
                    "seen" => (on, r.flagged, r.answered),
                    "flagged" => (r.seen, on, r.answered),
                    _ => (r.seen, r.flagged, on),
                };
                store::set_flags(c, r.folder_id, r.uid, seen, flagged, answered)?;
            }
            Ok(())
        })?;
        let uids: Vec<u32> = rows
            .iter()
            .filter(|r| !r.is_local())
            .map(|r| r.uid)
            .collect();
        if uids.is_empty() {
            continue;
        }
        ops::enqueue(
            state,
            *account_id,
            &Op::Flag {
                folder: folder.clone(),
                validity: *validity,
                uids,
                flag: flag.into(),
                on,
            },
        )?;
    }
    changed(state, groups.keys().map(|(a, _)| *a));
    Ok(())
}

pub fn move_messages(state: &AppState, ids: &[i64], role: &str) -> Result<()> {
    let changes = queue_move(state, ids, role, 0)?;
    poke_for(state, &changes);
    Ok(())
}

const UNDO_SECONDS: i64 = if cfg!(test) { 2 } else { 10 };

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    id: i64,
    account_id: i64,
}

fn poke_for(state: &AppState, changes: &[Change]) {
    let accounts: BTreeSet<i64> = changes.iter().map(|c| c.account_id).collect();
    for account_id in accounts {
        state.poke(account_id);
    }
}

/// Returns what `undo_move` needs.
pub fn move_undoable(state: &Arc<AppState>, ids: &[i64], role: &str) -> Result<Vec<Change>> {
    state.with_db(|c| undo::remember(c, ids))?;
    let changes = queue_move(state, ids, role, db::now() + UNDO_SECONDS)?;
    let turn = state.undo_turn.fetch_add(1, Ordering::Relaxed) + 1;
    let (state, made) = (state.clone(), changes.clone());
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(UNDO_SECONDS as u64)).await;
        if state.undo_turn.load(Ordering::Relaxed) == turn {
            state.with_db(undo::forget).ok();
        }
        poke_for(&state, &made);
    });
    Ok(changes)
}

pub fn undo_move(state: &AppState, changes: &[Change]) -> Result<()> {
    state.with_db(|c| {
        let tx = c.unchecked_transaction()?;
        for change in changes {
            if !store::cancel_op(c, change.id)? {
                bail!("it is too late to undo this");
            }
        }
        undo::restore(c)?;
        tx.commit()?;
        Ok(())
    })?;
    // Fetches what could not be restored.
    poke_for(state, changes);
    changed(state, changes.iter().map(|c| c.account_id));
    Ok(())
}

fn queue_move(state: &AppState, ids: &[i64], role: &str, due: i64) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    if !matches!(role, "trash" | "junk" | "archive" | "inbox") {
        bail!("cannot move to {role}");
    }
    let groups = grouped(state, ids)?;
    let rows = groups.values().flat_map(|g| &g.rows);
    for row in rows.filter(|r| r.is_local()) {
        if role != "trash" {
            bail!("this draft has not been uploaded yet");
        }
        if let Some(message_id) = state
            .with_db(|c| store::message_extra(c, row.id))?
            .and_then(|e| e.message_id)
        {
            drafts::discard(state, row.account_id, &message_id)?;
        }
    }
    for ((account_id, folder), Group { validity, rows }) in &groups {
        let rows: Vec<&MessageRow> = rows.iter().filter(|r| !r.is_local()).collect();
        if rows.is_empty() {
            continue;
        }
        let has_target = state
            .with_db(|c| store::folder_by_role(c, *account_id, role))?
            .is_some();
        let source_role = rows[0].folder_role.as_str();
        let uids: Vec<u32> = rows.iter().map(|r| r.uid).collect();
        let op = if source_role == role && role == "trash" {
            Op::Expunge {
                folder: folder.clone(),
                validity: *validity,
                uids,
            }
        } else if source_role == role {
            continue;
        } else if !has_target {
            bail!("this account has no {role} folder");
        } else {
            Op::Move {
                folder: folder.clone(),
                validity: *validity,
                uids,
                to_role: role.into(),
            }
        };
        let local: Vec<i64> = rows.iter().map(|r| r.id).collect();
        changes.push(state.with_db(|c| {
            let tx = c.unchecked_transaction()?;
            store::delete_messages(c, &local)?;
            let id = store::push_op(c, *account_id, &serde_json::to_string(&op)?, due)?;
            tx.commit()?;
            Ok(Change {
                id,
                account_id: *account_id,
            })
        })?);
    }
    changed(state, groups.keys().map(|(a, _)| *a));
    Ok(changes)
}

pub fn block_sender(state: &AppState, pattern: &str) -> Result<String> {
    let Some(pattern) = blocklist::normalize(pattern) else {
        bail!("not an address or domain")
    };
    let own = state.with_db(|c| {
        Ok(store::accounts(c)?
            .into_iter()
            .map(|a| a.email)
            .collect::<Vec<_>>())
    })?;
    if own
        .iter()
        .any(|email| blocklist::is_blocked(&[pattern.as_str()], email))
    {
        bail!("that would block your own address");
    }
    let ids = state.with_db(|c| {
        store::block(c, &pattern)?;
        let mut stmt = c.prepare(
            "SELECT m.id, m.from_addr FROM messages m JOIN folders f ON f.id = m.folder_id WHERE f.role = 'inbox'",
        )?;
        let rows: Vec<(i64, String)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows.into_iter().filter(|(_, addr)| blocklist::is_blocked(&[pattern.as_str()], addr)).map(|(id, _)| id).collect::<Vec<_>>())
    })?;
    // Without a Junk folder the mail stays where it is.
    move_messages(state, &ids, "junk").ok();
    Ok(pattern)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::fake_server::{Client, FakeServer};

    #[tokio::test]
    async fn a_move_can_be_undone_until_it_is_sent() {
        let server = FakeServer::start().await;
        server.deliver("first");
        server.deliver("second");
        let client = Client::new(&server);
        client.sync().await;
        let before = client.list("inbox");
        let ids: Vec<i64> = before.iter().map(|m| m.id).collect();

        let changes = move_undoable(&client.state, &ids, "trash").unwrap();
        assert!(client.list("inbox").is_empty());
        client.state.poke(client.account.id);
        client.until_idle().await;
        assert!(client.list("inbox").is_empty());
        undo_move(&client.state, &changes).unwrap();
        let after = client.list("inbox");
        assert_eq!(after.iter().map(|m| m.id).collect::<Vec<_>>(), ids);
        assert_eq!(after[0].preview, before[0].preview);
        let body = client.state.with_db(|c| store::body(c, ids[0])).unwrap();
        assert!(body.is_some());
        let found = client
            .state
            .with_db(|c| {
                let query = store::ListQuery {
                    search: Some("second".into()),
                    ..Default::default()
                };
                store::list_messages(c, &query)
            })
            .unwrap();
        assert_eq!(found.len(), 1);

        let changes = move_undoable(&client.state, &ids[..1], "trash").unwrap();
        client
            .until("the move", || client.subjects("trash") == ["second"])
            .await;
        assert!(undo_move(&client.state, &changes).is_err());
        assert_eq!(server.contents().count("UID MOVE"), 1);
        assert_eq!(client.subjects("inbox"), ["first"]);
    }

    #[tokio::test]
    async fn undoing_works_when_new_mail_took_the_place() {
        let server = FakeServer::start().await;
        server.deliver("moved");
        let client = Client::new(&server);
        client.sync().await;
        let id = client.list("inbox")[0].id;
        let changes = move_undoable(&client.state, &[id], "archive").unwrap();
        server.deliver("new");
        client
            .until("new mail", || client.subjects("inbox") == ["new"])
            .await;
        assert_eq!(client.list("inbox")[0].id, id);
        undo_move(&client.state, &changes).unwrap();
        client
            .until("both", || client.subjects("inbox").len() == 2)
            .await;
    }
}
