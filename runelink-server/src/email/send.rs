//! Does what members ask for in a mailbox: sends the messages that say so as
//! emails, or saves them as drafts, and archives the emails of posts they
//! close.
//!
//! An email must never be sent twice, and this may be interrupted at any
//! point. So its status says that it is being sent before it is. If it isn't
//! known whether that worked, it isn't tried again, and the message says so
//! until the email turns up in the mailbox.
//!
//! Sending has its own task, so that it doesn't wait for the mailbox. The one
//! that syncs the mailbox also changes it. It moves emails right before that, so
//! that the sync finds where they are.

use std::{cmp::Reverse, collections::HashSet};

use async_imap::error::Error as ImapLibraryError;
use lettre::{
    Address as SmtpAddress,
    address::{AddressError, Envelope},
    message::{Mailbox as Contact, header::ContentType},
    transport::smtp::{
        Error as SmtpError,
        authentication::{Credentials, DEFAULT_MECHANISMS},
        client::{AsyncSmtpConnection, TlsParameters},
        extension::ClientId,
    },
};
use runelink_types::{
    channel::ServerChannelId, metadata::Metadata, server::ServerRole,
    thread::NewServerThread, user::UserRef,
};
use serde::Deserialize;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tokio::sync::watch;
use uuid::Uuid;

use super::{
    EmailError, EmailResult, MAX_ERROR_CHARS, Syncer,
    imap::{Connection, Folder, FolderKind, ImapError},
    names_of,
    parse::{self, Address},
    settings::MailboxConfig,
    uid_validity,
};
use crate::{
    error::{ApiError, ApiResult},
    queries::{
        self,
        email::{ChannelPurpose, Mailbox},
        outgoing_emails::{Outgoing, Request, Status},
    },
    state::AppState,
};

const INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// How long members can still change or delete a message before it is sent.
const UNDO_TIME: Duration = Duration::seconds(10);
/// How long to wait after something didn't work for now, which includes a wrong
/// password, and for how long to try.
const RETRY_DELAY: Duration = Duration::minutes(5);
const RETRY_FOR: Duration = Duration::days(1);
/// How long the server may take to connect, and then to take an email. The
/// library only limits the first part of connecting.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const QUIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Some providers save what they send themselves, which this leaves time for.
const SAVE_DELAY: Duration = Duration::seconds(15);

const TOO_SLOW: &str = "the server took too long to answer";

const MAX_RECIPIENTS: usize = 50;
/// Lines of headers can have at most 998, and an ID can't be split.
const MAX_ID_BYTES: usize = 900;

/// What a message asks for in the `email` object of its metadata.
#[derive(Debug, Deserialize)]
struct Instructions {
    action: Action,
    /// Everyone in the email replied to by default.
    to: Option<Vec<Recipient>>,
    cc: Option<Vec<Recipient>>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Send,
    Draft,
}

/// Such as `ana@example.com` or `Ana <ana@example.com>`, or as messages have
/// addresses.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Recipient {
    Text(String),
    Address(Address),
}

fn instructions(details: &Value) -> ApiResult<Instructions> {
    Instructions::deserialize(details).map_err(|error| {
        bad_request(format!("`email` in the metadata is wrong: {error}"))
    })
}

fn bad_request(reason: impl Into<String>) -> ApiError {
    ApiError::BadRequest(reason.into())
}

/// Refuse messages that seem to be meant as an email, but can't be sent, or say
/// what only the host does.
pub fn check_metadata(metadata: Option<&Metadata>) -> ApiResult<()> {
    let Some(details) = metadata.and_then(|metadata| metadata.get("email"))
    else {
        return Ok(());
    };
    instructions(details)?;
    let mut keys = details.as_object().into_iter().flat_map(Metadata::keys);
    match keys.find(|key| !["action", "to", "cc"].contains(&key.as_str())) {
        Some(key) => Err(bad_request(format!(
            "`email` in the metadata can't have `{key}`"
        ))),
        None => Ok(()),
    }
}

