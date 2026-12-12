use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::Connection;
use serde::Serialize;

use super::{
    ops::{self, Op},
    parse, smtp,
};
use crate::{
    db::{
        self,
        store::{self, Account, NewMessage},
        threads,
    },
    state::{AppState, Event},
};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Saved {
    pub account_id: i64,
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
    pub markdown: bool,
    pub sign: bool,
    pub encrypt: bool,
    pub files: Vec<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub reply_to_id: Option<i64>,
    pub draft_id: Option<String>,
}

fn forget_local_copy(conn: &Connection, account_id: i64, draft_id: &str) -> Result<Vec<String>> {
    let mut on_server = vec![draft_id.to_string()];
    if let Some((op_id, replaces)) = store::queued_draft(conn, account_id, draft_id)? {
        on_server.extend(replaces);
        store::finish_op(conn, op_id)?;
    }
    let rows: Vec<i64> = store::find_by_message_id(conn, account_id, Some("drafts"), draft_id)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    store::delete_messages(conn, &rows)?;
    Ok(on_server)
}

pub fn save(
    conn: &Connection,
    account: &Account,
    raw: &[u8],
    replaces: Option<&str>,
) -> Result<String> {
    let folder = store::folder_by_role(conn, account.id, "drafts")?
        .ok_or_else(|| anyhow!("this account has no drafts folder"))?;
    let msg = parse::parse(raw).ok_or_else(|| anyhow!("the draft cannot be read back"))?;
    let envelope = parse::envelope(&msg);
    let message_id = envelope
        .message_id
        .clone()
        .ok_or_else(|| anyhow!("the draft has no Message-ID"))?;

    let tx = conn.unchecked_transaction()?;
    let new = NewMessage {
        account_id: account.id,
        folder_id: folder.id,
        uid: store::next_local_uid(conn, folder.id)?,
        size: raw.len() as u32,
        seen: true,
        flagged: false,
        answered: false,
        received: db::now(),
        envelope: &envelope,
    };
    if let Some(id) = store::insert_message(conn, &new)? {
        store::store_body(conn, id, raw, &parse::summary(&msg))?;
    }
    // Only now, because SQLite would give the new row the id of a deleted one.
    let replaces = match replaces {
        Some(old) => forget_local_copy(conn, account.id, old)?,
        None => Vec::new(),
    };
    let op = Op::SaveDraft {
        message_id: message_id.clone(),
        raw: STANDARD.encode(raw),
        replaces,
    };
    store::push_op(conn, account.id, &serde_json::to_string(&op)?, 0)?;
    tx.commit()?;
    Ok(message_id)
}

pub fn discard(state: &AppState, account_id: i64, draft_id: &str) -> Result<()> {
    let message_ids = state.with_db(|c| forget_local_copy(c, account_id, draft_id))?;
    ops::enqueue(state, account_id, &Op::DiscardDraft { message_ids })?;
    state.emit(Event::MailChanged { account_id });
    Ok(())
}

