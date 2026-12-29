//! NHL player seasons, with distinct regular-season, playoff, and team lines.
use super::season_stats::{
    DetailRow, HistoryRow, detail_table, season_history_with_subtitle, stat_highlights, stat_table,
};
use crate::types::PlayerProfileTable;
use leptos::prelude::*;
use std::cmp::Reverse;
use std::collections::BTreeMap;

const REGULAR: &str = "Regular season";
const PLAYOFFS: &str = "Playoffs";

type Fields = &'static [(&'static str, &'static str)];
type Groups = &'static [(&'static str, Fields)];

const SKATER_HEADLINES: Fields = &[("G", "Goals"), ("A", "Assists"), ("PTS", "Points")];
const GOALIE_HEADLINES: Fields = &[("W", "Wins"), ("SV%", "Save pct."), ("GAA", "GAA")];
const SKATER_GROUPS: Groups = &[
    (
        "Scoring",
        &[
            ("G", "Goals"),
            ("A", "Assists"),
            ("PTS", "Points"),
            ("SOG", "Shots"),
        ],
    ),
    (
        "Other stats",
        &[
            ("GP", "Games"),
            ("+/-", "Plus/minus"),
            ("PIM", "Penalty min."),
        ],
    ),
];
const GOALIE_GROUPS: Groups = &[
    ("Record", &[("GP", "Games"), ("W", "Wins"), ("L", "Losses")]),
    (
        "Goaltending",
        &[("SO", "Shutouts"), ("SV%", "Save pct."), ("GAA", "GAA")],
    ),
];

struct StatLine {
    team: String,
    stats: BTreeMap<String, String>,
}

#[derive(Default)]
struct Season {
    regular: Vec<StatLine>,
    playoffs: Vec<StatLine>,
}

impl Season {
    fn stages(&self) -> [(&'static str, &[StatLine]); 2] {
        [(REGULAR, &self.regular), (PLAYOFFS, &self.playoffs)]
    }
}

fn seasons(tables: Vec<PlayerProfileTable>) -> BTreeMap<Reverse<String>, Season> {
    let mut seasons = BTreeMap::<_, Season>::new();
    for table in tables {
        for row in table.rows {
            let mut row = row.into_iter();
            let (Some(year), Some(team)) = (row.next(), row.next()) else {
                continue;
            };
            let stage = match table.title.as_str() {
                REGULAR => &mut seasons.entry(Reverse(year)).or_default().regular,
                PLAYOFFS => &mut seasons.entry(Reverse(year)).or_default().playoffs,
                _ => continue,
            };
            stage.push(StatLine {
                team,
                stats: table.columns.iter().skip(2).cloned().zip(row).collect(),
            });
        }
    }
    seasons
}

fn overview(lines: &[StatLine]) -> Option<&StatLine> {
    // The NHL season table supplies each team's stint as a separate row.
    match lines {
        [line] => Some(line),
        _ => None,
    }
}

fn stat_value(line: Option<&StatLine>, key: &str) -> String {
    let Some(value) = line
        .and_then(|line| line.stats.get(key))
        .filter(|value| !value.is_empty())
    else {
        return "—".into();
    };
    match (key, value.parse::<f64>()) {
        ("SV%", Ok(rate)) => format!("{rate:.3}").trim_start_matches('0').to_string(),
        ("GAA", Ok(rate)) => format!("{rate:.2}"),
        _ => value.clone(),
    }
}

fn stat_hint(key: &str) -> Option<&'static str> {
    match key {
        "SV%" => Some("Save percentage"),
        "GAA" => Some("Goals-against average"),
        _ => None,
    }
}

fn detail_rows(
    fields: impl IntoIterator<Item = (&'static str, &'static str)>,
    lines: &[&StatLine],
) -> Vec<DetailRow> {
    fields
        .into_iter()
        .filter(|(key, _)| lines.iter().any(|line| line.stats.contains_key(*key)))
        .map(|(key, label)| DetailRow {
            label: label.into(),
            values: lines
                .iter()
                .map(|line| stat_value(Some(line), key))
                .collect(),
            hint: stat_hint(key),
        })
        .collect()
}

