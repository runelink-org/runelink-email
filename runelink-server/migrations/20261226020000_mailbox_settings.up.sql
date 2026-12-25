-- Servers that mailboxes are added to by editing the settings, which are a
-- document in the server. Another document has how syncing goes.
CREATE TABLE email_servers (
    server_id UUID PRIMARY KEY REFERENCES servers (id) ON DELETE CASCADE,
    settings_channel_id UUID NOT NULL UNIQUE
        REFERENCES server_channels (id) ON DELETE CASCADE,
    status_channel_id UUID NOT NULL UNIQUE
        REFERENCES server_channels (id) ON DELETE CASCADE,
    -- The settings with the passwords, which the document doesn't show
    settings JSONB NOT NULL,
    -- The mailboxes start again each time the settings are saved
    saved_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- A server can have more than one, each with its own forum
ALTER TABLE mailboxes
    DROP CONSTRAINT mailboxes_server_id_key,
    ADD CONSTRAINT mailboxes_forum_channel_id_key UNIQUE (forum_channel_id);
