-- Migration 13: import from the bookmark-places list (#204, LIB-03b). Additive only.
--
-- import_run.tags_dropped: labels the import left out while it stored the links: tags past the limit
--     of 6 labels on one link (its category label counts as one), and names that are not valid
--     labels. Imports of a browser file or a text file have 0.
-- No new table: the labels of a link are bookmark_label rows (migration 9), its reason is
--     bookmark.reason with reason_is_guess = 1, and its real date is bookmark.created_at.
ALTER TABLE import_run ADD COLUMN tags_dropped INTEGER NOT NULL DEFAULT 0 CHECK (tags_dropped >= 0);
