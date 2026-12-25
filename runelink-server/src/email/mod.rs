//! Syncs mailboxes into servers of this host, which is what makes it an email
//! adapter. A server's admins add mailboxes in its [`settings`]. Each has a
//! forum there, where each chain of replies is a post. The mailbox decides what
//! the emails are and where they belong. Members only ask for changes, which
//! [`send`] makes in the mailbox.
//!
//! Syncing takes two steps, so that emails are posted oldest first whichever
//! folder they are in: [`sync`] stores the emails it finds, and [`post`]
//! posts them and updates the posts they are in.

mod html;
mod imap;
pub mod parse;
mod post;
pub mod send;
pub mod settings;
mod sync;

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use rand::distr::SampleString;
use runelink_types::{
    channel::{NewServerChannel, ServerChannelId, ServerChannelKind},
    document::DocumentUpdate,
    server::ServerId,
    user::{NewUser, UserRef, UserRole},
};
use time::OffsetDateTime;
use tokio::{sync::watch, task::JoinHandle};

use crate::{
    auth::Authorization,
    auth_service::NAME_REUSE_DELAY,
    error::{ApiError, ApiResult},
    queries::{self, email::Mailbox},
    state::AppState,
};
use imap::{Connection, Folder, FolderKind, ImapError};
use settings::{MailboxConfig, Settings};
use sync::{Place, Unreadable};

/// How often to look for changed settings.
const SETTINGS_INTERVAL: Duration = Duration::from_secs(2);
/// How often to look for changes. New emails in the inbox are usually found
/// at once.
const SYNC_INTERVAL: Duration = Duration::from_secs(60);
/// How long to at least leave the server alone between syncs.
const PAUSE: Duration = Duration::from_secs(1);
/// How long to wait after a failure, which doubles each time.
const MIN_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
/// Trying a wrong password often can lock the account.
const LOGIN_RETRY_DELAY: Duration = Duration::from_secs(300);
const MAX_ERROR_CHARS: usize = 500;

#[derive(Debug, thiserror::Error)]
enum EmailError {
    #[error("{0}")]
    Imap(#[from] ImapError),
    #[error("{0}")]
    Api(#[from] ApiError),
}

impl From<sqlx::Error> for EmailError {
    fn from(error: sqlx::Error) -> Self {
        Self::Api(error.into())
    }
}

type EmailResult<T> = Result<T, EmailError>;

/// Syncs one mailbox.
struct Syncer {
    state: AppState,
    config: MailboxConfig,
    mailbox: Mailbox,
    /// The user that the mailbox's own emails are from.
    owner: UserRef,
    status: watch::Sender<Status>,
    unreadable: HashMap<Place, Unreadable>,
    /// Whether to read emails one by one, to find one that can't be read.
    is_careful: bool,
    retry_delay: Duration,
}

/// How syncing a mailbox goes, for the members of its server.
#[derive(Clone, PartialEq, Eq)]
enum Status {
    Syncing,
    Synced,
    Failing {
        since: OffsetDateTime,
        error: String,
    },
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Syncing => {
                write!(f, "syncing, which can take a while the first time")
            }
            Self::Synced => write!(f, "in sync"),
            Self::Failing { since, error } => {
                let (date, hour, minute) =
                    (since.date(), since.hour(), since.minute());
                // Mail servers can say anything
                let error =
                    parse::clean_line(error, MAX_ERROR_CHARS).replace('`', "'");
                write!(
                    f,
                    "**not syncing** since {date} {hour:02}:{minute:02} UTC: \
                     `{error}`"
                )
            }
        }
    }
}

/// The task that syncs a mailbox, as its settings were saved at a time.
struct Running {
    saved_at: OffsetDateTime,
    stop: watch::Sender<()>,
    status: watch::Receiver<Status>,
    task: JoinHandle<()>,
}

/// Sync the mailboxes in the settings of this host's servers for as long as it
/// runs.
pub async fn run(state: AppState) {
    let mut running = HashMap::new();
    loop {
        if let Err(error) = apply_settings(&state, &mut running).await {
            log::error!("Failed to apply the settings of mailboxes: {error}");
        }
        tokio::time::sleep(SETTINGS_INTERVAL).await;
    }
}

