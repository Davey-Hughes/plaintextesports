//! The normalized, source-agnostic match model (server-only).
//!
//! Every feed — PandaScore (esports), ESPN, the MLB/NHL stats APIs, F1, and the
//! WRC/MotoGP motorsport sources — deserializes its own wire format and produces
//! a [`NormalizedMatch`]; the store and cache consume only this shape, never a
//! source's raw types. Uses `jiff`, so it lives here rather than in the
//! WASM-safe [`crate::types`] module.

use crate::http::DynError;
use crate::types::{MatchStatus, Sport, StreamView};
use jiff::civil::{Date, Time};
use jiff::tz::{TimeZone, TimeZoneDatabase};
use jiff::{SignedDuration, Timestamp};

/// 12:00:00, for anchoring a date-only value to the middle of its day so the
/// calendar date survives a shift into any viewer's timezone.
///
/// A const rather than `Time::new(12, 0, 0, 0).unwrap()` at each use: the
/// argument check happens during const evaluation, so an invalid time is a
/// compile error instead of a panic the callers have to document.
pub const NOON: Time = Time::constant(12, 0, 0, 0);

/// The IANA zone `name`, from the system tzdata if it has it, else from the copy
/// compiled in by `tzdb-bundle-always`. jiff settles on one database at startup
/// and prefers any non-empty system directory, so without the second lookup a
/// trimmed /usr/share/zoneinfo would hide every zone it leaves out.
#[must_use]
pub fn zone(name: &str) -> Option<TimeZone> {
    TimeZone::get(name)
        .or_else(|_| TimeZoneDatabase::bundled().get(name))
        .ok()
}

/// The UTC calendar date of `ts`. The sources and the poller count days in
/// UTC; a viewer's day goes through their own timezone instead.
#[must_use]
pub fn utc_date(ts: Timestamp) -> Date {
    TimeZone::UTC.to_datetime(ts).date()
}

/// Collapse duplicate game entries sharing a source `id` (such as MLB's
/// postponed-and-rescheduled or suspended-and-resumed pairs, or a mid-poll NHL
/// reschedule across week blocks). A non-canceled entry beats a canceled one;
/// when both are canceled or both are active, the later entry wins.
#[must_use]
pub fn dedup_by_id<T>(
    items: impl IntoIterator<Item = T>,
    id_of: impl Fn(&T) -> i64,
    is_canceled: impl Fn(&T) -> bool,
) -> Vec<T> {
    let iter = items.into_iter();
    let (lo, _) = iter.size_hint();
    let mut pos: std::collections::HashMap<i64, (usize, bool)> =
        std::collections::HashMap::with_capacity(lo);
    let mut out: Vec<T> = Vec::with_capacity(lo);
    for item in iter {
        let id = id_of(&item);
        let canceled = is_canceled(&item);
        if let Some((idx, prev_canceled)) = pos.get_mut(&id) {
            if *prev_canceled || !canceled {
                out[*idx] = item;
                *prev_canceled = canceled;
            }
        } else {
            pos.insert(id, (out.len(), canceled));
            out.push(item);
        }
    }
    out
}

/// Result of fetching one sport's tier-1 matches.
pub type FetchResult = Result<Vec<NormalizedMatch>, DynError>;