fn year_details(season: &Season, groups: Groups) -> impl IntoView + use<> {
    let playoff_team = overview(&season.playoffs)
        .filter(|line| !line.team.is_empty())
        .filter(|line| overview(&season.regular).is_none_or(|regular| regular.team != line.team))
        .map(|line| format!("{PLAYOFFS} · {}", line.team));
    let (headings, overviews): (Vec<_>, Vec<_>) = season
        .stages()
        .into_iter()
        .filter_map(|(label, lines)| Some((label, overview(lines)?)))
        .unzip();
    let tables = groups
        .iter()
        .filter_map(|(title, fields)| {
            detail_table(
                title,
                &headings,
                detail_rows(fields.iter().copied(), &overviews),
            )
        })
        .collect_view();
    let splits = season
        .stages()
        .into_iter()
        .filter(|(_, lines)| lines.len() > 1)
        .map(|(stage, lines)| {
            let teams = lines
                .iter()
                .map(|line| {
                    let name = if line.team.is_empty() {
                        "Team unavailable"
                    } else {
                        &line.team
                    };
                    let fields = groups.iter().flat_map(|(_, fields)| fields.iter().copied());
                    let rows = detail_rows(fields, &[line]);
                    view! {
                        <section class="stat-group">
                            <h4>{name.to_string()}</h4>
                            {stat_table(name, &["Value"], rows)}
                        </section>
                    }
                })
                .collect_view();
            view! {
                <section class="team-detail">
                    <h3>{stage}</h3>
                    <div class="stat-groups">{teams}</div>
                </section>
            }
        })
        .collect::<Vec<_>>();
    view! {
        {playoff_team.map(|team| view! { <p class="stats-team">{team}</p> })}
        <div class="stat-groups">{tables}</div>
        {(!splits.is_empty()).then(|| view! {
            <details open>
                <summary>"Team splits"</summary>
                {splits}
            </details>
        })}
    }
}

pub(super) fn nhl_player_stats(tables: Vec<PlayerProfileTable>, is_goalie: bool) -> AnyView {
    let (headlines, groups) = if is_goalie {
        (GOALIE_HEADLINES, GOALIE_GROUPS)
    } else {
        (SKATER_HEADLINES, SKATER_GROUPS)
    };
    let mut seasons = seasons(tables).into_iter().peekable();
    let Some((Reverse(latest), season)) = seasons.peek() else {
        return view! { <p class="empty">"No stats available."</p> }.into_any();
    };
    let (stage, lines) = if season.regular.is_empty() {
        ("playoffs", season.playoffs.as_slice())
    } else {
        ("regular season", season.regular.as_slice())
    };
    let latest_title = format!("{latest} {stage}");
    let latest_line = overview(lines);
    let latest_team = latest_line
        .map(|line| line.team.clone())
        .filter(|team| !team.is_empty());
    let latest_highlights = stat_highlights(
        headlines
            .iter()
            .map(|(key, label)| {
                let label = match stat_hint(key) {
                    Some(hint) => view! { <abbr title=hint>{*label}</abbr> }.into_any(),
                    None => (*label).into_any(),
                };
                (label, stat_value(latest_line, key))
            })
            .collect::<Vec<_>>(),
    );
    let latest_details = year_details(season, groups);

    let columns: Vec<_> = headlines
        .iter()
        .map(|&(key, label)| (key, stat_hint(key).unwrap_or(label)))
        .collect();
    let rows = seasons.map(|(Reverse(year), season)| {
        let line = overview(&season.regular);
        HistoryRow {
            year,
            team: match season.regular.len() {
                0 => "Playoffs only",
                1 => line.map_or("", |line| line.team.as_str()),
                _ => "Team splits",
            }
            .to_string(),
            values: headlines
                .iter()
                .map(|(key, _)| stat_value(line, key))
                .collect(),
            details: (season, groups),
        }
    });
    view! {
        <section class="detail-section seasonal-player-stats">
            <h2>{latest_title}</h2>
            {latest_team.map(|team| view! { <p class="stats-team">{team}</p> })}
            {latest_highlights}
            <section class="season-stats">
                <h2>"Season stats"</h2>
                {latest_details}
            </section>
            {season_history_with_subtitle(
                "Season history, regular season",
                Some(REGULAR),
                &columns,
                rows,
                |(season, groups)| year_details(season, groups).into_any(),
            )}
        </section>
    }
    .into_any()
}
