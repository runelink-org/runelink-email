//! The mailboxes of a server, which its admins edit as JSON in a document.
//!
//! The document never has the passwords. They are taken out when it is saved,
//! so that members can't read them.

use std::{collections::HashSet, ops::Range};

use lettre::Address as SmtpAddress;
use runelink_types::{
    channel::{NewServerChannel, ServerChannelKind},
    server::ServerId,
};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;

use crate::{
    auth::Authorization,
    error::{ApiError, ApiResult},
    queries,
    state::AppState,
};

/// What the document has in place of a password.
const SAVED: &str = "(saved)";
const DEFAULT_HISTORY_DAYS: u16 = 90;

const INTRO: &str = "List your mailboxes in the JSON below, each with an \
    `address` and a `password`, which is hidden once you save. Other settings \
    are in the [README](https://github.com/runelink-org/runelink-email#mailbox-settings).";

/// The settings as admins write them.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    mailboxes: Vec<MailboxSettings>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MailboxSettings {
    address: String,
    password: String,
    /// The name that emails are from, along with the address.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// How far back to sync at first. Older emails stay in the mailbox only.
    #[serde(skip_serializing_if = "Option::is_none")]
    history_days: Option<u16>,
    /// The name that the mail provider gives itself in the
    /// `Authentication-Results` headers it adds, such as `mx.google.com`.
    #[serde(skip_serializing_if = "Option::is_none")]
    authserv_id: Option<String>,
    /// What folders are for, if the mail provider doesn't say so and their
    /// names aren't English.
    #[serde(skip_serializing_if = "Option::is_none")]
    folders: Option<FolderNames>,
    /// Needed unless the provider is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    imap: Option<LoginSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    smtp: Option<LoginSettings>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FolderNames {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drafts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive: Option<String>,
    /// Not synced, and neither are the folders in them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LoginSettings {
    host: String,
    /// With TLS from the start, except for SMTP on ports other than 465, which
    /// uses `STARTTLS`.
    #[serde(skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    /// The mailbox's address by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    /// The mailbox's password by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<String>,
    /// Connect without TLS, which only works for this machine.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    insecure: bool,
}

/// A mailbox to sync with, with everything that the settings leave out.
#[derive(Clone)]
pub struct MailboxConfig {
    pub address: String,
    pub name: Option<String>,
    pub history_days: u16,
    pub authserv_id: Option<String>,
    pub folders: FolderNames,
    pub imap: Login,
    /// To send emails.
    pub smtp: Option<Login>,
}

/// How to connect to a mail server.
#[derive(Clone)]
pub struct Login {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub insecure: bool,
}

/// What is known about a mail provider.
struct Provider {
    imap: LoginSettings,
    smtp: LoginSettings,
    authserv_id: Option<String>,
}

fn provider(domain: &str) -> Option<Provider> {
    let (imap, smtp, smtp_port, authserv_id) = match domain {
        "gmail.com" | "googlemail.com" => (
            "imap.gmail.com",
            "smtp.gmail.com",
            465,
            Some("mx.google.com"),
        ),
        "icloud.com" | "me.com" | "mac.com" => {
            ("imap.mail.me.com", "smtp.mail.me.com", 587, None)
        }
        "yahoo.com" => {
            ("imap.mail.yahoo.com", "smtp.mail.yahoo.com", 465, None)
        }
        "fastmail.com" | "fastmail.fm" => {
            ("imap.fastmail.com", "smtp.fastmail.com", 465, None)
        }
        _ => return None,
    };
    let login = |host: &str, port| LoginSettings {
        host: host.into(),
        port: Some(port),
        username: None,
        password: None,
        insecure: false,
    };
    Some(Provider {
        imap: login(imap, 993),
        smtp: login(smtp, smtp_port),
        authserv_id: authserv_id.map(Into::into),
    })
}

impl Settings {
    /// The mailboxes to sync, or why these settings are wrong.
    pub fn mailboxes(&self) -> Result<Vec<MailboxConfig>, String> {
        let mut known = HashSet::new();
        self.mailboxes
            .iter()
            .map(|mailbox| {
                let address = &mailbox.address;
                if !known.insert(address) {
                    return Err(format!("`{address}` is listed twice"));
                }
                mailbox
                    .config()
                    .map_err(|error| format!("`{address}`: {error}"))
            })
            .collect()
    }

