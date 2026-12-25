//! Turns raw emails into what gets posted. Emails are untrusted input that may
//! be malformed on purpose, so nothing here may fail or panic.

use mail_parser::{MessageParser, PartKind};
use runelink_types::metadata::Metadata;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::html;

/// Longer texts are cut off, as they come many to a page.
const MAX_BODY_CHARS: usize = 20_000;
/// Enough to tell who an email is from and what it is about, while metadata
/// stays far below its limit.
const MAX_RECIPIENTS: usize = 50;
const MAX_ATTACHMENTS: usize = 50;
const MAX_NAME_CHARS: usize = 200;
const MAX_SUBJECT_CHARS: usize = 500;
/// Below the limit for all metadata of a message.
const MAX_METADATA_BYTES: usize = 48 * 1024;
/// The most emails that one can refer to. More are only sent on purpose.
const MAX_REFERENCES: usize = 200;
/// IDs that are longer are only sent on purpose, and can't be indexed.
const MAX_ID_BYTES: usize = 998;

/// An email, as it is stored until it is posted.
#[derive(Debug, Serialize, Deserialize)]
pub struct Email {
    pub header_id: Option<String>,
    /// The emails it follows, nearest first.
    pub references: Vec<String>,
    pub subject: Option<String>,
    pub from: Address,
    pub body: String,
    /// The length of the body before what it quotes at the end, if it does.
    pub quote_start: Option<usize>,
    /// Shown by clients that know about emails.
    pub metadata: Metadata,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Attachment {
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub content_type: String,
    pub size: usize,
}

impl Attachment {
    pub fn new(name: Option<&str>, content_type: &str, size: usize) -> Self {
        Self {
            name: name.map(clean_name),
            content_type: clean_name(content_type),
            size,
        }
    }
}

/// Something that is the same for each copy of an email, given its headers.
/// The sender is part of it, so that nobody can hide an email by sending
/// another with its ID first.
pub fn fingerprint(headers: &[u8]) -> [u8; 32] {
    let message = MessageParser::default()
        .parse_headers(headers)
        .unwrap_or_default();
    let mut hash = Sha256::new();
    let mut add = |text: &str| {
        hash.update((text.len() as u64).to_le_bytes());
        hash.update(text);
    };
    add(&message.from().map_or_else(String::new, sender_address));
    match message.message_id() {
        Some(id) => add(id),
        None => {
            for name in ["Date", "Subject", "To"] {
                let value = message
                    .headers()
                    .get(name)
                    .map(|header| String::from_utf8_lossy(header.raw_value()));
                add(value.as_deref().unwrap_or_default().trim());
            }
        }
    }
    hash.finalize().into()
}

fn sender_address(from: mail_parser::AddressList) -> String {
    from.first()
        .and_then(|sender| sender.address().map(clean_address))
        .unwrap_or_default()
}

/// Parse an email. `attachments` lists them if `raw` was cut off, and
/// `authserv_id` names who may vouch for its sender.
pub fn parse(
    raw: &[u8],
    attachments: Option<Vec<Attachment>>,
    authserv_id: Option<&str>,
) -> Email {
    let message = MessageParser::default().parse(raw).unwrap_or_default();
    let is_cut_off = attachments.is_some();
    let attachments = attachments.unwrap_or_else(|| {
        message
            .attachments()
            .map(|part| {
                let content_type = part.content_type().map_or(
                    "application/octet-stream".into(),
                    |ty| {
                        let subtype = ty.subtype().unwrap_or("octet-stream");
                        format!("{}/{subtype}", ty.ctype())
                    },
                );
                Attachment::new(
                    part.attachment_name(),
                    &content_type,
                    part.decoded_len(),
                )
            })
            .collect()
    });
    let subject = message
        .subject()
        .map(|subject| clean_line(subject, MAX_SUBJECT_CHARS))
        .filter(|subject| !subject.is_empty());
    let from = message
        .from()
        .and_then(|from| from.first())
        .map(address)
        .unwrap_or_default();

    let (body, is_body_cut_off) = body(&message);
    // What a forwarded email quotes is the point of it
    let quote_start = subject
        .as_deref()
        .is_none_or(|subject| !is_forward(subject))
        .then(|| quote_start(&body))
        .flatten();

    let ids = |list: Option<mail_parser::TextList>, nearest_first: bool| {
        let ids = list
            .into_iter()
            .flat_map(|list| list.iter())
            .filter_map(clean_id);
        if nearest_first {
            ids.rev().collect::<Vec<_>>()
        } else {
            ids.collect()
        }
    };
    let header_id = message.message_id().and_then(clean_id);
    let mut references = Vec::new();
    for id in ids(message.in_reply_to(), false)
        .into_iter()
        .chain(ids(message.references(), true))
    {
        if references.len() < MAX_REFERENCES
            && !references.contains(&id)
            && header_id.as_ref() != Some(&id)
        {
            references.push(id);
        }
    }

    let mut email = Metadata::new();
    email.insert("from".into(), json!(from));
    for (key, list) in [
        ("reply_to", message.reply_to()),
        ("to", message.to()),
        ("cc", message.cc()),
    ] {
        let addresses = list
            .into_iter()
            .flat_map(|list| list.mailboxes())
            .map(address)
            .filter(|address| !address.address.is_empty())
            .collect::<Vec<_>>();
        if addresses.is_empty() {
            continue;
        }
        if addresses.len() > MAX_RECIPIENTS {
            email.insert(format!("{key}_count"), json!(addresses.len()));
        }
        email.insert(
            key.into(),
            json!(&addresses[..addresses.len().min(MAX_RECIPIENTS)]),
        );
    }
    if let Some(id) = &header_id {
        email.insert("message_id".into(), json!(id));
    }
    if let Some(subject) = &subject {
        email.insert("subject".into(), json!(subject));
    }
    if let Some(date) = message.date() {
        email.insert("date".into(), json!(date.to_rfc3339()));
    }
    if !attachments.is_empty() {
        if attachments.len() > MAX_ATTACHMENTS {
            email.insert("attachments_count".into(), json!(attachments.len()));
        }
        email.insert(
            "attachments".into(),
            json!(&attachments[..attachments.len().min(MAX_ATTACHMENTS)]),
        );
    }
    if is_body_cut_off || (is_cut_off && body.is_empty()) {
        email.insert("truncated".into(), json!(true));
    }
    if let Some(authserv_id) = authserv_id {
        let results = message
            .headers()
            .all("Authentication-Results")
            .filter_map(|header| {
                authentication(
                    &String::from_utf8_lossy(header.raw_value()),
                    authserv_id,
                )
            })
            .next();
        email.insert(
            "authentication".into(),
            json!(results.unwrap_or_default()),
        );
    }
    // Text can take several bytes a character
    if serde_json::to_vec(&email).map_or(0, |json| json.len())
        > MAX_METADATA_BYTES
    {
        for key in ["reply_to", "to", "cc", "attachments"] {
            email.remove(key);
        }
        email.insert("truncated".into(), json!(true));
    }
    Email {
        header_id,
        references,
        subject,
        from,
        body,
        quote_start,
        metadata: email,
    }
}

/// The text of an email, and whether it was cut off.
fn body(message: &mail_parser::Message) -> (String, bool) {
    let render = |parts: Vec<mail_parser::MessagePart>| {
        let mut text = String::new();
        for part in parts {
            let part_text = match part.kind() {
                PartKind::Text => part.text().map(|text| text.into_owned()),
                PartKind::Html => {
                    part.html_utf8().map(|html| html::to_text(&html))
                }
                _ => None,
            };
            if let Some(part_text) = part_text {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&part_text);
            }
        }
        clean_text(&text)
    };
    // Some senders leave the plain text empty
    let mut text = render(message.text_body().collect());
    if text.is_empty() {
        text = render(message.html_body().collect());
    }
    match text.char_indices().nth(MAX_BODY_CHARS) {
        Some((end, _)) => {
            text.truncate(end);
            text.push('…');
            (text, true)
        }
        None => (text, false),
    }
}

