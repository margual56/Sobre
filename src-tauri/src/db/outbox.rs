use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;

use super::now;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Waiting,
    Sending,
    Failed,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Stage::Waiting => "waiting",
            Stage::Sending => "sending",
            Stage::Failed => "failed",
        }
    }
}

/// Mail on its way out, as the window shows it.
#[derive(Debug, Serialize)]
pub struct Outgoing {
    pub id: i64,
    pub account: String,
    pub subject: String,
    pub stage: Stage,
    pub attempts: i64,
    pub error: String,
}

pub struct Letter {
    pub id: i64,
    pub account_id: i64,
    pub draft: String,
    pub recipients: Vec<String>,
    pub raw: Vec<u8>,
    pub attempts: i64,
}

pub fn add(
    conn: &Connection,
    account_id: i64,
    subject: &str,
    draft: &str,
    recipients: &[String],
    raw: &[u8],
    due: i64,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO outbox (account_id, subject, draft, recipients, raw, due, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            account_id,
            subject,
            draft,
            serde_json::to_string(recipients)?,
            raw,
            due,
            now()
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn list(conn: &Connection) -> Result<Vec<Outgoing>> {
    let mut stmt = conn.prepare(
        "SELECT o.id, a.email, o.subject, o.stage, o.attempts, o.error
         FROM outbox o JOIN accounts a ON a.id = o.account_id ORDER BY o.id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Outgoing {
                id: r.get(0)?,
                account: r.get(1)?,
                subject: r.get(2)?,
                stage: match r.get_ref(3)?.as_str()? {
                    "waiting" => Stage::Waiting,
                    "sending" => Stage::Sending,
                    _ => Stage::Failed,
                },
                attempts: r.get(4)?,
                error: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn letter(r: &Row) -> rusqlite::Result<Letter> {
    let recipients: String = r.get(3)?;
    Ok(Letter {
        id: r.get(0)?,
        account_id: r.get(1)?,
        draft: r.get(2)?,
        recipients: serde_json::from_str(&recipients).unwrap_or_default(),
        raw: r.get(4)?,
        attempts: r.get(5)?,
    })
}

const LETTER: &str = "id, account_id, draft, recipients, raw, attempts";

/// Nothing is being sent when this is called, so these never finished.
pub fn fail_interrupted(conn: &Connection) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE outbox SET stage = 'failed',
                error = 'Sobre stopped while sending this, so it may have arrived.'
         WHERE stage = 'sending'",
        [],
    )? > 0)
}

/// Takes the next letter whose time has come and marks it as being sent.
pub fn take_due(conn: &Connection) -> Result<Option<Letter>> {
    Ok(conn
        .query_row(
            &format!(
                "UPDATE outbox SET stage = 'sending' WHERE id = (
                     SELECT id FROM outbox WHERE stage = 'waiting' AND due <= ?1 ORDER BY id LIMIT 1)
                 RETURNING {LETTER}"
            ),
            [now()],
            letter,
        )
        .optional()?)
}

pub fn next_due(conn: &Connection) -> Result<Option<i64>> {
    Ok(conn.query_row(
        "SELECT min(due) FROM outbox WHERE stage = 'waiting'",
        [],
        |r| r.get(0),
    )?)
}

pub fn any_failed(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM outbox WHERE stage = 'failed')",
        [],
        |r| r.get(0),
    )?)
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<Letter>> {
    Ok(conn
        .query_row(
            &format!("SELECT {LETTER} FROM outbox WHERE id = ?1"),
            [id],
            letter,
        )
        .optional()?)
}

/// Returns whether it was removed; it is not while it is being sent.
pub fn withdraw(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM outbox WHERE id = ?1 AND stage != 'sending'",
        [id],
    )? > 0)
}

pub fn remove(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM outbox WHERE id = ?1", [id])?;
    Ok(())
}

pub fn set_back(conn: &Connection, id: i64, stage: Stage, error: &str, due: i64) -> Result<()> {
    conn.execute(
        "UPDATE outbox SET stage = ?2, error = ?3, due = ?4, attempts = attempts + 1
         WHERE id = ?1",
        params![id, stage.name(), error, due],
    )?;
    Ok(())
}

pub fn send_now(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "UPDATE outbox SET stage = 'waiting', due = 0 WHERE id = ?1 AND stage != 'sending'",
        [id],
    )?;
    Ok(())
}

/// Stops waiting after earlier attempts, because the network is back.
pub fn retry_waiting(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE outbox SET due = 0 WHERE stage = 'waiting' AND attempts > 0",
        [],
    )?;
    Ok(())
}

/// Sends what could still be undone without waiting any longer.
pub fn hurry(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE outbox SET due = 0 WHERE stage = 'waiting' AND attempts = 0",
        [],
    )?;
    Ok(())
}

pub fn has_untried(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM outbox
                        WHERE stage = 'sending' OR (stage = 'waiting' AND attempts = 0))",
        [],
        |r| r.get(0),
    )?)
}
