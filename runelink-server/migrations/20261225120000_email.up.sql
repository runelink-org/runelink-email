-- Mailboxes that this host syncs with, and the emails in them. An email
-- becomes a message, and a chain of replies becomes a post.
CREATE TABLE mailboxes (
    address TEXT PRIMARY KEY,
    server_id UUID NOT NULL UNIQUE REFERENCES servers (id) ON DELETE CASCADE,
    forum_channel_id UUID NOT NULL
        REFERENCES server_channels (id) ON DELETE CASCADE,
    -- The user that its sent emails are from
    owner_name TEXT NOT NULL,
    -- Emails that arrived earlier are left alone. This stays the same as time
    -- passes, so an email that was synced never leaves the range.
    synced_since DATE NOT NULL
);

-- Users that stand for the addresses that emails came from. Their names end
-- in random characters, since anyone can look up a user by name, and so could
-- otherwise test who a mailbox has emails from.
CREATE TABLE email_senders (
    mailbox TEXT NOT NULL REFERENCES mailboxes (address) ON DELETE CASCADE,
    address TEXT NOT NULL,
    user_name TEXT NOT NULL,
    -- Null once they have used more than one
    display_name TEXT,
    PRIMARY KEY (mailbox, address)
);

CREATE TABLE email_folders (
    mailbox TEXT NOT NULL REFERENCES mailboxes (address) ON DELETE CASCADE,
    name TEXT NOT NULL,
    -- Along with the IMAP account, since another has other UIDs
    uid_validity TEXT NOT NULL,
    PRIMARY KEY (mailbox, name)
);

CREATE TABLE email_chains (
    id UUID PRIMARY KEY,
    mailbox TEXT NOT NULL REFERENCES mailboxes (address) ON DELETE CASCADE,
    -- Without prefixes such as "Re:", to compare
    base_subject TEXT NOT NULL,
    thread_id UUID UNIQUE REFERENCES server_threads (id) ON DELETE SET NULL,
    -- An older chain that shares emails with this one, but not its subject
    related_chain_id UUID REFERENCES email_chains (id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_email_chains_mailbox ON email_chains (mailbox);
CREATE INDEX idx_email_chains_related_chain_id
    ON email_chains (related_chain_id) WHERE related_chain_id IS NOT NULL;

-- Every `Message-ID` that a chain's emails have or refer to
CREATE TABLE email_chain_references (
    chain_id UUID NOT NULL REFERENCES email_chains (id) ON DELETE CASCADE,
    header_id TEXT NOT NULL,
    PRIMARY KEY (header_id, chain_id)
);

CREATE INDEX idx_email_chain_references_chain_id
    ON email_chain_references (chain_id);

CREATE TABLE emails (
    -- Also the idempotency key of the message
    id UUID PRIMARY KEY,
    mailbox TEXT NOT NULL REFERENCES mailboxes (address) ON DELETE CASCADE,
    -- A hash of the headers, to know a copy of the email without reading it
    fingerprint BYTEA NOT NULL,
    header_id TEXT,
    -- A hash of the text and ID, which is also the same if it arrived twice
    text_hash BYTEA NOT NULL,
    received_at TIMESTAMPTZ NOT NULL,
    -- What to post, until it is
    content JSONB,
    chain_id UUID REFERENCES email_chains (id) ON DELETE CASCADE,
    message_id UUID REFERENCES messages (id) ON DELETE SET NULL,
    -- What it quotes that isn't in the message, since others in the chain have it
    hidden_quote TEXT,
    -- When no folder had a copy of it any more. It may be moving to another.
    missing_since TIMESTAMPTZ,
    UNIQUE (mailbox, fingerprint),
    UNIQUE (mailbox, text_hash)
);

CREATE INDEX idx_emails_chain_id ON emails (chain_id);
CREATE INDEX idx_emails_message_id ON emails (message_id);
CREATE INDEX idx_emails_header_id ON emails (mailbox, header_id);
CREATE INDEX idx_emails_pending
    ON emails (mailbox, received_at) WHERE content IS NOT NULL;

CREATE TABLE email_copies (
    mailbox TEXT NOT NULL,
    folder TEXT NOT NULL,
    uid BIGINT NOT NULL,
    email_id UUID NOT NULL REFERENCES emails (id) ON DELETE CASCADE,
    seen BOOLEAN NOT NULL,
    PRIMARY KEY (mailbox, folder, uid),
    FOREIGN KEY (mailbox, folder)
        REFERENCES email_folders (mailbox, name) ON DELETE CASCADE
);

CREATE INDEX idx_email_copies_email_id ON email_copies (email_id);
