//! Syncs mailboxes into servers of this host, which is what makes it an email
//! adapter. Each mailbox has a private server with a forum, where each chain
//! of replies is a post. The mailbox decides what the emails are and where
//! they belong, so changes only go from it to the server.
//!
//! Syncing takes two steps, so that emails are posted oldest first whichever
//! folder they are in: [`sync`] stores the emails it finds, and [`post`]
//! posts them and updates the posts they are in.

pub mod config;
mod html;
mod imap;
pub mod parse;
mod post;
mod sync;

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use rand::distr::SampleString;
use runelink_types::{
    channel::{NewServerChannel, ServerChannelKind},
    invite::NewServerInvite,
    server::{NewServer, ServerId, ServerVisibility},
    user::{NewUser, UserRef, UserRole},
};
use time::OffsetDateTime;

use crate::{
    auth::Authorization,
    auth_service::NAME_REUSE_DELAY,
    db,
    error::{ApiError, ApiResult},
    queries::{self, email::Mailbox},
    state::AppState,
};
use config::MailboxConfig;
use imap::{Connection, Folder, FolderKind, ImapError};

/// How often to look for changes. New emails in the inbox are usually found
/// at once.
const SYNC_INTERVAL: Duration = Duration::from_secs(60);
/// How long to wait after a failure, which doubles each time.
const MIN_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(300);
/// How long to leave out what can't be read before trying it again.
const UNREADABLE_FOR: Duration = Duration::from_secs(60 * 60);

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
    /// Emails that can't be read, by folder and UID, and since when they are
    /// left out. The UID is 0, which no email has, for folders that can't be
    /// opened, which are still tried each time.
    unreadable: HashMap<(String, u32), Instant>,
    /// Whether an email was just found to be unreadable, so that they are
    /// read one by one to find which.
    is_careful: bool,
    /// When the last sync of all folders started.
    synced_at: Option<OffsetDateTime>,
}

/// Sync a mailbox for as long as the host runs.
pub async fn run(state: AppState, config: MailboxConfig) {
    let address = config.address.clone();
    let mut delay = MIN_RETRY_DELAY;
    let mut syncer = loop {
        match Syncer::start(&state, &config).await {
            Ok(syncer) => break syncer,
            Err(error) => {
                log::error!("Failed to set up mailbox {address}: {error}");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MAX_RETRY_DELAY);
            }
        }
    };
    delay = MIN_RETRY_DELAY;
    let mut has_synced = false;
    loop {
        let Err(error) = syncer.run(&mut has_synced, &mut delay).await;
        // Trying a wrong password often can lock the account
        if matches!(error, EmailError::Imap(ImapError::Login(_))) {
            delay = MAX_RETRY_DELAY;
        }
        log::warn!(
            "Syncing mailbox {address} stopped and starts again in {} s: \
             {error}",
            delay.as_secs()
        );
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(MAX_RETRY_DELAY);
    }
}

impl Syncer {
    async fn start(
        state: &AppState,
        config: &MailboxConfig,
    ) -> ApiResult<Self> {
        let pool = &*state.db_pool;
        let mailbox =
            match queries::email::find_mailbox(pool, &config.address).await? {
                Some(mailbox) => mailbox,
                None => create_mailbox(state, config).await?,
            };
        let owner = queries::email::find_sender(pool, &mailbox.address, "")
            .await?
            .ok_or_else(|| {
                ApiError::Internal("The mailbox has no user".into())
            })?;
        let syncer = Self {
            state: state.clone(),
            config: config.clone(),
            mailbox,
            owner: UserRef::new(
                owner.user_name,
                state.config.public_host().clone(),
            ),
            unreadable: HashMap::new(),
            is_careful: false,
            synced_at: None,
        };
        queries::email::update_imap_host(
            pool,
            &syncer.mailbox.address,
            &config.imap.host,
        )
        .await?;
        // Before connecting, so that it happens even if that fails
        syncer.remove_access().await?;
        Ok(syncer)
    }

    /// Sync until something fails.
    async fn run(
        &mut self,
        has_synced: &mut bool,
        delay: &mut Duration,
    ) -> Result<std::convert::Infallible, EmailError> {
        let mut connection =
            Connection::open(&self.config.imap, &self.config.address).await?;
        loop {
            let started = Instant::now();
            let folders = connection.folders().await?;
            self.sync(&mut connection, &folders).await?;
            self.post(&folders).await?;
            *delay = MIN_RETRY_DELAY;
            if !*has_synced {
                // Now, so that they aren't told about each old email
                self.invite_users().await?;
                *has_synced = true;
                log::info!("Synced mailbox {}", self.config.address);
            }
            // New emails are found in the inbox until all folders are due
            let Some(inbox) = folders
                .iter()
                .find(|folder| folder.kind == FolderKind::Inbox)
            else {
                continue;
            };
            loop {
                let rest = SYNC_INTERVAL.saturating_sub(started.elapsed());
                let changed;
                (connection, changed) = connection.wait(inbox, rest).await?;
                if !changed {
                    break;
                }
                self.sync_folder(&mut connection, inbox).await?;
                self.post(&folders).await?;
            }
        }
    }