/// Start and stop syncing mailboxes as the settings say, and update what the
/// servers say about it. A mailbox whose settings were saved again, or that moved
/// to another server, starts again once it stopped.
async fn apply_settings(
    state: &AppState,
    running: &mut HashMap<String, Running>,
) -> ApiResult<()> {
    running.retain(|_, mailbox| !mailbox.task.is_finished());
    let mut wanted = HashMap::new();
    for server in queries::email::get_servers(&*state.db_pool).await? {
        let server_id = server.server_id;
        let mailboxes = serde_json::from_value::<Settings>(server.settings)
            .map_err(|error| error.to_string())
            .and_then(|settings| settings.mailboxes());
        let mut lines = Vec::new();
        match mailboxes {
            Ok(mailboxes) if mailboxes.is_empty() => {
                lines.push("There are no mailboxes in the settings yet.".into())
            }
            Ok(mailboxes) => {
                for config in mailboxes {
                    let address = config.address.clone();
                    wanted.entry(address.clone()).or_insert(server.saved_at);
                    let mailbox =
                        running.entry(address.clone()).or_insert_with(|| {
                            Running::start(
                                state,
                                server_id,
                                server.saved_at,
                                config,
                            )
                        });
                    // Until then, it may be another server's
                    let status = if mailbox.saved_at == server.saved_at {
                        mailbox.status.borrow().to_string()
                    } else {
                        "starting".into()
                    };
                    lines.push(format!("- `{address}`: {status}"));
                }
            }
            // They were checked, but this version may be stricter
            Err(error) => {
                lines.push(format!("The settings are wrong: {error}"))
            }
        }
        let body = lines.join("\n");
        if let Err(error) =
            write_document(state, server_id, server.status_channel_id, body)
                .await
        {
            log::error!("Failed to update the status of mailboxes: {error}");
        }
    }
    for (address, mailbox) in running {
        if wanted.get(address) != Some(&mailbox.saved_at) {
            mailbox.stop.send_replace(());
        }
    }
    Ok(())
}

impl Running {
    fn start(
        state: &AppState,
        server_id: ServerId,
        saved_at: OffsetDateTime,
        config: MailboxConfig,
    ) -> Self {
        let (stop, stopped) = watch::channel(());
        let (sender, status) = watch::channel(Status::Syncing);
        let task = tokio::spawn(run_mailbox(
            state.clone(),
            server_id,
            saved_at,
            config,
            sender,
            stopped,
        ));
        Self {
            saved_at,
            stop,
            status,
            task,
        }
    }
}

/// Write a document of the host's, if that changes it.
async fn write_document(
    state: &AppState,
    server_id: ServerId,
    channel_id: ServerChannelId,
    body: String,
) -> ApiResult<()> {
    let document =
        queries::channels::get_document(&*state.db_pool, channel_id).await?;
    if document.body != body {
        let update = DocumentUpdate {
            expected_updated_at: document.updated_at,
            body,
        };
        let auth = Authorization::host();
        state
            .actors
            .update_document(server_id, channel_id, update, auth)
            .await?;
    }
    Ok(())
}

/// Sync a mailbox until `stop` changes.
async fn run_mailbox(
    state: AppState,
    server_id: ServerId,
    saved_at: OffsetDateTime,
    config: MailboxConfig,
    status: watch::Sender<Status>,
    mut stop: watch::Receiver<()>,
) {
    let mut syncer = loop {
        match Syncer::start(&state, server_id, &config, &status).await {
            Ok(syncer) => break syncer,
            Err(error) => {
                let address = &config.address;
                log::error!("Failed to set up mailbox {address}: {error}");
                report_failure(&status, &error.into());
            }
        }
        if tokio::time::timeout(MAX_RETRY_DELAY, stop.changed())
            .await
            .is_ok()
        {
            return;
        }
    };
    let sending = tokio::spawn(send::run(
        state,
        config,
        saved_at,
        syncer.mailbox.clone(),
        stop.clone(),
    ));
    tokio::select! {
        () = syncer.run() => {}
        _ = stop.changed() => {}
    }
    // It first finishes the email that it is sending, since only one task may
    // send from a mailbox
    let _ = sending.await;
}

