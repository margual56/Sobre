//! OpenPGP through the system's `gpg`. Private keys stay with gpg and its agent,
//! which also asks for their passphrases.

use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    sync::Arc,
};

use anyhow::{anyhow, bail, Context, Result};
use lettre::message::{header::ContentType, MultiPart, SinglePart};
use mail_parser::{Message, MimeHeaders};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    db::key as random,
    mail::{
        parse::{self, mime_of},
        smtp::Draft,
    },
    private_file,
    state::AppState,
};

const ARMORED: &str = "-----BEGIN PGP MESSAGE-----";
/// A small encrypted file can expand to something enormous.
const MAX_PLAINTEXT: &str = "100000000";
const MAX_CACHED: usize = 32;

/// Set by the AppImage for Sobre itself; they break programs of the system.
const APPIMAGE_VARIABLES: [&str; 10] = [
    "LD_LIBRARY_PATH",
    "GTK_PATH",
    "GTK_EXE_PREFIX",
    "GTK_DATA_PREFIX",
    "GTK_THEME",
    "GTK_IM_MODULE_FILE",
    "GDK_PIXBUF_MODULE_FILE",
    "GIO_MODULE_DIR",
    "GI_TYPELIB_PATH",
    "GSETTINGS_SCHEMA_DIR",
];

/// The gpg installation to use; `home` replaces the user's keyring in tests.
#[derive(Debug, Clone, Default)]
pub struct Gpg {
    home: Option<PathBuf>,
}

struct Output {
    ok: bool,
    data: Vec<u8>,
    /// Machine-readable status lines, without their prefix.
    status: Vec<String>,
    messages: String,
}

impl Output {
    fn has(&self, keyword: &str) -> bool {
        self.fields(keyword).is_some()
    }

    /// The arguments of the first status line with this keyword.
    fn fields(&self, keyword: &str) -> Option<&str> {
        self.status
            .iter()
            .find_map(|l| match l.split_once(' ').unwrap_or((l, "")) {
                (k, rest) if k == keyword => Some(rest),
                _ => None,
            })
    }

