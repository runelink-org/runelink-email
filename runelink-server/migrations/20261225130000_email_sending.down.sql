DROP INDEX idx_messages_email_action;
DROP TABLE outgoing_emails;
ALTER TABLE email_chains DROP COLUMN wanted_archived;
