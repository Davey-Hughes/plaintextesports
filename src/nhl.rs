//! NHL schedule + standings from the keyless NHL Web API (`api-web.nhle.com`),
//! normalized into the same [`NormalizedMatch`] model as MLB and the esports
//! feeds. Two teams per sport (away at home), behind the esports/traditional
//! toggle. The schedule endpoint returns a week at a time, so a date-range fetch
//! walks it a week at a time and de-dupes.

use std::fmt::Write as _;

use crate::bracket_build::{self, RawSeries};
use crate::feed::utc_date;
use crate::feed::{LiveUpdate, NormalizedMatch, NormalizedTeam};
use crate::types::{
    BoxScore, BracketRound, EventInfo, LeaderCard, LineRow, LineScore, MatchStatus, PlayerRow,
    PlayerTable, ScoreEvent, Sport, StandingRow, StatPair, StreamView, stat_share,
};
use jiff::civil::Date;
use jiff::{Timestamp, ToSpan};
use serde::Deserialize;
use std::collections::HashSet;

pub(crate) const BASE: &str = "https://api-web.nhle.com/v1";

// ----- Schedule --------------------------------------------------------------

#[derive(Deserialize)]
struct ScheduleResp {
    #[serde(rename = "gameWeek", default)]
    game_week: Vec<DayBlock>,
}

#[derive(Deserialize)]
struct DayBlock {
    #[serde(default)]
    games: Vec<RawGame>,
}

#[derive(Deserialize)]
struct RawGame {
    id: i64,
    #[serde(rename = "startTimeUTC", default)]
    start_time_utc: String,
    #[serde(rename = "gameState", default)]
    game_state: String,
    #[serde(rename = "gameScheduleState", default)]
    schedule_state: String,
    /// 1 = preseason, 2 = regular season, 3 = playoffs.
    #[serde(rename = "gameType", default)]
    game_type: i64,
    #[serde(rename = "venueTimezone", default)]
    venue_timezone: String,
    #[serde(default)]
    venue: LangStr,
    #[serde(rename = "awayTeam", default)]
    away_team: RawTeam,
    #[serde(rename = "homeTeam", default)]
    home_team: RawTeam,
    #[serde(rename = "tvBroadcasts", default)]
    tv_broadcasts: Vec<RawBroadcast>,
}

#[derive(Deserialize, Default)]
struct RawTeam {
    #[serde(rename = "commonName", default)]
    common_name: LangStr,
    #[serde(rename = "placeName", default)]
    place_name: LangStr,
    #[serde(default)]
    abbrev: String,
    #[serde(default)]
    score: Option<i64>,
    /// SVG logo URL, e.g. "<https://assets.nhle.com/logos/nhl/svg/TOR_light.svg>".
    #[serde(default)]
    logo: String,
}

#[derive(Deserialize, Default)]
struct LangStr {
    #[serde(default)]
    default: String,
}

#[derive(Deserialize, Default)]
struct RawBroadcast {
    #[serde(default)]
    network: String,
    /// "N" national, "H" home, "A" away.
    #[serde(default)]
    market: String,
    #[serde(rename = "countryCode", default)]
    country: String,
    #[serde(rename = "sequenceNumber", default)]
    sequence: i64,
}

impl RawTeam {
    /// Short row label — the nickname ("Canadiens"), falling back to the abbrev.
    fn label(&self) -> String {
        if self.common_name.default.is_empty() {
            self.abbrev.clone()
        } else {
            self.common_name.default.clone()
        }
    }

    /// Full name ("Montréal Canadiens") — keys the team page + subscription.
    fn full_name(&self) -> String {
        match (
            self.place_name.default.trim(),
            self.common_name.default.trim(),
        ) {
            (place, common) if !place.is_empty() && !common.is_empty() => {
                format!("{place} {common}")
            }
            _ => self.label(),
        }
    }
}

/// Map the NHL's game/schedule state to our status. A postponed game keeps
/// `gameState` "FUT" and its old start time, so only the schedule state tells it
/// from one that is due to be played.
fn status_of(game_state: &str, schedule_state: &str) -> MatchStatus {
    if schedule_state.eq_ignore_ascii_case("CNCL") || schedule_state.eq_ignore_ascii_case("PPD") {
        return MatchStatus::Canceled;
    }
    match game_state {
        "OFF" | "FINAL" => MatchStatus::Finished,
        "LIVE" | "CRIT" => MatchStatus::Live,
        _ => MatchStatus::Upcoming, // FUT, PRE
    }
}

/// the non-regular-season label for a game type, e.g. "Playoffs" (empty for the
/// regular season, which is just "NHL").
fn series_name(game_type: i64) -> String {
    match game_type {
        1 => "Preseason".to_string(),
        3 => "Playoffs".to_string(),
        _ => String::new(),
    }
}

/// Friendly display name for a *national* NHL carrier's feed abbreviation; unknown
/// (local RSN) abbrevs pass through unchanged so they render as plain text.
fn nhl_network(abbrev: &str) -> &str {
    let a = abbrev.trim();
    let up = a.to_ascii_uppercase();
    if up == "TVAS" {
        return "TVA Sports";
    }
    if up == "CBC" {
        return "CBC";
    }
    if up.starts_with("SN") {
        // The Sportsnet family (SN, SNP, SNE, SNW, SNO, SN1, …) — all national CA.
        return "Sportsnet";
    }
    match up.as_str() {
        "ESPN" => "ESPN",
        "ESPN2" => "ESPN2",
        "ABC" => "ABC",
        "TNT" => "TNT",
        "TBS" => "TBS",
        "TRUTV" => "truTV",
        "NHLN" => "NHL Network",
        _ => a,
    }
}

/// NHL TV carriers as [`StreamView`]s, mirroring the MLB/ESPN model: national
/// carriers (US + Canadian) get a watch link, local RSNs render as text; non-US
/// entries carry a country marker. This feed is TV-only (no radio).
fn broadcasts(raw: &[RawBroadcast]) -> Vec<StreamView> {
    let market_rank = |m: &str| match m {
        "N" => 0,
        "H" => 1,
        "A" => 2,
        _ => 3,
    };
    let mut sorted: Vec<&RawBroadcast> = raw.iter().collect();
    sorted.sort_by_key(|x| (market_rank(&x.market), x.sequence));
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for x in sorted {
        let name = nhl_network(&x.network);
        if name.is_empty() {
            continue;
        }
        let (scope, national) = match x.market.as_str() {
            "N" => ("national", true),
            "H" => ("home", false),
            "A" => ("away", false),
            _ => ("", false),
        };
        if !seen.insert(format!("{name}|{}", x.market)) {
            continue;
        }
        let mut tag = if scope.is_empty() {
            "TV".to_string()
        } else {
            format!("{scope} · TV")
        };
        if !x.country.is_empty() && !x.country.eq_ignore_ascii_case("US") {
            // Discarded: `fmt::Write` for `String` cannot fail.
            let _ = write!(tag, " · {}", x.country.to_ascii_uppercase());
        }
        let url = if national {
            crate::watch::national_watch_url(name)
                .unwrap_or_default()
                .to_string()
        } else {
            String::new()
        };
        out.push(StreamView {
            url,
            official: national,
            main: true,
            name: name.to_string(),
            tag,
            group: "tv".to_string(),
            ..Default::default()
        });
    }
    out
}

