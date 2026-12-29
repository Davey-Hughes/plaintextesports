//! NFL, NBA, soccer and PWHL schedule and standings from ESPN's keyless public
//! API (`site.api.espn.com`). The leagues share one shape — a scoreboard for the
//! schedule and grouped standings — so this one module serves all of them,
//! parameterized by [`EspnLeague`]. Normalized into the same
//! [`NormalizedMatch`] model as MLB/NHL (two teams, away at home).
//!
//! ESPN doesn't expose a venue IANA timezone, so these games carry no venue-time
//! toggle (like esports); the start time still shows in the viewer's zone.

use crate::bracket_build::{self, RawSeries};
use crate::feed::utc_date;
use crate::feed::{LiveUpdate, NormalizedMatch, NormalizedTeam};
use crate::types::{
    BoxScore, BracketRound, EventInfo, LeaderCard, LineRow, LineScore, MatchStatus, PlayerRow,
    PlayerTable, ScoreEvent, Sport, StandingRow, StatPair, StreamView, stat_share,
};
use jiff::Timestamp;
use jiff::civil::Date;
use serde::Deserialize;
use std::time::Duration;

const SITE: &str = "https://site.api.espn.com/apis/site/v2/sports";
const CORE: &str = "https://site.api.espn.com/apis/v2/sports";

/// One ESPN-backed league (NFL, NBA, a soccer competition or the PWHL) and the
/// bits that differ between them.
#[derive(Debug, PartialEq, Eq)]
pub struct EspnLeague {
    pub sport: Sport,
    pub name: &'static str,
    /// ESPN URL path parts, e.g. ("football", "nfl").
    espn_sport: &'static str,
    league: &'static str,
    /// The standings stat shown in the last table column (its `displayValue`).
    last_stat: &'static str,
    /// The numeric stat the table is ordered by, descending (wins for the North
    /// American leagues, points for soccer).
    rank_stat: &'static str,
    /// Base id for the conference standings tables (id = base + conference index).
    standings_base: i64,
    /// Whether this competition recurs as dated editions rather than one ongoing
    /// season — the World Cup, whose series carries the year so 2026 and 2030 are
    /// distinct events. The seasonal leagues (NFL/NBA/PL) leave their series empty.
    dated_event: bool,
}

pub const NFL: EspnLeague = EspnLeague {
    sport: Sport::Nfl,
    name: "NFL",
    espn_sport: "football",
    league: "nfl",
    last_stat: "winPercent",
    rank_stat: "wins",
    standings_base: 500,
    dated_event: false,
};

pub const NBA: EspnLeague = EspnLeague {
    sport: Sport::Nba,
    name: "NBA",
    espn_sport: "basketball",
    league: "nba",
    last_stat: "gamesBehind",
    rank_stat: "wins",
    standings_base: 400,
    dated_event: false,
};

pub const EPL: EspnLeague = EspnLeague {
    sport: Sport::Soccer,
    name: "Premier League",
    espn_sport: "soccer",
    league: "eng.1",
    // Soccer ranks by points; the table shows W-D-L (draws ride the ties slot).
    last_stat: "points",
    rank_stat: "points",
    standings_base: 700,
    dated_event: false,
};

/// The Professional Women's Hockey League, filed under [`Sport::Nhl`] (Hockey).
pub const PWHL: EspnLeague = EspnLeague {
    sport: Sport::Nhl,
    name: "PWHL",
    espn_sport: "hockey",
    league: "pwhl",
    last_stat: "points",
    rank_stat: "points",
    standings_base: 800,
    dated_event: false,
};

/// The ESPN league whose live games the fast lane polls for a row, if any: the
/// NFL and NBA, and the PWHL among the [`Sport::Nhl`] rows. Other NHL rows go to
/// the NHL API.
#[must_use]
pub fn live_league(sport: Sport, league: &str) -> Option<&'static EspnLeague> {
    match (sport, league) {
        (Sport::Nfl, _) => Some(&NFL),
        (Sport::Nba, _) => Some(&NBA),
        (Sport::Nhl, l) if l == PWHL.name => Some(&PWHL),
        _ => None,
    }
}

pub const WORLD_CUP: EspnLeague = EspnLeague {
    sport: Sport::Soccer,
    name: "World Cup",
    espn_sport: "soccer",
    league: "fifa.world",
    last_stat: "points",
    rank_stat: "points",
    standings_base: 600,
    dated_event: true,
};

/// ESPN's season year for a European league (Aug–May; labelled by start year).
#[must_use]
pub fn european_season(now: Timestamp) -> i32 {
    let d = utc_date(now);
    let y = i32::from(d.year());
    if d.month() >= 7 { y } else { y - 1 }
}

/// ESPN's season year for a league at `now`. NFL labels a season by its start
/// year (Sept–Feb); NBA by its end year (Oct–June).
#[must_use]
pub fn season_year(sport: Sport, now: Timestamp) -> i32 {
    let d = utc_date(now);
    let (y, m) = (i32::from(d.year()), d.month());
    match sport {
        Sport::Nfl => {
            if m >= 9 {
                y
            } else {
                y - 1
            }
        }
        // MLB names a season by its calendar year and plays the postseason
        // (Oct–early Nov) within it — October must not roll forward.
        Sport::Mlb => y,
        // NBA (and anything else ESPN-backed): end-year convention.
        _ => {
            if m >= 10 {
                y + 1
            } else {
                y
            }
        }
    }
}

// ----- Schedule --------------------------------------------------------------

#[derive(Deserialize)]
struct Scoreboard {
    #[serde(default)]
    events: Vec<Event>,
}

#[derive(Deserialize)]
struct Event {
    #[serde(default)]
    id: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    status: Status,
    #[serde(default)]
    competitions: Vec<Competition>,
    /// The season block: `type` distinguishes the round (a numeric stage id for
    /// soccer/NFL/NBA postseasons). Only used by the bracket builders. (The
    /// per-side feeder placeholders live on each competitor's `displayName`.)
    #[serde(default)]
    season: SeasonRef,
    /// The postseason week (NFL: 1 Wild Card … 5 Super Bowl). Bracket builders only.
    #[serde(default)]
    week: WeekRef,
}

#[derive(Deserialize, Default)]
struct SeasonRef {
    #[serde(rename = "type", default)]
    kind: i64,
}

#[derive(Deserialize, Default)]
struct WeekRef {
    #[serde(default)]
    number: i64,
}

#[derive(Deserialize, Default)]
struct Status {
    #[serde(default)]
    r#type: StatusType,
    /// Quarter, 1–4; 5+ is overtime. Live fast lane only.
    #[serde(default)]
    period: i64,
    /// Game clock, e.g. "4:08". Live fast lane only.
    #[serde(rename = "displayClock", default)]
    display_clock: String,
}

#[derive(Deserialize, Default)]
struct StatusType {
    #[serde(default)]
    state: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct Competition {
    #[serde(default)]
    competitors: Vec<Competitor>,
    #[serde(default)]
    venue: Venue,
    #[serde(rename = "geoBroadcasts", default)]
    geo_broadcasts: Vec<GeoBroadcast>,
    /// Round headlines, e.g. "AFC Wild Card Playoffs", "East 1st Round - Game 6",
    /// "NBA Finals". Bracket builders only.
    #[serde(default)]
    notes: Vec<Note>,
    /// The embedded playoff-series summary (NBA: games-won per team, best-of
    /// length, completion). Absent outside a series. Bracket builders only.
    #[serde(default)]
    series: Option<SeriesRef>,
}

#[derive(Deserialize, Default)]
struct Note {
    #[serde(default)]
    headline: String,
}

#[derive(Deserialize, Default)]
struct SeriesRef {
    #[serde(default)]
    completed: bool,
    #[serde(default)]
    competitors: Vec<SeriesCompetitor>,
}

#[derive(Deserialize, Default)]
struct SeriesCompetitor {
    #[serde(default)]
    id: String,
    #[serde(default)]
    wins: i64,
}

#[derive(Deserialize, Default)]
struct GeoBroadcast {
    #[serde(rename = "type", default)]
    kind: GeoKind,
    #[serde(default)]
    market: GeoMarket,
    #[serde(default)]
    media: GeoMedia,
}

#[derive(Deserialize, Default)]
struct GeoKind {
    #[serde(rename = "shortName", default)]
    short_name: String, // "TV" | "Radio" | "Streaming" | …
}

#[derive(Deserialize, Default)]
struct GeoMarket {
    #[serde(rename = "type", default)]
    kind: String, // "National" | "Home" | "Away"
}

#[derive(Deserialize, Default)]
struct GeoMedia {
    #[serde(rename = "shortName", default)]
    short_name: String, // network name
}

#[derive(Deserialize, Default)]
struct Venue {
    #[serde(rename = "fullName", default)]
    full_name: String,
    #[serde(default)]
    address: VenueAddress,
}

#[derive(Deserialize, Default)]
struct VenueAddress {
    #[serde(default)]
    city: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    country: String,
}

impl Venue {
    /// "City, State" (US) or "City, Country", whichever the feed provides.
    fn location(&self) -> String {
        let a = &self.address;
        let region = if a.state.is_empty() {
            &a.country
        } else {
            &a.state
        };
        match (a.city.is_empty(), region.is_empty()) {
            (false, false) => format!("{}, {region}", a.city),
            (false, true) => a.city.clone(),
            _ => String::new(),
        }
    }
}

#[derive(Deserialize)]
struct Competitor {
    #[serde(rename = "homeAway", default)]
    home_away: String,
    #[serde(default)]
    score: String,
    #[serde(default)]
    team: TeamRef,
    /// Whether this side won (set on a finished game/series). Bracket builders only.
    #[serde(default)]
    winner: bool,
}

#[derive(Deserialize, Default)]
struct TeamRef {
    /// ESPN team id (matches `series.competitors[].id`). Bracket builders only.
    #[serde(default)]
    id: String,
    #[serde(rename = "shortDisplayName", default)]
    short_display_name: String,
    #[serde(rename = "displayName", default)]
    display_name: String,
    #[serde(default)]
    abbreviation: String,
    /// Full-size (500px) raster logo URL, e.g.
    /// "<https://a.espncdn.com/i/teamlogos/nba/500/orl.png>".
    #[serde(default)]
    logo: String,
}

impl TeamRef {
    fn label(&self) -> String {
        if self.short_display_name.is_empty() {
            self.abbreviation.clone()
        } else {
            self.short_display_name.clone()
        }
    }
    fn full_name(&self) -> String {
        if self.display_name.is_empty() {
            self.label()
        } else {
            self.display_name.clone()
        }
    }
}

/// ESPN's logos default to 500px; request a small (80px, crisp at 2× DPI) copy
/// through its image combiner so we ship ~5KB, not ~70KB. Empty if not an ESPN
/// team-logo URL.
fn espn_logo(url: &str) -> String {
    match url.find("/i/teamlogos/") {
        Some(i) => format!(
            "https://a.espncdn.com/combiner/i?img={}&h=80&w=80",
            &url[i..]
        ),
        None => String::new(),
    }
}

/// A best-effort IANA timezone for a US/Canada/Mexico venue, from its address —
/// ESPN exposes no tz, so the schedule's venue-time toggle needs this. Covers the
/// host states/cities of the leagues we show (World Cup, NBA, NFL); `None` (no
/// toggle) for anywhere not mapped.
fn venue_tz(city: &str, country: &str) -> Option<&'static str> {
    match country {
        // US venues read "City, State"; the state fixes the zone.
        "USA" => {
            let state = city.rsplit(',').next().map_or_default(str::trim);
            Some(match state {
                "California" | "Washington" | "Oregon" | "Nevada" => "America/Los_Angeles",
                "Arizona" => "America/Phoenix", // no DST
                "Colorado" | "Utah" => "America/Denver",
                "Texas" | "Missouri" | "Illinois" | "Minnesota" | "Wisconsin" | "Louisiana"
                | "Oklahoma" | "Tennessee" | "Kansas" | "Nebraska" => "America/Chicago",
                "Pennsylvania"
                | "Florida"
                | "New Jersey"
                | "New York"
                | "Georgia"
                | "Massachusetts"
                | "Michigan"
                | "Ohio"
                | "North Carolina"
                | "Indiana"
                | "District of Columbia"
                | "Virginia"
                | "South Carolina"
                | "Maryland" => "America/New_York",
                _ => return None,
            })
        }
        "Canada" => Some(match city {
            "Toronto" | "Montreal" | "Ottawa" => "America/Toronto",
            "Vancouver" => "America/Vancouver",
            "Calgary" | "Edmonton" => "America/Edmonton",
            "Winnipeg" => "America/Winnipeg",
            _ => return None,
        }),
        "Mexico" => Some("America/Mexico_City"),
        _ => None,
    }
}

/// Parse an ESPN timestamp, which omits seconds ("2026-01-15T19:00Z"). jiff
/// takes that form as well as full RFC 3339.
fn parse_date(s: &str) -> Option<Timestamp> {
    s.parse().ok()
}

fn status_of(state: &str, name: &str) -> MatchStatus {
    let n = name.to_ascii_uppercase();
    if n.contains("CANCEL") || n.contains("POSTPON") || n.contains("FORFEIT") {
        return MatchStatus::Canceled;
    }
    match state {
        "post" => MatchStatus::Finished,
        "in" => MatchStatus::Live,
        _ => MatchStatus::Upcoming, // "pre"
    }
}

/// Sort key so the most useful "where to watch" entries lead: video before
/// radio, national before local (home before away).
fn geo_rank(g: &GeoBroadcast) -> (i32, i32) {
    let radio = i32::from(g.kind.short_name.eq_ignore_ascii_case("Radio"));
    let side = match g.market.kind.as_str() {
        "National" => 0,
        "Home" => 1,
        "Away" => 2,
        _ => 3,
    };
    (radio, side)
}

/// Turn ESPN's `geoBroadcasts` into [`StreamView`]s: national networks carry a
/// watch link, local RSNs / radio are text (ESPN provides no per-network URL).
/// Deduped by name+medium; grouped video (`tv`) then radio. Radio is the only
/// non-video medium; TV/Streaming/Web all read as watchable video.
fn broadcasts(raw: &[GeoBroadcast]) -> Vec<StreamView> {
    let mut sorted: Vec<&GeoBroadcast> = raw.iter().collect();
    sorted.sort_by_key(|g| geo_rank(g));
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for g in sorted {
        let name = g.media.short_name.trim();
        if name.is_empty() {
            continue;
        }
        let is_radio = g.kind.short_name.eq_ignore_ascii_case("Radio");
        let medium = if is_radio { "radio" } else { "TV" };
        if !seen.insert(format!("{name}|{medium}")) {
            continue;
        }
        let (scope, national) = match g.market.kind.as_str() {
            "National" => ("national", true),
            "Home" => ("home", false),
            "Away" => ("away", false),
            _ => ("", false),
        };
        let tag = if scope.is_empty() {
            medium.to_string()
        } else {
            format!("{scope} · {medium}")
        };
        let url = if national {
            crate::watch::national_watch_url(name)
                .unwrap_or_default()
                .to_string()
        } else {
            String::new()
        };
        out.push(StreamView {
            url,
            language: String::new(),
            official: national,
            main: !is_radio,
            name: name.to_string(),
            tag,
            group: if is_radio { "radio" } else { "tv" }.to_string(),
            ..Default::default()
        });
    }
    out
}

