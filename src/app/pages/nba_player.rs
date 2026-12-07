//! The NBA player profile compares seasons and groups each season's stat lines.
use super::season_stats::{DetailRow, detail_table, stat_highlights};
use crate::types::{ALL_TEAMS, PlayerProfileTable};
use leptos::prelude::*;
use std::cmp::Reverse;
use std::collections::BTreeMap;

type StatLabels = &'static [(&'static str, &'static str)];

const HEADLINES: StatLabels = &[("PTS", "Points"), ("REB", "Rebounds"), ("AST", "Assists")];
const GROUPS: &[(&str, StatLabels)] = &[
    (
        "Shooting",
        &[
            ("PTS", "Points"),
            ("FG", "Field goals"),
            ("3PT", "Three-pointers"),
            ("FT", "Free throws"),
        ],
    ),
    (
        "Rebounding",
        &[
            ("REB", "Rebounds"),
            ("OR", "Offensive"),
            ("DR", "Defensive"),
        ],
    ),
    ("Playmaking", &[("AST", "Assists"), ("TO", "Turnovers")]),
    (
        "Defense",
        &[
            ("STL", "Steals"),
            ("BLK", "Blocks"),
            ("PF", "Personal fouls"),
        ],
    ),
    (
        "Playing time",
        &[
            ("GP", "Games played"),
            ("GS", "Games started"),
            ("MIN", "Minutes"),
        ],
    ),
];
const ACCURACY: StatLabels = &[
    ("FG%", "Field goal %"),
    ("3P%", "Three-point %"),
    ("FT%", "Free throw %"),
];
const OTHER_LABELS: StatLabels = &[
    ("DD2", "Double-doubles"),
    ("TD3", "Triple-doubles"),
    ("DQ", "Disqualified"),
    ("EJECT", "Ejections"),
    ("TECH", "Technical fouls"),
    ("FLAG", "Flagrant fouls"),
    ("AST/TO", "Assists per TO"),
    ("STL/TO", "Steals per TO"),
    ("SC-EFF", "Scoring eff."),
    ("SH-EFF", "Shooting eff."),
];

#[derive(Default)]
struct Stat {
    per_game: String,
    season: String,
}

type SeasonStats = BTreeMap<String, Stat>;
type Teams = BTreeMap<String, SeasonStats>;
type Seasons = BTreeMap<Reverse<String>, Teams>;

fn season_stats(tables: &[PlayerProfileTable]) -> Seasons {
    let mut seasons = Seasons::new();
    for table in tables
        .iter()
        .filter(|t| matches!(t.columns.first().map(String::as_str), Some("Season")))
    {
        let averages = table
            .title
            .split_whitespace()
            .last()
            .is_some_and(|name| name.eq_ignore_ascii_case("Averages"));
        for row in &table.rows {
            let [season, team, values @ ..] = row.as_slice() else {
                continue;
            };
            if season.is_empty() {
                continue;
            }
            let stats = seasons
                .entry(Reverse(season.clone()))
                .or_default()
                .entry(team.clone())
                .or_default();
            for (label, value) in table.columns.iter().skip(2).zip(values) {
                if value.is_empty() || matches!(value.as_str(), "-" | "--" | "—") {
                    continue;
                }
                let stat = stats.entry(label.clone()).or_default();
                // ESPN includes game counts and season shooting percentages in
                // its averages category alongside actual per-game figures.
                if averages && !matches!(label.as_str(), "GP" | "GS" | "FG%" | "3P%" | "FT%") {
                    stat.per_game.clone_from(value);
                } else {
                    stat.season.clone_from(value);
                }
            }
        }
    }
    seasons
}

fn stat_value(value: &str) -> String {
    if value.is_empty() {
        "—".into()
    } else {
        value.into()
    }
}

fn season_overview(teams: &Teams) -> Option<(&str, &SeasonStats)> {
    if teams.len() == 1 {
        teams
            .first_key_value()
            .map(|(team, stats)| (team.as_str(), stats))
    } else {
        // Use ESPN's combined figures; partial team stats aren't season totals.
        teams.get(ALL_TEAMS).map(|stats| (ALL_TEAMS, stats))
    }
}

fn headline_value(stats: Option<&SeasonStats>, key: &str) -> String {
    stat_value(
        stats
            .and_then(|stats| stats.get(key))
            .map_or("", |s| s.per_game.as_str()),
    )
}

