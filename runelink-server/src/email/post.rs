//! Posts stored emails, and keeps the posts as the mailbox has them.

use runelink_types::{
    channel::TextChannelId,
    message::{MessageId, NewMessage},
    metadata::Metadata,
    thread::{NewServerThread, ServerThreadUpdate},
    user::UserRef,
};
use serde_json::json;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    EmailResult, Syncer, create_user,
    imap::{Folder, FolderKind},
    names_of,
    parse::{self, Address, Email},
    set_display_name,
};
use crate::{
    auth::Authorization,
    error::{ApiError, ApiResult},
    queries::{self, email::PendingEmail},
};

/// How many emails to read from the database at once.
const BATCH: i64 = 100;

/// How long an email must be in no folder to count as deleted. It may only be
/// moving to a folder that was already checked.
const MISSING_FOR: time::Duration = time::Duration::seconds(30);

impl Syncer {
    pub(super) async fn post(&self, folders: &[Folder]) -> EmailResult<()> {
        let sent_folders = names_of(folders, FolderKind::Sent);
        let mut after: Option<(OffsetDateTime, Uuid)> = None;
        loop {
            let emails = queries::email::get_pending(
                &*self.state.db_pool,
                &self.config.address,
                &sent_folders,
                after,
                BATCH,
            )
            .await?;
            let Some(last) = emails.last() else {
                break;
            };
            after = Some((last.received_at, last.id));
            for email in emails {
                let id = email.id;
                // One that can't be posted doesn't hold up the others, and
                // is tried again the next time
                if let Err(error) = self.post_email(email).await {
                    log::error!("Failed to post email {id}: {error}");
                }
            }
        }
        self.delete_missing().await?;
        self.update_threads(folders).await?;
        Ok(())
    }

