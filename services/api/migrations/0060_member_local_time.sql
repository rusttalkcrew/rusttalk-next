-- A member's local time as a UTC offset (#779), encrypted like their status.
ALTER TABLE members ADD COLUMN local_time_ct BLOB;