    /// Remove members and invites of users that the config doesn't list.
    async fn remove_access(&self) -> ApiResult<()> {
        let server_id = self.mailbox.server_id;
        let users = self.config.user_refs();
        let is_allowed =
            |user: &UserRef| *user == self.owner || users.contains(user);
        let pool = &*self.state.db_pool;
        for invite in queries::invites::get(pool, server_id, None).await? {
            let is_allowed = invite.user_ref.as_ref().is_some_and(is_allowed);
            if !invite.is_spent() && !is_allowed {
                self.state
                    .actors
                    .revoke_invite(
                        server_id,
                        invite.code,
                        Authorization::host(),
                    )
                    .await?;
            }
        }
        for (user, _) in
            queries::memberships::get_local_roles(pool, server_id).await?
        {
            if is_allowed(&user) {
                continue;
            }
            self.state
                .actors
                .delete_membership(
                    server_id,
                    user.clone(),
                    Authorization::host(),
                )
                .await?;
            log::info!("Removed {user} from mailbox {}", self.config.address);
            self.state.presence.left(user);
        }
        Ok(())
    }

    /// Log an invite for each user who has yet to join, since only they can
    /// make their home host do so.
    async fn invite_users(&self) -> ApiResult<()> {
        let server_id = self.mailbox.server_id;
        let pool = &*self.state.db_pool;
        let members =
            queries::memberships::get_local_roles(pool, server_id).await?;
        let invites = queries::invites::get(pool, server_id, None).await?;
        for user in self.config.user_refs() {
            if members.iter().any(|(member, _)| *member == user) {
                continue;
            }
            let usable = invites.iter().find(|invite| {
                invite.user_ref.as_ref() == Some(&user)
                    && invite.admits(&user, db::now())
            });
            let code = match usable {
                Some(invite) => invite.code.clone(),
                None => {
                    let new_invite = NewServerInvite {
                        user_ref: Some(user.clone()),
                        max_uses: None,
                        expires_at: Some(None),
                    };
                    self.state
                        .actors
                        .create_invite(
                            server_id,
                            new_invite,
                            self.owner.clone(),
                            Authorization::host(),
                        )
                        .await?
                        .code
                }
            };
            let host = self.state.config.public_host();
            log::info!(
                "{user} can join mailbox {} with this command, or in the web \
                 client at /servers/{host}/{server_id}/join?invite={code}\n\
                 rune server join --host {host} --server-id {server_id} \
                 --invite-code {code}",
                self.config.address
            );
        }
        Ok(())
    }
}

/// Create the server for a mailbox, along with the user that owns it. If this
/// is interrupted, they are left unused and the next attempt creates others.
async fn create_mailbox(
    state: &AppState,
    config: &MailboxConfig,
) -> ApiResult<Mailbox> {
    let address = &config.address;
    let owner =
        create_user(state, address, std::slice::from_ref(address)).await?;
    let new_server = NewServer {
        title: config.title.clone().unwrap_or_else(|| address.clone()),
        description: None,
        visibility: ServerVisibility::Private,
        discoverable: Some(false),
        default_channels: false,
    };
    let server = state
        .actors
        .create_server(new_server, owner.clone(), Authorization::host())
        .await?;
    let forum_channel_id = create_forum(state, server.id).await?;
    let history = time::Duration::days(config.history_days.into());
    let mailbox = Mailbox {
        address: address.clone(),
        server_id: server.id,
        forum_channel_id,
        synced_since: (OffsetDateTime::now_utc() - history).date(),
        imap_host: config.imap.host.clone(),
    };
    let mut tx = state.db_pool.begin().await?;
    queries::email::insert_mailbox(&mut *tx, &mailbox).await?;
    // No email comes from an empty address
    let owner = queries::email::Sender {
        user_name: owner.name,
        display_name: None,
    };
    queries::email::upsert_sender(&mut *tx, address, "", &owner).await?;
    tx.commit().await?;
    Ok(mailbox)
}

async fn create_forum(
    state: &AppState,
    server_id: ServerId,
) -> ApiResult<runelink_types::channel::ServerChannelId> {
    let new_channel = NewServerChannel {
        kind: ServerChannelKind::Forum,
        title: "mail".into(),
        description: None,
        metadata: None,
        parent_channel_id: None,
    };
    let channel = state
        .actors
        .create_channel(server_id, new_channel, Authorization::host())
        .await?;
    Ok(channel.id)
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