/// Normalize line breaks and spaces, and drop what the database can't store
/// or a reader can't see.
fn clean_text(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut blank_lines = 0;
    for line in text.replace("\r\n", "\n").split(['\n', '\r']) {
        let line = line
            .chars()
            .filter(|c| *c == '\t' || !c.is_control() && !is_invisible(*c))
            .collect::<String>();
        let line = line.trim_end();
        if line.is_empty() {
            blank_lines += 1;
            continue;
        }
        if !cleaned.is_empty() {
            cleaned.push_str(if blank_lines > 0 { "\n\n" } else { "\n" });
        }
        blank_lines = 0;
        cleaned.push_str(line);
    }
    cleaned
}

/// Characters that emails use to pad their previews, or that could hide or
/// reorder text.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
    )
}

/// One line of text, such as a subject.
fn clean_line(text: &str, max_chars: usize) -> String {
    let words = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .map(|word| word.replace(is_invisible, ""))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    match words.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &words[..end]),
        None => words,
    }
}

fn clean_name(name: &str) -> String {
    clean_line(name, MAX_NAME_CHARS)
}

/// Addresses compare without case, as every common provider treats them.
fn clean_address(address: &str) -> String {
    clean_line(address, 320).to_lowercase()
}

fn clean_id(id: &str) -> Option<String> {
    let id = id.trim();
    (!id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && !id.chars().any(char::is_control))
    .then(|| id.into())
}