    /// Take the passwords that weren't typed again from the last settings.
    fn restore_passwords(&mut self, last: &Self) -> Result<(), String> {
        for mailbox in &mut self.mailboxes {
            if mailbox.passwords().all(|password| password != SAVED) {
                continue;
            }
            // Otherwise, any admin could have it sent to a server of theirs
            let mut last = last
                .mailboxes
                .iter()
                .find(|it| it.has_same_logins(mailbox))
                .cloned()
                .ok_or_else(|| {
                    format!(
                        "`{}` needs its password again, since it is new or \
                         its imap or smtp changed",
                        mailbox.address
                    )
                })?;
            for (password, last) in mailbox.passwords().zip(last.passwords()) {
                if password == SAVED {
                    password.clone_from(last);
                }
            }
        }
        Ok(())
    }

    fn without_passwords(&self) -> Self {
        let mut settings = self.clone();
        for mailbox in &mut settings.mailboxes {
            mailbox.hide_passwords();
        }
        settings
    }
}

impl MailboxSettings {
    fn passwords(&mut self) -> impl Iterator<Item = &mut String> {
        let logins = self.imap.iter_mut().chain(&mut self.smtp);
        std::iter::once(&mut self.password)
            .chain(logins.filter_map(|login| login.password.as_mut()))
    }

    fn hide_passwords(&mut self) {
        for password in self.passwords() {
            *password = SAVED.into();
        }
    }

    /// Whether its passwords go to the same servers, for the same users.
    fn has_same_logins(&self, other: &Self) -> bool {
        let [mut a, mut b] = [self.clone(), other.clone()];
        a.hide_passwords();
        b.hide_passwords();
        a.address == b.address && a.imap == b.imap && a.smtp == b.smtp
    }

    fn config(&self) -> Result<MailboxConfig, String> {
        let address = self
            .address
            .parse::<SmtpAddress>()
            .map_err(|_| "this isn't an email address")?;
        let (imap, smtp, authserv_id) = match provider(address.domain()) {
            Some(it) => (Some(it.imap), Some(it.smtp), it.authserv_id),
            None => (None, None, None),
        };
        let login = |settings: LoginSettings, port| {
            if settings.insecure && !is_this_machine(&settings.host) {
                return Err("insecure only works for this machine");
            }
            Ok(Login {
                host: settings.host,
                port: settings.port.unwrap_or(port),
                username: settings.username.unwrap_or(self.address.clone()),
                password: settings.password.unwrap_or(self.password.clone()),
                insecure: settings.insecure,
            })
        };
        let imap = self
            .imap
            .clone()
            .or(imap)
            .ok_or("imap is needed, with the host of the mail server")?;
        let smtp = self.smtp.clone().or(smtp);
        let authserv_id = self.authserv_id.clone().or(authserv_id);
        if authserv_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.contains(char::is_whitespace))
        {
            return Err("authserv_id must be a name".into());
        }
        Ok(MailboxConfig {
            address: self.address.clone(),
            name: self.name.clone(),
            history_days: self.history_days.unwrap_or(DEFAULT_HISTORY_DAYS),
            authserv_id,
            folders: self.folders.clone().unwrap_or_default(),
            imap: login(imap, 993)?,
            smtp: smtp.map(|smtp| login(smtp, 465)).transpose()?,
        })
    }
}

