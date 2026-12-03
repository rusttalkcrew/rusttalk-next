-- Guestbooks (#786): who may write in a member's guestbook, and a counter that goes up on
-- every change so apps know when to refetch the notes.
ALTER TABLE members ADD COLUMN guestbook_mode TEXT NOT NULL DEFAULT 'approve'
    CHECK (guestbook_mode IN ('off', 'approve', 'open'));
ALTER TABLE members ADD COLUMN guestbook_rev BIGINT NOT NULL DEFAULT 0;

-- One note per writer and guestbook, sealed with the space key under owner || writer and
-- signed by the writer's device, whose certificate is kept so apps can check it.
-- Notes go with their owner or writer when either leaves or is removed.
CREATE TABLE guestbook_notes (
    owner_id BLOB NOT NULL REFERENCES members(person_id) ON DELETE CASCADE,
    writer_id BLOB NOT NULL REFERENCES members(person_id) ON DELETE CASCADE,
    note_ct BLOB NOT NULL,
    writer_device BLOB NOT NULL,
    certificate BLOB NOT NULL,
    signature BLOB NOT NULL,
    written_at BIGINT NOT NULL,
    approved BOOLEAN NOT NULL,
    PRIMARY KEY (owner_id, writer_id)
) WITHOUT ROWID;
CREATE INDEX guestbook_notes_writer ON guestbook_notes (writer_id);
CREATE INDEX guestbook_notes_waiting ON guestbook_notes (written_at) WHERE NOT approved;