/// Refuse to start posts in a mailbox that aren't emails to someone.
pub async fn check_new_post(
    state: &AppState,
    channel_id: ServerChannelId,
    new_thread: &NewServerThread,
) -> ApiResult<()> {
    let first_message = new_thread.first_message.as_ref();
    check_metadata(first_message.and_then(|it| it.metadata.as_ref()))?;
    let starter = new_thread.starter_message.as_ref();
    let metadata = starter.and_then(|starter| starter.metadata.as_ref());
    check_metadata(metadata)?;
    let purpose =
        queries::email::find_purpose(&*state.db_pool, channel_id).await?;
    if purpose != Some(ChannelPurpose::Mailbox) {
        return Ok(());
    }
    let has_recipient = metadata
        .and_then(|metadata| metadata.get("email")?.get("to")?.as_array())
        .is_some_and(|to| !to.is_empty());
    if !has_recipient {
        return Err(bad_request(
            "Posts here are emails, so the metadata of the message needs \
             `email` with an `action` and `to`",
        ));
    }
    Ok(())
}

struct Sender {
    state: AppState,
    config: MailboxConfig,
    /// When the settings with this config were saved.
    saved_at: OffsetDateTime,
    mailbox: Mailbox,
}

/// Send what members ask for from a mailbox until `stop` changes.
pub(super) async fn run(
    state: AppState,
    config: MailboxConfig,
    saved_at: OffsetDateTime,
    mailbox: Mailbox,
    mut stop: watch::Receiver<()>,
) {
    let sender = Sender {
        state,
        config,
        saved_at,
        mailbox,
    };
    while tokio::time::timeout(INTERVAL, stop.changed())
        .await
        .is_err()
    {
        if let Err(error) = sender.pass().await {
            let address = &sender.config.address;
            log::error!("Failed to send emails from {address}: {error}");
        }
    }
}

/// Change the status of an email, along with what its message says, unless that
/// changed in the meantime.
pub(super) async fn update(
    state: &AppState,
    outgoing: &Outgoing,
    status: Status,
    wait: Duration,
    details: Value,
) -> ApiResult<()> {
    let updated = state
        .actors
        .update_email(outgoing, status, wait, details)
        .await;
    match updated {
        Ok(_) | Err(ApiError::Conflict(_)) => Ok(()),
        Err(error) => Err(error),
    }
}

impl Sender {
    async fn pass(&self) -> ApiResult<()> {
        self.note_interrupted().await?;
        self.accept_requests().await?;
        self.send().await
    }

    async fn get(&self, status: Status) -> ApiResult<Vec<Outgoing>> {
        queries::outgoing_emails::get_by_status(
            &*self.state.db_pool,
            self.mailbox.forum_channel_id,
            status,
        )
        .await
    }

    /// Emails are sent one after another, so if one is still being sent, that
    /// was interrupted. It may have been sent.
    async fn note_interrupted(&self) -> ApiResult<()> {
        for outgoing in self.get(Status::Sending).await? {
            let error = "It was interrupted while being sent";
            self.note_unsent(&outgoing, Status::Unknown, error).await?;
        }
        Ok(())
    }

    /// Note why an email wasn't sent, or may not have been.
    async fn note_unsent(
        &self,
        outgoing: &Outgoing,
        status: Status,
        error: &str,
    ) -> ApiResult<()> {
        let (name, wait) = match status {
            Status::Ready => ("sending", RETRY_DELAY),
            Status::Unknown => ("unknown", Duration::ZERO),
            _ => ("failed", Duration::ZERO),
        };
        let details = json!({ "status": name, "error": clean(error) });
        update(&self.state, outgoing, status, wait, details).await
    }

