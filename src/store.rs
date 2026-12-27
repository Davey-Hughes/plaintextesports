//! Persistent SQLite cache for normalized matches (server-only).
//!
//! The in-memory snapshot stays the hot path for serving requests; this layer
//! only persists across restarts. It's touched at boot (load) and after each
//! poll (upsert + prune). Matches are keyed by `(id, sport)` and upserted, so a
//! match that finishes and drops out of the API's window is retained until it
//! ages past the retention cutoff.

use crate::feed::{NormalizedMatch, NormalizedTeam};
use crate::types::{MatchMove, MatchStatus, MotorResultRef, Sport};
use jiff::Timestamp;
use once_cell::sync::OnceCell;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// One week in ms — the ceiling for a reminder lead offset.
const WEEK_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Grace window (ms) after a match's start during which a still-unsent reminder
/// may yet be delivered. A reminder is "due" only within `[notify_at, begin_at +
/// grace)` (with `begin_at = notify_at + lead`), so one whose window elapsed
/// while the server was down — e.g. a restart spanning the start of the match —
/// is skipped instead of fired hours late. Wide enough to ride out a normal
/// restart/deploy, short enough that a real outage suppresses a now-pointless
/// "starts soon" ping. A far-out timer (e.g. a 1-week lead) stays deliverable
/// almost until the match begins, so a brief delay never drops it. Also bounds
/// the "still worth a heads-up" window for a rescheduled-earlier match (see
/// [`crate::cache::reschedule_plan`]).
pub(crate) const DELIVER_GRACE_MS: i64 = 5 * 60 * 1000;

/// The most a reminder may lag its scheduled notify time and still be delivered.
/// Bounds the previous rule for *long* leads: a 1-day/1-week timer's
/// `begin_at + grace` window stays open for days, so a server that was off across
/// its notify time would otherwise fire it hours/days late. Past this cap the
/// delivery is dropped as stale. Comfortably longer than any restart/deploy, so
/// an on-time-armed reminder delivered a little late by a brief outage still goes.
const MAX_LATE_MS: i64 = 2 * 60 * 60 * 1000;

const FETCHED_AT_KEY: &str = "fetched_at_ms";

/// Process-wide write connection shared by the request handlers (reminder /
/// subscription server fns). Opened once on first use so each request doesn't
/// re-`open()` the DB and re-run the schema/migrations. The poller and push
/// sender keep their own long-lived connections (WAL allows the extra writer).
static SHARED: OnceCell<Mutex<Connection>> = OnceCell::new();

/// Borrow the shared request-handler connection, opening (and migrating) it once.
/// Recovers from a poisoned mutex since the connection itself stays valid.
///
/// # Errors
///
/// Returns a `rusqlite::Error` from the one-time `open` if the connection
/// has not been established yet. A poisoned mutex is recovered, not an error.
pub fn shared(path: &str) -> rusqlite::Result<std::sync::MutexGuard<'static, Connection>> {
    let m = SHARED.get_or_try_init(|| open(path).map(Mutex::new))?;
    Ok(m.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Open (creating if needed) the cache DB and ensure the schema exists.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the file cannot be opened or the schema
/// and migrations do not apply.
// A flat procedure: long because it has many steps, not because it nests.
// A reviewer is the right check on that, not a line count.
#[allow(clippy::too_many_lines)]
pub fn open(path: &str) -> rusqlite::Result<Connection> {
    if let Some(parent) = Path::new(path).parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // The poller, push sender, and request handlers (see `shared`) each hold
    // their own connection; WAL + this busy timeout lets the writers coexist.
    conn.pragma_update(None, "busy_timeout", 5000)?;
    // `meta` first, so the migration flag below is readable.
    conn.execute(
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
        [],
    )?;
    // One-time: the reminders primary key gained `sport` (a match id isn't unique
    // across games/sources). Drop the old single-id-keyed table once so the
    // CREATE below rebuilds it with the (endpoint, match_id, sport) key. Reminders
    // are transient (re-armed when starred), so dropping them is safe.
    if get_meta(&conn, "reminders_pk_v2").is_none() {
        conn.execute("DROP TABLE IF EXISTS reminders", [])?;
        set_meta(&conn, "reminders_pk_v2", "1")?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS matches (
            id           INTEGER NOT NULL,
            sport        TEXT    NOT NULL,
            league       TEXT    NOT NULL,
            league_url   TEXT,
            series_name  TEXT,
            tier         TEXT    NOT NULL,
            begin_at_ms  INTEGER NOT NULL,
            status       TEXT    NOT NULL,
            best_of      INTEGER,
            team_a_label TEXT    NOT NULL,
            team_a_score INTEGER,
            team_b_label TEXT    NOT NULL,
            team_b_score INTEGER,
            team_a_name  TEXT,
            team_b_name  TEXT,
            team_a_abbrev TEXT,
            team_b_abbrev TEXT,
            venue_tz     TEXT,
            venue_name   TEXT,
            venue_location TEXT,
            team_a_logo  TEXT,
            team_b_logo  TEXT,
            stream_url   TEXT,
            tournament_id INTEGER,
            league_slug   TEXT,
            series_slug   TEXT,
            tournament_slug TEXT,
            -- Serialized MotorResultRef (`series|event_id|session_id`) for WRC/WEC/
            -- MotoGP rows, so a finished stage's results survive a restart without
            -- waiting for the next (infrequent) ocblacktop fetch. NULL otherwise.
            motor_ref    TEXT,
            motor_live_until_ms INTEGER,
            -- 1 when begin_at_ms is only a date's nominal noon, not a real time.
            date_only    INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (id, sport)
        );
        CREATE INDEX IF NOT EXISTS idx_matches_begin ON matches (begin_at_ms);
        CREATE TABLE IF NOT EXISTS meta (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS event_links (
            key           TEXT PRIMARY KEY,
            url           TEXT,
            checked_at_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS reminders (
            endpoint     TEXT    NOT NULL,
            p256dh       TEXT    NOT NULL,
            auth         TEXT    NOT NULL,
            match_id     INTEGER NOT NULL,
            -- Lead time (ms before start) this reminder fires at. Part of the key
            -- so a match can carry several timers (e.g. 1d / 1h / 15m before), one
            -- row each. Keyed on lead_ms (not notify_at_ms) so a rescheduled match
            -- updates the same timer row instead of spawning a duplicate.
            lead_ms      INTEGER NOT NULL DEFAULT 900000,
            notify_at_ms INTEGER NOT NULL,
            title        TEXT    NOT NULL,
            body         TEXT    NOT NULL,
            url          TEXT    NOT NULL,
            sport        TEXT    NOT NULL DEFAULT '',
            league       TEXT    NOT NULL DEFAULT '',
            team_a       TEXT    NOT NULL DEFAULT '',
            team_b       TEXT    NOT NULL DEFAULT '',
            -- Full event name (league + edition, e.g. F1 Austrian Grand Prix), so
            -- an event subscription's reminders can be cleaned up on unsub.
            event        TEXT    NOT NULL DEFAULT '',
            -- Subscriber's zone + clock format, so the sender can re-render this
            -- reminder's start-time body when the match is rescheduled.
            tz           TEXT    NOT NULL DEFAULT '',
            -- Clock format for the body; the site default is 24-hour (1), 0 ⇒ 12h.
            hour24       INTEGER NOT NULL DEFAULT 1,
            sent         INTEGER NOT NULL DEFAULT 0,
            -- Keyed by (match_id, sport, lead_ms): an id isn't unique across games,
            -- and a match holds one row per lead time.
            PRIMARY KEY (endpoint, match_id, sport, lead_ms)
        );
        -- A per-match opt-out of a covering subscription (replaces the old
        -- excluded=1 tombstone row): a single row blocks every timer for the
        -- match. Expansion skips matches listed here; an explicit star clears it.
        CREATE TABLE IF NOT EXISTS exclusions (
            endpoint  TEXT    NOT NULL,
            match_id  INTEGER NOT NULL,
            sport     TEXT    NOT NULL DEFAULT '',
            PRIMARY KEY (endpoint, match_id, sport)
        );
        -- A dropped TFT row and the kept row that replaced it (see
        -- replace_tft_tournament). Browsers keep stars by id, so they read this
        -- to follow a row to its replacement.
        CREATE TABLE IF NOT EXISTS match_moves (
            sport   TEXT    NOT NULL,
            old_id  INTEGER NOT NULL,
            new_id  INTEGER NOT NULL,
            -- The new row's start. The new row can be gone while its id waits to
            -- come back, so an entry ages out by this, with the rows.
            begin_at_ms INTEGER NOT NULL,
            PRIMARY KEY (sport, old_id)
        );
        CREATE TABLE IF NOT EXISTS subscriptions (
            endpoint    TEXT    NOT NULL,
            p256dh      TEXT    NOT NULL,
            auth        TEXT    NOT NULL,
            scope_kind  TEXT    NOT NULL,
            -- The scope's game ('cs2'/'lol'/…), part of its identity: league, team
            -- and event names all repeat across games (CS2 and LoL both run an
            -- 'Esports World Cup 2026'), so the name alone would arm one game's
            -- subscription with the other's matches. '' ⇒ any sport, which is what
            -- rows written before this column fall back to. Redundant for
            -- scope_kind='sport', whose scope_value already names the game.
            scope_sport TEXT    NOT NULL DEFAULT '',
            scope_value TEXT    NOT NULL,
            -- Legacy single lead, kept for back-compat; lead_list is authoritative.
            lead_ms     INTEGER NOT NULL,
            -- Comma-separated lead offsets (ms) this scope arms; '' ⇒ [lead_ms].
            lead_list   TEXT    NOT NULL DEFAULT '',
            -- Subscriber's IANA tz, for formatting reminder bodies; '' ⇒ server tz.
            tz          TEXT    NOT NULL DEFAULT '',
            -- Subscriber's 12h/24h pref, for formatting reminder bodies; the site
            -- default is 24-hour (1), 0 ⇒ 12h.
            hour24      INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (endpoint, scope_kind, scope_sport, scope_value)
        );
        CREATE TABLE IF NOT EXISTS result_cache (
            ns            TEXT    NOT NULL,
            key           TEXT    NOT NULL,
            value         TEXT    NOT NULL,
            fetched_at_ms INTEGER NOT NULL,
            PRIMARY KEY (ns, key)
        );",
    )?;
    // Column renames game->sport and serie_name->series_name (the data model is
    // `Sport`, and "series" is the English spelling). Upgrade existing DBs in
    // place; each is a no-op (error ignored) on a DB already on the new names.
    // Must precede the ADD COLUMN block so an old `serie_name` is renamed rather
    // than left alongside a freshly-added `series_name`.
    let _ = conn.execute("ALTER TABLE matches RENAME COLUMN game TO sport", []);
    let _ = conn.execute(
        "ALTER TABLE matches RENAME COLUMN serie_name TO series_name",
        [],
    );
    let _ = conn.execute("ALTER TABLE reminders RENAME COLUMN game TO sport", []);
    // Add columns missing from older DBs (ignored if the column already exists).
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN league_url TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN tournament_id INTEGER", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN series_name TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN team_a_name TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN team_b_name TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN team_a_abbrev TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN team_b_abbrev TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN venue_tz TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN venue_name TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN venue_location TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN team_a_logo TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN team_b_logo TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN motor_ref TEXT", []);
    let _ = conn.execute(
        "ALTER TABLE matches ADD COLUMN motor_live_until_ms INTEGER",
        [],
    );
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN league_slug TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN series_slug TEXT", []);
    let _ = conn.execute("ALTER TABLE matches ADD COLUMN tournament_slug TEXT", []);
    // Rows stored before the column existed can't say whether their time is real;
    // the ALTER only succeeds on such a DB, so the backfill runs once.
    if conn
        .execute(
            "ALTER TABLE matches ADD COLUMN date_only INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .is_ok()
    {
        mark_legacy_date_only(&conn)?;
    }
    let _ = conn.execute(
        "ALTER TABLE reminders ADD COLUMN sport TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE reminders ADD COLUMN league TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE reminders ADD COLUMN team_a TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE reminders ADD COLUMN team_b TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE reminders ADD COLUMN event TEXT NOT NULL DEFAULT ''",
        [],
    );
    // Existing subscriptions predate the per-scope timer list.
    let _ = conn.execute(
        "ALTER TABLE subscriptions ADD COLUMN lead_list TEXT NOT NULL DEFAULT ''",
        [],
    );
    // …and the per-subscriber timezone (older rows fall back to the server tz).
    let _ = conn.execute(
        "ALTER TABLE subscriptions ADD COLUMN tz TEXT NOT NULL DEFAULT ''",
        [],
    );
    // …and the per-subscriber 12h/24h pref (older rows fall back to 12-hour).
    let _ = conn.execute(
        "ALTER TABLE subscriptions ADD COLUMN hour24 INTEGER NOT NULL DEFAULT 1",
        [],
    );

    // One-time: the subscriptions PK gained `scope_sport`, so the two games that
    // share an event/league/team name can be subscribed to independently (CS2 and
    // LoL both run an "Esports World Cup 2026"). As with the reminders rebuild
    // below, SQLite can't alter a PK in place and `CREATE TABLE IF NOT EXISTS`
    // won't reshape an existing table, so recreate it. Existing rows carry '' —
    // any sport — which is exactly the behaviour they have today; re-subscribing
    // from the UI writes the real slug. Runs after the ALTERs above so the copy
    // can name `lead_list`/`tz`/`hour24`, and is gated on both a meta flag and the
    // absent column, so it runs once and is a no-op on a fresh DB.
    if get_meta(&conn, "subscriptions_pk_sport").is_none() {
        if !subscriptions_has_scope_sport_column(&conn) {
            conn.execute_batch(
                "DROP TABLE IF EXISTS subscriptions_sport_new;
                 CREATE TABLE subscriptions_sport_new (
                    endpoint    TEXT    NOT NULL,
                    p256dh      TEXT    NOT NULL,
                    auth        TEXT    NOT NULL,
                    scope_kind  TEXT    NOT NULL,
                    scope_sport TEXT    NOT NULL DEFAULT '',
                    scope_value TEXT    NOT NULL,
                    lead_ms     INTEGER NOT NULL,
                    lead_list   TEXT    NOT NULL DEFAULT '',
                    tz          TEXT    NOT NULL DEFAULT '',
                    hour24      INTEGER NOT NULL DEFAULT 1,
                    PRIMARY KEY (endpoint, scope_kind, scope_sport, scope_value)
                 );
                 INSERT OR IGNORE INTO subscriptions_sport_new
                    (endpoint, p256dh, auth, scope_kind, scope_sport, scope_value,
                     lead_ms, lead_list, tz, hour24)
                 SELECT endpoint, p256dh, auth, scope_kind, '', scope_value,
                     lead_ms, lead_list, tz, hour24
                 FROM subscriptions;
                 DROP TABLE subscriptions;
                 ALTER TABLE subscriptions_sport_new RENAME TO subscriptions;",
            )?;
        }
        set_meta(&conn, "subscriptions_pk_sport", "1")?;
    }
    // Notification click targets moved from the outbound source link (Liquipedia,
    // formula1.com, …) to our own match page. Repoint already-armed reminders so
    // they don't keep sending taps off-site until they fire. Keyed on "not a
    // path", so it's a no-op once migrated; the `sport` guard skips pre-sport
    // rows, which would otherwise build `/match//123`.
    let _ = conn.execute(
        "UPDATE reminders SET url = '/match/' || sport || '/' || match_id
         WHERE url NOT LIKE '/%' AND sport <> ''",
        [],
    );

    // One-time: the reminders PK gained `lead_ms` so a match can hold several
    // timers (one row per lead time). SQLite can't alter a PK in place and
    // `CREATE TABLE IF NOT EXISTS` won't reshape an existing table, so recreate
    // it — copying live rows (the legacy single timer ⇒ the 15m default lead) and
    // moving old excluded=1 tombstones into the new `exclusions` table. Gated on a
    // meta flag and the presence of the now-dropped `excluded` column, so it runs
    // exactly once and is a no-op on a fresh (already-v3) DB.
    if get_meta(&conn, "reminders_pk_v3").is_none() {
        if reminders_has_excluded_column(&conn) {
            conn.execute_batch(
                "DROP TABLE IF EXISTS reminders_v3_new;
                 CREATE TABLE reminders_v3_new (
                    endpoint     TEXT    NOT NULL,
                    p256dh       TEXT    NOT NULL,
                    auth         TEXT    NOT NULL,
                    match_id     INTEGER NOT NULL,
                    lead_ms      INTEGER NOT NULL DEFAULT 900000,
                    notify_at_ms INTEGER NOT NULL,
                    title        TEXT    NOT NULL,
                    body         TEXT    NOT NULL,
                    url          TEXT    NOT NULL,
                    sport        TEXT    NOT NULL DEFAULT '',
                    league       TEXT    NOT NULL DEFAULT '',
                    team_a       TEXT    NOT NULL DEFAULT '',
                    team_b       TEXT    NOT NULL DEFAULT '',
                    event        TEXT    NOT NULL DEFAULT '',
                    sent         INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (endpoint, match_id, sport, lead_ms)
                 );
                 INSERT OR IGNORE INTO reminders_v3_new
                    (endpoint, p256dh, auth, match_id, lead_ms, notify_at_ms,
                     title, body, url, sport, league, team_a, team_b, event, sent)
                 SELECT endpoint, p256dh, auth, match_id, 900000, notify_at_ms,
                     title, body, url, sport, league, team_a, team_b, event, sent
                 FROM reminders WHERE excluded = 0;
                 INSERT OR IGNORE INTO exclusions (endpoint, match_id, sport)
                 SELECT endpoint, match_id, sport FROM reminders WHERE excluded = 1;
                 DROP TABLE reminders;
                 ALTER TABLE reminders_v3_new RENAME TO reminders;",
            )?;
        }
        set_meta(&conn, "reminders_pk_v3", "1")?;
    }

    // The per-reminder zone + clock format, so the sender can re-render a
    // rescheduled match's start-time body. Added *after* the v3 rebuild above,
    // which recreates `reminders` from a fixed column list and would otherwise
    // drop columns added by an earlier ALTER; here they land on the final shape
    // (older rows fall back to the server tz and the site's 24-hour default).
    // Idempotent.
    let _ = conn.execute(
        "ALTER TABLE reminders ADD COLUMN tz TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = conn.execute(
        "ALTER TABLE reminders ADD COLUMN hour24 INTEGER NOT NULL DEFAULT 1",
        [],
    );
    // A DB that added `hour24` under the earlier 0 (12-hour) default has rows stuck
    // on 12-hour; the site default is 24-hour and new reminders/subscriptions always
    // carry an explicit choice, so normalize those old rows once. This ships with
    // the clock feature, so it runs before any real 12-hour choice could persist.
    if get_meta(&conn, "hour24_default_24h").is_none() {
        let _ = conn.execute("UPDATE reminders SET hour24 = 1 WHERE hour24 = 0", []);
        let _ = conn.execute("UPDATE subscriptions SET hour24 = 1 WHERE hour24 = 0", []);
        set_meta(&conn, "hour24_default_24h", "1")?;
    }

    purge_unknown_sports(&conn)?;
    Ok(conn)
}

/// Whether the `reminders` table still has the pre-v3 `excluded` column (i.e. it
/// predates the multi-timer PK and needs the recreate migration).
fn reminders_has_excluded_column(conn: &Connection) -> bool {
    conn.prepare("SELECT 1 FROM pragma_table_info('reminders') WHERE name = 'excluded'")
        .and_then(|mut s| s.exists([]))
        .unwrap_or(false)
}

/// Whether the `subscriptions` table already carries `scope_sport` (i.e. it's on
/// the sport-scoped PK and needs no recreate).
fn subscriptions_has_scope_sport_column(conn: &Connection) -> bool {
    conn.prepare("SELECT 1 FROM pragma_table_info('subscriptions') WHERE name = 'scope_sport'")
        .and_then(|mut s| s.exists([]))
        .unwrap_or(false)
}

/// Delete match rows whose stored slug isn't a current [`Sport`] — orphans left
/// behind when a sport's slug is renamed (e.g. soccer's "soccer" → "football").
/// Otherwise such rows load as the default sport and surface on the wrong page.
/// Cheap and idempotent, so it runs on every open.
fn purge_unknown_sports(conn: &Connection) -> rusqlite::Result<()> {
    let slugs: Vec<&str> = Sport::ALL.iter().map(|g| g.slug()).collect();
    let placeholders = vec!["?"; slugs.len()].join(",");
    conn.execute(
        &format!("DELETE FROM matches WHERE sport NOT IN ({placeholders})"),
        rusqlite::params_from_iter(slugs),
    )?;
    Ok(())
}

/// The team's full name column, falling back to its short label for rows
/// written before the name columns existed (or any left NULL).
fn team_name(row: &rusqlite::Row, name_col: &str, label_col: &str) -> rusqlite::Result<String> {
    let name: Option<String> = row.get(name_col)?;
    name.filter(|s| !s.is_empty())
        .map_or_else(|| row.get::<_, String>(label_col), Ok)
}

fn row_to_match(row: &rusqlite::Row) -> rusqlite::Result<Option<NormalizedMatch>> {
    // The `sport` column holds the slug, not the enum.
    let slug: String = row.get("sport")?;
    // Drop rows whose slug no longer maps to a `Sport` (e.g. a row written under a
    // since-renamed slug). Defaulting an unknown sport to Cs2 would mislabel it
    // and surface it on the wrong page, so skip it instead.
    let Some(sport) = Sport::from_filter(&slug) else {
        return Ok(None);
    };
    let begin_ms: i64 = row.get("begin_at_ms")?;
    let status: String = row.get("status")?;
    Ok(Some(NormalizedMatch {
        id: row.get("id")?,
        sport,
        league: row.get("league")?,
        league_url: row.get("league_url")?,
        series_name: row
            .get::<_, Option<String>>("series_name")?
            .unwrap_or_default(),
        tier: row.get("tier")?,
        begin_at: Timestamp::from_millisecond(begin_ms).unwrap_or_else(|_| Timestamp::now()),
        status: MatchStatus::from_db(&status),
        best_of: row.get("best_of")?,
        team_a: NormalizedTeam {
            label: row.get("team_a_label")?,
            // Older rows predate team_a_name; fall back to the label.
            name: team_name(row, "team_a_name", "team_a_label")?,
            abbrev: row
                .get::<_, Option<String>>("team_a_abbrev")?
                .unwrap_or_default(),
            score: row.get("team_a_score")?,
        },
        team_b: NormalizedTeam {
            label: row.get("team_b_label")?,
            name: team_name(row, "team_b_name", "team_b_label")?,
            abbrev: row
                .get::<_, Option<String>>("team_b_abbrev")?
                .unwrap_or_default(),
            score: row.get("team_b_score")?,
        },
        stream_url: row.get("stream_url")?,
        tournament_id: row.get("tournament_id")?,
        league_slug: row.get("league_slug")?,
        series_slug: row.get("series_slug")?,
        tournament_slug: row.get("tournament_slug")?,
        venue_tz: row.get("venue_tz")?,
        venue_name: row
            .get::<_, Option<String>>("venue_name")?
            .unwrap_or_default(),
        venue_location: row
            .get::<_, Option<String>>("venue_location")?
            .unwrap_or_default(),
        team_a_logo: row
            .get::<_, Option<String>>("team_a_logo")?
            .unwrap_or_default(),
        team_b_logo: row
            .get::<_, Option<String>>("team_b_logo")?
            .unwrap_or_default(),
        // Streams aren't persisted (in-memory only); repopulated on next poll.
        streams: Vec::new(),
        // Series refs aren't persisted (MLB, in-memory); repopulated on next poll.
        mlb_series: None,
        // The motorsport result ref IS persisted (the ocblacktop fetch that sets it
        // is too infrequent to rely on re-attaching it each poll — a restart would
        // blank a finished stage's results until the next fetch). Parsed back here.
        motor_result_ref: row
            .get::<_, Option<String>>("motor_ref")?
            .as_deref()
            .and_then(MotorResultRef::from_db),
        motor_live_until: row
            .get::<_, Option<i64>>("motor_live_until_ms")?
            .and_then(|ms| Timestamp::from_millisecond(ms).ok()),
        live_detail: String::new(),
        date_only: row.get::<_, i64>("date_only")? != 0,
    }))
}

/// Flag TFT rows stored before `date_only` existed. A date-only row sits at
/// exactly 12:00:00.000 UTC, so that instant marks one. A broadcast can start
/// at 12:00 UTC too, and such a row written before the column existed reads as
/// date-only until the next poll rewrites it; the backfill accepts that misread.
/// Returns how many rows were flagged.
///
/// # Errors
/// Propagates the SQLite error.
pub fn mark_legacy_date_only(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE matches SET date_only = 1
         WHERE sport = ?1 AND begin_at_ms % 86400000 = 43200000",
        params![Sport::Tft.slug()],
    )
}

/// Load all stored matches, ordered by start time. Rows with an unrecognized
/// sport slug are skipped (see [`row_to_match`]).
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn load_all(conn: &Connection) -> rusqlite::Result<Vec<NormalizedMatch>> {
    let mut stmt = conn.prepare("SELECT * FROM matches ORDER BY begin_at_ms ASC")?;
    let rows = stmt.query_map([], row_to_match)?;
    rows.filter_map(Result::transpose).collect()
}

/// Read the stored "last fetched" timestamp (unix ms), if any.
pub fn load_fetched_at(conn: &Connection) -> Option<i64> {
    get_meta(conn, FETCHED_AT_KEY).and_then(|s| s.parse().ok())
}

/// Read an arbitrary `meta` value by key. Used for the backfill cursor and the
/// per-day past-refresh timestamps.
#[must_use]
pub fn get_meta(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
        r.get::<_, String>(0)
    })
    .ok()
}

