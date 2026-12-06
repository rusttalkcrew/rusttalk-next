-- A member's uploaded banner picture (#813), encrypted like their avatar.
ALTER TABLE members ADD COLUMN banner_picture_ct BLOB;
ALTER TABLE members ADD COLUMN banner_picture_hash TEXT;
