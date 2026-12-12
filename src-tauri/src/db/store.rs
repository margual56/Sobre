use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use super::{now, threads};
use crate::mail::parse::{Contact, Envelope, Summary};

// Drafts not uploaded yet count up from here, clear of real UIDs.
const LOCAL_UID: u32 = 0xF000_0000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: i64,
    pub email: String,
    pub display_name: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_starttls: bool,
    pub username: String,
    pub auth_kind: String,
    pub oauth_provider: Option<String>,
    #[serde(default)]
    pub signature: String,
}

#[cfg(test)]
impl Account {
    pub fn sample(email: &str) -> Self {
        Self {
            id: 1,
            email: email.into(),
            display_name: "Ana".into(),
            imap_host: "imap.example.org".into(),
            imap_port: 993,
            smtp_host: "smtp.example.org".into(),
            smtp_port: 465,
            smtp_starttls: false,
            username: email.into(),
            auth_kind: "password".into(),
            oauth_provider: None,
            signature: String::new(),
        }
    }
}

const ACCOUNT_COLS: &str = "id, email, display_name, imap_host, imap_port, smtp_host, smtp_port, \
                            smtp_starttls, username, auth_kind, oauth_provider, signature";

fn account_row(r: &Row) -> rusqlite::Result<Account> {
    Ok(Account {
        id: r.get(0)?,
        email: r.get(1)?,
        display_name: r.get(2)?,
        imap_host: r.get(3)?,
        imap_port: r.get(4)?,
        smtp_host: r.get(5)?,
        smtp_port: r.get(6)?,
        smtp_starttls: r.get(7)?,
        username: r.get(8)?,
        auth_kind: r.get(9)?,
        oauth_provider: r.get(10)?,
        signature: r.get(11)?,
    })
}