/// Upsert an arbitrary `meta` key/value.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn set_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Upsert freshly polled matches, prune anything older than `cutoff_ms`, and
/// record `fetched_at_ms` — all in one transaction.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn upsert_and_prune(
    conn: &mut Connection,
    matches: &[NormalizedMatch],
    fetched_at_ms: i64,
    cutoff_ms: i64,
    replace_leagues: &[(&str, Vec<i64>)],
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    {
        let mut up = tx.prepare(
            "INSERT INTO matches
                (id, sport, league, tier, begin_at_ms, status, best_of,
                 team_a_label, team_a_score, team_b_label, team_b_score, stream_url,
                 league_url, tournament_id, series_name, team_a_name, team_b_name, venue_tz,
                 venue_name, venue_location, team_a_logo, team_b_logo,
                 team_a_abbrev, team_b_abbrev, motor_ref,
                 league_slug, series_slug, tournament_slug, date_only, motor_live_until_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30)
             ON CONFLICT(id, sport) DO UPDATE SET
                league=excluded.league, tier=excluded.tier,
                begin_at_ms=excluded.begin_at_ms, status=excluded.status,
                best_of=excluded.best_of,
                team_a_label=excluded.team_a_label, team_a_score=excluded.team_a_score,
                team_b_label=excluded.team_b_label, team_b_score=excluded.team_b_score,
                stream_url=excluded.stream_url, league_url=excluded.league_url,
                tournament_id=excluded.tournament_id, series_name=excluded.series_name,
                team_a_name=excluded.team_a_name, team_b_name=excluded.team_b_name,
                venue_tz=excluded.venue_tz, venue_name=excluded.venue_name,
                venue_location=excluded.venue_location,
                team_a_logo=excluded.team_a_logo, team_b_logo=excluded.team_b_logo,
                team_a_abbrev=excluded.team_a_abbrev, team_b_abbrev=excluded.team_b_abbrev,
                motor_ref=excluded.motor_ref,
                league_slug=excluded.league_slug, series_slug=excluded.series_slug,
                 tournament_slug=excluded.tournament_slug, date_only=excluded.date_only,
                 motor_live_until_ms=excluded.motor_live_until_ms",
        )?;
        for m in matches {
            up.execute(params![
                m.id,
                m.sport.slug(),
                m.league,
                m.tier,
                m.begin_at.as_millisecond(),
                m.status.as_str(),
                m.best_of,
                m.team_a.label,
                m.team_a.score,
                m.team_b.label,
                m.team_b.score,
                m.stream_url,
                m.league_url,
                m.tournament_id,
                m.series_name,
                m.team_a.name,
                m.team_b.name,
                m.venue_tz,
                m.venue_name,
                m.venue_location,
                m.team_a_logo,
                m.team_b_logo,
                m.team_a.abbrev,
                m.team_b.abbrev,
                m.motor_result_ref.as_ref().map(MotorResultRef::to_db),
                m.league_slug,
                m.series_slug,
                m.tournament_slug,
                m.date_only,
                m.motor_live_until.map(Timestamp::as_millisecond),
            ])?;
        }
        // Fully-enumerated feeds (the WRC season feed returns every rally each
        // poll) are league-scoped replaced: drop any row of the league whose id
        // isn't in this poll's set, so a placeholder superseded by its stages — or
        // stale stages of a rally no longer detailed — doesn't linger the way a
        // dropped-from-window esports match is deliberately retained. Skipped when
        // the league brought back nothing this poll (e.g. its fetch errored), so a
        // transient failure never wipes the league.
        for (league, keep) in replace_leagues {
            if keep.is_empty() {
                continue;
            }
            let holes = std::iter::repeat_n("?", keep.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("DELETE FROM matches WHERE league = ?1 AND id NOT IN ({holes})");
            let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(keep.len() + 1);
            vals.push(rusqlite::types::Value::Text((*league).to_string()));
            vals.extend(keep.iter().map(|&id| rusqlite::types::Value::Integer(id)));
            tx.execute(&sql, rusqlite::params_from_iter(vals))?;
        }
        tx.execute(
            "DELETE FROM matches WHERE begin_at_ms < ?1",
            params![cutoff_ms],
        )?;
        tx.execute(
            "DELETE FROM match_moves WHERE begin_at_ms < ?1",
            params![cutoff_ms],
        )?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![FETCHED_AT_KEY, fetched_at_ms.to_string()],
        )?;
    }
    tx.commit()
}

/// A TFT row as [`move_targets`] weighs it.
#[derive(Clone, Copy)]
struct TftRow {
    id: i64,
    begin_at_ms: i64,
    date_only: bool,
}

/// How far a timed dropped TFT row's target may start from it, exclusive.
const TFT_TIMED_MOVE_WINDOW_MS: i64 = 13 * 60 * 60 * 1000;

/// How long before a date-only row's noon-UTC anchor its date begins at
/// UTC+13, the furthest-ahead zone [`move_targets`] allows for.
const TFT_DATE_FROM_MS: i64 = 25 * 60 * 60 * 1000;

/// How long after a date-only row's noon-UTC anchor its date ends at UTC−10,
/// the furthest-behind zone [`move_targets`] allows for.
const TFT_DATE_UNTIL_MS: i64 = crate::feed::DATE_ONLY_ENDS_AFTER.as_secs() * 1000;

/// The row each dropped TFT row moves to under [`replace_tft_tournament`], as
/// `(dropped id, target id)`, chosen from `candidates`: the kept rows that are
/// new this poll. Every dropped row goes, in start order (ties by id), and each
/// takes its best candidate that no earlier one took, whatever the time. Only
/// then does the clock count: a pair is returned when its target starts after
/// `now_ms` and its dropped row is date-only or starts after `now_ms`. Matching
/// first keeps a row whose own replacement has started from leaving that row to
/// the next date: a date-only row's anchor passing says nothing about its
/// broadcast, and a day that has started still holds its own replacement. A
/// dropped row with no pair returned is left out.
///
/// A date-only row's start is noon UTC on its date, a local calendar date: in
/// any zone from UTC−10 to UTC+13, that date runs from
/// [`TFT_DATE_FROM_MS`] before the anchor up to [`TFT_DATE_UNTIL_MS`] after
/// it, and its broadcast can start anywhere in that span (an AMER evening is
/// the next UTC day, an NZ morning the day before). Its candidates are the new
/// rows starting in that span, and it takes the earliest. The span is wider
/// than a day, so it can also hold a neighbouring date's broadcast, but that
/// row is a candidate only when its date was replaced this poll too. Then the
/// earlier date's dropped row goes first and takes its own, and the next
/// date's broadcast starts a day after this one's, so the earliest left is the
/// date's own.
///
/// A timed row's candidates are the new timed rows within
/// [`TFT_TIMED_MOVE_WINDOW_MS`] either way, and it takes the closest (a tie
/// goes to the earlier row, then the lower id): its replacement is the same
/// broadcast under another label. It never moves onto a date-only row: when
/// the feed loses its times for a poll, the timed rows give way to a date-only
/// one, and moving onto it would trade a real start for a guessed noon. The
/// timed ids come back with the times, so their reminders and exclusions wait
/// on them instead.
fn move_targets(dropped: &[TftRow], candidates: &[TftRow], now_ms: i64) -> Vec<(i64, i64)> {
    let mut order = dropped.to_vec();
    order.sort_by_key(|d| (d.begin_at_ms, d.id));
    let mut taken = HashSet::new();
    let mut targets = Vec::new();
    for d in order {
        let open = candidates.iter().filter(|k| {
            let gap = k.begin_at_ms - d.begin_at_ms;
            let near = if d.date_only {
                (-TFT_DATE_FROM_MS..TFT_DATE_UNTIL_MS).contains(&gap)
            } else {
                !k.date_only && gap.abs() < TFT_TIMED_MOVE_WINDOW_MS
            };
            near && !taken.contains(&k.id)
        });
        let best = if d.date_only {
            open.min_by_key(|k| (k.begin_at_ms, k.id))
        } else {
            open.min_by_key(|k| ((k.begin_at_ms - d.begin_at_ms).abs(), k.begin_at_ms, k.id))
        };
        if let Some(k) = best {
            taken.insert(k.id);
            if k.begin_at_ms > now_ms && (d.date_only || d.begin_at_ms > now_ms) {
                targets.push((d.id, k.id));
            }
        }
    }
    targets
}

/// The recorded moves whose `(sport, old_id)` is one of `ids`, so a browser can
/// rewrite what it keeps on a row that [`replace_tft_tournament`] replaced.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn match_moves_for(
    conn: &Connection,
    ids: &[(String, i64)],
) -> rusqlite::Result<Vec<MatchMove>> {
    let mut stmt =
        conn.prepare("SELECT new_id FROM match_moves WHERE sport = ?1 AND old_id = ?2")?;
    let mut moves = Vec::new();
    for (sport, old_id) in ids {
        if let Some(new_id) = stmt
            .query_row(params![sport, old_id], |r| r.get(0))
            .optional()?
        {
            moves.push(MatchMove {
                sport: sport.clone(),
                old_id: *old_id,
                new_id,
            });
        }
    }
    Ok(moves)
}

/// Drop a TFT tournament's rows that aren't in `keep` (its superseded
/// sessions, e.g. a tier-3 range row replaced by per-day rows once the
/// broadcast times arrive) and carry what subscribers hold on them over to the
/// rows that replace them.
///
/// A row's id hashes a label, so a replacement row has a new id, and
/// `reschedule_plan` leaves a reminder alone once its match is gone: left on a
/// dropped id, an unsent reminder fires at the old start. A dropped row
/// therefore moves to the row [`move_targets`] matches it with from `new`, the
/// ids in `keep` that were not in the tournament before this poll, when that
/// row starts after `now_ms` and the dropped row is date-only or does too; the
/// matching itself ignores the clock (see there). A replacement must be new: a feed can list a tournament's days one at a
/// time, and a day that keeps its id is the same day re-timed, not another
/// day's replacement. A moved reminder keeps its old `notify_at_ms` and url
/// until `reschedule_plan` re-times and relinks it against the snapshot.
///
/// A move is recorded in `match_moves` and the dropped row's unsent reminders
/// and exclusions follow it. Browsers keep stars by id and re-arm them on
/// every load, so a move the server alone made would be undone; they read the
/// map through [`match_moves_for`]. A dropped row with no target that is
/// date-only or has started loses its unsent reminders and exclusions, since
/// a noon fallback is not worth firing at. A timed row still ahead with no
/// target keeps them, and so does any entry leading to it, for when its id
/// comes back.
///
/// Only the row deletion is scoped to this tournament (`sport='tft'` +
/// `series_name`); the map upkeep and the moves along the map cover every TFT
/// entry. No-op on an empty `keep` (a failed/empty refresh never wipes the
/// tournament). Safe because CompeteTFT is the only TFT source — each poll's
/// feed is a tournament's complete session set.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn replace_tft_tournament(
    conn: &Connection,
    tournament: &str,
    keep: &[i64],
    new: &[i64],
    now_ms: i64,
) -> rusqlite::Result<()> {
    if keep.is_empty() {
        return Ok(());
    }
    let keep_ids: HashSet<i64> = keep.iter().copied().collect();
    let new_ids: HashSet<i64> = new.iter().copied().collect();
    // One transaction, so the map, the reminders and the rows never disagree.
    let tx = conn.unchecked_transaction()?;
    let rows = tx
        .prepare(
            "SELECT id, begin_at_ms, date_only FROM matches
             WHERE sport = 'tft' AND series_name = ?1",
        )?
        .query_map([tournament], |r| {
            Ok(TftRow {
                id: r.get(0)?,
                begin_at_ms: r.get(1)?,
                date_only: r.get::<_, i64>(2)? != 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (kept, dropped): (Vec<TftRow>, Vec<TftRow>) =
        rows.into_iter().partition(|r| keep_ids.contains(&r.id));
    // A kept id that was moved away is back, so its move no longer applies.
    for k in &kept {
        tx.execute(
            "DELETE FROM match_moves WHERE sport = 'tft' AND old_id = ?1",
            [k.id],
        )?;
    }
    let candidates: Vec<TftRow> = kept
        .iter()
        .copied()
        .filter(|k| new_ids.contains(&k.id))
        .collect();
    let targets = move_targets(&dropped, &candidates, now_ms);
    let start_of: HashMap<i64, i64> = kept.iter().map(|k| (k.id, k.begin_at_ms)).collect();
    // Moves onto a dropped row are repointed to its target first, so a chain
    // stays one hop.
    for &(d, k) in &targets {
        let begin = start_of[&k];
        tx.execute(
            "UPDATE match_moves SET new_id = ?2, begin_at_ms = ?3
             WHERE sport = 'tft' AND new_id = ?1",
            [d, k, begin],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO match_moves (sport, old_id, new_id, begin_at_ms)
             VALUES ('tft', ?1, ?2, ?3)",
            [d, k, begin],
        )?;
    }
    tx.execute("DELETE FROM match_moves WHERE old_id = new_id", [])?;
    // Every entry, not only this call's: the push sender arms from the
    // snapshot, which can still hold a dropped row until the poll swaps it, so
    // a reminder can land on a moved id after its move. OR IGNORE leaves a
    // timer or exclusion the target already holds on the old id, and the
    // DELETE clears it.
    tx.execute_batch(
        "UPDATE OR IGNORE reminders SET match_id = (
            SELECT new_id FROM match_moves
            WHERE sport = 'tft' AND old_id = reminders.match_id
         )
         WHERE sport = 'tft' AND sent = 0
           AND match_id IN (SELECT old_id FROM match_moves WHERE sport = 'tft');
         DELETE FROM reminders WHERE sport = 'tft' AND sent = 0
           AND match_id IN (SELECT old_id FROM match_moves WHERE sport = 'tft');
         UPDATE OR IGNORE exclusions SET match_id = (
            SELECT new_id FROM match_moves
            WHERE sport = 'tft' AND old_id = exclusions.match_id
         )
         WHERE sport = 'tft'
           AND match_id IN (SELECT old_id FROM match_moves WHERE sport = 'tft');
         DELETE FROM exclusions WHERE sport = 'tft'
           AND match_id IN (SELECT old_id FROM match_moves WHERE sport = 'tft');",
    )?;
    // A timed row still ahead with no target keeps its reminders and
    // exclusions, for when its id comes back.
    let moved: HashSet<i64> = targets.iter().map(|&(d, _)| d).collect();
    for d in &dropped {
        if !moved.contains(&d.id) && (d.date_only || d.begin_at_ms <= now_ms) {
            tx.execute(
                "DELETE FROM reminders WHERE sport = 'tft' AND sent = 0 AND match_id = ?1",
                [d.id],
            )?;
            tx.execute(
                "DELETE FROM exclusions WHERE sport = 'tft' AND match_id = ?1",
                [d.id],
            )?;
        }
    }
    // `exclude_match` never leaves an unsent timer on an opted-out match, but a
    // push tick can arm a subscription's reminder on a row whose exclusion has
    // just moved off it, and the moves above then carry that reminder onto the
    // row now holding the exclusion.
    tx.execute(
        "DELETE FROM reminders WHERE sport = 'tft' AND sent = 0 AND EXISTS (
            SELECT 1 FROM exclusions e
            WHERE e.endpoint = reminders.endpoint AND e.match_id = reminders.match_id
              AND e.sport = reminders.sport
         )",
        [],
    )?;
    for d in &dropped {
        tx.execute(
            "DELETE FROM matches WHERE sport = 'tft' AND id = ?1",
            [d.id],
        )?;
    }
    tx.commit()
}

/// Delete TFT rows sourced from Liquipedia, identified by their `liquipedia.net`
/// source link (CompeteTFT rows link to `competetft.com`). The Liquipedia TFT
/// source is gone, but rows it persisted linger to the archive cutoff and
/// duplicate CompeteTFT's own (differently-named) events, so they're cleared at
/// startup. Scoped to TFT: `liquipedia.net` URLs on CS2/LoL rows are resolved
/// event links and must survive. Returns the row count.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn purge_liquipedia_tft(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM matches WHERE sport = 'tft' AND league_url LIKE '%liquipedia.net%'",
        [],
    )
}