impl Syncer {
    async fn start(
        state: &AppState,
        server_id: ServerId,
        config: &MailboxConfig,
        status: &watch::Sender<Status>,
    ) -> ApiResult<Self> {
        let address = &config.address;
        let mailbox =
            queries::email::find_mailbox(&*state.db_pool, server_id, address)
                .await?;
        let mailbox = match mailbox {
            Some(mailbox) => mailbox,
            None => create_mailbox(state, server_id, config).await?,
        };
        let owner = UserRef::new(
            mailbox.owner_name.clone(),
            state.config.public_host().clone(),
        );
        Ok(Self {
            state: state.clone(),
            config: config.clone(),
            mailbox,
            owner,
            status: status.clone(),
            unreadable: HashMap::new(),
            is_careful: false,
            retry_delay: MIN_RETRY_DELAY,
        })
    }

    /// Sync for as long as this isn't stopped.
    async fn run(&mut self) {
        loop {
            let Err(error) = self.sync_until_failure().await;
            let is_login =
                matches!(error, EmailError::Imap(ImapError::Login(_)));
            let delay = if is_login {
                LOGIN_RETRY_DELAY
            } else {
                self.retry_delay
            };
            log::warn!(
                "Syncing mailbox {} stopped and starts again in {} s: {error}",
                self.config.address,
                delay.as_secs()
            );
            // Connections end now and then, which only matters if it lasts
            if is_login || self.retry_delay > MIN_RETRY_DELAY {
                report_failure(&self.status, &error);
            }
            tokio::time::sleep(delay).await;
            self.retry_delay = (self.retry_delay * 2).min(MAX_RETRY_DELAY);
        }
    }

    async fn sync_until_failure(
        &mut self,
    ) -> Result<std::convert::Infallible, EmailError> {
        let mut connection =
            Connection::open(&self.config.imap, self.state.peer_policy).await?;
        loop {
            let started = Instant::now();
            let all_folders = connection.folders(&self.config.folders).await?;
            self.move_chains(&mut connection, &all_folders).await?;
            let mut folders = all_folders.clone();
            folders.retain(|folder| folder.kind != FolderKind::Drafts);
            // Without it, its emails would seem to be deleted
            let inbox = folders
                .iter()
                .find(|folder| folder.kind == FolderKind::Inbox)
                .ok_or(ImapError::NoInbox)?;
            let synced_at = self.sync(&mut connection, &folders).await?;
            self.post(&folders).await?;
            self.delete_missing(synced_at).await?;
            self.update_threads(&folders).await?;
            self.retry_delay = MIN_RETRY_DELAY;
            if self.status.send_replace(Status::Synced) != Status::Synced {
                log::info!("Synced mailbox {}", self.config.address);
            }
            // Last, so that failing at it doesn't keep emails from being synced
            self.save_emails(&mut connection, &all_folders).await?;
            // New emails are found in the inbox until all folders are due
            let next = (started + SYNC_INTERVAL).max(Instant::now() + PAUSE);
            loop {
                let rest = next.saturating_duration_since(Instant::now());
                let changed;
                (connection, changed) = connection.wait(inbox, rest).await?;
                if !changed || Instant::now() >= next {
                    break;
                }
                tokio::time::sleep(PAUSE).await;
                self.sync_folder(&mut connection, inbox).await?;
                self.post(&folders).await?;
                self.update_threads(&folders).await?;
            }
        }
    }
}

fn report_failure(status: &watch::Sender<Status>, error: &EmailError) {
    let error = match error {
        EmailError::Imap(error) => error.to_string(),
        EmailError::Api(ApiError::Conflict(reason)) => reason.clone(),
        EmailError::Api(_) => "this host has a problem".into(),
    };
    status.send_modify(|status| {
        let since = match status {
            Status::Failing { since, .. } => *since,
            _ => OffsetDateTime::now_utc(),
        };
        *status = Status::Failing { since, error };
    });
}

