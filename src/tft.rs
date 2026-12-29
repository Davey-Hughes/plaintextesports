//! The Teamfight Tactics domain model: a broadcast session and its conversion to
//! a [`NormalizedMatch`] (server-only).
//!
//! Source-agnostic on purpose — `competetft` is the only TFT source and produces
//! the [`ParsedSession`] values that land here. TFT is lobby-based, so a "match"
//! is one broadcast session (a tournament day/stage) rendered as a single-entity
//! [`NormalizedMatch`]: the session label is the one competitor label, and there
//! is no opponent.

use crate::feed::{NormalizedMatch, NormalizedTeam, date_only_status};
use crate::types::{MatchStatus, Sport, StreamView};
use jiff::{SignedDuration, Timestamp};

const LEGACY_ID_BASE: i64 = 40_000_000_000;
const SESSION_ID_BASE: i64 = 1 << 52;

/// How long after its start a session still reads as "live" when the feed gives
/// no end time. TFT tournament days run long; a few hours is a safe window for a
/// schedule site (we favor a correct schedule over live-score precision).
pub(crate) const LIVE_WINDOW: SignedDuration = SignedDuration::from_hours(3);

/// One broadcast session of a TFT tournament.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSession {
    /// Tournament edition, e.g. "Tactician's Crown 2026".
    pub tournament: String,
    /// The session/day label, e.g. "Day 1 - Swiss", "Grand Finals".
    pub session_label: String,
    pub begin_at: Timestamp,
    /// Absolute URL of the tournament's page (source-link attribution).
    pub tournament_url: String,
    /// Official broadcast streams, ready to enrich with live viewers like a
    /// CS2/LoL match.
    pub streams: Vec<StreamView>,
    /// Explicit match status override. `None` ⇒ derive from the clock via
    /// `status_at`, or `date_only_status` for a date-only row. Set for
    /// tournament-level (tier-3) rows, whose `begin_at` is the range *start* — the
    /// clock would wrongly finish a still-running multi-day event, so the scraped
    /// tournament status is used.
    pub status: Option<MatchStatus>,
    /// Browser-safe ID keyed by the source tournament and stage IDs, or by just
    /// the tournament for a range placeholder.
    pub id: i64,
    /// ID the previous label-based derivation would have given this row.
    pub legacy_id: i64,
    /// Nominal noon UTC for a stage with an unambiguous calendar day in the overview.
    pub(crate) nominal_start: Option<Timestamp>,
    /// True when `begin_at` is only a date's nominal 12:00 UTC, not a broadcast
    /// time. A reminder on a row with a real time must not be moved onto a row
    /// whose start is a guess, so the two have to be told apart once stored.
    pub date_only: bool,
}

/// The rows and legacy identities derived from one tournament's current source data.
pub(crate) struct TournamentPoll {
    pub url: String,
    pub sessions: Vec<SessionPoll>,
    /// Old keys the source could have published, including non-movable rows.
    pub legacy_claims: Vec<i64>,
    pub range_id: i64,
    pub legacy_range_id: Option<i64>,
}