/// Load all cached event-link resolutions: `(key, url, checked_at_ms)` where a
/// `None` url means "resolved, no confident match".
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn load_event_links(conn: &Connection) -> rusqlite::Result<Vec<(String, Option<String>, i64)>> {
    let mut stmt = conn.prepare("SELECT key, url, checked_at_ms FROM event_links")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    rows.collect()
}

/// Upsert one event-link resolution.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn set_event_link(
    conn: &Connection,
    key: &str,
    url: Option<&str>,
    checked_at_ms: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO event_links (key, url, checked_at_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET url=excluded.url, checked_at_ms=excluded.checked_at_ms",
        params![key, url, checked_at_ms],
    )?;
    Ok(())
}

/// One row of the generic `result_cache` (JSON `value` + when it was fetched).
pub struct CacheEntry {
    pub value: String,
    pub fetched_at_ms: i64,
}

/// Read one cached payload by `(ns, key)`. `None` when absent.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn cache_get(conn: &Connection, ns: &str, key: &str) -> rusqlite::Result<Option<CacheEntry>> {
    conn.query_row(
        "SELECT value, fetched_at_ms FROM result_cache WHERE ns = ?1 AND key = ?2",
        rusqlite::params![ns, key],
        |row| {
            Ok(CacheEntry {
                value: row.get(0)?,
                fetched_at_ms: row.get(1)?,
            })
        },
    )
    .optional()
}

/// Every row of a namespace, ordered by key (for Pattern B startup load).
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn cache_get_ns(conn: &Connection, ns: &str) -> rusqlite::Result<Vec<(String, CacheEntry)>> {
    let mut stmt = conn
        .prepare("SELECT key, value, fetched_at_ms FROM result_cache WHERE ns = ?1 ORDER BY key")?;
    let rows = stmt
        .query_map(rusqlite::params![ns], |row| {
            Ok((
                row.get::<_, String>(0)?,
                CacheEntry {
                    value: row.get(1)?,
                    fetched_at_ms: row.get(2)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Upsert one payload (replace on the `(ns, key)` primary key).
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn cache_put(
    conn: &Connection,
    ns: &str,
    key: &str,
    value: &str,
    fetched_at_ms: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO result_cache (ns, key, value, fetched_at_ms) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(ns, key) DO UPDATE SET value = excluded.value, fetched_at_ms = excluded.fetched_at_ms",
        rusqlite::params![ns, key, value, fetched_at_ms],
    )?;
    Ok(())
}

/// Delete `result_cache` rows in `ns` last fetched before `cutoff_ms`, returning
/// how many were removed. Bounds id-keyed namespaces (e.g. `box_score`) that would
/// otherwise grow one row per distinct item ever cached. `fetched_at_ms` refreshes
/// on each re-cache, so a time cutoff acts as least-recently-used eviction.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn prune_result_cache(conn: &Connection, ns: &str, cutoff_ms: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM result_cache WHERE ns = ?1 AND fetched_at_ms < ?2",
        params![ns, cutoff_ms],
    )
}

/// A stored Web Push reminder (one timer for one match).
#[derive(Debug, Clone)]
pub struct Reminder {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub match_id: i64,
    /// Lead time (ms before start) this reminder fires at; part of the key.
    pub lead_ms: i64,
    pub notify_at_ms: i64,
    pub title: String,
    pub body: String,
    pub url: String,
    /// Sport/league/teams/event the match belongs to (for scope-based cleanup).
    pub sport: String,
    pub league: String,
    pub team_a: String,
    pub team_b: String,
    /// Full event name (e.g. F1 Austrian Grand Prix), for event-scope cleanup.
    pub event: String,
    /// Subscriber's IANA zone + 12h/24h pref, stored so the sender can re-render
    /// this reminder's start-time body when the match is rescheduled (see
    /// [`crate::cache::reschedule_plan`]). Empty tz ⇒ the server default.
    pub tz: String,
    pub hour24: bool,
    /// Whether this timer was already delivered. Not part of the write path (the
    /// insert defaults it to 0 and [`mark_reminder_sent`] flips it); it's read back
    /// by [`all_reminders`] so the reconcile can notify on a cancellation even
    /// after every timer for the match has fired.
    pub sent: bool,
}

const REMINDER_COLS: &str = "endpoint, p256dh, auth, match_id, lead_ms, notify_at_ms, title, \
     body, url, sport, league, team_a, team_b, event, tz, hour24";

fn reminder_params(r: &Reminder) -> [&dyn rusqlite::ToSql; 16] {
    [
        &r.endpoint,
        &r.p256dh,
        &r.auth,
        &r.match_id,
        &r.lead_ms,
        &r.notify_at_ms,
        &r.title,
        &r.body,
        &r.url,
        &r.sport,
        &r.league,
        &r.team_a,
        &r.team_b,
        &r.event,
        &r.tz,
        &r.hour24,
    ]
}

/// `INSERT … ON CONFLICT … DO UPDATE` upsert for a single timer row (matched by
/// the full `(endpoint, match_id, sport, lead_ms)` key), re-arming `sent`.
fn reminder_upsert_sql() -> String {
    format!(
        "INSERT INTO reminders ({REMINDER_COLS}, sent)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, 0)
         ON CONFLICT(endpoint, match_id, sport, lead_ms) DO UPDATE SET
            p256dh=excluded.p256dh, auth=excluded.auth,
            notify_at_ms=excluded.notify_at_ms, title=excluded.title,
            body=excluded.body, url=excluded.url,
            league=excluded.league, team_a=excluded.team_a,
            team_b=excluded.team_b, event=excluded.event,
            tz=excluded.tz, hour24=excluded.hour24, sent=0"
    )
}

/// `INSERT … ON CONFLICT … DO UPDATE` upsert that refreshes an unsent timer in
/// place while leaving `sent = 1` rows untouched.
pub(crate) fn reminder_upsert_unsent_sql() -> String {
    format!(
        "INSERT INTO reminders ({REMINDER_COLS}, sent)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, 0)
         ON CONFLICT(endpoint, match_id, sport, lead_ms) DO UPDATE SET
            p256dh=excluded.p256dh, auth=excluded.auth,
            notify_at_ms=excluded.notify_at_ms, title=excluded.title,
            body=excluded.body, url=excluded.url,
            league=excluded.league, team_a=excluded.team_a,
            team_b=excluded.team_b, event=excluded.event,
            tz=excluded.tz, hour24=excluded.hour24
         WHERE reminders.sent = 0"
    )
}

/// Insert a timer row only if one doesn't already exist for that key.
fn reminder_insert_if_absent_sql() -> String {
    format!(
        "INSERT INTO reminders ({REMINDER_COLS}, sent)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, 0)
         ON CONFLICT(endpoint, match_id, sport, lead_ms) DO NOTHING"
    )
}

/// Arm or re-arm a single timer row, clearing any opt-out for its match. Used to
/// re-include a match opted out of a scope (and by the store tests);
/// `set_match_reminders` is the multi-timer entry point for an explicit star.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn add_reminder(conn: &Connection, r: &Reminder) -> rusqlite::Result<()> {
    conn.execute(&reminder_upsert_sql(), &reminder_params(r)[..])?;
    clear_exclusion(conn, &r.endpoint, r.match_id, &r.sport)?;
    Ok(())
}

#[derive(Default)]
pub(crate) struct MatchReminderSet {
    pub reminders: Vec<Reminder>,
    pub keep_due_leads: Vec<i64>,
    pub keep_armed_leads: Vec<i64>,
}

/// Replace unsent timers for one starred match and clear its opt-out.
/// `build_set` can read saved subscriptions in the same transaction and name
/// leads whose currently due or already-armed covering timers must survive.
/// Existing sent rows stay sent. If new reminders share a lead, the first wins.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub(crate) fn set_match_reminders(
    conn: &Connection,
    endpoint: &str,
    match_id: i64,
    sport: &str,
    now_ms: i64,
    build_set: impl FnOnce(&Connection) -> rusqlite::Result<MatchReminderSet>,
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM exclusions WHERE endpoint=?1 AND match_id=?2 AND sport=?3",
        params![endpoint, match_id, sport],
    )?;
    let MatchReminderSet {
        reminders,
        keep_due_leads,
        keep_armed_leads,
    } = build_set(&tx)?;
    let delete = "DELETE FROM reminders WHERE endpoint=?1 AND match_id=?2 AND sport=?3 AND sent=0";
    // Both lead lists only contain integer lead offsets, never raw request text.
    match (keep_due_leads.is_empty(), keep_armed_leads.is_empty()) {
        (true, true) => {
            tx.execute(delete, params![endpoint, match_id, sport])?;
        }
        (false, true) => {
            let due = join_lead_list(&keep_due_leads);
            let window = due_reminder_window("?4");
            tx.execute(
                &format!("{delete} AND NOT (lead_ms IN ({due}) AND ({window}))"),
                params![endpoint, match_id, sport, now_ms],
            )?;
        }
        (true, false) => {
            let armed = join_lead_list(&keep_armed_leads);
            tx.execute(
                &format!("{delete} AND lead_ms NOT IN ({armed})"),
                params![endpoint, match_id, sport],
            )?;
        }
        (false, false) => {
            let due = join_lead_list(&keep_due_leads);
            let armed = join_lead_list(&keep_armed_leads);
            let window = due_reminder_window("?4");
            tx.execute(
                &format!(
                    "{delete} AND NOT ((lead_ms IN ({due}) AND ({window})) OR lead_ms IN ({armed}))"
                ),
                params![endpoint, match_id, sport, now_ms],
            )?;
        }
    }
    // Preserved and sent timers win over new rows with the same key.
    let sql = reminder_insert_if_absent_sql();
    for r in reminders {
        tx.execute(&sql, &reminder_params(&r)[..])?;
    }
    tx.commit()
}

/// Insert a timer row only if one doesn't exist (so re-expanding a sport/event
/// subscription never re-arms an already-sent reminder).
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn add_reminder_if_absent(conn: &Connection, r: &Reminder) -> rusqlite::Result<()> {
    conn.execute(&reminder_insert_if_absent_sql(), &reminder_params(r)[..])?;
    Ok(())
}

/// Opt a match out of all covering subscriptions: a single row blocks every timer
/// for `(endpoint, match_id, sport)`. Also drops its unsent reminder rows so the
/// opt-out takes effect immediately.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn exclude_match(
    conn: &Connection,
    endpoint: &str,
    match_id: i64,
    sport: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO exclusions (endpoint, match_id, sport) VALUES (?1, ?2, ?3)",
        params![endpoint, match_id, sport],
    )?;
    conn.execute(
        "DELETE FROM reminders WHERE endpoint=?1 AND match_id=?2 AND sport=?3 AND sent=0",
        params![endpoint, match_id, sport],
    )?;
    Ok(())
}

/// Clear a match's opt-out (an explicit star wins over a prior opt-out).
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn clear_exclusion(
    conn: &Connection,
    endpoint: &str,
    match_id: i64,
    sport: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM exclusions WHERE endpoint=?1 AND match_id=?2 AND sport=?3",
        params![endpoint, match_id, sport],
    )?;
    Ok(())
}

/// Every opt-out as `(endpoint, match_id, sport)` — the expansion loop loads this
/// once per tick to skip re-arming opted-out matches.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn list_exclusions(conn: &Connection) -> rusqlite::Result<HashSet<(String, i64, String)>> {
    let mut stmt = conn.prepare("SELECT endpoint, match_id, sport FROM exclusions")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    rows.collect()
}

/// Drop every timer this endpoint has armed for one match.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn remove_reminder(
    conn: &Connection,
    endpoint: &str,
    match_id: i64,
    sport: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM reminders WHERE endpoint = ?1 AND match_id = ?2 AND sport = ?3",
        params![endpoint, match_id, sport],
    )?;
    Ok(())
}

/// Unsent reminders whose notify time has arrived and that haven't gone stale. A
/// reminder is "due" only when, with `begin_at = notify_at + lead_ms`:
///   `notify_at <= now < begin_at + grace`   (not past the match start) **and**
///   `now < notify_at + MAX_LATE`            (not delivered far behind schedule).
/// So a reminder that came due while the server was down fires only if the match
/// hasn't started (no pointless late "starts soon") *and* it isn't badly behind
/// (a long-lead timer the server missed by hours is dropped, not fired late).
/// Carries `sport` + `lead_ms` so the sender can mark the exact timer row sent.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn due_reminders(conn: &Connection, now_ms: i64) -> rusqlite::Result<Vec<Reminder>> {
    let window = due_reminder_window("?1");
    let mut stmt = conn.prepare(&format!(
        "SELECT endpoint, p256dh, auth, match_id, lead_ms, notify_at_ms, title, body, url, sport
         FROM reminders
         WHERE sent = 0 AND {window}
         ORDER BY notify_at_ms",
    ))?;
    let rows = stmt.query_map([now_ms], |r| {
        Ok(Reminder {
            endpoint: r.get(0)?,
            p256dh: r.get(1)?,
            auth: r.get(2)?,
            match_id: r.get(3)?,
            lead_ms: r.get(4)?,
            notify_at_ms: r.get(5)?,
            title: r.get(6)?,
            body: r.get(7)?,
            url: r.get(8)?,
            sport: r.get(9)?,
            // Not needed for sending.
            league: String::new(),
            team_a: String::new(),
            team_b: String::new(),
            event: String::new(),
            tz: String::new(),
            hour24: false,
            sent: false,
        })
    })?;
    rows.collect()
}

/// The SQL delivery window, shared by the sender and replacement of a star.
fn due_reminder_window(now_param: &str) -> String {
    format!(
        "notify_at_ms <= {now_param}
         AND {now_param} < notify_at_ms + lead_ms + {DELIVER_GRACE_MS}
         AND {now_param} < notify_at_ms + {MAX_LATE_MS}"
    )
}

/// Mark exactly one timer row sent (keyed by the full PK, so delivering one
/// timer never silences a match's other timers — or the same id under another
/// sport).
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn mark_reminder_sent(
    conn: &Connection,
    endpoint: &str,
    match_id: i64,
    sport: &str,
    lead_ms: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE reminders SET sent = 1
         WHERE endpoint = ?1 AND match_id = ?2 AND sport = ?3 AND lead_ms = ?4",
        params![endpoint, match_id, sport, lead_ms],
    )?;
    Ok(())
}

/// Every reminder in full, sent and unsent — the sender loads these each tick to
/// reconcile against the latest match start times (see
/// [`crate::cache::reschedule_plan`]). Sent rows are included so a cancellation is
/// still announced after every timer for the match has already fired; the plan
/// only *reschedules* the unsent ones.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn all_reminders(conn: &Connection) -> rusqlite::Result<Vec<Reminder>> {
    let mut stmt = conn.prepare(&format!("SELECT {REMINDER_COLS}, sent FROM reminders"))?;
    let rows = stmt.query_map([], |r| {
        Ok(Reminder {
            endpoint: r.get(0)?,
            p256dh: r.get(1)?,
            auth: r.get(2)?,
            match_id: r.get(3)?,
            lead_ms: r.get(4)?,
            notify_at_ms: r.get(5)?,
            title: r.get(6)?,
            body: r.get(7)?,
            url: r.get(8)?,
            sport: r.get(9)?,
            league: r.get(10)?,
            team_a: r.get(11)?,
            team_b: r.get(12)?,
            event: r.get(13)?,
            tz: r.get(14)?,
            hour24: r.get(15)?,
            sent: r.get::<_, i64>(16)? != 0,
        })
    })?;
    rows.collect()
}

/// Re-point an unsent timer row at a rescheduled start: update its notify time
/// and the derived title/body/url, keyed by the full PK. Touches only unsent rows
/// — a delivered reminder is never rewritten, and its `sent` latch is preserved.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn update_reminder_schedule(conn: &Connection, r: &Reminder) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE reminders SET notify_at_ms=?1, title=?2, body=?3, url=?4
         WHERE endpoint=?5 AND match_id=?6 AND sport=?7 AND lead_ms=?8 AND sent=0",
        params![
            r.notify_at_ms,
            r.title,
            r.body,
            r.url,
            r.endpoint,
            r.match_id,
            r.sport,
            r.lead_ms
        ],
    )?;
    Ok(())
}