fn to_match(g: RawGame) -> Option<NormalizedMatch> {
    let begin_at = g.start_time_utc.parse::<Timestamp>().ok()?;
    let mut m = NormalizedMatch::team_sport(
        g.id,
        Sport::Nhl,
        "NHL",
        begin_at,
        status_of(&g.game_state, &g.schedule_state),
        NormalizedTeam {
            label: g.away_team.label(),
            name: g.away_team.full_name(),
            abbrev: g.away_team.abbrev.clone(),
            score: g.away_team.score,
        },
        NormalizedTeam {
            label: g.home_team.label(),
            name: g.home_team.full_name(),
            abbrev: g.home_team.abbrev.clone(),
            score: g.home_team.score,
        },
    );
    // The non-regular-season round (e.g. "Playoffs"), and the arena's IANA tz for
    // the local-time-at-the-venue toggle.
    m.series_name = series_name(g.game_type);
    m.venue_tz = Some(g.venue_timezone).filter(|s| !s.is_empty());
    // The arena name; the city is the home team's place (e.g. "Toronto").
    m.venue_name = g.venue.default;
    m.venue_location = g.home_team.place_name.default.trim().to_string();
    // The NHL schedule carries each team's SVG logo URL directly.
    m.team_a_logo = g.away_team.logo;
    m.team_b_logo = g.home_team.logo;
    m.streams = broadcasts(&g.tv_broadcasts);
    Some(m)
}

/// Fetch every NHL sport in the inclusive UTC-day range, normalized. The schedule
/// endpoint returns a week per call, so we step through the window a week at a
/// time and de-dupe by sport id. The first week's call propagates a network error
/// (so a real outage keeps the old data); later weeks are best-effort.
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body
/// does not deserialize into the expected shape.
pub async fn fetch_schedule(
    client: &reqwest::Client,
    start: Date,
    end: Date,
) -> Result<Vec<NormalizedMatch>, reqwest::Error> {
    // Fetch the first week up front — its error propagates, so a real outage
    // keeps the old data. The remaining weeks are independent best-effort requests
    // (a flaky later week mustn't drop the weeks we have), so fetch them
    // concurrently rather than walking week-by-week and paying a round-trip each.
    let week_url = |d: Date| format!("{BASE}/schedule/{d}");

    let first: ScheduleResp = client
        .get(week_url(start))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let mut anchors = Vec::new();
    let mut anchor = start + 7.days();
    while anchor <= end {
        anchors.push(anchor);
        anchor += 7.days();
    }
    let rest = futures::future::join_all(anchors.into_iter().map(|a| {
        let url = week_url(a);
        async move {
            match client
                .get(&url)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
            {
                Ok(r) => r.json::<ScheduleResp>().await.ok(),
                Err(_) => None,
            }
        }
    }))
    .await;

    Ok(normalize_schedule(
        std::iter::once(first).chain(rest.into_iter().flatten()),
        start,
        end,
    ))
}

/// Collapse week responses into `[start, end]`, deduplicating raw games before
/// normalizing. `/v1/schedule/{date}` returns disjoint 7-day blocks and moves
/// postponed games in place once rescheduled, so an id normally appears once;
/// if a mid-poll reschedule (or upstream stub) surfaces both a `PPD`/`CNCL`
/// entry and an active one, the active entry wins before date clipping.
fn normalize_schedule(
    resps: impl IntoIterator<Item = ScheduleResp>,
    start: Date,
    end: Date,
) -> Vec<NormalizedMatch> {
    crate::feed::dedup_by_id(
        resps
            .into_iter()
            .flat_map(|r| r.game_week)
            .flat_map(|d| d.games),
        |g| g.id,
        |g| status_of(&g.game_state, &g.schedule_state) == MatchStatus::Canceled,
    )
    .into_iter()
    .filter_map(to_match)
    .filter(|m| {
        let d = utc_date(m.begin_at);
        d >= start && d <= end
    })
    .collect()
}

// ----- Live scores (fast lane) -----------------------------------------------

#[derive(Deserialize)]
struct ScoreResp {
    #[serde(default)]
    games: Vec<RawScoreGame>,
}

#[derive(Deserialize)]
struct RawScoreGame {
    id: i64,
    #[serde(rename = "gameState", default)]
    game_state: String,
    #[serde(rename = "gameScheduleState", default)]
    schedule_state: String,
    #[serde(rename = "awayTeam", default)]
    away_team: RawTeam,
    #[serde(rename = "homeTeam", default)]
    home_team: RawTeam,
    #[serde(rename = "periodDescriptor", default)]
    period: PeriodDescriptor,
    #[serde(default)]
    clock: RawClock,
}

#[derive(Deserialize, Default)]
struct RawClock {
    /// "09:14".
    #[serde(rename = "timeRemaining", default)]
    time_remaining: String,
    /// During an intermission the clock counts the break down instead.
    #[serde(rename = "inIntermission", default)]
    in_intermission: bool,
}

