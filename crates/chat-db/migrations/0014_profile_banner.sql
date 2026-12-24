-- The banner at the top of a user's profile card: a cosmetic id like the two
-- in 0011, or the address of an uploaded picture like `avatar`. Nullable; no
-- default means none.
ALTER TABLE users ADD COLUMN profile_banner TEXT;

ALTER TABLE attachments DROP CONSTRAINT attachments_purpose;
ALTER TABLE attachments ADD CONSTRAINT attachments_purpose CHECK (purpose IN ('message', 'avatar', 'banner', 'icon', 'emoji', 'sticker'));
