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
    email::{parse::Email, settings::Settings},
    error::{ApiError, ApiResult},
};

/// A server that mailboxes are added to.
pub struct EmailServer {
    pub server_id: ServerId,
    pub status_channel_id: ServerChannelId,
    /// Not read yet, so that wrong ones don't stop other servers.
    pub settings: serde_json::Value,
    pub saved_at: OffsetDateTime,
}

pub async fn get_servers(
    executor: impl PgExecutor<'_>,
) -> ApiResult<Vec<EmailServer>> {
    let servers = sqlx::query_as!(
        EmailServer,
        r#"
        SELECT server_id, status_channel_id,
            settings, saved_at
        FROM email_servers;
        "#,
    )
    .fetch_all(executor)
    .await?;
    Ok(servers)
}

pub async fn insert_server(
    executor: impl PgExecutor<'_>,
    server_id: ServerId,
    settings_channel_id: ServerChannelId,
    status_channel_id: ServerChannelId,
    settings: &Settings,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        INSERT INTO email_servers (
            server_id, settings_channel_id, status_channel_id, settings
        )
        VALUES ($1, $2, $3, $4);
        "#,
        server_id.as_uuid(),
        settings_channel_id.as_uuid(),
        status_channel_id.as_uuid(),
        Json(settings) as _,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// The last settings of a server. If this version can't read them, admins start
/// over.
pub async fn get_settings(
    executor: impl PgExecutor<'_>,
    server_id: ServerId,
) -> ApiResult<Settings> {
    let settings = sqlx::query_scalar!(
        "SELECT settings FROM email_servers WHERE server_id = $1;",
        server_id.as_uuid(),
    )
    .fetch_one(executor)
    .await?;
    Ok(serde_json::from_value(settings).unwrap_or_default())
}

pub async fn update_settings(
    executor: impl PgExecutor<'_>,
    server_id: ServerId,
    settings: &Settings,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        UPDATE email_servers SET settings = $2, saved_at = NOW()
        WHERE server_id = $1;
        "#,
        server_id.as_uuid(),
        Json(settings) as _,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// What a channel is to the host, apart from others that members can add.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum ChannelPurpose {
    Settings,
    Status,
    /// The forum of a mailbox that is in the settings.
    Mailbox,
}

pub async fn find_purpose(
    executor: impl PgExecutor<'_>,
    channel_id: ServerChannelId,
) -> ApiResult<Option<ChannelPurpose>> {
    let purpose = sqlx::query_scalar!(
        r#"
        SELECT CASE
            WHEN settings_channel_id = $1 THEN 'settings' ELSE 'status'
        END AS "purpose!: ChannelPurpose"
        FROM email_servers
        WHERE settings_channel_id = $1 OR status_channel_id = $1
        UNION ALL
        SELECT 'mailbox'
        FROM mailboxes m JOIN email_servers s ON s.server_id = m.server_id
        WHERE m.forum_channel_id = $1 AND s.settings -> 'mailboxes'
            @> jsonb_build_array(jsonb_build_object('address', m.address));
        "#,
        channel_id.as_uuid(),
    )
    .fetch_optional(executor)
    .await?;
    Ok(purpose)
}

/// Whether another server has a mailbox, or still has its emails.
pub async fn is_elsewhere(
    executor: impl PgExecutor<'_>,
    server_id: ServerId,
    address: &str,
) -> ApiResult<bool> {
    let is_elsewhere = sqlx::query_scalar!(
        r#"
        SELECT EXISTS (
            SELECT 1 FROM mailboxes WHERE address = $2 AND server_id <> $1
        ) OR EXISTS (
            SELECT 1 FROM email_servers
            WHERE server_id <> $1 AND settings -> 'mailboxes'
                @> jsonb_build_array(jsonb_build_object('address', $2::TEXT))
        ) AS "is_elsewhere!";
        "#,
        server_id.as_uuid(),
        address,
    )
    .fetch_one(executor)
    .await?;
    Ok(is_elsewhere)
}

/// Where a mailbox's emails are posted.
#[derive(Clone, Debug)]
pub struct Mailbox {
    pub address: String,
    pub server_id: ServerId,
    pub forum_channel_id: ServerChannelId,
    pub owner_name: String,
    pub synced_since: Date,
}

pub async fn find_mailbox(
    executor: impl PgExecutor<'_>,
    server_id: ServerId,
    address: &str,
) -> ApiResult<Option<Mailbox>> {
    let mailbox = sqlx::query_as!(
        Mailbox,
        r#"
        SELECT address, server_id, forum_channel_id, owner_name, synced_since
        FROM mailboxes
        WHERE server_id = $1 AND address = $2;
        "#,
        server_id.as_uuid(),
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
            address, server_id, forum_channel_id, owner_name, synced_since
        )
        VALUES ($1, $2, $3, $4, $5);
        "#,
        mailbox.address,
        mailbox.server_id.as_uuid(),
        mailbox.forum_channel_id.as_uuid(),
        mailbox.owner_name,
        mailbox.synced_since,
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
    uid_validity: &str,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        DELETE FROM email_folders
        WHERE mailbox = $1 AND name = $2 AND uid_validity <> $3;
        "#,
        mailbox,
        folder,
        uid_validity,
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
        uid_validity,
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

/// Store a copy of an email that is already known by one of its hashes,
/// returning whether it is.
pub async fn insert_copy(
    executor: impl PgExecutor<'_>,
    copy: &Copy<'_>,
    fingerprint: &[u8],
    text_hash: Option<&[u8]>,
) -> ApiResult<bool> {
    let result = sqlx::query!(
        r#"
        INSERT INTO email_copies (mailbox, folder, uid, email_id, seen)
        SELECT $1, $2, $3, id, $4
        FROM emails
        WHERE mailbox = $1 AND (fingerprint = $5 OR text_hash = $6)
        LIMIT 1
        ON CONFLICT (mailbox, folder, uid) DO UPDATE
        SET seen = EXCLUDED.seen;
        "#,
        copy.mailbox,
        copy.folder,
        i64::from(copy.uid),
        copy.seen,
        fingerprint,
        text_hash,
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Store an email to post, unless it is known.
pub async fn insert_email(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
    fingerprint: &[u8],
    text_hash: &[u8],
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
        ON CONFLICT DO NOTHING;
        "#,
        mailbox,
        fingerprint,
        email.header_id,
        text_hash,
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

/// The next emails to post, oldest first, after those up to `after`.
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
    pub thread_id: ServerThreadId,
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
        SELECT c.id, c.base_subject, t.id AS thread_id, t.text_channel_id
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

/// The texts of a chain's last emails, with what they quote.
pub async fn get_texts(
    executor: impl PgExecutor<'_>,
    chain_id: Uuid,
    limit: i64,
) -> ApiResult<Vec<String>> {
    let texts = sqlx::query_scalar!(
        r#"
        SELECT concat_ws(E'\n', m.body, e.hidden_quote) AS "text!"
        FROM emails e
        JOIN messages m ON m.id = e.message_id
        WHERE e.chain_id = $1
        ORDER BY e.received_at DESC
        LIMIT $2;
        "#,
        chain_id,
        limit,
    )
    .fetch_all(executor)
    .await?;
    Ok(texts)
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

/// Record that an email was posted as a message of a chain.
pub async fn update_posted(
    conn: &mut PgConnection,
    email_id: Uuid,
    chain_id: Uuid,
    message_id: MessageId,
    hidden_quote: Option<&str>,
    header_ids: &[String],
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        UPDATE emails
        SET content = NULL, chain_id = $2, message_id = $3, hidden_quote = $4
        WHERE id = $1;
        "#,
        email_id,
        chain_id,
        message_id.as_uuid(),
        hidden_quote,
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

/// Emails that have been missing since a time.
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

/// Delete an email, after which its text no longer counts as known to other
/// emails of its chain that quote it.
pub async fn delete_email(
    executor: impl PgExecutor<'_>,
    email_id: Uuid,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        WITH deleted AS (
            DELETE FROM emails WHERE id = $1 RETURNING chain_id
        )
        UPDATE emails
        SET hidden_quote = NULL
        WHERE id <> $1 AND chain_id = (SELECT chain_id FROM deleted);
        "#,
        email_id,
    )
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
            )
            -- Emails that were just sent are yet to be found in the mailbox
            AND NOT EXISTS (
                SELECT 1 FROM outgoing_emails o
                JOIN messages m ON m.id = o.message_id
                WHERE m.id = t.starter_message_id
                    AND NOT o.is_draft
                    AND o.status IN ('sent', 'unknown', 'done')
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
    /// What a member asked for, until the mailbox is changed.
    pub wanted_archived: Option<bool>,
}

pub async fn get_chain_states(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
) -> ApiResult<Vec<ChainState>> {
    let states = sqlx::query_as!(
        ChainState,
        r#"
        SELECT
            t.id AS "thread_id!",
            t.updated_at AS "updated_at!",
            t.archived_at IS NOT NULL AS "archived!",
            t.metadata AS "metadata: Json<Metadata>",
            r.thread_id AS "related_thread_id: ServerThreadId",
            COALESCE(copies.folders, '{}') AS "folders!",
            COALESCE(copies.unread, 0) AS "unread!",
            c.wanted_archived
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
