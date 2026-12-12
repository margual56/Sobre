pub mod key;
pub mod outbox;
pub mod store;
pub mod threads;

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OptionalExtension};

use key::DbKey;

const DB_FILE: &str = "mail.db";
const SCHEMA: &str = include_str!("schema.sql");

pub fn db_path(data_dir: &Path) -> PathBuf {
    data_dir.join(DB_FILE)
}

fn apply_key(conn: &Connection, pragma: &str, key: &DbKey) -> Result<()> {
    let literal = zeroize::Zeroizing::new(format!("x'{}'", key::to_hex(&key[..])));
    conn.pragma_update(None, pragma, literal.as_str())?;
    Ok(())
}

pub fn open(data_dir: &Path, key: &DbKey) -> Result<Connection> {
    std::fs::create_dir_all(data_dir)?;
    let conn = Connection::open(db_path(data_dir)).context("opening the database file")?;
    apply_key(&conn, "key", key)?;
    // The key is only checked on the first real read.
    if conn
        .query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        })
        .is_err()
    {
        bail!("wrong key or passphrase");
    }
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    // Temporary tables and sort spills must never reach the disk in the clear.
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.execute_batch(SCHEMA).context("creating the schema")?;
    add_column(&conn, "accounts", "signature", "TEXT NOT NULL DEFAULT ''")?;
    for column in ["thread", "leaving"] {
        add_column(&conn, "messages", column, "INTEGER")?;
    }
    for column in ["stuck", "due"] {
        add_column(&conn, "pending_ops", column, "INTEGER NOT NULL DEFAULT 0")?;
    }
    if add_column(&conn, "messages", "received", "INTEGER NOT NULL DEFAULT 0")? {
        conn.execute("UPDATE messages SET received = date", [])?;
    }
    conn.execute_batch(
        "DROP INDEX IF EXISTS messages_by_thread;
         DROP INDEX IF EXISTS messages_by_conversation;
         DROP INDEX IF EXISTS messages_by_recent_conversation;
         CREATE INDEX IF NOT EXISTS messages_by_visible_conversation
           ON messages (thread, folder_id, leaving, date, seen, message_id, received);
         CREATE INDEX IF NOT EXISTS messages_by_uid ON messages (folder_id, uid, received);
         CREATE INDEX IF NOT EXISTS messages_leaving ON messages (leaving)
           WHERE leaving IS NOT NULL;
         CREATE INDEX IF NOT EXISTS stuck_ops ON pending_ops (id) WHERE stuck;
         CREATE VIEW IF NOT EXISTS visible_messages AS
           SELECT * FROM messages WHERE leaving IS NULL",
    )?;
    threads::assign_missing(&conn)?;
    conn.execute_batch(
        "UPDATE outbox SET stage = 'failed',
                error = 'Sobre stopped while sending this, so it may have arrived.'
           WHERE stage = 'sending';
         UPDATE messages SET auth_verdict = NULL, auth_detail = NULL
           WHERE auth_verdict IS NOT NULL
             AND folder_id IN (SELECT id FROM folders WHERE role IN ('sent', 'drafts'));
         UPDATE messages SET auth_verdict = NULL, auth_detail = NULL
           WHERE auth_verdict = 'failed' AND auth_detail LIKE '%requires its mail to be signed%';",
    )?;
    Ok(conn)
}

#[cfg(test)]
pub fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sobre-test-{tag}-{}",
        key::to_hex(&key::random_bytes::<6>())
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
pub fn temporary() -> (Connection, std::path::PathBuf) {
    let dir = temp_dir("db");
    let conn = open(&dir, &zeroize::Zeroizing::new(key::random_bytes::<32>())).unwrap();
    (conn, dir)
}

fn add_column(conn: &Connection, table: &str, name: &str, definition: &str) -> Result<bool> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        [table, name],
        |r| r.get(0),
    )?;
    if !exists {
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {name} {definition}"
        ))?;
    }
    Ok(!exists)
}

pub fn rekey(conn: &Connection, new_key: &DbKey) -> Result<()> {
    apply_key(conn, "rekey", new_key)
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn get_setting(conn: &Connection, name: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM settings WHERE key = ?1", [name], |r| {
            r.get(0)
        })
        .optional()?)
}

pub fn set_setting(conn: &Connection, name: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        [name, value],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroize::Zeroizing;

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn file_is_encrypted_and_wrong_key_fails() {
        let dir = temp_dir("enc");
        let key: DbKey = Zeroizing::new(key::random_bytes::<32>());
        let marker = "VERY-RECOGNISABLE-SUBJECT-LINE";
        {
            let conn = open(&dir, &key).unwrap();
            set_setting(&conn, "marker", marker).unwrap();
            conn.pragma_update(None, "wal_checkpoint", "TRUNCATE").ok();
        }
        for entry in std::fs::read_dir(&dir).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            assert!(!bytes.starts_with(b"SQLite format 3"));
            assert!(!contains(&bytes, marker.as_bytes()));
        }
        let wrong: DbKey = Zeroizing::new(key::random_bytes::<32>());
        assert!(open(&dir, &wrong).is_err());
        let conn = open(&dir, &key).unwrap();
        assert_eq!(
            get_setting(&conn, "marker").unwrap().as_deref(),
            Some(marker)
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn older_databases_get_new_columns() {
        let dir = temp_dir("upgrade");
        let key: DbKey = Zeroizing::new(key::random_bytes::<32>());
        open(&dir, &key)
            .unwrap()
            .execute_batch(
                "DROP VIEW visible_messages;
                 DROP INDEX messages_by_visible_conversation;
                 DROP INDEX messages_leaving;
                 ALTER TABLE messages DROP COLUMN leaving;
                 ALTER TABLE accounts DROP COLUMN signature",
            )
            .unwrap();
        for _ in 0..2 {
            let conn = open(&dir, &key).unwrap();
            conn.prepare("SELECT signature FROM accounts").unwrap();
            conn.prepare("SELECT leaving FROM visible_messages")
                .unwrap();
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn rekey_keeps_data() {
        let dir = temp_dir("rekey");
        let old: DbKey = Zeroizing::new(key::random_bytes::<32>());
        let new = key::derive_key("a passphrase", b"0123456789abcdef").unwrap();
        {
            let conn = open(&dir, &old).unwrap();
            set_setting(&conn, "k", "v").unwrap();
            rekey(&conn, &new).unwrap();
        }
        assert!(open(&dir, &old).is_err());
        let conn = open(&dir, &new).unwrap();
        assert_eq!(get_setting(&conn, "k").unwrap().as_deref(), Some("v"));
        std::fs::remove_dir_all(dir).ok();
    }
}
