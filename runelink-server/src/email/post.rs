//! Posts stored emails, and keeps the posts as the mailbox has them.

use runelink_types::{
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
    Syncer, create_user,
    imap::{Folder, FolderKind},
    names_of,
    parse::{self, Address, Email},
    send, set_display_name,
};
use crate::{
    auth::Authorization,
    error::{ApiError, ApiResult},
    queries::{
        self,
        email::{DeletedEmail, PendingEmail},
        outgoing_emails::{Outgoing, Status},
    },
};

/// How many emails to read from the database at once.
const BATCH: i64 = 100;

/// How much earlier an email must have been in no folder already to count as
/// deleted. It may only be moving to a folder that was already checked.
const MISSING_FOR: time::Duration = time::Duration::seconds(30);

/// How long to wait for the copy among the sent emails of one that the mailbox
/// got from its own address.
const SENT_DELAY: time::Duration = time::Duration::minutes(3);

/// How many of a chain's last emails to look for a quote in.
const QUOTABLE_EMAILS: i64 = 50;

impl Syncer {
    /// Post new emails, oldest first.
    pub(super) async fn post(&self, folders: &[Folder]) -> ApiResult<()> {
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
        Ok(())
    }

    /// Post an email as a message of its chain's post, or as a new post.
    async fn post_email(&self, pending: PendingEmail) -> ApiResult<()> {
        let PendingEmail {
            id,
            received_at,
            email: Json(mut email),
            sent,
        } = pending;
        let pool = &*self.state.db_pool;
        let mailbox = &self.mailbox;
        if sent
            && let Some(header_id) = &email.header_id
            && let Some(outgoing) = queries::outgoing_emails::find_sent(
                pool,
                mailbox.forum_channel_id,
                header_id,
            )
            .await?
        {
            // Some providers save it before they confirm that it was sent
            if outgoing.status == Status::Sending {
                return Ok(());
            }
            return self.link_sent(id, outgoing).await;
        }
        // Its copy among the sent emails may be saved after others arrive
        if !sent
            && email.from.address == mailbox.address
            && (OffsetDateTime::now_utc() - received_at < SENT_DELAY
                || self.may_miss_emails())
        {
            return Ok(());
        }
        let author = if sent {
            email.metadata.insert("sent".into(), json!(true));
            // Nobody checks these
            email.metadata.remove("dmarc");
            self.owner.clone()
        } else {
            self.sender(&email.from).await?
        };
        let header_ids = email.header_ids();
        let chains =
            queries::email::get_chains(pool, &mailbox.address, &header_ids)
                .await?;
        let base_subject =
            parse::base_subject(email.subject.as_deref().unwrap_or_default());
        let Some(chain) = chains
            .iter()
            .find(|chain| chain.base_subject == base_subject)
        else {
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
            let mut tx = pool.begin().await?;
            let chain_id = queries::email::insert_chain(
                &mut *tx,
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
                None,
                &header_ids,
            )
            .await?;
            tx.commit().await?;
            return Ok(());
        };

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
        let others =
            queries::email::get_texts(pool, chain.id, QUOTABLE_EMAILS).await?;
        let hidden_quote = parse::known_quote_start(&email.body, &others)
            .map(|start| email.body.split_off(start));
        if hidden_quote.is_some() {
            email.metadata.insert("quote_hidden".into(), json!(true));
        }
        if !sent {
            // It opens the post again, even if a member just closed it
            queries::outgoing_emails::want_archived(
                pool,
                chain.thread_id,
                None,
            )
            .await?;
        }
        let message = new_message(id, author, email, reply_to);
        let posted = self
            .state
            .actors
            .import_message(
                chain.text_channel_id,
                message,
                Some(received_at),
                Authorization::host(),
            )
            .await;
        let message_id = match posted {
            Ok(message) => message.id,
            // Posted before this was interrupted
            Err(ApiError::DuplicateMessage(message)) => message.id,
            Err(error) => return Err(error),
        };
        let mut tx = pool.begin().await?;
        queries::email::update_posted(
            &mut tx,
            id,
            chain.id,
            message_id,
            hidden_quote.as_deref(),
            &header_ids,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Record that an email is one that a member sent from here.
    async fn link_sent(
        &self,
        email_id: Uuid,
        outgoing: Outgoing,
    ) -> ApiResult<()> {
        let message_id = outgoing.message_id;
        if outgoing.status == Status::Unknown {
            send::update(
                &self.state,
                &outgoing,
                Status::Done,
                time::Duration::ZERO,
                json!({ "status": "sent", "sent": true }),
            )
            .await?;
        }
        let mut tx = self.state.db_pool.begin().await?;
        let chain_id =
            queries::outgoing_emails::upsert_chain(&mut *tx, message_id)
                .await?;
        queries::email::update_posted(
            &mut tx,
            email_id,
            chain_id,
            message_id,
            None,
            &[],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The user that stands for whoever an email is from.
    async fn sender(&self, from: &Address) -> ApiResult<UserRef> {
        let pool = &*self.state.db_pool;
        let mailbox = &self.mailbox.address;
        let address = &*from.address;
        let Some(known) =
            queries::email::find_sender(pool, mailbox, address).await?
        else {
            let user_ref = create_user(
                &self.state,
                &from.address,
                &self.display_names(address, from.name.as_deref()),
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
                &self.display_names(address, None),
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

    /// The display names for a sender, best first. They always show the
    /// address, since anyone can send an email with any name.
    fn display_names(&self, address: &str, name: Option<&str>) -> Vec<String> {
        if address == self.mailbox.address {
            return vec![
                format!("Unverified: {address}"),
                "Unverified sender".into(),
            ];
        }
        if address.is_empty() {
            return vec!["Unknown sender".into()];
        }
        if !address.is_ascii() {
            // Such as with a Cyrillic "а", to look like another address
            return vec![
                format!("Not only ASCII: {address}"),
                "Unknown sender".into(),
            ];
        }
        let mut names = name
            // Which would look like the address
            .filter(|name| !name.contains(['@', '＠', '﹫']))
            .map(|name| format!("{name} ({address})"))
            .into_iter()
            .collect::<Vec<_>>();
        names.push(address.into());
        // The end shows who it is really from
        let end = address.chars().rev().take(60).collect::<Vec<_>>();
        names.push(format!("…{}", end.into_iter().rev().collect::<String>()));
        names
    }

    /// Delete the messages of emails that were deleted, and the posts that
    /// nothing is left of. Only right after all folders were synced, since an
    /// email may have moved.
    pub(super) async fn delete_missing(
        &self,
        synced_at: OffsetDateTime,
    ) -> ApiResult<()> {
        let pool = &*self.state.db_pool;
        let address = &self.mailbox.address;
        if self.may_miss_emails() {
            return Ok(());
        }
        let missing_since = synced_at - MISSING_FOR;
        for email in
            queries::email::get_deleted(pool, address, missing_since).await?
        {
            let id = email.id;
            if let Err(error) = self.delete_email(email).await {
                log::error!("Failed to delete email {id}: {error}");
            }
        }
        for (chain_id, thread_id) in
            queries::email::get_empty_chains(pool, address).await?
        {
            if let Some(thread_id) = thread_id {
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

    /// Delete an email and its message.
    async fn delete_email(&self, email: DeletedEmail) -> ApiResult<()> {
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
        queries::email::delete_email(&*self.state.db_pool, email.id).await
    }

    /// Close the posts of chains that aren't in the inbox and open the others,
    /// and note which folders they are in, as labels, and how many emails are
    /// unread.
    pub(super) async fn update_threads(
        &self,
        folders: &[Folder],
    ) -> ApiResult<()> {
        let inbox = names_of(folders, FolderKind::Inbox);
        for chain in queries::email::get_chain_states(
            &*self.state.db_pool,
            &self.mailbox.address,
        )
        .await?
        {
            let archived = chain.wanted_archived.unwrap_or_else(|| {
                !chain.folders.iter().any(|name| inbox.contains(name))
            });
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
                Err(error) => {
                    log::error!(
                        "Failed to update post {}: {error}",
                        chain.thread_id
                    );
                }
            }
        }
        Ok(())
    }
}

/// The message to post for an email.
fn new_message(
    id: Uuid,
    author: UserRef,
    email: Email,
    reply_to: Option<MessageId>,
) -> NewMessage {
    let body = match email.body.trim_end() {
        "" => "(no text)",
        body => body,
    };
    let mut metadata = Metadata::new();
    metadata.insert("email".into(), email.metadata.into());
    NewMessage {
        author,
        body: body.into(),
        reply_to,
        metadata: Some(metadata),
        idempotency_key: Some(id.into()),
    }
}