pub fn accounts(conn: &Connection) -> Result<Vec<Account>> {
    let mut stmt = conn.prepare(&format!("SELECT {ACCOUNT_COLS} FROM accounts ORDER BY id"))?;
    let rows = stmt
        .query_map([], account_row)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub fn account(conn: &Connection, id: i64) -> Result<Option<Account>> {
    Ok(conn
        .query_row(
            &format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE id = ?1"),
            [id],
            account_row,
        )
        .optional()?)
}

pub fn insert_account(conn: &Connection, a: &Account) -> Result<i64> {
    conn.execute(
        "INSERT INTO accounts (email, display_name, imap_host, imap_port, smtp_host, smtp_port,
                               smtp_starttls, username, auth_kind, oauth_provider, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            a.email,
            a.display_name,
            a.imap_host,
            a.imap_port,
            a.smtp_host,
            a.smtp_port,
            a.smtp_starttls,
            a.username,
            a.auth_kind,
            a.oauth_provider,
            now()
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn set_signature(conn: &Connection, account_id: i64, signature: &str) -> Result<()> {
    conn.execute(
        "UPDATE accounts SET signature = ?2 WHERE id = ?1",
        params![account_id, signature],
    )?;
    Ok(())
}

pub fn delete_account(conn: &Connection, id: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM messages_fts WHERE rowid IN (SELECT id FROM messages WHERE account_id = ?1)",
        [id],
    )?;
    conn.execute("DELETE FROM accounts WHERE id = ?1", [id])?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct Folder {
    pub id: i64,
    pub account_id: i64,
    pub name: String,
    pub role: String,
    pub uidvalidity: Option<i64>,
}

fn folder_row(r: &Row) -> rusqlite::Result<Folder> {
    Ok(Folder {
        id: r.get(0)?,
        account_id: r.get(1)?,
        name: r.get(2)?,
        role: r.get(3)?,
        uidvalidity: r.get(4)?,
    })
}

pub fn folders(conn: &Connection, account_id: Option<i64>) -> Result<Vec<Folder>> {
    let mut stmt = conn.prepare(
        "SELECT id, account_id, name, role, uidvalidity FROM folders
         WHERE ?1 IS NULL OR account_id = ?1
         ORDER BY account_id,
                  CASE role WHEN 'inbox' THEN 0 WHEN 'sent' THEN 1 WHEN 'drafts' THEN 2
                            WHEN 'archive' THEN 3 WHEN 'junk' THEN 4 WHEN 'trash' THEN 5 ELSE 6 END,
                  name COLLATE NOCASE",
    )?;
    let rows = stmt
        .query_map([account_id], folder_row)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub fn folder(conn: &Connection, id: i64) -> Result<Option<Folder>> {
    Ok(conn
        .query_row(
            "SELECT id, account_id, name, role, uidvalidity FROM folders WHERE id = ?1",
            [id],
            folder_row,
        )
        .optional()?)
}

pub fn folder_by_role(conn: &Connection, account_id: i64, role: &str) -> Result<Option<Folder>> {
    Ok(conn
        .query_row(
            "SELECT id, account_id, name, role, uidvalidity FROM folders
             WHERE account_id = ?1 AND role = ?2 ORDER BY id LIMIT 1",
            params![account_id, role],
            folder_row,
        )
        .optional()?)
}

pub fn sync_folders(conn: &Connection, account_id: i64, server: &[(String, String)]) -> Result<()> {
    for (name, role) in server {
        conn.execute(
            "INSERT INTO folders (account_id, name, role) VALUES (?1, ?2, ?3)
             ON CONFLICT (account_id, name) DO UPDATE SET role = excluded.role",
            params![account_id, name, role],
        )?;
    }
    let names: Vec<&str> = server.iter().map(|(n, _)| n.as_str()).collect();
    for f in folders(conn, Some(account_id))? {
        if !names.contains(&f.name.as_str()) {
            clear_folder(conn, f.id)?;
            conn.execute("DELETE FROM folders WHERE id = ?1", [f.id])?;
        }
    }
    Ok(())
}

pub fn clear_folder(conn: &Connection, folder_id: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM messages_fts WHERE rowid IN (SELECT id FROM messages WHERE folder_id = ?1)",
        [folder_id],
    )?;
    conn.execute("DELETE FROM messages WHERE folder_id = ?1", [folder_id])?;
    Ok(())
}

pub fn clear_downloaded(conn: &Connection, folder_id: i64) -> Result<()> {
    let ids: Vec<i64> = downloaded(conn, folder_id)?.iter().map(|m| m.id).collect();
    delete_messages(conn, &ids)
}

pub fn next_local_uid(conn: &Connection, folder_id: i64) -> Result<u32> {
    Ok(conn.query_row(
        "SELECT max(coalesce(max(uid) + 1, 0), ?2) FROM messages WHERE folder_id = ?1",
        params![folder_id, LOCAL_UID],
        |r| r.get(0),
    )?)
}

pub fn find_by_message_id(
    conn: &Connection,
    account_id: i64,
    role: Option<&str>,
    message_id: &str,
) -> Result<Vec<(i64, u32)>> {
    let mut stmt = conn.prepare(
        "SELECT m.id, m.uid FROM visible_messages m JOIN folders f ON f.id = m.folder_id
         WHERE m.account_id = ?1 AND m.message_id = ?3 AND (?2 IS NULL OR f.role = ?2)
         ORDER BY m.id",
    )?;
    let rows = stmt
        .query_map(params![account_id, role, message_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

// Before the folder's first sync a known UID would hide older drafts from it.
pub fn draft_uploaded(
    conn: &Connection,
    account_id: i64,
    message_id: &str,
    uid: Option<u32>,
) -> Result<()> {
    for (id, local_uid) in find_by_message_id(conn, account_id, Some("drafts"), message_id)? {
        if local_uid < LOCAL_UID {
            continue;
        }
        let renumbered = conn.execute(
            "UPDATE OR IGNORE messages SET uid = ?2 WHERE id = ?1 AND ?2 IS NOT NULL
               AND EXISTS (SELECT 1 FROM folders f WHERE f.id = folder_id
                           AND f.uidvalidity IS NOT NULL)",
            params![id, uid],
        )?;
        if renumbered == 0 {
            delete_messages(conn, &[id])?;
        }
    }
    Ok(())
}

pub fn set_uidvalidity(conn: &Connection, folder_id: i64, value: i64) -> Result<()> {
    conn.execute(
        "UPDATE folders SET uidvalidity = ?2 WHERE id = ?1",
        params![folder_id, value],
    )?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageRow {
    pub id: i64,
    pub account_id: i64,
    pub folder_id: i64,
    pub folder_role: String,
    pub uid: u32,
    pub subject: String,
    pub from_name: String,
    pub from_addr: String,
    pub date: i64,
    pub seen: bool,
    pub flagged: bool,
    pub answered: bool,
    pub has_attachments: bool,
    pub preview: String,
    pub auth_verdict: Option<String>,
    pub thread: i64,
    pub thread_count: i64,
    pub thread_unread: i64,
}

impl MessageRow {
    pub fn is_local(&self) -> bool {
        self.uid >= LOCAL_UID
    }
}

const ROW_COLS: &str = "m.id, m.account_id, m.folder_id, f.role, m.uid, m.subject, m.from_name, \
                        m.from_addr, m.date, m.seen, m.flagged, m.answered, m.has_attachments, \
                        m.preview, m.auth_verdict, coalesce(m.thread, -m.id)";

const THREAD_COUNTS: &str =
    "(SELECT count(DISTINCT coalesce(t.message_id, t.id)) FROM visible_messages t \
                         JOIN folders tf ON tf.id = t.folder_id WHERE t.thread = m.thread \
                         AND (tf.role NOT IN ('junk', 'trash', 'drafts') OR tf.id = m.folder_id)), \
                        (SELECT count(*) FROM visible_messages t WHERE t.thread = m.thread \
                         AND t.folder_id = m.folder_id AND t.seen = 0)";

fn message_row(r: &Row) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        id: r.get(0)?,
        account_id: r.get(1)?,
        folder_id: r.get(2)?,
        folder_role: r.get(3)?,
        uid: r.get(4)?,
        subject: r.get(5)?,
        from_name: r.get(6)?,
        from_addr: r.get(7)?,
        date: r.get(8)?,
        seen: r.get(9)?,
        flagged: r.get(10)?,
        answered: r.get(11)?,
        has_attachments: r.get(12)?,
        preview: r.get(13)?,
        auth_verdict: r.get(14)?,
        thread: r.get(15)?,
        thread_count: r.get(16)?,
        thread_unread: r.get(17)?,
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    pub account_id: Option<i64>,
    pub folder_id: Option<i64>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub search: Option<String>,
    /// Matches the server found in text that is not downloaded.
    #[serde(default)]
    pub found: Vec<i64>,
    #[serde(default)]
    pub conversations: bool,
    #[serde(default)]
    pub offset: u32,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Older mail is only looked at when searching.
pub const RECENT_SECONDS: i64 = 61 * 86_400;

pub fn recent_since() -> i64 {
    super::now() - RECENT_SECONDS
}

pub fn search_terms(text: &str) -> Vec<&str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '@' && c != '.' && c != '-' && c != '_')
        .filter(|t| !t.is_empty())
        .collect()
}

pub fn fts_query(text: &str) -> Option<String> {
    let terms: Vec<String> = search_terms(text)
        .iter()
        .map(|t| format!("\"{t}\"*"))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" AND "))
}

pub fn list_messages(conn: &Connection, q: &ListQuery) -> Result<Vec<MessageRow>> {
    let role = q.role.clone().unwrap_or_else(|| "inbox".into());
    let limit = q.limit.unwrap_or(200);
    let fts = q.search.as_deref().and_then(fts_query);
    let sql = format!(
        "SELECT {ROW_COLS}, {THREAD_COUNTS} FROM visible_messages m JOIN folders f ON f.id = m.folder_id
         WHERE (?1 IS NULL OR m.account_id = ?1)
           AND (CASE WHEN ?2 IS NOT NULL THEN m.folder_id = ?2
                     WHEN ?5 IS NOT NULL THEN f.role NOT IN ('junk', 'trash')
                     ELSE f.role = ?3 END)
           AND (CASE WHEN ?5 IS NULL THEN f.role = 'drafts' OR m.received >= ?8
                     ELSE m.id IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?5)
                          OR m.id IN (SELECT value FROM json_each(?9)) END)
           AND (?7 = 0 OR ?5 IS NOT NULL OR f.role = 'drafts' OR m.thread IS NULL OR NOT EXISTS (
                SELECT 1 FROM visible_messages newer WHERE newer.thread = m.thread
                   AND newer.folder_id = m.folder_id AND newer.received >= ?8
                   AND (newer.date, newer.id) > (m.date, m.id)))
         ORDER BY m.date DESC, m.id DESC LIMIT ?4 OFFSET ?6"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(
            params![
                q.account_id,
                q.folder_id,
                role,
                limit,
                fts,
                q.offset,
                q.conversations,
                recent_since(),
                serde_json::to_string(&q.found)?
            ],
            message_row,
        )?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub fn message(conn: &Connection, id: i64) -> Result<Option<MessageRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {ROW_COLS}, 1, 0 FROM visible_messages m JOIN folders f ON f.id = m.folder_id WHERE m.id = ?1"),
            [id],
            message_row,
        )
        .optional()?)
}

