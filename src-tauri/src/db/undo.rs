//! Keeps the messages of the last change in memory, so undoing it is instant.

use anyhow::Result;
use rusqlite::Connection;

const TABLES: [(&str, &str, &str); 3] = [
    ("messages", "id", "*"),
    ("bodies", "message_id", "*"),
    ("messages_fts", "rowid", "rowid, subject, sender, body"),
];

pub fn remember(conn: &Connection, ids: &[i64]) -> Result<()> {
    forget(conn)?;
    let ids = serde_json::to_string(ids)?;
    for (table, key, columns) in TABLES {
        conn.execute_batch(&format!(
            "CREATE TEMP TABLE undo_{table} AS SELECT {columns} FROM {table} WHERE 0"
        ))?;
        conn.execute(
            &format!(
                "INSERT INTO temp.undo_{table} SELECT {columns} FROM main.{table}
                 WHERE {key} IN (SELECT value FROM json_each(?1))"
            ),
            [&ids],
        )?;
    }
    Ok(())
}

/// Does nothing if new mail took one of the freed ids.
pub fn restore(conn: &Connection) -> Result<()> {
    let taken: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM temp.undo_messages u JOIN main.messages m
                        ON m.id = u.id OR (m.folder_id = u.folder_id AND m.uid = u.uid))",
        [],
        |r| r.get(0),
    )?;
    if !taken {
        for (table, _, columns) in TABLES {
            let into = columns.replace('*', "");
            let into = if into.is_empty() {
                into
            } else {
                format!("({into})")
            };
            conn.execute_batch(&format!(
                "INSERT INTO main.{table} {into} SELECT {columns} FROM temp.undo_{table}"
            ))?;
        }
    }
    forget(conn)
}

pub fn forget(conn: &Connection) -> Result<()> {
    for (table, ..) in TABLES {
        conn.execute_batch(&format!("DROP TABLE IF EXISTS temp.undo_{table}"))?;
    }
    Ok(())
}
