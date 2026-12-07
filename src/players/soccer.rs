//! ESPN's athlete bio and domestic league season stats.
use super::{EspnBio, EspnStats, espn_profile, get};
use crate::cache::HTTP;
use crate::feed::utc_date;
use crate::types::{PlayerProfile, PlayerProfileTable, Sport};
use futures::{Stream, StreamExt, stream};
use jiff::Timestamp;
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::time::{Instant, sleep_until, timeout_at};

const CORE: &str = "https://sports.core.api.espn.com/v2/sports/soccer";
const SEASON_LIMIT: usize = 6;
const FETCH_CONCURRENCY: usize = 3;
const DETAIL_TIMEOUT: Duration = Duration::from_secs(4);
const PROFILE_TIMEOUT: Duration = Duration::from_secs(8);

const GENERAL: &[(&str, &str)] = &[
    ("APP", "appearances"),
    ("STRT", "starts"),
    ("SUB", "subIns"),
    ("MIN", "minutes"),
    ("PASS", "totalPasses"),
    ("AC.PASS", "accuratePasses"),
    ("FC", "foulsCommitted"),
    ("FA", "foulsSuffered"),
    ("YC", "yellowCards"),
    ("RC", "redCards"),
];
const OUTFIELD: &[(&str, &str)] = &[
    ("G", "totalGoals"),
    ("A", "goalAssists"),
    ("SHOT", "totalShots"),
    ("SOG", "shotsOnTarget"),
    ("PKG", "penaltyKickGoals"),
    ("BCC", "bigChanceCreated"),
    ("OFF", "offsides"),
    ("TKA", "totalTackles"),
    ("TKL", "effectiveTackles"),
    ("INT", "interceptions"),
    ("CLR", "totalClearance"),
    ("REC", "recoveries"),
    ("SHBLK", "blockedShots"),
];
const KEEPING: &[(&str, &str)] = &[
    ("SV", "saves"),
    ("CS", "cleanSheet"),
    ("GA", "goalsConceded"),
    ("SHF", "shotsFaced"),
    ("PKS", "penaltyKicksSaved"),
    ("CC", "crossesCaught"),
];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Season {
    league: String,
    year: u16,
}

