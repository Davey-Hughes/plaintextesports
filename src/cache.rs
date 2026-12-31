//! In-memory schedule cache + background poller + view builders (server-only).
//!
//! A single background task polls PandaScore on an interval and stores a
//! normalized, tier-1-filtered snapshot behind an `RwLock`. Page requests read
//! the snapshot and format it into [`ScheduleView`] for the requested timezone —
//! they never touch the network. Without an API token or a saved schedule to serve,
//! demo fixtures (relative to "now") keep the UI usable.

mod search;

pub use search::search_view;

use crate::config::{Config, config};
use crate::feed::{FetchResult, NormalizedMatch, NormalizedTeam, utc_date};
use crate::pandascore::fetch_game;
use crate::tiering::{TierInput, is_tier_one};
use crate::twitch::{LiveInfo, login_of};
use crate::types::{
    BoxScore, BracketMatch, BracketRound, DayGroup, EventInfo, LeagueGroup, MatchStatus, MatchView,
    ScheduleView, SourceLink, Sport, StandingRow, StreamView, TeamView, event_is, event_name_eq,
    full_event_name,
};
use futures::StreamExt;
use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};
use once_cell::sync::Lazy;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError, RwLock};

#[doc(hidden)]
pub struct Snapshot {
    matches: Vec<NormalizedMatch>,
    /// Last confirmed TFT starts used when operating without a readable store.
    tft_starts: HashMap<i64, Timestamp>,
    fetched_at: Timestamp,
    stale: bool,
    using_fixture: bool,
}

static SNAPSHOT: Lazy<RwLock<Snapshot>> = Lazy::new(|| {
    RwLock::new(Snapshot {
        matches: Vec::new(),
        tft_starts: HashMap::new(),
        fetched_at: Timestamp::now(),
        stale: true,
        using_fixture: false,
    })
});

pub(crate) fn using_fixture() -> bool {
    SNAPSHOT
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .using_fixture
}

/// The live fast lane's latest update per game (see [`crate::live`]): written by
/// [`spawn_live_poller`], re-applied by `apply_poll` after each reload so the
/// main poller's older fetch can't roll a live score back. The fast lane never
/// holds this while waiting on [`SNAPSHOT`], so taking it under the snapshot
/// lock can't deadlock.
static LIVE: Lazy<RwLock<crate::live::LiveMap>> = Lazy::new(|| RwLock::new(HashMap::new()));

/// A resolved (or attempted) Liquipedia event link. `url: None` means we looked
/// and found no confident match (cached so we don't keep re-querying).
#[derive(Clone)]
struct EventLink {
    url: Option<String>,
    checked_at: Timestamp,
}

/// Cache of event-page links keyed by `event_key` (sport|league|year). Read on
/// every render (`to_view`), written by the poll-time resolver.
static EVENT_LINKS: Lazy<RwLock<HashMap<String, EventLink>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

/// Re-query a "not found" event link only after this many days (catches pages
/// created after an event starts, without hammering Liquipedia).
const NEG_TTL_DAYS: i64 = 3;
/// Cap Liquipedia lookups per poll cycle (the rest resolve next cycle).
const MAX_RESOLVE_PER_CYCLE: usize = 10;

fn event_key(sport: Sport, league: &str, year: i32) -> String {
    format!("{}|{}|{}", sport.slug(), league, year)
}

/// Per-tournament standings + bracket, fetched on demand and cached with a TTL.
static EVENTS: Lazy<RwLock<HashMap<i64, CachedEvent>>> = Lazy::new(|| RwLock::new(HashMap::new()));

// ----- Traditional-sport standings caches ---------------------------------
//
// Each team sport keeps its current standings tables in a process-wide cache the
// poller refreshes (empty until the first successful fetch). MLB/NHL are division
// lists, NBA/NFL/PWHL conference lists; soccer spans multiple competitions under one
// `Sport`, so its tables are keyed by competition name. They share the accessors
// below: `standings_for_event_name` (the whole-league `/event` page) and
// `team_standings_for_match` (the table[s] a match's two sides belong to).
static MLB_STANDINGS: Lazy<RwLock<Vec<EventInfo>>> = Lazy::new(|| RwLock::new(Vec::new()));
static NHL_STANDINGS: Lazy<RwLock<Vec<EventInfo>>> = Lazy::new(|| RwLock::new(Vec::new()));
// The PWHL shares `Sport::Nhl` with the NHL but is its own table set.
static PWHL_STANDINGS: Lazy<RwLock<Vec<EventInfo>>> = Lazy::new(|| RwLock::new(Vec::new()));
static NBA_STANDINGS: Lazy<RwLock<Vec<EventInfo>>> = Lazy::new(|| RwLock::new(Vec::new()));
static NFL_STANDINGS: Lazy<RwLock<Vec<EventInfo>>> = Lazy::new(|| RwLock::new(Vec::new()));
static SOCCER_STANDINGS: Lazy<RwLock<HashMap<String, Vec<EventInfo>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));
// WRC/WEC championship standings (Orange Cat Blacktop), refreshed by the poller
// and served from here — never fetched per request, to respect the daily quota.
static WRC_STANDINGS: Lazy<RwLock<crate::types::MotorStandings>> =
    Lazy::new(|| RwLock::new(crate::types::MotorStandings::default()));
static WEC_STANDINGS: Lazy<RwLock<crate::types::MotorStandings>> =
    Lazy::new(|| RwLock::new(crate::types::MotorStandings::default()));
static MOTOGP_STANDINGS: Lazy<RwLock<crate::types::MotorStandings>> =
    Lazy::new(|| RwLock::new(crate::types::MotorStandings::default()));
// TFT tournament final placements (CompeteTFT sheet), keyed by full event
// name (`full_event_name("TFT", series_name)`) so an event page looks up
// directly. Refreshed by the poller, served from here + result_cache; never
// fetched per request.
static TFT_PLACEMENTS: Lazy<RwLock<HashMap<String, Vec<crate::types::TftPlacement>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));
// TFT standings as a chronological list of day/stage panels (each rank/player/
// per-game/total), same keying + lifecycle as TFT_PLACEMENTS — every stage event
// of a tournament stores the tournament's full set of day panels, fetched from the
// same page in the same request. The UI shows them as tabs + a "current" tab.
static TFT_STANDINGS: Lazy<RwLock<HashMap<String, Vec<crate::types::TftDayPanel>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));
const TFT_PLAYER_RESULTS_NS: &str = "tft_player_results";
type TftPlayerResultsCache = RwLock<HashMap<String, TftPlayerResults>>;
static TFT_PLAYER_RESULTS: Lazy<TftPlayerResultsCache> = Lazy::new(|| RwLock::new(HashMap::new()));

/// CompeteTFT can reuse the same display name within a year. Player pages are
/// bound to the upstream tournament ID, even when an event page shares its name.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct TftPlayerResults {
    pub(crate) event: String,
    pub(crate) placements: Vec<crate::types::TftPlacement>,
    pub(crate) standings: Vec<crate::types::TftDayPanel>,
    #[serde(default)]
    standings_fetched: Option<Timestamp>,
}

// CompeteTFT extras, same keying + lifecycle as TFT_STANDINGS: per-player stream
// directory, official broadcast channels, and per-round lobby breakdowns.
static TFT_STREAMERS: Lazy<RwLock<HashMap<String, Vec<crate::types::TftStreamer>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));
/// Event name → its published Google Sheet URL, refreshed with the rest of the
/// tournament each poll. Backs the "see all" link behind the capped stream list.
static TFT_SHEET: Lazy<RwLock<HashMap<String, String>>> = Lazy::new(|| RwLock::new(HashMap::new()));
static TFT_BROADCASTS: Lazy<RwLock<HashMap<String, Vec<crate::types::TftBroadcast>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));
static TFT_LOBBIES: Lazy<RwLock<HashMap<String, Vec<crate::types::TftLobbyRound>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

/// Declares the TFT enrichment caches once and generates both halves of their
/// persistence: [`store_tft_caches`] (written each poll) and [`restore_tft_caches`]
/// (read back at startup).
///
/// Each entry is `MAP => "namespace", field: Type` — the in-memory map, the
/// `result_cache` namespace, and the [`CompeteTournamentData`] field it holds.
///
/// These used to be two hand-written blocks per cache, six caches apart, with
/// nothing tying them together. That's how `tft_sheet` came to be persisted but
/// never read back: the "all streams" link disappeared on every restart until the
/// next poll, and nothing failed. A cache declared here gets both halves or
/// neither, so that divergence can't be written.
///
/// [`CompeteTournamentData`]: crate::competetft::CompeteTournamentData
macro_rules! tft_caches {
    ($($map:ident => $ns:literal, $field:ident: $ty:ty;)+) => {
        /// Every namespace declared below, for the poller's prune sweep. Generated
        /// here so a newly declared cache is pruned without a second edit.
        const TFT_CACHE_NAMESPACES: &[&str] = &[$($ns),+];

        /// Write one tournament's enrichment to the in-memory caches and the
        /// `result_cache`. An empty value is skipped rather than stored: a poll that
        /// returns no lobbies shouldn't erase the ones already shown.
        fn store_tft_caches(
            data: &crate::competetft::CompeteTournamentData,
            ev: &str,
            now: Timestamp,
        ) {
            $(
                if !data.$field.is_empty() {
                    $map.write()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(ev.to_string(), data.$field.clone());
                    db_cache_put($ns, ev, &data.$field, now);
                }
            )+
        }

        /// Repopulate the in-memory caches from the `result_cache` at startup, so a
        /// restart doesn't blank the event pages until the next poll lands.
        ///
        /// Rows outside the `retain_days` window are skipped rather than loaded:
        /// they're already condemned by the prune sweep, and loading a tournament
        /// from three seasons ago into memory to serve a page nobody opens is the
        /// cost this window exists to avoid.
        fn restore_tft_caches(retain_days: i64, now: Timestamp) {
            $(
                {
                    let mut m = $map.write().unwrap_or_else(PoisonError::into_inner);
                    for (event, v, fetched) in db_cache_get_ns::<$ty>($ns) {
                        if !v.is_empty() && within_retention(fetched, retain_days, now) {
                            m.insert(event, v);
                        }
                    }
                }
            )+
        }
    };
}

tft_caches! {
    TFT_SHEET => "tft_sheet", sheet_url: String;
    TFT_PLACEMENTS => "tft_placements", placements: Vec<crate::types::TftPlacement>;
    TFT_STANDINGS => "tft_standings", standings: Vec<crate::types::TftDayPanel>;
    TFT_STREAMERS => "tft_streamers", streamers: Vec<crate::types::TftStreamer>;
    TFT_BROADCASTS => "tft_broadcasts", broadcasts: Vec<crate::types::TftBroadcast>;
    TFT_LOBBIES => "tft_lobbies", lobbies: Vec<crate::types::TftLobbyRound>;
}

/// Cached CompeteTFT tournament overviews (id → parsed overview). The overview
/// carries the date range + stages the schedule is derived from and changes
/// rarely, so it's fetched once per tournament on the first poll after boot — the
/// whole TFT schedule then appears at once instead of trickling in one tournament
/// per cycle — and refreshed one-per-cycle by the round-robin. Not persisted: a
/// restart just re-fetches these cheap pages.
static COMPETETFT_OVERVIEWS: Lazy<
    RwLock<HashMap<String, crate::competetft::rsc::CompeteTournament>>,
> = Lazy::new(|| RwLock::new(HashMap::new()));

/// How many tournament overviews to fetch at once on the first poll after boot.
/// Enough to collapse a ~20-request serial chain into a few rounds, low enough to
/// stay a polite guest on competetft.com.
const COMPETETFT_FETCH_CONCURRENCY: usize = 4;

/// The TFT rows [`spawn_competetft_poller`] has produced and the main poller
/// hasn't applied yet — the hand-off between the two tasks.
///
/// CompeteTFT is fetched on its own task so its latency is its own. It used to run
/// inline in the main poll loop, ahead of `apply_poll`, which meant a slow
/// competetft.com or Google Sheets delayed the snapshot for CS2, LoL, MLB, NHL,
/// NBA, NFL, Soccer and Motorsport too — sports that have nothing to do with it.
///
/// Rows are handed over rather than applied directly because `apply_poll` needs
/// the poller's `rusqlite::Connection`, which is `!Sync` and deliberately never
/// held across an await. One writer keeps that invariant; this slot just parks the
/// latest complete enumeration until the main loop picks it up.
///
/// `take()`n each cycle: when TFT has nothing new the feed is simply absent, and
/// `apply_poll` no-ops on an absent feed — which is exactly the "keep the cached
/// rows" behaviour the inline version got from skipping the push.
static TFT_PENDING: Lazy<Mutex<Option<TftPoll>>> = Lazy::new(|| Mutex::new(None));

#[derive(Default)]
struct TftPoll {
    rows: Vec<NormalizedMatch>,
    tournaments: Vec<crate::tft::TournamentPoll>,
}

/// The WRC, WEC, or MotoGP championship standings (empty until first fetched), by
/// series league name. Any other name yields empty tables.
#[must_use]
pub fn motor_standings(league: &str) -> crate::types::MotorStandings {
    let store = match league {
        "WRC" => &WRC_STANDINGS,
        "WEC" => &WEC_STANDINGS,
        "MotoGP" => &MOTOGP_STANDINGS,
        _ => return crate::types::MotorStandings::default(),
    };
    store.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Look up a TFT enrichment map by event name. CompeteTFT is the only TFT source
/// and stores enrichment under the same `tournament_event_name` its schedule rows
/// carry, so an exact match is the only case.
fn tft_enrichment_get<T: Clone>(map: &RwLock<HashMap<String, Vec<T>>>, event: &str) -> Vec<T> {
    map.read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(event)
        .cloned()
        .unwrap_or_default()
}

/// This event's TFT final placements (empty until its tournament finishes), keyed
/// by full event name.
#[must_use]
pub fn tft_placements(event: &str) -> Vec<crate::types::TftPlacement> {
    tft_enrichment_get(&TFT_PLACEMENTS, event)
}

/// This event's TFT standings as day/stage panels (empty until fetched), keyed by
/// full event name.
#[must_use]
pub fn tft_standings(event: &str) -> Vec<crate::types::TftDayPanel> {
    tft_enrichment_get(&TFT_STANDINGS, event)
}

pub(crate) fn tft_standings_with_id(
    event: &str,
) -> (Vec<crate::types::TftDayPanel>, Option<String>) {
    let results = TFT_PLAYER_RESULTS
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    results
        .iter()
        .filter(|(_, result)| result.event == event && !result.standings.is_empty())
        .max_by_key(|(id, result)| (result.standings_fetched, *id))
        .map_or_else(
            || (tft_standings(event), None),
            |(id, result)| (result.standings.clone(), Some(id.clone())),
        )
}

pub(crate) fn tft_player_results(tournament: &str) -> Option<TftPlayerResults> {
    TFT_PLAYER_RESULTS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(tournament)
        .cloned()
}

/// This event's CompeteTFT per-player stream directory (empty until fetched).
#[must_use]
pub fn tft_streamers(event: &str) -> Vec<crate::types::TftStreamer> {
    tft_enrichment_get(&TFT_STREAMERS, event)
}

/// This event's published Google Sheet URL (empty until fetched). Same exact
/// lookup the other enrichment accessors use.
#[must_use]
pub fn tft_sheet(event: &str) -> String {
    TFT_SHEET
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(event)
        .cloned()
        .unwrap_or_default()
}

/// This event's CompeteTFT official broadcast channels (empty until fetched).
#[must_use]
pub fn tft_broadcasts(event: &str) -> Vec<crate::types::TftBroadcast> {
    tft_enrichment_get(&TFT_BROADCASTS, event)
}

/// This event's CompeteTFT per-round lobby breakdowns (empty until fetched).
#[must_use]
pub fn tft_lobbies(event: &str) -> Vec<crate::types::TftLobbyRound> {
    tft_enrichment_get(&TFT_LOBBIES, event)
}

/// Snapshot a standings store.
fn read_tables(store: &RwLock<Vec<EventInfo>>) -> Vec<EventInfo> {
    store.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// The soccer tables for one competition (empty when none are cached yet).
fn soccer_tables(league: &str) -> Vec<EventInfo> {
    SOCCER_STANDINGS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(league)
        .cloned()
        .unwrap_or_default()
}

/// Traditional-sport postseason brackets (soccer World Cup, NFL/NBA/NHL/PWHL/MLB
/// playoffs), each a bracket-only [`EventInfo`] stage keyed by event/league name.
/// Built from each sport's source in the background loop and appended to the event
/// page after any group/division tables. Empty until first built.
static PLAYOFF_BRACKETS: Lazy<RwLock<HashMap<String, EventInfo>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

// Synthetic tournament-id bases for the playoff brackets — reveal state keys off
// `tournament_id`, so it must be stable across page loads and disjoint from the
// ESPN standings ids (400–800) and PandaScore's real ids. One base per league
// (1M apart); the season year (added in) keeps editions distinct.
const BRACKET_ID_SOCCER: i64 = 92_000_000;
const BRACKET_ID_NFL: i64 = 93_000_000;
const BRACKET_ID_NBA: i64 = 94_000_000;
const BRACKET_ID_NHL: i64 = 95_000_000;
const BRACKET_ID_MLB: i64 = 96_000_000;
const BRACKET_ID_PWHL: i64 = 97_000_000;

/// The cached bracket stage for an event name, if one has been built.
fn playoff_bracket_stage(event: &str) -> Option<EventInfo> {
    PLAYOFF_BRACKETS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(event)
        .cloned()
}

/// Wrap freshly-built rounds into a bracket-only stage and replace the cache entry
/// — keeping the previous bracket on a fetch error or an empty (off-season / not
/// yet started) result, so the page never blanks a bracket that was showing.
fn update_bracket<E: std::fmt::Display>(
    event: &str,
    tid: i64,
    stage: &str,
    sport: Sport,
    raw: Result<Vec<crate::types::BracketRound>, E>,
) {
    match raw {
        Ok(rounds) if !rounds.is_empty() => {
            let ev = EventInfo {
                event: event.to_string(),
                tournament_id: tid,
                stage: stage.to_string(),
                sport,
                standings: Vec::new(),
                rounds,
                swiss: Vec::new(),
            };
            db_cache_put("playoff_bracket", event, &ev, Timestamp::now());
            PLAYOFF_BRACKETS
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(event.to_string(), ev);
        }
        Ok(_) => {}
        Err(e) => leptos::logging::log!("{event} bracket fetch failed: {e}"),
    }
}

/// Fetch every available traditional-sport playoff bracket and refresh the cache.
/// Each builder returns an empty bracket off-season, which `update_bracket` keeps
/// out of the cache. Run on the same cadence as standings (a bracket only changes
/// when a game/series finishes).
#[allow(clippy::let_underscore_future)]
async fn refresh_brackets(client: &reqwest::Client, now: Timestamp) {
    use crate::espn::{NBA, NFL, PWHL, WORLD_CUP, season_year};
    let wc_year = i32::from(utc_date(now).year());
    // NFL labels its season by the start year but plays the postseason the next
    // January/February; NBA/NHL postseasons (Apr–June) fall in their end year;
    // MLB names its season by the calendar year its Oct–Nov postseason plays in.
    let nfl_year = season_year(Sport::Nfl, now);
    let hoops_year = season_year(Sport::Nba, now);
    let pwhl_tables = read_tables(&PWHL_STANDINGS);
    let mlb_year = season_year(Sport::Mlb, now);
    let (soccer, nfl, nba, nhl, mlb, pwhl) = tokio::join!(
        crate::espn::fetch_soccer_bracket(client, &WORLD_CUP, wc_year),
        crate::espn::fetch_nfl_bracket(client, &NFL, nfl_year),
        crate::espn::fetch_nba_bracket(client, &NBA, hoops_year),
        crate::nhl::fetch_bracket(client, hoops_year),
        crate::mlb::fetch_bracket(client, mlb_year),
        crate::espn::fetch_pwhl_bracket(client, &PWHL, hoops_year, &pwhl_tables),
    );
    update_bracket(
        "World Cup",
        BRACKET_ID_SOCCER + i64::from(wc_year),
        "Knockout Stage",
        Sport::Soccer,
        soccer,
    );
    update_bracket(
        "NFL",
        BRACKET_ID_NFL + i64::from(nfl_year),
        "Playoffs",
        Sport::Nfl,
        nfl,
    );
    update_bracket(
        "NBA",
        BRACKET_ID_NBA + i64::from(hoops_year),
        "Playoffs",
        Sport::Nba,
        nba,
    );
    update_bracket(
        "NHL",
        BRACKET_ID_NHL + i64::from(hoops_year),
        "Stanley Cup Playoffs",
        Sport::Nhl,
        nhl,
    );
    update_bracket(
        "MLB",
        BRACKET_ID_MLB + i64::from(hoops_year),
        "Postseason",
        Sport::Mlb,
        mlb,
    );
    update_bracket(
        "PWHL",
        BRACKET_ID_PWHL + i64::from(hoops_year),
        "Walter Cup Playoffs",
        Sport::Nhl,
        pwhl,
    );
}

/// The subset of `tables` that contain either team — the one or two
/// divisions/conferences/groups the two sides of a match belong to. Order
/// follows the league-wide ordering.
fn tables_with_team(tables: &[EventInfo], team_a: &str, team_b: &str) -> Vec<EventInfo> {
    tables
        .iter()
        .filter(|t| {
            t.standings
                .iter()
                .any(|r| r.team == team_a || r.team == team_b)
        })
        .cloned()
        .collect()
}

/// League-wide standings for a traditional event page, by event name (e.g. the
/// six MLB divisions for `/event/MLB`). `None` for an esports event, whose
/// standings come from its tournament instead.
#[must_use]
pub fn standings_for_event_name(name: &str) -> Option<Vec<EventInfo>> {
    // The league/group tables, then (in postseason) a bracket-only stage appended
    // after them. `bracket_key` is the event name the bracket is cached under.
    let (mut tables, bracket_key) = match name {
        "MLB" => (read_tables(&MLB_STANDINGS), "MLB"),
        "NHL" => (read_tables(&NHL_STANDINGS), "NHL"),
        "PWHL" => (read_tables(&PWHL_STANDINGS), "PWHL"),
        "NBA" => (read_tables(&NBA_STANDINGS), "NBA"),
        "NFL" => (read_tables(&NFL_STANDINGS), "NFL"),
        "Premier League" => (soccer_tables("Premier League"), ""),
        // The World Cup event name carries its year ("World Cup 2026"); its
        // standings and bracket are keyed on the bare league name.
        n if n.starts_with("World Cup") => (soccer_tables("World Cup"), "World Cup"),
        _ => return None,
    };
    if let Some(bracket) = (!bracket_key.is_empty())
        .then(|| playoff_bracket_stage(bracket_key))
        .flatten()
    {
        tables.push(bracket);
    }
    Some(tables)
}

/// The standings table(s) the two sides of a traditional match belong to (their
/// divisions/conferences/groups), for the match detail page. Empty for esports
/// and F1. MLB keys its standings by short label; the others by full team name.
#[must_use]
pub fn team_standings_for_match(
    sport: Sport,
    league: &str,
    a_label: &str,
    a_name: &str,
    b_label: &str,
    b_name: &str,
) -> Vec<EventInfo> {
    match sport {
        Sport::Mlb => tables_with_team(&read_tables(&MLB_STANDINGS), a_label, b_label),
        Sport::Nhl if league == crate::espn::PWHL.name => {
            tables_with_team(&read_tables(&PWHL_STANDINGS), a_name, b_name)
        }
        Sport::Nhl => tables_with_team(&read_tables(&NHL_STANDINGS), a_name, b_name),
        Sport::Nba => tables_with_team(&read_tables(&NBA_STANDINGS), a_name, b_name),
        Sport::Nfl => tables_with_team(&read_tables(&NFL_STANDINGS), a_name, b_name),
        Sport::Soccer => tables_with_team(&soccer_tables(league), a_name, b_name),
        Sport::Cs2 | Sport::Lol | Sport::Motorsport | Sport::Tft => Vec::new(),
    }
}

/// Replace a standings cache with a freshly fetched set, keeping the old tables
/// on a fetch error or an empty (off-season) response so the page never blanks.
fn update_standings<E: std::fmt::Display>(
    store: &RwLock<Vec<EventInfo>>,
    raw: Result<Vec<EventInfo>, E>,
    name: &str,
    ns: &str,
) {
    match raw {
        Ok(tables) if !tables.is_empty() => {
            db_cache_put(ns, "", &tables, Timestamp::now());
            *store.write().unwrap_or_else(PoisonError::into_inner) = tables;
        }
        Ok(_) => {}
        Err(e) => leptos::logging::log!("{name} standings fetch failed: {e}"),
    }
}

/// As [`update_standings`], for the competition-keyed soccer cache.
fn update_soccer_standings<E: std::fmt::Display>(league: &str, raw: Result<Vec<EventInfo>, E>) {
    match raw {
        Ok(tables) if !tables.is_empty() => {
            db_cache_put("soccer_standings", league, &tables, Timestamp::now());
            SOCCER_STANDINGS
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(league.to_string(), tables);
        }
        Ok(_) => {}
        Err(e) => leptos::logging::log!("{league} standings fetch failed: {e}"),
    }
}

/// Per-game MLB series, fetched on demand (detail page) and cached with a short
/// TTL keyed by `match_id` (tz-agnostic raw series — formatted on read per
/// request), so repeated page views don't re-hit the MLB API and the same raw
/// series is reused across all timezones.
static MLB_SERIES: Lazy<RwLock<HashMap<i64, CachedRawSeries>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

struct CachedRawSeries {
    raw: crate::mlb::RawSeries,
    fetched_at: Timestamp,
}

/// Re-fetch a game's series at most this often. Short enough that a live series'
/// scores stay fresh, long enough that a burst of views is one fetch.
const SERIES_TTL_MIN: i64 = 2;

/// Request-time cache of a match's live-enriched streams, keyed by `(sport, id)`
/// — the same key `live_streams_for` looks the match up by — so a burst of views /
/// refetches is one Twitch call. Short TTL — live status is volatile.
static STREAM_STATUS: Lazy<RwLock<HashMap<(Sport, i64), CachedStreams>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

/// Event-scoped twin of `STREAM_STATUS`: a TFT event's official broadcasts with
/// Twitch live status merged in. `live_streams_for` is keyed by match id, which
/// an event page has no equivalent of, so this keys by event name. Same TTL, so a
/// page load doesn't re-hit Twitch every time.
static EVENT_STREAM_STATUS: Lazy<RwLock<HashMap<String, CachedStreams>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

struct CachedStreams {
    streams: Vec<StreamView>,
    fetched_at: Timestamp,
}

const STREAM_STATUS_TTL_SECS: i64 = 90;
/// How close in time (± hours) a same-event match must be scheduled to count as
/// part of a match's "day slate" for widening co-stream discovery keywords.
const DISCOVERY_SLATE_WINDOW_HOURS: i64 = 12;

/// An official CompeteTFT broadcast as a `StreamView`, so it flows through the
/// same live/viewer enrichment and stream rendering as every other esport.
/// Prefers the Twitch link (the enrichment keys on Twitch logins), else YouTube.
/// `None` when the channel is on neither — there'd be nothing to link or enrich.
fn broadcast_to_stream(b: &crate::types::TftBroadcast) -> Option<StreamView> {
    let pick = |plat: &str| {
        b.links
            .iter()
            .find(|(p, _)| p.eq_ignore_ascii_case(plat))
            .map(|(_, u)| u.clone())
    };
    let url = pick("twitch").or_else(|| pick("youtube"))?;
    Some(StreamView {
        url,
        language: b.language.clone(),
        official: true,
        name: b.label.clone(),
        group: "official".to_string(),
        curated: true,
        ..Default::default()
    })
}

/// A match's streams with Twitch live status + seeded co-streamers merged in.
/// Returns the base streams unchanged when there's nothing to enrich (no Twitch
/// logins and no seeds) or when Twitch is unconfigured/erroring. The `SNAPSHOT`
/// read lock is dropped before any network await.
// A flat procedure: long because it has many steps, not because it nests.
// A reviewer is the right check on that, not a line count.
#[allow(clippy::too_many_lines)]
pub async fn live_streams_for(sport: Sport, id: i64) -> Vec<StreamView> {
    let (base, league, series_name, begin_at, status) = {
        let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
        match snap.matches.iter().find(|m| m.id == id && m.sport == sport) {
            Some(m) => (
                m.streams.clone(),
                m.league.clone(),
                m.series_name.clone(),
                m.begin_at,
                m.status,
            ),
            None => return Vec::new(),
        }
    };
    // Demo/fixture mode: serve the mocked (already-ordered) streams as-is, without
    // touching Twitch/YouTube, so the styling is deterministic.
    if config().demo {
        return base;
    }
    let tw_seeds = costreamer_seeds(&config().costreamers, &league, sport);
    let base_logins: Vec<String> = base.iter().filter_map(|s| login_of(&s.url)).collect();

    // Curated YouTube co-streamer seeds. Base YouTube streams are resolved to
    // channels inside the enrichment phase, so they need no pre-extracted idents.
    let yt_seed_idents: Vec<String> =
        costreamer_seeds(&config().youtube_costreamers, &league, sport)
            .iter()
            .filter_map(|s| crate::youtube::channel_ident(s))
            .collect();
    let has_youtube_base = base.iter().any(|s| {
        let u = s.url.to_ascii_lowercase();
        u.contains("youtube.com") || u.contains("youtu.be")
    });
    let yt_enabled =
        config().youtube_api_key.is_some() && (!yt_seed_idents.is_empty() || has_youtube_base);

    // SOOP (Korean streaming) enrichment: opt-in, no key. Runs when there's a SOOP
    // stream to mark live or a curated SOOP co-streamer to surface.
    let soop_seeds = costreamer_seeds(&config().soop_costreamers, &league, sport);
    let has_soop_base = base.iter().any(|s| crate::soop::bid_of(&s.url).is_some());
    let soop_on = config().soop_enabled && (!soop_seeds.is_empty() || has_soop_base);

    // Twitch category discovery runs only for a live esports match with the sport
    // enabled — so an otherwise-inert match still triggers a scan when it's on.
    let discovery_on =
        matches!(status, MatchStatus::Live) && sport.esports() && config().discovery_enabled(sport);
    if base_logins.is_empty() && tw_seeds.is_empty() && !yt_enabled && !discovery_on && !soop_on {
        return base;
    }
    {
        let g = STREAM_STATUS.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = g.get(&(sport, id))
            && c.fetched_at + SignedDuration::from_secs(STREAM_STATUS_TTL_SECS) > Timestamp::now()
        {
            return c.streams.clone();
        }
    }

    // Twitch (from #3).
    let mut tw_logins = base_logins;
    tw_logins.extend(tw_seeds.iter().cloned());
    let tw_live = crate::twitch::live_streams(&tw_logins).await;
    let mut enriched = enrich_streams(base, &tw_live, &tw_seeds, game_needle(sport));

    // YouTube: resolve channels, collapse duplicates, mark live + append seeds.
    if yt_enabled {
        enriched = enrich_youtube_channels(enriched, &yt_seed_idents).await;
    }

    // SOOP: mark base SOOP streams live + append curated SOOP co-streamers.
    if soop_on {
        let mut bids: Vec<String> = enriched
            .iter()
            .filter_map(|s| crate::soop::bid_of(&s.url))
            .collect();
        bids.extend(soop_seeds.iter().cloned());
        let soop_live = crate::soop::live_streams(&bids).await;
        enriched = enrich_soop(enriched, &soop_live, &soop_seeds);
    }

    // Twitch category discovery (opt-in): surface unlisted co-streamers for a
    // live esports match, attributed by league keyword.
    if discovery_on {
        let cfg = config();
        if let Some(gid) = crate::twitch_discover::game_id(sport, &cfg.twitch_discovery.game_ids) {
            let scan =
                crate::twitch_discover::discover(&gid, &cfg.twitch_discovery.languages).await;
            if !scan.is_empty() {
                // Widen keywords to the whole day's event slate: co-streamers often
                // keep a stale title naming a different (or earlier) matchup.
                let keywords = {
                    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
                    event_day_keywords(
                        sport,
                        &league,
                        &series_name,
                        begin_at,
                        &snap.matches,
                        &cfg.twitch_league_aliases,
                        SignedDuration::from_hours(DISCOVERY_SLATE_WINDOW_HOURS),
                    )
                };
                let present: std::collections::HashSet<String> =
                    enriched.iter().filter_map(|s| login_of(&s.url)).collect();
                let extra = attribute_costreams(
                    &scan,
                    &keywords,
                    &present,
                    cfg.twitch_discovery.min_viewers,
                    cfg.twitch_discovery.max_per_match,
                );
                enriched.extend(extra);
            }
        }
    }

    // Phase 2 (opt-in, off by default): official co-streamers via the unofficial
    // GQL API, keyed off the match's official Twitch broadcast channel(s).
    if config().twitch_discovery.gql_costreamers
        && matches!(status, MatchStatus::Live)
        && matches!(sport, Sport::Cs2 | Sport::Lol | Sport::Tft)
    {
        let officials: Vec<String> = enriched
            .iter()
            .filter(|s| s.official)
            .filter_map(|s| login_of(&s.url))
            .collect();
        let mut cand: Vec<String> = Vec::new();
        for ch in &officials {
            for cs in crate::twitch_gql::costreamers(ch).await {
                if !cand.contains(&cs) {
                    cand.push(cs);
                }
            }
        }
        if !cand.is_empty() {
            let live = crate::twitch::live_streams(&cand).await;
            let present: std::collections::HashSet<String> =
                enriched.iter().filter_map(|s| login_of(&s.url)).collect();
            for login in cand {
                if present.contains(&login) {
                    continue;
                }
                if let Some(info) = live.get(&login) {
                    enriched.push(StreamView {
                        url: format!("https://www.twitch.tv/{login}"),
                        language: info.language.clone(),
                        live: true,
                        viewers: Some(info.viewers),
                        official: false,
                        group: "costream".to_string(),
                        ..Default::default()
                    });
                }
            }
        }
    }

    // Final display order: official broadcasts lead, then co-streams grouped by
    // language (main-broadcast language first) with viewers descending.
    crate::types::order_streams(&mut enriched);

    STREAM_STATUS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            (sport, id),
            CachedStreams {
                streams: enriched.clone(),
                fetched_at: Timestamp::now(),
            },
        );
    enriched
}

/// A TFT event's official broadcasts as live-enriched streams, for the row at the
/// top of the event page. Only `Regional` (official) channels are surfaced — the
/// sheet also lists dozens of watch parties and co-streams, which aren't worth the
/// page or the API calls. Returns the plain links when there's nothing to enrich
/// (no Twitch config, demo mode, or every channel off-Twitch), so the row always
/// renders.
/// A player co-streamer as a `StreamView`, so it renders and enriches like any
/// other esports co-stream. `None` for a link-less row.
fn streamer_to_stream(s: &crate::types::TftStreamer) -> Option<StreamView> {
    let url = s.url.trim();
    if url.is_empty() {
        return None;
    }
    Some(StreamView {
        url: url.to_string(),
        group: "costream".to_string(),
        ..Default::default()
    })
}

/// How many player co-streamers the event page shows. The sheet lists dozens; the
/// page links to it for the rest. An absolute cap: more live channels than this
/// still shows only this many.
const TFT_STREAMER_CAP: usize = 8;

/// Fill in each stream's language from `langs` (`login → ISO-639-1`), in place.
///
/// The CompeteTFT sheet leaves the REGION column blank for every co-streamer, so
/// the channel's own declared language is all there is to group them by. A stream
/// that already carries one keeps it: a source that names its language (PandaScore)
/// is describing the broadcast, whereas Twitch is describing the channel.
fn fill_stream_languages(streams: &mut [StreamView], langs: &HashMap<String, String>) {
    for s in streams.iter_mut() {
        if s.language.is_empty()
            && let Some(lang) = login_of(&s.url).and_then(|l| langs.get(&l))
        {
            s.language.clone_from(lang);
        }
    }
}

/// Pick the co-streamers to show and order them, in place.
///
/// [`TFT_STREAMER_CAP`] is an absolute cap, not a target: whoever is live claims
/// the slots first (most-watched first), any left over are filled with the rest,
/// and more live channels than slots still yields only [`TFT_STREAMER_CAP`].
/// The survivors are then grouped by language like the other esports stream lists
/// — grouping runs after the cap, so it reorders who made the cut rather than
/// deciding it.
fn cap_and_group_streamers(out: &mut Vec<StreamView>) {
    out.sort_by_key(|s| (!s.live, std::cmp::Reverse(s.viewers.unwrap_or(0))));
    out.truncate(TFT_STREAMER_CAP);
    crate::types::order_streams(out);
}

/// This event's player co-streamers as live-enriched streams, live-first and
/// capped at [`TFT_STREAMER_CAP`]. The full directory lives on the tournament's
/// published sheet, which the page links to instead of listing everyone.
pub async fn event_streamer_streams(event: &str) -> Vec<StreamView> {
    let base: Vec<StreamView> = tft_streamers(event)
        .iter()
        .filter_map(streamer_to_stream)
        .collect();
    if base.is_empty() {
        return base;
    }
    if config().demo {
        return base.into_iter().take(TFT_STREAMER_CAP).collect();
    }
    // Own cache key: this shares `EVENT_STREAM_STATUS` with the broadcast row.
    let key = format!("streamers\u{1f}{event}");
    {
        let g = EVENT_STREAM_STATUS
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = g.get(&key)
            && c.fetched_at + SignedDuration::from_secs(STREAM_STATUS_TTL_SECS) > Timestamp::now()
        {
            return c.streams.clone();
        }
    }
    let logins: Vec<String> = base.iter().filter_map(|s| login_of(&s.url)).collect();
    let mut out = if logins.is_empty() {
        base
    } else {
        let (live, langs) = futures::join!(
            crate::twitch::live_streams(&logins),
            crate::twitch::channel_languages(&logins)
        );
        let mut out = enrich_streams(base, &live, &[], "");
        fill_stream_languages(&mut out, &langs);
        out
    };
    cap_and_group_streamers(&mut out);
    EVENT_STREAM_STATUS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            key,
            CachedStreams {
                streams: out.clone(),
                fetched_at: Timestamp::now(),
            },
        );
    out
}

pub async fn event_broadcast_streams(event: &str) -> Vec<StreamView> {
    use crate::types::TftBroadcastKind;
    let base: Vec<StreamView> = tft_broadcasts(event)
        .iter()
        .filter(|b| b.kind == TftBroadcastKind::Regional)
        .filter_map(broadcast_to_stream)
        .collect();
    if base.is_empty() || config().demo {
        return base;
    }
    {
        let g = EVENT_STREAM_STATUS
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = g.get(event)
            && c.fetched_at + SignedDuration::from_secs(STREAM_STATUS_TTL_SECS) > Timestamp::now()
        {
            return c.streams.clone();
        }
    }
    let logins: Vec<String> = base.iter().filter_map(|s| login_of(&s.url)).collect();
    if logins.is_empty() {
        return base; // e.g. YouTube-only officials: nothing for Twitch to mark
    }
    let live = crate::twitch::live_streams(&logins).await;
    // Empty seeds + empty needle: mark live/viewers on these channels only, never
    // append discovered co-streamers.
    let out = enrich_streams(base, &live, &[], "");
    EVENT_STREAM_STATUS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            event.to_string(),
            CachedStreams {
                streams: out.clone(),
                fetched_at: Timestamp::now(),
            },
        );
    out
}

/// On-demand F1 results, keyed by (season, round). Fetched when a GP event page
/// is viewed; once a session is final its result is stable, so a longer TTL is
/// fine.
static F1_RESULTS: Lazy<RwLock<HashMap<(i64, i64), CachedF1Results>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

struct CachedF1Results {
    results: Vec<crate::types::F1Result>,
    fetched_at: Timestamp,
}

/// Re-fetch a Grand Prix's results at most this often.
const F1_RESULTS_TTL_MIN: i64 = 10;

/// On-demand WRC/MotoGP results (a rally's overall classification, a stage's
/// times, a MotoGP session order), keyed by the result ref. Fetched when a match
/// page is viewed and — unlike the poller's calendar/standings fetches — billed
/// outside the daily-cap accounting; a non-empty (finished, immutable) result is
/// therefore kept indefinitely so the season's handful of distinct classifications
/// each cost one request total. An empty result (not yet posted) re-checks once
/// the short TTL lapses.
static MOTOR_RESULTS: Lazy<RwLock<HashMap<String, CachedMotorResult>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

struct CachedMotorResult {
    rows: Vec<crate::types::MotorResultRow>,
    fetched_at: Timestamp,
    /// The last fetch failed (HTTP/parse error) rather than returning an empty
    /// list. Negative-cached briefly so a slow-failing endpoint isn't re-hit on
    /// every page view (Orange Cat Blacktop returns slow ~11 s 500s for some
    /// sessions — e.g. several at one WEC round), while still recovering quickly
    /// if the failure was transient.
    errored: bool,
}

/// Re-check an as-yet-empty motorsport result at most this often (a non-empty one
/// is immutable and kept until restart).
const MOTOR_RESULT_TTL_MIN: i64 = 15;

/// A final box score is immutable, so its DB copy is kept long. A live game's is
/// never persisted; see [`LIVE_BOX_TTL`].
const BOXSCORE_TTL_MIN: i64 = 360;

/// Re-check a *failed* box-score fetch at most this often.
const BOXSCORE_ERR_TTL_MIN: i64 = 5;

/// Re-check a *failed* fetch at most this often. Shorter than the empty TTL so a
/// transient error recovers fast, but long enough that a persistently-failing
/// (slow) endpoint doesn't block every page load — the page still shows every
/// other session that did succeed.
const MOTOR_RESULT_ERR_TTL_MIN: i64 = 5;

/// Whether a cached motorsport result is still fresh enough to serve without a
/// refetch: a non-empty (finished, immutable) result always is; an errored or an
/// empty one only until its TTL lapses (errors re-check sooner). Pure, so it's
/// unit-tested.
fn motor_cache_fresh(c: &CachedMotorResult, now: Timestamp) -> bool {
    if !c.rows.is_empty() {
        return true;
    }
    let ttl = if c.errored {
        MOTOR_RESULT_ERR_TTL_MIN
    } else {
        MOTOR_RESULT_TTL_MIN
    };
    now - c.fetched_at < SignedDuration::from_mins(ttl)
}

/// On-demand F1 championship standings, keyed by the (season, round) of the GP
/// whose page asked for them.
static F1_STANDINGS: Lazy<RwLock<HashMap<(i64, i64), CachedF1Standings>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

struct CachedF1Standings {
    standings: crate::types::F1Standings,
    fetched_at: Timestamp,
}

/// Re-fetch standings at most this often.
const F1_STANDINGS_TTL_MIN: i64 = 10;

/// The MLB series between the two teams of `match_id`, fetched on demand and
/// cached with a short TTL. The raw (tz-agnostic) series is keyed by `match_id`
/// and formatted on read per request tz (`tz_name`/`hour24`), so the same cached
/// data is reused across timezones. `None` for esports, an unknown match, an MLB
/// match with no series ref, or when the fetch fails (the detail page then omits
/// the section). The snapshot read (for the ref + labels) is released before the
/// await so the future stays `Send`.
pub async fn mlb_series(
    match_id: i64,
    tz_name: &str,
    hour24: bool,
) -> Option<crate::types::Series> {
    let cfg = config();
    let tz = resolve_tz(tz_name, &cfg.tz);
    // Build each game's labels: the date + time in the viewer's tz (always
    // mutually consistent), and the same instant in the ballpark's tz as a full
    // "date · time tz" for the venue toggle, which *swaps* the label. Both states
    // carry a tz abbreviation so the swap clearly reads as two timezones (and you
    // always know which one you're looking at). The venue label is omitted when
    // the venue tz is unknown or shows the very same wall-clock as the viewer's.
    let fmt_labels = move |utc: Timestamp, venue_tz: Option<&str>| {
        let local = utc.to_zoned_datetime(tz.clone());
        let venue = venue_tz
            .and_then(crate::feed::zone)
            .map(|vtz| utc.to_zoned_datetime(vtz))
            .filter(|vlocal| {
                // Only worth swapping to when it differs from the viewer's clock.
                vlocal.datetime() != local.datetime()
            })
            .map_or_default(|vlocal| {
                format!(
                    "{} · {} {}",
                    short_day_label(vlocal.date()),
                    time_label(vlocal.time(), hour24),
                    vlocal.strftime("%Z"),
                )
            });
        // Suffix the viewer's tz abbreviation onto the local time *only* when a
        // venue swap is available, so the two states are symmetric (each names its
        // zone) without cluttering rows that have no venue toggle.
        let clock = if venue.is_empty() {
            time_label(local.time(), hour24)
        } else {
            format!(
                "{} {}",
                time_label(local.time(), hour24),
                local.strftime("%Z")
            )
        };
        crate::mlb::SeriesLabels {
            day: short_day_label(local.date()),
            clock,
            venue,
        }
    };
    // 1. Memory tier — keyed by match_id (tz-agnostic); format on read.
    {
        let cache = MLB_SERIES.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = cache.get(&match_id)
            && Timestamp::now() - c.fetched_at < SignedDuration::from_mins(SERIES_TTL_MIN)
        {
            return Some(crate::mlb::format_series(&c.raw, fmt_labels));
        }
    }
    // Pull the series ref + headline orientation from the snapshot, then drop the
    // lock before any await.
    let (sref, team_a, team_b, begin_at) = {
        let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
        let m = snap
            .matches
            .iter()
            .find(|m| m.id == match_id && m.sport == Sport::Mlb)?;
        let sref = m.mlb_series?;
        (
            sref,
            m.team_a.label.clone(),
            m.team_b.label.clone(),
            m.begin_at,
        )
    };
    // 2. DB tier — persist non-empty raw series across restarts.
    if let Some((raw, fetched_at)) =
        db_cache_get::<crate::mlb::RawSeries>("mlb_series", &match_id.to_string())
        && Timestamp::now() - fetched_at < SignedDuration::from_mins(SERIES_TTL_MIN)
    {
        MLB_SERIES
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                match_id,
                CachedRawSeries {
                    raw: raw.clone(),
                    fetched_at,
                },
            );
        return Some(crate::mlb::format_series(&raw, fmt_labels));
    }
    // 3. API fetch.
    let now = Timestamp::now();
    match crate::mlb::fetch_series(&HTTP, match_id, begin_at, &team_a, &team_b, sref).await {
        Ok(raw) if !raw.games.is_empty() => {
            MLB_SERIES
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(
                    match_id,
                    CachedRawSeries {
                        raw: raw.clone(),
                        fetched_at: now,
                    },
                );
            db_cache_put("mlb_series", &match_id.to_string(), &raw, now);
            Some(crate::mlb::format_series(&raw, fmt_labels))
        }
        Ok(_) => None,
        Err(e) => {
            leptos::logging::log!("MLB series fetch failed ({match_id}): {e}");
            None
        }
    }
}

/// A Grand Prix's finished-session results, fetched on demand and TTL-cached.
pub async fn f1_results(season: i64, round: i64) -> Vec<crate::types::F1Result> {
    let key = format!("{season}:{round}");
    {
        let cache = F1_RESULTS.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = cache.get(&(season, round))
            && Timestamp::now() - c.fetched_at < SignedDuration::from_mins(F1_RESULTS_TTL_MIN)
        {
            return c.results.clone();
        }
    }
    if let Some((results, fetched_at)) =
        db_cache_get::<Vec<crate::types::F1Result>>("f1_result", &key)
        && Timestamp::now() - fetched_at < SignedDuration::from_mins(F1_RESULTS_TTL_MIN)
    {
        F1_RESULTS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                (season, round),
                CachedF1Results {
                    results: results.clone(),
                    fetched_at,
                },
            );
        return results;
    }
    let now = Timestamp::now();
    let results = crate::f1::fetch_results(&HTTP, season, round).await;
    F1_RESULTS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            (season, round),
            CachedF1Results {
                results: results.clone(),
                fetched_at: now,
            },
        );
    if !results.is_empty() {
        db_cache_put("f1_result", &key, &results, now);
    }
    results
}

/// A motorsport classification (WRC stage/overall, MotoGP session) for the match
/// page, fetched on demand from Orange Cat Blacktop and cached. Empty when no
/// token is set or the source returns nothing.
pub async fn motor_result(r: &crate::types::MotorResultRef) -> Vec<crate::types::MotorResultRow> {
    let cache_key = format!("{}|{}|{}", r.series, r.event_id, r.session_id);
    // 1. in-memory hot tier (still negative-caches errors/empties).
    {
        let cache = MOTOR_RESULTS.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = cache.get(&cache_key)
            && motor_cache_fresh(c, Timestamp::now())
        {
            return c.rows.clone();
        }
    }
    // 2. durable tier: the DB only holds non-empty results (errored: false).
    if let Some((rows, fetched_at)) =
        db_cache_get::<Vec<crate::types::MotorResultRow>>("motor_result", &cache_key)
    {
        let c = CachedMotorResult {
            rows,
            fetched_at,
            errored: false,
        };
        if motor_cache_fresh(&c, Timestamp::now()) {
            MOTOR_RESULTS
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(
                    cache_key.clone(),
                    CachedMotorResult {
                        rows: c.rows.clone(),
                        fetched_at,
                        errored: false,
                    },
                );
            return c.rows;
        }
    }
    // 3. API, then write through to memory (always) and the DB (durable only).
    let Some(token) = config().ocblacktop_token.as_deref() else {
        return Vec::new();
    };
    let now = Timestamp::now();
    let (rows, errored) = match crate::ocblacktop::fetch_motor_result(&HTTP, token, r).await {
        Some(rows) => (rows, false),
        None => (Vec::new(), true),
    };
    MOTOR_RESULTS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            cache_key.clone(),
            CachedMotorResult {
                rows: rows.clone(),
                fetched_at: now,
                errored,
            },
        );
    if !errored && !rows.is_empty() {
        db_cache_put("motor_result", &cache_key, &rows, now);
    }
    rows
}

/// In-memory hot tier for box scores, keyed by `"{slug}:{id}"`. Stores both
/// successful and errored results so DEMO mode (where the DB cache is a no-op)
/// still has a cache, and errored results get a short negative-cache backoff.
static BOX_SCORES: Lazy<std::sync::Mutex<HashMap<String, CachedBoxScore>>> =
    Lazy::new(|| std::sync::Mutex::new(HashMap::new()));

struct CachedBoxScore {
    bs: crate::types::BoxScore,
    /// Start of the request that landed last, failed ones included: the retry clock.
    fetched_at: Timestamp,
    /// Start of the request that returned `bs`, which is older than `fetched_at`
    /// once a refetch has failed. `None` when `bs` only stands in for a failed
    /// fetch: the unavailable placeholder or the copy from the DB.
    doc_at: Option<Timestamp>,
    /// True when the last fetch returned an HTTP/parse error.
    errored: bool,
    /// The fetched document said the game was over, so it will not change.
    done: bool,
    /// We've seen the schedule or feed report that the game is still in progress.
    retry_live: bool,
}

impl CachedBoxScore {
    /// The entry for a request started at `started_at`. `bs` is its document, or
    /// what stands in for one if it `errored`.
    fn new(bs: BoxScore, started_at: Timestamp, errored: bool, done: bool, live: bool) -> Self {
        Self {
            bs,
            fetched_at: started_at,
            doc_at: (!errored).then_some(started_at),
            errored,
            done,
            retry_live: live || (!errored && !done),
        }
    }
}

/// Legacy rows may be missing play types or player IDs.
const BOX_SCORE_VERSION: u8 = 2;

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredBoxScore<T> {
    #[serde(default)]
    version: u8,
    #[serde(flatten)]
    score: T,
}

impl<T> StoredBoxScore<T> {
    fn is_fresh(&self, fetched_at: Timestamp, now: Timestamp) -> bool {
        self.version == BOX_SCORE_VERSION
            && now - fetched_at < SignedDuration::from_mins(BOXSCORE_TTL_MIN)
    }
}

/// Expire just before the browser's next 15-second tick, with room for jitter.
const LIVE_BOX_TTL: SignedDuration = SignedDuration::from_secs(14);

/// Whether a cached box score is fresh enough to serve. A final one is kept
/// until process restart. A failed fetch keeps the short backoff through the
/// transition from live to final. An error on a cold finished game backs off
/// longer. A non-final result always uses the short window.
fn box_score_fresh(c: &CachedBoxScore, now: Timestamp, live: bool) -> bool {
    if c.done && !c.errored {
        return true;
    }
    let ttl = if c.errored && !live && !c.retry_live {
        SignedDuration::from_mins(BOXSCORE_ERR_TTL_MIN)
    } else {
        LIVE_BOX_TTL
    };
    now - c.fetched_at < ttl
}

/// What stands in for the document when a fetch fails. A finished game can fall
/// back to its durable final copy during an outage, even if it lacks the new
/// plays. While `live`, [`insert_capped`] prefers the document already cached.
fn after_failed_fetch(live: bool, durable: Option<&BoxScore>) -> BoxScore {
    match durable {
        Some(score) if !live => score.clone(),
        _ => crate::types::BoxScore {
            unavailable: true,
            ..Default::default()
        },
    }
}

/// Whether a box score may be written to the DB: only a final, real result, so
/// a mid-game document never outlives the live window.
fn persist_box_score(c: &CachedBoxScore) -> bool {
    c.done && !c.errored && !c.bs.unavailable
}

/// The copy of a cached box score to hand the page. It is `pending` unless the
/// fetched document said the game was over, so the page keeps refreshing it
/// through the game and any gap between the schedule's Final and the feed's. A
/// good copy kept through a failed refetch and the unavailable placeholder are
/// both pending. Its line score also carries the sport's
/// [`regulation_segments`], set here so a copy saved before the field existed
/// gets it too.
fn served_box_score(c: &CachedBoxScore, sport: crate::types::Sport) -> crate::types::BoxScore {
    let mut bs = crate::types::BoxScore {
        pending: !c.done,
        ..c.bs.clone()
    };
    if let Some(line) = &mut bs.line {
        line.regulation = regulation_segments(sport);
    }
    bs
}

/// Cap on the in-memory box-score hot tier. Each entry is a few KB; this bounds a
/// long-running process's growth (one entry per unique game ever viewed, live or
/// final) without churning hot games. An evicted one just re-fetches on its next
/// view.
const BOX_SCORE_CACHE_CAP: usize = 512;

/// Insert into `map`, first evicting the oldest entry (by fetch time) when the map
/// is at `cap` and the key is new — so it stays bounded. In-place updates of an
/// existing key never evict.
///
/// Requests for one game overlap and can finish out of order, so `val` is refused
/// (and `false` returned) when the entry is final, or holds a document from a later
/// request and `val` isn't final.
fn insert_capped(
    map: &mut HashMap<String, CachedBoxScore>,
    key: String,
    mut val: CachedBoxScore,
    cap: usize,
) -> bool {
    if let Some(current) = map.get_mut(&key) {
        let outdated = current.doc_at.is_some_and(|at| at > val.fetched_at);
        if persist_box_score(current) || (outdated && !persist_box_score(&val)) {
            return false;
        }
        // A transient upstream error must not blank a section the reader is
        // watching. Decided here, under the lock, so a document that landed while
        // this request was failing is kept too.
        if val.errored && val.retry_live && !current.bs.unavailable {
            val.bs = std::mem::take(&mut current.bs);
            val.doc_at = current.doc_at;
        }
        val.retry_live |= current.retry_live || (!current.errored && !current.done);
    }
    if map.len() >= cap
        && !map.contains_key(&key)
        && let Some(oldest) = map
            .iter()
            .min_by_key(|(_, c)| c.fetched_at)
            .map(|(k, _)| k.clone())
    {
        map.remove(&oldest);
    }
    map.insert(key, val);
    true
}

/// Publish the winning copy to both tiers before another request can replace it.
fn cache_box_score(key: &str, val: CachedBoxScore, sport: Sport, write_through: bool) -> BoxScore {
    let mut map = BOX_SCORES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let inserted = insert_capped(&mut map, key.to_owned(), val, BOX_SCORE_CACHE_CAP);
    let current = &map[key];
    if inserted && write_through && persist_box_score(current) {
        let row = StoredBoxScore {
            version: BOX_SCORE_VERSION,
            score: &current.bs,
        };
        db_cache_put("box_score", key, &row, current.fetched_at);
    }
    served_box_score(current, sport)
}

/// Whether [`box_score`] has an upstream to fetch from. Demo games use negative
/// IDs. The PWHL shares `Sport::Nhl` but its IDs are ESPN event IDs, which the
/// NHL API doesn't know, and ESPN publishes no PWHL box scores.
#[must_use]
pub fn has_box_score(sport: crate::types::Sport, id: i64, league: &str) -> bool {
    if id <= 0 {
        return false;
    }
    match sport {
        Sport::Mlb | Sport::Nba | Sport::Nfl => true,
        Sport::Nhl => league != crate::espn::PWHL.name,
        Sport::Soccer => crate::espn::soccer_league(league).is_some(),
        _ => false,
    }
}

/// The segment count of a game that didn't go past regulation, for every sport
/// [`has_box_score`] accepts.
fn regulation_segments(sport: crate::types::Sport) -> usize {
    match sport {
        Sport::Mlb => 9,
        Sport::Nhl => 3,
        Sport::Nba | Sport::Nfl => 4,
        Sport::Soccer => 2,
        _ => 0,
    }
}

/// A traditional team-sports game's box score, live or final. Fetched from the
/// sport's upstream API (refetched while the game is live, once it is final),
/// normalized to `BoxScore`, and a final one persisted to
/// `result_cache` (namespace `"box_score"`, key `"{slug}:{id}"`). Anything
/// [`has_box_score`] refuses gets an empty `BoxScore` without a fetch.
/// Every copy it returns says through `pending` whether the page should keep
/// refreshing it (see [`served_box_score`]).
pub async fn box_score(
    sport: crate::types::Sport,
    id: i64,
    league: &str,
    live: bool,
) -> crate::types::BoxScore {
    if !has_box_score(sport, id, league) {
        return crate::types::BoxScore::default();
    }
    let key = format!("{}:{}", sport.slug(), id);
    // 1. In-memory hot tier (also negative-caches errors/unavailable).
    {
        let mut cache = BOX_SCORES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(c) = cache.get_mut(&key) {
            c.retry_live |= live;
            if box_score_fresh(c, Timestamp::now(), live) {
                return served_box_score(c, sport);
            }
        }
    }
    // 2. Legacy rows are outage fallbacks, never a reason to skip the fetch.
    let durable = db_cache_get::<StoredBoxScore<BoxScore>>("box_score", &key);
    if let Some((row, at)) = &durable
        && row.is_fresh(*at, Timestamp::now())
    {
        let c = CachedBoxScore::new(row.score.clone(), *at, false, true, false);
        return cache_box_score(&key, c, sport, false);
    }
    // 3. Fetch from upstream, then write through to memory (always) and DB
    //    (only for a final, real result).
    // Include upstream latency in the expiry window so the next poll can retry.
    let started_at = Timestamp::now();
    let failed = || after_failed_fetch(live, durable.as_ref().map(|(r, _)| &r.score));
    let (bs, errored, done) = match sport {
        crate::types::Sport::Mlb => match crate::mlb::fetch_box_score(&HTTP, id).await {
            Ok((ls, raw, feed)) => (
                crate::mlb::to_box_score(&ls, &raw, &feed),
                false,
                crate::mlb::feed_is_final(&feed),
            ),
            Err(_) => (failed(), true, false),
        },
        crate::types::Sport::Nhl => match crate::nhl::fetch_box_score(&HTTP, id).await {
            Ok((landing, rr, bs)) => (
                crate::nhl::to_box_score(&landing, &rr, &bs),
                false,
                crate::nhl::landing_is_final(&landing),
            ),
            Err(_) => (failed(), true, false),
        },
        crate::types::Sport::Nfl | crate::types::Sport::Nba => {
            let lg = if sport == crate::types::Sport::Nfl {
                &crate::espn::NFL
            } else {
                &crate::espn::NBA
            };
            match crate::espn::fetch_box_score(&HTTP, lg, id).await {
                Ok(s) => (
                    crate::espn::to_box_score(&s, lg),
                    false,
                    crate::espn::summary_is_final(&s),
                ),
                Err(_) => (failed(), true, false),
            }
        }
        crate::types::Sport::Soccer => match crate::espn::soccer_league(league) {
            Some(lg) => match crate::espn::fetch_box_score(&HTTP, lg, id).await {
                Ok(s) => (
                    crate::espn::to_box_score(&s, lg),
                    false,
                    crate::espn::summary_is_final(&s),
                ),
                Err(_) => (failed(), true, false),
            },
            None => (crate::types::BoxScore::default(), false, true),
        },
        // No box score addressable by (sport, id).
        _ => (crate::types::BoxScore::default(), false, true),
    };
    let c = CachedBoxScore::new(bs, started_at, errored, done, live);
    cache_box_score(&key, c, sport, true)
}

/// The ordered (section title, result ref) list a motorsport event page shows,
/// from that edition's rows. WRC → the overall classification then the Power
/// Stage, once the rally's last session has finished; WEC/MotoGP → each finished
/// classified session in start order. Pure (no I/O), so it's unit-tested;
/// [`motor_results`] fetches what it returns.
fn motor_result_plan(rows: &[NormalizedMatch]) -> Vec<(String, crate::types::MotorResultRef)> {
    let series = rows
        .iter()
        .map(|m| m.league.as_str())
        .find(|l| matches!(*l, "WRC" | "WEC" | "MotoGP"));
    match series {
        Some("WRC") => wrc_result_plan(rows),
        Some("WEC" | "MotoGP") => session_result_plan(rows),
        _ => Vec::new(),
    }
}

/// WRC: the overall classification (synthesized from the rally's event id, so it
/// survives the placeholder's removal during stage expansion) then the Power
/// Stage — shown only once the rally's latest-starting row has finished.
fn wrc_result_plan(rows: &[NormalizedMatch]) -> Vec<(String, crate::types::MotorResultRef)> {
    let wrc = || rows.iter().filter(|m| m.league == "WRC");
    let finished = wrc()
        .max_by_key(|m| m.begin_at)
        .is_some_and(|m| m.status == MatchStatus::Finished);
    if !finished {
        return Vec::new();
    }
    let mut plan = Vec::new();
    if let Some(event_id) =
        wrc().find_map(|m| m.motor_result_ref.as_ref().map(|r| r.event_id.clone()))
    {
        plan.push((
            "Overall classification".to_string(),
            crate::types::MotorResultRef {
                series: "WRC".to_string(),
                event_id,
                session_id: String::new(),
            },
        ));
    }
    if let Some(ps) = wrc().find(|m| m.team_a.label.contains("Power Stage"))
        && let Some(r) = &ps.motor_result_ref
    {
        plan.push((ps.team_a.label.clone(), r.clone()));
    }
    plan
}

/// WEC/MotoGP: each finished session that carries a results ref, in start order.
fn session_result_plan(rows: &[NormalizedMatch]) -> Vec<(String, crate::types::MotorResultRef)> {
    let mut sessions: Vec<&NormalizedMatch> = rows
        .iter()
        .filter(|m| {
            m.status == MatchStatus::Finished
                && m.motor_result_ref
                    .as_ref()
                    .is_some_and(|r| !r.session_id.is_empty())
        })
        .collect();
    sessions.sort_by(|a, b| by_schedule_order(*a, *b));
    sessions
        .into_iter()
        .map(|m| (m.team_a.label.clone(), m.motor_result_ref.clone().unwrap()))
        .collect()
}

/// Every result section for a motorsport event page, by full edition name: the
/// classifications [`motor_result_plan`] selects, each fetched on demand (and
/// cached indefinitely once non-empty) and concurrently. Empty sections — and
/// F1 / non-motorsport editions — drop out. The snapshot lock is released before
/// the awaits so the future stays `Send`.
pub async fn motor_results(event: &str) -> Vec<crate::types::MotorResult> {
    let plan = {
        let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
        let rows: Vec<NormalizedMatch> = snap
            .matches
            .iter()
            .filter(|m| m.sport == Sport::Motorsport)
            .filter(|m| event_name_eq(&m.league, &m.series_name, event))
            .cloned()
            .collect();
        motor_result_plan(&rows)
    };
    if plan.is_empty() {
        return Vec::new();
    }
    let fetched = futures::future::join_all(plan.iter().map(|(_, r)| motor_result(r))).await;
    plan.into_iter()
        .zip(fetched)
        .filter(|(_, rows)| !rows.is_empty())
        .map(|((title, _), rows)| crate::types::MotorResult { title, rows })
        .collect()
}

/// The F1 championship standings as of a Grand Prix's round, fetched on demand
/// and TTL-cached (keyed by the GP's round so each page caches its own).
pub async fn f1_standings(season: i64, round: i64) -> crate::types::F1Standings {
    let key = format!("{season}:{round}");
    {
        let cache = F1_STANDINGS.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = cache.get(&(season, round))
            && Timestamp::now() - c.fetched_at < SignedDuration::from_mins(F1_STANDINGS_TTL_MIN)
        {
            return c.standings.clone();
        }
    }
    if let Some((standings, fetched_at)) =
        db_cache_get::<crate::types::F1Standings>("f1_standings", &key)
        && Timestamp::now() - fetched_at < SignedDuration::from_mins(F1_STANDINGS_TTL_MIN)
    {
        F1_STANDINGS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                (season, round),
                CachedF1Standings {
                    standings: standings.clone(),
                    fetched_at,
                },
            );
        return standings;
    }
    let now = Timestamp::now();
    let standings = crate::f1::fetch_standings(&HTTP, season, round).await;
    F1_STANDINGS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            (season, round),
            CachedF1Standings {
                standings: standings.clone(),
                fetched_at: now,
            },
        );
    if !standings.drivers.is_empty() || !standings.constructors.is_empty() {
        db_cache_put("f1_standings", &key, &standings, now);
    }
    standings
}

struct CachedEvent {
    info: EventInfo,
    fetched_at: Timestamp,
}

/// Re-fetch a tournament's standings/bracket at most this often.
const EVENT_TTL_MIN: i64 = 15;

/// The poller pre-warms an active event's standings/bracket once it's older than
/// this (below the serve TTL, so a page request always finds a hot entry).
const PREWARM_TTL_MIN: i64 = 11;

/// Cap the pre-warm fetches per poll cycle so a burst of new events can't blow
/// the API budget; the rest catch up over the next cycles.
const MAX_PREWARM_PER_CYCLE: usize = 8;

/// Shared HTTP client for on-demand standings/bracket/result fetches. A request
/// timeout caps a hung/slow upstream so a single bad endpoint can't stall a page
/// indefinitely (Orange Cat Blacktop returns slow ~11 s 500s for some sessions);
/// set generously so it only catches true hangs, not slow-but-valid responses.
pub(crate) static HTTP: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .user_agent(crate::http::USER_AGENT)
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap_or_default()
});

/// Whether the result cache should skip opening a database at all.
///
/// DEMO serves fixtures, so nothing is worth persisting. An empty `db_path` is
/// documented as "disables persistence" and the boot connection in
/// `start_polling` already returns None for it — but `store::open("")` answers
/// `Ok`, because SQLite treats an empty filename as a request for a private
/// temporary on-disk database. Without this check the result cache would quietly
/// do disk I/O, and serve its own writes back within the process, on a config that
/// asked for neither.
fn cache_db_disabled(demo: bool, db_path: &str) -> bool {
    demo || db_path.is_empty()
}

/// Dedicated connection for the persistent result cache (`store::result_cache`),
/// used by both the on-demand caches and the poller's standings persistence.
/// `None` in DEMO mode, for an empty `db_path`, or under `cargo test` → every
/// `db_cache_*` helper no-ops and the caches stay memory-only. WAL + `busy_timeout`
/// (set by `store::open`) let it coexist with the poller's and push sender's
/// connections.
static CACHE_DB: Lazy<Option<Mutex<rusqlite::Connection>>> = Lazy::new(|| {
    // Never bind a real database from the test harness. `config()` reads the
    // developer's actual config.toml wherever the lib is loaded, so without this a
    // test calling `db_cache_put` writes fixture rows into their live cache — and
    // a `db_cache_get` reads whatever is sitting in it, making results depend on
    // local state rather than the test's own setup.
    if cfg!(test) {
        return None;
    }
    let cfg = config();
    if cache_db_disabled(cfg.demo, &cfg.db_path) {
        return None;
    }
    crate::store::open(&cfg.db_path).ok().map(Mutex::new)
});

/// Read a typed value from `result_cache`. `None` when there's no DB, the row is
/// absent, or it doesn't decode.
fn db_cache_get<T: serde::de::DeserializeOwned>(ns: &str, key: &str) -> Option<(T, Timestamp)> {
    let conn = CACHE_DB
        .as_ref()?
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let entry = crate::store::cache_get(&conn, ns, key).ok().flatten()?;
    let value = serde_json::from_str::<T>(&entry.value).ok()?;
    let fetched_at = Timestamp::from_millisecond(entry.fetched_at_ms).ok()?;
    Some((value, fetched_at))
}

/// Write a typed value through to `result_cache` (best-effort; logs on error,
/// never fails the caller).
fn db_cache_put<T: serde::Serialize>(ns: &str, key: &str, value: &T, fetched_at: Timestamp) {
    let Some(db) = CACHE_DB.as_ref() else { return };
    let Ok(json) = serde_json::to_string(value) else {
        return;
    };
    let conn = db.lock().unwrap_or_else(PoisonError::into_inner);
    if let Err(e) = crate::store::cache_put(&conn, ns, key, &json, fetched_at.as_millisecond()) {
        leptos::logging::log!("result_cache put failed ({ns}/{key}): {e}");
    }
}

/// Prune `result_cache` rows in `ns` last fetched more than `retain_days` ago
/// (best-effort; logs). No-op when there's no DB or `retain_days <= 0`. Bounds
/// id-keyed namespaces (box scores) that would otherwise grow without limit.
fn db_cache_prune(ns: &str, retain_days: i64, now: Timestamp) {
    if retain_days <= 0 {
        return;
    }
    let Some(db) = CACHE_DB.as_ref() else { return };
    let cutoff = (now - SignedDuration::from_hours(retain_days * 24)).as_millisecond();
    let conn = db.lock().unwrap_or_else(PoisonError::into_inner);
    match crate::store::prune_result_cache(&conn, ns, cutoff) {
        Ok(n) if n > 0 => leptos::logging::log!("result_cache: pruned {n} stale {ns} row(s)"),
        Ok(_) => {}
        Err(e) => leptos::logging::log!("result_cache: prune failed ({ns}): {e}"),
    }
}

/// Whether a `result_cache` row last fetched at `fetched` still falls inside a
/// `retain_days` window. `retain_days <= 0` disables the window and keeps
/// everything — the same no-op [`db_cache_prune`] applies, so a row this answers
/// `true` for is exactly a row the prune sweep leaves alone.
fn within_retention(fetched: Timestamp, retain_days: i64, now: Timestamp) -> bool {
    retain_days <= 0 || fetched >= now - SignedDuration::from_hours(retain_days * 24)
}

/// Every row of a namespace, decoded (for Pattern B startup load).
fn db_cache_get_ns<T: serde::de::DeserializeOwned>(ns: &str) -> Vec<(String, T, Timestamp)> {
    let Some(db) = CACHE_DB.as_ref() else {
        return Vec::new();
    };
    let conn = db.lock().unwrap_or_else(PoisonError::into_inner);
    crate::store::cache_get_ns(&conn, ns)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, e)| {
            let v = serde_json::from_str::<T>(&e.value).ok()?;
            let f = Timestamp::from_millisecond(e.fetched_at_ms).ok()?;
            Some((k, v, f))
        })
        .collect()
}

/// Populate the poller-refreshed standings caches from the persisted `result_cache`
/// on boot, so a restart serves the last-known standings before the first poll.
/// `tft_retain_days`/`now` bound which TFT enrichment rows are worth loading (see
/// [`restore_tft_caches`]); the standings caches are single-row and unbounded by
/// nature, so they aren't windowed.
fn load_persisted_standings(tft_retain_days: i64, now: Timestamp) {
    let fill_vec = |ns: &str, store: &RwLock<Vec<EventInfo>>| {
        if let Some((tables, _)) = db_cache_get::<Vec<EventInfo>>(ns, "")
            && !tables.is_empty()
        {
            *store.write().unwrap_or_else(PoisonError::into_inner) = tables;
        }
    };
    fill_vec("mlb_standings", &MLB_STANDINGS);
    fill_vec("nhl_standings", &NHL_STANDINGS);
    fill_vec("pwhl_standings", &PWHL_STANDINGS);
    fill_vec("nba_standings", &NBA_STANDINGS);
    fill_vec("nfl_standings", &NFL_STANDINGS);
    {
        let mut soccer = SOCCER_STANDINGS
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        for (league, tables, _) in db_cache_get_ns::<Vec<EventInfo>>("soccer_standings") {
            if !tables.is_empty() {
                soccer.insert(league, tables);
            }
        }
    }
    let fill_motor = |ns: &str, store: &RwLock<crate::types::MotorStandings>| {
        if let Some((s, _)) = db_cache_get::<crate::types::MotorStandings>(ns, "")
            && !s.tables.is_empty()
        {
            *store.write().unwrap_or_else(PoisonError::into_inner) = s;
        }
    };
    fill_motor("wrc_standings", &WRC_STANDINGS);
    fill_motor("wec_standings", &WEC_STANDINGS);
    fill_motor("motogp_standings", &MOTOGP_STANDINGS);
    restore_tft_caches(tft_retain_days, now);
    TFT_PLAYER_RESULTS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(
            db_cache_get_ns::<TftPlayerResults>(TFT_PLAYER_RESULTS_NS)
                .into_iter()
                .filter(|(_, _, fetched)| within_retention(*fetched, tft_retain_days, now))
                .map(|(id, mut results, fetched)| {
                    // Older rows only recorded the overall refresh time.
                    if !results.standings.is_empty() {
                        results.standings_fetched.get_or_insert(fetched);
                    }
                    (id, results)
                }),
        );
    {
        let mut brackets = PLAYOFF_BRACKETS
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        for (event, stage, _) in db_cache_get_ns::<EventInfo>("playoff_bracket") {
            if !stage.rounds.is_empty() {
                brackets.insert(event, stage);
            }
        }
    }
}

/// Start the background poller. Loads any persisted matches first (so a restart
/// serves data immediately), then either polls PandaScore or, with no token,
/// falls back to demo data.
/// One CompeteTFT poll: discover the season's tournaments, make sure each has a
/// cached overview, fully refresh one of them (overview + sheet tabs) round-robin,
/// and return the whole derived schedule.
///
/// The schedule feed is cheap (discovery + precise per-day times) and fetched every
/// cycle; the sheet is the expensive part, so only the cursor's tournament gets one.
/// Returns empty on a failed or empty parse — the caller then publishes nothing,
/// which leaves the cached rows alone.
#[cfg(feature = "ssr")]
// A flat procedure: long because it has many steps, not because it nests.
// A reviewer is the right check on that, not a line count.
#[allow(clippy::too_many_lines)]
async fn competetft_cycle(
    cfg: &'static Config,
    client: &reqwest::Client,
    now: Timestamp,
    ctft_cursor: &mut usize,
) -> TftPoll {
    let schedule = crate::competetft::fetch_schedule(client).await;
    let ids = competetft_discovery_ids(
        &schedule.tournaments,
        &cfg.competetft_pins,
        &cfg.competetft_exclude,
        cfg.competetft_autodiscover,
    );
    if ids.is_empty() {
        return TftPoll::default();
    }
    // 1) Ensure every discovered tournament has a cached overview. First poll after
    //    boot fetches all of them, so the whole TFT schedule appears at once; later
    //    polls fetch only newly discovered ones. The overview is one small page; the
    //    heavy sheet fetch stays on the round-robin below.
    let missing: Vec<String> = {
        let cache = COMPETETFT_OVERVIEWS
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        ids.iter()
            .filter(|id| !cache.contains_key(*id))
            .cloned()
            .collect()
    };
    if !missing.is_empty() {
        leptos::logging::log!(
            "CompeteTFT: fetching {} tournament overview(s)",
            missing.len()
        );
    }
    // Fetched together, a few at a time: serially this was ~20 round-trips on the
    // first poll after boot. Bounded rather than a bare join_all — it's ~20 requests
    // at someone else's origin.
    let fetched: Vec<(String, crate::competetft::rsc::CompeteTournament)> =
        futures::stream::iter(missing.into_iter().map(|id| async move {
            crate::competetft::fetch_tournament(client, &id)
                .await
                .map(|t| (id, t))
        }))
        .buffer_unordered(COMPETETFT_FETCH_CONCURRENCY)
        .filter_map(|r| async move { r })
        .collect()
        .await;
    let fetched_now: std::collections::HashSet<String> =
        fetched.iter().map(|(id, _)| id.clone()).collect();
    if !fetched.is_empty() {
        COMPETETFT_OVERVIEWS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(fetched);
    }
    // 2) Round-robin one tournament per cycle: refresh its overview (keeping the
    //    cache current) and pull its sheet — the expensive part — for
    //    standings/streams/broadcasts/lobbies. Ordered most-recent-first (by each
    //    cached overview's derived start), because a full sweep takes ~20 cycles and
    //    the current/just-finished tournaments are the ones being viewed; it also
    //    makes the in-memory cursor's reset-on-restart benign, since index 0 is then
    //    the newest rather than the oldest.
    //    Sessions are derived once here and reused by step 3 below — the ordering
    //    needs each tournament's first session and the feed needs all of them, which
    //    used to mean building every session of every tournament twice per cycle.
    let mut derived: HashMap<String, Vec<crate::tft::ParsedSession>> = {
        let cache = COMPETETFT_OVERVIEWS
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        ids.iter()
            .filter_map(|id| {
                let t = cache.get(id)?;
                let sessions = crate::competetft::derive_sessions(t, &schedule.events, now);
                Some((id.clone(), sessions))
            })
            .collect()
    };
    let order: Vec<String> = {
        let mut v: Vec<(Option<Timestamp>, String)> = ids
            .iter()
            .map(|id| {
                let start = derived.get(id).and_then(|s| s.first().map(|s| s.begin_at));
                (start, id.clone())
            })
            .collect();
        // Newest first; tournaments with no derivable date last.
        v.sort_by_key(|a| std::cmp::Reverse(a.0));
        v.into_iter().map(|(_, id)| id).collect()
    };
    let cur = order[*ctft_cursor % order.len()].clone();
    *ctft_cursor = ctft_cursor.wrapping_add(1);
    let cur_overview = if fetched_now.contains(&cur) {
        // Step 1 fetched this one seconds ago — on the first poll after boot every id
        // is missing, so the cursor's pick is usually among them and refetching is a
        // wasted round-trip. Its `derived` entry is current for the same reason.
        COMPETETFT_OVERVIEWS
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&cur)
            .cloned()
    } else if let Some(t) = crate::competetft::fetch_tournament(client, &cur).await {
        COMPETETFT_OVERVIEWS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(cur.clone(), t.clone());
        // This overview just changed, so its sessions are the one entry the derive
        // above can have stale; the rest still reflect the cache step 3 reads.
        derived.insert(
            cur.clone(),
            crate::competetft::derive_sessions(&t, &schedule.events, now),
        );
        Some(t)
    } else {
        None
    };
    if let Some(t) = cur_overview {
        match crate::competetft::refresh_from_overview(client, &t, &schedule.events, now).await {
            Some(data) => apply_competetft(&data, &cur, now),
            None => {
                leptos::logging::log!("CompeteTFT: no sheet data for tournament {cur} this cycle");
            }
        }
    }
    // 3) Build the whole TFT schedule from the sessions derived above, so the feed is
    //    a complete per-tournament enumeration each cycle — which apply_poll's
    //    per-tournament reconciliation relies on.
    let overviews = COMPETETFT_OVERVIEWS
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let mut poll = TftPoll::default();
    for id in &ids {
        if let Some(sessions) = derived.get(id)
            && let Some(tournament) =
                crate::competetft::tournament_poll(&overviews[id], sessions, now)
        {
            poll.tournaments.push(tournament);
            poll.rows.extend(
                sessions
                    .iter()
                    .map(|s| crate::tft::session_to_match(s, now)),
            );
        }
    }
    poll
}

/// Poll CompeteTFT — the only TFT source, opt-in and gated — on its own task.
///
/// Its own task because its latency should be its own. Fetching the schedule feed,
/// the tournament overviews, and one tournament's sheet (pubhtml + a CSV per tab)
/// is a chain of round-trips at two third-party origins, each with a 15s timeout;
/// run inline ahead of `apply_poll`, a bad day at competetft.com or Google Sheets
/// became a stalled snapshot for every other sport. Now the worst it can do is
/// leave TFT's own rows stale, which is what `apply_poll` already handles.
///
/// Each cycle publishes the complete per-tournament enumeration to [`TFT_PENDING`]
/// for the main poller to apply; the enrichment caches (standings, lobbies, …) are
/// written directly, since those go through `CACHE_DB`'s own connection rather
/// than the poller's.
///
/// The cadence is TFT's own: [`series_cadence`] over the rows the cycle just
/// derived, tightening to the live tier while a session is on air.
#[cfg(feature = "ssr")]
fn spawn_competetft_poller(cfg: &'static Config, client: reqwest::Client) {
    tokio::spawn(async move {
        // Round-robin cursor over the discovered tournaments: one gets its (heavy)
        // sheet refreshed per cycle. In-memory, so a restart resets it to 0 — benign
        // because `order` is newest-first, and the newest is what's being viewed.
        let mut ctft_cursor: usize = 0;
        loop {
            let now = Timestamp::now();
            let poll = competetft_cycle(cfg, &client, now, &mut ctft_cursor).await;

            let live = poll_interval(cfg.ocblacktop_live_poll).max(SignedDuration::from_secs(30));
            let near = poll_interval(cfg.ocblacktop_near_poll);
            let idle = poll_interval(cfg.idle_poll);
            // Cadence off the rows this cycle just derived, not off the snapshot:
            // the snapshot won't carry them until the main poller applies them, a
            // cycle later, so pacing on it would mean deriving a live session and
            // then sleeping the idle interval anyway. Falls back to the snapshot
            // when a cycle came back empty (a failed fetch), where the last-known
            // rows are the best guide left. Both fold over the guard/slice — no
            // rows copied just to be read once.
            let iv = if poll.rows.is_empty() {
                let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
                let tft = snap.matches.iter().filter(|m| m.sport == Sport::Tft);
                series_cadence(tft, now, live, near, idle)
            } else {
                series_cadence(poll.rows.iter(), now, live, near, idle)
            };
            if !poll.rows.is_empty() {
                *TFT_PENDING.lock().unwrap_or_else(PoisonError::into_inner) = Some(poll);
            }

            // Floor first, then convert: the conversion rejects a negative
            // duration, and 30s is both the floor and the right fallback if it
            // ever did.
            let nap = std::time::Duration::try_from(iv.max(SignedDuration::from_secs(30)))
                .unwrap_or(std::time::Duration::from_secs(30));
            tokio::time::sleep(nap).await;
        }
    });
}

/// How long the live fast lane waits before looking again when nothing is live.
const LIVE_IDLE_CHECK: std::time::Duration = std::time::Duration::from_secs(30);

/// The live fast lane: while an NFL/NBA/NHL/PWHL/MLB game is live or about to start,
/// poll just that day's scoreboards every `live_poll` and patch the snapshot, so
/// a live score is ~10–20 s old rather than a main cycle's 60 s+.
///
/// Memory only — it never touches SQLite. The main poller owns that connection
/// and persists the same games on its own cycle; `apply_poll` re-applies what
/// this task fetched after each reload ([`LIVE`]). Which rows, which requests and
/// how updates land are the pure functions in [`crate::live`].
fn spawn_live_poller(cfg: &'static Config, client: reqwest::Client) {
    tokio::spawn(async move {
        loop {
            let now = Timestamp::now();
            let targets: Vec<NormalizedMatch> = {
                let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
                crate::live::live_targets(&snap.matches, now, LIVE_GRACE)
                    .into_iter()
                    .cloned()
                    .collect()
            };
            if targets.is_empty() {
                crate::live::prune(
                    &mut LIVE.write().unwrap_or_else(PoisonError::into_inner),
                    now,
                );
                tokio::time::sleep(LIVE_IDLE_CHECK).await;
                continue;
            }
            let refs: Vec<&NormalizedMatch> = targets.iter().collect();
            let requests = crate::live::plan_requests(&refs);
            let results =
                futures::future::join_all(requests.iter().map(|r| fetch_live_request(&client, r)))
                    .await;
            // A day's scoreboard lists every game that day; keep only the ones we
            // asked about, so a game the snapshot doesn't carry is never added.
            let wanted: std::collections::HashSet<(Sport, i64)> =
                targets.iter().map(|m| (m.sport, m.id)).collect();
            let mut updates = Vec::new();
            for (r, res) in requests.iter().zip(results) {
                match res {
                    Ok(v) => {
                        updates.extend(v.into_iter().filter(|u| wanted.contains(&(u.sport, u.id))));
                    }
                    Err(e) => leptos::logging::log!("live poll failed ({r:?}): {e}"),
                }
            }
            let fetched = Timestamp::now();
            {
                let mut live = LIVE.write().unwrap_or_else(PoisonError::into_inner);
                crate::live::record(&mut live, &updates, fetched);
                crate::live::prune(&mut live, fetched);
            }
            let by_key: HashMap<(Sport, i64), &crate::feed::LiveUpdate> =
                updates.iter().map(|u| ((u.sport, u.id), u)).collect();
            {
                let mut snap = SNAPSHOT.write().unwrap_or_else(PoisonError::into_inner);
                for m in &mut snap.matches {
                    if let Some(u) = by_key.get(&(m.sport, m.id)) {
                        crate::live::patch(m, u);
                    }
                }
            }
            tokio::time::sleep(cfg.live_poll).await;
        }
    });
}

/// Send one fast-lane request to its source.
async fn fetch_live_request(
    client: &reqwest::Client,
    r: &crate::live::LiveRequest,
) -> Result<Vec<crate::feed::LiveUpdate>, reqwest::Error> {
    use crate::live::LiveRequest;
    match r {
        LiveRequest::Espn(lg, day) => crate::espn::fetch_live(client, lg, *day).await,
        LiveRequest::Nhl(day) => crate::nhl::fetch_live(client, *day).await,
        LiveRequest::Mlb(ids) => crate::mlb::fetch_live(client, ids).await,
    }
}

// A flat procedure: long because it has many steps, not because it nests.
// A reviewer is the right check on that, not a line count.
#[allow(clippy::too_many_lines)]
pub fn spawn_poller() {
    let cfg = config();

    // DEMO mode: serve fixture data regardless of token/DB (and don't poll).
    if cfg.demo {
        leptos::logging::log!("DEMO mode — serving fixture data (ignoring token + cache db)");
        let now = Timestamp::now();
        let demo = demo_matches(now);
        seed_demo_events(&demo, now);
        let mut snap = SNAPSHOT.write().unwrap_or_else(PoisonError::into_inner);
        snap.matches = demo;
        snap.fetched_at = now;
        snap.stale = false;
        snap.using_fixture = true;
        return;
    }

    // Open the persistent cache (best-effort; degrade to memory-only on error).
    let mut store = if cfg.db_path.is_empty() {
        None
    } else {
        match crate::store::open(&cfg.db_path) {
            Ok(conn) => Some(conn),
            Err(e) => {
                leptos::logging::log!("cache db open failed ({e}); running memory-only");
                None
            }
        }
    };

    // Purge any TFT rows left by the retired Liquipedia source. Runs every boot: an
    // indexed DELETE that matches nothing on a clean DB, and the only thing that
    // clears rows persisted before the source was removed — they'd otherwise linger
    // to the archive cutoff, duplicating CompeteTFT's (differently-named) events.
    if let Some(conn) = store.as_ref() {
        match crate::store::purge_liquipedia_tft(conn) {
            Ok(0) => {}
            Ok(n) => leptos::logging::log!("purged {n} stale Liquipedia TFT row(s)"),
            Err(e) => leptos::logging::log!("Liquipedia TFT purge failed: {e}"),
        }
    }

    // Serve persisted data immediately on boot.
    if let Some(conn) = store.as_ref() {
        if let Ok(mut stored) = crate::store::load_all(conn) {
            // Re-filter against the current tier config so a since-narrowed config
            // (or a new allow/deny entry) is honored on already-stored rows.
            retain_configured_tiers(&mut stored, cfg);
            // The DB sorts by start alone; match the order every poll leaves.
            stored.sort_by(by_schedule_order);
            if !stored.is_empty() {
                let fetched = crate::store::load_fetched_at(conn)
                    .and_then(|ms| Timestamp::from_millisecond(ms).ok())
                    .unwrap_or_else(Timestamp::now);
                let mut snap = SNAPSHOT.write().unwrap_or_else(PoisonError::into_inner);
                let n = stored.len();
                snap.matches = stored;
                snap.fetched_at = fetched;
                snap.stale = true; // refreshed by the first live poll
                snap.using_fixture = false;
                leptos::logging::log!("loaded {n} matches from cache db");
            }
        }
        // Load cached event-page links.
        if let Ok(rows) = crate::store::load_event_links(conn) {
            let mut map = EVENT_LINKS.write().unwrap_or_else(PoisonError::into_inner);
            for (key, url, checked_at_ms) in rows {
                let checked_at =
                    Timestamp::from_millisecond(checked_at_ms).unwrap_or_else(|_| Timestamp::now());
                map.insert(key, EventLink { url, checked_at });
            }
        }
    }
    // Load persisted standings so a restart serves the last-known tables
    // before the first poll completes (uses CACHE_DB, not the boot conn).
    load_persisted_standings(cfg.tft_retention_days, Timestamp::now());

    let Some(token) = cfg.token.clone() else {
        let mut snap = SNAPSHOT.write().unwrap_or_else(PoisonError::into_inner);
        if snap.matches.is_empty() {
            leptos::logging::log!("PANDASCORE_TOKEN not set — serving demo fixture data");
            let now = Timestamp::now();
            let demo = demo_matches(now);
            seed_demo_events(&demo, now);
            snap.matches = demo;
            snap.fetched_at = now;
            snap.stale = false;
            snap.using_fixture = true;
        } else {
            leptos::logging::log!("PANDASCORE_TOKEN not set — serving the saved schedule");
        }
        return;
    };

    tokio::spawn(async move {
        // A request timeout caps a hung upstream: the poll loop `.await`s these
        // fetches, so without it a single stalled endpoint (schedules, standings,
        // brackets) freezes the whole in-memory snapshot refresh. Matches HTTP.
        let client = match reqwest::Client::builder()
            .user_agent(crate::http::USER_AGENT)
            .timeout(std::time::Duration::from_secs(15))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                leptos::logging::log!("failed to build http client: {e}");
                return;
            }
        };

        let mut last_deep: Option<Timestamp> = None;
        // Last UTC day the id-keyed result_cache namespaces were pruned (box scores
        // grow one row per finished game ever viewed; prune once a day).
        let mut last_prune_day: Option<Date> = None;
        // Last-seen API budget, used to throttle low-priority past work.
        let mut rate_remaining: Option<u64> = None;
        // Orange Cat Blacktop (WRC/WEC/MotoGP): the last fetched calendars, merged
        // into the Motorsport feed every cycle but refreshed only on each series'
        // own proximity-driven gate, under a hard per-UTC-day request cap (free
        // tier is 250/day). These in-memory caches start empty on a restart; the
        // persisted snapshot rows drive the gates until they refill.
        let mut last_wrc: Vec<NormalizedMatch> = Vec::new();
        let mut last_wec: Vec<NormalizedMatch> = Vec::new();
        let mut last_motogp: Vec<NormalizedMatch> = Vec::new();
        // Resume the day's budget and the per-series/standings gates from the meta
        // table so a restart doesn't re-fire a full refresh or reset the cap.
        let mut ocb_day: Option<Date> = store
            .as_ref()
            .and_then(|c| crate::store::get_meta(c, OCB_META_DAY))
            .and_then(|s| s.parse::<Date>().ok());
        let mut ocb_used: u64 = store
            .as_ref()
            .and_then(|c| crate::store::get_meta(c, OCB_META_USED))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let mut ocb_wrc_at = ocb_load_at(store.as_ref(), OCB_META_WRC_AT);
        let mut ocb_wec_at = ocb_load_at(store.as_ref(), OCB_META_WEC_AT);
        let mut ocb_motogp_at = ocb_load_at(store.as_ref(), OCB_META_MOTOGP_AT);
        let mut ocb_standings_at = ocb_load_at(store.as_ref(), OCB_META_STANDINGS_AT);
        // Force one calendar refresh on the first poll after a restart, regardless
        // of the persisted per-series cadence: the in-memory result refs are gone
        // (and a just-migrated/restarted DB may carry none), so without this a
        // finished WRC stage's results stay blank until the next cadence-due fetch —
        // up to a full idle day off. The persisted daily cap still bounds it, so even
        // a crash loop can't exceed the budget.
        let mut ocb_initial = true;
        // CompeteTFT polls on its own task, at its own cadence, and hands its rows
        // over via TFT_PENDING — so this loop keeps no state for it and never awaits
        // it. See `spawn_competetft_poller`.
        if cfg.competetft_enabled {
            spawn_competetft_poller(cfg, client.clone());
        }
        spawn_live_poller(cfg, client.clone());
        loop {
            use crate::espn::{EPL, NBA, NFL, PWHL, WORLD_CUP, european_season, season_year};
            let now = Timestamp::now();
            let active = {
                let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
                is_active_window(
                    &snap.matches,
                    now,
                    LIVE_GRACE,
                    SignedDuration::from_mins(15),
                )
            };
            // Always deep-scan when idle; while active, deep-scan only every
            // `idle_poll` so a long live event still discovers far-out matches
            // without paginating the whole window every minute.
            let deep_interval = poll_interval(cfg.idle_poll);
            let deep = !active || last_deep.is_none_or(|t| now - t >= deep_interval);
            if deep {
                last_deep = Some(now);
            }
            // Once a day, prune the id/name-keyed namespaces that would otherwise
            // grow without limit: box scores not viewed within their window, and
            // TFT enrichment for tournaments not refreshed within theirs.
            let today = utc_date(now);
            let year = i32::from(today.year());
            if last_prune_day != Some(today) {
                last_prune_day = Some(today);
                db_cache_prune("box_score", cfg.box_score_retention_days, now);
                for ns in TFT_CACHE_NAMESPACES {
                    db_cache_prune(ns, cfg.tft_retention_days, now);
                }
                db_cache_prune(TFT_PLAYER_RESULTS_NS, cfg.tft_retention_days, now);
            }
            let window_end = now + SignedDuration::from_hours(cfg.upcoming_days * 24);

            // Fetch (network) first, then apply synchronously so we never hold
            // the (non-Sync) DB connection across an await point. MLB comes from
            // its own (keyless) API and joins the same apply path.
            // Keep about a week of past MLB days so `EarlierControl` has
            // something to reveal; the display still defaults to today onward.
            let mlb_window = (
                utc_date(now - SignedDuration::from_hours(8 * 24)),
                utc_date(window_end),
            );
            // NHL, NBA and NFL share MLB's window; all keyless team-sport feeds.
            let nhl_window = mlb_window;
            let espn_window = mlb_window;
            // F1 comes from its own keyless API (Jolpica); the whole season's
            // sessions are fetched and the snapshot windowing decides what shows.
            let (
                cs_res,
                lol_res,
                mlb_raw,
                mlb_standings_raw,
                nhl_raw,
                nhl_standings_raw,
                pwhl_raw,
                pwhl_standings_raw,
                nba_raw,
                nba_standings_raw,
                nfl_raw,
                nfl_standings_raw,
                epl_raw,
                epl_standings_raw,
                wc_raw,
                wc_standings_raw,
                f1_raw,
            ) = tokio::join!(
                fetch_game(&client, &token, Sport::Cs2, window_end, deep),
                fetch_game(&client, &token, Sport::Lol, window_end, deep),
                crate::mlb::fetch_schedule(&client, mlb_window.0, mlb_window.1),
                crate::mlb::fetch_standings(&client, year),
                crate::nhl::fetch_schedule(&client, nhl_window.0, nhl_window.1),
                crate::nhl::fetch_standings(&client),
                crate::espn::fetch_schedule(&client, &PWHL, nhl_window.0, nhl_window.1),
                crate::espn::fetch_standings(&client, &PWHL, Some(season_year(Sport::Nhl, now))),
                crate::espn::fetch_schedule(&client, &NBA, espn_window.0, espn_window.1),
                crate::espn::fetch_standings(&client, &NBA, Some(season_year(Sport::Nba, now))),
                crate::espn::fetch_schedule(&client, &NFL, espn_window.0, espn_window.1),
                crate::espn::fetch_standings(&client, &NFL, Some(season_year(Sport::Nfl, now))),
                crate::espn::fetch_schedule(&client, &EPL, espn_window.0, espn_window.1),
                crate::espn::fetch_standings(&client, &EPL, Some(european_season(now))),
                crate::espn::fetch_schedule(&client, &WORLD_CUP, espn_window.0, espn_window.1),
                crate::espn::fetch_standings(&client, &WORLD_CUP, None),
                crate::f1::fetch_schedule(&client, year),
            );
            // Orange Cat Blacktop (WRC + WEC + MotoGP) — polled per series on a
            // proximity-driven cadence: fast during live/imminent sessions or the
            // date-only timetable window, medium within ~2 weeks, slow otherwise.
            // The day's budget and the per-series/standings gates are persisted
            // (meta table) so restarts resume the day rather than re-firing.
            // Cadence reads each series' rows from the snapshot (persisted), so it's
            // correct on a restart before the in-memory calendars refill. Results
            // merge into the Motorsport feed below; only the network fetch is
            // throttled. (Per-result classifications are fetched on demand by the
            // detail page and cached separately — see `motor_result`.)
            if let Some(key) = cfg.ocblacktop_token.as_deref() {
                if ocb_day != Some(today) {
                    ocb_day = Some(today);
                    ocb_used = 0;
                    ocb_save_budget(store.as_ref(), today, ocb_used);
                }
                let cap = cfg.ocblacktop_daily_cap;
                let live = poll_interval(cfg.ocblacktop_live_poll);
                let near = poll_interval(cfg.ocblacktop_near_poll);
                let idle = poll_interval(cfg.ocblacktop_idle_poll);
                // The three series' currently-known rows, from the snapshot. Cadence
                // is derived from these, so it survives a restart (the in-memory
                // last_* caches are empty until refetched).
                let ocb_ms: Vec<NormalizedMatch> = {
                    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
                    snap.matches
                        .iter()
                        .filter(|m| {
                            m.sport == Sport::Motorsport
                                && matches!(m.league.as_str(), "WRC" | "WEC" | "MotoGP")
                        })
                        .cloned()
                        .collect()
                };
                let rows_of = |lg: &str| {
                    ocb_ms
                        .iter()
                        .filter(|m| m.league == lg)
                        .cloned()
                        .collect::<Vec<_>>()
                };
                let intervals = (live, near, idle);
                let last_attempt = |at| if ocb_initial { None } else { at };

                // WRC: rallies calendar (1) + the active rally's stage timetable (1
                // more, near/live only) — reserve 2, bill the exact count it reports.
                if ocb_schedule_due(
                    &rows_of("WRC"),
                    now,
                    last_attempt(ocb_wrc_at),
                    intervals,
                    cap.saturating_sub(ocb_used),
                    2,
                ) {
                    match crate::ocblacktop::fetch_wrc(&client, key, year, now).await {
                        Ok((v, used)) => {
                            last_wrc = v;
                            ocb_used += used;
                        }
                        // A failure means the calendar request itself failed (detail
                        // is best-effort and never errors out) — bill the one.
                        Err(e) => {
                            ocb_used += 1;
                            leptos::logging::log!("WRC fetch failed: {e}");
                        }
                    }
                    ocb_wrc_at = Some(now);
                    ocb_save_at(store.as_ref(), OCB_META_WRC_AT, now);
                    ocb_save_budget(store.as_ref(), today, ocb_used);
                }
                // WEC: one events request.
                if ocb_schedule_due(
                    &rows_of("WEC"),
                    now,
                    last_attempt(ocb_wec_at),
                    intervals,
                    cap.saturating_sub(ocb_used),
                    1,
                ) {
                    match crate::ocblacktop::fetch_wec_with_previous(&client, key, year, &ocb_ms)
                        .await
                    {
                        Ok(v) => last_wec = v,
                        Err(e) => leptos::logging::log!("WEC fetch failed: {e}"),
                    }
                    ocb_used += 1;
                    ocb_wec_at = Some(now);
                    ocb_save_at(store.as_ref(), OCB_META_WEC_AT, now);
                    ocb_save_budget(store.as_ref(), today, ocb_used);
                }
                // MotoGP: one events request.
                if ocb_schedule_due(
                    &rows_of("MotoGP"),
                    now,
                    last_attempt(ocb_motogp_at),
                    intervals,
                    cap.saturating_sub(ocb_used),
                    1,
                ) {
                    match crate::ocblacktop::fetch_motogp_with_previous(&client, key, year, &ocb_ms)
                        .await
                    {
                        Ok(v) => last_motogp = v,
                        Err(e) => leptos::logging::log!("MotoGP fetch failed: {e}"),
                    }
                    ocb_used += 1;
                    ocb_motogp_at = Some(now);
                    ocb_save_at(store.as_ref(), OCB_META_MOTOGP_AT, now);
                    ocb_save_budget(store.as_ref(), today, ocb_used);
                }
                // The one-shot initial refresh is spent; revert to the cadence gates.
                ocb_initial = false;
                // Standings: 6 requests (WRC drivers/co-drivers/manufacturers + WEC
                // + MotoGP riders/teams). They only change post-round, so refresh on
                // a daily floor plus an edge-trigger once any series finishes a round
                // (no oftener than the `near` cadence).
                let standings_floor = poll_interval(cfg.ocblacktop_standings_poll);
                if standings_due(&ocb_ms, now, ocb_standings_at, standings_floor, near)
                    && ocb_used + 6 <= cap
                {
                    let (wrc_s, wec_s, motogp_s) = tokio::join!(
                        crate::ocblacktop::fetch_wrc_standings(&client, key),
                        crate::ocblacktop::fetch_wec_standings(&client, key),
                        crate::ocblacktop::fetch_motogp_standings(&client, key),
                    );
                    ocb_used += 6;
                    ocb_standings_at = Some(now);
                    ocb_save_at(store.as_ref(), OCB_META_STANDINGS_AT, now);
                    ocb_save_budget(store.as_ref(), today, ocb_used);
                    if !wrc_s.tables.is_empty() {
                        db_cache_put("wrc_standings", "", &wrc_s, now);
                        *WRC_STANDINGS
                            .write()
                            .unwrap_or_else(PoisonError::into_inner) = wrc_s;
                    }
                    if !wec_s.tables.is_empty() {
                        db_cache_put("wec_standings", "", &wec_s, now);
                        *WEC_STANDINGS
                            .write()
                            .unwrap_or_else(PoisonError::into_inner) = wec_s;
                    }
                    if !motogp_s.tables.is_empty() {
                        db_cache_put("motogp_standings", "", &motogp_s, now);
                        *MOTOGP_STANDINGS
                            .write()
                            .unwrap_or_else(PoisonError::into_inner) = motogp_s;
                    }
                }
            }
            // Merge F1 (keyless, every cycle) with the cached WRC/WEC/MotoGP
            // calendars into one Motorsport feed — the same trick soccer uses for
            // its two competitions. The cached series stay visible even if this
            // cycle's F1 fetch failed.
            let motorsport_res: FetchResult = match f1_raw {
                Ok(mut v) => {
                    v.extend(last_wrc.iter().cloned());
                    v.extend(last_wec.iter().cloned());
                    v.extend(last_motogp.iter().cloned());
                    Ok(v)
                }
                Err(e) if last_wrc.is_empty() && last_wec.is_empty() && last_motogp.is_empty() => {
                    Err(e.into())
                }
                Err(_) => {
                    let mut v = last_wrc.clone();
                    v.extend(last_wec.iter().cloned());
                    v.extend(last_motogp.iter().cloned());
                    Ok(v)
                }
            };
            // The keyless feeds return a reqwest error; lift each to the shared
            // FetchResult (the annotation pins the error type so `into` is inferred).
            let feeds: Vec<(Sport, FetchResult)> = vec![
                (Sport::Cs2, cs_res),
                (Sport::Lol, lol_res),
                (Sport::Mlb, mlb_raw.map_err(Into::into)),
                // Leagues sharing a Sport get one entry each, so a failed fetch
                // flags the data stale and keeps that league's previous rows.
                (Sport::Nhl, nhl_raw.map_err(Into::into)),
                (Sport::Nhl, pwhl_raw.map_err(Into::into)),
                (Sport::Nba, nba_raw.map_err(Into::into)),
                (Sport::Nfl, nfl_raw.map_err(Into::into)),
                (Sport::Soccer, epl_raw.map_err(Into::into)),
                (Sport::Soccer, wc_raw.map_err(Into::into)),
                (Sport::Motorsport, motorsport_res),
            ];

            // CompeteTFT runs on its own task (see `spawn_competetft_poller`);
            // pick up whatever it has finished without ever waiting on it, so a
            // slow competetft.com can't hold up everyone else's snapshot.
            let tft = TFT_PENDING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .unwrap_or_default();

            apply_poll(
                feeds,
                tft,
                store.as_mut(),
                cfg.archive_cutoff(now).as_millisecond(),
                now,
            );
            // From here on, "active" means what this cycle fetched, not what the
            // snapshot held when it began — see `next_poll`. It also gates the
            // low-priority past-day work below.
            let (active, delay) = {
                let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
                next_poll(
                    &snap.matches,
                    Timestamp::now(),
                    cfg.active_poll,
                    cfg.idle_poll,
                )
            };
            // Refresh each standings cache. Keep the old tables on a fetch error
            // or an empty off-season response, rather than blanking the page.
            update_standings(&MLB_STANDINGS, mlb_standings_raw, "MLB", "mlb_standings");
            update_standings(&NHL_STANDINGS, nhl_standings_raw, "NHL", "nhl_standings");
            update_standings(
                &PWHL_STANDINGS,
                pwhl_standings_raw,
                "PWHL",
                "pwhl_standings",
            );
            update_standings(&NBA_STANDINGS, nba_standings_raw, "NBA", "nba_standings");
            update_standings(&NFL_STANDINGS, nfl_standings_raw, "NFL", "nfl_standings");
            // Soccer is keyed by competition: the PL's single table, the World
            // Cup's group tables.
            update_soccer_standings("Premier League", epl_standings_raw);
            update_soccer_standings("World Cup", wc_standings_raw);

            // Postseason brackets (soccer World Cup + NFL/NBA/NHL/PWHL/MLB playoffs) —
            // same cadence as standings; each builder is a no-op off-season.
            refresh_brackets(&client, now).await;

            // Resolve exact Liquipedia links for any new events. The async
            // lookups hold no DB connection; persistence happens synchronously
            // after, so the future stays Send.
            if cfg.resolve_links {
                let candidates = collect_resolution_candidates();
                if !candidates.is_empty() {
                    let mut results: Vec<(String, Option<String>)> = Vec::new();
                    for c in candidates.into_iter().take(MAX_RESOLVE_PER_CYCLE) {
                        match crate::liquipedia::resolve_event(&client, c.sport, &c.league, c.year)
                            .await
                        {
                            Ok(url) => results.push((c.key, url)),
                            Err(e) => leptos::logging::log!(
                                "liquipedia resolve failed ({} {}): {e}",
                                c.league,
                                c.year
                            ),
                        }
                        // Respect Liquipedia's API rate limit (~1 req / 2s).
                        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
                    }
                    apply_resolutions(&results, store.as_mut(), Timestamp::now());
                }
            }

            // Keep recent/upcoming events' standings + brackets hot so an event
            // page is a cache hit (~1ms) rather than a cold PandaScore fetch
            // (~800ms) during server render. Bounded + budget-gated.
            if headroom_ok(rate_remaining, cfg.rate_limit_floor) {
                prewarm_active(now).await;
            }
            // Likewise keep the current F1 championship standings hot: the home
            // (and the current-GP page) request `f1_standings(season, 0)` on
            // demand from Jolpica (~0.5s cold), so without this the first viewer
            // after each 10-min TTL eats that fetch. `f1_standings` self-gates on
            // its own TTL and Jolpica is keyless (separate from the PandaScore
            // budget), so this adds at most one keyless request per cycle and
            // isn't headroom-gated.
            let _ = f1_standings(i64::from(utc_date(now).year()), 0).await;

            // Low-priority past-day work: only when nothing is live/imminent and
            // the API budget has headroom, so current/future polling comes first.
            if !active && headroom_ok(rate_remaining, cfg.rate_limit_floor) {
                let cutoff_ms = cfg.archive_cutoff(now).as_millisecond();

                // 1. Refresh one overdue recent-past day (≤1 request).
                if cfg.past_refresh {
                    let bucket = store.as_ref().and_then(|c| next_due_refresh_bucket(c, now));
                    if let Some((sport, day)) = bucket {
                        let (from, to) = utc_day_bounds(day);
                        match crate::pandascore::fetch_past_range_all(
                            &client, &token, sport, from, to,
                        )
                        .await
                        {
                            Ok((matches, rate)) => {
                                rate_remaining = rate.or(rate_remaining);
                                apply_past(matches, store.as_mut(), cutoff_ms);
                                if let Some(conn) = store.as_ref() {
                                    let _ = crate::store::set_meta(
                                        conn,
                                        &refresh_key(sport, day),
                                        &now.as_millisecond().to_string(),
                                    );
                                }
                            }
                            Err(e) => {
                                leptos::logging::log!(
                                    "past-refresh failed ({} {day}): {e}",
                                    sport.slug()
                                );
                            }
                        }
                    }
                }

                // 2. Backfill one ~7-day chunk backwards (both games), if not done.
                if cfg.backfill && headroom_ok(rate_remaining, cfg.rate_limit_floor) {
                    let archive = cfg.archive_cutoff(now);
                    // Compute the next chunk from the persisted cursor (borrow released
                    // before the await): None ⇒ already done, Some(from,to,last).
                    let chunk = store.as_ref().and_then(|conn| {
                        if crate::store::get_meta(conn, "backfill_done").as_deref() == Some("1") {
                            return None;
                        }
                        let cursor = crate::store::get_meta(conn, "backfill_cursor_ms")
                            .and_then(|s| s.parse::<i64>().ok())
                            .and_then(|ms| Timestamp::from_millisecond(ms).ok())
                            .unwrap_or(now);
                        Some(if cursor <= archive {
                            None // reached horizon → mark done below
                        } else {
                            let from = (cursor - SignedDuration::from_hours(7 * 24)).max(archive);
                            Some((from, cursor, from <= archive))
                        })
                    });
                    match chunk {
                        Some(Some((from, to, last))) => {
                            let (cs, lol) = tokio::join!(
                                crate::pandascore::fetch_past_range_all(
                                    &client,
                                    &token,
                                    Sport::Cs2,
                                    from,
                                    to
                                ),
                                crate::pandascore::fetch_past_range_all(
                                    &client,
                                    &token,
                                    Sport::Lol,
                                    from,
                                    to
                                ),
                            );
                            let mut got = Vec::new();
                            for r in [cs, lol] {
                                match r {
                                    Ok((matches, rate)) => {
                                        rate_remaining = rate.or(rate_remaining);
                                        got.extend(matches);
                                    }
                                    Err(e) => leptos::logging::log!("backfill fetch failed: {e}"),
                                }
                            }
                            apply_past(got, store.as_mut(), cutoff_ms);
                            if let Some(conn) = store.as_ref() {
                                let _ = crate::store::set_meta(
                                    conn,
                                    "backfill_cursor_ms",
                                    &from.as_millisecond().to_string(),
                                );
                                if last {
                                    let _ = crate::store::set_meta(conn, "backfill_done", "1");
                                }
                            }
                            leptos::logging::log!(
                                "backfilled {} … {}",
                                utc_date(from),
                                utc_date(to)
                            );
                        }
                        Some(None) => {
                            if let Some(conn) = store.as_ref() {
                                let _ = crate::store::set_meta(conn, "backfill_done", "1");
                            }
                        }
                        None => {}
                    }
                }
            }

            leptos::logging::log!(
                "next poll in {}s (active={active}, deep={deep})",
                delay.as_secs()
            );
            tokio::time::sleep(delay).await;
        }
    });
}

/// How long after its start a match the API never marks "finished" is still
/// assumed to be live. The free tier has no realtime feed, so a started match
/// with no terminal status is shown as live up to this long — past it, we assume
/// it's over rather than leaving a permanent fake "LIVE". Bounds both the poll
/// cadence ([`is_active_window`]) and the display heuristic ([`effective_status`])
/// so the two agree. Sized to cover a long Bo5.
const LIVE_GRACE: SignedDuration = SignedDuration::from_hours(5);

/// True when a nonterminal match has started within `grace`, or a match starts
/// within `lead`. This controls the shared loop; each series gates its own
/// requests separately.
fn is_active_window(
    matches: &[NormalizedMatch],
    now: Timestamp,
    grace: SignedDuration,
    lead: SignedDuration,
) -> bool {
    matches.iter().any(|m| {
        let live = m.begin_at <= now
            && now < m.begin_at + grace
            && !matches!(m.status, MatchStatus::Finished | MatchStatus::Canceled);
        let imminent = m.begin_at > now && m.begin_at <= now + lead;
        live || imminent
    })
}

/// The main poller's cadence after a cycle: `active_poll` while anything is live
/// or starts within 15 min, else `idle_poll`. Decided from the snapshot as the
/// cycle *left* it. It used to be decided from the snapshot the cycle *found*,
/// so a restart onto a stale or empty cache — which knows no current games —
/// slept the full idle interval right after fetching games that were live.
fn next_poll(
    matches: &[NormalizedMatch],
    now: Timestamp,
    active_poll: std::time::Duration,
    idle_poll: std::time::Duration,
) -> (bool, std::time::Duration) {
    let active = is_active_window(matches, now, LIVE_GRACE, SignedDuration::from_mins(15));
    (active, if active { active_poll } else { idle_poll })
}

/// Switch an Orange Cat Blacktop series to its fast (`live`) tier this far ahead
/// of a session's start, so a stage/race is already being polled when it begins.
const OCB_LIVE_LEAD: SignedDuration = SignedDuration::from_mins(60);
/// How far ahead an event counts as "near" (the medium tier) — roughly when WRC
/// publishes a rally's stage timetable, so we ramp up in time to catch it.
const OCB_NEAR_WITHIN: SignedDuration = SignedDuration::from_hours(14 * 24);
/// A finished session stays "recent" — worth a standings refresh — for this long
/// after its start, covering a race weekend's worth of just-completed sessions.
const OCB_STANDINGS_SETTLE: SignedDuration = SignedDuration::from_hours(48);

/// A configured poll interval as a [`SignedDuration`].
///
/// The config holds `std::time::Duration` (u64 seconds), which reaches past
/// what a `SignedDuration` holds. A wrapping cast would turn an interval that
/// large *negative* — which reads as "always due" and turns the poll loop into
/// a request spin against a rate-limited API. There is no sane interval that
/// large, so saturate rather than wrap: the failure mode becomes "this source
/// never polls again", which is visible and harmless.
fn poll_interval(d: std::time::Duration) -> SignedDuration {
    SignedDuration::try_from(d).unwrap_or(SignedDuration::MAX)
}

/// Per-series poll cadence derived from a series' currently-known matches: the
/// fast `live` tier when a session is running or starts within the hour, or
/// when a date-only motorsport round is within its timetable polling window; the
/// medium `near` tier when its next event is within ~2 weeks, else the slow
/// `idle` tier (off-season / between rounds). Pure, so it's unit-tested; the
/// poller feeds it the persisted snapshot rows for one series, so it reads right
/// across a restart (the in-memory calendar caches are empty until a refetch).
/// Takes anything that yields matches, not a slice, so a caller holding the
/// snapshot can fold over it in place.
fn series_cadence<'a>(
    matches: impl IntoIterator<Item = &'a NormalizedMatch>,
    now: Timestamp,
    live: SignedDuration,
    near: SignedDuration,
    idle: SignedDuration,
) -> SignedDuration {
    let mut soonest: Option<SignedDuration> = None;
    for m in matches {
        let date_only_round = is_ocb_date_only_round(m);
        let status = if m.sport == Sport::Motorsport && (!m.date_only || date_only_round) {
            effective_status(m, now)
        } else {
            m.status
        };
        match status {
            MatchStatus::Live if !date_only_round => return live,
            MatchStatus::Upcoming | MatchStatus::Live => {
                let until = m.begin_at - now;
                // The motorsport calendar can still gain a timetable after noon.
                // Effective status ends that window at expiry or a terminal report.
                let earliest = if m.date_only {
                    -crate::tft::LIVE_WINDOW
                } else {
                    SignedDuration::ZERO
                };
                if (date_only_round || until >= earliest) && soonest.is_none_or(|s| until < s) {
                    soonest = Some(until);
                }
            }
            MatchStatus::Finished | MatchStatus::Canceled => {}
        }
    }
    match soonest {
        Some(until) if until <= OCB_LIVE_LEAD => live,
        Some(until) if until <= OCB_NEAR_WITHIN => near,
        _ => idle,
    }
}

fn ocb_schedule_due(
    matches: &[NormalizedMatch],
    now: Timestamp,
    last_attempt: Option<Timestamp>,
    intervals: (SignedDuration, SignedDuration, SignedDuration),
    remaining: u64,
    cost: u64,
) -> bool {
    let (live, near, idle) = intervals;
    remaining >= cost
        && last_attempt.is_none_or(|last| {
            let elapsed = now - last;
            elapsed >= series_cadence(matches, now, live, near, idle)
                // One last fast-tier attempt after a stored live row expires.
                // The attempt timestamp advances even on error, so a stale row
                // can no longer trigger this branch once it has been tried.
                || (elapsed >= live
                    && matches.iter().any(|m| {
                        m.status == MatchStatus::Live
                            && motor_live_end(m).is_some_and(|end| last < end && end <= now)
                    }))
        })
}

/// Whether the championship standings are due a refresh. They only move after a
/// round, so this is edge-triggered: refresh once a session has finished within
/// the settle window (no more often than `post_round`), plus a `daily_floor`
/// backstop that also covers the off-season and the first-ever run. Pure, for
/// unit testing.
fn standings_due(
    matches: &[NormalizedMatch],
    now: Timestamp,
    last_fetch: Option<Timestamp>,
    daily_floor: SignedDuration,
    post_round: SignedDuration,
) -> bool {
    let since = last_fetch.map(|t| now - t);
    // Daily floor (and the first-ever run, when `since` is None).
    if since.is_none_or(|d| d >= daily_floor) {
        return true;
    }
    // A round just finished: refresh, but no more often than `post_round`.
    let recent_finish = matches.iter().any(|m| {
        matches!(m.status, MatchStatus::Finished) && {
            let age = now - m.begin_at;
            age >= SignedDuration::ZERO && age <= OCB_STANDINGS_SETTLE
        }
    });
    recent_finish && since.is_none_or(|d| d >= post_round)
}

// Meta keys for the persisted Orange Cat Blacktop poll state. Persisting the
// day's request budget and the per-series/standings gates means a restart
// resumes the day instead of re-firing a full refresh — across many restarts
// (e.g. iterating in dev) that re-firing used to burn through the daily quota.
const OCB_META_DAY: &str = "ocb_budget_day";
const OCB_META_USED: &str = "ocb_budget_used";
const OCB_META_WRC_AT: &str = "ocb_wrc_at";
const OCB_META_WEC_AT: &str = "ocb_wec_at";
const OCB_META_MOTOGP_AT: &str = "ocb_motogp_at";
const OCB_META_STANDINGS_AT: &str = "ocb_standings_at";

/// The tournament ids CompeteTFT should pull this cycle: the schedule feed's ids
/// (when `autodiscover` is on) plus configured pins, minus excludes,
/// order-preserved and de-duplicated.
fn competetft_discovery_ids(
    feed_ids: &[String],
    pins: &[String],
    exclude: &[String],
    autodiscover: bool,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |id: &String, out: &mut Vec<String>| {
        if !exclude.contains(id) && !out.contains(id) {
            out.push(id.clone());
        }
    };
    if autodiscover {
        for id in feed_ids {
            push(id, &mut out);
        }
    }
    for id in pins {
        push(id, &mut out);
    }
    out
}

/// Store one CompeteTFT tournament's results into the caches (in-memory +
/// SQLite), keyed by its full event name. Empty sections are skipped, so a
/// partial parse never wipes cached rows.
#[cfg(feature = "ssr")]
fn apply_competetft(
    data: &crate::competetft::CompeteTournamentData,
    tournament: &str,
    now: Timestamp,
) {
    let ev = crate::types::full_event_name("TFT", &data.tournament);
    store_tft_caches(data, &ev, now);
    if data.placements.is_empty() && data.standings.is_empty() {
        return;
    }
    let results = {
        let mut cached = TFT_PLAYER_RESULTS
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let results = cached
            .entry(tournament.to_string())
            .or_insert_with(|| TftPlayerResults {
                event: String::new(),
                placements: Vec::new(),
                standings: Vec::new(),
                standings_fetched: None,
            });
        results.event = ev;
        if !data.placements.is_empty() {
            results.placements.clone_from(&data.placements);
        }
        if !data.standings.is_empty() {
            results.standings.clone_from(&data.standings);
            results.standings_fetched = Some(now);
        }
        results.clone()
    };
    db_cache_put(TFT_PLAYER_RESULTS_NS, tournament, &results, now);
}

/// Load a persisted millisecond timestamp from the meta table.
fn ocb_load_at(store: Option<&rusqlite::Connection>, key: &str) -> Option<Timestamp> {
    store
        .and_then(|c| crate::store::get_meta(c, key))
        .and_then(|s| s.parse::<i64>().ok())
        .and_then(|ms| Timestamp::from_millisecond(ms).ok())
}

/// Persist a millisecond timestamp to the meta table (best effort).
fn ocb_save_at(store: Option<&rusqlite::Connection>, key: &str, at: Timestamp) {
    if let Some(c) = store {
        let _ = crate::store::set_meta(c, key, &at.as_millisecond().to_string());
    }
}

/// Persist the day's request budget (UTC date + count) so a restart can't reset
/// it and let repeated restarts exceed the daily cap.
fn ocb_save_budget(store: Option<&rusqlite::Connection>, day: Date, used: u64) {
    if let Some(c) = store {
        let _ = crate::store::set_meta(c, OCB_META_DAY, &day.to_string());
        let _ = crate::store::set_meta(c, OCB_META_USED, &used.to_string());
    }
}

/// Build the WRC keep-set for the league-scoped DB replace, and prune superseded
/// placeholders from `fresh` in place.
///
/// WRC's feed is fully enumerated each poll, but only the *active* rally is
/// expanded into per-stage rows; every other rally is a date-only placeholder. A
/// naive "keep just this poll's WRC ids" drops a *finished* rally's stages (no
/// longer re-fetched) and lets its placeholder reappear beside any it still has.
/// So: gather the rallies that have stage rows (this poll's `fresh` plus the
/// previously-cached `prev_wrc_stages`), drop from `fresh` any placeholder for
/// such a rally (the detailed rows stand in for the generic line), and keep both
/// this poll's WRC rows and the carried-forward stages. A stage carries a
/// non-empty `session_id`; a placeholder an empty one (both now DB-persisted).
fn reconcile_wrc(
    fresh: &mut Vec<NormalizedMatch>,
    prev_wrc_stages: &[NormalizedMatch],
) -> Vec<i64> {
    let expanded: std::collections::HashSet<String> = fresh
        .iter()
        .chain(prev_wrc_stages.iter())
        .filter_map(|m| m.motor_result_ref.as_ref())
        .filter(|r| !r.session_id.is_empty())
        .map(|r| r.event_id.clone())
        .collect();
    fresh.retain(|m| {
        m.league != "WRC"
            || m.motor_result_ref
                .as_ref()
                .is_none_or(|r| !r.session_id.is_empty() || !expanded.contains(&r.event_id))
    });
    let mut keep: Vec<i64> = fresh
        .iter()
        .filter(|m| m.league == "WRC")
        .map(|m| m.id)
        .collect();
    keep.extend(prev_wrc_stages.iter().map(|m| m.id));
    keep
}

/// Drop PandaScore matches that the current `[tiers]`/`[tier_allow]`/`[tier_deny]`
/// config no longer admits, by re-running the full tier decision over each row's
/// persisted slugs. So narrowing tiers, adding a denylist entry, or removing an
/// allowlist entry all take effect on already-stored rows at read time.
/// Non-PandaScore sports (traditional + TFT) are never tier-filtered. Only the
/// in-memory snapshot is filtered — the DB is left intact, so re-widening the
/// config reshows rows on the next load with no re-fetch.
fn retain_configured_tiers(matches: &mut Vec<NormalizedMatch>, cfg: &Config) {
    matches.retain(|m| {
        if !m.sport.pandascore() {
            return true;
        }
        let input = TierInput {
            league_slug: m.league_slug.as_deref(),
            series_slug: m.series_slug.as_deref(),
            tournament_slug: m.tournament_slug.as_deref(),
            tier: Some(m.tier.as_str()),
        };
        is_tier_one(m.sport, &input, &cfg.tier_policy(m.sport))
    });
}

/// Re-attach the broadcasts and the MLB series ref, which the DB does not hold,
/// to `rows` just reloaded from it. Each comes from the poll in `fresh`, or
/// from the `previous` snapshot where the poll has none: a failed feed, or a
/// match the poll no longer covers, is not in `fresh` at all. Keyed by sport as
/// well, because source ids can repeat across sports.
fn restore_extras(
    rows: &mut [NormalizedMatch],
    fresh: &[NormalizedMatch],
    previous: &[NormalizedMatch],
) {
    let mut streams: HashMap<(Sport, i64), &[StreamView]> = HashMap::new();
    let mut series: HashMap<(Sport, i64), crate::types::MlbSeriesRef> = HashMap::new();
    // `fresh` goes last so that it wins.
    for m in previous.iter().chain(fresh) {
        if !m.streams.is_empty() {
            streams.insert((m.sport, m.id), &m.streams);
        }
        if let Some(s) = m.mlb_series {
            series.insert((m.sport, m.id), s);
        }
    }
    for m in rows {
        if let Some(s) = streams.get(&(m.sport, m.id)) {
            m.streams = s.to_vec();
        }
        m.mlb_series = series.get(&(m.sport, m.id)).copied();
    }
}

/// Persist freshly polled matches (if a store is present) and refresh the
/// in-memory snapshot. Synchronous — no `.await` while touching the DB.
// A flat procedure: long because it has many steps, not because it nests.
// A reviewer is the right check on that, not a line count.
#[allow(clippy::too_many_lines)]
fn apply_poll(
    results: Vec<(Sport, FetchResult)>,
    tft: TftPoll,
    store: Option<&mut rusqlite::Connection>,
    cutoff_ms: i64,
    cycle_start: Timestamp,
) {
    let now = Timestamp::now();
    let TftPoll {
        rows: mut fresh,
        tournaments,
    } = tft;
    let mut errored: Vec<Sport> = Vec::new();
    let mut any_ok = !fresh.is_empty();

    for (sport, res) in results {
        match res {
            Ok(mut v) => {
                any_ok = true;
                fresh.append(&mut v);
            }
            Err(e) => {
                errored.push(sport);
                leptos::logging::log!("poll failed for {}: {e}", sport.slug());
            }
        }
    }
    let any_err = !errored.is_empty();

    if let Some(conn) = store {
        // Upsert successes; matches for an errored sport stay in the DB (we only
        // prune by age), so the reload below preserves them. WRC is the exception:
        // its season feed is complete every poll, so it's league-scoped replaced —
        // a rally placeholder superseded by its stages is dropped rather than
        // retained. `reconcile_wrc` builds the keep-set so a *finished* rally's
        // already-fetched stages (this poll only re-fetches the active rally) are
        // carried forward instead of pruned. Empty keep = no WRC this poll (skipped
        // in the store), so a failed fetch never clears the league.
        if any_ok {
            let prev_wrc_stages: Vec<NormalizedMatch> = {
                let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
                snap.matches
                    .iter()
                    .filter(|m| {
                        m.league == "WRC"
                            && m.motor_result_ref
                                .as_ref()
                                .is_some_and(|r| !r.session_id.is_empty())
                    })
                    .cloned()
                    .collect()
            };
            let wrc_keep = reconcile_wrc(&mut fresh, &prev_wrc_stages);
            // TFT also replaces each tournament's complete session set, with
            // identity and reminder reconciliation in the same transaction.
            if let Err(e) = crate::store::upsert_poll(
                conn,
                &fresh,
                now.as_millisecond(),
                cutoff_ms,
                &[("WRC", wrc_keep)],
                &tournaments,
            ) {
                leptos::logging::log!("cache db write failed: {e}");
            }
        }
        match crate::store::load_all(conn) {
            Ok(mut all) => {
                all.sort_by(by_schedule_order);
                // Re-filter against the current tier config (catches rows stored
                // under a wider prior config, and new allow/deny entries).
                retain_configured_tiers(&mut all, config());
                restore_extras(
                    &mut all,
                    &fresh,
                    &SNAPSHOT
                        .read()
                        .unwrap_or_else(PoisonError::into_inner)
                        .matches,
                );
                let mut snap = SNAPSHOT.write().unwrap_or_else(PoisonError::into_inner);
                // The reload carries this cycle's fetch; anything the live fast lane
                // fetched since the cycle began is newer, so put it back on top.
                crate::live::apply_live(
                    &mut all,
                    &LIVE.read().unwrap_or_else(PoisonError::into_inner),
                    cycle_start,
                );
                let n = all.len();
                snap.matches = all;
                snap.tft_starts.clear();
                snap.using_fixture = false;
                snap.stale = any_err;
                if any_ok {
                    snap.fetched_at = now;
                }
                leptos::logging::log!("poll complete: {n} matches in cache (stale={any_err})");
            }
            Err(e) => {
                leptos::logging::log!("cache db read failed: {e}");
                merge_in_memory(
                    fresh,
                    &errored,
                    any_ok,
                    any_err,
                    now,
                    cutoff_ms,
                    cycle_start,
                );
            }
        }
    } else {
        merge_in_memory(
            fresh,
            &errored,
            any_ok,
            any_err,
            now,
            cutoff_ms,
            cycle_start,
        );
    }
}

/// Memory-only update path (no DB): replace successful games' matches and keep
/// the previous snapshot's matches for failed feeds and absent TFT tournaments.
fn merge_matches(
    prev: &[NormalizedMatch],
    mut fresh: Vec<NormalizedMatch>,
    errored: &[Sport],
    cutoff_ms: i64,
    now: Timestamp,
    tft_starts: &mut HashMap<i64, Timestamp>,
) -> Vec<NormalizedMatch> {
    // TFT's independent poller can leave it absent even in a successful cycle.
    // Only a tournament with new rows supplies a replacement session set.
    tft_starts.extend(
        prev.iter()
            .filter(|m| m.sport == Sport::Tft && crate::tft::is_stage_id(m.id) && !m.date_only)
            .map(|m| (m.id, m.begin_at)),
    );
    let mut tft_urls = std::collections::HashSet::new();
    for m in fresh.iter_mut().filter(|m| m.sport == Sport::Tft) {
        tft_urls.insert(m.league_url.clone());
        if crate::tft::is_stage_id(m.id) {
            if !m.date_only {
                tft_starts.insert(m.id, m.begin_at);
            } else if let Some(&start) = tft_starts.get(&m.id)
                && start.as_millisecond() >= cutoff_ms
            {
                m.begin_at = start;
                m.date_only = false;
                m.status = crate::tft::status_at(start, now);
            }
        }
    }
    tft_starts.retain(|_, start| start.as_millisecond() >= cutoff_ms);
    fresh.extend(
        prev.iter()
            .filter(|m| m.sport == Sport::Tft && !tft_urls.contains(&m.league_url))
            .cloned(),
    );
    // A sport can be errored more than once (one entry per league), and a
    // sibling league of the same sport may have fetched: keep a previous row only
    // if fresh doesn't already hold it, and never twice.
    let mut seen: std::collections::HashSet<(Sport, i64)> =
        fresh.iter().map(|m| (m.sport, m.id)).collect();
    for &sport in errored {
        for m in prev.iter().filter(|m| m.sport == sport) {
            if seen.insert((m.sport, m.id)) {
                fresh.push(m.clone());
            }
        }
    }
    // Mirror the DB prune so memory-only mode doesn't accumulate stale matches.
    fresh.retain(|m| m.begin_at.as_millisecond() >= cutoff_ms);
    fresh.sort_by(by_schedule_order);
    fresh
}

fn merge_in_memory(
    matches: Vec<NormalizedMatch>,
    errored: &[Sport],
    any_ok: bool,
    any_err: bool,
    now: Timestamp,
    cutoff_ms: i64,
    cycle_start: Timestamp,
) {
    let mut snap = SNAPSHOT.write().unwrap_or_else(PoisonError::into_inner);
    let Snapshot {
        matches: previous,
        tft_starts,
        ..
    } = &mut *snap;
    let mut merged = merge_matches(previous, matches, errored, cutoff_ms, now, tft_starts);
    // As in `apply_poll`: the live fast lane's updates since this cycle began
    // are newer than the fetch being merged.
    crate::live::apply_live(
        &mut merged,
        &LIVE.read().unwrap_or_else(PoisonError::into_inner),
        cycle_start,
    );
    snap.matches = merged;
    snap.using_fixture = false;
    snap.stale = any_err;
    if any_ok {
        snap.fetched_at = now;
    }
}

// ----- Past-day refresh + backfill -----------------------------------------

/// Upsert a batch of past matches, prune by cutoff, and reload the snapshot —
/// the success tail of `apply_poll` for the single-purpose past fetches. Does
/// not touch `fetched_at`/`stale` (those track the live current/future poll).
fn apply_past(
    matches: Vec<NormalizedMatch>,
    store: Option<&mut rusqlite::Connection>,
    cutoff_ms: i64,
) {
    if matches.is_empty() {
        return;
    }
    // Persist (best effort), then merge the small batch into the in-memory
    // snapshot in place — no full table reload (the snapshot is already in sync
    // from the main poll's load_all this same cycle).
    if let Some(conn) = store {
        let now = Timestamp::now();
        if let Err(e) =
            crate::store::upsert_and_prune(conn, &matches, now.as_millisecond(), cutoff_ms, &[])
        {
            leptos::logging::log!("past write failed: {e}");
            return;
        }
    }
    let replaced: std::collections::HashSet<(i64, Sport)> =
        matches.iter().map(|m| (m.id, m.sport)).collect();
    let mut snap = SNAPSHOT.write().unwrap_or_else(PoisonError::into_inner);
    snap.matches.retain(|m| {
        !replaced.contains(&(m.id, m.sport)) && m.begin_at.as_millisecond() >= cutoff_ms
    });
    snap.matches.extend(
        matches
            .into_iter()
            .filter(|m| m.begin_at.as_millisecond() >= cutoff_ms),
    );
    snap.matches.sort_by(by_schedule_order);
}

/// How often to re-fetch a past day's scores, by age in whole days vs today
/// (UTC). Today (0) gets a short interval: the main poll can miss a match that
/// finished and dropped out of /upcoming (the free tier's /running and top-of
/// /past feeds don't reliably surface it), so the date-range re-fetch closes the
/// gap the same day instead of waiting for the next. `None` = never: matches over
/// a week old are locked (scores no longer change, frees budget for backfill).
fn refresh_interval(age_days: i64) -> Option<SignedDuration> {
    match age_days {
        0 => Some(SignedDuration::from_mins(30)),
        1 => Some(SignedDuration::from_hours(6)),
        2 => Some(SignedDuration::from_hours(12)),
        3 => Some(SignedDuration::from_hours(24)),
        4..=7 => Some(SignedDuration::from_hours(48)),
        _ => None,
    }
}

/// Enough API budget left for low-priority past work? Unknown (`None`) ⇒ yes
/// (the main poll just succeeded, so headroom exists).
fn headroom_ok(remaining: Option<u64>, floor: u64) -> bool {
    remaining.is_none_or(|r| r >= floor)
}

/// UTC calendar-day bounds: `[00:00, next 00:00)`.
fn utc_day_bounds(day: Date) -> (Timestamp, Timestamp) {
    let start = TimeZone::UTC
        .to_timestamp(day.to_datetime(Time::midnight()))
        .expect("a recent UTC midnight is in range");
    (start, start + SignedDuration::from_hours(24))
}

fn refresh_key(sport: Sport, day: Date) -> String {
    format!("past_refresh:{}:{day}", sport.slug())
}

/// The single most-overdue past `(sport, day)` bucket due for a score refresh,
/// or `None`. Only buckets that actually have matches in the snapshot and that
/// [`refresh_interval`] still tracks (today through a week old) are considered.
fn next_due_refresh_bucket(conn: &rusqlite::Connection, now: Timestamp) -> Option<(Sport, Date)> {
    let today = utc_date(now);
    let buckets: Vec<(Sport, Date)> = {
        let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
        let mut set = std::collections::HashSet::new();
        for m in &snap.matches {
            // Past-refresh re-fetches a day from PandaScore, so only CS2/LoL
            // qualify; every other sport (traditional feeds, and TFT via
            // CompeteTFT) comes from its own source and has no PandaScore endpoint
            // — routing one here would panic in `game_path`.
            if !m.sport.pandascore() {
                continue;
            }
            let day = utc_date(m.begin_at);
            if refresh_interval(i64::from((today - day).get_days())).is_some() {
                set.insert((m.sport, day));
            }
        }
        set.into_iter().collect()
    };
    let mut best: Option<(Sport, Date, i64)> = None;
    for (sport, day) in buckets {
        let Some(interval) = refresh_interval(i64::from((today - day).get_days())) else {
            continue;
        };
        let overdue = match crate::store::get_meta(conn, &refresh_key(sport, day))
            .and_then(|s| s.parse::<i64>().ok())
        {
            None => i64::MAX, // never refreshed → top priority
            Some(t) => {
                (now.as_millisecond() - t) - i64::try_from(interval.as_millis()).unwrap_or(i64::MAX)
            }
        };
        if overdue >= 0 && best.as_ref().is_none_or(|b| overdue > b.2) {
            best = Some((sport, day, overdue));
        }
    }
    best.map(|(g, d, _)| (g, d))
}

struct Candidate {
    key: String,
    sport: Sport,
    league: String,
    year: i32,
}

/// Distinct events in the snapshot that still need a Liquipedia lookup (unseen,
/// or a stale "not found"). Pure read of SNAPSHOT + `EVENT_LINKS`.
fn collect_resolution_candidates() -> Vec<Candidate> {
    let now = Timestamp::now();
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    let links = EVENT_LINKS.read().unwrap_or_else(PoisonError::into_inner);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for m in &snap.matches {
        // Only resolve sports with a Liquipedia wiki. Skips traditional sports
        // (not on Liquipedia) and TFT (its rows already carry their exact page).
        if !crate::liquipedia::resolvable(m.sport) {
            continue;
        }
        let year = i32::from(utc_date(m.begin_at).year());
        let key = event_key(m.sport, &m.league, year);
        if !seen.insert(key.clone()) {
            continue;
        }
        let needs = match links.get(&key) {
            None => true,
            Some(e) => {
                e.url.is_none()
                    && (now - e.checked_at) > SignedDuration::from_hours(NEG_TTL_DAYS * 24)
            }
        };
        if needs {
            out.push(Candidate {
                key,
                sport: m.sport,
                league: m.league.clone(),
                year,
            });
        }
    }
    out
}

/// Persist resolved links to the in-memory cache and (if present) SQLite.
fn apply_resolutions(
    results: &[(String, Option<String>)],
    store: Option<&mut rusqlite::Connection>,
    now: Timestamp,
) {
    if results.is_empty() {
        return;
    }
    {
        let mut links = EVENT_LINKS.write().unwrap_or_else(PoisonError::into_inner);
        for (key, url) in results {
            links.insert(
                key.clone(),
                EventLink {
                    url: url.clone(),
                    checked_at: now,
                },
            );
        }
    }
    if let Some(conn) = store {
        for (key, url) in results {
            if let Err(e) =
                crate::store::set_event_link(conn, key, url.as_deref(), now.as_millisecond())
            {
                leptos::logging::log!("event_link persist failed: {e}");
            }
        }
    }
    let found = results.iter().filter(|(_, u)| u.is_some()).count();
    leptos::logging::log!("resolved {found}/{} event link(s)", results.len());
}

// ----- View building -------------------------------------------------------

/// The first instant of `date` in `tz`. Usually local midnight, but where a DST
/// jump skips midnight (clocks go from 24:00 straight to 01:00 in Chile, Egypt,
/// Cuba) the day starts at the jump — `start_of_day` handles that.
fn local_day_start(tz: &TimeZone, date: Date) -> Timestamp {
    date.to_zoned_datetime(tz.clone())
        .and_then(|z| z.start_of_day())
        .map_or_else(
            // Only dates at the very ends of jiff's range (years ±9999) fail,
            // and a URL can ask for one; clamp rather than panic.
            |_| {
                if date.year() < 0 {
                    Timestamp::MIN
                } else {
                    Timestamp::MAX
                }
            },
            |z| z.timestamp(),
        )
}

fn time_label(local: Time, hour24: bool) -> String {
    if hour24 {
        return format!("{:02}:{:02}", local.hour(), local.minute());
    }
    let h24 = local.hour();
    let (h12, ampm) = match h24 {
        0 => (12, "AM"),
        1..=11 => (h24, "AM"),
        12 => (12, "PM"),
        _ => (h24 - 12, "PM"),
    };
    let min = local.minute();
    // Left-pad single-hour times with a figure space (U+2007 — a digit-width space
    // that HTML won't collapse) so e.g. " 4:10 PM" lines up under "12:00 PM".
    if h12 < 10 {
        format!("\u{2007}{h12}:{min:02} {ampm}")
    } else {
        format!("{h12}:{min:02} {ampm}")
    }
}

// Weekday/month names looked up directly rather than via `strftime`.
// `day_label` is the hottest allocator on a schedule render — `to_view` calls it
// once per row for `date_label` — so it keeps to a table lookup and one
// `format!`; the output is byte-identical to `%A`/`%a`/`%B`/`%b` formatting.
const WEEKDAYS_FULL: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];
const WEEKDAYS_SHORT: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `local`'s weekday (Monday = 0) and month (January = 0), for indexing the
/// name tables above.
fn name_indices(local: Date) -> (usize, usize) {
    let wd = local.weekday().to_monday_zero_offset().unsigned_abs();
    let mo = local.month().unsigned_abs() - 1;
    (usize::from(wd), usize::from(mo))
}

fn day_label(local: Date) -> String {
    let (wd, mo) = name_indices(local);
    format!("{}, {} {}", WEEKDAYS_FULL[wd], MONTHS_FULL[mo], local.day())
}

/// Compact day label, e.g. "Mon, Jun 23" — used by the series rows, where the
/// date sits inline with the time rather than as a day heading.
fn short_day_label(local: Date) -> String {
    let (wd, mo) = name_indices(local);
    format!(
        "{}, {} {}",
        WEEKDAYS_SHORT[wd],
        MONTHS_SHORT[mo],
        local.day()
    )
}

fn is_ocb_date_only_round(m: &NormalizedMatch) -> bool {
    m.sport == Sport::Motorsport
        && m.date_only
        && matches!(m.league.as_str(), "WRC" | "WEC" | "MotoGP")
}

/// Resolve the effective view status, applying the "started but not marked
/// finished" live heuristic (the free tier has no real-time feed).
pub(crate) fn effective_status(m: &NormalizedMatch, now: Timestamp) -> MatchStatus {
    if is_ocb_date_only_round(m) {
        return crate::ocblacktop::date_only_status(m, now);
    }
    match m.status {
        MatchStatus::Upcoming | MatchStatus::Live if let Some(end) = motor_live_end(m) => {
            if now >= end {
                MatchStatus::Finished
            } else if m.status == MatchStatus::Live || now >= m.begin_at {
                MatchStatus::Live
            } else {
                MatchStatus::Upcoming
            }
        }
        MatchStatus::Upcoming if m.date_only => crate::feed::date_only_status(m.begin_at, now),
        // Started but never marked finished. The free tier has no realtime feed,
        // so treat it as live only within the grace window; past that, assume it
        // ended rather than leaving a permanent fake "LIVE" — the real result is
        // backfilled by the past-day refresh.
        MatchStatus::Upcoming if m.begin_at <= now => {
            if now < m.begin_at + LIVE_GRACE {
                MatchStatus::Live
            } else {
                MatchStatus::Finished
            }
        }
        other => other,
    }
}

fn motor_live_end(m: &NormalizedMatch) -> Option<Timestamp> {
    if m.sport == Sport::Motorsport && !m.date_only {
        m.motor_live_until.or_else(|| {
            if m.league == "F1" {
                // A missing Jolpica time was anchored at UTC midnight. An
                // explicitly timed midnight start now has a saved cutoff.
                (TimeZone::UTC.to_datetime(m.begin_at).time() != Time::midnight())
                    .then(|| crate::f1::estimated_end(m))
            } else {
                crate::ocblacktop::estimated_end(m)
            }
        })
    } else {
        None
    }
}

pub(crate) fn f1_saved_timetable(season: i32) -> crate::openf1::Timetable {
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    crate::openf1::Timetable::from_matches(&snap.matches, season)
}

#[doc(hidden)]
#[must_use]
pub fn to_view(m: &NormalizedMatch, tz: &TimeZone, now: Timestamp, hour24: bool) -> MatchView {
    let local = tz.to_datetime(m.begin_at);
    let status = effective_status(m, now);

    // PandaScore returns placeholder 0-0 results on unplayed matches, and a match
    // we only *assume* is over (started, never marked finished) may still hold
    // that placeholder — so for esports map counts and assumed-over rows, trust a
    // score only once it's nonzero (a real Bo-X final always has a winner > 0, and
    // a live map count is real only past 0-0). A traditional sport the *source*
    // itself marked live or finished reports its real score, 0-0 included — a
    // scoreless first period, a soccer draw — so trust it rather than blanking it.
    let nonzero = matches!((m.team_a.score, m.team_b.score), (Some(a), Some(b)) if a > 0 || b > 0);
    let source_scored =
        matches!(m.status, MatchStatus::Finished | MatchStatus::Live) && m.sport.traditional();
    let trust_scores =
        matches!(status, MatchStatus::Finished | MatchStatus::Live) && (nonzero || source_scored);
    let mut team_a = TeamView {
        label: m.team_a.label.clone(),
        name: m.team_a.name.clone(),
        score: trust_scores.then_some(m.team_a.score).flatten(),
        winner: false,
        logo: m.team_a_logo.clone(),
        abbrev: m.team_a.abbrev.clone(),
    };
    let mut team_b = TeamView {
        label: m.team_b.label.clone(),
        name: m.team_b.name.clone(),
        score: trust_scores.then_some(m.team_b.score).flatten(),
        winner: false,
        logo: m.team_b_logo.clone(),
        abbrev: m.team_b.abbrev.clone(),
    };
    // Only a finished match has a winner; a leader mid-match isn't one yet.
    if status == MatchStatus::Finished
        && let (Some(a), Some(b)) = (team_a.score, team_b.score)
    {
        team_a.winner = a > b;
        team_b.winner = b > a;
    }

    // When the venue's timezone is known (MLB/F1), the same instant in that zone,
    // labelled with its date and abbreviation (e.g. "Wed, Jun 24 · 6:00 PM EDT") —
    // the local date+time at the venue. The date is included because the venue can
    // sit on a different calendar day than the viewer, which showing only the time
    // would silently hide. Empty otherwise (esports has no venue tz), and for a
    // date-only row, which has no real start to convert.
    let venue_label = if m.date_only {
        String::new()
    } else {
        m.venue_tz
            .as_deref()
            .and_then(crate::feed::zone)
            .map_or_default(|vtz| {
                let vlocal = m.begin_at.to_zoned_datetime(vtz);
                format!(
                    "{} · {} {}",
                    vlocal.strftime("%a, %b %-d"),
                    time_label(vlocal.time(), hour24),
                    vlocal.strftime("%Z")
                )
            })
    };

    MatchView {
        id: m.id,
        sport: m.sport,
        league: m.league.clone(),
        series_name: m.series_name.clone(),
        status,
        // A date-only row's noon anchor would read as an announced start, so its
        // time cell stays blank; the day heading still carries the date.
        clock_label: if m.date_only {
            String::new()
        } else {
            time_label(local.time(), hour24)
        },
        date_label: day_label(local.date()),
        venue_label,
        venue_name: m.venue_name.clone(),
        venue_location: m.venue_location.clone(),
        best_of: m.best_of.map_or_default(|n| format!("Bo{n}")),
        team_a,
        team_b,
        league_url: m.league_url.clone().unwrap_or_default(),
        begin_at_ms: m.begin_at.as_millisecond(),
        row_href: None,
        live_detail: if status == MatchStatus::Live {
            m.live_detail.clone()
        } else {
            String::new()
        },
    }
}

/// The event link shown in the UI: a resolved exact Liquipedia page when one is
/// cached, else the generic fallback (official site or Liquipedia search).
fn resolved_event_url(
    sport: Sport,
    league: &str,
    begin_at: Timestamp,
    official: Option<&str>,
) -> String {
    let key = event_key(sport, league, i32::from(utc_date(begin_at).year()));
    if let Some(EventLink { url: Some(u), .. }) = EVENT_LINKS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return u.clone();
    }
    event_link(sport, league, official)
}

/// Generic fallback link: the official site when the API provides one, else —
/// for esports — a sport-specific Liquipedia search, or for a traditional sport
/// its league's official site ([`traditional_event_url`]). Empty if none fits.
fn event_link(sport: Sport, league: &str, official: Option<&str>) -> String {
    if let Some(url) = official.filter(|u| !u.trim().is_empty()) {
        return url.to_string();
    }
    match sport {
        // Esports: a Liquipedia search for the event.
        Sport::Cs2 | Sport::Lol => {
            let wiki = if sport == Sport::Lol {
                "leagueoflegends"
            } else {
                "counterstrike"
            };
            format!(
                "https://liquipedia.net/{wiki}/index.php?search={}",
                pct_encode(league)
            )
        }
        // Traditional sports: the official league site — Liquipedia is esports-only.
        _ => traditional_event_url(sport, league),
    }
}

/// The official site for a traditional sport's competition (empty if we have no
/// good page for it). Shown as the event page's external link instead of a
/// Liquipedia search.
fn traditional_event_url(sport: Sport, league: &str) -> String {
    match sport {
        Sport::Mlb => "https://www.mlb.com/scores",
        Sport::Nhl if league == crate::espn::PWHL.name => "https://www.thepwhl.com/en/schedule",
        Sport::Nhl => "https://www.nhl.com/scores",
        Sport::Nba => "https://www.nba.com/games",
        Sport::Nfl => "https://www.nfl.com/scores",
        // The series' official site, by league (F1 / WRC / WEC / MotoGP).
        Sport::Motorsport => match league {
            "WRC" => "https://www.wrc.com/",
            "WEC" => "https://www.fiawec.com/",
            "MotoGP" => "https://www.motogp.com/",
            _ => "https://www.formula1.com/en/racing.html",
        },
        Sport::Soccer => match league {
            "Premier League" => "https://www.premierleague.com/fixtures",
            "World Cup" => "https://www.fifa.com/en/tournaments/mens/worldcup/canadamexicousa2026",
            _ => "",
        },
        // Esports (incl. TFT) have no traditional official site; TFT rows carry
        // their exact CompeteTFT page as `league_url`, used before this fallback.
        Sport::Cs2 | Sport::Lol | Sport::Tft => "",
    }
    .to_string()
}

/// Minimal percent-encoding for a URL query value.
fn pct_encode(s: &str) -> String {
    // Formats into `out` rather than allocating a String per escaped byte.
    // The result is discarded because `fmt::Write` for `String` cannot fail.
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// ESPN gamecast URL slug for the leagues we pull from ESPN. `None` for sports
/// we don't fetch from ESPN (so they fall through to the event-page fallback).
/// The PWHL comes from ESPN but has no game pages there, so it falls through too.
fn espn_slug(sport: Sport) -> Option<&'static str> {
    match sport {
        Sport::Nba => Some("nba"),
        Sport::Nfl => Some("nfl"),
        _ => None,
    }
}

/// Human host label for a fallback event/series URL — the anchor text's source
/// name. `None` for an empty or unrecognized host, so the page shows no link
/// rather than an anchor with no sensible label.
fn source_label(url: &str) -> Option<&'static str> {
    if url.is_empty() {
        return None;
    }
    Some(if url.contains("liquipedia.net") {
        "Liquipedia"
    } else if url.contains("formula1.com") {
        "Formula 1"
    } else if url.contains("wrc.com") {
        "WRC"
    } else if url.contains("fiawec.com") {
        "WEC"
    } else if url.contains("motogp.com") {
        "MotoGP"
    } else if url.contains("mlb.com") {
        "MLB"
    } else if url.contains("thepwhl.com") {
        "PWHL"
    } else if url.contains("nhl.com") {
        "NHL"
    } else if url.contains("nba.com") {
        "NBA"
    } else if url.contains("nfl.com") {
        "NFL"
    } else if url.contains("premierleague.com") {
        "Premier League"
    } else if url.contains("fifa.com") {
        "FIFA"
    } else if url.contains("wikipedia.org") {
        "Wikipedia"
    } else {
        return None;
    })
}

/// The best external "view this game" link for a match: a precise per-game page
/// (ESPN gamecast, MLB Gameday, NHL Gamecenter) built from the match id when we
/// have one, else the event/series page from [`resolved_event_url`]. `None` when
/// no labelled link fits. Non-positive IDs never build a per-game URL.
pub(crate) fn match_source_link(
    sport: Sport,
    id: i64,
    league: &str,
    begin_at_ms: i64,
    official: Option<&str>,
) -> Option<SourceLink> {
    if id > 0 {
        if let Some(slug) = espn_slug(sport) {
            return Some(SourceLink {
                url: format!("https://www.espn.com/{slug}/game/_/gameId/{id}"),
                label: "ESPN".to_string(),
            });
        }
        if sport == Sport::Mlb {
            return Some(SourceLink {
                url: format!("https://www.mlb.com/gameday/{id}"),
                label: "MLB".to_string(),
            });
        }
        // PWHL rows are `Sport::Nhl` too, but their ids are ESPN's and the league
        // has no per-game page we can build, so they fall through to its schedule.
        if sport == Sport::Nhl && league != crate::espn::PWHL.name {
            return Some(SourceLink {
                url: format!("https://www.nhl.com/gamecenter/{id}"),
                label: "NHL".to_string(),
            });
        }
    }
    let begin_at = Timestamp::from_millisecond(begin_at_ms).unwrap_or_else(|_| Timestamp::now());
    let url = resolved_event_url(sport, league, begin_at, official);
    let label = source_label(&url)?;
    Some(SourceLink {
        url,
        label: label.to_string(),
    })
}

use crate::types::CHAIN_GAP_MS;

/// A day group's label, spanning its first→last local date. A single calendar day
/// collapses to the plain label ("Friday, July 3"); a group that crosses midnight
/// reads as a span ("Friday–Saturday, July 3–4", or across a month change
/// "Friday, June 30 – Saturday, July 1").
fn day_span_label(first: Date, last: Date) -> String {
    if first == last {
        return day_label(first);
    }
    let wd = |d: Date| WEEKDAYS_FULL[name_indices(d).0];
    let mo = |d: Date| MONTHS_FULL[name_indices(d).1];
    if first.month() == last.month() {
        format!(
            "{}–{}, {} {}–{}",
            wd(first),
            wd(last),
            mo(first),
            first.day(),
            last.day()
        )
    } else {
        format!(
            "{}, {} {} – {}, {} {}",
            wd(first),
            mo(first),
            first.day(),
            wd(last),
            mo(last),
            last.day()
        )
    }
}

/// Where a sport's events sit within a day: CS2, LoL, the traditional sports,
/// then TFT. Also the sport step of [`by_schedule_order`], so a flat list breaks
/// a same-start tie across sports the way the day groups are laid out.
fn sport_rank(sport: Sport) -> u8 {
    match sport {
        Sport::Cs2 => 0,
        Sport::Lol => 1,
        Sport::Mlb => 2,
        Sport::Nhl => 3,
        Sport::Nba => 4,
        Sport::Nfl => 5,
        Sport::Soccer => 6,
        Sport::Motorsport => 7,
        // TFT is esports; it only co-occurs with CS2/LoL (the esports/
        // traditional split keeps the two modes apart), so it sorts after
        // them here without disturbing the traditional order.
        Sport::Tft => 8,
    }
}

/// A match row, keyed for [`by_schedule_order`].
trait ScheduleRow {
    /// Start (unix ms), sport rank, league, edition, id.
    fn schedule_key(&self) -> (i64, u8, &str, &str, i64);
}

impl ScheduleRow for NormalizedMatch {
    fn schedule_key(&self) -> (i64, u8, &str, &str, i64) {
        (
            self.begin_at.as_millisecond(),
            sport_rank(self.sport),
            &self.league,
            &self.series_name,
            self.id,
        )
    }
}

impl ScheduleRow for MatchView {
    fn schedule_key(&self) -> (i64, u8, &str, &str, i64) {
        (
            self.begin_at_ms,
            sport_rank(self.sport),
            &self.league,
            &self.series_name,
            self.id,
        )
    }
}

/// The one order for every list of matches sorted by start time: start, then
/// sport, league, edition and id. Start alone leaves ties (three regional finals
/// all opening at 05:00) in whatever order the rows arrived, and that order isn't
/// stable: PandaScore's fetch comes out of a `HashMap`, and the TFT/WRC day
/// collapse regroups rows through one on every request. `(id, sport)` is unique,
/// so no two rows tie on this key.
fn by_schedule_order<T: ScheduleRow>(a: &T, b: &T) -> std::cmp::Ordering {
    a.schedule_key().cmp(&b.schedule_key())
}

/// Group views into per-day buckets, and within each day into per-league groups
/// (leagues ordered by their earliest match). A league group's `bo` is set only
/// when every match in it shares the same best-of. When `chain` is set, a run of
/// matches that crosses local midnight without a [`CHAIN_GAP_MS`] break stays in
/// one group (a late-night slate reads as one night); otherwise a new group
/// starts on every calendar-date change.
fn group_by(mut views: Vec<MatchView>, tz: &TimeZone, chain: bool) -> Vec<DayGroup> {
    // Groups open in the order their first row is met, so sort here rather than
    // trust the caller: with a start-only sort, events that start together would
    // be laid out in the order their rows happened to arrive.
    views.sort_by(by_schedule_order);
    let mut days: Vec<DayGroup> = Vec::new();
    let mut prev: Option<(i64, Date)> = None; // start (unix ms) and local date of the last view
    for v in views {
        let begin = Timestamp::from_millisecond(v.begin_at_ms).unwrap_or_else(|_| Timestamp::now());
        let date = tz.to_datetime(begin).date();
        // Calendar-day grouping breaks on every date change; chain grouping breaks
        // only on a real gap between consecutive matches (so a run that crosses
        // midnight stays together, and a genuine >=8h break within a day — like the
        // next evening's slate — starts a new group even on the same calendar date).
        let start_new = match &prev {
            Some((pms, pdate)) => {
                if chain {
                    v.begin_at_ms - pms >= CHAIN_GAP_MS
                } else {
                    *pdate != date
                }
            }
            None => true,
        };
        let vms = v.begin_at_ms;
        if start_new {
            days.push(DayGroup {
                day_key: date.to_string(),
                last_day_key: None,
                day_label: String::new(),
                leagues: Vec::new(),
            });
        }
        let day = days.last_mut().unwrap();
        // Group by edition (sport + league + series), so two editions of the same
        // circuit form distinct groups with their own header and event link. The
        // sport belongs in the key because two games can run an edition under one
        // name — CS2 and LoL both play an "Esports World Cup 2026" — and without
        // it their schedules merge under a single header pointing at one game's
        // event page. Every group is seeded with a match, so `first()` is `Some`.
        match day.leagues.iter_mut().find(|l| {
            l.league == v.league
                && l.series_name == v.series_name
                && l.matches.first().is_some_and(|m| m.sport == v.sport)
        }) {
            Some(lg) => lg.matches.push(v),
            None => day.leagues.push(LeagueGroup {
                league: v.league.clone(),
                series_name: v.series_name.clone(),
                event_url: String::new(),
                bo: None,
                matches: vec![v],
            }),
        }
        prev = Some((vms, date));
    }
    for day in &mut days {
        // Label spans the group's first→last match; a single calendar day collapses
        // to the plain label, so the non-chained grouping is byte-for-byte unchanged.
        let (mut lo, mut hi) = (i64::MAX, i64::MIN);
        for lg in &day.leagues {
            for m in &lg.matches {
                lo = lo.min(m.begin_at_ms);
                hi = hi.max(m.begin_at_ms);
            }
        }
        if lo <= hi {
            let local_date = |ms: i64| {
                let ts = Timestamp::from_millisecond(ms).unwrap_or_else(|_| Timestamp::now());
                tz.to_datetime(ts).date()
            };
            let first = local_date(lo);
            let last = local_date(hi);
            day.day_label = day_span_label(first, last);
            day.last_day_key = (first != last).then(|| last.to_string());
        }
        for lg in &mut day.leagues {
            let first = lg.matches.first().map_or_default(|m| m.best_of.clone());
            let uniform = !first.is_empty() && lg.matches.iter().all(|m| m.best_of == first);
            lg.bo = uniform.then_some(first);
            // Resolve the event link once per league-group from its first row,
            // rather than for every row in `to_view` (only this value is ever
            // used — see `MatchView::league_url`).
            lg.event_url = lg.matches.first().map_or_default(|m| {
                let begin =
                    Timestamp::from_millisecond(m.begin_at_ms).unwrap_or_else(|_| Timestamp::now());
                let official = (!m.league_url.is_empty()).then_some(m.league_url.as_str());
                resolved_event_url(m.sport, &m.league, begin, official)
            });
        }
        // Keep each sport's events together within the day (CS2, then LoL).
        // Stable sort preserves the schedule order within a sport.
        day.leagues
            .sort_by_key(|lg| lg.matches.first().map_or(u8::MAX, |m| sport_rank(m.sport)));
    }
    days
}

/// Group views into per-day buckets (one calendar day each). See [`group_by`].
#[doc(hidden)]
#[must_use]
pub fn group_days(views: Vec<MatchView>, tz: &TimeZone) -> Vec<DayGroup> {
    group_by(views, tz, false)
}

/// Like [`group_days`], but a late run of matches that crosses local midnight
/// without a [`CHAIN_GAP_MS`] break stays in one group — used on the event page so
/// a broadcast that spills past midnight in the viewer's zone reads as one night.
pub(crate) fn group_chains(views: Vec<MatchView>, tz: &TimeZone) -> Vec<DayGroup> {
    group_by(views, tz, true)
}

/// Fold a rally's per-stage rows into one landmark row per local day for the
/// schedule views — "Day 1", "Day 2", … with the day carrying the power stage
/// flagged. The event page keeps the full per-stage breakdown; only the main
/// schedule condenses, so a 16-stage rally reads as a handful of day rows beside
/// the other sports. Each day row anchors at that day's first stage (its real
/// start time and venue-local clock). Non-WRC rows — placeholders, F1/WEC
/// sessions, every other sport — pass straight through. With no timed stage in
/// view the rows come back untouched and in the order given.
#[doc(hidden)]
#[must_use]
pub fn collapse_wrc_days(views: Vec<MatchView>, tz: &TimeZone, snap: &Snapshot) -> Vec<MatchView> {
    use std::collections::{BTreeSet, HashMap, HashSet};

    let is_stage = |m: &MatchView| {
        m.sport == Sport::Motorsport && m.league == "WRC" && !m.clock_label.is_empty()
    };
    // The index below reads the whole snapshot, and most pages show no rally.
    if !views.iter().any(is_stage) {
        return views;
    }

    // Leg ordinal + power-stage flag per (event, local day), taken from the whole
    // rally in the snapshot — not just the windowed subset — so a single-day view
    // still numbers its leg from the rally's first day. (Date-only placeholders are
    // skipped: they aren't stages.)
    let mut days_by_event: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut power_days: HashSet<(String, String)> = HashSet::new();
    for m in &snap.matches {
        if m.sport != Sport::Motorsport || m.league != "WRC" || m.date_only {
            continue;
        }
        let event = full_event_name(&m.league, &m.series_name);
        let day = tz.to_datetime(m.begin_at).date().to_string();
        if m.team_a.label.contains("Power Stage") {
            power_days.insert((event.clone(), day.clone()));
        }
        days_by_event.entry(event).or_default().insert(day);
    }

    collapse_days(
        views,
        tz,
        is_stage,
        |m| full_event_name(&m.league, &m.series_name),
        |_stages, event, day| {
            let ordinal = days_by_event
                .get(event)
                .and_then(|days| days.iter().position(|d| d == day))
                .map_or(1, |i| i + 1);
            if power_days.contains(&(event.to_string(), day.to_string())) {
                format!("Day {ordinal} · Power Stage")
            } else {
                format!("Day {ordinal}")
            }
        },
    )
}

/// Shared core of the per-day collapse used by WRC and TFT: fold the `is_target`
/// rows into one representative row per `(event, local-day)` — labelled by
/// `label_of`, linking to that day on the event page — while every other row
/// passes straight through. The representative anchors at the day's first row (its
/// real start time). Output is sorted by start time. The `event`-specific
/// ordinal/label scan of the whole snapshot lives in each caller, since the
/// filters differ; callers skip both when no target row is in view.
fn collapse_days(
    views: Vec<MatchView>,
    tz: &TimeZone,
    is_target: impl Fn(&MatchView) -> bool,
    key_of: impl Fn(&MatchView) -> String,
    label_of: impl Fn(&[MatchView], &str, &str) -> String,
) -> Vec<MatchView> {
    use std::collections::HashMap;

    let mut out: Vec<MatchView> = Vec::new();
    let mut groups: HashMap<(String, String), Vec<MatchView>> = HashMap::new();
    for v in views {
        if is_target(&v) {
            let begin =
                Timestamp::from_millisecond(v.begin_at_ms).unwrap_or_else(|_| Timestamp::now());
            let day = tz.to_datetime(begin).date().to_string();
            groups.entry((key_of(&v), day)).or_default().push(v);
        } else {
            out.push(v);
        }
    }

    for ((event, day), mut sessions) in groups {
        sessions.sort_by(by_schedule_order);
        // The group came from a non-empty push, so a first element exists.
        let mut rep = sessions[0].clone();
        rep.team_a.label = label_of(&sessions, &event, &day);
        rep.team_a.name = String::new();
        // Clicking the collapsed day jumps to that day on the event page, where the
        // day's rows are listed individually. Route is sport-scoped (`/event/{slug}
        // /{name}`).
        rep.row_href = Some(format!(
            "/event/{}/{}#day-{}",
            rep.sport.slug(),
            pct_encode(&event),
            day
        ));
        rep.status = day_status(&sessions);
        out.push(rep);
    }

    // `groups` iterates in a different order on every call, so ties need the
    // full order, not just the start.
    out.sort_by(by_schedule_order);
    out
}

/// The stage/day part of a TFT session label — everything before "- Game N".
/// `None` for a bare "Game N" (no stage prefix). "Day 2 - Game 1" -> "Day 2";
/// "Grand Finals - Game 3" -> "Grand Finals".
fn tft_stage_part(label: &str) -> Option<&str> {
    let cut = label.split(" - Game").next().unwrap_or(label).trim();
    (!cut.is_empty() && !cut.starts_with("Game")).then_some(cut)
}

/// The label for a collapsed TFT day: the shared stage/day prefix across the day's
/// sessions ("Day 2", "Grand Finals"), else the day's ordinal within the event.
fn tft_day_label(
    sessions: &[MatchView],
    event: &str,
    day: &str,
    days_by_event: &std::collections::HashMap<String, std::collections::BTreeSet<String>>,
) -> String {
    let parts: Vec<Option<&str>> = sessions
        .iter()
        .map(|m| tft_stage_part(&m.team_a.label))
        .collect();
    if let Some(Some(p)) = parts.first().copied()
        && parts.iter().all(|x| *x == Some(p))
    {
        return p.to_string();
    }
    let ordinal = days_by_event
        .get(event)
        .and_then(|days| days.iter().position(|d| d == day))
        .map_or(1, |i| i + 1);
    format!("Day {ordinal}")
}

/// Fold each TFT (event, local-day) group of session rows into one collapsed
/// schedule row, like [`collapse_wrc_days`] does for rally stages: the home/day/
/// range views show one "Day 2" / "Grand Finals" row linking to the event page
/// (which lists every game), instead of a row per game. Non-TFT rows pass through,
/// and with no TFT row in view the rows come back in the order given.
#[must_use]
pub fn collapse_tft_days(views: Vec<MatchView>, tz: &TimeZone, snap: &Snapshot) -> Vec<MatchView> {
    use std::collections::{BTreeSet, HashMap};

    let is_session = |m: &MatchView| m.sport == Sport::Tft;
    // As in `collapse_wrc_days`: skip the snapshot scan when there's nothing to fold.
    if !views.iter().any(is_session) {
        return views;
    }

    // Distinct local days per event (from the whole snapshot, not just the window)
    // for the ordinal fallback label.
    let mut days_by_event: HashMap<String, BTreeSet<String>> = HashMap::new();
    for m in &snap.matches {
        if m.sport != Sport::Tft {
            continue;
        }
        let event = full_event_name(&m.league, &m.series_name);
        let day = tz.to_datetime(m.begin_at).date().to_string();
        days_by_event.entry(event).or_default().insert(day);
    }

    collapse_days(
        views,
        tz,
        is_session,
        |m| full_event_name(&m.league, &m.series_name),
        |sessions, event, day| tft_day_label(sessions, event, day, &days_by_event),
    )
}

/// Aggregate status of a rally day from its stages: live if any stage is, finished
/// only once every stage is, otherwise still upcoming.
fn day_status(stages: &[MatchView]) -> MatchStatus {
    if stages.iter().any(|m| m.status == MatchStatus::Live) {
        MatchStatus::Live
    } else if stages.iter().all(|m| m.status == MatchStatus::Finished) {
        MatchStatus::Finished
    } else {
        MatchStatus::Upcoming
    }
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn matches_in_window(
    snap: &Snapshot,
    traditional: bool,
    sport: Option<Sport>,
    start: Timestamp,
    end: Timestamp,
    tz: &TimeZone,
    now: Timestamp,
    hour24: bool,
    live_from: Option<Timestamp>,
) -> Vec<MatchView> {
    snap.matches
        .iter()
        .filter(|m| m.status != MatchStatus::Canceled)
        // Esports and traditional sports are separate top-level modes.
        .filter(|m| m.sport.traditional() == traditional)
        .filter(|m| sport.is_none_or(|g| m.sport == g))
        // The window itself, plus a carry-over for a match that began before it but
        // still reads as live, stored that way or inferred here: a late-evening series
        // that started before local midnight keeps `begin_at` on the previous day, so
        // once the day ticks over it falls out of the "today onward" window even while
        // it's on air. A date-only row is never inferred live, so only a stored live
        // status carries it. `live_from` (Some only for the homepage) admits such a
        // match back, bounded by the motorsport cutoff or a short carry-over window.
        // The two bands are disjoint
        // (`live_from < start`), so no double-count.
        .filter(|m| {
            (m.begin_at >= start && m.begin_at < end)
                || (m.begin_at < start
                    && live_from.is_some_and(|lf| m.begin_at >= lf || motor_live_end(m).is_some())
                    && effective_status(m, now) == MatchStatus::Live)
        })
        .map(|m| to_view(m, tz, now, hour24))
        .collect()
}

/// The mode (traditional vs esports) and optional within-mode sport for a filter
/// slug: "trad" ⇒ all traditional sports; "mlb"/"f1" ⇒ that one traditional
/// sport; "cs2"/"lol" ⇒ that esports title; anything else (incl. "all") ⇒ all
/// esports. The client filters traditional sports further (the sport tabs), so
/// the homepage uses "trad" and narrows client-side.
fn mode_filter(game_filter: &str) -> (bool, Option<Sport>) {
    if game_filter == "trad" {
        return (true, None);
    }
    let sport = Sport::from_filter(game_filter);
    (sport.is_some_and(Sport::traditional), sport)
}

/// Parse an IANA tz name, falling back to the configured default.
fn resolve_tz(name: &str, default: &TimeZone) -> TimeZone {
    crate::feed::zone(name).unwrap_or_else(|| default.clone())
}

/// Freshness metadata copied out of the snapshot before the read lock is
/// released, so the post-lock assembly doesn't borrow the snapshot.
#[derive(Clone, Copy)]
struct FreshMeta {
    fetched_at: Timestamp,
    stale: bool,
    using_fixture: bool,
}

/// Build the final `ScheduleView` from grouped days + freshness meta. Shared by
/// every schedule builder so the wire shape stays identical across them; only the
/// date-navigation trio differs per view.
#[allow(clippy::too_many_arguments)]
fn assemble_schedule_view(
    days: Vec<DayGroup>,
    tz: &TimeZone,
    now: Timestamp,
    meta: FreshMeta,
    demo: bool,
    hour24: bool,
    date_label: Option<String>,
    prev_date: Option<String>,
    next_date: Option<String>,
) -> ScheduleView {
    ScheduleView {
        days,
        today_key: tz.to_datetime(now).date().to_string(),
        fetched_at_ms: meta.fetched_at.as_millisecond(),
        fetched_label: time_label(tz.to_datetime(meta.fetched_at).time(), hour24),
        stale: meta.stale,
        using_fixture: meta.using_fixture,
        demo_forced: demo,
        date_label,
        prev_date,
        next_date,
    }
}

/// How long a still-`live` match that began before today's local start is kept on
/// the homepage. Covers a late series that started before midnight (so it doesn't
/// vanish the instant the day rolls over) while bounding a provider that leaves a
/// finished match stuck `live` — after this many hours it drops off on its own.
/// A match only inferred to be live drops off sooner, at [`LIVE_GRACE`].
const LIVE_CARRYOVER_HOURS: i64 = 8;

/// The snapshot-dependent phase of the homepage view: filter the window, surface
/// each motorsport series' current/next event, and collapse rally stages — every
/// step that borrows `snap`. Returns owned rows + freshness meta so the caller can
/// drop the read lock before the sort/clone-heavy `group_days`.
fn homepage_rows(
    snap: &Snapshot,
    cfg: &Config,
    now: Timestamp,
    game_filter: &str,
    tz: &TimeZone,
    hour24: bool,
) -> (Vec<MatchView>, FreshMeta) {
    let (traditional, sport) = mode_filter(game_filter);
    let today = tz.to_datetime(now).date();
    let start = local_day_start(tz, today);
    // Traditional sports play daily, so cap the default forward window (the
    // client's `LaterControl` extends it up to TRAD_FORWARD_MAX). Esports
    // show the full upcoming horizon.
    let end = if traditional {
        local_day_start(tz, today + (crate::types::TRAD_FORWARD_DAYS + 1).days())
    } else {
        now + SignedDuration::from_hours(cfg.upcoming_days * 24)
    };

    // Carry a still-live match that began before today's start back into the
    // window, so a late series that crossed local midnight stays on the homepage
    // instead of dropping to "earlier days" the moment the day ticks over.
    let live_from = now - SignedDuration::from_hours(LIVE_CARRYOVER_HOURS);
    let mut all = matches_in_window(
        snap,
        traditional,
        sport,
        start,
        end,
        tz,
        now,
        hour24,
        Some(live_from),
    );
    // Motorsport is episodic — events are days/weeks apart and span several days,
    // so the short daily window misses them. Always surface each series' (F1/WRC/
    // WEC/MotoGP) current-or-next event in full (MLB etc. stay compact).
    if traditional && sport.is_none_or(|s| s == Sport::Motorsport) {
        for m in next_motorsport_events(snap, now) {
            // The window above already holds the event's rows up to `end`, so only
            // the ones past it are missing.
            if m.begin_at >= end {
                all.push(to_view(m, tz, now, hour24));
            }
        }
    }
    // Condense each rally's stages, and each TFT event's sessions, into per-day
    // rows. They can come back unsorted: `group_days` puts them in order.
    let all = collapse_wrc_days(all, tz, snap);
    let all = collapse_tft_days(all, tz, snap);
    let meta = FreshMeta {
        fetched_at: snap.fetched_at,
        stale: snap.stale,
        using_fixture: snap.using_fixture,
    };
    (all, meta)
}

/// Homepage: live matches pinned, then the next `upcoming_days` grouped by day.
#[must_use]
pub fn homepage_view(game_filter: &str, tz_name: &str, hour24: bool) -> ScheduleView {
    let cfg = config();
    let tz = resolve_tz(tz_name, &cfg.tz);
    let now = Timestamp::now();

    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    let (rows, meta) = homepage_rows(&snap, cfg, now, game_filter, &tz, hour24);
    // Done with the snapshot — release the read lock before group_days (sort +
    // clones) so it doesn't block the poller's periodic write.
    drop(snap);

    assemble_schedule_view(
        group_days(rows, &tz),
        &tz,
        now,
        meta,
        cfg.demo,
        hour24,
        None,
        None,
        None,
    )
}

/// End-to-end homepage render against an explicit snapshot — the prod pipeline
/// minus the global lock. Used by benches/examples (the lock is uncontended
/// there, so this measures the same CPU cost a request pays).
#[doc(hidden)]
#[must_use]
pub fn homepage_render(
    snap: &Snapshot,
    cfg: &Config,
    now: Timestamp,
    game_filter: &str,
    tz: &TimeZone,
    hour24: bool,
) -> ScheduleView {
    let (rows, meta) = homepage_rows(snap, cfg, now, game_filter, tz, hour24);
    assemble_schedule_view(
        group_days(rows, tz),
        tz,
        now,
        meta,
        cfg.demo,
        hour24,
        None,
        None,
        None,
    )
}

/// Every row, canceled ones aside, of each motorsport series' soonest
/// not-yet-finished event (an F1 weekend, a rally, an endurance round), borrowed
/// from the snapshot.
///
/// Motorsport series are episodic — often more than a week between events, and a
/// single event spans several days — so the short traditional forward window
/// misses them; this surfaces, per series (by league), the whole of its current
/// or next event. Returns borrowed `NormalizedMatch` rows so the caller can
/// window them *before* paying for the per-row `to_view` conversion (a rally has
/// up to ~16 stages, most of them already-finished past days the homepage then
/// drops). Empty off-season.
#[doc(hidden)]
#[must_use]
pub fn next_motorsport_events(snap: &Snapshot, now: Timestamp) -> Vec<&NormalizedMatch> {
    use std::collections::HashMap;
    // One pass: per league, its soonest live/upcoming row. The effective status,
    // because a failed refresh can leave both upcoming and live rows behind and
    // hide the event that really is next.
    let mut soonest: HashMap<&str, &NormalizedMatch> = HashMap::new();
    for m in &snap.matches {
        if m.sport != Sport::Motorsport
            || !matches!(
                effective_status(m, now),
                MatchStatus::Live | MatchStatus::Upcoming
            )
        {
            continue;
        }
        soonest
            .entry(m.league.as_str())
            .and_modify(|cur| {
                if by_schedule_order(m, *cur).is_lt() {
                    *cur = m;
                }
            })
            .or_insert(m);
    }
    // Matched on league as well as event name: two series can run a "British
    // Grand Prix" in the same year, weeks apart.
    snap.matches
        .iter()
        .filter(|m| {
            m.sport == Sport::Motorsport
                && m.status != MatchStatus::Canceled
                && soonest
                    .get(m.league.as_str())
                    .is_some_and(|next| next.series_name == m.series_name)
        })
        .collect()
}

/// Single-day view with prev/next navigation.
#[must_use]
pub fn day_view(date: &str, game_filter: &str, tz_name: &str, hour24: bool) -> ScheduleView {
    let cfg = config();
    let tz = resolve_tz(tz_name, &cfg.tz);
    let (traditional, sport) = mode_filter(game_filter);
    let now = Timestamp::now();

    let day = Date::strptime("%Y-%m-%d", date).unwrap_or_else(|_| tz.to_datetime(now).date());
    let start = local_day_start(&tz, day);
    let end = day
        .tomorrow()
        .map_or(Timestamp::MAX, |d| local_day_start(&tz, d));

    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    // No live carry-over here: a single-day page is anchored to an explicit date,
    // and a live match that began the evening before belongs to that day's page
    // (reachable via prev/next), not this one.
    let all = matches_in_window(
        &snap,
        traditional,
        sport,
        start,
        end,
        &tz,
        now,
        hour24,
        None,
    );
    let all = collapse_wrc_days(all, &tz, &snap);
    let all = collapse_tft_days(all, &tz, &snap);
    let (fetched_at, stale, using_fixture) = (snap.fetched_at, snap.stale, snap.using_fixture);
    drop(snap);

    assemble_schedule_view(
        group_days(all, &tz),
        &tz,
        now,
        FreshMeta {
            fetched_at,
            stale,
            using_fixture,
        },
        cfg.demo,
        hour24,
        Some(day_label(day)),
        day.yesterday().ok().map(|d| d.to_string()),
        day.tomorrow().ok().map(|d| d.to_string()),
    )
}

/// Schedule for an inclusive date range `[start_date, end_date]` (ISO dates in
/// the display tz). Backs
/// [`EarlierControl`](crate::app::components::EarlierControl)'s lookback and the
/// calendar picker.
#[must_use]
pub fn range_view(
    start_date: &str,
    end_date: &str,
    game_filter: &str,
    tz_name: &str,
    hour24: bool,
) -> ScheduleView {
    let cfg = config();
    let tz = resolve_tz(tz_name, &cfg.tz);
    let (traditional, sport) = mode_filter(game_filter);
    let now = Timestamp::now();
    let today = tz.to_datetime(now).date();

    let parse = |s: &str| Date::strptime("%Y-%m-%d", s);
    let start_day = parse(start_date).unwrap_or(today);
    let end_day = parse(end_date).unwrap_or(today).max(start_day);
    let start = local_day_start(&tz, start_day);
    // Inclusive end day → window runs to the start of the following day.
    let end = end_day
        .tomorrow()
        .map_or(Timestamp::MAX, |d| local_day_start(&tz, d));

    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    // The range's start day is chosen explicitly, so it already includes whatever
    // day a carried-over live match would belong to — no grace band needed.
    let all = matches_in_window(
        &snap,
        traditional,
        sport,
        start,
        end,
        &tz,
        now,
        hour24,
        None,
    );
    let all = collapse_wrc_days(all, &tz, &snap);
    let all = collapse_tft_days(all, &tz, &snap);
    let (fetched_at, stale, using_fixture) = (snap.fetched_at, snap.stale, snap.using_fixture);
    drop(snap);

    assemble_schedule_view(
        group_days(all, &tz),
        &tz,
        now,
        FreshMeta {
            fetched_at,
            stale,
            using_fixture,
        },
        cfg.demo,
        hour24,
        None,
        None,
        None,
    )
}

/// All cached matches for one event/league (past + upcoming), grouped by day.
/// Backs the internal event page.
#[must_use]
pub fn event_view(sport: Option<Sport>, event: &str, tz_name: &str, hour24: bool) -> ScheduleView {
    let cfg = config();
    let tz = resolve_tz(tz_name, &cfg.tz);
    let now = Timestamp::now();

    // `event` is the full edition name (league + series), so two editions of one
    // circuit resolve to distinct pages; `sport` separates two games running an
    // edition under the same name (see [`event_is`]).
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    let all: Vec<MatchView> = snap
        .matches
        .iter()
        .filter(|m| m.status != MatchStatus::Canceled)
        .filter(|m| event_is(m.sport, sport, &m.league, &m.series_name, event))
        .map(|m| to_view(m, &tz, now, hour24))
        .collect();

    ScheduleView {
        // The event page chains a late slate that crosses local midnight into one
        // day group (a broadcast running past 12 in the viewer's zone reads as one
        // night) — unlike the home/day/team views, which keep calendar days.
        days: group_chains(all, &tz),
        today_key: tz.to_datetime(now).date().to_string(),
        fetched_at_ms: snap.fetched_at.as_millisecond(),
        fetched_label: time_label(tz.to_datetime(snap.fetched_at).time(), hour24),
        stale: snap.stale,
        using_fixture: snap.using_fixture,
        demo_forced: cfg.demo,
        date_label: None,
        prev_date: None,
        next_date: None,
    }
}

/// Pick the `(sport, id)` of an event's "focus" match for its stream list — the
/// match whose streams best answer "where do I watch this event right now": a live
/// session leads (the most recently started first), then the soonest upcoming,
/// then the most recent finished. Only esports matches of `event` that actually
/// carry streams are considered; `None` when the event has no such match. Pure
/// (no globals/IO) so the ranking is unit-testable; `event_streams` feeds it the
/// live snapshot. `event` is the full edition name (league + series), scoped by
/// `sport` so a shared edition name resolves to this game's stream.
fn focus_stream_match(
    matches: &[NormalizedMatch],
    sport: Option<Sport>,
    event: &str,
) -> Option<(Sport, i64)> {
    matches
        .iter()
        .filter(|m| m.sport.esports())
        .filter(|m| m.status != MatchStatus::Canceled)
        .filter(|m| !m.streams.is_empty())
        .filter(|m| event_is(m.sport, sport, &m.league, &m.series_name, event))
        .min_by_key(|m| {
            let ms = m.begin_at.as_millisecond();
            // Group live/upcoming/finished, then tie-break by start: live and
            // finished want the most recent (negate), upcoming the soonest.
            match m.status {
                MatchStatus::Live => (0u8, -ms),
                MatchStatus::Upcoming => (1u8, ms),
                _ => (2u8, -ms),
            }
        })
        .map(|m| (m.sport, m.id))
}

/// The streams to surface on an event page: the enriched stream list of the
/// event's focus match (see [`focus_stream_match`]), so the page shows where to
/// watch the event right now — live Twitch/YouTube status merged in exactly like
/// the match page. Empty for non-esports events and events whose matches carry no
/// streams. `event` is the full edition name.
pub async fn event_streams(sport: Option<Sport>, event: &str) -> Vec<StreamView> {
    let focus = {
        let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
        focus_stream_match(&snap.matches, sport, event)
    };
    match focus {
        Some((sport, id)) => live_streams_for(sport, id).await,
        None => Vec::new(),
    }
}

/// All cached matches involving a team (matched on its full name), past +
/// upcoming, grouped by day. Backs the team page.
///
/// `sport` scopes the lookup, because an org's name is not unique across games —
/// the same brand fields a roster in several (the feed happens to spell them
/// apart today, e.g. "G2" in CS2 against "G2 Esports" in LoL, but that is the
/// data's habit, not a guarantee). `None` matches any sport.
#[must_use]
pub fn team_view(sport: Option<Sport>, team: &str, tz_name: &str, hour24: bool) -> ScheduleView {
    let cfg = config();
    let tz = resolve_tz(tz_name, &cfg.tz);
    let now = Timestamp::now();

    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    let all: Vec<MatchView> = snap
        .matches
        .iter()
        .filter(|m| m.status != MatchStatus::Canceled)
        .filter(|m| sport.is_none_or(|s| s == m.sport))
        .filter(|m| m.team_a.name == team || m.team_b.name == team)
        .map(|m| to_view(m, &tz, now, hour24))
        .collect();

    ScheduleView {
        days: group_days(all, &tz),
        today_key: tz.to_datetime(now).date().to_string(),
        fetched_at_ms: snap.fetched_at.as_millisecond(),
        fetched_label: time_label(tz.to_datetime(snap.fetched_at).time(), hour24),
        stale: snap.stale,
        using_fixture: snap.using_fixture,
        demo_forced: cfg.demo,
        date_label: None,
        prev_date: None,
        next_date: None,
    }
}

/// The starred match uids resolved for the notifications page: the still-upcoming
/// ones as views (sorted by start), plus the uids the snapshot knows are no longer
/// upcoming (started/finished/canceled) so the client can silently drop them. A
/// uid not in the snapshot is left alone (it may be outside the loaded window).
#[must_use]
pub fn notifications_view(
    uids: &[String],
    tz_name: &str,
    hour24: bool,
) -> crate::types::NotificationsView {
    let cfg = config();
    let tz = resolve_tz(tz_name, &cfg.tz);
    let now = Timestamp::now();
    let wanted: std::collections::HashSet<&str> = uids.iter().map(String::as_str).collect();
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    let mut upcoming = Vec::new();
    let mut stale = Vec::new();
    for m in &snap.matches {
        // Starred matches are keyed by their uid (id isn't unique across games).
        let uid = crate::types::match_uid(m.sport, m.id);
        if !wanted.contains(uid.as_str()) {
            continue;
        }
        if m.status == MatchStatus::Upcoming && m.begin_at > now {
            upcoming.push(to_view(m, &tz, now, hour24));
        } else {
            stale.push(uid);
        }
    }
    upcoming.sort_by(by_schedule_order);
    crate::types::NotificationsView { upcoming, stale }
}

// ----- Sport/event subscription expansion -----------------------------------

/// A reminder to create for one upcoming match (from a sport/event subscription).
pub struct ReminderSeed {
    pub match_id: i64,
    pub sport: String,
    pub league: String,
    /// Both teams' full names, so a team subscription's reminders can be cleaned
    /// up by team on unsubscribe (mirrors the sport/league cleanup columns).
    pub team_a: String,
    pub team_b: String,
    /// Full event name (league + edition), so an event subscription's reminders
    /// can be cleaned up by event on unsubscribe.
    pub event: String,
    /// Lead time (ms before start) this reminder fires at; part of its key so a
    /// match can carry several timers.
    pub lead_ms: i64,
    pub notify_at_ms: i64,
    pub title: String,
    pub body: String,
    pub url: String,
    /// Subscriber's IANA zone + clock format, carried onto the reminder row so the
    /// sender can re-render the body if the match is rescheduled.
    pub tz: String,
    pub hour24: bool,
}

impl ReminderSeed {
    /// Whether this timer should be armed at all: only when its notify instant is
    /// still ahead. A timer whose lead window already opened must NOT be armed —
    /// otherwise it's immediately "due" and fires retroactively. That happens in
    /// bulk on the first server start (subscription expansion arms every upcoming
    /// match, and any with a lead longer than the time-to-start is already past),
    /// right after subscribing, or when a timer is longer than the time remaining.
    /// Such timers are simply skipped; you only get a heads-up you're still ahead of.
    #[must_use]
    pub fn is_armable(&self, now_ms: i64) -> bool {
        self.notify_at_ms > now_ms
    }

    /// Combine this server-derived seed with a client's push subscription into a
    /// persistable reminder. The seed owns the trusted notification fields; the
    /// subscription only supplies where to deliver it.
    #[must_use]
    pub fn into_reminder(self, sub: crate::types::PushSub) -> crate::store::Reminder {
        crate::store::Reminder {
            endpoint: sub.endpoint,
            p256dh: sub.p256dh,
            auth: sub.auth,
            match_id: self.match_id,
            lead_ms: self.lead_ms,
            notify_at_ms: self.notify_at_ms,
            title: self.title,
            body: self.body,
            url: self.url,
            sport: self.sport,
            league: self.league,
            team_a: self.team_a,
            team_b: self.team_b,
            event: self.event,
            tz: self.tz,
            hour24: self.hour24,
            sent: false,
        }
    }
}

const TFT_START_TIME_TBA: &str = "TFT · Start time TBA";

/// Build a reminder seed for one upcoming match. Centralizes the time/title/
/// body/url derivation so every reminder (single-match ★ and sport/event
/// subscription) is produced server-side from the same snapshot data.
fn reminder_seed(m: &NormalizedMatch, lead_ms: i64, tz: &TimeZone, hour24: bool) -> ReminderSeed {
    ReminderSeed {
        match_id: m.id,
        sport: m.sport.slug().to_string(),
        league: m.league.clone(),
        team_a: m.team_a.name.clone(),
        team_b: m.team_b.name.clone(),
        event: full_event_name(&m.league, &m.series_name),
        lead_ms,
        notify_at_ms: m.begin_at.as_millisecond() - lead_ms,
        tz: tz.iana_name().unwrap_or("UTC").to_string(),
        hour24,
        title: if m.team_b.label.is_empty() {
            // Single-entity events (an F1 session, a rally stage) have no
            // opponent — the one label stands alone, with no dangling "vs".
            m.team_a.label.clone()
        } else {
            // The American team sports read "away at home"; soccer (neutral-venue
            // World Cup games) and esports read "vs".
            format!(
                "{} {} {}",
                m.team_a.label,
                match m.sport {
                    Sport::Mlb | Sport::Nhl | Sport::Nba | Sport::Nfl => "at",
                    _ => "vs",
                },
                m.team_b.label
            )
        },
        body: if m.sport == Sport::Tft && m.date_only {
            TFT_START_TIME_TBA.to_string()
        } else {
            // Tag the viewer's local start time with their zone abbreviation.
            let local = m.begin_at.to_zoned_datetime(tz.clone());
            format!(
                "{} · {} {}",
                m.league,
                time_label(local.time(), hour24),
                local.strftime("%Z")
            )
        },
        // Our own match page — the notification names one match, so the click
        // lands on it (which links onward to the event page and the outbound
        // Liquipedia/official link). NOT `resolved_event_url`: that resolves the
        // *outbound* source link, and sent every tapped notification off-site.
        url: crate::types::match_path(m.sport, m.id),
    }
}

/// Whether `m` falls inside a subscription scope. `kind` is "sport" (value =
/// "cs2"/"lol"), "league" (value = league name), "team" (value = full team name,
/// matched against either side), or "event" (value = the full event name, e.g. an
/// F1 Grand Prix).
///
/// `sport` is the scope's own game, and it matters for every kind but "sport"
/// (whose `value` already names one): league names, team names and event names
/// all repeat across games — CS2 and LoL both run an "Esports World Cup 2026",
/// and G2 Esports fields a roster in each — so a name-only scope arms one game's
/// subscription with the other game's matches. An empty `sport` matches any,
/// which is what rows written before the scope carried a sport fall back to.
///
/// Pure (no globals/IO) so the matching is unit-testable; `scope_reminder_seeds`
/// feeds it the live snapshot.
pub(crate) fn scope_matches(m: &NormalizedMatch, kind: &str, sport: &str, value: &str) -> bool {
    let sport_ok = sport.is_empty() || m.sport.slug() == sport;
    match kind {
        "sport" => m.sport.slug() == value,
        "league" => sport_ok && m.league == value,
        "team" => sport_ok && (m.team_a.name == value || m.team_b.name == value),
        "event" => sport_ok && event_name_eq(&m.league, &m.series_name, value),
        _ => false,
    }
}

/// Upcoming matches matching a subscription scope, as reminder seeds. See
/// [`scope_matches`] for `kind`/`sport`/`value`. `tz_name` is the subscriber's
/// IANA zone (empty ⇒ the server default) and `hour24` their clock format, used
/// to format each body's start time.
#[must_use]
pub fn scope_reminder_seeds(
    kind: &str,
    sport: &str,
    value: &str,
    lead_ms: i64,
    tz_name: &str,
    hour24: bool,
) -> Vec<ReminderSeed> {
    let cfg = config();
    let tz = resolve_tz(tz_name, &cfg.tz);
    let now = Timestamp::now();
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    snap.matches
        .iter()
        .filter(|m| m.status != MatchStatus::Canceled && m.begin_at > now)
        .filter(|m| scope_matches(m, kind, sport, value))
        .map(|m| reminder_seed(m, lead_ms, &tz, hour24))
        .collect()
}

/// Find the snapshot match that can still be starred.
pub(crate) fn upcoming_reminder_match(
    match_id: i64,
    sport: &str,
    now: Timestamp,
) -> Option<NormalizedMatch> {
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    // Match on (id, sport); an empty sport (older client) falls back to id-only.
    snap.matches
        .iter()
        .find(|m| {
            m.id == match_id
                && (sport.is_empty() || m.sport.slug() == sport)
                && m.status != MatchStatus::Canceled
                && m.begin_at > now
        })
        .cloned()
}

/// Seeds for one match using the given display preferences.
pub(crate) fn reminder_seeds_for_match(
    m: &NormalizedMatch,
    leads: &[i64],
    tz_name: &str,
    hour24: bool,
) -> impl Iterator<Item = ReminderSeed> {
    let tz = resolve_tz(tz_name, &config().tz);
    leads
        .iter()
        .map(move |&lead| reminder_seed(m, lead, &tz, hour24))
}

/// Snapshot-derived inputs for [`crate::store::replace_endpoint`]: canonicalized
/// star rules plus deduplicated still-ahead reminders ready to upsert.
pub(crate) struct ReplacePlan {
    pub stars: Vec<(i64, String, Vec<i64>)>,
    pub armable: Vec<crate::store::Reminder>,
}

/// Derive the canonicalized star rules and armable reminders for an endpoint
/// reconcile against `matches` at `now`.
///
/// Pure over `matches` and `now` so tests don't touch `SNAPSHOT`. Sportless
/// stars adopt the matching row's sport slug when present in `matches`; canceled,
/// already-started (`begin_at <= now`), and excluded matches emit no armable
/// rows. Stars run before subscriptions so an explicit star's preferences win
/// when both cover the same `(match_id, sport, lead_ms)`.
pub(crate) fn build_replace_plan(
    matches: &[NormalizedMatch],
    sub: &crate::types::PushSub,
    subs: &[crate::store::Subscription],
    stars: &[(i64, String, Vec<i64>)],
    excludes: &HashSet<(i64, String)>,
    (tz_name, hour24): (&str, bool),
    now: Timestamp,
) -> ReplacePlan {
    let cfg = config();
    let star_tz = resolve_tz(tz_name, &cfg.tz);
    let now_ms = now.as_millisecond();

    let canonical_stars: Vec<(i64, String, Vec<i64>)> = stars
        .iter()
        .map(|(match_id, sport, leads)| {
            let resolved_sport = if sport.is_empty() {
                matches
                    .iter()
                    .find(|m| {
                        m.id == *match_id && m.status != MatchStatus::Canceled && m.begin_at > now
                    })
                    .or_else(|| matches.iter().find(|m| m.id == *match_id))
                    .map_or_else(String::new, |m| m.sport.slug().to_string())
            } else {
                sport.clone()
            };
            (*match_id, resolved_sport, leads.clone())
        })
        .collect();

    let excluded_pairs: HashSet<(i64, &str)> =
        excludes.iter().map(|(id, sp)| (*id, sp.as_str())).collect();
    let upcoming: Vec<&NormalizedMatch> = matches
        .iter()
        .filter(|m| {
            m.status != MatchStatus::Canceled
                && m.begin_at > now
                && !excluded_pairs.contains(&(m.id, m.sport.slug()))
        })
        .collect();

    let mut seen: HashSet<(i64, String, i64)> = HashSet::new();
    let mut armable = Vec::new();

    for (match_id, sport, leads) in &canonical_stars {
        let Some(&m) = upcoming
            .iter()
            .find(|m| m.id == *match_id && (sport.is_empty() || m.sport.slug() == sport))
        else {
            continue;
        };
        for &lead_ms in leads {
            let seed = reminder_seed(m, lead_ms, &star_tz, hour24);
            if seed.is_armable(now_ms)
                && seen.insert((seed.match_id, seed.sport.clone(), seed.lead_ms))
            {
                armable.push(seed.into_reminder(sub.clone()));
            }
        }
    }

    for s in subs {
        let sub_tz = resolve_tz(&s.tz, &cfg.tz);
        for &m in &upcoming {
            if !scope_matches(m, &s.scope_kind, &s.scope_sport, &s.scope_value) {
                continue;
            }
            for &lead_ms in &s.lead_list {
                let seed = reminder_seed(m, lead_ms, &sub_tz, s.hour24);
                if seed.is_armable(now_ms)
                    && seen.insert((seed.match_id, seed.sport.clone(), seed.lead_ms))
                {
                    armable.push(seed.into_reminder(sub.clone()));
                }
            }
        }
    }

    ReplacePlan {
        stars: canonical_stars,
        armable,
    }
}

/// Build a [`ReplacePlan`] from one read of `SNAPSHOT` so the caller drops the
/// snapshot lock before touching SQLite.
pub(crate) fn replace_plan_from_snapshot(
    sub: &crate::types::PushSub,
    subs: &[crate::store::Subscription],
    stars: &[(i64, String, Vec<i64>)],
    excludes: &HashSet<(i64, String)>,
    tz_name: &str,
    hour24: bool,
    now: Timestamp,
) -> ReplacePlan {
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    build_replace_plan(
        &snap.matches,
        sub,
        subs,
        stars,
        excludes,
        (tz_name, hour24),
        now,
    )
}

// ----- Reschedule reconciliation --------------------------------------------

/// Ignore a notify-time shift smaller than this (a minute) — start times can
/// jitter by seconds between polls, and rewriting a row for that is pointless
/// churn.
pub(crate) const RESCHEDULE_EPSILON_MS: i64 = 60_000;

/// The single "starting sooner than scheduled" push to send now for a match that
/// jumped earlier past one or more unfired lead windows, plus the now-passed
/// timers it stands in for (marked sent on a successful send).
#[derive(Debug, Clone)]
pub struct CollapseAlert {
    pub reminder: crate::store::Reminder,
    pub subsumed: Vec<crate::store::Reminder>,
}

/// What the sender should do this tick to bring armed reminders back in line with
/// the latest match start times.
#[derive(Debug, Default)]
pub struct ReschedulePlan {
    /// Unsent timers whose notify time / body must be rewritten to the new start
    /// (via [`crate::store::update_reminder_schedule`]).
    pub updates: Vec<crate::store::Reminder>,
    /// One collapsed alert per match that jumped earlier past a lead window.
    pub alerts: Vec<CollapseAlert>,
    /// Reminders whose match is now canceled — drop them.
    pub cancels: Vec<crate::store::Reminder>,
    /// One "canceled" notification per canceled match the subscriber still had a
    /// pending reminder for (a plain send — the rows themselves are in `cancels`).
    pub cancel_alerts: Vec<crate::store::Reminder>,
}

/// Rewrite `r`'s schedule fields from a freshly-derived seed (same match, same
/// lead, current start), leaving its delivery identity untouched.
fn reschedule_to(r: &crate::store::Reminder, seed: &ReminderSeed) -> crate::store::Reminder {
    let mut u = r.clone();
    u.notify_at_ms = seed.notify_at_ms;
    u.title.clone_from(&seed.title);
    u.body.clone_from(&seed.body);
    u.url.clone_from(&seed.url);
    u
}

/// Reconcile a set of unsent reminders against the current match start times,
/// deciding — per match — what to rewrite, what single "earlier than scheduled"
/// alert to fire, and what to drop as canceled. Pure over its inputs (no
/// `SNAPSHOT`/clock reads) so the decision logic is directly testable;
/// [`current_reschedule_plan`] supplies the live snapshot.
///
/// For each `(endpoint, match id, sport)` group:
/// - match gone from the window → left as-is;
/// - match canceled → its reminders are dropped;
/// - a timer whose notify instant the reschedule pulled from the future into the
///   past (`old > now && new <= now`) is a *crossed-earlier* trigger. If the match
///   is still ahead of its start grace, the group collapses to a single alert and
///   every now-passed timer is subsumed; timers still in the future are rewritten
///   to fire on their corrected schedule;
/// - otherwise rewrite a timer in place if its notify time moved by at least
///   [`RESCHEDULE_EPSILON_MS`], its URL changed, or its TFT start changed between
///   TBA and confirmed or its stage title changed.
#[must_use]
pub fn reschedule_plan(
    reminders: &[crate::store::Reminder],
    matches: &[NormalizedMatch],
    now_ms: i64,
) -> ReschedulePlan {
    let cfg = config();
    let mut plan = ReschedulePlan::default();

    let mut groups: HashMap<(String, i64, String), Vec<&crate::store::Reminder>> = HashMap::new();
    for r in reminders {
        groups
            .entry((r.endpoint.clone(), r.match_id, r.sport.clone()))
            .or_default()
            .push(r);
    }

    for ((_endpoint, match_id, sport), rows) in &groups {
        let Some(m) = matches
            .iter()
            .find(|m| m.id == *match_id && m.sport.slug() == sport)
        else {
            // Dropped from the window — we can't reconcile it; leave the stored
            // time and let the delivery window / prune handle it.
            continue;
        };
        if m.status == MatchStatus::Canceled {
            // One "canceled" notice for the whole match. Every row is considered
            // (sent and unsent), so this fires whether the subscriber had a pending
            // reminder or had already been told it was starting. The sender latches
            // every row for the match (marks it sent, keeps it) and deletes only
            // once the notice is delivered — so this re-derives and retries each
            // tick until then, without a stale reminder firing in the meantime.
            let rep = rows[0];
            let tz = resolve_tz(&rep.tz, &cfg.tz);
            let seed = reminder_seed(m, rep.lead_ms, &tz, rep.hour24);
            let mut notice = rep.clone();
            notice.title = seed.title;
            notice.body = format!("{} · canceled", m.league);
            notice.url = seed.url;
            plan.cancel_alerts.push(notice);
            plan.cancels.extend(rows.iter().map(|r| (*r).clone()));
            continue;
        }

        // Only pending (unsent) timers can be rescheduled or collapsed — a
        // delivered one already fired and must never be re-armed. (Sent rows are
        // still counted above, for cancellation.)
        let unsent: Vec<&crate::store::Reminder> =
            rows.iter().copied().filter(|r| !r.sent).collect();
        if unsent.is_empty() {
            continue;
        }

        let begin = m.begin_at.as_millisecond();
        // Each timer keeps the zone it was armed in, so one match's timers can
        // hold different ones.
        let seed_for = |r: &crate::store::Reminder| {
            reminder_seed(m, r.lead_ms, &resolve_tz(&r.tz, &cfg.tz), r.hour24)
        };
        // The heads-up is only worth firing while the match hasn't started beyond
        // the delivery grace.
        let grace_open = begin + crate::store::DELIVER_GRACE_MS > now_ms;
        // The reschedule pulled at least one timer's notify instant from the
        // future into the past.
        let crossed_earlier = unsent
            .iter()
            .any(|r| r.notify_at_ms > now_ms && begin - r.lead_ms <= now_ms);

        if crossed_earlier && grace_open {
            let mut subsumed = Vec::new();
            for r in &unsent {
                let seed = seed_for(r);
                if seed.notify_at_ms <= now_ms {
                    subsumed.push((*r).clone());
                } else {
                    plan.updates.push(reschedule_to(r, &seed));
                }
            }
            // One alert for the whole group. A date-only TFT anchor can cross
            // a lead window without any confirmed change in start time.
            let rep = unsent[0];
            let seed = seed_for(rep);
            let mut reminder = rep.clone();
            reminder.title.clone_from(&seed.title);
            reminder.body = if m.sport == Sport::Tft && m.date_only {
                seed.body
            } else {
                format!("{} — earlier than scheduled", seed.body)
            };
            reminder.url.clone_from(&seed.url);
            plan.alerts.push(CollapseAlert { reminder, subsumed });
        } else {
            for r in &unsent {
                let seed = seed_for(r);
                // A start can be confirmed at the same noon UTC used as the
                // date-only anchor. Compare TBA status so timed jitter still
                // doesn't rewrite the row just because its clock label changed.
                let tft_wording_changed = m.sport == Sport::Tft
                    && ((r.body == TFT_START_TIME_TBA) != m.date_only || r.title != seed.title);
                // A moved reminder can have a new link at the same start time.
                if (r.notify_at_ms - seed.notify_at_ms).abs() >= RESCHEDULE_EPSILON_MS
                    || r.url != seed.url
                    || tft_wording_changed
                {
                    plan.updates.push(reschedule_to(r, &seed));
                }
            }
        }
    }
    plan
}

/// [`reschedule_plan`] against the live snapshot — the per-tick entry point for
/// the push sender.
#[must_use]
pub fn current_reschedule_plan(
    reminders: &[crate::store::Reminder],
    now_ms: i64,
) -> ReschedulePlan {
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    reschedule_plan(reminders, &snap.matches, now_ms)
}

// ----- Match detail + event standings/bracket ------------------------------

/// Basics for the match detail page: the formatted view, its streams, the
/// tournament id, and league name. `None` when the match isn't in the window.
#[must_use]
#[allow(clippy::type_complexity)]
pub fn match_basics(
    match_id: i64,
    sport: Sport,
    tz_name: &str,
    hour24: bool,
) -> Option<(
    MatchView,
    Vec<StreamView>,
    Option<i64>,
    String,
    Option<crate::types::MotorResultRef>,
)> {
    let cfg = config();
    let tz = resolve_tz(tz_name, &cfg.tz);
    let now = Timestamp::now();
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    // (id, sport) is the match identity — ids aren't unique across games.
    let m = snap
        .matches
        .iter()
        .find(|m| m.id == match_id && m.sport == sport)?;
    Some((
        to_view(m, &tz, now, hour24),
        m.streams.clone(),
        m.tournament_id,
        m.league.clone(),
        m.motor_result_ref.clone(),
    ))
}

/// The tournament (stage) ids of an event's cached matches, ordered by when each
/// stage started — so a multi-stage event (e.g. Swiss stages → playoffs) renders
/// its stages in order. `event` is the full edition name (league + series),
/// scoped by `sport` so a name two games share resolves to this game's stages.
#[must_use]
pub fn event_stages(sport: Option<Sport>, event: &str) -> Vec<(i64, Sport)> {
    stages_matching(|m| event_is(m.sport, sport, &m.league, &m.series_name, event))
}

/// The stage tournament ids of a league filter's cached matches. Like
/// [`event_stages`] but keyed on the (short) league name, which is what the
/// front-page event filter selects.
#[must_use]
pub fn league_stages(league: &str) -> Vec<(i64, Sport)> {
    stages_matching(|m| m.league == league)
}

/// [`stages_in`] over the cached matches.
fn stages_matching(pred: impl Fn(&NormalizedMatch) -> bool) -> Vec<(i64, Sport)> {
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    stages_in(&snap.matches, pred)
}

/// Distinct `(tournament id, sport)` of the `matches` passing `pred`, ordered by
/// when each stage started (its earliest match). Capturing the sport here saves
/// [`event_info`] a per-stage snapshot scan to look it up.
fn stages_in(
    matches: &[NormalizedMatch],
    pred: impl Fn(&NormalizedMatch) -> bool,
) -> Vec<(i64, Sport)> {
    let mut earliest: std::collections::HashMap<i64, (i64, Sport)> =
        std::collections::HashMap::new();
    for m in matches {
        if pred(m)
            && let Some(tid) = m.tournament_id
        {
            let ms = m.begin_at.as_millisecond();
            earliest
                .entry(tid)
                .and_modify(|e| e.0 = e.0.min(ms))
                .or_insert((ms, m.sport));
        }
    }
    let mut stages: Vec<(i64, (i64, Sport))> = earliest.into_iter().collect();
    // Stages that open together (two groups of a group stage) are common, and
    // `earliest` iterates in a different order every call: break the tie on id.
    stages.sort_by_key(|&(tid, (ms, _))| (ms, tid));
    stages
        .into_iter()
        .map(|(tid, (_, sport))| (tid, sport))
        .collect()
}

/// Resolve a list of `(stage tournament id, sport)` to their [`EventInfo`]s
/// (standings + brackets), dropping empties and tagging each with the event
/// name. Order is preserved so stages render Swiss → playoffs.
pub async fn stages_info(stages: Vec<(i64, Sport)>, event: &str) -> Vec<EventInfo> {
    // Fetch every stage concurrently (each is an independent set of API calls),
    // preserving order, so a multi-stage event isn't N round-trips deep.
    futures::future::join_all(
        stages
            .into_iter()
            .map(|(tid, sport)| event_info(tid, sport)),
    )
    .await
    .into_iter()
    .filter(|info| !info.is_empty())
    .map(|mut info| {
        info.event = event.to_string();
        info
    })
    .collect()
}

/// Standings + bracket for a tournament, cached with a TTL. Fetches live when a
/// token is configured; in demo mode returns the pre-seeded fixture.
pub async fn event_info(tournament_id: i64, sport: Sport) -> EventInfo {
    {
        let cache = EVENTS.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = cache.get(&tournament_id)
            && Timestamp::now() - c.fetched_at < SignedDuration::from_mins(EVENT_TTL_MIN)
        {
            return c.info.clone();
        }
    }
    let key = tournament_id.to_string();
    if let Some((info, fetched_at)) = db_cache_get::<EventInfo>("event", &key)
        && Timestamp::now() - fetched_at < SignedDuration::from_mins(EVENT_TTL_MIN)
    {
        EVENTS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                tournament_id,
                CachedEvent {
                    info: info.clone(),
                    fetched_at,
                },
            );
        return info;
    }
    fetch_event(tournament_id, sport).await
}

/// Fetch a tournament's standings + bracket from the API unconditionally and
/// store it in the EVENTS cache. The poller's pre-warm calls this directly (with
/// its own freshness check) to keep active events hot below the serve TTL.
async fn fetch_event(tournament_id: i64, sport: Sport) -> EventInfo {
    let now = Timestamp::now();
    // `sport` (for sport-appropriate standings labels) is passed in by the caller,
    // which already scanned the snapshot to find this stage.
    let Some(token) = config().token.clone() else {
        // No token (demo / unconfigured): serve whatever's seeded, else nothing.
        return EVENTS
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&tournament_id)
            .map_or_default(|c| c.info.clone());
    };
    // Stage meta (name + whether it's an elimination bracket) and standings are
    // independent, so fetch them together (best-effort; a failure just yields an
    // empty section). The bracket call depends on both, so it follows.
    let (meta_res, standings_res) = tokio::join!(
        crate::pandascore::fetch_tournament_meta(&HTTP, &token, tournament_id),
        crate::pandascore::fetch_standings(&HTTP, &token, tournament_id),
    );
    let (stage, has_bracket) = match meta_res {
        Ok((name, hb)) => (name, Some(hb)),
        Err(e) => {
            leptos::logging::log!("tournament meta failed (tournament {tournament_id}): {e}");
            (String::new(), None)
        }
    };
    let standings = standings_res.unwrap_or_else(|e| {
        leptos::logging::log!("standings fetch failed (tournament {tournament_id}): {e}");
        Vec::new()
    });
    // Fetch the brackets endpoint when the stage has a tree bracket *or* a
    // standings table — a Swiss stage reports `has_bracket=false` but still
    // exposes its matches there (which `build_swiss` turns into the grid).
    // Truly-empty stages (no bracket, no standings) skip the call.
    let (rounds, swiss) = if has_bracket == Some(true) || !standings.is_empty() {
        crate::pandascore::fetch_bracket(&HTTP, &token, tournament_id)
            .await
            .unwrap_or_else(|e| {
                leptos::logging::log!("bracket fetch failed (tournament {tournament_id}): {e}");
                (Vec::new(), Vec::new())
            })
    } else {
        (Vec::new(), Vec::new())
    };
    let info = EventInfo {
        event: String::new(),
        tournament_id,
        stage,
        sport,
        standings,
        rounds,
        swiss,
    };
    EVENTS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            tournament_id,
            CachedEvent {
                info: info.clone(),
                fetched_at: now,
            },
        );
    if !info.is_empty() {
        db_cache_put("event", &tournament_id.to_string(), &info, now);
    }
    info
}

/// Every stage `(tournament id, sport)` of an edition that has a recent or
/// upcoming match — the events a visitor is likely to open. All stages, so a
/// recently-finished event's older group stages are warmed too (the event page
/// loads them all).
fn active_tournaments(now: Timestamp) -> Vec<(i64, Sport)> {
    let lo = (now - SignedDuration::from_hours(4 * 24)).as_millisecond();
    let hi = (now + SignedDuration::from_hours((config().upcoming_days) * 24)).as_millisecond();
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    // Editions with a recent/upcoming match.
    let mut active: std::collections::HashSet<String> = std::collections::HashSet::new();
    for m in &snap.matches {
        if (lo..=hi).contains(&m.begin_at.as_millisecond()) {
            active.insert(full_event_name(&m.league, &m.series_name));
        }
    }
    // Every stage tournament of those editions.
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for m in &snap.matches {
        if let Some(tid) = m.tournament_id
            && !seen.contains(&tid)
            && active.contains(&full_event_name(&m.league, &m.series_name))
        {
            seen.insert(tid);
            out.push((tid, m.sport));
        }
    }
    out
}

/// Keep recent/upcoming events' standings + brackets hot in the EVENTS cache so
/// a page request is a cache hit, not a cold ~800 ms PandaScore fetch. Refreshes
/// stale entries (past the pre-warm TTL) concurrently, bounded per cycle so a
/// cold start can't blow the API budget; the rest catch up over the next cycles.
async fn prewarm_active(now: Timestamp) {
    let prewarm = SignedDuration::from_mins(PREWARM_TTL_MIN);
    let stale: Vec<(i64, Sport)> = active_tournaments(now)
        .into_iter()
        .filter(|(tid, _)| {
            let cache = EVENTS.read().unwrap_or_else(PoisonError::into_inner);
            cache.get(tid).is_none_or(|c| now - c.fetched_at >= prewarm)
        })
        .take(MAX_PREWARM_PER_CYCLE)
        .collect();
    futures::future::join_all(
        stale
            .into_iter()
            .map(|(tid, sport)| fetch_event(tid, sport)),
    )
    .await;
}

/// Seed the EVENTS cache with demo standings/brackets for the demo tournaments.
fn seed_demo_events(matches: &[NormalizedMatch], now: Timestamp) {
    let mut ev = EVENTS.write().unwrap_or_else(PoisonError::into_inner);
    let mut seen = std::collections::HashSet::new();
    for m in matches {
        if let Some(tid) = m.tournament_id
            && seen.insert(tid)
        {
            let mut info = demo_event_info(&m.league);
            info.tournament_id = tid;
            ev.insert(
                tid,
                CachedEvent {
                    info,
                    fetched_at: now,
                },
            );
        }
    }
}

/// A demo standings table + single-elimination bracket for one event.
// A literal table — fixture rows, not logic. Its length is its content.
#[allow(clippy::too_many_lines)]
fn demo_event_info(league: &str) -> EventInfo {
    // Extra demo events exercising bigger / contrived brackets.
    match league {
        "ESL One" => return demo_event_large_de(),
        "PGL Major" => return demo_event_large_se(),
        "Bye Cup" => return demo_event_byes(),
        "Reset Cup" => return demo_event_reset(),
        "Gauntlet" => return demo_event_gauntlet(),
        "Mega Bracket" => return demo_event_wide(),
        "Long Names Cup" => return demo_event_long_names(),
        _ => {}
    }
    let lol = matches!(
        league,
        "LCK" | "LEC" | "LPL" | "MSI" | "Worlds" | "LTA" | "First Stand"
    );
    let t: [&str; 8] = if lol {
        ["T1", "GEN", "HLE", "DK", "BLG", "TES", "G2", "FNC"]
    } else {
        ["NAVI", "VIT", "FaZe", "MOUZ", "G2", "SPIRIT", "BIG", "NIP"]
    };
    let bm = |a: &str, b: &str, sa, sb, w: &str, feeders: Vec<(usize, usize)>| BracketMatch {
        team_a: a.to_string(),
        team_b: b.to_string(),
        score_a: sa,
        score_b: sb,
        winner: w.to_string(),
        match_id: 0,
        feeders,
    };
    // LoL events demo a single-elimination playoff (also showing the
    // decided-but-unplayed and TBD-locked states); CS2 events demo a
    // double-elimination playoff (upper/lower bracket + grand final). Feeders are
    // `(round, index)` of the matches whose scores decide each later lineup.
    let br = |title: &str, section: &str, matches: Vec<BracketMatch>| BracketRound {
        title: title.to_string(),
        matches,
        section: section.to_string(),
    };
    let rounds = if lol {
        vec![
            br(
                "Quarterfinals",
                "",
                vec![
                    bm(t[0], t[1], Some(2), Some(0), "a", vec![]),
                    bm(t[2], t[3], Some(2), Some(1), "a", vec![]),
                    bm(t[4], t[5], Some(1), Some(2), "b", vec![]),
                    bm(t[6], t[7], Some(2), Some(0), "a", vec![]),
                ],
            ),
            br(
                "Semifinals",
                "",
                vec![
                    // One played, one decided-but-not-yet-played (names only).
                    bm(t[0], t[2], Some(1), Some(2), "b", vec![(0, 0), (0, 1)]),
                    bm(t[5], t[6], None, None, "", vec![(0, 2), (0, 3)]),
                ],
            ),
            // Participants not decided yet → stays locked/hidden.
            br(
                "Final",
                "",
                vec![bm("TBD", "TBD", None, None, "", vec![(1, 0), (1, 1)])],
            ),
        ]
    } else {
        vec![
            br(
                "Semifinals",
                "upper",
                vec![
                    bm(t[0], t[1], Some(2), Some(1), "a", vec![]),
                    bm(t[2], t[3], Some(2), Some(0), "a", vec![]),
                ],
            ),
            br(
                "Final",
                "upper",
                vec![bm(t[0], t[2], Some(1), Some(2), "b", vec![(0, 0), (0, 1)])],
            ),
            // Losers of the upper semis drop here.
            br(
                "Round 1",
                "lower",
                vec![bm(t[1], t[3], Some(2), Some(0), "a", vec![(0, 0), (0, 1)])],
            ),
            // Lower-round winner vs the upper-final loser.
            br(
                "Final",
                "lower",
                vec![bm(t[1], t[0], Some(1), Some(2), "b", vec![(2, 0), (1, 0)])],
            ),
            br(
                "Final",
                "final",
                vec![bm(t[2], t[0], Some(3), Some(1), "a", vec![(1, 0), (3, 0)])],
            ),
        ]
    };
    let row = |rank, team: &str, w, l, gw, gl| StandingRow {
        rank,
        team: team.to_string(),
        wins: w,
        losses: l,
        ties: 0,
        game_wins: gw,
        game_losses: gl,
        ..Default::default()
    };
    let standings = vec![
        row(1, t[2], 3, 0, 9, 3),
        row(2, t[5], 2, 1, 7, 5),
        row(3, t[0], 2, 1, 6, 4),
        row(4, t[6], 1, 2, 5, 6),
        row(5, t[3], 1, 2, 4, 6),
        row(6, t[1], 0, 3, 2, 9),
    ];
    EventInfo {
        event: league.to_string(),
        tournament_id: 0, // set by the caller (seed_demo_events)
        stage: String::new(),
        sport: if lol { Sport::Lol } else { Sport::Cs2 },
        standings,
        rounds,
        swiss: Vec::new(),
    }
}

// Shared builders for the larger demo brackets.
fn dbm(
    a: &str,
    b: &str,
    sa: Option<i64>,
    sb: Option<i64>,
    w: &str,
    feeders: &[(usize, usize)],
) -> BracketMatch {
    BracketMatch {
        team_a: a.to_string(),
        team_b: b.to_string(),
        score_a: sa,
        score_b: sb,
        winner: w.to_string(),
        match_id: 0,
        feeders: feeders.to_vec(),
    }
}
fn dbr(title: &str, section: &str, matches: Vec<BracketMatch>) -> BracketRound {
    BracketRound {
        title: title.to_string(),
        matches,
        section: section.to_string(),
    }
}
fn drow(rank: i32, team: &str, w: i32, l: i32, gw: i32, gl: i32) -> StandingRow {
    StandingRow {
        rank,
        team: team.to_string(),
        wins: w,
        losses: l,
        ties: 0,
        game_wins: gw,
        game_losses: gl,
        ..Default::default()
    }
}

/// A larger CS2 double-elimination demo: 8-team winner's bracket (QF→SF→Final),
/// a loser's bracket (Round 1→Final) of different width, and the grand final.
fn demo_event_large_de() -> EventInfo {
    let rounds = vec![
        // Winner's bracket.
        dbr(
            "Quarterfinals",
            "upper",
            vec![
                dbm("NAVI", "VIT", Some(2), Some(0), "a", &[]),
                dbm("FaZe", "MOUZ", Some(2), Some(1), "a", &[]),
                dbm("G2", "SPIRIT", Some(1), Some(2), "b", &[]),
                dbm("BIG", "NIP", Some(2), Some(0), "a", &[]),
            ],
        ),
        dbr(
            "Semifinals",
            "upper",
            vec![
                dbm("NAVI", "FaZe", Some(1), Some(2), "b", &[(0, 0), (0, 1)]),
                dbm("SPIRIT", "BIG", Some(2), Some(0), "a", &[(0, 2), (0, 3)]),
            ],
        ),
        dbr(
            "Final",
            "upper",
            vec![dbm(
                "FaZe",
                "SPIRIT",
                Some(2),
                Some(1),
                "a",
                &[(1, 0), (1, 1)],
            )],
        ),
        // Loser's bracket (the quarterfinal losers drop in).
        dbr(
            "Round 1",
            "lower",
            vec![
                dbm("VIT", "MOUZ", Some(2), Some(0), "a", &[(0, 0), (0, 1)]),
                dbm("G2", "NIP", Some(2), Some(1), "a", &[(0, 2), (0, 3)]),
            ],
        ),
        dbr(
            "Final",
            "lower",
            vec![dbm("VIT", "G2", Some(2), Some(1), "a", &[(3, 0), (3, 1)])],
        ),
        // Grand final.
        dbr(
            "Final",
            "final",
            vec![dbm("FaZe", "VIT", Some(3), Some(1), "a", &[(2, 0), (4, 0)])],
        ),
    ];
    let standings = vec![
        drow(1, "FaZe", 3, 0, 8, 2),
        drow(2, "VIT", 2, 2, 7, 6),
        drow(3, "SPIRIT", 2, 1, 6, 4),
        drow(4, "NAVI", 1, 2, 4, 5),
        drow(5, "G2", 1, 2, 5, 6),
        drow(6, "BIG", 1, 2, 4, 5),
        drow(7, "MOUZ", 0, 2, 1, 4),
        drow(8, "NIP", 0, 2, 2, 4),
    ];
    EventInfo {
        event: "ESL One".to_string(),
        tournament_id: 0,
        stage: String::new(),
        sport: Sport::Cs2,
        standings,
        rounds,
        swiss: Vec::new(),
    }
}

/// A larger CS2 single-elimination demo: 16 teams (Round of 16 → QF → SF → Final).
fn demo_event_large_se() -> EventInfo {
    let rounds = vec![
        dbr(
            "Round of 16",
            "",
            vec![
                dbm("NAVI", "ENCE", Some(2), Some(0), "a", &[]),
                dbm("VIT", "COL", Some(2), Some(1), "a", &[]),
                dbm("FaZe", "FUR", Some(2), Some(0), "a", &[]),
                dbm("MOUZ", "HER", Some(1), Some(2), "b", &[]),
                dbm("G2", "C9", Some(2), Some(0), "a", &[]),
                dbm("SPIRIT", "AST", Some(2), Some(1), "a", &[]),
                dbm("BIG", "TL", Some(0), Some(2), "b", &[]),
                dbm("NIP", "VP", Some(2), Some(1), "a", &[]),
            ],
        ),
        dbr(
            "Quarterfinals",
            "",
            vec![
                dbm("NAVI", "VIT", Some(2), Some(1), "a", &[(0, 0), (0, 1)]),
                dbm("FaZe", "HER", Some(2), Some(0), "a", &[(0, 2), (0, 3)]),
                dbm("G2", "SPIRIT", Some(1), Some(2), "b", &[(0, 4), (0, 5)]),
                dbm("TL", "NIP", Some(2), Some(1), "a", &[(0, 6), (0, 7)]),
            ],
        ),
        dbr(
            "Semifinals",
            "",
            vec![
                dbm("NAVI", "FaZe", Some(1), Some(2), "b", &[(1, 0), (1, 1)]),
                dbm("SPIRIT", "TL", Some(2), Some(0), "a", &[(1, 2), (1, 3)]),
            ],
        ),
        dbr(
            "Final",
            "",
            vec![dbm("FaZe", "SPIRIT", None, None, "", &[(2, 0), (2, 1)])],
        ),
    ];
    let standings = vec![
        drow(1, "FaZe", 3, 1, 8, 4),
        drow(2, "SPIRIT", 3, 1, 7, 4),
        drow(3, "NAVI", 2, 1, 5, 3),
        drow(4, "TL", 2, 1, 4, 3),
        drow(5, "VIT", 1, 1, 3, 3),
        drow(6, "G2", 1, 1, 3, 3),
        drow(7, "HER", 1, 1, 2, 3),
        drow(8, "NIP", 1, 1, 3, 3),
    ];
    EventInfo {
        event: "PGL Major".to_string(),
        tournament_id: 0,
        stage: String::new(),
        sport: Sport::Cs2,
        standings,
        rounds,
        swiss: Vec::new(),
    }
}

// ----- Contrived demo brackets (stress the layout engine) ------------------

/// Single-elim with byes: two first-round matches feed the semifinals, where the
/// other two semifinalists got byes — so each semifinal has a single feeder.
/// Exercises lone-feeder centring (a fed match sitting level with its one parent).
fn demo_event_byes() -> EventInfo {
    let rounds = vec![
        dbr(
            "First Round",
            "",
            vec![
                dbm("Alpha", "Bravo", Some(2), Some(0), "a", &[]),
                dbm("Charlie", "Delta", Some(2), Some(1), "a", &[]),
            ],
        ),
        dbr(
            "Semifinals",
            "",
            vec![
                // The second seed in each got a bye (no feeder for that slot).
                dbm("Alpha", "Echo", Some(2), Some(1), "a", &[(0, 0)]),
                dbm("Foxtrot", "Charlie", Some(2), Some(0), "a", &[(0, 1)]),
            ],
        ),
        dbr(
            "Final",
            "",
            vec![dbm("Alpha", "Foxtrot", None, None, "", &[(1, 0), (1, 1)])],
        ),
    ];
    demo_bracket_event("Bye Cup", rounds)
}

/// Double-elim ending in a bracket reset: the lower-bracket team wins the first
/// grand final, forcing a decider — so the "final" section has two columns.
fn demo_event_reset() -> EventInfo {
    let rounds = vec![
        dbr(
            "Semifinals",
            "upper",
            vec![
                dbm("Sun", "Moon", Some(2), Some(0), "a", &[]),
                dbm("Star", "Comet", Some(2), Some(1), "a", &[]),
            ],
        ),
        dbr(
            "Final",
            "upper",
            vec![dbm("Sun", "Star", Some(2), Some(1), "a", &[(0, 0), (0, 1)])],
        ),
        dbr(
            "Round 1",
            "lower",
            vec![dbm(
                "Moon",
                "Comet",
                Some(2),
                Some(0),
                "a",
                &[(0, 0), (0, 1)],
            )],
        ),
        dbr(
            "Final",
            "lower",
            vec![dbm(
                "Moon",
                "Star",
                Some(2),
                Some(1),
                "a",
                &[(2, 0), (1, 0)],
            )],
        ),
        // Grand final (lower-bracket team wins) → reset.
        dbr(
            "Grand Final",
            "final",
            vec![dbm("Sun", "Moon", Some(2), Some(3), "b", &[(1, 0), (3, 0)])],
        ),
        dbr(
            "Reset",
            "final",
            vec![dbm("Sun", "Moon", Some(3), Some(2), "a", &[(4, 0)])],
        ),
    ];
    demo_bracket_event("Reset Cup", rounds)
}

/// The full 8-team double-elim: a 3-round winner's bracket and a 4-round loser's
/// bracket whose major rounds each take a winner's-bracket dropout (feeders from
/// two different columns) — the shape that broke the old nth-child connectors.
fn demo_event_gauntlet() -> EventInfo {
    let rounds = vec![
        // Winner's bracket: QF → SF → Final.
        dbr(
            "Quarterfinals",
            "upper",
            vec![
                dbm("A", "B", Some(2), Some(0), "a", &[]),
                dbm("C", "D", Some(2), Some(1), "a", &[]),
                dbm("E", "F", Some(2), Some(0), "a", &[]),
                dbm("G", "H", Some(2), Some(1), "a", &[]),
            ],
        ),
        dbr(
            "Semifinals",
            "upper",
            vec![
                dbm("A", "C", Some(2), Some(1), "a", &[(0, 0), (0, 1)]),
                dbm("E", "G", Some(2), Some(0), "a", &[(0, 2), (0, 3)]),
            ],
        ),
        dbr(
            "Final",
            "upper",
            vec![dbm("A", "E", Some(2), Some(1), "a", &[(1, 0), (1, 1)])],
        ),
        // Loser's bracket: R1 (QF dropouts) → R2 (+ SF dropouts) → R3 → Final (+ WB final dropout).
        dbr(
            "Round 1",
            "lower",
            vec![
                dbm("B", "D", Some(2), Some(1), "a", &[(0, 0), (0, 1)]),
                dbm("F", "H", Some(2), Some(0), "a", &[(0, 2), (0, 3)]),
            ],
        ),
        dbr(
            "Round 2",
            "lower",
            vec![
                // LB-R1 winner vs the SF dropout (cross-section feeder, not drawn).
                dbm("B", "C", Some(2), Some(1), "a", &[(3, 0), (1, 0)]),
                dbm("F", "G", Some(2), Some(0), "a", &[(3, 1), (1, 1)]),
            ],
        ),
        dbr(
            "Round 3",
            "lower",
            vec![dbm("B", "F", Some(2), Some(1), "a", &[(4, 0), (4, 1)])],
        ),
        // LB final: LB-R3 winner vs the WB-final dropout.
        dbr(
            "Final",
            "lower",
            vec![dbm("B", "E", Some(2), Some(0), "a", &[(5, 0), (2, 0)])],
        ),
        dbr(
            "Grand Final",
            "final",
            vec![dbm("A", "B", Some(3), Some(2), "a", &[(2, 0), (6, 0)])],
        ),
    ];
    demo_bracket_event("Gauntlet", rounds)
}

/// A wide 32-team single-elim (Round of 32 → Final), to stress canvas height and
/// horizontal scroll.
fn demo_event_wide() -> EventInfo {
    let teams: Vec<String> = (1..=32).map(|i| format!("T{i:02}")).collect();
    demo_bracket_event("Mega Bracket", demo_se_rounds(&teams))
}

/// Long / multi-word team names, to check they truncate inside the fixed box
/// rather than overflowing it (the score) or wrapping past its height.
fn demo_event_long_names() -> EventInfo {
    let teams: Vec<String> = [
        "kukkosoosi",
        "EEC",
        "EnRo GRIFFINS",
        "dobrywieczor",
        "Power Rangers",
        "LeoGaming",
        "ENCE Academy",
        "FcottoNd",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    demo_bracket_event("Long Names Cup", demo_se_rounds(&teams))
}

/// Build a clean single-elimination tree from a power-of-two team list; each
/// match's winner is its `team_a`, folded up to the final.
fn demo_se_rounds(teams: &[String]) -> Vec<BracketRound> {
    fn title(matches: usize) -> &'static str {
        match matches {
            16 => "Round of 32",
            8 => "Round of 16",
            4 => "Quarterfinals",
            2 => "Semifinals",
            1 => "Final",
            _ => "Round",
        }
    }
    let first: Vec<BracketMatch> = teams
        .chunks(2)
        .map(|c| dbm(&c[0], &c[1], Some(2), Some(1), "a", &[]))
        .collect();
    let mut rounds = vec![dbr(title(first.len()), "", first)];
    while rounds.last().map_or(0, |r| r.matches.len()) > 1 {
        let r = rounds.len() - 1;
        let winners: Vec<(String, String)> = rounds[r]
            .matches
            .chunks(2)
            .map(|c| (c[0].team_a.clone(), c[1].team_a.clone()))
            .collect();
        let ms: Vec<BracketMatch> = winners
            .iter()
            .enumerate()
            .map(|(i, (a, b))| dbm(a, b, Some(2), Some(1), "a", &[(r, 2 * i), (r, 2 * i + 1)]))
            .collect();
        rounds.push(dbr(title(ms.len()), "", ms));
    }
    rounds
}

/// A bracket-only demo event (no standings) for the contrived layouts above.
fn demo_bracket_event(name: &str, rounds: Vec<BracketRound>) -> EventInfo {
    EventInfo {
        event: name.to_string(),
        tournament_id: 0,
        stage: String::new(),
        sport: Sport::Cs2,
        standings: Vec::new(),
        rounds,
        swiss: Vec::new(),
    }
}

// ----- Demo fixture (no token) ---------------------------------------------

fn demo_team(label: &str, score: Option<i64>) -> NormalizedTeam {
    NormalizedTeam {
        label: label.to_string(),
        name: label.to_string(),
        abbrev: String::new(),
        score,
    }
}

#[allow(clippy::too_many_arguments)]
fn demo_match(
    id: i64,
    sport: Sport,
    league: &str,
    tier: &str,
    begin_at: Timestamp,
    status: MatchStatus,
    best_of: i64,
    a: NormalizedTeam,
    b: NormalizedTeam,
) -> NormalizedMatch {
    NormalizedMatch {
        id,
        sport,
        league: league.to_string(),
        league_url: None,
        // Give the demo IEM a dated edition so the event/match pages can show
        // the combined "IEM Katowice 2026" name; league seasons stay bare.
        series_name: if league == "IEM" {
            "Katowice 2026".to_string()
        } else {
            String::new()
        },
        tier: tier.to_string(),
        begin_at,
        status,
        best_of: Some(best_of),
        team_a: a,
        team_b: b,
        stream_url: Some("https://www.twitch.tv/".to_string()),
        tournament_id: Some(demo_tournament_id(league)),
        league_slug: None,
        series_slug: None,
        tournament_slug: None,
        venue_tz: None,
        venue_name: String::new(),
        venue_location: String::new(),
        team_a_logo: String::new(),
        team_b_logo: String::new(),
        streams: demo_streams(),
        mlb_series: None,
        motor_result_ref: None,
        motor_live_until: None,
        live_detail: String::new(),
        date_only: false,
    }
}

/// Stable per-league tournament id for the demo, so all of an event's matches
/// share one tournament (and thus one standings/bracket).
fn demo_tournament_id(league: &str) -> i64 {
    9000 + i64::from(league.bytes().map(u32::from).sum::<u32>() % 900)
}

/// The Twitch game-category substring for an esports sport (case-insensitive
/// match), or "" for sports with no co-stream enrichment. `contains` tolerates
/// "Counter-Strike" vs "Counter-Strike 2".
fn game_needle(sport: Sport) -> &'static str {
    match sport {
        Sport::Cs2 => "counter-strike",
        Sport::Lol => "league of legends",
        Sport::Tft => "teamfight tactics",
        _ => "",
    }
}

/// The curated co-streamer logins that apply to a match, merging the entry keyed
/// by its game (the sport slug, e.g. "lol" — applies to every league of that
/// game) with the entry keyed by its specific league (e.g. "LCK" — league-only
/// extras). Game seeds lead; league seeds follow; duplicates are dropped so a
/// login listed under both is queried once.
fn costreamer_seeds(
    costreamers: &HashMap<String, Vec<String>>,
    league: &str,
    sport: Sport,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |logins: Option<&Vec<String>>| {
        for l in logins.into_iter().flatten() {
            if !out.iter().any(|e| e.eq_ignore_ascii_case(l)) {
                out.push(l.clone());
            }
        }
    };
    push(costreamers.get(sport.slug()));
    push(costreamers.get(league));
    out
}

/// Merge Twitch live status into a match's base streams and append live seeded
/// co-streamers. `live` maps lowercased login → info; `seeds` are the league's
/// curated co-streamer logins; `game_needle` filters co-streamers to the match's
/// game (empty ⇒ append none). Base streams keep their order; co-streamers append.
fn enrich_streams(
    mut base: Vec<StreamView>,
    live: &HashMap<String, LiveInfo>,
    seeds: &[String],
    game_needle: &str,
) -> Vec<StreamView> {
    let mut present: std::collections::HashSet<String> = std::collections::HashSet::new();
    for s in &mut base {
        if let Some(login) = login_of(&s.url) {
            present.insert(login.clone());
            if let Some(info) = live.get(&login) {
                s.live = true;
                s.viewers = Some(info.viewers);
            }
        }
    }
    if !game_needle.is_empty() {
        for seed in seeds {
            let login = seed.to_ascii_lowercase();
            if present.contains(&login) {
                continue;
            }
            if let Some(info) = live.get(&login)
                && info.game.to_ascii_lowercase().contains(game_needle)
            {
                present.insert(login.clone());
                base.push(StreamView {
                    url: format!("https://www.twitch.tv/{login}"),
                    language: info.language.clone(),
                    live: true,
                    viewers: Some(info.viewers),
                    official: false,
                    group: "costream".to_string(),
                    ..Default::default()
                });
            }
        }
    }
    base
}

/// Merge SOOP live status into a match's base streams and append live seeded
/// co-streamers. `live` maps lowercased broadcaster id → info; `seeds` are the
/// league's curated SOOP ids. Base streams keep their order; appended seeds are
/// tagged Korean (SOOP is Korea-centric and its station endpoint carries no ISO
/// language). SOOP seeds aren't game-filtered — like YouTube's, they're trusted
/// curation (the station endpoint's category is available if that ever changes).
fn enrich_soop(
    mut base: Vec<StreamView>,
    live: &HashMap<String, crate::soop::LiveInfo>,
    seeds: &[String],
) -> Vec<StreamView> {
    let mut present: std::collections::HashSet<String> = std::collections::HashSet::new();
    for s in &mut base {
        if let Some(bid) = crate::soop::bid_of(&s.url) {
            present.insert(bid.clone());
            if let Some(info) = live.get(&bid) {
                s.live = true;
                s.viewers = Some(info.viewers);
            }
        }
    }
    for seed in seeds {
        let bid = seed.to_ascii_lowercase();
        if present.contains(&bid) {
            continue;
        }
        if let Some(info) = live.get(&bid) {
            present.insert(bid.clone());
            base.push(StreamView {
                url: format!("https://www.sooplive.com/{bid}"),
                language: "ko".to_string(),
                live: true,
                viewers: Some(info.viewers),
                official: false,
                group: "costream".to_string(),
                ..Default::default()
            });
        }
    }
    base
}

/// Twitch title keywords for a league: its configured aliases (lowercased) plus
/// the raw league token as a fallback. Empty league / no alias behaves sensibly
/// (raw token only, or nothing).
fn league_keywords(
    league: &str,
    aliases: &std::collections::HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut out: Vec<String> = aliases
        .get(league)
        .into_iter()
        .flatten()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let raw = league.trim().to_ascii_lowercase();
    if !raw.is_empty() && !out.iter().any(|k| k == &raw) {
        out.push(raw);
    }
    out
}

/// Discovery keyword set for a live match, widened to its whole day: the league
/// keywords, plus the team names and acronyms of every same-event match scheduled
/// within `window` of it. Esports co-streamers frequently keep a stale stream
/// title, so matching *any* of the day's matchups (not only this one) keeps them
/// from being filtered out. `matches` is the snapshot's match list.
fn event_day_keywords(
    sport: Sport,
    league: &str,
    series_name: &str,
    begin_at: Timestamp,
    matches: &[NormalizedMatch],
    aliases: &std::collections::HashMap<String, Vec<String>>,
    window: SignedDuration,
) -> Vec<String> {
    let mut out = league_keywords(league, aliases);
    // Single-entity sports (TFT) have no team names to key on and share one league
    // ("TFT") across every tournament, so add the series/edition's own word tokens
    // (≥4 chars) — the tournament name ("Space Gods", "Tactician's Crown") is the
    // only per-event signal a co-streamer's title can carry.
    if sport.single_entity() {
        for tok in series_name.split_whitespace() {
            let tok: String = tok
                .chars()
                .filter(|c| c.is_alphanumeric())
                .collect::<String>()
                .to_ascii_lowercase();
            if tok.chars().count() >= 4 && !out.contains(&tok) {
                out.push(tok);
            }
        }
    }
    let window_min = window.as_mins();
    for m in matches {
        // Same sport + event (league + edition), within the day window.
        if m.sport != sport
            || !m.league.eq_ignore_ascii_case(league)
            || !m.series_name.eq_ignore_ascii_case(series_name)
            || (m.begin_at - begin_at).as_mins().abs() > window_min
        {
            continue;
        }
        for team in [&m.team_a, &m.team_b] {
            for tok in [&team.name, &team.abbrev, &team.label] {
                let tok = tok.trim().to_ascii_lowercase();
                // Skip empties, single chars, and "TBD" placeholders.
                if tok.len() >= 2 && tok != "tbd" && !out.contains(&tok) {
                    out.push(tok);
                }
            }
        }
    }
    out
}

/// True when `kw` appears in `hay` as a whole token (not merely a substring), so
/// short abbreviations like "lec" don't match inside "collector". Both args must
/// already be lowercased.
fn contains_token(hay: &str, kw: &str) -> bool {
    if kw.is_empty() {
        return false;
    }
    hay.match_indices(kw).any(|(i, _)| {
        let before = hay[..i].chars().next_back();
        let after = hay[i + kw.len()..].chars().next();
        before.is_none_or(|c| !c.is_alphanumeric()) && after.is_none_or(|c| !c.is_alphanumeric())
    })
}

/// Attribute discovered streams to a league's match: keep those whose title or a
/// tag contains a league keyword (as a token), that clear `min_viewers`, and
/// whose login isn't already present; sort by viewers desc, take `max`, map to
/// `costream` `StreamViews`.
fn attribute_costreams(
    scan: &[crate::twitch_discover::DiscoveredStream],
    keywords: &[String],
    present: &std::collections::HashSet<String>,
    min_viewers: u64,
    max: usize,
) -> Vec<StreamView> {
    let mut hits: Vec<&crate::twitch_discover::DiscoveredStream> = scan
        .iter()
        .filter(|d| d.viewers >= min_viewers)
        .filter(|d| !present.contains(&d.login.to_ascii_lowercase()))
        .filter(|d| {
            let title = d.title.to_ascii_lowercase();
            keywords.iter().any(|k| {
                contains_token(&title, k)
                    || d.tags
                        .iter()
                        .any(|t| contains_token(&t.to_ascii_lowercase(), k))
            })
        })
        .collect();
    hits.sort_by_key(|a| std::cmp::Reverse(a.viewers));
    hits.into_iter()
        .take(max)
        .map(|d| StreamView {
            url: format!("https://www.twitch.tv/{}", d.login.to_ascii_lowercase()),
            language: d.language.clone(),
            live: true,
            viewers: Some(d.viewers),
            official: false,
            group: "costream".to_string(),
            ..Default::default()
        })
        .collect()
}

/// A watchable YouTube URL for a channel ident (`@handle` or `UC…`).
fn youtube_url_for(ident: &str) -> String {
    if ident.starts_with("UC") {
        format!("https://www.youtube.com/channel/{ident}")
    } else {
        format!("https://www.youtube.com/{ident}")
    }
}

/// Collapse base YouTube streams that resolve to the same channel to a single
/// entry (`channel_of`: stream url → channel id). PandaScore lists the same
/// broadcast under two URL forms — a channel permalink (`…/live`, `/@handle`) and
/// a per-video `/watch?v=` link — which are the same live stream. Among duplicates
/// keep a channel permalink over a per-video URL, and carry a language from any
/// duplicate that has one. Streams absent from the map (non-YouTube or unresolved)
/// are kept untouched, and input order is preserved.
fn dedupe_youtube_streams(
    streams: Vec<StreamView>,
    channel_of: &HashMap<String, String>,
) -> Vec<StreamView> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<StreamView> = Vec::new();
    for s in streams {
        let Some(chan) = channel_of.get(&s.url) else {
            out.push(s);
            continue;
        };
        if let Some(&i) = seen.get(chan) {
            if out[i].language.is_empty() && !s.language.is_empty() {
                out[i].language.clone_from(&s.language);
            }
            // Prefer a stable channel permalink over the per-video URL.
            if crate::youtube::is_channel_url(&s.url)
                && !crate::youtube::is_channel_url(&out[i].url)
            {
                out[i].url.clone_from(&s.url);
            }
            out[i].official |= s.official;
            out[i].main |= s.main;
            out[i].curated |= s.curated;
        } else {
            seen.insert(chan.clone(), out.len());
            out.push(s);
        }
    }
    out
}

/// Mark surviving base YouTube streams live (by resolved channel id) and append
/// each live seed co-streamer whose channel isn't already present. `channel_of`
/// maps a stream url → channel id; `yt_live` is keyed by channel id; `seeds` are
/// (channel id, watch url) pairs.
fn mark_and_append_youtube(
    mut streams: Vec<StreamView>,
    channel_of: &HashMap<String, String>,
    yt_live: &HashMap<String, crate::youtube::LiveInfo>,
    seeds: &[(String, String)],
) -> Vec<StreamView> {
    let mut present: std::collections::HashSet<String> = streams
        .iter()
        .filter_map(|s| channel_of.get(&s.url).cloned())
        .collect();
    for s in &mut streams {
        if let Some(cid) = channel_of.get(&s.url)
            && let Some(info) = yt_live.get(cid)
        {
            s.live = true;
            s.viewers = info.viewers;
        }
    }
    for (cid, url) in seeds {
        if present.contains(cid) {
            continue;
        }
        if let Some(info) = yt_live.get(cid) {
            present.insert(cid.clone());
            streams.push(StreamView {
                url: url.clone(),
                live: true,
                viewers: info.viewers,
                official: false,
                group: "costream".to_string(),
                ..Default::default()
            });
        }
    }
    streams
}

/// YouTube enrichment phase: resolve every stream to its channel id (non-YouTube
/// urls resolve to `None` with no API call), collapse same-channel duplicates,
/// then mark the survivors live and append live seed co-streamers.
async fn enrich_youtube_channels(
    enriched: Vec<StreamView>,
    seed_idents: &[String],
) -> Vec<StreamView> {
    let mut channel_of: HashMap<String, String> = HashMap::new();
    for s in &enriched {
        if channel_of.contains_key(&s.url) {
            continue;
        }
        if let Some(cid) = crate::youtube::channel_id_of_url(&s.url).await {
            channel_of.insert(s.url.clone(), cid);
        }
    }
    let deduped = dedupe_youtube_streams(enriched, &channel_of);
    // Resolve curated seeds (@handle/UC) → (channel id, watch url).
    let mut seeds: Vec<(String, String)> = Vec::new();
    for ident in seed_idents {
        if let Some(cid) = crate::youtube::channel_id_of_url(ident).await {
            seeds.push((cid, youtube_url_for(ident)));
        }
    }
    // Channels to query for live status: surviving base channels + seeds.
    let mut idents: Vec<String> = channel_of.values().cloned().collect();
    idents.extend(seeds.iter().map(|(cid, _)| cid.clone()));
    idents.sort();
    idents.dedup();
    if idents.is_empty() {
        return deduped;
    }
    let yt_live = crate::youtube::live_status(&idents).await;
    mark_and_append_youtube(deduped, &channel_of, &yt_live, &seeds)
}

/// A handful of demo broadcasts (official + a language variant + a co-streamer).
/// A rich, deterministic mock of an enriched esports stream list — an official
/// broadcast plus co-streams across several languages with live viewer counts — so
/// demo mode exercises the full streams layout (official lead, curated-first,
/// language grouping, two columns) without hitting Twitch/YouTube. Returned
/// already ordered, exactly as `live_streams_for` would.
// A literal table — fixture rows, not logic. Its length is its content.
#[allow(clippy::too_many_lines)]
fn demo_streams() -> Vec<StreamView> {
    let s =
        |url: &str, lang: &str, official: bool, main: bool, curated: bool, viewers: Option<u64>| {
            StreamView {
                url: url.to_string(),
                language: lang.to_string(),
                official,
                main,
                curated,
                live: true,
                viewers,
                ..Default::default()
            }
        };
    let mut out = vec![
        // Official broadcast (leads).
        s(
            "https://www.twitch.tv/riotgames",
            "en",
            true,
            true,
            true,
            Some(82_400),
        ),
        // Curated non-official feed (ranks above discovered co-streams; hidden count).
        s(
            "https://www.youtube.com/lolesports/live",
            "en",
            false,
            false,
            true,
            None,
        ),
        // Discovered co-streams across languages.
        s(
            "https://www.twitch.tv/caedrel",
            "en",
            false,
            false,
            false,
            Some(131_400),
        ),
        s(
            "https://www.twitch.tv/ls",
            "en",
            false,
            false,
            false,
            Some(8_300),
        ),
        s(
            "https://www.twitch.tv/lck",
            "ko",
            false,
            false,
            false,
            Some(55_000),
        ),
        s(
            "https://www.twitch.tv/faker",
            "ko",
            false,
            false,
            false,
            Some(12_000),
        ),
        s(
            "https://www.twitch.tv/ibai",
            "es",
            false,
            false,
            false,
            Some(30_500),
        ),
        s(
            "https://www.twitch.tv/otplol_",
            "fr",
            false,
            false,
            false,
            Some(18_200),
        ),
        s(
            "https://www.twitch.tv/cblol",
            "pt",
            false,
            false,
            false,
            Some(1_100),
        ),
        s(
            "https://www.twitch.tv/entych",
            "ja",
            false,
            false,
            false,
            Some(649),
        ),
        s(
            "https://www.twitch.tv/mixwarz",
            "",
            false,
            false,
            false,
            Some(400),
        ),
    ];
    crate::types::order_streams(&mut out);
    out
}

/// Demo data anchored to `now` so the page is populated without a token.
// `day` is the `1..=12i64` loop literal, so `day - 1` indexes 0..=11.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
// A literal table — fixture rows, not logic. Its length is its content.
#[allow(clippy::too_many_lines)]
fn demo_matches(now: Timestamp) -> Vec<NormalizedMatch> {
    use MatchStatus::{Finished, Live, Upcoming};
    let hours = SignedDuration::from_hours;
    let mins = SignedDuration::from_mins;
    let days = |n: i64| SignedDuration::from_hours(n * 24);
    let team = |label: &str, name: &str, abbrev: &str, score| NormalizedTeam {
        label: label.to_string(),
        name: name.to_string(),
        abbrev: abbrev.to_string(),
        score,
    };
    let mut out = vec![
        // Local-only IDs: there are no upstream box scores or game pages.
        NormalizedMatch::team_sport(
            -1,
            Sport::Nhl,
            "NHL",
            now + hours(3),
            Upcoming,
            team("Canucks", "Vancouver Canucks", "VAN", None),
            team("Kraken", "Seattle Kraken", "SEA", None),
        ),
        NormalizedMatch::team_sport(
            -2,
            Sport::Nfl,
            "NFL",
            now + hours(27),
            Upcoming,
            team("49ers", "San Francisco 49ers", "SF", None),
            team("Seahawks", "Seattle Seahawks", "SEA", None),
        ),
        NormalizedMatch::team_sport(
            -3,
            Sport::Mlb,
            "MLB",
            now + hours(8),
            Upcoming,
            team("Angels", "Los Angeles Angels", "LAA", None),
            team("Mariners", "Seattle Mariners", "SEA", None),
        ),
        NormalizedMatch::team_sport(
            -4,
            Sport::Soccer,
            "NWSL",
            now + hours(32),
            Upcoming,
            team("Spirit", "Washington Spirit", "WSH", None),
            team("Reign", "Seattle Reign FC", "SEA", None),
        ),
        NormalizedMatch::team_sport(
            -5,
            Sport::Nhl,
            "NHL",
            now - hours(6),
            Finished,
            team("Oilers", "Edmonton Oilers", "EDM", Some(2)),
            team("Kraken", "Seattle Kraken", "SEA", Some(3)),
        ),
        // CS2 — IEM: a playoff day — three finished results, a live sport, and an
        // upcoming one (shows an event whose matches are mostly final). The
        // finals stay within ~2h of now so they fall in the homepage's window.
        demo_match(
            14,
            Sport::Cs2,
            "IEM",
            "S",
            now - mins(105),
            Finished,
            3,
            demo_team("NAVI", Some(2)),
            demo_team("VIT", Some(0)),
        ),
        demo_match(
            15,
            Sport::Cs2,
            "IEM",
            "S",
            now - mins(70),
            Finished,
            3,
            demo_team("FaZe", Some(2)),
            demo_team("MOUZ", Some(1)),
        ),
        demo_match(
            1,
            Sport::Cs2,
            "IEM",
            "S",
            now - mins(35),
            Finished,
            3,
            demo_team("NAVI", Some(1)),
            demo_team("FaZe", Some(2)),
        ),
        demo_match(
            2,
            Sport::Cs2,
            "IEM",
            "S",
            now - mins(10),
            Live,
            3,
            demo_team("G2", Some(1)),
            demo_team("MOUZ", Some(0)),
        ),
        demo_match(
            3,
            Sport::Cs2,
            "IEM",
            "S",
            now + hours(2),
            Upcoming,
            3,
            demo_team("VIT", None),
            demo_team("SPIRIT", None),
        ),
        // CS2 — BLAST: a result + upcoming.
        demo_match(
            4,
            Sport::Cs2,
            "BLAST",
            "S",
            now - mins(50),
            Finished,
            3,
            demo_team("SPIRIT", Some(2)),
            demo_team("G2", Some(0)),
        ),
        demo_match(
            5,
            Sport::Cs2,
            "BLAST",
            "S",
            now + hours(4),
            Upcoming,
            1,
            demo_team("FaZe", None),
            demo_team("MOUZ", None),
        ),
        // CS2 — ESL Pro League: upcoming only.
        demo_match(
            6,
            Sport::Cs2,
            "ESL Pro League",
            "A",
            now + hours(5),
            Upcoming,
            3,
            demo_team("NIP", None),
            demo_team("BIG", None),
        ),
        // CS2 — ESL One: a larger double-elimination event.
        demo_match(
            30,
            Sport::Cs2,
            "ESL One",
            "S",
            now - mins(80),
            Finished,
            3,
            demo_team("FaZe", Some(2)),
            demo_team("SPIRIT", Some(1)),
        ),
        demo_match(
            31,
            Sport::Cs2,
            "ESL One",
            "S",
            now + hours(3),
            Upcoming,
            5,
            demo_team("FaZe", None),
            demo_team("VIT", None),
        ),
        // CS2 — PGL Major: a larger single-elimination event (Round of 16+).
        demo_match(
            32,
            Sport::Cs2,
            "PGL Major",
            "S",
            now - mins(95),
            Finished,
            3,
            demo_team("NAVI", Some(2)),
            demo_team("FaZe", Some(1)),
        ),
        demo_match(
            33,
            Sport::Cs2,
            "PGL Major",
            "S",
            now + hours(6),
            Upcoming,
            3,
            demo_team("SPIRIT", None),
            demo_team("TL", None),
        ),
        // CS2 — contrived events to examine the bracket layout engine (byes, a
        // grand-final reset, a full double-elim, and a wide 32-team tree).
        demo_match(
            40,
            Sport::Cs2,
            "Bye Cup",
            "S",
            now + hours(7),
            Upcoming,
            3,
            demo_team("Alpha", None),
            demo_team("Foxtrot", None),
        ),
        demo_match(
            41,
            Sport::Cs2,
            "Reset Cup",
            "S",
            now + hours(8),
            Upcoming,
            5,
            demo_team("Sun", None),
            demo_team("Moon", None),
        ),
        demo_match(
            42,
            Sport::Cs2,
            "Gauntlet",
            "S",
            now + hours(9),
            Upcoming,
            3,
            demo_team("A", None),
            demo_team("B", None),
        ),
        demo_match(
            43,
            Sport::Cs2,
            "Mega Bracket",
            "S",
            now + hours(10),
            Upcoming,
            3,
            demo_team("T01", None),
            demo_team("T32", None),
        ),
        demo_match(
            44,
            Sport::Cs2,
            "Long Names Cup",
            "S",
            now + hours(11),
            Upcoming,
            3,
            demo_team("kukkosoosi", None),
            demo_team("FcottoNd", None),
        ),
        // LoL — LCK: a result + upcoming.
        demo_match(
            7,
            Sport::Lol,
            "LCK",
            "A",
            now - mins(35),
            Finished,
            3,
            demo_team("T1", Some(2)),
            demo_team("GEN", Some(1)),
        ),
        demo_match(
            8,
            Sport::Lol,
            "LCK",
            "A",
            now + hours(3),
            Upcoming,
            3,
            demo_team("HLE", None),
            demo_team("DK", None),
        ),
        // LoL — LEC: a result (FNC win) + upcoming next day.
        demo_match(
            9,
            Sport::Lol,
            "LEC",
            "A",
            now - mins(20),
            Finished,
            3,
            demo_team("G2", Some(1)),
            demo_team("FNC", Some(2)),
        ),
        demo_match(
            10,
            Sport::Lol,
            "LEC",
            "A",
            now + days(1),
            Upcoming,
            3,
            demo_team("MAD", None),
            demo_team("VIT", None),
        ),
        // LoL — LPL: upcoming.
        demo_match(
            11,
            Sport::Lol,
            "LPL",
            "A",
            now + hours(6),
            Upcoming,
            3,
            demo_team("BLG", None),
            demo_team("TES", None),
        ),
        // LoL — MSI / Worlds: bigger upcoming events, further out.
        demo_match(
            12,
            Sport::Lol,
            "MSI",
            "S",
            now + days(1) + hours(2),
            Upcoming,
            5,
            demo_team("T1", None),
            demo_team("BLG", None),
        ),
        demo_match(
            13,
            Sport::Lol,
            "Worlds",
            "S",
            now + days(3),
            Upcoming,
            5,
            demo_team("GEN", None),
            demo_team("JDG", None),
        ),
    ];

    // Finished results across the prior ~2 weeks so `EarlierControl` and the
    // calendar have history to render in demo mode. Reuse the same leagues so
    // their seeded standings/brackets apply to the detail pages.
    let cs_events = ["IEM", "BLAST", "ESL Pro League"];
    let lol_events = ["LCK", "LEC", "LPL"];
    let cs_teams = [
        ("NAVI", "FaZe"),
        ("VIT", "MOUZ"),
        ("G2", "SPIRIT"),
        ("BIG", "NIP"),
        ("FaZe", "VIT"),
        ("MOUZ", "NAVI"),
    ];
    let lol_teams = [
        ("T1", "GEN"),
        ("HLE", "DK"),
        ("BLG", "TES"),
        ("G2", "FNC"),
        ("GEN", "T1"),
        ("DK", "BLG"),
    ];
    let mut id = 100;
    for day in 1..=12i64 {
        let i = (day - 1) as usize;
        let (a, b) = cs_teams[i % cs_teams.len()];
        out.push(demo_match(
            id,
            Sport::Cs2,
            cs_events[i % cs_events.len()],
            "S",
            now - days(day) - hours(3),
            Finished,
            3,
            demo_team(a, Some(2)),
            demo_team(b, Some(1)),
        ));
        id += 1;
        let (a, b) = lol_teams[i % lol_teams.len()];
        out.push(demo_match(
            id,
            Sport::Lol,
            lol_events[i % lol_events.len()],
            "A",
            now - days(day) - hours(2),
            Finished,
            3,
            demo_team(a, Some(2)),
            demo_team(b, Some(0)),
        ));
        id += 1;
    }
    // Leave the snapshot in the order the live poll path leaves it.
    out.sort_by(by_schedule_order);
    out
}

// ----- Bench/profile fixtures (server-only, doc-hidden) --------------------

/// Build a `Snapshot` from explicit rows (bench/example helper).
#[doc(hidden)]
#[must_use]
pub fn snapshot_from(matches: Vec<NormalizedMatch>, now: Timestamp) -> Snapshot {
    Snapshot {
        matches,
        tft_starts: HashMap::new(),
        fetched_at: now,
        stale: false,
        using_fixture: false,
    }
}

/// Deterministic synthetic match set of size `n` for benches/profiling: rows
/// spread across −5..+14 days around `now`, cycling sports/leagues/statuses, plus one
/// multi-stage WRC rally so `collapse_wrc_days` does real work. Index-seeded (no
/// RNG) so runs are comparable.
#[doc(hidden)]
#[must_use]
// `i as i64` over `0..n`, where `n` is the row count a bench asks for. The
// wrap point is 2^63 rows.
#[allow(clippy::cast_possible_wrap)]
pub fn synthetic_matches(n: usize, now: Timestamp) -> Vec<NormalizedMatch> {
    use MatchStatus::{Finished, Live, Upcoming};
    let sports = [
        Sport::Cs2,
        Sport::Lol,
        Sport::Mlb,
        Sport::Nhl,
        Sport::Soccer,
    ];
    let leagues = ["LEC", "LCK", "IEM", "MLB", "NHL", "EPL"];
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let idx = i as i64;
        let sport = sports[i % sports.len()];
        let league = leagues[i % leagues.len()];
        let begin_at = now
            + SignedDuration::from_hours(((idx % 20) - 5) * 24)
            + SignedDuration::from_mins((idx % 24) * 30);
        let status = match i % 7 {
            0 => Live,
            1 | 2 => Finished,
            _ => Upcoming,
        };
        let score = matches!(status, Finished | Live).then_some(idx % 5);
        let tier = if i % 3 == 0 { "s" } else { "a" };
        out.push(demo_match(
            idx,
            sport,
            league,
            tier,
            begin_at,
            status,
            3,
            demo_team(&format!("T{idx}A"), score),
            demo_team(&format!("T{idx}B"), score.map(|s| 5 - s)),
        ));
    }
    // One multi-stage rally (12 stages over 4 days) to exercise collapse_wrc_days.
    let series = "Synthetic Rally 2026";
    for stage in 0..12i64 {
        let day = stage / 3; // ~3 stages/day across 4 days
        let mut m = NormalizedMatch::team_sport(
            1_000_000 + stage,
            Sport::Motorsport,
            "WRC",
            now + SignedDuration::from_hours(day * 24)
                + SignedDuration::from_hours(2 + (stage % 3)),
            if stage < 3 { Finished } else { Upcoming },
            demo_team(&format!("SS{}", stage + 1), None),
            demo_team("", None),
        );
        m.series_name = series.to_string();
        m.venue_tz = Some("Europe/Athens".to_string());
        out.push(m);
    }
    out
}

/// `synthetic_matches` wrapped in a `Snapshot` anchored at `now`.
#[doc(hidden)]
#[must_use]
pub fn synthetic_snapshot(n: usize, now: Timestamp) -> Snapshot {
    snapshot_from(synthetic_matches(n, now), now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_sports_are_on_the_traditional_homepage() {
        let now = "2026-06-24T18:00:00Z".parse().unwrap();
        let snap = snapshot_from(demo_matches(now), now);
        let (rows, _) = homepage_rows(&snap, config(), now, "trad", &TimeZone::UTC, true);
        for (sport, home) in [
            (Sport::Nhl, "Seattle Kraken"),
            (Sport::Nfl, "Seattle Seahawks"),
            (Sport::Mlb, "Seattle Mariners"),
            (Sport::Soccer, "Seattle Reign FC"),
        ] {
            assert!(
                rows.iter().any(|row| {
                    row.sport == sport
                        && row.status == MatchStatus::Upcoming
                        && row.team_b.name == home
                }),
                "missing upcoming demo game for {home}"
            );
        }
        for row in rows {
            assert!(!has_box_score(row.sport, row.id, &row.league));
        }
    }

    #[test]
    fn cache_db_is_skipped_for_demo_and_for_an_empty_path() {
        // DEMO serves fixtures, so nothing should be persisted.
        assert!(cache_db_disabled(true, "data/cache.db"));
        // `db_path = ""` is documented as "disables persistence" and the boot
        // connection returns None for it. It must not reach store::open, which
        // answers Ok for an empty path — SQLite quietly opens a private temp
        // database, so the result cache would do disk I/O and serve its own reads
        // back on a config that asked for none.
        assert!(cache_db_disabled(false, ""));
        assert!(cache_db_disabled(true, ""));
        // A real path with no demo flag is the one case that opens a database.
        assert!(!cache_db_disabled(false, "data/cache.db"));
    }

    #[test]
    fn the_test_harness_never_binds_a_real_cache_db() {
        // CACHE_DB resolves `config().db_path`, and `config()` reads the real
        // config.toml wherever the lib is loaded — including under `cargo test`.
        // That made the suite non-hermetic in both directions: `db_cache_put` in a
        // test persisted fixture rows into the developer's live data/cache.db
        // (stamped with the test's frozen `now`), and a `db_cache_get` could hit
        // whatever happened to be cached locally, so a test could pass on a dev
        // box and fail in CI (or vice versa) purely on local DB state.
        assert!(
            CACHE_DB.is_none(),
            "tests must run memory-only; CACHE_DB opened a real database"
        );
    }

    #[test]
    fn tft_extra_accessors_default_empty() {
        let streamers = tft_streamers("nope");
        assert!(streamers.is_empty(), "{streamers:?}");
        let broadcasts = tft_broadcasts("nope");
        assert!(broadcasts.is_empty(), "{broadcasts:?}");
        let lobbies = tft_lobbies("nope");
        assert!(lobbies.is_empty(), "{lobbies:?}");
    }

    #[test]
    fn tft_enrichment_resolves_by_exact_event_name() {
        let want = vec![crate::types::TftStreamer {
            player: "Mortdog".to_string(),
            url: "https://twitch.tv/mortdog".to_string(),
            platform: "twitch".to_string(),
        }];
        TFT_STREAMERS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert("TFT Exact Lookup Cup".to_string(), want.clone());
        let hit = tft_streamers("TFT Exact Lookup Cup");
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].player, "Mortdog");
        // Lookup is exact-only. CompeteTFT is the sole TFT source and keys both its
        // schedule rows and its enrichment off the same `tournament_event_name`, so
        // a near-miss is a real miss rather than a name-divergence to paper over.
        let exact = tft_streamers("TFT Exact Lookup Cup: Some Set");
        assert!(exact.is_empty(), "{exact:?}");
        let unrelated = tft_streamers("TFT Totally Unrelated Event");
        assert!(unrelated.is_empty(), "{unrelated:?}");
    }

    /// A co-streamer stream, as `streamer_to_stream` builds them.
    fn costream(login: &str, live: bool, viewers: u64, lang: &str) -> StreamView {
        StreamView {
            url: format!("https://twitch.tv/{login}"),
            language: lang.to_string(),
            live,
            viewers: live.then_some(viewers),
            group: "costream".to_string(),
            ..Default::default()
        }
    }

    fn logins(v: &[StreamView]) -> Vec<String> {
        v.iter()
            .map(|s| s.url.rsplit('/').next().unwrap_or("").to_string())
            .collect()
    }

    #[test]
    fn fill_stream_languages_fills_blanks_and_respects_existing() {
        let mut v = vec![
            costream("blank", false, 0, ""),
            costream("already", false, 0, "en"),
            costream("unknown", false, 0, ""),
        ];
        let langs: HashMap<String, String> = [
            ("blank".to_string(), "fr".to_string()),
            ("already".to_string(), "de".to_string()),
        ]
        .into_iter()
        .collect();
        fill_stream_languages(&mut v, &langs);
        assert_eq!(
            v[0].language, "fr",
            "a blank language is filled from Twitch"
        );
        assert_eq!(
            v[1].language, "en",
            "a source that named its language is not overwritten"
        );
        assert_eq!(
            v[2].language, "",
            "a channel Twitch has no language for stays blank"
        );
    }

    #[test]
    fn fill_stream_languages_ignores_non_twitch_urls() {
        let mut v = vec![StreamView {
            url: "https://www.youtube.com/@someone".to_string(),
            group: "costream".to_string(),
            ..Default::default()
        }];
        let langs: HashMap<String, String> = [("someone".to_string(), "fr".to_string())]
            .into_iter()
            .collect();
        fill_stream_languages(&mut v, &langs);
        assert_eq!(v[0].language, "", "a youtube channel is not a twitch login");
    }

    #[test]
    fn cap_fills_spare_slots_with_offline_streamers() {
        // Two live, cap 8 ⇒ the other six slots go to offline channels rather than
        // the list shrinking to the live ones.
        let mut v = vec![costream("off1", false, 0, "en")];
        v.push(costream("live1", true, 10, "en"));
        for i in 0..8 {
            v.push(costream(&format!("off{}", i + 2), false, 0, "en"));
        }
        v.push(costream("live2", true, 99, "en"));
        cap_and_group_streamers(&mut v);
        assert_eq!(v.len(), TFT_STREAMER_CAP, "fills up to the cap");
        let l = logins(&v);
        assert!(l.iter().any(|i| i == "live1") && l.iter().any(|i| i == "live2"));
        assert_eq!(v.iter().filter(|s| !s.live).count(), 6, "rest are offline");
    }

    #[test]
    fn cap_is_absolute_when_more_are_live_than_slots() {
        // 12 live, cap 8 ⇒ 8, keeping the most-watched.
        let mut v: Vec<StreamView> = (0..12u64)
            .map(|i| costream(&format!("live{i}"), true, i * 10, "en"))
            .collect();
        cap_and_group_streamers(&mut v);
        assert_eq!(v.len(), TFT_STREAMER_CAP, "overflow respects the cap");
        assert!(v.iter().all(|s| s.live));
        let l = logins(&v);
        assert!(l.iter().any(|i| i == "live11"), "keeps the most-watched");
        assert!(!l.iter().any(|i| i == "live0"), "drops the least-watched");
    }

    #[test]
    fn cap_keeps_live_over_offline_regardless_of_language_grouping() {
        // Grouping runs after the cap: an offline channel never displaces a live one.
        let mut v = vec![costream("zz_live", true, 5, "fr")];
        for i in 0..10 {
            v.push(costream(&format!("aa_off{i}"), false, 0, "en"));
        }
        cap_and_group_streamers(&mut v);
        assert_eq!(v.len(), TFT_STREAMER_CAP);
        assert!(
            logins(&v).iter().any(|i| i == "zz_live"),
            "the live channel survives the cap"
        );
    }

    #[test]
    fn cap_prefers_a_live_channel_with_no_viewers_over_offline_ones() {
        // The case the `live` sort key exists for: live-but-quiet ties with offline
        // on viewer count (both 0), so only the flag separates them. Sorting on
        // viewers alone would let the offline channels listed first take every slot.
        let mut v: Vec<StreamView> = (0..8)
            .map(|i| costream(&format!("off{i}"), false, 0, "en"))
            .collect();
        v.push(costream("quiet_live", true, 0, "en"));
        cap_and_group_streamers(&mut v);
        assert_eq!(v.len(), TFT_STREAMER_CAP);
        assert!(
            logins(&v).iter().any(|i| i == "quiet_live"),
            "a live channel with no viewers still makes the cut"
        );
    }

    #[test]
    fn cap_groups_survivors_by_language() {
        let mut v = vec![
            costream("a", false, 0, "fr"),
            costream("b", false, 0, "en"),
            costream("c", false, 0, "fr"),
            costream("d", false, 0, "es"),
        ];
        cap_and_group_streamers(&mut v);
        let langs: Vec<&str> = v.iter().map(|s| s.language.as_str()).collect();
        // Each language contiguous — not interleaved as the input was.
        let mut seen: Vec<&str> = Vec::new();
        for l in &langs {
            if seen.last() != Some(l) {
                assert!(!seen.contains(l), "language {l} is split across the list");
                seen.push(l);
            }
        }
    }

    #[test]
    fn cap_leaves_short_lists_alone() {
        let mut v = vec![costream("a", false, 0, "en"), costream("b", true, 1, "en")];
        cap_and_group_streamers(&mut v);
        assert_eq!(v.len(), 2, "under the cap ⇒ nothing dropped");
    }

    #[test]
    fn tft_cache_namespaces_covers_every_declared_cache() {
        // The third half of the `tft_caches!` guarantee. store/restore agree because
        // the macro writes both; the prune sweep and the boot-restore window read
        // this list, so it must enumerate the same caches. Declare a seventh cache
        // without adding it here and it would persist forever, unpruned — exactly
        // the drift the macro exists to prevent.
        assert_eq!(
            TFT_CACHE_NAMESPACES,
            [
                "tft_sheet",
                "tft_placements",
                "tft_standings",
                "tft_streamers",
                "tft_broadcasts",
                "tft_lobbies",
            ]
        );
    }

    #[test]
    fn retention_window_keeps_fresh_rows_and_drops_stale_ones() {
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        let days_ago = |n: i64| now - SignedDuration::from_hours(n * 24);
        assert!(
            within_retention(days_ago(1), 540, now),
            "yesterday is fresh"
        );
        assert!(
            within_retention(days_ago(539), 540, now),
            "just inside the window"
        );
        assert!(
            !within_retention(days_ago(541), 540, now),
            "just outside the window"
        );
        // 0 disables the window and keeps everything, matching db_cache_prune's
        // `retain_days <= 0` no-op — the two must agree, or boot would load rows the
        // prune sweep deletes (or vice versa).
        assert!(within_retention(days_ago(5000), 0, now), "0 disables");
        assert!(
            within_retention(days_ago(5000), -1, now),
            "negative disables"
        );
        // A row stamped in the future (clock skew) is not stale.
        assert!(within_retention(
            now + SignedDuration::from_hours(24),
            540,
            now
        ));
    }

    #[test]
    fn store_tft_caches_populates_every_declared_cache() {
        // The other half of the `tft_caches!` guarantee: the macro makes store and
        // restore agree, this pins that every declared cache is actually fed and
        // reachable through its accessor. Drop an entry from the list and it goes
        // empty here. (Feeding a cache from the wrong field is a type error — each
        // one holds a distinct type — so the compiler already covers that half.)
        let ev = "TFT Store Wiring Cup";
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        let data = crate::competetft::CompeteTournamentData {
            tournament: "Store Wiring Cup".to_string(),
            sessions: Vec::new(),
            sheet_url: "https://docs.google.com/spreadsheets/d/e/WIRED/pubhtml".to_string(),
            placements: vec![crate::types::TftPlacement {
                place: "1".to_string(),
                participant: "Winner".to_string(),
                prize: "$1".to_string(),
            }],
            standings: vec![crate::types::TftDayPanel {
                label: "Day 1".to_string(),
                standings: crate::types::TftStandings {
                    game_count: 1,
                    rows: Vec::new(),
                },
            }],
            streamers: vec![crate::types::TftStreamer {
                player: "Streamer".to_string(),
                url: "https://twitch.tv/streamer".to_string(),
                platform: "twitch".to_string(),
            }],
            broadcasts: vec![crate::types::TftBroadcast {
                label: "Official English Broadcast".to_string(),
                language: "en".to_string(),
                kind: crate::types::TftBroadcastKind::Regional,
                links: vec![("twitch".to_string(), "https://twitch.tv/tft".to_string())],
            }],
            lobbies: vec![crate::types::TftLobbyRound {
                label: "Day 1 \u{b7} Round 1".to_string(),
                lobbies: Vec::new(),
            }],
        };
        store_tft_caches(&data, ev, now);

        assert!(tft_sheet(ev).contains("/WIRED/"), "sheet_url -> TFT_SHEET");
        assert_eq!(
            tft_placements(ev).first().map(|p| p.participant.as_str()),
            Some("Winner"),
            "placements -> TFT_PLACEMENTS"
        );
        assert_eq!(
            tft_standings(ev).first().map(|p| p.label.as_str()),
            Some("Day 1"),
            "standings -> TFT_STANDINGS"
        );
        assert_eq!(
            tft_streamers(ev).first().map(|s| s.player.as_str()),
            Some("Streamer"),
            "streamers -> TFT_STREAMERS"
        );
        assert_eq!(
            tft_broadcasts(ev).first().map(|b| b.language.as_str()),
            Some("en"),
            "broadcasts -> TFT_BROADCASTS"
        );
        assert_eq!(tft_lobbies(ev).len(), 1, "lobbies -> TFT_LOBBIES");
    }

    #[test]
    fn tft_placements_refresh_keeps_the_latest_standings_tournament() {
        let event = "TFT Standings Freshness Fixture";
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        let mut data = crate::competetft::CompeteTournamentData {
            tournament: "Standings Freshness Fixture".into(),
            sessions: Vec::new(),
            placements: Vec::new(),
            standings: vec![crate::types::TftDayPanel {
                label: "Older standings".into(),
                standings: crate::types::TftStandings {
                    game_count: 1,
                    rows: Vec::new(),
                },
            }],
            streamers: Vec::new(),
            broadcasts: Vec::new(),
            lobbies: Vec::new(),
            sheet_url: String::new(),
        };
        apply_competetft(&data, "79001", now);
        data.standings[0].label = "Newer standings".into();
        apply_competetft(&data, "79002", now + SignedDuration::from_secs(1));
        data.standings.clear();
        data.placements.push(crate::types::TftPlacement {
            place: "1".into(),
            participant: "Winner".into(),
            prize: "$1".into(),
        });
        apply_competetft(&data, "79001", now + SignedDuration::from_secs(2));

        let (panels, id) = tft_standings_with_id(event);
        assert_eq!(id.as_deref(), Some("79002"));
        assert_eq!(panels[0].label, "Newer standings");
        let refreshed = tft_player_results("79001").unwrap();
        assert_eq!(refreshed.placements[0].participant, "Winner");
        assert_eq!(refreshed.standings[0].label, "Older standings");
    }

    #[test]
    fn store_tft_caches_leaves_existing_data_alone_when_a_poll_returns_nothing() {
        // An empty field is skipped, not stored: an off-broadcast poll that yields
        // no lobbies must not erase the ones already on the page.
        let ev = "TFT Empty Poll Cup";
        let now = "2026-07-13T00:00:00Z".parse::<Timestamp>().unwrap();
        let full = crate::competetft::CompeteTournamentData {
            tournament: "Empty Poll Cup".to_string(),
            sessions: Vec::new(),
            sheet_url: "https://docs.google.com/spreadsheets/d/e/KEEP/pubhtml".to_string(),
            placements: Vec::new(),
            standings: Vec::new(),
            streamers: vec![crate::types::TftStreamer {
                player: "Keep".to_string(),
                url: "https://twitch.tv/keep".to_string(),
                platform: "twitch".to_string(),
            }],
            broadcasts: Vec::new(),
            lobbies: Vec::new(),
        };
        store_tft_caches(&full, ev, now);
        let empty = crate::competetft::CompeteTournamentData {
            tournament: "Empty Poll Cup".to_string(),
            sessions: Vec::new(),
            sheet_url: String::new(),
            placements: Vec::new(),
            standings: Vec::new(),
            streamers: Vec::new(),
            broadcasts: Vec::new(),
            lobbies: Vec::new(),
        };
        store_tft_caches(&empty, ev, now);
        assert!(
            tft_sheet(ev).contains("/KEEP/"),
            "sheet survives an empty poll"
        );
        assert_eq!(
            tft_streamers(ev).len(),
            1,
            "streamers survive an empty poll"
        );
    }

    #[test]
    fn tft_sheet_resolves_by_exact_event_name() {
        // tft_sheet carries its own copy of the lookup (it holds a String, not a
        // Vec), so it needs its own coverage.
        TFT_SHEET
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                "TFT Sheet Lookup Cup".to_string(),
                "https://docs.google.com/spreadsheets/d/e/KEY/pubhtml".to_string(),
            );
        assert!(tft_sheet("TFT Sheet Lookup Cup").contains("/KEY/"));
        let exact = tft_sheet("TFT Sheet Lookup Cup: Some Set");
        assert!(exact.is_empty(), "{exact:?}");
        let other = tft_sheet("TFT Some Other Event");
        assert!(other.is_empty(), "{other:?}");
    }

    #[test]
    fn tft_sheet_defaults_empty() {
        let missing = tft_sheet("nope, never fetched");
        assert!(missing.is_empty(), "{missing:?}");
    }

    #[test]
    fn streamer_to_stream_converts_and_drops_linkless() {
        use crate::types::TftStreamer;
        let s = streamer_to_stream(&TftStreamer {
            player: "Dishsoap".into(),
            url: "https://twitch.tv/dishsoap".into(),
            platform: "twitch".into(),
        })
        .expect("a linked streamer converts");
        assert_eq!(s.url, "https://twitch.tv/dishsoap");
        assert_eq!(
            s.group, "costream",
            "a player stream is never the broadcast"
        );
        assert!(!s.official);
        assert!(
            !s.live,
            "live status is enrichment's job, not the conversion's"
        );

        // No link ⇒ nothing to show.
        assert!(
            streamer_to_stream(&TftStreamer {
                player: "Nolink".into(),
                url: "   ".into(),
                platform: "twitch".into(),
            })
            .is_none()
        );
    }

    #[test]
    fn discovery_merges_pins_and_excludes() {
        let evs = vec!["a".to_string(), "b".to_string()];
        // autodiscover on: feed ∪ pins ∖ exclude, order-preserved, deduped
        let got = competetft_discovery_ids(&evs, &["c".into()], &["b".into()], true);
        assert_eq!(got, vec!["a".to_string(), "c".to_string()]);
        // autodiscover off: pins only
        let got = competetft_discovery_ids(&evs, &["c".into()], &[], false);
        assert_eq!(got, vec!["c".to_string()]);
    }

    #[test]
    fn box_score_cache_evicts_oldest_over_cap() {
        let mk = |ms: i64| {
            let at = Timestamp::from_millisecond(ms).unwrap();
            CachedBoxScore::new(BoxScore::default(), at, false, false, false)
        };
        let mut m: HashMap<String, CachedBoxScore> = HashMap::new();
        // Fill to cap (3) with increasing fetch times.
        for ms in 1..=3 {
            insert_capped(&mut m, format!("k{ms}"), mk(ms), 3);
        }
        assert_eq!(m.len(), 3);
        // A fourth distinct key over cap evicts the oldest (k1, fetched_at = 1).
        insert_capped(&mut m, "k4".into(), mk(4), 3);
        assert_eq!(m.len(), 3, "stays at cap");
        assert!(!m.contains_key("k1"), "oldest evicted");
        assert!(m.contains_key("k4"), "newest inserted");
        assert!(
            m.contains_key("k2") && m.contains_key("k3"),
            "others retained"
        );
        // Re-inserting an existing key at cap updates in place, no eviction.
        insert_capped(&mut m, "k4".into(), mk(9), 3);
        assert_eq!(m.len(), 3, "in-place update does not evict");
    }

    #[test]
    fn has_box_score_skips_the_pwhl() {
        assert!(has_box_score(Sport::Nhl, 1, "NHL"));
        assert!(!has_box_score(Sport::Nhl, 1, crate::espn::PWHL.name));
        assert!(has_box_score(Sport::Mlb, 1, "MLB"));
    }

    fn cached(done: bool, errored: bool, age_secs: i64, now: Timestamp) -> CachedBoxScore {
        let started_at = now - SignedDuration::from_secs(age_secs);
        CachedBoxScore::new(BoxScore::default(), started_at, errored, done, false)
    }

    /// What [`box_score`] caches from a mid-game document, with the home score to
    /// tell copies apart.
    fn live_copy(home: &str, age_secs: i64, now: Timestamp) -> CachedBoxScore {
        let mut line = crate::types::LineScore::default();
        line.home.total = home.to_owned();
        let bs = BoxScore {
            line: Some(line),
            ..Default::default()
        };
        let started_at = now - SignedDuration::from_secs(age_secs);
        CachedBoxScore::new(bs, started_at, false, false, true)
    }

    fn home_score(bs: &BoxScore) -> Option<&str> {
        bs.line.as_ref().map(|l| l.home.total.as_str())
    }

    /// What [`box_score`] caches when its request fails.
    fn failed_copy(live: bool, age_secs: i64, now: Timestamp) -> CachedBoxScore {
        let started_at = now - SignedDuration::from_secs(age_secs);
        CachedBoxScore::new(
            after_failed_fetch(live, None),
            started_at,
            true,
            false,
            live,
        )
    }

    #[test]
    fn a_final_box_score_stays_fresh() {
        let now = Timestamp::now();
        assert!(box_score_fresh(
            &cached(true, false, 86_400, now),
            now,
            false
        ));
        assert!(box_score_fresh(
            &cached(true, false, 86_400, now),
            now,
            true
        ));
    }

    #[test]
    fn a_live_box_score_expires_after_the_live_window() {
        let now = Timestamp::now();
        assert!(box_score_fresh(&cached(false, false, 13, now), now, true));
        assert!(!box_score_fresh(&cached(false, false, 14, now), now, true));
        // The schedule already says Final but the feed hasn't caught up: still short.
        assert!(!box_score_fresh(&cached(false, false, 16, now), now, false));
    }

    /// Put `copies` in the cache in the order given, which is the order their
    /// requests finished in, and return the entry left.
    fn after_landing(copies: Vec<CachedBoxScore>) -> CachedBoxScore {
        let mut entries = HashMap::new();
        for c in copies {
            insert_capped(&mut entries, "nhl:1".to_owned(), c, 3);
        }
        entries.remove("nhl:1").unwrap()
    }

    #[test]
    fn a_slow_response_cannot_replace_one_requested_after_it() {
        let now = Timestamp::now();
        let got = after_landing(vec![live_copy("3", 1, now), live_copy("2", 9, now)]);
        assert_eq!(home_score(&got.bs), Some("3"));
        assert_eq!(got.fetched_at, now - SignedDuration::from_secs(1));

        // In order, the later one replaces the earlier.
        let got = after_landing(vec![live_copy("2", 9, now), live_copy("3", 1, now)]);
        assert_eq!(home_score(&got.bs), Some("3"));
    }

    #[test]
    fn a_slow_failure_cannot_blank_or_age_a_later_document() {
        let now = Timestamp::now();
        for live in [true, false] {
            let got = after_landing(vec![live_copy("3", 1, now), failed_copy(live, 9, now)]);
            assert_eq!(home_score(&got.bs), Some("3"));
            assert!(!got.errored);
            assert_eq!(got.fetched_at, now - SignedDuration::from_secs(1));
        }
    }

    #[test]
    fn a_failed_refetch_restarts_the_retry_clock_but_not_the_document_age() {
        let now = Timestamp::now();
        let kept = || vec![live_copy("3", 20, now), failed_copy(true, 1, now)];
        let got = after_landing(kept());
        assert!(box_score_fresh(&got, now, true), "backs off");
        assert!(!box_score_fresh(&got, now + LIVE_BOX_TTL, true), "retries");

        // Requested before the kept document, so refused.
        let mut copies = kept();
        copies.push(live_copy("2", 25, now));
        let got = after_landing(copies);
        assert_eq!(home_score(&got.bs), Some("3"));
        assert!(got.errored);

        // Requested after the kept document but before the failure, so taken.
        let mut copies = kept();
        copies.push(live_copy("4", 10, now));
        let got = after_landing(copies);
        assert_eq!(home_score(&got.bs), Some("4"));
        assert!(!got.errored);
    }

    #[test]
    fn a_failure_with_nothing_kept_does_not_block_a_slower_success() {
        let now = Timestamp::now();
        let got = after_landing(vec![failed_copy(true, 1, now), live_copy("3", 9, now)]);
        assert_eq!(home_score(&got.bs), Some("3"));
        assert!(!got.errored);
    }

    #[test]
    fn a_slow_final_response_replaces_a_later_live_one() {
        let now = Timestamp::now();
        let got = after_landing(vec![live_copy("3", 1, now), cached(true, false, 9, now)]);
        assert!(persist_box_score(&got));
    }

    #[test]
    fn a_reader_whose_response_was_refused_gets_the_cached_copy() {
        let now = Timestamp::now();
        let put = |c| cache_box_score("test:refused", c, Sport::Nhl, true);
        put(live_copy("3", 1, now));
        let served = put(live_copy("2", 9, now));
        assert_eq!(home_score(&served), Some("3"));
        assert!(served.pending);
    }

    #[test]
    fn a_racing_preliminary_fetch_cannot_unsettle_a_final_box_score() {
        let now = Timestamp::now();
        // Requested before the final one, then after it: a live document and a failure.
        for late in [
            live_copy("3", 9, now),
            live_copy("3", 1, now),
            failed_copy(true, 1, now),
            failed_copy(false, 1, now),
        ] {
            let got = after_landing(vec![cached(true, false, 5, now), late]);
            assert!(persist_box_score(&got));
            assert!(!served_box_score(&got, Sport::Nhl).pending);
        }
    }

    #[test]
    fn a_failed_fetch_during_the_final_transition_keeps_the_short_retry_window() {
        let now = Timestamp::now();
        let mut entries = HashMap::new();
        let key = "nhl:1".to_owned();
        insert_capped(&mut entries, key.clone(), cached(false, false, 40, now), 3);
        insert_capped(&mut entries, key.clone(), cached(false, true, 20, now), 3);
        assert!(!box_score_fresh(&entries[&key], now, false));
    }

    #[test]
    fn legacy_box_scores_are_only_used_if_the_refresh_fails() {
        let now = Timestamp::now();
        let row: StoredBoxScore<BoxScore> = serde_json::from_str(
            r#"{"timeline":[{"segment":"1","clock":"02:30","team":"SJS","kind":"goal","description":"Goal: Example"}]}"#,
        )
        .unwrap();
        assert!(!row.is_fresh(now, now));
        let fallback = after_failed_fetch(false, Some(&row.score));
        assert_eq!(fallback.timeline[0].clock, "02:30");
        assert!(after_failed_fetch(true, Some(&row.score)).unavailable);

        let current = StoredBoxScore {
            version: BOX_SCORE_VERSION,
            score: &row.score,
        };
        let json = serde_json::to_string(&current).unwrap();
        let restored: StoredBoxScore<BoxScore> = serde_json::from_str(&json).unwrap();
        assert!(restored.is_fresh(now, now));
        assert_eq!(restored.score, row.score);
    }

    #[test]
    fn an_errored_fetch_backs_off_briefly_while_live() {
        let now = Timestamp::now();
        assert!(!box_score_fresh(&cached(false, true, 16, now), now, true));
        assert!(box_score_fresh(&cached(false, true, 16, now), now, false));
        assert!(!box_score_fresh(
            &cached(false, true, 6 * 60, now),
            now,
            false
        ));
    }

    #[test]
    fn a_live_error_can_be_retried_on_the_next_client_tick() {
        let poll_started = Timestamp::now();
        let failed_at = poll_started + SignedDuration::from_millis(500);
        let next_poll = poll_started + SignedDuration::from_secs(15);
        let error = cached(false, true, 0, failed_at);

        assert!(!box_score_fresh(&error, next_poll, true));
    }

    #[test]
    fn a_failed_refetch_keeps_the_last_good_box_score() {
        let now = Timestamp::now();
        let good = || live_copy("3", 40, now);
        let failed = |live, age| failed_copy(live, age, now);
        let got = after_landing(vec![good(), failed(true, 20)]);
        assert_eq!(home_score(&got.bs), Some("3"));
        assert!(!got.bs.unavailable);
        // A copy already kept through one failure survives a second.
        let got = after_landing(vec![good(), failed(true, 20), failed(true, 0)]);
        assert_eq!(home_score(&got.bs), Some("3"));
        // Not live: an earlier copy is not revived.
        assert!(
            after_landing(vec![good(), failed(false, 20)])
                .bs
                .unavailable
        );
        let got = after_landing(vec![failed(true, 20), failed(true, 0)]);
        assert!(got.bs.unavailable);
        assert!(after_landing(vec![failed(true, 0)]).bs.unavailable);
    }

    #[test]
    fn only_a_final_box_score_is_written_to_the_db() {
        let now = Timestamp::now();
        assert!(persist_box_score(&cached(true, false, 0, now)));
        assert!(!persist_box_score(&cached(false, false, 0, now)));
        assert!(!persist_box_score(&cached(true, true, 0, now)));
        let mut unavailable = cached(true, false, 0, now);
        unavailable.bs.unavailable = true;
        assert!(!persist_box_score(&unavailable));
    }

    #[test]
    fn only_a_final_copy_is_served_settled() {
        let now = Timestamp::now();
        let nhl = crate::types::Sport::Nhl;
        assert!(!served_box_score(&cached(true, false, 0, now), nhl).pending);
        // Mid-game, or the schedule says Final before the feed does.
        assert!(served_box_score(&cached(false, false, 0, now), nhl).pending);
        // The last good copy kept through a failed refetch.
        let mut kept = cached(false, true, 0, now);
        kept.bs.line = Some(crate::types::LineScore::default());
        let served = served_box_score(&kept, nhl);
        assert!(served.pending);
        assert!(served.line.is_some());
        // The unavailable placeholder.
        let mut placeholder = cached(false, true, 0, now);
        placeholder.bs.unavailable = true;
        assert!(served_box_score(&placeholder, nhl).pending);
    }

    #[test]
    fn served_box_score_sets_the_regulation_per_sport() {
        use crate::types::Sport;
        let now = Timestamp::now();
        let mut with_line = cached(true, false, 0, now);
        with_line.bs.line = Some(crate::types::LineScore::default());
        for (sport, regulation) in [
            (Sport::Mlb, 9),
            (Sport::Nhl, 3),
            (Sport::Nba, 4),
            (Sport::Nfl, 4),
            (Sport::Soccer, 2),
        ] {
            let served = served_box_score(&with_line, sport);
            assert_eq!(served.line.unwrap().regulation, regulation);
        }
        let without = cached(true, false, 0, now);
        assert!(served_box_score(&without, Sport::Mlb).line.is_none());
    }

    #[test]
    fn has_box_score_covers_the_two_soccer_competitions() {
        assert!(has_box_score(Sport::Soccer, 1, "Premier League"));
        assert!(has_box_score(Sport::Soccer, 1, "World Cup"));
        assert!(!has_box_score(Sport::Soccer, 1, "MLS"));
    }

    #[test]
    fn source_link_pwhl_uses_the_league_schedule() {
        let s =
            match_source_link(Sport::Nhl, 401_935_191, crate::espn::PWHL.name, 0, None).unwrap();
        assert_eq!(s.url, "https://www.thepwhl.com/en/schedule");
        assert_eq!(s.label, "PWHL");
    }

    #[test]
    fn source_link_espn_sports_build_gamecast_urls() {
        for (sport, slug, league) in [(Sport::Nba, "nba", "NBA"), (Sport::Nfl, "nfl", "NFL")] {
            let s = match_source_link(sport, 401_688_573, league, 0, None).unwrap();
            assert_eq!(
                s.url,
                format!("https://www.espn.com/{slug}/game/_/gameId/401688573")
            );
            assert_eq!(s.label, "ESPN");
        }
    }

    #[test]
    fn source_link_nhl_builds_gamecenter_url() {
        let s = match_source_link(Sport::Nhl, 2_026_020_460, "NHL", 0, None).unwrap();
        assert_eq!(s.url, "https://www.nhl.com/gamecenter/2026020460");
        assert_eq!(s.label, "NHL");
    }

    #[test]
    fn source_link_mlb_builds_gameday_url() {
        let s = match_source_link(Sport::Mlb, 745_444, "MLB", 0, None).unwrap();
        assert_eq!(s.url, "https://www.mlb.com/gameday/745444");
        assert_eq!(s.label, "MLB");
    }

    #[test]
    fn source_link_zero_id_falls_back_to_event_page() {
        // id 0 (demo/fixtures) must NOT build a bogus per-game URL; NHL falls back to
        // the league page, labelled by host.
        let s = match_source_link(Sport::Nhl, 0, "NHL", 0, None).unwrap();
        assert_eq!(s.url, "https://www.nhl.com/scores");
        assert_eq!(s.label, "NHL");
    }

    #[test]
    fn source_link_esports_uses_official_then_liquipedia() {
        // An official URL from the source is used as-is, labelled by host.
        let s = match_source_link(
            Sport::Cs2,
            123,
            "IEM",
            0,
            Some("https://liquipedia.net/counterstrike/IEM_Cologne"),
        )
        .unwrap();
        assert_eq!(s.url, "https://liquipedia.net/counterstrike/IEM_Cologne");
        assert_eq!(s.label, "Liquipedia");
        // With no official URL, falls back to a Liquipedia search (still Liquipedia).
        let s2 = match_source_link(Sport::Cs2, 123, "IEM", 0, None).unwrap();
        assert!(s2.url.contains("liquipedia.net"), "got {}", s2.url);
        assert_eq!(s2.label, "Liquipedia");
    }

    #[test]
    fn source_link_motorsport_series_fallbacks() {
        let f1 = match_source_link(Sport::Motorsport, 0, "F1", 0, None).unwrap();
        assert!(f1.url.contains("formula1.com"), "got {}", f1.url);
        assert_eq!(f1.label, "Formula 1");
        let wrc = match_source_link(Sport::Motorsport, 0, "WRC", 0, None).unwrap();
        assert_eq!(wrc.label, "WRC");
        let wec = match_source_link(Sport::Motorsport, 0, "WEC", 0, None).unwrap();
        assert_eq!(wec.label, "WEC");
        let moto = match_source_link(Sport::Motorsport, 0, "MotoGP", 0, None).unwrap();
        assert!(moto.url.contains("motogp.com"), "got {}", moto.url);
        assert_eq!(moto.label, "MotoGP");
    }

    #[test]
    fn source_label_unknown_or_empty_is_none() {
        assert_eq!(source_label(""), None);
        assert_eq!(source_label("https://example.com/whatever"), None);
    }

    #[test]
    fn source_label_recognizes_wikipedia() {
        assert_eq!(
            source_label("https://en.wikipedia.org/wiki/2026_Madrid_Grand_Prix"),
            Some("Wikipedia")
        );
    }

    /// A WRC stage row (real start + venue tz) for the collapse test.
    fn wrc_stage(id: i64, label: &str, series: &str, begin: &str) -> NormalizedMatch {
        let mut m = NormalizedMatch::team_sport(
            id,
            Sport::Motorsport,
            "WRC",
            begin.parse::<Timestamp>().unwrap(),
            MatchStatus::Upcoming,
            NormalizedTeam {
                label: label.into(),
                name: String::new(),
                abbrev: String::new(),
                score: None,
            },
            NormalizedTeam {
                label: String::new(),
                name: String::new(),
                abbrev: String::new(),
                score: None,
            },
        );
        m.series_name = series.to_string();
        m.venue_tz = Some("Europe/Athens".to_string());
        m
    }

    #[test]
    fn collapse_folds_wrc_stages_into_per_day_rows() {
        let series = "EKO Acropolis Rally Greece 2026";
        let mut matches = vec![
            wrc_stage(101, "SS1 EKO SSS", series, "2026-06-25T16:02:00Z"),
            wrc_stage(102, "SS2 Bauxites", series, "2026-06-26T05:45:00Z"),
            wrc_stage(103, "SS3 Parnassos", series, "2026-06-26T06:48:00Z"),
            wrc_stage(104, "SS4 Stiri", series, "2026-06-27T04:51:00Z"),
            wrc_stage(105, "SS17 Wolf Power Stage", series, "2026-06-28T11:12:00Z"),
        ];
        // A different rally with no published timetable stays a date-only
        // placeholder and must pass through untouched.
        let mut placeholder = NormalizedMatch::team_sport(
            200,
            Sport::Motorsport,
            "WRC",
            "2026-07-16T12:00:00Z".parse().unwrap(),
            MatchStatus::Upcoming,
            NormalizedTeam {
                label: "Rally Estonia".into(),
                name: String::new(),
                abbrev: String::new(),
                score: None,
            },
            NormalizedTeam {
                label: String::new(),
                name: String::new(),
                abbrev: String::new(),
                score: None,
            },
        );
        placeholder.series_name = "Rally Estonia 2026".to_string();
        placeholder.date_only = true;
        matches.push(placeholder);
        // An F1 session shares the sport but must keep its own per-session row.
        let mut f1 = NormalizedMatch::team_sport(
            300,
            Sport::Motorsport,
            "F1",
            "2026-06-26T13:00:00Z".parse().unwrap(),
            MatchStatus::Upcoming,
            NormalizedTeam {
                label: "Race".into(),
                name: String::new(),
                abbrev: String::new(),
                score: None,
            },
            NormalizedTeam {
                label: String::new(),
                name: String::new(),
                abbrev: String::new(),
                score: None,
            },
        );
        f1.series_name = "Austrian Grand Prix 2026".to_string();
        f1.venue_tz = Some("Europe/Vienna".to_string());
        matches.push(f1);

        let tz = crate::feed::zone("Europe/Athens").unwrap();
        let now = "2026-06-20T00:00:00Z".parse::<Timestamp>().unwrap();
        let snap = Snapshot {
            matches,
            tft_starts: HashMap::new(),
            fetched_at: now,
            stale: false,
            using_fixture: false,
        };
        let views: Vec<MatchView> = snap
            .matches
            .iter()
            .map(|m| to_view(m, &tz, now, false))
            .collect();
        let out = collapse_wrc_days(views, &tz, &snap);

        // The five stages fold into four day rows (June 25–28), labelled Day 1..4
        // with the power-stage day flagged; the placeholder and F1 row survive — so
        // six rows in all, in start order.
        let labels: Vec<&str> = out.iter().map(|m| m.team_a.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Day 1",
                "Day 2",
                "Race",
                "Day 3",
                "Day 4 · Power Stage",
                "Rally Estonia"
            ]
        );
        // Each day row anchors at that day's first stage (Day 2 → SS2, not SS3).
        let day2 = out.iter().find(|m| m.team_a.label == "Day 2").unwrap();
        assert_eq!(
            day2.begin_at_ms,
            "2026-06-26T05:45:00Z"
                .parse::<Timestamp>()
                .unwrap()
                .as_millisecond()
        );
        // The collapsed rows keep a real venue-local clock (not the blank date-only
        // cell), while the untouched placeholder stays date-only.
        let day1_clock = &out
            .iter()
            .find(|m| m.team_a.label == "Day 1")
            .unwrap()
            .clock_label;
        assert!(!day1_clock.is_empty(), "{day1_clock:?}");
        let rally_clock = &out
            .iter()
            .find(|m| m.team_a.label == "Rally Estonia")
            .unwrap()
            .clock_label;
        assert!(rally_clock.is_empty(), "{rally_clock:?}");
    }

    #[test]
    fn collapse_numbers_the_days_of_a_rally_in_an_unmapped_country() {
        let series = "Rally Somewhere 2026";
        let mut matches: Vec<NormalizedMatch> = [
            wrc_stage(1, "SS1", series, "2026-06-25T16:00:00Z"),
            wrc_stage(2, "SS2", series, "2026-06-26T06:00:00Z"),
        ]
        .into_iter()
        .map(|mut m| {
            m.venue_tz = None;
            m
        })
        .collect();
        // The rally's placeholder, a day before its first stage, is not a day of it.
        let mut placeholder = wrc_stage(3, "Rally Somewhere", series, "2026-06-24T12:00:00Z");
        placeholder.date_only = true;
        matches.push(placeholder);
        let tz = TimeZone::UTC;
        let now = "2026-06-20T00:00:00Z".parse::<Timestamp>().unwrap();
        let snap = snapshot_from(matches, now);
        let views = snap
            .matches
            .iter()
            .map(|m| to_view(m, &tz, now, true))
            .collect();
        let rows: Vec<(String, String)> = collapse_wrc_days(views, &tz, &snap)
            .into_iter()
            .map(|m| (m.team_a.label, m.clock_label))
            .collect();
        assert_eq!(
            rows,
            [
                ("Rally Somewhere".to_string(), String::new()),
                ("Day 1".to_string(), "16:00".to_string()),
                ("Day 2".to_string(), "06:00".to_string())
            ]
        );
    }

    fn tft_session(id: i64, label: &str, series: &str, begin: &str) -> NormalizedMatch {
        let mut m = NormalizedMatch::team_sport(
            id,
            Sport::Tft,
            "TFT",
            begin.parse::<Timestamp>().unwrap(),
            MatchStatus::Upcoming,
            NormalizedTeam {
                label: label.into(),
                name: label.into(),
                abbrev: String::new(),
                score: None,
            },
            NormalizedTeam {
                label: String::new(),
                name: String::new(),
                abbrev: String::new(),
                score: None,
            },
        );
        m.series_name = series.into();
        m.league_url = Some(format!(
            "https://competetft.com/tournament/{}",
            series.replace(' ', "_")
        ));
        m
    }

    #[test]
    fn collapse_folds_tft_games_into_per_day_rows() {
        let swiss = "Space Gods Tacticians Crown - Swiss Stage";
        let finals = "Space Gods Tacticians Crown - Grand Finals";
        let vegas = "Vegas Open 2026 - Round 1";
        let matches = vec![
            tft_session(1, "Day 2 - Game 1", swiss, "2026-07-11T11:00:00Z"),
            tft_session(2, "Day 2 - Game 2", swiss, "2026-07-11T11:45:00Z"),
            tft_session(3, "Day 2 - Game 3", swiss, "2026-07-11T12:30:00Z"),
            tft_session(4, "Grand Finals - Game 1", finals, "2026-07-12T15:00:00Z"),
            tft_session(5, "Grand Finals - Game 2", finals, "2026-07-12T15:45:00Z"),
            // Multiple lobbies at once with no shared stage → ordinal-label fallback.
            tft_session(6, "Lobby A - Game 1", vegas, "2026-07-13T18:00:00Z"),
            tft_session(7, "Lobby B - Game 1", vegas, "2026-07-13T18:00:00Z"),
        ];
        let tz = crate::feed::zone("UTC").unwrap();
        let now = "2026-07-10T00:00:00Z".parse::<Timestamp>().unwrap();
        let snap = Snapshot {
            matches,
            tft_starts: HashMap::new(),
            fetched_at: now,
            stale: false,
            using_fixture: false,
        };
        let views: Vec<MatchView> = snap
            .matches
            .iter()
            .map(|m| to_view(m, &tz, now, false))
            .collect();
        let out = collapse_tft_days(views, &tz, &snap);

        // 7 games → 3 collapsed day rows: shared-prefix labels for Swiss/Finals,
        // ordinal fallback for the multi-lobby day.
        let labels: Vec<&str> = out.iter().map(|m| m.team_a.label.as_str()).collect();
        assert_eq!(labels, ["Day 2", "Grand Finals", "Day 1"]);
        // The Swiss day row anchors at its first game and links to that day.
        let d2 = out.iter().find(|m| m.team_a.label == "Day 2").unwrap();
        assert_eq!(
            d2.begin_at_ms,
            "2026-07-11T11:00:00Z"
                .parse::<Timestamp>()
                .unwrap()
                .as_millisecond()
        );
        let href = d2.row_href.as_deref().unwrap();
        assert!(href.starts_with("/event/tft/"), "got {href}");
        assert!(href.ends_with("#day-2026-07-11"), "got {href}");
    }

    /// A `tft_session` carrying a stream, with an explicit status — the shape
    /// `focus_stream_match` ranks over.
    fn streamed_session(
        id: i64,
        series: &str,
        begin: &str,
        status: MatchStatus,
    ) -> NormalizedMatch {
        let mut m = tft_session(id, "Game", series, begin);
        m.status = status;
        m.streams = vec![StreamView {
            url: "https://twitch.tv/tft".into(),
            ..Default::default()
        }];
        m
    }

    #[test]
    fn focus_stream_match_ranks_live_over_upcoming_over_finished() {
        let series = "Space Gods Tacticians Crown - Swiss Stage";
        let ev = format!("TFT {series}");
        let finished_old =
            streamed_session(1, series, "2026-07-11T11:00:00Z", MatchStatus::Finished);
        let finished_new =
            streamed_session(2, series, "2026-07-11T14:00:00Z", MatchStatus::Finished);
        let upcoming_soon =
            streamed_session(3, series, "2026-07-12T11:00:00Z", MatchStatus::Upcoming);
        let upcoming_late =
            streamed_session(4, series, "2026-07-12T15:00:00Z", MatchStatus::Upcoming);
        let live = streamed_session(5, series, "2026-07-11T13:00:00Z", MatchStatus::Live);

        // A live session wins outright, whatever else is around it.
        let all = vec![
            finished_old.clone(),
            finished_new.clone(),
            upcoming_soon.clone(),
            upcoming_late.clone(),
            live,
        ];
        assert_eq!(
            focus_stream_match(&all, Some(Sport::Tft), &ev),
            Some((Sport::Tft, 5))
        );

        // No live → the soonest upcoming session.
        let no_live = vec![finished_new.clone(), upcoming_late, upcoming_soon];
        assert_eq!(
            focus_stream_match(&no_live, Some(Sport::Tft), &ev),
            Some((Sport::Tft, 3))
        );

        // Only finished → the most recent one.
        let done = vec![finished_old, finished_new];
        assert_eq!(
            focus_stream_match(&done, Some(Sport::Tft), &ev),
            Some((Sport::Tft, 2))
        );
    }

    #[test]
    fn focus_stream_match_skips_streamless_canceled_and_other_events() {
        let series = "Space Gods Tacticians Crown - Swiss Stage";
        let ev = format!("TFT {series}");
        // Live, but no streams parsed yet → skipped in favour of a streamed match.
        let mut live_no_streams = tft_session(1, "Game", series, "2026-07-11T13:00:00Z");
        live_no_streams.status = MatchStatus::Live;
        let upcoming = streamed_session(2, series, "2026-07-12T13:00:00Z", MatchStatus::Upcoming);
        assert_eq!(
            focus_stream_match(
                &[live_no_streams.clone(), upcoming.clone()],
                Some(Sport::Tft),
                &ev
            ),
            Some((Sport::Tft, 2)),
        );

        // A canceled session never qualifies, even with streams.
        let mut canceled =
            streamed_session(3, series, "2026-07-12T13:00:00Z", MatchStatus::Canceled);
        canceled.id = 3;
        assert_eq!(
            focus_stream_match(&[live_no_streams.clone(), canceled], Some(Sport::Tft), &ev),
            None,
        );

        // Wrong event, and a streamless-only event, both yield nothing.
        assert_eq!(
            focus_stream_match(&[upcoming], Some(Sport::Tft), "TFT Other Event"),
            None
        );
        assert_eq!(
            focus_stream_match(&[live_no_streams], Some(Sport::Tft), &ev),
            None
        );
    }

    /// A subscription scope is identified by its game as well as its name. Event,
    /// league and team names all repeat across games, so a name-only scope arms
    /// one game's subscription with another game's matches.
    #[test]
    fn scope_matches_separates_scopes_two_sports_share() {
        let mut cs2 = at(Timestamp::now(), MatchStatus::Upcoming);
        cs2.sport = Sport::Cs2;
        cs2.league = "Esports World Cup".into();
        cs2.series_name = "2026".into();
        cs2.team_a.name = "G2 Esports".into();
        let mut lol = cs2.clone();
        lol.sport = Sport::Lol;

        let ev = "Esports World Cup 2026";
        // The event scope: each game's subscription sees only its own matches.
        assert!(scope_matches(&cs2, "event", "cs2", ev));
        assert!(!scope_matches(&lol, "event", "cs2", ev));
        assert!(scope_matches(&lol, "event", "lol", ev));

        // The league and team scopes collide the same way — "Esports World Cup"
        // is a league name, and G2 fields a roster in both games.
        assert!(scope_matches(&cs2, "league", "cs2", "Esports World Cup"));
        assert!(!scope_matches(&lol, "league", "cs2", "Esports World Cup"));
        assert!(scope_matches(&cs2, "team", "cs2", "G2 Esports"));
        assert!(!scope_matches(&lol, "team", "cs2", "G2 Esports"));

        // A whole-sport scope names its game in `value`; the sport column is
        // redundant there and must not double-filter it away.
        assert!(scope_matches(&lol, "sport", "", "lol"));
        assert!(!scope_matches(&lol, "sport", "", "cs2"));

        // An empty sport matches any — rows written before scopes carried one.
        assert!(scope_matches(&cs2, "event", "", ev));
        assert!(scope_matches(&lol, "event", "", ev));

        // An unknown kind never matches.
        assert!(!scope_matches(&cs2, "bogus", "cs2", ev));
    }

    /// CS2 and LoL both run an "Esports World Cup 2026". The event page asks by
    /// sport, so each game's page surfaces its own stream — not whichever edition
    /// happened to rank first. A `None` sport keeps the old name-only behaviour
    /// for links that carry no usable slug.
    #[test]
    fn focus_stream_match_scopes_an_event_name_two_sports_share() {
        let ev = "Esports World Cup 2026";
        let ewc = |id: i64, sport: Sport, begin: &str, status: MatchStatus| {
            let mut m = streamed_session(id, "2026", begin, status);
            m.sport = sport;
            m.league = "Esports World Cup".into();
            m
        };
        // LoL's edition is over; CS2's has not started.
        let lol = ewc(1, Sport::Lol, "2026-07-19T12:30:00Z", MatchStatus::Finished);
        let cs2 = ewc(2, Sport::Cs2, "2026-08-12T15:00:00Z", MatchStatus::Upcoming);
        let all = vec![lol, cs2];

        assert_eq!(
            focus_stream_match(&all, Some(Sport::Cs2), ev),
            Some((Sport::Cs2, 2)),
            "the CS2 page must not fall through to LoL's finished edition",
        );
        assert_eq!(
            focus_stream_match(&all, Some(Sport::Lol), ev),
            Some((Sport::Lol, 1)),
        );
        // Neither game's edition exists under a third sport.
        assert_eq!(focus_stream_match(&all, Some(Sport::Tft), ev), None);
        // Unscoped, the ranking still applies across both (upcoming beats finished).
        assert_eq!(focus_stream_match(&all, None, ev), Some((Sport::Cs2, 2)));
    }

    fn at(begin: Timestamp, status: MatchStatus) -> NormalizedMatch {
        NormalizedMatch {
            id: 1,
            sport: Sport::Cs2,
            league: "X".into(),
            league_url: None,
            series_name: String::new(),
            tier: "S".into(),
            begin_at: begin,
            status,
            best_of: Some(3),
            team_a: NormalizedTeam {
                label: "A".into(),
                name: "A".into(),
                score: None,
                abbrev: String::new(),
            },
            team_b: NormalizedTeam {
                label: "B".into(),
                name: "B".into(),
                score: None,
                abbrev: String::new(),
            },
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

    #[test]
    fn reconcile_wrc_keeps_finished_stages_and_drops_superseded_placeholders() {
        use crate::types::MotorResultRef;
        let now = Timestamp::now();
        let wrc = |id: i64, event: &str, session: &str| {
            let mut m = at(now, MatchStatus::Finished);
            m.id = id;
            m.sport = Sport::Motorsport;
            m.league = "WRC".into();
            m.motor_result_ref = Some(MotorResultRef {
                series: "WRC".into(),
                event_id: event.into(),
                session_id: session.into(),
            });
            m
        };
        // Rally A finished a previous poll — its stages are cached, not re-fetched.
        let prev = vec![wrc(11, "A", "a1"), wrc(12, "A", "a2")];
        // This poll: A's date-only placeholder is back in the feed, rally B is the
        // active one (expanded into stages), rally C is an untouched upcoming
        // placeholder, plus a non-WRC row the replace must never touch.
        let mut fresh = vec![
            wrc(10, "A", ""),
            wrc(21, "B", "b1"),
            wrc(22, "B", "b2"),
            wrc(30, "C", ""),
        ];
        let mut other = at(now, MatchStatus::Upcoming);
        other.id = 99;
        other.league = "F1".into();
        fresh.push(other);

        let keep = reconcile_wrc(&mut fresh, &prev);

        // A's superseded placeholder (10) is pruned from the upsert set; B's
        // stages, C's placeholder, and the non-WRC row survive.
        let fresh_ids: std::collections::HashSet<i64> = fresh.iter().map(|m| m.id).collect();
        assert_eq!(fresh_ids, std::collections::HashSet::from([21, 22, 30, 99]));
        // The keep-set carries A's finished stages (11, 12) forward alongside this
        // poll's WRC rows (21, 22, 30) — not the dropped placeholder (10), and not
        // the F1 row (99), a league this replace doesn't scope.
        let keep_set: std::collections::HashSet<i64> = keep.into_iter().collect();
        assert_eq!(
            keep_set,
            std::collections::HashSet::from([11, 12, 21, 22, 30])
        );
    }

    #[test]
    fn active_window_detection() {
        let now = Timestamp::now();
        let grace = SignedDuration::from_hours(5);
        let lead = SignedDuration::from_mins(15);
        let active = |m: NormalizedMatch| is_active_window(&[m], now, grace, lead);

        assert!(
            !is_active_window(&[], now, grace, lead),
            "nothing scheduled"
        );
        assert!(
            active(at(
                now - SignedDuration::from_hours(1),
                MatchStatus::Upcoming
            )),
            "started 1h ago, not finished => live"
        );
        assert!(
            !active(at(
                now - SignedDuration::from_hours(1),
                MatchStatus::Finished
            )),
            "finished match is not active"
        );
        assert!(
            !active(at(
                now - SignedDuration::from_hours(6),
                MatchStatus::Upcoming
            )),
            "started 6h ago => past grace, assume over"
        );
        assert!(
            active(at(
                now + SignedDuration::from_mins(10),
                MatchStatus::Upcoming
            )),
            "starts in 10 min => imminent"
        );
        assert!(
            !active(at(
                now + SignedDuration::from_hours(2),
                MatchStatus::Upcoming
            )),
            "starts in 2h => not yet active"
        );
    }

    #[test]
    fn time_label_24h_and_12h() {
        let t = |h, mi| jiff::civil::time(h, mi, 0, 0);
        assert_eq!(time_label(t(18, 30), true), "18:30");
        // Single-hour 12h times are left-padded with a figure space (U+2007).
        assert_eq!(time_label(t(18, 30), false), "\u{2007}6:30 PM");
        assert_eq!(time_label(t(0, 5), true), "00:05");
        assert_eq!(time_label(t(0, 5), false), "12:05 AM");
        assert_eq!(time_label(t(12, 0), false), "12:00 PM");
    }

    #[test]
    fn next_poll_is_active_only_when_the_snapshot_has_something_on() {
        let now = Timestamp::now();
        let (fast, slow) = (
            std::time::Duration::from_secs(60),
            std::time::Duration::from_mins(20),
        );
        // A restart onto a stale cache: nothing current in the snapshot.
        assert_eq!(next_poll(&[], now, fast, slow), (false, slow));
        // The same cycle after its fetch landed a live game.
        let live = at(now - SignedDuration::from_mins(30), MatchStatus::Live);
        assert_eq!(next_poll(&[live], now, fast, slow), (true, fast));
        let soon = at(now + SignedDuration::from_mins(10), MatchStatus::Upcoming);
        assert_eq!(next_poll(&[soon], now, fast, slow), (true, fast));
    }

    #[test]
    fn effective_status_live_heuristic() {
        let now = Timestamp::now();
        let mut m = at(now - SignedDuration::from_hours(1), MatchStatus::Upcoming);
        // Started recently, still inside the live grace → treated as Live.
        assert_eq!(effective_status(&m, now), MatchStatus::Live);
        // Just inside the grace window → still Live.
        m.begin_at = now - LIVE_GRACE + SignedDuration::from_mins(1);
        assert_eq!(effective_status(&m, now), MatchStatus::Live);
        // Past the grace window with no finished signal → assume over, rather
        // than a permanent fake "LIVE" on a match that ended hours ago.
        m.begin_at = now - LIVE_GRACE - SignedDuration::from_mins(1);
        assert_eq!(effective_status(&m, now), MatchStatus::Finished);
        // Not started yet → unchanged.
        m.begin_at = now + SignedDuration::from_hours(1);
        assert_eq!(effective_status(&m, now), MatchStatus::Upcoming);
        // A real finished status is always preserved.
        m.status = MatchStatus::Finished;
        m.begin_at = now - SignedDuration::from_hours(1);
        assert_eq!(effective_status(&m, now), MatchStatus::Finished);
    }

    #[test]
    fn effective_status_never_infers_a_date_only_row_live() {
        let noon = "2026-01-22T12:00:00Z".parse::<Timestamp>().unwrap();
        let mut m = at(noon, MatchStatus::Upcoming);
        m.date_only = true;
        let status = |m: &NormalizedMatch, now: &str| effective_status(m, now.parse().unwrap());
        assert_eq!(status(&m, "2026-01-22T13:00:00Z"), MatchStatus::Upcoming);
        // 23:59 on the row's date at UTC−10, then midnight there.
        assert_eq!(status(&m, "2026-01-23T09:59:00Z"), MatchStatus::Upcoming);
        assert_eq!(status(&m, "2026-01-23T10:00:00Z"), MatchStatus::Finished);
        // A source that reports it live is believed.
        m.status = MatchStatus::Live;
        assert_eq!(status(&m, "2026-01-22T13:00:00Z"), MatchStatus::Live);
    }

    #[test]
    fn to_view_only_shows_scores_when_finished() {
        let now = Timestamp::now();
        let mut fin = at(now - SignedDuration::from_hours(2), MatchStatus::Finished);
        fin.team_a.score = Some(2);
        fin.team_b.score = Some(1);
        let v = to_view(&fin, &TimeZone::UTC, now, true);
        assert_eq!(v.team_a.score, Some(2));
        assert!(v.team_a.winner && !v.team_b.winner);

        // Placeholder 0-0 on an unplayed match must be hidden.
        let mut up = at(now + SignedDuration::from_hours(2), MatchStatus::Upcoming);
        up.team_a.score = Some(0);
        up.team_b.score = Some(0);
        let v = to_view(&up, &TimeZone::UTC, now, true);
        assert_eq!(v.team_a.score, None);
        assert_eq!(v.team_b.score, None);
    }

    #[test]
    fn to_view_hides_placeholder_zero_zero_on_finished() {
        let now = Timestamp::now();
        // A match marked finished but still at PandaScore's 0-0 placeholder (the
        // assume-over heuristic, or a result we haven't fetched yet) must not
        // render a fake "0 - 0" final with no winner.
        let mut fin = at(now - SignedDuration::from_hours(8), MatchStatus::Finished);
        fin.team_a.score = Some(0);
        fin.team_b.score = Some(0);
        let v = to_view(&fin, &TimeZone::UTC, now, true);
        assert_eq!(v.team_a.score, None);
        assert_eq!(v.team_b.score, None);
        assert!(!v.team_a.winner && !v.team_b.winner);
    }

    #[test]
    fn to_view_keeps_zero_zero_soccer_draw() {
        let now = Timestamp::now();
        // A traditional sport the source itself marked finished can legitimately
        // end 0-0 (a soccer draw) — unlike an esports Bo-X, that's the real
        // result and must render "0 - 0", not blank.
        let mut draw = at(now - SignedDuration::from_hours(2), MatchStatus::Finished);
        draw.sport = Sport::Soccer;
        draw.team_a.score = Some(0);
        draw.team_b.score = Some(0);
        let v = to_view(&draw, &TimeZone::UTC, now, true);
        assert_eq!(v.team_a.score, Some(0));
        assert_eq!(v.team_b.score, Some(0));
        // A draw has no winner.
        assert!(!v.team_a.winner && !v.team_b.winner);
    }

    #[test]
    fn to_view_shows_live_scores_only_when_nonzero() {
        let now = Timestamp::now();
        // A live match with a real partial score: shown, but no winner yet.
        let mut live = at(now - SignedDuration::from_mins(10), MatchStatus::Live);
        live.team_a.score = Some(1);
        live.team_b.score = Some(0);
        let v = to_view(&live, &TimeZone::UTC, now, true);
        assert_eq!(v.team_a.score, Some(1));
        assert!(!v.team_a.winner && !v.team_b.winner, "no winner mid-match");

        // A live match still at the 0-0 placeholder stays hidden.
        let mut live0 = at(now - SignedDuration::from_mins(10), MatchStatus::Live);
        live0.team_a.score = Some(0);
        live0.team_b.score = Some(0);
        let v = to_view(&live0, &TimeZone::UTC, now, true);
        assert_eq!(v.team_a.score, None);
    }

    #[test]
    fn to_view_keeps_zero_zero_on_a_live_traditional_game() {
        let now = Timestamp::now();
        // Unlike PandaScore's placeholder, a scoreless first period is a real
        // score the source reported — and it's what makes the row revealable.
        let mut live = at(now - SignedDuration::from_mins(10), MatchStatus::Live);
        live.sport = Sport::Nhl;
        live.team_a.score = Some(0);
        live.team_b.score = Some(0);
        let v = to_view(&live, &TimeZone::UTC, now, true);
        assert_eq!((v.team_a.score, v.team_b.score), (Some(0), Some(0)));
    }

    #[test]
    fn to_view_carries_live_detail_only_while_live() {
        let now = Timestamp::now();
        let mut m = at(now - SignedDuration::from_mins(30), MatchStatus::Live);
        m.sport = Sport::Nfl;
        m.live_detail = "Q2 4:08".to_string();
        assert_eq!(
            to_view(&m, &TimeZone::UTC, now, true).live_detail,
            "Q2 4:08"
        );
        m.status = MatchStatus::Finished;
        assert_eq!(to_view(&m, &TimeZone::UTC, now, true).live_detail, "");
    }

    #[test]
    fn group_days_buckets_by_day_then_league() {
        let ms = |h| {
            TimeZone::UTC
                .to_timestamp(jiff::civil::date(2026, 6, 21).at(h, 0, 0, 0))
                .unwrap()
                .as_millisecond()
        };
        let day2 = TimeZone::UTC
            .to_timestamp(jiff::civil::date(2026, 6, 22).at(1, 0, 0, 0))
            .unwrap()
            .as_millisecond();
        let mk = |at_ms: i64, league: &str, bo: &str| MatchView {
            id: at_ms,
            sport: Sport::Lol,
            league: league.into(),
            series_name: String::new(),
            status: MatchStatus::Upcoming,
            clock_label: String::new(),
            date_label: String::new(),
            venue_label: String::new(),
            venue_name: String::new(),
            venue_location: String::new(),
            best_of: bo.into(),
            team_a: TeamView {
                label: "A".into(),
                name: "A".into(),
                score: None,
                winner: false,
                logo: String::new(),
                abbrev: String::new(),
            },
            team_b: TeamView {
                label: "B".into(),
                name: "B".into(),
                score: None,
                winner: false,
                logo: String::new(),
                abbrev: String::new(),
            },
            league_url: String::new(),
            begin_at_ms: at_ms,
            row_href: None,
            live_detail: String::new(),
        };
        let views = vec![
            mk(ms(1), "LCK", "Bo3"),
            mk(ms(2), "LEC", "Bo3"),
            mk(ms(3), "LCK", "Bo5"),
            mk(day2, "LCK", "Bo3"),
        ];
        let days = group_days(views, &TimeZone::UTC);
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].leagues.len(), 2);
        assert_eq!(days[0].leagues[0].league, "LCK");
        assert_eq!(days[0].leagues[0].matches.len(), 2);
        assert_eq!(days[0].leagues[0].bo, None, "mixed Bo3/Bo5 => no header bo");
        assert_eq!(days[0].leagues[1].league, "LEC");
        assert_eq!(days[0].leagues[1].bo, Some("Bo3".to_string()));
        assert_eq!(days[1].leagues[0].bo, Some("Bo3".to_string()));
    }

    /// Two games can run an edition under one name — CS2 and LoL both play an
    /// "Esports World Cup 2026" — so the day grouping keys on the sport as well
    /// as the edition. Without it the two schedules merge into one block under a
    /// single header, pointing at whichever game's event page sorted first.
    #[test]
    fn group_days_splits_one_event_name_shared_by_two_sports() {
        let ms = |h| {
            TimeZone::UTC
                .to_timestamp(jiff::civil::date(2026, 8, 12).at(h, 0, 0, 0))
                .unwrap()
                .as_millisecond()
        };
        let mk = |at_ms: i64, sport: Sport| MatchView {
            sport,
            league: "Esports World Cup".into(),
            series_name: "2026".into(),
            ..chain_view(at_ms, "Esports World Cup")
        };
        let days = group_days(
            vec![mk(ms(1), Sport::Cs2), mk(ms(2), Sport::Lol)],
            &TimeZone::UTC,
        );
        assert_eq!(days.len(), 1);
        assert_eq!(
            days[0].leagues.len(),
            2,
            "CS2 and LoL editions of one event name must not share a group",
        );
        let sports: Vec<Sport> = days[0]
            .leagues
            .iter()
            .filter_map(|lg| lg.matches.first().map(|m| m.sport))
            .collect();
        assert_eq!(sports, vec![Sport::Cs2, Sport::Lol]);
    }

    /// A minimal LoL view at `at_ms` for the day-grouping tests.
    fn chain_view(at_ms: i64, league: &str) -> MatchView {
        MatchView {
            id: at_ms,
            sport: Sport::Lol,
            league: league.into(),
            series_name: String::new(),
            status: MatchStatus::Upcoming,
            clock_label: String::new(),
            date_label: String::new(),
            venue_label: String::new(),
            venue_name: String::new(),
            venue_location: String::new(),
            best_of: "Bo3".into(),
            team_a: TeamView {
                label: "A".into(),
                name: "A".into(),
                score: None,
                winner: false,
                logo: String::new(),
                abbrev: String::new(),
            },
            team_b: TeamView {
                label: "B".into(),
                name: "B".into(),
                score: None,
                winner: false,
                logo: String::new(),
                abbrev: String::new(),
            },
            league_url: String::new(),
            begin_at_ms: at_ms,
            row_href: None,
            live_detail: String::new(),
        }
    }

    #[test]
    fn group_chains_merges_a_slate_across_midnight() {
        // MSI-style: an evening match then one ~5h later past midnight (the same
        // broadcast block) chain into one group; the next evening, a real overnight
        // gap away, is a fresh group.
        let at = |d, h| {
            TimeZone::UTC
                .to_timestamp(jiff::civil::date(2026, 7, d).at(h, 0, 0, 0))
                .unwrap()
                .as_millisecond()
        };
        let views = vec![
            chain_view(at(3, 20), "MSI"), // Fri 8pm
            chain_view(at(4, 1), "MSI"),  // Sat 1am (5h later, crosses midnight)
            chain_view(at(4, 20), "MSI"), // Sat 8pm (19h later)
        ];
        let days = group_chains(views, &TimeZone::UTC);
        assert_eq!(
            days.len(),
            2,
            "the 8pm+1am slate is one group; next evening another"
        );
        assert_eq!(days[0].leagues[0].matches.len(), 2);
        assert_eq!(
            days[0].day_key, "2026-07-03",
            "keyed on the chain's start date"
        );
        assert_eq!(days[0].day_label, "Friday–Saturday, July 3–4");
        assert_eq!(days[0].last_day_key.as_deref(), Some("2026-07-04"));
        assert_eq!(days[1].last_day_key, None);
        assert_eq!(days[1].leagues[0].matches.len(), 1);
        assert_eq!(days[1].day_label, "Saturday, July 4");
    }

    #[test]
    fn group_chains_splits_a_real_overnight_break_and_leaves_group_days_alone() {
        let at = |d, h| {
            TimeZone::UTC
                .to_timestamp(jiff::civil::date(2026, 7, d).at(h, 0, 0, 0))
                .unwrap()
                .as_millisecond()
        };
        // Two evenings ~24h apart stay separate even when chaining.
        let evenings = vec![chain_view(at(3, 20), "X"), chain_view(at(4, 20), "X")];
        assert_eq!(
            group_chains(evenings, &TimeZone::UTC).len(),
            2,
            "24h apart => separate days"
        );
        // A 3h cross-midnight pair: group_days splits at midnight (unchanged), while
        // group_chains keeps it as one night.
        let across = vec![chain_view(at(3, 22), "X"), chain_view(at(4, 1), "X")];
        assert_eq!(
            group_days(across.clone(), &TimeZone::UTC).len(),
            2,
            "calendar-day grouping still splits at midnight"
        );
        assert_eq!(
            group_chains(across, &TimeZone::UTC).len(),
            1,
            "chaining keeps them together"
        );
    }

    #[test]
    fn group_days_keeps_each_game_together() {
        let ms = |h| {
            TimeZone::UTC
                .to_timestamp(jiff::civil::date(2026, 6, 21).at(h, 0, 0, 0))
                .unwrap()
                .as_millisecond()
        };
        let mk = |at_ms: i64, sport: Sport, league: &str| MatchView {
            id: at_ms,
            sport,
            league: league.into(),
            series_name: String::new(),
            status: MatchStatus::Upcoming,
            clock_label: String::new(),
            date_label: String::new(),
            venue_label: String::new(),
            venue_name: String::new(),
            venue_location: String::new(),
            best_of: "Bo3".into(),
            team_a: TeamView {
                label: "A".into(),
                name: "A".into(),
                score: None,
                winner: false,
                logo: String::new(),
                abbrev: String::new(),
            },
            team_b: TeamView {
                label: "B".into(),
                name: "B".into(),
                score: None,
                winner: false,
                logo: String::new(),
                abbrev: String::new(),
            },
            league_url: String::new(),
            begin_at_ms: at_ms,
            row_href: None,
            live_detail: String::new(),
        };
        // Interleaved by time: LoL, CS2, LoL, CS2.
        let views = vec![
            mk(ms(1), Sport::Lol, "LCK"),
            mk(ms(2), Sport::Cs2, "IEM"),
            mk(ms(3), Sport::Lol, "LEC"),
            mk(ms(4), Sport::Cs2, "BLAST"),
        ];
        let days = group_days(views, &TimeZone::UTC);
        let order: Vec<&str> = days[0].leagues.iter().map(|l| l.league.as_str()).collect();
        // CS2 events first (time order), then LoL events.
        assert_eq!(order, vec!["IEM", "BLAST", "LCK", "LEC"]);
    }

    #[test]
    fn group_days_splits_editions_of_one_league() {
        let ms = |h| {
            TimeZone::UTC
                .to_timestamp(jiff::civil::date(2026, 6, 21).at(h, 0, 0, 0))
                .unwrap()
                .as_millisecond()
        };
        let mk = |at_ms: i64, series: &str| MatchView {
            id: at_ms,
            sport: Sport::Cs2,
            league: "IEM".into(),
            series_name: series.into(),
            status: MatchStatus::Upcoming,
            clock_label: String::new(),
            date_label: String::new(),
            venue_label: String::new(),
            venue_name: String::new(),
            venue_location: String::new(),
            best_of: "Bo3".into(),
            team_a: TeamView {
                label: "A".into(),
                name: "A".into(),
                score: None,
                winner: false,
                logo: String::new(),
                abbrev: String::new(),
            },
            team_b: TeamView {
                label: "B".into(),
                name: "B".into(),
                score: None,
                winner: false,
                logo: String::new(),
                abbrev: String::new(),
            },
            league_url: String::new(),
            begin_at_ms: at_ms,
            row_href: None,
            live_detail: String::new(),
        };
        let views = vec![
            mk(ms(1), "Cologne Major"),
            mk(ms(2), "Katowice"),
            mk(ms(3), "Cologne Major"),
        ];
        let days = group_days(views, &TimeZone::UTC);
        assert_eq!(days.len(), 1);
        // Same league, two editions => two groups (one per edition).
        assert_eq!(days[0].leagues.len(), 2);
        let cologne = days[0]
            .leagues
            .iter()
            .find(|l| l.series_name == "Cologne Major")
            .expect("Cologne group");
        assert_eq!(cologne.matches.len(), 2, "both Cologne matches grouped");
        assert_eq!(
            crate::types::full_event_name(&cologne.league, &cologne.series_name),
            "IEM Cologne Major"
        );
    }

    /// Fisher-Yates driven by a fixed xorshift seed, so the "random" order is the
    /// same on every run.
    fn shuffled<T>(mut v: Vec<T>, mut seed: u64) -> Vec<T> {
        for i in (1..v.len()).rev() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let j = seed % u64::try_from(i + 1).unwrap();
            v.swap(i, usize::try_from(j).unwrap());
        }
        v
    }

    /// The day collapse leaves rows unsorted when it has nothing to fold, so the
    /// homepage's order rests on the day grouping alone. Checked with a rally and
    /// TFT sessions to fold, and with neither in view.
    #[test]
    fn homepage_reads_the_same_whatever_order_the_snapshot_is_in() {
        let now = "2026-06-30T18:00:00Z".parse::<Timestamp>().unwrap();
        let mut matches = synthetic_matches(100, now);
        for (id, begin) in [(1, "2026-07-01T11:00:00Z"), (2, "2026-07-01T12:00:00Z")] {
            matches.push(tft_session(id, "Day 1 - Game 1", "Vegas Open 2026", begin));
        }
        let mixed = shuffled(matches.clone(), 0x5EED_2026_0630);
        let render = |rows: &[NormalizedMatch], filter: &str| {
            let snap = snapshot_from(rows.to_vec(), now);
            homepage_render(&snap, config(), now, filter, &TimeZone::UTC, true)
        };
        for (filter, folded) in [("all", 1), ("trad", 4), ("cs2", 0), ("mlb", 0)] {
            let page = render(&matches, filter);
            let rows = || {
                page.days
                    .iter()
                    .flat_map(|d| &d.leagues)
                    .flat_map(|lg| &lg.matches)
            };
            assert_eq!(
                rows().filter(|m| m.row_href.is_some()).count(),
                folded,
                "{filter}"
            );
            assert!(rows().count() > folded, "{filter}");
            assert_eq!(render(&mixed, filter), page, "{filter}");
        }
    }

    /// Three TFT Regional Finals all open at 05:00, as on 2026-10-23. The day
    /// grouping opens a group the first time it meets an event, so if it trusted
    /// its input order, events that start together would come out in whatever
    /// order the rows arrived in, and that order changes between polls.
    #[test]
    fn group_days_orders_events_that_start_together_the_same_whatever_the_input_order() {
        let ms = |h| {
            TimeZone::UTC
                .to_timestamp(jiff::civil::date(2026, 10, 23).at(h, 0, 0, 0))
                .unwrap()
                .as_millisecond()
        };
        let mk = |id: i64, at_ms: i64, sport: Sport, league: &str, series: &str| MatchView {
            id,
            sport,
            series_name: series.into(),
            ..chain_view(at_ms, league)
        };
        // Ids deliberately out of name order, so an id-only tiebreak fails too.
        let listed = vec![
            mk(103, ms(5), Sport::Tft, "TFT", "Regional Finals AMER 2026"),
            mk(101, ms(5), Sport::Tft, "TFT", "Regional Finals EMEA 2026"),
            mk(102, ms(5), Sport::Tft, "TFT", "Regional Finals APAC 2026"),
            // A tie across sports, and two rows of one event at the same time.
            mk(203, ms(5), Sport::Cs2, "IEM", "Chengdu 2026"),
            mk(202, ms(9), Sport::Cs2, "IEM", "Chengdu 2026"),
            mk(201, ms(9), Sport::Cs2, "IEM", "Chengdu 2026"),
            // Two events of one sport at the same time.
            mk(302, ms(10), Sport::Lol, "LEC", "Finals 2026"),
            mk(301, ms(10), Sport::Lol, "LCK", "Finals 2026"),
            mk(303, ms(11), Sport::Lol, "LCK", "Finals 2026"),
        ];
        let reversed: Vec<MatchView> = listed.iter().rev().cloned().collect();
        let mixed = shuffled(listed.clone(), 0x5EED_2026_1023);
        let ids = |v: &[MatchView]| v.iter().map(|m| m.id).collect::<Vec<_>>();
        assert_ne!(ids(&mixed), ids(&listed), "the seed must actually reorder");
        assert_ne!(
            ids(&mixed),
            ids(&reversed),
            "the seed must actually reorder"
        );
        // What the views used to arrive as: sorted by start alone, so rows that
        // start together kept the order they came in. Then any order at all.
        let by_start = |mut v: Vec<MatchView>| {
            v.sort_by_key(|m| m.begin_at_ms);
            v
        };
        let inputs = [
            by_start(reversed.clone()),
            by_start(mixed.clone()),
            reversed,
            mixed,
        ];
        // Each event as "league/edition" with its row ids, in display order.
        let layout = |days: &[DayGroup]| -> Vec<(String, Vec<i64>)> {
            days.iter()
                .flat_map(|d| &d.leagues)
                .map(|lg| {
                    (
                        format!("{}/{}", lg.league, lg.series_name),
                        ids(&lg.matches),
                    )
                })
                .collect()
        };

        for group in [group_days, group_chains] {
            let want = group(listed.clone(), &TimeZone::UTC);
            for input in &inputs {
                let got = group(input.clone(), &TimeZone::UTC);
                assert_eq!(layout(&got), layout(&want), "input {:?}", ids(input));
                assert_eq!(got, want);
            }
            assert_eq!(want.len(), 1);
            assert_eq!(
                layout(&want),
                [
                    ("IEM/Chengdu 2026".to_string(), vec![203, 201, 202]),
                    ("LCK/Finals 2026".to_string(), vec![301, 303]),
                    ("LEC/Finals 2026".to_string(), vec![302]),
                    ("TFT/Regional Finals AMER 2026".to_string(), vec![103]),
                    ("TFT/Regional Finals APAC 2026".to_string(), vec![102]),
                    ("TFT/Regional Finals EMEA 2026".to_string(), vec![101]),
                ]
            );
        }
    }

    /// The day page folds each TFT event-day into one row through a `HashMap`,
    /// which iterates in a different order every time one is built. So the same
    /// data, collapsed twice, must still list events that start together in
    /// one order.
    #[test]
    fn collapse_tft_days_orders_events_that_start_together_the_same_on_every_call() {
        let at = "2026-10-23T05:00:00Z";
        let snap = Snapshot {
            matches: vec![
                tft_session(3, "Oct 23 – Nov 2", "Regional Finals AMER 2026", at),
                tft_session(1, "Oct 23 – Nov 1", "Regional Finals EMEA 2026", at),
                tft_session(2, "Oct 23 – Nov 2", "Regional Finals APAC 2026", at),
            ],
            tft_starts: HashMap::new(),
            fetched_at: Timestamp::now(),
            stale: false,
            using_fixture: false,
        };
        let now = "2026-10-20T00:00:00Z".parse::<Timestamp>().unwrap();
        let views: Vec<MatchView> = snap
            .matches
            .iter()
            .map(|m| to_view(m, &TimeZone::UTC, now, true))
            .collect();
        for call in 0..12 {
            let out = collapse_tft_days(views.clone(), &TimeZone::UTC, &snap);
            let order: Vec<&str> = out.iter().map(|m| m.series_name.as_str()).collect();
            assert_eq!(
                order,
                [
                    "Regional Finals AMER 2026",
                    "Regional Finals APAC 2026",
                    "Regional Finals EMEA 2026",
                ],
                "call {call}"
            );
        }
    }

    /// PandaScore's fetch comes out of a `HashMap`, so the rows reach the
    /// snapshot in a different order each poll. Sorting them must not keep that
    /// order for rows that start together.
    #[test]
    fn merge_matches_orders_same_start_matches_the_same_whatever_the_fetch_order() {
        let t = TimeZone::UTC
            .to_timestamp(jiff::civil::date(2026, 10, 23).at(5, 0, 0, 0))
            .unwrap();
        let mk = |id: i64, begin: Timestamp, sport: Sport, league: &str| {
            let mut m = at(begin, MatchStatus::Upcoming);
            m.id = id;
            m.sport = sport;
            m.league = league.into();
            m
        };
        let fetched = vec![
            mk(5, t, Sport::Cs2, "IEM"),
            mk(9, t, Sport::Cs2, "BLAST"),
            mk(1, t, Sport::Lol, "LCK"),
            mk(7, t - SignedDuration::from_hours(1), Sport::Lol, "LEC"),
            mk(4, t, Sport::Cs2, "IEM"),
        ];
        let reversed: Vec<NormalizedMatch> = fetched.iter().rev().cloned().collect();
        let mixed = shuffled(fetched.clone(), 0x5EED_2026_1023);
        let cutoff = (t - SignedDuration::from_hours(30 * 24)).as_millisecond();
        for fresh in [fetched, reversed, mixed] {
            let merged = merge_matches(&[], fresh, &[], cutoff, t, &mut HashMap::new());
            let ids: Vec<i64> = merged.iter().map(|m| m.id).collect();
            // Start, then sport (CS2 before LoL), then league, then id.
            assert_eq!(ids, [7, 9, 4, 5, 1]);
        }
    }

    /// An event page lists its stages in start order. Two stages often open
    /// together (two groups of a group stage), and they're gathered in a
    /// `HashMap`, so they need a tiebreak to keep one order between renders.
    #[test]
    fn stages_in_orders_stages_that_open_together_by_id() {
        let t = TimeZone::UTC
            .to_timestamp(jiff::civil::date(2026, 10, 23).at(5, 0, 0, 0))
            .unwrap();
        let mk = |tid: i64, begin: Timestamp| {
            let mut m = at(begin, MatchStatus::Upcoming);
            m.id = tid * 10;
            m.tournament_id = Some(tid);
            m
        };
        let listed = vec![
            mk(40, t),
            mk(10, t),
            mk(50, t - SignedDuration::from_hours(24)),
            mk(30, t),
            mk(20, t),
            mk(20, t + SignedDuration::from_hours(2)),
        ];
        let reversed: Vec<NormalizedMatch> = listed.iter().rev().cloned().collect();
        let mixed = shuffled(listed.clone(), 0x5EED_2026_1023);
        for matches in [listed, reversed, mixed] {
            for call in 0..4 {
                assert_eq!(
                    stages_in(&matches, |_| true),
                    [
                        (50, Sport::Cs2),
                        (10, Sport::Cs2),
                        (20, Sport::Cs2),
                        (30, Sport::Cs2),
                        (40, Sport::Cs2),
                    ],
                    "call {call}"
                );
            }
        }
    }

    #[test]
    fn resolve_tz_falls_back() {
        let name = |s: &str| {
            resolve_tz(s, &TimeZone::UTC)
                .iana_name()
                .map(str::to_string)
        };
        assert_eq!(name("Europe/London").as_deref(), Some("Europe/London"));
        assert_eq!(name("").as_deref(), Some("UTC"));
        assert_eq!(name("Not/AZone").as_deref(), Some("UTC"));
    }

    #[test]
    fn local_day_start_is_the_first_instant_of_the_local_day() {
        // Expected instants are worked out by hand from each zone's tz rules.
        let cases = [
            // An ordinary day: midnight EST (-05).
            ("America/New_York", "2026-11-17", "2026-11-17T05:00:00Z"),
            // London springs forward at 01:00, so its midnight still exists.
            ("Europe/London", "2026-03-29", "2026-03-29T00:00:00Z"),
            // Chile springs forward at Saturday 24:00, so Sunday has no 00:00. It
            // starts at 01:00 -03, the jump itself: Saturday 24:00 -04.
            ("America/Santiago", "2026-09-06", "2026-09-06T04:00:00Z"),
            // Egypt springs forward at 00:00, so the day starts at 01:00 +03: the
            // jump from Thursday 24:00 EET (+02).
            ("Africa/Cairo", "2026-04-24", "2026-04-23T22:00:00Z"),
            // Cuba springs forward at 00:00 too: the day starts at 01:00 -04, the
            // jump from Saturday 24:00 CST (-05). Past dates on purpose: tzdata
            // 2026f keeps Cuba on daylight time from March 2026 to November 2027,
            // so neither Cuban case happens in that stretch.
            ("America/Havana", "2025-03-09", "2025-03-09T05:00:00Z"),
            // Cuba falls back from 01:00 to 00:00, so midnight happens twice. The
            // day starts at the first one, still on daylight time (-04).
            ("America/Havana", "2025-11-02", "2025-11-02T04:00:00Z"),
        ];
        for (zone, day, want) in cases {
            let tz = crate::feed::zone(zone).unwrap();
            let date: Date = day.parse().unwrap();
            let want: Timestamp = want.parse().unwrap();
            assert_eq!(local_day_start(&tz, date), want, "{zone} {date}");
        }
    }

    #[test]
    fn event_link_official_else_liquipedia() {
        assert_eq!(
            event_link(Sport::Lol, "MSI", Some("https://lolesports.com")),
            "https://lolesports.com"
        );
        let lol = event_link(Sport::Lol, "Mid-Season Invitational", None);
        assert!(lol.starts_with("https://liquipedia.net/leagueoflegends/index.php?search="));
        assert!(lol.contains("Mid-Season%20Invitational"));
        // Blank official falls back too, with the CS wiki.
        let cs = event_link(Sport::Cs2, "BLAST Premier", Some("  "));
        assert!(cs.starts_with("https://liquipedia.net/counterstrike/index.php?search="));
        assert!(cs.contains("BLAST%20Premier"));
    }

    /// A match with the given broadcast, if any, and MLB series length, if any.
    fn with_extras(
        sport: Sport,
        stream: Option<&str>,
        games_in_series: Option<i32>,
    ) -> NormalizedMatch {
        let mut m = at(Timestamp::now(), MatchStatus::Upcoming);
        m.sport = sport;
        m.streams = stream
            .map(|url| StreamView {
                url: url.into(),
                ..Default::default()
            })
            .into_iter()
            .collect();
        m.mlb_series = games_in_series.map(|n| crate::types::MlbSeriesRef {
            team_id_a: 1,
            team_id_b: 2,
            game_number: 1,
            games_in_series: n,
        });
        m
    }

    /// The broadcast urls and MLB series length `m` holds.
    fn extras(m: &NormalizedMatch) -> (Vec<&str>, Option<i32>) {
        (
            m.streams.iter().map(|s| s.url.as_str()).collect(),
            m.mlb_series.map(|s| s.games_in_series),
        )
    }

    #[test]
    fn restore_extras_keeps_two_sports_sharing_an_id_apart() {
        let reloaded = || {
            [
                with_extras(Sport::Mlb, None, None),
                with_extras(Sport::Soccer, None, None),
            ]
        };
        let held = [
            with_extras(Sport::Mlb, None, Some(3)),
            with_extras(Sport::Soccer, Some("epl"), None),
        ];
        // Whether the poll or the previous snapshot supplies them.
        for (fresh, previous) in [(&held[..], &[][..]), (&[][..], &held[..])] {
            let mut rows = reloaded();
            restore_extras(&mut rows, fresh, previous);
            assert_eq!(extras(&rows[0]), (vec![], Some(3)));
            assert_eq!(extras(&rows[1]), (vec!["epl"], None));
        }
    }

    #[test]
    fn restore_extras_takes_each_field_from_the_poll_else_the_previous_snapshot() {
        let mlb = |stream, series| with_extras(Sport::Mlb, stream, series);
        let previous = [mlb(Some("old"), Some(3))];
        for (fresh, want) in [
            // Not polled this time.
            (vec![], (vec!["old"], Some(3))),
            // Polled with neither, one or both.
            (vec![mlb(None, None)], (vec!["old"], Some(3))),
            (vec![mlb(None, Some(4))], (vec!["old"], Some(4))),
            (vec![mlb(Some("new"), None)], (vec!["new"], Some(3))),
            (vec![mlb(Some("new"), Some(4))], (vec!["new"], Some(4))),
        ] {
            let mut rows = [mlb(None, None)];
            restore_extras(&mut rows, &fresh, &previous);
            assert_eq!(extras(&rows[0]), want);
        }
    }

    #[test]
    fn merge_matches_replaces_ok_games_keeps_errored() {
        let now = Timestamp::now();
        let mk = |id, sport, h| {
            let mut m = at(now + SignedDuration::from_hours(h), MatchStatus::Upcoming);
            m.id = id;
            m.sport = sport;
            m
        };
        let prev = vec![mk(1, Sport::Cs2, 1), mk(2, Sport::Lol, 2)];
        let fresh = vec![mk(3, Sport::Cs2, 3)]; // cs2 refetched; lol failed this round
        let old_cutoff = (now - SignedDuration::from_hours(365 * 24)).as_millisecond();
        let merged = merge_matches(
            &prev,
            fresh,
            &[Sport::Lol],
            old_cutoff,
            now,
            &mut HashMap::new(),
        );
        // Old cs2 (id 1) replaced by fresh (id 3); lol (id 2) retained; sorted.
        assert_eq!(merged.iter().map(|m| m.id).collect::<Vec<_>>(), vec![2, 3]);
        assert!(!merged.iter().any(|m| m.id == 1));
    }

    #[test]
    fn stable_tft_time_loss_in_memory_keeps_the_same_stages_confirmed_start() {
        let now = "2026-12-17T00:00:00Z".parse().unwrap();
        let row = |stage, url: &str, start: &str, date_only| {
            let mut m = at(start.parse().unwrap(), MatchStatus::Upcoming);
            m.id = crate::tft::session_id(url, Some(stage));
            m.sport = Sport::Tft;
            m.league_url = Some(url.into());
            m.date_only = date_only;
            m
        };
        let confirmed = row("11", "/cup", "2026-12-18T21:00:00Z", false);
        let other = row("21", "/another-cup", "2026-12-20T21:00:00Z", false);
        let prev = [
            confirmed.clone(),
            row("12", "/cup", "2026-12-19T21:00:00Z", false),
            other.clone(),
        ];
        let absent = merge_matches(&prev, Vec::new(), &[], 0, now, &mut HashMap::new());
        assert_eq!(absent.len(), 3);
        let fallback = merge_matches(
            &prev,
            vec![row("11", "/cup", "2026-12-18T12:00:00Z", true)],
            &[],
            0,
            now,
            &mut HashMap::new(),
        );
        assert_eq!(
            fallback.iter().map(|m| m.id).collect::<Vec<_>>(),
            [confirmed.id, other.id]
        );
        assert_eq!(fallback[0].begin_at, confirmed.begin_at);
        assert!(!fallback[0].date_only);
    }

    #[test]
    fn stable_tft_review_memory_recovers_time_after_a_partial_poll() {
        let now = "2026-12-17T00:00:00Z".parse().unwrap();
        let row = |stage, start: &str, date_only| {
            let mut m = at(start.parse().unwrap(), MatchStatus::Upcoming);
            m.id = crate::tft::session_id("123", Some(stage));
            m.sport = Sport::Tft;
            m.league_url = Some("https://competetft.com/en-US/tournament/123/overview".into());
            m.date_only = date_only;
            m
        };
        let a = row("101", "2026-12-18T21:00:00Z", false);
        let b = row("102", "2026-12-19T21:00:00Z", false);
        let mut history = HashMap::new();
        let first = merge_matches(&[], vec![a.clone(), b.clone()], &[], 0, now, &mut history);
        let partial = merge_matches(&first, vec![b.clone()], &[], 0, now, &mut history);
        assert_eq!(partial.iter().map(|m| m.id).collect::<Vec<_>>(), [b.id]);
        let current = merge_matches(
            &partial,
            vec![
                row("101", "2026-12-18T12:00:00Z", true),
                row("102", "2026-12-19T12:00:00Z", true),
            ],
            &[],
            0,
            now,
            &mut history,
        );
        let restored = current.iter().find(|m| m.id == a.id).unwrap();
        assert_eq!(restored.begin_at, a.begin_at);
        assert!(!restored.date_only);
    }

    #[test]
    fn merge_matches_keeps_a_failed_leagues_rows_when_its_sibling_fetched() {
        let now = Timestamp::now();
        let mk = |id, h, status| {
            let mut m = at(now + SignedDuration::from_hours(h), status);
            m.id = id;
            m.sport = Sport::Nhl;
            m
        };
        // Two leagues share Sport::Nhl; the NHL feed failed, the PWHL one fetched.
        let prev = vec![
            mk(1, 1, MatchStatus::Upcoming),
            mk(2, 2, MatchStatus::Upcoming),
        ];
        let fresh = vec![
            mk(2, 2, MatchStatus::Finished),
            mk(3, 3, MatchStatus::Upcoming),
        ];
        let old_cutoff = (now - SignedDuration::from_hours(365 * 24)).as_millisecond();
        let merged = merge_matches(
            &prev,
            fresh,
            &[Sport::Nhl, Sport::Nhl],
            old_cutoff,
            now,
            &mut HashMap::new(),
        );
        assert_eq!(
            merged.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let two = merged.iter().find(|m| m.id == 2).unwrap();
        assert_eq!(two.status, MatchStatus::Finished);
    }

    #[test]
    fn refresh_interval_curve() {
        assert_eq!(refresh_interval(1), Some(SignedDuration::from_hours(6)));
        assert_eq!(refresh_interval(2), Some(SignedDuration::from_hours(12)));
        assert_eq!(refresh_interval(3), Some(SignedDuration::from_hours(24)));
        assert_eq!(refresh_interval(7), Some(SignedDuration::from_hours(48)));
        // Today (0) is eligible too: the main poll can miss a match that
        // finished and dropped out of /upcoming, so re-fetch today's scores
        // cheaply via the date-range path. > 1 week is locked.
        assert_eq!(refresh_interval(0), Some(SignedDuration::from_mins(30)));
        assert_eq!(refresh_interval(8), None);
    }

    #[test]
    fn past_refresh_bucket_only_yields_pandascore_sports() {
        // Regression: a TFT (CompeteTFT) match in the snapshot must never produce a
        // past-refresh bucket. `fetch_past_range_all` routes the bucket's sport
        // through `game_path`, which only knows CS2/LoL and panics on anything else
        // ("game_path is PandaScore-only ...; got Tft"). The old filter used
        // `traditional()`, which excluded MLB but let TFT through.
        let now = "2026-07-13T12:00:00Z".parse::<Timestamp>().unwrap();
        let team = |label: &str| NormalizedTeam {
            label: label.into(),
            name: label.into(),
            abbrev: String::new(),
            score: None,
        };
        let mk = |id: i64, sport: Sport| {
            NormalizedMatch::team_sport(
                id,
                sport,
                "L",
                now,
                MatchStatus::Finished,
                team("A"),
                team("B"),
            )
        };
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            [],
        )
        .unwrap();
        let set_snap = |matches: Vec<NormalizedMatch>| {
            let mut snap = SNAPSHOT.write().unwrap_or_else(PoisonError::into_inner);
            snap.matches = matches;
            snap.fetched_at = now;
        };

        // TFT-only snapshot → no bucket (previously returned Some(Tft) → panic).
        set_snap(vec![mk(1, Sport::Tft)]);
        assert_eq!(next_due_refresh_bucket(&conn, now), None);

        // A traditional sport is skipped too.
        set_snap(vec![mk(2, Sport::Mlb)]);
        assert_eq!(next_due_refresh_bucket(&conn, now), None);

        // CS2 is still eligible — guard against over-filtering.
        set_snap(vec![mk(3, Sport::Cs2)]);
        assert_eq!(
            next_due_refresh_bucket(&conn, now),
            Some((Sport::Cs2, utc_date(now)))
        );

        // Mixed: only the PandaScore sport survives, deterministically.
        set_snap(vec![mk(4, Sport::Tft), mk(5, Sport::Cs2)]);
        assert_eq!(
            next_due_refresh_bucket(&conn, now),
            Some((Sport::Cs2, utc_date(now)))
        );

        // Leave the global snapshot empty for unrelated tests.
        set_snap(Vec::new());
    }

    // ----- Orange Cat Blacktop per-series poll cadence -----------------------

    /// A motorsport row for one series with a given status/start, for cadence
    /// tests. Reuses `at` (league is irrelevant — the cadence functions receive an
    /// already-league-filtered slice).
    fn ms(begin: Timestamp, status: MatchStatus) -> NormalizedMatch {
        let mut m = at(begin, status);
        m.sport = Sport::Motorsport;
        m.league = "WRC".into();
        m
    }

    // Tier durations distinct enough that the chosen tier is unambiguous.
    const LIVE: SignedDuration = SignedDuration::from_mins(5);
    const NEAR: SignedDuration = SignedDuration::from_hours(3);
    const IDLE: SignedDuration = SignedDuration::from_hours(24);

    #[test]
    fn cadence_date_only_motorsport() {
        use MatchStatus::{Canceled, Finished, Live, Upcoming};

        let start = "2026-06-30T12:00:00Z".parse().unwrap();
        let cutoff = "2026-07-03T10:00:00Z".parse().unwrap();
        for league in ["WRC", "WEC", "MotoGP"] {
            let mut round = ms(start, Upcoming);
            round.league = league.into();
            round.date_only = true;
            round.motor_live_until = Some(cutoff);
            for (time, interval) in [
                ("2026-06-30T10:59:00Z", NEAR),
                ("2026-06-30T11:00:00Z", LIVE),
                ("2026-07-01T12:00:00Z", LIVE),
                ("2026-07-03T09:59:00Z", LIVE),
                ("2026-07-03T10:00:00Z", IDLE),
                ("2026-07-03T10:01:00Z", IDLE),
            ] {
                assert_eq!(
                    series_cadence([&round], time.parse().unwrap(), LIVE, NEAR, IDLE),
                    interval,
                    "{league} at {time}"
                );
            }
            let active = "2026-07-01T09:59:00Z".parse().unwrap();
            for (status, interval) in [(Live, LIVE), (Finished, IDLE), (Canceled, IDLE)] {
                round.status = status;
                assert_eq!(
                    series_cadence([&round], active, LIVE, NEAR, IDLE),
                    interval,
                    "{league} with {status:?}"
                );
            }
            round.status = Live;
            assert_eq!(
                series_cadence(
                    [&round],
                    "2026-06-30T10:59:00Z".parse().unwrap(),
                    LIVE,
                    NEAR,
                    IDLE
                ),
                NEAR
            );
            assert_eq!(series_cadence([&round], cutoff, LIVE, NEAR, IDLE), IDLE);

            round.motor_live_until = None;
            let legacy_cutoff = "2026-07-01T10:00:00Z".parse().unwrap();
            assert_eq!(effective_status(&round, active), Upcoming);
            assert_eq!(series_cadence([&round], active, LIVE, NEAR, IDLE), LIVE);
            assert_eq!(
                series_cadence([&round], legacy_cutoff, LIVE, NEAR, IDLE),
                IDLE
            );
        }
    }

    #[test]
    fn cadence_date_only_motorsport_respects_the_request_budget() {
        let mut round = ms(
            "2026-06-30T12:00:00Z".parse().unwrap(),
            MatchStatus::Upcoming,
        );
        round.date_only = true;
        round.motor_live_until = Some("2026-07-03T10:00:00Z".parse().unwrap());
        let rows = [round];
        let last = "2026-07-01T11:55:00Z".parse().unwrap();
        let now = "2026-07-01T12:00:00Z".parse().unwrap();
        let due = |now, remaining| {
            ocb_schedule_due(&rows, now, Some(last), (LIVE, NEAR, IDLE), remaining, 2)
        };
        assert!(due(now, 2));
        assert!(!due(now, 1));
        assert!(!due("2026-07-01T11:59:00Z".parse().unwrap(), 2));
    }

    #[test]
    fn cadence_stays_fast_after_a_cached_motogp_race_starts() {
        let start = "2026-06-30T12:00:00Z".parse::<Timestamp>().unwrap();
        let mut race = ms(start, MatchStatus::Upcoming);
        race.league = "MotoGP".into();
        race.motor_live_until = Some("2026-06-30T14:00:00Z".parse().unwrap());
        let rows = [race];
        for time in ["2026-06-30T11:59:00Z", "2026-06-30T12:01:00Z"] {
            assert_eq!(
                series_cadence(&rows, time.parse().unwrap(), LIVE, NEAR, IDLE),
                LIVE
            );
        }
    }

    #[test]
    fn cadence_expires_a_stale_wrc_stage_at_its_estimated_end() {
        let start = "2026-06-26T05:45:00Z".parse::<Timestamp>().unwrap();
        let stage = ms(start, MatchStatus::Live);
        assert_eq!(
            series_cadence(
                [&stage],
                "2026-06-26T06:44:00Z".parse().unwrap(),
                LIVE,
                NEAR,
                IDLE
            ),
            LIVE
        );
        let cutoff = "2026-06-26T06:45:00Z".parse().unwrap();
        assert_eq!(series_cadence([&stage], cutoff, LIVE, NEAR, IDLE), IDLE);
        assert_eq!(
            to_view(&stage, &TimeZone::UTC, cutoff, true).status,
            MatchStatus::Finished
        );
    }

    #[test]
    fn cadence_expires_a_real_noon_wrc_stage_but_not_a_legacy_rally_placeholder() {
        let start = "2026-06-26T12:00:00Z".parse::<Timestamp>().unwrap();
        let cutoff = "2026-06-26T13:00:00Z".parse::<Timestamp>().unwrap();
        let mut row = ms(start, MatchStatus::Live);
        for (session_id, status, interval) in [
            ("", MatchStatus::Live, LIVE),
            ("stage-1", MatchStatus::Finished, IDLE),
        ] {
            row.motor_result_ref = Some(crate::types::MotorResultRef {
                series: "WRC".into(),
                event_id: "rally".into(),
                session_id: session_id.into(),
            });
            assert_eq!(effective_status(&row, cutoff), status, "{session_id}");
            assert_eq!(
                series_cadence([&row], cutoff, LIVE, NEAR, IDLE),
                interval,
                "{session_id}"
            );
        }
    }

    #[test]
    fn cadence_checks_a_long_wec_race_on_the_regular_idle_tick() {
        let start = "2026-06-30T12:30:00Z".parse::<Timestamp>().unwrap();
        let now = "2026-06-30T22:30:00Z".parse::<Timestamp>().unwrap();
        let cutoff = "2026-06-30T22:55:00Z".parse::<Timestamp>().unwrap();
        let mut race = motor(1, "WEC", "Endurance round", start, 0, MatchStatus::Live);
        race.motor_live_until = Some(cutoff);
        let rows = [race];
        let fast = std::time::Duration::from_secs(60);
        let idle = std::time::Duration::from_mins(20);
        let (active, delay) = next_poll(&rows, now, fast, idle);
        assert_eq!((active, delay), (false, idle));
        let tick = now + poll_interval(delay);
        assert_eq!(effective_status(&rows[0], tick), MatchStatus::Live);
        let due = |tick, last| ocb_schedule_due(&rows, tick, Some(last), (LIVE, NEAR, IDLE), 1, 1);
        assert!(due(tick, now));
        // A failed tick leaves the old cutoff in place. The next regular tick
        // gets the one final attempt, without waking the other feeds sooner.
        let final_tick = tick + poll_interval(next_poll(&rows, tick, fast, idle).1);
        assert!(due(final_tick, tick));
        let following = final_tick + poll_interval(next_poll(&rows, final_tick, fast, idle).1);
        assert!(!due(following, final_tick));
    }

    #[test]
    fn cadence_reaches_the_final_wrc_attempt_on_a_fast_loop_tick() {
        let start = "2026-06-26T05:45:00Z".parse::<Timestamp>().unwrap();
        let last = "2026-06-26T06:44:00Z".parse::<Timestamp>().unwrap();
        let cutoff = "2026-06-26T06:45:00Z".parse::<Timestamp>().unwrap();
        let final_tick = "2026-06-26T06:49:00Z".parse::<Timestamp>().unwrap();
        let mut stage = ms(start, MatchStatus::Live);
        stage.motor_live_until = Some(cutoff);
        let rows = [stage];
        let fast = std::time::Duration::from_secs(60);
        let idle = std::time::Duration::from_mins(20);
        let due = |tick, last| ocb_schedule_due(&rows, tick, Some(last), (LIVE, NEAR, IDLE), 2, 2);

        let mut tick = cutoff;
        while tick < final_tick {
            assert!(!due(tick, last));
            let (_, delay) = next_poll(&rows, tick, fast, idle);
            assert_eq!(delay, fast);
            tick += poll_interval(delay);
        }
        assert_eq!(tick, final_tick);
        assert!(due(tick, last));
        let next = tick + poll_interval(next_poll(&rows, tick, fast, idle).1);
        assert!(!due(next, tick));
    }

    #[test]
    fn cadence_does_not_apply_motorsport_cutoffs_to_tft() {
        let start = "2026-06-30T12:00:00Z".parse::<Timestamp>().unwrap();
        let mut session = at(start, MatchStatus::Upcoming);
        session.sport = Sport::Tft;
        let active = start + SignedDuration::from_mins(1);
        assert_eq!(series_cadence([&session], active, LIVE, NEAR, IDLE), IDLE);
        session.status = MatchStatus::Live;
        let late = start + SignedDuration::from_hours(10);
        assert_eq!(series_cadence([&session], late, LIVE, NEAR, IDLE), LIVE);
        assert_eq!(
            to_view(&session, &TimeZone::UTC, late, true).status,
            MatchStatus::Live
        );
    }

    #[test]
    fn cadence_allows_one_final_wrc_attempt_without_exceeding_the_cap() {
        let start = "2026-06-26T05:45:00Z".parse::<Timestamp>().unwrap();
        let before = "2026-06-26T06:40:00Z".parse::<Timestamp>().unwrap();
        let end = "2026-06-26T06:45:00Z".parse::<Timestamp>().unwrap();
        let mut stage = ms(start, MatchStatus::Live);
        stage.motor_live_until = Some(end);
        let mut conn = crate::store::open(":memory:").unwrap();
        crate::store::upsert_and_prune(&mut conn, &[stage], before.as_millisecond(), 0, &[])
            .unwrap();
        let rows = crate::store::load_all(&conn).unwrap();
        let due = |now, last, remaining, cost| {
            ocb_schedule_due(&rows, now, Some(last), (LIVE, NEAR, IDLE), remaining, cost)
        };
        assert!(!due(end, before, 0, 1));
        assert!(due(end, before, 1, 1));
        assert!(!due(end, before, 1, 2));
        assert_eq!(
            to_view(&rows[0], &TimeZone::UTC, end, true).status,
            MatchStatus::Finished
        );
        assert!(due(end, before, 2, 2));
        // Failure leaves the cached row alone, and records the attempt just as
        // success would. The next fast tick must not retry the final refresh.
        let later = "2026-06-26T06:50:00Z".parse().unwrap();
        assert!(!due(later, end, 2, 2));
        assert_eq!(
            to_view(&rows[0], &TimeZone::UTC, later, true).status,
            MatchStatus::Finished
        );
    }

    #[test]
    fn cadence_live_when_a_session_is_running() {
        let now = Timestamp::now();
        let ms = [ms(now - SignedDuration::from_mins(20), MatchStatus::Live)];
        assert_eq!(series_cadence(&ms, now, LIVE, NEAR, IDLE), LIVE);
    }

    #[test]
    fn cadence_live_when_a_session_starts_within_the_hour() {
        let now = Timestamp::now();
        let ms = [ms(
            now + SignedDuration::from_mins(30),
            MatchStatus::Upcoming,
        )];
        assert_eq!(series_cadence(&ms, now, LIVE, NEAR, IDLE), LIVE);
    }

    #[test]
    fn cadence_near_when_an_event_is_within_two_weeks() {
        let now = Timestamp::now();
        let ms = [ms(
            now + SignedDuration::from_hours(5 * 24),
            MatchStatus::Upcoming,
        )];
        assert_eq!(series_cadence(&ms, now, LIVE, NEAR, IDLE), NEAR);
    }

    #[test]
    fn cadence_idle_when_the_next_event_is_far_off() {
        let now = Timestamp::now();
        let ms = [ms(
            now + SignedDuration::from_hours(20 * 24),
            MatchStatus::Upcoming,
        )];
        assert_eq!(series_cadence(&ms, now, LIVE, NEAR, IDLE), IDLE);
    }

    #[test]
    fn cadence_idle_when_there_are_no_matches() {
        let now = Timestamp::now();
        assert_eq!(series_cadence(&[], now, LIVE, NEAR, IDLE), IDLE);
    }

    #[test]
    fn cadence_ignores_finished_and_past_rows() {
        let now = Timestamp::now();
        // A just-finished session and a long-past upcoming straggler must not
        // count as live; the only real future event is far off → idle.
        let ms = [
            ms(now - SignedDuration::from_hours(2), MatchStatus::Finished),
            ms(now - SignedDuration::from_hours(1), MatchStatus::Upcoming), // stale, begin in the past
            ms(
                now + SignedDuration::from_hours(20 * 24),
                MatchStatus::Upcoming,
            ),
        ];
        assert_eq!(series_cadence(&ms, now, LIVE, NEAR, IDLE), IDLE);
    }

    #[test]
    fn cadence_date_only_tft_keeps_its_existing_window() {
        let mut day = at(
            "2026-06-30T12:00:00Z".parse().unwrap(),
            MatchStatus::Upcoming,
        );
        day.sport = Sport::Tft;
        day.date_only = true;
        for (time, interval) in [
            ("2026-06-30T13:00:00Z", LIVE),
            ("2026-06-30T16:00:00Z", IDLE),
        ] {
            assert_eq!(
                series_cadence([&day], time.parse().unwrap(), LIVE, NEAR, IDLE),
                interval
            );
        }
    }

    #[test]
    fn cadence_picks_the_soonest_upcoming() {
        let now = Timestamp::now();
        // A far event and a within-the-hour event in the same series → live wins.
        let ms = [
            ms(
                now + SignedDuration::from_hours(10 * 24),
                MatchStatus::Upcoming,
            ),
            ms(now + SignedDuration::from_mins(40), MatchStatus::Upcoming),
        ];
        assert_eq!(series_cadence(&ms, now, LIVE, NEAR, IDLE), LIVE);
    }

    // ----- Orange Cat Blacktop standings cadence -----------------------------

    const DAILY: SignedDuration = SignedDuration::from_hours(24);
    const POST_ROUND: SignedDuration = SignedDuration::from_hours(3);

    #[test]
    fn standings_due_on_first_run() {
        let now = Timestamp::now();
        assert!(standings_due(&[], now, None, DAILY, POST_ROUND));
    }

    #[test]
    fn standings_due_after_the_daily_floor_even_when_quiet() {
        let now = Timestamp::now();
        let last = Some(now - SignedDuration::from_hours(25));
        assert!(standings_due(&[], now, last, DAILY, POST_ROUND));
    }

    #[test]
    fn standings_not_due_when_recently_fetched_and_nothing_finished() {
        let now = Timestamp::now();
        let last = Some(now - SignedDuration::from_hours(2));
        assert!(!standings_due(&[], now, last, DAILY, POST_ROUND));
    }

    #[test]
    fn standings_due_after_a_round_finishes() {
        let now = Timestamp::now();
        let last = Some(now - SignedDuration::from_hours(4)); // past the post-round gap
        let rows = [ms(
            now - SignedDuration::from_hours(2),
            MatchStatus::Finished,
        )];
        assert!(standings_due(&rows, now, last, DAILY, POST_ROUND));
    }

    #[test]
    fn standings_not_due_again_within_the_post_round_gap() {
        let now = Timestamp::now();
        let last = Some(now - SignedDuration::from_mins(30)); // inside the 3h gap
        let rows = [ms(
            now - SignedDuration::from_hours(2),
            MatchStatus::Finished,
        )];
        assert!(!standings_due(&rows, now, last, DAILY, POST_ROUND));
    }

    #[test]
    fn standings_ignores_finishes_older_than_the_settle_window() {
        let now = Timestamp::now();
        let last = Some(now - SignedDuration::from_hours(4));
        // Finished three days ago — well outside the 48h settle window, and the
        // daily floor hasn't elapsed → not due.
        let rows = [ms(
            now - SignedDuration::from_hours(3 * 24),
            MatchStatus::Finished,
        )];
        assert!(!standings_due(&rows, now, last, DAILY, POST_ROUND));
    }

    #[test]
    fn headroom_respects_floor() {
        assert!(headroom_ok(None, 200)); // unknown → assume OK
        assert!(headroom_ok(Some(200), 200));
        assert!(headroom_ok(Some(500), 200));
        assert!(!headroom_ok(Some(199), 200));
    }

    #[test]
    fn utc_day_bounds_are_half_open() {
        let day = jiff::civil::date(2026, 5, 1);
        let (start, end) = utc_day_bounds(day);
        assert_eq!(start.to_string(), "2026-05-01T00:00:00Z");
        assert_eq!(end.to_string(), "2026-05-02T00:00:00Z");
    }

    #[test]
    fn merge_matches_drops_matches_older_than_cutoff() {
        let now = Timestamp::now();
        let mk = |id, h| {
            let mut m = at(now + SignedDuration::from_hours(h), MatchStatus::Finished);
            m.id = id;
            m
        };
        let prev = vec![];
        let fresh = vec![mk(1, -240), mk(2, -2)]; // 10 days ago, 2 hours ago
        let cutoff = (now - SignedDuration::from_hours(7 * 24)).as_millisecond();
        let merged = merge_matches(&prev, fresh, &[], cutoff, now, &mut HashMap::new());
        assert_eq!(merged.iter().map(|m| m.id).collect::<Vec<_>>(), vec![2]);
    }

    fn table(stage: &str, teams: &[&str]) -> EventInfo {
        EventInfo {
            event: "League".into(),
            stage: stage.into(),
            sport: Sport::Nhl,
            standings: teams
                .iter()
                .map(|t| StandingRow {
                    team: (*t).to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn tables_with_team_keeps_only_the_groups_holding_a_side() {
        let tables = vec![
            table("Atlantic", &["Bruins", "Maple Leafs"]),
            table("Metropolitan", &["Rangers", "Devils"]),
            table("Central", &["Avalanche", "Stars"]),
        ];
        // Two teams in different divisions → both their tables, in order.
        let got = tables_with_team(&tables, "Bruins", "Rangers");
        let stages: Vec<&str> = got.iter().map(|t| t.stage.as_str()).collect();
        assert_eq!(stages, ["Atlantic", "Metropolitan"]);
        // Both in the same division → that one table, once.
        let same = tables_with_team(&tables, "Avalanche", "Stars");
        assert_eq!(same.len(), 1);
        assert_eq!(same[0].stage, "Central");
        // Neither present → nothing.
        let hits = tables_with_team(&tables, "Kraken", "Jets");
        assert!(hits.is_empty(), "{hits:?}");
    }

    #[test]
    fn standings_for_event_name_recognizes_traditional_events_only() {
        // Known traditional events resolve (the caches are empty in tests, so the
        // tables are empty — but it's `Some`, i.e. "this is a traditional event").
        for name in [
            "MLB",
            "NHL",
            "PWHL",
            "NBA",
            "NFL",
            "Premier League",
            "World Cup",
        ] {
            assert!(standings_for_event_name(name).is_some(), "{name}");
        }
        // An esports/unknown event falls through to its tournament standings.
        assert!(standings_for_event_name("LCK").is_none());
        assert!(standings_for_event_name("IEM Cologne").is_none());
    }

    #[test]
    fn team_standings_for_match_picks_the_hockey_league() {
        *PWHL_STANDINGS
            .write()
            .unwrap_or_else(PoisonError::into_inner) = vec![EventInfo {
            event: "PWHL".into(),
            sport: Sport::Nhl,
            standings: vec![StandingRow {
                team: "Montréal Victoire".into(),
                ..Default::default()
            }],
            ..Default::default()
        }];
        let hit = team_standings_for_match(
            Sport::Nhl,
            "PWHL",
            "Victoire",
            "Montréal Victoire",
            "Frost",
            "Minnesota Frost",
        );
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].event, "PWHL");
        let nhl = team_standings_for_match(
            Sport::Nhl,
            "NHL",
            "Victoire",
            "Montréal Victoire",
            "Frost",
            "Minnesota Frost",
        );
        assert_eq!(nhl.len(), 0);
    }

    #[test]
    fn team_standings_for_match_is_empty_for_esports_and_f1() {
        for g in [Sport::Cs2, Sport::Lol, Sport::Motorsport] {
            assert!(
                team_standings_for_match(g, "X", "a", "a", "b", "b").is_empty(),
                "{g:?}"
            );
        }
    }

    #[test]
    fn reminder_seed_into_reminder_carries_the_trusted_fields() {
        let seed = ReminderSeed {
            match_id: 42,
            sport: "nhl".into(),
            league: "NHL".into(),
            team_a: "Boston Bruins".into(),
            team_b: "Montreal Canadiens".into(),
            event: "NHL".into(),
            lead_ms: 900_000,
            notify_at_ms: 1000,
            title: "Bruins at Canadiens".into(),
            body: "NHL · 7:00 PM".into(),
            url: "https://x".into(),
            tz: "America/New_York".into(),
            hour24: false,
        };
        let sub = crate::types::PushSub {
            endpoint: "https://push/1".into(),
            p256dh: "key".into(),
            auth: "auth".into(),
        };
        let r = seed.into_reminder(sub);
        // Delivery comes from the subscription...
        assert_eq!(r.endpoint, "https://push/1");
        assert_eq!(r.p256dh, "key");
        // ...everything else from the server-derived seed.
        assert_eq!(r.match_id, 42);
        assert_eq!(r.notify_at_ms, 1000);
        assert_eq!(r.title, "Bruins at Canadiens");
        assert_eq!(r.sport, "nhl");
        assert_eq!(r.team_a, "Boston Bruins");
        assert_eq!(r.event, "NHL");
        assert_eq!(r.tz, "America/New_York");
        assert!(!r.hour24);
    }

    #[test]
    fn reminder_seed_body_uses_the_given_timezone() {
        // A match at 02:00 UTC — 10:00 PM the previous day in New York (EDT, −4),
        // 7:00 PM in Los Angeles (PDT, −7). The body's start time (and zone tag)
        // must follow whichever tz the seed is built with, not a server default.
        let m = at(
            "2026-06-25T02:00:00Z".parse::<Timestamp>().unwrap(),
            MatchStatus::Upcoming,
        );
        let lead = 15 * 60_000;

        let ny = reminder_seed(
            &m,
            lead,
            &crate::feed::zone("America/New_York").unwrap(),
            false,
        );
        assert!(ny.body.contains("10:00 PM"), "NY body: {}", ny.body);
        assert!(
            ny.body.contains("EDT"),
            "NY body tags the zone: {}",
            ny.body
        );

        let la = reminder_seed(
            &m,
            lead,
            &crate::feed::zone("America/Los_Angeles").unwrap(),
            false,
        );
        assert!(la.body.contains("7:00 PM"), "LA body: {}", la.body);
        assert!(
            la.body.contains("PDT"),
            "LA body tags the zone: {}",
            la.body
        );

        // The 24h preference formats the same instant as "22:00", not "10:00 PM".
        let ny24 = reminder_seed(
            &m,
            lead,
            &crate::feed::zone("America/New_York").unwrap(),
            true,
        );
        assert!(ny24.body.contains("22:00"), "NY 24h body: {}", ny24.body);
        assert!(
            !ny24.body.contains("PM"),
            "NY 24h body has no AM/PM: {}",
            ny24.body
        );

        // The fire time is the same UTC instant regardless of display tz/format.
        assert_eq!(ny.notify_at_ms, la.notify_at_ms);
        assert_eq!(ny.notify_at_ms, m.begin_at.as_millisecond() - lead);
    }

    #[test]
    fn date_only_tft_reminder_keeps_its_timer() {
        let anchor = "2026-06-25T12:00:00Z".parse::<Timestamp>().unwrap();
        let mut m = at(anchor, MatchStatus::Upcoming);
        m.sport = Sport::Tft;
        m.league = "TFT".into();
        m.date_only = true;
        let noon = anchor.as_millisecond();
        let lead = 15 * MIN_MS;

        for (zone, hour24) in [("America/New_York", false), ("America/Los_Angeles", true)] {
            let tz = crate::feed::zone(zone).unwrap();
            let seed = reminder_seed(&m, lead, &tz, hour24);
            assert_eq!(seed.body, "TFT · Start time TBA");
            assert_eq!(seed.notify_at_ms, noon - lead);
        }
    }

    #[test]
    fn reminder_seed_title_omits_the_separator_for_single_entity_events() {
        // An F1 practice session is single-entity: team_a is the session, team_b
        // is empty. The title must be just the session name — not "Practice 1 vs"
        // with a dangling separator and no opponent.
        let mut m = at(
            "2026-06-25T02:00:00Z".parse::<Timestamp>().unwrap(),
            MatchStatus::Upcoming,
        );
        m.sport = Sport::Motorsport;
        m.league = "F1".into();
        m.team_a.label = "Practice 1".into();
        m.team_b.label = String::new();
        let seed = reminder_seed(&m, 15 * 60_000, &TimeZone::UTC, false);
        assert_eq!(seed.title, "Practice 1");

        // A normal two-sided match still reads "A vs B".
        let two = at(
            "2026-06-25T02:00:00Z".parse::<Timestamp>().unwrap(),
            MatchStatus::Upcoming,
        );
        let seed = reminder_seed(&two, 15 * 60_000, &TimeZone::UTC, false);
        assert_eq!(seed.title, "A vs B");
    }

    #[test]
    fn reminder_seed_url_is_our_own_match_page() {
        // A tapped notification must land on our site, not the outbound source
        // link — every seed's url is the match's own page. The `source_link_*`
        // tests cover the other side: the visible Liquipedia/official links are
        // still resolved from `resolved_event_url` and unaffected by this.
        let m = at(
            "2026-06-25T02:00:00Z".parse::<Timestamp>().unwrap(),
            MatchStatus::Upcoming,
        );
        let seed = reminder_seed(&m, 15 * 60_000, &TimeZone::UTC, false);
        assert_eq!(seed.url, crate::types::match_path(m.sport, m.id));
        assert_eq!(seed.url, "/match/cs2/1");

        // An event carrying a Liquipedia league_url must not pull it back in —
        // that's exactly the input that used to win.
        let mut lp = at(
            "2026-06-25T02:00:00Z".parse::<Timestamp>().unwrap(),
            MatchStatus::Upcoming,
        );
        lp.id = 987;
        lp.sport = Sport::Lol;
        lp.league_url = Some("https://liquipedia.net/leagueoflegends/LCK".into());
        let seed = reminder_seed(&lp, 15 * 60_000, &TimeZone::UTC, false);
        assert_eq!(seed.url, "/match/lol/987");
    }

    #[test]
    fn seed_is_armable_only_when_notify_is_still_ahead() {
        // A match an hour out, seeded for two timers: a 15-min lead (notify still
        // ahead) and a 1-day lead (notify long past). Only the future one arms —
        // otherwise the past one would fire retroactively (the first-start burst).
        let begin = Timestamp::now() + SignedDuration::from_hours(1);
        let m = at(begin, MatchStatus::Upcoming);
        let now = Timestamp::now().as_millisecond();
        let soon = reminder_seed(&m, 15 * 60_000, &TimeZone::UTC, false);
        let far = reminder_seed(&m, 24 * 60 * 60_000, &TimeZone::UTC, false);
        assert!(soon.is_armable(now), "the 15-min timer is still ahead");
        assert!(
            !far.is_armable(now),
            "the 1-day timer's window already opened"
        );
    }

    #[test]
    fn replace_notifications_plan_canonicalizes_sportless_stars_skips_excluded_and_prefers_stars() {
        let now: Timestamp = "2026-06-25T12:00:00Z".parse().unwrap();
        let begin: Timestamp = "2026-06-25T12:30:00Z".parse().unwrap();

        let mut cs2 = at(begin, MatchStatus::Upcoming);
        cs2.id = 10;
        cs2.sport = Sport::Cs2;
        cs2.league = "IEM".into();

        let mut excluded_lol = at(begin, MatchStatus::Upcoming);
        excluded_lol.id = 11;
        excluded_lol.sport = Sport::Lol;
        excluded_lol.league = "LCK".into();

        let mut canceled = at(begin, MatchStatus::Canceled);
        canceled.id = 12;
        canceled.sport = Sport::Lol;
        canceled.league = "LCK".into();

        let mut started = at(now, MatchStatus::Live);
        started.id = 13;
        started.sport = Sport::Lol;
        started.league = "LCK".into();

        let sub = crate::types::PushSub {
            endpoint: "https://push.example/ep".into(),
            p256dh: "p".into(),
            auth: "a".into(),
        };
        let subs = vec![
            crate::store::Subscription {
                endpoint: sub.endpoint.clone(),
                p256dh: sub.p256dh.clone(),
                auth: sub.auth.clone(),
                scope_kind: "sport".into(),
                scope_sport: String::new(),
                scope_value: "cs2".into(),
                lead_ms: 5 * MIN_MS,
                lead_list: vec![5 * MIN_MS, 15 * MIN_MS, 2 * HOUR_MS],
                tz: "UTC".into(),
                hour24: false,
            },
            crate::store::Subscription {
                endpoint: sub.endpoint.clone(),
                p256dh: sub.p256dh.clone(),
                auth: sub.auth.clone(),
                scope_kind: "league".into(),
                scope_sport: "lol".into(),
                scope_value: "LCK".into(),
                lead_ms: 15 * MIN_MS,
                lead_list: vec![15 * MIN_MS],
                tz: "UTC".into(),
                hour24: false,
            },
        ];
        let stars = vec![
            (10, String::new(), vec![15 * MIN_MS, 2 * HOUR_MS]),
            (11, "lol".into(), vec![15 * MIN_MS]),
            (999, String::new(), vec![15 * MIN_MS]),
        ];
        let excludes: HashSet<(i64, String)> = [(11, "lol".into())].into_iter().collect();

        let plan = build_replace_plan(
            &[cs2, excluded_lol, canceled, started],
            &sub,
            &subs,
            &stars,
            &excludes,
            ("America/New_York", true),
            now,
        );

        assert_eq!(
            plan.stars,
            vec![
                (10, "cs2".into(), vec![15 * MIN_MS, 2 * HOUR_MS]),
                (11, "lol".into(), vec![15 * MIN_MS]),
                (999, String::new(), vec![15 * MIN_MS]),
            ]
        );
        assert_eq!(plan.armable.len(), 2);
        assert_eq!(plan.armable[0].match_id, 10);
        assert_eq!(plan.armable[0].sport, "cs2");
        assert_eq!(plan.armable[0].lead_ms, 15 * MIN_MS);
        assert_eq!(plan.armable[0].tz, "America/New_York");
        assert!(plan.armable[0].hour24);
        assert_eq!(plan.armable[1].match_id, 10);
        assert_eq!(plan.armable[1].lead_ms, 5 * MIN_MS);
        assert_eq!(plan.armable[1].tz, "UTC");
        assert!(!plan.armable[1].hour24);
    }

    // ----- reschedule_plan ----------------------------------------------------

    const MIN_MS: i64 = 60_000;
    const HOUR_MS: i64 = 60 * MIN_MS;
    const DAY_MS: i64 = 24 * HOUR_MS;
    const NOW_MS: i64 = 1_700_000_000_000;

    /// An unsent 15-min-style reminder for match 1 / cs2 (matches [`at`]'s default
    /// id + sport), with the given lead and stale stored notify time.
    fn rem(lead_ms: i64, notify_at_ms: i64) -> crate::store::Reminder {
        crate::store::Reminder {
            endpoint: "https://push/e".into(),
            p256dh: "p".into(),
            auth: "a".into(),
            match_id: 1,
            lead_ms,
            notify_at_ms,
            title: "A vs B".into(),
            body: "X · old-time".into(),
            url: crate::types::match_path(Sport::Cs2, 1),
            sport: "cs2".into(),
            league: "X".into(),
            team_a: "A".into(),
            team_b: "B".into(),
            event: "X".into(),
            tz: String::new(),
            hour24: false,
            sent: false,
        }
    }

    fn match_at(begin_ms: i64, status: MatchStatus) -> NormalizedMatch {
        at(Timestamp::from_millisecond(begin_ms).unwrap(), status)
    }

    #[test]
    fn reschedule_relinks_a_reminder_moved_to_a_row_at_the_same_time() {
        let begin = NOW_MS + 60 * MIN_MS;
        let m = match_at(begin, MatchStatus::Upcoming);
        let mut r = rem(15 * MIN_MS, begin - 15 * MIN_MS);
        r.url = "/match/tft/2".into();
        let plan = reschedule_plan(&[r], std::slice::from_ref(&m), NOW_MS);
        assert_eq!(plan.updates.len(), 1);
        assert_eq!(plan.updates[0].url, crate::types::match_path(m.sport, m.id));
    }

    #[test]
    fn reschedule_tft_wording_at_same_instant() {
        let anchor = "2026-06-25T12:00:00Z".parse::<Timestamp>().unwrap();
        let noon = anchor.as_millisecond();
        let now = noon - 30 * MIN_MS;
        let mut m = at(anchor, MatchStatus::Upcoming);
        m.sport = Sport::Tft;
        m.league = "TFT".into();

        let pending = crate::store::Reminder {
            sport: "tft".into(),
            league: "TFT".into(),
            event: "TFT".into(),
            tz: "America/New_York".into(),
            hour24: true,
            body: "TFT · 08:00 EDT".into(),
            url: "/match/tft/1".into(),
            ..rem(15 * MIN_MS, noon - 15 * MIN_MS)
        };
        let sent = crate::store::Reminder {
            lead_ms: HOUR_MS,
            notify_at_ms: noon - HOUR_MS,
            body: "TFT · Start time TBA".into(),
            ..pending.clone()
        };
        let conn = crate::store::open(":memory:").unwrap();
        crate::store::add_reminder(&conn, &pending).unwrap();
        crate::store::add_reminder(&conn, &sent).unwrap();
        crate::store::mark_reminder_sent(&conn, &sent.endpoint, sent.match_id, "tft", HOUR_MS)
            .unwrap();

        for (date_only, body) in [(true, "TFT · Start time TBA"), (false, "TFT · 08:00 EDT")] {
            m.date_only = date_only;
            let rows = crate::store::all_reminders(&conn).unwrap();
            let plan = reschedule_plan(&rows, std::slice::from_ref(&m), now);
            assert_eq!(plan.updates.len(), 1, "date_only = {date_only}");
            assert!(plan.alerts.is_empty());
            let update = &plan.updates[0];
            assert!(!update.sent);
            assert_eq!(update.lead_ms, pending.lead_ms);
            assert_eq!(update.notify_at_ms, pending.notify_at_ms);
            assert_eq!(update.title, pending.title);
            assert_eq!(update.url, pending.url);
            assert_eq!(update.body, body);
            crate::store::update_reminder_schedule(&conn, update).unwrap();

            let rows = crate::store::all_reminders(&conn).unwrap();
            let retry = reschedule_plan(&rows, std::slice::from_ref(&m), now);
            assert!(retry.updates.is_empty(), "date_only = {date_only}");
            let delivered = rows.iter().find(|r| r.sent).unwrap();
            assert_eq!(delivered.body, sent.body);
            assert_eq!(delivered.notify_at_ms, sent.notify_at_ms);
        }
    }

    #[test]
    fn reschedule_tft_date_only_fallback_keeps_tba_in_the_collapse_alert() {
        let noon = "2026-06-25T12:00:00Z".parse::<Timestamp>().unwrap();
        let mut m = at(noon, MatchStatus::Upcoming);
        m.sport = Sport::Tft;
        m.league = "TFT".into();
        m.date_only = true;

        let noon_ms = noon.as_millisecond();
        let pending = crate::store::Reminder {
            sport: "tft".into(),
            league: "TFT".into(),
            body: "TFT · 13:00 UTC".into(),
            url: "/match/tft/1".into(),
            ..rem(15 * MIN_MS, noon_ms + 45 * MIN_MS)
        };
        let at_start = crate::store::Reminder {
            lead_ms: 0,
            notify_at_ms: noon_ms + HOUR_MS,
            ..pending.clone()
        };
        let plan = reschedule_plan(&[pending, at_start], &[m], noon_ms - 10 * MIN_MS);
        assert_eq!(plan.alerts.len(), 1);
        assert_eq!(plan.alerts[0].reminder.body, "TFT · Start time TBA");
        assert_eq!(plan.alerts[0].subsumed.len(), 1);
        assert_eq!(plan.alerts[0].subsumed[0].lead_ms, 15 * MIN_MS);
        assert_eq!(plan.updates.len(), 1);
        assert_eq!(plan.updates[0].notify_at_ms, noon_ms);
        assert_eq!(plan.updates[0].body, "TFT · Start time TBA");
    }

    #[test]
    fn reschedule_words_each_timer_in_its_own_zone() {
        let zoned = |lead_ms, tz: &str| crate::store::Reminder {
            tz: tz.into(),
            hour24: true,
            ..rem(lead_ms, NOW_MS + 90 * MIN_MS)
        };
        let timers = [
            zoned(HOUR_MS, "UTC"),
            zoned(15 * MIN_MS, "America/New_York"),
        ];
        let bodies = |begin| {
            let m = match_at(begin, MatchStatus::Upcoming);
            let plan = reschedule_plan(&timers, &[m], NOW_MS);
            let alerts: Vec<_> = plan.alerts.into_iter().map(|a| a.reminder.body).collect();
            let updates: Vec<_> = plan.updates.into_iter().map(|r| r.body).collect();
            (alerts, updates)
        };

        // Both timers still ahead: both are rewritten.
        let (alerts, updates) = bodies(NOW_MS + 2 * HOUR_MS);
        assert_eq!(alerts, Vec::<String>::new());
        assert_eq!(updates, ["X · 00:13 UTC", "X · 19:13 EST"]);

        // The hour timer has passed, so one alert goes out, worded from the first
        // timer; the other is rewritten.
        let (alerts, updates) = bodies(NOW_MS + 45 * MIN_MS);
        assert_eq!(alerts, ["X · 22:58 UTC — earlier than scheduled"]);
        assert_eq!(updates, ["X · 17:58 EST"]);
    }

    #[test]
    fn reschedule_later_shift_moves_notify_forward_no_alert() {
        let begin = NOW_MS + 30 * MIN_MS; // slipped later
        let m = match_at(begin, MatchStatus::Upcoming);
        let r = rem(15 * MIN_MS, NOW_MS); // stale notify from the old start
        let plan = reschedule_plan(&[r], &[m], NOW_MS);
        assert!(plan.alerts.is_empty());
        assert!(plan.cancels.is_empty());
        assert_eq!(plan.updates.len(), 1);
        assert_eq!(plan.updates[0].notify_at_ms, begin - 15 * MIN_MS);
    }

    #[test]
    fn reschedule_small_earlier_shift_within_lead_updates_no_alert() {
        let begin = NOW_MS + 30 * MIN_MS;
        let m = match_at(begin, MatchStatus::Upcoming);
        // Stale notify as if the start had been 5 min later; still ahead of now.
        let r = rem(15 * MIN_MS, NOW_MS + 20 * MIN_MS);
        let plan = reschedule_plan(&[r], &[m], NOW_MS);
        assert!(plan.alerts.is_empty());
        assert_eq!(plan.updates.len(), 1);
        assert_eq!(plan.updates[0].notify_at_ms, begin - 15 * MIN_MS);
    }

    #[test]
    fn reschedule_earlier_jump_past_one_lead_fires_one_alert() {
        let begin = NOW_MS + 45 * MIN_MS; // now only 45 min out
        let m = match_at(begin, MatchStatus::Upcoming);
        // A 1-hour-lead timer: its notify instant is now in the past.
        let r = rem(HOUR_MS, NOW_MS + HOUR_MS);
        let plan = reschedule_plan(&[r], &[m], NOW_MS);
        assert_eq!(plan.alerts.len(), 1);
        assert_eq!(plan.alerts[0].subsumed.len(), 1);
        assert_eq!(plan.alerts[0].subsumed[0].lead_ms, HOUR_MS);
        assert!(plan.updates.is_empty());
        assert!(
            plan.alerts[0]
                .reminder
                .body
                .contains("earlier than scheduled"),
            "body: {}",
            plan.alerts[0].reminder.body
        );
    }

    #[test]
    fn reschedule_earlier_jump_past_many_leads_collapses_to_one_alert() {
        let begin = NOW_MS + 45 * MIN_MS;
        let m = match_at(begin, MatchStatus::Upcoming);
        // 24h / 1h / 15m timers, all armed for the future.
        let r24 = rem(DAY_MS, NOW_MS + HOUR_MS);
        let r1h = rem(HOUR_MS, NOW_MS + HOUR_MS);
        let r15 = rem(15 * MIN_MS, NOW_MS + HOUR_MS);
        let plan = reschedule_plan(&[r24, r1h, r15], &[m], NOW_MS);
        // Exactly one alert; the two now-passed timers subsumed.
        assert_eq!(plan.alerts.len(), 1);
        let mut subsumed_leads: Vec<i64> =
            plan.alerts[0].subsumed.iter().map(|r| r.lead_ms).collect();
        subsumed_leads.sort_unstable();
        assert_eq!(subsumed_leads, vec![HOUR_MS, DAY_MS]);
        // The 15-min timer is still in the future → rewritten, not subsumed.
        assert_eq!(plan.updates.len(), 1);
        assert_eq!(plan.updates[0].lead_ms, 15 * MIN_MS);
        assert_eq!(plan.updates[0].notify_at_ms, begin - 15 * MIN_MS);
    }

    #[test]
    fn reschedule_earlier_jump_after_start_fires_no_alert() {
        let begin = NOW_MS - 10 * MIN_MS; // already started, past the grace
        let m = match_at(begin, MatchStatus::Upcoming);
        let r = rem(15 * MIN_MS, NOW_MS + HOUR_MS);
        let plan = reschedule_plan(&[r], &[m], NOW_MS);
        assert!(plan.alerts.is_empty(), "no pointless late heads-up");
        assert!(plan.cancels.is_empty());
    }

    #[test]
    fn stable_tft_renamed_stage_rewrites_the_pending_title_at_the_same_start() {
        let begin = NOW_MS + HOUR_MS;
        let mut stage = match_at(begin, MatchStatus::Upcoming);
        stage.sport = Sport::Tft;
        stage.league = "TFT".into();
        stage.team_a.label = "Day 1".into();
        stage.team_b.label.clear();
        let pending = reminder_seed(&stage, 15 * MIN_MS, &TimeZone::UTC, true).into_reminder(
            crate::types::PushSub {
                endpoint: "https://push/e".into(),
                p256dh: "p".into(),
                auth: "a".into(),
            },
        );
        assert_eq!(pending.title, "Day 1");
        stage.team_a.label = "Opening Round".into();

        let plan = reschedule_plan(std::slice::from_ref(&pending), &[stage], NOW_MS);
        assert_eq!(plan.updates.len(), 1);
        assert_eq!(plan.updates[0].title, "Opening Round");
        assert_eq!(plan.updates[0].notify_at_ms, pending.notify_at_ms);
        assert_eq!(plan.updates[0].url, pending.url);
        assert!(plan.alerts.is_empty());
    }

    #[test]
    fn reschedule_sub_epsilon_jitter_produces_no_update() {
        let begin = NOW_MS + 30 * MIN_MS;
        for (sport, league, title, old_body) in [
            (Sport::Cs2, "X", "A vs B", "X · 22:42 UTC"),
            (Sport::Tft, "TFT", "Day 1", "TFT · 22:42 UTC"),
        ] {
            let mut m = match_at(begin, MatchStatus::Upcoming);
            m.sport = sport;
            m.league = league.into();
            if sport == Sport::Tft {
                m.team_a.label = "Day 1".into();
                m.team_b.label.clear();
            }
            // 30s of jitter crossed a display minute without changing TBA status.
            let r = crate::store::Reminder {
                sport: sport.slug().into(),
                league: league.into(),
                title: title.into(),
                body: old_body.into(),
                url: crate::types::match_path(sport, m.id),
                tz: "UTC".into(),
                hour24: true,
                ..rem(15 * MIN_MS, begin - 15 * MIN_MS - 30_000)
            };
            let plan = reschedule_plan(&[r], &[m], NOW_MS);
            assert!(plan.updates.is_empty(), "{sport:?}: sub-minute jitter");
            assert!(plan.alerts.is_empty());
        }
    }

    #[test]
    fn reschedule_ignores_already_sent_timers() {
        // A delivered timer must never be rescheduled or collapsed, even if its
        // match moved earlier past its window — it already fired.
        let begin = NOW_MS + 45 * MIN_MS;
        let m = match_at(begin, MatchStatus::Upcoming);
        let mut r = rem(HOUR_MS, NOW_MS + HOUR_MS); // would "cross earlier" if pending
        r.sent = true;
        let plan = reschedule_plan(&[r], &[m], NOW_MS);
        assert!(plan.alerts.is_empty(), "no collapse for a delivered timer");
        assert!(
            plan.updates.is_empty(),
            "no reschedule for a delivered timer"
        );
        assert!(plan.cancel_alerts.is_empty());
    }

    #[test]
    fn reschedule_cancellation_notifies_and_clears_rows_via_store() {
        // End-to-end at the store seam: arm two timers, cancel the match, apply the
        // plan as the sender does — one notice out, every row gone.
        let conn = crate::store::open(":memory:").unwrap();
        let m = match_at(NOW_MS + 30 * MIN_MS, MatchStatus::Canceled);
        crate::store::add_reminder(&conn, &rem(HOUR_MS, NOW_MS + HOUR_MS)).unwrap();
        crate::store::add_reminder(&conn, &rem(15 * MIN_MS, NOW_MS + HOUR_MS)).unwrap();

        let all = crate::store::all_reminders(&conn).unwrap();
        let plan = reschedule_plan(&all, &[m], NOW_MS);
        assert_eq!(plan.cancel_alerts.len(), 1, "one cancellation notice");
        for c in &plan.cancels {
            crate::store::remove_reminder(&conn, &c.endpoint, c.match_id, &c.sport).unwrap();
        }
        assert!(
            crate::store::all_reminders(&conn).unwrap().is_empty(),
            "no reminders remain for the canceled match"
        );
    }

    #[test]
    fn reschedule_notifies_cancellation_even_after_every_timer_fired() {
        // The edge the sent-reminder latch covers: a match whose reminders were all
        // already delivered, then canceled. Loading *all* rows (not just unsent)
        // still surfaces it for one cancellation notice.
        let conn = crate::store::open(":memory:").unwrap();
        let m = match_at(NOW_MS + 30 * MIN_MS, MatchStatus::Canceled);
        crate::store::add_reminder(&conn, &rem(15 * MIN_MS, NOW_MS + HOUR_MS)).unwrap();
        // Deliver it — now the match has only a sent row.
        crate::store::mark_reminder_sent(&conn, "https://push/e", 1, "cs2", 15 * MIN_MS).unwrap();

        let all = crate::store::all_reminders(&conn).unwrap();
        assert!(all.iter().all(|r| r.sent), "the only row is delivered");
        let plan = reschedule_plan(&all, &[m], NOW_MS);
        assert_eq!(plan.cancel_alerts.len(), 1, "still notified after firing");
        assert_eq!(plan.cancels.len(), 1);
    }

    #[test]
    fn reschedule_canceled_match_notifies_once_and_drops_its_rows() {
        let begin = NOW_MS + 30 * MIN_MS;
        let m = match_at(begin, MatchStatus::Canceled);
        // Two pending timers for the one match.
        let r1h = rem(HOUR_MS, NOW_MS + HOUR_MS);
        let r15 = rem(15 * MIN_MS, NOW_MS + HOUR_MS);
        let plan = reschedule_plan(&[r1h, r15], &[m], NOW_MS);
        // Every row is dropped...
        assert_eq!(plan.cancels.len(), 2);
        // ...and exactly one cancellation notice is produced (collapsed per match).
        assert_eq!(plan.cancel_alerts.len(), 1);
        assert!(
            plan.cancel_alerts[0].body.contains("canceled"),
            "body: {}",
            plan.cancel_alerts[0].body
        );
        assert!(plan.updates.is_empty());
        assert!(plan.alerts.is_empty());
    }

    #[test]
    fn reschedule_earlier_jump_rewrites_db_and_subsumes_via_store() {
        // End-to-end at the store seam the push sender uses: arm two future timers,
        // reschedule the match earlier past the 1h window, then apply the plan
        // exactly as `reschedule_writes` + the sender loop do.
        let conn = crate::store::open(":memory:").unwrap();
        let begin = NOW_MS + 45 * MIN_MS;
        let m = match_at(begin, MatchStatus::Upcoming);
        crate::store::add_reminder(&conn, &rem(HOUR_MS, NOW_MS + HOUR_MS)).unwrap();
        crate::store::add_reminder(&conn, &rem(15 * MIN_MS, NOW_MS + HOUR_MS)).unwrap();

        let all = crate::store::all_reminders(&conn).unwrap();
        let plan = reschedule_plan(&all, &[m], NOW_MS);
        for u in &plan.updates {
            crate::store::update_reminder_schedule(&conn, u).unwrap();
        }
        assert_eq!(plan.alerts.len(), 1, "one collapsed alert");
        for alert in &plan.alerts {
            for s in &alert.subsumed {
                crate::store::mark_reminder_sent(
                    &conn,
                    &s.endpoint,
                    s.match_id,
                    &s.sport,
                    s.lead_ms,
                )
                .unwrap();
            }
        }

        // The 1h timer was subsumed (marked sent); the 15m timer was rewritten to
        // the new start and is still pending.
        let after = crate::store::all_reminders(&conn).unwrap();
        let pending: Vec<_> = after.iter().filter(|r| !r.sent).collect();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].lead_ms, 15 * MIN_MS);
        assert_eq!(pending[0].notify_at_ms, begin - 15 * MIN_MS);
        assert!(
            after.iter().any(|r| r.lead_ms == HOUR_MS && r.sent),
            "the 1h timer is the subsumed, now-sent one"
        );
    }

    #[test]
    fn reschedule_match_gone_from_window_is_left_alone() {
        let m = match_at(NOW_MS + 30 * MIN_MS, MatchStatus::Upcoming); // id 1
        let mut r = rem(15 * MIN_MS, NOW_MS);
        r.match_id = 99; // no such match in the window
        let plan = reschedule_plan(&[r], &[m], NOW_MS);
        assert!(plan.updates.is_empty());
        assert!(plan.alerts.is_empty());
        assert!(plan.cancels.is_empty());
    }

    #[test]
    fn mode_filter_splits_esports_and_traditional() {
        // "trad" = every traditional sport, no specific sport (the homepage's
        // sports mode; the client narrows it with the sport tabs).
        assert_eq!(mode_filter("trad"), (true, None));
        // A specific traditional sport.
        assert_eq!(mode_filter("mlb"), (true, Some(Sport::Mlb)));
        assert_eq!(mode_filter("football"), (true, Some(Sport::Soccer)));
        // A specific esports title.
        assert_eq!(mode_filter("cs2"), (false, Some(Sport::Cs2)));
        // "all"/unknown = all esports (the homepage's default mode).
        assert_eq!(mode_filter("all"), (false, None));
        assert_eq!(mode_filter(""), (false, None));
        // Regression: the legacy "soccer" slug no longer resolves, so it's treated
        // as unknown (all esports) rather than slipping in as a traditional sport.
        assert_eq!(mode_filter("soccer"), (false, None));
    }

    #[test]
    fn to_view_formats_venue_label_with_date_and_tz() {
        let la = crate::feed::zone("America/Los_Angeles").unwrap();
        let when = "2026-06-24T23:10:00Z".parse::<Timestamp>().unwrap();

        // A venue tz (MLB/NHL/F1) yields the same instant at the venue, with its
        // date + tz abbreviation, while the row clock stays in the viewer's tz.
        let mut m = at(when, MatchStatus::Upcoming);
        m.sport = Sport::Mlb;
        m.venue_tz = Some("America/New_York".into());
        let view = to_view(&m, &la, when, false);
        assert_eq!(view.clock_label, "\u{2007}4:10 PM"); // viewer tz (PDT), padded
        assert!(
            view.venue_label.ends_with("7:10 PM EDT"),
            "{}",
            view.venue_label
        );
        assert!(view.venue_label.contains("Jun 24"), "{}", view.venue_label);

        // No venue tz (esports) → no venue label, nothing to swap to.
        let mut e = at(when, MatchStatus::Upcoming);
        e.venue_tz = None;
        let venue_label = to_view(&e, &la, when, false).venue_label;
        assert!(venue_label.is_empty(), "{venue_label:?}");
    }

    #[test]
    fn to_view_blanks_the_clock_for_date_only_wrc() {
        // WRC rallies are date-only, anchored at noon UTC. Even for a viewer well
        // west of UTC the day must read as the rally's date (not slip a day back),
        // and the clock must be blank rather than a fabricated time.
        let la = crate::feed::zone("America/Los_Angeles").unwrap();
        let noon = "2026-01-22T12:00:00Z".parse::<Timestamp>().unwrap();
        let mut m = at(noon, MatchStatus::Upcoming);
        m.sport = Sport::Motorsport;
        m.league = "WRC".into();
        m.venue_tz = Some("Europe/Paris".into());
        m.date_only = true;
        let view = to_view(&m, &la, noon, false);
        assert_eq!(view.clock_label, "");
        assert!(view.venue_label.is_empty(), "{:?}", view.venue_label);
        assert_eq!(view.date_label, "Thursday, January 22");
    }

    #[test]
    fn to_view_blanks_the_clock_for_date_only_tft_but_not_a_noon_broadcast() {
        let la = crate::feed::zone("America/Los_Angeles").unwrap();
        let noon = "2026-01-22T12:00:00Z".parse::<Timestamp>().unwrap();
        let now = noon + SignedDuration::from_hours(1);
        let mut m = at(noon, MatchStatus::Upcoming);
        m.sport = Sport::Tft;
        m.date_only = true;
        let view = to_view(&m, &la, now, true);
        assert_eq!(view.clock_label, "");
        assert_eq!(view.date_label, "Thursday, January 22");
        assert_eq!(view.status, MatchStatus::Upcoming);

        // The same instant as a broadcast time is a real start.
        m.date_only = false;
        let view = to_view(&m, &la, now, true);
        assert_eq!(view.clock_label, "04:00");
        assert_eq!(view.status, MatchStatus::Live);
    }

    #[test]
    fn to_view_wec_placeholder_is_date_only_but_a_session_keeps_its_clock() {
        let la = crate::feed::zone("America/Los_Angeles").unwrap();
        let now = "2026-07-12T12:00:00Z".parse::<Timestamp>().unwrap();

        // A WEC round with no published schedule: a noon-anchored placeholder →
        // blank clock, no toggle (like WRC).
        let mut ph = at(now, MatchStatus::Upcoming);
        ph.sport = Sport::Motorsport;
        ph.league = "WEC".into();
        ph.date_only = true;
        let v = to_view(&ph, &la, now, false);
        assert_eq!(v.clock_label, "");
        assert!(v.venue_label.is_empty(), "{:?}", v.venue_label);

        // A real session (has a venue tz) keeps its clock and venue-time toggle.
        let mut sess = at(
            "2026-07-12T18:30:00Z".parse().unwrap(),
            MatchStatus::Upcoming,
        );
        sess.sport = Sport::Motorsport;
        sess.league = "WEC".into();
        sess.venue_tz = Some("America/Sao_Paulo".into());
        let vs = to_view(&sess, &la, now, false);
        assert!(!vs.clock_label.is_empty(), "{:?}", vs.clock_label);
        assert!(!vs.venue_label.is_empty(), "{:?}", vs.venue_label);
    }

    #[test]
    fn motor_plan_wrc_overall_then_power_when_finished() {
        use crate::types::MotorResultRef;
        let now = Timestamp::now();
        let stage = |label: &str, sess: &str, status: MatchStatus, begin: Timestamp| {
            let mut m = at(begin, status);
            m.sport = Sport::Motorsport;
            m.league = "WRC".into();
            m.team_a.label = label.into();
            m.motor_result_ref = Some(MotorResultRef {
                series: "WRC".into(),
                event_id: "rally-1".into(),
                session_id: sess.into(),
            });
            m
        };
        let rows = vec![
            stage(
                "SS1 Kuragaike",
                "s1",
                MatchStatus::Finished,
                now - SignedDuration::from_hours(3),
            ),
            stage(
                "SS19 Loutraki Power Stage",
                "ps",
                MatchStatus::Finished,
                now - SignedDuration::from_hours(1),
            ),
        ];
        let plan = motor_result_plan(&rows);
        // Overall (synthesized, empty session) first, then the Power Stage row.
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].0, "Overall classification");
        assert_eq!(plan[0].1.event_id, "rally-1");
        assert_eq!(plan[0].1.session_id, "");
        assert!(plan[1].0.contains("Power Stage"));
        assert_eq!(plan[1].1.session_id, "ps");
    }

    #[test]
    fn motor_plan_wrc_empty_until_rally_finishes() {
        use crate::types::MotorResultRef;
        let now = Timestamp::now();
        let mk = |label: &str, sess: &str, status: MatchStatus, begin: Timestamp| {
            let mut m = at(begin, status);
            m.sport = Sport::Motorsport;
            m.league = "WRC".into();
            m.team_a.label = label.into();
            m.motor_result_ref = Some(MotorResultRef {
                series: "WRC".into(),
                event_id: "r".into(),
                session_id: sess.into(),
            });
            m
        };
        // The latest-starting row (the power stage) is still upcoming → nothing yet.
        let rows = vec![
            mk(
                "SS1",
                "s1",
                MatchStatus::Finished,
                now - SignedDuration::from_hours(1),
            ),
            mk(
                "SS19 Power Stage",
                "ps",
                MatchStatus::Upcoming,
                now + SignedDuration::from_hours(2),
            ),
        ];
        let plan = motor_result_plan(&rows);
        assert!(plan.is_empty(), "{plan:?}");
    }

    #[test]
    fn motor_plan_sessions_in_start_order_finished_only() {
        use crate::types::MotorResultRef;
        let now = Timestamp::now();
        let sess = |label: &str, id: &str, status: MatchStatus, begin: Timestamp| {
            let mut m = at(begin, status);
            m.sport = Sport::Motorsport;
            m.league = "WEC".into();
            m.team_a.label = label.into();
            m.motor_result_ref = Some(MotorResultRef {
                series: "WEC".into(),
                event_id: "lm".into(),
                session_id: id.into(),
            });
            m
        };
        let rows = vec![
            sess("Race", "race", MatchStatus::Finished, now),
            sess(
                "Qualifying HYPERCAR",
                "q",
                MatchStatus::Finished,
                now - SignedDuration::from_hours(5),
            ),
            sess(
                "Warm Up",
                "wu",
                MatchStatus::Upcoming,
                now + SignedDuration::from_hours(1),
            ),
        ];
        let plan = motor_result_plan(&rows);
        // Finished only, sorted by start: quali (earlier) before race; warm-up dropped.
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].0, "Qualifying HYPERCAR");
        assert_eq!(plan[1].0, "Race");
    }

    #[test]
    fn motor_plan_empty_for_f1() {
        let now = Timestamp::now();
        let mut m = at(now, MatchStatus::Finished);
        m.sport = Sport::Motorsport;
        m.league = "F1".into(); // F1 carries no motor_result_ref
        let plan = motor_result_plan(&[m]);
        assert!(plan.is_empty(), "{plan:?}");
    }

    #[test]
    fn motor_cache_negative_ttl_refetches_errors_sooner_than_empties() {
        use crate::types::MotorResultRow;
        let now = Timestamp::now();
        let cached = |rows: Vec<MotorResultRow>, errored: bool, age_min: i64| CachedMotorResult {
            rows,
            fetched_at: now - SignedDuration::from_mins(age_min),
            errored,
        };
        let row = MotorResultRow::default();
        // A non-empty (finished, immutable) result is fresh forever.
        assert!(motor_cache_fresh(&cached(vec![row], false, 10_000), now));
        // A failed fetch is negative-cached: fresh briefly, then re-checked once
        // the short error TTL lapses (so a slow-failing endpoint isn't re-hit on
        // every view, but recovers quickly).
        assert!(motor_cache_fresh(
            &cached(vec![], true, MOTOR_RESULT_ERR_TTL_MIN - 1),
            now
        ));
        assert!(!motor_cache_fresh(
            &cached(vec![], true, MOTOR_RESULT_ERR_TTL_MIN + 1),
            now
        ));
        // An empty *success* (results not posted yet) stays fresh longer than an
        // error — past the error TTL, up to the longer empty TTL.
        assert!(motor_cache_fresh(
            &cached(vec![], false, MOTOR_RESULT_ERR_TTL_MIN + 1),
            now
        ));
        assert!(!motor_cache_fresh(
            &cached(vec![], false, MOTOR_RESULT_TTL_MIN + 1),
            now
        ));
    }

    #[test]
    fn homepage_carries_an_inferred_live_match_past_midnight_until_the_grace_ends() {
        // 00:30 on Jun 30. The feed still calls both matches upcoming.
        let now = "2026-06-30T00:30:00Z".parse::<Timestamp>().unwrap();
        let tz = &TimeZone::UTC;
        let on_air = at(
            now - LIVE_GRACE + SignedDuration::from_mins(1),
            MatchStatus::Upcoming,
        );
        let mut expired = at(now - LIVE_GRACE, MatchStatus::Upcoming);
        expired.id = 2;
        let snap = snapshot_from(vec![expired, on_air], now);

        let view = homepage_render(&snap, config(), now, "all", tz, true);
        let rows: Vec<_> = view
            .days
            .iter()
            .flat_map(|d| d.leagues.iter().map(move |lg| (d, lg)))
            .flat_map(|(d, lg)| lg.matches.iter().map(move |m| (d, m)))
            .map(|(d, m)| (d.day_key.as_str(), m.id, m.status))
            .collect();
        // Under the day it started, not under today.
        assert_eq!(rows, [("2026-06-29", 1, MatchStatus::Live)]);
        assert_eq!(view.today_key, "2026-06-30");

        // Today's own page (no `live_from`) leaves it to the day before.
        let start = local_day_start(tz, tz.to_datetime(now).date());
        let end = start + SignedDuration::from_hours(24);
        let day = matches_in_window(&snap, false, None, start, end, tz, now, true, None);
        assert_eq!(day, []);
    }

    #[test]
    fn homepage_carries_a_date_only_row_only_when_it_is_stored_as_live() {
        // 00:30 on Jul 1 in Tokyo, 3.5 h after the row's nominal noon UTC.
        let now = "2026-06-30T15:30:00Z".parse::<Timestamp>().unwrap();
        let tz = crate::feed::zone("Asia/Tokyo").unwrap();
        let noon = "2026-06-30T12:00:00Z".parse().unwrap();
        let carried = |status, date_only| {
            let mut m = at(noon, status);
            m.sport = Sport::Tft;
            m.date_only = date_only;
            let snap = snapshot_from(vec![m], now);
            homepage_rows(&snap, config(), now, "all", &tz, true)
                .0
                .len()
        };
        assert_eq!(carried(MatchStatus::Upcoming, true), 0);
        assert_eq!(carried(MatchStatus::Live, true), 1);
        // A broadcast time that happens to be noon UTC is a real start.
        assert_eq!(carried(MatchStatus::Upcoming, false), 1);
    }

    #[test]
    fn homepage_rows_carries_over_recent_live_from_previous_day() {
        // Just after local midnight (00:30 EDT on Jun 30), so "today" starts at
        // Jun 30 04:00Z. A match that began late the previous evening and is still
        // live sits before the window start — it must be carried over so it doesn't
        // vanish the instant the day ticks over, but only within the 8h stuck-status
        // grace, and only while genuinely live.
        let now = "2026-06-30T04:30:00Z".parse::<Timestamp>().unwrap();
        let tz = crate::feed::zone("America/New_York").unwrap();
        let cfg = config();

        // Started 23:00 EDT the night before (Jun 30 03:00Z) — before today's start,
        // ~1.5h ago, still live → carried over.
        let recent_live = demo_match(
            1,
            Sport::Cs2,
            "IEM",
            "s",
            "2026-06-30T03:00:00Z".parse().unwrap(),
            MatchStatus::Live,
            3,
            demo_team("A", Some(1)),
            demo_team("B", Some(0)),
        );
        // Live but began 10.5h ago (Jun 29 18:00Z) — past the 8h grace, so its
        // "live" is presumed stuck and it is NOT carried over.
        let stale_live = demo_match(
            2,
            Sport::Cs2,
            "IEM",
            "s",
            "2026-06-29T18:00:00Z".parse().unwrap(),
            MatchStatus::Live,
            3,
            demo_team("C", Some(1)),
            demo_team("D", Some(0)),
        );
        // Finished on the previous day, within the grace band by time — only live
        // matches carry over, so this stays dropped.
        let finished_prev = demo_match(
            3,
            Sport::Cs2,
            "IEM",
            "s",
            "2026-06-30T03:30:00Z".parse().unwrap(),
            MatchStatus::Finished,
            3,
            demo_team("E", Some(2)),
            demo_team("F", Some(1)),
        );

        let snap = snapshot_from(vec![recent_live, stale_live, finished_prev], now);
        let (rows, _meta) = homepage_rows(&snap, cfg, now, "all", &tz, false);
        let ids: Vec<i64> = rows.iter().map(|m| m.id).collect();
        assert!(
            ids.contains(&1),
            "recent live from the previous evening should carry over"
        );
        assert!(
            !ids.contains(&2),
            "live-but-stale past the 8h grace should be dropped"
        );
        assert!(
            !ids.contains(&3),
            "a finished previous-day match should not carry over"
        );
    }

    #[test]
    fn homepage_rows_windows_and_includes_live() {
        let now = "2026-06-30T18:00:00Z".parse::<Timestamp>().unwrap();
        let tz = crate::feed::zone("America/New_York").unwrap();
        let cfg = config();

        // A live match (in window), a far-future match (past the esports horizon),
        // and a canceled one (always dropped).
        let mut live = demo_match(
            1,
            Sport::Cs2,
            "IEM",
            "s",
            now,
            MatchStatus::Live,
            3,
            demo_team("A", Some(1)),
            demo_team("B", Some(0)),
        );
        live.series_name = "Katowice 2026".to_string();
        let far = demo_match(
            2,
            Sport::Cs2,
            "IEM",
            "s",
            now + SignedDuration::from_hours(400 * 24),
            MatchStatus::Upcoming,
            3,
            demo_team("C", None),
            demo_team("D", None),
        );
        let mut canceled = demo_match(
            3,
            Sport::Cs2,
            "IEM",
            "s",
            now,
            MatchStatus::Canceled,
            3,
            demo_team("E", None),
            demo_team("F", None),
        );
        canceled.series_name = "Katowice 2026".to_string();

        let snap = snapshot_from(vec![live, far, canceled], now);
        let (rows, meta) = homepage_rows(&snap, cfg, now, "all", &tz, false);
        let ids: Vec<i64> = rows.iter().map(|m| m.id).collect();
        assert!(ids.contains(&1), "live match should be in window");
        assert!(!ids.contains(&2), "match past horizon should be excluded");
        assert!(!ids.contains(&3), "canceled match should be dropped");
        assert!(!meta.stale);
    }

    /// A motorsport row starting `hours` after `now`.
    fn motor(
        id: i64,
        league: &str,
        event: &str,
        now: Timestamp,
        hours: i64,
        status: MatchStatus,
    ) -> NormalizedMatch {
        let mut m = at(now + SignedDuration::from_hours(hours), status);
        m.id = id;
        m.sport = Sport::Motorsport;
        m.league = league.into();
        m.series_name = event.into();
        m
    }

    /// The homepage's rows for `filter`, as `(sport, id)` in page order.
    fn homepage_ids(
        matches: Vec<NormalizedMatch>,
        now: Timestamp,
        filter: &str,
    ) -> Vec<(Sport, i64)> {
        let snap = snapshot_from(matches, now);
        homepage_render(&snap, config(), now, filter, &TimeZone::UTC, true)
            .days
            .iter()
            .flat_map(|d| &d.leagues)
            .flat_map(|lg| &lg.matches)
            .map(|m| (m.sport, m.id))
            .collect()
    }

    #[test]
    fn homepage_look_ahead_follows_the_sport_filter() {
        let now = "2026-06-30T18:00:00Z".parse::<Timestamp>().unwrap();
        let mut mlb = at(now, MatchStatus::Live);
        mlb.sport = Sport::Mlb;
        let rows = vec![
            mlb,
            motor(2, "F1", "British GP", now, 1000, MatchStatus::Upcoming),
        ];
        let mlb = (Sport::Mlb, 1);
        let f1 = (Sport::Motorsport, 2);
        assert_eq!(homepage_ids(rows.clone(), now, "mlb"), [mlb]);
        assert_eq!(homepage_ids(rows.clone(), now, "motorsport"), [f1]);
        assert_eq!(homepage_ids(rows.clone(), now, "trad"), [mlb, f1]);
        // The esports page takes no motorsport, however far out.
        assert_eq!(homepage_ids(rows, now, "all"), []);
    }

    #[test]
    fn homepage_look_ahead_ignores_another_sports_id() {
        // An id is only unique within its sport.
        let now = "2026-06-30T18:00:00Z".parse::<Timestamp>().unwrap();
        let mut mlb = at(now, MatchStatus::Live);
        mlb.sport = Sport::Mlb;
        let f1 = motor(mlb.id, "F1", "British GP", now, 240, MatchStatus::Upcoming);
        assert_eq!(
            homepage_ids(vec![mlb, f1], now, "trad"),
            [(Sport::Mlb, 1), (Sport::Motorsport, 1)]
        );
    }

    #[test]
    fn homepage_hides_canceled_motorsport_sessions() {
        // One canceled session inside the regular window and one past its end.
        let now = "2026-06-30T18:00:00Z".parse::<Timestamp>().unwrap();
        let rows = vec![
            motor(1, "WEC", "Fuji", now, 1, MatchStatus::Canceled),
            motor(2, "WEC", "Fuji", now, 2, MatchStatus::Upcoming),
            motor(3, "WEC", "Fuji", now, 96, MatchStatus::Canceled),
            motor(4, "WEC", "Fuji", now, 97, MatchStatus::Upcoming),
        ];
        assert_eq!(
            homepage_ids(rows, now, "trad"),
            [(Sport::Motorsport, 2), (Sport::Motorsport, 4)]
        );
    }

    #[test]
    fn homepage_look_ahead_picks_the_next_event_per_series() {
        // F1's next event shares its name with a later MotoGP one, which must
        // not come along.
        let now = "2026-06-30T18:00:00Z".parse::<Timestamp>().unwrap();
        let rows = vec![
            motor(1, "F1", "British GP", now, 240, MatchStatus::Upcoming),
            motor(2, "MotoGP", "Italian GP", now, 120, MatchStatus::Upcoming),
            motor(3, "MotoGP", "British GP", now, 720, MatchStatus::Upcoming),
        ];
        assert_eq!(
            homepage_ids(rows, now, "trad"),
            [(Sport::Motorsport, 2), (Sport::Motorsport, 1)]
        );
    }

    #[test]
    fn homepage_look_ahead_passes_an_event_a_missed_refresh_left_upcoming() {
        let now = "2026-06-30T18:00:00Z".parse::<Timestamp>().unwrap();
        let rows = vec![
            motor(1, "F1", "Austrian GP", now, -168, MatchStatus::Upcoming),
            motor(2, "F1", "British GP", now, 240, MatchStatus::Upcoming),
        ];
        assert_eq!(homepage_ids(rows, now, "trad"), [(Sport::Motorsport, 2)]);
    }

    #[test]
    fn homepage_releases_next_f1_round_after_a_late_night_legacy_practice() {
        let start: Timestamp = "2026-11-20T07:00:00Z".parse().unwrap();
        let tz = crate::feed::zone("America/Los_Angeles").unwrap();
        let mut practice = motor(1, "F1", "Las Vegas GP", start, 0, MatchStatus::Upcoming);
        practice.team_a.label = "Practice 1".into();
        let next = motor(2, "F1", "Qatar GP", start, 168, MatchStatus::Upcoming);
        let snap = snapshot_from(vec![practice, next], start);
        for (now, status, id) in [
            ("2026-11-20T07:59:59Z", MatchStatus::Live, 1),
            ("2026-11-20T08:00:00Z", MatchStatus::Finished, 2),
            ("2026-11-20T09:30:00Z", MatchStatus::Finished, 2),
        ] {
            let now = now.parse().unwrap();
            assert_eq!(to_view(&snap.matches[0], &tz, now, true).status, status);
            let (home, _) = homepage_rows(&snap, config(), now, "trad", &tz, true);
            assert_eq!(home.iter().map(|m| m.id).collect::<Vec<_>>(), [id]);
        }
    }

    #[test]
    fn homepage_uses_the_old_live_grace_for_a_stale_f1_midnight_anchor() {
        let start: Timestamp = "2026-05-01T00:00:00Z".parse().unwrap();
        let mut practice = motor(1, "F1", "Miami GP", start, 0, MatchStatus::Upcoming);
        practice.team_a.label = "Practice 1".into();
        let mut db = crate::store::open(":memory:").unwrap();
        crate::store::upsert_and_prune(&mut db, &[practice], start.as_millisecond(), 0, &[])
            .unwrap();
        let rows = crate::store::load_all(&db).unwrap();
        for (now, status) in [
            ("2026-05-01T04:59:59Z", MatchStatus::Live),
            ("2026-05-01T05:00:00Z", MatchStatus::Finished),
        ] {
            assert_eq!(
                to_view(&rows[0], &TimeZone::UTC, now.parse().unwrap(), true).status,
                status
            );
        }
    }

    #[test]
    fn homepage_uses_the_f1_cutoff_reloaded_from_sqlite() {
        let start: Timestamp = "2026-11-20T07:00:00Z".parse().unwrap();
        let cutoff = "2026-11-20T08:30:00Z".parse().unwrap();
        let tz = crate::feed::zone("America/Los_Angeles").unwrap();
        let mut practice = motor(1, "F1", "Las Vegas GP", start, 0, MatchStatus::Upcoming);
        practice.team_a.label = "Practice 1".into();
        practice.motor_live_until = Some(cutoff);
        let next = motor(2, "F1", "Qatar GP", start, 168, MatchStatus::Upcoming);
        let mut db = crate::store::open(":memory:").unwrap();
        crate::store::upsert_and_prune(&mut db, &[practice, next], start.as_millisecond(), 0, &[])
            .unwrap();
        let snap = snapshot_from(crate::store::load_all(&db).unwrap(), start);
        let before = "2026-11-20T08:29:59Z".parse().unwrap();
        let home = homepage_render(&snap, config(), before, "trad", &tz, true);
        assert_eq!(home.days[0].day_key, "2026-11-19");
        assert_eq!(home.days[0].leagues[0].matches[0].status, MatchStatus::Live);
        assert_eq!(
            to_view(&snap.matches[0], &tz, cutoff, true).status,
            MatchStatus::Finished
        );
        let (home, _) = homepage_rows(&snap, config(), cutoff, "trad", &tz, true);
        assert_eq!(home.iter().map(|m| m.id).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn homepage_releases_the_next_motogp_round_after_a_missed_refresh() {
        let start = "2026-06-30T12:00:00Z".parse::<Timestamp>().unwrap();
        let midnight = "2026-06-30T14:30:00Z".parse::<Timestamp>().unwrap();
        let tz = crate::feed::zone("Australia/Brisbane").unwrap();
        for cutoff in [None, Some("2026-06-30T14:00:00Z".parse().unwrap())] {
            for status in [MatchStatus::Upcoming, MatchStatus::Live] {
                let mut race = motor(1, "MotoGP", "First GP", start, 0, status);
                race.motor_live_until = cutoff;
                let next = motor(2, "MotoGP", "Next GP", start, 480, MatchStatus::Upcoming);
                let snap = snapshot_from(vec![race, next], start - SignedDuration::from_mins(1));
                for now in [midnight, midnight + SignedDuration::from_mins(10)] {
                    assert_eq!(
                        to_view(&snap.matches[0], &tz, now, true).status,
                        MatchStatus::Finished
                    );
                    let (home, _) = homepage_rows(&snap, config(), now, "trad", &tz, true);
                    assert_eq!(home.iter().map(|m| m.id).collect::<Vec<_>>(), [2]);
                }
            }
        }
    }

    fn reload_date_only_motorsport(
        league: &str,
        status: MatchStatus,
        cutoff: Option<Timestamp>,
    ) -> Snapshot {
        let start = "2026-06-30T12:00:00Z".parse::<Timestamp>().unwrap();
        let later = "2026-07-30T12:00:00Z".parse().unwrap();
        let mut round = motor(1, league, "Current round", start, 0, status);
        round.date_only = true;
        round.motor_live_until = cutoff;
        let mut next = motor(2, league, "Later round", later, 0, MatchStatus::Upcoming);
        next.date_only = true;
        next.motor_live_until = Some("2026-07-31T10:00:00Z".parse().unwrap());
        let mut db = crate::store::open(":memory:").unwrap();
        crate::store::upsert_and_prune(&mut db, &[round, next], start.as_millisecond(), 0, &[])
            .unwrap();
        snapshot_from(crate::store::load_all(&db).unwrap(), start)
    }

    #[test]
    fn homepage_date_only_motorsport_releases_the_next_round_at_the_saved_cutoff() {
        use MatchStatus::{Finished, Live, Upcoming};
        let tz = crate::feed::zone("Asia/Tokyo").unwrap();
        let before = "2026-07-03T09:59:00Z".parse().unwrap();
        let cutoff = "2026-07-03T10:00:00Z".parse().unwrap();
        for league in ["WRC", "WEC", "MotoGP"] {
            for status in [Upcoming, Live] {
                let snap = reload_date_only_motorsport(league, status, Some(cutoff));
                let round = snap.matches.iter().find(|m| m.id == 1).unwrap();
                assert_eq!(
                    effective_status(round, before),
                    status,
                    "{league} {status:?}"
                );
                let next = next_motorsport_events(&snap, before);
                assert_eq!(next.iter().map(|m| m.id).collect::<Vec<_>>(), [1]);
                assert_eq!(
                    homepage_rows(&snap, config(), before, "trad", &tz, true).0,
                    []
                );
                assert_eq!(
                    effective_status(round, cutoff),
                    Finished,
                    "{league} {status:?}"
                );
                let (home, _) = homepage_rows(&snap, config(), cutoff, "trad", &tz, true);
                assert_eq!(home.iter().map(|m| m.id).collect::<Vec<_>>(), [2]);
                assert_eq!(home[0].status, Upcoming);
                assert_eq!(home[0].clock_label, "");
            }
        }
    }

    #[test]
    fn homepage_date_only_motorsport_carries_only_confirmed_live_within_eight_hours() {
        use MatchStatus::{Live, Upcoming};
        let tz = crate::feed::zone("Asia/Tokyo").unwrap();
        let after_midnight = "2026-06-30T15:30:00Z".parse().unwrap();
        let past_carry = "2026-06-30T20:01:00Z".parse().unwrap();
        let cutoff = "2026-07-03T10:00:00Z".parse().unwrap();
        for league in ["WRC", "WEC", "MotoGP"] {
            for (status, deadline, expected) in [
                (Upcoming, Some(cutoff), &[][..]),
                (Live, Some(cutoff), &[1][..]),
                (Live, None, &[][..]),
            ] {
                let snap = reload_date_only_motorsport(league, status, deadline);
                let home = homepage_render(&snap, config(), after_midnight, "trad", &tz, true);
                assert_eq!(home.today_key, "2026-07-01");
                let carried: Vec<_> = home
                    .days
                    .iter()
                    .flat_map(|d| {
                        d.leagues.iter().flat_map(move |lg| {
                            lg.matches.iter().map(move |m| (d.day_key.as_str(), m))
                        })
                    })
                    .collect();
                assert_eq!(
                    carried.iter().map(|(_, m)| m.id).collect::<Vec<_>>(),
                    expected,
                    "{league} {status:?} {deadline:?}"
                );
                for (day, row) in carried {
                    assert_eq!(day, "2026-06-30");
                    assert_eq!(row.status, Live);
                    assert_eq!(row.clock_label, "");
                }
                assert_eq!(
                    homepage_rows(&snap, config(), past_carry, "trad", &tz, true).0,
                    []
                );
            }
        }
    }

    #[test]
    fn homepage_date_only_motorsport_uses_a_single_day_for_legacy_rows_and_keeps_terminal_reports()
    {
        use MatchStatus::{Canceled, Finished, Live, Upcoming};
        let tz = crate::feed::zone("Asia/Tokyo").unwrap();
        let before = "2026-07-01T09:59:00Z".parse().unwrap();
        let cutoff = "2026-07-01T10:00:00Z".parse().unwrap();
        for league in ["WRC", "WEC", "MotoGP"] {
            for (stored, prior, after) in [
                (Live, Upcoming, Finished),
                (Upcoming, Upcoming, Finished),
                (Finished, Finished, Finished),
                (Canceled, Canceled, Canceled),
            ] {
                let snap = reload_date_only_motorsport(league, stored, None);
                let round = snap.matches.iter().find(|m| m.id == 1).unwrap();
                assert_eq!(
                    effective_status(round, before),
                    prior,
                    "{league} {stored:?}"
                );
                assert_eq!(
                    effective_status(round, cutoff),
                    after,
                    "{league} {stored:?}"
                );
                let (home, _) = homepage_rows(&snap, config(), cutoff, "trad", &tz, true);
                assert_eq!(home.iter().map(|m| m.id).collect::<Vec<_>>(), [2]);
            }
        }
    }

    #[test]
    fn homepage_carries_a_confirmed_wec_race_ten_hours_after_its_start() {
        let start = "2026-06-30T12:30:00Z".parse::<Timestamp>().unwrap();
        let now = "2026-06-30T22:30:00Z".parse::<Timestamp>().unwrap();
        let cutoff = "2026-06-30T22:45:00Z".parse::<Timestamp>().unwrap();
        let tz = crate::feed::zone("Australia/Brisbane").unwrap();
        let mut race = motor(1, "WEC", "First WEC Race", start, 0, MatchStatus::Live);
        race.motor_live_until = Some(cutoff);
        let next = motor(2, "WEC", "Next WEC Race", start, 480, MatchStatus::Upcoming);
        let snap = snapshot_from(vec![race, next], now);
        let home = homepage_render(&snap, config(), now, "trad", &tz, true);
        let carried: Vec<_> = home
            .days
            .iter()
            .flat_map(|d| {
                d.leagues
                    .iter()
                    .flat_map(|lg| &lg.matches)
                    .map(|m| (d.day_key.as_str(), m.id, m.status))
            })
            .collect();
        assert_eq!(carried, [("2026-06-30", 1, MatchStatus::Live)]);
        let (home, _) = homepage_rows(&snap, config(), cutoff, "trad", &tz, true);
        assert_eq!(home.iter().map(|m| m.id).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn homepage_keeps_the_whole_of_an_event_under_way() {
        // From today's start on: finished earlier today, live, and on or past
        // the window's end. Yesterday's session belongs to the earlier days.
        let now = "2026-06-30T18:00:00Z".parse::<Timestamp>().unwrap();
        let rows = vec![
            motor(1, "WEC", "Fuji", now, -24, MatchStatus::Finished),
            motor(2, "WEC", "Fuji", now, -6, MatchStatus::Finished),
            motor(3, "WEC", "Fuji", now, -1, MatchStatus::Live),
            motor(4, "WEC", "Fuji", now, 48, MatchStatus::Upcoming),
            motor(5, "WEC", "Fuji", now, 96, MatchStatus::Upcoming),
            // Exactly the window's end.
            motor(7, "WEC", "Fuji", now, 54, MatchStatus::Upcoming),
            motor(6, "WEC", "Bahrain", now, 480, MatchStatus::Upcoming),
        ];
        assert_eq!(
            homepage_ids(rows, now, "trad"),
            [2, 3, 4, 7, 5].map(|id| (Sport::Motorsport, id))
        );
    }

    #[test]
    fn homepage_rows_trad_surfaces_far_future_motorsport_via_next_event_append() {
        // An F1 session 30 days out is well past TRAD_FORWARD_DAYS (2) and so
        // `matches_in_window` drops it. The traditional branch must still surface
        // it via the `next_motorsport_events` append loop — this test proves that
        // branch runs and produces the expected row.
        let now = "2026-06-30T18:00:00Z".parse::<Timestamp>().unwrap();
        let tz = crate::feed::zone("America/New_York").unwrap();
        let cfg = config();

        // F1 session far beyond the short traditional window.
        let mut f1 = demo_match(
            100,
            Sport::Motorsport,
            "F1",
            "s",
            now + SignedDuration::from_hours(30 * 24),
            MatchStatus::Upcoming,
            1,
            demo_team("Race", None),
            demo_team("", None),
        );
        f1.series_name = "British Grand Prix 2026".to_string();

        // An in-window MLB game so the snapshot has traditional content and the
        // dedup path is exercised.
        let mlb = demo_match(
            101,
            Sport::Mlb,
            "MLB",
            "s",
            now + SignedDuration::from_hours(2),
            MatchStatus::Upcoming,
            1,
            demo_team("NYY", None),
            demo_team("BOS", None),
        );

        let snap = snapshot_from(vec![f1, mlb], now);
        let (rows, _meta) = homepage_rows(&snap, cfg, now, "trad", &tz, false);
        let ids: Vec<i64> = rows.iter().map(|m| m.id).collect();

        assert!(ids.contains(&101), "in-window MLB game should be present");
        // The far-future F1 session must appear via the motorsport-append branch.
        assert!(
            ids.contains(&100),
            "far-future F1 session should be surfaced by next_motorsport_events append; ids={ids:?}"
        );
    }

    #[test]
    fn day_labels_match_strftime_over_a_year() {
        let tz = crate::feed::zone("America/New_York").unwrap();
        // 2026-06-24 is a Wednesday (sanity anchor).
        let anchor = tz
            .to_datetime("2026-06-24T16:00:00Z".parse::<Timestamp>().unwrap())
            .date();
        assert_eq!(day_label(anchor), "Wednesday, June 24");
        assert_eq!(short_day_label(anchor), "Wed, Jun 24");
        // The static-table lookups must stay byte-identical to strftime across
        // every weekday and month.
        let base = jiff::civil::date(2026, 1, 1);
        for d in 0..400 {
            let day = base + d.days();
            assert_eq!(
                day_label(day),
                format!(
                    "{}, {} {}",
                    day.strftime("%A"),
                    day.strftime("%B"),
                    day.day()
                ),
            );
            assert_eq!(
                short_day_label(day),
                format!(
                    "{}, {} {}",
                    day.strftime("%a"),
                    day.strftime("%b"),
                    day.day()
                ),
            );
        }
    }

    #[test]
    fn homepage_render_groups_synthetic_snapshot_in_day_order() {
        let now = "2026-06-30T18:00:00Z".parse::<Timestamp>().unwrap();
        let tz = crate::feed::zone("America/New_York").unwrap();
        let cfg = config();
        let snap = synthetic_snapshot(300, now);

        let view = homepage_render(&snap, cfg, now, "all", &tz, false);
        assert!(!view.days.is_empty(), "expected grouped days");
        // Each day heads one group, and the groups ascend.
        let keys: Vec<&str> = view.days.iter().map(|d| d.day_key.as_str()).collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(keys, sorted, "each day should head one group, in order");
    }

    #[test]
    fn enrich_streams_marks_live_and_appends_costreamers() {
        use crate::twitch::LiveInfo;
        let base = vec![
            StreamView {
                url: "https://www.twitch.tv/esl_csgo".into(),
                official: true,
                group: "official".into(),
                ..Default::default()
            },
            StreamView {
                url: "https://www.twitch.tv/offline_chan".into(),
                group: "official".into(),
                ..Default::default()
            },
        ];
        let live: std::collections::HashMap<String, LiveInfo> = [
            (
                "esl_csgo".to_string(),
                LiveInfo {
                    viewers: 5000,
                    game: "Counter-Strike".into(),
                    language: "en".into(),
                },
            ),
            (
                "caedrel".to_string(),
                LiveInfo {
                    viewers: 20000,
                    game: "Counter-Strike 2".into(),
                    language: "en".into(),
                },
            ),
            (
                "gaules".to_string(),
                LiveInfo {
                    viewers: 375,
                    game: "Back 4 Blood".into(),
                    language: "pt".into(),
                },
            ),
            (
                "esl_csgo".to_string(),
                LiveInfo {
                    viewers: 5000,
                    game: "Counter-Strike".into(),
                    language: "en".into(),
                },
            ),
        ]
        .into_iter()
        .collect();
        let seeds = vec![
            "caedrel".to_string(),
            "gaules".to_string(),
            "esl_csgo".to_string(),
        ];
        let out = enrich_streams(base, &live, &seeds, "counter-strike");

        // Base official stream marked live with viewers.
        assert!(out[0].live && out[0].viewers == Some(5000));
        // Offline base stream untouched.
        assert!(!out[1].live && out[1].viewers.is_none());
        // caedrel (live, matching game) appended as a costream.
        let caedrel = out
            .iter()
            .find(|s| s.url.contains("caedrel"))
            .expect("caedrel appended");
        assert!(
            caedrel.live
                && caedrel.viewers == Some(20000)
                && caedrel.group == "costream"
                && !caedrel.official
        );
        assert_eq!(caedrel.language, "en"); // Helix stream language carried onto the co-stream
        // gaules live but on the wrong game → NOT appended.
        assert!(out.iter().all(|s| !s.url.contains("gaules")));
        // esl_csgo is already a base stream → not double-appended as a costream.
        assert_eq!(out.iter().filter(|s| s.url.contains("esl_csgo")).count(), 1);
    }

    #[test]
    fn enrich_streams_empty_needle_appends_no_costreamers() {
        use crate::twitch::LiveInfo;
        let live: std::collections::HashMap<String, LiveInfo> = [(
            "x".to_string(),
            LiveInfo {
                viewers: 1,
                game: "whatever".into(),
                language: "en".into(),
            },
        )]
        .into_iter()
        .collect();
        let out = enrich_streams(Vec::new(), &live, &["x".to_string()], "");
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn enrich_soop_marks_live_and_appends_live_seeds() {
        let base = vec![
            StreamView {
                url: "https://www.sooplive.com/lck".into(),
                language: "ko".into(),
                official: true,
                main: true,
                curated: true,
                ..Default::default()
            },
            // A non-SOOP stream must be left untouched.
            StreamView {
                url: "https://www.twitch.tv/riotgames".into(),
                official: true,
                ..Default::default()
            },
        ];
        let live: std::collections::HashMap<String, crate::soop::LiveInfo> = [
            ("lck".to_string(), crate::soop::LiveInfo { viewers: 5000 }),
            (
                "faker".to_string(),
                crate::soop::LiveInfo { viewers: 12000 },
            ),
        ]
        .into_iter()
        .collect();
        // faker is live and appended; offline_bj is not in `live` so it's skipped.
        let seeds = vec!["faker".to_string(), "offline_bj".to_string()];
        let out = enrich_soop(base, &live, &seeds);

        // Base SOOP stream marked live with viewers.
        let lck = out
            .iter()
            .find(|s| s.url.ends_with("/lck"))
            .expect("lck present");
        assert!(lck.live && lck.viewers == Some(5000));
        // Non-SOOP stream untouched.
        let tw = out.iter().find(|s| s.url.contains("twitch")).unwrap();
        assert!(!tw.live && tw.viewers.is_none());
        // faker appended as a Korean costream.
        let faker = out
            .iter()
            .find(|s| s.url.ends_with("/faker"))
            .expect("faker appended");
        assert!(
            faker.live
                && faker.viewers == Some(12000)
                && faker.group == "costream"
                && faker.language == "ko"
                && !faker.official
        );
        // Offline seed not appended.
        assert!(out.iter().all(|s| !s.url.contains("offline_bj")));
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn enrich_soop_skips_seed_already_present_as_base() {
        let base = vec![StreamView {
            url: "https://play.sooplive.com/lck".into(),
            official: true,
            ..Default::default()
        }];
        let live: std::collections::HashMap<String, crate::soop::LiveInfo> =
            [("lck".to_string(), crate::soop::LiveInfo { viewers: 5000 })]
                .into_iter()
                .collect();
        // "lck" is already the base channel → must not be double-appended.
        let out = enrich_soop(base, &live, &["lck".to_string()]);
        assert_eq!(out.iter().filter(|s| s.url.contains("lck")).count(), 1);
        assert!(out[0].live && out[0].viewers == Some(5000));
    }

    #[test]
    fn league_keywords_alias_plus_raw_token() {
        let mut al = std::collections::HashMap::new();
        al.insert(
            "Mid-Season Invitational".to_string(),
            vec!["MSI".to_string()],
        );
        let k = league_keywords("Mid-Season Invitational", &al);
        assert!(k.iter().any(|i| i == "msi"));
        assert!(k.iter().any(|i| i == "mid-season invitational"));
        // No alias → raw league token only (lowercased).
        assert_eq!(
            league_keywords("LEC", &std::collections::HashMap::new()),
            vec!["lec".to_string()]
        );
        // Empty league → no keywords.
        let keywords = league_keywords("", &std::collections::HashMap::new());
        assert!(keywords.is_empty(), "{keywords:?}");
    }

    #[test]
    // A literal table — fixture rows, not logic. Its length is its content.
    #[allow(clippy::too_many_lines)]
    fn event_day_keywords_widens_to_the_same_event_slate() {
        let base = "2026-07-04T06:00:00Z".parse::<Timestamp>().unwrap();
        let team = |label: &str, name: &str, abbrev: &str| NormalizedTeam {
            label: label.into(),
            name: name.into(),
            abbrev: abbrev.into(),
            score: None,
        };
        let mk = |id: i64,
                  series: &str,
                  sport: Sport,
                  hrs: i64,
                  a: NormalizedTeam,
                  b: NormalizedTeam| {
            let mut m = NormalizedMatch::team_sport(
                id,
                sport,
                "Mid-Season Invitational",
                base + SignedDuration::from_hours(hrs),
                MatchStatus::Upcoming,
                a,
                b,
            );
            m.series_name = series.into();
            m
        };
        let matches = vec![
            // The match being viewed.
            mk(
                1,
                "2026",
                Sport::Lol,
                0,
                team("BLG", "Bilibili Gaming", "BLG"),
                team("T1", "T1", "T1"),
            ),
            // Same event, +3h → its teams are folded in.
            mk(
                2,
                "2026",
                Sport::Lol,
                3,
                team("G2", "G2 Esports", "G2"),
                team("TES", "Top Esports", "TES"),
            ),
            // Same event but 20h away → out of the day window.
            mk(
                3,
                "2026",
                Sport::Lol,
                20,
                team("HLE", "Hanwha Life", "HLE"),
                team("GEN", "Gen.G", "GEN"),
            ),
            // Different edition (series) → excluded.
            mk(
                4,
                "2025",
                Sport::Lol,
                1,
                team("FNC", "Fnatic", "FNC"),
                team("MAD", "Mad Lions", "MAD"),
            ),
            // Different sport → excluded.
            mk(
                5,
                "2026",
                Sport::Cs2,
                1,
                team("NAVI", "Natus Vincere", "NAVI"),
                team("FAZE", "FaZe", "FAZE"),
            ),
        ];
        let aliases: std::collections::HashMap<String, Vec<String>> = [(
            "Mid-Season Invitational".to_string(),
            vec!["MSI".to_string()],
        )]
        .into_iter()
        .collect();
        let kw = event_day_keywords(
            Sport::Lol,
            "Mid-Season Invitational",
            "2026",
            base,
            &matches,
            &aliases,
            SignedDuration::from_hours(12),
        );
        // League keywords, plus the current + within-window teams (names + acronyms).
        for t in [
            "msi",
            "mid-season invitational",
            "bilibili gaming",
            "blg",
            "t1",
            "g2 esports",
            "g2",
            "top esports",
            "tes",
        ] {
            assert!(kw.iter().any(|i| i == t), "missing keyword {t}");
        }
        // Out-of-window, other edition, and other sport are all excluded.
        for t in [
            "hanwha life",
            "gen.g",
            "fnatic",
            "mad lions",
            "natus vincere",
            "faze",
        ] {
            assert!(!kw.iter().any(|i| i == t), "should not include {t}");
        }
    }

    #[test]
    fn attribute_costreams_filters_dedups_and_marks_costream() {
        use crate::twitch_discover::DiscoveredStream;
        let ds = |login: &str, v: u64, title: &str, tags: &[&str]| DiscoveredStream {
            login: login.to_string(),
            viewers: v,
            title: title.to_string(),
            language: "en".to_string(),
            tags: tags.iter().map(ToString::to_string).collect(),
        };
        let scan = vec![
            ds("caedrel", 40000, "MSI Watchparty Day 3", &[]), // title hit
            ds("tagonly", 5000, "just chatting", &["MSI"]),    // tag hit
            ds("tiny", 100, "MSI co-stream", &[]),             // below floor
            ds("unrelated", 40000, "ranked grind", &[]),       // no keyword
            ds("official", 40000, "MSI main", &[]),            // already present
        ];
        let keywords = vec!["msi".to_string()];
        let mut present = std::collections::HashSet::new();
        present.insert("official".to_string());
        let out = attribute_costreams(&scan, &keywords, &present, 300, 6);
        let logins: Vec<String> = out.iter().filter_map(|s| login_of(&s.url)).collect();
        assert!(logins.iter().any(|i| i == "caedrel"));
        assert!(logins.iter().any(|i| i == "tagonly"));
        assert!(!logins.iter().any(|i| i == "tiny")); // viewer floor
        assert!(!logins.iter().any(|i| i == "unrelated")); // no keyword
        assert!(!logins.iter().any(|i| i == "official")); // dedup
        assert!(
            out.iter()
                .all(|s| s.group == "costream" && s.live && !s.official)
        );
        let caedrel = out
            .iter()
            .find(|s| login_of(&s.url).as_deref() == Some("caedrel"))
            .unwrap();
        assert_eq!(caedrel.viewers, Some(40000));
        assert_eq!(caedrel.language, "en"); // discovered stream language carried onto the co-stream
    }

    #[test]
    fn attribute_costreams_token_boundary_and_cap_ordering() {
        use crate::twitch_discover::DiscoveredStream;
        let ds = |login: &str, v: u64, title: &str| DiscoveredStream {
            login: login.to_string(),
            viewers: v,
            title: title.to_string(),
            language: "en".to_string(),
            tags: vec![],
        };
        let scan = vec![
            ds("nope", 90000, "rare card collector stream"), // "lec" only inside "collector"
            ds("a", 100_000, "LEC Summer finals"),
            ds("b", 200_000, "LEC watch party"),
            ds("c", 50000, "LEC co-stream"),
        ];
        let out = attribute_costreams(
            &scan,
            &["lec".to_string()],
            &std::collections::HashSet::new(),
            300,
            2,
        );
        let logins: Vec<String> = out.iter().filter_map(|s| login_of(&s.url)).collect();
        assert!(!logins.iter().any(|l| l == "nope")); // token boundary, not substring
        assert_eq!(logins, vec!["b".to_string(), "a".to_string()]); // top-2 by viewers desc
    }

    #[test]
    fn dedupe_youtube_collapses_same_channel_and_keeps_permalink() {
        let streams = vec![
            // Same broadcast, two URL forms (per-video + channel permalink).
            StreamView {
                url: "https://www.youtube.com/watch?v=vid1".into(),
                language: "en".into(),
                group: "costream".into(),
                ..Default::default()
            },
            StreamView {
                url: "https://www.youtube.com/lolesports/live".into(),
                group: "costream".into(),
                ..Default::default()
            },
            // A different channel (Spanish feed) — must survive.
            StreamView {
                url: "https://www.youtube.com/@latam/live".into(),
                language: "es".into(),
                group: "costream".into(),
                ..Default::default()
            },
            // Non-YouTube — untouched.
            StreamView {
                url: "https://www.twitch.tv/riotgames".into(),
                official: true,
                group: "official".into(),
                ..Default::default()
            },
        ];
        let channel_of: HashMap<String, String> = [
            ("https://www.youtube.com/watch?v=vid1", "UCmain"),
            ("https://www.youtube.com/lolesports/live", "UCmain"),
            ("https://www.youtube.com/@latam/live", "UClatam"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let out = dedupe_youtube_streams(streams, &channel_of);
        let urls: Vec<&str> = out.iter().map(|s| s.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://www.youtube.com/lolesports/live", // permalink kept over /watch
                "https://www.youtube.com/@latam/live",     // distinct channel survives
                "https://www.twitch.tv/riotgames",         // non-youtube untouched
            ]
        );
        assert_eq!(out[0].language, "en"); // carried from the /watch duplicate
    }

    #[test]
    fn mark_and_append_youtube_marks_base_and_appends_live_seeds() {
        use crate::youtube::LiveInfo;
        let streams = vec![StreamView {
            url: "https://www.youtube.com/lolesports/live".into(),
            group: "costream".into(),
            ..Default::default()
        }];
        let channel_of: HashMap<String, String> =
            [("https://www.youtube.com/lolesports/live", "UCmain")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        let yt_live: HashMap<String, LiveInfo> = [
            (
                "UCmain".to_string(),
                LiveInfo {
                    viewers: Some(12000),
                },
            ),
            (
                "UCcaedrel".to_string(),
                LiveInfo {
                    viewers: Some(3700),
                },
            ),
            // UCoffline absent → its seed isn't appended.
        ]
        .into_iter()
        .collect();
        let seeds = vec![
            // Same channel as the base stream → must NOT be double-added.
            (
                "UCmain".to_string(),
                "https://www.youtube.com/@lolesports".to_string(),
            ),
            (
                "UCcaedrel".to_string(),
                "https://www.youtube.com/@caedrel".to_string(),
            ),
            (
                "UCoffline".to_string(),
                "https://www.youtube.com/@offline".to_string(),
            ),
        ];
        let out = mark_and_append_youtube(streams, &channel_of, &yt_live, &seeds);
        assert!(out[0].live && out[0].viewers == Some(12000)); // base marked live
        let urls: Vec<&str> = out.iter().map(|s| s.url.as_str()).collect();
        assert!(urls.contains(&"https://www.youtube.com/@caedrel")); // live seed appended
        assert!(!urls.iter().any(|u| u.contains("@offline"))); // offline seed skipped
        assert_eq!(out.len(), 2); // base + caedrel only (lolesports not double-added)
    }

    #[test]
    fn costreamer_seeds_merges_game_and_league_deduped() {
        let mut cs: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        cs.insert(
            "lol".to_string(),
            vec!["caedrel".to_string(), "sneaky".to_string()],
        );
        cs.insert(
            "LCK".to_string(),
            vec!["Sneaky".to_string(), "cvmax".to_string()],
        );
        // Game seeds ("lol") lead; league extras ("LCK") follow; "sneaky" (in both,
        // case-insensitively) is deduped so it's queried once.
        assert_eq!(
            costreamer_seeds(&cs, "LCK", Sport::Lol),
            vec![
                "caedrel".to_string(),
                "sneaky".to_string(),
                "cvmax".to_string()
            ]
        );
        // A LoL league with no league-specific entry still gets the game-wide list.
        assert_eq!(
            costreamer_seeds(&cs, "LEC", Sport::Lol),
            vec!["caedrel".to_string(), "sneaky".to_string()]
        );
        // A game/league with no entry → empty.
        let seeds = costreamer_seeds(&cs, "IEM", Sport::Cs2);
        assert!(seeds.is_empty(), "{seeds:?}");
    }

    #[test]
    fn broadcast_to_stream_converts_official_and_drops_linkless() {
        use crate::types::{TftBroadcast, TftBroadcastKind};
        let b = TftBroadcast {
            label: "Official English Broadcast".into(),
            language: "en".into(),
            kind: TftBroadcastKind::Regional,
            links: vec![
                (
                    "twitch".into(),
                    "https://www.twitch.tv/teamfighttactics".into(),
                ),
                ("youtube".into(), "https://www.youtube.com/@playtft".into()),
            ],
        };
        let s = broadcast_to_stream(&b).expect("a linked broadcast converts");
        assert_eq!(
            s.url, "https://www.twitch.tv/teamfighttactics",
            "prefers twitch"
        );
        assert_eq!(s.name, "Official English Broadcast");
        assert_eq!(s.language, "en");
        assert!(s.official);
        assert!(s.curated);
        assert_eq!(s.group, "official");
        // A broadcast with no twitch/youtube link has nothing to link or enrich.
        let linkless = TftBroadcast {
            label: "Some TV".into(),
            language: String::new(),
            kind: TftBroadcastKind::Regional,
            links: vec![("douyu".into(), "https://douyu.com/x".into())],
        };
        assert!(broadcast_to_stream(&linkless).is_none());
    }

    #[test]
    fn retain_configured_tiers_applies_tiers_and_overrides() {
        fn m(id: i64, sport: Sport, tier: &str, slug: &str) -> NormalizedMatch {
            let team = |l: &str| NormalizedTeam {
                label: l.into(),
                name: l.into(),
                abbrev: String::new(),
                score: None,
            };
            let mut m = NormalizedMatch::team_sport(
                id,
                sport,
                "L",
                "2026-07-01T00:00:00Z".parse::<Timestamp>().unwrap(),
                MatchStatus::Upcoming,
                team("A"),
                team("B"),
            );
            m.tier = tier.to_string();
            m.league_slug = Some(slug.to_string());
            m
        }

        // lol narrowed to S-only, with a config allow + a config deny on cs2.
        let mut cfg = Config::from_vars(|_| None);
        cfg.tiers.insert("lol".to_string(), vec!["s".to_string()]);
        cfg.tier_allow.insert(
            "lol".to_string(),
            vec!["league-of-legends-special".to_string()],
        );
        cfg.tier_deny
            .insert("cs2".to_string(), vec!["boring".to_string()]);

        let mut matches = vec![
            m(1, Sport::Lol, "S", "league-of-legends-lck"), // kept (S ∈ [s])
            m(2, Sport::Lol, "A", "league-of-legends-lck"), // dropped (A ∉ [s])
            m(3, Sport::Lol, "B", "league-of-legends-special"), // kept (config allow)
            m(4, Sport::Cs2, "A", "cs-go-boring-league"),   // dropped (config deny)
            m(5, Sport::Cs2, "S", "cs-go-iem-katowice"),    // kept (S ∈ [s,a])
            m(6, Sport::Mlb, "S", ""),                      // kept (non-PandaScore)
        ];
        retain_configured_tiers(&mut matches, &cfg);

        let ids: Vec<i64> = matches.iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![1, 3, 5, 6]);
    }
}
