//! Reading and changing a mailbox over IMAP.

use std::{collections::HashSet, fmt::Debug, sync::Arc, time::Duration};

use async_imap::{
    Client, Session,
    error::Error,
    extensions::idle::IdleResponse,
    imap_proto::{
        AttributeValue, MailboxDatum, NameAttribute, Response, ResponseCode,
        Status,
    },
};
use base64::{Engine as _, alphabet::Alphabet, engine};
use time::{Date, OffsetDateTime, macros::format_description};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};
use tokio_rustls::{TlsConnector, rustls};

use super::config::{FolderNames, ImapConfig};

/// How long the server may take over a command, or over a batch of emails.
const TIMEOUT: Duration = Duration::from_secs(60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(300);

/// Emails that are larger are only read up to here, which leaves out most
/// attachments but hardly any text.
const MAX_EMAIL_BYTES: u32 = 1024 * 1024;
/// How much to read of headers, which are read for many emails at once.
const MAX_HEADER_BYTES: u32 = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ImapError {
    #[error("couldn't connect: {0}")]
    Connect(String),
    #[error("couldn't log in: {0}")]
    Login(String),
    #[error("the server took too long to answer")]
    Timeout,
    #[error("the server doesn't list an inbox")]
    NoInbox,
    // Those errors have everything that was read, such as emails
    #[error("{}", if is_unreadable(.0) {
        "the server's answer can't be read".into()
    } else {
        format!("{:.300}", .0.to_string())
    })]
    Imap(#[from] Error),
}

impl ImapError {
    /// Whether the server answered that it won't do it, which leaves the
    /// connection usable.
    pub fn is_refusal(&self) -> bool {
        matches!(self, Self::Imap(Error::No(_) | Error::Bad(_)))
    }
}

fn is_unreadable(error: &Error) -> bool {
    match error {
        Error::Parse(_) => true,
        // Responses that the parser refuses
        Error::Io(error) => {
            error.kind() == std::io::ErrorKind::Other
                || error.kind() == std::io::ErrorKind::InvalidData
        }
        _ => false,
    }
}

type ImapResult<T> = Result<T, ImapError>;

trait Stream: AsyncRead + AsyncWrite + Unpin + Send + Debug {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + Debug> Stream for T {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderKind {
    Inbox,
    Sent,
    Drafts,
    Archive,
    /// Has every email, along with the folders it is in.
    All,
    Other,
    /// Left out, along with the folders in it: drafts, spam, and trash.
    Excluded,
    /// Can't be opened, or shows emails that are in other folders.
    Unused,
}

#[derive(Clone, Debug)]
pub struct Folder {
    /// As the server spells it.
    pub name: String,
    /// As people read it.
    pub title: String,
    pub kind: FolderKind,
}

/// The state of a folder's recent emails.
pub struct FolderState {
    pub uid_validity: u32,
    pub uids: HashSet<u32>,
    pub seen: HashSet<u32>,
}

pub struct Headers {
    pub uid: u32,
    pub raw: Vec<u8>,
}

pub struct RawEmail {
    pub received_at: OffsetDateTime,
    pub raw: Vec<u8>,
    /// Whether `raw` is only the start of the email.
    pub is_cut_off: bool,
}

pub struct Connection {
    session: Session<Box<dyn Stream>>,
    can_idle: bool,
    /// Whether the server says what folders are for if it is asked to.
    has_special_use: bool,
    /// Whether the folders in the config were looked for.
    has_checked_names: bool,
}

async fn limited<T, E: Into<ImapError>>(
    timeout: Duration,
    future: impl Future<Output = Result<T, E>>,
) -> ImapResult<T> {
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| ImapError::Timeout)?
        .map_err(Into::into)
}

impl Connection {
    pub async fn open(config: &ImapConfig, address: &str) -> ImapResult<Self> {
        let password = tokio::fs::read_to_string(&config.password_file)
            .await
            .map_err(|error| {
            ImapError::Login(format!(
                "can't read `{}`: {error}",
                config.password_file.display()
            ))
        })?;
        let stream = limited(TIMEOUT, connect(config)).await?;
        let mut client = Client::new(stream);
        limited(TIMEOUT, async {
            client.read_response().await?.ok_or(Error::ConnectionLost)
        })
        .await?;
        let username = config.username.as_deref().unwrap_or(address);
        let mut session = limited(TIMEOUT, async {
            client
                .login(username, password.trim_end_matches(['\r', '\n']))
                .await
                .map_err(|(error, _)| match error {
                    Error::No(reason) | Error::Bad(reason) => {
                        ImapError::Login(reason)
                    }
                    error => error.into(),
                })
        })
        .await?;
        let capabilities = limited(TIMEOUT, session.capabilities()).await?;
        Ok(Self {
            can_idle: capabilities.has_str("IDLE"),
            has_special_use: capabilities.has_str("SPECIAL-USE")
                && capabilities.has_str("LIST-EXTENDED"),
            has_checked_names: false,
            session,
        })
    }

