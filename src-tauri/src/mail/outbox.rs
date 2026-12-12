use std::{sync::Arc, time::Duration};

use anyhow::{anyhow, bail, Result};

use super::{drafts, ops, parse, smtp};
use crate::{
    accounts::{self, discovery::is_gmail, SignInRejected},
    actions, blocking,
    db::{
        now,
        outbox::{self, Letter, Stage},
        store, threads,
    },
    pgp::{self, Gpg},
    state::{AppState, Event},
};

const LONGEST_WAIT: i64 = 30 * 60;
const QUIT_WITHIN: Duration = Duration::from_secs(20);

/// Puts a message in the outbox; it leaves once it can no longer be undone.
pub async fn add(state: &Arc<AppState>, draft: smtp::Draft) -> Result<i64> {
    let account = state
        .with_db(|c| store::account(c, draft.account_id))?
        .ok_or_else(|| anyhow!("pick an account to send from"))?;
    let outgoing = draft.clone();
    let message = blocking(move || {
        let gpg = Gpg::default();
        let protection = gpg.protection(&account.email, &outgoing)?;
        smtp::build_protected(&account, &outgoing, &gpg, &protection)
    })
    .await?;
    let recipients: Vec<String> = message
        .envelope()
        .to()
        .iter()
        .map(ToString::to_string)
        .collect();
    // Decrypted text is never written to the disk.
    let mut stored = draft.clone();
    if draft.encrypt {
        stored.body.clear();
    }
    let id = state.with_db(|c| {
        outbox::add(
            c,
            draft.account_id,
            draft.subject.trim(),
            &serde_json::to_string(&stored)?,
            &recipients,
            &message.formatted(),
            now() + actions::UNDO_SECONDS,
        )
    })?;
    if draft.encrypt {
        let mut secrets = state.outgoing_secrets.lock().unwrap();
        secrets.insert(id, draft.body);
    }
    if let Some(draft_id) = &draft.draft_id {
        drafts::discard(state, draft.account_id, draft_id)
            .map_err(|e| log::warn!("removing the draft of a queued message: {e:#}"))
            .ok();
    }
    state.emit(Event::Queued { id });
    state.outbox_changed.notify_one();
    Ok(id)
}

/// Takes a message back out to change it.
pub async fn withdraw(state: &Arc<AppState>, id: i64) -> Result<(smtp::Draft, Letter)> {
    let too_late = || anyhow!("it is too late, the message is being sent");
    let letter = state
        .with_db(|c| outbox::get(c, id))?
        .ok_or_else(too_late)?;
    let mut draft: smtp::Draft = serde_json::from_str(&letter.draft)?;
    draft.draft_id = None;
    if draft.encrypt {
        let remembered = state.outgoing_secrets.lock().unwrap().get(&id).cloned();
        draft.body = match remembered {
            Some(body) => body,
            None => decrypted_body(state, &letter).await?,
        };
    }
    if !state.with_db(|c| outbox::withdraw(c, id))? {
        return Err(too_late());
    }
    state.outgoing_secrets.lock().unwrap().remove(&id);
    state.emit(Event::OutboxChanged);
    Ok((draft, letter))
}

async fn decrypted_body(state: &Arc<AppState>, letter: &Letter) -> Result<String> {
    let opened = pgp::readable(state, letter.raw.clone()).await?;
    Ok(parse::any_text(&opened.message()?).replace("\r\n", "\n"))
}

pub fn send_now(state: &AppState, id: i64) -> Result<()> {
    state.with_db(|c| outbox::send_now(c, id))?;
    state.outbox_changed.notify_one();
    Ok(())
}

pub fn retry_waiting(state: &AppState) {
    state.with_db(outbox::retry_waiting).ok();
    state.outbox_changed.notify_one();
}

pub fn has_untried(state: &AppState) -> bool {
    state.with_db(outbox::has_untried).unwrap_or(false)
}

