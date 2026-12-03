-- A member's generated banner settings (#782), encrypted like their status.
ALTER TABLE members ADD COLUMN banner_ct BLOB;