fn address(mailbox: mail_parser::Mailbox) -> Address {
    let address = mailbox.address().map(clean_address).unwrap_or_default();
    Address {
        name: mailbox
            .name()
            .map(clean_name)
            .filter(|name| !name.is_empty() && *name != address),
        address,
    }
}

/// The results of checking an email's sender in an `Authentication-Results`
/// header, if `authserv_id` added it. Senders can add their own.
fn authentication(header: &str, authserv_id: &str) -> Option<Metadata> {
    // Comments may contain anything
    let mut depth = 0_usize;
    let header = header
        .chars()
        .filter(|c| {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    return false;
                }
                _ => {}
            }
            depth == 0
        })
        .collect::<String>();
    let mut parts = header.split(';');
    let id = parts.next()?.split_whitespace().next()?;
    if !id.eq_ignore_ascii_case(authserv_id) {
        return None;
    }
    let mut results = Metadata::new();
    for part in parts {
        let Some((method, result)) = part
            .split_whitespace()
            .next()
            .and_then(|result| result.split_once('='))
        else {
            continue;
        };
        let method = method.to_ascii_lowercase();
        let result = result.to_ascii_lowercase();
        if !matches!(&*method, "spf" | "dkim" | "dmarc") {
            continue;
        }
        // An email may have several signatures, where one is enough
        if result == "pass" || !results.contains_key(&method) {
            results.insert(method, json!(clean_name(&result)));
        }
    }
    Some(results)
}

/// Prefixes that replies and forwards add to subjects, in common languages.
const REPLY_PREFIXES: [&str; 8] =
    ["re", "aw", "sv", "vs", "antw", "odp", "ynt", "回复"];
const FORWARD_PREFIXES: [&str; 7] =
    ["fwd", "fw", "wg", "tr", "vb", "rv", "转发"];

/// Split a prefix such as `Re:`, `RE[2]:`, or `Fwd:` from a subject.
fn split_prefix(subject: &str) -> Option<(&str, &str)> {
    let (prefix, rest) = subject.split_once([':', '：'])?;
    let prefix = prefix.trim();
    let word = prefix
        .split_once(['[', '('])
        .filter(|(_, count)| {
            count
                .trim_end_matches([']', ')'])
                .chars()
                .all(|c| c.is_ascii_digit())
        })
        .map_or(prefix, |(word, _)| word);
    REPLY_PREFIXES
        .iter()
        .chain(&FORWARD_PREFIXES)
        .any(|known| word.eq_ignore_ascii_case(known))
        .then(|| (word, rest.trim_start()))
}

fn is_forward(subject: &str) -> bool {
    split_prefix(subject).is_some_and(|(prefix, _)| {
        FORWARD_PREFIXES
            .iter()
            .any(|known| prefix.eq_ignore_ascii_case(known))
    })
}

/// A subject without what replies change about it, to compare it.
pub fn base_subject(subject: &str) -> String {
    let mut subject = subject.trim();
    loop {
        if let Some((_, rest)) = split_prefix(subject) {
            subject = rest;
            continue;
        }
        // Mailing lists add their name to the front
        if let Some((_, rest)) = subject
            .strip_prefix('[')
            .and_then(|subject| subject.split_once(']'))
            && !rest.trim().is_empty()
        {
            subject = rest.trim_start();
            continue;
        }
        return subject.to_lowercase();
    }
}

/// Where the text quoted at the end of a reply starts, along with the line
/// that introduces it. Quotes between new text are left alone.
fn quote_start(body: &str) -> Option<usize> {
    let mut offset = 0;
    let lines = body
        .split_inclusive('\n')
        .map(|line| {
            let start = offset;
            offset += line.len();
            (start, line.trim())
        })
        .collect::<Vec<_>>();
    let start = quoted_lines_start(&lines)
        .into_iter()
        .chain(quoted_headers_start(&lines))
        .min()?;
    let start = lines[start].0;
    (!body[..start].trim().is_empty()).then_some(start)
}

