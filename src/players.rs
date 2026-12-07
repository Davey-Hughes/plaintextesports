//! On-demand player profiles from the same sources as the schedule and box scores.
mod soccer;

use crate::cache::{HTTP, tft_player_results};
use crate::types::{PlayerProfile, PlayerProfileTable, Sport, TftDayPanel, TftPlacement};
use moka::future::Cache;
use reqwest::StatusCode;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::Duration,
};

type Profiles = Cache<(&'static str, i64), Option<PlayerProfile>>;
static PROFILES: LazyLock<Profiles> = LazyLock::new(|| {
    Cache::builder()
        .max_capacity(512)
        .time_to_live(Duration::from_mins(15))
        .build()
});

pub(crate) async fn profile(
    league: &str,
    id: i64,
) -> Result<Option<PlayerProfile>, Arc<reqwest::Error>> {
    let league = match league {
        "nfl" => "nfl",
        "nba" => "nba",
        "nhl" => "nhl",
        "mlb" => "mlb",
        "soccer" => "soccer",
        _ => return Ok(None),
    };
    if id <= 0 {
        return Ok(None);
    }
    PROFILES
        .try_get_with((league, id), async move {
            match league {
                "nhl" => nhl(id).await,
                "mlb" => mlb(id).await,
                "nfl" => espn(Sport::Nfl, "football/nfl", id).await,
                "nba" => espn(Sport::Nba, "basketball/nba", id).await,
                _ => soccer::profile(id).await,
            }
        })
        .await
}

async fn get<T: DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<Option<T>, reqwest::Error> {
    let response = request.send().await?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    response.error_for_status()?.json().await.map(Some)
}

fn labels(headers: &[&str]) -> Vec<String> {
    headers.iter().map(|&s| s.to_string()).collect()
}

fn cells(stat: &Value, columns: &[(&str, &str)]) -> impl Iterator<Item = String> {
    columns.iter().map(|(_, key)| {
        let v = &stat[key];
        v.as_str().map_or_else(
            || v.as_number().map_or_else(String::new, ToString::to_string),
            str::to_string,
        )
    })
}

#[derive(Deserialize)]
struct EspnBio {
    athlete: EspnAthlete,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EspnAthlete {
    display_name: String,
    team: Option<EspnTeam>,
    position: Option<EspnLabel>,
    stats_summary: Option<EspnSummary>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct EspnTeam {
    display_name: String,
    links: Value,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct EspnLabel {
    display_name: String,
    abbreviation: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EspnSummary {
    display_name: String,
    #[serde(default)]
    statistics: Vec<EspnStat>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EspnStat {
    #[serde(default)]
    name: String,
    abbreviation: String,
    display_value: String,
}

impl EspnStat {
    fn into_cell(self, sport: Sport) -> (String, String) {
        let key = if sport == Sport::Soccer && self.name == "totalTackles" {
            "TKA".into()
        } else {
            self.abbreviation
        };
        (key, self.display_value)
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct EspnStats {
    categories: Vec<EspnCategory>,
    teams: HashMap<String, EspnLabel>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EspnCategory {
    display_name: String,
    labels: Vec<String>,
    #[serde(default)]
    display_names: Vec<String>,
    statistics: Vec<EspnLine>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EspnLine {
    season: EspnSeason,
    team_slug: Option<String>,
    stats: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EspnSeason {
    year: u32,
    display_name: String,
}

async fn espn(sport: Sport, path: &str, id: i64) -> Result<Option<PlayerProfile>, reqwest::Error> {
    let url = format!("https://site.api.espn.com/apis/common/v3/sports/{path}/athletes/{id}");
    let bio = get::<EspnBio>(HTTP.get(&url));
    let stats = get(HTTP.get(format!("{url}/stats")));
    let (bio, stats) = tokio::join!(bio, stats);
    let Some(bio) = bio? else {
        return Ok(None);
    };
    let stats = match stats {
        Ok(stats) => stats.unwrap_or_default(),
        Err(err)
            if bio
                .athlete
                .stats_summary
                .as_ref()
                .is_some_and(|s| !s.statistics.is_empty()) =>
        {
            // The regular cache TTL lets a later visit retry the full history.
            leptos::logging::warn!("ESPN player season history ({path} {id}): {err}");
            EspnStats::default()
        }
        Err(err) => return Err(err),
    };
    Ok(Some(espn_profile(sport, bio, stats)))
}

fn espn_profile(sport: Sport, bio: EspnBio, stats: EspnStats) -> PlayerProfile {
    let a = bio.athlete;
    let mut tables: Vec<_> = stats
        .categories
        .into_iter()
        .filter_map(|mut category| {
            category
                .statistics
                .sort_by_key(|line| std::cmp::Reverse(line.season.year));
            let count = category.labels.len();
            let rows: Vec<_> = category
                .statistics
                .into_iter()
                .filter(|line| line.stats.len() == count)
                .map(|line| {
                    let team = line.team_slug.as_deref().map_or_else(String::new, |slug| {
                        if matches!(sport, Sport::Nba | Sport::Nfl)
                            && slug.strip_suffix(" Totals")
                                == Some(line.season.display_name.as_str())
                        {
                            crate::types::ALL_TEAMS.into()
                        } else {
                            stats
                                .teams
                                .get(slug)
                                .map_or_else(String::new, |team| team.abbreviation.clone())
                        }
                    });
                    [line.season.display_name, team]
                        .into_iter()
                        .chain(line.stats)
                        .collect()
                })
                .collect();
            // NFL abbreviations like YDS can name different stats in one category.
            let stat_labels = if sport == Sport::Nfl {
                category
                    .labels
                    .iter()
                    .enumerate()
                    .map(|(index, label)| {
                        let label = label.trim();
                        if category
                            .labels
                            .iter()
                            .filter(|other| other.trim() == label)
                            .count()
                            > 1
                            && let Some(name) = category.display_names.get(index)
                            && !name.is_empty()
                        {
                            return name.clone();
                        }
                        label.to_string()
                    })
                    .collect()
            } else {
                category.labels
            };
            (!rows.is_empty() && count > 0).then(|| PlayerProfileTable {
                title: category.display_name,
                columns: labels(&["Season", "Team"])
                    .into_iter()
                    .chain(stat_labels)
                    .collect(),
                rows,
            })
        })
        .collect();
    if tables.is_empty()
        && let Some(summary) = a.stats_summary
        && !summary.statistics.is_empty()
    {
        let (columns, values) = summary
            .statistics
            .into_iter()
            .map(|stat| stat.into_cell(sport))
            .unzip();
        tables.push(PlayerProfileTable {
            title: summary.display_name,
            columns,
            rows: vec![values],
        });
    }
    PlayerProfile {
        sport,
        name: a.display_name,
        league: match sport {
            Sport::Nba => "NBA",
            Sport::Nfl => "NFL",
            _ => sport.label(),
        }
        .into(),
        team: a.team.map_or_else(String::new, |t| t.display_name),
        subtitle: a.position.map_or_else(String::new, |p| p.display_name),
        tables,
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct NhlName {
    default: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NhlPlayer {
    first_name: NhlName,
    last_name: NhlName,
    #[serde(default)]
    full_team_name: NhlName,
    position: String,
    #[serde(default)]
    season_totals: Vec<NhlSeason>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NhlSeason {
    season: u32,
    game_type_id: u8,
    league_abbrev: String,
    team_name: NhlName,
    #[serde(flatten)]
    stats: Value,
}

async fn nhl(id: i64) -> Result<Option<PlayerProfile>, reqwest::Error> {
    let player = get(HTTP.get(format!("{}/player/{id}/landing", crate::nhl::BASE))).await?;
    Ok(player.map(nhl_profile))
}

fn nhl_profile(mut player: NhlPlayer) -> PlayerProfile {
    let stats = if player.position == "G" {
        &[
            ("GP", "gamesPlayed"),
            ("W", "wins"),
            ("L", "losses"),
            ("SO", "shutouts"),
            ("SV%", "savePctg"),
            ("GAA", "goalsAgainstAvg"),
        ][..]
    } else {
        &[
            ("GP", "gamesPlayed"),
            ("G", "goals"),
            ("A", "assists"),
            ("PTS", "points"),
            ("+/-", "plusMinus"),
            ("PIM", "pim"),
            ("SOG", "shots"),
        ][..]
    };
    player
        .season_totals
        .sort_by_key(|s| std::cmp::Reverse(s.season));
    let tables = [("Regular season", 2), ("Playoffs", 3)]
        .into_iter()
        .filter_map(|(title, game_type)| {
            let rows: Vec<_> = player
                .season_totals
                .iter()
                .filter(|s| s.league_abbrev == "NHL" && s.game_type_id == game_type)
                .map(|s| {
                    let season = format!("{}–{:02}", s.season / 10_000, s.season % 100);
                    [season, s.team_name.default.clone()]
                        .into_iter()
                        .chain(cells(&s.stats, stats))
                        .collect()
                })
                .collect();
            (!rows.is_empty()).then(|| PlayerProfileTable {
                title: title.into(),
                columns: labels(&["Season", "Team"])
                    .into_iter()
                    .chain(stats.iter().map(|(label, _)| (*label).to_string()))
                    .collect(),
                rows,
            })
        })
        .collect();
    PlayerProfile {
        sport: Sport::Nhl,
        name: format!("{} {}", player.first_name.default, player.last_name.default),
        league: "NHL".into(),
        team: player.full_team_name.default,
        subtitle: player.position,
        tables,
    }
}

#[derive(Deserialize)]
struct MlbPeople {
    #[serde(default)]
    people: Vec<MlbPlayer>,
}

#[derive(Deserialize)]
struct MlbName {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MlbPlayer {
    full_name: String,
    current_team: Option<MlbName>,
    primary_position: Option<MlbName>,
    #[serde(default)]
    stats: Vec<MlbGroup>,
}

#[derive(Deserialize)]
struct MlbGroup {
    group: EspnLabel,
    splits: Vec<MlbLine>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MlbLine {
    season: String,
    team: Option<MlbName>,
    num_teams: Option<u8>,
    stat: Value,
}

async fn mlb(id: i64) -> Result<Option<PlayerProfile>, reqwest::Error> {
    let response: Option<MlbPeople> = get(HTTP
        .get(format!("{}/people/{id}", crate::mlb::BASE))
        .query(&[(
            "hydrate",
            "currentTeam,stats(group=[hitting,pitching,fielding],type=[yearByYear],sportIds=[1])",
        )]))
    .await?;
    Ok(response
        .and_then(|r| r.people.into_iter().next())
        .map(mlb_profile))
}

fn mlb_profile(player: MlbPlayer) -> PlayerProfile {
    let tables = ["Hitting", "Pitching", "Fielding"]
        .into_iter()
        .filter_map(|title| {
            let stats = match title {
                "Hitting" => &[
                    ("G", "gamesPlayed"),
                    ("AB", "atBats"),
                    ("H", "hits"),
                    ("HR", "homeRuns"),
                    ("RBI", "rbi"),
                    ("SB", "stolenBases"),
                    ("AVG", "avg"),
                    ("OPS", "ops"),
                ][..],
                "Pitching" => &[
                    ("G", "gamesPitched"),
                    ("W", "wins"),
                    ("L", "losses"),
                    ("SV", "saves"),
                    ("IP", "inningsPitched"),
                    ("K", "strikeOuts"),
                    ("ERA", "era"),
                    ("WHIP", "whip"),
                ][..],
                _ => &[
                    ("G", "gamesPlayed"),
                    ("PO", "putOuts"),
                    ("A", "assists"),
                    ("E", "errors"),
                    ("FPCT", "fielding"),
                ][..],
            };
            let lines = &player
                .stats
                .iter()
                .find(|g| g.group.display_name.eq_ignore_ascii_case(title))?
                .splits;
            let mut columns = labels(&["Season", "Team"]);
            let fielding = title == "Fielding";
            if fielding {
                columns.push("Pos".into());
            }
            columns.extend(stats.iter().map(|(label, _)| (*label).into()));
            let rows: Vec<_> = lines
                .iter()
                .rev()
                .map(|line| {
                    let mut row = vec![
                        line.season.clone(),
                        match &line.team {
                            Some(team) => team.name.clone(),
                            // MLB tags cross-team totals with numTeams and omits the team.
                            None if line.num_teams.is_some_and(|teams| teams > 1) => {
                                crate::types::ALL_TEAMS.into()
                            }
                            None => String::new(),
                        },
                    ];
                    if fielding {
                        row.push(
                            line.stat["position"]["abbreviation"]
                                .as_str()
                                .unwrap_or_default()
                                .into(),
                        );
                    }
                    row.extend(cells(&line.stat, stats));
                    row
                })
                .collect();
            (!rows.is_empty()).then(|| PlayerProfileTable {
                title: title.into(),
                columns,
                rows,
            })
        })
        .collect();
    PlayerProfile {
        sport: Sport::Mlb,
        name: player.full_name,
        league: "MLB".into(),
        team: player.current_team.map_or_else(String::new, |t| t.name),
        subtitle: player.primary_position.map_or_else(String::new, |p| p.name),
        tables,
    }
}

pub(crate) fn tft(tournament: &str, player: &str) -> Option<PlayerProfile> {
    let results = tft_player_results(tournament)?;
    tft_profile(
        &results.event,
        player,
        &results.placements,
        &results.standings,
    )
}

fn tft_profile(
    event: &str,
    player: &str,
    placements: &[TftPlacement],
    panels: &[TftDayPanel],
) -> Option<PlayerProfile> {
    let mut tables = Vec::new();
    if let Some(p) = placements.iter().find(|p| p.participant == player) {
        tables.push(PlayerProfileTable {
            title: "Final result".into(),
            columns: labels(&["Place", "Prize"]),
            rows: vec![vec![p.place.clone(), p.prize.clone()]],
        });
    }
    let rows: Vec<_> = panels
        .iter()
        .filter_map(|panel| {
            let row = panel
                .standings
                .rows
                .iter()
                .find(|r| r.participant == player && (!r.eliminated || !r.games.is_empty()))?;
            Some(vec![
                panel.label.clone(),
                row.rank.clone(),
                row.total.clone(),
            ])
        })
        .collect();
    if !rows.is_empty() {
        tables.push(PlayerProfileTable {
            title: "Standings by stage".into(),
            columns: labels(&["Stage", "Rank", "Points"]),
            rows,
        });
    }
    (!tables.is_empty()).then(|| PlayerProfile {
        sport: Sport::Tft,
        name: player.into(),
        league: "TFT".into(),
        team: String::new(),
        subtitle: event.into(),
        tables,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{TftStandingRow, TftStandings};

    #[test]
    fn mlb_player_marks_provider_totals_without_assuming_missing_teams_are_totals() {
        let player = serde_json::from_value(serde_json::json!({
            "fullName": "Test Player",
            "stats": [{
                "group": {"displayName": "hitting"},
                "splits": [
                    {"season": "2021", "stat": {"homeRuns": 4}},
                    {"season": "2022", "team": {"name": "Washington Nationals"}, "stat": {"homeRuns": 21}},
                    {"season": "2022", "team": {"name": "San Diego Padres"}, "stat": {"homeRuns": 6}},
                    {"season": "2022", "numTeams": 2, "stat": {"homeRuns": 27}}
                ]
            }]
        }))
        .unwrap();
        let profile = mlb_profile(player);
        let rows = &profile.tables[0].rows;
        assert_eq!(
            rows.iter().map(|row| row[1].as_str()).collect::<Vec<_>>(),
            ["All teams", "San Diego Padres", "Washington Nationals", ""]
        );
        assert_eq!(rows[0][5], "27");
    }

    #[test]
    fn nfl_player_profile_retains_totals_and_identifies_duplicate_stat_headings() {
        let bio = serde_json::from_value(serde_json::json!({
            "athlete": {"displayName": "Test Player"}
        }))
        .unwrap();
        let stats = serde_json::from_value(serde_json::json!({
            "categories": [{
                "displayName": "Returning",
                "labels": ["GP", "YDS", "YDS"],
                "displayNames": ["Games Played", "Punt Return Yards", "Kick Return Yards"],
                "statistics": [
                    {"season": {"year": 2024, "displayName": "2024"}, "teamSlug": "first", "stats": ["4", "50", "70"]},
                    {"season": {"year": 2024, "displayName": "2024"}, "teamSlug": "2024 Totals", "stats": ["8", "90", "170"]}
                ]
            }],
            "teams": {"first": {"abbreviation": "LV"}}
        }))
        .unwrap();
        let profile = espn_profile(Sport::Nfl, bio, stats);
        assert_eq!(
            profile.tables[0].columns,
            [
                "Season",
                "Team",
                "GP",
                "Punt Return Yards",
                "Kick Return Yards"
            ]
        );
        assert_eq!(
            profile.tables[0].rows,
            [
                ["2024", "LV", "4", "50", "70"],
                ["2024", "All teams", "8", "90", "170"]
            ]
        );
    }

    #[test]
    fn shows_tft_points_by_stage_without_counting_elimination_rows() {
        let row = TftStandingRow {
            participant: "Example".into(),
            rank: "2".into(),
            total: "18".into(),
            ..Default::default()
        };
        let panels = [
            TftDayPanel {
                label: "Day 1".into(),
                standings: TftStandings {
                    game_count: 0,
                    rows: vec![row.clone()],
                },
            },
            TftDayPanel {
                label: "Day 2".into(),
                standings: TftStandings {
                    game_count: 0,
                    rows: vec![TftStandingRow {
                        eliminated: true,
                        total: "30".into(),
                        games: vec!["6".into(), "7".into()],
                        ..row.clone()
                    }],
                },
            },
            TftDayPanel {
                label: "Finals".into(),
                standings: TftStandings {
                    game_count: 0,
                    rows: vec![TftStandingRow {
                        eliminated: true,
                        ..row
                    }],
                },
            },
        ];
        let placements = [TftPlacement {
            participant: "Example".into(),
            place: "9".into(),
            prize: "$200".into(),
        }];

        let profile = tft_profile("Cup", "Example", &placements, &panels).unwrap();
        assert_eq!(profile.tables[0].rows, [["9", "$200"]]);
        assert_eq!(
            profile.tables[1].rows,
            [["Day 1", "2", "18"], ["Day 2", "2", "30"]]
        );
        assert!(tft_profile("Cup", "Someone else", &placements, &panels).is_none());
    }

    #[test]
    fn uses_the_espn_summary_when_no_season_table_is_available() {
        let bio = serde_json::from_str(
            r#"{"athlete":{"displayName":"Test Player","statsSummary":{
                "displayName":"2026–27 Premier League Stats",
                "statistics":[{"abbreviation":"G","displayValue":"3"}]
            }}}"#,
        )
        .unwrap();
        let profile = espn_profile(Sport::Soccer, bio, EspnStats::default());
        assert_eq!(profile.name, "Test Player");
        assert_eq!(profile.tables[0].title, "2026–27 Premier League Stats");
        assert_eq!(profile.tables[0].columns, ["G"]);
        assert_eq!(profile.tables[0].rows, [["3"]]);
    }
}