#[derive(Deserialize)]
struct SeasonIndex {
    items: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeasonInfo {
    display_name: String,
    short_display_name: Option<String>,
    #[serde(default)]
    types: Value,
}

struct DetailedSeason {
    season: Season,
    table: PlayerProfileTable,
    alternate_title: Option<String>,
}

fn domestic_league(league: &str) -> bool {
    matches!(
        league,
        "usa.nwsl" | "can.w.nsl" | "usa.w.usl.1" | "usa.usl.1" | "usa.usl.l1"
    ) || league.split_once('.').is_some_and(|(country, level)| {
        let level = level.strip_prefix("w.").unwrap_or(level);
        (2..=3).contains(&country.len())
            && country.bytes().all(|b| b.is_ascii_lowercase())
            && !level.is_empty()
            && level.bytes().all(|b| b.is_ascii_digit())
    })
}

fn indexed_seasons(index: &SeasonIndex, current_year: u16) -> Vec<Season> {
    let mut seen = HashSet::new();
    let mut seasons = index
        .items
        .iter()
        .filter_map(|item| {
            let url = Url::parse(item["$ref"].as_str()?).ok()?;
            if url.host_str() != Some("sports.core.api.espn.com") {
                return None;
            }
            let parts = url.path_segments()?.collect::<Vec<_>>();
            let ["v2", "sports", "soccer", "leagues", league, "seasons", year] = parts.as_slice()
            else {
                return None;
            };
            domestic_league(league).then_some(())?;
            Some(Season {
                league: (*league).into(),
                year: year.parse().ok()?,
            })
        })
        .filter(|season| season.year <= current_year)
        .filter(|season| seen.insert(season.clone()))
        .collect::<Vec<_>>();
    seasons.sort_by_key(|season| Reverse(season.year));
    seasons.truncate(SEASON_LIMIT);
    seasons
}

fn season_table(title: String, stats: &Value, goalkeeper: bool) -> Option<PlayerProfileTable> {
    let stats: HashMap<_, _> = stats["splits"]["categories"]
        .as_array()?
        .iter()
        .filter_map(|category| category["stats"].as_array())
        .flatten()
        .filter_map(|stat| Some((stat["name"].as_str()?, stat)))
        .collect();
    let number = |key| stats.get(key).and_then(|stat| stat["value"].as_f64());
    // The index can include a roster listing without any appearances.
    if !["appearances", "starts", "minutes"]
        .into_iter()
        .any(|key| number(key).is_some_and(|n| n > 0.0))
    {
        return None;
    }
    let (columns, values) = (if goalkeeper { KEEPING } else { OUTFIELD })
        .iter()
        .chain(GENERAL)
        .filter_map(|&(label, key)| {
            // Some ESPN seasons report zero shots faced despite recording saves.
            if key == "shotsFaced"
                && number(key)
                    .zip(number("saves"))
                    .is_some_and(|(faced, saves)| faced < saves)
            {
                return None;
            }
            let stat = stats.get(key)?;
            let value = match stat["displayValue"].as_str() {
                Some(value) if matches!(value.trim(), "" | "-" | "--" | "—") => return None,
                Some(value) => value.to_string(),
                None => number(key)?.to_string(),
            };
            Some((label.into(), value))
        })
        .unzip();
    Some(PlayerProfileTable {
        title,
        columns,
        rows: vec![values],
    })
}

fn summary_year(title: &str) -> Option<u16> {
    title.get(..4)?.parse().ok()
}

fn competition_title(title: &str) -> Option<(&str, String)> {
    let (period, name) = title.trim_end_matches(" Stats").split_once(' ')?;
    Some((period, name.to_lowercase()))
}

fn same_competition(summary: &str, detailed: &str, league_matches: bool) -> bool {
    let (Some((period, name)), Some((other_period, other_name))) =
        (competition_title(summary), competition_title(detailed))
    else {
        return false;
    };
    period == other_period
        && (name == other_name
            || (league_matches
                && other_name
                    .strip_suffix(&name)
                    .is_some_and(|prefix| prefix.ends_with(' '))))
}

fn fill_missing_stats(detailed: &mut PlayerProfileTable, summary: PlayerProfileTable) {
    let Some(row) = detailed.rows.first_mut() else {
        return;
    };
    let Some(values) = summary.rows.into_iter().next() else {
        return;
    };
    for (key, value) in summary.columns.into_iter().zip(values) {
        let includes_counts = key == "START (SUB)"
            && ["STRT", "SUB"]
                .iter()
                .all(|key| detailed.columns.iter().any(|column| column == key));
        if !includes_counts && !detailed.columns.contains(&key) {
            detailed.columns.push(key);
            row.push(value);
        }
    }
}

fn attach_details(
    profile: &mut PlayerProfile,
    mut detailed: Vec<DetailedSeason>,
    current_league: Option<&str>,
    current_year: u16,
) {
    let Some(latest_year) = detailed.first().map(|entry| entry.season.year) else {
        if let Some(summary) = profile.tables.first_mut() {
            let mut title = summary.title.as_str();
            if summary_year(title).is_some_and(|year| year > current_year)
                && let Some((_, competition)) = title.split_once(' ')
            {
                title = competition;
            }
            summary.title = format!("ESPN profile summary · {title}");
        }
        return;
    };
    if let Some(summary) = profile.tables.pop()
        && summary_year(&summary.title)
            .is_some_and(|year| (latest_year..=current_year).contains(&year))
        && let Some(index) = detailed.iter().position(|entry| {
            let league_matches = current_league == Some(entry.season.league.as_str());
            (current_league.is_none() || league_matches)
                && (same_competition(&summary.title, &entry.table.title, league_matches)
                    || entry.alternate_title.as_deref().is_some_and(|title| {
                        same_competition(&summary.title, title, league_matches)
                    }))
        })
    {
        fill_missing_stats(&mut detailed[index].table, summary);
        // In a transfer year, lead with the player's confirmed current league.
        if current_league.is_some() {
            detailed[..=index].rotate_right(1);
        }
    }
    profile
        .tables
        .extend(detailed.into_iter().map(|entry| entry.table));
}

fn league_phases(info: Option<&SeasonInfo>) -> Vec<(u16, String)> {
    let Some(info) = info else {
        return Vec::new();
    };
    let title = info
        .short_display_name
        .as_deref()
        .unwrap_or(&info.display_name);
    let Some(items) = info.types["items"].as_array() else {
        return Vec::new();
    };
    let now = Timestamp::now();
    let mut phases = items
        .iter()
        .filter_map(|phase| {
            if phase["hasStats"].as_bool() != Some(true)
                || phase["hasStandings"].as_bool() != Some(true)
                || phase["hasPlayoffs"].as_bool() != Some(false)
                || phase["startDate"]
                    .as_str()
                    .and_then(|date| date.parse::<Timestamp>().ok())
                    .is_some_and(|start| start > now)
            {
                return None;
            }
            let id = phase["id"].as_str()?.parse::<u16>().ok()?;
            let [abbreviation, name] = ["abbreviation", "name"].map(|key| {
                phase[key]
                    .as_str()
                    .map(str::trim)
                    .filter(|label| !label.is_empty())
            });
            // ESPN can label a phase as playoffs despite setting hasPlayoffs to false.
            if [abbreviation, name].into_iter().flatten().any(|label| {
                let label = label.to_ascii_lowercase();
                ["playoff", "play-off", "play off"]
                    .iter()
                    .any(|word| label.contains(word))
            }) {
                return None;
            }
            let season_only = |label: &str| {
                summary_year(label).is_some()
                    && label
                        .chars()
                        .all(|ch| ch.is_ascii_digit() || matches!(ch, '-' | '–' | '/'))
            };
            let mut label = abbreviation.or(name)?;
            if season_only(label) {
                label = name.filter(|name| !season_only(name)).unwrap_or(title);
            }
            let label = if label == title || summary_year(label).is_some() {
                label.to_string()
            } else {
                format!("{title} · {label}")
            };
            Some((id, label))
        })
        .collect::<Vec<_>>();
    phases.sort_by_key(|(id, _)| Reverse(*id));
    phases.truncate(2);
    phases
}

fn detail(id: i64, season: Season, goalkeeper: bool) -> impl Stream<Item = DetailedSeason> {
    stream::once(async move {
        let base = format!("{CORE}/leagues/{}/seasons/{}", season.league, season.year);
        let info: Option<SeasonInfo> = get(HTTP.get(&base).timeout(DETAIL_TIMEOUT))
            .await
            .ok()
            .flatten();
        (base, season, info)
    })
    .flat_map(move |(base, season, info)| {
        stream::iter(league_phases(info.as_ref())).filter_map(move |(phase, title)| {
            let request = HTTP
                .get(format!("{base}/types/{phase}/athletes/{id}/statistics"))
                .timeout(DETAIL_TIMEOUT);
            let alternate_title = info
                .as_ref()
                .filter(|info| info.short_display_name.as_deref() == Some(title.as_str()))
                .map(|info| info.display_name.clone());
            let season = season.clone();
            async move {
                let stats = get(request).await.ok().flatten()?;
                let table = season_table(title, &stats, goalkeeper)?;
                Some(DetailedSeason {
                    season,
                    table,
                    alternate_title,
                })
            }
        })
    })
}

async fn collect_details(
    phases: impl Stream<Item = (usize, DetailedSeason)>,
    deadline: Instant,
) -> Vec<DetailedSeason> {
    let mut completed: Vec<_> = phases.take_until(sleep_until(deadline)).collect().await;
    // Seasons load independently; each season's phases are already in order.
    completed.sort_by_key(|(index, _)| *index);
    completed.into_iter().map(|(_, entry)| entry).collect()
}

pub(super) async fn profile(id: i64) -> Result<Option<PlayerProfile>, reqwest::Error> {
    let deadline = Instant::now() + PROFILE_TIMEOUT;
    let bio = get::<EspnBio>(
        HTTP.get(format!(
            "https://site.api.espn.com/apis/common/v3/sports/soccer/fifa/athletes/{id}"
        ))
        .timeout(PROFILE_TIMEOUT),
    )
    .await;
    let bio = match bio {
        Err(err) if err.status() == Some(StatusCode::BAD_REQUEST) => None,
        result => result?,
    };
    let Some(bio) = bio else {
        return Ok(None);
    };
    let current_league = bio.athlete.team.as_ref().and_then(|team| {
        team.links.as_array()?.iter().find_map(|link| {
            let league = link["href"]
                .as_str()?
                .strip_prefix("https://www.espn.com/soccer/standings/_/league/")?;
            domestic_league(league).then(|| league.to_string())
        })
    });
    let mut profile = espn_profile(Sport::Soccer, bio, EspnStats::default());
    let index = HTTP
        .get(format!(
            "{CORE}/leagues/all/athletes/{id}/seasons?limit=100"
        ))
        .timeout(DETAIL_TIMEOUT);
    let current_year = u16::try_from(utc_date(Timestamp::now()).year()).unwrap_or_default();
    let detailed = if let Ok(Ok(Some(index))) = timeout_at(deadline, get(index)).await {
        let goalkeeper = profile.subtitle == "Goalkeeper";
        let phases = stream::iter(indexed_seasons(&index, current_year))
            .enumerate()
            .map(|(index, season)| {
                Box::pin(detail(id, season, goalkeeper).map(move |entry| (index, entry)))
            })
            .flatten_unordered(FETCH_CONCURRENCY);
        collect_details(phases, deadline).await
    } else {
        Vec::new()
    };
    attach_details(
        &mut profile,
        detailed,
        current_league.as_deref(),
        current_year,
    );
    Ok(Some(profile))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn soccer_player_index_uses_recent_unique_domestic_seasons() {
        let index = serde_json::from_value(json!({"items": [
            {"$ref": "http://sports.core.api.espn.com/v2/sports/soccer/leagues/fra.1/seasons/2022"},
            {},
            {"$ref": "http://sports.core.api.espn.com/v2/sports/soccer/leagues/uefa.champions/seasons/2026"},
            {"$ref": "http://sports.core.api.espn.com/v2/sports/soccer/leagues/usa.1/seasons/2026?lang=en"},
            {"$ref": "https://sports.core.api.espn.com/v2/sports/soccer/leagues/can.w.nsl/seasons/2026"},
            {"$ref": "https://sports.core.api.espn.com/v2/sports/soccer/leagues/usa.1/seasons/2026"},
            {"$ref": "https://sports.core.api.espn.com/v2/sports/soccer/leagues/usa.1/seasons/2027"},
            {"$ref": "https://example.com/v2/sports/soccer/leagues/eng.1/seasons/2027"}
        ]})).unwrap();
        assert_eq!(
            indexed_seasons(&index, 2026),
            [
                Season {
                    league: "usa.1".into(),
                    year: 2026
                },
                Season {
                    league: "can.w.nsl".into(),
                    year: 2026
                },
                Season {
                    league: "fra.1".into(),
                    year: 2022
                },
            ]
        );
    }

    #[test]
    fn soccer_player_accepts_womens_domestic_leagues_without_their_cups() {
        assert!(domestic_league("can.w.nsl"));
        assert!(domestic_league("usa.w.usl.1"));
        assert!(domestic_league("usa.nwsl"));
        assert!(domestic_league("eng.w.1"));
        assert!(!domestic_league("can.w.nsl.cup"));
        assert!(!domestic_league("usa.w.usl.cup"));
        assert!(!domestic_league("eng.w.fa"));
        assert!(!domestic_league("usa.nwsl.challenge_cup"));
    }

    #[test]
    fn soccer_player_indexes_mens_usl_leagues_without_their_cups() {
        let index = serde_json::from_value(json!({"items": [
            {"$ref": "https://sports.core.api.espn.com/v2/sports/soccer/leagues/usa.usl.l1.cup/seasons/2026"},
            {"$ref": "https://sports.core.api.espn.com/v2/sports/soccer/leagues/usa.usl.1/seasons/2026"},
            {"$ref": "https://sports.core.api.espn.com/v2/sports/soccer/leagues/usa.usl.l1/seasons/2026"}
        ]})).unwrap();
        assert_eq!(
            indexed_seasons(&index, 2026),
            [
                Season {
                    league: "usa.usl.1".into(),
                    year: 2026,
                },
                Season {
                    league: "usa.usl.l1".into(),
                    year: 2026,
                },
            ],
        );
    }

    #[test]
    fn soccer_player_keeps_league_phases_separate_and_excludes_playoffs() {
        let info = serde_json::from_value(json!({
            "displayName": "2026 Argentine Liga Profesional",
            "types": {"items": [
                {"id": "1", "abbreviation": "2026 Argentine LPF Apertura", "hasStats": true, "hasStandings": true, "hasPlayoffs": false},
                {"id": "2", "abbreviation": "Apertura Playoffs", "hasStats": true, "hasStandings": true, "hasPlayoffs": true},
                {"id": "6", "abbreviation": "2026 Argentine LPF Clausura", "hasStats": true, "hasStandings": true, "hasPlayoffs": false},
                {"id": "8", "hasStats": true, "hasStandings": true, "hasPlayoffs": false}
            ]}
        })).unwrap();
        assert_eq!(
            league_phases(Some(&info)),
            [
                (6, "2026 Argentine LPF Clausura".into()),
                (1, "2026 Argentine LPF Apertura".into())
            ]
        );
    }

    #[test]
    fn soccer_player_excludes_playoff_labels_even_when_the_flag_is_false() {
        let info = serde_json::from_value(json!({
            "displayName": "2025-26 Greek Super League",
            "types": {"items": [
                {"id": "1", "name": "Regular Season", "abbreviation": "Regular Season", "hasStats": true, "hasStandings": true, "hasPlayoffs": false},
                {"id": "2", "name": "Playoff Round", "abbreviation": "Round 2", "hasStats": true, "hasStandings": true, "hasPlayoffs": false},
                {"id": "3", "name": "Championship Round", "abbreviation": "Play-offs", "hasStats": true, "hasStandings": true, "hasPlayoffs": false}
            ]}
        })).unwrap();
        assert_eq!(
            league_phases(Some(&info)),
            [(1, "2025-26 Greek Super League · Regular Season".into())],
        );
    }

    #[test]
    fn soccer_player_prefers_the_competition_name_to_a_year_only_abbreviation() {
        let info = serde_json::from_value(json!({
            "displayName": "2026-27 Portuguese Primeira Liga",
            "shortDisplayName": "2026-27 Liga Portugal",
            "types": {"items": [
                {"id": "1", "name": "2026-27 Portuguese Primeira Liga", "abbreviation": "2026-27", "hasStats": true, "hasStandings": true, "hasPlayoffs": false}
            ]}
        })).unwrap();
        assert_eq!(
            league_phases(Some(&info)),
            [(1, "2026-27 Portuguese Primeira Liga".into())],
        );
    }

    #[test]
    fn soccer_player_keeps_valid_stats_but_omits_a_conflicting_shots_faced_zero() {
        let stats = serde_json::from_value(json!({"splits": {"categories": [
            {"stats": [{"name": "appearances", "value": 15}]},
            {"stats": [
                {"name": "saves", "value": 42, "displayValue": "42"},
                {"name": "shotsFaced", "value": 0, "displayValue": "0"}
            ]}
        ]}}))
        .unwrap();
        let table = season_table("League".into(), &stats, true).unwrap();
        assert_eq!(table.columns, ["SV", "APP"]);
        assert_eq!(table.rows, [["42", "15"]]);
    }

    #[test]
    fn soccer_player_keeps_valid_fields_when_another_stat_is_malformed() {
        let stats = serde_json::from_value(json!({"splits": {"categories": [
            {"stats": [{"name": "appearances", "value": 15}]},
            {"stats": [{}, {"name": "totalGoals", "value": 12}]}
        ]}}))
        .unwrap();
        let table = season_table("League".into(), &stats, false).unwrap();
        assert_eq!(table.columns, ["G", "APP"]);
        assert_eq!(table.rows, [["12", "15"]]);
    }

    #[test]
    fn soccer_player_stats_use_provider_keys_and_keep_real_zeros() {
        let data = || {
            serde_json::from_value(json!({"splits": {"categories": [
                {"stats": [{"name": "appearances", "value": 14, "displayValue": "14"}]},
                {"stats": [
                    {"name": "goalAssists", "value": 0, "displayValue": "0"},
                    {"name": "totalGoals", "value": 12},
                    {"name": "saves", "value": 42, "displayValue": "42"},
                    {"name": "goalsConceded", "value": 13},
                    {"name": "lostCorners", "value": 3, "abbreviation": "CC"},
                    {"name": "crossesCaught", "value": 2, "abbreviation": "CC"}
                ]}
            ]}}))
            .unwrap()
        };
        let outfield = season_table("League".into(), &data(), false).unwrap();
        assert_eq!(outfield.columns, ["G", "A", "APP"]);
        assert_eq!(outfield.rows, [["12", "0", "14"]]);
        let keeper = season_table("League".into(), &data(), true).unwrap();
        assert_eq!(keeper.columns, ["SV", "GA", "CC", "APP"]);
        assert_eq!(keeper.rows, [["42", "13", "2", "14"]]);
    }

    fn summary(title: &str) -> PlayerProfile {
        let bio = serde_json::from_value(json!({"athlete": {
            "displayName": "Test Player",
            "statsSummary": {"displayName": title, "statistics": [
                {"abbreviation": "G", "displayValue": "12"}
            ]}
        }}))
        .unwrap();
        espn_profile(Sport::Soccer, bio, EspnStats::default())
    }

    fn detailed(league: &str, year: u16, title: &str) -> DetailedSeason {
        DetailedSeason {
            season: Season {
                league: league.into(),
                year,
            },
            table: PlayerProfileTable {
                title: title.into(),
                columns: vec!["MIN".into()],
                rows: vec![vec!["1250".into()]],
            },
            alternate_title: None,
        }
    }

    #[test]
    fn soccer_player_does_not_guess_a_league_phase_without_metadata() {
        assert_eq!(league_phases(None), []);
    }

    #[test]
    fn soccer_player_deadline_keeps_completed_phases_in_season_order() {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                // The oldest season finished first; a later phase never responds.
                let seasons = stream::iter([
                    (2, detailed("eng.1", 2024, "Older season")),
                    (0, detailed("arg.1", 2026, "Clausura")),
                    (0, detailed("arg.1", 2026, "Apertura")),
                ])
                .chain(stream::pending());
                let deadline = Instant::now() + Duration::from_millis(50);
                let results = tokio::time::timeout(
                    Duration::from_secs(1),
                    collect_details(seasons, deadline),
                )
                .await
                .expect("enrichment must finish even if an upstream phase stalls");
                let titles: Vec<_> = results
                    .iter()
                    .map(|entry| entry.table.title.as_str())
                    .collect();
                assert_eq!(titles, ["Clausura", "Apertura", "Older season"]);
            });
    }

    #[test]
    fn soccer_player_matches_provider_short_and_full_competition_names() {
        let mut profile = summary("2026-27 Women's Super League Stats");
        let mut season = detailed("eng.w.1", 2026, "2026-27 WSL");
        season.alternate_title = Some("2026-27 English Women's Super League".into());
        attach_details(&mut profile, vec![season], Some("eng.w.1"), 2026);
        assert_eq!(profile.tables.len(), 1);
        assert_eq!(profile.tables[0].title, "2026-27 WSL");
        assert_eq!(profile.tables[0].columns, ["MIN", "G"]);
    }

    #[test]
    fn soccer_player_keeps_unverified_bio_stats_out_of_league_history() {
        let mut profile = summary("2026 Argentine LPF Stats");
        attach_details(
            &mut profile,
            vec![detailed("arg.1", 2026, "2026 Argentine LPF Clausura")],
            Some("arg.1"),
            2026,
        );
        assert_eq!(profile.tables.len(), 1);
        assert_eq!(profile.tables[0].title, "2026 Argentine LPF Clausura");
        assert_eq!(profile.tables[0].columns, ["MIN"]);
    }

    #[test]
    fn soccer_player_labels_an_unverified_bio_when_detailed_data_is_unavailable() {
        let mut profile = summary("2026 Argentine LPF Stats");
        attach_details(&mut profile, vec![], Some("arg.1"), 2026);
        assert_eq!(
            profile.tables[0].title,
            "ESPN profile summary · 2026 Argentine LPF Stats"
        );
        assert_eq!(profile.tables[0].rows, [["12"]]);
    }

    #[test]
    fn soccer_player_does_not_promote_a_future_bio_summary_over_an_actual_season() {
        let mut profile = summary("2027 MLS Stats");
        attach_details(
            &mut profile,
            vec![detailed("usa.1", 2026, "2026 MLS")],
            Some("usa.1"),
            2026,
        );
        assert_eq!(profile.tables.len(), 1);
        assert_eq!(profile.tables[0].title, "2026 MLS");
    }

    #[test]
    fn soccer_player_replaces_the_bio_only_with_the_matching_competition() {
        let mut profile = summary("2026-27 Premier League Stats");
        attach_details(
            &mut profile,
            vec![
                detailed("sco.1", 2026, "2026-27 Scottish Premier League"),
                detailed("eng.1", 2026, "2026-27 English Premier League"),
            ],
            Some("eng.1"),
            2026,
        );
        assert_eq!(profile.tables.len(), 2);
        assert_eq!(profile.tables[0].title, "2026-27 English Premier League");
        assert_eq!(profile.tables[1].title, "2026-27 Scottish Premier League");
        assert_eq!(profile.tables[0].columns, ["MIN", "G"]);
        assert_eq!(profile.tables[0].rows, [["1250", "12"]]);
    }

    #[test]
    fn soccer_player_does_not_match_title_suffix_without_a_league_id() {
        let mut profile = summary("2026-27 Premier League Stats");
        attach_details(
            &mut profile,
            vec![
                detailed("sco.1", 2026, "2026-27 Scottish Premier League"),
                detailed("eng.1", 2026, "2026-27 English Premier League"),
            ],
            None,
            2026,
        );
        assert_eq!(profile.tables.len(), 2);
        assert_eq!(profile.tables[0].columns, ["MIN"]);
        assert_eq!(profile.tables[1].columns, ["MIN"]);
    }

    #[test]
    fn soccer_player_groups_tackle_attempts_by_provider_stat_name() {
        let bio = serde_json::from_value(json!({"athlete": {
            "displayName": "Defender",
            "statsSummary": {"displayName": "WSL Stats", "statistics": [
                {"name": "totalTackles", "abbreviation": "TOT", "displayValue": "33"}
            ]}
        }}))
        .unwrap();
        let profile = espn_profile(Sport::Soccer, bio, EspnStats::default());
        assert_eq!(profile.tables[0].columns, ["TKA"]);
        let stats = json!({"splits": {"categories": [
            {"stats": [{"name": "appearances", "value": 10}]},
            {"stats": [{"name": "totalTackles", "value": 33}, {"name": "effectiveTackles", "value": 23}]}
        ]}});
        let table = season_table("WSL".into(), &stats, false).unwrap();
        assert_eq!(table.columns, ["TKA", "TKL", "APP"]);
        assert_eq!(table.rows, [["33", "23", "10"]]);
    }
}