    /// The folders, without spam and trash.
    pub async fn folders(
        &mut self,
        names: &FolderNames,
    ) -> ImapResult<Vec<Folder>> {
        let mut excluded = Vec::new();
        let mut command = String::from("LIST \"\" \"*\"");
        if self.has_special_use {
            command.push_str(" RETURN (SPECIAL-USE)");
        }
        let mut folders = self
            .run(TIMEOUT, command, |response| {
                let Response::MailboxData(MailboxDatum::List(list)) = response
                else {
                    return None;
                };
                // The library leaves the escaping of quoted names in
                let name =
                    list.name.replace("\\\\", "\\").replace("\\\"", "\"");
                let title = decode_folder_name(&name);
                let delimiter = list
                    .delimiter
                    .as_deref()
                    .map(|delimiter| delimiter.replace("\\\\", "\\"));
                let delimiter = delimiter.as_deref();
                let kind = if names.excluded.contains(&title) {
                    FolderKind::Excluded
                } else if names.sent.as_ref() == Some(&title) {
                    FolderKind::Sent
                } else if names.drafts.as_ref() == Some(&title) {
                    FolderKind::Drafts
                } else if names.archive.as_ref() == Some(&title) {
                    FolderKind::Archive
                } else {
                    folder_kind(&title, delimiter, &list.name_attributes)
                };
                if let FolderKind::Drafts | FolderKind::Excluded = kind
                    && let Some(delimiter) = delimiter
                {
                    excluded.push(format!("{name}{delimiter}"));
                }
                Some(Folder { name, title, kind })
            })
            .await?;
        if !std::mem::replace(&mut self.has_checked_names, true) {
            let names = names
                .excluded
                .iter()
                .chain(&names.sent)
                .chain(&names.drafts)
                .chain(&names.archive);
            for name in names {
                if !folders.iter().any(|folder| folder.title == *name) {
                    log::warn!("The mailbox has no folder `{name}`");
                }
            }
        }
        folders.retain(|folder| {
            !matches!(folder.kind, FolderKind::Excluded | FolderKind::Unused)
                && !excluded.iter().any(|name| folder.name.starts_with(name))
        });
        Ok(folders)
    }

    /// Run a command, and collect what is in its responses. The library's own
    /// methods take a connection that ends early, and some also a refusal, for
    /// having no more of them.
    async fn run<T>(
        &mut self,
        timeout: Duration,
        command: String,
        read: impl FnMut(&Response) -> Option<T>,
    ) -> ImapResult<Vec<T>> {
        self.run_with(timeout, command, None, read).await
    }