    fn error(&self, what: &str) -> anyhow::Error {
        let reason = self
            .messages
            .lines()
            .last()
            .unwrap_or("gpg gave no reason")
            .trim_start_matches("gpg: ");
        anyhow!("{what}: {reason}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Key {
    pub fingerprint: String,
    /// The user id that carries the address looked for.
    pub name: String,
    /// The user, or somebody they trust, has confirmed who owns this key.
    pub verified: bool,
    #[serde(skip)]
    emails: Vec<(String, bool)>,
    #[serde(skip)]
    created: i64,
    #[serde(skip)]
    can_encrypt: bool,
    #[serde(skip)]
    can_sign: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureState {
    Good,
    /// Valid, but made with a key that does not carry the sender's address.
    OtherSender,
    /// The text was changed, or the signature belongs to something else.
    Bad,
    UnknownKey,
    /// Expired or revoked.
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Signature {
    pub state: SignatureState,
    pub signer: String,
    pub fingerprint: String,
    pub verified: bool,
}

/// Whether mail to some recipients can be signed and encrypted.
#[derive(Debug, Default, Serialize)]
pub struct Status {
    pub available: bool,
    pub own_key: Option<Key>,
    pub missing: Vec<String>,
    pub unverified: Vec<String>,
}

/// What the reader is told about a PGP message.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Info {
    pub encrypted: bool,
    pub error: Option<String>,
    pub signature: Option<Signature>,
}

/// A message with its PGP layers removed.
pub struct Opened {
    pub raw: Vec<u8>,
    pub info: Option<Info>,
}

/// How to protect an outgoing message.
#[derive(Debug, Clone, Default)]
pub struct Protection {
    pub sign_with: Option<String>,
    /// Fingerprints, and whether to hide them from the other recipients.
    /// Empty means the message is not encrypted.
    pub encrypt_to: Vec<(String, bool)>,
}

fn unescape(field: &str) -> String {
    // gpg writes ':' inside a field as \x3a.
    field.replace("\\x3a", ":")
}

fn email_in(user_id: &str) -> String {
    let addr = match user_id.rsplit_once('<') {
        Some((_, rest)) => rest.split('>').next().unwrap_or(""),
        None => user_id,
    };
    addr.trim().to_ascii_lowercase()
}

fn parse_keys(listing: &str) -> Vec<Key> {
    let mut keys: Vec<Key> = Vec::new();
    let mut usable = false;
    for line in listing.lines() {
        let f: Vec<&str> = line.split(':').collect();
        let field = |i: usize| f.get(i).copied().unwrap_or("");
        match field(0) {
            "pub" | "sec" => {
                // Revoked, expired, disabled, invalid.
                usable = !matches!(field(1), "r" | "e" | "d" | "i" | "n");
                if usable {
                    keys.push(Key {
                        fingerprint: String::new(),
                        name: String::new(),
                        verified: false,
                        emails: Vec::new(),
                        created: field(5).parse().unwrap_or(0),
                        can_encrypt: field(11).contains('E'),
                        can_sign: field(11).contains('S'),
                    });
                }
            }
            _ if !usable => {}
            "fpr" => {
                if let Some(key) = keys.last_mut().filter(|k| k.fingerprint.is_empty()) {
                    key.fingerprint = field(9).to_string();
                }
            }
            "uid" if !matches!(field(1), "r" | "e" | "d" | "i" | "n") => {
                if let Some(key) = keys.last_mut() {
                    let user_id = unescape(field(9));
                    key.emails
                        .push((email_in(&user_id), matches!(field(1), "f" | "u")));
                    if key.name.is_empty() {
                        key.name = user_id;
                    }
                }
            }
            _ => {}
        }
    }
    keys
}

/// The best key for an address: a verified one if there is one, then the newest.
fn pick(keys: &[Key], email: &str, usable: impl Fn(&Key) -> bool) -> Option<Key> {
    let email = email.to_ascii_lowercase();
    keys.iter()
        .filter(|k| usable(k))
        .filter_map(|k| {
            let verified = k
                .emails
                .iter()
                .filter(|(e, _)| *e == email)
                .map(|(_, v)| *v)
                .max()?;
            Some(Key {
                verified,
                ..k.clone()
            })
        })
        .max_by_key(|k| (k.verified, k.created))
}

fn check_fingerprint(fingerprint: &str) -> Result<()> {
    if fingerprint.len() < 40 || !fingerprint.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("not a key fingerprint");
    }
    Ok(())
}

/// Delete a file when done with it.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

impl Gpg {
    #[cfg(test)]
    pub fn with_home(home: PathBuf) -> Self {
        Self { home: Some(home) }
    }

    fn run(&self, args: &[&str], input: &[u8]) -> Result<Output> {
        let mut command = Command::new("gpg");
        if let Some(home) = &self.home {
            command.arg("--homedir").arg(home);
        }
        command
            .args(["--batch", "--no-tty", "--status-fd", "2"])
            // Never look keys up on the network behind the user's back.
            .args(["--no-auto-key-retrieve", "--no-auto-key-locate"])
            .args(args)
            .env("LC_ALL", "C.UTF-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in APPIMAGE_VARIABLES {
            command.env_remove(name);
        }
        let mut child = command
            .spawn()
            .map_err(|e| anyhow!("gpg could not be started: {e}"))?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let output = std::thread::scope(|scope| {
            // gpg may stop reading early; its status says why.
            scope.spawn(move || stdin.write_all(input).ok());
            child.wait_with_output()
        })
        .context("running gpg")?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let (status, messages): (Vec<&str>, Vec<&str>) =
            stderr.lines().partition(|l| l.starts_with("[GNUPG:] "));
        Ok(Output {
            ok: output.status.success(),
            data: output.stdout,
            status: status.iter().map(|l| l[9..].to_string()).collect(),
            messages: messages.join("\n"),
        })
    }

    fn run_ok(&self, args: &[&str], input: &[u8], failure: &str) -> Result<Output> {
        let out = self.run(args, input)?;
        if !out.ok {
            return Err(out.error(failure));
        }
        Ok(out)
    }

    /// Lists the whole keyring unless fingerprints are given.
    fn keys(&self, list: &str, fingerprints: &[&str]) -> Result<Vec<Key>> {
        let mut args = vec!["--with-colons", "--fixed-list-mode", list];
        args.extend(fingerprints);
        let out = self.run(&args, b"")?;
        Ok(parse_keys(&String::from_utf8_lossy(&out.data)))
    }

    pub fn own_key(&self, email: &str) -> Result<Option<Key>> {
        let keys = self.keys("--list-secret-keys", &[])?;
        Ok(pick(&keys, email, |k| k.can_sign && k.can_encrypt))
    }

    pub fn require_own_key(&self, email: &str) -> Result<Key> {
        self.own_key(email)?.ok_or_else(|| {
            anyhow!("there is no PGP key for {email}; create or import one in Settings")
        })
    }

    fn recipient_keys(&self, recipients: &[String]) -> Result<Vec<(String, Option<Key>)>> {
        let emails: Vec<String> = recipients
            .iter()
            .map(|r| email_in(r))
            .filter(|e| !e.is_empty())
            .collect();
        if emails.is_empty() {
            return Ok(Vec::new());
        }
        let keys = self.keys("--list-keys", &[])?;
        Ok(emails
            .into_iter()
            .map(|e| {
                let key = pick(&keys, &e, |k| k.can_encrypt);
                (e, key)
            })
            .collect())
    }

    pub fn status(&self, email: &str, recipients: &[String]) -> Result<Status> {
        let Ok(own_key) = self.own_key(email) else {
            return Ok(Status::default());
        };
        let mut status = Status {
            available: true,
            own_key,
            ..Default::default()
        };
        for (email, key) in self.recipient_keys(recipients)? {
            match key {
                None => status.missing.push(email),
                Some(key) if !key.verified => status.unverified.push(email),
                Some(_) => {}
            }
        }
        Ok(status)
    }

    pub fn protection(&self, email: &str, draft: &Draft) -> Result<Protection> {
        if !draft.sign && !draft.encrypt {
            return Ok(Protection::default());
        }
        let own = self.require_own_key(email)?.fingerprint;
        let mut encrypt_to = Vec::new();
        if draft.encrypt {
            let visible = [draft.to.as_slice(), &draft.cc].concat();
            // The list of keys must not give away blind copies.
            for (recipients, hidden) in [(&visible, false), (&draft.bcc, true)] {
                for (email, key) in self.recipient_keys(recipients)? {
                    let key = key.ok_or_else(|| anyhow!("there is no PGP key for {email}"))?;
                    encrypt_to.push((key.fingerprint, hidden));
                }
            }
            encrypt_to.push((own.clone(), false));
        }
        Ok(Protection {
            sign_with: draft.sign.then_some(own),
            encrypt_to,
        })
    }

    /// Returns the armored signature and the name of its hash for `micalg`.
    fn sign(&self, data: &[u8], fingerprint: &str) -> Result<(String, &'static str)> {
        check_fingerprint(fingerprint)?;
        let out = self.run_ok(
            &["--armor", "--local-user", fingerprint, "--detach-sign"],
            data,
            "signing failed",
        )?;
        let hash = match out
            .fields("SIG_CREATED")
            .and_then(|f| f.split(' ').nth(2))
            .unwrap_or("")
        {
            "8" => "pgp-sha256",
            "9" => "pgp-sha384",
            "10" => "pgp-sha512",
            other => bail!("gpg used an unexpected hash ({other})"),
        };
        Ok((String::from_utf8(out.data)?, hash))
    }

    fn encrypt(&self, data: &[u8], protection: &Protection) -> Result<String> {
        // The keys were picked by address and the user was told which ones are
        // not verified, so gpg must not refuse those.
        let mut args = vec!["--armor", "--trust-model", "always", "--encrypt"];
        for (fingerprint, hidden) in &protection.encrypt_to {
            check_fingerprint(fingerprint)?;
            args.push(if *hidden {
                "--hidden-recipient"
            } else {
                "--recipient"
            });
            args.push(fingerprint);
        }
        if let Some(own) = &protection.sign_with {
            check_fingerprint(own)?;
            args.extend(["--sign", "--local-user", own]);
        }
        let out = self.run_ok(&args, data, "encryption failed")?;
        Ok(String::from_utf8(out.data)?)
    }

    fn decrypt(&self, data: &[u8], from: &str) -> Result<(Vec<u8>, Option<Signature>)> {
        let out = self.run(&["--max-output", MAX_PLAINTEXT, "--decrypt"], data)?;
        // A bad signature also makes gpg fail, so go by the status lines. Without
        // DECRYPTION_OKAY the data was altered, cut short, or never encrypted.
        if !out.has("DECRYPTION_OKAY") || out.has("DECRYPTION_FAILED") {
            return Err(out.error("this message could not be decrypted"));
        }
        let signature = self.signature(&out, from)?;
        Ok((out.data, signature))
    }

    fn verify(&self, data: &[u8], signature: &[u8], from: &str) -> Result<Option<Signature>> {
        let name = format!("sobre-{}.sig", random::to_hex(&random::random_bytes::<8>()));
        let file = TempFile(private_file::runtime_dir().join(name));
        private_file::create(&file.0, signature)?;
        let path = file.0.to_str().ok_or_else(|| anyhow!("odd folder name"))?;
        let out = self.run(&["--verify", path, "-"], data)?;
        self.signature(&out, from)
    }

    /// Read the outcome of a signature check from gpg's status lines.
    fn signature(&self, out: &Output, from: &str) -> Result<Option<Signature>> {
        let mut states = Vec::new();
        let mut signer = String::new();
        for line in &out.status {
            let mut words = line.splitn(3, ' ');
            let state = match words.next().unwrap_or("") {
                "GOODSIG" => SignatureState::Good,
                "BADSIG" => SignatureState::Bad,
                "EXPSIG" | "EXPKEYSIG" | "REVKEYSIG" => SignatureState::Invalid,
                "ERRSIG" => SignatureState::UnknownKey,
                _ => continue,
            };
            let key_id = words.next().unwrap_or("");
            signer = match words.next() {
                Some(name) if state != SignatureState::UnknownKey => name.to_string(),
                _ => format!("key {key_id}"),
            };
            states.push(state);
        }
        // With several signatures, report the first that is not good.
        let Some(mut state) = states
            .iter()
            .find(|s| **s != SignatureState::Good)
            .or(states.first())
            .copied()
        else {
            return Ok(None);
        };
        // The last field is the main key, also when a subkey signed.
        let fingerprint = out
            .fields("VALIDSIG")
            .and_then(|f| f.split(' ').next_back())
            .unwrap_or("")
            .to_string();
        let mut verified = false;
        if state == SignatureState::Good {
            check_fingerprint(&fingerprint)?;
            let keys = self.keys("--list-keys", &[&fingerprint])?;
            match pick(&keys, from, |k| k.fingerprint == fingerprint) {
                Some(key) => verified = key.verified,
                None => state = SignatureState::OtherSender,
            }
        }
        Ok(Some(Signature {
            state,
            signer,
            fingerprint,
            verified,
        }))
    }

    /// Add keys to the keyring. Returns the names on them.
    pub fn import(&self, data: &[u8]) -> Result<Vec<String>> {
        let out = self.run(&["--import"], data)?;
        let mut fingerprints: Vec<&str> = out
            .status
            .iter()
            .filter_map(|l| l.strip_prefix("IMPORT_OK "))
            .filter_map(|l| l.split(' ').nth(1))
            .collect();
        fingerprints.dedup();
        if fingerprints.is_empty() {
            bail!("there is no PGP key in this file");
        }
        Ok(self
            .keys("--list-keys", &fingerprints)?
            .into_iter()
            .map(|k| k.name)
            .collect())
    }

    /// The public key in its text form.
    pub fn export(&self, fingerprint: &str) -> Result<Vec<u8>> {
        check_fingerprint(fingerprint)?;
        let failure = "the key could not be exported";
        let out = self.run_ok(&["--armor", "--export", fingerprint], b"", failure)?;
        if out.data.is_empty() {
            return Err(out.error(failure));
        }
        Ok(out.data)
    }

    /// Create a key pair that expires in two years. gpg asks for the passphrase.
    pub fn create_key(&self, name: &str, email: &str) -> Result<()> {
        let name: String = name
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, '<' | '>'))
            .collect();
        let user_id = format!("{} <{email}>", name.trim());
        let mut args = vec![
            "--quick-generate-key",
            "--",
            user_id.trim(),
            "default",
            "default",
            "2y",
        ];
        if self.home.is_some() {
            args.splice(0..0, ["--pinentry-mode", "loopback", "--passphrase", ""]);
        }
        self.run_ok(&args, b"", "the key could not be created")?;
        Ok(())
    }