pub fn conversation(conn: &Connection, id: i64) -> Result<Vec<MessageRow>> {
    let Some(opened) = message(conn, id)? else {
        return Ok(Vec::new());
    };
    let sql = format!(
        "SELECT {ROW_COLS}, 1, 0, coalesce(m.message_id, m.id) FROM visible_messages m
         JOIN folders f ON f.id = m.folder_id
         WHERE m.id = ?1 OR (m.thread = ?2
           AND (f.role NOT IN ('junk', 'trash', 'drafts') OR m.folder_id = ?3))
         ORDER BY m.id = ?1 DESC, m.folder_id = ?3 DESC, m.id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<(MessageRow, rusqlite::types::Value)> = stmt
        .query_map(params![id, opened.thread, opened.folder_id], |r| {
            Ok((message_row(r)?, r.get(18)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut out: Vec<(MessageRow, rusqlite::types::Value)> = Vec::new();
    for (row, key) in rows {
        if !out.iter().any(|(_, k)| *k == key) {
            out.push((row, key));
        }
    }
    out.sort_by_key(|(row, _)| (row.date, row.id));
    Ok(out.into_iter().map(|(row, _)| row).collect())
}

pub fn conversations_in_folder(conn: &Connection, ids: &[i64]) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT o.id FROM visible_messages m JOIN folders f ON f.id = m.folder_id JOIN visible_messages o
            ON o.id = m.id
            OR (o.thread = m.thread AND o.folder_id = m.folder_id AND f.role != 'drafts')
         WHERE m.id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = stmt
        .query_map([serde_json::to_string(ids)?], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageExtra {
    pub to: Vec<Contact>,
    pub cc: Vec<Contact>,
    pub reply_to: Option<String>,
    pub message_id: Option<String>,
    pub references: Option<String>,
    pub auth_detail: Option<serde_json::Value>,
    pub size: i64,
}

pub fn message_extra(conn: &Connection, id: i64) -> Result<Option<MessageExtra>> {
    Ok(conn
        .query_row(
            "SELECT to_json, cc_json, reply_to, message_id, refs, auth_detail, size FROM messages WHERE id = ?1",
            [id],
            |r| {
                let to: String = r.get(0)?;
                let cc: String = r.get(1)?;
                let detail: Option<String> = r.get(5)?;
                Ok(MessageExtra {
                    to: serde_json::from_str(&to).unwrap_or_default(),
                    cc: serde_json::from_str(&cc).unwrap_or_default(),
                    reply_to: r.get(2)?,
                    message_id: r.get(3)?,
                    references: r.get(4)?,
                    auth_detail: detail.and_then(|d| serde_json::from_str(&d).ok()),
                    size: r.get(6)?,
                })
            },
        )
        .optional()?)
}

pub struct NewMessage<'a> {
    pub account_id: i64,
    pub folder_id: i64,
    pub uid: u32,
    pub size: u32,
    pub seen: bool,
    pub flagged: bool,
    pub answered: bool,
    pub received: i64,
    pub envelope: &'a Envelope,
}

pub fn insert_message(conn: &Connection, m: &NewMessage) -> Result<Option<i64>> {
    let e = m.envelope;
    let known: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE folder_id = ?1 AND uid = ?2)",
        params![m.folder_id, m.uid],
        |r| r.get(0),
    )?;
    if known {
        return Ok(None);
    }
    let thread = threads::assign(
        conn,
        m.account_id,
        e.message_id.as_deref(),
        e.in_reply_to.as_deref(),
        e.references.as_deref(),
    )?;
    conn.execute(
        "INSERT INTO messages
            (account_id, folder_id, uid, message_id, in_reply_to, refs, subject, from_name, from_addr,
             to_json, cc_json, reply_to, date, size, seen, flagged, answered, thread, received)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        params![
            m.account_id, m.folder_id, m.uid, e.message_id, e.in_reply_to, e.references, e.subject,
            e.from.name, e.from.addr, serde_json::to_string(&e.to)?, serde_json::to_string(&e.cc)?,
            e.reply_to, e.date, m.size, m.seen, m.flagged, m.answered, thread,
            m.received
        ],
    )?;
    let id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO messages_fts (rowid, subject, sender, body) VALUES (?1, ?2, ?3, '')",
        params![id, e.subject, format!("{} {}", e.from.name, e.from.addr)],
    )?;
    Ok(Some(id))
}

pub fn delete_messages(conn: &Connection, ids: &[i64]) -> Result<()> {
    for id in ids {
        conn.execute("DELETE FROM messages_fts WHERE rowid = ?1", [id])?;
        conn.execute("DELETE FROM messages WHERE id = ?1", [id])?;
    }
    Ok(())
}

pub struct Downloaded {
    pub id: i64,
    pub uid: u32,
    pub received: i64,
}

pub fn downloaded(conn: &Connection, folder_id: i64) -> Result<Vec<Downloaded>> {
    let mut stmt =
        conn.prepare("SELECT id, uid, received FROM messages WHERE folder_id = ?1 AND uid < ?2")?;
    let rows = stmt
        .query_map(params![folder_id, LOCAL_UID], |r| {
            Ok(Downloaded {
                id: r.get(0)?,
                uid: r.get(1)?,
                received: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub fn set_flags(
    conn: &Connection,
    folder_id: i64,
    uid: u32,
    seen: bool,
    flagged: bool,
    answered: bool,
) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE messages SET seen = ?3, flagged = ?4, answered = ?5
         WHERE folder_id = ?1 AND uid = ?2 AND (seen != ?3 OR flagged != ?4 OR answered != ?5)",
        params![folder_id, uid, seen, flagged, answered],
    )? > 0)
}

pub fn store_body(conn: &Connection, id: i64, raw: &[u8], summary: &Summary) -> Result<()> {
    conn.execute(
        "INSERT INTO bodies (message_id, raw) VALUES (?1, ?2)
         ON CONFLICT (message_id) DO UPDATE SET raw = excluded.raw",
        params![id, raw],
    )?;
    conn.execute(
        "UPDATE messages SET preview = ?2, has_attachments = ?3 WHERE id = ?1",
        params![id, summary.preview, summary.has_attachments],
    )?;
    let indexed: String = summary.text.chars().take(20_000).collect();
    conn.execute(
        "UPDATE messages_fts SET body = ?2 WHERE rowid = ?1",
        params![id, indexed],
    )?;
    Ok(())
}

pub fn body(conn: &Connection, id: i64) -> Result<Option<Vec<u8>>> {
    Ok(conn
        .query_row("SELECT raw FROM bodies WHERE message_id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()?)
}

pub fn missing_bodies(
    conn: &Connection,
    folder_id: i64,
    since: i64,
    max_size: u32,
    limit: u32,
) -> Result<Vec<(i64, u32)>> {
    let mut stmt = conn.prepare(
        "SELECT m.id, m.uid FROM visible_messages m
         WHERE m.folder_id = ?1 AND m.size <= ?2 AND m.received >= ?4
           AND NOT EXISTS (SELECT 1 FROM bodies b WHERE b.message_id = m.id)
         ORDER BY m.date DESC LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(params![folder_id, max_size, limit, since], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub fn old_matches(conn: &Connection, folder_id: i64, text: &str) -> Result<Vec<(i64, u32)>> {
    let mut stmt = conn.prepare(
        "SELECT id, uid FROM visible_messages WHERE folder_id = ?1 AND uid < ?2 AND received < ?3
           AND id IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?4)",
    )?;
    let rows = stmt
        .query_map(
            params![folder_id, LOCAL_UID, recent_since(), fts_query(text)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub fn set_auth(conn: &Connection, id: i64, verdict: &str, detail: &str) -> Result<()> {
    conn.execute(
        "UPDATE messages SET auth_verdict = ?2, auth_detail = ?3 WHERE id = ?1",
        params![id, verdict, detail],
    )?;
    Ok(())
}

pub fn unread_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM visible_messages m JOIN folders f ON f.id = m.folder_id WHERE f.role = 'inbox' AND m.seen = 0 AND m.received >= ?1",
        [recent_since()],
        |r| r.get(0),
    )?)
}

pub fn seen_sender_before(conn: &Connection, addr: &str, message_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE from_addr = ?1 AND id != ?2
                        AND date < (SELECT date FROM messages WHERE id = ?2))",
        params![addr, message_id],
        |r| r.get(0),
    )?)
}

pub fn blocked(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT pattern FROM blocked ORDER BY pattern")?;
    let rows = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub fn block(conn: &Connection, pattern: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO blocked (pattern, created_at) VALUES (?1, ?2)",
        params![pattern, now()],
    )?;
    Ok(())
}

pub fn unblock(conn: &Connection, pattern: &str) -> Result<()> {
    conn.execute("DELETE FROM blocked WHERE pattern = ?1", [pattern])?;
    Ok(())
}

pub fn images_trusted(conn: &Connection, addr: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM trusted_image_senders WHERE addr = ?1)",
        [addr],
        |r| r.get(0),
    )?)
}

pub fn trust_images(conn: &Connection, addr: &str, trusted: bool) -> Result<()> {
    if trusted {
        conn.execute(
            "INSERT OR IGNORE INTO trusted_image_senders (addr) VALUES (?1)",
            [addr],
        )?;
    } else {
        conn.execute("DELETE FROM trusted_image_senders WHERE addr = ?1", [addr])?;
    }
    Ok(())
}

pub fn push_op(conn: &Connection, account_id: i64, payload: &str, due: i64) -> Result<i64> {
    conn.execute(
        "INSERT INTO pending_ops (account_id, payload, due, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![account_id, payload, due, now()],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Hides the messages until the op is done.
pub fn set_leaving(conn: &Connection, ids: &[i64], op_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE messages SET leaving = ?2 WHERE id IN (SELECT value FROM json_each(?1))",
        params![serde_json::to_string(ids)?, op_id],
    )?;
    Ok(())
}

fn show_leaving(conn: &Connection, op_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE messages SET leaving = NULL WHERE leaving = ?1",
        [op_id],
    )?;
    Ok(())
}

/// Returns the account if the op was still waiting.
pub fn cancel_op(conn: &Connection, id: i64) -> Result<Option<i64>> {
    show_leaving(conn, id)?;
    Ok(conn
        .query_row(
            "DELETE FROM pending_ops WHERE id = ?1 AND due > ?2 RETURNING account_id",
            [id, now()],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn op_account(conn: &Connection, id: i64) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT account_id FROM pending_ops WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}

pub struct PendingOp {
    pub id: i64,
    pub payload: String,
    pub attempts: i64,
    pub due: i64,
}

pub fn pending_ops(conn: &Connection, account_id: i64) -> Result<Vec<PendingOp>> {
    let mut stmt = conn.prepare(
        "SELECT id, payload, attempts, due FROM pending_ops
         WHERE account_id = ?1 AND NOT stuck ORDER BY id",
    )?;
    let rows = stmt
        .query_map([account_id], |r| {
            Ok(PendingOp {
                id: r.get(0)?,
                payload: r.get(1)?,
                attempts: r.get(2)?,
                due: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub fn queued_draft(
    conn: &Connection,
    account_id: i64,
    message_id: &str,
) -> Result<Option<(i64, Vec<String>)>> {
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, json_extract(payload, '$.replaces') FROM pending_ops
             WHERE account_id = ?1 AND json_extract(payload, '$.op') = 'save_draft'
               AND json_extract(payload, '$.message_id') = ?2",
            params![account_id, message_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    found
        .map(|(id, replaces)| Ok((id, serde_json::from_str(&replaces)?)))
        .transpose()
}

pub fn finish_op(conn: &Connection, id: i64) -> Result<()> {
    let left: Vec<i64> = conn
        .prepare("SELECT id FROM messages WHERE leaving = ?1")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    delete_messages(conn, &left)?;
    conn.execute("DELETE FROM pending_ops WHERE id = ?1", [id])?;
    Ok(())
}

pub fn fail_op(conn: &Connection, id: i64, error: &str, stuck: bool) -> Result<()> {
    conn.execute(
        "UPDATE pending_ops SET attempts = attempts + 1, last_error = ?2, stuck = ?3
         WHERE id = ?1",
        params![id, error, stuck],
    )?;
    if stuck {
        show_leaving(conn, id)?;
    }
    Ok(())
}

pub fn stuck_count(conn: &Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT count(*) FROM pending_ops WHERE stuck", [], |r| {
            r.get(0)
        })?,
    )
}

pub struct StuckOp {
    pub id: i64,
    pub account: String,
    pub payload: String,
    pub error: String,
}

pub fn stuck_ops(conn: &Connection) -> Result<Vec<StuckOp>> {
    let mut stmt = conn.prepare(
        "SELECT o.id, a.email, o.payload, coalesce(o.last_error, '') FROM pending_ops o
         JOIN accounts a ON a.id = o.account_id WHERE o.stuck ORDER BY o.id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(StuckOp {
                id: r.get(0)?,
                account: r.get(1)?,
                payload: r.get(2)?,
                error: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Returns the account to sync.
pub fn retry_op(conn: &Connection, id: i64) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "UPDATE pending_ops SET stuck = 0, attempts = 0 WHERE id = ?1 RETURNING account_id",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn cached_blob(
    conn: &Connection,
    table: &str,
    key_col: &str,
    key: &str,
) -> Result<Option<(Option<String>, Option<Vec<u8>>, i64)>> {
    Ok(conn
        .query_row(
            &format!("SELECT mime, data, fetched_at FROM {table} WHERE {key_col} = ?1"),
            [key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
}

pub fn cache_blob(
    conn: &Connection,
    table: &str,
    key_col: &str,
    key: &str,
    mime: Option<&str>,
    data: Option<&[u8]>,
) -> Result<()> {
    conn.execute(
        &format!("INSERT OR REPLACE INTO {table} ({key_col}, mime, data, fetched_at) VALUES (?1, ?2, ?3, ?4)"),
        params![key, mime, data, now()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::temporary;

    #[test]
    fn replies_are_grouped_into_conversations() {
        let (conn, dir) = temporary();
        let acc = insert_account(&conn, &Account::sample("me@example.org")).unwrap();
        let roles = [("INBOX", "inbox"), ("Sent", "sent"), ("Trash", "trash")];
        sync_folders(&conn, acc, &roles.map(|(n, r)| (n.into(), r.into()))).unwrap();
        let folder = |role: &str| folder_by_role(&conn, acc, role).unwrap().unwrap().id;
        let add = |role: &str, uid: u32, id: &str, reply_to: Option<&str>, refs: Option<&str>| {
            let envelope = Envelope {
                message_id: Some(id.into()),
                in_reply_to: reply_to.map(str::to_string),
                references: refs.map(str::to_string),
                date: i64::from(uid),
                ..Default::default()
            };
            let new = NewMessage {
                account_id: acc,
                folder_id: folder(role),
                uid,
                size: 1,
                seen: false,
                flagged: false,
                answered: false,
                received: crate::db::now(),
                envelope: &envelope,
            };
            insert_message(&conn, &new).unwrap().unwrap()
        };
        let list = |conversations| {
            let query = ListQuery {
                conversations,
                ..Default::default()
            };
            list_messages(&conn, &query).unwrap()
        };

        let first = add("inbox", 1, "a@x", None, None);
        add("inbox", 2, "other@x", None, None);
        add("sent", 3, "b@x", Some("<a@x>"), Some("<a@x>"));
        let last = add("inbox", 5, "d@x", Some("<c@x>"), None);
        assert_eq!(list(true).len(), 3);
        let third = add("inbox", 4, "c@x", Some("<b@x>"), Some("<a@x> <b@x>"));

        assert_eq!(list(false).len(), 4);
        let grouped = list(true);
        assert_eq!(grouped.len(), 2);
        assert_eq!(
            (
                grouped[0].id,
                grouped[0].thread_count,
                grouped[0].thread_unread
            ),
            (last, 4, 3)
        );
        assert_eq!(grouped[1].thread_count, 1);

        add("sent", 6, "a@x", None, None);
        add("trash", 7, "e@x", Some("<d@x>"), None);
        let shown: Vec<i64> = conversation(&conn, last)
            .unwrap()
            .iter()
            .map(|m| m.date)
            .collect();
        assert_eq!(shown, [1, 3, 4, 5]);
        let mut here = conversations_in_folder(&conn, &[last]).unwrap();
        here.sort_unstable();
        let mut expected = [first, last, third];
        expected.sort_unstable();
        assert_eq!(here, expected);

        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT m.id FROM visible_messages m WHERE NOT EXISTS (
                    SELECT 1 FROM visible_messages newer WHERE newer.thread = m.thread
                       AND newer.folder_id = m.folder_id AND newer.received >= 0
                       AND (newer.date, newer.id) > (m.date, m.id))",
            )
            .unwrap()
            .query_map([], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|p| p.contains("COVERING INDEX messages_by_visible_conversation")),
            "{plan:?}"
        );

        conn.execute_batch("UPDATE messages SET thread = NULL; DELETE FROM threads;")
            .unwrap();
        threads::assign_missing(&conn).unwrap();
        assert_eq!(list(true).len(), 2);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn old_mail_is_only_found_by_searching() {
        let (conn, dir) = temporary();
        let acc = insert_account(&conn, &Account::sample("me@example.org")).unwrap();
        sync_folders(&conn, acc, &[("INBOX".into(), "inbox".into())]).unwrap();
        let inbox = folder_by_role(&conn, acc, "inbox").unwrap().unwrap().id;
        let envelope = Envelope {
            subject: "Cheap pills".into(),
            ..Default::default()
        };
        let old = NewMessage {
            account_id: acc,
            folder_id: inbox,
            uid: 2,
            size: 10,
            seen: false,
            flagged: false,
            answered: false,
            received: recent_since() - 1,
            envelope: &envelope,
        };
        let id = insert_message(&conn, &old).unwrap().unwrap();
        let list = |search: Option<&str>, found: Vec<i64>| -> Vec<i64> {
            let query = ListQuery {
                search: search.map(str::to_string),
                found,
                ..Default::default()
            };
            let rows = list_messages(&conn, &query).unwrap();
            rows.iter().map(|m| m.id).collect()
        };

        assert!(list(None, vec![]).is_empty());
        assert_eq!(unread_count(&conn).unwrap(), 0);
        assert_eq!(list(Some("cheap"), vec![]), [id]);
        assert_eq!(list(Some("only on the server"), vec![id]), [id]);
        assert_eq!(old_matches(&conn, inbox, "cheap").unwrap(), [(id, 2)]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn messages_round_trip_search_and_cascade() {
        let (conn, dir) = temporary();
        let acc = insert_account(&conn, &Account::sample("me@example.org")).unwrap();
        set_signature(&conn, acc, "Marcos").unwrap();
        assert_eq!(account(&conn, acc).unwrap().unwrap().signature, "Marcos");
        sync_folders(
            &conn,
            acc,
            &[
                ("INBOX".into(), "inbox".into()),
                ("Spam".into(), "junk".into()),
            ],
        )
        .unwrap();
        let inbox = folder_by_role(&conn, acc, "inbox").unwrap().unwrap();
        let junk = folder_by_role(&conn, acc, "junk").unwrap().unwrap();

        let mut env = Envelope {
            subject: "Quarterly invoice".into(),
            date: 100,
            ..Default::default()
        };
        env.from = Contact {
            name: "Ana Ruiz".into(),
            addr: "ana@example.com".into(),
        };
        fn new(acc: i64, folder_id: i64, uid: u32, envelope: &Envelope) -> NewMessage<'_> {
            NewMessage {
                account_id: acc,
                folder_id,
                uid,
                size: 10,
                seen: false,
                flagged: false,
                answered: false,
                received: crate::db::now(),
                envelope,
            }
        }
        let id = insert_message(&conn, &new(acc, inbox.id, 1, &env))
            .unwrap()
            .unwrap();
        assert!(insert_message(&conn, &new(acc, inbox.id, 1, &env))
            .unwrap()
            .is_none());
        env.subject = "Cheap pills".into();
        env.date = 200;
        insert_message(&conn, &new(acc, junk.id, 1, &env))
            .unwrap()
            .unwrap();

        store_body(
            &conn,
            id,
            b"raw",
            &Summary {
                preview: "preview text".into(),
                has_attachments: true,
                text: "the pineapple shipment arrives monday".into(),
            },
        )
        .unwrap();
        assert_eq!(body(&conn, id).unwrap().unwrap(), b"raw");
        assert_eq!(unread_count(&conn).unwrap(), 1);

        let inbox_rows = list_messages(&conn, &ListQuery::default()).unwrap();
        assert_eq!(inbox_rows.len(), 1);
        assert!(inbox_rows[0].has_attachments);

        let find = |s: &str| {
            list_messages(
                &conn,
                &ListQuery {
                    search: Some(s.into()),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        assert_eq!(find("pineap").len(), 1);
        assert_eq!(find("ana invoice").len(), 1);
        assert_eq!(find("pills").len(), 0);
        assert_eq!(
            list_messages(
                &conn,
                &ListQuery {
                    search: Some("pills".into()),
                    folder_id: Some(junk.id),
                    ..Default::default()
                }
            )
            .unwrap()
            .len(),
            1
        );
        assert_eq!(find("\"); DROP TABLE messages; --").len(), 0);

        assert!(set_flags(&conn, inbox.id, 1, true, false, false).unwrap());
        assert!(!set_flags(&conn, inbox.id, 1, true, false, false).unwrap());
        assert_eq!(unread_count(&conn).unwrap(), 0);

        delete_account(&conn, acc).unwrap();
        let left: i64 = conn.query_row("SELECT (SELECT count(*) FROM messages) + (SELECT count(*) FROM bodies) + (SELECT count(*) FROM messages_fts)", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
        std::fs::remove_dir_all(dir).ok();
    }
}
