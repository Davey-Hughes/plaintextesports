use super::{SNAPSHOT, effective_status, resolve_tz, short_day_label, time_label};
use crate::feed::{NormalizedMatch, NormalizedTeam, utc_date};
use crate::types::{
    MatchStatus, SearchGroup, SearchHit, SearchResults, Sport, full_event_name, versus_sep,
};
use jiff::Timestamp;
use jiff::civil::Time;
use jiff::tz::TimeZone;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::PoisonError;

const UPCOMING_LIMIT: usize = 5;
const TEAM_LIMIT: usize = 5;
const EVENT_LIMIT: usize = 3;
const RECENT_LIMIT: usize = 3;

/// Search the schedule snapshot without fetching upstream or building full match views.
#[must_use]
pub fn search_view(query: &str, tz: &str, hour24: bool) -> SearchResults {
    let tz = resolve_tz(tz, &crate::config::config().tz);
    let snap = SNAPSHOT.read().unwrap_or_else(PoisonError::into_inner);
    search_matches(&snap.matches, query, &tz, hour24, Timestamp::now())
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Typo,
    Substring,
    Prefix,
    MatchupAlias,
    Exact,
}

struct Matcher<'a> {
    query: &'a str,
    fuzzy: bool,
    // The same team aliases, leagues, and session labels occur across many rows.
    scores: HashMap<&'a str, Option<Rank>>,
}

impl<'a> Matcher<'a> {
    fn score(&mut self, text: &'a str) -> Option<Rank> {
        *self
            .scores
            .entry(text)
            .or_insert_with(|| rank_text(text, self.query, self.fuzzy))
    }

