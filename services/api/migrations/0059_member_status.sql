-- A member's custom status (text and when it clears), encrypted like their bio.
ALTER TABLE members ADD COLUMN status_ct BLOB;