    /// Run a command that may end with the size of a text, which is sent once
    /// the server asks for it.
    async fn run_with<T>(
        &mut self,
        timeout: Duration,
        command: String,
        mut text: Option<&str>,
        mut read: impl FnMut(&Response) -> Option<T>,
    ) -> ImapResult<Vec<T>> {
        limited(timeout, async {
            let id = self.session.run_command(command).await?;
            let mut found = Vec::new();
            while let Some(response) = self.session.read_response().await? {
                let response = response.parsed();
                match response {
                    Response::Done {
                        tag,
                        status,
                        outcome,
                    } if *tag == id => {
                        let reason = || {
                            let reason = outcome.information.as_deref();
                            reason.unwrap_or("no reason given").to_string()
                        };
                        return match status {
                            Status::Ok => Ok(found),
                            Status::No => Err(Error::No(reason())),
                            _ => Err(Error::Bad(reason())),
                        };
                    }
                    Response::Continue { .. } => {
                        if let Some(text) = text.take() {
                            self.session.run_command_untagged(text).await?;
                        }
                    }
                    response => found.extend(read(response)),
                }
            }
            Err(Error::ConnectionLost)
        })
        .await
    }

    /// Open a folder with `SELECT`, or `EXAMINE` to only read it, returning how
    /// many emails it has and what its UIDs are valid for.
    async fn open_with(
        &mut self,
        command: &str,
        folder: &str,
    ) -> ImapResult<(u32, u32)> {
        let name = quoted(folder)?;
        let mut exists = None;
        let mut uid_validity = None;
        self.run(TIMEOUT, format!("{command} {name}"), |response| {
            match response {
                Response::MailboxData(MailboxDatum::Exists(count)) => {
                    exists = Some(*count);
                }
                Response::Data { outcome, .. } => {
                    if let Some(ResponseCode::UidValidity(validity)) =
                        outcome.code
                    {
                        uid_validity = Some(validity);
                    }
                }
                _ => {}
            }
            None::<()>
        })
        .await?;
        exists.zip(uid_validity).ok_or_else(|| {
            Error::Bad("the server didn't say what is in it".into()).into()
        })
    }

    /// Open a folder and find its emails that arrived since a date.
    pub async fn open_folder(
        &mut self,
        folder: &Folder,
        since: Date,
    ) -> ImapResult<FolderState> {
        let (exists, uid_validity) =
            self.open_with("EXAMINE", &folder.name).await?;
        let since = since
            .format(format_description!(
                "[day padding:none]-[month repr:short]-[year]"
            ))
            .expect("dates have what the format needs");
        let mut uids = HashSet::new();
        let mut seen = HashSet::new();
        // Some servers refuse to search an empty folder
        if exists > 0 {
            // Folders with every email have drafts too
            let query = format!("SINCE {since} UNDELETED UNDRAFT");
            seen = self.search(&format!("{query} SEEN")).await?;
            uids = self.search(&query).await?;
        }
        Ok(FolderState {
            uid_validity,
            uids,
            seen,
        })
    }

    async fn search(&mut self, query: &str) -> ImapResult<HashSet<u32>> {
        let found = self
            .run(TIMEOUT, format!("UID SEARCH {query}"), |response| {
                match response {
                    Response::MailboxData(MailboxDatum::Search(uids)) => {
                        Some(uids.clone())
                    }
                    _ => None,
                }
            })
            .await?;
        Ok(found.into_iter().flatten().collect())
    }

    /// The headers of emails in the open folder. Emails that are gone are
    /// left out.
    pub async fn headers(&mut self, uids: &[u32]) -> ImapResult<Vec<Headers>> {
        let query = format!("(UID BODY.PEEK[HEADER]<0.{MAX_HEADER_BYTES}>)");
        self.fetch(uids, &query, |values| {
            Some(Headers {
                uid: find(values, |value| match value {
                    AttributeValue::Uid(uid) => Some(*uid),
                    _ => None,
                })?,
                raw: find(values, body_section)?,
            })
        })
        .await
    }