    /// Record, for this user only, that a key belongs to the person it names.
    pub fn mark_verified(&self, fingerprint: &str) -> Result<()> {
        check_fingerprint(fingerprint)?;
        self.run_ok(
            &["--yes", "--quick-lsign-key", fingerprint],
            b"",
            "the key could not be marked as verified",
        )?;
        Ok(())
    }

    /// Sign and encrypt the content of a message (RFC 3156).
    pub fn protect(&self, content: MultiPart, protection: &Protection) -> Result<MultiPart> {
        if !protection.encrypt_to.is_empty() {
            let encrypted = self.encrypt(&content.formatted(), protection)?;
            return Ok(MultiPart::encrypted("application/pgp-encrypted".into())
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::parse("application/pgp-encrypted")?)
                        .body("Version: 1\r\n".to_string()),
                )
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::parse(
                            "application/octet-stream; name=\"encrypted.asc\"",
                        )?)
                        .body(encrypted),
                ));
        }
        let Some(own) = &protection.sign_with else {
            return Ok(content);
        };
        let formatted = content.formatted();
        // The last line break belongs to the boundary that follows the part.
        let signed = formatted.strip_suffix(b"\r\n").unwrap_or(&formatted);
        let (signature, hash) = self.sign(signed, own)?;
        Ok(
            MultiPart::signed("application/pgp-signature".into(), hash.into())
                .multipart(content)
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::parse(
                            "application/pgp-signature; name=\"signature.asc\"",
                        )?)
                        .body(signature),
                ),
        )
    }

    /// Remove the PGP layers of a message. Errors are part of the result.
    pub fn open(&self, raw: &[u8], from: &str) -> Opened {
        let mut opened = Opened {
            raw: raw.to_vec(),
            info: None,
        };
        if let Some(data) = parse::parse(raw).and_then(|m| encrypted_data(&m)) {
            let mut info = Info {
                encrypted: true,
                ..Default::default()
            };
            match self.decrypt(&data.bytes, from) {
                Ok((plain, signature)) => {
                    info.signature = signature;
                    let inner = if data.inline {
                        [
                            b"Content-Type: text/plain; charset=utf-8\r\n\r\n",
                            &plain[..],
                        ]
                        .concat()
                    } else {
                        plain
                    };
                    opened.raw = replace_content(raw, &inner);
                }
                Err(e) => info.error = Some(format!("{e:#}")),
            }
            opened.info = Some(info);
        }
        // Either the whole message is signed, or what was inside the encryption.
        if let Some((signed, signature)) = signed_parts(&opened.raw) {
            let info = opened.info.get_or_insert_default();
            match self.verify(signed, &signature, from) {
                Ok(found) => info.signature = found,
                Err(e) => info.error = Some(format!("{e:#}")),
            }
            // Show only what the signature covers.
            opened.raw = replace_content(&opened.raw, signed);
        }
        opened
    }
}