/// Sends what was about to leave, before the program quits.
pub async fn finish(state: &AppState) {
    state.with_db(outbox::hurry).ok();
    state.outbox_changed.notify_one();
    tokio::time::timeout(QUIT_WITHIN, async {
        while has_untried(state) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .ok();
}

/// Sends letters one at a time for as long as the program runs.
pub async fn run(state: Arc<AppState>) {
    loop {
        if state.with_db(outbox::fail_interrupted).unwrap_or(false) {
            state.emit(Event::OutboxChanged);
        }
        while let Ok(Some(letter)) = state.with_db(outbox::take_due) {
            state.emit(Event::OutboxChanged);
            let sent = send(&state, &letter).await;
            // Locking does not stop a delivery, but its result has to wait.
            while state.is_demo() || !state.is_unlocked() {
                state.outbox_changed.notified().await;
            }
            settle(&state, &letter, sent)
                .map_err(|e| log::error!("recording what happened to a message: {e:#}"))
                .ok();
        }
        // There is no due time while the store is locked; unlocking notifies.
        match state.with_db(outbox::next_due).ok().flatten() {
            Some(due) => {
                let wait = Duration::from_secs((due - now()).max(1) as u64);
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = state.outbox_changed.notified() => {}
                }
            }
            None => state.outbox_changed.notified().await,
        }
    }
}

async fn send(state: &AppState, letter: &Letter) -> Result<(), smtp::Failure> {
    let account = state
        .with_db(|c| store::account(c, letter.account_id))
        .map_err(|e| smtp::Failure::NotSent(e.to_string()))?
        .ok_or_else(|| smtp::Failure::Refused("the account was removed".into()))?;
    let login = accounts::login_for(state, &account).await.map_err(|e| {
        if e.is::<SignInRejected>() {
            smtp::Failure::Refused(format!("{e:#}"))
        } else {
            smtp::Failure::NotSent(format!("{e:#}"))
        }
    })?;
    smtp::deliver(&account, &login, &letter.recipients, &letter.raw).await
}

fn settle(state: &Arc<AppState>, letter: &Letter, sent: Result<(), smtp::Failure>) -> Result<()> {
    let (stage, error, due) = match sent {
        Ok(()) => {
            state.with_db(|c| outbox::remove(c, letter.id))?;
            state.outgoing_secrets.lock().unwrap().remove(&letter.id);
            state.emit(Event::Sent);
            return after_sending(state, letter);
        }
        Err(smtp::Failure::NotSent(why)) => {
            let wait = (30 << letter.attempts.min(10)).min(LONGEST_WAIT);
            (Stage::Waiting, why, now() + wait)
        }
        Err(smtp::Failure::Refused(why)) => (Stage::Failed, why, 0),
        Err(smtp::Failure::Unknown(why)) => (
            Stage::Failed,
            format!("The connection broke while sending, so it may have arrived. {why}"),
            0,
        ),
    };
    log::warn!("sending message {}: {error}", letter.id);
    state.with_db(|c| outbox::set_back(c, letter.id, stage, &error, due))?;
    state.emit(match stage {
        Stage::Failed => Event::NotSent { error },
        _ => Event::OutboxChanged,
    });
    Ok(())
}

fn after_sending(state: &Arc<AppState>, letter: &Letter) -> Result<()> {
    let draft: smtp::Draft = serde_json::from_str(&letter.draft)?;
    let Some(account) = state.with_db(|c| store::account(c, letter.account_id))? else {
        bail!("the account was removed");
    };
    // Gmail files sent mail by itself; everyone else needs a copy uploaded.
    let has_folder = state
        .with_db(|c| store::folder_by_role(c, account.id, "sent"))?
        .is_some();
    if !is_gmail(&account.imap_host) && has_folder {
        ops::enqueue(state, account.id, &ops::append_op("sent", &letter.raw))?;
    }
    let replied_to = draft.in_reply_to.unwrap_or_default();
    if let Some(id) = threads::message_ids(&replied_to).next() {
        let answered = state.with_db(|c| store::find_by_message_id(c, account.id, None, id))?;
        let ids: Vec<i64> = answered.into_iter().map(|(id, _)| id).collect();
        actions::set_flag(state, &ids, "answered", true)?;
    }
    state.poke(account.id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::fake_server::{Client, FakeServer, PASSPHRASE};
    use super::*;

    async fn start() -> (FakeServer, Client) {
        let server = FakeServer::start().await;
        let client = Client::new(&server);
        client.sync().await;
        tokio::spawn(run(client.state.clone()));
        (server, client)
    }

    fn draft(client: &Client, subject: &str) -> smtp::Draft {
        smtp::Draft {
            account_id: client.account.id,
            to: vec!["Bob <bob@example.invalid>".into()],
            bcc: vec!["hidden@example.invalid".into()],
            subject: subject.into(),
            body: "Hello".into(),
            ..Default::default()
        }
    }

    fn waiting(client: &Client) -> Vec<outbox::Outgoing> {
        client.state.with_db(outbox::list).unwrap()
    }

    #[tokio::test]
    async fn mail_leaves_after_the_time_to_undo() {
        let (server, client) = start().await;
        let id = add(&client.state, draft(&client, "changed my mind"))
            .await
            .unwrap();
        let (back, _) = withdraw(&client.state, id).await.unwrap();
        assert_eq!(back.bcc, ["hidden@example.invalid"]);

        let mut reply = draft(&client, "kept");
        server.deliver("question");
        client
            .until("the question", || !client.list("inbox").is_empty())
            .await;
        let question = client.list("inbox")[0].id;
        reply.in_reply_to = client
            .state
            .with_db(|c| store::message_extra(c, question))
            .unwrap()
            .unwrap()
            .message_id;
        add(&client.state, reply).await.unwrap();
        assert!(server.contents().sent.is_empty());
        client
            .until("the copy", || client.subjects("sent") == ["kept"])
            .await;
        let sent = server.contents().sent.clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, ["bob@example.invalid", "hidden@example.invalid"]);
        assert!(!sent[0].1.contains("hidden@"));
        assert!(waiting(&client).is_empty());
        assert!(client.list("inbox")[0].answered);
    }

    #[tokio::test]
    async fn mail_waits_for_the_network() {
        let (server, client) = start().await;
        server.contents().smtp_answer = Some(("AUTH", ""));
        add(&client.state, draft(&client, "later")).await.unwrap();
        client
            .until("the failure", || waiting(&client)[0].attempts == 1)
            .await;
        assert_eq!(waiting(&client)[0].stage, Stage::Waiting);
        assert!(!has_untried(&client.state));

        server.contents().smtp_answer = None;
        client
            .state
            .send_to_all_syncers(|| crate::state::SyncCmd::Reconnect);
        client
            .until("the delivery", || server.contents().sent.len() == 1)
            .await;
    }

    #[tokio::test]
    async fn locking_does_not_lose_the_result() {
        let (server, client) = start().await;
        server.contents().smtp_hold = true;
        add(&client.state, draft(&client, "once")).await.unwrap();
        client
            .until("the delivery to start", || server.contents().smtp_held)
            .await;
        client.state.lock();
        server.contents().smtp_hold = false;
        client
            .until("the delivery", || server.contents().sent.len() == 1)
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        client.state.unlock(Some(PASSPHRASE)).unwrap();
        crate::mail::sync::start_all(&client.state);
        client
            .until("the copy", || client.subjects("sent") == ["once"])
            .await;
        assert!(waiting(&client).is_empty());
        assert!(!client.saw(|e| matches!(e, Event::NotSent { .. })));
        assert_eq!(server.contents().sent.len(), 1);
    }

    #[tokio::test]
    async fn interrupted_mail_is_not_sent_again() {
        let server = FakeServer::start().await;
        let client = Client::new(&server);
        add(&client.state, draft(&client, "once")).await.unwrap();
        client
            .state
            .with_db(|c| {
                outbox::hurry(c)?;
                outbox::take_due(c)
            })
            .unwrap()
            .unwrap();
        tokio::spawn(run(client.state.clone()));
        client
            .until("the warning", || waiting(&client)[0].stage == Stage::Failed)
            .await;
        assert!(waiting(&client)[0].error.contains("may have arrived"));
        assert!(server.contents().sent.is_empty());
    }

    #[tokio::test]
    async fn mail_is_not_sent_twice_when_unsure() {
        let (server, client) = start().await;
        for (answer, expected) in [
            (("the end", ""), "may have arrived"),
            (("RCPT", "550 nobody here"), "nobody here"),
        ] {
            server.contents().smtp_answer = Some(answer);
            let id = add(&client.state, draft(&client, "once")).await.unwrap();
            client
                .until("the failure", || waiting(&client)[0].stage == Stage::Failed)
                .await;
            let error = waiting(&client)[0].error.clone();
            assert!(error.contains(expected), "{error}");
            retry_waiting(&client.state);
            assert_eq!(waiting(&client)[0].stage, Stage::Failed);
            withdraw(&client.state, id).await.unwrap();
        }
    }
}