    /// An email in the open folder, unless it is gone.
    pub async fn email(
        &mut self,
        headers: &Headers,
    ) -> ImapResult<Option<RawEmail>> {
        let query =
            format!("(UID INTERNALDATE BODY.PEEK[]<0.{MAX_EMAIL_BYTES}>)");
        let emails = self
            .fetch(&[headers.uid], &query, |values| {
                let received_at = find(values, |value| match value {
                    AttributeValue::InternalDate(date) => parse_date(date),
                    _ => None,
                })?;
                let mut raw = find(values, body_section)?;
                // Some servers send more than they are asked for
                raw.truncate(MAX_EMAIL_BYTES as usize);
                Some(RawEmail {
                    // Later emails can't be posted before one from the future
                    received_at: received_at.min(OffsetDateTime::now_utc()),
                    is_cut_off: raw.len() >= MAX_EMAIL_BYTES as usize,
                    raw,
                })
            })
            .await?;
        Ok(emails.into_iter().next())
    }

    /// Save an email in a folder, unless it already has one with the same ID.
    pub async fn save(
        &mut self,
        folder: &str,
        header_id: &str,
        content: &str,
        flags: &str,
    ) -> ImapResult<()> {
        let (exists, _) = self.open_with("EXAMINE", folder).await?;
        let query = format!("HEADER Message-ID \"{header_id}\"");
        if exists == 0 || self.search(&query).await?.is_empty() {
            let size = content.len();
            let command =
                format!("APPEND {} {flags} {{{size}}}", quoted(folder)?);
            self.run_with(
                FETCH_TIMEOUT,
                command,
                Some(content),
                |_| None::<()>,
            )
            .await?;
        }
        Ok(())
    }

    /// Open a folder to change it, returning what its UIDs are valid for.
    pub async fn select(&mut self, folder: &str) -> ImapResult<u32> {
        let (_, uid_validity) = self.open_with("SELECT", folder).await?;
        Ok(uid_validity)
    }

    /// Move emails from the open folder to another, or copy them. Some servers
    /// can move them without saying so, such as iCloud's.
    pub async fn move_emails(
        &mut self,
        uids: &[u32],
        to: &str,
        keep: bool,
    ) -> ImapResult<()> {
        let command = if keep { "COPY" } else { "MOVE" };
        let command =
            format!("UID {command} {} {}", uid_set(uids), quoted(to)?);
        self.run(TIMEOUT, command, |_| None::<()>).await?;
        Ok(())
    }

    /// Responses without what `read` needs are left out, since servers can
    /// also tell about other changes to emails in them.
    async fn fetch<T>(
        &mut self,
        uids: &[u32],
        query: &str,
        mut read: impl FnMut(&[AttributeValue]) -> Option<T>,
    ) -> ImapResult<Vec<T>> {
        let command = format!("UID FETCH {} {query}", uid_set(uids));
        self.run(FETCH_TIMEOUT, command, |response| match response {
            Response::Fetch(_, values) => read(values),
            _ => None,
        })
        .await
    }