/// Remove all reminders, subscriptions, and opt-outs for a dead endpoint
/// (404/410 push).
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn delete_endpoint(conn: &Connection, endpoint: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM reminders WHERE endpoint = ?1",
        params![endpoint],
    )?;
    conn.execute(
        "DELETE FROM subscriptions WHERE endpoint = ?1",
        params![endpoint],
    )?;
    conn.execute(
        "DELETE FROM exclusions WHERE endpoint = ?1",
        params![endpoint],
    )?;
    Ok(())
}

/// Move every row from a rotated push subscription to its replacement, updating
/// the endpoint (the row key) plus the encryption keys. Backs the service
/// worker's `pushsubscriptionchange` handler, so pending reminders survive the
/// browser rotating the subscription rather than waiting for the next visit to
/// re-arm. A no-op if old == new. `OR IGNORE` so a row that already exists under
/// the new endpoint (e.g. a reconcile already ran) is left as-is — the stale old
/// one is dropped below and would otherwise 410-prune anyway.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn migrate_endpoint(
    conn: &Connection,
    old: &str,
    new: &crate::types::PushSub,
) -> rusqlite::Result<()> {
    if old == new.endpoint {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE OR IGNORE reminders SET endpoint=?1, p256dh=?2, auth=?3 WHERE endpoint=?4",
        params![new.endpoint, new.p256dh, new.auth, old],
    )?;
    tx.execute(
        "UPDATE OR IGNORE subscriptions SET endpoint=?1, p256dh=?2, auth=?3 WHERE endpoint=?4",
        params![new.endpoint, new.p256dh, new.auth, old],
    )?;
    tx.execute(
        "UPDATE OR IGNORE exclusions SET endpoint=?1 WHERE endpoint=?2",
        params![new.endpoint, old],
    )?;
    // Drop anything the OR IGNORE skipped (a collision with an existing new-row).
    tx.execute("DELETE FROM reminders WHERE endpoint=?1", params![old])?;
    tx.execute("DELETE FROM subscriptions WHERE endpoint=?1", params![old])?;
    tx.execute("DELETE FROM exclusions WHERE endpoint=?1", params![old])?;
    tx.commit()
}

/// Drop reminders whose match started well in the past (`begin_at = notify_at +
/// lead_ms < cutoff`). Keyed on the start, not the notify time, so a *sent*
/// reminder for a still-upcoming match (a long lead that already fired) is
/// retained — otherwise pruning it would let the subscription-expansion's
/// insert-if-absent re-arm it and fire a duplicate. Cleaned up once the match is
/// safely in the past.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn prune_reminders(conn: &Connection, cutoff_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM reminders WHERE notify_at_ms + lead_ms < ?1",
        params![cutoff_ms],
    )?;
    Ok(())
}

// ----- Sport/event subscriptions --------------------------------------------

/// A subscription to a whole sport or event (expanded into reminders).
#[derive(Debug, Clone)]
pub struct Subscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    /// "sport" or "league" (also "team"/"event").
    pub scope_kind: String,
    /// The scope's game slug, part of its identity for the league/team/event
    /// kinds — those names repeat across games. Empty ⇒ any sport (pre-column
    /// rows); redundant for `scope_kind == "sport"`, which names it in the value.
    pub scope_sport: String,
    /// "cs2"/"lol" for a sport, else the league name.
    pub scope_value: String,
    /// Legacy single lead, kept for back-compat reads.
    pub lead_ms: i64,
    /// The lead offsets (ms) this scope arms — one reminder per offset, per match.
    pub lead_list: Vec<i64>,
    /// The subscriber's IANA timezone, so expansion bakes each reminder body's
    /// start time in their zone. Empty ⇒ the server's display tz.
    pub tz: String,
    /// The subscriber's 12h/24h preference, so expansion formats each reminder
    /// body's start time to match. `false` ⇒ 12-hour.
    pub hour24: bool,
}

/// Serialize a lead-offset list for the `lead_list` column.
fn join_lead_list(v: &[i64]) -> String {
    v.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

/// Parse a `lead_list` column, clamping to `0..=1 week`, sorting + deduping. An
/// empty/blank column (rows written by the pre-list code) falls back to
/// `[fallback]` (the legacy single `lead_ms`).
fn parse_lead_list(s: &str, fallback: i64) -> Vec<i64> {
    let mut v: Vec<i64> = s
        .split(',')
        .filter_map(|p| p.trim().parse::<i64>().ok())
        .filter(|&ms| (0..=WEEK_MS).contains(&ms))
        .collect();
    v.sort_unstable();
    v.dedup();
    if v.is_empty() { vec![fallback] } else { v }
}

/// The reminders-table WHERE clause matching a subscription scope (`?2` = value,
/// `?3` = the scope's sport slug, `''` ⇒ any). Every branch references `?3` so the
/// parameter count is the same whichever kind is used. A whole-sport scope names
/// its game in `value` already, so there the guard is simply redundant, not wrong.
fn scope_where(kind: &str) -> &'static str {
    match kind {
        "sport" => "sport=?2 AND (?3='' OR sport=?3)",
        "team" => "(team_a=?2 OR team_b=?2) AND (?3='' OR sport=?3)",
        "event" => "event=?2 AND (?3='' OR sport=?3)",
        _ => "league=?2 AND (?3='' OR sport=?3)",
    }
}

/// Insert a subscription, or update the existing row for the same
/// `(endpoint, scope)` in place — so re-subscribing refreshes the push keys
/// and lead times rather than duplicating the scope.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn add_subscription(conn: &Connection, s: &Subscription) -> rusqlite::Result<()> {
    let lead_list = join_lead_list(&s.lead_list);
    conn.execute(
        "INSERT INTO subscriptions
            (endpoint, p256dh, auth, scope_kind, scope_sport, scope_value,
             lead_ms, lead_list, tz, hour24)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(endpoint, scope_kind, scope_sport, scope_value) DO UPDATE SET
            p256dh=excluded.p256dh, auth=excluded.auth,
            lead_ms=excluded.lead_ms, lead_list=excluded.lead_list, tz=excluded.tz,
            hour24=excluded.hour24",
        params![
            s.endpoint,
            s.p256dh,
            s.auth,
            s.scope_kind,
            s.scope_sport,
            s.scope_value,
            s.lead_ms,
            lead_list,
            s.tz,
            s.hour24
        ],
    )?;
    // If the timer set shrank, drop this scope's unsent reminders for offsets no
    // longer wanted, so a removed (e.g. global) timer stops firing immediately;
    // newly-added offsets are armed by the next expansion tick.
    prune_scope_leads(
        conn,
        &s.endpoint,
        &s.scope_kind,
        &s.scope_sport,
        &s.scope_value,
        &s.lead_list,
    )?;
    Ok(())
}

/// Drop a scope's unsent reminders whose `lead_ms` is no longer in `leads`.
fn prune_scope_leads(
    conn: &Connection,
    endpoint: &str,
    kind: &str,
    sport: &str,
    value: &str,
    leads: &[i64],
) -> rusqlite::Result<()> {
    if leads.is_empty() {
        return Ok(());
    }
    // `leads` are i64s, so inlining them is injection-safe.
    let keep = join_lead_list(leads);
    let where_scope = scope_where(kind);
    conn.execute(
        &format!(
            "DELETE FROM reminders
             WHERE endpoint=?1 AND {where_scope} AND sent=0 AND lead_ms NOT IN ({keep})"
        ),
        params![endpoint, value, sport],
    )?;
    Ok(())
}

/// Drop one endpoint's subscription to a single scope.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn remove_subscription(
    conn: &Connection,
    endpoint: &str,
    kind: &str,
    sport: &str,
    value: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM subscriptions
         WHERE endpoint=?1 AND scope_kind=?2 AND scope_sport=?3 AND scope_value=?4",
        params![endpoint, kind, sport, value],
    )?;
    Ok(())
}

/// Every stored subscription, for the expansion pass that arms reminders.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn list_subscriptions(conn: &Connection) -> rusqlite::Result<Vec<Subscription>> {
    read_subscriptions(conn, None)
}

/// The saved subscription scopes and preferences of a single push endpoint.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn list_endpoint_subscriptions(
    conn: &Connection,
    endpoint: &str,
) -> rusqlite::Result<Vec<Subscription>> {
    read_subscriptions(conn, Some(endpoint))
}

fn read_subscriptions(
    conn: &Connection,
    endpoint: Option<&str>,
) -> rusqlite::Result<Vec<Subscription>> {
    let filter = if endpoint.is_some() {
        " WHERE endpoint=?1"
    } else {
        ""
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT endpoint, p256dh, auth, scope_kind, scope_sport, scope_value,
                lead_ms, lead_list, tz, hour24
         FROM subscriptions{filter}"
    ))?;
    let rows = stmt.query_map(rusqlite::params_from_iter(endpoint), |r| {
        let lead_ms: i64 = r.get(6)?;
        let lead_list: String = r.get(7)?;
        Ok(Subscription {
            endpoint: r.get(0)?,
            p256dh: r.get(1)?,
            auth: r.get(2)?,
            scope_kind: r.get(3)?,
            scope_sport: r.get(4)?,
            scope_value: r.get(5)?,
            lead_ms,
            lead_list: parse_lead_list(&lead_list, lead_ms),
            tz: r.get(8)?,
            hour24: r.get(9)?,
        })
    })?;
    rows.collect()
}

/// On unsubscribe, drop unsent reminders this endpoint got from that scope. A
/// team matches either side; sport/league match their single column.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn delete_unsent_reminders_by_scope(
    conn: &Connection,
    endpoint: &str,
    kind: &str,
    sport: &str,
    value: &str,
) -> rusqlite::Result<()> {
    let where_scope = scope_where(kind);
    conn.execute(
        &format!("DELETE FROM reminders WHERE endpoint=?1 AND sent=0 AND {where_scope}"),
        params![endpoint, value, sport],
    )?;
    Ok(())
}

/// Whether a stored reminder falls inside `(kind, sport, value)`, matching
/// [`crate::cache::scope_matches`] against the reminder's persisted metadata so
/// reconciliation works even when the match has started or left the snapshot.
pub(crate) fn reminder_matches_scope(r: &Reminder, kind: &str, sport: &str, value: &str) -> bool {
    let sport_ok = sport.is_empty() || r.sport == sport;
    match kind {
        "sport" => r.sport == value,
        "league" => sport_ok && r.league == value,
        "team" => sport_ok && (r.team_a == value || r.team_b == value),
        "event" => sport_ok && r.event == value,
        _ => false,
    }
}

/// Desired state for one push endpoint during an atomic reconcile.
pub struct EndpointReplacement<'a> {
    pub sub: &'a crate::types::PushSub,
    pub subs: &'a [Subscription],
    pub stars: &'a [(i64, String, Vec<i64>)],
    pub excludes: &'a [(i64, String)],
    pub armable: &'a [Reminder],
}

fn load_unsent_endpoint_reminders(
    conn: &Connection,
    endpoint: &str,
) -> rusqlite::Result<Vec<Reminder>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {REMINDER_COLS} FROM reminders WHERE endpoint = ?1 AND sent = 0"
    ))?;
    let rows = stmt.query_map(params![endpoint], |r| {
        Ok(Reminder {
            endpoint: r.get(0)?,
            p256dh: r.get(1)?,
            auth: r.get(2)?,
            match_id: r.get(3)?,
            lead_ms: r.get(4)?,
            notify_at_ms: r.get(5)?,
            title: r.get(6)?,
            body: r.get(7)?,
            url: r.get(8)?,
            sport: r.get(9)?,
            league: r.get(10)?,
            team_a: r.get(11)?,
            team_b: r.get(12)?,
            event: r.get(13)?,
            tz: r.get(14)?,
            hour24: r.get(15)?,
            sent: false,
        })
    })?;
    rows.collect()
}

/// Atomically reconcile one push endpoint's subscriptions, exclusions, and
/// reminders in a single transaction.
///
/// Unsent rows that are newly excluded or no longer covered by any incoming
/// star or subscription lead are deleted; surviving unsent rows keep their
/// existing schedule (including currently-due timers, crossed-earlier timers
/// awaiting [`crate::cache::reschedule_plan`], newly canceled matches awaiting
/// a cancel notice, and matches temporarily absent from the snapshot) with
/// refreshed encryption keys; `armable` seeds are upserted onto unsent rows
/// without touching `sent = 1` latches.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if any SQLite statement in the transaction fails.
pub fn replace_endpoint(conn: &Connection, rep: &EndpointReplacement<'_>) -> rusqlite::Result<()> {
    let endpoint = rep.sub.endpoint.as_str();
    let tx = conn.unchecked_transaction()?;

    tx.execute(
        "DELETE FROM subscriptions WHERE endpoint = ?1",
        params![endpoint],
    )?;
    {
        let mut insert_sub = tx.prepare(
            "INSERT INTO subscriptions
                (endpoint, p256dh, auth, scope_kind, scope_sport, scope_value,
                 lead_ms, lead_list, tz, hour24)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(endpoint, scope_kind, scope_sport, scope_value) DO UPDATE SET
                p256dh=excluded.p256dh, auth=excluded.auth,
                lead_ms=excluded.lead_ms, lead_list=excluded.lead_list, tz=excluded.tz,
                hour24=excluded.hour24",
        )?;
        for s in rep.subs {
            let lead_list = join_lead_list(&s.lead_list);
            insert_sub.execute(params![
                endpoint,
                rep.sub.p256dh,
                rep.sub.auth,
                s.scope_kind,
                s.scope_sport,
                s.scope_value,
                s.lead_ms,
                lead_list,
                s.tz,
                s.hour24,
            ])?;
        }
    }

    tx.execute(
        "DELETE FROM exclusions WHERE endpoint = ?1",
        params![endpoint],
    )?;
    {
        let mut insert_excl = tx.prepare(
            "INSERT OR IGNORE INTO exclusions (endpoint, match_id, sport) VALUES (?1, ?2, ?3)",
        )?;
        for (match_id, sport) in rep.excludes {
            insert_excl.execute(params![endpoint, match_id, sport])?;
        }
    }

    let pending = load_unsent_endpoint_reminders(&tx, endpoint)?;
    let excluded_pairs: HashSet<(i64, &str)> = rep
        .excludes
        .iter()
        .map(|(id, sp)| (*id, sp.as_str()))
        .collect();
    {
        let mut delete_rem = tx.prepare(
            "DELETE FROM reminders
             WHERE endpoint = ?1 AND match_id = ?2 AND sport = ?3 AND lead_ms = ?4 AND sent = 0",
        )?;
        for r in &pending {
            let is_excluded = excluded_pairs.contains(&(r.match_id, r.sport.as_str()));
            let covered_by_star = rep.stars.iter().any(|(id, sport, leads)| {
                *id == r.match_id
                    && (sport.is_empty() || sport == &r.sport)
                    && leads.contains(&r.lead_ms)
            });
            let covered_by_sub = rep.subs.iter().any(|s| {
                reminder_matches_scope(r, &s.scope_kind, &s.scope_sport, &s.scope_value)
                    && s.lead_list.contains(&r.lead_ms)
            });
            if is_excluded || (!covered_by_star && !covered_by_sub) {
                delete_rem.execute(params![endpoint, r.match_id, r.sport, r.lead_ms])?;
            }
        }
    }

    tx.execute(
        "UPDATE reminders SET p256dh = ?1, auth = ?2 WHERE endpoint = ?3 AND sent = 0",
        params![rep.sub.p256dh, rep.sub.auth, endpoint],
    )?;

    if !rep.armable.is_empty() {
        let sql = reminder_upsert_unsent_sql();
        let mut upsert = tx.prepare(&sql)?;
        for r in rep.armable {
            upsert.execute(&reminder_params(r)[..])?;
        }
    }

    tx.commit()
}

