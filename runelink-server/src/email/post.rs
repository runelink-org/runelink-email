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
    EmailResult, Syncer, create_user,
    imap::{Folder, FolderKind},
    names_of,
    parse::{self, Address, Email},
    set_display_name,
};
use crate::{
    auth::Authorization,
    error::{ApiError, ApiResult},
    queries::{
        self,
        email::{DeletedEmail, PendingEmail},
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
    pub(super) async fn post(&self, folders: &[Folder]) -> EmailResult<()> {
        self.record_interrupted().await?;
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
                if let Err(error) = self.post_email(email, &sent_folders).await
                {
                    log::error!("Failed to post email {id}: {error}");
                    // It may only be missing from the records
                    self.record_interrupted().await?;
                }
            }
        }
        self.delete_missing().await?;
        self.update_threads(folders).await?;
        Ok(())
    }

    /// Record emails that were posted before this was interrupted, so that
    /// others of their chains go to the same post.
    async fn record_interrupted(&self) -> ApiResult<()> {
        let pool = &*self.state.db_pool;
        let address = &self.mailbox.address;
        for posted in queries::email::get_interrupted(pool, address).await? {
            let Json(email) = &posted.email;
            let mut tx = pool.begin().await?;
            let chain_id = match posted.chain_id {
                Some(chain_id) => chain_id,
                None => {
                    let subject = email.subject.as_deref().unwrap_or_default();
                    queries::email::insert_chain(
                        &mut *tx,
                        address,
                        &parse::base_subject(subject),
                        posted.thread_id,
                        None,
                    )
                    .await?
                }
            };
            queries::email::update_posted(
                &mut tx,
                posted.id,
                chain_id,
                Some(posted.message_id),
                &email.header_ids(),
            )
            .await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// Post an email as a message of its chain's post, or as a new post.
    async fn post_email(
        &self,
        pending: PendingEmail,
        sent_folders: &[String],
    ) -> ApiResult<()> {
        let PendingEmail {
            id,
            received_at,
            email: Json(mut email),
            sent,
        } = pending;
        let pool = &*self.state.db_pool;
        let mailbox = &self.mailbox;
        if let Some(chain_id) =
            queries::email::find_first_arrival(pool, &mailbox.address, &email)
                .await?
        {
            let mut conn = pool.acquire().await?;
            return queries::email::update_posted(
                &mut conn,
                id,
                chain_id,
                None,
                &[],
            )
            .await;
        }
        // Its copy among the sent emails may be saved after others arrive
        if !sent
            && email.from.address == mailbox.address
            && (OffsetDateTime::now_utc() - received_at < SENT_DELAY
                || self.may_miss_emails(Some(sent_folders)))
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
                Some(message.id),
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
        let quote = email.quote_start.and_then(|start| email.body.get(start..));
        let is_quote_known = match quote {
            Some(quote) => {
                let others = queries::email::get_quotable(
                    pool,
                    chain.id,
                    QUOTABLE_EMAILS,
                )
                .await?;
                parse::is_known_quote(
                    quote,
                    email.subject.as_deref().unwrap_or_default(),
                    &others,
                )
            }
            None => false,
        };
        let message = new_message(id, author, email, reply_to, is_quote_known);
        let message_id = self
            .state
            .actors
            .import_message(
                chain.text_channel_id,
                message,
                Some(received_at),
                Authorization::host(),
            )
            .await?
            .id;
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
            Some(message_id),
            &header_ids,
        )
        .await?;
        tx.commit().await?;
        Ok(())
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
        names.push("Unknown sender".into());
        names
    }

    /// Delete the messages of emails that were deleted, and the posts that
    /// nothing is left of.
    async fn delete_missing(&self) -> ApiResult<()> {
        let pool = &*self.state.db_pool;
        let address = &self.mailbox.address;
        // Posting may take long, so this goes by when the folders were read
        let Some(synced_at) = self.synced_at else {
            return Ok(());
        };
        if self.may_miss_emails(None) {
            return Ok(());
        }
        let missing_since = synced_at - MISSING_FOR;
        for email in
            queries::email::get_deleted(pool, address, missing_since).await?
        {
            let id = email.id;
            if let Err(error) = self.delete_email(email, missing_since).await {
                log::error!("Failed to delete email {id}: {error}");
            }
        }
        for (chain_id, thread_id) in
            queries::email::get_empty_chains(pool, address).await?
        {
            // Posts that members wrote notes in stay
            if let Some(thread_id) = thread_id
                && !self
                    .state
                    .actors
                    .delete_empty_thread(self.mailbox.server_id, thread_id)
                    .await?
            {
                continue;
            }
            queries::email::delete_chain(pool, chain_id).await?;
        }
        Ok(())
    }

    /// Delete an email and its message, unless that stands for another.
    async fn delete_email(
        &self,
        email: DeletedEmail,
        missing_since: OffsetDateTime,
    ) -> ApiResult<()> {
        let pool = &*self.state.db_pool;
        let mut tx = pool.begin().await?;
        if queries::email::give_message(&mut *tx, email.id, missing_since)
            .await?
        {
            queries::email::delete_email(&mut *tx, email.id).await?;
            tx.commit().await?;
            return Ok(());
        }
        drop(tx);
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
        queries::email::delete_email(pool, email.id).await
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