fn season_details(stats: &SeasonStats) -> impl IntoView + use<> {
    let groups = GROUPS
        .iter()
        .filter_map(|(title, fields)| {
            let rows = fields
                .iter()
                .filter_map(|(key, label)| {
                    let stat = stats.get(*key)?;
                    Some(DetailRow {
                        label: (*label).to_string(),
                        values: vec![stat_value(&stat.per_game), stat_value(&stat.season)],
                        hint: matches!(*key, "FG" | "3PT" | "FT").then_some("Made–attempted"),
                    })
                })
                .collect();
            detail_table(title, &["Per game", "Total"], rows)
        })
        .collect_view();
    let accuracy = ACCURACY
        .iter()
        .filter_map(|(key, label)| {
            let stat = stats.get(*key)?;
            Some(DetailRow {
                label: (*label).to_string(),
                values: vec![stat_value(&stat.season)],
                hint: None,
            })
        })
        .collect();
    let other = stats
        .iter()
        .filter(|(key, _)| {
            !GROUPS
                .iter()
                .flat_map(|(_, fields)| fields.iter())
                .chain(ACCURACY)
                .any(|(field, _)| field == *key)
        })
        .map(|(key, stat)| {
            let label = OTHER_LABELS
                .iter()
                .find(|(field, _)| *field == key)
                .map_or(key.as_str(), |(_, label)| label);
            DetailRow {
                label: label.to_string(),
                values: vec![stat_value(&stat.per_game), stat_value(&stat.season)],
                hint: None,
            }
        })
        .collect();
    view! {
        <div class="stat-groups">
            {groups}
            {detail_table("Shooting accuracy", &["Season"], accuracy)}
            {detail_table("Other stats", &["Per game", "Season"], other)}
        </div>
    }
}

fn year_details(teams: &Teams) -> impl IntoView + use<> {
    let overview = season_overview(teams);
    let splits = (teams.len() > 1).then(|| {
        let groups = teams.iter().filter(|(team, _)| team.as_str() != ALL_TEAMS)
            .map(|(team, stats)| {
                let team = if team.is_empty() { "Team unavailable".into() } else { team.clone() };
                view! {
                    <section class="team-detail">
                        <h3>{team}</h3>
                        {season_details(stats)}
                    </section>
                }
            }).collect_view();
        view! { <details open=overview.is_none()><summary>"Team splits"</summary>{groups}</details> }
    });
    view! { {overview.map(|(_, stats)| season_details(stats))}{splits} }
}

pub(super) fn nba_player_stats(tables: Vec<PlayerProfileTable>) -> AnyView {
    let mut seasons = season_stats(&tables).into_iter().peekable();
    let Some((Reverse(latest), teams)) = seasons.peek() else {
        // ESPN's short profile summary can still be available without history.
        return view! {
            <section class="detail-section seasonal-player-stats">
                {tables.into_iter().map(|table| view! {
                    <h2>{table.title}</h2>
                    {table.rows.into_iter().map(|row| {
                        stat_highlights(table.columns.iter().cloned().zip(row).collect::<Vec<_>>())
                    }).collect_view()}
                }).collect_view()}
            </section>
        }
        .into_any();
    };
    let title = format!("{latest} per game");
    let overview = season_overview(teams);
    let latest_team = overview
        .map(|(team, _)| team.to_string())
        .filter(|team| !team.is_empty());
    let headlines = stat_highlights(
        HEADLINES
            .iter()
            .map(|(key, label)| {
                (
                    (*label).to_string(),
                    headline_value(overview.map(|(_, stats)| stats), key),
                )
            })
            .collect::<Vec<_>>(),
    );
    let latest_details = year_details(teams);

    let open_season = RwSignal::new(None::<usize>);
    let history = seasons
        .enumerate()
        .map(|(index, (Reverse(season), teams))| {
            let expanded = move || open_season.get() == Some(index);
            let overview = season_overview(&teams);
            let team = overview
                .map(|(team, _)| team.to_string())
                .filter(|team| !team.is_empty());
            let overview = HEADLINES
                .iter()
                .map(|(key, _)| {
                    let value = headline_value(overview.map(|(_, stats)| stats), key);
                    view! { <td>{value}</td> }
                })
                .collect_view();
            let teams = StoredValue::new(teams);
            view! {
                <tr>
                    <th scope="row">
                        <button type="button" class="history-season"
                            aria-expanded=move || if expanded() { "true" } else { "false" }
                            on:click=move |_| open_season.update(|open| {
                                *open = (*open != Some(index)).then_some(index);
                            })>
                            {season} " "
                        {team.map(|team| view! { <small>{team}</small> })}
                        </button>
                    </th>
                    {overview}
                </tr>
                {move || expanded().then(|| view! {
                    <tr>
                        <td class="history-detail" colspan="4">
                            {teams.with_value(|teams| year_details(teams).into_any())}
                        </td>
                    </tr>
                })}
            }
        })
        .collect_view();
    view! {
        <section class="detail-section seasonal-player-stats">
            <h2>{title}</h2>
            {latest_team.map(|team| view! { <p class="stats-team">{team}</p> })}
            {headlines}
            <section class="season-stats">
                <h2>"Season stats"</h2>
                {latest_details}
            </section>
            <section class="season-history">
                <h2>"Season history"</h2>
                <table class="stat-table history-table" aria-label="Season history, per game">
                    <thead><tr>
                        <th scope="col">"Season"</th>
                        <th scope="col"><abbr title="Points per game">"PTS"</abbr></th>
                        <th scope="col"><abbr title="Rebounds per game">"REB"</abbr></th>
                        <th scope="col"><abbr title="Assists per game">"AST"</abbr></th>
                    </tr></thead>
                    <tbody>{history}</tbody>
                </table>
            </section>
        </section>
    }
    .into_any()
}
