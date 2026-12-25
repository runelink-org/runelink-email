//! Messages to send as emails, and posts to close or reopen in the mailbox.

use runelink_types::{
    channel::{ServerChannelId, TextChannelId},
    host::Host,
    message::MessageId,
    metadata::Metadata,
    thread::ServerThreadId,
    user::UserRef,
};
use serde_json::Value;
use sqlx::{PgConnection, PgExecutor, types::Json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::error::{ApiError, ApiResult};

/// A message that asks to be sent.
pub struct Request {
    pub message_id: MessageId,
    pub text_channel_id: TextChannelId,
    pub author: UserRef,
    pub body: String,
    pub metadata: Metadata,
    pub reply_to: Option<MessageId>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub thread_id: ServerThreadId,
    pub title: String,
}

/// Messages in a mailbox's posts that ask to be sent, and haven't changed for
/// a while. Members can still change or delete them until then. Later ones in a
/// post wait until earlier ones were sent, since they may reply to them, and
/// those can still change.
pub async fn get_requests(
    executor: impl PgExecutor<'_>,
    forum_channel_id: ServerChannelId,
    unchanged_for: Duration,
) -> ApiResult<Vec<Request>> {
    let rows = sqlx::query!(
        r#"
        SELECT m.id, m.text_channel_id, m.author_name AS "author_name!",
            m.author_host AS "author_host!: Host", m.body AS "body!",
            m.metadata AS "metadata!: Json<Metadata>", m.reply_to,
            m.created_at, m.updated_at, t.id AS thread_id,
            t.title AS "title!"
        FROM messages m
        JOIN server_threads t
            ON t.text_channel_id = m.text_channel_id
            OR t.starter_message_id = m.id
        WHERE t.parent_channel_id = $1
            AND t.title IS NOT NULL
            AND m.metadata -> 'email' ? 'action'
            AND m.author_name IS NOT NULL
            AND m.deleted_at IS NULL
            AND m.updated_at <= NOW() - make_interval(secs => $2)
            AND NOT EXISTS (
                SELECT 1 FROM outgoing_emails o WHERE o.message_id = m.id
            )
            AND NOT EXISTS (
                SELECT 1 FROM messages earlier
                WHERE m.text_channel_id = t.text_channel_id
                    AND (
                        earlier.text_channel_id = t.text_channel_id
                            AND earlier.created_at < m.created_at
                        OR earlier.id = t.starter_message_id
                    )
                    AND earlier.metadata -> 'email' ? 'action'
                    AND earlier.author_name IS NOT NULL
                    AND earlier.deleted_at IS NULL
                    AND NOT EXISTS (
                        SELECT 1 FROM outgoing_emails o
                        WHERE o.message_id = earlier.id AND (
                            o.is_draft
                            OR o.status NOT IN ('ready', 'sending')
                        )
                    )
            )
        ORDER BY m.created_at
        LIMIT 20;
        "#,
        forum_channel_id.as_uuid(),
        unchanged_for.as_seconds_f64(),
    )
    .fetch_all(executor)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| Request {
            message_id: row.id.into(),
            text_channel_id: row.text_channel_id.into(),
            author: UserRef::new(row.author_name, row.author_host),
            body: row.body,
            metadata: row.metadata.0,
            reply_to: row.reply_to.map(Into::into),
            created_at: row.created_at,
            updated_at: row.updated_at,
            thread_id: row.thread_id.into(),
            title: row.title,
        })
        .collect())
}