/// Create the forum of a mailbox. If this is interrupted, that is left unused
/// and the next attempt creates another.
async fn create_mailbox(
    state: &AppState,
    server_id: ServerId,
    config: &MailboxConfig,
) -> ApiResult<Mailbox> {
    let address = &config.address;
    if queries::email::is_elsewhere(&*state.db_pool, server_id, address).await?
    {
        return Err(ApiError::Conflict("another server has it".into()));
    }
    let owner =
        create_user(state, address, std::slice::from_ref(address)).await?;
    let new_channel = NewServerChannel {
        kind: ServerChannelKind::Forum,
        title: address.clone(),
        description: None,
        metadata: None,
        parent_channel_id: None,
    };
    let forum = state
        .actors
        .create_channel(server_id, new_channel, Authorization::host())
        .await?;
    let history = time::Duration::days(config.history_days.into());
    let mailbox = Mailbox {
        address: address.clone(),
        server_id,
        forum_channel_id: forum.id,
        owner_name: owner.name,
        synced_since: (OffsetDateTime::now_utc() - history).date(),
    };
    queries::email::insert_mailbox(&*state.db_pool, &mailbox).await?;
    Ok(mailbox)
}

/// What a folder's UIDs are valid for, along with the IMAP account.
fn uid_validity(config: &MailboxConfig, validity: u32) -> String {
    let imap = &config.imap;
    let username = &imap.username;
    format!("{validity} for {username} on {}:{}", imap.host, imap.port)
}

/// Create a user that stands for an address, with the first display name that
/// is allowed. Unlike other users, this isn't announced to clients and other
/// hosts, which must not learn who a mailbox has emails from.
async fn create_user(
    state: &AppState,
    address: &str,
    display_names: &[String],
) -> ApiResult<UserRef> {
    let new_user = NewUser {
        name: user_name(address),
        host: state.config.public_host().clone(),
        role: UserRole::User,
    };
    let mut tx = state.db_pool.begin().await?;
    let user =
        queries::users::insert(&mut tx, &new_user, NAME_REUSE_DELAY).await?;
    tx.commit().await?;
    let user_ref = user.as_ref();
    set_display_name(state, &user_ref, display_names).await?;
    Ok(user_ref)
}

/// Give a user the first of these display names that is allowed.
async fn set_display_name(
    state: &AppState,
    user_ref: &UserRef,
    display_names: &[String],
) -> ApiResult<()> {
    for display_name in display_names {
        let update = runelink_types::user::UserUpdate {
            display_name: Some(Some(display_name.clone())),
        };
        match queries::users::update(&state.db_pool, user_ref, update).await {
            Err(ApiError::BadRequest(_)) => {}
            result => return result.map(|_| ()),
        }
    }
    Ok(())
}

/// A new name for the user that stands for an address, such as
/// `alice-example-com-k3f9q2xw` for `alice@example.com`.
fn user_name(address: &str) -> String {
    const RANDOM_LENGTH: usize = 8;
    let max_length = runelink_client::validation::MAX_USERNAME_LENGTH;
    let mut name = runelink_client::validation::normalize_username(
        &address.replace(|c: char| !c.is_ascii_alphanumeric(), "-"),
    );
    name.truncate(max_length - RANDOM_LENGTH - 1);
    let random = rand::distr::Alphanumeric
        .sample_string(&mut rand::rng(), RANDOM_LENGTH)
        .to_lowercase();
    match name.trim_end_matches('-') {
        "" => format!("unknown-{random}"),
        name => format!("{name}-{random}"),
    }
}

/// The names of the folders of a kind.
fn names_of(folders: &[Folder], kind: FolderKind) -> Vec<String> {
    folders
        .iter()
        .filter(|folder| folder.kind == kind)
        .map(|folder| folder.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_names_are_valid_and_cannot_be_guessed() {
        for address in [
            "alice@example.com",
            "",
            "ü@ß.example",
            "a.very.long.name.that.goes.on@mail.example.com",
        ] {
            let name = user_name(address);
            assert_eq!(
                runelink_client::validation::validate_username(&name),
                Ok(name.clone())
            );
            assert_ne!(name, user_name(address));
        }
        assert!(
            user_name("alice@example.com").starts_with("alice-example-com-")
        );
    }
}
