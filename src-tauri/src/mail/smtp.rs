use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use lettre::{
    address::Envelope,
    message::{
        header::{ContentTransferEncoding, ContentType, HeaderName, HeaderValue},
        Attachment, Mailbox, MessageBuilder, MultiPart, SinglePart,
    },
    transport::smtp::authentication::{Credentials, Mechanism},
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
};
use serde::{Deserialize, Serialize};

use crate::{
    accounts::Login,
    db::{key, store::Account},
    pgp::{Gpg, Protection, Recipient},
    render,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Draft {
    pub account_id: i64,
    pub to: Vec<String>,
    #[serde(default)]
    pub cc: Vec<String>,
    #[serde(default)]
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    #[serde(default)]
    pub markdown: bool,
    #[serde(default)]
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Option<String>,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub reply_to_id: Option<i64>,
    #[serde(default)]
    pub draft_id: Option<String>,
    #[serde(default)]
    pub sign: bool,
    #[serde(default)]
    pub encrypt: bool,
}

pub const FORMAT_HEADER: &str = "X-Sobre-Format";
pub const SIGN_HEADER: &str = "X-Sobre-Sign";
pub const ENCRYPT_HEADER: &str = "X-Sobre-Encrypt";

fn mailbox(text: &str) -> Result<Mailbox> {
    text.trim()
        .parse::<Mailbox>()
        .map_err(|e| anyhow!("\"{}\" is not a valid address: {e}", text.trim()))
}

pub fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("pdf") => "application/pdf",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("txt") | Some("md") | Some("log") => "text/plain",
        Some("csv") => "text/csv",
        Some("html") | Some("htm") => "text/html",
        Some("json") => "application/json",
        Some("zip") => "application/zip",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("odt") => "application/vnd.oasis.opendocument.text",
        Some("ics") => "text/calendar",
        _ => "application/octet-stream",
    }
}

fn message_id_token(id: &str) -> String {
    let id = id.trim();
    if id.starts_with('<') {
        id.to_string()
    } else {
        format!("<{id}>")
    }
}

pub fn build(account: &Account, draft: &Draft) -> Result<Message> {
    build_protected(account, draft, &Gpg::default(), &Protection::default())
}

pub fn build_protected(
    account: &Account,
    draft: &Draft,
    gpg: &Gpg,
    protection: &Protection,
) -> Result<Message> {
    if draft
        .to
        .iter()
        .chain(&draft.cc)
        .chain(&draft.bcc)
        .all(|a| a.trim().is_empty())
    {
        bail!("add at least one recipient");
    }
    let builder = recipients(headers(account, draft)?, draft, false)?;
    let content = gpg.protect(content(draft, draft.markdown)?, protection)?;
    Ok(builder.multipart(content)?)
}

pub fn build_draft(
    account: &Account,
    draft: &Draft,
    gpg: &Gpg,
    own_key: Option<&str>,
) -> Result<Message> {
    let own = account
        .email
        .parse()
        .map_err(|e| anyhow!("account address is invalid: {e}"))?;
    let builder = headers(account, draft)?
        .keep_bcc()
        .envelope(Envelope::new(None, vec![own])?);
    let mut builder = recipients(builder, draft, true)?;
    for (name, value, on) in [
        (FORMAT_HEADER, "markdown", draft.markdown),
        (SIGN_HEADER, "yes", draft.sign),
        (ENCRYPT_HEADER, "yes", draft.encrypt),
    ] {
        if on {
            builder = builder.raw_header(HeaderValue::new(
                HeaderName::new_from_ascii_str(name),
                value.into(),
            ));
        }
    }
    let protection = Protection {
        sign_with: None,
        encrypt_to: own_key.map(Recipient::visible).into_iter().collect(),
    };
    let content = gpg.protect(content(draft, false)?, &protection)?;
    Ok(builder.multipart(content)?)
}

