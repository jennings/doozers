-- A title a user gave a conversation, shown instead of the first message the chat list titles it
-- with. A conversation is every keyed session with one channel instance and conversation id,
-- whatever the agent, so a row is keyed by the two and outlives `/new`. It has no foreign key:
-- there is no conversations table. Deleting the conversation deletes the row; clearing the title
-- does too, so the conversation is titled by its first message again.
CREATE TABLE conversation_titles (
    channel      TEXT NOT NULL CHECK (channel <> ''),
    conversation TEXT NOT NULL CHECK (conversation <> ''),
    title        TEXT NOT NULL CHECK (title <> ''),
    PRIMARY KEY (channel, conversation)
) STRICT, WITHOUT ROWID;
