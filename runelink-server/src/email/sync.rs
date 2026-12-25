//! Stores what is in a mailbox's folders.

use std::time::{Duration, Instant};

use async_imap::error::Error;
use time::OffsetDateTime;

use super::{
    EmailError, EmailResult, MIN_RETRY_DELAY, Syncer,
    imap::{Connection, Folder, FolderKind, Headers, ImapError, RawEmail},
    parse,
};
use crate::queries::{self, email::Copy};

/// How many emails' headers to read at once.
const BATCH: usize = 200;

/// How long to leave out an email that couldn't be read twice.
const LEFT_OUT_FOR: Duration = Duration::from_secs(60 * 60);
/// How long nothing is taken for deleted while something can't be read, since
/// it may have been moved there.
const BLOCKS_DELETING_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// A folder, or an email in it by the validity of its UID and the UID.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Place {
    folder: String,
    email: Option<(u32, u32)>,
}

/// Something that couldn't be read.
pub(super) struct Unreadable {
    since: Instant,
    /// Emails are left out until then.
    retry_at: Instant,
}

impl Syncer {
    /// Find what changed in all folders since the last time, and store new
    /// emails to post, returning when it started. If this fails, nothing is
    /// taken for deleted.
    pub(super) async fn sync(
        &mut self,
        connection: &mut Connection,
        folders: &[Folder],
    ) -> EmailResult<OffsetDateTime> {
        let started_at = crate::db::now();
        let names = folders
            .iter()
            .map(|folder| folder.name.clone())
            .collect::<Vec<_>>();
        queries::email::retain_folders(
            &*self.state.db_pool,
            &self.config.address,
            &names,
        )
        .await?;
        self.unreadable
            .retain(|place, _| names.contains(&place.folder));
        for folder in folders {
            self.sync_folder(connection, folder).await?;
        }
        self.is_careful = false;
        queries::email::update_missing(
            &*self.state.db_pool,
            &self.config.address,
            started_at,
        )
        .await?;
        Ok(started_at)
    }