/// "09:14" → "9:14": one leading zero off the minutes ("00:42" → "0:42").
fn trim_clock(s: &str) -> &str {
    s.strip_prefix('0')
        .filter(|r| r.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(s)
}

/// Where a live game is — "P2 9:14", "P1 INT", "OT 3:12", "2OT 0:42", "SO".
/// Empty unless live.
fn live_label(g: &RawScoreGame) -> String {
    if !matches!(g.game_state.as_str(), "LIVE" | "CRIT") {
        return String::new();
    }
    let p = &g.period;
    let period = match p.period_type.as_str() {
        "SO" => return "SO".to_string(),
        // Playoff overtime runs on: period 5 is the second OT.
        "OT" if p.number > 4 => format!("{}OT", p.number - 3),
        "OT" => "OT".to_string(),
        _ => format!("P{}", p.number),
    };
    if g.clock.in_intermission {
        format!("{period} INT")
    } else {
        format!("{period} {}", trim_clock(&g.clock.time_remaining))
    }
}

fn parse_live(r: &ScoreResp) -> Vec<LiveUpdate> {
    r.games
        .iter()
        .map(|g| LiveUpdate {
            sport: Sport::Nhl,
            id: g.id,
            status: status_of(&g.game_state, &g.schedule_state),
            score_a: g.away_team.score,
            score_b: g.home_team.score,
            detail: live_label(g),
        })
        .collect()
}

/// Live state of every game on `day` — the NHL's game date, which is the
/// US-Eastern start date — for the live fast lane. One small request.
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body does not
/// deserialize into the expected shape.
pub async fn fetch_live(
    client: &reqwest::Client,
    day: Date,
) -> Result<Vec<LiveUpdate>, reqwest::Error> {
    let url = format!("{BASE}/score/{day}");
    let r: ScoreResp = client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(parse_live(&r))
}

// ----- Standings -------------------------------------------------------------

#[derive(Deserialize)]
struct StandingsResp {
    #[serde(default)]
    standings: Vec<RawStanding>,
}

#[derive(Deserialize, Default)]
struct RawStanding {
    #[serde(rename = "teamName", default)]
    team_name: LangStr,
    #[serde(rename = "divisionName", default)]
    division_name: String,
    #[serde(rename = "divisionSequence", default)]
    division_sequence: i32,
    #[serde(default)]
    points: i32,
    #[serde(default)]
    wins: i32,
    #[serde(default)]
    losses: i32,
    #[serde(rename = "otLosses", default)]
    ot_losses: i32,
}

/// Display order + a stable table id for an NHL division (Eastern then Western).
fn division_meta(name: &str) -> Option<(i32, i64)> {
    match name {
        "Atlantic" => Some((0, 300)),
        "Metropolitan" => Some((1, 301)),
        "Central" => Some((2, 302)),
        "Pacific" => Some((3, 303)),
        _ => None,
    }
}

/// Build one [`EventInfo`] (standings table) per division from the flat 32-team
/// list, ordered Eastern (Atlantic, Metropolitan) then Western (Central, Pacific).
fn divisions_from(resp: StandingsResp) -> Vec<EventInfo> {
    use std::collections::HashMap;
    let mut by_div: HashMap<String, Vec<RawStanding>> = HashMap::new();
    for t in resp.standings {
        by_div.entry(t.division_name.clone()).or_default().push(t);
    }
    let mut divisions: Vec<(i32, EventInfo)> = by_div
        .into_iter()
        .filter_map(|(name, mut teams)| {
            let (order, id) = division_meta(&name)?;
            teams.sort_by_key(|t| t.division_sequence);
            let rows = teams
                .into_iter()
                .map(|t| StandingRow {
                    rank: t.division_sequence,
                    team: t.team_name.default,
                    wins: t.wins,
                    losses: t.losses,
                    // OT losses ride the "ties" slot → rendered as W-L-OTL.
                    ties: t.ot_losses,
                    game_wins: 0,
                    game_losses: 0,
                    // The last column shows championship points for NHL.
                    gb: t.points.to_string(),
                })
                .collect();
            Some((
                order,
                EventInfo {
                    event: "NHL".to_string(),
                    tournament_id: id,
                    stage: name,
                    sport: Sport::Nhl,
                    standings: rows,
                    rounds: Vec::new(),
                    swiss: Vec::new(),
                },
            ))
        })
        .collect();
    divisions.sort_by_key(|(order, _)| *order);
    divisions.into_iter().map(|(_, e)| e).collect()
}

/// Fetch the current NHL standings, one table per division. Keyless, like MLB.
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body
/// does not deserialize into the expected shape.
pub async fn fetch_standings(client: &reqwest::Client) -> Result<Vec<EventInfo>, reqwest::Error> {
    let url = format!("{BASE}/standings/now");
    let resp: StandingsResp = client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(divisions_from(resp))
}

// ---- Box score raw structs -------------------------------------------------

#[derive(Deserialize, Default)]
struct NameDefault {
    #[serde(default)]
    default: String,
}
#[derive(Deserialize, Default)]
struct PeriodDescriptor {
    #[serde(default)]
    number: i64,
    #[serde(default, rename = "periodType")]
    period_type: String,
}

// ----- Playoff bracket -------------------------------------------------------
//
// The NHL Web API exposes a ready-made bracket: one object per series with its
// round (`playoffRound`), a stable `seriesLetter` (A–H first round, I–L second,
// M/N conference finals, O the Cup final), each seed's team and games won, and the
// winner id. Letters A–D / I–J / M are one conference, E–H / K–L / N the other;
// which is East vs West comes from the conference-final titles. Feeders fall out
// of the standard lettered tree (A&B → I, …) so the shared builder derives them.

#[derive(Deserialize, Default)]
struct BracketResp {
    #[serde(default)]
    series: Vec<BracketSeries>,
}

#[derive(Deserialize, Default)]
struct BracketSeries {
    #[serde(rename = "seriesLetter", default)]
    letter: String,
    #[serde(rename = "seriesTitle", default)]
    title: String,
    #[serde(rename = "playoffRound", default)]
    round: i64,
    #[serde(rename = "topSeedWins", default)]
    top_wins: i64,
    #[serde(rename = "bottomSeedWins", default)]
    bottom_wins: i64,
    #[serde(rename = "winningTeamId", default)]
    winner_id: i64,
    #[serde(rename = "topSeedTeam", default)]
    top: BracketTeam,
    #[serde(rename = "bottomSeedTeam", default)]
    bottom: BracketTeam,
}

#[derive(Deserialize, Default)]
struct BracketTeam {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    abbrev: String,
    #[serde(rename = "commonName", default)]
    common_name: NameDefault,
}

impl BracketTeam {
    /// Short bracket label ("Maple Leafs"), falling back to the abbreviation.
    fn label(&self) -> String {
        if self.common_name.default.is_empty() {
            self.abbrev.clone()
        } else {
            self.common_name.default.clone()
        }
    }
}

/// The NHL playoff bracket for a season (empty off-season / before the playoffs).
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body
/// does not deserialize into the expected shape.
pub async fn fetch_bracket(
    client: &reqwest::Client,
    year: i32,
) -> Result<Vec<BracketRound>, reqwest::Error> {
    let url = format!("{BASE}/playoff-bracket/{year}");
    let resp: BracketResp = client
        .get(&url)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(nhl_bracket(&resp.series))
}

fn nhl_round_title(round: i64) -> String {
    match round {
        1 => "First Round",
        2 => "Second Round",
        3 => "Conference Finals",
        _ => "Stanley Cup Final",
    }
    .to_string()
}

/// Assemble NHL bracket series into rounds. Every series in each round contributes
/// — including ones not yet seeded, which render as empty/TBD boxes — and the letter
/// order within each round places matches so the standard tree connects them.
// Two conversions, both bounded by the shape of a playoff bracket: `round` runs
// 1..=4 (the loop literal), and `i % half_size` is under half the series in one
// round — eight at most, in the first.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn nhl_bracket(series: &[BracketSeries]) -> Vec<BracketRound> {
    if series.is_empty() {
        return Vec::new();
    }
    // Is the alphabetically-first conference-final half the Eastern one? (Letters
    // M/N are the two conference finals; M is the first half.)
    let first_half_is_east = {
        let mut finals: Vec<&BracketSeries> = series.iter().filter(|s| s.round == 3).collect();
        finals.sort_by(|a, b| a.letter.cmp(&b.letter));
        !matches!(finals.first(), Some(f) if f.title.to_lowercase().contains("west"))
    };

    let mut raws: Vec<RawSeries> = Vec::new();
    for round in 1..=4 {
        let mut in_round: Vec<&BracketSeries> =
            series.iter().filter(|s| s.round == round).collect();
        in_round.sort_by(|a, b| a.letter.cmp(&b.letter));
        let half_size = in_round.len().div_ceil(2).max(1);
        for (i, s) in in_round.iter().enumerate() {
            let (section, slot) = if round == 4 {
                ("final".to_string(), 0)
            } else {
                let first_half = i < half_size;
                let east = first_half == first_half_is_east;
                let sec = if east { "east" } else { "west" };
                (sec.to_string(), (i % half_size) as u32)
            };
            let winner = if s.winner_id != 0 && s.winner_id == s.top.id {
                "a"
            } else if s.winner_id != 0 && s.winner_id == s.bottom.id {
                "b"
            } else {
                ""
            };
            raws.push(RawSeries {
                section,
                round: (round - 1) as u32,
                slot,
                round_title: nhl_round_title(round),
                team_a: s.top.label(),
                team_b: s.bottom.label(),
                score_a: Some(s.top_wins),
                score_b: Some(s.bottom_wins),
                winner: winner.to_string(),
                match_id: 0, // the bracket endpoint carries no per-game id to link
                feed: [None, None],
            });
        }
    }
    bracket_build::build(&raws)
}

// ---- landing ----
#[derive(Deserialize, Default)]
pub struct RawLanding {
    #[serde(default, rename = "awayTeam")]
    away_team: RawNhlTeam,
    #[serde(default, rename = "homeTeam")]
    home_team: RawNhlTeam,
    #[serde(default)]
    summary: RawSummary,
    #[serde(default, rename = "gameState")]
    game_state: String,
}

