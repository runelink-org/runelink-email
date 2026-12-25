//! Mailboxes, and the emails synced from them.

use std::collections::HashMap;

use runelink_types::{
    channel::{ServerChannelId, TextChannelId},
    message::MessageId,
    metadata::Metadata,
    server::ServerId,
    thread::ServerThreadId,
};
use sqlx::{PgConnection, PgExecutor, types::Json};
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::{
    email::parse::{Email, text_hash},
    error::{ApiError, ApiResult},
};

/// Where a mailbox's emails are posted.
#[derive(Clone, Debug)]
pub struct Mailbox {
    pub address: String,
    pub server_id: ServerId,
    pub forum_channel_id: ServerChannelId,
    pub synced_since: Date,
    pub imap_account: String,
}

pub async fn find_mailbox(
    executor: impl PgExecutor<'_>,
    address: &str,
) -> ApiResult<Option<Mailbox>> {
    let mailbox = sqlx::query_as!(
        Mailbox,
        r#"
        SELECT address, server_id, forum_channel_id, synced_since, imap_account
        FROM mailboxes
        WHERE address = $1;
        "#,
        address,
    )
    .fetch_optional(executor)
    .await?;
    Ok(mailbox)
}

pub async fn insert_mailbox(
    executor: impl PgExecutor<'_>,
    mailbox: &Mailbox,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        INSERT INTO mailboxes (
            address, server_id, forum_channel_id, synced_since, imap_account
        )
        VALUES ($1, $2, $3, $4, $5);
        "#,
        mailbox.address,
        mailbox.server_id.as_uuid(),
        mailbox.forum_channel_id.as_uuid(),
        mailbox.synced_since,
        mailbox.imap_account,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// Forget a mailbox's folders if it moved to another provider, since the UIDs
/// there mean other emails.
pub async fn update_imap_account(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    imap_account: &str,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        WITH moved AS (
            UPDATE mailboxes
            SET imap_account = $2
            WHERE address = $1 AND imap_account <> $2
            RETURNING address
        )
        DELETE FROM email_folders
        WHERE mailbox IN (SELECT address FROM moved);
        "#,
        mailbox,
        imap_account,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// The user that stands for an address, and the only display name that it has
/// used, if there is one.
pub struct Sender {
    pub user_name: String,
    pub display_name: Option<String>,
}

pub async fn find_sender(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    address: &str,
) -> ApiResult<Option<Sender>> {
    let sender = sqlx::query_as!(
        Sender,
        r#"
        SELECT user_name, display_name
        FROM email_senders
        WHERE mailbox = $1 AND address = $2;
        "#,
        mailbox,
        address,
    )
    .fetch_optional(executor)
    .await?;
    Ok(sender)
}

pub async fn upsert_sender(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    address: &str,
    sender: &Sender,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        INSERT INTO email_senders (mailbox, address, user_name, display_name)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (mailbox, address) DO UPDATE
        SET display_name = EXCLUDED.display_name;
        "#,
        mailbox,
        address,
        sender.user_name,
        sender.display_name,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// Forget the folders that the mailbox no longer has, with their copies.
pub async fn retain_folders(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    folders: &[String],
) -> ApiResult<()> {
    sqlx::query!(
        "DELETE FROM email_folders WHERE mailbox = $1 AND name <> ALL($2);",
        mailbox,
        folders,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// Store a folder. Its copies are forgotten if their UIDs are no longer valid.
pub async fn upsert_folder(
    conn: &mut PgConnection,
    mailbox: &str,
    folder: &str,
    uid_validity: u32,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        DELETE FROM email_folders
        WHERE mailbox = $1 AND name = $2 AND uid_validity <> $3;
        "#,
        mailbox,
        folder,
        i64::from(uid_validity),
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        r#"
        INSERT INTO email_folders (mailbox, name, uid_validity)
        VALUES ($1, $2, $3)
        ON CONFLICT DO NOTHING;
        "#,
        mailbox,
        folder,
        i64::from(uid_validity),
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// The UIDs known in a folder, and whether each is seen.
pub async fn get_copies(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    folder: &str,
) -> ApiResult<HashMap<u32, bool>> {
    let rows = sqlx::query!(
        "SELECT uid, seen FROM email_copies WHERE mailbox = $1 AND folder = $2;",
        mailbox,
        folder,
    )
    .fetch_all(executor)
    .await?;
    rows.into_iter()
        .map(|row| {
            let uid = u32::try_from(row.uid)
                .map_err(|_| ApiError::Internal("Invalid UID".into()))?;
            Ok((uid, row.seen))
        })
        .collect()
}

pub async fn delete_copies(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    folder: &str,
    uids: &[u32],
) -> ApiResult<()> {
    let uids = uids.iter().copied().map(i64::from).collect::<Vec<_>>();
    sqlx::query!(
        r#"
        DELETE FROM email_copies
        WHERE mailbox = $1 AND folder = $2 AND uid = ANY($3);
        "#,
        mailbox,
        folder,
        &uids,
    )
    .execute(executor)
    .await?;
    Ok(())
}

pub async fn update_seen(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    folder: &str,
    uids: &[u32],
    seen: bool,
) -> ApiResult<()> {
    let uids = uids.iter().copied().map(i64::from).collect::<Vec<_>>();
    sqlx::query!(
        r#"
        UPDATE email_copies
        SET seen = $4
        WHERE mailbox = $1 AND folder = $2 AND uid = ANY($3);
        "#,
        mailbox,
        folder,
        &uids,
        seen,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// An email found in a folder.
pub struct Copy<'a> {
    pub mailbox: &'a str,
    pub folder: &'a str,
    pub uid: u32,
    pub seen: bool,
}

/// Store a copy of an email that is already known, returning whether it is.
pub async fn insert_copy(
    executor: impl PgExecutor<'_>,
    copy: &Copy<'_>,
    fingerprint: &[u8],
) -> ApiResult<bool> {
    let result = sqlx::query!(
        r#"
        INSERT INTO email_copies (mailbox, folder, uid, email_id, seen)
        SELECT $1, $2, $3, id, $4
        FROM emails
        WHERE mailbox = $1 AND fingerprint = $5
        ON CONFLICT (mailbox, folder, uid) DO UPDATE
        SET seen = EXCLUDED.seen;
        "#,
        copy.mailbox,
        copy.folder,
        i64::from(copy.uid),
        copy.seen,
        fingerprint,
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Store an email to post.
pub async fn insert_email(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    fingerprint: &[u8],
    received_at: OffsetDateTime,
    email: &Email,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        INSERT INTO emails (
            id, mailbox, fingerprint, header_id, text_hash, received_at,
            content
        )
        VALUES (gen_random_uuid(), $1, $2, $3, $4, $5, $6)
        ON CONFLICT (mailbox, fingerprint) DO NOTHING;
        "#,
        mailbox,
        fingerprint,
        email.header_id,
        &text_hash(email),
        received_at,
        Json(email) as _,
    )
    .execute(executor)
    .await?;
    Ok(())
}

pub struct PendingEmail {
    pub id: Uuid,
    pub received_at: OffsetDateTime,
    pub email: Json<Email>,
    /// Whether it is in the folder of sent emails.
    pub sent: bool,
}

/// The next emails to post, oldest first, after those up to `after`. One that
/// also arrived elsewhere waits for its copy in a folder of sent emails, which
/// shows who it is from.
pub async fn get_pending(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    sent_folders: &[String],
    after: Option<(OffsetDateTime, Uuid)>,
    limit: i64,
) -> ApiResult<Vec<PendingEmail>> {
    let (after_time, after_id) = after.unzip();
    let emails = sqlx::query_as!(
        PendingEmail,
        r#"
        SELECT
            id,
            received_at,
            content AS "email!: Json<Email>",
            EXISTS (
                SELECT 1 FROM email_copies c
                WHERE c.email_id = e.id AND c.folder = ANY($2)
            ) AS "sent!"
        FROM emails e
        WHERE mailbox = $1 AND content IS NOT NULL AND missing_since IS NULL
            AND (
                $3::TIMESTAMPTZ IS NULL
                OR (received_at, id) > ($3, $4::UUID)
            )
            AND NOT EXISTS (
                SELECT 1 FROM emails o
                JOIN email_copies c ON c.email_id = o.id
                WHERE o.mailbox = $1 AND o.header_id = e.header_id
                    AND o.text_hash = e.text_hash AND o.id <> e.id
                    AND o.content IS NOT NULL AND c.folder = ANY($2)
                    AND NOT EXISTS (
                        SELECT 1 FROM email_copies own
                        WHERE own.email_id = e.id AND own.folder = ANY($2)
                    )
            )
        ORDER BY received_at, id
        LIMIT $5;
        "#,
        mailbox,
        sent_folders,
        after_time,
        after_id,
        limit,
    )
    .fetch_all(executor)
    .await?;
    Ok(emails)
}

/// A chain that shares emails with another.
pub struct Chain {
    pub id: Uuid,
    pub base_subject: String,
    pub text_channel_id: TextChannelId,
}

/// The chains with emails that have or refer to any of these IDs, oldest
/// first.
pub async fn get_chains(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    header_ids: &[String],
) -> ApiResult<Vec<Chain>> {
    let chains = sqlx::query_as!(
        Chain,
        r#"
        SELECT c.id, c.base_subject, t.text_channel_id
        FROM email_chains c
        JOIN server_threads t ON t.id = c.thread_id
        WHERE c.mailbox = $1 AND c.id IN (
            SELECT chain_id FROM email_chain_references
            WHERE header_id = ANY($2)
        )
        ORDER BY c.created_at, c.id;
        "#,
        mailbox,
        header_ids,
    )
    .fetch_all(executor)
    .await?;
    Ok(chains)
}

/// An email that was posted, though that wasn't recorded.
pub struct InterruptedEmail {
    pub id: Uuid,
    pub email: Json<Email>,
    pub message_id: MessageId,
    pub thread_id: ServerThreadId,
    /// The chain of the thread, unless that wasn't recorded either.
    pub chain_id: Option<Uuid>,
}

pub async fn get_interrupted(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
) -> ApiResult<Vec<InterruptedEmail>> {
    let emails = sqlx::query_as!(
        InterruptedEmail,
        r#"
        SELECT e.id, e.content AS "email!: Json<Email>",
            m.id AS message_id, t.id AS thread_id, c.id AS "chain_id?"
        FROM emails e
        JOIN messages m ON m.idempotency_key = e.id
        JOIN server_threads t
            ON t.text_channel_id = m.text_channel_id
            OR t.starter_message_id = m.id
        LEFT JOIN email_chains c ON c.thread_id = t.id
        WHERE e.mailbox = $1 AND e.content IS NOT NULL;
        "#,
        mailbox,
    )
    .fetch_all(executor)
    .await?;
    Ok(emails)
}

/// The chain where an email was already posted that arrived twice.
pub async fn find_first_arrival(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    email: &Email,
) -> ApiResult<Option<Uuid>> {
    let chain_id = sqlx::query_scalar!(
        r#"
        SELECT chain_id AS "chain_id!"
        FROM emails
        WHERE mailbox = $1 AND header_id = $2 AND text_hash = $3
            AND message_id IS NOT NULL AND chain_id IS NOT NULL
        LIMIT 1;
        "#,
        mailbox,
        email.header_id,
        &text_hash(email),
    )
    .fetch_optional(executor)
    .await?;
    Ok(chain_id)
}

/// Let the message of an email that arrived twice stand for the other one,
/// returning whether there is one that hasn't been missing since a time.
pub async fn give_message(
    executor: impl PgExecutor<'_>,
    email_id: Uuid,
    missing_since: OffsetDateTime,
) -> ApiResult<bool> {
    let result = sqlx::query!(
        r#"
        UPDATE emails other
        SET message_id = given.message_id
        FROM emails given
        WHERE given.id = $1 AND given.message_id IS NOT NULL
            AND other.id = (
                SELECT id FROM emails o
                WHERE o.chain_id = given.chain_id
                    AND o.header_id = given.header_id
                    AND o.text_hash = given.text_hash
                    AND o.message_id IS NULL
                    AND (o.missing_since IS NULL OR o.missing_since > $2)
                ORDER BY o.missing_since NULLS FIRST
                LIMIT 1
            );
        "#,
        email_id,
        missing_since,
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// An email that others in its chain may quote.
pub struct Quotable {
    pub body: String,
    pub sender_name: Option<String>,
    pub sender_address: Option<String>,
}

/// A chain's last emails, as they were posted.
pub async fn get_quotable(
    executor: impl PgExecutor<'_>,
    chain_id: Uuid,
    limit: i64,
) -> ApiResult<Vec<Quotable>> {
    let emails = sqlx::query_as!(
        Quotable,
        r#"
        SELECT m.body AS "body!",
            m.metadata -> 'email' -> 'from' ->> 'name' AS sender_name,
            m.metadata -> 'email' -> 'from' ->> 'address' AS sender_address
        FROM emails e
        JOIN messages m ON m.id = e.message_id
        WHERE e.chain_id = $1 AND m.body IS NOT NULL
        ORDER BY e.received_at DESC
        LIMIT $2;
        "#,
        chain_id,
        limit,
    )
    .fetch_all(executor)
    .await?;
    Ok(emails)
}

/// The message of a chain's email with this ID, and its text channel.
pub async fn find_message(
    executor: impl PgExecutor<'_>,
    chain_id: Uuid,
    header_id: &str,
) -> ApiResult<Option<(MessageId, TextChannelId)>> {
    let row = sqlx::query!(
        r#"
        SELECT m.id, m.text_channel_id
        FROM emails e
        JOIN messages m ON m.id = e.message_id
        WHERE e.chain_id = $1 AND e.header_id = $2
        LIMIT 1;
        "#,
        chain_id,
        header_id,
    )
    .fetch_optional(executor)
    .await?;
    Ok(row.map(|row| (row.id.into(), row.text_channel_id.into())))
}

pub async fn insert_chain(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    base_subject: &str,
    thread_id: ServerThreadId,
    related_chain_id: Option<Uuid>,
) -> ApiResult<Uuid> {
    let chain_id = sqlx::query_scalar!(
        r#"
        INSERT INTO email_chains (
            id, mailbox, base_subject, thread_id, related_chain_id
        )
        VALUES (gen_random_uuid(), $1, $2, $3, $4)
        RETURNING id;
        "#,
        mailbox,
        base_subject,
        thread_id.as_uuid(),
        related_chain_id,
    )
    .fetch_one(executor)
    .await?;
    Ok(chain_id)
}

/// Link chains, which turned out to have emails in common, to the oldest one,
/// where new emails go.
pub async fn relate_chains(
    executor: impl PgExecutor<'_>,
    chain_ids: &[Uuid],
    related_chain_id: Uuid,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        UPDATE email_chains
        SET related_chain_id = $2
        WHERE id = ANY($1) AND id <> $2 AND related_chain_id IS NULL;
        "#,
        chain_ids,
        related_chain_id,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// Record that an email was posted as a message of a chain, or that it was
/// already.
pub async fn update_posted(
    conn: &mut PgConnection,
    email_id: Uuid,
    chain_id: Uuid,
    message_id: Option<MessageId>,
    header_ids: &[String],
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        UPDATE emails
        SET content = NULL, chain_id = $2, message_id = $3
        WHERE id = $1;
        "#,
        email_id,
        chain_id,
        message_id.map(|id| id.as_uuid()),
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        r#"
        INSERT INTO email_chain_references (chain_id, header_id)
        SELECT $1, unnest($2::TEXT[])
        ON CONFLICT DO NOTHING;
        "#,
        chain_id,
        header_ids,
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Note which emails no folder has a copy of any more, after a sync that
/// started at `now`.
pub async fn update_missing(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    now: OffsetDateTime,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        UPDATE emails e
        SET missing_since = CASE WHEN found.copy THEN NULL ELSE $2::TIMESTAMPTZ END
        FROM (
            SELECT id, EXISTS (
                SELECT 1 FROM email_copies c WHERE c.email_id = emails.id
            ) AS copy
            FROM emails
            WHERE mailbox = $1
        ) found
        WHERE e.id = found.id AND found.copy = (e.missing_since IS NOT NULL);
        "#,
        mailbox,
        now,
    )
    .execute(executor)
    .await?;
    Ok(())
}

pub struct DeletedEmail {
    pub id: Uuid,
    pub message: Option<(MessageId, TextChannelId)>,
}

/// Emails that have been missing since a time. One that was just found again
/// still counts as missing until all folders are read.
pub async fn get_deleted(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    since: OffsetDateTime,
) -> ApiResult<Vec<DeletedEmail>> {
    let rows = sqlx::query!(
        r#"
        SELECT e.id, m.id AS "message_id?",
            m.text_channel_id AS "text_channel_id?"
        FROM emails e
        LEFT JOIN messages m ON m.id = e.message_id AND m.deleted_at IS NULL
        WHERE e.mailbox = $1
            AND e.missing_since <= $2
            AND NOT EXISTS (
                SELECT 1 FROM email_copies c WHERE c.email_id = e.id
            )
        ORDER BY e.received_at;
        "#,
        mailbox,
        since,
    )
    .fetch_all(executor)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| DeletedEmail {
            id: row.id,
            message: row
                .message_id
                .zip(row.text_channel_id)
                .map(|(id, channel)| (id.into(), channel.into())),
        })
        .collect())
}

pub async fn delete_email(
    executor: impl PgExecutor<'_>,
    email_id: Uuid,
) -> ApiResult<()> {
    sqlx::query!("DELETE FROM emails WHERE id = $1;", email_id)
        .execute(executor)
        .await?;
    Ok(())
}

/// Chains without emails that have no thread, or one that nobody wrote in.
pub async fn get_empty_chains(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
) -> ApiResult<Vec<(Uuid, Option<ServerThreadId>)>> {
    let rows = sqlx::query!(
        r#"
        SELECT c.id, t.id AS "thread_id?"
        FROM email_chains c
        LEFT JOIN server_threads t ON t.id = c.thread_id
        WHERE c.mailbox = $1
            AND NOT EXISTS (SELECT 1 FROM emails e WHERE e.chain_id = c.id)
            AND NOT EXISTS (
                SELECT 1 FROM messages m
                WHERE m.text_channel_id = t.text_channel_id
                    AND m.deleted_at IS NULL
            );
        "#,
        mailbox,
    )
    .fetch_all(executor)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.id, row.thread_id.map(Into::into)))
        .collect())
}

pub async fn delete_chain(
    executor: impl PgExecutor<'_>,
    chain_id: Uuid,
) -> ApiResult<()> {
    sqlx::query!("DELETE FROM email_chains WHERE id = $1;", chain_id)
        .execute(executor)
        .await?;
    Ok(())
}

/// What a chain's thread shows, and what the mailbox says that it should.
pub struct ChainState {
    pub thread_id: ServerThreadId,
    pub updated_at: OffsetDateTime,
    pub archived: bool,
    pub metadata: Option<Json<Metadata>>,
    pub related_thread_id: Option<ServerThreadId>,
    pub folders: Vec<String>,
    pub unread: i64,
}

pub async fn get_chain_states(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
) -> ApiResult<Vec<ChainState>> {
    let states = sqlx::query_as!(
        ChainState,
        r#"
        SELECT
            t.id AS thread_id,
            t.updated_at,
            t.archived_at IS NOT NULL AS "archived!",
            t.metadata AS "metadata: Json<Metadata>",
            r.thread_id AS "related_thread_id: ServerThreadId",
            COALESCE(copies.folders, '{}') AS "folders!",
            COALESCE(copies.unread, 0) AS "unread!"
        FROM email_chains c
        JOIN server_threads t ON t.id = c.thread_id
        LEFT JOIN email_chains r ON r.id = c.related_chain_id
        LEFT JOIN (
            SELECT chain_id,
                array_agg(DISTINCT folder) AS folders,
                count(DISTINCT email_id) FILTER (WHERE NOT email_seen) AS unread
            FROM (
                SELECT e.chain_id, p.email_id, p.folder,
                    bool_or(p.seen) OVER (PARTITION BY p.email_id) AS email_seen
                FROM emails e
                JOIN email_copies p ON p.email_id = e.id
                WHERE e.mailbox = $1
            ) p
            GROUP BY chain_id
        ) copies ON copies.chain_id = c.id
        WHERE c.mailbox = $1;
        "#,
        mailbox,
    )
    .fetch_all(executor)
    .await?;
    Ok(states)
}