/// A match after deserialization, normalization, and tier-1 filtering.
#[derive(Debug, Clone)]
pub struct NormalizedMatch {
    pub id: i64,
    pub sport: Sport,
    pub league: String,
    /// Official league/event site from the API, if any (often absent).
    pub league_url: Option<String>,
    /// The series/edition name within the league (e.g. "Cologne Major"); empty
    /// when absent or the league already names the event. Persisted.
    pub series_name: String,
    pub tier: String,
    pub begin_at: Timestamp,
    pub status: MatchStatus,
    pub best_of: Option<i64>,
    pub team_a: NormalizedTeam,
    pub team_b: NormalizedTeam,
    pub stream_url: Option<String>,
    /// PandaScore tournament id (used to fetch standings/brackets). Persisted.
    pub tournament_id: Option<i64>,
    /// PandaScore league/series/tournament slugs, kept so the read-time tier
    /// filter can re-run the full allow/deny/tier decision against the current
    /// config. `None` for non-PandaScore sports (never tier-filtered). Persisted.
    pub league_slug: Option<String>,
    pub series_slug: Option<String>,
    pub tournament_slug: Option<String>,
    /// IANA timezone of the venue, when the source provides it (MLB stadiums).
    /// Lets the UI show the local time at the event; `None` for esports (no
    /// venue tz). Persisted.
    pub venue_tz: Option<String>,
    /// The venue's name (e.g. "loanDepot park", "Albert Park Grand Prix Circuit")
    /// and its city/country (e.g. "Miami, FL", "Melbourne, Australia"), shown on
    /// the match page. Empty for esports (no physical venue). Persisted.
    pub venue_name: String,
    pub venue_location: String,
    /// Each team's vector (SVG) logo URL, when a vector source exists — NHL (the
    /// schedule's `team.logo`) and MLB (mlbstatic, by team id). Empty otherwise
    /// (ESPN/PandaScore expose only raster). Persisted.
    pub team_a_logo: String,
    pub team_b_logo: String,
    /// All broadcasts for the match (from `streams_list`). In-memory only —
    /// repopulated each poll, not persisted, and only used on the detail page.
    pub streams: Vec<StreamView>,
    /// MLB-only: the two teams' MLB-Stats-API ids and this game's series position,
    /// used by the detail page to fetch the whole series between the two teams.
    /// `None` for esports (and unpersisted — repopulated each poll). See
    /// [`crate::types::MlbSeriesRef`].
    pub mlb_series: Option<crate::types::MlbSeriesRef>,
    /// Motorsport-only (WRC/MotoGP): how the detail page fetches this row's
    /// classification (rally overall / stage times / MotoGP session order).
    /// `None` for everything else (and unpersisted — repopulated each poll, like
    /// `mlb_series`). See [`crate::types::MotorResultRef`].
    pub motor_result_ref: Option<crate::types::MotorResultRef>,
    /// Persisted motorsport cutoff, when known. For timed sessions, this ends
    /// the live window. For date-only WRC, WEC and MotoGP rows, this ends the
    /// round's calendar window and distinguishes refreshed rows from legacy rows.
    pub motor_live_until: Option<Timestamp>,
    /// Traditional sports: where a live game is ("Q2 4:08", "P1 INT", "Bot 4th"),
    /// set by the live fast lane. In-memory only, like `streams` — empty after a
    /// reload until the next live poll re-applies it. Empty unless live.
    pub live_detail: String,
    /// True when `begin_at` is only a date's nominal 12:00 UTC, not a real start:
    /// a TFT day with no broadcast time, or a WRC, WEC or MotoGP event stored
    /// without its session times. The anchor is not shown as a start time, and a
    /// reminder on a row with a real time must not be moved onto a row whose start
    /// is a guess, so the two have to be told apart once stored. Date-only
    /// motorsport rows use their calendar cutoff and reported status; other
    /// date-only rows with no reported status use [`date_only_status`].
    pub date_only: bool,
}

/// How long after a date-only row's noon-UTC anchor its date ends at UTC−10, by
/// when it is over almost everywhere.
pub const DATE_ONLY_ENDS_AFTER: SignedDuration = SignedDuration::from_hours(22);

/// The status the clock gives a date-only row whose source reports none. Play can
/// start at any hour of the date, in a zone the row doesn't carry, so it is never
/// inferred to be live: it is upcoming until the date is over
/// ([`DATE_ONLY_ENDS_AFTER`]), then finished.
#[must_use]
pub fn date_only_status(begin_at: Timestamp, now: Timestamp) -> MatchStatus {
    if now < begin_at + DATE_ONLY_ENDS_AFTER {
        MatchStatus::Upcoming
    } else {
        MatchStatus::Finished
    }
}

/// One game's in-progress state from a live scoreboard poll — what the live
/// fast lane (`cache::spawn_live_poller`) patches onto a schedule row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveUpdate {
    pub sport: Sport,
    pub id: i64,
    pub status: MatchStatus,
    /// The away team — the schedule rows' `team_a`.
    pub score_a: Option<i64>,
    /// The home team — `team_b`.
    pub score_b: Option<i64>,
    /// Where the game is ("Q2 4:08", "P1 INT", "Bot 4th"). Empty unless live.
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct NormalizedTeam {
    /// Short display label (acronym/nickname) shown in compact rows.
    pub label: String,
    /// Full team name — keys the team page + per-team subscription, and titles
    /// the team page. Falls back to the label when the source has no distinct
    /// full name; "TBD" when the opponent isn't decided yet.
    pub name: String,
    /// Official 2-3 letter abbreviation (e.g. "LAD", "MTL") shown where the full
    /// name won't fit. Empty when the source has none — esports labels are already
    /// acronyms, so they leave this empty and keep showing the label.
    pub abbrev: String,
    pub score: Option<i64>,
}

