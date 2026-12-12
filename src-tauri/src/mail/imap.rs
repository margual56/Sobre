use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use async_imap::types::{Flag, Mailbox, NameAttribute};
use futures::TryStreamExt;
use tokio::net::TcpStream;
use tokio_rustls::{
    rustls::{pki_types::ServerName, ClientConfig, RootCertStore},
    TlsConnector,
};

use super::wire::{self, Idling, Impatient, Wire};
use crate::accounts::{oauth, Login, SignInRejected};

pub type Session = async_imap::Session<Box<dyn Wire>>;

pub fn tls_config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            for cert in rustls_native_certs::load_native_certs().certs {
                roots.add(cert).ok();
            }
            Arc::new(
                ClientConfig::builder()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        })
        .clone()
}

struct XOAuth2(String);

impl async_imap::Authenticator for XOAuth2 {
    type Response = String;
    fn process(&mut self, _challenge: &[u8]) -> Self::Response {
        // On failure the server sends a JSON challenge and expects an empty reply.
        std::mem::take(&mut self.0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Failure {
    /// Trying again would not help.
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    Temporary(String),
    /// The connection is no longer usable.
    #[error(transparent)]
    Lost(async_imap::error::Error),
}

impl From<async_imap::error::Error> for Failure {
    fn from(error: async_imap::error::Error) -> Self {
        use async_imap::error::Error::{Bad, No};
        match error {
            No(why) | Bad(why) if is_temporary(&why) => Failure::Temporary(refusal(&why)),
            No(why) | Bad(why) => Failure::Refused(refusal(&why)),
            error => Failure::Lost(error),
        }
    }
}

pub struct Conn {
    pub session: Session,
    pub can_move: bool,
    pub can_idle: bool,
    pub is_gmail: bool,
    pub can_send_literals: bool,
    pub idling: Idling,
    pub synced_inbox: Option<InboxSize>,
}

pub type InboxSize = (u32, Option<u32>);

pub fn renumbered(known: Option<i64>, mailbox: &Mailbox) -> bool {
    known.is_some() && known != mailbox.uid_validity.map(i64::from)
}

pub fn size(mailbox: &Mailbox) -> InboxSize {
    (mailbox.exists, mailbox.uid_next)
}

async fn open(host: &str, port: u16, idling: Idling) -> Result<Box<dyn Wire>> {
    let tcp = tokio::time::timeout(Duration::from_secs(20), TcpStream::connect((host, port)))
        .await
        .map_err(|_| anyhow!("timed out connecting to {host}"))?
        .with_context(|| format!("connecting to {host}:{port}"))?;
    tcp.set_nodelay(true).ok();
    wire::watch_for_death(&tcp)
        .map_err(|e| log::warn!("setting up keepalive: {e}"))
        .ok();
    let tcp = Impatient::new(tcp, idling);
    #[cfg(test)]
    if host == super::fake_server::HOST {
        return Ok(Box::new(tcp));
    }
    let name = ServerName::try_from(host.to_string()).context("invalid server name")?;
    let tls = TlsConnector::from(tls_config())
        .connect(name, tcp)
        .await
        .context("TLS handshake failed")?;
    Ok(Box::new(tls))
}

pub async fn connect(host: &str, port: u16, user: &str, login: &Login) -> Result<Conn> {
    let idling = Idling::default();
    let mut client = async_imap::Client::new(open(host, port, idling.clone()).await?);
    client
        .read_response()
        .await
        .context("reading the server greeting")?
        .ok_or_else(|| anyhow!("server closed the connection"))?;

    let mut session = match login {
        Login::Password(password) => client.login(user, password).await.map_err(|(e, _)| e),
        Login::Bearer(token) => client
            .authenticate("XOAUTH2", XOAuth2(oauth::xoauth2(user, token)))
            .await
            .map_err(|(e, _)| e),
    }
    .map_err(|e| {
        let answered_no = matches!(e, async_imap::error::Error::No(_));
        match Failure::from(e) {
            Failure::Refused(reason) if answered_no => anyhow!(SignInRejected {
                host: host.to_string(),
                reason,
            }),
            e => anyhow!("sign-in to {host} failed: {e}"),
        }
    })?;

    let caps = session.capabilities().await?;
    Ok(Conn {
        can_move: caps.has_str("MOVE"),
        can_idle: caps.has_str("IDLE"),
        is_gmail: caps.has_str("X-GM-EXT-1"),
        can_send_literals: caps.has_str("LITERAL+") || caps.has_str("LITERAL-"),
        session,
        idling,
        synced_inbox: None,
    })
}

/// async-imap reports refusals as `code: None, info: Some("text")`.
fn refusal(reported: &str) -> String {
    let quoted = reported
        .split_once("info: Some(")
        .and_then(|(_, rest)| rest.strip_suffix(')'));
    quoted
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| reported.to_string())
}

fn is_temporary(refusal: &str) -> bool {
    ["UNAVAILABLE", "INUSE", "LIMIT", "Too many"]
        .iter()
        .any(|sign| refusal.contains(sign))
}

fn role_from_name(name: &str) -> &'static str {
    let leaf = name
        .rsplit(['/', '.'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    if name.eq_ignore_ascii_case("INBOX") {
        return "inbox";
    }
    match leaf.as_str() {
        "sent" | "sent items" | "sent messages" | "sent mail" | "enviados" => "sent",
        "drafts" | "draft" | "borradores" => "drafts",
        "junk" | "spam" | "bulk mail" | "junk e-mail" | "junk email" | "correo no deseado" => {
            "junk"
        }
        "trash" | "deleted items" | "deleted messages" | "bin" | "papelera" => "trash",
        "archive" | "archives" | "all mail" => "archive",
        _ => "other",
    }
}

// Gmail has no archive folder: archived means "All Mail" is the only place it is in.
pub fn listing_query(is_gmail: bool, role: &str) -> &'static str {
    if is_gmail && role == "archive" {
        "X-GM-RAW \"-in:inbox -in:sent -in:drafts -in:chats has:nouserlabels\""
    } else {
        "ALL"
    }
}

pub fn since_query(since: i64) -> String {
    // SINCE compares whole days in the server's time zone.
    let day = chrono::DateTime::from_timestamp(since - 86_400, 0).unwrap_or_default();
    format!("SINCE {}", day.format("%d-%b-%Y"))
}

pub fn text_query(listing: &str, terms: &[&str], can_send_literals: bool) -> String {
    let mut query = listing.to_string();
    if terms.iter().any(|term| !term.is_ascii()) {
        query.insert_str(0, "CHARSET UTF-8 ");
    }
    for term in terms {
        query += &if can_send_literals && !term.is_ascii() {
            format!(" TEXT {{{}+}}\r\n{term}", term.len())
        } else {
            format!(" TEXT \"{term}\"")
        };
    }
    query
}

pub async fn list_folders(conn: &mut Conn) -> Result<Vec<(String, String)>> {
    let is_gmail = conn.is_gmail;
    let names: Vec<_> = conn
        .session
        .list(Some(""), Some("*"))
        .await?
        .try_collect()
        .await?;
    let mut out: Vec<(String, String)> = Vec::new();
    for name in &names {
        let mut role = None;
        let mut skip = false;
        for attr in name.attributes() {
            match attr {
                NameAttribute::NoSelect => skip = true,
                NameAttribute::All if is_gmail => role = Some("archive"),
                NameAttribute::All | NameAttribute::Flagged => skip = true,
                NameAttribute::Sent => role = Some("sent"),
                NameAttribute::Drafts => role = Some("drafts"),
                NameAttribute::Junk => role = Some("junk"),
                NameAttribute::Trash => role = Some("trash"),
                NameAttribute::Archive => role = Some("archive"),
                NameAttribute::Extension(ext) => {
                    let ext = ext.to_ascii_lowercase();
                    if ext == "\\important" || ext == "\\nonexistent" {
                        skip = true;
                    }
                }
                _ => {}
            }
        }
        if skip {
            continue;
        }
        let role = if name.name().eq_ignore_ascii_case("INBOX") {
            "inbox"
        } else {
            role.unwrap_or_else(|| match role_from_name(name.name()) {
                "archive" if is_gmail => "other",
                role => role,
            })
        };
        out.push((name.name().to_string(), role.to_string()));
    }
    let mut seen = std::collections::HashSet::new();
    for (_, role) in out.iter_mut() {
        if role != "other" && !seen.insert(role.clone()) {
            *role = "other".into();
        }
    }
    if !out.iter().any(|(_, r)| r == "inbox") {
        bail!("the server lists no INBOX");
    }
    Ok(out)
}

pub fn uid_set(uids: &[u32]) -> String {
    let mut uids = uids.to_vec();
    uids.sort_unstable();
    uids.dedup();
    uids.chunk_by(|a, b| a + 1 == *b)
        .map(|run| match run {
            [only] => only.to_string(),
            _ => format!("{}:{}", run[0], run[run.len() - 1]),
        })
        .collect::<Vec<_>>()
        .join(",")
}

pub struct Flags {
    pub seen: bool,
    pub flagged: bool,
    pub answered: bool,
}

pub fn read_flags<'a>(flags: impl Iterator<Item = Flag<'a>>) -> Flags {
    let mut out = Flags {
        seen: false,
        flagged: false,
        answered: false,
    };
    for flag in flags {
        match flag {
            Flag::Seen => out.seen = true,
            Flag::Flagged => out.flagged = true,
            Flag::Answered => out.answered = true,
            _ => {}
        }
    }
    out
}

pub async fn move_uids(conn: &mut Conn, uids: &[u32], target: &str) -> Result<(), Failure> {
    // async-imap already quotes the folder name.
    let set = uid_set(uids);
    if conn.can_move {
        conn.session.uid_mv(&set, target).await?;
    } else {
        conn.session.uid_copy(&set, target).await?;
        delete_uids(conn, uids).await?;
    }
    Ok(())
}

pub async fn delete_uids(conn: &mut Conn, uids: &[u32]) -> Result<(), Failure> {
    let set = uid_set(uids);
    conn.session
        .uid_store(&set, "+FLAGS.SILENT (\\Deleted)")
        .await?
        .try_collect::<Vec<_>>()
        .await?;
    conn.session
        .uid_expunge(&set)
        .await?
        .try_collect::<Vec<_>>()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_from_names() {
        assert_eq!(role_from_name("INBOX"), "inbox");
        assert_eq!(role_from_name("INBOX.Sent"), "sent");
        assert_eq!(role_from_name("[Gmail]/Spam"), "junk");
        assert_eq!(role_from_name("Deleted Items"), "trash");
        assert_eq!(role_from_name("Projects/2026"), "other");
    }

    #[test]
    fn refusals_are_readable() {
        let reported = format!(
            "code: {:?}, info: {:?}",
            None::<()>,
            Some("say \"no\" (Failure)")
        );
        assert_eq!(refusal(&reported), "say \"no\" (Failure)");
        assert_eq!(refusal("no trash folder"), "no trash folder");
    }

    #[test]
    fn busy_servers_are_not_wrong_passwords() {
        assert!(is_temporary(
            "[ALERT] Too many simultaneous connections. (Failure)"
        ));
        assert!(is_temporary("[UNAVAILABLE] Temporary System Error"));
        assert!(!is_temporary(
            "[AUTHENTICATIONFAILED] Invalid credentials (Failure)"
        ));
    }

    #[test]
    fn uid_sets() {
        assert_eq!(uid_set(&[3, 5, 9]), "3,5,9");
        assert_eq!(uid_set(&[12, 3, 2, 1, 11, 7]), "1:3,7,11:12");
        assert_eq!(uid_set(&[]), "");
    }

    #[test]
    fn search_queries() {
        assert_eq!(since_query(1_797_087_252), "SINCE 11-Dec-2026");
        let query = |terms: &[&str], literals| text_query("ALL", terms, literals);
        assert_eq!(
            query(&["ana", "a@b.c"], true),
            "ALL TEXT \"ana\" TEXT \"a@b.c\""
        );
        assert_eq!(query(&["año"], true), "CHARSET UTF-8 ALL TEXT {4+}\r\naño");
        assert_eq!(query(&["año"], false), "CHARSET UTF-8 ALL TEXT \"año\"");
    }

    #[test]
    fn only_the_gmail_archive_is_filtered() {
        assert!(listing_query(true, "archive").starts_with("X-GM-RAW"));
        assert_eq!(listing_query(true, "inbox"), "ALL");
        assert_eq!(listing_query(false, "archive"), "ALL");
    }
}
