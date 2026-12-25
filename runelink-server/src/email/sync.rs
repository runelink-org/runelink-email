//! Stores what is in a mailbox's folders.

use std::time::Instant;

use super::{
    EmailResult, Syncer, UNREADABLE_FOR,
    imap::{Connection, Folder, FolderKind, Headers, ImapError, RawEmail},
    parse,
};
use crate::queries::{self, email::Copy};

/// How many emails' headers to read at once.
const BATCH: usize = 200;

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
            .retain(|_, since| since.elapsed() < UNREADABLE_FOR);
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
        self.synced_at = Some(started_at);
        Ok(())
    }

    pub(super) async fn sync_folder(
        &mut self,
        connection: &mut Connection,
        folder: &Folder,
    ) -> EmailResult<()> {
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
                if !self.is_left_out(folder, 0) {
                    log::warn!("Can't open folder {}: {error}", folder.title);
                    self.leave_out(folder, 0);
                }
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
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
                !known.contains_key(uid) && !self.is_left_out(folder, *uid)
            })
            .collect::<Vec<_>>();
        new.sort_unstable();
        let batch = if self.is_careful { 1 } else { BATCH };
        for uids in new.chunks(batch) {
            let headers = match connection.headers(uids).await {
                Ok(headers) => headers,
                Err(error) => {
                    self.note_unreadable(folder, uids, &error);
                    return Err(error.into());
                }
            };
            for headers in headers {
                let copy = Copy {
                    mailbox: &address,
                    folder: &folder.name,
                    uid: headers.uid,
                    seen: found.seen.contains(&headers.uid),
                };
                self.store(connection, folder, headers, copy).await?;
            }
        }
        Ok(())
    }

    /// Store a copy of an email, along with the email if it is new.
    async fn store(
        &mut self,
        connection: &mut Connection,
        folder: &Folder,
        headers: Headers,
        copy: Copy<'_>,
    ) -> EmailResult<()> {
        let pool = &*self.state.db_pool;
        let fingerprint = parse::fingerprint(&headers.raw);
        if queries::email::insert_copy(pool, &copy, &fingerprint).await? {
            return Ok(());
        }
        let raw = match connection.email(&headers).await {
            Ok(Some(raw)) => raw,
            Ok(None) => return Ok(()),
            Err(error) => {
                self.note_unreadable(folder, &[headers.uid], &error);
                return Err(error.into());
            }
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
                    headers.uid,
                    folder.title
                );
                self.leave_out(folder, headers.uid);
                return Ok(());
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
        Ok(())
    }

    /// After a failure that may happen again, read emails one by one, and leave
    /// out the one that causes it for a while.
    fn note_unreadable(
        &mut self,
        folder: &Folder,
        uids: &[u32],
        error: &ImapError,
    ) {
        if !error.is_unreadable() {
            return;
        }
        if let ([uid], true) = (uids, self.is_careful) {
            log::error!(
                "Leaving out email {uid} in {}, which can't be read: {error}",
                folder.title
            );
            self.leave_out(folder, *uid);
        }
        self.is_careful = true;
    }

    fn leave_out(&mut self, folder: &Folder, uid: u32) {
        self.unreadable
            .insert((folder.name.clone(), uid), Instant::now());
    }

    fn is_left_out(&self, folder: &Folder, uid: u32) -> bool {
        self.unreadable.contains_key(&(folder.name.clone(), uid))
    }
}