fn address_line(contacts: &[parse::Contact]) -> String {
    contacts
        .iter()
        .map(|c| {
            let name: String = c
                .name
                .chars()
                .filter(|ch| !matches!(ch, ',' | ';' | '<' | '>' | '"'))
                .collect();
            if name.trim().is_empty() {
                c.addr.clone()
            } else {
                format!("{} <{}>", name.trim(), c.addr)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn load(conn: &Connection, account_id: i64, raw: &[u8], files: Vec<String>) -> Result<Saved> {
    let msg = parse::parse(raw).ok_or_else(|| anyhow!("the draft cannot be read"))?;
    let envelope = parse::envelope(&msg);
    let body = parse::any_text(&msg).replace("\r\n", "\n");
    let reply_to_id = match &envelope.in_reply_to {
        Some(header) => {
            let answered = threads::message_ids(header).next().unwrap_or_default();
            store::find_by_message_id(conn, account_id, None, answered)?
                .first()
                .map(|(id, _)| *id)
        }
        None => None,
    };
    Ok(Saved {
        account_id,
        to: address_line(&envelope.to),
        cc: address_line(&envelope.cc),
        bcc: address_line(&parse::contacts(msg.bcc())),
        subject: envelope.subject,
        body,
        sign: parse::raw_header(&msg, smtp::SIGN_HEADER).is_some(),
        encrypt: parse::raw_header(&msg, smtp::ENCRYPT_HEADER).is_some(),
        markdown: parse::raw_header(&msg, smtp::FORMAT_HEADER).as_deref() == Some("markdown"),
        files,
        in_reply_to: envelope.in_reply_to,
        references: envelope.references,
        reply_to_id,
        draft_id: envelope.message_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::{self, store::ListQuery},
        pgp::Gpg,
    };

    #[test]
    fn drafts_are_saved_replaced_and_read_back() {
        let (conn, dir) = db::temporary();
        crate::demo::seed(&conn).unwrap();
        let account = store::accounts(&conn).unwrap().remove(0);
        let listed = || {
            let query = ListQuery {
                role: Some("drafts".into()),
                conversations: true,
                ..Default::default()
            };
            store::list_messages(&conn, &query).unwrap()
        };

        let build = |draft: &smtp::Draft| {
            smtp::build_draft(&account, draft, &Gpg::default(), None)
                .unwrap()
                .formatted()
        };

        let mut draft = smtp::Draft {
            account_id: account.id,
            to: vec!["unfinished".into()],
            body: "First words".into(),
            ..Default::default()
        };
        let first = save(&conn, &account, &build(&draft), None).unwrap();
        assert_eq!(listed().len(), 1);
        assert!(listed()[0].is_local());
        let first_row = listed()[0].id;

        draft.to = vec![
            "Ana Ruiz <ana@example.com>".into(),
            "bob@example.com".into(),
        ];
        draft.bcc = vec!["hidden@example.com".into()];
        draft.subject = "Re: Plans ñ".into();
        draft.body = "Línea *uno*\n\n-- \nAlex\n\n> quoted\n".into();
        draft.markdown = true;
        draft.in_reply_to = Some("demo-1@northwind.example".into());
        let second = save(&conn, &account, &build(&draft), Some(&first)).unwrap();
        let rows = listed();
        assert!(first != second && rows[0].id != first_row);
        assert_eq!((rows.len(), rows[0].subject.as_str()), (1, "Re: Plans ñ"));

        let ops = store::pending_ops(&conn, account.id).unwrap();
        assert_eq!(ops.len(), 1);
        match serde_json::from_str(&ops[0].payload).unwrap() {
            Op::SaveDraft {
                message_id,
                replaces,
                ..
            } => assert_eq!((message_id, replaces), (second.clone(), vec![first])),
            other => panic!("unexpected {other:?}"),
        }

        let raw = store::body(&conn, rows[0].id).unwrap().unwrap();
        let back = load(&conn, account.id, &raw, Vec::new()).unwrap();
        assert_eq!(back.to, "Ana Ruiz <ana@example.com>, bob@example.com");
        assert_eq!(back.bcc, "hidden@example.com");
        assert_eq!((back.subject, back.body), (draft.subject, draft.body));
        assert!(back.markdown && back.reply_to_id.is_some());
        assert_eq!(back.draft_id, Some(second.clone()));

        let uid = || listed().first().map(|r| r.uid);
        conn.execute_batch("SAVEPOINT s").unwrap();
        store::draft_uploaded(&conn, account.id, &second, Some(77)).unwrap();
        assert_eq!(uid(), None);
        conn.execute_batch("ROLLBACK TO s").unwrap();
        store::set_uidvalidity(&conn, rows[0].folder_id, 1).unwrap();
        store::draft_uploaded(&conn, account.id, &second, Some(77)).unwrap();
        assert_eq!(uid(), Some(77));
        conn.execute_batch("ROLLBACK TO s; RELEASE s").unwrap();

        store::clear_downloaded(&conn, rows[0].folder_id).unwrap();
        assert_eq!(listed().len(), 1);
        assert_eq!(
            forget_local_copy(&conn, account.id, &second).unwrap().len(),
            2
        );
        assert!(listed().is_empty());
        assert!(store::pending_ops(&conn, account.id).unwrap().is_empty());
        std::fs::remove_dir_all(dir).ok();
    }
}
