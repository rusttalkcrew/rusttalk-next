-- When the server last asked for a scope's key to rotate because all its devices became
-- post-quantum (#804), so an older app that wraps classic again can't make it ask over and over.
ALTER TABLE key_scopes ADD COLUMN pq_rotated_at BIGINT;
