-- A device's PQ tail (#801): its X-Wing key, signed by the device. Set once.
ALTER TABLE member_devices ADD COLUMN pq BLOB;
