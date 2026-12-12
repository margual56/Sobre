//! A small mail server in memory, for tests.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use chrono::{DateTime, NaiveDate};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::watch,
};

use super::sync;
use crate::{
    accounts::secrets,
    db::{
        self, key, now,
        store::{self, Account, ListQuery, MessageRow},
    },
    state::{AppState, Event},
};

pub const HOST: &str = "127.0.0.1";
pub const PASSPHRASE: &str = "only for tests";

#[derive(Clone)]
pub struct Message {
    pub uid: u32,
    pub flags: Vec<String>,
    pub received: i64,
    pub raw: String,
}

pub struct Mailbox {
    pub name: String,
    attributes: &'static str,
    pub validity: u32,
    next_uid: u32,
    pub messages: Vec<Message>,
}

impl Mailbox {
    pub fn deliver(&mut self, subject: &str, received: i64) -> u32 {
        let date = DateTime::from_timestamp(received, 0).unwrap().to_rfc2822();
        self.store(
            format!(
                "From: Ana <ana@sender.invalid>\r\nTo: me@example.invalid\r\nSubject: {subject}\r\n\
                 Date: {date}\r\nMessage-ID: <{}@sender.invalid>\r\n\r\nText of {subject}\r\n",
                key::to_hex(&key::random_bytes::<8>())
            ),
            received,
            Vec::new(),
        )
    }

    fn store(&mut self, raw: String, received: i64, flags: Vec<String>) -> u32 {
        let uid = self.next_uid;
        self.next_uid += 1;
        self.messages.push(Message {
            uid,
            flags,
            received,
            raw,
        });
        uid
    }

    /// Gives every message a new number, as servers may do after a restore.
    pub fn renumber(&mut self) {
        self.validity += 1;
        self.messages.reverse();
        for (message, uid) in self.messages.iter_mut().zip(1..) {
            message.uid = uid;
        }
    }

    pub fn subjects(&self) -> Vec<String> {
        self.messages
            .iter()
            .filter_map(|m| m.raw.split("Subject: ").nth(1))
            .filter_map(|rest| rest.lines().next())
            .map(str::to_string)
            .collect()
    }
}

#[derive(Default)]
pub struct Contents {
    pub mailboxes: Vec<Mailbox>,
    pub log: Vec<String>,
    /// Commands starting with this get a NO.
    pub refuse: Option<&'static str>,
    /// The refusals are temporary.
    pub busy: bool,
    /// Commands starting with this close the connection.
    pub hang_up_on: Option<&'static str>,
    /// Accepts connections and commands but never answers.
    pub silent: bool,
    /// The recipients and text of the mail sent through it.
    pub sent: Vec<(Vec<String>, String)>,
    /// What SMTP answers to commands starting with this; nothing hangs up.
    pub smtp_answer: Option<(&'static str, &'static str)>,
    /// Keeps mail waiting for its final answer, and says so in `smtp_held`.
    pub smtp_hold: bool,
    pub smtp_held: bool,
}

impl Contents {
    pub fn mailbox(&mut self, name: &str) -> &mut Mailbox {
        self.mailboxes.iter_mut().find(|m| m.name == name).unwrap()
    }

    pub fn count(&self, command: &str) -> usize {
        self.log.iter().filter(|l| l.starts_with(command)).count()
    }
}

pub struct FakeServer {
    contents: Arc<Mutex<Contents>>,
    arrivals: watch::Sender<()>,
    port: u16,
    smtp_port: u16,
}

impl FakeServer {
    pub async fn start() -> Self {
        let listener = TcpListener::bind((HOST, 0)).await.unwrap();
        let smtp = TcpListener::bind((HOST, 0)).await.unwrap();
        let mailboxes = [
            ("INBOX", ""),
            ("Sent", "\\Sent"),
            ("Drafts", "\\Drafts"),
            ("Archive", "\\Archive"),
            ("Junk", "\\Junk"),
            ("Trash", "\\Trash"),
        ]
        .map(|(name, attributes)| Mailbox {
            name: name.into(),
            attributes,
            validity: 1,
            next_uid: 1,
            messages: Vec::new(),
        });
        let server = Self {
            contents: Arc::new(Mutex::new(Contents {
                mailboxes: mailboxes.into(),
                ..Default::default()
            })),
            arrivals: watch::Sender::new(()),
            port: listener.local_addr().unwrap().port(),
            smtp_port: smtp.local_addr().unwrap().port(),
        };
        let contents = server.contents.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = smtp.accept().await {
                tokio::spawn(serve_smtp(tcp, contents.clone()));
            }
        });
        let (contents, arrivals) = (server.contents.clone(), server.arrivals.clone());
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(serve(tcp, contents.clone(), arrivals.subscribe()));
            }
        });
        server
    }

    pub fn contents(&self) -> MutexGuard<'_, Contents> {
        self.contents.lock().unwrap()
    }

    /// Delivers to the inbox and tells the clients that are waiting.
    pub fn deliver(&self, subject: &str) -> u32 {
        let uid = self.contents().mailbox("INBOX").deliver(subject, now());
        self.arrivals.send_replace(());
        uid
    }
}