/// Every Prime Video NFL game (all TNF + Amazon's Black Friday/playoff games) is
/// simulcast free on Amazon's Twitch channel; no feed flags it, so add it when an
/// NFL game already carries a Prime/Amazon broadcast.
fn append_tnf_twitch(streams: &mut Vec<StreamView>, sport: Sport) {
    // Only NFL games get the Prime→Twitch simulcast; gate before the scan so
    // NHL/NBA (the bulk of ESPN games) don't pay the per-stream uppercase allocs.
    if sport != Sport::Nfl {
        return;
    }
    let has_prime = streams.iter().any(|s| {
        let n = s.name.to_ascii_uppercase();
        n.contains("PRIME") || n.contains("AMAZON")
    });
    let has_twitch = streams
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case("Twitch"));
    if has_prime && !has_twitch {
        streams.push(StreamView {
            url: "https://www.twitch.tv/primevideo".to_string(),
            official: true,
            main: true,
            name: "Twitch".to_string(),
            tag: "national · streaming".to_string(),
            group: "tv".to_string(),
            ..Default::default()
        });
    }
}

fn to_match(e: Event, lg: &EspnLeague) -> Option<NormalizedMatch> {
    let id = e.id.parse::<i64>().ok()?;
    let begin_at = parse_date(&e.date)?;
    let comp = e.competitions.into_iter().next()?;
    let away = comp.competitors.iter().find(|c| c.home_away == "away")?;
    let home = comp.competitors.iter().find(|c| c.home_away == "home")?;
    let score = |c: &Competitor| c.score.parse::<i64>().ok();
    // ESPN exposes no venue IANA tz, so these carry no venue-time toggle.
    let mut m = NormalizedMatch::team_sport(
        id,
        lg.sport,
        lg.name,
        begin_at,
        status_of(&e.status.r#type.state, &e.status.r#type.name),
        NormalizedTeam {
            label: away.team.label(),
            name: away.team.full_name(),
            abbrev: away.team.abbreviation.clone(),
            score: score(away),
        },
        NormalizedTeam {
            label: home.team.label(),
            name: home.team.full_name(),
            abbrev: home.team.abbreviation.clone(),
            score: score(home),
        },
    );
    m.venue_name.clone_from(&comp.venue.full_name);
    m.venue_location = comp.venue.location();
    m.team_a_logo = espn_logo(&away.team.logo);
    m.team_b_logo = espn_logo(&home.team.logo);
    // ESPN gives no venue tz; derive one (where known) so the schedule's
    // venue-time toggle works — notably for the World Cup's US/Canada/Mexico hosts.
    m.venue_tz =
        venue_tz(&comp.venue.address.city, &comp.venue.address.country).map(str::to_string);
    // A dated tournament (the World Cup) carries its year as the series, so each
    // edition is a distinct event; the seasonal leagues keep an empty series.
    if lg.dated_event {
        m.series_name = utc_date(begin_at).year().to_string();
    }
    m.streams = broadcasts(&comp.geo_broadcasts);
    append_tnf_twitch(&mut m.streams, lg.sport);
    Some(m)
}

/// Fetch every game of `lg` in the inclusive UTC-day range, normalized — one
/// scoreboard request per calendar month the range touches (see
/// [`fetch_scoreboard_events`]).
///
/// # Errors
///
/// Returns a `reqwest::Error` if any month's request fails or its response body
/// does not deserialize into the expected shape.
pub async fn fetch_schedule(
    client: &reqwest::Client,
    lg: &EspnLeague,
    start: Date,
    end: Date,
) -> Result<Vec<NormalizedMatch>, reqwest::Error> {
    let events = fetch_scoreboard_events(client, lg.espn_sport, lg.league, start, end).await?;
    Ok(events.into_iter().filter_map(|e| to_match(e, lg)).collect())
}

// ----- Live scores (fast lane) -----------------------------------------------

/// Where an in-progress game is. Football and basketball read "Q2 4:08", "Half",
/// "End Q3", "OT 3:12", "2OT 1:00" (NFL and NBA both play four quarters); hockey
/// reads like the NHL feed — "P2 9:14", "P1 INT", "OT 3:12", "SO". Empty unless
/// the game is in progress.
fn live_label(st: &Status, lg: &EspnLeague, season_type: i64) -> String {
    if st.r#type.state != "in" {
        return String::new();
    }
    let p = st.period;
    if lg.espn_sport == "hockey" {
        return hockey_live_label(st, season_type);
    }
    let period = match p {
        ..=4 => format!("Q{p}"),
        5 => "OT".to_string(),
        _ => format!("{}OT", p - 4),
    };
    match st.r#type.name.as_str() {
        "STATUS_HALFTIME" => "Half".to_string(),
        "STATUS_END_PERIOD" => format!("End {period}"),
        _ => format!("{period} {}", st.display_clock),
    }
}

/// The hockey half of [`live_label`], for a game already known to be in progress.
/// Regular-season games past overtime go to a shootout; playoff games play on in
/// full overtime periods. ESPN's shootout status name is unverified, so a
/// non-playoff game stands in for it.
fn hockey_live_label(st: &Status, season_type: i64) -> String {
    let p = st.period;
    let period = match p {
        ..=3 => format!("P{p}"),
        4 => "OT".to_string(),
        _ if st.r#type.name == "STATUS_SHOOTOUT" || season_type != 3 => return "SO".to_string(),
        _ => format!("{}OT", p - 3),
    };
    if st.r#type.name == "STATUS_END_PERIOD" {
        format!("{period} INT")
    } else {
        format!("{period} {}", st.display_clock)
    }
}

/// One scoreboard event as a fast-lane update; `None` without a numeric id or a
/// competition.
fn live_update(e: &Event, lg: &EspnLeague) -> Option<LiveUpdate> {
    let id = e.id.parse::<i64>().ok()?;
    let comp = e.competitions.first()?;
    let score = |side: &str| {
        comp.competitors
            .iter()
            .find(|c| c.home_away == side)
            .and_then(|c| c.score.parse::<i64>().ok())
    };
    Some(LiveUpdate {
        sport: lg.sport,
        id,
        status: status_of(&e.status.r#type.state, &e.status.r#type.name),
        score_a: score("away"),
        score_b: score("home"),
        detail: live_label(&e.status, lg, e.season.kind),
    })
}

/// Live state of every `lg` game ESPN files under `day` — a US-Eastern date, the
/// way ESPN groups its scoreboard — for the live fast lane. One small request.
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body does not
/// deserialize into the expected shape.
pub async fn fetch_live(
    client: &reqwest::Client,
    lg: &EspnLeague,
    day: Date,
) -> Result<Vec<LiveUpdate>, reqwest::Error> {
    let dates = day.strftime("%Y%m%d").to_string();
    let events = fetch_scoreboard_page(client, lg.espn_sport, lg.league, &dates).await?;
    Ok(events.iter().filter_map(|e| live_update(e, lg)).collect())
}

// ----- Standings -------------------------------------------------------------

#[derive(Deserialize)]
struct StandingsResp {
    #[serde(default)]
    children: Vec<ConfGroup>,
}

#[derive(Deserialize)]
struct ConfGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    abbreviation: String,
    #[serde(default)]
    standings: Entries,
}

#[derive(Deserialize, Default)]
struct Entries {
    #[serde(default)]
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(default)]
    team: TeamRef,
    #[serde(default)]
    stats: Vec<Stat>,
}

#[derive(Deserialize)]
struct Stat {
    #[serde(default)]
    name: String,
    #[serde(default)]
    value: Option<f64>,
    #[serde(rename = "displayValue", default)]
    display_value: String,
}

impl Entry {
    // ESPN sends stat values as JSON floats. Rust defines float-to-int `as`
    // as saturating, with NaN mapping to 0 — which is the clamp this wants
    // for a garbage value, and is why it is not a `try_from`.
    #[allow(clippy::cast_possible_truncation)]
    fn stat_i32(&self, name: &str) -> i32 {
        self.stats
            .iter()
            .find(|s| s.name == name)
            .and_then(|s| s.value)
            .map_or(0, |v| v as i32)
    }
    fn stat_str(&self, name: &str) -> String {
        self.stats
            .iter()
            .find(|s| s.name == name)
            .map_or_default(|s| s.display_value.clone())
    }
}

/// A short label for a conference: its abbreviation (AFC/NFC), else the name
/// without a trailing " Conference" ("Eastern Conference" → "Eastern").
fn conf_label(name: &str, abbrev: &str) -> String {
    match abbrev {
        "AFC" | "NFC" => abbrev.to_string(),
        _ => name.trim_end_matches(" Conference").to_string(),
    }
}

// Two enumerate indices: a standings row rank, and a conference offset added
// to a league's `standings_base`. A league has single-digit conferences and
// tens of teams, not 2^31 of either.
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
fn conferences_from(resp: StandingsResp, lg: &EspnLeague) -> Vec<EventInfo> {
    resp.children
        .into_iter()
        .enumerate()
        .map(|(i, conf)| {
            // (sort_key, row) — sort by the league's ranking stat (wins / points).
            let mut rows: Vec<(i32, StandingRow)> = conf
                .standings
                .entries
                .into_iter()
                .map(|e| {
                    let last = e.stat_str(lg.last_stat);
                    let row = StandingRow {
                        rank: 0,
                        team: e.team.full_name(),
                        wins: e.stat_i32("wins"),
                        losses: e.stat_i32("losses"),
                        // Hockey's third column is overtime losses (W-L-OTL, as in
                        // the NHL's table); other leagues' is ties.
                        ties: e.stat_i32(if lg.espn_sport == "hockey" {
                            "OTLosses"
                        } else {
                            "ties"
                        }),
                        game_wins: 0,
                        game_losses: 0,
                        // Games-back "-" reads better as an em dash.
                        gb: if last == "-" { "—".to_string() } else { last },
                    };
                    (e.stat_i32(lg.rank_stat), row)
                })
                .collect();
            // ESPN normally returns these in standing order, but be defensive:
            // order by the ranking stat (then fewer losses) and number from there.
            rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.losses.cmp(&b.1.losses)));
            let rows: Vec<StandingRow> = rows
                .into_iter()
                .enumerate()
                .map(|(idx, (_, mut r))| {
                    r.rank = idx as i32 + 1;
                    r
                })
                .collect();
            EventInfo {
                event: lg.name.to_string(),
                tournament_id: lg.standings_base + i as i64,
                stage: conf_label(&conf.name, &conf.abbreviation),
                sport: lg.sport,
                standings: rows,
                rounds: Vec::new(),
                swiss: Vec::new(),
            }
        })
        .filter(|e| !e.standings.is_empty())
        .collect()
}

/// Fetch `lg`'s standings, one table per group/conference. `season` is ESPN's
/// season year (see [`season_year`] / [`european_season`]); `None` lets ESPN pick
/// the current one (used for the World Cup, which isn't a yearly season).
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body
/// does not deserialize into the expected shape.
pub async fn fetch_standings(
    client: &reqwest::Client,
    lg: &EspnLeague,
    season: Option<i32>,
) -> Result<Vec<EventInfo>, reqwest::Error> {
    let url = match season {
        Some(s) => format!(
            "{CORE}/{}/{}/standings?season={s}",
            lg.espn_sport, lg.league
        ),
        None => format!("{CORE}/{}/{}/standings", lg.espn_sport, lg.league),
    };
    let resp: StandingsResp = client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(conferences_from(resp, lg))
}

// ----- Box score ---------------------------------------------------------------

#[derive(Deserialize, Default)]
pub struct RawSummary {
    #[serde(default)]
    boxscore: RawBox,
    #[serde(default, deserialize_with = "crate::http::de_null_default")]
    leaders: Vec<RawTeamLeaders>,
    #[serde(default)]
    header: RawHeader,
    #[serde(default, rename = "scoringPlays")]
    scoring_plays: Vec<RawPlay>,
    #[serde(default)]
    drives: RawDrives,
    #[serde(
        default,
        rename = "keyEvents",
        deserialize_with = "crate::http::de_null_default"
    )]
    key_events: Vec<RawKeyEvent>,
}
/// One soccer key event: a goal, card, substitution or a match marker such as
/// kickoff or halftime.
#[derive(Deserialize, Default)]
struct RawKeyEvent {
    #[serde(default, rename = "type")]
    kind: RawDrivePlayType,
    #[serde(default)]
    clock: RawClock,
    #[serde(default)]
    team: RawTeamRef,
    #[serde(default, deserialize_with = "crate::http::de_null_default")]
    participants: Vec<RawParticipant>,
}
#[derive(Deserialize, Default)]
struct RawParticipant {
    #[serde(default)]
    athlete: RawAthlete,
}
#[derive(Deserialize, Default)]
struct RawDrives {
    #[serde(default)]
    previous: Vec<RawDrive>,
    #[serde(default)]
    current: Option<RawDrive>,
}
#[derive(Deserialize, Default)]
struct RawDrive {
    #[serde(default)]
    plays: Vec<RawDrivePlay>,
}
#[derive(Deserialize, Default)]
struct RawDrivePlay {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "type")]
    kind: RawDrivePlayType,
    #[serde(default)]
    text: String,
    #[serde(default)]
    period: RawPeriodNum,
    #[serde(default)]
    clock: RawClock,
    #[serde(default)]
    end: RawDriveEnd,
    #[serde(default, rename = "scoringPlay")]
    scoring_play: bool,
}
#[derive(Deserialize, Default)]
struct RawDrivePlayType {
    #[serde(default)]
    text: String,
}
#[derive(Deserialize, Default)]
struct RawDriveEnd {
    #[serde(default)]
    team: RawTeamRef,
}
#[derive(Deserialize, Default)]
struct RawBox {
    #[serde(default, deserialize_with = "crate::http::de_null_default")]
    teams: Vec<RawBoxTeam>,
    #[serde(default, deserialize_with = "crate::http::de_null_default")]
    players: Vec<RawBoxPlayers>,
}
#[derive(Deserialize, Default)]
struct RawTeamRef {
    #[serde(default)]
    id: String,
    #[serde(default)]
    abbreviation: String,
}
#[derive(Deserialize, Default)]
struct RawBoxTeam {
    #[serde(default, rename = "homeAway")]
    home_away: String,
    #[serde(default)]
    statistics: Vec<RawLabeledStat>,
}
#[derive(Deserialize, Default)]
struct RawLabeledStat {
    #[serde(default)]
    label: String,
    #[serde(default, rename = "displayValue")]
    display_value: String,
}
#[derive(Deserialize, Default)]
struct RawBoxPlayers {
    #[serde(default)]
    team: RawTeamRef,
    #[serde(default)]
    statistics: Vec<RawPlayerGroup>,
}
#[derive(Deserialize, Default)]
struct RawPlayerGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    athletes: Vec<RawAthleteLine>,
}
#[derive(Deserialize, Default)]
struct RawAthleteLine {
    #[serde(default)]
    athlete: RawAthlete,
    #[serde(default)]
    stats: Vec<String>,
}
#[derive(Deserialize, Default)]
struct RawAthlete {
    #[serde(default)]
    id: serde_json::Value,
    #[serde(default, rename = "displayName")]
    display_name: String,
}

