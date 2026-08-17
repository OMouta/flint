-- Initial schema: the library, user overrides on it, aliases, usage history, and settings.
--
-- Discovered facts and user edits are deliberately kept in separate tables. Discovery reruns
-- constantly and rewrites what it finds; a user's rename, artwork, or alias must survive that
-- (spec §6.4). Merging them into one table would make every rediscovery a chance to clobber
-- user intent.
--
-- Times are Unix milliseconds UTC. STRICT tables are used throughout so a type mistake fails
-- at write time rather than surfacing as a confusing read much later.

CREATE TABLE library_items (
    id            INTEGER PRIMARY KEY,

    -- Stable identity from the source, e.g. 'steam:730'. Lets a rescan recognize an item it
    -- already knows instead of creating a duplicate.
    stable_id     TEXT    NOT NULL UNIQUE,

    -- Which provider found it: 'steam', 'epic', 'start_menu', 'manual', and so on. Left
    -- unconstrained because launchers get added often (spec §6.2).
    source        TEXT    NOT NULL,

    kind          TEXT    NOT NULL CHECK (kind IN ('game', 'application', 'website', 'utility')),
    display_name  TEXT    NOT NULL,

    -- Executable path, protocol URL, or application identity, depending on source (spec §6.3).
    launch_target TEXT    NOT NULL,
    launch_args   TEXT,
    working_dir   TEXT,
    icon_path     TEXT,

    discovered_at INTEGER NOT NULL,

    -- Updated on every scan that still sees the item. A missing item is not deleted
    -- immediately, because an unmounted drive is not an uninstall.
    last_seen_at  INTEGER NOT NULL
) STRICT;

CREATE INDEX library_items_source ON library_items (source);

-- User edits. Absent row means "no overrides", which keeps the common case free.
CREATE TABLE library_item_overrides (
    library_item_id INTEGER PRIMARY KEY REFERENCES library_items (id) ON DELETE CASCADE,

    -- NULL means "inherit the discovered value".
    display_name    TEXT,
    launch_target   TEXT,
    launch_args     TEXT,
    icon_path       TEXT,

    favorite        INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
    hidden          INTEGER NOT NULL DEFAULT 0 CHECK (hidden IN (0, 1)),

    -- Manual ranking nudge (spec §5.2). Positive lifts, negative buries.
    priority        INTEGER NOT NULL DEFAULT 0,

    updated_at      INTEGER NOT NULL
) STRICT;

CREATE INDEX library_item_overrides_favorite ON library_item_overrides (favorite) WHERE favorite = 1;

-- User-defined search terms (spec §4.5). NOCASE because nobody types 'valo' expecting case
-- to matter.
CREATE TABLE aliases (
    id              INTEGER PRIMARY KEY,
    library_item_id INTEGER NOT NULL REFERENCES library_items (id) ON DELETE CASCADE,
    alias           TEXT    NOT NULL COLLATE NOCASE,
    created_at      INTEGER NOT NULL
) STRICT;

CREATE UNIQUE INDEX aliases_alias ON aliases (alias);
CREATE INDEX aliases_library_item ON aliases (library_item_id);

-- One row per launch. Raw events rather than a running count, so the ranking decay curve can
-- be retuned later without having thrown the underlying data away (spec §5.2).
CREATE TABLE usage_events (
    id              INTEGER PRIMARY KEY,
    library_item_id INTEGER NOT NULL REFERENCES library_items (id) ON DELETE CASCADE,
    launched_at     INTEGER NOT NULL
) STRICT;

CREATE INDEX usage_events_item_time ON usage_events (library_item_id, launched_at DESC);

-- Application settings as JSON values keyed by dotted name, e.g. 'palette.hotkey'.
CREATE TABLE settings (
    key        TEXT    PRIMARY KEY,
    value      TEXT    NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;