async fn serve(tcp: TcpStream, contents: Arc<Mutex<Contents>>, mut arrivals: watch::Receiver<()>) {
    let (read, mut write) = tcp.into_split();
    let mut read = BufReader::new(read);
    let mut selected = String::new();
    if contents.lock().unwrap().silent {
        std::future::pending::<()>().await;
    }
    write.write_all(b"* OK ready\r\n").await.ok();
    loop {
        let mut line = String::new();
        if read.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let Some((tag, command)) = line.trim_end().split_once(' ') else {
            return;
        };
        let (refused, busy, hung_up, silent) = {
            let mut c = contents.lock().unwrap();
            c.log.push(command.to_string());
            let matches = |prefix: Option<&str>| prefix.is_some_and(|p| command.starts_with(p));
            (matches(c.refuse), c.busy, matches(c.hang_up_on), c.silent)
        };
        if silent {
            continue;
        }
        if hung_up {
            return;
        }
        if command.starts_with("SELECT") {
            arrivals.borrow_and_update();
        }
        if command == "IDLE" {
            write.write_all(b"+ idling\r\n").await.ok();
            let mut done = String::new();
            loop {
                tokio::select! {
                    Ok(()) = arrivals.changed() => {
                        if contents.lock().unwrap().silent {
                            continue;
                        }
                        write.write_all(b"* 1 EXISTS\r\n").await.ok();
                    }
                    read = read.read_line(&mut done) => {
                        if read.unwrap_or(0) == 0 { return }
                        break;
                    }
                }
            }
            {
                let mut c = contents.lock().unwrap();
                c.log.push(done.trim_end().to_string());
                if c.silent {
                    continue;
                }
            }
            write
                .write_all(format!("{tag} OK done\r\n").as_bytes())
                .await
                .ok();
            continue;
        }
        let mut literal = None;
        if let Some(size) = command
            .strip_suffix('}')
            .and_then(|c| c.rsplit_once('{'))
            .and_then(|(_, size)| size.parse::<usize>().ok())
        {
            if !refused {
                write.write_all(b"+ go on\r\n").await.ok();
                let mut bytes = vec![0; size];
                if read.read_exact(&mut bytes).await.is_err() {
                    return;
                }
                read.read_line(&mut String::new()).await.ok();
                literal = Some(String::from_utf8(bytes).unwrap());
            }
        }
        let answer = if refused {
            format!(
                "{tag} NO {}refused by the test\r\n",
                if busy { "[INUSE] " } else { "" }
            )
        } else {
            let mut c = contents.lock().unwrap();
            let (data, result) = match run(&mut c, &mut selected, command, literal) {
                Some(data) => (data, "OK"),
                None => (String::new(), "NO"),
            };
            format!("{data}{tag} {result} finished\r\n")
        };
        if write.write_all(answer.as_bytes()).await.is_err() {
            return;
        }
    }
}