    async fn accept_requests(&self) -> ApiResult<()> {
        let pool = &*self.state.db_pool;
        for request in queries::outgoing_emails::get_requests(
            pool,
            self.mailbox.forum_channel_id,
            UNDO_TIME,
        )
        .await?
        {
            let mut outgoing = Outgoing {
                message_id: request.message_id,
                text_channel_id: request.text_channel_id,
                is_draft: false,
                status: Status::Failed,
                header_id: None,
                base_subject: String::new(),
                recipients: Vec::new(),
                content: Vec::new(),
                created_at: crate::db::now(),
            };
            let details = match self.compose(&request, &mut outgoing).await {
                Ok(details) => details,
                Err(ApiError::BadRequest(reason)) => {
                    json!({ "status": "failed", "error": reason })
                }
                Err(error) => return Err(error),
            };
            let created = self
                .state
                .actors
                .create_email(outgoing, request.updated_at, details)
                .await;
            match created {
                // If the message just changed, this waits again
                Ok(_) | Err(ApiError::Conflict(_) | ApiError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Write the email for a message, returning what the message then says
    /// about it. A bad request says why it can't be sent.
    async fn compose(
        &self,
        request: &Request,
        outgoing: &mut Outgoing,
    ) -> ApiResult<Value> {
        // Such as while the mailbox wasn't in the settings
        if OffsetDateTime::now_utc() - request.updated_at > RETRY_FOR {
            return Err(bad_request(
                "It waited for more than a day, so edit it to send it",
            ));
        }
        let pool = &*self.state.db_pool;
        let address = &*self.config.address;
        let instructions =
            instructions(request.metadata.get("email").unwrap_or_default())?;
        let parent =
            queries::outgoing_emails::find_parent(pool, request).await?;
        if parent.is_none() && request.reply_to.is_some() {
            return Err(bad_request(
                "The message it replies to isn't an email",
            ));
        }

        let contacts = |recipients: Vec<Recipient>| {
            recipients
                .into_iter()
                .map(contact)
                .collect::<ApiResult<Vec<_>>>()
        };
        let cc = instructions.cc.map(contacts).transpose()?;
        let (mut to, mut cc) = match (instructions.to, &parent) {
            (Some(to), _) => (contacts(to)?, cc.unwrap_or_default()),
            (None, Some(parent)) => {
                let (to, all_cc) = reply_recipients(parent, address)?;
                (contacts(to)?, cc.map_or_else(|| contacts(all_cc), Ok)?)
            }
            (None, None) => {
                return Err(bad_request(
                    "There is no email to reply to, so `email` needs `to`",
                ));
            }
        };
        let mut known = HashSet::new();
        let mut is_new = |contact: &Contact| {
            known.insert(contact.email.to_string().to_lowercase())
        };
        to.retain(&mut is_new);
        cc.retain(is_new);
        if to.is_empty() {
            return Err(bad_request("The email needs someone in `to`"));
        }
        if to.len() + cc.len() > MAX_RECIPIENTS {
            return Err(bad_request(format!(
                "Emails can go to at most {MAX_RECIPIENTS} addresses"
            )));
        }

        let subject = match &parent {
            Some(parent) => parse::reply_subject(
                parent
                    .get("subject")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            None => parse::clean_line(&request.title, parse::MAX_SUBJECT_CHARS),
        };
        let from = Contact::new(
            self.config.name.clone(),
            address.parse::<SmtpAddress>().map_err(|error| {
                bad_request(format!("Can't send from {address}: {error}"))
            })?,
        );
        outgoing.is_draft = instructions.action == Action::Draft
            || !self.can_send(&request.author).await?;
        if !outgoing.is_draft && self.config.smtp.is_none() {
            return Err(bad_request("The mailbox's settings have no `smtp`"));
        }
        // The mailbox may have an earlier draft, from before an edit
        let header_id = format!(
            "{}.{}@{}",
            outgoing.created_at.unix_timestamp(),
            request.message_id,
            from.email.domain()
        );
        let mut email = lettre::Message::builder()
            .from(from.clone())
            .subject(&*subject)
            .message_id(Some(format!("<{header_id}>")))
            .header(ContentType::TEXT_PLAIN);
        for contact in &to {
            email = email.to(contact.clone());
        }
        for contact in &cc {
            email = email.cc(contact.clone());
        }
        if let Some(id) = parent
            .as_ref()
            .and_then(|parent| parent.get("message_id")?.as_str())
            .filter(|id| is_safe_id(id))
        {
            let id = format!("<{id}>");
            email = email.in_reply_to(id.clone()).references(id);
        }
        let email = email
            .body(request.body.clone())
            .map_err(|error| bad_request(format!("Can't write it: {error}")))?;

        outgoing.status = Status::Ready;
        outgoing.recipients = email
            .envelope()
            .to()
            .iter()
            .map(ToString::to_string)
            .collect();
        outgoing.content = email.formatted();
        outgoing.header_id = Some(header_id.clone());
        outgoing.base_subject = parse::base_subject(&subject);
        let addresses = |contacts: Vec<Contact>| {
            contacts
                .into_iter()
                .map(|contact| Address {
                    address: contact.email.to_string(),
                    name: contact.name,
                })
                .collect::<Vec<_>>()
        };
        Ok(json!({
            "status": if outgoing.is_draft { "saving" } else { "sending" },
            "message_id": header_id,
            "subject": subject,
            "from": addresses(vec![from])[0],
            "to": addresses(to),
            "cc": addresses(cc),
        }))
    }

    /// Only admins can. What others want to send is saved as a draft.
    async fn can_send(&self, author: &UserRef) -> ApiResult<bool> {
        let server_id = self.mailbox.server_id;
        let role = queries::memberships::find_role(
            &*self.state.db_pool,
            server_id,
            author,
        )
        .await?;
        Ok(role == Some(ServerRole::Admin))
    }

    /// Send the emails that are ready.
    async fn send(&self) -> ApiResult<()> {
        let mut ready = self.get(Status::Ready).await?;
        ready.retain(|outgoing| !outgoing.is_draft);
        for (index, outgoing) in ready.iter().enumerate() {
            if OffsetDateTime::now_utc() - outgoing.created_at > RETRY_FOR {
                let error = "It couldn't be sent for more than a day";
                self.note_unsent(outgoing, Status::Failed, error).await?;
                continue;
            }
            // They may not be an admin any more
            let message = queries::messages::get_by_id(
                &*self.state.db_pool,
                self.state.config.public_host(),
                outgoing.message_id,
            )
            .await?;
            let can_send = match message.author {
                Some(author) => self.can_send(&author.as_ref()).await?,
                None => false,
            };
            if !can_send {
                let error = "Its author can't send emails from here any more";
                self.note_unsent(outgoing, Status::Failed, error).await?;
                continue;
            }
            let connection = match self.connect().await {
                Ok(connection) => connection,
                // Trying a wrong password often can lock the account, so the
                // others wait too
                Err(error) => {
                    for waiting in &ready[index..] {
                        self.note_unsent(waiting, Status::Ready, &error)
                            .await?;
                    }
                    break;
                }
            };
            // Connecting can take a while, so the message, its author's role, or
            // the settings may have changed, which the next pass sees
            if !queries::outgoing_emails::claim(
                &*self.state.db_pool,
                outgoing,
                self.saved_at,
            )
            .await?
            {
                break;
            }
            self.send_email(connection, outgoing).await?;
        }
        Ok(())
    }

    /// Connect to the server to send with, and log in.
    async fn connect(&self) -> Result<AsyncSmtpConnection, String> {
        let smtp = self.config.smtp.as_ref().ok_or("smtp isn't set")?;
        let credentials =
            Credentials::new(smtp.username.clone(), smtp.password.clone());
        let addresses = self
            .state
            .peer_policy
            .lookup((&*smtp.host, smtp.port))
            .await
            .map_err(|error| error.to_string())?;
        let connected = async {
            let tls = || TlsParameters::new(smtp.host.clone());
            let is_wrapped = !smtp.insecure && smtp.port == 465;
            let name = ClientId::default();
            let mut connection = AsyncSmtpConnection::connect_tokio1(
                &*addresses,
                None,
                &name,
                is_wrapped.then(tls).transpose()?,
                None,
            )
            .await?;
            if !smtp.insecure && !is_wrapped {
                connection.starttls(tls()?, &name).await?;
            }
            connection.auth(DEFAULT_MECHANISMS, &credentials).await?;
            Ok(connection)
        };
        tokio::time::timeout(CONNECT_TIMEOUT, connected)
            .await
            .map_err(|_| TOO_SLOW)?
            .map_err(|error: SmtpError| error.to_string())
    }

    async fn send_email(
        &self,
        mut connection: AsyncSmtpConnection,
        outgoing: &Outgoing,
    ) -> ApiResult<()> {
        let from = self.config.address.parse().map_err(invalid_address)?;
        let recipients = outgoing
            .recipients
            .iter()
            .map(|address| address.parse())
            .collect::<Result<Vec<_>, _>>()
            .map_err(invalid_address)?;
        let envelope = Envelope::new(Some(from), recipients)
            .map_err(|error| ApiError::Internal(error.to_string()))?;
        let sent = tokio::time::timeout(
            SEND_TIMEOUT,
            connection.send(&envelope, &outgoing.content),
        )
        .await;
        let (status, error) = match sent {
            Ok(Ok(_)) => {
                let details = json!({ "status": "sent", "sent": true });
                update(
                    &self.state,
                    outgoing,
                    Status::Sent,
                    SAVE_DELAY,
                    details,
                )
                .await?;
                // It doesn't matter if this fails
                let _ =
                    tokio::time::timeout(QUIT_TIMEOUT, connection.quit()).await;
                return Ok(());
            }
            Ok(Err(error)) => {
                let reason = error.to_string();
                if error.is_permanent() || error.is_client() {
                    (Status::Failed, reason)
                } else if error.is_transient() {
                    (Status::Ready, reason)
                } else {
                    // Such as if the connection broke
                    let reason = format!("no answer from the server: {reason}");
                    (Status::Unknown, reason)
                }
            }
            Err(_) => (Status::Unknown, TOO_SLOW.into()),
        };
        self.note_unsent(outgoing, status, &error).await
    }
}

/// What members ask to change in the mailbox.
impl Syncer {
    /// Save drafts and sent emails in their folders.
    pub(super) async fn save_emails(
        &self,
        connection: &mut Connection,
        folders: &[Folder],
    ) -> EmailResult<()> {
        let pool = &*self.state.db_pool;
        let forum_channel_id = self.mailbox.forum_channel_id;
        for status in [Status::Ready, Status::Sent] {
            for outgoing in queries::outgoing_emails::get_by_status(
                pool,
                forum_channel_id,
                status,
            )
            .await?
            {
                if outgoing.is_draft || status == Status::Sent {
                    self.save(connection, folders, &outgoing).await?;
                }
            }
        }
        Ok(())
    }

    /// Move the emails of posts that members closed or reopened.
    pub(super) async fn move_chains(
        &self,
        connection: &mut Connection,
        folders: &[Folder],
    ) -> EmailResult<()> {
        let pool = &*self.state.db_pool;
        let address = &self.mailbox.address;
        // Each is only tried once, so if that fails, the post goes by the
        // mailbox again
        while let Some((chain_id, archived)) =
            queries::outgoing_emails::take_move(pool, address).await?
        {
            match self
                .move_chain(connection, folders, chain_id, archived)
                .await
            {
                Err(EmailError::Imap(error)) if error.is_refusal() => {
                    log::warn!("Can't move emails in {address}: {error}");
                }
                result => result?,
            }
        }
        Ok(())
    }

    /// Save an email in its folder, or note why that didn't work.
    async fn save(
        &self,
        connection: &mut Connection,
        folders: &[Folder],
        outgoing: &Outgoing,
    ) -> EmailResult<()> {
        let (kind, flags, mut details) = if outgoing.is_draft {
            let details = json!({ "status": "draft" });
            (FolderKind::Drafts, "(\\Draft \\Seen)", details)
        } else {
            let details = json!({ "status": "sent" });
            (FolderKind::Sent, "(\\Seen)", details)
        };
        let header_id = outgoing.header_id.as_deref().unwrap_or_default();
        let content = String::from_utf8_lossy(&outgoing.content);
        let saved = async {
            let folder = folder_of(folders, &[kind])?;
            connection
                .save(&folder.name, header_id, &content, flags)
                .await
        };
        let Err(error) = saved.await else {
            update(
                &self.state,
                outgoing,
                Status::Done,
                Duration::ZERO,
                details,
            )
            .await?;
            return Ok(());
        };
        log::warn!("Can't save an email in {}: {error}", self.mailbox.address);
        if outgoing.is_draft {
            let error = clean(&error.to_string());
            details = json!({ "status": "saving", "error": error });
        }
        update(&self.state, outgoing, outgoing.status, RETRY_DELAY, details)
            .await?;
        if error.is_refusal() {
            Ok(())
        } else {
            Err(error.into())
        }
    }

    /// Move a chain's emails from the inbox to the archive, or the latest one
    /// to the inbox. This does nothing if they are no longer where they were.
    async fn move_chain(
        &self,
        connection: &mut Connection,
        folders: &[Folder],
        chain_id: Uuid,
        archived: bool,
    ) -> EmailResult<()> {
        let copies = queries::outgoing_emails::get_chain_copies(
            &*self.state.db_pool,
            chain_id,
            &names_of(folders, FolderKind::Sent),
        )
        .await?;
        let inbox = folder_of(folders, &[FolderKind::Inbox])?;
        let archives = names_of(folders, FolderKind::Archive);
        let is_elsewhere = |folder: &String| !archives.contains(folder);
        let in_inbox = copies
            .iter()
            .filter(|copy| copy.folder == inbox.name)
            .collect::<Vec<_>>();
        let (to_move, to) = if archived {
            // For Gmail, the archive is every email that isn't elsewhere
            let kinds = [FolderKind::Archive, FolderKind::All];
            (in_inbox, folder_of(folders, &kinds)?)
        } else if in_inbox.is_empty() {
            // Preferably one that someone else sent
            let latest = copies.iter().min_by_key(|copy| {
                let is_elsewhere = is_elsewhere(&copy.folder);
                (copy.is_sent, Reverse(copy.received_at), is_elsewhere)
            });
            (latest.into_iter().collect(), inbox)
        } else {
            return Ok(());
        };
        let Some(first) = to_move.first() else {
            return Ok(());
        };
        let validity = connection.select(&first.folder).await?;
        if uid_validity(&self.config, validity) != first.uid_validity {
            return Ok(());
        }
        let uids = to_move
            .iter()
            .map(|copy| u32::try_from(copy.uid))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ApiError::Internal("Invalid UID".into()))?;
        // Other folders say what the email is about, so it stays there too
        let keep = !archived && is_elsewhere(&first.folder);
        connection.move_emails(&uids, &to.name, keep).await?;
        Ok(())
    }
}

fn invalid_address(error: AddressError) -> ApiError {
    ApiError::Internal(error.to_string())
}

/// The mailbox's folder of the first of these kinds that it has.
fn folder_of<'a>(
    folders: &'a [Folder],
    kinds: &[FolderKind],
) -> Result<&'a Folder, ImapError> {
    kinds
        .iter()
        .find_map(|kind| folders.iter().find(|folder| folder.kind == *kind))
        .ok_or_else(|| {
            let reason =
                format!("the mailbox has no folder for {:?}", kinds[0]);
            ImapLibraryError::No(reason).into()
        })
}

/// An error as a message can have it, since servers can say anything.
fn clean(error: &str) -> String {
    parse::clean_line(error, MAX_ERROR_CHARS)
}

fn contact(recipient: Recipient) -> ApiResult<Contact> {
    let invalid =
        |text: &str| bad_request(format!("`{text}` isn't an email address"));
    let contact = match recipient {
        Recipient::Text(text) => {
            text.parse::<Contact>().map_err(|_| invalid(&text))?
        }
        Recipient::Address(Address { address, name }) => {
            Contact::new(name, address.parse().map_err(|_| invalid(&address))?)
        }
    };
    let name = contact.name.map(|name| parse::clean_line(&name, 200));
    Ok(Contact::new(
        name.filter(|name| !name.is_empty()),
        contact.email,
    ))
}

/// Everyone that a reply to an email goes to, except the mailbox itself: who
/// it is from in `to`, and the others in `cc`.
fn reply_recipients(
    details: &Metadata,
    own_address: &str,
) -> ApiResult<(Vec<Recipient>, Vec<Recipient>)> {
    let has = |key: &str| details.contains_key(key);
    let list = |key: &str| {
        // Long lists are cut off, and nobody should be left out silently
        if has(&format!("{key}_count")) {
            return Err(bad_request(
                "The email has too many recipients to reply to all, so \
                 `email` needs `to`",
            ));
        }
        let addresses = match details.get(key) {
            Some(Value::Array(addresses)) => addresses.clone(),
            Some(address) => vec![address.clone()],
            None => Vec::new(),
        };
        Ok(addresses
            .into_iter()
            .filter_map(|address| serde_json::from_value(address).ok())
            .collect::<Vec<Address>>())
    };
    // One that was sent from here doesn't have `sent` until it was
    let (mut to, mut cc) = if has("sent") || has("action") {
        (list("to")?, Vec::new())
    } else if has("reply_to") || has("reply_to_count") {
        (list("reply_to")?, list("to")?)
    } else {
        (list("from")?, list("to")?)
    };
    cc.extend(list("cc")?);
    let is_other =
        |address: &Address| !address.address.eq_ignore_ascii_case(own_address);
    cc.retain(is_other);
    // Unless it is a note to oneself
    if to.iter().any(is_other) {
        to.retain(is_other);
    }
    let recipients = |addresses: Vec<Address>| {
        addresses.into_iter().map(Recipient::Address).collect()
    };
    Ok((recipients(to), recipients(cc)))
}

/// Whether an email's ID can be part of a header as it is.
fn is_safe_id(id: &str) -> bool {
    id.len() <= MAX_ID_BYTES
        && id
            .chars()
            .all(|c| c.is_ascii_graphic() && c != '<' && c != '>')
}