    /// Wait for something to change in a folder, or at most for `timeout`,
    /// returning whether it did. Servers that can't tell are only given the
    /// time.
    pub async fn wait(
        mut self,
        folder: &Folder,
        timeout: Duration,
    ) -> ImapResult<(Self, bool)> {
        if !self.can_idle {
            tokio::time::sleep(timeout).await;
            return Ok((self, false));
        }
        self.open_with("EXAMINE", &folder.name).await?;
        let mut idle = self.session.idle();
        limited(TIMEOUT, idle.init()).await?;
        let (response, _interrupt) = idle.wait_with_timeout(timeout);
        // The timeout given starts again with each keepalive
        let changed = match tokio::time::timeout(timeout, response).await {
            Err(_) | Ok(Ok(IdleResponse::Timeout)) => false,
            Ok(Ok(IdleResponse::NewData(_))) => true,
            Ok(Ok(IdleResponse::ManualInterrupt)) => {
                return Err(Error::ConnectionLost.into());
            }
            Ok(Err(error)) => return Err(error.into()),
        };
        self.session = limited(TIMEOUT, idle.done()).await?;
        Ok((self, changed))
    }
}

async fn connect(config: &ImapConfig) -> ImapResult<Box<dyn Stream>> {
    let failed = |error: std::io::Error| ImapError::Connect(error.to_string());
    let stream = TcpStream::connect((&*config.host, config.port))
        .await
        .map_err(failed)?;
    if config.insecure {
        return Ok(Box::new(stream));
    }
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.into(),
    };
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| ImapError::Connect(error.to_string()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(config.host.clone())
        .map_err(|error| ImapError::Connect(error.to_string()))?;
    let stream = TlsConnector::from(Arc::new(tls))
        .connect(name, stream)
        .await
        .map_err(failed)?;
    Ok(Box::new(stream))
}

/// A folder's name as a part of a command.
fn quoted(folder: &str) -> ImapResult<String> {
    if folder.contains(|c: char| c.is_control()) {
        return Err(Error::No("its name can't be sent".into()).into());
    }
    let name = folder.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{name}\""))
}

fn find<T>(
    values: &[AttributeValue],
    read: impl Fn(&AttributeValue) -> Option<T>,
) -> Option<T> {
    values.iter().find_map(read)
}

fn body_section(value: &AttributeValue) -> Option<Vec<u8>> {
    match value {
        AttributeValue::BodySection {
            data: Some(data), ..
        } => Some(data.to_vec()),
        _ => None,
    }
}

/// Parse a time such as ` 5-Dec-2026 09:30:00 +0100`.
fn parse_date(date: &str) -> Option<OffsetDateTime> {
    let format = format_description!(
        "[day padding:none]-[month repr:short]-[year] [hour]:[minute]:[second] [offset_hour sign:mandatory][offset_minute]"
    );
    OffsetDateTime::parse(date.trim(), format).ok()
}