impl RawAthlete {
    fn player_id(&self) -> Option<i64> {
        self.id
            .as_i64()
            .or_else(|| self.id.as_str()?.parse().ok())
            .filter(|id| *id > 0)
    }
}
#[derive(Deserialize, Default)]
struct RawTeamLeaders {
    #[serde(default)]
    team: RawTeamRef,
    #[serde(default)]
    leaders: Vec<RawLeaderCat>,
}
#[derive(Deserialize, Default)]
struct RawLeaderCat {
    #[serde(default, rename = "displayName")]
    display_name: String,
    #[serde(default)]
    leaders: Vec<RawLeaderEntry>,
}
#[derive(Deserialize, Default)]
struct RawLeaderEntry {
    #[serde(default, rename = "displayValue")]
    display_value: String,
    #[serde(default)]
    athlete: RawAthlete,
}
#[derive(Deserialize, Default)]
struct RawHeader {
    #[serde(default)]
    competitions: Vec<RawCompetition>,
}
#[derive(Deserialize, Default)]
struct RawCompetition {
    #[serde(default)]
    competitors: Vec<RawCompetitor>,
    #[serde(default)]
    status: RawCompStatus,
}
#[derive(Deserialize, Default)]
struct RawCompStatus {
    #[serde(default, rename = "type")]
    kind: RawCompStatusType,
}
#[derive(Deserialize, Default)]
struct RawCompStatusType {
    #[serde(default)]
    completed: bool,
}
#[derive(Deserialize, Default)]
struct RawCompetitor {
    #[serde(default, rename = "homeAway")]
    home_away: String,
    #[serde(default)]
    team: RawTeamRef,
    #[serde(default)]
    score: String,
    #[serde(default)]
    linescores: Vec<RawLineValue>,
}
#[derive(Deserialize, Default)]
struct RawLineValue {
    // ESPN's summary linescores carry a string `displayValue`, not a numeric
    // `value` — the fixture (a finished NFL game) has no `value` field at all.
    #[serde(default, rename = "displayValue")]
    display_value: String,
}
#[derive(Deserialize, Default)]
struct RawPlay {
    #[serde(default)]
    id: String,
    #[serde(default)]
    period: RawPeriodNum,
    #[serde(default)]
    clock: RawClock,
    #[serde(default)]
    team: RawTeamRef,
    #[serde(default, rename = "type")]
    kind: RawPlayType,
    #[serde(default)]
    text: String,
}
#[derive(Deserialize, Default)]
struct RawPeriodNum {
    #[serde(default)]
    number: i64,
}
#[derive(Deserialize, Default)]
struct RawClock {
    #[serde(default, rename = "displayValue")]
    display_value: String,
}
#[derive(Deserialize, Default)]
struct RawPlayType {
    #[serde(default)]
    abbreviation: String,
}

/// Fetch one event's ESPN summary document (the raw shape `to_box_score`
/// converts into a [`BoxScore`]).
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body
/// does not deserialize into the expected shape.
pub async fn fetch_box_score(
    client: &reqwest::Client,
    lg: &EspnLeague,
    event_id: i64,
) -> Result<RawSummary, reqwest::Error> {
    client
        .get(format!(
            "{SITE}/{}/{}/summary?event={event_id}",
            lg.espn_sport, lg.league
        ))
        .send()
        .await?
        .error_for_status()?
        .json::<RawSummary>()
        .await
}

/// Whether ESPN marks the event completed. A summary that has no status
/// reads as not final.
#[must_use]
pub fn summary_is_final(s: &RawSummary) -> bool {
    s.header
        .competitions
        .first()
        .is_some_and(|c| c.status.kind.completed)
}

/// Sort key for a play: ESPN ids are the event id followed by a rising
/// sequence number. An id that does not parse sorts last.
fn play_order(id: &str) -> i64 {
    id.parse().unwrap_or(i64::MAX)
}

/// The words that open a scoring row, from ESPN's play-type abbreviation, so
/// the row says what kind of play it was. An abbreviation not listed gets no
/// prefix rather than a wrong one.
fn scoring_prefix(abbreviation: &str) -> &'static str {
    match abbreviation {
        "TD" => "Touchdown: ",
        "FG" => "Field goal: ",
        "SF" => "Safety: ",
        _ => "",
    }
}

/// The row prefix for a drive play that turned the ball over, if it did.
fn turnover_label(p: &RawDrivePlay) -> Option<&'static str> {
    if p.scoring_play {
        return None;
    }
    let t = p.kind.text.as_str();
    if t == "Pass Interception Return" {
        Some("Interception")
    } else if (t.starts_with("Fumble Recovery") && t.contains("Opponent"))
        || t == "Sack Opp Fumble Recovery"
    {
        Some("Fumble")
    } else if t.starts_with("Muffed Punt Recovery") && t.contains("Opponent") {
        Some("Muffed punt")
    } else if t.contains("Opponent") {
        Some("Turnover")
    } else {
        None
    }
}

/// The timeline row for a soccer key event, or `None` for the markers
/// (kickoff, halftime, delays, shootout start) that are not goals, cards or
/// substitutions.
fn soccer_event(e: &RawKeyEvent, abbr_of: &dyn Fn(&str) -> String) -> Option<ScoreEvent> {
    let t = e.kind.text.as_str();
    let name = |i: usize| {
        e.participants
            .get(i)
            .map_or("", |p| p.athlete.display_name.as_str())
    };
    let (kind, description) = if t == "Own Goal" {
        ("goal", format!("Own goal: {}", name(0)))
    } else if t == "Goal" || t.starts_with("Goal - ") || t == "Penalty - Scored" {
        let mut d = format!("Goal: {}", name(0));
        if !name(1).is_empty() {
            d.push_str(", assist ");
            d.push_str(name(1));
        }
        ("goal", d)
    } else if t.contains("Card") {
        (
            "card",
            format!("{}: {}", t.replace("Card", "card"), name(0)),
        )
    } else if t == "Substitution" {
        (
            "sub",
            format!("Substitution: {} replaces {}", name(0), name(1)),
        )
    } else {
        return None;
    };
    Some(ScoreEvent {
        segment: String::new(),
        clock: e.clock.display_value.clone(),
        team: abbr_of(&e.team.id),
        kind: kind.to_string(),
        description,
    })
}

/// The soccer competition named `name` (as in `EspnLeague::name`), if the
/// site has box scores for it.
#[must_use]
pub fn soccer_league(name: &str) -> Option<&'static EspnLeague> {
    [&EPL, &WORLD_CUP].into_iter().find(|lg| lg.name == name)
}

#[must_use]
// A flat procedure: long because it has many steps, not because it nests.
// A reviewer is the right check on that, not a line count.
#[allow(clippy::too_many_lines)]
pub fn to_box_score(s: &RawSummary, lg: &EspnLeague) -> BoxScore {
    let soccer = lg.espn_sport == "soccer";
    // Away/home from the header competitors.
    let comp = s.header.competitions.first();
    let away = comp.and_then(|c| c.competitors.iter().find(|t| t.home_away == "away"));
    let home = comp.and_then(|c| c.competitors.iter().find(|t| t.home_away == "home"));

    let line = match (away, home) {
        (Some(a), Some(h)) => {
            let n = a.linescores.len().max(h.linescores.len());
            let segments: Vec<String> = (0..n)
                .map(|i| {
                    if soccer {
                        ["1H", "2H", "ET1", "ET2", "PK"]
                            .get(i)
                            .map_or(String::new(), |s| (*s).to_string())
                    } else if i < 4 {
                        (i + 1).to_string()
                    } else {
                        "OT".to_string()
                    }
                })
                .collect();
            let seg = |c: &RawCompetitor| {
                c.linescores
                    .iter()
                    .map(|l| l.display_value.clone())
                    .collect::<Vec<_>>()
            };
            let mut away_seg = seg(a);
            away_seg.resize(segments.len(), String::new());
            let mut home_seg = seg(h);
            home_seg.resize(segments.len(), String::new());
            Some(LineScore {
                segments,
                away: LineRow {
                    team: a.team.abbreviation.clone(),
                    abbrev: a.team.abbreviation.clone(),
                    segment_values: away_seg,
                    total: a.score.clone(),
                },
                home: LineRow {
                    team: h.team.abbreviation.clone(),
                    abbrev: h.team.abbreviation.clone(),
                    segment_values: home_seg,
                    total: h.score.clone(),
                },
                totals: vec![StatPair {
                    label: "T".into(),
                    away: a.score.clone(),
                    home: h.score.clone(),
                    away_share: None,
                }],
                regulation: 0,
            })
        }
        _ => None,
    };

    // Team stats: labels present on the away team, matched by label on the home team.
    let box_away = s.boxscore.teams.iter().find(|t| t.home_away == "away");
    let box_home = s.boxscore.teams.iter().find(|t| t.home_away == "home");
    let team_stats = match (box_away, box_home) {
        (Some(a), Some(h)) => a
            .statistics
            .iter()
            .filter_map(|as_| {
                let hs = h.statistics.iter().find(|x| x.label == as_.label)?;
                let (av, hv) = (as_.display_value.clone(), hs.display_value.clone());
                Some(StatPair {
                    away_share: stat_share(&av, &hv),
                    label: as_.label.clone(),
                    away: av,
                    home: hv,
                })
            })
            .collect(),
        _ => Vec::new(),
    };

    // Leaders: top athlete per category, per team.
    let leaders = s
        .leaders
        .iter()
        .flat_map(|tl| {
            let abbr = tl.team.abbreviation.clone();
            tl.leaders.iter().filter_map(move |cat| {
                let e = cat.leaders.first()?;
                Some(LeaderCard {
                    name: e.athlete.display_name.clone(),
                    player_id: e.athlete.player_id(),
                    team: abbr.clone(),
                    category: cat.display_name.clone(),
                    line: e.display_value.clone(),
                })
            })
        })
        .collect();

    // Player tables: one per (team, stat group).
    let player_tables = s
        .boxscore
        .players
        .iter()
        .flat_map(|tp| {
            let abbr = tp.team.abbreviation.clone();
            tp.statistics
                .iter()
                .filter(|g| !g.athletes.is_empty())
                .map(move |g| PlayerTable {
                    title: if g.name.is_empty() {
                        abbr.clone()
                    } else {
                        format!("{} — {}", g.name, abbr)
                    },
                    team: abbr.clone(),
                    columns: g.labels.clone(),
                    rows: g
                        .athletes
                        .iter()
                        .map(|a| PlayerRow {
                            name: a.athlete.display_name.clone(),
                            player_id: a.athlete.player_id(),
                            note: String::new(),
                            values: a.stats.clone(),
                        })
                        .collect(),
                })
        })
        .collect();

    let abbr_of = |team_id: &str| {
        s.header
            .competitions
            .first()
            .into_iter()
            .flat_map(|c| &c.competitors)
            .find(|c| c.team.id == team_id)
            .map_or_default(|c| c.team.abbreviation.clone())
    };

    let timeline = if soccer {
        // Soccer's key events already come in match order.
        s.key_events
            .iter()
            .filter_map(|e| soccer_event(e, &abbr_of))
            .collect()
    } else if *lg == NFL {
        nfl_timeline(s, abbr_of)
    } else {
        Vec::new()
    };

    BoxScore {
        line,
        team_stats,
        leaders,
        player_tables,
        timeline,
        games: Vec::new(),
        unavailable: false,
        pending: false,
    }
}

/// ESPN play ids end in a rising sequence number, so sorting on the id
/// interleaves scoring plays and turnovers in game order.
fn nfl_timeline(s: &RawSummary, abbr_of: impl Fn(&str) -> String) -> Vec<ScoreEvent> {
    let mut events: Vec<(i64, ScoreEvent)> = s
        .scoring_plays
        .iter()
        .map(|p| {
            (
                play_order(&p.id),
                ScoreEvent {
                    segment: format!("Q{}", p.period.number),
                    clock: p.clock.display_value.clone(),
                    team: p.team.abbreviation.clone(),
                    kind: p.kind.abbreviation.to_lowercase(),
                    description: format!("{}{}", scoring_prefix(&p.kind.abbreviation), p.text),
                },
            )
        })
        .collect();
    for p in s
        .drives
        .previous
        .iter()
        .chain(&s.drives.current)
        .flat_map(|d| &d.plays)
    {
        let Some(label) = turnover_label(p) else {
            continue;
        };
        events.push((
            play_order(&p.id),
            ScoreEvent {
                segment: format!("Q{}", p.period.number),
                clock: p.clock.display_value.clone(),
                team: abbr_of(&p.end.team.id),
                kind: "turnover".to_string(),
                description: format!("{label}: {}", p.text),
            },
        ));
    }
    events.sort_by_key(|(order, _)| *order);
    events.into_iter().map(|(_, e)| e).collect()
}

// ---- Playoff brackets -------------------------------------------------------
//
// ESPN's scoreboard already carries everything a knockout bracket needs: each
// event's `season.type` (the round), the matchup `name` (which, before a match is
// seeded, is a "Quarterfinal 1 Winner at …" feeder placeholder), per-competitor
// `winner`, and — for the series sports — an embedded `series` games-won summary.
// These builders turn that into the shared `Vec<BracketRound>` the renderer draws.

/// The date `year`-`month`-`day`, if `year` is in jiff's range.
fn ymd(year: i32, month: i8, day: i8) -> Option<Date> {
    Date::new(i16::try_from(year).ok()?, month, day).ok()
}

