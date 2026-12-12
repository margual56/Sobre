use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

use super::key;

/// Long reference lists only repeat ancestors that are already linked.
const MAX_REFERENCES: usize = 50;

/// Message-IDs in a header value, without the angle brackets.
pub fn ids(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | ','))
        .filter(|id| id.contains('@'))
}

/// A random number that JavaScript can hold exactly.
fn new_thread() -> i64 {
    i64::from_be_bytes(key::random_bytes::<8>()) & ((1 << 52) - 1)
}

/// Find the conversation of a message from its Message-ID, In-Reply-To and
/// References headers. Conversations that turn out to be the same are merged.
pub fn assign(
    conn: &Connection,
    account_id: i64,
    message_id: Option<&str>,
    in_reply_to: Option<&str>,
    references: Option<&str>,
) -> Result<i64> {
    let references: Vec<&str> = references.map(|r| ids(r).collect()).unwrap_or_default();
    let recent = references.len().saturating_sub(MAX_REFERENCES);
    let mut linked: Vec<&str> = message_id
        .into_iter()
        .chain(in_reply_to)
        .flat_map(ids)
        .chain(references[recent..].iter().copied())
        .collect();
    linked.sort_unstable();
    linked.dedup();

    let mut find = conn
        .prepare_cached("SELECT thread FROM threads WHERE account_id = ?1 AND message_id = ?2")?;
    let mut thread = None;
    for id in &linked {
        let found: Option<i64> = find
            .query_row(params![account_id, id], |r| r.get(0))
            .optional()?;
        match (thread, found) {
            (None, Some(_)) => thread = found,
            (Some(keep), Some(other)) if keep != other => {
                conn.execute(
                    "UPDATE threads SET thread = ?1 WHERE thread = ?2",
                    [keep, other],
                )?;
                conn.execute(
                    "UPDATE messages SET thread = ?1 WHERE thread = ?2",
                    [keep, other],
                )?;
            }
            _ => {}
        }
    }
    let thread = thread.unwrap_or_else(new_thread);
    let mut add = conn.prepare_cached(
        "INSERT OR IGNORE INTO threads (account_id, message_id, thread) VALUES (?1, ?2, ?3)",
    )?;
    for id in &linked {
        add.execute(params![account_id, id, thread])?;
    }
    Ok(thread)
}

/// Sort messages stored by older versions into conversations.
pub fn assign_missing(conn: &Connection) -> Result<()> {
    type Links = (i64, i64, Option<String>, Option<String>, Option<String>);
    let todo: Vec<Links> = conn
        .prepare(
            "SELECT id, account_id, message_id, in_reply_to, refs FROM messages
             WHERE thread IS NULL ORDER BY date",
        )?
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if todo.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    for (id, account, message_id, in_reply_to, references) in todo {
        let thread = assign(
            conn,
            account,
            message_id.as_deref(),
            in_reply_to.as_deref(),
            references.as_deref(),
        )?;
        conn.execute(
            "UPDATE messages SET thread = ?2 WHERE id = ?1",
            [id, thread],
        )?;
    }
    tx.commit()?;
    Ok(())
}
