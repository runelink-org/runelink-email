-- What a member asked for by closing or reopening a post, until its emails are
-- moved
ALTER TABLE email_chains ADD COLUMN wanted_archived BOOLEAN;

-- Messages that members send as emails, or save as drafts
CREATE TABLE outgoing_emails (
    message_id UUID PRIMARY KEY REFERENCES messages (id) ON DELETE CASCADE,
    is_draft BOOLEAN NOT NULL,
    -- `ready` to send or save. `sending` from before it is sent, so that it
    -- can't change any more and is never sent twice: if that is interrupted,
    -- whether it went out is `unknown`. `sent`, but maybe not in the folder of
    -- sent emails yet. `done`, or `failed` for good.
    status TEXT NOT NULL CHECK (
        status IN ('ready', 'sending', 'unknown', 'sent', 'done', 'failed')
    ),
    header_id TEXT UNIQUE,
    -- Without prefixes such as "Re:", since the post's title can change
    base_subject TEXT NOT NULL,
    recipients TEXT[] NOT NULL,
    -- The email itself, until it is done
    content BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_messages_email_action ON messages (text_channel_id)
    WHERE metadata -> 'email' ? 'action';