/// True once the landing document is the game's final record.
#[must_use]
pub fn landing_is_final(l: &RawLanding) -> bool {
    matches!(l.game_state.as_str(), "OFF" | "FINAL")
}
#[derive(Deserialize, Default)]
struct RawNhlTeam {
    #[serde(default)]
    abbrev: String,
    #[serde(default, rename = "commonName")]
    common_name: NameDefault,
    #[serde(default, rename = "placeName")]
    place_name: NameDefault,
    #[serde(default)]
    score: i64,
}
impl RawNhlTeam {
    /// Full display name ("Dallas Stars"); falls back to the abbrev when the
    /// place/common names are absent.
    fn full_name(&self) -> String {
        match (
            self.place_name.default.trim(),
            self.common_name.default.trim(),
        ) {
            (place, common) if !place.is_empty() && !common.is_empty() => {
                format!("{place} {common}")
            }
            (_, common) if !common.is_empty() => common.to_string(),
            _ => self.abbrev.clone(),
        }
    }
}
#[derive(Deserialize, Default)]
struct RawSummary {
    #[serde(default)]
    scoring: Vec<RawScoringPeriod>,
    #[serde(default)]
    penalties: Vec<RawPenaltyPeriod>,
    #[serde(default, rename = "threeStars")]
    three_stars: Vec<RawStar>,
}
#[derive(Deserialize, Default)]
struct RawScoringPeriod {
    #[serde(default, rename = "periodDescriptor")]
    period: PeriodDescriptor,
    #[serde(default)]
    goals: Vec<RawGoal>,
}
#[derive(Deserialize, Default)]
struct RawPenaltyPeriod {
    #[serde(default, rename = "periodDescriptor")]
    period: PeriodDescriptor,
    #[serde(default)]
    penalties: Vec<RawPenalty>,
}
#[derive(Deserialize, Default)]
struct RawPenalty {
    #[serde(default, rename = "timeInPeriod")]
    time_in_period: String,
    #[serde(default)]
    duration: i64,
    #[serde(default, rename = "descKey")]
    desc_key: String,
    #[serde(default, rename = "teamAbbrev")]
    team_abbrev: TeamAbbrev,
    #[serde(default, rename = "committedByPlayer")]
    committed_by: Option<RawPenaltyPlayer>,
}
#[derive(Deserialize, Default)]
struct RawPenaltyPlayer {
    #[serde(default, rename = "firstName")]
    first_name: NameDefault,
    #[serde(default, rename = "lastName")]
    last_name: NameDefault,
}
#[derive(Deserialize, Default)]
struct RawGoal {
    #[serde(default, rename = "timeInPeriod")]
    time_in_period: String,
    #[serde(default, rename = "teamAbbrev")]
    team_abbrev: TeamAbbrev,
    #[serde(default, rename = "firstName")]
    first_name: NameDefault,
    #[serde(default, rename = "lastName")]
    last_name: NameDefault,
    #[serde(default)]
    assists: Vec<RawAssist>,
    #[serde(default, rename = "strength")]
    strength: String,
}
#[derive(Deserialize, Default)]
struct TeamAbbrev {
    #[serde(default)]
    default: String,
}
#[derive(Deserialize, Default)]
struct RawAssist {
    #[serde(default, rename = "firstName")]
    first_name: NameDefault,
    #[serde(default, rename = "lastName")]
    last_name: NameDefault,
}
#[derive(Deserialize, Default)]
struct RawStar {
    #[serde(default)]
    star: i64,
    /// Keys a goalie star to its box-score row, which carries the saves.
    #[serde(default, rename = "playerId")]
    player_id: i64,
    #[serde(default)]
    name: NameDefault,
    #[serde(default, rename = "teamAbbrev")]
    team_abbrev: String,
    #[serde(default)]
    position: String,
    #[serde(default)]
    goals: i64,
    #[serde(default)]
    assists: i64,
    /// A goalie star's only stat line here besides GAA — the NHL sends no saves
    /// with a star, so those come from the box score (see `to_box_score`).
    #[serde(default, rename = "savePctg")]
    save_pctg: f64,
}

// ---- right-rail ----
#[derive(Deserialize, Default)]
pub struct RawRightRail {
    #[serde(default)]
    linescore: RawLine,
    #[serde(default, rename = "teamGameStats")]
    team_game_stats: Vec<RawTgs>,
}
#[derive(Deserialize, Default)]
struct RawLine {
    #[serde(default, rename = "byPeriod")]
    by_period: Vec<RawLinePeriod>,
}
#[derive(Deserialize, Default)]
struct RawLinePeriod {
    #[serde(default, rename = "periodDescriptor")]
    period: PeriodDescriptor,
    #[serde(default)]
    away: i64,
    #[serde(default)]
    home: i64,
}
#[derive(Deserialize, Default)]
struct RawTgs {
    #[serde(default)]
    category: String,
    // awayValue/homeValue are sometimes a number, sometimes a string ("24/52",
    // "0/3") — capture as serde_json::Value and render with `val_str` below.
    #[serde(default, rename = "awayValue")]
    away_value: serde_json::Value,
    #[serde(default, rename = "homeValue")]
    home_value: serde_json::Value,
}

// ---- boxscore ----
#[derive(Deserialize, Default)]
pub struct RawNhlBox {
    #[serde(default, rename = "playerByGameStats")]
    players: RawPbg,
}
#[derive(Deserialize, Default)]
struct RawPbg {
    #[serde(default, rename = "awayTeam")]
    away: RawPbgTeam,
    #[serde(default, rename = "homeTeam")]
    home: RawPbgTeam,
}
#[derive(Deserialize, Default)]
struct RawPbgTeam {
    #[serde(default)]
    forwards: Vec<RawSkater>,
    #[serde(default)]
    defense: Vec<RawSkater>,
    #[serde(default)]
    goalies: Vec<RawGoalie>,
}
#[derive(Deserialize, Default)]
struct RawSkater {
    #[serde(rename = "playerId")]
    player_id: Option<i64>,
    #[serde(default)]
    name: NameDefault,
    #[serde(default)]
    position: String,
    #[serde(default)]
    goals: i64,
    #[serde(default)]
    assists: i64,
    #[serde(default)]
    points: i64,
    #[serde(default, rename = "plusMinus")]
    plus_minus: i64,
    #[serde(default)]
    sog: i64,
    #[serde(default)]
    hits: i64,
    #[serde(default, rename = "blockedShots")]
    blocked: i64,
    #[serde(default)]
    pim: i64,
    #[serde(default)]
    toi: String,
}
#[derive(Deserialize, Default)]
struct RawGoalie {
    #[serde(default, rename = "playerId")]
    player_id: i64,
    #[serde(default)]
    name: NameDefault,
    #[serde(default, rename = "saveShotsAgainst")]
    save_shots_against: String, // "31/33"
    #[serde(default, rename = "goalsAgainst")]
    goals_against: i64,
    #[serde(default)]
    toi: String,
}

/// Render an NHL right-rail stat value (number or string like "24/52", 0.538).
fn val_str(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => {
            // Percentages come as a 0..1 float; show whole numbers plainly.
            if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 {
                    format!("{f}")
                } else {
                    format!("{:.1}%", f * 100.0)
                }
            } else {
                n.to_string()
            }
        }
        _ => String::new(),
    }
}

/// Fetch a game's landing (summary/scoring/stars), right-rail (linescore + team
/// stats), and boxscore (per-player stats) — three keyless calls.
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body
/// does not deserialize into the expected shape.
pub async fn fetch_box_score(
    client: &reqwest::Client,
    game_id: i64,
) -> Result<(RawLanding, RawRightRail, RawNhlBox), reqwest::Error> {
    let landing = client
        .get(format!("{BASE}/gamecenter/{game_id}/landing"))
        .send()
        .await?
        .error_for_status()?
        .json::<RawLanding>()
        .await?;
    let rr = client
        .get(format!("{BASE}/gamecenter/{game_id}/right-rail"))
        .send()
        .await?
        .error_for_status()?
        .json::<RawRightRail>()
        .await?;
    let bs = client
        .get(format!("{BASE}/gamecenter/{game_id}/boxscore"))
        .send()
        .await?
        .error_for_status()?
        .json::<RawNhlBox>()
        .await?;
    Ok((landing, rr, bs))
}