    /// Post an email as a message of its chain's post, or as a new post. If
    /// this is interrupted, doing it again finds the message by its
    /// idempotency key.
    async fn post_email(&self, pending: PendingEmail) -> ApiResult<()> {
        let PendingEmail {
            id,
            received_at,
            email: Json(mut email),
            sent,
        } = pending;
        let pool = &*self.state.db_pool;
        let mailbox = &self.mailbox;
        let author = if sent {
            email.metadata.insert("sent".into(), json!(true));
            self.owner.clone()
        } else {
            self.sender(&email.from).await?
        };
        let header_ids = email
            .header_id
            .iter()
            .chain(&email.references)
            .cloned()
            .collect::<Vec<_>>();
        let chains =
            queries::email::get_chains(pool, &mailbox.address, &header_ids)
                .await?;
        let base_subject =
            parse::base_subject(email.subject.as_deref().unwrap_or_default());
        let same_subject = chains
            .iter()
            .filter(|chain| chain.base_subject == base_subject)
            .collect::<Vec<_>>();

        let Some(chain) = same_subject.first() else {
            let created = self
                .state
                .actors
                .import_thread(
                    mailbox.server_id,
                    mailbox.forum_channel_id,
                    NewServerThread {
                        starter_message_id: None,
                        title: Some(
                            email
                                .subject
                                .clone()
                                .unwrap_or_else(|| "(no subject)".into()),
                        ),
                        metadata: None,
                        first_message: None,
                        starter_message: Some(new_message(
                            id,
                            author.clone(),
                            email,
                            None,
                            false,
                        )),
                    },
                    author,
                    Some(received_at),
                    Authorization::host(),
                )
                .await?;
            let message = created.starter_message.ok_or_else(|| {
                ApiError::Internal("The post has no starter message".into())
            })?;
            let chain_id = Uuid::new_v4();
            let mut tx = pool.begin().await?;
            queries::email::insert_chain(
                &mut *tx,
                chain_id,
                &mailbox.address,
                &base_subject,
                created.thread.id,
                chains.first().map(|chain| chain.id),
            )
            .await?;
            queries::email::update_posted(
                &mut tx,
                id,
                chain_id,
                message.id,
                &header_ids,
            )
            .await?;
            tx.commit().await?;
            return Ok(());
        };

        // The email it replies to is the one it most likely quotes
        let parent = match email.references.first() {
            Some(parent) => {
                queries::email::find_message(pool, chain.id, parent).await?
            }
            None => None,
        };
        let reply_to = parent
            // The starter message is in the forum's text channel
            .filter(|(_, channel)| *channel == chain.text_channel_id)
            .map(|(message_id, _)| message_id);
        let message =
            new_message(id, author, email, reply_to, parent.is_some());
        let message_id = self
            .import_message(chain.text_channel_id, message, received_at)
            .await?;
        let mut tx = pool.begin().await?;
        queries::email::relate_chains(
            &mut *tx,
            &same_subject
                .iter()
                .map(|chain| chain.id)
                .collect::<Vec<_>>(),
            chain.id,
        )
        .await?;
        queries::email::update_posted(
            &mut tx,
            id,
            chain.id,
            message_id,
            &header_ids,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn import_message(
        &self,
        text_channel_id: TextChannelId,
        message: NewMessage,
        received_at: OffsetDateTime,
    ) -> ApiResult<MessageId> {
        let imported = self
            .state
            .actors
            .import_message(
                text_channel_id,
                message,
                Some(received_at),
                Authorization::host(),
            )
            .await;
        match imported {
            Ok(message) => Ok(message.id),
            Err(ApiError::DuplicateMessage(message_ref)) => Ok(message_ref.id),
            Err(error) => Err(error),
        }
    }

    /// The user that stands for whoever an email is from.
    async fn sender(&self, from: &Address) -> ApiResult<UserRef> {
        let pool = &*self.state.db_pool;
        let mailbox = &self.mailbox.address;
        // The empty address is the mailbox's own
        let address = match &*from.address {
            "" => "(unknown)",
            address => address,
        };
        let Some(known) =
            queries::email::find_sender(pool, mailbox, address).await?
        else {
            let user_ref = create_user(
                &self.state,
                &from.address,
                &display_names(address, from.name.as_deref()),
            )
            .await?;
            let sender = queries::email::Sender {
                user_name: user_ref.name.clone(),
                display_name: from.name.clone(),
            };
            queries::email::upsert_sender(pool, mailbox, address, &sender)
                .await?;
            return Ok(user_ref);
        };
        let user_ref = UserRef::new(
            known.user_name.clone(),
            self.state.config.public_host().clone(),
        );
        // Services such as GitHub send for many people from one address, so
        // naming it after one of them would be wrong for the rest
        if known.display_name.is_some() && known.display_name != from.name {
            set_display_name(
                &self.state,
                &user_ref,
                &display_names(address, None),
            )
            .await?;
            let sender = queries::email::Sender {
                display_name: None,
                ..known
            };
            queries::email::upsert_sender(pool, mailbox, address, &sender)
                .await?;
        }
        Ok(user_ref)
    }

    /// Delete the messages of emails that were deleted, and the posts that
    /// nothing is left of.
    async fn delete_missing(&self) -> ApiResult<()> {
        let pool = &*self.state.db_pool;
        let address = &self.mailbox.address;
        for email in
            queries::email::get_deleted(pool, address, MISSING_FOR).await?
        {
            if let Some((message_id, text_channel_id)) = email.message {
                self.state
                    .actors
                    .delete_message(
                        text_channel_id,
                        message_id,
                        Authorization::host(),
                    )
                    .await?;
            }
            queries::email::delete_email(pool, email.id).await?;
        }
        for (chain_id, empty_thread_id) in
            queries::email::get_empty_chains(pool, address).await?
        {
            // Members may have written notes in it, which stay
            if let Some(thread_id) = empty_thread_id {
                self.state
                    .actors
                    .delete_thread(
                        self.mailbox.server_id,
                        thread_id,
                        Authorization::host(),
                    )
                    .await?;
            }
            queries::email::delete_chain(pool, chain_id).await?;
        }
        Ok(())
    }

    /// Close the posts of chains that aren't in the inbox and open the others,
    /// and note which folders they are in, as labels, and how many emails are
    /// unread.
    async fn update_threads(&self, folders: &[Folder]) -> ApiResult<()> {
        let inbox = names_of(folders, FolderKind::Inbox);
        for chain in queries::email::get_chain_states(
            &*self.state.db_pool,
            &self.mailbox.address,
        )
        .await?
        {
            let archived =
                !chain.folders.iter().any(|name| inbox.contains(name));
            let mut titles = folders
                .iter()
                .filter(|folder| {
                    folder.kind != FolderKind::All
                        && chain.folders.contains(&folder.name)
                })
                .map(|folder| &*folder.title)
                .collect::<Vec<_>>();
            titles.sort_unstable();
            let mut email = Metadata::new();
            email.insert("labels".into(), json!(titles));
            email.insert("unread".into(), json!(chain.unread));
            if let Some(thread_id) = chain.related_thread_id {
                email.insert("related_thread_id".into(), json!(thread_id));
            }
            let mut metadata = Metadata::new();
            metadata.insert("email".into(), email.into());
            let is_same = chain
                .metadata
                .is_some_and(|Json(current)| current == metadata);
            if is_same && chain.archived == archived {
                continue;
            }
            let update = ServerThreadUpdate {
                expected_updated_at: chain.updated_at,
                title: None,
                metadata: (!is_same).then_some(Some(metadata)),
                archived: (chain.archived != archived).then_some(archived),
            };
            let updated = self
                .state
                .actors
                .update_thread(
                    self.mailbox.server_id,
                    chain.thread_id,
                    update,
                    Authorization::host(),
                )
                .await;
            match updated {
                // It just changed, so this waits until the next time
                Ok(_) | Err(ApiError::Conflict(_) | ApiError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// The message to post for an email. It leaves out the text that the email
/// quotes at its end if that `is_quote_known`.
fn new_message(
    id: Uuid,
    author: UserRef,
    email: Email,
    reply_to: Option<MessageId>,
    is_quote_known: bool,
) -> NewMessage {
    let mut body = email.body;
    let mut details = email.metadata;
    if is_quote_known
        && let Some(start) = email.quote_start
        && body.is_char_boundary(start)
    {
        body.truncate(body[..start].trim_end().len());
        details.insert("quote_hidden".into(), json!(true));
    }
    if body.is_empty() {
        body.push_str("(no text)");
    }
    let mut metadata = Metadata::new();
    metadata.insert("email".into(), details.into());
    NewMessage {
        author,
        body,
        reply_to,
        metadata: Some(metadata),
        idempotency_key: Some(id.into()),
    }
}

/// The display names for a sender, best first. They always show the address,
/// since anyone can send an email with any name.
fn display_names(address: &str, name: Option<&str>) -> Vec<String> {
    let mut names = name
        // Which would look like the address
        .filter(|name| !name.contains('@'))
        .map(|name| format!("{name} ({address})"))
        .into_iter()
        .collect::<Vec<_>>();
    names.push(address.into());
    // The end shows who it is really from
    let end = address.chars().rev().take(60).collect::<Vec<_>>();
    names.push(format!("…{}", end.into_iter().rev().collect::<String>()));
    names.push("Unknown sender".into());
    names
}