pub(crate) struct SessionPoll {
    pub id: i64,
    pub legacy: Option<LegacySession>,
    pub alternate_legacy: Option<LegacySession>,
    pub nominal_start: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LegacySession {
    pub id: i64,
    pub stage_qualified: bool,
    /// A bare alias for a qualified broadcast tab only identifies a date-only row.
    pub requires_date_only: bool,
}

pub(crate) fn is_stage_id(id: i64) -> bool {
    id >= SESSION_ID_BASE && id % 2 == 1
}

fn hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Reproduce a pre-upgrade ID exactly, for migration only.
#[allow(clippy::cast_possible_wrap)]
pub(crate) fn legacy_session_id(tournament: &str, label_key: &str) -> i64 {
    LEGACY_ID_BASE + (hash(&format!("{tournament}\u{1f}{label_key}")) % 1_000_000_000) as i64
}

/// The low bit distinguishes a stage from a range. The result is disjoint
/// from legacy IDs and exact in JavaScript numbers.
#[allow(clippy::cast_possible_wrap)]
pub(crate) fn session_id(tournament_id: &str, stage_id: Option<&str>) -> i64 {
    let key = stage_id.map_or_else(
        || hash(tournament_id),
        |stage| hash(&format!("{tournament_id}\u{1f}{stage}")),
    );
    SESSION_ID_BASE + ((key & ((1 << 51) - 1)) << 1) as i64 + i64::from(stage_id.is_some())
}

/// Derive display status from the clock: upcoming until start, live for
/// `LIVE_WINDOW` after, finished thereafter.
pub(crate) fn status_at(begin_at: Timestamp, now: Timestamp) -> MatchStatus {
    if now < begin_at {
        MatchStatus::Upcoming
    } else if now - begin_at <= LIVE_WINDOW {
        MatchStatus::Live
    } else {
        MatchStatus::Finished
    }
}

/// Map a parsed session to the source-agnostic row. Single-entity: `team_a`
/// carries the session label; `team_b` is empty.
#[must_use]
pub fn session_to_match(s: &ParsedSession, now: Timestamp) -> NormalizedMatch {
    let entity = NormalizedTeam {
        label: s.session_label.clone(),
        name: s.session_label.clone(),
        abbrev: String::new(),
        score: None,
    };
    let empty = NormalizedTeam {
        label: String::new(),
        name: String::new(),
        abbrev: String::new(),
        score: None,
    };
    let mut m = NormalizedMatch::team_sport(
        s.id,
        Sport::Tft,
        "TFT",
        s.begin_at,
        s.status.unwrap_or_else(|| {
            if s.date_only {
                date_only_status(s.begin_at, now)
            } else {
                status_at(s.begin_at, now)
            }
        }),
        entity,
        empty,
    );
    m.series_name.clone_from(&s.tournament);
    // The tournament's CompeteTFT page — the "view this" source link for this row.
    if !s.tournament_url.is_empty() {
        m.league_url = Some(s.tournament_url.clone());
    }
    m.streams.clone_from(&s.streams);
    m.date_only = s.date_only;
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> Timestamp {
        s.parse::<Timestamp>().unwrap()
    }

    #[test]
    fn session_maps_to_single_entity_upcoming_match() {
        let now = at("2026-07-10T00:00:00Z");
        let s = ParsedSession {
            tournament: "Tactician's Crown 2026".into(),
            session_label: "Day 1 - Swiss".into(),
            begin_at: at("2026-07-10T12:30:00Z"),
            tournament_url: "https://competetft.com/tournament/116323184504995859".into(),
            streams: Vec::new(),
            status: None,
            id: 1,
            legacy_id: 2,
            nominal_start: None,
            date_only: false,
        };
        let m = session_to_match(&s, now);
        assert_eq!(m.sport, Sport::Tft);
        assert_eq!(m.league, "TFT");
        assert_eq!(m.series_name, "Tactician's Crown 2026");
        assert_eq!(m.team_a.label, "Day 1 - Swiss");
        assert!(m.team_b.label.is_empty(), "single-entity: no opponent");
        assert_eq!(m.status, MatchStatus::Upcoming);
        // Carries the tournament page as its source link.
        assert_eq!(m.league_url.as_deref(), Some(s.tournament_url.as_str()));
    }

    #[test]
    fn session_to_match_carries_date_only() {
        let s = |date_only| ParsedSession {
            tournament: "T".into(),
            session_label: "S".into(),
            begin_at: at("2026-07-10T12:00:00Z"),
            tournament_url: String::new(),
            streams: Vec::new(),
            status: None,
            id: 1,
            legacy_id: 2,
            nominal_start: None,
            date_only,
        };
        let now = at("2026-07-10T00:00:00Z");
        assert!(session_to_match(&s(true), now).date_only);
        assert!(!session_to_match(&s(false), now).date_only);
    }

    #[test]
    fn status_tracks_the_clock_with_a_live_window() {
        let s = |begin: &str| ParsedSession {
            tournament: "T".into(),
            session_label: "S".into(),
            begin_at: at(begin),
            tournament_url: String::new(),
            streams: Vec::new(),
            status: None,
            id: 1,
            legacy_id: 2,
            nominal_start: None,
            date_only: false,
        };
        let now = at("2026-07-10T14:00:00Z");
        // Future -> Upcoming.
        assert_eq!(
            session_to_match(&s("2026-07-10T15:00:00Z"), now).status,
            MatchStatus::Upcoming
        );
        // Started 1h ago, within the 3h live window -> Live.
        assert_eq!(
            session_to_match(&s("2026-07-10T13:00:00Z"), now).status,
            MatchStatus::Live
        );
        // Started 4h ago, past the window -> Finished.
        assert_eq!(
            session_to_match(&s("2026-07-10T10:00:00Z"), now).status,
            MatchStatus::Finished
        );
    }

    #[test]
    fn a_date_only_session_is_upcoming_until_its_date_is_over() {
        let s = ParsedSession {
            tournament: "T".into(),
            session_label: "S".into(),
            begin_at: at("2026-07-10T12:00:00Z"),
            tournament_url: String::new(),
            streams: Vec::new(),
            status: None,
            id: 1,
            legacy_id: 2,
            nominal_start: None,
            date_only: true,
        };
        let status = |now: &str| session_to_match(&s, at(now)).status;
        assert_eq!(status("2026-07-10T14:00:00Z"), MatchStatus::Upcoming);
        // Still the 10th at UTC−10, then midnight there.
        assert_eq!(status("2026-07-11T09:59:00Z"), MatchStatus::Upcoming);
        assert_eq!(status("2026-07-11T10:00:00Z"), MatchStatus::Finished);
    }

    #[test]
    fn explicit_status_overrides_the_clock() {
        // Tier-3 rows carry the scraped tournament status: begin_at is the range
        // start, so the clock would wrongly finish a still-running multi-day event.
        let s = ParsedSession {
            tournament: "Tactician's Crown 2026".into(),
            session_label: "Main Event".into(),
            begin_at: at("2026-07-10T00:00:00Z"),
            tournament_url: String::new(),
            streams: Vec::new(),
            status: Some(MatchStatus::Live),
            id: 1,
            legacy_id: 2,
            nominal_start: None,
            date_only: false,
        };
        let long_after = at("2026-07-12T00:00:00Z");
        assert_eq!(session_to_match(&s, long_after).status, MatchStatus::Live);
    }
}
