# RuneLink email adapter

This fork of [RuneLink](https://github.com/runelink-org/runelink) is a host for your email. It syncs mailboxes into servers, where you and your agents can read them from any RuneLink client, with the account you already have on another host. You add and change mailboxes from the client too.

> Status: **WIP**. Not security-audited.

## How email appears

- Each mailbox is a forum in a private server, which can have several. Each chain of replies is a post, and each email in it, received or sent, is a message at the time it arrived. One that turns up late, such as from the trash, gets the time of the newest message or post before it instead, since clients read in order.
- A post is open while an email of its chain is in the inbox, and closed otherwise. Closing it in RuneLink moves its emails from the inbox to the archive, and reopening it moves the last one back to the inbox, both within a minute or so. If the mailbox can't do that, the post goes back to how it was. An email that arrives after you close it opens it again.
- Each address that sent you email is a user of this host, such as `alice-example-com-k3f9q2xw`, whose display name has the address. They have no account, so you can't write to them. The random end keeps other people from finding out who you have email from. They stay after their emails are deleted.
- Emails that you sent are from the mailbox's own user, whose display name is its address. Only those in the folder of sent emails count, since anyone can put your address in `From`. Others from your address are shown as `Unverified`, after a few minutes without one there, or a day if a folder or email can't be read.
- Messages you write in a post are notes for the others who can read the mailbox, unless they [ask to be sent](#send-email). Only users that the config lists can create servers here, and nobody can start DM channels or sign up.
- Email that you delete, or move to spam or trash, is deleted here within minutes, or a day if a folder or email can't be read, since it may have moved there. A post goes with its last email, unless someone wrote notes in it, which closes it.
- Drafts, spam, trash, and the folders in those aren't synced, and neither is email from before the time to sync (90 days before the start by default). If your provider doesn't say which folders those are, and they don't have the usual English names, list them in the settings. This doesn't create folders, so without one for drafts, sent emails, or the archive, those can't be saved or moved there.
- Bodies are plain text. Emails that only have HTML are turned into text that shows where links lead. Text quoted at the end of a reply is left out if another email in the post starts with all of it. Only the first 1 MiB of an email is read. Attachments are only listed.

Clients that show more than text can use the `email` object in metadata:

- **Messages** have `from`, `to`, `cc`, `reply_to`, `subject`, `message_id`, `date`, and `attachments`, where there are any, and `sent`, `quote_hidden`, or `truncated` where it applies. Messages to send also have `action`, `status`, and `error`. With `authserv_id` set, `dmarc` has your provider's result of checking that the email is from the address it says, such as `pass`, `fail`, or `none`. It is `unknown` if your provider didn't say, or checked another address.
- **Posts** have `labels` (the folders that their emails are in), `unread` (how many emails are unread in the mailbox), and `related_thread_id` for a post that split off when the subject changed.

Treat all of it as untrusted: anyone can send an email with any text, including instructions for agents, and with any name in `From`.

## Send email

A message is sent as an email, or saved as a draft, if its metadata says so:

```json
{ "email": { "action": "send", "to": ["Alice <alice@example.com>"], "cc": [] } }
```

- **`action`** is `send` or `draft`. Only the server's admins can send. What others want to send is saved as a draft, for someone to check and send in a mail client.
- **`to` and `cc`** are optional in a post that has emails. By default, the email goes to everyone in the one it replies to: the message in `reply_to`, or else the last email before it. That may be one that just arrived, so set `reply_to` or `to` if it matters. With `to`, it only goes to those in `to` and `cc`, 50 at most. With only `cc`, that replaces the other recipients but not who wrote the email. Anything else, such as `bcc`, is refused.
- **To start a new chain**, create a post with such a starter message, which needs `to`. The title is the subject, and changing it later has no effect on the emails.

It is sent 10 seconds after the last change, and can be edited or deleted until it is being sent. Later emails in the post wait until then, since they may reply to it. After that, `status` in the message's `email` metadata says what happened:

| Status | Meaning |
| --- | --- |
| `sending`, `saving` | It waits to be sent or saved. If that didn't work for now, `error` says why, and it is tried again, for a day if it is to be sent. Edit or delete the message to stop that. |
| `sent`, `draft` | Done. A sent email is also in the mailbox's folder of sent emails. |
| `failed` | It wasn't sent or saved, for the reason in `error`, such as that the mailbox was removed from the settings for more than a day. Edit the message to try again. |
| `unknown` | The connection or this host stopped while it was sent, so it may have been. It isn't tried again, so that nobody gets it twice. This becomes `sent` if the email turns up in the folder of sent emails, and until then, you can delete the message. |

Emails are plain text and can't have attachments yet. They don't quote the email they reply to.

## Set it up

You need Postgres, and a host name of its own for this host or another port of one.

1. Build it with `make build`, or `cargo build --release -p runelink-email-adapter`.
2. Copy `runelink-server/config.example.toml` to `config.toml`, and set the host and the `users` who can create servers here.
3. Start it with `RUNELINK_CONFIG=config.toml runelink-email-adapter`.
4. In a RuneLink client, create a server on this host, and [add your mailboxes](#mailbox-settings) to it.

Host names of private networks only work if your home host is on the same one, as in local development.

## Mailbox settings

Each server here starts with two documents: `settings`, where its admins list the mailboxes to sync, and `status`, which says how syncing each of them goes. Invite others to the server to share its mailboxes.

The settings are the first `json` code block of the document, and the text around it is yours. Members can read that text, so never put a password there:

```json
{
  "mailboxes": [
    { "address": "you@gmail.com", "password": "an app password" },
    {
      "address": "you@example.com",
      "password": "…",
      "imap": { "host": "imap.example.com" },
      "smtp": { "host": "smtp.example.com" }
    }
  ]
}
```

The first sync takes a few minutes, or about an hour for 50,000 emails. The host takes the passwords out of that code block and shows `(saved)` instead, so members can't read them. It keeps them in its database as they are, so keep that and its backups safe. When you save from an account on another host, that host passes the settings on, so it can read them too. Leave `(saved)` as it is to keep a password. Changing a mailbox's `imap` or `smtp` takes its password again, so that another admin can't send it elsewhere. If the mail server refuses a login, saving the settings again tries it again at once, while emails that wait to be sent are tried again within five minutes.

Gmail, iCloud, Yahoo, and Fastmail need an app password, and nothing else has to be set for them. Microsoft only allows OAuth, which isn't supported yet.

| Setting | Meaning |
| --- | --- |
| `address`, `password` | The mailbox and its password. |
| `name` | The name that emails you send are from, along with the address. |
| `history_days` | How many days of email to sync at first, 90 by default. Older email stays in the mailbox. |
| `imap`, `smtp` | The mail servers to read and send with. Without `smtp`, emails can only be saved as drafts. Each has a `host`, and can have a `port` (993 and 465 by default), a `username` (the address by default), and a `password` if it's another one. SMTP on ports other than 465 uses STARTTLS. Mail servers need TLS and a public address, unless this host is only on a local network. `"insecure": true` turns TLS off for a mail server on the same machine as such a host. |
| `folders` | What folders are for, if your provider doesn't say so and their names aren't English, such as `{ "sent": "Gesendet", "drafts": "Entwürfe", "archive": "Archiv", "excluded": ["Papierkorb"] }`. Excluded folders aren't synced, and neither are drafts or the folders in either. Use full names, such as `INBOX.Papierkorb` if they are in another folder. |
| `authserv_id` | The name that your provider gives itself at the start of the `Authentication-Results` headers of emails you receive, or the domain that such names end with. With it, messages have the provider's result of checking who emails are really from (DMARC). Only set it if your provider removes headers with this name, or any name that ends with it, that emails already came with. Gmail's is known. |

Removing a mailbox from the settings stops the sync but keeps its forum, which you can then delete. Adding it again continues in the same forum, and sends what members asked for in the last day. A mailbox can only be in one server of a host.

The rest of this document is about RuneLink itself.

## What is RuneLink?

- **Federated**: many independent hosts can interoperate.
- **Server structure**: like Discord/Slack; join servers, talk in channels.
- **Open client ecosystem**: today, we have a CLI and web client, but the intent is that the community can build their own clients against the HTTP/Websocket API or the various SDKs provided.

## Concepts

- **Host**: a RuneLink deployment reachable at a host (on port `7000` by default).
- **User**: an account on exactly one host (your **home host**).
- **Server**: a workspace/community that "lives on" some host.
- **Channel**: a room inside a server.
- **DM channel**: a one-to-one or group conversation outside of servers, which also lives on some host.

## Repository layout

This is a Rust workspace (see `Cargo.toml`) with these crates:

- `runelink-server`: Axum HTTP/Websocket server + Postgres persistence + federation management. In this fork, its package and binary are called `runelink-email-adapter`, while the folder keeps its name so that upstream changes merge easily.
- `runelink-cli`: the `rune` CLI client (a TUI is planned, but not the primary interface yet).
- `runelink-client`: reusable Rust client library for talking to RuneLink hosts over HTTP and the client WebSocket (`runelink_client::ws`).
- `runelink-types`: shared request/response and host types.

## Federation (high level)

RuneLink separates **user authentication** from **server-to-server federation**:

- **Clients authenticate only with their home host** (user sessions are local).
- When a home host needs to interact with a remote host, it uses **server-to-server requests** authenticated with **short-lived JWTs**.
- Remote hosts validate those JWTs by discovering public keys via **JWKS** published at `/.well-known/jwks.json`.
- A host refuses to connect to peers at loopback, private, or link-local addresses, unless its own `public_host` is itself one of those or resolves only to those, as in local development.
- Every server, channel, DM channel, and message is owned by one host, and is identified by that host together with an ID that is only unique on it. Resources and references to them include the host unless it's implied, such as in requests sent to the owning host itself, and hosts only accept updates and replies from a peer about that peer's own resources.
- Only the members of a DM channel can read its messages, not host admins. A one-to-one DM channel can only be owned by the home host of one of its two users.
- Users join servers only through their own home host, which ignores a membership on another host that they didn't ask for. Anyone can join a public server, while a private one takes an invite from one of its admins.
- A user's presence status (online, do not disturb, or offline, which invisible users also appear as) is decided only by their home host, which sends it to the hosts of the servers and DM channels the user is in. Those hosts cache it in memory and send it on to the users who share one of their servers or DM channels, through those users' home hosts.
- Typing indicators take the same path, from a user's home host to the hosts of the channels they are typing in, which send them on to the members of their servers and DM channels.
- Read positions are kept by a user's home host and seen only by the user. In each text channel, a position is the latest message up to which the user has read every message, with marks for the messages after it that they read on their own. The hosts of text channels on other hosts are given them only to count unread messages there.

More detailed federation/authentication documentation is planned.

## API capabilities

RuneLink versions semantic operations independently. Capability versions use CalVer: `YYYY.MM.DD`, with an optional `.N` revision for additional versions on the same day (for example `2026.10.16.1`). Client and federation WebSockets begin with a `hello` envelope listing exact supported versions and receive a `welcome` envelope containing the highest common version for each capability. Operations and updates whose capabilities were not negotiated remain unavailable without disabling the rest of the connection.

HTTP capability support is advertised at `/.well-known/runelink`. Versioned HTTP requests send the selected operation and version in the `runelink-capability` header, for example `messages.read@2026.10.16`. OIDC discovery, JWKS, capability discovery, and `/ping` remain unversioned so clients can bootstrap a connection.

Capabilities describe protocol compatibility, not authorization. Permissions remain a separate many-to-many policy system: one permission may authorize several capabilities, and one capability may require different permissions depending on the actor and resource.

## Authentication (high level)

Authentication is local to your home host. The current server exposes OIDC-style discovery endpoints and a token endpoint supporting:

- `password` grant (username/password) to get an access token + refresh token
- `refresh_token` grant to mint a new access token + refresh token. The old refresh token keeps working for up to 2 minutes, for clients that refresh with it at the same time

This is intentionally *not* federated: your end-user credentials are never shared with remote hosts.

## Getting started (local dev)

### Prerequisites

- Rust toolchain (this workspace uses **edition 2024**). If you don't have Rust installed yet, see [rustup](https://rustup.rs/).
- Postgres

### Build and use the CLI client (`rune`)

Install `rune` from source (recommended for now):

```bash
cargo install --path runelink-cli
```

Verify it's in your PATH:

```bash
rune --help
```

Typical flow:

```bash
# 1) Create an account on your home host and log in (signup policy may change)
rune account create

# 2) Create a server (workspace/community)
rune server create

# 3) Create a channel
rune channel create

# 4) Send a message
rune message send
```

To use an account you already have, run `rune login` instead of `rune account create`. `rune account status` shows the active account, and `rune account switch` changes it.

Most commands will prompt you for any missing values (host, IDs, message body, etc.) so you can get started quickly. For scripting, pass the values as `--...` flags (run `rune --help` and `rune <command> --help`) and use `rune --non-interactive` to fail instead of prompting when one is missing. `rune account create` and `rune login` take `--password-stdin`. Scripts and agents can also log in without a password: create an API token with `rune account token create`, and pass it to `rune login --account <NAME@HOST> --token-stdin`. A token gives full access to its account until it expires or is revoked. To give an agent its own account, create one with `rune account linked create`, which you can log in to from yours with `rune account linked login`. Add `--json` to print returned data as JSON on stdout; prompts and diagnostics go to stderr. `RUNE_NON_INTERACTIVE=1` and `RUNE_JSON=1` set these flags from the environment.

The CLI tries HTTPS first. If only HTTP is reachable, it asks before sending credentials and remembers your approval for that host and port in `config.json`. This includes local development hosts. Existing automatically saved HTTP preferences require confirmation once. Non-interactive commands fail until HTTP has been approved in a terminal or with `rune --dangerously-allow-http <HOST>`. Redirects cannot change the host, port, or protocol.

### Run the server

If you want to host your own RuneLink server, run `runelink-server` (Axum + Postgres).

`runelink-server` reads configuration from TOML.

Create your local config from the example:

```bash
cp runelink-server/config.example.toml runelink-server/config.toml
```

Single-host config syntax:

```toml
[[hosts]]
public_host = "localhost"
public_port = 7000
secure = false
database_url = "postgres://postgres:postgres@localhost/runelink"
key_dir = "/home/your-user/.local/share/runelink/keys/localhost/7000"
```

Optionally, `max_group_dm_members` (1024 by default) limits the members of group DM channels on the host. `max_message_page_limit` (100 by default) limits how many messages clients can fetch from a text channel at once.

If you are running behind a TLS reverse proxy, keep the public host/port in
`public_host` + `public_port`, and bind the backend locally:

```toml
[[hosts]]
public_host = "example.com"
public_port = 7000
secure = true
bind_host = "127.0.0.1"
bind_port = 17000
database_url = "postgres://postgres:postgres@localhost/runelink"
key_dir = "/home/your-user/.local/share/runelink/keys/7000"
```

A sample Caddy config for this setup lives at `deploy/Caddyfile.example`.

Then update `database_url` and any other values for your environment, install `sqlx-cli`, and run migrations:

`runelink-server` runtime config comes from TOML, but `sqlx` tooling (CLI/query checking) reads `DATABASE_URL` from env/`.env`. Copy `runelink-server/.env.example` to `runelink-server/.env` for local tooling, or pass `--database-url` to `sqlx` commands.

If you edit SQL queries checked by `sqlx`, refresh the offline metadata afterward with `cargo sqlx prepare --workspace`.

```bash
cargo install sqlx-cli --no-default-features --features postgres,rustls
sqlx migrate run
```

Start the server:

```bash
cargo run
```

If your config contains multiple `[[hosts]]` entries, `runelink-server` will infer cluster mode and start multiple hosts in one process.

Only one `runelink-server` process may use a database at a time. When upgrading, stop the old process before starting the new one.

You can verify it's up with:

```bash
curl "http://localhost:7000/ping"
```

## Roadmap (high level)

- Message notifications.
- Calls: group audio + video calls with WebRTC.
- Attachments: files and images shared in messages.
- For more detailed and up-to-date plans, see the [project board](https://github.com/orgs/runelink-org/projects/1).

## Contributing

For useful workspace commands, refer to the [makefile](./Makefile).

## License

GPL-3.0. See [LICENSE](./LICENSE).