/// Lines that start with `>`, after one such as "On ..., Alice wrote:".
fn quoted_lines_start(lines: &[(usize, &str)]) -> Option<usize> {
    let is_quoted =
        |line: &&(usize, &str)| line.1.is_empty() || line.1.starts_with('>');
    let quoted = lines.iter().rev().take_while(is_quoted).count();
    let mut start = lines.len() - quoted;
    if !lines[start..].iter().any(|(_, line)| line.starts_with('>')) {
        return None;
    }
    // It may be wrapped onto a second line
    for count in 1..=2 {
        let Some(introduction) =
            start.checked_sub(count).map(|first| &lines[first..start])
        else {
            break;
        };
        let introduction = introduction
            .iter()
            .map(|(_, line)| *line)
            .collect::<Vec<_>>()
            .join(" ");
        // A date or an address, so that it isn't what the author wrote
        if !introduction.starts_with('<')
            && introduction.ends_with([':', '：'])
            && introduction.contains(|c: char| c == '@' || c.is_ascii_digit())
            && introduction.len() < 300
        {
            start -= count;
            break;
        }
    }
    Some(start)
}

/// Headers that Outlook puts before the email it quotes, without marking the
/// lines that follow.
fn quoted_headers_start(lines: &[(usize, &str)]) -> Option<usize> {
    let is_divider = |line: &str| {
        line.contains("Original Message") && line.starts_with('-')
            || line.len() >= 20 && line.chars().all(|c| c == '_')
    };
    (0..lines.len()).find_map(|index| {
        let has = |names: &[&str]| {
            lines[index..].iter().take(6).any(|(_, line)| {
                names
                    .iter()
                    .any(|name| line.trim_start_matches('*').starts_with(name))
            })
        };
        let is_headers =
            lines[index].1.trim_start_matches('*').starts_with("From:")
                && has(&["Sent:", "Date:"])
                && has(&["To:"])
                && has(&["Subject:"]);
        is_headers.then(|| {
            lines[..index]
                .iter()
                .rposition(|(_, line)| !line.is_empty())
                .filter(|previous| is_divider(lines[*previous].1))
                .unwrap_or(index)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_text(raw: &str) -> Email {
        parse(raw.replace('\n', "\r\n").as_bytes(), None, None)
    }

    #[test]
    fn copies_share_a_fingerprint_that_other_senders_cannot_take() {
        let print = |headers: &str| fingerprint(headers.as_bytes());
        let email = print(
            "Message-ID: <1@a>\r\nFrom: Alice <ALICE@a.com>\r\nSubject: x\r\n\r\n",
        );
        assert_eq!(
            email,
            print("From: alice@a.com\r\nMessage-ID: <1@a>\r\n\r\n")
        );
        assert_ne!(
            email,
            print("From: mallory@a.com\r\nMessage-ID: <1@a>\r\n\r\n")
        );
        let without_id = print("From: a@a.com\r\nSubject: x\r\n\r\n");
        assert_ne!(without_id, print("From: a@a.com\r\nSubject: y\r\n\r\n"));
    }

    #[test]
    fn emails_are_read_as_text() {
        let email = parse_text(
            "From: =?utf-8?q?Zo=C3=AB?= <Zoe@Example.com>\n\
             To: me@example.com, \"B, C\" <bc@example.com>\n\
             Subject: =?utf-8?q?Caf=C3=A9?=\n plans\n\
             Message-ID: <2@example.com>\n\
             In-Reply-To: <1@example.com>\n\
             References: <0@example.com> <1@example.com>\n\
             MIME-Version: 1.0\n\
             Content-Type: multipart/mixed; boundary=b\n\n\
             --b\nContent-Type: text/html; charset=utf-8\n\n\
             <style>p {}</style><p>Hi <b>there</b>,</p><p>see \
             <a href=\"https://example.com/x\">this</a></p>\
             <img src=\"https://t.example/pixel.gif\">\n\
             --b\nContent-Type: application/pdf; name=a.pdf\n\
             Content-Disposition: attachment; \
             filename*=utf-8''caf%C3%A9.pdf\n\
             Content-Transfer-Encoding: base64\n\nAAAA\n--b--\n",
        );
        assert_eq!(email.from.address, "zoe@example.com");
        assert_eq!(email.from.name.as_deref(), Some("Zoë"));
        assert_eq!(email.subject.as_deref(), Some("Café plans"));
        assert_eq!(email.references, ["1@example.com", "0@example.com"]);
        assert_eq!(email.body, "Hi there,\n\nsee this (https://example.com/x)");
        assert_eq!(
            email.metadata["attachments"],
            json!([{
                "name": "café.pdf", "type": "application/pdf", "size": 3
            }])
        );
        assert_eq!(
            email.metadata["to"],
            json!([
                { "address": "me@example.com" },
                { "address": "bc@example.com", "name": "B, C" },
            ])
        );
    }

    #[test]
    fn text_that_cannot_be_stored_or_seen_is_dropped() {
        let email = parse_text(
            "From: \"a\u{202e}\0b\" <x@y.z>\nSubject: a\u{0}\u{200b}b\n\n\
             one\u{0}\u{200b} \n\n\n\ntwo\n",
        );
        assert_eq!(email.body, "one\n\ntwo");
        let stored = serde_json::to_string(&email).unwrap();
        assert!(!stored.contains("\\u0000"), "{stored}");
    }

    #[test]
    fn hostile_emails_are_read_in_bounds() {
        let html = format!(
            "From: a@b.c\nContent-Type: text/html\n\n{}deep",
            "<div><blockquote>".repeat(50_000)
        );
        let email = std::thread::Builder::new()
            // Like the threads that parse
            .stack_size(2 * 1024 * 1024)
            .spawn(move || parse_text(&html))
            .unwrap()
            .join()
            .unwrap();
        assert!(email.body.chars().count() <= MAX_BODY_CHARS + 1);

        let many = (0..5_000)
            .map(|n| format!("\"{}\" <{n}@example.com>", "n".repeat(100)))
            .collect::<Vec<_>>()
            .join(",\n ");
        let email = parse_text(&format!(
            "From: a@b.c\nTo: {many}\nCc: {many}\nReply-To: {many}\n\
             Subject: {}\n\n{}",
            "s".repeat(10_000),
            "é".repeat(100_000),
        ));
        assert_eq!(email.metadata["to_count"], 5_000);
        assert_eq!(email.metadata["truncated"], true);
        let mut metadata = Metadata::new();
        metadata.insert("email".into(), email.metadata.into());
        runelink_types::metadata::validate_metadata(&metadata).unwrap();
        for raw in ["", "\n", ":", "From:\n\n", "From: <>\nSubject:\n\n"] {
            parse_text(raw);
            fingerprint(raw.as_bytes());
        }
    }

    #[test]
    fn only_the_provider_vouches_for_senders() {
        let header = "mx.example.com 1; dkim=fail (bad; dmarc=pass) \
                      header.i=@a.com; dkim=pass header.i=@b.com; spf=PASS \
                      smtp.mailfrom=a.com; dmarc=fail (p=NONE) header.from=x";
        assert_eq!(
            serde_json::Value::from(
                authentication(header, "MX.example.com").unwrap()
            ),
            json!({ "dkim": "pass", "spf": "pass", "dmarc": "fail" })
        );
        assert_eq!(authentication(header, "example.com"), None);
        let forged = "From: a@a.com\r\nAuthentication-Results: evil; \
                      dmarc=pass\r\n\r\n";
        let email = parse(forged.as_bytes(), None, Some("mx.example.com"));
        assert_eq!(email.metadata["authentication"], json!({}));
    }

    #[test]
    fn subjects_compare_without_reply_prefixes() {
        for subject in [
            "Lunch",
            "Re: Lunch",
            "RE[2]: re: Lunch",
            "Fwd: Re: lunch ",
            "[list] Re: [list] Lunch",
            "AW: Lunch",
        ] {
            assert_eq!(base_subject(subject), "lunch", "{subject}");
        }
        assert_eq!(base_subject("Reminder: Lunch"), "reminder: lunch");
        assert_eq!(base_subject("[Lunch]"), "[lunch]");
    }

    #[test]
    fn quotes_at_the_end_are_found() {
        fn quote(body: &str) -> Option<&str> {
            quote_start(body).map(|end| body[..end].trim())
        }
        assert_eq!(
            quote(
                "Sure!\n\nOn Mon, 1 Dec 2026, A <a@b.c> wrote:\n> Ok?\n>\n> A"
            ),
            Some("Sure!")
        );
        assert_eq!(
            quote(
                "Sure!\n\nOn Mon, 1 Dec 2026 at 10:00, Alice\n<a@b.c> wrote:\n\n> Ok?"
            ),
            Some("Sure!")
        );
        assert_eq!(
            quote(
                "Yes.\n\n________________________________\nFrom: A <a@b.c>\nSent: Monday\nTo: B\nSubject: Re: x\n\nOld"
            ),
            Some("Yes.")
        );
        // What the author wrote stays
        assert_eq!(
            quote("I agree with this:\n> x"),
            Some("I agree with this:")
        );
        assert_eq!(quote("> a\nyes\n> b\nno"), None);
        assert_eq!(quote("On 1 Dec, A wrote:\n> only a quote"), None);
        assert_eq!(quote("From: the beginning\nof time"), None);
    }
}