/// The `YYYYMM` scoreboard `dates` values that cover the inclusive range, in order.
fn scoreboard_months(start: Date, end: Date) -> Vec<String> {
    let mut out = Vec::new();
    if start > end {
        return out;
    }
    let (mut y, mut m) = (start.year(), start.month());
    while (y, m) <= (end.year(), end.month()) {
        out.push(format!("{y:04}{m:02}"));
        (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    }
    out
}

/// One scoreboard request: every event ESPN files under `dates` (`YYYY`, `YYYYMM`
/// or `YYYYMMDD`, in ESPN's own US-Eastern days). `limit=500` matters — the
/// default is 100, which silently truncates a busy NBA month (~240 games).
async fn fetch_scoreboard_page(
    client: &reqwest::Client,
    espn_sport: &str,
    league: &str,
    dates: &str,
) -> Result<Vec<Event>, reqwest::Error> {
    let url = format!("{SITE}/{espn_sport}/{league}/scoreboard?dates={dates}&limit=500");
    let resp: Scoreboard = client
        .get(&url)
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(resp.events)
}

/// Fetch a league's scoreboard over the inclusive UTC-day range as raw events
/// (parsed but not normalized) — the input to the schedule and bracket builders.
///
/// One request per calendar month, concurrently. ESPN used to take the whole
/// range as `dates=YYYYMMDD-YYYYMMDD`, but by October 2026 it answered every
/// range with a 400 ("Failed to get events endpoint.") while still serving
/// single days, months and years. All months must succeed, as the one range call
/// had to: a partial month set would build a bracket missing rounds. Events are
/// then cut to the range by UTC day, since a month is coarser than the range.
async fn fetch_scoreboard_events(
    client: &reqwest::Client,
    espn_sport: &str,
    league: &str,
    start: Date,
    end: Date,
) -> Result<Vec<Event>, reqwest::Error> {
    let months = scoreboard_months(start, end);
    let pages = futures::future::try_join_all(
        months
            .iter()
            .map(|m| fetch_scoreboard_page(client, espn_sport, league, m)),
    )
    .await?;
    Ok(pages
        .into_iter()
        .flatten()
        .filter(|e| parse_date(&e.date).is_some_and(|d| (start..=end).contains(&utc_date(d))))
        .collect())
}

/// A "… N Winner"/"… N Loser" feeder placeholder → `(feeder index 1-based, is the
/// loser slot)`. `None` for a real, seeded team name.
fn parse_placeholder(name: &str) -> Option<(u32, bool)> {
    let (rest, is_loser) = name
        .strip_suffix(" Winner")
        .map(|r| (r, false))
        .or_else(|| name.strip_suffix(" Loser").map(|r| (r, true)))?;
    let n: u32 = rest.rsplit(' ').next()?.parse().ok()?;
    Some((n, is_loser))
}

/// One parsed knockout match. Side 0 is the away team, side 1 the home team
/// (matching the "away at home" name and the schedule's team-a/team-b order).
#[derive(Clone)]
struct KnMatch {
    id: i64,
    /// ESPN `season.type` — a per-round stage id used only to bucket matches.
    kind: i64,
    /// ISO date string, for ordering the two one-match rounds (3rd place < final).
    date: String,
    /// Seeded team name per side, empty while still a placeholder.
    name: [String; 2],
    score: [Option<i64>; 2],
    won: [bool; 2],
    /// Feeder placeholder per side (`(index, is_loser)`), when not yet seeded.
    ph: [Option<(u32, bool)>; 2],
}

impl KnMatch {
    fn winner_team(&self) -> &str {
        if self.won[0] {
            &self.name[0]
        } else if self.won[1] {
            &self.name[1]
        } else {
            ""
        }
    }
    fn winner_code(&self) -> String {
        if self.won[0] {
            "a".into()
        } else if self.won[1] {
            "b".into()
        } else {
            String::new()
        }
    }
}

/// The World Cup (or any single-elimination soccer knockout) bracket: fetch the
/// whole year's scoreboard (one call captures every knockout round wherever the
/// tournament falls; the group stage is dropped by round size) and assemble it.
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body
/// does not deserialize into the expected shape.
pub async fn fetch_soccer_bracket(
    client: &reqwest::Client,
    lg: &EspnLeague,
    year: i32,
) -> Result<Vec<BracketRound>, reqwest::Error> {
    // `dates=YYYY` rather than the twelve months: a tournament is ~100 matches,
    // well inside the page limit, and this runs every poll cycle.
    let events = fetch_scoreboard_page(client, lg.espn_sport, lg.league, &year.to_string()).await?;
    Ok(soccer_bracket(parse_knockout(events)))
}

/// Parse scoreboard events into knockout matches (dropping anything unparseable).
/// One side of a knockout fixture as parsed from ESPN:
/// `(label, score, finished-winner?, placeholder (seed, is-home))`.
type SideParse = (String, Option<i64>, bool, Option<(u32, bool)>);

fn parse_knockout(events: Vec<Event>) -> Vec<KnMatch> {
    let mut out = Vec::new();
    for e in events {
        let Ok(id) = e.id.parse::<i64>() else {
            continue;
        };
        let Some(comp) = e.competitions.into_iter().next() else {
            continue;
        };
        let finished = e.status.r#type.state == "post";
        let side = |ha: &str| -> Option<SideParse> {
            let c = comp.competitors.iter().find(|c| c.home_away == ha)?;
            let ph = parse_placeholder(&c.team.display_name);
            let name = if ph.is_some() {
                String::new()
            } else {
                c.team.label()
            };
            let score = finished.then(|| c.score.parse::<i64>().ok()).flatten();
            Some((name, score, c.winner, ph))
        };
        let (Some(a), Some(b)) = (side("away"), side("home")) else {
            continue;
        };
        out.push(KnMatch {
            id,
            kind: e.season.kind,
            date: e.date,
            name: [a.0, b.0],
            score: [a.1, b.1],
            won: [a.2, b.2],
            ph: [a.3, b.3],
        });
    }
    out
}

/// The round title for a knockout column of `size` matches (16 → Round of 32, …).
fn soccer_round_title(size: usize) -> String {
    match size {
        16 => "Round of 32",
        8 => "Round of 16",
        4 => "Quarterfinals",
        2 => "Semifinals",
        1 => "Final",
        _ => "",
    }
    .to_string()
}

/// Assemble parsed knockout matches into bracket rounds. Rounds are the
/// power-of-two-≤16 `season.type` buckets (the group stage, being larger, drops
/// out); within a round, matches sort by id — which is ESPN's FIFA match order,
/// the same 1-based index the feeder placeholders reference. Feeders come from a
/// side's placeholder index when unseeded, or from which prior match its team won
/// when seeded — so the real bracket crossovers (QF1 ← R16 #1 & #2, QF2 ← #5 & #6)
/// are honored rather than assumed. The two one-match buckets split into the final
/// and, one day earlier, the third-place match (its own labeled column).
// Round, slot and feeder-slot indices into `u32` bracket coordinates. A
// knockout bracket is 32 matches at the very top end.
#[allow(clippy::cast_possible_truncation)]
// A flat procedure: long because it has many steps, not because it nests.
// A reviewer is the right check on that, not a line count.
#[allow(clippy::too_many_lines)]
fn soccer_bracket(matches: Vec<KnMatch>) -> Vec<BracketRound> {
    use std::collections::HashMap;
    // Bucket by round stage id, keep only knockout-sized buckets.
    let mut buckets: HashMap<i64, Vec<KnMatch>> = HashMap::new();
    for m in matches {
        buckets.entry(m.kind).or_default().push(m);
    }
    let mut buckets: Vec<Vec<KnMatch>> = buckets
        .into_values()
        .filter(|v| matches!(v.len(), 1 | 2 | 4 | 8 | 16))
        .collect();
    for b in &mut buckets {
        b.sort_by_key(|x| x.id);
    }
    if buckets.is_empty() {
        return Vec::new();
    }

    // Multi-match rounds (R32 → SF), largest first; the one-match buckets are the
    // final and the third-place match.
    let mut main: Vec<Vec<KnMatch>> = buckets.iter().filter(|b| b.len() > 1).cloned().collect();
    main.sort_by_key(|a| std::cmp::Reverse(a.len()));
    let mut ones: Vec<Vec<KnMatch>> = buckets.into_iter().filter(|b| b.len() == 1).collect();
    // Third place is the earlier of the two one-match games (or the one whose
    // placeholder marks it a "Loser" bracket); the later/other is the final.
    ones.sort_by(|a, b| a[0].date.cmp(&b[0].date));
    let third = if ones.len() >= 2 {
        let is_loser = |m: &KnMatch| m.ph.iter().flatten().any(|(_, l)| *l);
        // Prefer an explicit "… Loser" placeholder; else the earlier date.
        let idx = ones.iter().position(|b| is_loser(&b[0])).unwrap_or(0);
        Some(ones.remove(idx))
    } else {
        None
    };
    if let Some(f) = ones.into_iter().next() {
        main.push(f); // the final is the last main-tree round
    }

    // Feeder slot (into the prior round) for every match/side. Resolved so the real
    // bracket crossovers survive: a seeded side is matched to the prior match its
    // team won; an unseeded side uses its "… N Winner" placeholder index, but only
    // when that index points at a still-undecided prior match (a placeholder never
    // feeds from a decided one). Anything left over — a placeholder whose index
    // collided with an already-seeded match — is matched by elimination against the
    // remaining undecided prior matches, in id order.
    let feed_slots: Vec<Vec<[Option<u32>; 2]>> = {
        let mut all = Vec::with_capacity(main.len());
        for r in 0..main.len() {
            let mut fr = vec![[None, None]; main[r].len()];
            if r > 0 {
                let prev = &main[r - 1];
                let prev_won: Vec<&str> = prev.iter().map(KnMatch::winner_team).collect();
                let mut claimed = vec![false; prev.len()];
                let mut pending: Vec<(usize, usize)> = Vec::new();
                for (i, m) in main[r].iter().enumerate() {
                    for side in [0usize, 1] {
                        if !m.name[side].is_empty() {
                            // Seeded: the prior slot whose winner is this team.
                            if let Some(s) = prev_won.iter().position(|w| *w == m.name[side]) {
                                fr[i][side] = Some(s as u32);
                                claimed[s] = true;
                            }
                        } else if let Some((n, _)) = m.ph[side] {
                            let s = n.saturating_sub(1) as usize;
                            if s < prev.len() && prev_won[s].is_empty() && !claimed[s] {
                                fr[i][side] = Some(s as u32);
                                claimed[s] = true;
                            } else {
                                pending.push((i, side));
                            }
                        } else {
                            pending.push((i, side));
                        }
                    }
                }
                let mut pool = (0..prev.len()).filter(|&s| !claimed[s]);
                for (i, side) in pending {
                    if let Some(s) = pool.next() {
                        fr[i][side] = Some(s as u32);
                    }
                }
            }
            all.push(fr);
        }
        all
    };

    let mut series: Vec<RawSeries> = Vec::new();
    for (r, round) in main.iter().enumerate() {
        let title = soccer_round_title(round.len());
        for (slot, m) in round.iter().enumerate() {
            let feed = |side: usize| -> Option<bracket_build::FeederRef> {
                feed_slots[r][slot][side].map(|s| (String::new(), (r - 1) as u32, s))
            };
            series.push(RawSeries {
                section: String::new(),
                round: r as u32,
                slot: slot as u32,
                round_title: title.clone(),
                team_a: m.name[0].clone(),
                team_b: m.name[1].clone(),
                score_a: m.score[0],
                score_b: m.score[1],
                winner: m.winner_code(),
                match_id: m.id,
                feed: [feed(0), feed(1)],
            });
        }
    }
    if let Some(t) = third {
        let m = &t[0];
        // A lone labeled column, no drawn feeders (both semifinal losers would
        // otherwise cross the final's connectors).
        series.push(RawSeries {
            section: "third".into(),
            round: 0,
            slot: 0,
            round_title: "Third Place".into(),
            team_a: m.name[0].clone(),
            team_b: m.name[1].clone(),
            score_a: m.score[0],
            score_b: m.score[1],
            winner: m.winner_code(),
            match_id: m.id,
            feed: [None, None],
        });
    }
    bracket_build::build(&series)
}

// ----- NFL playoff bracket ---------------------------------------------------

/// The NFL playoff bracket for a season (empty outside the postseason). The
/// postseason plays in January/February of the year after the season's start
/// year, so the window spans the season boundary.
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body
/// does not deserialize into the expected shape.
pub async fn fetch_nfl_bracket(
    client: &reqwest::Client,
    lg: &EspnLeague,
    season_start_year: i32,
) -> Result<Vec<BracketRound>, reqwest::Error> {
    let (Some(start), Some(end)) = (
        ymd(season_start_year, 12, 1),
        ymd(season_start_year + 1, 3, 1),
    ) else {
        return Ok(Vec::new());
    };
    let events = fetch_scoreboard_events(client, lg.espn_sport, lg.league, start, end).await?;
    Ok(nfl_bracket(events))
}

/// `(round-in-conference, column title)` for an NFL postseason week; `None` skips
/// non-bracket weeks (week 4 is the Pro Bowl).
fn nfl_week_round(week: i64) -> Option<(u32, &'static str)> {
    match week {
        1 => Some((0, "Wild Card")),
        2 => Some((1, "Divisional")),
        3 => Some((2, "Conf. Championship")),
        5 => Some((0, "Super Bowl")), // the final's own section, one column
        _ => None,
    }
}

fn nfl_bracket(events: Vec<Event>) -> Vec<BracketRound> {
    use std::collections::HashMap;
    let mut raws: Vec<RawSeries> = Vec::new();
    let mut slot_counter: HashMap<(String, u32), u32> = HashMap::new();
    // Sort by (week, id) so slots within a round are stable and the final is last.
    let mut evs: Vec<Event> = events.into_iter().filter(|e| e.season.kind == 3).collect();
    evs.sort_by(|a, b| a.week.number.cmp(&b.week.number).then(a.id.cmp(&b.id)));
    for e in evs {
        let Some((round, title)) = nfl_week_round(e.week.number) else {
            continue;
        };
        let Ok(id) = e.id.parse::<i64>() else {
            continue;
        };
        let headline = e
            .competitions
            .first()
            .and_then(|c| c.notes.first())
            .map_or("", |n| n.headline.as_str());
        let section = if headline.contains("Super Bowl") || e.week.number == 5 {
            "final"
        } else if headline.starts_with("AFC") {
            "afc"
        } else if headline.starts_with("NFC") {
            "nfc"
        } else {
            continue;
        };
        let Some(comp) = e.competitions.into_iter().next() else {
            continue;
        };
        let (Some(away), Some(home)) = (
            comp.competitors.iter().find(|c| c.home_away == "away"),
            comp.competitors.iter().find(|c| c.home_away == "home"),
        ) else {
            continue;
        };
        let finished = e.status.r#type.state == "post";
        let winner = if !finished {
            ""
        } else if away.winner {
            "a"
        } else if home.winner {
            "b"
        } else {
            ""
        };
        let slot = slot_counter
            .entry((section.to_string(), round))
            .or_insert(0);
        let this_slot = *slot;
        *slot += 1;
        raws.push(RawSeries {
            section: section.to_string(),
            round,
            slot: this_slot,
            round_title: title.to_string(),
            team_a: away.team.label(),
            team_b: home.team.label(),
            score_a: finished.then(|| away.score.parse::<i64>().ok()).flatten(),
            score_b: finished.then(|| home.score.parse::<i64>().ok()).flatten(),
            winner: winner.to_string(),
            match_id: id,
            feed: [None, None],
        });
    }
    bracket_build::build(&raws)
}

// ----- NBA playoff bracket ---------------------------------------------------

/// The NBA playoff bracket for a season (empty outside the playoffs). The playoffs
/// run mid-April to mid-June of the season's end year.
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body
/// does not deserialize into the expected shape.
pub async fn fetch_nba_bracket(
    client: &reqwest::Client,
    lg: &EspnLeague,
    end_year: i32,
) -> Result<Vec<BracketRound>, reqwest::Error> {
    let (Some(start), Some(end)) = (ymd(end_year, 4, 1), ymd(end_year, 7, 15)) else {
        return Ok(Vec::new());
    };
    let events = fetch_scoreboard_events(client, lg.espn_sport, lg.league, start, end).await?;
    Ok(nba_bracket(events))
}

/// `(section, round-in-section, title)` for an NBA series from a game's round
/// headline ("East 1st Round", "West Conference Finals", "NBA Finals"); `None`
/// skips the play-in and anything unrecognized.
fn nba_round(headline: &str) -> Option<(&'static str, u32, &'static str)> {
    if headline.contains("Play-In") || headline.contains("Play In") {
        return None;
    }
    if headline.contains("NBA Finals") {
        return Some(("final", 0, "NBA Finals"));
    }
    let section = if headline.starts_with("East") {
        "east"
    } else if headline.starts_with("West") {
        "west"
    } else {
        return None;
    };
    // ESPN labels the conference finals "East Finals"/"West Finals" (the NBA
    // Finals is already handled above), the second round "… Semifinals".
    let (round, title) = if headline.contains("1st Round") {
        (0, "First Round")
    } else if headline.contains("2nd Round") || headline.contains("Semifinal") {
        (1, "Conf. Semifinals")
    } else if headline.contains("Finals") {
        (2, "Conference Finals")
    } else {
        return None;
    };
    Some((section, round, title))
}

// A flat procedure: long because it has many steps, not because it nests.
// A reviewer is the right check on that, not a line count.
#[allow(clippy::too_many_lines)]
fn nba_bracket(events: Vec<Event>) -> Vec<BracketRound> {
    use std::collections::HashMap;
    // Aggregate games into series by (section, round, matchup); each game carries
    // the running series score, so keep the latest game's snapshot per matchup.
    struct Acc {
        section: &'static str,
        round: u32,
        title: &'static str,
        best_id: i64,
        first_id: i64,
        team_a: String,
        team_b: String,
        id_a: String,
        id_b: String,
        wins_a: i64,
        wins_b: i64,
        completed: bool,
    }
    let mut map: HashMap<(String, u32, String), Acc> = HashMap::new();
    for e in events {
        if e.season.kind != 3 {
            continue;
        }
        let Ok(id) = e.id.parse::<i64>() else {
            continue;
        };
        let Some(comp) = e.competitions.into_iter().next() else {
            continue;
        };
        let headline = comp.notes.first().map_or("", |n| n.headline.as_str());
        let Some((section, round, title)) = nba_round(headline) else {
            continue;
        };
        let (Some(away), Some(home)) = (
            comp.competitors.iter().find(|c| c.home_away == "away"),
            comp.competitors.iter().find(|c| c.home_away == "home"),
        ) else {
            continue;
        };
        let (ida, idb) = (away.team.id.clone(), home.team.id.clone());
        if ida.is_empty() || idb.is_empty() {
            continue;
        }
        let pair = {
            let (lo, hi) = if ida <= idb {
                (&ida, &idb)
            } else {
                (&idb, &ida)
            };
            format!("{lo}-{hi}")
        };
        // Series score for this game, matched by team id.
        let series = comp.series.as_ref();
        let wins_of = |tid: &str| -> i64 {
            series
                .and_then(|s| s.competitors.iter().find(|c| c.id == tid))
                .map_or(0, |c| c.wins)
        };
        let entry = map
            .entry((section.to_string(), round, pair))
            .or_insert(Acc {
                section,
                round,
                title,
                best_id: 0,
                first_id: i64::MAX,
                team_a: String::new(),
                team_b: String::new(),
                id_a: String::new(),
                id_b: String::new(),
                wins_a: 0,
                wins_b: 0,
                completed: false,
            });
        entry.first_id = entry.first_id.min(id);
        // Keep the most recent game's snapshot (latest series score / teams).
        if id >= entry.best_id {
            entry.best_id = id;
            entry.team_a = away.team.label();
            entry.team_b = home.team.label();
            entry.id_a.clone_from(&ida);
            entry.id_b.clone_from(&idb);
            entry.wins_a = wins_of(&ida);
            entry.wins_b = wins_of(&idb);
            entry.completed = series.is_some_and(|s| s.completed);
        }
    }
    let mut accs: Vec<Acc> = map.into_values().collect();
    accs.sort_by(|x, y| {
        nba_section_rank(x.section)
            .cmp(&nba_section_rank(y.section))
            .then(x.round.cmp(&y.round))
            .then(x.first_id.cmp(&y.first_id))
    });
    let mut slot_counter: HashMap<(&str, u32), u32> = HashMap::new();
    let mut raws: Vec<RawSeries> = Vec::new();
    for a in accs {
        let slot = slot_counter.entry((a.section, a.round)).or_insert(0);
        let this_slot = *slot;
        *slot += 1;
        let winner = if !a.completed {
            ""
        } else if a.wins_a > a.wins_b {
            "a"
        } else {
            "b"
        };
        let _ = (&a.id_a, &a.id_b);
        raws.push(RawSeries {
            section: a.section.to_string(),
            round: a.round,
            slot: this_slot,
            round_title: a.title.to_string(),
            team_a: a.team_a,
            team_b: a.team_b,
            score_a: Some(a.wins_a),
            score_b: Some(a.wins_b),
            winner: winner.to_string(),
            match_id: a.best_id,
            feed: [None, None],
        });
    }
    bracket_build::build(&raws)
}

// ----- PWHL playoff bracket --------------------------------------------------

/// The Walter Cup bracket for a season (empty outside the playoffs). The
/// playoffs run from the end of April into June of the season's end year.
///
/// # Errors
///
/// Returns a `reqwest::Error` if the request fails or the response body
/// does not deserialize into the expected shape.
pub async fn fetch_pwhl_bracket(
    client: &reqwest::Client,
    lg: &EspnLeague,
    end_year: i32,
    standings: &[EventInfo],
) -> Result<Vec<BracketRound>, reqwest::Error> {
    let (Some(start), Some(end)) = (ymd(end_year, 4, 1), ymd(end_year, 7, 15)) else {
        return Ok(Vec::new());
    };
    let events = fetch_scoreboard_events(client, lg.espn_sport, lg.league, start, end).await?;
    Ok(pwhl_bracket(events, end_year, standings))
}

/// Assemble the PWHL postseason into rounds. ESPN gives these games no round
/// notes, their ids do not follow the schedule, and `series.completed` stays
/// false after a clinch. So: group the games by team pair, take each team's
/// series wins as the most any game of the pair reported (an unplayed game's
/// block can be empty or stale), orient the pair from its first game so the
/// sides stay put as home ice alternates, and trace each team through its
/// successive opponents, even when the previous series score is stale.
// A flat procedure: long because it has many steps, not because it nests.
// A reviewer is the right check on that, not a line count.
#[allow(clippy::too_many_lines)]
fn pwhl_bracket(events: Vec<Event>, end_year: i32, standings: &[EventInfo]) -> Vec<BracketRound> {
    use std::collections::HashMap;
    struct Acc {
        first: (Timestamp, i64),
        last: (Timestamp, i64),
        last_played: Option<(Timestamp, i64)>,
        team_a: String,
        team_b: String,
        id_a: String,
        id_b: String,
        wins: HashMap<String, i64>,
    }
    let mut map: HashMap<(String, String), Acc> = HashMap::new();
    let mut conferences = HashMap::new();
    for e in events {
        if e.season.kind != 3 {
            continue;
        }
        let (Ok(id), Some(ts)) = (e.id.parse::<i64>(), parse_date(&e.date)) else {
            continue;
        };
        let Some(comp) = e.competitions.into_iter().next() else {
            continue;
        };
        let (Some(away), Some(home)) = (
            comp.competitors.iter().find(|c| c.home_away == "away"),
            comp.competitors.iter().find(|c| c.home_away == "home"),
        ) else {
            continue;
        };
        let (ida, idb) = (away.team.id.clone(), home.team.id.clone());
        if ida.is_empty() || idb.is_empty() {
            continue;
        }
        // ESPN fills undecided slots with placeholder competitors.
        let (label_a, label_b) = (away.team.label(), home.team.label());
        if [&label_a, &label_b]
            .iter()
            .any(|l| l.is_empty() || l.eq_ignore_ascii_case("TBD"))
        {
            continue;
        }
        let pair = if ida <= idb {
            (ida.clone(), idb.clone())
        } else {
            (idb.clone(), ida.clone())
        };
        for team in [&away.team, &home.team] {
            let name = team.full_name();
            if let Some(index) = standings
                .iter()
                .position(|table| table.standings.iter().any(|row| row.team == name))
            {
                conferences.insert(team.id.clone(), index);
            }
        }
        let played = (e.status.r#type.state == "post").then_some((ts, id));
        let wins: HashMap<String, i64> = comp
            .series
            .iter()
            .flat_map(|s| s.competitors.iter().map(|c| (c.id.clone(), c.wins)))
            .collect();
        let acc = map.entry(pair).or_insert_with(|| Acc {
            first: (ts, id),
            last: (ts, id),
            last_played: None,
            team_a: label_a.clone(),
            team_b: label_b.clone(),
            id_a: ida.clone(),
            id_b: idb.clone(),
            wins: HashMap::new(),
        });
        // Side a is game 1's away team (the lower seed) and side b its home team
        // (the higher seed), so the orientation holds still as home ice alternates.
        if (ts, id) < acc.first {
            acc.first = (ts, id);
            (acc.team_a, acc.team_b, acc.id_a, acc.id_b) = (label_a, label_b, ida, idb);
        }
        if (ts, id) > acc.last {
            acc.last = (ts, id);
        }
        if played > acc.last_played {
            acc.last_played = played;
        }
        // Series wins only go up, so an unplayed game's block cannot lower them.
        for (tid, w) in wins {
            let best = acc.wins.entry(tid).or_insert(0);
            *best = (*best).max(w);
        }
    }
    let mut series: Vec<Acc> = map.into_values().collect();
    series.sort_by_key(|s| (s.first, s.last.1));

    // Without all eight opening teams, two wins could be a conference-final
    // lead. An empty result keeps the cached bracket until the feed fills in.
    if end_year >= 2027 {
        let opening_teams: std::collections::HashSet<_> = series
            .iter()
            .take(4)
            .flat_map(|s| [&s.id_a, &s.id_b])
            .collect();
        if opening_teams.len() != 8 {
            return Vec::new();
        }
        // With both conference finals missing, a lone fifth series could be
        // the Cup Final. Confirm its conference before showing it on its own.
        if let [_, _, _, _, fifth] = series.as_slice()
            && (standings.len() != 2
                || !conferences.contains_key(&fifth.id_a)
                || conferences.get(&fifth.id_a) != conferences.get(&fifth.id_b))
        {
            series.truncate(4);
        }
    }

    // Single elimination: facing a new opponent proves advancement even
    // when the previous series hasn't reported the clinching win yet.
    let mut previous: HashMap<String, (usize, &str)> = HashMap::new();
    let mut slot_counter: HashMap<u32, u32> = HashMap::new();
    let mut raws: Vec<RawSeries> = Vec::new();
    for s in series {
        let prior = [&s.id_a, &s.id_b].map(|id| previous.get(id).copied());
        // In a two-round bracket, one semifinal identifies the final. In
        // the expanded bracket both teams must come from the same round.
        let round = match prior {
            [None, None] => 0,
            [Some(_), None] | [None, Some(_)] if end_year < 2027 => 1,
            [Some((a, _)), Some((b, _))] if raws[a].round == raws[b].round => raws[a].round + 1,
            _ => continue,
        };
        let feed = prior.map(|entry| {
            entry.map(|(index, side)| {
                let source = &mut raws[index];
                if source.winner.is_empty() {
                    source.winner = side.to_string();
                    source.score_a = None;
                    source.score_b = None;
                }
                (String::new(), source.round, source.slot)
            })
        });
        // ESPN may list only one conference final while the other pairing
        // is undecided. The season format fixes both the title and the clinch.
        let (title, to_clinch) = match (end_year >= 2027, round) {
            (true, 0) => ("First Round".to_string(), 2),
            (true, 1) => ("Conference Finals".to_string(), 3),
            (false, 0) => ("Semifinals".to_string(), 3),
            (true, 2) | (false, 1) => ("Walter Cup Final".to_string(), 3),
            _ => (format!("Round {}", round + 1), 3),
        };
        let wins_a = s.wins.get(&s.id_a).copied().unwrap_or(0);
        let wins_b = s.wins.get(&s.id_b).copied().unwrap_or(0);
        let winner = if wins_a >= to_clinch {
            "a"
        } else if wins_b >= to_clinch {
            "b"
        } else {
            ""
        };
        let slot = slot_counter.entry(round).or_default();
        previous.insert(s.id_a, (raws.len(), "a"));
        previous.insert(s.id_b, (raws.len(), "b"));
        raws.push(RawSeries {
            section: String::new(),
            round,
            slot: *slot,
            round_title: title,
            team_a: s.team_a,
            team_b: s.team_b,
            score_a: Some(wins_a),
            score_b: Some(wins_b),
            winner: winner.to_string(),
            // Link the last game played; a scheduled one has no box score yet.
            match_id: s.last_played.unwrap_or(s.last).1,
            feed,
        });
        *slot += 1;
    }
    bracket_build::build(&raws)
}

fn nba_section_rank(section: &str) -> u8 {
    match section {
        "east" => 0,
        "west" => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nba_has_no_play_timeline_even_if_espn_sends_scoring_plays() {
        let summary: RawSummary =
            serde_json::from_str(include_str!("testdata/espn_nfl_summary_401772988.json")).unwrap();
        assert!(!summary.scoring_plays.is_empty());
        assert_eq!(to_box_score(&summary, &NBA).timeline, []);
    }

    #[test]
    fn nfl_timeline_merges_turnovers_without_duplicating_a_pick_six() {
        let s: RawSummary =
            serde_json::from_str(include_str!("testdata/espn_nfl_summary_401772988.json")).unwrap();
        let out = to_box_score(&s, &NFL);
        assert_eq!(out.timeline.len(), 11, "9 scoring plays and 2 turnovers");
        let to: Vec<_> = out
            .timeline
            .iter()
            .filter(|e| e.kind == "turnover")
            .collect();
        assert_eq!(to.len(), 2, "the pick-six is a scoring play only");
        let sack = out
            .timeline
            .iter()
            .find(|e| e.description.starts_with("Fumble: "))
            .expect("the sack fumble is listed");
        assert_eq!(
            (
                sack.segment.as_str(),
                sack.clock.as_str(),
                sack.team.as_str()
            ),
            ("Q3", "0:16", "SEA")
        );
        let i = out
            .timeline
            .iter()
            .position(|e| e.description.starts_with("Interception: "))
            .unwrap();
        assert_eq!(
            i, 7,
            "after the 12:27 Q4 touchdown, before the 5:35 field goal"
        );
        let e = &out.timeline[i];
        assert_eq!(
            (e.segment.as_str(), e.clock.as_str(), e.team.as_str()),
            ("Q4", "8:49", "SEA")
        );
        assert!(
            e.description
                .starts_with("Interception: (No Huddle, Shotgun) D.Maye pass deep middle")
        );
    }

    #[test]
    fn nfl_scoring_rows_say_what_kind_of_play_they_are() {
        let s: RawSummary =
            serde_json::from_str(include_str!("testdata/espn_nfl_summary_401772988.json")).unwrap();
        let out = to_box_score(&s, &NFL);
        let d = |kind: &str| -> Vec<&str> {
            out.timeline
                .iter()
                .filter(|e| e.kind == kind)
                .map(|e| e.description.as_str())
                .collect()
        };
        assert!(
            d("fg")
                .iter()
                .all(|t| t.starts_with("Field goal: Jason Myers"))
        );
        assert_eq!(d("fg").len(), 5);
        assert!(d("td").iter().all(|t| t.starts_with("Touchdown: ")));
        assert_eq!(d("td").len(), 4);
        assert_eq!(scoring_prefix("SF"), "Safety: ");
        assert_eq!(scoring_prefix("XX"), "");
    }

    fn drive_play(kind: &str, scoring: bool) -> RawDrivePlay {
        serde_json::from_value(serde_json::json!({
            "id": "1", "text": "x", "scoringPlay": scoring, "type": {"text": kind}
        }))
        .unwrap()
    }

    #[test]
    fn turnover_label_covers_every_branch() {
        let l = |k: &str| turnover_label(&drive_play(k, false));
        assert_eq!(l("Pass Interception Return"), Some("Interception"));
        assert_eq!(l("Fumble Recovery (Opponent)"), Some("Fumble"));
        assert_eq!(l("Sack Opp Fumble Recovery"), Some("Fumble"));
        assert_eq!(l("Muffed Punt Recovery (Opponent)"), Some("Muffed punt"));
        assert_eq!(l("Blocked Punt Recovery (Opponent)"), Some("Turnover"));
        assert_eq!(l("Fumble Recovery (Own)"), None);
        assert_eq!(l("Rush"), None);
        assert_eq!(
            turnover_label(&drive_play("Pass Interception Return", true)),
            None
        );
    }

    #[test]
    fn summary_is_final_reads_the_header_status() {
        let s: RawSummary =
            serde_json::from_str(include_str!("testdata/espn_nfl_summary_401772988.json")).unwrap();
        assert!(summary_is_final(&s));
        let live: RawSummary = serde_json::from_str(
            r#"{"header":{"competitions":[{"status":{"type":{"completed":false}}}]}}"#,
        )
        .unwrap();
        assert!(!summary_is_final(&live));
        assert!(!summary_is_final(&RawSummary::default()));
    }

    #[test]
    fn pwhl_standings_rows_read_w_l_otl_with_points() {
        let resp: StandingsResp = serde_json::from_str(
            r#"{"children":[{"name":"Eastern Conference","abbreviation":"East","standings":{"entries":[
            {"team":{"displayName":"Montréal Victoire"},"stats":[
                {"name":"wins","value":22},{"name":"losses","value":6},{"name":"OTLosses","value":2},
                {"name":"OTWins","value":6},{"name":"points","value":62,"displayValue":"62"}]}]}}]}"#,
        )
        .unwrap();
        let t = conferences_from(resp, &PWHL);
        assert_eq!(t.len(), 1);
        assert_eq!(
            (
                t[0].event.as_str(),
                t[0].stage.as_str(),
                t[0].sport,
                t[0].tournament_id
            ),
            ("PWHL", "Eastern", Sport::Nhl, 800)
        );
        let r = &t[0].standings[0];
        assert_eq!(
            (r.team.as_str(), r.wins, r.losses, r.ties, r.gb.as_str()),
            ("Montréal Victoire", 22, 6, 2, "62")
        );
    }

    #[test]
    fn pwhl_bracket_2026_walter_cup() {
        let sb: Scoreboard =
            serde_json::from_str(include_str!("testdata/espn_pwhl_postseason_2026.json")).unwrap();
        let rounds = pwhl_bracket(sb.events, 2026, &[]);
        assert_eq!(rounds.len(), 2);
        assert_eq!(rounds[0].title, "Semifinals");
        let semis: Vec<_> = rounds[0]
            .matches
            .iter()
            .map(|m| {
                (
                    m.team_a.as_str(),
                    m.team_b.as_str(),
                    m.score_a,
                    m.score_b,
                    m.winner.as_str(),
                )
            })
            .collect();
        assert_eq!(
            semis,
            vec![
                // The builder orders the semifinals to line up with the final
                // (Charge is its side a), not by first game (Apr 30 Fleet, May 2 Frost).
                // Each series keeps the sides of its first game (away a, home b).
                ("Charge", "Fleet", Some(3), Some(1), "a"),
                ("Frost", "Victoire", Some(2), Some(3), "b"),
            ]
        );
        assert_eq!(rounds[1].title, "Walter Cup Final");
        let f = &rounds[1].matches[0];
        assert_eq!(
            (
                f.team_a.as_str(),
                f.team_b.as_str(),
                f.score_a,
                f.score_b,
                f.winner.as_str()
            ),
            ("Charge", "Victoire", Some(1), Some(3), "b")
        );
        assert_eq!(f.match_id, 401_935_274); // the May 20 clincher
    }

    #[test]
    fn pwhl_bracket_2026_keeps_the_final_with_one_missing_semifinal() {
        let mut sb: Scoreboard =
            serde_json::from_str(include_str!("testdata/espn_pwhl_postseason_2026.json")).unwrap();
        sb.events.retain(|event| {
            !event.competitions[0]
                .competitors
                .iter()
                .any(|side| side.team.label() == "Frost")
        });
        let rounds = pwhl_bracket(sb.events, 2026, &[]);
        assert_eq!(rounds.len(), 2);
        assert_eq!(rounds[1].title, "Walter Cup Final");
        let cup = &rounds[1].matches[0];
        assert_eq!(cup.feeders, [(0, 0)]);
        assert_eq!(cup.match_id, 401_935_274);
        assert_eq!(cup.winner, "b");
    }

    fn pwhl_series(day: u8, a: &str, b: &str, wins_a: i64, wins_b: i64) -> Event {
        serde_json::from_value(serde_json::json!({
            "id": day.to_string(),
            "date": format!("2027-05-{day:02}T23:00Z"),
            "season": {"type": 3},
            "status": {"type": {"state": "post"}},
            "competitions": [{
                "competitors": [
                    {"homeAway": "away", "team": {"id": a, "shortDisplayName": a}},
                    {"homeAway": "home", "team": {"id": b, "shortDisplayName": b}}
                ],
                "series": {"competitors": [
                    {"id": a, "wins": wins_a}, {"id": b, "wins": wins_b}
                ]}
            }]
        }))
        .unwrap()
    }

    #[test]
    fn pwhl_bracket_2027_advances_first_round_winners_after_two_wins() {
        for (wins, winner) in [(2, ""), (3, "b")] {
            let events = vec![
                pwhl_series(1, "Charge", "Fleet", 2, 0),
                pwhl_series(2, "Sirens", "Victoire", 1, 2),
                pwhl_series(3, "Torrent", "Frost", 2, 1),
                pwhl_series(4, "Clutch", "Goldeneyes", 0, 2),
                pwhl_series(10, "Charge", "Victoire", 3, 2),
                pwhl_series(11, "Torrent", "Goldeneyes", 1, 3),
                pwhl_series(20, "Charge", "Goldeneyes", 1, wins),
            ];
            let rounds = pwhl_bracket(events, 2027, &[]);
            assert_eq!(rounds.len(), 3);
            assert_eq!(rounds[0].title, "First Round");
            assert_eq!(rounds[0].matches.len(), 4);
            for (id, side) in [(1, "a"), (2, "b"), (3, "a"), (4, "b")] {
                let series = rounds[0].matches.iter().find(|m| m.match_id == id).unwrap();
                assert_eq!(series.winner, side);
            }
            assert_eq!(rounds[1].title, "Conference Finals");
            assert_eq!(rounds[1].matches.len(), 2);
            for m in &rounds[1].matches {
                assert_eq!(m.feeders.len(), 2);
            }
            assert_eq!(rounds[2].title, "Walter Cup Final");
            assert_eq!(rounds[2].matches.len(), 1);
            assert_eq!(rounds[2].matches[0].feeders.len(), 2);
            assert_eq!(rounds[2].matches[0].winner, winner);
        }
    }

    fn pwhl_conferences() -> Vec<EventInfo> {
        conferences_from(
            serde_json::from_value(serde_json::json!({"children": [
                {"name": "East", "standings": {"entries": [
                    {"team": {"displayName": "Charge"}}, {"team": {"displayName": "Victoire"}}
                ]}},
                {"name": "West", "standings": {"entries": [{"team": {"displayName": "Goldeneyes"}}]}}
            ]}))
            .unwrap(),
            &PWHL,
        )
    }

    #[test]
    fn pwhl_bracket_2027_lone_conference_final_still_needs_three_wins() {
        let events = vec![
            pwhl_series(1, "Charge", "Fleet", 2, 1),
            pwhl_series(2, "Sirens", "Victoire", 0, 2),
            pwhl_series(3, "Torrent", "Frost", 1, 1),
            pwhl_series(4, "Clutch", "Goldeneyes", 0, 1),
            pwhl_series(10, "Charge", "Victoire", 2, 0),
        ];
        let rounds = pwhl_bracket(events, 2027, &pwhl_conferences());
        assert_eq!(rounds.len(), 2);
        assert_eq!(rounds[0].title, "First Round");
        let open = rounds[0].matches.iter().find(|m| m.match_id == 3).unwrap();
        assert_eq!(open.winner, "");
        assert_eq!(rounds[1].title, "Conference Finals");
        assert_eq!(rounds[1].matches[0].winner, "");
    }

    #[test]
    fn pwhl_bracket_missing_openers_cannot_prove_a_two_win_clinch() {
        for first in [None, Some(pwhl_series(1, "Charge", "Fleet", 2, 1))] {
            let mut events = vec![
                pwhl_series(3, "Torrent", "Frost", 1, 1),
                pwhl_series(4, "Clutch", "Goldeneyes", 0, 2),
                pwhl_series(10, "Charge", "Victoire", 2, 1),
            ];
            events.extend(first);
            assert_eq!(pwhl_bracket(events, 2027, &[]), []);
        }
    }

    #[test]
    fn pwhl_bracket_cup_final_waits_for_both_conference_finals() {
        for east in [false, true] {
            let mut events = vec![
                pwhl_series(1, "Charge", "Fleet", 2, 1),
                pwhl_series(2, "Sirens", "Victoire", 0, 2),
                pwhl_series(3, "Torrent", "Frost", 2, 0),
                pwhl_series(4, "Clutch", "Goldeneyes", 0, 2),
                pwhl_series(20, "Goldeneyes", "Charge", 2, 1),
            ];
            if east {
                events.push(pwhl_series(10, "Charge", "Victoire", 3, 0));
            }
            let rounds = pwhl_bracket(events, 2027, &pwhl_conferences());
            assert_eq!(rounds.len(), if east { 2 } else { 1 });
            if east {
                assert_eq!(rounds[1].matches.len(), 1);
                assert_eq!(rounds[1].matches[0].match_id, 10);
            }
        }
    }

    #[test]
    fn pwhl_bracket_missing_series_wins_do_not_make_a_new_opener() {
        let events = vec![
            pwhl_series(1, "Charge", "Fleet", 1, 1),
            pwhl_series(2, "Sirens", "Victoire", 0, 0),
            pwhl_series(3, "Torrent", "Frost", 2, 0),
            pwhl_series(4, "Clutch", "Goldeneyes", 0, 2),
            pwhl_series(10, "Charge", "Victoire", 2, 0),
            pwhl_series(11, "Torrent", "Goldeneyes", 1, 1),
        ];
        let rounds = pwhl_bracket(events, 2027, &[]);
        assert_eq!(rounds[0].matches.len(), 4);
        for (id, winner) in [(1, "a"), (2, "b")] {
            let prior = rounds[0].matches.iter().find(|m| m.match_id == id).unwrap();
            assert_eq!(prior.winner, winner);
            assert_eq!((prior.score_a, prior.score_b), (None, None));
        }
        let conference = &rounds[1].matches[0];
        assert_eq!(conference.winner, "");
        assert_eq!(conference.feeders, [(0, 0), (0, 1)]);
    }

    /// The first 8 postseason games by date, plus an unplayed Victoire-Frost
    /// game after them with no series block.
    fn pwhl_early_postseason_events() -> Vec<Event> {
        let mut raw: serde_json::Value =
            serde_json::from_str(include_str!("testdata/espn_pwhl_postseason_2026.json")).unwrap();
        let mut evs = raw["events"].as_array().unwrap().clone();
        evs.sort_by_key(|e| e["date"].as_str().unwrap().to_string());
        evs.truncate(8);
        let mut extra = evs[6].clone(); // May 9 Victoire at Frost
        extra["id"] = "401999999".into();
        extra["date"] = "2026-05-11T23:00Z".into();
        extra["status"]["type"]["state"] = "pre".into();
        extra["competitions"][0]["status"]["type"]["state"] = "pre".into();
        extra["competitions"][0]["status"]["type"]["completed"] = false.into();
        for c in extra["competitions"][0]["competitors"]
            .as_array_mut()
            .unwrap()
        {
            c["score"] = "".into();
        }
        extra["competitions"][0]
            .as_object_mut()
            .unwrap()
            .remove("series");
        evs.push(extra);
        raw["events"] = evs.into();
        serde_json::from_value::<Scoreboard>(raw).unwrap().events
    }

    #[test]
    fn pwhl_bracket_ignores_unplayed_games_and_keeps_orientation() {
        let rounds = pwhl_bracket(pwhl_early_postseason_events(), 2026, &[]);
        assert_eq!(rounds.len(), 1);
        assert_eq!(rounds[0].matches.len(), 2);
        // Two series in one round are never the Final.
        assert_ne!(rounds[0].title, "Walter Cup Final");
        let by = |a: &str, b: &str| {
            rounds[0]
                .matches
                .iter()
                .find(|m| (m.team_a == a && m.team_b == b) || (m.team_a == b && m.team_b == a))
                .unwrap()
        };
        let fleet = by("Fleet", "Charge");
        assert_eq!(
            fleet.winner,
            if fleet.team_a == "Charge" { "a" } else { "b" }
        );
        let mut fs = [fleet.score_a.unwrap(), fleet.score_b.unwrap()];
        fs.sort_unstable();
        assert_eq!(fs, [1, 3]);
        let frost = by("Frost", "Victoire");
        assert_eq!(frost.winner, "");
        assert_eq!((frost.score_a, frost.score_b), (Some(2), Some(2)));
        // The cell links the last played game, not the scheduled one after it.
        assert_ne!(frost.match_id, 401_999_999);
        let played = pwhl_early_postseason_events()
            .into_iter()
            .filter(|e| e.status.r#type.state == "post" && e.id != "401999999")
            .filter(|e| {
                let t: Vec<_> = e.competitions[0]
                    .competitors
                    .iter()
                    .map(|c| c.team.label())
                    .collect();
                t.iter().any(|l| l == "Frost") && t.iter().any(|l| l == "Victoire")
            })
            .max_by_key(|e| e.date.clone())
            .unwrap();
        assert_eq!(frost.match_id.to_string(), played.id);
    }

    #[test]
    fn pwhl_bracket_lone_round_zero_series_is_not_the_final() {
        let mut evs = pwhl_early_postseason_events();
        evs.retain(|e| e.id == "401935394" || e.id == "401935347");
        let rounds = pwhl_bracket(evs, 2026, &[]);
        assert_eq!(rounds.len(), 1);
        assert_ne!(rounds[0].title, "Walter Cup Final");
    }

    #[test]
    fn pwhl_bracket_skips_placeholder_competitors() {
        let mut evs = pwhl_early_postseason_events();
        for e in &mut evs {
            for c in &mut e.competitions[0].competitors {
                if c.team.id == "135279" {
                    c.team.short_display_name = "TBD".into();
                }
            }
        }
        let rounds = pwhl_bracket(evs, 2026, &[]);
        assert_eq!(rounds.iter().map(|r| r.matches.len()).sum::<usize>(), 1);
    }

    #[test]
    fn pwhl_scoreboard_normalizes_under_hockey() {
        let sb: Scoreboard =
            serde_json::from_str(include_str!("testdata/espn_pwhl_scoreboard_20261205.json"))
                .unwrap();
        let ms: Vec<NormalizedMatch> = sb
            .events
            .into_iter()
            .filter_map(|e| to_match(e, &PWHL))
            .collect();
        assert_eq!(ms.len(), 3);
        let m = ms.iter().find(|m| m.id == 401_935_191).unwrap();
        assert_eq!((m.sport, m.league.as_str()), (Sport::Nhl, "PWHL"));
        assert_eq!(
            (m.team_a.label.as_str(), m.team_b.label.as_str()),
            ("Torrent", "Goldeneyes")
        );
        assert_eq!(
            (m.team_a.name.as_str(), m.team_b.name.as_str()),
            ("Seattle Torrent", "Vancouver Goldeneyes")
        );
        assert_eq!((m.team_a.score, m.team_b.score), (Some(2), Some(3)));
        assert_eq!(m.status, MatchStatus::Finished);
        assert!(
            m.team_b_logo.contains("teamlogos/pwhl/500/"),
            "{}",
            m.team_b_logo
        );
        assert!(m.venue_tz.is_none());
        assert_eq!(m.streams.len(), 0);
    }

    /// A finished knockout match with real teams (side `w` won).
    fn kn(kind: i64, id: i64, a: &str, b: &str, w: usize) -> KnMatch {
        KnMatch {
            id,
            kind,
            date: format!("2026-07-{id:02}"),
            name: [a.into(), b.into()],
            score: [Some(1), Some(0)],
            won: [w == 0, w == 1],
            ph: [None, None],
        }
    }

    /// An unseeded knockout match, both sides "<prev> N Winner" placeholders.
    fn kn_ph(kind: i64, id: i64, date: &str, a: (u32, bool), b: (u32, bool)) -> KnMatch {
        KnMatch {
            id,
            kind,
            date: date.into(),
            name: [String::new(), String::new()],
            score: [None, None],
            won: [false, false],
            ph: [Some(a), Some(b)],
        }
    }

    #[test]
    fn soccer_bracket_honors_placeholder_crossovers_and_third_place() {
        // A tiny 8-team knockout: QF (4) → SF (2) → Final (1), + a 3rd-place game.
        // QF ids 1..4 are the seeded, played round. SF/Final/3rd are placeholders,
        // whose indices encode the real crossover (SF1 ← QF1&QF2, SF2 ← QF3&QF4).
        let matches = vec![
            kn(4, 1, "A", "B", 0),                             // QF1 → A
            kn(4, 2, "C", "D", 1),                             // QF2 → D
            kn(4, 3, "E", "F", 0),                             // QF3 → E
            kn(4, 4, "G", "H", 1),                             // QF4 → H
            kn_ph(2, 5, "2026-07-10", (2, false), (1, false)), // SF1 ← QF2, QF1
            kn_ph(2, 6, "2026-07-11", (4, false), (3, false)), // SF2 ← QF4, QF3
            kn_ph(3, 7, "2026-07-18", (1, true), (2, true)),   // 3rd ← SF losers
            kn_ph(1, 8, "2026-07-19", (2, false), (1, false)), // Final ← SF winners
        ];
        let rounds = soccer_bracket(matches);
        // Columns: QF, SF, Final (main tree) then Third.
        assert_eq!(rounds.len(), 4);
        assert_eq!(rounds[0].title, "Quarterfinals");
        assert_eq!(rounds[0].matches.len(), 4);
        assert_eq!(rounds[3].section, "third");
        assert_eq!(rounds[3].title, "Third Place");
        assert!(
            rounds[3].matches[0].feeders.is_empty(),
            "3rd place is feeder-less"
        );
        // SF column is index 1. Each SF is fed by its two QFs (the real crossover,
        // SF1 ← QF1&QF2), which the planar reorder lays out as an adjacent pair; the
        // two SFs draw from disjoint pairs covering all four QFs.
        let sf1: Vec<usize> = rounds[1].matches[0]
            .feeders
            .iter()
            .map(|&(_, p)| p)
            .collect();
        let sf2: Vec<usize> = rounds[1].matches[1]
            .feeders
            .iter()
            .map(|&(_, p)| p)
            .collect();
        assert_eq!(sf1.len(), 2);
        assert_eq!(sf1[0].abs_diff(sf1[1]), 1, "SF1 feeders adjacent");
        let mut all: Vec<usize> = sf1.into_iter().chain(sf2).collect();
        all.sort_unstable();
        assert_eq!(all, vec![0, 1, 2, 3], "the two SFs cover all four QFs");
        // Final (column 2) feeds from the two SFs (column 1).
        assert_eq!(rounds[2].title, "Final");
        let fin = &rounds[2].matches[0];
        assert!(fin.feeders.contains(&(1, 0)) && fin.feeders.contains(&(1, 1)));
    }

    #[test]
    fn soccer_bracket_resolves_placeholder_index_collision() {
        // Mirrors the real World-Cup case: a next-round match names one seeded side
        // and one "… N Winner" placeholder whose index lands on the *seeded* side's
        // own prior match. Elimination must send it to the remaining undecided one.
        let mixed = |id: i64, real: &str, ph: u32| KnMatch {
            id,
            kind: 8,
            date: format!("2026-07-{id:02}"),
            name: [real.into(), String::new()],
            score: [None, None],
            won: [false, false],
            ph: [None, Some((ph, false))],
        };
        let matches = vec![
            kn(16, 1, "P", "x", 0),                    // R32 s0 → P (decided)
            kn(16, 2, "Q", "y", 0),                    // R32 s1 → Q (decided)
            kn_ph(16, 3, "d", (1, false), (2, false)), // R32 s2 undecided
            kn_ph(16, 4, "d", (3, false), (4, false)), // R32 s3 undecided
            mixed(5, "P", 3), // R16 s0: P + "R32 #3 Winner" (→ undecided s2)
            mixed(6, "Q", 2), // R16 s1: Q + "R32 #2 Winner" (→ decided s1: collision)
        ];
        let rounds = soccer_bracket(matches);
        // Two columns (the 4-match round then the 2-match round); the next round is
        // col 1, fed from col 0.
        let r16 = &rounds[1];
        // The planar reorder makes each R16 match's two feeders an adjacent pair,
        // and the two matches cover all four first-round slots exactly once — so the
        // collision was resolved to a distinct feeder (not a duplicate), and the
        // connectors don't cross.
        let m0 = sorted(&r16.matches[0].feeders);
        let m1 = sorted(&r16.matches[1].feeders);
        assert_eq!(m0.len(), 2);
        assert_eq!(m0[1].1 - m0[0].1, 1, "R16 s0 feeders adjacent");
        assert_eq!(m1[1].1 - m1[0].1, 1, "R16 s1 feeders adjacent");
        let mut all: Vec<usize> = m0.iter().chain(&m1).map(|&(_, p)| p).collect();
        all.sort_unstable();
        assert_eq!(all, vec![0, 1, 2, 3]);
    }

    fn sorted(v: &[(usize, usize)]) -> Vec<(usize, usize)> {
        let mut v = v.to_vec();
        v.sort_unstable();
        v
    }

    /// Live smoke test against ESPN — run with `cargo test --features ssr -- --ignored
    /// espn_live_soccer_bracket --nocapture` while a World Cup is on. Prints the
    /// assembled bracket for eyeballing; asserts it isn't empty and converges.
    #[tokio::test]
    #[ignore = "hits the live ESPN API"]
    async fn espn_live_soccer_bracket() {
        let client = reqwest::Client::new();
        let rounds = fetch_soccer_bracket(&client, &WORLD_CUP, 2026)
            .await
            .unwrap();
        for r in &rounds {
            println!("[{}] {} ({} matches)", r.section, r.title, r.matches.len());
            for (i, m) in r.matches.iter().enumerate() {
                println!(
                    "   {i}: {} {:?} vs {} {:?}  win={}  feeders={:?}",
                    m.team_a, m.score_a, m.team_b, m.score_b, m.winner, m.feeders
                );
            }
        }
        assert!(!rounds.is_empty(), "a World Cup knockout bracket was built");
        assert!(
            rounds.iter().any(|r| r.title == "Final"),
            "the bracket reaches a Final"
        );
    }

    fn print_bracket(label: &str, rounds: &[BracketRound]) {
        println!("== {label} ==");
        for r in rounds {
            println!("[{}] {} ({} series)", r.section, r.title, r.matches.len());
            for (i, m) in r.matches.iter().enumerate() {
                println!(
                    "   {i}: {} {:?} vs {} {:?} win={} feeders={:?}",
                    m.team_a, m.score_a, m.team_b, m.score_b, m.winner, m.feeders
                );
            }
        }
    }

    #[tokio::test]
    #[ignore = "hits the live ESPN API"]
    async fn espn_live_nba_bracket() {
        let client = reqwest::Client::new();
        let rounds = fetch_nba_bracket(&client, &NBA, 2026).await.unwrap();
        print_bracket("NBA 2026", &rounds);
        assert!(!rounds.is_empty(), "{rounds:?}");
        assert!(rounds.iter().any(|r| r.section == "final"));
    }

    #[tokio::test]
    #[ignore = "hits the live ESPN API"]
    async fn espn_live_nfl_bracket() {
        let client = reqwest::Client::new();
        // The 2025 NFL season's playoffs play in Jan/Feb 2026.
        let rounds = fetch_nfl_bracket(&client, &NFL, 2025).await.unwrap();
        print_bracket("NFL 2025", &rounds);
        assert!(!rounds.is_empty(), "{rounds:?}");
        assert!(rounds.iter().any(|r| r.section == "final"));
    }

    /// The poller's own request: the NFL schedule over its window (a week back, a
    /// month ahead). Run in season — off-season the window can be legitimately empty.
    #[tokio::test]
    #[ignore = "hits the live ESPN API"]
    async fn espn_live_nfl_schedule() {
        use jiff::ToSpan;
        let client = reqwest::Client::new();
        let today = utc_date(Timestamp::now());
        let (start, end) = (today - 8.days(), today + 30.days());
        let games = fetch_schedule(&client, &NFL, start, end).await.unwrap();
        println!("{} NFL games {start} … {end}", games.len());
        assert!(!games.is_empty());
        assert!(games.iter().all(|m| {
            let d = utc_date(m.begin_at);
            d >= start && d <= end
        }));
    }

    #[test]
    fn parse_date_takes_espn_minutes_and_full_rfc3339() {
        let want = "2026-01-15T19:00:00Z".parse::<Timestamp>().unwrap();
        assert_eq!(parse_date("2026-01-15T19:00Z"), Some(want));
        assert_eq!(parse_date("2026-01-15T19:00:00Z"), Some(want));
        assert_eq!(parse_date("2026-01-15T14:00:00-05:00"), Some(want));
        assert_eq!(parse_date("not a date"), None);
    }

    #[test]
    fn scoreboard_months_spans_a_year_boundary() {
        let d = jiff::civil::date;
        assert_eq!(
            scoreboard_months(d(2026, 12, 1), d(2027, 3, 1)),
            ["202612", "202701", "202702", "202703"]
        );
        assert_eq!(
            scoreboard_months(d(2026, 10, 4), d(2026, 10, 4)),
            ["202610"]
        );
        assert_eq!(
            scoreboard_months(d(2026, 10, 5), d(2026, 10, 4)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn live_labels_follow_the_espn_status() {
        let st = |name: &str, state: &str, period: i64, clock: &str| Status {
            r#type: StatusType {
                state: state.into(),
                name: name.into(),
            },
            period,
            display_clock: clock.into(),
        };
        assert_eq!(
            live_label(&st("STATUS_IN_PROGRESS", "in", 2, "4:08"), &NFL, 2),
            "Q2 4:08"
        );
        assert_eq!(
            live_label(&st("STATUS_HALFTIME", "in", 2, "0:00"), &NFL, 2),
            "Half"
        );
        assert_eq!(
            live_label(&st("STATUS_END_PERIOD", "in", 3, "0:00"), &NFL, 2),
            "End Q3"
        );
        assert_eq!(
            live_label(&st("STATUS_IN_PROGRESS", "in", 5, "3:12"), &NFL, 2),
            "OT 3:12"
        );
        assert_eq!(
            live_label(&st("STATUS_IN_PROGRESS", "in", 6, "1:00"), &NFL, 2),
            "2OT 1:00"
        );
        assert_eq!(
            live_label(&st("STATUS_FINAL", "post", 4, "0:00"), &NFL, 2),
            ""
        );
    }

    #[test]
    fn hockey_live_labels_match_the_nhl_style() {
        let st = |state: &str, name: &str, period: i64, clock: &str| Status {
            r#type: StatusType {
                state: state.into(),
                name: name.into(),
            },
            period,
            display_clock: clock.into(),
        };
        assert_eq!(
            live_label(&st("in", "STATUS_IN_PROGRESS", 2, "9:14"), &PWHL, 2),
            "P2 9:14"
        );
        assert_eq!(
            live_label(&st("in", "STATUS_END_PERIOD", 1, "0:00"), &PWHL, 2),
            "P1 INT"
        );
        assert_eq!(
            live_label(&st("in", "STATUS_IN_PROGRESS", 4, "3:12"), &PWHL, 2),
            "OT 3:12"
        );
        assert_eq!(
            live_label(&st("in", "STATUS_IN_PROGRESS", 5, "0:00"), &PWHL, 2),
            "SO"
        );
        assert_eq!(
            live_label(&st("in", "STATUS_SHOOTOUT", 5, "0:00"), &PWHL, 3),
            "SO"
        );
        assert_eq!(
            live_label(&st("in", "STATUS_IN_PROGRESS", 5, "0:42"), &PWHL, 3),
            "2OT 0:42"
        );
        assert_eq!(
            live_label(&st("post", "STATUS_FINAL", 3, "0:00"), &PWHL, 2),
            ""
        );
        assert_eq!(
            live_label(&st("in", "STATUS_IN_PROGRESS", 2, "4:08"), &NBA, 2),
            "Q2 4:08"
        );
    }

    /// Captured during SNF on 2026-10-04: DET @ CAR in the 2nd quarter, and the
    /// afternoon's IND @ WSH final.
    #[test]
    fn parses_live_updates_from_a_captured_scoreboard() {
        let sb: Scoreboard =
            serde_json::from_str(include_str!("testdata/espn_nfl_live_20261004.json")).unwrap();
        let ups: Vec<LiveUpdate> = sb
            .events
            .iter()
            .filter_map(|e| live_update(e, &NFL))
            .collect();
        assert_eq!(
            ups,
            [
                LiveUpdate {
                    sport: Sport::Nfl,
                    id: 401_872_978,
                    status: MatchStatus::Live,
                    score_a: Some(13),
                    score_b: Some(16),
                    detail: "Q2 0:10".into(),
                },
                LiveUpdate {
                    sport: Sport::Nfl,
                    id: 401_872_965,
                    status: MatchStatus::Finished,
                    score_a: Some(30),
                    score_b: Some(13),
                    detail: String::new(),
                },
            ]
        );
    }

    #[tokio::test]
    #[ignore = "hits the live ESPN API"]
    async fn espn_live_scores() {
        let day = crate::live::et_day(Timestamp::now());
        let ups = fetch_live(&reqwest::Client::new(), &NFL, day)
            .await
            .unwrap();
        for u in &ups {
            println!(
                "{} {:?} {:?}-{:?} {}",
                u.id, u.status, u.score_a, u.score_b, u.detail
            );
        }
        assert!(!ups.is_empty(), "no NFL games filed under {day}");
    }

    #[test]
    fn parses_a_scheduled_and_a_final_game() {
        let json = r#"{"events":[
          {"id":"401810001","date":"2026-01-15T19:00Z","status":{"type":{"state":"pre","name":"STATUS_SCHEDULED"}},
           "competitions":[{"competitors":[
             {"homeAway":"home","score":"0","team":{"shortDisplayName":"Magic","displayName":"Orlando Magic","abbreviation":"ORL"}},
             {"homeAway":"away","score":"0","team":{"shortDisplayName":"Grizzlies","displayName":"Memphis Grizzlies","abbreviation":"MEM"}}]}]},
          {"id":"401810002","date":"2026-01-16T00:30Z","status":{"type":{"state":"post","name":"STATUS_FINAL"}},
           "competitions":[{"competitors":[
             {"homeAway":"home","score":"118","team":{"shortDisplayName":"Magic","displayName":"Orlando Magic","abbreviation":"ORL"}},
             {"homeAway":"away","score":"111","team":{"shortDisplayName":"Grizzlies","displayName":"Memphis Grizzlies","abbreviation":"MEM"}}]}]}
        ]}"#;
        let resp: Scoreboard = serde_json::from_str(json).unwrap();
        let games: Vec<NormalizedMatch> = resp
            .events
            .into_iter()
            .filter_map(|e| to_match(e, &NBA))
            .collect();
        assert_eq!(games.len(), 2);
        assert_eq!(games[0].sport, Sport::Nba);
        // Away at home: team_a is the away side.
        assert_eq!(games[0].team_a.label, "Grizzlies");
        assert_eq!(games[0].team_b.name, "Orlando Magic");
        assert_eq!(games[0].status, MatchStatus::Upcoming);
        assert_eq!(games[0].venue_tz, None);
        assert_eq!(games[1].status, MatchStatus::Finished);
        assert_eq!(games[1].team_a.score, Some(111));
        assert_eq!(games[1].team_b.score, Some(118));
    }

    #[test]
    fn builds_conference_tables() {
        let json = r#"{"children":[
          {"name":"Eastern Conference","abbreviation":"East","standings":{"entries":[
            {"team":{"displayName":"Detroit Pistons"},"stats":[{"name":"wins","value":60.0,"displayValue":"60"},{"name":"losses","value":22.0,"displayValue":"22"},{"name":"gamesBehind","value":0.0,"displayValue":"-"}]}
          ]}},
          {"name":"Western Conference","abbreviation":"West","standings":{"entries":[
            {"team":{"displayName":"Los Angeles Lakers"},"stats":[{"name":"wins","value":53.0,"displayValue":"53"},{"name":"losses","value":29.0,"displayValue":"29"},{"name":"gamesBehind","value":3.0,"displayValue":"3.0"}]}
          ]}}
        ]}"#;
        let resp: StandingsResp = serde_json::from_str(json).unwrap();
        let confs = conferences_from(resp, &NBA);
        let names: Vec<&str> = confs.iter().map(|c| c.stage.as_str()).collect();
        assert_eq!(names, ["Eastern", "Western"]);
        assert_eq!(confs[0].standings[0].team, "Detroit Pistons");
        assert_eq!(confs[0].standings[0].wins, 60);
        assert_eq!(confs[0].standings[0].gb, "—"); // leader's "-" → em dash
        assert_eq!(confs[0].tournament_id, 400);
        assert_eq!(confs[1].tournament_id, 401);
    }

    #[test]
    fn nfl_and_nba_use_different_season_conventions() {
        let jun_2026 = "2026-06-24T00:00:00Z".parse::<Timestamp>().unwrap();
        assert_eq!(season_year(Sport::Nfl, jun_2026), 2025);
        assert_eq!(season_year(Sport::Nba, jun_2026), 2026);
        let nov_2026 = "2026-11-15T00:00:00Z".parse::<Timestamp>().unwrap();
        assert_eq!(season_year(Sport::Nfl, nov_2026), 2026);
        assert_eq!(season_year(Sport::Nba, nov_2026), 2027);
    }

    #[test]
    fn mlb_labels_its_season_by_the_calendar_year() {
        // MLB plays its postseason (Oct–early Nov) in the same calendar year that
        // names the season, so — unlike the NBA end-year convention — October must
        // NOT roll forward, or the World Series bracket fetches an empty next season.
        let oct_2025 = "2025-10-25T00:00:00Z".parse::<Timestamp>().unwrap();
        assert_eq!(season_year(Sport::Mlb, oct_2025), 2025);
        let apr_2026 = "2026-04-01T00:00:00Z".parse::<Timestamp>().unwrap();
        assert_eq!(season_year(Sport::Mlb, apr_2026), 2026);
        // Contrast: the NBA convention rolls October forward (the old bug source).
        assert_eq!(season_year(Sport::Nba, oct_2025), 2026);
    }

    #[test]
    fn geo_broadcasts_map_to_streams() {
        let raw: Vec<GeoBroadcast> = serde_json::from_str(
            r#"[
              {"type":{"shortName":"TV"},"market":{"type":"National"},"media":{"shortName":"ESPN"}},
              {"type":{"shortName":"TV"},"market":{"type":"Home"},"media":{"shortName":"NBC Sports BA"}},
              {"type":{"shortName":"Radio"},"market":{"type":"Away"},"media":{"shortName":"WFAN"}},
              {"type":{"shortName":"TV"},"market":{"type":"National"},"media":{"shortName":"ESPN"}}
            ]"#,
        )
        .unwrap();
        let sv = broadcasts(&raw);
        // National TV leads, deduped; ESPN national gets a watch URL.
        assert_eq!(sv.len(), 3);
        assert_eq!(sv[0].name, "ESPN");
        assert_eq!(sv[0].tag, "national · TV");
        assert_eq!(sv[0].group, "tv");
        assert!(sv[0].url.contains("espn.com"), "national should link");
        assert!(sv[0].official);
        // Local RSN: no URL, home tag.
        let rsn = sv.iter().find(|s| s.name == "NBC Sports BA").unwrap();
        assert!(rsn.url.is_empty(), "local RSN must not link");
        assert_eq!(rsn.tag, "home · TV");
        assert!(!rsn.official);
        // Radio grouped separately.
        let radio = sv.iter().find(|s| s.name == "WFAN").unwrap();
        assert_eq!(radio.group, "radio");
        assert_eq!(radio.tag, "away · radio");
    }

    #[test]
    fn empty_geo_broadcasts_yield_no_streams() {
        let out = broadcasts(&[]);
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn tnf_twitch_appended_for_nfl_prime_only() {
        let sv = |name: &str| StreamView {
            name: name.to_string(),
            ..Default::default()
        };
        // NFL + a Prime broadcast → one Twitch link appended.
        let mut s = vec![sv("Prime Video")];
        append_tnf_twitch(&mut s, Sport::Nfl);
        let tw: Vec<_> = s.iter().filter(|x| x.name == "Twitch").collect();
        assert_eq!(tw.len(), 1);
        assert_eq!(tw[0].url, "https://www.twitch.tv/primevideo");
        assert!(tw[0].official);
        // Idempotent — running again does not double-append.
        append_tnf_twitch(&mut s, Sport::Nfl);
        assert_eq!(s.iter().filter(|x| x.name == "Twitch").count(), 1);
        // NFL without Prime → no Twitch.
        let mut s2 = vec![sv("CBS")];
        append_tnf_twitch(&mut s2, Sport::Nfl);
        assert!(!s2.iter().any(|x| x.name == "Twitch"));
        // NBA with Prime → no Twitch (rule is NFL-only).
        let mut s3 = vec![sv("Prime Video")];
        append_tnf_twitch(&mut s3, Sport::Nba);
        assert!(!s3.iter().any(|x| x.name == "Twitch"));
    }
}

