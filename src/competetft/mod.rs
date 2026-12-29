//! The TFT source: Riot's competetft.com (RSC) + the official published Google
//! Sheet (CSV). Produces `crate::tft`'s session model, plus
//! streamer/broadcast/lobby extras. Server-only.

pub mod rsc;
pub mod sheet;

use crate::feed::{NOON, utc_date};
use crate::tft::{
    LegacySession, ParsedSession, SessionPoll, TournamentPoll, legacy_session_id, session_id,
};
use crate::types::{TftBroadcast, TftDayPanel, TftLobbyRound, TftPlacement, TftStreamer};
use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use std::collections::HashMap;

const HOST: &str = "https://competetft.com";

/// The competetft overview URL for a tournament (used as the schedule rows'
/// source link).
fn tournament_url(id: &str) -> String {
    format!("{HOST}/en-US/tournament/{id}/overview")
}

/// The calendar date for a scraped year/month/day, if it exists.
fn ymd(year: i32, month: u32, day: u32) -> Option<Date> {
    Date::new(
        year.try_into().ok()?,
        month.try_into().ok()?,
        day.try_into().ok()?,
    )
    .ok()
}

/// Infer the calendar year for a month/day that the overview omits: choose the
/// occurrence nearest to `now` among {year-1, year, year+1}, biased by status —
/// UPCOMING should not resolve to the past, and a non-upcoming (completed/live)
/// event should not resolve to the far future.
#[must_use]
pub fn infer_year(month: u32, day: u32, status: &str, now: Timestamp) -> i32 {
    let upcoming = status.eq_ignore_ascii_case("upcoming");
    let this_year = i32::from(utc_date(now).year());
    let mut best = this_year;
    let mut best_score = i64::MAX;
    for y in [this_year - 1, this_year, this_year + 1] {
        let Some(Ok(dt)) =
            ymd(y, month, day).map(|d| TimeZone::UTC.to_timestamp(d.to_datetime(Time::midnight())))
        else {
            continue;
        };
        let delta = (dt - now).as_hours() / 24;
        let mut score = delta.abs();
        if upcoming && delta < 0 {
            score += 400; // an upcoming event in the past is wrong
        }
        if !upcoming && delta > 200 {
            score += 400; // a completed/live event far in the future is wrong
        }
        if score < best_score {
            best_score = score;
            best = y;
        }
    }
    best
}

/// The tournament's event name, year-qualified. CompeteTFT names tournaments bare
/// ("Tactician's Crown") and every set has one, so without the year they collide
/// across seasons in event URLs and enrichment keys. Reads like the
/// other esports events ("Mid-Season Invitational 2026"). The year comes from the
/// scraped date range (inferred), else the tournament's first broadcast event;
/// with neither, the bare name is used.
#[must_use]
pub fn tournament_event_name(
    t: &rsc::CompeteTournament,
    events: &[rsc::CompeteEvent],
    now: Timestamp,
) -> String {
    let year = t
        .date_range
        .map(|dr| infer_year(dr.start.0, dr.start.1, &t.status, now))
        .or_else(|| {
            events
                .iter()
                .find(|e| e.tournament_id == t.id)
                .map(|e| i32::from(utc_date(e.date).year()))
        });
    match year {
        Some(y) => format!("{} {y}", t.name),
        None => t.name.clone(),
    }
}

/// Everything one tournament contributes to the caches: schedule sessions plus
/// the standings/placements/streamers/broadcasts/lobbies keyed under its event.
pub struct CompeteTournamentData {
    pub tournament: String,
    pub sessions: Vec<ParsedSession>,
    pub placements: Vec<TftPlacement>,
    pub standings: Vec<TftDayPanel>,
    pub streamers: Vec<TftStreamer>,
    pub broadcasts: Vec<TftBroadcast>,
    pub lobbies: Vec<TftLobbyRound>,
    /// The tournament's published Google Sheet (`pubhtml`), refreshed with the rest
    /// each poll. Surfaced as the "see all" link behind the capped stream list —
    /// the sheet carries every co-streamer, we only show a handful.
    pub sheet_url: String,
}

/// The published sheet's public URL for a tournament, or empty when it publishes
/// none. Same `pubhtml` address `fetch_sheet_tabs` reads the tabs from.
#[must_use]
pub fn sheet_url(t: &rsc::CompeteTournament) -> String {
    t.stages
        .iter()
        .find(|s| !s.sheet_key.is_empty())
        .map_or_default(|s| {
            format!(
                "https://docs.google.com/spreadsheets/d/e/{}/pubhtml",
                s.sheet_key
            )
        })
}

/// Human date-range label for a tier-3 row, e.g. "May 2 – 10" or "May 23 – Jun 7".
fn range_display(dr: rsc::DateRange) -> String {
    const MON: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (sm, sd) = dr.start;
    let (em, ed) = dr.end;
    if sm == em && sd == ed {
        format!("{} {sd}", MON[(sm - 1) as usize])
    } else if sm == em {
        format!("{} {sd} \u{2013} {ed}", MON[(sm - 1) as usize])
    } else {
        format!(
            "{} {sd} \u{2013} {} {ed}",
            MON[(sm - 1) as usize],
            MON[(em - 1) as usize]
        )
    }
}

/// Map a scraped CompeteTFT status badge to a match status, or `None` (unknown ⇒
/// fall back to the clock). Used for tier-3 rows whose `begin_at` is a range start.
fn tft_status_override(status: &str) -> Option<crate::types::MatchStatus> {
    use crate::types::MatchStatus;
    let s = status.to_ascii_uppercase();
    if s.contains("COMPLETE") {
        Some(MatchStatus::Finished)
    } else if s.contains("UPCOMING") {
        Some(MatchStatus::Upcoming)
    } else if s.contains("LIVE") || s.contains("PROGRESS") || s.contains("ONGOING") {
        Some(MatchStatus::Live)
    } else {
        None
    }
}

/// Per-day round counts from the lobby breakdown's labels ("Day 1 · Round 3"),
/// ascending by day — e.g. `[(1, 6), (2, 7), (3, 8)]`. This is the only place the
/// sheet says which rounds belong to which day, so it's what lets the combined
/// "Day 1 & 2" leaderboard be split. Empty when no label parses (⇒ don't split).
#[must_use]
pub fn day_round_counts(lobbies: &[crate::types::TftLobbyRound]) -> Vec<(u32, usize)> {
    let mut counts: std::collections::BTreeMap<u32, usize> = std::collections::BTreeMap::new();
    for l in lobbies {
        // "Day 1 · Round 3" → day 1. Take the token after "Day ", before the
        // separator; anything else is not a per-day round label.
        let Some(rest) = l.label.strip_prefix("Day ") else {
            continue;
        };
        let Some(day) = rest
            .split_whitespace()
            .next()
            .and_then(|d| d.parse::<u32>().ok())
        else {
            continue;
        };
        if !rest.contains("Round") {
            continue;
        }
        *counts.entry(day).or_insert(0) += 1;
    }
    counts.into_iter().collect()
}

/// Sum a row's game scores, treating blank/"-" as 0.
fn games_total(games: &[String]) -> i64 {
    games
        .iter()
        .filter_map(|g| g.trim().parse::<i64>().ok())
        .sum()
}

/// A participant's prize from the placement ladder, or empty.
fn prize_of(placements: &[crate::types::TftPlacement], who: &str) -> String {
    placements
        .iter()
        .find(|p| p.participant == who)
        .map_or_default(|p| p.prize.clone())
}

/// Rework the CompeteTFT leaderboard panels for display: split the sheet's
/// combined "Day 1 & 2" panel into per-day panels using the lobby round→day map,
/// and expand "Finals" to the whole field with eliminated players carrying their
/// placement prize and last cumulative score. Returns `panels` untouched when
/// there's no lobby data to split on (never guesses a boundary).
#[must_use]
pub fn split_day_panels(
    panels: Vec<crate::types::TftDayPanel>,
    lobbies: &[crate::types::TftLobbyRound],
    placements: &[crate::types::TftPlacement],
) -> Vec<crate::types::TftDayPanel> {
    use crate::types::{TftDayPanel, TftStandings};

    let counts = day_round_counts(lobbies);
    // The first entry must actually BE day 1 (counts is ascending by day): if a
    // sheet only labelled later days, its round count would silently bound a
    // "Day 1" split that never existed — a guess, which this must never make.
    let Some(&(1, n1)) = counts.first() else {
        return panels; // no day-1 lobby data ⇒ no split
    };
    let Some(combined) = panels.iter().find(|p| p.label == "Day 1 & 2").cloned() else {
        return panels;
    };
    if n1 == 0 || n1 >= combined.standings.game_count {
        return panels; // boundary doesn't apply to this panel
    }

    // Day 1: re-total and re-rank on the Day-1 rounds only.
    let mut d1_rows: Vec<crate::types::TftStandingRow> = combined
        .standings
        .rows
        .iter()
        .map(|r| {
            let games: Vec<String> = r.games.iter().take(n1).cloned().collect();
            let mut row = r.clone();
            row.total = games_total(&games).to_string();
            row.games = games;
            row.status = String::new();
            row.prize = String::new();
            row.eliminated = false;
            row
        })
        .collect();
    d1_rows.sort_by_key(|r| std::cmp::Reverse(r.total.parse::<i64>().unwrap_or(0)));
    for (i, r) in d1_rows.iter_mut().enumerate() {
        r.rank = (i + 1).to_string();
    }
    let day1 = TftDayPanel {
        label: "Day 1".to_string(),
        standings: TftStandings {
            game_count: n1,
            rows: d1_rows,
        },
    };

    // Day 2: the cumulative panel, relabeled; non-advancers greyed with prize.
    let mut day2 = combined.clone();
    day2.label = "Day 2".to_string();
    for r in &mut day2.standings.rows {
        if r.status.trim().is_empty() {
            r.eliminated = true;
            r.prize = prize_of(placements, &r.participant);
        }
    }

    // Finals: the finalists, then everyone else greyed with prize + last total.
    let finals = panels.iter().find(|p| p.label == "Finals").cloned();
    let finals = finals.map(|mut f| {
        let in_finals: std::collections::HashSet<String> = f
            .standings
            .rows
            .iter()
            .map(|r| r.participant.clone())
            .collect();
        let mut extra: Vec<crate::types::TftStandingRow> = combined
            .standings
            .rows
            .iter()
            .filter(|r| !in_finals.contains(&r.participant))
            .map(|r| {
                let mut row = r.clone();
                row.games = Vec::new(); // no finals games for a knocked-out player
                row.status = String::new();
                row.eliminated = true;
                row.prize = prize_of(placements, &r.participant);
                row // `total` stays: the last cumulative score
            })
            .collect();
        extra.sort_by_key(|r| std::cmp::Reverse(r.total.parse::<i64>().unwrap_or(0)));
        f.standings.rows.append(&mut extra);
        f
    });

    let mut out = vec![day1, day2];
    if let Some(f) = finals {
        out.push(f);
    }
    out
}