async fn serve_smtp(tcp: TcpStream, contents: Arc<Mutex<Contents>>) {
    let (read, mut write) = tcp.into_split();
    let mut read = BufReader::new(read);
    let mut recipients = Vec::new();
    write.write_all(b"220 ready\r\n").await.ok();
    loop {
        let mut line = String::new();
        if read.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let answer = |command: &str| {
            let forced = contents.lock().unwrap().smtp_answer;
            forced
                .filter(|(prefix, _)| command.starts_with(prefix))
                .map(|(_, answer)| answer)
        };
        let mut reply = match answer(&line) {
            Some("") => return,
            Some(forced) => forced,
            None if line.starts_with("EHLO") => "250-fake\r\n250 AUTH PLAIN LOGIN",
            None if line.starts_with("AUTH") => "235 welcome",
            None if line.starts_with("DATA") => "354 go on",
            None => "250 fine",
        };
        if let Some(to) = line.strip_prefix("RCPT TO:<") {
            recipients.extend(to.split('>').next().map(str::to_string));
        }
        if reply.starts_with("354") {
            write.write_all(b"354 go on\r\n").await.ok();
            let mut text = String::new();
            while !text.ends_with("\r\n.\r\n") {
                if read.read_line(&mut text).await.unwrap_or(0) == 0 {
                    return;
                }
            }
            loop {
                {
                    let mut c = contents.lock().unwrap();
                    c.smtp_held = c.smtp_hold;
                    if !c.smtp_hold {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            reply = match answer("the end of DATA") {
                Some("") => return,
                Some(forced) => forced,
                None => "250 accepted",
            };
            if reply.starts_with("250") {
                let recipients = std::mem::take(&mut recipients);
                contents.lock().unwrap().sent.push((recipients, text));
            }
        }
        write
            .write_all(format!("{reply}\r\n").as_bytes())
            .await
            .ok();
    }
}

fn unquote(text: &str) -> &str {
    text.trim().trim_matches('"')
}

fn in_set(set: &str, uid: u32) -> bool {
    set.split(',').any(|part| {
        let (from, to) = part.split_once(':').unwrap_or((part, part));
        (from.parse().unwrap()..=to.parse().unwrap()).contains(&uid)
    })
}

fn found(message: &Message, query: &str) -> bool {
    let after = |key: &str| query.split_once(key).map(|(_, rest)| rest);
    if let Some(day) = after("SINCE ") {
        let day = NaiveDate::parse_from_str(&day[..11], "%d-%b-%Y").unwrap();
        if DateTime::from_timestamp(message.received, 0)
            .unwrap()
            .date_naive()
            < day
        {
            return false;
        }
    }
    if let Some(id) = after("HEADER Message-ID ") {
        return message.raw.contains(unquote(id));
    }
    let raw = message.raw.to_lowercase();
    query
        .split(" TEXT ")
        .skip(1)
        .all(|term| raw.contains(&unquote(term).to_lowercase()))
}

fn run(
    contents: &mut Contents,
    selected: &mut String,
    command: &str,
    literal: Option<String>,
) -> Option<String> {
    let (verb, rest) = command.split_once(' ').unwrap_or((command, ""));
    match verb {
        "CAPABILITY" => return Some("* CAPABILITY IMAP4rev1 IDLE MOVE UIDPLUS\r\n".into()),
        "LIST" => {
            return Some(
                contents
                    .mailboxes
                    .iter()
                    .map(|m| format!("* LIST ({}) \"/\" \"{}\"\r\n", m.attributes, m.name))
                    .collect(),
            )
        }
        "SELECT" | "EXAMINE" => {
            let name = unquote(rest);
            let mailbox = contents.mailboxes.iter().find(|m| m.name == name)?;
            *selected = name.into();
            return Some(format!(
                "* {} EXISTS\r\n* OK [UIDVALIDITY {}] valid\r\n* OK [UIDNEXT {}] next\r\n",
                mailbox.messages.len(),
                mailbox.validity,
                mailbox.next_uid
            ));
        }
        "APPEND" => {
            let (name, flags) = rest.split_once(" (").unwrap_or((rest, ")"));
            let flags = flags.split(')').next()?.split(' ').map(str::to_string);
            contents
                .mailbox(unquote(name))
                .store(literal?, now(), flags.collect());
            return Some(String::new());
        }
        "UID" => {}
        _ => return Some(String::new()),
    }

    let (verb, rest) = rest.split_once(' ')?;
    if verb == "SEARCH" {
        let uids: String = contents
            .mailbox(selected)
            .messages
            .iter()
            .filter(|m| found(m, rest))
            .map(|m| format!(" {}", m.uid))
            .collect();
        return Some(format!("* SEARCH{uids}\r\n"));
    }
    let (set, rest) = rest.split_once(' ').unwrap_or((rest, ""));
    let mailbox = contents.mailbox(selected);
    match verb {
        "FETCH" => Some(
            (1..)
                .zip(&mailbox.messages)
                .filter(|(_, m)| in_set(set, m.uid))
                .map(|(n, m)| fetched(n, m, rest))
                .collect(),
        ),
        "STORE" => {
            let flag = rest.split(['(', ')']).nth(1)?.to_string();
            for m in mailbox.messages.iter_mut().filter(|m| in_set(set, m.uid)) {
                m.flags.retain(|f| *f != flag);
                if rest.starts_with('+') {
                    m.flags.push(flag.clone());
                }
            }
            Some(String::new())
        }
        "MOVE" => {
            let (moved, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut mailbox.messages)
                .into_iter()
                .partition(|m| in_set(set, m.uid));
            mailbox.messages = kept;
            let target = contents.mailbox(unquote(rest));
            for m in moved {
                target.store(m.raw, m.received, m.flags);
            }
            Some(String::new())
        }
        "EXPUNGE" => {
            mailbox
                .messages
                .retain(|m| !in_set(set, m.uid) || !m.flags.iter().any(|f| f == "\\Deleted"));
            Some(String::new())
        }
        _ => None,
    }
}

fn fetched(number: usize, m: &Message, items: &str) -> String {
    let mut out = format!("* {number} FETCH (UID {}", m.uid);
    if items.contains("FLAGS") {
        out += &format!(" FLAGS ({})", m.flags.join(" "));
    }
    if items.contains("INTERNALDATE") {
        let date = DateTime::from_timestamp(m.received, 0).unwrap();
        out += &date
            .format(" INTERNALDATE \"%d-%b-%Y %H:%M:%S +0000\"")
            .to_string();
        out += &format!(" RFC822.SIZE {}", m.raw.len());
    }
    if items.contains("HEADER") {
        let header = &m.raw[..m.raw.find("\r\n\r\n").unwrap() + 4];
        out += &format!(" BODY[HEADER] {{{}}}\r\n{header}", header.len());
    } else if items.contains("BODY") {
        out += &format!(" BODY[] {{{}}}\r\n{}", m.raw.len(), m.raw);
    }
    out + ")\r\n"
}

/// The app's state with one account on a fake server.
pub struct Client {
    pub state: Arc<AppState>,
    pub account: Account,
    events: Arc<Mutex<Vec<Event>>>,
    dir: PathBuf,
}

impl Client {
    pub fn new(server: &FakeServer) -> Self {
        let dir = db::temp_dir("client");
        let state = Arc::new(AppState::new(dir.clone()).unwrap());
        state.create_with_passphrase(PASSPHRASE).unwrap();
        let events: Arc<Mutex<Vec<Event>>> = Arc::default();
        let sink = events.clone();
        state.set_sink(Arc::new(move |event| sink.lock().unwrap().push(event)));

        let mut account = Account::sample("me@example.invalid");
        account.imap_host = HOST.into();
        account.imap_port = server.port;
        account.smtp_host = HOST.into();
        account.smtp_port = server.smtp_port;
        account.id = state
            .with_db(|c| {
                let id = store::insert_account(c, &account)?;
                secrets::set(
                    c,
                    key::KeyMode::Passphrase,
                    id,
                    &account.email,
                    "a password",
                )?;
                Ok(id)
            })
            .unwrap();
        Self {
            state,
            account,
            events,
            dir,
        }
    }

    pub async fn sync(&self) {
        sync::start(&self.state, self.account.id);
        self.until_idle().await;
    }

    pub async fn until_idle(&self) {
        self.until("sync to finish", || {
            let events = self.events.lock().unwrap();
            let last = events.iter().rev().find_map(|e| match e {
                Event::SyncStatus { state, .. } => Some(state.clone()),
                _ => None,
            });
            last.as_deref() == Some("idle")
        })
        .await;
    }

    pub async fn until(&self, what: &str, done: impl Fn() -> bool) {
        for _ in 0..1000 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "gave up waiting for {what}; events: {:?}",
            self.events.lock().unwrap()
        );
    }

    pub fn saw(&self, wanted: impl Fn(&Event) -> bool) -> bool {
        self.count(wanted) > 0
    }

    pub fn count(&self, wanted: impl Fn(&Event) -> bool) -> usize {
        let events = self.events.lock().unwrap();
        events.iter().filter(|e| wanted(e)).count()
    }

    pub fn list(&self, role: &str) -> Vec<MessageRow> {
        let query = ListQuery {
            role: Some(role.into()),
            ..Default::default()
        };
        self.state
            .with_db(|c| store::list_messages(c, &query))
            .unwrap()
    }

    pub fn subjects(&self, role: &str) -> Vec<String> {
        self.list(role).into_iter().map(|m| m.subject).collect()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        sync::stop(&self.state, self.account.id);
        std::fs::remove_dir_all(&self.dir).ok();
    }
}
