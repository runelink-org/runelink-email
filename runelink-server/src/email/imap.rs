//! Reading a mailbox over IMAP. Folders are only opened read-only.

use std::{collections::HashSet, fmt::Debug, sync::Arc, time::Duration};

use async_imap::{
    Client, Session,
    extensions::idle::IdleResponse,
    imap_proto::{BodyStructure, NameAttribute},
    types::Fetch,
};
use base64::{Engine as _, alphabet::Alphabet, engine};
use futures_util::TryStreamExt;
use mail_parser::MessageParser;
use time::{Date, OffsetDateTime, macros::format_description};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};
use tokio_rustls::{TlsConnector, rustls};

use super::{config::ImapConfig, parse::Attachment};

/// How long the server may take over a command, or over a batch of emails.
const TIMEOUT: Duration = Duration::from_secs(60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(300);

/// Emails that are larger are only read up to here, which leaves out most
/// attachments but hardly any text.
const MAX_EMAIL_BYTES: u32 = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ImapError {
    #[error("couldn't connect: {0}")]
    Connect(String),
    #[error("couldn't log in: {0}")]
    Login(String),
    #[error("the server took too long to answer")]
    Timeout,
    #[error("{0}")]
    Imap(#[from] async_imap::error::Error),
}

impl ImapError {
    /// Whether the server answered that it won't do it.
    pub fn is_refusal(&self) -> bool {
        matches!(self, Self::Imap(async_imap::error::Error::No(_)))
    }

    /// Whether the server answered with something that can't be read, which
    /// trying again won't change.
    pub fn is_unreadable(&self) -> bool {
        use async_imap::error::Error;
        match self {
            Self::Imap(Error::Parse(_) | Error::Bad(_) | Error::No(_)) => true,
            // Responses that the parser refuses
            Self::Imap(Error::Io(error)) => {
                error.kind() == std::io::ErrorKind::Other
                    || error.kind() == std::io::ErrorKind::InvalidData
            }
            _ => false,
        }
    }
}

type ImapResult<T> = Result<T, ImapError>;

trait Stream: AsyncRead + AsyncWrite + Unpin + Send + Debug {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + Debug> Stream for T {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderKind {
    Inbox,
    Sent,
    /// Has every email, along with the folders it is in.
    All,
    Other,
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
    pub size: u32,
    pub raw: Vec<u8>,
}

pub struct RawEmail {
    pub received_at: OffsetDateTime,
    pub raw: Vec<u8>,
    /// The attachments, if `raw` was cut off.
    pub attachments: Option<Vec<Attachment>>,
}

pub struct Connection {
    session: Session<Box<dyn Stream>>,
    can_idle: bool,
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
            client
                .read_response()
                .await?
                .ok_or(async_imap::error::Error::ConnectionLost)
        })
        .await?;
        let username = config.username.as_deref().unwrap_or(address);
        let mut session = limited(TIMEOUT, async {
            client
                .login(username, password.trim_end_matches(['\r', '\n']))
                .await
                .map_err(|(error, _)| match error {
                    async_imap::error::Error::No(reason)
                    | async_imap::error::Error::Bad(reason) => {
                        ImapError::Login(reason)
                    }
                    error => error.into(),
                })
        })
        .await?;
        let capabilities = limited(TIMEOUT, session.capabilities()).await?;
        Ok(Self {
            can_idle: capabilities.has_str("IDLE"),
            session,
        })
    }

    /// The folders to sync, without drafts, spam, and trash.
    pub async fn folders(&mut self) -> ImapResult<Vec<Folder>> {
        let names = limited(TIMEOUT, async {
            self.session
                .list(Some(""), Some("*"))
                .await?
                .try_collect::<Vec<_>>()
                .await
        })
        .await?;
        Ok(names
            .iter()
            .filter_map(|name| {
                // The library leaves the escaping of quoted names in
                let unescaped =
                    name.name().replace("\\\\", "\\").replace("\\\"", "\"");
                let title = decode_folder_name(&unescaped);
                let kind =
                    folder_kind(&title, name.delimiter(), name.attributes())?;
                Some(Folder {
                    name: unescaped,
                    title,
                    kind,
                })
            })
            .collect())
    }

    /// Open a folder and find its emails that arrived since a date.
    pub async fn open_folder(
        &mut self,
        folder: &Folder,
        since: Date,
    ) -> ImapResult<FolderState> {
        let mailbox =
            limited(TIMEOUT, self.session.examine(&folder.name)).await?;
        let since = since
            .format(format_description!(
                "[day padding:none]-[month repr:short]-[year]"
            ))
            .expect("dates have what the format needs");
        let mut search = async |query: String| {
            limited(TIMEOUT, self.session.uid_search(query)).await
        };
        let mut uids = HashSet::new();
        let mut seen = HashSet::new();
        // Some servers refuse to search an empty folder
        if mailbox.exists > 0 {
            uids = search(format!("SINCE {since} UNDELETED")).await?;
            seen = search(format!("SINCE {since} UNDELETED SEEN")).await?;
        }
        Ok(FolderState {
            uid_validity: mailbox.uid_validity.unwrap_or_default(),
            uids,
            seen,
        })
    }

    /// The headers of emails in the open folder. Emails that are gone are
    /// left out.
    pub async fn headers(&mut self, uids: &[u32]) -> ImapResult<Vec<Headers>> {
        Ok(self
            .fetch(uids, "(UID RFC822.SIZE BODY.PEEK[HEADER])")
            .await?
            .into_iter()
            .filter_map(|fetch| {
                Some(Headers {
                    uid: fetch.uid?,
                    size: fetch.size?,
                    raw: fetch.header()?.into(),
                })
            })
            .collect())
    }

    /// An email in the open folder, unless it is gone.
    pub async fn email(
        &mut self,
        headers: &Headers,
    ) -> ImapResult<Option<RawEmail>> {
        let is_cut_off = headers.size > MAX_EMAIL_BYTES;
        let query = if is_cut_off {
            format!(
                "(UID INTERNALDATE BODYSTRUCTURE BODY.PEEK[]<0.{MAX_EMAIL_BYTES}>)"
            )
        } else {
            "(UID INTERNALDATE BODY.PEEK[])".into()
        };
        Ok(self
            .fetch(&[headers.uid], &query)
            .await?
            .into_iter()
            .find_map(|fetch| {
                let received_at = OffsetDateTime::from_unix_timestamp(
                    fetch.internal_date()?.timestamp(),
                )
                .ok()?;
                Some(RawEmail {
                    received_at,
                    raw: fetch.body()?.into(),
                    attachments: is_cut_off.then(|| {
                        let mut attachments = Vec::new();
                        if let Some(structure) = fetch.bodystructure() {
                            list_attachments(structure, &mut attachments);
                        }
                        attachments
                    }),
                })
            }))
    }

    async fn fetch(
        &mut self,
        uids: &[u32],
        query: &str,
    ) -> ImapResult<Vec<Fetch>> {
        limited(FETCH_TIMEOUT, async {
            self.session
                .uid_fetch(uid_set(uids), query)
                .await?
                .try_collect()
                .await
        })
        .await
    }

    /// Wait for something to change in a folder, or at most for `timeout`.
    /// Servers that can't tell are only given the time.
    pub async fn wait(
        mut self,
        folder: &Folder,
        timeout: Duration,
    ) -> ImapResult<Self> {
        if !self.can_idle {
            tokio::time::sleep(timeout).await;
            return Ok(self);
        }
        limited(TIMEOUT, self.session.examine(&folder.name)).await?;
        let mut idle = self.session.idle();
        limited(TIMEOUT, idle.init()).await?;
        let (response, _interrupt) = idle.wait_with_timeout(timeout);
        // The timeout given starts again with each keepalive
        match tokio::time::timeout(timeout, response).await {
            Err(_) | Ok(Ok(IdleResponse::Timeout)) => {}
            Ok(Ok(IdleResponse::NewData(_))) => {}
            Ok(Ok(IdleResponse::ManualInterrupt)) => {
                return Err(async_imap::error::Error::ConnectionLost.into());
            }
            Ok(Err(error)) => return Err(error.into()),
        }
        self.session = limited(TIMEOUT, idle.done()).await?;
        Ok(self)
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

/// What a folder is for, or `None` if it shouldn't be synced. Servers that
/// don't say are judged by the names that mail clients commonly use.
fn folder_kind(
    title: &str,
    delimiter: Option<&str>,
    attributes: &[NameAttribute],
) -> Option<FolderKind> {
    if title.eq_ignore_ascii_case("INBOX") {
        return Some(FolderKind::Inbox);
    }
    for attribute in attributes {
        match attribute {
            NameAttribute::NoSelect
            | NameAttribute::Drafts
            | NameAttribute::Junk
            | NameAttribute::Trash
            // Shows emails that are in other folders
            | NameAttribute::Flagged => return None,
            NameAttribute::Extension(name)
                if ["\\nonexistent", "\\important"]
                    .contains(&&*name.to_ascii_lowercase()) =>
            {
                return None;
            }
            NameAttribute::Sent => return Some(FolderKind::Sent),
            NameAttribute::All => return Some(FolderKind::All),
            NameAttribute::Archive => return Some(FolderKind::Other),
            _ => {}
        }
    }
    let name = title.to_lowercase();
    let name = delimiter
        .and_then(|delimiter| {
            name.strip_prefix("inbox")?.strip_prefix(delimiter)
        })
        .unwrap_or(&name);
    match name {
        "drafts" | "draft" | "trash" | "bin" | "deleted" | "deleted items"
        | "deleted messages" | "junk" | "junk email" | "junk e-mail"
        | "spam" | "bulk" | "bulk mail" => None,
        "sent" | "sent items" | "sent messages" | "sent mail" => {
            Some(FolderKind::Sent)
        }
        _ => Some(FolderKind::Other),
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

/// The parts of an email that aren't its text.
fn list_attachments(
    structure: &BodyStructure,
    attachments: &mut Vec<Attachment>,
) {
    let (common, other) = match structure {
        BodyStructure::Multipart { bodies, .. } => {
            for body in bodies {
                list_attachments(body, attachments);
            }
            return;
        }
        BodyStructure::Basic { common, other, .. }
        | BodyStructure::Text { common, other, .. }
        | BodyStructure::Message { common, other, .. } => (common, other),
    };
    // Written as headers again, so that the parser decodes the names
    let params = |params: &Option<Vec<(_, _)>>| {
        params
            .iter()
            .flatten()
            .map(
                |(name, value): &(
                    std::borrow::Cow<str>,
                    std::borrow::Cow<str>,
                )| {
                    format!(
                        "; {name}=\"{}\"",
                        value.replace('\\', "\\\\").replace('"', "\\\"")
                    )
                },
            )
            .collect::<String>()
    };
    let content_type = format!("{}/{}", common.ty.ty, common.ty.subtype);
    let mut headers =
        format!("Content-Type: {content_type}{}", params(&common.ty.params));
    if let Some(disposition) = &common.disposition {
        headers.push_str(&format!(
            "\r\nContent-Disposition: {}{}",
            disposition.ty,
            params(&disposition.params)
        ));
    }
    headers.push_str("\r\n\r\n");
    let part = MessageParser::default().parse_headers(&headers);
    let name = part.as_ref().and_then(|part| part.attachment_name());
    let is_attachment = common
        .disposition
        .as_ref()
        .is_some_and(|value| value.ty.eq_ignore_ascii_case("attachment"));
    if matches!(structure, BodyStructure::Text { .. })
        && name.is_none()
        && !is_attachment
    {
        return;
    }
    let is_base64 = matches!(
        other.transfer_encoding,
        async_imap::imap_proto::ContentEncoding::Base64
    );
    let size = other.octets as usize;
    attachments.push(Attachment::new(
        name,
        &content_type.to_lowercase(),
        // Encoded with line breaks, so this is about right
        if is_base64 { size / 78 * 57 } else { size },
    ));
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
    fn folder_names_are_decoded() {
        assert_eq!(decode_folder_name("Entw&APw-rfe"), "Entwürfe");
        assert_eq!(decode_folder_name("R&-D"), "R&D");
        assert_eq!(decode_folder_name("&2D3eAA-"), "\u{1f600}");
        for invalid in ["a&b", "&AA-", "&2D0-"] {
            assert_eq!(decode_folder_name(invalid), invalid);
        }
    }

    #[test]
    fn drafts_spam_and_trash_are_left_out() {
        let kind = |title: &str, attributes: &[NameAttribute]| {
            folder_kind(title, Some("."), attributes)
        };
        assert_eq!(kind("Inbox", &[]), Some(FolderKind::Inbox));
        assert_eq!(kind("[Gmail]/Spam", &[NameAttribute::Junk]), None);
        assert_eq!(kind("INBOX.Trash", &[]), None);
        assert_eq!(kind("Papierkorb", &[NameAttribute::Trash]), None);
        assert_eq!(kind("INBOX.Sent", &[]), Some(FolderKind::Sent));
        assert_eq!(kind("Work.Drafts", &[]), Some(FolderKind::Other));
        assert_eq!(kind("Work", &[]), Some(FolderKind::Other));
        assert_eq!(
            kind("[Gmail]/All Mail", &[NameAttribute::All]),
            Some(FolderKind::All)
        );
    }
}