/// Remove everything an endpoint is signed up for: all subscriptions, all
/// opt-outs, and every unsent reminder. Sent rows stay in place so re-subscribing
/// before a still-upcoming match does not re-fire a timer that already went out.
///
/// # Errors
///
/// Returns a `rusqlite::Error` if the underlying SQLite call fails.
pub fn clear_endpoint(conn: &Connection, endpoint: &str) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM subscriptions WHERE endpoint = ?1",
        params![endpoint],
    )?;
    tx.execute(
        "DELETE FROM exclusions WHERE endpoint = ?1",
        params![endpoint],
    )?;
    tx.execute(
        "DELETE FROM reminders WHERE endpoint = ?1 AND sent = 0",
        params![endpoint],
    )?;
    tx.commit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::SignedDuration;

    fn sample(id: i64, begin_at: Timestamp) -> NormalizedMatch {
        NormalizedMatch {
            id,
            sport: Sport::Lol,
            league: "LCK".into(),
            league_url: None,
            series_name: String::new(),
            tier: "A".into(),
            begin_at,
            status: MatchStatus::Upcoming,
            best_of: Some(3),
            team_a: NormalizedTeam {
                label: "T1".into(),
                name: "T1".into(),
                score: None,
                abbrev: String::new(),
            },
            team_b: NormalizedTeam {
                label: "GEN".into(),
                name: "Gen.G".into(),
                score: Some(1),
                abbrev: String::new(),
            },
            stream_url: Some("https://twitch.tv/lck".into()),
            tournament_id: Some(42),
            venue_tz: Some("America/New_York".into()),
            venue_name: String::new(),
            venue_location: String::new(),
            team_a_logo: String::new(),
            team_b_logo: String::new(),
            streams: Vec::new(),
            mlb_series: None,
            motor_result_ref: None,
            motor_live_until: None,
            live_detail: String::new(),
            date_only: false,
            league_slug: Some("league-of-legends-lck".into()),
            series_slug: None,
            tournament_slug: Some("lck-spring".into()),
        }
    }

    #[test]
    fn roundtrip_upsert_and_prune() {
        let mut conn = open(":memory:").unwrap();
        let now = Timestamp::now();
        let recent = sample(1, now);
        let old = sample(2, now - SignedDuration::from_hours(10 * 24));
        let cutoff = (now - SignedDuration::from_hours(2 * 24)).as_millisecond();

        upsert_and_prune(&mut conn, &[recent, old], now.as_millisecond(), cutoff, &[]).unwrap();

        // The old match is pruned; the recent one survives and round-trips.
        let all = load_all(&conn).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, 1);
        assert_eq!(all[0].team_b.score, Some(1));
        assert_eq!(all[0].team_a.score, None);
        // Full team names round-trip (keys the team page + subscriptions).
        assert_eq!(all[0].team_a.name, "T1");
        assert_eq!(all[0].team_b.name, "Gen.G");
        // The venue timezone round-trips (drives the local-time toggle).
        assert_eq!(all[0].venue_tz.as_deref(), Some("America/New_York"));
        // The tiering slugs round-trip (so the read-time filter can re-judge).
        assert_eq!(all[0].league_slug.as_deref(), Some("league-of-legends-lck"));
        assert_eq!(all[0].series_slug, None);
        assert_eq!(all[0].tournament_slug.as_deref(), Some("lck-spring"));
        assert_eq!(load_fetched_at(&conn), Some(now.as_millisecond()));

        // Upserting the same id updates in place (no duplicate row).
        let mut updated = sample(1, now);
        updated.status = MatchStatus::Finished;
        updated.team_a.score = Some(2);
        upsert_and_prune(&mut conn, &[updated], now.as_millisecond(), cutoff, &[]).unwrap();
        let all = load_all(&conn).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].status, MatchStatus::Finished);
        assert_eq!(all[0].team_a.score, Some(2));
    }

    #[test]
    fn legacy_match_loads_without_a_motorsport_cutoff() {
        struct TempDb(std::path::PathBuf);
        impl Drop for TempDb {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let path = TempDb(std::env::temp_dir().join(format!(
            "pte_motor_live_until_migration_{}_{}.sqlite",
            std::process::id(),
            Timestamp::now().as_millisecond()
        )));
        {
            let conn = Connection::open(&path.0).unwrap();
            conn.execute_batch(
                "CREATE TABLE matches (
                    id INTEGER NOT NULL, sport TEXT NOT NULL, league TEXT NOT NULL,
                    tier TEXT NOT NULL, begin_at_ms INTEGER NOT NULL, status TEXT NOT NULL,
                    best_of INTEGER, team_a_label TEXT NOT NULL, team_a_score INTEGER,
                    team_b_label TEXT NOT NULL, team_b_score INTEGER, stream_url TEXT,
                    date_only INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (id, sport)
                 );
                 INSERT INTO matches
                    (id, sport, league, tier, begin_at_ms, status, team_a_label, team_b_label)
                 VALUES (7, 'motorsport', 'F1', 'S', 1787486400000, 'live', 'Race', '');",
            )
            .unwrap();
        }
        let conn = open(path.0.to_str().unwrap()).unwrap();
        let loaded = load_all(&conn).unwrap().pop().unwrap();
        let stored_cutoff = conn.query_row(
            "SELECT motor_live_until_ms FROM matches WHERE id = 7",
            [],
            |r| r.get::<_, Option<i64>>(0),
        );
        assert_eq!(loaded.id, 7);
        assert_eq!(loaded.motor_live_until, None);
        assert_eq!(stored_cutoff.unwrap(), None);
    }

    #[test]
    fn motorsport_cutoff_round_trips_and_can_be_cleared() {
        let mut conn = open(":memory:").unwrap();
        let begin = "2026-08-23T12:00:00Z".parse::<Timestamp>().unwrap();
        let end = "2026-08-23T15:00:00.123Z".parse::<Timestamp>().unwrap();
        let mut row = sample(1, begin);
        row.sport = Sport::Motorsport;
        row.status = MatchStatus::Live;
        row.motor_live_until = Some(end);
        upsert_and_prune(
            &mut conn,
            std::slice::from_ref(&row),
            begin.as_millisecond(),
            0,
            &[],
        )
        .unwrap();

        let loaded = load_all(&conn).unwrap().pop().unwrap();
        assert_eq!(loaded.motor_live_until, Some(end));

        row.motor_live_until = None;
        upsert_and_prune(&mut conn, &[row], end.as_millisecond(), 0, &[]).unwrap();
        let loaded = load_all(&conn).unwrap().pop().unwrap();
        assert_eq!(loaded.motor_live_until, None);
    }

    #[test]
    fn purge_liquipedia_tft_removes_only_liquipedia_tft_rows() {
        let mut conn = open(":memory:").unwrap();
        let now = Timestamp::now();
        let ms = now.as_millisecond();
        let cutoff = (now - SignedDuration::from_hours(30 * 24)).as_millisecond();
        let row = |id: i64, sport: Sport, url: &str| {
            let mut m = sample(id, now);
            m.sport = sport;
            m.league_url = Some(url.into());
            m
        };
        upsert_and_prune(
            &mut conn,
            &[
                row(1, Sport::Tft, "https://liquipedia.net/tft/Foo"),
                row(
                    2,
                    Sport::Tft,
                    "https://competetft.com/en-US/tournament/9/overview",
                ),
                row(3, Sport::Lol, "https://liquipedia.net/leagueoflegends/Bar"),
            ],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        let n = purge_liquipedia_tft(&conn).unwrap();
        assert_eq!(n, 1, "only the Liquipedia TFT row");
        let ids: Vec<i64> = load_all(&conn).unwrap().iter().map(|m| m.id).collect();
        assert!(!ids.contains(&1), "liquipedia TFT row purged");
        assert!(ids.contains(&2), "competetft TFT row kept");
        assert!(ids.contains(&3), "liquipedia LoL row kept (not TFT)");
    }

    #[test]
    fn replace_tft_tournament_drops_superseded_rows_only() {
        // Reuse the existing `sample(id, begin_at)` helper (builds a LoL match),
        // overriding it into a TFT tournament row.
        let mut conn = open(":memory:").unwrap();
        let now = Timestamp::now();
        let ms = now.as_millisecond();
        let cutoff = (now - SignedDuration::from_hours(30 * 24)).as_millisecond();
        let tft = |id: i64, tourn: &str| {
            let mut m = sample(id, now);
            m.sport = Sport::Tft;
            m.league = "TFT".into();
            m.series_name = tourn.into();
            m
        };
        // A non-TFT match that happens to share series_name "X" must NOT be touched.
        let mut other = sample(20, now);
        other.series_name = "X".into(); // same series_name, different sport (LoL)
        // A tier-3 ghost (id 1) + two current per-day rows (2,3) for tournament X,
        // plus an unrelated tournament Y (id 9) that must be untouched.
        upsert_and_prune(
            &mut conn,
            &[tft(1, "X"), tft(2, "X"), tft(3, "X"), tft(9, "Y"), other],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        // Keep only the current rows for X.
        replace_tft_tournament(&conn, "X", &[2, 3], &[2, 3], ms).unwrap();
        let ids: Vec<i64> = load_all(&conn).unwrap().iter().map(|m| m.id).collect();
        assert!(!ids.contains(&1), "tier-3 ghost dropped");
        assert!(ids.contains(&2) && ids.contains(&3), "current rows kept");
        assert!(ids.contains(&9), "other tournament untouched");
        assert!(
            ids.contains(&20),
            "non-TFT row with same series_name untouched"
        );
    }

    /// A row of TFT tournament `tournament` starting at `at_ms`.
    fn tft_row(id: i64, tournament: &str, at_ms: i64, date_only: bool) -> NormalizedMatch {
        let mut m = sample(id, Timestamp::from_millisecond(at_ms).unwrap());
        m.sport = Sport::Tft;
        m.league = "TFT".into();
        m.series_name = tournament.into();
        m.date_only = date_only;
        m
    }

    fn tft_reminder(id: i64, endpoint: &str) -> Reminder {
        Reminder {
            sport: "tft".into(),
            endpoint: endpoint.into(),
            ..reminder(id)
        }
    }

    /// An `(endpoint, match_id, sport)` key, as reminders and exclusions are listed.
    fn key(endpoint: &str, id: i64, sport: &str) -> (String, i64, String) {
        (endpoint.into(), id, sport.into())
    }

    fn reminder_keys(conn: &Connection) -> Vec<(String, i64, String)> {
        let mut keys: Vec<_> = all_reminders(conn)
            .unwrap()
            .into_iter()
            .map(|r| (r.endpoint, r.match_id, r.sport))
            .collect();
        keys.sort();
        keys
    }

    fn exclusion_keys(conn: &Connection) -> Vec<(String, i64, String)> {
        let mut keys: Vec<_> = list_exclusions(conn).unwrap().into_iter().collect();
        keys.sort();
        keys
    }

    fn tft_move(old_id: i64, new_id: i64) -> (String, i64, i64) {
        ("tft".into(), old_id, new_id)
    }

    fn moves(conn: &Connection) -> Vec<(String, i64, i64)> {
        let mut stmt = conn
            .prepare("SELECT sport, old_id, new_id FROM match_moves ORDER BY sport, old_id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// Each entry's old id and the start it ages out by.
    fn move_starts(conn: &Connection) -> Vec<(i64, i64)> {
        let mut stmt = conn
            .prepare("SELECT old_id, begin_at_ms FROM match_moves ORDER BY sport, old_id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    const HOUR_MS: i64 = 3_600_000;

    /// Midnight UTC two days after `ms`, so rows placed from it sit on a known
    /// UTC day that is still ahead.
    fn utc_day_after_tomorrow(ms: i64) -> i64 {
        ms - ms.rem_euclid(86_400_000) + 2 * 86_400_000
    }

    /// A TFT row starting `at` hours after the epoch.
    fn timed(id: i64, at: i64) -> TftRow {
        TftRow {
            id,
            begin_at_ms: at * HOUR_MS,
            date_only: false,
        }
    }

    /// A date-only TFT row anchored `at` hours after the epoch.
    fn dated(id: i64, at: i64) -> TftRow {
        TftRow {
            date_only: true,
            ..timed(id, at)
        }
    }

    #[test]
    fn move_targets_gives_a_timed_row_the_closest_timed_row() {
        let d = timed(1, 100);
        let one = |kept: &[TftRow]| move_targets(&[d], kept, 0);
        assert_eq!(one(&[timed(2, 98), timed(3, 101)]), [(1, 3)]);
        assert_eq!(one(&[timed(2, -1), timed(3, 105)]), [(1, 3)]);
        // The closest row has started: the dropped row is matched to it and
        // moves nowhere, rather than onto the next closest.
        assert_eq!(
            move_targets(&[timed(1, 1)], &[timed(2, -1), timed(3, 5)], 0),
            []
        );
        // The window is 13 h either way, exclusive.
        assert_eq!(one(&[timed(2, 113)]), []);
        assert_eq!(one(&[timed(2, 87)]), []);
        // A timed row moves only onto a timed one.
        assert_eq!(one(&[dated(2, 101), timed(3, 106)]), [(1, 3)]);
        assert_eq!(one(&[dated(2, 101)]), []);
        // A tie goes to the earlier row, then the lower id.
        assert_eq!(one(&[timed(3, 102), timed(2, 98)]), [(1, 2)]);
        assert_eq!(one(&[timed(5, 101), timed(4, 101)]), [(1, 4)]);
        // A started row moves nowhere.
        assert_eq!(move_targets(&[timed(1, -1)], &[timed(2, 1)], 0), []);
    }

    #[test]
    fn move_targets_gives_each_kept_row_to_one_dropped_row() {
        // The earlier dropped row takes the row both are closest to.
        assert_eq!(
            move_targets(
                &[timed(2, 101), timed(1, 100)],
                &[timed(10, 101), timed(11, 110)],
                0
            ),
            [(1, 10), (2, 11)]
        );
        // Dropped rows at the same start go in id order.
        assert_eq!(
            move_targets(&[timed(2, 100), timed(1, 100)], &[timed(10, 100)], 0),
            [(1, 10)]
        );
    }

    /// Midnight UTC of a day D, in hours: `D + 12` is a date-only row's anchor.
    const D: i64 = 40 * 24;

    #[test]
    fn move_targets_matches_before_it_looks_at_the_clock() {
        // An EU day at 17:00 UTC, first listed after its noon anchor has passed:
        // its own row still takes it, and the next date, not listed yet, gets
        // nothing.
        assert_eq!(
            move_targets(
                &[dated(1, D + 12), dated(2, D + 36)],
                &[timed(11, D + 17)],
                (D + 14) * HOUR_MS
            ),
            [(1, 11)]
        );
        // APAC: day 1's broadcast, 20:00 UTC the day before its date, has
        // started, so day 1 moves nowhere and the later days keep their own.
        assert_eq!(
            move_targets(
                &[dated(1, D + 12), dated(2, D + 36), dated(3, D + 60)],
                &[timed(11, D - 4), timed(12, D + 20), timed(13, D + 44)],
                D * HOUR_MS
            ),
            [(2, 12), (3, 13)]
        );
    }

    #[test]
    fn move_targets_gives_a_date_only_row_the_earliest_row_on_its_date() {
        // A range row and the AMER evening broadcasts that replace it: Day 1 is
        // 19:00 PT on D, 03:00 UTC the next day.
        assert_eq!(
            move_targets(
                &[dated(1, D + 12)],
                &[timed(2, D + 27), timed(3, D + 51), timed(4, D + 75)],
                0
            ),
            [(1, 2)]
        );
        // Per-day rows replaced by AMER evenings go each to their own day.
        let days = [dated(3, D + 60), dated(1, D + 12), dated(2, D + 36)];
        assert_eq!(
            move_targets(
                &days,
                &[timed(11, D + 27), timed(12, D + 51), timed(13, D + 75)],
                0
            ),
            [(1, 11), (2, 12), (3, 13)]
        );
        // And by NZ mornings, 09:00 NZDT being 20:00 UTC the day before.
        assert_eq!(
            move_targets(
                &days,
                &[timed(11, D - 4), timed(12, D + 20), timed(13, D + 44)],
                0
            ),
            [(1, 11), (2, 12), (3, 13)]
        );
        // The date runs from 25 h before the anchor up to 22 h after.
        assert_eq!(
            move_targets(&[dated(1, D + 12)], &[timed(2, D - 13)], 0),
            [(1, 2)]
        );
        assert_eq!(
            move_targets(&[dated(1, D + 12)], &[timed(2, D + 34)], 0),
            []
        );
        assert_eq!(
            move_targets(&[dated(1, D + 12)], &[timed(2, D + 35)], 0),
            []
        );
        // A date-only row can move onto another.
        assert_eq!(
            move_targets(&[dated(1, D + 12)], &[dated(2, D + 12)], 0),
            [(1, 2)]
        );
    }

    #[test]
    fn replace_tft_tournament_moves_reminders_and_exclusions_to_the_target_row() {
        let mut conn = open(":memory:").unwrap();
        let ms = Timestamp::now().as_millisecond();
        let cutoff = ms - 30 * 24 * HOUR_MS;
        let day0 = utc_day_after_tomorrow(ms);
        let h = |n: i64| n * HOUR_MS;
        upsert_and_prune(
            &mut conn,
            &[
                // Dropped: the day's date-only range row, at noon UTC.
                tft_row(1, "X", day0 + h(12), true),
                // Kept: two broadcast rows on that date; it takes the earlier.
                tft_row(2, "X", day0 + h(14), false),
                tft_row(3, "X", day0 + h(9), false),
            ],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        // Exclusions go in first: `exclude_match` clears that endpoint's
        // reminders on the row.
        exclude_match(&conn, "c", 1, "tft").unwrap();
        // "d" opted out of both rows, so the moved exclusion folds into row 3's.
        exclude_match(&conn, "d", 1, "tft").unwrap();
        exclude_match(&conn, "d", 3, "tft").unwrap();
        // A LoL match that shares the dropped row's id keeps its own.
        exclude_match(&conn, "e", 1, "lol").unwrap();
        add_reminder(&conn, &tft_reminder(1, "a")).unwrap();
        add_reminder(&conn, &tft_reminder(1, "b")).unwrap();
        // "b" already holds the same timer on row 3.
        add_reminder(&conn, &tft_reminder(3, "b")).unwrap();
        add_reminder(&conn, &reminder(1)).unwrap();
        replace_tft_tournament(&conn, "X", &[2, 3], &[2, 3], ms).unwrap();
        assert_eq!(
            reminder_keys(&conn),
            [
                key("a", 3, "tft"),
                key("b", 3, "tft"),
                key("https://push.example/x", 1, "lol"),
            ]
        );
        assert_eq!(
            exclusion_keys(&conn),
            [key("c", 3, "tft"), key("d", 3, "tft"), key("e", 1, "lol")]
        );
        assert_eq!(moves(&conn), [tft_move(1, 3)]);
    }

    #[test]
    fn replace_tft_tournament_drops_a_date_only_rows_reminders_without_a_target() {
        let mut conn = open(":memory:").unwrap();
        let ms = Timestamp::now().as_millisecond();
        let cutoff = ms - 30 * 24 * HOUR_MS;
        let day0 = utc_day_after_tomorrow(ms);
        let h = |n: i64| n * HOUR_MS;
        upsert_and_prune(
            &mut conn,
            &[
                // Dropped: a date-only row whose nearest kept row is a day later,
                // and a row that has started.
                tft_row(1, "X", day0 + h(12), true),
                tft_row(5, "X", ms - h(1), false),
                // Kept: the next day, and a row just after the started one.
                tft_row(2, "X", day0 + h(36), false),
                tft_row(6, "X", ms + h(1), false),
            ],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        exclude_match(&conn, "c", 1, "tft").unwrap();
        exclude_match(&conn, "c", 5, "tft").unwrap();
        add_reminder(&conn, &tft_reminder(1, "a")).unwrap();
        add_reminder(&conn, &tft_reminder(5, "a")).unwrap();
        add_reminder(&conn, &tft_reminder(1, "s")).unwrap();
        mark_reminder_sent(&conn, "s", 1, "tft", 900_000).unwrap();
        replace_tft_tournament(&conn, "X", &[2, 6], &[2, 6], ms).unwrap();
        assert_eq!(reminder_keys(&conn), [key("s", 1, "tft")]);
        assert_eq!(exclusion_keys(&conn), []);
        assert_eq!(moves(&conn), []);
    }

    #[test]
    fn replace_tft_tournament_leaves_a_timed_rows_reminders_without_a_timed_target() {
        let mut conn = open(":memory:").unwrap();
        let ms = Timestamp::now().as_millisecond();
        let cutoff = ms - 30 * 24 * HOUR_MS;
        let h = |n: i64| n * HOUR_MS;
        upsert_and_prune(
            &mut conn,
            &[
                tft_row(1, "X", ms + h(20), false),
                tft_row(2, "X", ms + h(21), true),
            ],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        exclude_match(&conn, "c", 1, "tft").unwrap();
        add_reminder(&conn, &tft_reminder(1, "a")).unwrap();
        replace_tft_tournament(&conn, "X", &[2], &[2], ms).unwrap();
        assert_eq!(reminder_keys(&conn), [key("a", 1, "tft")]);
        assert_eq!(exclusion_keys(&conn), [key("c", 1, "tft")]);
        assert_eq!(moves(&conn), []);
    }

    #[test]
    fn replace_tft_tournament_collapses_chains_and_survives_a_flake() {
        let mut conn = open(":memory:").unwrap();
        let ms = Timestamp::now().as_millisecond();
        let cutoff = ms - 30 * 24 * HOUR_MS;
        let h = |n: i64| n * HOUR_MS;
        let (a, b, c) = (
            tft_row(1, "X", ms + h(50), false),
            tft_row(2, "X", ms + h(51), false),
            tft_row(3, "X", ms + h(52), false),
        );
        // A row is new when it wasn't stored before the poll, as the poller
        // reads it off the snapshot.
        let poll = |conn: &mut Connection, rows: &[NormalizedMatch]| {
            let before: HashSet<i64> = load_all(conn).unwrap().iter().map(|m| m.id).collect();
            upsert_and_prune(conn, rows, ms, cutoff, &[]).unwrap();
            let keep: Vec<i64> = rows.iter().map(|m| m.id).collect();
            let new: Vec<i64> = keep
                .iter()
                .copied()
                .filter(|id| !before.contains(id))
                .collect();
            replace_tft_tournament(conn, &rows[0].series_name, &keep, &new, ms).unwrap();
        };
        poll(&mut conn, std::slice::from_ref(&a));
        exclude_match(&conn, "c", 1, "tft").unwrap();
        add_reminder(&conn, &tft_reminder(1, "a")).unwrap();
        poll(&mut conn, std::slice::from_ref(&b));
        assert_eq!(reminder_keys(&conn), [key("a", 2, "tft")]);
        assert_eq!(exclusion_keys(&conn), [key("c", 2, "tft")]);
        assert_eq!(moves(&conn), [tft_move(1, 2)]);
        poll(&mut conn, std::slice::from_ref(&c));
        assert_eq!(reminder_keys(&conn), [key("a", 3, "tft")]);
        assert_eq!(exclusion_keys(&conn), [key("c", 3, "tft")]);
        assert_eq!(moves(&conn), [tft_move(1, 3), tft_move(2, 3)]);
        assert_eq!(move_starts(&conn), [(1, ms + h(52)), (2, ms + h(52))]);
        // A is back: its own entry goes, and the others now lead to it.
        poll(&mut conn, std::slice::from_ref(&a));
        assert_eq!(reminder_keys(&conn), [key("a", 1, "tft")]);
        assert_eq!(exclusion_keys(&conn), [key("c", 1, "tft")]);
        assert_eq!(moves(&conn), [tft_move(2, 1), tft_move(3, 1)]);
        assert_eq!(move_starts(&conn), [(2, ms + h(50)), (3, ms + h(50))]);

        // One poll loses the broadcast times, so the tournament comes back as a
        // single date-only range row; the next poll has them again.
        let mut conn = open(":memory:").unwrap();
        let day0 = utc_day_after_tomorrow(ms);
        let d1 = tft_row(11, "Y", day0 + h(10), false);
        let d2 = tft_row(12, "Y", day0 + h(34), false);
        let range = tft_row(13, "Y", day0 + h(12), true);
        poll(&mut conn, &[d1.clone(), d2.clone()]);
        exclude_match(&conn, "c", 12, "tft").unwrap();
        add_reminder(&conn, &tft_reminder(11, "a")).unwrap();
        add_reminder(&conn, &tft_reminder(12, "a")).unwrap();
        let held_reminders = [key("a", 11, "tft"), key("a", 12, "tft")];
        let held_exclusions = [key("c", 12, "tft")];
        poll(&mut conn, std::slice::from_ref(&range));
        assert_eq!(reminder_keys(&conn), held_reminders);
        assert_eq!(exclusion_keys(&conn), held_exclusions);
        assert_eq!(moves(&conn), []);
        poll(&mut conn, &[d1, d2]);
        assert_eq!(reminder_keys(&conn), held_reminders);
        assert_eq!(exclusion_keys(&conn), held_exclusions);
        // The range row's own entry, for a browser that starred it during the flake.
        assert_eq!(moves(&conn), [tft_move(13, 11)]);
    }

    #[test]
    fn replace_tft_tournament_moves_a_reminder_armed_on_a_moved_id_later() {
        let mut conn = open(":memory:").unwrap();
        let ms = Timestamp::now().as_millisecond();
        let cutoff = ms - 30 * 24 * HOUR_MS;
        let h = |n: i64| n * HOUR_MS;
        upsert_and_prune(
            &mut conn,
            &[
                tft_row(1, "X", ms + h(20), false),
                tft_row(2, "X", ms + h(21), false),
            ],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        replace_tft_tournament(&conn, "X", &[2], &[2], ms).unwrap();
        // The push sender arms from the snapshot, which still holds row 1 until
        // the poll swaps it.
        add_reminder(&conn, &tft_reminder(1, "a")).unwrap();
        replace_tft_tournament(&conn, "X", &[2], &[], ms).unwrap();
        assert_eq!(reminder_keys(&conn), [key("a", 2, "tft")]);
        assert_eq!(exclusion_keys(&conn), []);
        assert_eq!(moves(&conn), [tft_move(1, 2)]);
    }

    #[test]
    fn replace_tft_tournament_maps_each_day_to_its_own_new_row() {
        let ms = Timestamp::now().as_millisecond();
        let cutoff = ms - 30 * 24 * HOUR_MS;
        let day0 = utc_day_after_tomorrow(ms);
        let h = |n: i64| n * HOUR_MS;
        let days = [
            tft_row(1, "X", day0 + h(12), true),
            tft_row(2, "X", day0 + h(36), true),
            tft_row(3, "X", day0 + h(60), true),
        ];
        let setup = || {
            let mut conn = open(":memory:").unwrap();
            upsert_and_prune(&mut conn, &days, ms, cutoff, &[]).unwrap();
            for id in [1, 2, 3] {
                add_reminder(&conn, &tft_reminder(id, "a")).unwrap();
            }
            conn
        };
        // Every day comes back from the broadcast feed under a new id, at
        // 17:00 UTC on its date.
        let mut conn = setup();
        upsert_and_prune(
            &mut conn,
            &[
                tft_row(11, "X", day0 + h(17), false),
                tft_row(12, "X", day0 + h(41), false),
                tft_row(13, "X", day0 + h(65), false),
            ],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        replace_tft_tournament(&conn, "X", &[11, 12, 13], &[11, 12, 13], ms).unwrap();
        assert_eq!(
            moves(&conn),
            [tft_move(1, 11), tft_move(2, 12), tft_move(3, 13)]
        );
        assert_eq!(
            reminder_keys(&conn),
            [
                key("a", 11, "tft"),
                key("a", 12, "tft"),
                key("a", 13, "tft")
            ]
        );
        // Day 1 keeps its id: the other days still reach their own new rows.
        let mut conn = setup();
        upsert_and_prune(
            &mut conn,
            &[
                tft_row(1, "X", day0 + h(17), false),
                tft_row(12, "X", day0 + h(41), false),
                tft_row(13, "X", day0 + h(65), false),
            ],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        replace_tft_tournament(&conn, "X", &[1, 12, 13], &[12, 13], ms).unwrap();
        assert_eq!(moves(&conn), [tft_move(2, 12), tft_move(3, 13)]);
        assert_eq!(
            reminder_keys(&conn),
            [key("a", 1, "tft"), key("a", 12, "tft"), key("a", 13, "tft")]
        );
    }

    #[test]
    fn replace_tft_tournament_moves_nothing_onto_a_day_that_kept_its_id() {
        let mut conn = open(":memory:").unwrap();
        let ms = Timestamp::now().as_millisecond();
        let cutoff = ms - 30 * 24 * HOUR_MS;
        let day0 = utc_day_after_tomorrow(ms);
        let h = |n: i64| n * HOUR_MS;
        upsert_and_prune(
            &mut conn,
            &[
                tft_row(1, "X", day0 + h(12), true),
                tft_row(2, "X", day0 + h(36), true),
                tft_row(3, "X", day0 + h(60), true),
            ],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        exclude_match(&conn, "c", 3, "tft").unwrap();
        add_reminder(&conn, &tft_reminder(1, "a")).unwrap();
        add_reminder(&conn, &tft_reminder(2, "b")).unwrap();
        // The broadcast feed lists Day 1 alone, at 17:00 UTC: it keeps its id
        // and is re-timed, so it replaces neither later day.
        upsert_and_prune(
            &mut conn,
            &[tft_row(1, "X", day0 + h(17), false)],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        replace_tft_tournament(&conn, "X", &[1], &[], ms).unwrap();
        assert_eq!(reminder_keys(&conn), [key("a", 1, "tft")]);
        assert_eq!(exclusion_keys(&conn), []);
        assert_eq!(moves(&conn), []);
    }

    #[test]
    fn replace_tft_tournament_drops_a_moved_reminder_on_an_excluded_row() {
        let mut conn = open(":memory:").unwrap();
        let ms = Timestamp::now().as_millisecond();
        let cutoff = ms - 30 * 24 * HOUR_MS;
        let day0 = utc_day_after_tomorrow(ms);
        let h = |n: i64| n * HOUR_MS;
        upsert_and_prune(
            &mut conn,
            &[
                tft_row(13, "Y", day0 + h(12), true),
                tft_row(11, "Y", day0 + h(10), false),
            ],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        exclude_match(&conn, "a", 13, "tft").unwrap();
        add_reminder(&conn, &tft_reminder(11, "b")).unwrap();
        replace_tft_tournament(&conn, "Y", &[11], &[11], ms).unwrap();
        assert_eq!(exclusion_keys(&conn), [key("a", 11, "tft")]);
        // The snapshot still holds row 13 until the poll swaps it, so a push tick
        // expands "a"'s subscription onto it, where no exclusion stands now.
        add_reminder_if_absent(&conn, &tft_reminder(13, "a")).unwrap();
        replace_tft_tournament(&conn, "Y", &[11], &[], ms).unwrap();
        assert_eq!(exclusion_keys(&conn), [key("a", 11, "tft")]);
        assert_eq!(reminder_keys(&conn), [key("b", 11, "tft")]);
    }

    #[test]
    fn match_moves_outlive_their_target_row_until_it_ages_out() {
        let mut conn = open(":memory:").unwrap();
        let ms = Timestamp::now().as_millisecond();
        let cutoff = ms - 30 * 24 * HOUR_MS;
        let h = |n: i64| n * HOUR_MS;
        upsert_and_prune(
            &mut conn,
            &[
                tft_row(1, "X", ms + h(10), false),
                tft_row(2, "X", ms + h(11), false),
                tft_row(3, "Y", ms + h(100), false),
                tft_row(4, "Y", ms + h(101), false),
                tft_row(5, "Y", ms + h(130), false),
                tft_row(6, "Y", ms + h(131), false),
            ],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        replace_tft_tournament(&conn, "X", &[2], &[2], ms).unwrap();
        replace_tft_tournament(&conn, "Y", &[4, 6], &[4, 6], ms).unwrap();
        let all = [tft_move(1, 2), tft_move(3, 4), tft_move(5, 6)];
        assert_eq!(moves(&conn), all);
        // Row 4 drops with no timed row near it and keeps its reminders for when
        // its id comes back, so a browser still starring row 3 must still reach it.
        replace_tft_tournament(&conn, "Y", &[6], &[], ms).unwrap();
        assert_eq!(moves(&conn), all);
        // A cutoff past row 2's start ages out the entry leading to it.
        upsert_and_prune(&mut conn, &[], ms, ms + h(50), &[]).unwrap();
        assert_eq!(moves(&conn), [tft_move(3, 4), tft_move(5, 6)]);
        let asked = [
            ("tft".to_string(), 1),
            ("tft".to_string(), 3),
            ("lol".to_string(), 5),
        ];
        assert_eq!(
            match_moves_for(&conn, &asked).unwrap(),
            [MatchMove {
                sport: "tft".into(),
                old_id: 3,
                new_id: 4,
            }]
        );
    }

    #[test]
    fn league_replace_drops_superseded_rows_but_spares_other_leagues() {
        let mut conn = open(":memory:").unwrap();
        let now = Timestamp::now();
        let cutoff = (now - SignedDuration::from_hours(30 * 24)).as_millisecond();
        let ms = now.as_millisecond();
        let motor = |id: i64, league: &str| {
            let mut m = sample(id, now);
            m.sport = Sport::Motorsport;
            m.league = league.into();
            m
        };

        // First poll: a WRC rally placeholder, plus an F1 row under the same sport.
        upsert_and_prune(
            &mut conn,
            &[motor(100, "WRC"), motor(200, "F1")],
            ms,
            cutoff,
            &[],
        )
        .unwrap();
        assert_eq!(load_all(&conn).unwrap().len(), 2);

        // Next poll: the rally is expanded into stage rows with new ids, so the WRC
        // set no longer contains the placeholder. The league-scoped replace drops it.
        upsert_and_prune(
            &mut conn,
            &[motor(101, "WRC"), motor(102, "WRC"), motor(200, "F1")],
            ms,
            cutoff,
            &[("WRC", vec![101, 102])],
        )
        .unwrap();

        let ids: std::collections::HashSet<i64> =
            load_all(&conn).unwrap().iter().map(|m| m.id).collect();
        // Superseded WRC placeholder (100) gone; its stages and the F1 row (a league
        // not being replaced) survive.
        assert_eq!(ids, std::collections::HashSet::from([101, 102, 200]));
    }

    #[test]
    fn motor_result_ref_round_trips() {
        use crate::types::MotorResultRef;
        let mut conn = open(":memory:").unwrap();
        let now = Timestamp::now();
        let ms = now.as_millisecond();
        let cutoff = (now - SignedDuration::from_hours(30 * 24)).as_millisecond();

        // A WRC stage row (per-stage result) and a rally placeholder (overall
        // classification, empty session id).
        let mut stage = sample(7, now);
        stage.sport = Sport::Motorsport;
        stage.league = "WRC".into();
        stage.motor_result_ref = Some(MotorResultRef {
            series: "WRC".into(),
            event_id: "rally-uuid".into(),
            session_id: "stage-uuid".into(),
        });
        let mut placeholder = sample(8, now);
        placeholder.sport = Sport::Motorsport;
        placeholder.league = "WRC".into();
        placeholder.motor_result_ref = Some(MotorResultRef {
            series: "WRC".into(),
            event_id: "rally2-uuid".into(),
            session_id: String::new(),
        });

        upsert_and_prune(&mut conn, &[stage, placeholder], ms, cutoff, &[]).unwrap();

        let all = load_all(&conn).unwrap();
        let by_id = |id: i64| {
            all.iter()
                .find(|m| m.id == id)
                .unwrap()
                .motor_result_ref
                .clone()
        };
        // The per-stage ref survives the DB round-trip, so a restart renders the
        // stage's results immediately instead of waiting for the next ocb fetch.
        assert_eq!(
            by_id(7),
            Some(MotorResultRef {
                series: "WRC".into(),
                event_id: "rally-uuid".into(),
                session_id: "stage-uuid".into(),
            })
        );
        // The placeholder's empty session id round-trips too (overall result).
        assert_eq!(by_id(8).unwrap().session_id, "");
        // A row with no ref stays None.
        let plain = sample(9, now);
        upsert_and_prune(&mut conn, &[plain], ms, cutoff, &[]).unwrap();
        let all = load_all(&conn).unwrap();
        assert!(
            all.iter()
                .find(|m| m.id == 9)
                .unwrap()
                .motor_result_ref
                .is_none()
        );
    }

    #[test]
    fn date_only_round_trips() {
        let mut conn = open(":memory:").unwrap();
        let now = Timestamp::now();
        let cutoff = (now - SignedDuration::from_hours(30 * 24)).as_millisecond();
        let mut dated = sample(1, now);
        dated.date_only = true;
        let timed = sample(2, now);
        upsert_and_prune(
            &mut conn,
            &[dated, timed],
            now.as_millisecond(),
            cutoff,
            &[],
        )
        .unwrap();
        let all = load_all(&conn).unwrap();
        let flag = |id: i64| all.iter().find(|m| m.id == id).unwrap().date_only;
        assert!(flag(1));
        assert!(!flag(2));
        // A later poll that learns a real time clears the flag.
        let mut learned = sample(1, now);
        learned.date_only = false;
        upsert_and_prune(&mut conn, &[learned], now.as_millisecond(), cutoff, &[]).unwrap();
        let all = load_all(&conn).unwrap();
        assert!(!all.iter().find(|m| m.id == 1).unwrap().date_only);
    }

    #[test]
    fn mark_legacy_date_only_marks_only_noon_tft_rows() {
        let mut conn = open(":memory:").unwrap();
        let now = Timestamp::now();
        let cutoff = (now - SignedDuration::from_hours(30 * 24)).as_millisecond();
        let noon: Timestamp = "2999-05-08T12:00:00Z".parse().unwrap();
        let mut at_noon = sample(1, noon);
        at_noon.sport = Sport::Tft;
        let mut past_noon = sample(2, noon + SignedDuration::from_secs(1));
        past_noon.sport = Sport::Tft;
        let mut lol = sample(3, noon);
        lol.sport = Sport::Lol;
        upsert_and_prune(
            &mut conn,
            &[at_noon, past_noon, lol],
            now.as_millisecond(),
            cutoff,
            &[],
        )
        .unwrap();
        assert_eq!(mark_legacy_date_only(&conn).unwrap(), 1);
        let all = load_all(&conn).unwrap();
        let flag = |id: i64| all.iter().find(|m| m.id == id).unwrap().date_only;
        assert!(flag(1));
        assert!(!flag(2));
        assert!(!flag(3));
    }

    #[test]
    fn purges_rows_under_a_renamed_sport_slug() {
        let conn = open(":memory:").unwrap();
        // Simulate a row left behind under a since-renamed slug ("soccer" was
        // renamed to "football"), alongside a valid one. The legacy row would
        // otherwise load as the default sport and surface on the esports page.
        conn.execute(
            "INSERT INTO matches (id, sport, league, tier, begin_at_ms, status,
                team_a_label, team_b_label) VALUES
                (1, 'soccer', 'World Cup', 'S', 100, 'upcoming', 'Brazil', 'France'),
                (2, 'football', 'World Cup', 'S', 200, 'upcoming', 'Spain', 'Japan')",
            [],
        )
        .unwrap();
        // A direct load skips the unparseable row even before the migration runs.
        assert_eq!(load_all(&conn).unwrap().len(), 1);

        // Re-opening the same DB runs the purge, removing the orphan for good.
        purge_unknown_sports(&conn).unwrap();
        let rows = load_all(&conn).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sport, Sport::Soccer);
        assert_eq!(rows[0].id, 2);
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM matches", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 1, "the legacy 'soccer' row is deleted");
    }

    #[test]
    fn rename_column_migration_preserves_data() {
        // Mirrors the in-place upgrade `open()` applies to DBs written before the
        // game->sport / serie_name->series_name rename. The `unwrap`s assert this
        // SQLite build supports RENAME COLUMN and that the row's data survives.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE matches (id INTEGER NOT NULL, game TEXT NOT NULL,
                serie_name TEXT, PRIMARY KEY (id, game));",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO matches (id, game, serie_name) VALUES (1, 'lol', 'Spring')",
            [],
        )
        .unwrap();
        conn.execute("ALTER TABLE matches RENAME COLUMN game TO sport", [])
            .unwrap();
        conn.execute(
            "ALTER TABLE matches RENAME COLUMN serie_name TO series_name",
            [],
        )
        .unwrap();
        let (sport, series): (String, String) = conn
            .query_row(
                "SELECT sport, series_name FROM matches WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(sport, "lol");
        assert_eq!(series, "Spring");
    }

    fn reminder(match_id: i64) -> Reminder {
        Reminder {
            endpoint: "https://push.example/x".into(),
            p256dh: "p".into(),
            auth: "a".into(),
            match_id,
            lead_ms: 900_000,
            notify_at_ms: 100,
            title: "T1 vs GEN".into(),
            body: "LCK".into(),
            url: "u".into(),
            sport: "lol".into(),
            league: "LCK".into(),
            team_a: "T1".into(),
            team_b: "Gen.G".into(),
            event: "LCK Spring".into(),
            tz: String::new(),
            hour24: false,
            sent: false,
        }
    }

    #[test]
    fn v2_to_v3_migration_keeps_the_tz_and_hour24_columns() {
        // The tz/hour24 columns are added by an ALTER placed *after* the v3 table
        // rebuild — which recreates `reminders` from a fixed column list. This
        // guards that ordering: a pre-v3 DB (has the old `game` + `excluded`
        // columns, no reminders_pk_v3 meta) must still end up with the columns.
        let path = std::env::temp_dir().join("pte_v3_tz_migration_test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            // A post-v2, pre-v3 DB: the `reminders_pk_v2` flag is already set (so
            // open() doesn't drop the table), the table carries the pre-v3
            // `excluded` column, and there's no `reminders_pk_v3` flag yet — so the
            // v3 rebuild runs and must preserve the row.
            conn.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta (key, value) VALUES ('reminders_pk_v2', '1');
                 CREATE TABLE reminders (
                    endpoint TEXT NOT NULL, p256dh TEXT NOT NULL, auth TEXT NOT NULL,
                    match_id INTEGER NOT NULL, sport TEXT NOT NULL DEFAULT '',
                    notify_at_ms INTEGER NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL,
                    url TEXT NOT NULL, excluded INTEGER NOT NULL DEFAULT 0,
                    sent INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (endpoint, match_id, sport)
                 );
                 INSERT INTO reminders
                    (endpoint, p256dh, auth, match_id, sport, notify_at_ms, title, body, url, excluded, sent)
                 VALUES ('https://push/x', 'p', 'a', 7, 'lol', 123, 'T', 'B', 'u', 0, 0);",
            )
            .unwrap();
        }
        let conn = open(path.to_str().unwrap()).unwrap();
        let has_col = |name: &str| -> bool {
            conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('reminders') WHERE name = ?1",
                [name],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
                > 0
        };
        assert!(has_col("tz"), "tz column present after the v2→v3 upgrade");
        assert!(
            has_col("hour24"),
            "hour24 column present after the v2→v3 upgrade"
        );
        // The pre-v3 row survived the rebuild, defaulting to the empty (server) tz
        // and the site's 24-hour clock (not the old 12-hour column default).
        let (mid, tz, hour24): (i64, String, i64) = conn
            .query_row(
                "SELECT match_id, tz, hour24 FROM reminders WHERE match_id = 7",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(mid, 7);
        assert_eq!(tz, "");
        assert_eq!(hour24, 1, "a pre-migration reminder defaults to 24-hour");
        let _ = std::fs::remove_file(&path);
    }

    /// A DB written before scopes carried a sport must keep every subscription
    /// through the PK rebuild, landing on `scope_sport = ''` — "any sport", which
    /// is exactly what those rows matched before. The rebuild must also leave the
    /// new PK in place, so the two games sharing an event name can then diverge.
    #[test]
    fn pre_sport_subscriptions_survive_the_scope_sport_rebuild() {
        let path = std::env::temp_dir().join("pte_scope_sport_migration_test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            // The old shape: no `scope_sport`, PK without it.
            conn.execute_batch(
                "CREATE TABLE subscriptions (
                    endpoint    TEXT    NOT NULL,
                    p256dh      TEXT    NOT NULL,
                    auth        TEXT    NOT NULL,
                    scope_kind  TEXT    NOT NULL,
                    scope_value TEXT    NOT NULL,
                    lead_ms     INTEGER NOT NULL,
                    lead_list   TEXT    NOT NULL DEFAULT '',
                    tz          TEXT    NOT NULL DEFAULT '',
                    hour24      INTEGER NOT NULL DEFAULT 1,
                    PRIMARY KEY (endpoint, scope_kind, scope_value)
                 );
                 INSERT INTO subscriptions
                    (endpoint, p256dh, auth, scope_kind, scope_value, lead_ms, lead_list, tz, hour24)
                 VALUES ('https://push/x', 'p', 'a', 'event', 'Esports World Cup 2026',
                         900000, '900000', 'Europe/Berlin', 1);",
            )
            .unwrap();
        }
        let conn = open(path.to_str().unwrap()).unwrap();

        // The row survived, with its settings, defaulting to "any sport".
        let subs = list_subscriptions(&conn).unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].scope_sport, "");
        assert_eq!(subs[0].scope_value, "Esports World Cup 2026");
        assert_eq!(subs[0].tz, "Europe/Berlin");
        assert_eq!(subs[0].lead_list, vec![900_000]);

        // …and the new PK is live: the same name under two games now coexists
        // with the migrated any-sport row rather than replacing it.
        for sport in ["cs2", "lol"] {
            add_subscription(
                &conn,
                &Subscription {
                    endpoint: "https://push/x".into(),
                    p256dh: "p".into(),
                    auth: "a".into(),
                    scope_kind: "event".into(),
                    scope_sport: sport.into(),
                    scope_value: "Esports World Cup 2026".into(),
                    lead_ms: 900_000,
                    lead_list: vec![900_000],
                    tz: String::new(),
                    hour24: true,
                },
            )
            .unwrap();
        }
        assert_eq!(list_subscriptions(&conn).unwrap().len(), 3);

        // Re-opening is a no-op — the meta flag and the column guard both hold.
        drop(conn);
        let conn = open(path.to_str().unwrap()).unwrap();
        assert_eq!(list_subscriptions(&conn).unwrap().len(), 3);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_reminder_left_on_the_12h_default_is_normalized_to_24h() {
        // A DB that already carries the hour24 column at the old 0 (12h) default,
        // with a row stuck there (armed before the column, or under the old
        // default). Opening it must normalize that row to the site's 24h default.
        let path = std::env::temp_dir().join("pte_hour24_normalize_test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta (key, value) VALUES
                    ('reminders_pk_v2', '1'), ('reminders_pk_v3', '1');
                 CREATE TABLE reminders (
                    endpoint TEXT NOT NULL, p256dh TEXT NOT NULL, auth TEXT NOT NULL,
                    match_id INTEGER NOT NULL, lead_ms INTEGER NOT NULL DEFAULT 900000,
                    notify_at_ms INTEGER NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL,
                    url TEXT NOT NULL, sport TEXT NOT NULL DEFAULT '',
                    league TEXT NOT NULL DEFAULT '', team_a TEXT NOT NULL DEFAULT '',
                    team_b TEXT NOT NULL DEFAULT '', event TEXT NOT NULL DEFAULT '',
                    tz TEXT NOT NULL DEFAULT '', hour24 INTEGER NOT NULL DEFAULT 0,
                    sent INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (endpoint, match_id, sport, lead_ms)
                 );
                 INSERT INTO reminders
                    (endpoint, p256dh, auth, match_id, notify_at_ms, title, body, url, sport)
                 VALUES ('e', 'p', 'a', 7, 100, 't', 'b', 'u', 'lol');",
            )
            .unwrap();
        }
        let conn = open(path.to_str().unwrap()).unwrap();
        let hour24: i64 = conn
            .query_row("SELECT hour24 FROM reminders WHERE match_id = 7", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(hour24, 1, "an old 12-hour row is normalized to 24-hour");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn armed_reminders_are_repointed_from_outbound_links_to_our_match_page() {
        // Reminders armed before the click-target change carry an outbound source
        // link (Liquipedia, formula1.com, …) as their url, so tapping them left the
        // site. Opening the DB must repoint those at our own match page, leave
        // already-migrated paths alone, and skip pre-sport-column rows rather than
        // build a `/match//9`.
        let path = std::env::temp_dir().join("pte_reminder_url_migration_test.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let conn = open(path.to_str().unwrap()).unwrap();
            let mut legacy = reminder(7);
            legacy.url = "https://liquipedia.net/leagueoflegends/LCK".into();
            add_reminder(&conn, &legacy).unwrap();

            let mut already = reminder(8);
            already.url = "/match/lol/8".into();
            add_reminder(&conn, &already).unwrap();

            // A row from before `reminders.sport` existed: no slug to build a path
            // from, so it must be left as-is.
            let mut sportless = reminder(9);
            sportless.sport = String::new();
            sportless.url = "https://www.formula1.com/".into();
            add_reminder(&conn, &sportless).unwrap();
        }

        // Re-open: the migration runs.
        let conn = open(path.to_str().unwrap()).unwrap();
        let url_of = |match_id: i64| -> String {
            conn.query_row(
                "SELECT url FROM reminders WHERE match_id = ?1",
                [match_id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(url_of(7), "/match/lol/7", "outbound link repointed");
        assert_eq!(url_of(8), "/match/lol/8", "an existing path is untouched");
        assert_eq!(
            url_of(9),
            "https://www.formula1.com/",
            "a sportless row is skipped, not turned into `/match//9`"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn all_reminders_round_trips_zone_clock_and_sent_flag() {
        let conn = open(":memory:").unwrap();
        let mut r = reminder(5);
        r.tz = "America/New_York".into();
        r.hour24 = true;
        add_reminder(&conn, &r).unwrap();

        let all = all_reminders(&conn).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].tz, "America/New_York");
        assert!(all[0].hour24);
        assert!(!all[0].sent, "freshly armed → unsent");

        // A delivered reminder stays in the set, now flagged sent — so the reconcile
        // can still announce a cancellation after every timer has fired.
        mark_reminder_sent(&conn, &r.endpoint, r.match_id, &r.sport, r.lead_ms).unwrap();
        let all = all_reminders(&conn).unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].sent, "delivered → sent");
    }

    #[test]
    fn update_reminder_schedule_moves_notify_and_body_but_only_when_unsent() {
        let conn = open(":memory:").unwrap();
        let r = reminder(6);
        add_reminder(&conn, &r).unwrap();

        // Reschedule earlier: notify + body move.
        let mut moved = r.clone();
        moved.notify_at_ms = r.notify_at_ms - 1_800_000;
        moved.body = "LCK · 7:40 PM PDT".into();
        update_reminder_schedule(&conn, &moved).unwrap();
        let after = all_reminders(&conn).unwrap();
        assert_eq!(after[0].notify_at_ms, r.notify_at_ms - 1_800_000);
        assert_eq!(after[0].body, "LCK · 7:40 PM PDT");

        // Once sent, a further reschedule must not rewrite the row.
        mark_reminder_sent(&conn, &r.endpoint, r.match_id, &r.sport, r.lead_ms).unwrap();
        let mut again = moved.clone();
        again.notify_at_ms = 42;
        again.body = "should not apply".into();
        update_reminder_schedule(&conn, &again).unwrap();
        let stored: (i64, String) = conn
            .query_row(
                "SELECT notify_at_ms, body FROM reminders WHERE match_id = 6",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            stored.0,
            r.notify_at_ms - 1_800_000,
            "notify unchanged once sent"
        );
        assert_eq!(stored.1, "LCK · 7:40 PM PDT", "body unchanged once sent");
    }

    #[test]
    fn reminders_with_the_same_id_across_games_coexist() {
        let conn = open(":memory:").unwrap();
        // Two different matches that happen to share a numeric id, one per sport.
        let mut a = reminder(42);
        a.sport = "cs2".into();
        let mut b = reminder(42);
        b.sport = "mlb".into();
        add_reminder(&conn, &a).unwrap();
        add_reminder(&conn, &b).unwrap();
        // Both survive — the PK is (endpoint, match_id, sport), not (endpoint, id).
        assert_eq!(due_reminders(&conn, 1000).unwrap().len(), 2);
        // Removing one sport leaves the other.
        remove_reminder(&conn, &a.endpoint, 42, "cs2").unwrap();
        let due = due_reminders(&conn, 1000).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].match_id, 42);
    }

    #[test]
    fn exclusion_blocks_a_covered_match_until_re_armed() {
        let conn = open(":memory:").unwrap();
        let r = reminder(1);
        // A subscription expansion arms it → it's due.
        add_reminder_if_absent(&conn, &r).unwrap();
        assert_eq!(due_reminders(&conn, 1000).unwrap().len(), 1);

        // Opt this one match out → the opt-out drops its row, and the expansion
        // loop is expected to skip it (see `list_exclusions`), so it stays gone.
        exclude_match(&conn, &r.endpoint, r.match_id, &r.sport).unwrap();
        assert_eq!(due_reminders(&conn, 1000).unwrap().len(), 0);
        assert!(list_exclusions(&conn).unwrap().contains(&(
            r.endpoint.clone(),
            r.match_id,
            r.sport.clone()
        )));

        // Re-include it (explicit arm) → opt-out cleared and it's due again.
        add_reminder(&conn, &r).unwrap();
        assert_eq!(due_reminders(&conn, 1000).unwrap().len(), 1);
        assert!(list_exclusions(&conn).unwrap().is_empty());
    }

    #[test]
    fn set_match_reminders_replaces_the_timer_set() {
        let conn = open(":memory:").unwrap();
        // Which lead offsets are stored for a match (asserts the row set itself —
        // these timers fire a day/hour apart, so they're never simultaneously due).
        let stored_leads = |conn: &Connection, match_id: i64| -> Vec<i64> {
            conn.prepare("SELECT lead_ms FROM reminders WHERE match_id=?1 ORDER BY lead_ms")
                .unwrap()
                .query_map([match_id], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        // Three timers for one match (1d / 1h / 15m before its start).
        let begin = 100_000_000_000_i64;
        let mut rs = Vec::new();
        for &lead in &[86_400_000_i64, 3_600_000, 900_000] {
            let mut r = reminder(7);
            r.lead_ms = lead;
            r.notify_at_ms = begin - lead;
            rs.push(r);
        }
        let ep = "https://push.example/x";
        let replace = |reminders| {
            set_match_reminders(&conn, ep, 7, "lol", 0, |_| {
                Ok(MatchReminderSet {
                    reminders,
                    ..MatchReminderSet::default()
                })
            })
            .unwrap();
        };
        replace(rs.clone());
        assert_eq!(stored_leads(&conn, 7), vec![900_000, 3_600_000, 86_400_000]);

        // Re-set with a smaller set → the dropped timers' unsent rows are removed.
        replace(rs[..1].to_vec());
        assert_eq!(stored_leads(&conn, 7), vec![86_400_000]);

        // No timer still ahead: the unsent rows go and a sent one stays.
        replace(rs);
        mark_reminder_sent(&conn, ep, 7, "lol", 3_600_000).unwrap();
        replace(Vec::new());
        assert_eq!(stored_leads(&conn, 7), vec![3_600_000]);
    }

    #[test]
    fn set_match_reminders_keeps_due_and_armed_leads() {
        let conn = open(":memory:").unwrap();
        let ep = "https://push.example/x";
        let begin = 10_000_000_i64;
        let make = |lead_ms: i64, body: &str| {
            let mut r = reminder(7);
            r.endpoint = ep.into();
            r.sport = "lol".into();
            r.lead_ms = lead_ms;
            r.notify_at_ms = begin - lead_ms;
            r.body = body.into();
            r
        };
        for lead in [30 * 60_000, 15 * 60_000, 10 * 60_000, 5 * 60_000] {
            add_reminder(&conn, &make(lead, "initial")).unwrap();
        }

        // At begin - 890_000, 15m is due while 10m and 5m are still ahead.
        let now = begin - 890_000;
        set_match_reminders(&conn, ep, 7, "lol", now, |_| {
            Ok(MatchReminderSet {
                reminders: vec![make(5 * 60_000, "updated")],
                keep_due_leads: vec![15 * 60_000, 5 * 60_000],
                keep_armed_leads: vec![10 * 60_000],
            })
        })
        .unwrap();

        let rows: Vec<(i64, String)> = conn
            .prepare("SELECT lead_ms, body FROM reminders WHERE match_id=7 ORDER BY lead_ms")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (5 * 60_000, "updated".into()),
                (10 * 60_000, "initial".into()),
                (15 * 60_000, "initial".into()),
            ]
        );

        // `keep_armed_leads` alone (empty `keep_due_leads`) preserves armed rows.
        set_match_reminders(&conn, ep, 7, "lol", now, |_| {
            Ok(MatchReminderSet {
                reminders: Vec::new(),
                keep_due_leads: Vec::new(),
                keep_armed_leads: vec![10 * 60_000],
            })
        })
        .unwrap();
        let remaining: Vec<i64> = conn
            .prepare("SELECT lead_ms FROM reminders WHERE match_id=7 ORDER BY lead_ms")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(remaining, vec![10 * 60_000]);
    }

    #[test]
    fn mark_one_timer_sent_leaves_the_others_due() {
        let conn = open(":memory:").unwrap();
        let mut a = reminder(9);
        a.lead_ms = 3_600_000;
        let mut b = reminder(9);
        b.lead_ms = 900_000;
        add_reminder(&conn, &a).unwrap();
        add_reminder(&conn, &b).unwrap();
        assert_eq!(due_reminders(&conn, 1000).unwrap().len(), 2);
        // Marking the 1h timer sent must not silence the 15m timer for the match.
        mark_reminder_sent(&conn, &a.endpoint, a.match_id, &a.sport, a.lead_ms).unwrap();
        let due = due_reminders(&conn, 1000).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].lead_ms, 900_000);
    }

    #[test]
    fn timers_fire_each_at_its_own_time() {
        let conn = open(":memory:").unwrap();
        let begin = 10_000_000_000_i64;
        let day = 86_400_000_i64;
        let hour = 3_600_000_i64;
        let min = 60_000_i64;
        // One match, three timers: 1 day / 1 hour / 15 min before the start.
        for &lead in &[day, hour, 15 * min] {
            let mut r = reminder(7);
            r.lead_ms = lead;
            r.notify_at_ms = begin - lead;
            add_reminder(&conn, &r).unwrap();
        }
        // Simulate one push-sender tick at `now`: deliver everything due, marking
        // each delivered row sent, and report which lead offsets fired.
        let tick = |now: i64| -> Vec<i64> {
            let due = due_reminders(&conn, now).unwrap();
            let mut leads: Vec<i64> = due.iter().map(|r| r.lead_ms).collect();
            for r in &due {
                mark_reminder_sent(&conn, &r.endpoint, r.match_id, &r.sport, r.lead_ms).unwrap();
            }
            leads.sort_unstable();
            leads
        };
        // Each timer fires at its own moment, in order, and none before its time.
        assert_eq!(
            tick(begin - 2 * day),
            Vec::<i64>::new(),
            "nothing two days out"
        );
        assert_eq!(tick(begin - day), vec![day], "the 1-day timer");
        assert_eq!(tick(begin - hour), vec![hour], "then the 1-hour timer");
        assert_eq!(
            tick(begin - 15 * min),
            vec![15 * min],
            "then the 15-min timer"
        );
        // Each fired exactly once — no timer re-delivers at the start.
        assert_eq!(tick(begin), Vec::<i64>::new(), "no timer re-fires");
    }

    #[test]
    fn behind_reminder_after_start_is_suppressed() {
        let conn = open(":memory:").unwrap();
        // A 15-min-lead reminder for a match starting at t = 1_000_000.
        let mut r = reminder(1);
        r.lead_ms = 900_000;
        r.notify_at_ms = 1_000_000 - r.lead_ms;
        add_reminder(&conn, &r).unwrap();
        let begin_at = r.notify_at_ms + r.lead_ms; // 1_000_000

        // Delivered on time (just past the notify instant): due.
        assert_eq!(due_reminders(&conn, r.notify_at_ms).unwrap().len(), 1);
        // A little late but the match hasn't started yet: still due.
        assert_eq!(due_reminders(&conn, begin_at - 1).unwrap().len(), 1);
        // Just past the start, inside the grace (covers a brief restart): due.
        assert_eq!(due_reminders(&conn, begin_at + 60_000).unwrap().len(), 1);
        // Well past the start — the server was down across the whole window, so
        // a "starts soon" ping is pointless now: suppressed.
        assert_eq!(
            due_reminders(&conn, begin_at + DELIVER_GRACE_MS + 1)
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn far_future_reminder_behind_schedule_still_fires() {
        let conn = open(":memory:").unwrap();
        // A 1-week-lead reminder whose notify time slipped a minute into the past
        // (the server restarted just after it came due). The match is still ~a
        // week out, so the reminder is still useful and must fire.
        let now = 5_000_000_000_i64;
        let mut r = reminder(2);
        r.lead_ms = WEEK_MS;
        r.notify_at_ms = now - 60_000;
        add_reminder(&conn, &r).unwrap();
        assert_eq!(due_reminders(&conn, now).unwrap().len(), 1);
    }

    #[test]
    fn long_lead_reminder_far_behind_schedule_is_dropped() {
        let conn = open(":memory:").unwrap();
        // A 1-week-lead reminder the server missed by three hours (it was off that
        // long). The match is still days away, so the begin_at grace wouldn't catch
        // it — but it's well past its notify time, so the staleness cap drops it
        // rather than firing a "race in a week" ping three hours late.
        let now = 5_000_000_000_i64;
        let mut r = reminder(3);
        r.lead_ms = WEEK_MS;
        r.notify_at_ms = now - 3 * 60 * 60 * 1000; // 3h late, > MAX_LATE_MS
        add_reminder(&conn, &r).unwrap();
        assert_eq!(due_reminders(&conn, now).unwrap().len(), 0);
        // …but the same timer only a few minutes late still fires (brief restart).
        let mut fresh = reminder(4);
        fresh.lead_ms = WEEK_MS;
        fresh.notify_at_ms = now - 5 * 60 * 1000;
        add_reminder(&conn, &fresh).unwrap();
        assert_eq!(
            due_reminders(&conn, now)
                .unwrap()
                .iter()
                .filter(|r| r.match_id == 4)
                .count(),
            1
        );
    }

    #[test]
    fn prune_keeps_upcoming_reminders_but_drops_started_ones() {
        let conn = open(":memory:").unwrap();
        let now = 10_000_000_000_i64;
        let day_ms = 24 * 60 * 60 * 1000;
        // A long-lead reminder that already fired (sent) but whose match is still
        // a week away. Pruning it would let expansion re-arm and double-fire it.
        let mut upcoming = reminder(1);
        upcoming.lead_ms = WEEK_MS;
        upcoming.notify_at_ms = now - 1000;
        add_reminder(&conn, &upcoming).unwrap();
        mark_reminder_sent(
            &conn,
            &upcoming.endpoint,
            upcoming.match_id,
            &upcoming.sport,
            upcoming.lead_ms,
        )
        .unwrap();
        // A reminder whose match started two days ago — safe to reap.
        let mut started = reminder(2);
        started.lead_ms = 0;
        started.notify_at_ms = now - 2 * day_ms;
        add_reminder(&conn, &started).unwrap();

        // Prune everything whose match started more than a day ago.
        prune_reminders(&conn, now - day_ms).unwrap();

        let ids: Vec<i64> = conn
            .prepare("SELECT match_id FROM reminders ORDER BY match_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(ids, vec![1], "the upcoming match's reminder is retained");
    }

    #[test]
    fn delete_by_event_scope_removes_only_that_event() {
        let conn = open(":memory:").unwrap();
        let mut a = reminder(1);
        a.event = "F1 Austrian Grand Prix".into();
        let mut b = reminder(2);
        b.event = "F1 British Grand Prix".into();
        add_reminder(&conn, &a).unwrap();
        add_reminder(&conn, &b).unwrap();
        assert_eq!(due_reminders(&conn, 1000).unwrap().len(), 2);

        // Unsubscribing from one GP drops only its reminders.
        delete_unsent_reminders_by_scope(
            &conn,
            "https://push.example/x",
            "event",
            "",
            "F1 Austrian Grand Prix",
        )
        .unwrap();
        let due = due_reminders(&conn, 1000).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].match_id, 2);
    }

    /// Every scope kind must survive `add_subscription`, which runs
    /// `prune_scope_leads` through `scope_where` — each branch now binds ?3, so a
    /// mismatched parameter count would fail at runtime, not compile time.
    #[test]
    fn every_scope_kind_round_trips_through_add_and_remove() {
        let conn = open(":memory:").unwrap();
        let cases = [
            ("sport", "", "cs2"),
            ("league", "cs2", "IEM"),
            ("team", "cs2", "Team Vitality"),
            ("event", "cs2", "IEM Cologne Major 2026"),
        ];
        for (kind, sport, value) in cases {
            add_subscription(
                &conn,
                &Subscription {
                    endpoint: "https://push.example/x".into(),
                    p256dh: "p".into(),
                    auth: "a".into(),
                    scope_kind: kind.into(),
                    scope_sport: sport.into(),
                    scope_value: value.into(),
                    lead_ms: 900_000,
                    lead_list: vec![900_000],
                    tz: String::new(),
                    hour24: true,
                },
            )
            .unwrap_or_else(|e| panic!("add {kind}: {e}"));
            delete_unsent_reminders_by_scope(&conn, "https://push.example/x", kind, sport, value)
                .unwrap_or_else(|e| panic!("delete {kind}: {e}"));
        }
        assert_eq!(list_subscriptions(&conn).unwrap().len(), 4);
        for (kind, sport, value) in cases {
            remove_subscription(&conn, "https://push.example/x", kind, sport, value)
                .unwrap_or_else(|e| panic!("remove {kind}: {e}"));
        }
        assert!(list_subscriptions(&conn).unwrap().is_empty());
    }

    #[test]
    fn subscription_round_trips_tz_and_leads() {
        let conn = open(":memory:").unwrap();
        add_subscription(
            &conn,
            &Subscription {
                endpoint: "https://push.example/x".into(),
                p256dh: "p".into(),
                auth: "a".into(),
                scope_kind: "league".into(),
                scope_sport: String::new(),
                scope_value: "LCK".into(),
                lead_ms: 900_000,
                lead_list: vec![900_000, 3_600_000],
                tz: "America/New_York".into(),
                hour24: true,
            },
        )
        .unwrap();
        let subs = list_subscriptions(&conn).unwrap();
        assert_eq!(subs.len(), 1);
        // The subscriber's tz + 12h/24h pref persist, so expansion bakes bodies in
        // their zone and chosen clock format.
        assert_eq!(subs[0].tz, "America/New_York");
        assert!(subs[0].hour24);
        assert_eq!(subs[0].lead_list, vec![900_000, 3_600_000]);
    }

    /// Two games can run an event under one name — CS2 and LoL both play an
    /// "Esports World Cup 2026" — so the sport is part of a scope's identity.
    /// Subscribing to one must neither overwrite nor arm the other.
    #[test]
    fn scopes_that_differ_only_by_sport_are_separate_subscriptions() {
        let conn = open(":memory:").unwrap();
        let ewc = |sport: &str, lead: i64| Subscription {
            endpoint: "https://push.example/x".into(),
            p256dh: "p".into(),
            auth: "a".into(),
            scope_kind: "event".into(),
            scope_sport: sport.into(),
            scope_value: "Esports World Cup 2026".into(),
            lead_ms: lead,
            lead_list: vec![lead],
            tz: String::new(),
            hour24: true,
        };
        add_subscription(&conn, &ewc("cs2", 900_000)).unwrap();
        add_subscription(&conn, &ewc("lol", 3_600_000)).unwrap();

        let mut subs = list_subscriptions(&conn).unwrap();
        subs.sort_by(|a, b| a.scope_sport.cmp(&b.scope_sport));
        assert_eq!(subs.len(), 2, "one sport's sub overwrote the other's");
        assert_eq!(subs[0].scope_sport, "cs2");
        assert_eq!(subs[0].lead_list, vec![900_000]);
        assert_eq!(subs[1].scope_sport, "lol");
        assert_eq!(subs[1].lead_list, vec![3_600_000]);

        // Unsubscribing from the CS2 edition leaves the LoL one armed.
        remove_subscription(
            &conn,
            "https://push.example/x",
            "event",
            "cs2",
            "Esports World Cup 2026",
        )
        .unwrap();
        let left = list_subscriptions(&conn).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].scope_sport, "lol");
    }

    #[test]
    fn migrate_endpoint_moves_rows_to_the_new_subscription() {
        let conn = open(":memory:").unwrap();
        // A reminder + a subscription under the old endpoint.
        add_reminder(&conn, &reminder(1)).unwrap();
        add_subscription(
            &conn,
            &Subscription {
                endpoint: "https://push.example/x".into(),
                p256dh: "old-p".into(),
                auth: "old-a".into(),
                scope_kind: "league".into(),
                scope_sport: String::new(),
                scope_value: "LCK".into(),
                lead_ms: 900_000,
                lead_list: vec![900_000],
                tz: "America/New_York".into(),
                hour24: false,
            },
        )
        .unwrap();

        let new = crate::types::PushSub {
            endpoint: "https://push.example/NEW".into(),
            p256dh: "new-p".into(),
            auth: "new-a".into(),
        };
        migrate_endpoint(&conn, "https://push.example/x", &new).unwrap();

        // Nothing left under the old endpoint…
        let old_count: i64 = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM reminders WHERE endpoint=?1)
                      + (SELECT COUNT(*) FROM subscriptions WHERE endpoint=?1)",
                params!["https://push.example/x"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_count, 0);
        // …and the rows now live under the new endpoint with its fresh keys.
        let subs = list_subscriptions(&conn).unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].endpoint, "https://push.example/NEW");
        assert_eq!(subs[0].p256dh, "new-p");
        assert_eq!(subs[0].tz, "America/New_York"); // preserved across the move
        let due = due_reminders(&conn, 1000).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].endpoint, "https://push.example/NEW");
        assert_eq!(due[0].p256dh, "new-p");
    }

    #[test]
    fn clear_endpoint_removes_subs_and_reminders() {
        let conn = open(":memory:").unwrap();
        add_reminder(&conn, &reminder(1)).unwrap();
        add_subscription(
            &conn,
            &Subscription {
                endpoint: "https://push.example/x".into(),
                p256dh: "p".into(),
                auth: "a".into(),
                scope_kind: "team".into(),
                scope_sport: String::new(),
                scope_value: "T1".into(),
                lead_ms: 0,
                lead_list: vec![0],
                tz: String::new(),
                hour24: false,
            },
        )
        .unwrap();
        clear_endpoint(&conn, "https://push.example/x").unwrap();
        assert_eq!(due_reminders(&conn, 1000).unwrap().len(), 0);
        assert_eq!(list_subscriptions(&conn).unwrap().len(), 0);
    }

    #[test]
    fn clear_endpoint_preserves_sent_and_other_endpoints() {
        let conn = open(":memory:").unwrap();
        let ep = "https://push.example/x";
        let sub = |endpoint: &str| Subscription {
            endpoint: endpoint.into(),
            p256dh: "p".into(),
            auth: "a".into(),
            scope_kind: "sport".into(),
            scope_sport: String::new(),
            scope_value: "tft".into(),
            lead_ms: 0,
            lead_list: vec![0],
            tz: String::new(),
            hour24: false,
        };
        add_subscription(&conn, &sub(ep)).unwrap();
        add_subscription(&conn, &sub("other")).unwrap();
        exclude_match(&conn, ep, 5, "tft").unwrap();
        exclude_match(&conn, "other", 5, "tft").unwrap();
        add_reminder(&conn, &tft_reminder(1, ep)).unwrap();
        add_reminder(&conn, &tft_reminder(2, ep)).unwrap();
        add_reminder(&conn, &reminder(1)).unwrap();
        add_reminder(&conn, &tft_reminder(3, ep)).unwrap();
        mark_reminder_sent(&conn, ep, 3, "tft", 900_000).unwrap();
        add_reminder(&conn, &tft_reminder(2, "other")).unwrap();
        clear_endpoint(&conn, ep).unwrap();
        assert_eq!(
            reminder_keys(&conn),
            [key(ep, 3, "tft"), key("other", 2, "tft")]
        );
        assert_eq!(exclusion_keys(&conn), [key("other", 5, "tft")]);
        let subs: Vec<String> = list_subscriptions(&conn)
            .unwrap()
            .into_iter()
            .map(|s| s.endpoint)
            .collect();
        assert_eq!(subs, ["other"]);
    }

    #[test]
    fn replace_notifications_store_reconciles_scopes_keys_and_sent_latch() {
        let r = reminder(1);
        assert!(reminder_matches_scope(&r, "sport", "", "lol"));
        assert!(!reminder_matches_scope(&r, "sport", "", "cs2"));
        assert!(reminder_matches_scope(&r, "league", "lol", "LCK"));
        assert!(!reminder_matches_scope(&r, "league", "cs2", "LCK"));
        assert!(reminder_matches_scope(&r, "team", "lol", "T1"));
        assert!(reminder_matches_scope(&r, "team", "", "Gen.G"));
        assert!(reminder_matches_scope(&r, "event", "lol", "LCK Spring"));
        assert!(!reminder_matches_scope(&r, "bogus", "lol", "LCK"));

        let conn = open(":memory:").unwrap();
        let ep = "https://push.example/x";
        add_reminder(&conn, &reminder(1)).unwrap();
        add_reminder(&conn, &reminder(2)).unwrap();
        add_reminder(&conn, &reminder(3)).unwrap();
        mark_reminder_sent(&conn, ep, 3, "lol", 900_000).unwrap();
        add_reminder(&conn, &tft_reminder(9, "other")).unwrap();

        let sub = crate::types::PushSub {
            endpoint: ep.into(),
            p256dh: "fresh-p".into(),
            auth: "fresh-a".into(),
        };
        let kept_sub = Subscription {
            endpoint: ep.into(),
            p256dh: sub.p256dh.clone(),
            auth: sub.auth.clone(),
            scope_kind: "team".into(),
            scope_sport: "lol".into(),
            scope_value: "Gen.G".into(),
            lead_ms: 900_000,
            lead_list: vec![900_000],
            tz: "UTC".into(),
            hour24: true,
        };
        let mut try_overwrite_sent = reminder(3);
        try_overwrite_sent.p256dh = "fresh-p".into();
        try_overwrite_sent.auth = "fresh-a".into();
        try_overwrite_sent.body = "rewritten".into();

        replace_endpoint(
            &conn,
            &EndpointReplacement {
                sub: &sub,
                subs: &[kept_sub],
                stars: &[],
                excludes: &[(2, "lol".into())],
                armable: &[try_overwrite_sent],
            },
        )
        .unwrap();

        let rows = all_reminders(&conn).unwrap();
        let r1 = rows
            .iter()
            .find(|row| row.endpoint == ep && row.match_id == 1)
            .unwrap();
        assert_eq!(r1.p256dh, "fresh-p");
        assert_eq!(r1.auth, "fresh-a");
        assert!(!r1.sent);
        assert!(
            !rows
                .iter()
                .any(|row| row.endpoint == ep && row.match_id == 2)
        );
        let r3 = rows
            .iter()
            .find(|row| row.endpoint == ep && row.match_id == 3)
            .unwrap();
        assert!(r3.sent);
        assert_eq!(r3.body, "LCK");
        assert!(
            rows.iter()
                .any(|row| row.endpoint == "other" && row.match_id == 9)
        );
        assert_eq!(exclusion_keys(&conn), [key(ep, 2, "lol")]);
        assert_eq!(list_endpoint_subscriptions(&conn, ep).unwrap().len(), 1);
    }

    #[test]
    fn meta_get_set_roundtrip() {
        let conn = open(":memory:").unwrap();
        assert_eq!(get_meta(&conn, "backfill_cursor_ms"), None);
        set_meta(&conn, "backfill_cursor_ms", "1700000000000").unwrap();
        assert_eq!(
            get_meta(&conn, "backfill_cursor_ms").as_deref(),
            Some("1700000000000")
        );
        // Upsert overwrites in place.
        set_meta(&conn, "backfill_cursor_ms", "1690000000000").unwrap();
        assert_eq!(
            get_meta(&conn, "backfill_cursor_ms").as_deref(),
            Some("1690000000000")
        );
    }

    #[test]
    fn event_links_roundtrip_and_upsert() {
        let conn = open(":memory:").unwrap();
        set_event_link(&conn, "lol|MSI|2026", Some("https://liquipedia.net/x"), 100).unwrap();
        set_event_link(&conn, "cs2|XSE|2026", None, 200).unwrap();
        let mut rows = load_event_links(&conn).unwrap();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], ("cs2|XSE|2026".to_string(), None, 200));
        assert_eq!(
            rows[1],
            (
                "lol|MSI|2026".to_string(),
                Some("https://liquipedia.net/x".to_string()),
                100
            )
        );
        // Upsert updates in place (no duplicate).
        set_event_link(&conn, "cs2|XSE|2026", Some("https://liquipedia.net/y"), 300).unwrap();
        assert_eq!(load_event_links(&conn).unwrap().len(), 2);
    }

    #[test]
    fn result_cache_roundtrips_and_upserts() {
        let conn = open(":memory:").unwrap();
        cache_put(&conn, "motor_result", "WRC|a|b", "[1,2,3]", 1000).unwrap();
        let got = cache_get(&conn, "motor_result", "WRC|a|b")
            .unwrap()
            .unwrap();
        assert_eq!(got.value, "[1,2,3]");
        assert_eq!(got.fetched_at_ms, 1000);
        // Upsert replaces value + timestamp on the same (ns, key).
        cache_put(&conn, "motor_result", "WRC|a|b", "[9]", 2000).unwrap();
        let got = cache_get(&conn, "motor_result", "WRC|a|b")
            .unwrap()
            .unwrap();
        assert_eq!(got.value, "[9]");
        assert_eq!(got.fetched_at_ms, 2000);
        // Absent key → None.
        assert!(
            cache_get(&conn, "motor_result", "missing")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn prune_result_cache_drops_only_stale_rows_in_its_namespace() {
        let conn = open(":memory:").unwrap();
        cache_put(&conn, "box_score", "mlb:1", "{}", 100).unwrap(); // stale
        cache_put(&conn, "box_score", "mlb:2", "{}", 10_000).unwrap(); // fresh
        cache_put(&conn, "soccer_standings", "x", "[]", 100).unwrap(); // other ns, stale
        let deleted = prune_result_cache(&conn, "box_score", 5_000).unwrap();
        assert_eq!(deleted, 1, "only the one stale box_score row is pruned");
        assert!(
            cache_get(&conn, "box_score", "mlb:1").unwrap().is_none(),
            "stale row gone"
        );
        assert!(
            cache_get(&conn, "box_score", "mlb:2").unwrap().is_some(),
            "fresh row kept"
        );
        assert!(
            cache_get(&conn, "soccer_standings", "x").unwrap().is_some(),
            "a different namespace is untouched"
        );
    }

    #[test]
    fn result_cache_get_ns_returns_namespace_rows_in_key_order() {
        let conn = open(":memory:").unwrap();
        cache_put(&conn, "soccer_standings", "World Cup", "[]", 1).unwrap();
        cache_put(&conn, "soccer_standings", "Premier League", "[]", 2).unwrap();
        cache_put(&conn, "mlb_standings", "", "[]", 3).unwrap();
        let rows = cache_get_ns(&conn, "soccer_standings").unwrap();
        let keys: Vec<&str> = rows.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["Premier League", "World Cup"]); // ordered by key
    }
}