/// Find the email that a message in a post replies to, returning its details:
/// the one that it says, or else the last one before it.
pub async fn find_parent(
    executor: impl PgExecutor<'_>,
    request: &Request,
) -> ApiResult<Option<Metadata>> {
    // The starter message comes first, whatever its time is, since it is in
    // another text channel
    let details = sqlx::query_scalar!(
        r#"
        SELECT m.metadata -> 'email' AS "details!: Json<Metadata>"
        FROM server_threads t
        JOIN messages m
            ON m.text_channel_id = t.text_channel_id
            OR m.id = t.starter_message_id
        WHERE t.id = $1 AND m.metadata ? 'email'
            AND (
                EXISTS (SELECT 1 FROM emails e WHERE e.message_id = m.id)
                OR EXISTS (
                    SELECT 1 FROM outgoing_emails o
                    WHERE o.message_id = m.id AND NOT o.is_draft
                        AND o.status <> 'failed'
                )
            )
            AND (
                m.id = $2
                OR $2 IS NULL
                    AND (m.id = t.starter_message_id OR m.created_at < $3)
            )
        ORDER BY m.id = t.starter_message_id, m.created_at DESC
        LIMIT 1;
        "#,
        request.thread_id.as_uuid(),
        request.reply_to.map(|id| id.as_uuid()),
        request.created_at,
    )
    .fetch_optional(executor)
    .await?;
    Ok(details.map(|Json(details)| details))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum Status {
    Ready,
    Sending,
    Unknown,
    Sent,
    Done,
    Failed,
}

/// An email to send, or to save as a draft.
#[derive(Clone, Debug)]
pub struct Outgoing {
    pub message_id: MessageId,
    pub text_channel_id: TextChannelId,
    pub is_draft: bool,
    pub status: Status,
    pub header_id: Option<String>,
    pub base_subject: String,
    pub recipients: Vec<String>,
    pub content: Vec<u8>,
    /// Tells it apart from an earlier email of the same message, before that
    /// changed.
    pub created_at: OffsetDateTime,
}

/// Store an email to send, unless its message changed since `updated_at`,
/// returning whether it was stored.
pub async fn insert(
    executor: impl PgExecutor<'_>,
    outgoing: &Outgoing,
    updated_at: OffsetDateTime,
) -> ApiResult<bool> {
    // Edits lock the message too, so they come before this or are refused
    let result = sqlx::query!(
        r#"
        WITH message AS (
            SELECT id FROM messages
            WHERE id = $1 AND updated_at = $2 AND deleted_at IS NULL
            FOR UPDATE
        )
        INSERT INTO outgoing_emails (
            message_id, is_draft, status, header_id, base_subject, recipients,
            content, created_at
        )
        SELECT id, $3, $4, $5, $6, $7, $8, $9 FROM message;
        "#,
        outgoing.message_id.as_uuid(),
        updated_at,
        outgoing.is_draft,
        outgoing.status as Status,
        outgoing.header_id,
        outgoing.base_subject,
        &outgoing.recipients,
        outgoing.content,
        outgoing.created_at,
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// The emails of a mailbox with this status that aren't waiting. Those that
/// were tried already come last, so that they don't hold up the others.
pub async fn get_by_status(
    executor: impl PgExecutor<'_>,
    forum_channel_id: ServerChannelId,
    status: Status,
) -> ApiResult<Vec<Outgoing>> {
    let emails = sqlx::query_as!(
        Outgoing,
        r#"
        SELECT o.message_id, m.text_channel_id, o.is_draft,
            o.status AS "status: Status", o.header_id, o.base_subject,
            o.recipients, o.content, o.created_at
        FROM outgoing_emails o
        JOIN messages m ON m.id = o.message_id
        JOIN server_threads t
            ON t.text_channel_id = m.text_channel_id
            OR t.starter_message_id = m.id
        WHERE t.parent_channel_id = $1 AND o.status = $2
            AND o.next_attempt_at <= NOW()
        ORDER BY o.next_attempt_at, m.created_at;
        "#,
        forum_channel_id.as_uuid(),
        status as Status,
    )
    .fetch_all(executor)
    .await?;
    Ok(emails)
}

/// Take an email that is ready, right before it is sent. Returns whether it
/// could be, which it can't once its message changed or was deleted, its author
/// isn't an admin any more, or the settings were saved after `saved_at`.
pub async fn claim(
    executor: impl PgExecutor<'_>,
    outgoing: &Outgoing,
    saved_at: OffsetDateTime,
) -> ApiResult<bool> {
    let result = sqlx::query!(
        r#"
        UPDATE outgoing_emails o
        SET status = 'sending'
        FROM messages m
        JOIN server_threads t
            ON t.text_channel_id = m.text_channel_id
            OR t.starter_message_id = m.id
        JOIN email_servers s ON s.server_id = t.server_id
        JOIN server_users u ON u.server_id = t.server_id
            AND u.user_name = m.author_name AND u.user_host = m.author_host
        WHERE o.message_id = $1 AND o.created_at = $2 AND o.status = 'ready'
            AND m.id = o.message_id AND m.deleted_at IS NULL
            AND u.role = 'admin' AND s.saved_at = $3;
        "#,
        outgoing.message_id.as_uuid(),
        outgoing.created_at,
        saved_at,
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Change the status of an email, and leave it alone for a while. What it
/// says isn't kept once it is final. Returns whether it was still there.
pub async fn update_status(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
    created_at: OffsetDateTime,
    status: Status,
    wait: Duration,
) -> ApiResult<bool> {
    let result = sqlx::query!(
        r#"
        UPDATE outgoing_emails
        SET status = $2, next_attempt_at = NOW() + make_interval(secs => $3),
            content = CASE
                WHEN $2 IN ('unknown', 'done', 'failed') THEN '' ELSE content
            END
        WHERE message_id = $1 AND created_at = $4
            -- One that may have been sent is never sent again
            AND ($2 <> 'ready' OR status IN ('ready', 'sending'));
        "#,
        message_id.as_uuid(),
        status as Status,
        wait.as_seconds_f64(),
        created_at,
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Add details of an email to its message, and remove an earlier error. Unlike
/// an edit, this leaves no mark.
pub async fn annotate(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
    details: &Value,
    now: OffsetDateTime,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        UPDATE messages
        SET metadata = jsonb_set(
                metadata, '{email}', (metadata -> 'email') - 'error' || $2
            ),
            updated_at = $3
        WHERE id = $1 AND deleted_at IS NULL;
        "#,
        message_id.as_uuid(),
        details,
        now,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// The message that was, or may have been, sent from a mailbox as the email
/// with this ID.
pub async fn find_sent(
    executor: impl PgExecutor<'_>,
    forum_channel_id: ServerChannelId,
    header_id: &str,
) -> ApiResult<Option<Outgoing>> {
    let email = sqlx::query_as!(
        Outgoing,
        r#"
        SELECT o.message_id, m.text_channel_id, o.is_draft,
            o.status AS "status: Status", o.header_id, o.base_subject,
            o.recipients, o.content, o.created_at
        FROM outgoing_emails o
        JOIN messages m ON m.id = o.message_id
        JOIN server_threads t
            ON t.text_channel_id = m.text_channel_id
            OR t.starter_message_id = m.id
        WHERE o.header_id = $1 AND t.parent_channel_id = $2 AND NOT o.is_draft
            AND o.status IN ('sending', 'unknown', 'sent', 'done');
        "#,
        header_id,
        forum_channel_id.as_uuid(),
    )
    .fetch_optional(executor)
    .await?;
    Ok(email)
}

/// The chain that a message is in as an email. If it started a post, that
/// becomes a chain.
pub async fn upsert_chain(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
) -> ApiResult<Uuid> {
    let chain_id = sqlx::query_scalar!(
        r#"
        WITH chain AS (
            INSERT INTO email_chains (id, mailbox, base_subject, thread_id)
            SELECT gen_random_uuid(), b.address, o.base_subject, t.id
            FROM outgoing_emails o
            JOIN messages m ON m.id = o.message_id
            JOIN server_threads t
                ON t.text_channel_id = m.text_channel_id
                OR t.starter_message_id = m.id
            JOIN mailboxes b ON b.forum_channel_id = t.parent_channel_id
            WHERE o.message_id = $1
            -- So that this returns the ID
            ON CONFLICT (thread_id) DO UPDATE SET mailbox = EXCLUDED.mailbox
            RETURNING id
        )
        INSERT INTO email_chain_references (chain_id, header_id)
        SELECT chain.id, o.header_id
        FROM chain JOIN outgoing_emails o ON o.message_id = $1
        ON CONFLICT (header_id, chain_id)
            DO UPDATE SET header_id = EXCLUDED.header_id
        RETURNING chain_id;
        "#,
        message_id.as_uuid(),
    )
    .fetch_one(executor)
    .await?;
    Ok(chain_id)
}

/// Refuse to change or delete messages once one is an email. Those that wait, or
/// that failed, are forgotten instead, and sent again if the message still asks
/// for that. Saved drafts can also be deleted here, and so can emails that
/// weren't found in the mailbox.
pub async fn check_changeable(
    conn: &mut PgConnection,
    message_ids: &[Uuid],
    is_delete: bool,
) -> ApiResult<()> {
    // Locked first, so that no email is stored for them in the meantime
    sqlx::query!(
        "SELECT id FROM messages WHERE id = ANY($1) FOR UPDATE;",
        message_ids,
    )
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query!(
        r#"
        DELETE FROM outgoing_emails
        WHERE message_id = ANY($1) AND (
            status IN ('ready', 'failed')
            OR $2 AND (is_draft OR status = 'unknown')
        );
        "#,
        message_ids,
        is_delete,
    )
    .execute(&mut *conn)
    .await?;
    let is_email = sqlx::query_scalar!(
        r#"
        SELECT EXISTS (
            SELECT 1 FROM outgoing_emails WHERE message_id = ANY($1)
            UNION ALL
            SELECT 1 FROM emails WHERE message_id = ANY($1)
        ) AS "is_email!";
        "#,
        message_ids,
    )
    .fetch_one(conn)
    .await?;
    if is_email {
        return Err(ApiError::Conflict(
            "This is an email now, so change or delete it in the mailbox"
                .into(),
        ));
    }
    Ok(())
}

/// Refuse to delete a post with emails, which would stay in the mailbox.
pub async fn check_deletable(
    conn: &mut PgConnection,
    thread_id: ServerThreadId,
) -> ApiResult<()> {
    let message_ids = sqlx::query_scalar!(
        r#"
        SELECT m.id FROM server_threads t
        JOIN messages m
            ON m.text_channel_id = t.text_channel_id
            OR m.id = t.starter_message_id
        WHERE t.id = $1;
        "#,
        thread_id.as_uuid(),
    )
    .fetch_all(&mut *conn)
    .await?;
    check_changeable(conn, &message_ids, true).await
}

/// Ask for a post's emails to be moved to the archive, or back.
pub async fn want_archived(
    executor: impl PgExecutor<'_>,
    thread_id: ServerThreadId,
    archived: Option<bool>,
) -> ApiResult<()> {
    sqlx::query!(
        "UPDATE email_chains SET wanted_archived = $2 WHERE thread_id = $1;",
        thread_id.as_uuid(),
        archived,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// Take the next chain whose emails are to be moved, returning whether to the
/// archive.
pub async fn take_move(
    executor: impl PgExecutor<'_>,
    mailbox: &str,
) -> ApiResult<Option<(Uuid, bool)>> {
    let row = sqlx::query!(
        r#"
        UPDATE email_chains c SET wanted_archived = NULL
        FROM (
            SELECT id, wanted_archived FROM email_chains
            WHERE mailbox = $1 AND wanted_archived IS NOT NULL
            LIMIT 1
            FOR UPDATE
        ) wanted
        WHERE c.id = wanted.id
        RETURNING c.id, wanted.wanted_archived AS "archived!";
        "#,
        mailbox,
    )
    .fetch_optional(executor)
    .await?;
    Ok(row.map(|row| (row.id, row.archived)))
}

/// A copy of one of a chain's emails.
pub struct ChainCopy {
    pub folder: String,
    pub uid_validity: String,
    pub uid: i64,
    pub received_at: OffsetDateTime,
    /// Whether its email is also in the folder of sent emails.
    pub is_sent: bool,
}

pub async fn get_chain_copies(
    executor: impl PgExecutor<'_>,
    chain_id: Uuid,
    sent_folders: &[String],
) -> ApiResult<Vec<ChainCopy>> {
    let copies = sqlx::query_as!(
        ChainCopy,
        r#"
        SELECT c.folder, f.uid_validity, c.uid, e.received_at,
            EXISTS (
                SELECT 1 FROM email_copies s
                WHERE s.email_id = e.id AND s.folder = ANY($2)
            ) AS "is_sent!"
        FROM emails e
        JOIN email_copies c ON c.email_id = e.id
        JOIN email_folders f ON f.mailbox = c.mailbox AND f.name = c.folder
        WHERE e.chain_id = $1;
        "#,
        chain_id,
        sent_folders,
    )
    .fetch_all(executor)
    .await?;
    Ok(copies)
}
