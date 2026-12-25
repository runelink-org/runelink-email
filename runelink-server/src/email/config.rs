use std::path::PathBuf;

use runelink_types::user::UserRef;
use serde::Deserialize;

/// A mailbox to sync with, from the `[[hosts.mailboxes]]` entries of a host.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailboxConfig {
    pub address: String,
    /// The title that the mailbox's server gets when it is created. The
    /// address by default.
    pub title: Option<String>,
    /// Who can read the mailbox, as `name@host`. Others lose access.
    pub users: Vec<String>,
    /// How far back to sync at first. Older emails stay in the mailbox only.
    #[serde(default = "default_history_days")]
    pub history_days: u16,
    /// The name that the mail provider gives itself in the
    /// `Authentication-Results` headers it adds, such as `mx.google.com`.
    pub authserv_id: Option<String>,
    /// What folders are for, if the mail provider doesn't say so and their
    /// names aren't English.
    #[serde(default)]
    pub folders: FolderNames,
    pub imap: ImapConfig,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FolderNames {
    pub sent: Option<String>,
    /// Not synced, and neither are the folders in them.
    pub excluded: Vec<String>,
}

fn default_history_days() -> u16 {
    90
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImapConfig {
    pub host: String,
    #[serde(default = "default_imap_port")]
    pub port: u16,
    /// The mailbox's address by default.
    pub username: Option<String>,
    pub password_file: PathBuf,
    /// Connect without TLS, which only works for this machine.
    #[serde(default)]
    pub insecure: bool,
}

fn default_imap_port() -> u16 {
    993
}

impl MailboxConfig {
    /// Check the values, returning them normalized.
    pub fn validate(mut self) -> Result<Self, String> {
        self.address = self.address.trim().to_lowercase();
        let is_address = self
            .address
            .split_once('@')
            .is_some_and(|(name, host)| !name.is_empty() && !host.is_empty());
        if !is_address || self.address.contains(char::is_whitespace) {
            return Err("a mailbox needs an email address".into());
        }
        let invalid =
            |reason: &str| Err(format!("mailbox `{}`: {reason}", self.address));
        if self.users.is_empty() {
            return invalid("users needs at least one user");
        }
        if let Some(user) =
            self.users.iter().find(|user| parse_user(user).is_none())
        {
            return invalid(&format!("`{user}` isn't a user (name@host)"));
        }
        if self
            .authserv_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.contains(char::is_whitespace))
        {
            return invalid("authserv_id must be a name");
        }
        if self.imap.insecure && !is_this_machine(&self.imap.host) {
            return invalid("insecure only works for this machine");
        }
        Ok(self)
    }

    pub fn user_refs(&self) -> Vec<UserRef> {
        self.users
            .iter()
            .filter_map(|user| parse_user(user))
            .collect()
    }
}

fn parse_user(user: &str) -> Option<UserRef> {
    let (name, host) = user.trim().split_once('@')?;
    let name = runelink_client::validation::validate_username(name).ok()?;
    let host = runelink_client::validation::validate_host(host).ok()?;
    Some(UserRef::new(name, host))
}

fn is_this_machine(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}