fn recipients(
    mut builder: MessageBuilder,
    draft: &Draft,
    skip_invalid: bool,
) -> Result<MessageBuilder> {
    type Add = fn(MessageBuilder, Mailbox) -> MessageBuilder;
    let fields = [
        (&draft.to, MessageBuilder::to as Add),
        (&draft.cc, MessageBuilder::cc),
        (&draft.bcc, MessageBuilder::bcc),
    ];
    for (addresses, add) in fields {
        for address in addresses.iter().filter(|a| !a.trim().is_empty()) {
            match mailbox(address) {
                Ok(mailbox) => builder = add(builder, mailbox),
                Err(_) if skip_invalid => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(builder)
}

fn headers(account: &Account, draft: &Draft) -> Result<MessageBuilder> {
    let from_addr = account
        .email
        .parse()
        .map_err(|e| anyhow!("account address is invalid: {e}"))?;
    let name =
        (!account.display_name.trim().is_empty()).then(|| account.display_name.trim().to_string());
    let domain = account.email.rsplit('@').next().unwrap_or("localhost");

    let mut builder = Message::builder()
        .from(Mailbox::new(name, from_addr))
        .subject(draft.subject.trim())
        // The default would leak the hostname.
        .message_id(Some(format!(
            "<{}@{domain}>",
            key::to_hex(&key::random_bytes::<16>())
        )));
    if let Some(id) = draft
        .in_reply_to
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        let id = message_id_token(id);
        let references = match draft.references.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(refs) if !refs.contains(&id) => format!("{} {id}", refs.trim()),
            Some(refs) => refs.trim().to_string(),
            None => id.clone(),
        };
        builder = builder.in_reply_to(id).references(references);
    }
    Ok(builder)
}

// Other encodings let servers rewrap lines or trim spaces, which breaks signatures.
fn text_part(kind: ContentType, text: String) -> SinglePart {
    SinglePart::builder()
        .header(kind)
        .header(ContentTransferEncoding::QuotedPrintable)
        .body(text)
}

fn content(draft: &Draft, markdown: bool) -> Result<MultiPart> {
    let text = if markdown {
        let html = ammonia::clean(&render::markdown_to_html(&draft.body));
        let page = format!(
            "<!doctype html><html><body style=\"font-family:sans-serif\">{html}</body></html>"
        );
        MultiPart::alternative()
            .singlepart(text_part(ContentType::TEXT_PLAIN, draft.body.clone()))
            .singlepart(text_part(ContentType::TEXT_HTML, page))
    } else {
        MultiPart::mixed().singlepart(text_part(ContentType::TEXT_PLAIN, draft.body.clone()))
    };
    if draft.attachments.is_empty() {
        return Ok(text);
    }
    let mut mixed = MultiPart::mixed().multipart(text);
    for path in &draft.attachments {
        let path = Path::new(path);
        let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment")
            .to_string();
        let content_type = ContentType::parse(mime_for(path)).map_err(|e| anyhow!("{e}"))?;
        mixed = mixed.singlepart(Attachment::new(name).body(data, content_type));
    }
    Ok(mixed)
}

type Transport = AsyncSmtpTransport<Tokio1Executor>;

fn transport(account: &Account, login: &Login) -> Result<Transport> {
    let builder = if cfg!(test) {
        Ok(Transport::builder_dangerous(&account.smtp_host))
    } else if account.smtp_starttls {
        Transport::starttls_relay(&account.smtp_host)
    } else {
        Transport::relay(&account.smtp_host)
    }
    .map_err(|e| anyhow!("SMTP setup failed: {e}"))?
    .port(account.smtp_port);
    let builder = match login {
        Login::Password(password) => builder
            .credentials(Credentials::new(account.username.clone(), password.clone()))
            .authentication(vec![Mechanism::Plain, Mechanism::Login]),
        Login::Bearer(token) => builder
            .credentials(Credentials::new(account.username.clone(), token.clone()))
            .authentication(vec![Mechanism::Xoauth2]),
    };
    Ok(builder.build())
}

pub async fn send(account: &Account, login: &Login, message: Message) -> Result<()> {
    transport(account, login)?
        .send(message)
        .await
        .map_err(|e| anyhow!("sending failed: {e}"))?;
    Ok(())
}

#[derive(Debug)]
pub enum Failure {
    /// Worth trying again later.
    NotSent(String),
    Refused(String),
    /// The server may have taken the message before the connection broke.
    Unknown(String),
}

pub async fn deliver(
    account: &Account,
    login: &Login,
    recipients: &[String],
    raw: &[u8],
) -> Result<(), Failure> {
    let refused = |e: &dyn std::fmt::Display| Failure::Refused(e.to_string());
    let from = account.email.parse().map_err(|e| refused(&e))?;
    let to = recipients
        .iter()
        .map(|a| a.parse())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| refused(&e))?;
    let envelope = Envelope::new(Some(from), to).map_err(|e| refused(&e))?;
    let transport = transport(account, login).map_err(|e| refused(&e))?;

    // Signing in first tells a message that never left from one that may have.
    if let Err(e) = transport.test_connection().await {
        return Err(if e.is_permanent() || e.is_client() {
            Failure::Refused(e.to_string())
        } else {
            Failure::NotSent(e.to_string())
        });
    }
    match transport.send_raw(&envelope, raw).await {
        Ok(_) => Ok(()),
        Err(e) if e.is_permanent() || e.is_client() => Err(Failure::Refused(e.to_string())),
        Err(e) if e.is_transient() => Err(Failure::NotSent(e.to_string())),
        Err(e) => Err(Failure::Unknown(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::parse;

    #[test]
    fn builds_a_threaded_markdown_reply() {
        let draft = Draft {
            account_id: 1,
            to: vec!["Ana <ana@example.com>".into()],
            cc: vec!["bob@example.com".into(), "  ".into()],
            subject: "Re: Hola".into(),
            body: "Sure, **yes**.\n\n<script>alert(1)</script>".into(),
            markdown: true,
            in_reply_to: Some("abc@example.com".into()),
            references: Some("<root@example.com>".into()),
            ..Default::default()
        };
        let raw = build(&Account::sample("me@example.org"), &draft)
            .unwrap()
            .formatted();
        let msg = parse::parse(&raw).unwrap();
        let env = parse::envelope(&msg);
        assert_eq!(env.from.addr, "me@example.org");
        assert_eq!(env.to[0].addr, "ana@example.com");
        assert_eq!(env.cc.len(), 1);
        assert_eq!(env.in_reply_to.as_deref(), Some("<abc@example.com>"));
        assert_eq!(
            env.references.as_deref(),
            Some("<root@example.com> <abc@example.com>")
        );
        assert!(env.message_id.unwrap().ends_with("@example.org"));
        let html = parse::html_body(&msg).unwrap();
        assert!(html.contains("<strong>yes</strong>") && !html.contains("<script"));
        assert!(parse::text_body(&msg).unwrap().contains("**yes**"));
    }

    #[test]
    fn attaches_files_and_validates_recipients() {
        let path = std::env::temp_dir().join(format!(
            "sobre-att-{}.txt",
            key::to_hex(&key::random_bytes::<4>())
        ));
        std::fs::write(&path, b"hello attachment").unwrap();
        let draft = Draft {
            to: vec!["ana@example.com".into()],
            subject: "File".into(),
            body: "see attached".into(),
            attachments: vec![path.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let raw = build(&Account::sample("me@example.org"), &draft)
            .unwrap()
            .formatted();
        let msg = parse::parse(&raw).unwrap();
        let atts = parse::attachments(&msg);
        assert_eq!(atts.len(), 1);
        assert_eq!((atts[0].mime.as_str(), atts[0].size), ("text/plain", 16));
        std::fs::remove_file(path).ok();

        assert!(build(
            &Account::sample("me@example.org"),
            &Draft {
                subject: "x".into(),
                ..Default::default()
            }
        )
        .is_err());
        assert!(build(
            &Account::sample("me@example.org"),
            &Draft {
                to: vec!["not an address".into()],
                ..Default::default()
            }
        )
        .is_err());
    }
}