#[cfg(all(test, feature = "ssr"))]
mod boxscore_tests {
    use super::*;

    #[test]
    fn soccer_goal_match_is_exact() {
        let ev = |t: &str| -> RawKeyEvent {
            serde_json::from_value(serde_json::json!({"type": {"text": t}})).unwrap()
        };
        let none = |_: &str| String::new();
        assert!(soccer_event(&ev("Goal Disallowed"), &none).is_none());
        assert!(soccer_event(&ev("Goal"), &none).is_some_and(|e| e.kind == "goal"));
        assert!(soccer_event(&ev("Goal - Header"), &none).is_some_and(|e| e.kind == "goal"));
        assert!(soccer_event(&ev("Penalty - Scored"), &none).is_some_and(|e| e.kind == "goal"));
        assert!(soccer_event(&ev("Own Goal"), &none).is_some_and(|e| e.kind == "goal"));
    }

    #[test]
    fn espn_soccer_summary_maps_halves_stats_and_key_events() {
        let s: RawSummary =
            serde_json::from_str(include_str!("testdata/espn_soccer_summary_401879229.json"))
                .unwrap();
        assert!(summary_is_final(&s));
        let out = to_box_score(&s, &EPL);
        let line = out.line.as_ref().unwrap();
        assert_eq!(line.segments, ["1H", "2H"]);
        assert_eq!(
            (line.away.abbrev.as_str(), line.home.abbrev.as_str()),
            ("LIV", "EVE")
        );
        assert!(out.team_stats.iter().any(|t| t.label == "Possession"));
        assert_eq!(
            out.timeline.len(),
            14,
            "1 goal, 1 own goal, 3 yellow cards, 9 substitutions"
        );
        let first = &out.timeline[0];
        assert_eq!(
            (
                first.clock.as_str(),
                first.team.as_str(),
                first.kind.as_str()
            ),
            ("5'", "LIV", "goal")
        );
        assert_eq!(
            first.description,
            "Goal: Dominik Szoboszlai, assist Florian Wirtz"
        );
        assert_eq!(out.timeline[1].description, "Own goal: Jeremie Frimpong");
        assert_eq!(out.timeline[1].team, "EVE");
        assert_eq!(
            out.timeline[2].description,
            "Substitution: Trey Nyoni replaces Rio Ngumoha"
        );
        assert_eq!(out.timeline[3].description, "Yellow card: Jack Grealish");
        assert_eq!(out.timeline.last().unwrap().clock, "90'+3'");
    }