    /// Find what changed in a folder.
    pub(super) async fn sync_folder(
        &mut self,
        connection: &mut Connection,
        folder: &Folder,
    ) -> EmailResult<()> {
        let folder_place = Place {
            folder: folder.name.clone(),
            email: None,
        };
        let found = match connection
            .open_folder(folder, self.mailbox.synced_since)
            .await
        {
            Ok(found) => found,
            // Such as one that this user may only list. What is known of it
            // stays.
            Err(error)
                if error.is_refusal() && folder.kind != FolderKind::Inbox =>
            {
                self.leave_out(folder_place, &error);
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        self.unreadable.remove(&folder_place);
        let validity = found.uid_validity;
        self.unreadable.retain(|place, _| {
            place.folder != folder.name
                || place.email.is_none_or(|(known, uid)| {
                    known == validity && found.uids.contains(&uid)
                })
        });
        let state = self.state.clone();
        let pool = &*state.db_pool;
        let address = self.config.address.clone();
        let imap = &self.config.imap;
        let mut conn = pool.acquire().await?;
        queries::email::upsert_folder(
            &mut conn,
            &address,
            &folder.name,
            &format!(
                "{validity} for {} on {}:{}",
                imap.username.as_ref().unwrap_or(&address),
                imap.host,
                imap.port
            ),
        )
        .await?;
        let known =
            queries::email::get_copies(&mut *conn, &address, &folder.name)
                .await?;
        let gone = known
            .keys()
            .copied()
            .filter(|uid| !found.uids.contains(uid))
            .collect::<Vec<_>>();
        if !gone.is_empty() {
            queries::email::delete_copies(
                &mut *conn,
                &address,
                &folder.name,
                &gone,
            )
            .await?;
        }
        for seen in [true, false] {
            let changed = known
                .iter()
                .filter(|(uid, was_seen)| {
                    found.uids.contains(uid)
                        && **was_seen != seen
                        && found.seen.contains(uid) == seen
                })
                .map(|(uid, _)| *uid)
                .collect::<Vec<_>>();
            if !changed.is_empty() {
                queries::email::update_seen(
                    &mut *conn,
                    &address,
                    &folder.name,
                    &changed,
                    seen,
                )
                .await?;
            }
        }
        drop(conn);

        let mut new = found
            .uids
            .iter()
            .copied()
            .filter(|uid| {
                let place = place(folder, validity, *uid);
                !known.contains_key(uid)
                    && self
                        .unreadable
                        .get(&place)
                        .is_none_or(|it| it.retry_at <= Instant::now())
            })
            .collect::<Vec<_>>();
        new.sort_unstable();
        let batch = if self.is_careful { 1 } else { BATCH };
        for uids in new.chunks(batch) {
            let headers = match connection.headers(uids).await {
                Ok(headers) => headers,
                Err(error) => {
                    // The next time, one by one to find which it is about
                    self.is_careful = true;
                    if let [uid] = uids {
                        self.leave_out(place(folder, validity, *uid), &error);
                        if error.is_refusal() {
                            continue;
                        }
                    }
                    return Err(error.into());
                }
            };
            // Unless they were just deleted
            for uid in uids {
                if !headers.iter().any(|it| it.uid == *uid) {
                    let error = Error::No("it isn't there".into()).into();
                    self.leave_out(place(folder, validity, *uid), &error);
                }
            }
            for headers in headers {
                let copy = Copy {
                    mailbox: &address,
                    folder: &folder.name,
                    uid: headers.uid,
                    seen: found.seen.contains(&headers.uid),
                };
                let place = place(folder, validity, headers.uid);
                match self.store(connection, headers, copy).await {
                    Ok(()) => {
                        self.unreadable.remove(&place);
                    }
                    Err(EmailError::Imap(error)) => {
                        self.leave_out(place, &error);
                        if !error.is_refusal() {
                            return Err(error.into());
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    /// Store a copy of an email, along with the email if it is new.
    async fn store(
        &mut self,
        connection: &mut Connection,
        headers: Headers,
        copy: Copy<'_>,
    ) -> EmailResult<()> {
        let pool = &*self.state.db_pool;
        let fingerprint = parse::fingerprint(&headers.raw);
        if queries::email::insert_copy(pool, &copy, &fingerprint, None).await? {
            return Ok(());
        }
        let Some(raw) = connection.email(&headers).await? else {
            return Err(
                ImapError::from(Error::No("no text or time".into())).into()
            );
        };
        let authserv_id = self.config.authserv_id.clone();
        let RawEmail {
            received_at,
            raw,
            is_cut_off,
        } = raw;
        // Large emails take a while, and a panic only fails this one
        let email = tokio::task::spawn_blocking(move || {
            parse::parse(&raw, is_cut_off, authserv_id.as_deref())
        })
        .await
        .map_err(|error| ImapError::from(Error::No(error.to_string())))?;
        let pool = &*self.state.db_pool;
        let text_hash = parse::text_hash(&email, &fingerprint);
        queries::email::insert_email(
            pool,
            &self.config.address,
            &fingerprint,
            &text_hash,
            received_at,
            &email,
        )
        .await?;
        queries::email::insert_copy(
            pool,
            &copy,
            &fingerprint,
            Some(&text_hash),
        )
        .await?;
        Ok(())
    }

    /// Leave out what can't be read, after trying it once more, since only the
    /// connection may have failed.
    fn leave_out(&mut self, place: Place, error: &ImapError) {
        log::warn!("Can't read {place}: {error}");
        // This goes on without it, and there may be many
        self.retry_delay = MIN_RETRY_DELAY;
        let now = Instant::now();
        self.unreadable
            .entry(place)
            .and_modify(|it| it.retry_at = now + LEFT_OUT_FOR)
            .or_insert(Unreadable {
                since: now,
                retry_at: now,
            });
    }

    /// Whether some emails may not be known since they, or a folder, can't be
    /// read. Such as one that seems to be deleted, but was moved there.
    pub(super) fn may_miss_emails(&self) -> bool {
        self.unreadable
            .values()
            .any(|it| it.since.elapsed() < BLOCKS_DELETING_FOR)
    }
}

fn place(folder: &Folder, uid_validity: u32, uid: u32) -> Place {
    Place {
        folder: folder.name.clone(),
        email: Some((uid_validity, uid)),
    }
}

impl std::fmt::Display for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some((_, uid)) = self.email {
            write!(f, "email {uid} in ")?;
        }
        write!(f, "folder {}", self.folder)
    }
}