struct Encrypted {
    bytes: Vec<u8>,
    inline: bool,
}

fn encrypted_data(msg: &Message) -> Option<Encrypted> {
    let root = msg.parts.first()?;
    if mime_of(root) == "multipart/encrypted" {
        let part = msg
            .parts
            .iter()
            .find(|p| mime_of(p) == "application/octet-stream")?;
        return Some(Encrypted {
            bytes: part.contents().to_vec(),
            inline: false,
        });
    }
    let text = parse::text_body(msg)?;
    text.trim_start().starts_with(ARMORED).then(|| Encrypted {
        bytes: text.into_bytes(),
        inline: true,
    })
}

pub fn is_encrypted(msg: &Message) -> bool {
    encrypted_data(msg).is_some()
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

/// The exact bytes that a multipart/signed message signs, and the signature.
fn signed_parts(raw: &[u8]) -> Option<(&[u8], Vec<u8>)> {
    let msg = parse::parse(raw)?;
    let root = msg.parts.first()?;
    if mime_of(root) != "multipart/signed"
        || !root
            .content_type()?
            .attribute("protocol")?
            .eq_ignore_ascii_case("application/pgp-signature")
    {
        return None;
    }
    let signature = msg
        .parts
        .iter()
        .rfind(|p| mime_of(p) == "application/pgp-signature")?
        .contents()
        .to_vec();
    let boundary = format!("\r\n--{}", root.content_type()?.attribute("boundary")?);
    // The blank line that ends the headers may also start the boundary.
    let body = find(raw, b"\r\n\r\n", 0)? + 2;
    let line = find(raw, boundary.as_bytes(), body)?;
    let start = find(raw, b"\r\n", line + boundary.len())? + 2;
    let end = find(raw, boundary.as_bytes(), start)?;
    Some((&raw[start..end], signature))
}

/// Keep the message's own headers and put other content under them.
fn replace_content(raw: &[u8], content: &[u8]) -> Vec<u8> {
    let end = find(raw, b"\r\n\r\n", 0).map_or(raw.len(), |i| i + 2);
    let mut out = Vec::with_capacity(end + content.len());
    let mut keep = true;
    for line in raw[..end].split_inclusive(|b| *b == b'\n') {
        // Folded lines follow the header they belong to.
        if !line.starts_with(b" ") && !line.starts_with(b"\t") {
            let name = String::from_utf8_lossy(line).to_ascii_lowercase();
            keep = !name.starts_with("content-") && !name.starts_with("mime-version");
        }
        if keep {
            out.extend_from_slice(line);
        }
    }
    out.extend_from_slice(b"MIME-Version: 1.0\r\n");
    out.extend_from_slice(content);
    out
}

/// The readable form of a stored message. Decrypted text is kept in memory only.
pub async fn readable(state: &Arc<AppState>, raw: Vec<u8>) -> Result<Arc<Opened>> {
    let from = parse::parse(&raw).and_then(|m| {
        let protected = is_encrypted(&m)
            || m.parts
                .first()
                .is_some_and(|p| mime_of(p) == "multipart/signed");
        protected.then(|| parse::envelope(&m).from.addr)
    });
    let Some(from) = from else {
        return Ok(Arc::new(Opened { raw, info: None }));
    };
    let digest: [u8; 32] = Sha256::digest(&raw).into();
    // One at a time, so that gpg asks for a passphrase only once.
    let _turn = state.pgp_turn.lock().await;
    if let Some(opened) = state.opened_pgp.lock().unwrap().get(&digest) {
        return Ok(opened.clone());
    }
    let opened =
        tokio::task::spawn_blocking(move || Arc::new(Gpg::default().open(&raw, &from))).await?;
    // The store may have been locked while gpg was waiting for an answer.
    if !state.is_unlocked() {
        bail!("the mail store is locked");
    }
    let mut cache = state.opened_pgp.lock().unwrap();
    if cache.len() >= MAX_CACHED {
        cache.clear();
    }
    cache.insert(digest, opened.clone());
    Ok(opened)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::store::Account, mail::smtp};

    struct Home(PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            Command::new("gpgconf")
                .arg("--homedir")
                .arg(&self.0)
                .args(["--kill", "all"])
                .status()
                .ok();
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn home() -> (Home, Gpg) {
        use std::os::unix::fs::DirBuilderExt;
        // Socket paths have a length limit, so keep this one short.
        let dir = PathBuf::from("/tmp").join(format!(
            "sobre-gpg-{}",
            random::to_hex(&random::random_bytes::<4>())
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        (Home(dir.clone()), Gpg::with_home(dir))
    }

    fn account(email: &str) -> Account {
        Account {
            id: 1,
            email: email.into(),
            display_name: "Ana".into(),
            imap_host: String::new(),
            imap_port: 993,
            smtp_host: String::new(),
            smtp_port: 465,
            smtp_starttls: false,
            username: String::new(),
            auth_kind: "password".into(),
            oauth_provider: None,
            signature: String::new(),
        }
    }

    const TEXT: &str = "Hola señor,  \nFrom here on: it's a secret.\n\n-- \nAna";

    fn message(gpg: &Gpg, protection: &Protection) -> Vec<u8> {
        let draft = smtp::Draft {
            to: vec!["bob@example.com".into()],
            subject: "Plans".into(),
            body: TEXT.into(),
            ..Default::default()
        };
        smtp::build_protected(&account("ana@example.com"), &draft, gpg, protection)
            .unwrap()
            .formatted()
    }

    fn text(opened: &Opened) -> String {
        parse::text_body(&parse::parse(&opened.raw).unwrap())
            .unwrap()
            .replace("\r\n", "\n")
    }

    #[test]
    fn signs_encrypts_and_reads_back() {
        let (_guard, ana) = home();
        if ana.own_key("ana@example.com").is_err() {
            eprintln!("gpg is not installed; skipped");
            return;
        }
        ana.create_key("Ana", "ana@example.com").unwrap();
        let ana_key = ana.own_key("ANA@example.com").unwrap().unwrap();
        assert!(ana_key.verified);
        assert!(ana.own_key("a@example.com").unwrap().is_none());

        let (_guard, bob) = home();
        bob.create_key("Bob", "bob@example.com").unwrap();
        let bob_key = bob.own_key("bob@example.com").unwrap().unwrap();
        let names = ana
            .import(&bob.export(&bob_key.fingerprint).unwrap())
            .unwrap();
        assert_eq!(names, ["Bob <bob@example.com>"]);
        assert!(ana.import(b"nothing here").is_err());
        let recipients = ["Bob <bob@example.com>".into(), "eve@example.com".into()];
        let status = ana.status("ana@example.com", &recipients).unwrap();
        assert!(status.available && status.own_key.as_ref() == Some(&ana_key));
        assert_eq!(status.unverified, ["bob@example.com"]);
        assert_eq!(status.missing, ["eve@example.com"]);

        let sign = Protection {
            sign_with: Some(ana_key.fingerprint.clone()),
            encrypt_to: Vec::new(),
        };
        let signed = message(&ana, &sign);
        let state = |opened: &Opened| {
            let signature = opened.info.as_ref().unwrap().signature.as_ref().unwrap();
            (signature.state, signature.verified)
        };

        // Bob does not have the key, then has it, then checks it.
        let opened = bob.open(&signed, "ana@example.com");
        assert_eq!(state(&opened), (SignatureState::UnknownKey, false));
        assert_eq!(text(&opened), TEXT);
        bob.import(&ana.export(&ana_key.fingerprint).unwrap())
            .unwrap();
        let check = |raw: &[u8], from: &str| state(&bob.open(raw, from));
        assert_eq!(
            check(&signed, "ana@example.com"),
            (SignatureState::Good, false)
        );
        bob.mark_verified(&ana_key.fingerprint).unwrap();
        assert_eq!(
            check(&signed, "ana@example.com"),
            (SignatureState::Good, true)
        );
        assert_eq!(
            check(&signed, "eve@example.com").0,
            SignatureState::OtherSender
        );

        let changed = String::from_utf8(signed.clone())
            .unwrap()
            .replace("secret", "public");
        assert_eq!(
            check(changed.as_bytes(), "ana@example.com").0,
            SignatureState::Bad
        );

        // A part added after the signed one must not be shown as signed.
        let raw = String::from_utf8(signed).unwrap();
        let boundary = raw
            .split("boundary=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let first = format!("--{boundary}\r\nContent-Type: application/pgp-signature");
        assert!(raw.contains(&first));
        let added = raw.replace(
            &first,
            &format!("--{boundary}\r\nContent-Type: text/html\r\n\r\n<b>injected</b>\r\n{first}"),
        );
        let opened = bob.open(added.as_bytes(), "ana@example.com");
        assert!(!String::from_utf8_lossy(&opened.raw).contains("injected"));

        let mut draft = smtp::Draft {
            bcc: recipients[..1].to_vec(),
            sign: true,
            encrypt: true,
            ..Default::default()
        };
        let both = ana.protection("ana@example.com", &draft).unwrap();
        assert_eq!(both.sign_with.as_ref(), Some(&ana_key.fingerprint));
        assert_eq!(
            both.encrypt_to,
            [
                (bob_key.fingerprint.clone(), true),
                (ana_key.fingerprint.clone(), false)
            ]
        );
        draft.cc = recipients.to_vec();
        assert!(ana.protection("ana@example.com", &draft).is_err());
        let encrypted = message(&ana, &both);
        assert!(!String::from_utf8_lossy(&encrypted).contains("secret"));
        assert!(is_encrypted(&parse::parse(&encrypted).unwrap()));
        for gpg in [&ana, &bob] {
            let opened = gpg.open(&encrypted, "ana@example.com");
            let info = opened.info.as_ref().unwrap();
            assert!(info.encrypted && info.error.is_none());
            assert_eq!(state(&opened), (SignatureState::Good, true));
            assert_eq!(text(&opened), TEXT);
            let msg = parse::parse(&opened.raw).unwrap();
            assert_eq!(msg.subject(), Some("Plans"));
        }

        // Without the key, or with altered data, nothing is shown.
        let (_guard, eve) = home();
        assert!(eve.open(&encrypted, "").info.unwrap().error.is_some());
        let armored = bob.encrypt(b"inline text", &both_for(&bob_key)).unwrap();
        let mut broken = armored.clone().into_bytes();
        let middle = broken.len() / 2;
        broken[middle] = if broken[middle] == b'A' { b'B' } else { b'A' };
        let inline = |body: &[u8]| [b"From: ana@example.com\r\n\r\n", body].concat();
        let opened = bob.open(&inline(&broken), "ana@example.com");
        assert!(opened.info.as_ref().unwrap().error.is_some());
        let opened = bob.open(&inline(armored.as_bytes()), "ana@example.com");
        assert_eq!(text(&opened), "inline text");
    }

    fn both_for(key: &Key) -> Protection {
        Protection {
            sign_with: None,
            encrypt_to: vec![(key.fingerprint.clone(), false)],
        }
    }

    #[test]
    fn unusable_keys_are_skipped() {
        let listing = "pub:e:255:22:AAAA:1:2::-:::scESC:::::ed25519:::0:\n\
                       fpr:::::::::1111:\nuid:e::::1::X::Old <a@b.c>::::::::::0:\n\
                       pub:f:255:22:BBBB:5:::-:::scESC:::::ed25519:::0:\n\
                       fpr:::::::::2222:\nuid:-::::5::X::A\\x3a B <A@b.c>::::::::::0:\n\
                       uid:r::::5::X::Gone <gone@b.c>::::::::::0:\n\
                       sub:f:255:18:CCCC:5::::::e:::::cv25519::\nfpr:::::::::3333:\n";
        let keys = parse_keys(listing);
        let key = pick(&keys, "a@b.c", |k| k.can_encrypt).unwrap();
        assert_eq!(
            (key.fingerprint.as_str(), key.name.as_str()),
            ("2222", "A: B <A@b.c>")
        );
        assert!(!key.verified);
        assert!(pick(&keys, "gone@b.c", |_| true).is_none());
    }
}
