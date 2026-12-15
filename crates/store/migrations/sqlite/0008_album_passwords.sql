-- Albums locked with a password (Argon2id): their photos stay hidden from the rest of the library until unlocked.
ALTER TABLE albums ADD COLUMN password_hash TEXT;