    #[test]
    fn espn_soccer_shootout_game_labels_extra_time_and_penalties() {
        let s: RawSummary =
            serde_json::from_str(include_str!("testdata/espn_soccer_summary_760489.json")).unwrap();
        let out = to_box_score(&s, &WORLD_CUP);
        assert_eq!(out.line.unwrap().segments, ["1H", "2H", "ET1", "ET2", "PK"]);
        assert_eq!(
            out.timeline.iter().filter(|e| e.kind == "goal").count(),
            2,
            "two headers"
        );
    }

    #[test]
    fn soccer_league_resolves_the_two_competitions() {
        assert_eq!(soccer_league("Premier League"), Some(&EPL));
        assert_eq!(soccer_league("World Cup"), Some(&WORLD_CUP));
        assert_eq!(soccer_league("MLS"), None);
    }

    #[test]
    fn espn_to_box_score_maps_line_stats_leaders_and_players() {
        let s: RawSummary =
            serde_json::from_str(include_str!("testdata/espn_nfl_summary_401772988.json")).unwrap();
        let out = to_box_score(&s, &NFL);

        let line = out.line.expect("line score");
        assert!(line.segments.len() >= 4, "at least four quarters");
        assert_eq!(
            line.away.segment_values.len(),
            line.segments.len(),
            "line row aligns to segments"
        );
        assert_eq!(
            line.home.segment_values.len(),
            line.segments.len(),
            "home line row aligns to segments"
        );

        // Team-stat comparison is non-empty and every bar-bearing row has a share
        // only when both sides parsed as numbers.
        assert!(!out.team_stats.is_empty(), "team stats present");

        // Leaders present (passing/rushing/receiving for NFL).
        assert!(!out.leaders.is_empty(), "leaders present");

        // Player tables present and column-aligned.
        assert!(!out.player_tables.is_empty(), "player tables present");
        let t = &out.player_tables[0];
        assert!(!t.rows.is_empty(), "player rows populated");
        assert_eq!(
            t.rows[0].values.len(),
            t.columns.len(),
            "row aligns to columns"
        );
        assert!(!out.unavailable);
    }
}