fn period_label(p: &PeriodDescriptor) -> String {
    match p.period_type.as_str() {
        "OT" => "OT".to_string(),
        "SO" => "SO".to_string(),
        _ => p.number.to_string(),
    }
}

/// "MM:SS" as seconds; an unparseable clock sorts first.
fn clock_secs(clock: &str) -> i64 {
    let (m, s) = clock.split_once(':').unwrap_or(("0", "0"));
    m.parse::<i64>().unwrap_or(0) * 60 + s.parse::<i64>().unwrap_or(0)
}

fn skater_table(abbrev: &str, team: &RawPbgTeam) -> PlayerTable {
    let rows = team
        .forwards
        .iter()
        .chain(team.defense.iter())
        .map(|s| PlayerRow {
            name: s.name.default.clone(),
            player_id: s.player_id.filter(|id| *id > 0),
            note: s.position.clone(),
            values: vec![
                s.goals.to_string(),
                s.assists.to_string(),
                s.points.to_string(),
                format!("{:+}", s.plus_minus),
                s.sog.to_string(),
                s.hits.to_string(),
                s.blocked.to_string(),
                s.pim.to_string(),
                s.toi.clone(),
            ],
        })
        .collect();
    PlayerTable {
        title: format!("Skaters — {abbrev}"),
        team: abbrev.to_string(),
        columns: ["G", "A", "P", "+/-", "SOG", "HITS", "BLK", "PIM", "TOI"]
            .map(String::from)
            .to_vec(),
        rows,
    }
}

fn goalie_table(abbrev: &str, team: &RawPbgTeam) -> PlayerTable {
    let rows = team
        .goalies
        .iter()
        .map(|g| {
            let (sv, sa) = g
                .save_shots_against
                .split_once('/')
                .map_or_default(|(a, b)| (a.to_string(), b.to_string()));
            PlayerRow {
                name: g.name.default.clone(),
                player_id: (g.player_id > 0).then_some(g.player_id),
                note: String::new(),
                values: vec![sa, sv, g.goals_against.to_string(), g.toi.clone()],
            }
        })
        .collect();
    PlayerTable {
        title: format!("Goalies — {abbrev}"),
        team: abbrev.to_string(),
        columns: ["SA", "SV", "GA", "TOI"].map(String::from).to_vec(),
        rows,
    }
}

/// Normalize a game's landing + right-rail + boxscore into the shared `BoxScore`.
#[must_use]
// A flat procedure: long because it has many steps, not because it nests.
// A reviewer is the right check on that, not a line count.
#[allow(clippy::too_many_lines)]
pub fn to_box_score(landing: &RawLanding, rr: &RawRightRail, bs: &RawNhlBox) -> BoxScore {
    let (aw, hm) = (&landing.away_team, &landing.home_team);

    // Line: goals by period + G / SOG totals.
    let segments: Vec<String> = rr
        .linescore
        .by_period
        .iter()
        .map(|p| period_label(&p.period))
        .collect();
    let sog = rr.team_game_stats.iter().find(|t| t.category == "sog");
    let totals = vec![
        StatPair {
            label: "G".into(),
            away: aw.score.to_string(),
            home: hm.score.to_string(),
            away_share: None,
        },
        StatPair {
            label: "SOG".into(),
            away: sog.map_or_default(|t| val_str(&t.away_value)),
            home: sog.map_or_default(|t| val_str(&t.home_value)),
            away_share: None,
        },
    ];
    let line = LineScore {
        segments,
        away: LineRow {
            team: aw.full_name(),
            abbrev: aw.abbrev.clone(),
            segment_values: rr
                .linescore
                .by_period
                .iter()
                .map(|p| p.away.to_string())
                .collect(),
            total: aw.score.to_string(),
        },
        home: LineRow {
            team: hm.full_name(),
            abbrev: hm.abbrev.clone(),
            segment_values: rr
                .linescore
                .by_period
                .iter()
                .map(|p| p.home.to_string())
                .collect(),
            total: hm.score.to_string(),
        },
        totals,
        regulation: 0,
    };

    // Team stats comparison.
    let label_for = |cat: &str| -> Option<&'static str> {
        Some(match cat {
            "sog" => "Shots",
            "faceoffWinningPctg" => "Faceoff %",
            "powerPlay" => "Power play",
            "pim" => "Penalty minutes",
            "hits" => "Hits",
            "blockedShots" => "Blocked shots",
            "giveaways" => "Giveaways",
            "takeaways" => "Takeaways",
            _ => return None,
        })
    };
    let team_stats = rr
        .team_game_stats
        .iter()
        .filter_map(|t| {
            let label = label_for(&t.category)?;
            let (a, h) = (val_str(&t.away_value), val_str(&t.home_value));
            Some(StatPair {
                away_share: stat_share(&a, &h),
                label: label.into(),
                away: a,
                home: h,
            })
        })
        .collect();

    // Three stars → leaders.
    let leaders = landing
        .summary
        .three_stars
        .iter()
        .map(|s| {
            let line = if s.position == "G" {
                // The star itself carries no saves; its box-score row does.
                let saves = bs
                    .players
                    .away
                    .goalies
                    .iter()
                    .chain(&bs.players.home.goalies)
                    .find(|g| g.player_id == s.player_id)
                    .and_then(|g| g.save_shots_against.split_once('/'))
                    .map(|(sv, _)| sv);
                match saves {
                    Some(sv) => format!("{sv} SV, {:.3} SV%", s.save_pctg),
                    None => format!("{:.3} SV%", s.save_pctg),
                }
            } else {
                format!("{}G {}A", s.goals, s.assists)
            };
            LeaderCard {
                name: s.name.default.clone(),
                player_id: (s.player_id > 0).then_some(s.player_id),
                team: s.team_abbrev.clone(),
                category: format!("★{}", s.star),
                line,
            }
        })
        .collect();

    // Player tables.
    let player_tables = vec![
        skater_table(&aw.abbrev, &bs.players.away),
        goalie_table(&aw.abbrev, &bs.players.away),
        skater_table(&hm.abbrev, &bs.players.home),
        goalie_table(&hm.abbrev, &bs.players.home),
    ];

    // Goals and penalties in one list, by period then clock; a goal sorts ahead of
    // a penalty at the same instant.
    let mut keyed: Vec<((i64, i64, u8), ScoreEvent)> = Vec::new();
    for per in &landing.summary.scoring {
        let seg = period_label(&per.period);
        for g in &per.goals {
            let assists: Vec<String> = g
                .assists
                .iter()
                .map(|a| format!("{} {}", a.first_name.default, a.last_name.default))
                .collect();
            let tail = match assists.len() {
                0 => String::new(),
                1 => format!(", assist {}", assists[0]),
                _ => format!(", assists {}", assists.join(", ")),
            };
            let desc = format!(
                "Goal: {} {} ({}){tail}",
                g.first_name.default, g.last_name.default, g.strength
            );
            keyed.push((
                (per.period.number, clock_secs(&g.time_in_period), 0),
                ScoreEvent {
                    segment: seg.clone(),
                    clock: g.time_in_period.clone(),
                    team: g.team_abbrev.default.clone(),
                    kind: "goal".into(),
                    description: desc,
                },
            ));
        }
    }
    for per in &landing.summary.penalties {
        let seg = period_label(&per.period);
        for p in &per.penalties {
            let who = p.committed_by.as_ref().map_or(String::new(), |w| {
                format!(" {} {},", w.first_name.default, w.last_name.default)
            });
            let mins = if p.duration > 0 {
                format!(", {} min", p.duration)
            } else {
                String::new()
            };
            let desc = format!("Penalty:{who} {}{mins}", p.desc_key.replace('-', " "));
            keyed.push((
                (per.period.number, clock_secs(&p.time_in_period), 1),
                ScoreEvent {
                    segment: seg.clone(),
                    clock: p.time_in_period.clone(),
                    team: p.team_abbrev.default.clone(),
                    kind: "penalty".into(),
                    description: desc,
                },
            ));
        }
    }
    keyed.sort_by_key(|(k, _)| *k);
    let timeline = keyed.into_iter().map(|(_, e)| e).collect();

    BoxScore {
        line: Some(line),
        team_stats,
        leaders,
        player_tables,
        timeline,
        games: Vec::new(),
        unavailable: false,
        pending: false,
    }
}