impl NormalizedMatch {
    /// A traditional-sport match with the fields common to every keyless feed
    /// defaulted (tier "S", no best-of/stream/tournament/series, no venue tz). The
    /// feeds (MLB/NHL/NBA/NFL/soccer/F1) build on this and set only the sport-
    /// specific extras they have (`series_name`, `venue_tz`, `streams`,
    /// `mlb_series`) afterward. Single-entity sports (F1) pass an empty `team_b`.
    #[must_use]
    pub fn team_sport(
        id: i64,
        sport: Sport,
        league: impl Into<String>,
        begin_at: Timestamp,
        status: MatchStatus,
        team_a: NormalizedTeam,
        team_b: NormalizedTeam,
    ) -> Self {
        Self {
            id,
            sport,
            league: league.into(),
            league_url: None,
            series_name: String::new(),
            tier: "S".to_string(),
            begin_at,
            status,
            best_of: None,
            team_a,
            team_b,
            stream_url: None,
            tournament_id: None,
            league_slug: None,
            series_slug: None,
            tournament_slug: None,
            venue_tz: None,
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_finds_iana_names_and_rejects_others() {
        let name = |s: &str| zone(s).and_then(|tz| tz.iana_name().map(str::to_string));
        assert_eq!(
            name("America/Los_Angeles").as_deref(),
            Some("America/Los_Angeles")
        );
        assert_eq!(name("Pacific/Chatham").as_deref(), Some("Pacific/Chatham"));
        assert!(zone("Not/AZone").is_none());
        assert!(zone("").is_none());
    }

    #[test]
    fn team_sport_constructor_defaults_the_common_fields() {
        let t = |label: &str| NormalizedTeam {
            label: label.into(),
            name: label.into(),
            score: Some(3),
            abbrev: String::new(),
        };
        let when = "2026-06-24T18:00:00Z".parse::<Timestamp>().unwrap();
        let m = NormalizedMatch::team_sport(
            7,
            Sport::Nhl,
            "NHL",
            when,
            MatchStatus::Finished,
            t("Bruins"),
            t("Canadiens"),
        );
        assert_eq!(m.id, 7);
        assert_eq!(m.sport, Sport::Nhl);
        assert_eq!(m.league, "NHL");
        assert_eq!(m.tier, "S");
        assert_eq!(m.team_a.label, "Bruins");
        assert_eq!(m.team_b.label, "Canadiens");
        // Everything a keyless team feed doesn't supply is defaulted off.
        assert!(m.league_url.is_none());
        assert!(m.series_name.is_empty(), "{:?}", m.series_name);
        assert!(m.best_of.is_none());
        assert!(m.stream_url.is_none());
        assert!(m.tournament_id.is_none());
        assert!(m.venue_tz.is_none());
        assert!(m.streams.is_empty(), "{:?}", m.streams);
        assert!(m.mlb_series.is_none());
    }

    #[test]
    fn dedup_by_id_prefers_active_and_latest_on_ties() {
        // (id, canceled, tag)
        let items = [
            // Postponed then rescheduled: active wins.
            (1, true, "1-ppd"),
            (1, false, "1-makeup"),
            // Moved earlier ahead of a storm, then a later canceled stub: active
            // stays, even after an earlier canceled entry was replaced by it.
            (2, true, "2-first-ppd"),
            (2, false, "2-active"),
            (2, true, "2-trailing-ppd"),
            // Postponed twice and still postponed: latest canceled wins.
            (3, true, "3-ppd-a"),
            (3, true, "3-ppd-b"),
            // Suspended and resumed (both active/final): latest active wins.
            (4, false, "4-day1"),
            (4, false, "4-day2"),
        ];
        let out = dedup_by_id(items, |x| x.0, |x| x.1);
        let tags: Vec<&str> = out.iter().map(|x| x.2).collect();
        assert_eq!(tags, ["1-makeup", "2-active", "3-ppd-b", "4-day2"]);
    }
}