fn calendar_range(t: &rsc::CompeteTournament, now: Timestamp) -> Option<(Timestamp, i64)> {
    let dr = t.date_range?;
    let year = infer_year(dr.start.0, dr.start.1, &t.status, now);
    let end_year = year + i32::from(dr.end.0 < dr.start.0);
    let start = ymd(year, dr.start.0, dr.start.1)?;
    let end = ymd(end_year, dr.end.0, dr.end.1)?;
    // Nominal noon UTC keeps the calendar day stable for most viewer timezones.
    let noon = TimeZone::UTC.to_timestamp(start.to_datetime(NOON)).ok()?;
    Some((noon, i64::from((end - start).get_days()) + 1))
}

#[allow(clippy::cast_possible_wrap)]
fn clean_stage_days(t: &rsc::CompeteTournament, span: i64) -> bool {
    span >= 1
        && t.stages.len() as i64 == span
        && t.stages
            .iter()
            .map(|s| s.title.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len()
            == t.stages.len()
}

fn stage_names(t: &rsc::CompeteTournament) -> Vec<(&str, &str)> {
    let mut names: Vec<_> = t
        .stages
        .iter()
        .map(|s| (s.stage_id.as_str(), s.title.as_str()))
        .collect();
    for (id, name) in &t.stage_names {
        if !names.iter().any(|(other, _)| other == id) {
            names.push((id, name));
        }
    }
    names
}

fn emea_broadcast_labels<'a>(
    t: &'a rsc::CompeteTournament,
    feed: &[&'a rsc::CompeteEvent],
    names: &[(&str, &str)],
) -> Option<HashMap<&'a str, &'a str>> {
    if t.id != "117507653345276775"
        || feed.len() != 6
        || t.stage_names.len() != 6
        || feed
            .iter()
            .any(|e| e.event_type != "REGIONAL_FINALS" || e.stage_id.trim().is_empty())
    {
        return None;
    }

    let mut stage_ids = std::collections::HashSet::new();
    if t.stage_names.iter().any(|(id, name)| {
        id.trim().is_empty() || name.trim().is_empty() || !stage_ids.insert(id.as_str())
    }) {
        return None;
    }

    // The overview's Stage objects give the order; navigation tabs can omit stages.
    let mut ordered = feed.to_vec();
    ordered.sort_unstable_by_key(|e| e.date);
    let (first_id, first_name) = &t.stage_names[0];
    if first_name != "Play-Ins"
        || first_id != &ordered[0].stage_id
        || ordered
            .windows(2)
            .any(|days| utc_date(days[0].date) == utc_date(days[1].date))
    {
        return None;
    }

    ordered
        .iter()
        .zip(&t.stage_names)
        .map(|(event, (id, label))| {
            let known = names.iter().find(|(name_id, _)| *name_id == event.stage_id);
            match known {
                Some((_, name)) if id != &event.stage_id || name.trim().is_empty() => None,
                _ => Some((event.stage_id.as_str(), label.as_str())),
            }
        })
        .collect()
}

fn legacy_stage_id(tournament: &str, label: &str, stage_id: Option<&str>) -> i64 {
    if let Some(stage) = stage_id {
        legacy_session_id(tournament, &format!("{label}\u{1f}{stage}"))
    } else {
        legacy_session_id(tournament, label)
    }
}

fn label_repeats(names: &[(&str, &str)], name: &str) -> bool {
    names.iter().filter(|(_, other)| *other == name).count() > 1
}

/// Turn a tournament into schedule sessions via the 3-tier date precedence:
/// (1) broadcast feed (real times), (2) clean per-day map when stage count equals
/// the range's day span and stage titles are distinct, (3) one tournament-level
/// row spanning the range. Off-broadcast rows are anchored at 12:00 UTC (nominal;
/// date-granular). Empty when there's neither a feed nor a date range.
#[must_use]
// Both conversions are over `t.stages`: its length, and an enumerate index
// used as a day offset. A tournament has a handful of stages.
#[allow(clippy::cast_possible_wrap)]
pub fn derive_sessions(
    t: &rsc::CompeteTournament,
    events: &[rsc::CompeteEvent],
    now: Timestamp,
) -> Vec<ParsedSession> {
    let name = tournament_event_name(t, events, now);
    let url = tournament_url(&t.id);
    let range = calendar_range(t, now);
    let first_stage_day = range
        .filter(|&(_, span)| clean_stage_days(t, span))
        .map(|(start, _)| start);
    let stage_day =
        |start: Timestamp, index: usize| start + SignedDuration::from_hours(index as i64 * 24);
    let mk = |label: String, begin_at: Timestamp, stage_id, legacy_with_stage| ParsedSession {
        id: session_id(&t.id, stage_id),
        legacy_id: legacy_stage_id(&name, &label, stage_id.filter(|_| legacy_with_stage)),
        tournament: name.clone(),
        session_label: label,
        begin_at,
        tournament_url: url.clone(),
        streams: Vec::new(),
        status: None,
        date_only: false,
        nominal_start: None,
    };

    // Tier 1: broadcast feed — real per-stage dates + times.
    let mut feed: Vec<&rsc::CompeteEvent> =
        events.iter().filter(|e| e.tournament_id == t.id).collect();
    // A stage listed twice is still one day: keep its first broadcast.
    let mut stages_seen = std::collections::HashSet::new();
    feed.retain(|e| stages_seen.insert(e.stage_id.as_str()));
    if !feed.is_empty() {
        // The overview's stage names, tabs first, then `Stage` objects.
        let names = stage_names(t);
        let emea_labels = emea_broadcast_labels(t, &feed, &names);
        return feed
            .iter()
            .map(|e| {
                let joined = names
                    .iter()
                    .find(|(id, _)| *id == e.stage_id)
                    .map(|(_, name)| *name);
                let label = joined.map_or_else(|| e.event_type.replace('_', " "), str::to_string);
                // The old key included the stage ID for repeated and fallback
                // labels. Count repeats over all overview names, as before.
                let repeated = joined.is_none_or(|n| label_repeats(&names, n));
                let mut row = mk(label, e.date, Some(e.stage_id.as_str()), repeated);
                // Legacy migration still needs the original event-type key.
                if joined.is_none()
                    && let Some(label) = emea_labels
                        .as_ref()
                        .and_then(|labels| labels.get(e.stage_id.as_str()))
                {
                    row.session_label = (*label).into();
                }
                row.nominal_start = first_stage_day.and_then(|start| {
                    t.stages
                        .iter()
                        .position(|s| s.stage_id == e.stage_id)
                        .map(|index| stage_day(start, index))
                });
                row
            })
            .collect();
    }

    // Tiers 2/3 need a date range.
    let (Some(dr), Some((start, _))) = (t.date_range, range) else {
        return Vec::new();
    };

    // Tier 2: clean per-day map.
    if let Some(start) = first_stage_day {
        return t
            .stages
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let noon = stage_day(start, i);
                let mut row = mk(s.title.clone(), noon, Some(s.stage_id.as_str()), false);
                row.date_only = true;
                row.nominal_start = Some(noon);
                row
            })
            .collect();
    }

    // Tier 3: one tournament-level row labeled by the range. `begin_at` is the
    // range start, so the clock's fixed live window can't be trusted — carry the
    // scraped tournament status instead.
    let mut row = mk(range_display(dr), start, None, false);
    row.status = tft_status_override(&t.status);
    row.date_only = true;
    vec![row]
}

/// The current overview can identify a legacy whole-tournament placeholder
/// only if its range label cannot also have been used by a stage.
pub(crate) fn tournament_poll(
    t: &rsc::CompeteTournament,
    sessions: &[ParsedSession],
    now: Timestamp,
) -> Option<TournamentPoll> {
    let first = sessions.first()?;
    let range_label = t
        .date_range
        .filter(|dr| (1..=12).contains(&dr.start.0) && (1..=12).contains(&dr.end.0))
        .map(range_display);
    let legacy_range_id = range_label
        .as_ref()
        .map(|label| legacy_session_id(&first.tournament, label));
    let range_conflicts = range_label.as_ref().is_some_and(|label| {
        t.stages.iter().any(|s| s.title == *label)
            || t.stage_names.iter().any(|(_, name)| name == label)
    });
    let range_id = session_id(&t.id, None);
    let names = stage_names(t);
    // Tier 2 used bare tab titles even when a non-tab Stage repeated a title.
    let date_only_tabs = calendar_range(t, now)
        .filter(|&(_, span)| clean_stage_days(t, span))
        .into_iter()
        .flat_map(|_| &t.stages);
    // A partial broadcast poll can omit a stage the overview still names.
    let legacy_claims = sessions
        .iter()
        .map(|s| s.legacy_id)
        .chain(legacy_range_id)
        .chain(names.iter().map(|&(id, label)| {
            legacy_stage_id(
                &first.tournament,
                label,
                label_repeats(&names, label).then_some(id),
            )
        }))
        .chain(date_only_tabs.map(|tab| legacy_stage_id(&first.tournament, &tab.title, None)))
        .collect();
    Some(TournamentPoll {
        range_id,
        url: first.tournament_url.clone(),
        legacy_claims,
        sessions: sessions
            .iter()
            .map(|s| {
                let bare_id = legacy_stage_id(&s.tournament, &s.session_label, None);
                let stage_qualified = s.legacy_id != bare_id;
                // A bare date label might be an older range whose dates changed.
                // A stage-qualified legacy key cannot be mistaken for that range.
                let bare_conflicts = rsc::parse_date_range(&s.session_label)
                    .is_some_and(|dates| range_display(dates) == s.session_label);
                let ambiguous = if s.id == range_id {
                    range_conflicts
                } else {
                    !stage_qualified && bare_conflicts
                };
                let legacy = LegacySession {
                    id: s.legacy_id,
                    stage_qualified,
                    requires_date_only: false,
                };
                // A clean tab could have been published both as a bare date and
                // as a qualified broadcast. The bare key still needs date evidence.
                let alternate_legacy = if s.date_only && label_repeats(&names, &s.session_label) {
                    t.stages
                        .iter()
                        .find(|tab| session_id(&t.id, Some(&tab.stage_id)) == s.id)
                        .map(|tab| LegacySession {
                            id: legacy_stage_id(
                                &s.tournament,
                                &s.session_label,
                                Some(&tab.stage_id),
                            ),
                            stage_qualified: true,
                            requires_date_only: false,
                        })
                } else if stage_qualified && s.nominal_start.is_some() && !bare_conflicts {
                    Some(LegacySession {
                        id: bare_id,
                        stage_qualified: false,
                        requires_date_only: true,
                    })
                } else {
                    None
                };
                SessionPoll {
                    id: s.id,
                    legacy: (!ambiguous).then_some(legacy),
                    alternate_legacy,
                    nominal_start: s.nominal_start,
                }
            })
            .collect(),
        legacy_range_id: legacy_range_id.filter(|_| !range_conflicts),
    })
}

