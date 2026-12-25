-- Only one mailbox per server is possible again, so the first stays
DELETE FROM mailboxes a USING mailboxes b
WHERE a.server_id = b.server_id AND a.address > b.address;

ALTER TABLE mailboxes
    DROP CONSTRAINT mailboxes_forum_channel_id_key,
    ADD CONSTRAINT mailboxes_server_id_key UNIQUE (server_id);
DROP TABLE email_servers;