fn is_this_machine(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Where the JSON is in the document: its first block of it.
fn json_range(body: &str) -> Option<Range<usize>> {
    let start = body.find("```json")? + "```json".len();
    let start = start + body[start..].find('\n')? + 1;
    let end = start + body[start..].find("```")?;
    Some(start..end)
}

fn write_json(settings: &Settings) -> ApiResult<String> {
    let json = serde_json::to_string_pretty(&settings.without_passwords())
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    Ok(format!("{json}\n"))
}

/// Read the settings from the document, and take out the passwords.
fn read(body: &mut String, last: &Settings) -> ApiResult<Settings> {
    let range = json_range(body).ok_or_else(|| {
        ApiError::BadRequest(
            "The settings need a block that starts with ```json and ends with \
             ```"
            .into(),
        )
    })?;
    if [&body[..range.start], &body[range.end..]]
        .iter()
        .any(|text| text.contains("\"password\""))
    {
        return Err(ApiError::BadRequest(
            "Members can read everything outside the first block of JSON, so \
             passwords can't be there"
                .into(),
        ));
    }
    let mut settings = serde_json::from_str::<Settings>(&body[range.clone()])
        .map_err(|error| {
        ApiError::BadRequest(format!("The JSON is wrong: {error}"))
    })?;
    for mailbox in &mut settings.mailboxes {
        mailbox.address = mailbox.address.trim().to_lowercase();
    }
    settings
        .restore_passwords(last)
        .and_then(|()| settings.mailboxes())
        .map_err(ApiError::BadRequest)?;
    body.replace_range(range, &write_json(&settings)?);
    Ok(settings)
}

/// Add the documents to a new server. If this is interrupted, the server can't
/// have mailboxes.
pub async fn create(state: &AppState, server_id: ServerId) -> ApiResult<()> {
    let create = async |title: &str| {
        let new_channel = NewServerChannel {
            kind: ServerChannelKind::Document,
            title: title.into(),
            description: None,
            metadata: None,
            parent_channel_id: None,
        };
        state
            .actors
            .create_channel(server_id, new_channel, Authorization::host())
            .await
    };
    let document = create("settings").await?;
    let status = create("status").await?;
    let settings = Settings::default();
    queries::email::insert_server(
        &*state.db_pool,
        server_id,
        document.id,
        status.id,
        &settings,
    )
    .await?;
    // Last, since passwords are only taken out once the host knows it
    let body = format!("{INTRO}\n\n```json\n{}```\n", write_json(&settings)?);
    super::write_document(state, server_id, document.id, body).await
}

/// Apply settings that an admin saves, taking the passwords out of `body`.
pub async fn save(
    conn: &mut PgConnection,
    server_id: ServerId,
    body: &mut String,
) -> ApiResult<()> {
    let last = queries::email::get_settings(&mut *conn, server_id).await?;
    let settings = read(body, &last)?;
    for mailbox in &settings.mailboxes {
        let address = &mailbox.address;
        if queries::email::is_elsewhere(&mut *conn, server_id, address).await? {
            return Err(ApiError::BadRequest(format!(
                "`{address}` is in another server of this host. Remove it from \
                 the settings there, and delete its forum"
            )));
        }
    }
    queries::email::update_settings(conn, server_id, &settings).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(json: &str) -> String {
        format!("Notes\n\n```json\n{json}\n```\n\nMore")
    }

    fn read_json(json: &str, last: &Settings) -> ApiResult<(String, Settings)> {
        let mut body = document(json);
        let settings = read(&mut body, last)?;
        Ok((body, settings))
    }

    #[test]
    fn passwords_are_kept_but_not_shown() {
        let (body, first) = read_json(
            r#"{"mailboxes": [{
                "address": " Ada@Gmail.com", "password": "one",
                "smtp": {"host": "smtp.example.com", "password": "two"}
            }]}"#,
            &Settings::default(),
        )
        .unwrap();
        assert!(!body.contains("one") && !body.contains("two"));
        assert!(body.starts_with("Notes\n") && body.ends_with("```\n\nMore"));

        // Saving what is shown changes nothing, and other settings can change
        let mut again = body.clone();
        read(&mut again, &first).unwrap();
        assert_eq!(again, body);
        let mut renamed =
            body.replace("\"address\"", "\"name\": \"Ada\", \"address\"");
        let config = read(&mut renamed, &first).unwrap().mailboxes().unwrap();
        assert_eq!(config[0].name.as_deref(), Some("Ada"));
        assert_eq!(config[0].imap.password, "one");
        assert_eq!(config[0].smtp.as_ref().unwrap().password, "two");

        // Other text is shown as it is
        assert!(matches!(
            read(&mut format!("{body}{body}"), &first),
            Err(ApiError::BadRequest(_))
        ));

        // Nobody can have a password sent elsewhere without knowing it
        for changed in [
            body.replace("smtp.example.com", "smtp.example.org"),
            body.replace("ada@gmail.com", "ana@gmail.com"),
            body.replace("\"smtp\"", "\"imap\": {\"host\": \"x\"}, \"smtp\""),
        ] {
            assert_ne!(changed, body);
            assert!(matches!(
                read(&mut changed.clone(), &first),
                Err(ApiError::BadRequest(_))
            ));
        }
    }

    #[test]
    fn wrong_settings_are_refused() {
        for json in [
            "",
            "{}",
            r#"{"mailboxes": [{"address": "ada@gmail.com"}]}"#,
            r#"{"mailboxes": [{"address": "ada", "password": "x"}]}"#,
            r#"{"mailboxes": [{"address": "ada@example.com", "password": "x"}]}"#,
            r#"{"mailboxes": [
                {"address": "ada@gmail.com", "password": "x"},
                {"address": "Ada@gmail.com", "password": "x"}
            ]}"#,
            r#"{"mailboxes": [{
                "address": "ada@example.com", "password": "x",
                "imap": {"host": "imap.example.com", "insecure": true}
            }]}"#,
        ] {
            assert!(
                matches!(
                    read_json(json, &Settings::default()),
                    Err(ApiError::BadRequest(_))
                ),
                "{json}"
            );
        }
    }
}