/// Assemble a tournament's data from its parsed overview, the schedule events,
/// and its sheet tabs (`(gid, csv_text)`). Pure — no network — so it is unit
/// tested directly against fixtures. Each tab is routed to its parser by header
/// classification; each broadcast day becomes a `ParsedSession` whose `begin_at`
/// is the feed's precise time (joined by `stage_id`).
/// A sheet tab's name as a standings tab label: "Week 1 - Leaderboard" reads as
/// "Week 1" once it is sitting in a row of leaderboards, where the suffix is the
/// one thing every tab has in common. Falls back to the name unchanged.
fn leaderboard_label(tab_name: &str) -> String {
    let n = tab_name.trim();
    let base = n
        .rsplit_once('-')
        .filter(|(_, tail)| tail.trim().eq_ignore_ascii_case("leaderboard"))
        .map_or(n, |(head, _)| head.trim());
    if base.is_empty() {
        n.to_string()
    } else {
        base.to_string()
    }
}

#[must_use]
pub fn assemble(
    t: &rsc::CompeteTournament,
    events: &[rsc::CompeteEvent],
    tabs: &[(Option<String>, String)],
    now: Timestamp,
) -> CompeteTournamentData {
    use sheet::{
        TabKind, classify_tab, parse_broadcasts, parse_leaderboard, parse_lobbies, parse_streamers,
        read_csv,
    };

    let mut placements = Vec::new();
    let mut standings = Vec::new();
    let mut streamers = Vec::new();
    let mut broadcasts = Vec::new();
    let mut lobbies = Vec::new();

    // Leaderboards are collected first and labelled after the loop: the label
    // depends on how many of them there turn out to be, and an empty tab produces
    // no panel, so it cannot be decided from the tab list alone. (Stargazer Cup
    // publishes a populated leaderboard beside an empty one — counting tabs
    // renamed its single panel and cost it its day split.)
    let mut leaderboards: Vec<(Option<&String>, bool, crate::types::TftStandings)> = Vec::new();

    for (tab_name, csv) in tabs {
        let rows = read_csv(csv);
        match classify_tab(&rows) {
            TabKind::Leaderboard { finals } => {
                let lb = parse_leaderboard(&rows, finals);
                if !lb.standings.rows.is_empty() {
                    leaderboards.push((tab_name.as_ref(), finals, lb.standings));
                }
                placements.extend(lb.placements);
            }
            TabKind::Streams => streamers = parse_streamers(&rows),
            TabKind::Lobbies { day3 } => lobbies.extend(parse_lobbies(&rows, day3)),
            TabKind::Info => broadcasts = parse_broadcasts(&rows),
            TabKind::Unknown => {}
        }
    }

    // A sheet with several populated leaderboards (play-ins, week 1, week 2, ...)
    // used to label every one of them "Day 1 & 2", so the event page rendered a row
    // of tabs the reader could not tell apart — four of them on Regional Finals
    // AMER 2026, carrying 16, 40, 32 and 8 players. The sheet knows their names.
    //
    // Only when there is more than one, though. With a single leaderboard the
    // literal "Day 1 & 2" is load-bearing: `split_day_panels` finds the panel to
    // split by that exact string. Keeping the old label on the old shape means this
    // cannot regress the sheets that do split, and a multi-leaderboard sheet never
    // splits anyway — it has no day-1 lobby data, which `split_day_panels` requires
    // first.
    let multi_leaderboard = leaderboards.iter().filter(|(_, finals, _)| !finals).count() > 1;
    for (tab_name, finals, st) in leaderboards {
        let label = match tab_name {
            Some(n) if multi_leaderboard && !finals => leaderboard_label(n),
            _ if finals => "Finals".to_string(),
            _ => "Day 1 & 2".to_string(),
        };
        standings.push(TftDayPanel {
            label,
            standings: st,
        });
    }
    // Day 1 & 2 panel before Finals.
    standings.sort_by_key(|p| p.label == "Finals");

    // Rework for display: per-day panels + a full-field Finals (see
    // `split_day_panels`). Falls back to the sheet's own panels without lobbies.
    let standings = split_day_panels(standings, &lobbies, &placements);

    let sessions = derive_sessions(t, events, now);

    CompeteTournamentData {
        tournament: tournament_event_name(t, events, now),
        sessions,
        placements,
        standings,
        streamers,
        broadcasts,
        lobbies,
        sheet_url: sheet_url(t),
    }
}

/// GET a URL as text with a browser-ish UA and a request timeout. Returns None
/// on any transport/status error (callers treat that as "no data this cycle").
#[cfg(feature = "ssr")]
async fn get(client: &reqwest::Client, url: &str) -> Option<String> {
    client
        .get(url)
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (compatible; plaintextesports/1.0)",
        )
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .text()
        .await
        .ok()
}

/// The schedule page split into what discovery needs: every tournament id the
/// site lists (present year-round) plus the dated broadcast events (the sole
/// source of session times).
#[derive(Default)]
pub struct Schedule {
    pub tournaments: Vec<String>,
    pub events: Vec<rsc::CompeteEvent>,
}

/// Fetch competetft's schedule page once and parse it into the season tournament
/// ids (for discovery) and the dated broadcast events (for session times).
#[cfg(feature = "ssr")]
pub async fn fetch_schedule(client: &reqwest::Client) -> Schedule {
    match get(client, &format!("{HOST}/en-US/schedule")).await {
        // Both parses want the same RSC blob out of the same ~250 KB page, so
        // decode it once rather than once each.
        Some(h) => {
            let blob = rsc::rsc_blob(&h);
            Schedule {
                tournaments: rsc::parse_tournament_ids_blob(&blob),
                events: rsc::parse_schedule_blob(&blob),
            }
        }
        None => Schedule::default(),
    }
}

/// Fetch and parse a tournament's overview page (name, Set, stage→sheet map).
#[cfg(feature = "ssr")]
pub async fn fetch_tournament(
    client: &reqwest::Client,
    id: &str,
) -> Option<rsc::CompeteTournament> {
    let html = get(client, &tournament_url(id)).await?;
    Some(rsc::parse_tournament(id, &html))
}

/// Decode the JS string escapes Google emits inside `items.push({name: "..."})`.
///
/// The names are written as JavaScript source, so `&` arrives as `\x26` and `/`
/// as `\/` — a tab called "Days 1 & 2" reaches us as `Days 1 \x26 2` and would
/// be rendered that way verbatim.
fn unescape_js(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            // `\xNN` and `\uNNNN` — how `&`, `'` and quotes arrive.
            Some(esc @ ('x' | 'u')) => {
                let width = if esc == 'x' { 2 } else { 4 };
                let hex: String = it.by_ref().take(width).collect();
                if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    out.push(ch);
                } else {
                    // Not a valid escape: keep it legible rather than dropping it.
                    out.push('\\');
                    out.push_str(&hex);
                }
            }
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            // `\/`, `\\`, `\"`, `\'` — the character escapes itself.
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// Tab display names from a published sheet's `pubhtml`, keyed by gid.
///
/// Google renders the tab strip from a script block of
/// `items.push({name: "Week 1 - Leaderboard", pageUrl: "...gid\x3d599429418..."})`,
/// one per tab — the names are not in the markup itself. Pure so it is tested
/// against a fixture rather than the live sheet.
#[must_use]
pub fn tab_names(html: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for chunk in html.split("items.push({name:").skip(1) {
        let Some(rest) = chunk.split_once('"') else {
            continue;
        };
        let Some((name, tail)) = rest.1.split_once('"') else {
            continue;
        };
        // `pageUrl` follows on the same push; its gid is escaped as `\x3d`.
        let Some(g) = tail.split("gid").nth(1) else {
            continue;
        };
        let gid: String = g
            .trim_start_matches("\\x3d")
            .trim_start_matches('=')
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if !gid.is_empty() && !name.is_empty() {
            out.entry(gid).or_insert_with(|| unescape_js(name));
        }
    }
    out
}

/// Enumerate every tab from a published sheet's `pubhtml` and fetch each as CSV.
/// Returns `(tab_name, csv_text)` pairs — the NAME, not the gid: the gid is an
/// opaque number, while the name is what the sheet's authors called the tab and
/// is the only thing that tells two leaderboards apart (see `assemble`).
#[cfg(feature = "ssr")]
pub async fn fetch_sheet_tabs(
    client: &reqwest::Client,
    key: &str,
) -> Vec<(Option<String>, String)> {
    let pub_url = format!("https://docs.google.com/spreadsheets/d/e/{key}/pubhtml");
    let Some(html) = get(client, &pub_url).await else {
        return vec![];
    };
    let mut gids: Vec<String> = Vec::new();
    for c in html.split("gid=").skip(1) {
        let g: String = c.chars().take_while(char::is_ascii_digit).collect();
        if !g.is_empty() && !gids.contains(&g) {
            gids.push(g);
        }
    }
    let names = tab_names(&html);
    // The tabs are independent of each other (only the pubhtml above had to come
    // first, to supply the gids), so fetch them together rather than paying one
    // round-trip per tab. `join_all` preserves input order, which `assemble` relies
    // on: it assigns last-wins per tab kind.
    futures::future::join_all(gids.into_iter().map(|g| {
        let url = format!(
            "https://docs.google.com/spreadsheets/d/e/{key}/pub?gid={g}&single=true&output=csv"
        );
        let name = names.get(&g).cloned();
        async move { get(client, &url).await.map(|csv| (name, csv)) }
    }))
    .await
    .into_iter()
    .flatten()
    .collect()
}