#[cfg(all(test, feature = "ssr"))]
mod boxscore_tests {
    use super::*;

    /// UTA @ NYR, 2026-10-04 (game 2026020036), trimmed to the fields that matter:
    /// the landing's goalie star carries `savePctg` but no saves — the NHL never
    /// sends them there — so the count has to come from the box score's goalie row.
    #[test]
    fn a_goalie_star_shows_saves_from_the_box_score() {
        let landing: RawLanding = serde_json::from_str(
            r#"{"summary":{"threeStars":[{"star":3,"playerId":8478048,
                "teamAbbrev":"NYR","position":"G","name":{"default":"I. Shesterkin"},
                "goalsAgainstAverage":2.0,"savePctg":0.933}]}}"#,
        )
        .unwrap();
        let bs: RawNhlBox = serde_json::from_str(
            r#"{"playerByGameStats":{"homeTeam":{"goalies":[
                {"playerId":8478048,"name":{"default":"I. Shesterkin"},
                 "saveShotsAgainst":"28/30","goalsAgainst":2,"toi":"59:58"},
                {"playerId":8482193,"name":{"default":"D. Garand"},
                 "saveShotsAgainst":"0/0","goalsAgainst":0,"toi":"00:00"}]}}}"#,
        )
        .unwrap();
        let out = to_box_score(&landing, &RawRightRail::default(), &bs);
        assert_eq!(out.leaders[0].line, "28 SV, 0.933 SV%");

        // A star the box score doesn't list: no count, rather than a made-up 0.
        let none = to_box_score(&landing, &RawRightRail::default(), &RawNhlBox::default());
        assert_eq!(none.leaders[0].line, "0.933 SV%");
    }

    #[test]
    fn nhl_to_box_score_maps_line_stats_stars_and_players() {
        let landing: RawLanding =
            serde_json::from_str(include_str!("testdata/nhl_landing_2025021301.json")).unwrap();
        let rr: RawRightRail =
            serde_json::from_str(include_str!("testdata/nhl_rightrail_2025021301.json")).unwrap();
        let bs: RawNhlBox =
            serde_json::from_str(include_str!("testdata/nhl_boxscore_2025021301.json")).unwrap();
        let out = to_box_score(&landing, &rr, &bs);

        let line = out.line.expect("line score");
        assert!(line.segments.len() >= 3, "at least three periods");

        // Team-stat comparison includes Shots with a computed lead share.
        let shots = out
            .team_stats
            .iter()
            .find(|s| s.label == "Shots")
            .expect("Shots row");
        assert!(shots.away_share.is_some());

        // Three stars → leaders.
        assert!(!out.leaders.is_empty(), "three stars yield leaders");

        // Skater + goalie tables per team (4 total).
        assert_eq!(out.player_tables.len(), 4);
        assert!(
            out.player_tables
                .iter()
                .any(|t| t.title.starts_with("Skaters"))
        );
        assert!(
            out.player_tables
                .iter()
                .any(|t| t.title.starts_with("Goalies"))
        );
        let skaters = out
            .player_tables
            .iter()
            .find(|t| t.title.starts_with("Skaters"))
            .unwrap();
        assert!(!skaters.rows.is_empty(), "skater rows populated");
        // The display name is abbreviated; the upstream ID must survive caching
        // so the first row still links to the correct player.
        assert_eq!(
            serde_json::to_value(&skaters.rows[0]).unwrap()["player_id"],
            8_480_840
        );
        assert_eq!(
            skaters.rows[0].values.len(),
            skaters.columns.len(),
            "row aligns to columns"
        );

        let goalies = out
            .player_tables
            .iter()
            .find(|t| t.title.starts_with("Goalies"))
            .unwrap();
        assert!(!goalies.rows.is_empty(), "goalie rows populated");
        assert_eq!(
            goalies.rows[0].values.len(),
            goalies.columns.len(),
            "goalie row aligns to columns"
        );

        // Goals timeline populated for a finished game.
        assert!(!out.timeline.is_empty(), "scoring timeline populated");
        assert!(!out.unavailable);
    }

    #[test]
    fn nhl_timeline_merges_goals_and_penalties_in_order() {
        let landing: RawLanding =
            serde_json::from_str(include_str!("testdata/nhl_landing_2025021301.json")).unwrap();
        let out = to_box_score(&landing, &RawRightRail::default(), &RawNhlBox::default());
        let rows: Vec<(&str, &str, &str, &str)> = out
            .timeline
            .iter()
            .map(|e| {
                (
                    e.segment.as_str(),
                    e.clock.as_str(),
                    e.team.as_str(),
                    e.kind.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows.len(),
            13,
            "7 goals (one in the shootout) and 6 penalties"
        );
        assert_eq!(rows[0], ("1", "02:19", "DAL", "goal"));
        assert_eq!(rows[1], ("1", "09:08", "DAL", "penalty"));
        assert_eq!(rows[4], ("2", "02:24", "BUF", "penalty"));
        assert_eq!(rows[11], ("OT", "02:36", "DAL", "penalty"));
        assert_eq!(rows[12], ("SO", "00:00", "DAL", "goal"));
        assert_eq!(
            out.timeline[0].description,
            "Goal: Mavrik Bourque (ev), assists Esa Lindell, Ilya Lyubushkin"
        );
        assert_eq!(
            out.timeline[1].description,
            "Penalty: Radek Faksa, high sticking, 2 min"
        );
        assert_eq!(
            out.timeline[10].description,
            "Penalty: Conor Timmins, delaying game puck over glass, 2 min"
        );
        assert_eq!(
            out.timeline[5].description,
            "Goal: Zach Benson (sh), assist Tyson Kozak"
        );
    }

    #[test]
    fn a_penalty_without_a_player_names_only_the_infraction() {
        let landing: RawLanding = serde_json::from_str(
            r#"{"summary":{"penalties":[{"periodDescriptor":{"number":2,"periodType":"REG"},
                "penalties":[{"timeInPeriod":"05:00","duration":2,"descKey":"too-many-men-on-the-ice",
                "teamAbbrev":{"default":"NYI"}}]}]}}"#,
        )
        .unwrap();
        let out = to_box_score(&landing, &RawRightRail::default(), &RawNhlBox::default());
        assert_eq!(
            out.timeline[0].description,
            "Penalty: too many men on the ice, 2 min"
        );
    }

    #[test]
    fn landing_is_final_reads_the_game_state() {
        let final_: RawLanding =
            serde_json::from_str(include_str!("testdata/nhl_landing_2025021301.json")).unwrap();
        assert!(landing_is_final(&final_));
        let live: RawLanding = serde_json::from_str(r#"{"gameState":"LIVE"}"#).unwrap();
        assert!(!landing_is_final(&live));
        let crit: RawLanding = serde_json::from_str(r#"{"gameState":"CRIT"}"#).unwrap();
        assert!(!landing_is_final(&crit));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live smoke test — `cargo test --features ssr -- --ignored nhl_live_bracket
    /// --nocapture`. Prints the assembled bracket; asserts the two conferences feed
    /// the Cup final.
    #[tokio::test]
    #[ignore = "hits the live NHL API"]
    async fn nhl_live_bracket() {
        let client = reqwest::Client::new();
        let rounds = fetch_bracket(&client, 2025).await.unwrap();
        for r in &rounds {
            println!("[{}] {} ({} series)", r.section, r.title, r.matches.len());
            for (i, m) in r.matches.iter().enumerate() {
                println!(
                    "   {i}: {} {:?} vs {} {:?} win={} feeders={:?}",
                    m.team_a, m.score_a, m.team_b, m.score_b, m.winner, m.feeders
                );
            }
        }
        assert!(!rounds.is_empty(), "{rounds:?}");
        let sections: Vec<&str> = rounds.iter().map(|r| r.section.as_str()).collect();
        assert!(sections.contains(&"east") && sections.contains(&"west"));
        assert!(rounds.iter().any(|r| r.section == "final"));
    }

    #[test]
    fn nhl_live_labels() {
        let g = |state: &str, n: i64, kind: &str, clock: &str, int: bool| RawScoreGame {
            id: 1,
            game_state: state.into(),
            schedule_state: "OK".into(),
            away_team: RawTeam::default(),
            home_team: RawTeam::default(),
            period: PeriodDescriptor {
                number: n,
                period_type: kind.into(),
            },
            clock: RawClock {
                time_remaining: clock.into(),
                in_intermission: int,
            },
        };
        assert_eq!(live_label(&g("LIVE", 2, "REG", "09:14", false)), "P2 9:14");
        assert_eq!(live_label(&g("LIVE", 2, "REG", "00:14", false)), "P2 0:14");
        assert_eq!(live_label(&g("LIVE", 1, "REG", "12:29", true)), "P1 INT");
        assert_eq!(live_label(&g("CRIT", 4, "OT", "03:12", false)), "OT 3:12");
        assert_eq!(live_label(&g("LIVE", 5, "OT", "00:42", false)), "2OT 0:42");
        assert_eq!(live_label(&g("LIVE", 5, "SO", "00:00", false)), "SO");
        assert_eq!(live_label(&g("OFF", 3, "REG", "00:00", false)), "");
    }

    /// Captured 2026-10-05 01:51Z: two finals, two games in the 1st/2nd
    /// intermission, and CGY @ SEA with 14 s left in the 2nd.
    #[test]
    fn parses_live_updates_from_a_captured_score_day() {
        let r: ScoreResp =
            serde_json::from_str(include_str!("testdata/nhl_score_live_20261004.json")).unwrap();
        let u = |id, status, a, b, d: &str| LiveUpdate {
            sport: Sport::Nhl,
            id,
            status,
            score_a: Some(a),
            score_b: Some(b),
            detail: d.into(),
        };
        let (live, fin) = (MatchStatus::Live, MatchStatus::Finished);
        assert_eq!(
            parse_live(&r),
            [
                u(2_026_020_035, fin, 3, 2, ""),
                u(2_026_020_036, fin, 2, 4, ""),
                u(2_026_020_037, live, 1, 2, "P2 INT"),
                u(2_026_020_038, live, 0, 5, "P2 0:14"),
                u(2_026_020_039, live, 0, 1, "P1 INT"),
            ]
        );
    }

    #[tokio::test]
    #[ignore = "hits the live NHL API"]
    async fn nhl_live_scores() {
        let day = crate::live::et_day(Timestamp::now());
        let ups = fetch_live(&reqwest::Client::new(), day).await.unwrap();
        for u in &ups {
            println!(
                "{} {:?} {:?}-{:?} {}",
                u.id, u.status, u.score_a, u.score_b, u.detail
            );
        }
        assert!(!ups.is_empty(), "no NHL games on {day}");
    }

    fn b(network: &str, market: &str, country: &str, seq: i64) -> RawBroadcast {
        RawBroadcast {
            network: network.into(),
            market: market.into(),
            country: country.into(),
            sequence: seq,
        }
    }

    #[test]
    fn nhl_network_maps_nationals_passes_through_rsn() {
        assert_eq!(nhl_network("ESPN"), "ESPN");
        assert_eq!(nhl_network("TNT"), "TNT");
        assert_eq!(nhl_network("ABC"), "ABC");
        assert_eq!(nhl_network("NHLN"), "NHL Network");
        assert_eq!(nhl_network("SNP"), "Sportsnet");
        assert_eq!(nhl_network("SNW"), "Sportsnet");
        assert_eq!(nhl_network("TVAS"), "TVA Sports");
        assert_eq!(nhl_network("CBC"), "CBC");
        assert_eq!(nhl_network("FDSNSO"), "FDSNSO"); // unknown RSN → raw abbrev
    }

    #[test]
    fn broadcasts_national_us_ca_and_local_rsn() {
        let raw = vec![
            b("NESN", "H", "US", 405),
            b("ESPN", "N", "US", 10),
            b("SNP", "N", "CA", 33),
            b("MSG", "A", "US", 417),
        ];
        let sv = broadcasts(&raw);
        // National first (by sequence): ESPN then Sportsnet, then home, then away.
        assert_eq!(sv[0].name, "ESPN");
        assert!(sv[0].official && sv[0].url.contains("espn.com"));
        assert_eq!(sv[0].tag, "national · TV");
        assert_eq!(sv[1].name, "Sportsnet");
        assert!(sv[1].official && sv[1].url.contains("sportsnet.ca"));
        assert_eq!(sv[1].tag, "national · TV · CA"); // non-US marker
        let home = sv.iter().find(|s| s.name == "NESN").unwrap();
        assert!(!home.official && home.url.is_empty());
        assert_eq!(home.tag, "home · TV");
        assert_eq!(
            sv.iter().find(|s| s.name == "MSG").unwrap().tag,
            "away · TV"
        );
        assert!(sv.iter().all(|s| s.group == "tv"));
    }

    #[test]
    fn broadcasts_dedups_and_empty() {
        // Two ESPN national entries collapse to one; empty input → empty.
        assert_eq!(
            broadcasts(&[b("ESPN", "N", "US", 1), b("ESPN", "N", "US", 2)]).len(),
            1
        );
        let out = broadcasts(&[]);
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn parses_a_scheduled_and_a_final_game() {
        let json = r#"{"gameWeek":[{"date":"2025-10-08","games":[
          {"id":2025020001,"startTimeUTC":"2025-10-08T23:00:00Z","gameState":"FUT",
           "gameScheduleState":"OK","gameType":2,"venueTimezone":"America/Toronto",
           "awayTeam":{"commonName":{"default":"Canadiens"},"placeName":{"default":"Montréal"},"abbrev":"MTL"},
           "homeTeam":{"commonName":{"default":"Maple Leafs"},"placeName":{"default":"Toronto"},"abbrev":"TOR"}},
          {"id":2025020002,"startTimeUTC":"2025-10-09T02:00:00Z","gameState":"OFF",
           "gameScheduleState":"OK","gameType":2,"venueTimezone":"America/Edmonton",
           "awayTeam":{"commonName":{"default":"Flames"},"placeName":{"default":"Calgary"},"abbrev":"CGY","score":2},
           "homeTeam":{"commonName":{"default":"Oilers"},"placeName":{"default":"Edmonton"},"abbrev":"EDM","score":5}}
        ]}]}"#;
        let resp: ScheduleResp = serde_json::from_str(json).unwrap();
        let games: Vec<NormalizedMatch> = resp
            .game_week
            .into_iter()
            .flat_map(|d| d.games)
            .filter_map(to_match)
            .collect();
        assert_eq!(games.len(), 2);
        assert_eq!(games[0].sport, Sport::Nhl);
        assert_eq!(games[0].team_a.label, "Canadiens");
        assert_eq!(games[0].team_b.name, "Toronto Maple Leafs");
        assert_eq!(games[0].status, MatchStatus::Upcoming);
        assert_eq!(games[0].team_a.score, None);
        assert_eq!(games[0].venue_tz.as_deref(), Some("America/Toronto"));
        assert_eq!(games[1].status, MatchStatus::Finished);
        assert_eq!(games[1].team_a.score, Some(2));
        assert_eq!(games[1].team_b.score, Some(5));
    }

    /// Calgary at Los Angeles, postponed on 2025-01-08: the schedule's own fields and values, trimmed.
    #[test]
    fn a_postponed_game_is_canceled_though_its_game_state_is_still_future() {
        let json = r#"{"id":2024020653,"gameType":2,"startTimeUTC":"2025-01-09T03:30:00Z",
           "venueTimezone":"America/Los_Angeles","gameState":"FUT","gameScheduleState":"PPD",
           "awayTeam":{"commonName":{"default":"Flames"},"placeName":{"default":"Calgary"},"abbrev":"CGY"},
           "homeTeam":{"commonName":{"default":"Kings"},"placeName":{"default":"Los Angeles"},"abbrev":"LAK"}}"#;
        let game = to_match(serde_json::from_str(json).unwrap()).unwrap();
        assert_eq!(game.status, MatchStatus::Canceled);
        assert_eq!(status_of("FUT", "CNCL"), MatchStatus::Canceled);
        assert_eq!(status_of("FUT", "OK"), MatchStatus::Upcoming);
    }

    #[test]
    fn schedule_dedup_prefers_rescheduled_game_over_ppd() {
        let week1: ScheduleResp = serde_json::from_str(
            r#"{"gameWeek":[{"games":[
              {"id":2024020653,"gameType":2,"startTimeUTC":"2025-01-09T03:30:00Z",
               "gameState":"FUT","gameScheduleState":"PPD",
               "awayTeam":{"commonName":{"default":"Flames"},"placeName":{"default":"Calgary"},"abbrev":"CGY"},
               "homeTeam":{"commonName":{"default":"Kings"},"placeName":{"default":"Los Angeles"},"abbrev":"LAK"}},
              {"id":2024020700,"gameType":2,"startTimeUTC":"2025-01-11T00:00:00Z",
               "gameState":"FUT","gameScheduleState":"OK",
               "awayTeam":{"commonName":{"default":"Sabres"},"placeName":{"default":"Buffalo"},"abbrev":"BUF"},
               "homeTeam":{"commonName":{"default":"Senators"},"placeName":{"default":"Ottawa"},"abbrev":"OTT"}},
              {"id":2024020701,"gameType":2,"startTimeUTC":"2025-01-10T00:00:00Z",
               "gameState":"FUT","gameScheduleState":"PPD",
               "awayTeam":{"commonName":{"default":"Jets"},"placeName":{"default":"Winnipeg"},"abbrev":"WPG"},
               "homeTeam":{"commonName":{"default":"Wild"},"placeName":{"default":"Minnesota"},"abbrev":"MIN"}}
            ]}]}"#,
        )
        .unwrap();
        let week2: ScheduleResp = serde_json::from_str(
            r#"{"gameWeek":[{"games":[
              {"id":2024020653,"gameType":2,"startTimeUTC":"2025-01-18T03:30:00Z",
               "gameState":"FUT","gameScheduleState":"OK",
               "awayTeam":{"commonName":{"default":"Flames"},"placeName":{"default":"Calgary"},"abbrev":"CGY"},
               "homeTeam":{"commonName":{"default":"Kings"},"placeName":{"default":"Los Angeles"},"abbrev":"LAK"}},
              {"id":2024020700,"gameType":2,"startTimeUTC":"2025-01-19T00:00:00Z",
               "gameState":"FUT","gameScheduleState":"PPD",
               "awayTeam":{"commonName":{"default":"Sabres"},"placeName":{"default":"Buffalo"},"abbrev":"BUF"},
               "homeTeam":{"commonName":{"default":"Senators"},"placeName":{"default":"Ottawa"},"abbrev":"OTT"}},
              {"id":2024020701,"gameType":2,"startTimeUTC":"2025-01-24T01:00:00Z",
               "gameState":"FUT","gameScheduleState":"OK",
               "awayTeam":{"commonName":{"default":"Jets"},"placeName":{"default":"Winnipeg"},"abbrev":"WPG"},
               "homeTeam":{"commonName":{"default":"Wild"},"placeName":{"default":"Minnesota"},"abbrev":"MIN"}}
            ]}]}"#,
        )
        .unwrap();

        let start = "2025-01-08".parse::<Date>().unwrap();
        let end = "2025-01-20".parse::<Date>().unwrap();
        let out = normalize_schedule([week1, week2], start, end);

        let summary: Vec<(i64, MatchStatus, String)> = out
            .iter()
            .map(|m| (m.id, m.status, m.begin_at.to_string()))
            .collect();
        // 2024020653 takes the Jan 18 OK date over Jan 9 PPD; 2024020700 keeps
        // its Jan 11 OK date over a later PPD stub; 2024020701's Jan 24 OK date
        // replaces Jan 10 PPD and is then clipped past `end` (no false Canceled).
        assert_eq!(
            summary,
            [
                (
                    2_024_020_653,
                    MatchStatus::Upcoming,
                    "2025-01-18T03:30:00Z".to_string(),
                ),
                (
                    2_024_020_700,
                    MatchStatus::Upcoming,
                    "2025-01-11T00:00:00Z".to_string(),
                ),
            ]
        );
    }

    #[test]
    fn builds_division_tables_in_order() {
        let json = r#"{"standings":[
          {"teamName":{"default":"Colorado Avalanche"},"divisionName":"Central","divisionSequence":1,"points":121,"wins":55,"losses":16,"otLosses":11},
          {"teamName":{"default":"Carolina Hurricanes"},"divisionName":"Metropolitan","divisionSequence":1,"points":113,"wins":52,"losses":21,"otLosses":9},
          {"teamName":{"default":"Toronto Maple Leafs"},"divisionName":"Atlantic","divisionSequence":1,"points":100,"wins":45,"losses":25,"otLosses":10}
        ]}"#;
        let resp: StandingsResp = serde_json::from_str(json).unwrap();
        let divs = divisions_from(resp);
        // Eastern first: Atlantic, Metropolitan, then Central (Western).
        let names: Vec<&str> = divs.iter().map(|d| d.stage.as_str()).collect();
        assert_eq!(names, ["Atlantic", "Metropolitan", "Central"]);
        let central = divs.iter().find(|d| d.stage == "Central").unwrap();
        assert_eq!(central.standings[0].team, "Colorado Avalanche");
        assert_eq!(central.standings[0].gb, "121"); // points in the last column
        assert_eq!(central.standings[0].ties, 11); // OT losses
        assert_eq!(central.sport, Sport::Nhl);
    }
}