    fn team(&mut self, team: &'a NormalizedTeam) -> Option<Rank> {
        let mut best = None;
        for alias in [&team.name, &team.abbrev, &team.label] {
            best = best.max(self.score(alias));
            if best == Some(Rank::Exact) {
                break;
            }
        }
        best
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

fn rank_text(text: &str, query: &str, fuzzy: bool) -> Option<Rank> {
    if text.is_empty() {
        return None;
    }
    let text = text.to_lowercase();
    if text == query || super::contains_token(&text, query) {
        Some(Rank::Exact)
    } else if text.starts_with(query) || words(&text).any(|word| word.starts_with(query)) {
        Some(Rank::Prefix)
    } else if text.contains(query) {
        Some(Rank::Substring)
    } else if fuzzy
        && words(&text).any(|word| word.chars().take(4).count() == 4 && one_edit(word, query))
    {
        Some(Rank::Typo)
    } else {
        None
    }
}

fn one_edit(word: &str, query: &str) -> bool {
    let mut word = word.chars();
    let mut query = query.chars();
    loop {
        match (word.next(), query.next()) {
            (Some(a), Some(b)) if a == b => {}
            (Some(a), Some(b)) => {
                // At the first difference, try replacing, inserting, deleting,
                // or swapping two neighbors. Each edit leaves an identical suffix.
                return word.clone().eq(query.clone())
                    || word.clone().eq(std::iter::once(b).chain(query.clone()))
                    || query.clone().eq(std::iter::once(a).chain(word.clone()))
                    || (word.next() == Some(b) && query.next() == Some(a) && word.eq(query));
            }
            (Some(_), None) => return word.next().is_none(),
            (None, Some(_)) => return query.next().is_none(),
            (None, None) => return false,
        }
    }
}

#[derive(Default)]
struct Games<'a> {
    upcoming: Vec<(Rank, &'a NormalizedMatch)>,
    recent: Vec<(Rank, &'a NormalizedMatch)>,
}

impl<'a> Games<'a> {
    fn add(&mut self, m: &'a NormalizedMatch, rank: Rank, now: Timestamp) {
        match effective_status(m, now) {
            MatchStatus::Live | MatchStatus::Upcoming => {
                keep_best(
                    &mut self.upcoming,
                    (rank, m),
                    UPCOMING_LIMIT,
                    |(rank, m)| (Reverse(*rank), m.begin_at, m.sport.slug(), m.id),
                );
            }
            MatchStatus::Finished => {
                keep_best(&mut self.recent, (rank, m), RECENT_LIMIT, |(rank, m)| {
                    (Reverse(*rank), Reverse(m.begin_at), m.sport.slug(), m.id)
                });
            }
            MatchStatus::Canceled => {}
        }
    }

    fn into_group(self, tz: &TimeZone, hour24: bool) -> SearchGroup {
        let hits = |rows: Vec<(_, &NormalizedMatch)>| {
            rows.into_iter()
                .map(|(_, m)| match_hit(m, tz, hour24))
                .collect()
        };
        SearchGroup {
            upcoming: hits(self.upcoming),
            recent: hits(self.recent),
            ..SearchGroup::default()
        }
    }
}

fn keep_best<T, K: Ord>(rows: &mut Vec<T>, candidate: T, limit: usize, key: impl Fn(&T) -> K) {
    let index = rows
        .binary_search_by_key(&key(&candidate), key)
        .unwrap_or_else(|index| index);
    if index < limit {
        if rows.len() == limit {
            rows.pop();
        }
        rows.insert(index, candidate);
    }
}

fn search_matches(
    matches: &[NormalizedMatch],
    query: &str,
    tz: &TimeZone,
    hour24: bool,
    now: Timestamp,
) -> SearchResults {
    let query = query.trim();
    let len = query.chars().take(65).count();
    if !(2..=64).contains(&len) {
        return SearchResults::default();
    }
    let fuzzy = len >= 4 && query.chars().all(char::is_alphanumeric);
    let query = query.to_lowercase();
    let mut matcher = Matcher {
        query: &query,
        fuzzy,
        scores: HashMap::new(),
    };
    let matchups: Vec<_> = query
        .match_indices(' ')
        .filter_map(|(index, _)| {
            let (first, rest) = query.split_at(index);
            if let Some(second) = rest.strip_prefix(" vs ") {
                Some((first, second, false))
            } else {
                rest.strip_prefix(" at ")
                    .map(|second| (first, second, true))
            }
        })
        .collect();

    let mut sports = Games::default();
    let mut esports = Games::default();
    let mut teams = HashMap::new();
    let mut events = HashMap::new();
    for m in matches.iter().filter(|m| m.status != MatchStatus::Canceled) {
        let event = events
            .entry((m.sport, m.league.as_str(), m.series_name.as_str()))
            .or_insert_with(|| {
                let league_rank = matcher.score(&m.league);
                if m.series_name.is_empty() {
                    return league_rank
                        .map(|rank| (rank, full_event_name(&m.league, &m.series_name)));
                }
                let name = full_event_name(&m.league, &m.series_name);
                let rank = league_rank.max(matcher.score(&m.series_name));
                // The component scores already cover typos within each word.
                let rank = rank.max(rank_text(&name, &query, false));
                rank.map(|rank| (rank, name))
            });
        let mut rank = event.as_ref().map(|(rank, _)| *rank);
        if m.sport.single_entity() {
            rank = rank.max(matcher.score(&m.team_a.label));
        } else {
            for &(first, second, home_only) in &matchups {
                // Generic "vs" also matches games displayed as away at home.
                if !home_only || versus_sep(m.sport) == "at" {
                    rank = rank
                        .max(matchup_side(&m.team_a, first).min(matchup_side(&m.team_b, second)));
                }
            }
            for team in [&m.team_a, &m.team_b] {
                let name = team.name.trim();
                if !name.is_empty()
                    && !name.eq_ignore_ascii_case("TBD")
                    && let Some(team_rank) = matcher.team(team)
                {
                    let best = teams
                        .entry((m.sport, team.name.as_str()))
                        .or_insert(team_rank);
                    *best = (*best).max(team_rank);
                    rank = rank.max(Some(team_rank));
                }
            }
        }
        if let Some(rank) = rank {
            let group = if m.sport.traditional() {
                &mut sports
            } else {
                &mut esports
            };
            group.add(m, rank, now);
        }
    }

    let mut results = SearchResults {
        sports: sports.into_group(tz, hour24),
        esports: esports.into_group(tz, hour24),
    };
    fill_links(
        &mut results,
        teams
            .into_iter()
            .map(|((sport, name), rank)| (rank, sport, name)),
        TEAM_LIMIT,
        |group| &mut group.teams,
    );
    fill_links(
        &mut results,
        events.iter().filter_map(|(&(sport, _, _), event)| {
            event
                .as_ref()
                .map(|(rank, name)| (*rank, sport, name.as_str()))
        }),
        EVENT_LIMIT,
        |group| &mut group.events,
    );
    results
}

fn fill_links<'a>(
    results: &mut SearchResults,
    links: impl Iterator<Item = (Rank, Sport, &'a str)>,
    limit: usize,
    section: impl Fn(&mut SearchGroup) -> &mut Vec<SearchHit>,
) {
    let mut sports = Vec::<(Rank, Sport, &str)>::new();
    let mut esports = Vec::new();
    for link @ (rank, sport, name) in links {
        let rows = if sport.traditional() {
            &mut sports
        } else {
            &mut esports
        };
        // Distinct league/series pairs can form the same canonical event route.
        if let Some(index) = rows
            .iter()
            .position(|&(_, sp, key)| (sp, key) == (sport, name))
        {
            if rows[index].0 >= rank {
                continue;
            }
            rows.remove(index);
        }
        keep_best(rows, link, limit, |&(rank, sport, name)| {
            (Reverse(rank), name, sport.slug())
        });
    }
    for (group, rows) in [
        (&mut results.sports, sports),
        (&mut results.esports, esports),
    ] {
        *section(group) = rows
            .into_iter()
            .map(|(_, sport, name)| SearchHit {
                sport,
                id: None,
                name: name.to_string(),
                detail: sport.label().to_string(),
            })
            .collect();
    }
}

fn matchup_side(team: &NormalizedTeam, query: &str) -> Option<Rank> {
    let matches = |alias: &str| {
        !alias.is_empty()
            && (alias.eq_ignore_ascii_case(query)
                || (!alias.is_ascii() && alias.to_lowercase() == query))
    };
    if matches(display_team(team)) {
        Some(Rank::Exact)
    } else if matches(&team.label) || matches(&team.abbrev) {
        Some(Rank::MatchupAlias)
    } else {
        None
    }
}

fn display_team(team: &NormalizedTeam) -> &str {
    if team.name.is_empty() {
        &team.label
    } else {
        &team.name
    }
}

fn match_hit(m: &NormalizedMatch, tz: &TimeZone, hour24: bool) -> SearchHit {
    let local = tz.to_datetime(m.begin_at);
    // An F1 row without a published session time still uses a legacy UTC
    // midnight anchor. An actual midnight start has a saved session cutoff.
    let date_only = m.date_only
        || (m.sport == Sport::Motorsport
            && m.league == "F1"
            && m.motor_live_until.is_none()
            && TimeZone::UTC.to_datetime(m.begin_at).time() == Time::midnight());
    let date = if date_only {
        utc_date(m.begin_at)
    } else {
        local.date()
    };
    let day = short_day_label(date);
    let detail = if date_only {
        format!("{} · {day}", m.league)
    } else {
        let clock = time_label(local.time(), hour24);
        format!("{} · {day} · {}", m.league, clock.trim_start())
    };
    let name = if m.sport.single_entity() {
        let label = &m.team_a.label;
        let series = &m.series_name;
        // A rally row can already be named for the event, with only the edition's
        // year missing from its label.
        let same_event = series.rsplit_once(' ').is_some_and(|(event, year)| {
            year.len() == 4
                && year.bytes().all(|b| b.is_ascii_digit())
                && label.eq_ignore_ascii_case(event)
        });
        if series.is_empty() || label.to_lowercase().contains(&series.to_lowercase()) {
            label.clone()
        } else if label.is_empty() || same_event {
            series.clone()
        } else {
            format!("{series} · {label}")
        }
    } else {
        format!(
            "{} {} {}",
            display_team(&m.team_a),
            versus_sep(m.sport),
            display_team(&m.team_b)
        )
    };
    SearchHit {
        sport: m.sport,
        id: Some(m.id),
        name,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::search_matches;
    use crate::feed::{NormalizedMatch, NormalizedTeam};
    use crate::types::{MatchStatus, SearchHit, SearchResults, Sport};
    use jiff::{Timestamp, tz::TimeZone};

    fn team(name: &str, abbrev: &str) -> NormalizedTeam {
        NormalizedTeam {
            name: name.into(),
            label: name.into(),
            abbrev: abbrev.into(),
            score: None,
        }
    }

    fn game(id: i64, start: &str, away: NormalizedTeam) -> NormalizedMatch {
        NormalizedMatch::team_sport(
            id,
            Sport::Nhl,
            "NHL",
            start.parse().unwrap(),
            MatchStatus::Upcoming,
            away,
            team("Anaheim Ducks", "ANA"),
        )
    }

    fn search(matches: &[NormalizedMatch], query: &str) -> SearchResults {
        search_matches(
            matches,
            query,
            &TimeZone::UTC,
            true,
            "2026-06-24T00:00:00Z".parse().unwrap(),
        )
    }

    fn ids(hits: &[SearchHit]) -> Vec<i64> {
        hits.iter().map(|hit| hit.id.unwrap()).collect()
    }

    #[test]
    fn demo_sports_are_searchable_alongside_esports() {
        let now = "2026-06-24T18:00:00Z".parse().unwrap();
        let matches = super::super::demo_matches(now);
        let search = |query| search_matches(&matches, query, &TimeZone::UTC, true, now);
        let spirit = search("Spirit");
        assert!(
            spirit
                .sports
                .upcoming
                .iter()
                .any(|hit| hit.name == "Washington Spirit vs Seattle Reign FC")
        );
        assert!(
            spirit
                .esports
                .upcoming
                .iter()
                .any(|hit| hit.sport == Sport::Cs2 && hit.name.contains("SPIRIT"))
        );
        assert!(
            search("WSH")
                .sports
                .teams
                .iter()
                .any(|hit| hit.name == "Washington Spirit")
        );

        let seattle = search("SEA").sports;
        assert!(seattle.teams.iter().any(|hit| hit.name == "Seattle Kraken"));
        assert!(
            seattle
                .recent
                .iter()
                .any(|hit| hit.sport == Sport::Nhl && hit.name.contains("Seattle Kraken"))
        );
    }

    #[test]
    fn seattle_ranking() {
        let kraken = team("Seattle Kraken", "SEA");
        let mut esports = game(4, "2026-06-24T09:00:00Z", team("G2 Esports", ""));
        esports.sport = Sport::Cs2;
        esports.league = "IEM".into();
        esports.team_a.label = "G2".into();
        esports.team_b = team("G3", "");
        let matches = [
            game(1, "2026-06-26T00:00:00Z", kraken.clone()),
            game(2, "2026-06-25T00:00:00Z", kraken),
            game(3, "2026-06-24T09:00:00Z", team("Seatle Wolves", "")),
            esports,
        ];

        let hits = search(&matches, " Seattle ").sports;
        assert_eq!(ids(&hits.upcoming), [2, 1, 3]);
        for query in ["Seatle", "Seattle", "SEA", "Seatlte"] {
            assert!(
                search(&matches, query)
                    .sports
                    .teams
                    .iter()
                    .any(|hit| hit.name == "Seattle Kraken"),
                "{query}"
            );
        }
        let hits = search(&matches, "G2").esports;
        assert_eq!(ids(&hits.upcoming), [4]);
        assert_eq!(hits.teams.len(), 1);
        assert_eq!(hits.teams[0].name, "G2 Esports");
    }

    #[test]
    fn search_uses_away_at_home_only_for_home_team_sports() {
        for sport in [
            Sport::Mlb,
            Sport::Nhl,
            Sport::Nba,
            Sport::Nfl,
            Sport::Soccer,
            Sport::Cs2,
        ] {
            let mut m = game(1, "2026-06-24T09:00:00Z", team("Away", ""));
            m.sport = sport;
            m.team_b = team("Home", "");
            let rows = [m];
            let results = search(&rows, "Away vs Home");
            let hits = if sport.traditional() {
                results.sports
            } else {
                results.esports
            };
            let name = &hits.upcoming[0].name;
            if matches!(sport, Sport::Soccer | Sport::Cs2) {
                assert_eq!(name, "Away vs Home");
            } else {
                assert_eq!(name, "Away at Home");
                assert_eq!(ids(&search(&rows, "Away AT Home").sports.upcoming), [1]);
            }
        }
    }

    #[test]
    fn search_ranks_full_displayed_matchup_as_exact() {
        let mut earlier = game(1, "2026-06-24T09:00:00Z", team("Seattle Thunderbirds", ""));
        earlier.league = "Seattle Kraken at Anaheim Ducksworth".into();
        let kraken = game(2, "2026-06-25T00:00:00Z", team("Seattle Kraken", "SEA"));
        let matches = [earlier, kraken];

        let hits = search(&matches, " sEaTtLe Kraken AT ANAHEIM DUCKS ").sports;
        assert_eq!(ids(&hits.upcoming), [2, 1]);
        assert_eq!(hits.upcoming[0].name, "Seattle Kraken at Anaheim Ducks");
    }

    #[test]
    fn search_matches_both_sides_by_exact_alias_in_schedule_order() {
        let mut matchup = game(1, "2026-06-25T00:00:00Z", team("Vancouver Canucks", "VAN"));
        matchup.team_a.label = "Canucks".into();
        matchup.team_b = team("Seattle Kraken", "SEA");
        matchup.team_b.label = "Kraken".into();
        let matches = [matchup];

        for query in [
            "Canucks at Kraken",
            "vAn at Seattle Kraken",
            "Vancouver Canucks vs SEA",
            "VAN AT SEA",
        ] {
            assert_eq!(
                ids(&search(&matches, query).sports.upcoming),
                [1],
                "{query}"
            );
        }
        for query in [
            "Kraken at Canucks",
            "Canuck at Kraken",
            "Canucks at Seattle",
        ] {
            assert!(
                search(&matches, query).sports.upcoming.is_empty(),
                "{query}"
            );
        }
    }

    #[test]
    fn search_ranks_official_matchup_before_earlier_alias_matchup() {
        let mut earlier = game(1, "2026-06-24T09:00:00Z", team("Seattle Kraken", "SEA"));
        earlier.team_a.label = "Kraken".into();
        let official = game(2, "2026-06-25T00:00:00Z", team("Kraken", ""));

        let hits = search(&[earlier, official], "Kraken at Anaheim Ducks").sports;
        assert_eq!(ids(&hits.upcoming), [2, 1]);
    }

    #[test]
    fn search_matches_label_fallback_in_displayed_matchup() {
        let mut opponent = team("", "");
        opponent.label = "Montréal Expos".into();
        let match_row = game(1, "2026-06-25T00:00:00Z", opponent);

        let hits = search(&[match_row], "MONTRÉAL EXPOS vs Anaheim Ducks").sports;
        assert_eq!(ids(&hits.upcoming), [1]);
        assert_eq!(hits.upcoming[0].name, "Montréal Expos at Anaheim Ducks");
        assert_eq!(hits.teams, [] as [SearchHit; 0]);
    }

    #[test]
    fn search_groups() {
        let kraken = team("Seattle Kraken", "SEA");
        let mut played = game(2, "2026-06-23T23:00:00Z", kraken.clone());
        played.status = MatchStatus::Finished;
        played.team_a.score = Some(11);
        played.team_b.score = Some(6);
        played.live_detail = "Kraken win".into();
        let mut canceled = game(3, "2026-06-24T20:00:00Z", team("Seattle Canceled", ""));
        canceled.status = MatchStatus::Canceled;
        canceled.league = "Seattle Canceled".into();
        let mut esports = game(4, "2026-06-24T20:00:00Z", kraken.clone());
        esports.sport = Sport::Cs2;
        esports.league = "IEM".into();
        esports.team_b = team("TBD", "");
        let mut rally = game(5, "2026-06-24T12:00:00Z", team("Round", ""));
        rally.sport = Sport::Motorsport;
        rally.league = "WRC".into();
        rally.series_name = "Seattle Rally".into();
        rally.team_b = team("", "");
        rally.date_only = true;
        let matches = [
            game(1, "2026-06-25T00:00:00Z", kraken),
            played,
            canceled,
            esports,
            rally,
        ];

        let hits = search(&matches, "Seattle");
        assert_eq!(hits.sports.teams.len(), 1);
        assert_eq!(hits.sports.teams[0].name, "Seattle Kraken");
        assert_eq!(hits.esports.teams.len(), 1);
        assert_eq!(hits.esports.teams[0].name, "Seattle Kraken");
        assert_eq!(ids(&hits.sports.upcoming), [5, 1]);
        assert_eq!(hits.sports.upcoming[0].name, "Seattle Rally · Round");
        assert_eq!(hits.sports.upcoming[0].detail, "WRC · Wed, Jun 24");
        assert_eq!(hits.sports.events.len(), 1);
        assert_eq!(hits.sports.events[0].name, "WRC Seattle Rally");
        assert_eq!(ids(&hits.sports.recent), [2]);
        assert_eq!(
            hits.sports.recent[0].name,
            "Seattle Kraken at Anaheim Ducks"
        );
        assert_eq!(hits.sports.recent[0].detail, "NHL · Tue, Jun 23 · 23:00");
        assert_eq!(search(&matches, "Round").sports.teams, []);
        assert_eq!(search(&matches, "TBD").esports.teams, []);
    }

    #[test]
    fn search_caps_ranked_sections_per_mode() {
        let mut matches = Vec::new();
        for (sport, offset) in [(Sport::Nhl, 0), (Sport::Cs2, 100)] {
            for day in 1..=7 {
                for (month, id) in [("07", offset + day), ("06", offset + 10 + day)] {
                    let mut m = game(
                        id,
                        &format!("2026-{month}-{day:02}T00:00:00Z"),
                        team(&format!("Seattle Team {day}"), ""),
                    );
                    m.sport = sport;
                    m.series_name = format!("Seattle Event {day}");
                    if month == "06" {
                        m.status = MatchStatus::Finished;
                    }
                    matches.push(m);
                }
            }
        }
        let hits = search(&matches, "Seattle");
        for (group, offset) in [(hits.sports, 0), (hits.esports, 100)] {
            assert_eq!(ids(&group.upcoming), [1, 2, 3, 4, 5].map(|id| id + offset));
            assert_eq!(group.teams.len(), 5);
            assert_eq!(group.events.len(), 3);
            assert_eq!(ids(&group.recent), [17, 16, 15].map(|id| id + offset));
        }
    }

    #[test]
    fn search_distinguishes_ranks_and_query_bounds() {
        let matches = [
            game(1, "2026-06-24T01:00:00Z", team("Sewttle", "")),
            game(2, "2026-06-24T02:00:00Z", team("Westseattle", "")),
            game(3, "2026-06-24T03:00:00Z", team("Seattleites", "")),
            game(4, "2026-06-24T04:00:00Z", team("go Seattle", "")),
        ];
        assert_eq!(
            ids(&search(&matches, "Seattle").sports.upcoming),
            [4, 3, 2, 1]
        );
        for query in [" ", "S", &format!("Seattle{}", "x".repeat(58))] {
            assert_eq!(search(&matches, query), SearchResults::default());
        }
        assert_eq!(ids(&search(&matches, "SEA").sports.upcoming), [3, 4, 2]);
        let arabic = "ض".repeat(64);
        let name = game(5, "2026-06-24T05:00:00Z", team(&arabic, ""));
        assert_eq!(ids(&search(&[name], &arabic).sports.upcoming), [5]);
    }

    #[test]
    fn search_formats_local_starts_and_keeps_untimed_calendar_dates() {
        let mut race = game(2, "2026-06-24T12:00:00Z", team("Seattle Rally", ""));
        race.sport = Sport::Motorsport;
        race.league = "WRC".into();
        race.date_only = true;
        let matches = [
            game(1, "2026-06-25T01:30:00Z", team("Seattle Kraken", "SEA")),
            race,
        ];
        let now: Timestamp = "2026-06-24T00:00:00Z".parse().unwrap();
        let la = crate::feed::zone("America/Los_Angeles").unwrap();
        let hits = search_matches(&matches, "Seattle", &la, false, now);
        assert_eq!(
            hits.sports.upcoming[1].detail,
            "NHL · Wed, Jun 24 · 6:30 PM"
        );
        let kiritimati = crate::feed::zone("Pacific/Kiritimati").unwrap();
        let hits = search_matches(&matches, "Seattle", &kiritimati, true, now);
        assert_eq!(hits.sports.upcoming[0].detail, "WRC · Wed, Jun 24");
    }

    #[test]
    fn search_distinguishes_f1_midnight_anchors_from_real_starts() {
        let mut untimed = game(1, "2026-06-25T00:00:00Z", team("Practice 1", ""));
        untimed.sport = Sport::Motorsport;
        untimed.league = "F1".into();
        untimed.series_name = "Austrian Grand Prix".into();
        let mut timed = untimed.clone();
        timed.id = 2;
        timed.motor_live_until = Some("2026-06-25T01:00:00Z".parse().unwrap());

        let la = crate::feed::zone("America/Los_Angeles").unwrap();
        let now = "2026-06-24T00:00:00Z".parse().unwrap();
        let hits = search_matches(&[untimed, timed], "Austrian", &la, true, now).sports;
        assert_eq!(ids(&hits.upcoming), [1, 2]);
        assert_eq!(hits.upcoming[0].detail, "F1 · Thu, Jun 25");
        assert_eq!(hits.upcoming[1].detail, "F1 · Wed, Jun 24 · 17:00");
    }

    #[test]
    fn search_labels_single_entity_sessions_with_their_event() {
        let mut austria = game(1, "2026-06-25T12:00:00Z", team("Practice 1", ""));
        austria.sport = Sport::Motorsport;
        austria.league = "F1".into();
        austria.series_name = "Austrian Grand Prix".into();
        let mut britain = austria.clone();
        britain.id = 2;
        britain.begin_at = "2026-07-03T12:00:00Z".parse().unwrap();
        britain.series_name = "British Grand Prix".into();
        let mut race = britain.clone();
        race.id = 3;
        race.team_a.label = "British Grand Prix".into();
        let mut no_series = austria.clone();
        no_series.id = 4;
        no_series.series_name.clear();

        let hits = search(&[austria, britain, race, no_series], "F1").sports;
        assert_eq!(
            hits.upcoming
                .iter()
                .map(|hit| (hit.id.unwrap(), hit.name.as_str()))
                .collect::<Vec<_>>(),
            [
                (1, "Austrian Grand Prix · Practice 1"),
                (4, "Practice 1"),
                (2, "British Grand Prix · Practice 1"),
                (3, "British Grand Prix"),
            ]
        );
        assert_eq!(hits.upcoming[0].detail, "F1 · Thu, Jun 25 · 12:00");
    }

    #[test]
    fn search_does_not_repeat_a_rally_name_when_the_edition_adds_a_year() {
        let mut rally = game(1, "2026-06-25T12:00:00Z", team("Rally Estonia", ""));
        rally.sport = Sport::Motorsport;
        rally.league = "WRC".into();
        rally.series_name = "Rally Estonia 2026".into();
        rally.date_only = true;

        let hits = search(&[rally], "Estonia").sports;
        assert_eq!(hits.upcoming[0].name, "Rally Estonia 2026");
        assert_eq!(hits.upcoming[0].detail, "WRC · Thu, Jun 25");
    }
}