/// Fetch + assemble a tournament's sheet data from an already-parsed overview.
/// The sheet (pubhtml + a CSV per tab) is the expensive part; the overview is
/// fetched and cached separately by the poller. Returns None if the tournament
/// publishes no sheet or every tab fails, so the caller keeps cached rows.
#[cfg(feature = "ssr")]
pub async fn refresh_from_overview(
    client: &reqwest::Client,
    t: &rsc::CompeteTournament,
    events: &[rsc::CompeteEvent],
    now: Timestamp,
) -> Option<CompeteTournamentData> {
    let key = t
        .stages
        .iter()
        .find_map(|s| (!s.sheet_key.is_empty()).then(|| s.sheet_key.clone()))?;
    let tabs = fetch_sheet_tabs(client, &key).await;
    if tabs.is_empty() {
        return None;
    }
    Some(assemble(t, events, &tabs, now))
}

/// Fetch and assemble one tournament end to end (overview → sheet tabs →
/// assemble). Returns None if the overview or every sheet tab fails to load, so
/// the caller keeps any cached rows untouched.
#[cfg(feature = "ssr")]
pub async fn refresh_competetft_tournament(
    client: &reqwest::Client,
    id: &str,
    events: &[rsc::CompeteEvent],
    now: Timestamp,
) -> Option<CompeteTournamentData> {
    let t = fetch_tournament(client, id).await?;
    refresh_from_overview(client, &t, events, now).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lobby(label: &str) -> crate::types::TftLobbyRound {
        crate::types::TftLobbyRound {
            label: label.into(),
            lobbies: Vec::new(),
        }
    }

    fn row(
        rank: &str,
        who: &str,
        total: &str,
        games: &[&str],
        status: &str,
    ) -> crate::types::TftStandingRow {
        crate::types::TftStandingRow {
            rank: rank.into(),
            participant: who.into(),
            total: total.into(),
            games: games.iter().map(|g| (*g).to_string()).collect(),
            status: status.into(),
            prize: String::new(),
            eliminated: false,
        }
    }
    fn panel(
        label: &str,
        game_count: usize,
        rows: Vec<crate::types::TftStandingRow>,
    ) -> crate::types::TftDayPanel {
        crate::types::TftDayPanel {
            label: label.into(),
            standings: crate::types::TftStandings { game_count, rows },
        }
    }
    fn place(p: &str, who: &str, prize: &str) -> crate::types::TftPlacement {
        crate::types::TftPlacement {
            place: p.into(),
            participant: who.into(),
            prize: prize.into(),
        }
    }
    fn day12_lobbies() -> Vec<crate::types::TftLobbyRound> {
        let mut ls: Vec<crate::types::TftLobbyRound> = (1..=2)
            .map(|r| crate::types::TftLobbyRound {
                label: format!("Day 1 · Round {r}"),
                lobbies: Vec::new(),
            })
            .collect();
        ls.extend((3..=4).map(|r| crate::types::TftLobbyRound {
            label: format!("Day 2 · Round {r}"),
            lobbies: Vec::new(),
        }));
        ls
    }

    #[test]
    fn split_day_panels_splits_day1_by_lobby_rounds_and_retotals() {
        // 4 games; lobbies say Day 1 = first 2 rounds. "B" wins Day 1 alone (9)
        // even though "A" leads cumulatively (12) — so Day 1 must re-rank.
        let combined = panel(
            "Day 1 & 2",
            4,
            vec![
                row("1", "A", "12", &["3", "3", "3", "3"], "→ Day 3"),
                row("2", "B", "10", &["5", "4", "1", ""], ""),
            ],
        );
        let out = split_day_panels(vec![combined], &day12_lobbies(), &[place("2", "B", "$100")]);
        let d1 = out
            .iter()
            .find(|p| p.label == "Day 1")
            .expect("Day 1 panel");
        assert_eq!(d1.standings.game_count, 2);
        // Re-ranked by Day-1-only points: B (9) ahead of A (6).
        let order: Vec<&str> = d1
            .standings
            .rows
            .iter()
            .map(|r| r.participant.as_str())
            .collect();
        assert_eq!(order, ["B", "A"]);
        assert_eq!(d1.standings.rows[0].total, "9");
        assert_eq!(d1.standings.rows[0].games, vec!["5", "4"]);
        // Day 2 keeps the cumulative panel, relabeled.
        let d2 = out
            .iter()
            .find(|p| p.label == "Day 2")
            .expect("Day 2 panel");
        assert_eq!(d2.standings.rows[0].total, "12");
        // B didn't advance → greyed with prize on Day 2.
        let b = d2
            .standings
            .rows
            .iter()
            .find(|r| r.participant == "B")
            .unwrap();
        assert!(b.eliminated);
        assert_eq!(b.prize, "$100");
    }

    #[test]
    fn split_day_panels_keeps_combined_panel_without_lobby_data() {
        let combined = panel(
            "Day 1 & 2",
            4,
            vec![row("1", "A", "12", &["3", "3", "3", "3"], "")],
        );
        let out = split_day_panels(vec![combined.clone()], &[], &[]);
        assert_eq!(out, vec![combined], "no lobby data ⇒ no split, unchanged");
    }

    #[test]
    fn split_day_panels_expands_finals_to_the_full_field() {
        let combined = panel(
            "Day 1 & 2",
            4,
            vec![
                row("1", "A", "12", &["3", "3", "3", "3"], "→ Day 3"),
                row("2", "B", "10", &["5", "4", "1", ""], ""),
            ],
        );
        let finals = panel("Finals", 2, vec![row("1", "A", "9", &["4", "5"], "")]);
        let out = split_day_panels(
            vec![combined, finals],
            &day12_lobbies(),
            &[place("1", "A", "$500"), place("2", "B", "$100")],
        );
        let f = out
            .iter()
            .find(|p| p.label == "Finals")
            .expect("Finals panel");
        // Full field: the finalist first, then the eliminated player greyed.
        assert_eq!(f.standings.rows.len(), 2);
        assert_eq!(f.standings.rows[0].participant, "A");
        assert!(!f.standings.rows[0].eliminated);
        let b = &f.standings.rows[1];
        assert_eq!(b.participant, "B");
        assert!(b.eliminated);
        assert_eq!(b.prize, "$100");
        // Last cumulative score carried over from the combined panel.
        assert_eq!(b.total, "10");
    }

    #[test]
    fn day_round_counts_maps_lobby_labels_to_per_day_counts() {
        // Mirrors the real Tactician's Crown data: Day 1 rounds 1-6, Day 2 rounds
        // 7-13, Day 3 rounds 1-8 (the finals renumber from 1).
        let mut ls: Vec<crate::types::TftLobbyRound> = (1..=6)
            .map(|r| lobby(&format!("Day 1 · Round {r}")))
            .collect();
        ls.extend((7..=13).map(|r| lobby(&format!("Day 2 · Round {r}"))));
        ls.extend((1..=8).map(|r| lobby(&format!("Day 3 · Round {r}"))));
        assert_eq!(day_round_counts(&ls), vec![(1, 6), (2, 7), (3, 8)]);
    }

    #[test]
    fn day_round_counts_is_empty_without_parseable_labels() {
        let counts = day_round_counts(&[]);
        assert!(counts.is_empty(), "{counts:?}");
        let counts = day_round_counts(&[lobby("Lobby A"), lobby("nonsense")]);
        assert!(counts.is_empty(), "{counts:?}");
    }

    fn tourn(
        id: &str,
        name: &str,
        dr: Option<rsc::DateRange>,
        stages: &[&str],
    ) -> rsc::CompeteTournament {
        rsc::CompeteTournament {
            id: id.into(),
            name: name.into(),
            set_label: "Set 18".into(),
            date_range: dr,
            status: "COMPLETED".into(),
            stages: stages
                .iter()
                .enumerate()
                .map(|(i, s)| rsc::CompeteStage {
                    stage_id: format!("{id}-{i}"),
                    title: (*s).into(),
                    sheet_key: String::new(),
                    gid: None,
                })
                .collect(),
            stage_names: Vec::new(),
        }
    }

    #[test]
    fn derive_sessions_tier2_clean_cup_maps_stages_to_consecutive_days() {
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        let t = tourn(
            "1",
            "Stargazer Cup AMER",
            Some(rsc::DateRange {
                start: (5, 8),
                end: (5, 10),
            }),
            &["Day 1", "Day 2", "Finals"],
        );
        let s = derive_sessions(&t, &[], now);
        assert_eq!(s.len(), 3);
        let labels: Vec<&str> = s.iter().map(|x| x.session_label.as_str()).collect();
        assert_eq!(labels, ["Day 1", "Day 2", "Finals"]);
        // Consecutive days May 8, 9, 10 (year inferred 2026).
        let days: Vec<i8> = s.iter().map(|x| utc_date(x.begin_at).day()).collect();
        assert_eq!(days, [8, 9, 10]);
        assert!(s.iter().all(|x| {
            let d = utc_date(x.begin_at);
            d.month() == 5 && d.year() == 2026
        }));
    }

    #[test]
    fn derive_sessions_tier3_falls_back_to_one_row_when_stages_ne_days() {
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        // Trials: 5 stages over a 9-day range → not a clean map.
        let t = tourn(
            "2",
            "Tactician's Trials 1 AMER",
            Some(rsc::DateRange {
                start: (5, 2),
                end: (5, 10),
            }),
            &["Day 1", "Day 2", "Day 3", "Day 4", "Finals"],
        );
        let s = derive_sessions(&t, &[], now);
        assert_eq!(s.len(), 1, "one tournament-level row");
        // en-dash (U+2013), matching range_display.
        assert_eq!(s[0].session_label, "May 2 \u{2013} 10");
        let d = utc_date(s[0].begin_at);
        assert_eq!((d.month(), d.day()), (5, 2));
    }

    #[test]
    fn derive_sessions_marks_only_off_broadcast_rows_date_only() {
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        let range = Some(rsc::DateRange {
            start: (5, 8),
            end: (5, 10),
        });
        let events = vec![rsc::CompeteEvent {
            tournament_id: "1".into(),
            stage_id: "1-0".into(),
            date: "2026-05-08T18:30:00Z".parse::<Timestamp>().unwrap(),
            event_type: "TACTICIANS_CROWN".into(),
        }];
        let t = tourn(
            "1",
            "Stargazer Cup AMER",
            range,
            &["Day 1", "Day 2", "Finals"],
        );
        let broadcast = derive_sessions(&t, &events, now);
        assert_eq!(broadcast.len(), 1);
        assert!(broadcast.iter().all(|s| !s.date_only));
        // Tier 2: stage count equals the day span.
        let tier2 = derive_sessions(&t, &[], now);
        assert_eq!(tier2.len(), 3);
        assert!(tier2.iter().all(|s| s.date_only));
        // Tier 3: a mismatched count collapses to one row.
        let t3 = tourn("1", "Stargazer Cup AMER", range, &["Day 1", "Finals"]);
        let tier3 = derive_sessions(&t3, &[], now);
        assert_eq!(tier3.len(), 1);
        assert!(tier3[0].date_only);
    }

    #[test]
    fn derive_sessions_tier3_status_reflects_scraped_status_not_clock() {
        use crate::types::MatchStatus;
        // A LIVE multi-day Trials, "now" several days after the range start — the
        // clock alone (status_at) would say Finished; the scraped status must win.
        let now = "2026-05-06T00:00:00Z".parse::<Timestamp>().unwrap();
        let mut t = tourn(
            "9",
            "Tactician's Trials 1 AMER",
            Some(rsc::DateRange {
                start: (5, 2),
                end: (5, 10),
            }),
            &["Day 1", "Day 2", "Day 3", "Day 4", "Finals"],
        );
        t.status = "LIVE".into();
        let s = derive_sessions(&t, &[], now);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].status, Some(MatchStatus::Live));
    }

    #[test]
    fn derive_sessions_tier1_uses_broadcast_feed_times() {
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        let t = tourn(
            "3",
            "Live Cup",
            Some(rsc::DateRange {
                start: (7, 10),
                end: (7, 12),
            }),
            &["Day 1"],
        );
        let events = vec![rsc::CompeteEvent {
            tournament_id: "3".into(),
            stage_id: "3-0".into(),
            date: "2026-07-10T18:30:00Z".parse::<Timestamp>().unwrap(),
            event_type: "TACTICIANS_CROWN".into(),
        }];
        let s = derive_sessions(&t, &events, now);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].session_label, "Day 1");
        // Real broadcast time preserved (not the noon nominal).
        assert_eq!(
            s[0].begin_at,
            "2026-07-10T18:30:00Z".parse::<Timestamp>().unwrap()
        );
    }

    #[test]
    fn pro_circuit_schedule_keeps_official_kda_stage_times() {
        use crate::tft::session_to_match;
        use crate::types::MatchStatus;

        let html = include_str!("../fixtures/competetft_pro_circuit_schedule.html");
        let events = rsc::parse_schedule(html);
        assert_eq!(events.len(), 6, "only the six broadcasts are scheduled");
        assert!(events.iter().all(|e| e.event_type == "PRO_CIRCUIT"));

        let now = "2026-12-18T12:30:00Z".parse::<Timestamp>().unwrap();
        let labels = ["Day 1", "Day 2", "Finals"];
        for (region, id, stages, hour, end_day) in [
            (
                "AMER",
                "117519344668786299",
                [
                    "117519344669376124",
                    "117519344669376125",
                    "117519344669376126",
                ],
                21,
                21, // The AMER overview includes Dec 21; the broadcast feed does not.
            ),
            (
                "EMEA",
                "117519365956597814",
                [
                    "117519365956794423",
                    "117519365956794424",
                    "117519365956794425",
                ],
                15,
                20,
            ),
        ] {
            let mut t = tourn(
                id,
                &format!("TFT K/DA Cup {region}"),
                Some(rsc::DateRange {
                    start: (12, 18),
                    end: (12, end_day),
                }),
                &labels,
            );
            t.status = "UPCOMING".into();
            for (stage, stage_id) in t.stages.iter_mut().zip(stages) {
                stage.stage_id = stage_id.into();
            }

            let sessions = derive_sessions(&t, &events, now);
            assert_eq!(sessions.len(), 3, "{region}");
            for ((s, label), day) in sessions.iter().zip(labels).zip(18..=20) {
                let expected = format!("2026-12-{day}T{hour}:00:00Z")
                    .parse::<Timestamp>()
                    .unwrap();
                let row = session_to_match(s, now);
                assert_eq!(row.team_a.label, label);
                assert_eq!(row.begin_at, expected);
                // 12:30 UTC is past the fallback's noon start but before either
                // broadcast, so only the feed's time keeps the row upcoming.
                assert_eq!(row.status, MatchStatus::Upcoming);
            }
        }
    }

    #[test]
    fn stable_tft_stage_ids_survive_labels_and_broadcast_changes() {
        use crate::tft::session_to_match;
        let now = "2026-12-01T00:00:00Z".parse().unwrap();
        let range = rsc::DateRange {
            start: (12, 18),
            end: (12, 19),
        };
        let mut t = tourn("cup", "Cup", Some(range), &["Day 1", "Day 2"]);
        let rows = |t: &_, events: &_| {
            derive_sessions(t, events, now)
                .iter()
                .map(|s| session_to_match(s, now))
                .collect::<Vec<_>>()
        };
        let dates = rows(&t, &[]);
        let day_two = rsc::CompeteEvent {
            tournament_id: t.id.clone(),
            stage_id: t.stages[1].stage_id.clone(),
            date: "2026-12-19T08:00:00Z".parse().unwrap(),
            event_type: "PRO_CIRCUIT".into(),
        };
        let timed = rows(&t, std::slice::from_ref(&day_two));
        assert_ne!(dates[0].id, timed[0].id, "missing Day 1 has its own ID");
        assert_eq!(dates[1].id, timed[0].id);
        assert!(dates[1].date_only && !timed[0].date_only);
        let timed_sessions = derive_sessions(&t, std::slice::from_ref(&day_two), now);
        let poll = tournament_poll(&t, &timed_sessions, now).unwrap();
        let legacy = poll.sessions[0].legacy.unwrap();
        assert_eq!(legacy.id, 40_031_254_704);
        assert!(!legacy.stage_qualified);
        assert_eq!(poll.sessions[0].nominal_start, Some(dates[1].begin_at));

        let unjoined = rsc::CompeteEvent {
            stage_id: "unjoined-stage".into(),
            ..day_two.clone()
        };
        let unjoined = rows(&t, &[unjoined]);
        assert!(dates.iter().all(|day| day.id != unjoined[0].id));

        let same_name = tourn("another-cup", "Cup", Some(range), &["Day 1", "Day 2"]);
        assert_ne!(dates[1].id, rows(&same_name, &[])[1].id);
        t.name = "Renamed Cup".into();
        t.stages[1].title = "Finals".into();
        let renamed = rows(&t, std::slice::from_ref(&day_two));
        assert_eq!(renamed[0].id, dates[1].id);
        assert_eq!(renamed[0].team_a.label, "Finals");
        assert_eq!(renamed[0].series_name, "Renamed Cup 2026");
        assert!((0..=9_007_199_254_740_991).contains(&renamed[0].id));
    }

    #[test]
    fn stable_tft_review_bare_legacy_ids_need_schedule_evidence() {
        use crate::{store, tft::session_to_match};
        let now: Timestamp = "2026-12-17T00:00:00Z".parse().unwrap();
        let make = |day, stage_id: &str| {
            let mut t = tourn(
                "123",
                "Cup",
                Some(rsc::DateRange {
                    start: (12, day),
                    end: (12, day),
                }),
                &["Day 1"],
            );
            t.stages[0].stage_id = stage_id.into();
            t
        };
        let derive = |t: &rsc::CompeteTournament, time: Option<&str>| {
            let events: Vec<_> = time
                .map(|time| rsc::CompeteEvent {
                    tournament_id: t.id.clone(),
                    stage_id: t.stages[0].stage_id.clone(),
                    date: time.parse().unwrap(),
                    event_type: "PRO_CIRCUIT".into(),
                })
                .into_iter()
                .collect();
            derive_sessions(t, &events, now)
        };
        let day_18 = "2026-12-18T20:00:00Z";
        let day_19 = "2026-12-19T08:00:00Z";
        for (day, old_time, new_time, has_overview_day, claimed) in [
            (19, None, None, true, false),
            (19, None, Some(day_19), true, false),
            (18, None, Some(day_18), false, false),
            (18, Some(day_18), Some(day_19), true, false),
            (18, Some(day_18), None, true, false),
            (18, None, None, true, true),
            (18, None, Some(day_18), true, true),
            (18, Some(day_18), Some(day_18), false, true),
        ] {
            let original = make(18, "101");
            let mut current = make(day, if claimed { "101" } else { "102" });
            if !has_overview_day {
                current.date_range = None;
            }
            let old = &derive(&original, old_time)[0];
            let mut row = session_to_match(old, now);
            row.id = old.legacy_id;
            let mut conn = store::open(":memory:").unwrap();
            store::upsert_and_prune(&mut conn, &[row], now.as_millisecond(), 0, &[]).unwrap();
            store::exclude_match(&conn, "subscriber", old.legacy_id, "tft").unwrap();
            let sessions = derive(&current, new_time);
            let new = &sessions[0];
            assert_eq!(
                old.legacy_id, new.legacy_id,
                "the former bare key is identical"
            );
            store::upsert_poll(
                &mut conn,
                &[session_to_match(new, now)],
                now.as_millisecond(),
                0,
                &[],
                &[tournament_poll(&current, &sessions, now).unwrap()],
            )
            .unwrap();

            let asked = [("tft".into(), old.legacy_id)];
            let moves = store::match_moves_for(&conn, &asked).unwrap();
            let moved = store::list_exclusions(&conn).unwrap().contains(&(
                "subscriber".into(),
                new.id,
                "tft".into(),
            ));
            assert_eq!(
                moves.first().map(|entry| entry.new_id),
                claimed.then_some(new.id),
                "day={day} old={old_time:?} new={new_time:?} overview={has_overview_day}"
            );
            assert_eq!(moved, claimed);
        }
    }

    #[test]
    fn stable_tft_migrates_bare_and_qualified_tab_keys_when_broadcast_availability_changes() {
        use crate::{
            store,
            tft::session_to_match,
            types::{Sport, match_path},
        };
        let now: Timestamp = "2026-12-17T00:00:00Z".parse().unwrap();
        let mut t = tourn(
            "123",
            "Cup",
            Some(rsc::DateRange {
                start: (12, 18),
                end: (12, 19),
            }),
            &["Day 1", "Day 2"],
        );
        let day_one = rsc::CompeteEvent {
            tournament_id: t.id.clone(),
            stage_id: t.stages[0].stage_id.clone(),
            date: "2026-12-18T20:00:00Z".parse().unwrap(),
            event_type: "PRO_CIRCUIT".into(),
        };
        let broadcast = [day_one];
        let bare_timed = derive_sessions(&t, &broadcast, now);
        t.stage_names.push(("other-stage".into(), "Day 1".into()));
        let dated = derive_sessions(&t, &[], now);
        let timed = derive_sessions(&t, &broadcast, now);
        assert_ne!(timed[0].legacy_id, dated[0].legacy_id);
        assert_eq!(bare_timed[0].legacy_id, dated[0].legacy_id);
        for (old, fresh, expected, moves) in [
            (&timed[0], &dated, &timed[0], true),
            (&dated[0], &timed, &timed[0], true),
            (&dated[0], &dated, &dated[0], true),
            (&bare_timed[0], &timed, &timed[0], false),
        ] {
            let mut conn = store::open(":memory:").unwrap();
            let ms = now.as_millisecond();
            let mut old_row = session_to_match(old, now);
            old_row.id = old.legacy_id;
            store::upsert_and_prune(&mut conn, &[old_row], ms, 0, &[]).unwrap();
            store::exclude_match(&conn, "opt-out", old.legacy_id, "tft").unwrap();
            let lead_ms = 900_000;
            store::add_reminder(
                &conn,
                &store::Reminder {
                    endpoint: "pending".into(),
                    p256dh: "p".into(),
                    auth: "a".into(),
                    match_id: old.legacy_id,
                    lead_ms,
                    notify_at_ms: old.begin_at.as_millisecond() - lead_ms,
                    title: "Day 1".into(),
                    body: String::new(),
                    url: match_path(Sport::Tft, old.legacy_id),
                    sport: "tft".into(),
                    league: "TFT".into(),
                    team_a: "Day 1".into(),
                    team_b: String::new(),
                    event: "TFT Cup 2026".into(),
                    tz: "UTC".into(),
                    hour24: true,
                    sent: false,
                },
            )
            .unwrap();
            let rows: Vec<_> = fresh.iter().map(|s| session_to_match(s, now)).collect();
            let poll = tournament_poll(&t, fresh, now).unwrap();
            store::upsert_poll(&mut conn, &rows, ms, 0, &[], &[poll]).unwrap();

            let row = store::load_all(&conn)
                .unwrap()
                .into_iter()
                .find(|r| r.id == expected.id)
                .unwrap();
            assert_eq!(row.begin_at, expected.begin_at, "old key {}", old.legacy_id);
            assert_eq!(row.date_only, expected.date_only);
            let browser_moves =
                store::match_moves_for(&conn, &[("tft".into(), old.legacy_id)]).unwrap();
            assert_eq!(
                browser_moves.first().map(|m| m.new_id),
                moves.then_some(row.id)
            );
            let reminders = store::all_reminders(&conn).unwrap();
            assert_eq!(
                reminders.first().map(|r| r.match_id),
                moves.then_some(row.id)
            );
            let exclusions = store::list_exclusions(&conn).unwrap();
            assert_eq!(
                exclusions.iter().next().map(|(_, id, _)| *id),
                moves.then_some(row.id)
            );
        }
    }

    #[test]
    fn stable_tft_final_review_does_not_migrate_shared_legacy_ids() {
        use crate::{store, tft::session_to_match};
        let now: Timestamp = "2026-12-17T00:00:00Z".parse().unwrap();
        for (titles, partial, repeated_in_overview) in [
            (&["Day 1", "Day 2"][..], false, false),
            (&["Day 1", "Day 2"][..], true, false),
            (&["Day 1", "Day 2"][..], true, true),
            (&[][..], false, false),
        ] {
            let range = Some(rsc::DateRange {
                start: (12, 18),
                end: (12, 19),
            });
            let mut first = tourn("123", "Cup", range, titles);
            if repeated_in_overview {
                first
                    .stage_names
                    .push(("extra-stage".into(), "Day 1".into()));
            }
            let second = tourn("456", "Cup", range, titles);
            let mut conn = store::open(":memory:").unwrap();
            let mut old_id = None;
            let mut rows = Vec::new();
            let mut poll = Vec::new();
            for tournament in [&first, &second] {
                let sessions = derive_sessions(tournament, &[], now);
                let mut row = session_to_match(&sessions[0], now);
                row.id = sessions[0].legacy_id;
                assert_eq!(*old_id.get_or_insert(row.id), row.id);
                store::upsert_and_prune(&mut conn, &[row], now.as_millisecond(), 0, &[]).unwrap();
                let sessions = if partial && tournament.id == first.id {
                    let day_two = rsc::CompeteEvent {
                        tournament_id: first.id.clone(),
                        stage_id: first.stages[1].stage_id.clone(),
                        date: "2026-12-19T08:00:00Z".parse().unwrap(),
                        event_type: "PRO_CIRCUIT".into(),
                    };
                    derive_sessions(tournament, &[day_two], now)
                } else {
                    sessions
                };
                rows.extend(sessions.iter().map(|s| session_to_match(s, now)));
                poll.push(tournament_poll(tournament, &sessions, now).unwrap());
            }
            let id = old_id.unwrap();
            store::exclude_match(&conn, "opt-out", id, "tft").unwrap();
            store::upsert_poll(&mut conn, &rows, now.as_millisecond(), 0, &[], &poll).unwrap();
            assert_eq!(
                store::match_moves_for(&conn, &[("tft".into(), id)]).unwrap(),
                [],
                "partial={partial}, repeated_in_overview={repeated_in_overview}"
            );
            assert!(store::list_exclusions(&conn).unwrap().is_empty());
        }
    }

    #[test]
    fn stable_tft_final_review_range_moves_require_the_first_calendar_day() {
        use crate::{store, tft::session_to_match};
        let now: Timestamp = "2026-12-17T00:00:00Z".parse().unwrap();
        let range = Some(rsc::DateRange {
            start: (12, 18),
            end: (12, 19),
        });
        for (old_titles, stable, publish_day, moves) in [
            (&["Dec 18 – 19", "Day 2"][..], false, 2, false),
            (&["Dec 18 – 19", "Day 2"][..], false, 1, false),
            (&[][..], false, 2, false),
            (&[][..], false, 1, true),
            (&[][..], true, 2, false),
            (&[][..], true, 1, true),
        ] {
            let t = tourn("123", "Cup", range, old_titles);
            let sessions = derive_sessions(&t, &[], now);
            let old: Vec<_> = sessions
                .iter()
                .map(|s| {
                    let mut m = session_to_match(s, now);
                    if !stable {
                        m.id = s.legacy_id;
                    }
                    m
                })
                .collect();
            let old_id = old[0].id;
            let current = tourn("123", "Cup", range, &["Day 1", "Day 2"]);
            let stage = &current.stages[publish_day - 1];
            let event = rsc::CompeteEvent {
                tournament_id: current.id.clone(),
                stage_id: stage.stage_id.clone(),
                date: format!("2026-12-{}T08:00:00Z", 17 + publish_day)
                    .parse()
                    .unwrap(),
                event_type: "PRO_CIRCUIT".into(),
            };
            let fresh = derive_sessions(&current, &[event], now);
            let mut conn = store::open(":memory:").unwrap();
            store::upsert_and_prune(&mut conn, &old, now.as_millisecond(), 0, &[]).unwrap();
            store::exclude_match(&conn, "opt-out", old_id, "tft").unwrap();
            store::upsert_poll(
                &mut conn,
                &[session_to_match(&fresh[0], now)],
                now.as_millisecond(),
                0,
                &[],
                &[tournament_poll(&current, &fresh, now).unwrap()],
            )
            .unwrap();
            assert_eq!(
                store::match_moves_for(&conn, &[("tft".into(), old_id)])
                    .unwrap()
                    .first()
                    .map(|m| m.new_id),
                moves.then_some(fresh[0].id),
                "prior overview={old_titles:?}, stable={stable}, broadcast day={publish_day}",
            );
            assert_eq!(
                store::list_exclusions(&conn).unwrap().contains(&(
                    "opt-out".into(),
                    fresh[0].id,
                    "tft".into()
                )),
                moves,
            );
        }
    }

    #[test]
    fn stable_tft_range_id_survives_date_edits_and_is_distinct_from_stages() {
        use crate::tft::session_to_match;
        let now = "2026-12-01T00:00:00Z".parse().unwrap();
        let mut t = tourn(
            "cup",
            "Cup",
            Some(rsc::DateRange {
                start: (12, 18),
                end: (12, 20),
            }),
            &["Day 1", "Day 2"],
        );
        let rows = |t: &_| {
            derive_sessions(t, &[], now)
                .iter()
                .map(|s| session_to_match(s, now))
                .collect::<Vec<_>>()
        };
        let initial = rows(&t);
        t.date_range.as_mut().unwrap().end = (12, 21);
        let edited = rows(&t);
        assert_eq!(initial.len(), 1);
        assert_eq!(edited.len(), 1);
        assert_ne!(initial[0].team_a.label, edited[0].team_a.label);
        assert_eq!(initial[0].id, edited[0].id);
        assert!((0..=9_007_199_254_740_991).contains(&edited[0].id));
        let poll = tournament_poll(&t, &derive_sessions(&t, &[], now), now).unwrap();
        assert_eq!(poll.legacy_range_id, Some(40_036_498_039));
        t.stages[0].title.clone_from(&edited[0].team_a.label);
        t.date_range.as_mut().unwrap().end = (12, 19);
        let split = rows(&t);
        assert_eq!(split.len(), 2);
        assert!(split.iter().all(|s| s.id != edited[0].id));
        let split = derive_sessions(&t, &[], now);
        let poll = tournament_poll(&t, &split, now).unwrap();
        assert_eq!(
            poll.sessions[0].legacy, None,
            "an old bare range label cannot identify a stage"
        );
    }

    #[test]
    fn stable_tft_stage_ids_distinguish_repeat_and_fallback_labels() {
        use crate::tft::session_to_match;
        use std::collections::HashSet;
        let now = "2026-12-01T00:00:00Z".parse::<Timestamp>().unwrap();
        let ids = |s: &[crate::tft::ParsedSession]| -> HashSet<i64> {
            s.iter().map(|x| session_to_match(x, now).id).collect()
        };

        // Regional Finals AMER names two of its stages "Day 2".
        let t = tourn(
            "rf",
            "Regional Finals AMER",
            None,
            &["Play-Ins", "Day 2", "Day 3", "Day 1", "Day 2", "Finals"],
        );
        let events: Vec<rsc::CompeteEvent> = t
            .stages
            .iter()
            .zip([12, 13, 14, 19, 20, 21])
            .map(|(s, day)| rsc::CompeteEvent {
                tournament_id: "rf".into(),
                stage_id: s.stage_id.clone(),
                date: format!("2027-03-{day}T20:00:00Z").parse().unwrap(),
                event_type: "REGIONAL_FINALS".into(),
            })
            .collect();
        let s = derive_sessions(&t, &events, now);
        assert_eq!(ids(&s).len(), 6, "{s:?}");
        assert_eq!(s[4].session_label, "Day 2");
        assert_eq!(s[0].legacy_id, 40_191_356_943);
        assert_eq!(s[1].legacy_id, 40_117_014_531);
        assert_eq!(s[4].legacy_id, 40_651_899_164);
        let poll = tournament_poll(&t, &s, now).unwrap();
        assert!(poll.sessions[1].legacy.unwrap().stage_qualified);
        // Which "Day 2" the feed lists first moves neither id.
        let reversed: Vec<rsc::CompeteEvent> = events.iter().rev().cloned().collect();
        assert_eq!(ids(&derive_sessions(&t, &reversed, now)), ids(&s));
        // A stage the feed lists twice is still one day.
        let mut twice = events.clone();
        twice.push(events[5].clone());
        assert_eq!(derive_sessions(&t, &twice, now).len(), 6);
        // The first weekend's ids don't move when the second is scheduled.
        assert!(ids(&derive_sessions(&t, &events[..3], now)).is_subset(&ids(&s)));

        // With no stage to join, every day falls back to the event type.
        let bare = tourn("pc", "K/DA Cup APAC", None, &[]);
        let events: Vec<rsc::CompeteEvent> = (18..=20)
            .map(|day| rsc::CompeteEvent {
                tournament_id: "pc".into(),
                stage_id: format!("pc-{day}"),
                date: format!("2026-12-{day}T10:00:00Z").parse().unwrap(),
                event_type: "PRO_CIRCUIT".into(),
            })
            .collect();
        let s = derive_sessions(&bare, &events, now);
        assert_eq!(ids(&s).len(), 3, "{s:?}");
        assert_eq!(s[0].legacy_id, 40_098_633_892);

        // True Damage CN's overview has `Stage` objects but no tabs.
        let mut named = bare.clone();
        named.stage_names = [("pc-18", "Day 1"), ("pc-19", "Day 2"), ("pc-20", "Finals")]
            .map(|(id, n)| (id.to_string(), n.to_string()))
            .to_vec();
        let labels: Vec<String> = derive_sessions(&named, &events, now)
            .into_iter()
            .map(|x| x.session_label)
            .collect();
        assert_eq!(labels, ["Day 1", "Day 2", "Finals"]);
        assert_eq!(ids(&derive_sessions(&named, &events, now)), ids(&s));
    }

    fn emea_regional_finals_fixture() -> (rsc::CompeteTournament, Vec<rsc::CompeteEvent>, Timestamp)
    {
        let id = "117507653345276775";
        let mut t = tourn(
            id,
            "Regional Finals EMEA",
            Some(rsc::DateRange {
                start: (3, 12),
                end: (3, 21),
            }),
            &["Play-Ins"],
        );
        t.status = "UPCOMING".into();
        t.stage_names = [
            ("play-ins", "Play-Ins"),
            ("play-ins-2", "Day 2"),
            ("play-ins-3", "Day 3"),
            ("regional-1", "Day 1"),
            ("regional-2", "Day 2"),
            ("finals", "Finals"),
        ]
        .map(|(id, name)| (id.into(), name.into()))
        .to_vec();
        t.stages[0].stage_id = "play-ins".into();
        let events = [12, 13, 14, 19, 20, 21]
            .map(|day| rsc::CompeteEvent {
                tournament_id: id.into(),
                stage_id: if day == 12 {
                    "play-ins".into()
                } else {
                    format!("broadcast-{day}")
                },
                date: format!("2027-03-{day}T20:00:00Z").parse().unwrap(),
                event_type: "REGIONAL_FINALS".into(),
            })
            .to_vec();
        (t, events, "2026-12-29T00:00:00Z".parse().unwrap())
    }

    #[test]
    fn emea_regional_finals_labels_broadcasts_in_date_order_without_rekeying() {
        let (t, events, now) = emea_regional_finals_fixture();
        let labels = ["Play-Ins", "Day 2", "Day 3", "Day 1", "Day 2", "Finals"];
        let baseline: Vec<_> = events
            .iter()
            .flat_map(|event| derive_sessions(&t, std::slice::from_ref(event), now))
            .collect();
        let check =
            |events: &[rsc::CompeteEvent], expected: &[&str], baseline: &[ParsedSession]| {
                let sessions = derive_sessions(&t, events, now);
                assert_eq!(
                    sessions
                        .iter()
                        .map(|s| s.session_label.as_str())
                        .collect::<Vec<_>>(),
                    expected
                );
                let actual = tournament_poll(&t, &sessions, now).unwrap();
                let old = tournament_poll(&t, baseline, now).unwrap();
                for ((row, before), (poll, old_poll)) in sessions
                    .iter()
                    .zip(baseline)
                    .zip(actual.sessions.iter().zip(&old.sessions))
                {
                    assert_eq!(row.begin_at, before.begin_at);
                    assert_eq!(row.id, before.id);
                    assert_eq!(row.legacy_id, before.legacy_id);
                    assert_eq!(row.nominal_start, before.nominal_start);
                    assert_eq!(poll.legacy, old_poll.legacy);
                    assert_eq!(poll.alternate_legacy, old_poll.alternate_legacy);
                }
                assert_eq!(actual.legacy_claims, old.legacy_claims);
            };
        check(&events, &labels, &baseline);

        let reversed: Vec<_> = events.iter().rev().cloned().collect();
        let baseline: Vec<_> = baseline.into_iter().rev().collect();
        let expected: Vec<_> = labels.into_iter().rev().collect();
        check(&reversed, &expected, &baseline);
        let mut duplicated = reversed;
        duplicated.push(events[1].clone());
        check(&duplicated, &expected, &baseline);
    }

    #[test]
    fn emea_regional_finals_keeps_exact_navigation_matches() {
        let (mut t, mut events, now) = emea_regional_finals_fixture();
        let mut tab = t.stages.pop().unwrap();
        tab.stage_id.clone_from(&t.stage_names[3].0);
        tab.title = "Day 1 tab".into();
        events[3].stage_id.clone_from(&tab.stage_id);
        t.stages.push(tab);
        let labels: Vec<_> = derive_sessions(&t, &events, now)
            .into_iter()
            .map(|s| s.session_label)
            .collect();
        assert_eq!(
            labels,
            ["Play-Ins", "Day 2", "Day 3", "Day 1 tab", "Day 2", "Finals"]
        );
    }

    #[test]
    fn emea_regional_finals_leaves_unsafe_guesses_generic() {
        type ChangeFixture = fn(&mut rsc::CompeteTournament, &mut Vec<rsc::CompeteEvent>);
        let (t, events, now) = emea_regional_finals_fixture();
        let cases: [(&str, ChangeFixture); 9] = [
            ("missing day", |_, events| {
                events.pop();
            }),
            ("repeated UTC day", |_, events| {
                events[2].date = events[1].date + SignedDuration::from_hours(1);
            }),
            ("missing stage", |t, _| {
                t.stage_names.pop();
            }),
            ("blank stage name", |t, _| t.stage_names[4].1 = " ".into()),
            ("blank stage ID", |t, _| t.stage_names[4].0.clear()),
            ("missing Play-Ins match", |_, events| {
                events[0].stage_id = "unmatched".into();
            }),
            ("contradictory exact Stage ID", |t, events| {
                events[1].stage_id.clone_from(&t.stage_names[4].0);
            }),
            ("contradictory tab-only ID", |t, events| {
                let mut tab = t.stages[0].clone();
                tab.stage_id.clone_from(&events[1].stage_id);
                tab.title = "Day 2".into();
                t.stages.push(tab);
            }),
            ("different broadcast type", |_, events| {
                events[1].event_type = "PRO_CIRCUIT".into();
            }),
        ];
        for (case, change) in cases {
            let (mut t, mut events) = (t.clone(), events.clone());
            change(&mut t, &mut events);
            let sessions = derive_sessions(&t, &events, now);
            assert_eq!(sessions.len(), events.len(), "{case}");
            assert_eq!(sessions[3].session_label, "REGIONAL FINALS", "{case}");
        }

        let mut other = t;
        other.id = "unrelated".into();
        let mut events = events;
        for event in &mut events {
            event.tournament_id.clone_from(&other.id);
        }
        assert_eq!(
            derive_sessions(&other, &events, now)[3].session_label,
            "REGIONAL FINALS"
        );
    }

    /// A tournament whose stages carry the given sheet keys.
    fn tourn_with_sheets(keys: &[&str]) -> rsc::CompeteTournament {
        let mut t = tourn("t1", "Tactician's Crown", None, &["Day 1", "Day 2"]);
        for (s, k) in t.stages.iter_mut().zip(keys) {
            s.sheet_key = (*k).to_string();
        }
        t
    }

    #[test]
    fn sheet_url_builds_the_published_pubhtml_address() {
        let t = tourn_with_sheets(&["2PACX-1vABC", "2PACX-1vABC"]);
        assert_eq!(
            sheet_url(&t),
            "https://docs.google.com/spreadsheets/d/e/2PACX-1vABC/pubhtml"
        );
    }

    #[test]
    fn sheet_url_skips_stages_that_publish_none() {
        // Stage 1 has no sheet; the tournament's sheet is still stage 2's.
        let t = tourn_with_sheets(&["", "2PACX-1vXYZ"]);
        assert_eq!(
            sheet_url(&t),
            "https://docs.google.com/spreadsheets/d/e/2PACX-1vXYZ/pubhtml"
        );
    }

    #[test]
    fn sheet_url_is_empty_when_nothing_is_published() {
        let url = sheet_url(&tourn_with_sheets(&["", ""]));
        assert!(url.is_empty(), "{url:?}");
        let url = sheet_url(&tourn("t", "n", None, &[]));
        assert!(url.is_empty(), "{url:?}");
    }

    #[test]
    fn infer_year_picks_nearest_occurrence_with_status_bias() {
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        // A completed July event is this year.
        assert_eq!(infer_year(7, 10, "COMPLETED", now), 2026);
        // A completed January event (already passed) is this year, not next.
        assert_eq!(infer_year(1, 15, "COMPLETED", now), 2026);
        // An upcoming January event rolls to next year rather than the past.
        assert_eq!(infer_year(1, 15, "UPCOMING", now), 2027);
        // An upcoming December event is this year (still ahead).
        assert_eq!(infer_year(12, 20, "UPCOMING", now), 2026);
    }

    #[test]
    fn tournament_event_name_appends_the_inferred_year() {
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        let t = tourn(
            "1",
            "Tactician's Crown",
            Some(rsc::DateRange {
                start: (7, 10),
                end: (7, 12),
            }),
            &["Day 1", "Day 2", "Finals"],
        );
        assert_eq!(
            tournament_event_name(&t, &[], now),
            "Tactician's Crown 2026"
        );
    }

    #[test]
    fn derive_sessions_year_qualifies_the_tournament_name() {
        // Event URLs still use the year-qualified display name.
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        let t = tourn(
            "1",
            "Tactician's Crown",
            Some(rsc::DateRange {
                start: (7, 10),
                end: (7, 12),
            }),
            &["Day 1", "Day 2", "Finals"],
        );
        let s = derive_sessions(&t, &[], now);
        assert!(!s.is_empty(), "{s:?}");
        assert!(s.iter().all(|x| x.tournament == "Tactician's Crown 2026"));
    }

    #[test]
    fn tab_names_reads_the_pubhtml_tab_strip() {
        // Shape Google actually publishes: a script block of `items.push(...)`,
        // gid escaped as `\x3d`. Trimmed from the AMER 2026 sheet.
        let html = r#"var items = [];items.push({name: "Overview", pageUrl: "https:\/\/docs.google.com\/spreadsheets\/d\/e\/KEY\/pubhtml\/sheet?headers\x3dfalse\x26gid\x3d1912431948"});items.push({name: "Week 1 - Leaderboard", pageUrl: "https:\/\/docs.google.com\/spreadsheets\/d\/e\/KEY\/pubhtml\/sheet?headers\x3dfalse\x26gid\x3d599429418"});"#;
        let names = tab_names(html);
        assert_eq!(
            names.get("1912431948").map(String::as_str),
            Some("Overview")
        );
        assert_eq!(
            names.get("599429418").map(String::as_str),
            Some("Week 1 - Leaderboard")
        );
    }

    #[test]
    fn tab_names_decodes_the_javascript_escapes() {
        // Names are JS source: "Days 1 & 2" arrives as `Days 1 \x26 2`. Rendered
        // raw, that is what the tab said — Stargazer Cup shipped exactly this.
        let html = r#"items.push({name: "Days 1 \x26 2", pageUrl: "x\/y?gid\x3d42"});"#;
        assert_eq!(
            tab_names(html).get("42").map(String::as_str),
            Some("Days 1 & 2")
        );
    }

    #[test]
    fn unescape_js_leaves_ordinary_text_alone() {
        assert_eq!(unescape_js("Week 1 - Leaderboard"), "Week 1 - Leaderboard");
        assert_eq!(unescape_js(r"a\/b"), "a/b");
        assert_eq!(unescape_js(r"Tactician\x27s Crown"), "Tactician's Crown");
        // A malformed escape is kept legible rather than silently dropped.
        assert_eq!(unescape_js(r"bad\xZZ"), r"bad\ZZ");
    }

    #[test]
    fn tab_names_is_empty_rather_than_wrong_on_unfamiliar_html() {
        // If Google changes the tab strip, labelling falls back to the old
        // hardcoded strings rather than inventing names.
        assert!(tab_names("<html><body>no tab strip</body></html>").is_empty());
    }

    #[test]
    fn leaderboard_label_drops_the_shared_suffix() {
        assert_eq!(leaderboard_label("Week 1 - Leaderboard"), "Week 1");
        assert_eq!(leaderboard_label("Play-Ins - Leaderboard"), "Play-Ins");
        // Not a leaderboard suffix: left alone.
        assert_eq!(
            leaderboard_label("Grand Finals - Checkmate"),
            "Grand Finals - Checkmate"
        );
        assert_eq!(leaderboard_label("Day 1"), "Day 1");
        // Degenerate names never yield an empty tab.
        assert_eq!(leaderboard_label(" - Leaderboard"), "- Leaderboard");
    }

    #[test]
    fn assembles_tournament_from_fixtures() {
        let t = rsc::parse_tournament(
            "116323184504995859",
            include_str!("../fixtures/competetft_tournament.html"),
        );
        let events = rsc::parse_schedule(include_str!("../fixtures/competetft_schedule.html"));
        let tabs = vec![
            (
                Some("532077851".to_string()),
                include_str!("../fixtures/competetft_leaderboard.csv").to_string(),
            ),
            (
                Some("1506128251".to_string()),
                include_str!("../fixtures/competetft_finals.csv").to_string(),
            ),
            (
                Some("1551656749".to_string()),
                include_str!("../fixtures/competetft_streams.csv").to_string(),
            ),
            (
                Some("791702275".to_string()),
                include_str!("../fixtures/competetft_lobbies.csv").to_string(),
            ),
            (
                Some("893325208".to_string()),
                include_str!("../fixtures/competetft_info.csv").to_string(),
            ),
        ];
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        let d = assemble(&t, &events, &tabs, now);
        assert!(!d.standings.is_empty(), "{:?}", d.standings);
        // The fixture carries lobby data, so the combined panel splits: Day 1
        // (re-totaled/re-ranked) sorts first, ahead of Day 2 and Finals.
        assert_eq!(d.standings[0].label, "Day 1");
        assert!(!d.placements.is_empty(), "{:?}", d.placements);
        assert!(d.streamers.len() >= 15);
        assert!(!d.lobbies.is_empty(), "{:?}", d.lobbies);
        assert!(d.broadcasts.iter().any(|b| b.label == "KR"));
        // three broadcast days, with feed-sourced labels
        assert_eq!(d.sessions.len(), 3);
        assert!(d.sessions.iter().any(|s| s.session_label.contains("Day 2")));
        assert_eq!(d.tournament, "Tactician's Crown 2026");
    }

    /// Live smoke test. Ignored by default; run with
    /// `cargo test --features ssr live_smoke -- --ignored --nocapture`.
    #[test]
    #[ignore = "hits live competetft + sheets"]
    fn live_smoke() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = reqwest::Client::new();
        let sched = rt.block_on(fetch_schedule(&client));
        // The tournament list is present year-round, independent of broadcasts.
        assert!(!sched.tournaments.is_empty(), "{:?}", sched.tournaments);
    }

    /// Full live pipeline: discover → refresh one tournament → assemble. Prints
    /// the section counts. Ignored by default; run with
    /// `cargo test --features ssr live_full_refresh -- --ignored --nocapture`.
    /// Every published tournament's standings tabs must be distinguishable.
    ///
    /// `live_full_refresh` above proves the pipeline on ONE tournament, and it
    /// prefers Tactician's Crown — a single-leaderboard sheet, the shape that
    /// keeps the hardcoded label. Neither of the two bugs this test exists for
    /// was reachable that way, and both survived a full green unit suite:
    ///
    ///   - four tabs all reading "Day 1 & 2" on Regional Finals AMER, because
    ///     the label was hardcoded rather than read from the sheet;
    ///   - a tab reading "Days 1 \x26 2" on Stargazer Cup, because the names are
    ///     JavaScript source and the escapes were not decoded.
    ///
    /// So this sweeps all of them and asserts the two properties a reader
    /// actually needs: labels within a tournament differ, and none is raw JS.
    #[test]
    #[ignore = "hits live competetft + sheets"]
    fn live_labels_are_distinct_and_decoded() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = reqwest::Client::new();
        let sched = rt.block_on(fetch_schedule(&client));
        let now = Timestamp::now();
        let mut checked = 0;
        for id in &sched.tournaments {
            let Some(d) = rt.block_on(refresh_competetft_tournament(
                &client,
                id,
                &sched.events,
                now,
            )) else {
                continue;
            };
            let labels: Vec<&str> = d.standings.iter().map(|p| p.label.as_str()).collect();
            if labels.is_empty() {
                continue;
            }
            checked += 1;
            println!("{:?} -> {labels:?}", d.tournament);

            for l in &labels {
                assert!(
                    !l.contains("\\x") && !l.contains("\\u"),
                    "{:?}: label {l:?} still carries a JavaScript escape",
                    d.tournament
                );
                assert!(
                    !l.trim().is_empty(),
                    "{:?}: blank tab label in {labels:?}",
                    d.tournament
                );
            }

            let mut uniq: Vec<&str> = labels.clone();
            uniq.sort_unstable();
            uniq.dedup();
            assert_eq!(
                uniq.len(),
                labels.len(),
                "{:?}: duplicate tab labels in {labels:?} — the reader cannot tell them apart",
                d.tournament
            );
        }
        assert!(
            checked > 0,
            "no tournament published standings; the sweep proved nothing"
        );
        println!("checked {checked} tournament(s)");
    }

    #[test]
    #[ignore = "hits live competetft + sheets"]
    fn live_full_refresh() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = reqwest::Client::new();
        let sched = rt.block_on(fetch_schedule(&client));
        println!(
            "live schedule: {} tournament(s), {} broadcast event(s)",
            sched.tournaments.len(),
            sched.events.len()
        );
        // Prefer a currently-broadcasting tournament (dated); else the first
        // discovered tournament id; else the known Tactician's Crown id (its
        // overview + sheet stay published, so the sheet pipeline is exercisable
        // off-broadcast).
        let id = sched
            .events
            .iter()
            .find(|e| e.event_type == "TACTICIANS_CROWN")
            .map(|e| e.tournament_id.clone())
            .or_else(|| sched.tournaments.first().cloned())
            .unwrap_or_else(|| "116323184504995859".to_string());
        let now = Timestamp::now();
        match rt.block_on(refresh_competetft_tournament(
            &client,
            &id,
            &sched.events,
            now,
        )) {
            Some(d) => {
                println!(
                    "tournament={:?} sessions={} standings={} placements={} streamers={} broadcasts={} lobbies={}",
                    d.tournament,
                    d.sessions.len(),
                    d.standings.len(),
                    d.placements.len(),
                    d.streamers.len(),
                    d.broadcasts.len(),
                    d.lobbies.len(),
                );
                // Sessions need the live feed (empty off-broadcast); the sheet
                // data is the pipeline proof.
                assert!(
                    !d.standings.is_empty() || !d.streamers.is_empty(),
                    "expected sheet-derived standings or streamers"
                );
            }
            None => println!("no data for {id} (its sheet may not be published yet)"),
        }
    }
}
