-- Discovery needs two things the initial schema did not model.
--
-- `launch_kind` is the discriminator for `LaunchTarget` (spec §6.3). Storing only the target
-- string meant a protocol URL, an executable path, and an AppUserModelID were indistinguishable
-- on read, and the whole point of the closed launch model is that a source cannot accidentally
-- express "run this exe" for something that must go through its launcher.
--
-- `metadata` carries provider-specific context — a Steam app id, an install directory, the
-- Epic catalog triple. It is JSON rather than columns because every launcher wants different
-- keys and none of them are queried; adding a column per launcher would put §6.2's
-- "launchers change their formats" churn straight into the schema.

ALTER TABLE library_items ADD COLUMN launch_kind TEXT NOT NULL DEFAULT 'executable';
ALTER TABLE library_items ADD COLUMN metadata TEXT;
