//! Stores what is in a mailbox's folders.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use super::{
    EmailError, EmailResult, Syncer,
    imap::{Connection, Folder, FolderKind, Headers, ImapError, RawEmail},
    parse,
};
use crate::queries::{self, email::Copy};

/// How many emails' headers to read at once.
const BATCH: usize = 200;

/// How long the server may refuse a folder or email before it is left out.
/// Until then, it holds up the others, so that they are posted in order.
const PATIENCE: Duration = Duration::from_secs(60);
/// How long to at most leave out an email before trying it again.
const MAX_LEFT_OUT: Duration = Duration::from_secs(60 * 60);
/// How many emails in a row the server may refuse before it seems to refuse the
/// whole folder.
const MAX_REFUSED: usize = 10;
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
    /// emails to post. If this fails, nothing is taken for deleted.
    pub(super) async fn sync(
        &mut self,
        connection: &mut Connection,
        folders: &[Folder],
    ) -> EmailResult<()> {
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
        // The rest is read before returning an error, so that everything that is
        // refused is waited for at once
        let mut refusal = Ok(());
        for folder in folders {
            refusal = refusal.and(self.sync_folder(connection, folder).await?);
        }
        self.is_careful = false;
        self.suspect = None;
        refusal?;
        queries::email::update_missing(
            &*self.state.db_pool,
            &self.config.address,
            started_at,
        )
        .await?;
        self.synced_at = Some(started_at);
        Ok(())
    }

    /// Find what changed in a folder. The inner error is what the server
    /// refuses, if that isn't left out yet.
    pub(super) async fn sync_folder(
        &mut self,
        connection: &mut Connection,
        folder: &Folder,
    ) -> EmailResult<Result<(), ImapError>> {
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
                return Ok(self.note_refused(folder_place, error));
            }
            Err(error) => return Err(error.into()),
        };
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
        let mut conn = pool.acquire().await?;
        queries::email::upsert_folder(
            &mut conn,
            &address,
            &folder.name,
            found.uid_validity,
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
        let mut batches = new
            .chunks(batch)
            .map(<[_]>::to_vec)
            .collect::<VecDeque<_>>();
        let mut refusal = Ok(());
        let mut refused_in_a_row = 0;
        while let Some(mut uids) = batches.pop_front() {
            let headers = match connection.headers(&uids).await {
                Ok(headers) => headers,
                Err(error) if error.is_refusal() => {
                    if let [uid] = uids[..] {
                        let place = place(folder, validity, uid);
                        refusal = refusal.and(self.note_refused(place, error));
                        refused_in_a_row += 1;
                        if refused_in_a_row >= MAX_REFUSED {
                            break;
                        }
                    } else {
                        // To find which of them it is about
                        let rest = uids.split_off(uids.len() / 2);
                        batches.push_front(rest);
                        batches.push_front(uids);
                    }
                    continue;
                }
                Err(error) => {
                    let place = place(folder, validity, uids[0]);
                    self.note_broken(place, uids.len() == 1, &error);
                    return Err(error.into());
                }
            };
            // Without an answer, unless they were just deleted
            uids.retain(|uid| !headers.iter().any(|it| it.uid == *uid));
            for uid in uids {
                self.leave_out(place(folder, validity, uid));
            }
            for headers in headers {
                let copy = Copy {
                    mailbox: &address,
                    folder: &folder.name,
                    uid: headers.uid,
                    seen: found.seen.contains(&headers.uid),
                };
                let place = place(folder, validity, headers.uid);
                let stored = self.store(connection, headers, copy).await;
                match stored {
                    Err(EmailError::Imap(error)) if error.is_refusal() => {
                        refusal = refusal.and(self.note_refused(place, error));
                        refused_in_a_row += 1;
                        if refused_in_a_row >= MAX_REFUSED {
                            break;
                        }
                        continue;
                    }
                    Err(EmailError::Imap(error)) => {
                        self.note_broken(place, true, &error);
                        return Err(error.into());
                    }
                    Err(error) => return Err(error),
                    Ok(true) => {
                        self.unreadable.remove(&place);
                    }
                    Ok(false) => self.leave_out(place),
                }
                refused_in_a_row = 0;
            }
            if refused_in_a_row >= MAX_REFUSED {
                break;
            }
        }
        if refused_in_a_row >= MAX_REFUSED {
            // The next ones don't have to be waited for again
            self.leave_out(folder_place);
        } else {
            self.unreadable.remove(&folder_place);
        }
        Ok(refusal)
    }

    /// Store a copy of an email, along with the email if it is new. Returns
    /// whether it could be read.
    async fn store(
        &mut self,
        connection: &mut Connection,
        headers: Headers,
        copy: Copy<'_>,
    ) -> EmailResult<bool> {
        let pool = &*self.state.db_pool;
        let fingerprint = parse::fingerprint(&headers.raw);
        if queries::email::insert_copy(pool, &copy, &fingerprint).await? {
            return Ok(true);
        }
        let Some(raw) = connection.email(&headers).await? else {
            // It may also just have been deleted
            log::warn!(
                "Email {} in {} has no text or time",
                copy.uid,
                copy.folder
            );
            return Ok(false);
        };
        let authserv_id = self.config.authserv_id.clone();
        let RawEmail {
            received_at,
            raw,
            is_cut_off,
        } = raw;
        // Large emails take a while, and a panic only fails this one
        let parsed = tokio::task::spawn_blocking(move || {
            parse::parse(&raw, is_cut_off, authserv_id.as_deref())
        })
        .await;
        let email = match parsed {
            Ok(email) => email,
            Err(error) => {
                log::error!(
                    "Failed to parse email {} in {}: {error}",
                    copy.uid,
                    copy.folder
                );
                return Ok(false);
            }
        };
        let pool = &*self.state.db_pool;
        queries::email::insert_email(
            pool,
            &self.config.address,
            &fingerprint,
            received_at,
            &email,
        )
        .await?;
        queries::email::insert_copy(pool, &copy, &fingerprint).await?;
        Ok(true)
    }

    /// Leave out what the server refuses once it has refused that or its folder
    /// for a while. Until then, this returns the error.
    fn note_refused(
        &mut self,
        place: Place,
        error: ImapError,
    ) -> Result<(), ImapError> {
        let folder_place = Place {
            folder: place.folder.clone(),
            email: None,
        };
        if !self.unreadable.contains_key(&place) {
            log::warn!("The server refuses {place}: {error}");
        }
        self.leave_out(place.clone());
        let is_over = [&place, &folder_place].iter().any(|place| {
            self.unreadable
                .get(place)
                .is_some_and(|it| it.since.elapsed() >= PATIENCE)
        });
        if is_over { Ok(()) } else { Err(error) }
    }

    /// After an error that ends the connection while reading emails, which one
    /// of them may cause each time. If it happens again, read them one by one,
    /// and leave out the one that causes it.
    fn note_broken(
        &mut self,
        first: Place,
        is_only_one: bool,
        error: &ImapError,
    ) {
        let is_again = self.suspect.as_ref() == Some(&first);
        if !is_again && !error.is_unreadable() {
            self.suspect = Some(first);
            return;
        }
        self.suspect = None;
        self.is_careful = true;
        if is_only_one {
            log::error!("Leaving out {first}, which can't be read: {error}");
            self.leave_out(first.clone());
            if let Some(it) = self.unreadable.get_mut(&first) {
                it.retry_at = Instant::now() + MAX_LEFT_OUT;
            }
            self.got_further = true;
        }
    }

    /// Leave out an email for as long as it couldn't be read already.
    fn leave_out(&mut self, place: Place) {
        let now = Instant::now();
        let since = self.unreadable.get(&place).map_or(now, |it| it.since);
        let retry_at = now + (now - since).min(MAX_LEFT_OUT);
        self.unreadable
            .insert(place, Unreadable { since, retry_at });
    }

    /// Whether some emails may not be known since they, or a folder, can't be
    /// read. Such as one that seems to be deleted, but was moved there.
    pub(super) fn may_miss_emails(&self, folders: Option<&[String]>) -> bool {
        self.unreadable.iter().any(|(place, it)| {
            it.since.elapsed() < BLOCKS_DELETING_FOR
                && folders.is_none_or(|it| it.contains(&place.folder))
        })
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