/// UIDs as a set, such as `1:3,5`.
fn uid_set(uids: &[u32]) -> String {
    let mut uids = uids.to_vec();
    uids.sort_unstable();
    uids.chunk_by(|a, b| a.checked_add(1) == Some(*b))
        .map(|run| match run {
            [first, .., last] => format!("{first}:{last}"),
            _ => run[0].to_string(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// What a folder is for. Servers that don't say are judged by the names that
/// mail clients commonly use.
fn folder_kind(
    title: &str,
    delimiter: Option<&str>,
    attributes: &[NameAttribute],
) -> FolderKind {
    if title.eq_ignore_ascii_case("INBOX") {
        return FolderKind::Inbox;
    }
    let known = attributes.iter().find_map(|attribute| match attribute {
        NameAttribute::Drafts => Some(FolderKind::Drafts),
        NameAttribute::Junk | NameAttribute::Trash => {
            Some(FolderKind::Excluded)
        }
        NameAttribute::Flagged => Some(FolderKind::Unused),
        NameAttribute::Extension(name)
            if name.eq_ignore_ascii_case("\\important") =>
        {
            Some(FolderKind::Unused)
        }
        NameAttribute::Sent => Some(FolderKind::Sent),
        NameAttribute::All => Some(FolderKind::All),
        NameAttribute::Archive => Some(FolderKind::Archive),
        _ => None,
    });
    let name = title.to_lowercase();
    let name = delimiter
        .and_then(|delimiter| {
            name.strip_prefix("inbox")?.strip_prefix(delimiter)
        })
        .unwrap_or(&name);
    let kind = known.unwrap_or(match name {
        "trash" | "bin" | "deleted" | "deleted items" | "deleted messages"
        | "junk" | "junk email" | "junk e-mail" | "spam" | "bulk"
        | "bulk mail" => FolderKind::Excluded,
        "drafts" | "draft" => FolderKind::Drafts,
        "archive" | "archives" => FolderKind::Archive,
        "sent" | "sent items" | "sent messages" | "sent mail" => {
            FolderKind::Sent
        }
        _ => FolderKind::Other,
    });
    let cannot_open = attributes.iter().any(|attribute| match attribute {
        NameAttribute::NoSelect => true,
        NameAttribute::Extension(name) => {
            name.eq_ignore_ascii_case("\\nonexistent")
        }
        _ => false,
    });
    match kind {
        _ if !cannot_open => kind,
        FolderKind::Drafts | FolderKind::Excluded => FolderKind::Excluded,
        _ => FolderKind::Unused,
    }
}

/// Folder names are in a variant of UTF-7 (RFC 3501, section 5.1.3). Names
/// that aren't valid stay as they are.
fn decode_folder_name(name: &str) -> String {
    decode_utf7(name).unwrap_or_else(|| name.into())
}

fn decode_utf7(name: &str) -> Option<String> {
    let alphabet = Alphabet::new(
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,",
    )
    .ok()?;
    let base64 =
        engine::GeneralPurpose::new(&alphabet, engine::general_purpose::NO_PAD);
    let mut decoded = String::new();
    let mut rest = name;
    while let Some((text, encoded)) = rest.split_once('&') {
        decoded.push_str(text);
        let (encoded, after) = encoded.split_once('-')?;
        rest = after;
        if encoded.is_empty() {
            decoded.push('&');
            continue;
        }
        let units = base64
            .decode(encoded)
            .ok()?
            .chunks(2)
            .map(|unit| Some(u16::from_be_bytes(unit.try_into().ok()?)))
            .collect::<Option<Vec<_>>>()?;
        decoded.push_str(&String::from_utf16(&units).ok()?);
    }
    decoded.push_str(rest);
    Some(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uid_sets_join_runs() {
        assert_eq!(
            uid_set(&[5, 1, 2, 3, 9, 8, u32::MAX]),
            "1:3,5,8:9,4294967295"
        );
        assert_eq!(uid_set(&[7]), "7");
    }

    #[test]
    fn dates_are_parsed() {
        for (date, timestamp) in [
            (" 5-Dec-2026 09:30:00 +0100", 1796459400),
            ("05-Dec-2026 09:30:00 +0100", 1796459400),
            ("25-Dec-2026 00:00:00 -0330", 1798169400),
        ] {
            assert_eq!(
                parse_date(date).map(OffsetDateTime::unix_timestamp),
                Some(timestamp),
                "{date}"
            );
        }
    }

    #[test]
    fn folder_names_are_decoded() {
        assert_eq!(decode_folder_name("Entw&APw-rfe"), "Entwürfe");
        assert_eq!(decode_folder_name("R&-D"), "R&D");
        assert_eq!(decode_folder_name("&2D3eAA-"), "\u{1f600}");
        for invalid in ["a&b", "&AA-", "&2D0-"] {
            assert_eq!(decode_folder_name(invalid), invalid);
        }
    }

    #[test]
    fn folders_are_told_apart() {
        let kind = |title: &str, attributes: &[NameAttribute]| {
            folder_kind(title, Some("."), attributes)
        };
        use FolderKind::*;
        let no_select = NameAttribute::NoSelect;
        for (title, attributes, expected) in [
            ("Inbox", vec![], Inbox),
            ("[Gmail]", vec![no_select.clone()], Unused),
            ("[Gmail]/Spam", vec![NameAttribute::Junk], Excluded),
            ("[Gmail]/All Mail", vec![NameAttribute::All], All),
            ("INBOX.Trash", vec![no_select], Excluded),
            ("Papierkorb", vec![NameAttribute::Trash], Excluded),
            ("INBOX.Sent", vec![], Sent),
            ("Entwürfe", vec![NameAttribute::Drafts], Drafts),
            ("INBOX.Archive", vec![], Archive),
            ("Work.Drafts", vec![], Other),
        ] {
            assert_eq!(kind(title, &attributes), expected, "{title}");
        }
    }
}
