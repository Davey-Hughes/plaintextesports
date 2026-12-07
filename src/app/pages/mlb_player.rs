//! MLB player seasons, with batting, pitching, and fielding by position.
use super::season_stats::{DetailRow, HistoryRow, detail_table, season_history, stat_highlights};
use crate::types::{ALL_TEAMS, PlayerProfileTable};
use leptos::prelude::*;
use std::cmp::Reverse;
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Hitting,
    Pitching,
    Fielding,
}

impl Group {
    fn title(self) -> &'static str {
        match self {
            Self::Hitting => "Hitting",
            Self::Pitching => "Pitching",
            Self::Fielding => "Fielding",
        }
    }

    fn fields(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Hitting => &[
                ("G", "Games"),
                ("AB", "At-bats"),
                ("H", "Hits"),
                ("HR", "Home runs"),
                ("RBI", "RBI"),
                ("SB", "Steals"),
                ("AVG", "Batting avg."),
                ("OPS", "OPS"),
            ],
            Self::Pitching => &[
                ("G", "Games"),
                ("IP", "Innings"),
                ("W", "Wins"),
                ("L", "Losses"),
                ("SV", "Saves"),
                ("K", "Strikeouts"),
                ("ERA", "ERA"),
                ("WHIP", "WHIP"),
            ],
            Self::Fielding => &[
                ("G", "Games"),
                ("PO", "Putouts"),
                ("A", "Assists"),
                ("E", "Errors"),
                ("FPCT", "Fielding pct."),
            ],
        }
    }
}

type Highlight = (Group, &'static str, &'static str);
const HITTING: &[Highlight] = &[
    (Group::Hitting, "AVG", "AVG"),
    (Group::Hitting, "HR", "Home runs"),
    (Group::Hitting, "OPS", "OPS"),
];
const PITCHING: &[Highlight] = &[
    (Group::Pitching, "ERA", "ERA"),
    (Group::Pitching, "K", "Strikeouts"),
    (Group::Pitching, "WHIP", "WHIP"),
];
const TWO_WAY_HISTORY: &[Highlight] = &[HITTING[1], HITTING[2], PITCHING[0]];

struct StatLine {
    team: String,
    stats: BTreeMap<String, String>,
}

impl StatLine {
    fn team_name(&self) -> &str {
        if self.team.is_empty() {
            "Team unavailable"
        } else {
            &self.team
        }
    }
}

// The same year can have separate fielding groups for several positions.
type Season = BTreeMap<(Group, String), Vec<StatLine>>;

fn seasons(tables: Vec<PlayerProfileTable>) -> BTreeMap<Reverse<String>, Season> {
    let mut seasons = BTreeMap::<_, Season>::new();
    for table in tables {
        let group = match table.title.as_str() {
            "Hitting" => Group::Hitting,
            "Pitching" => Group::Pitching,
            "Fielding" => Group::Fielding,
            _ => continue,
        };
        for row in table.rows {
            let mut row = row.into_iter();
            let (Some(year), Some(team)) = (row.next(), row.next()) else {
                continue;
            };
            let mut stats: BTreeMap<_, _> =
                table.columns.iter().skip(2).cloned().zip(row).collect();
            let position = stats.remove("Pos").unwrap_or_default();
            seasons
                .entry(Reverse(year))
                .or_default()
                .entry((group, position))
                .or_default()
                .push(StatLine { team, stats });
        }
    }
    seasons
}

fn overview(lines: &[StatLine]) -> Option<&StatLine> {
    match lines {
        [line] => Some(line),
        _ => lines.iter().find(|line| line.team == ALL_TEAMS),
    }
}

fn stat_value<'a>(line: Option<&'a StatLine>, key: &str) -> &'a str {
    line.and_then(|line| line.stats.get(key))
        .filter(|value| !value.is_empty())
        .map_or("—", String::as_str)
}

fn stat_hint(key: &str) -> Option<&'static str> {
    match key {
        "AVG" => Some("Batting average"),
        "OPS" => Some("On-base plus slugging"),
        "RBI" => Some("Runs batted in"),
        "ERA" => Some("Earned run average"),
        "WHIP" => Some("Walks and hits per inning pitched"),
        "IP" => Some("Innings pitched; digit after the decimal counts outs"),
        _ => None,
    }
}

fn highlight_value(season: &Season, group: Group, key: &str) -> String {
    let line = season
        .get(&(group, String::new()))
        .and_then(|lines| overview(lines));
    stat_value(line, key).to_string()
}

fn line_table(group: Group, title: &str, heading: &str, line: &StatLine) -> Option<AnyView> {
    let rows = group
        .fields()
        .iter()
        .filter(|(key, _)| line.stats.contains_key(*key))
        .map(|&(key, label)| DetailRow {
            label: label.into(),
            values: vec![stat_value(Some(line), key).into()],
            hint: stat_hint(key),
        })
        .collect();
    detail_table(title, &[heading], rows)
}

fn year_details(season: &Season) -> impl IntoView + use<> {
    let mut tables = Vec::new();
    let mut splits = Vec::new();
    let mut show_splits = false;
    for ((group, position), lines) in season {
        let title = if position.is_empty() {
            group.title().to_string()
        } else {
            format!("{} · {position}", group.title())
        };
        let total = overview(lines);
        if let Some(line) = total {
            tables.extend(line_table(*group, &title, line.team_name(), line));
        }
        if lines.len() > 1 {
            show_splits |= total.is_none();
            splits.extend(
                lines
                    .iter()
                    .filter(|line| line.team != ALL_TEAMS)
                    .filter_map(|line| {
                        let title = format!("{title} · {}", line.team_name());
                        line_table(*group, &title, "Value", line)
                    }),
            );
        }
    }
    view! {
        <div class="stat-groups">{tables}</div>
        {(!splits.is_empty()).then(|| view! {
            <details open=show_splits>
                <summary>"Team splits"</summary>
                <div class="stat-groups">{splits}</div>
            </details>
        })}
    }
}

fn history_team<'a>(season: &'a Season, fields: &[Highlight]) -> &'a str {
    let mut teams = season
        .iter()
        .filter(|((group, _), _)| fields.is_empty() || fields.iter().any(|field| field.0 == *group))
        .map(|(_, lines)| overview(lines).map_or("Team splits", |line| line.team.as_str()))
        .filter(|team| !team.is_empty());
    match teams.next() {
        Some(team) if teams.all(|other| other == team) => team,
        Some(_) => "Multiple teams",
        None => "",
    }
}

pub(super) fn mlb_player_stats(tables: Vec<PlayerProfileTable>, position: &str) -> AnyView {
    let seasons = seasons(tables);
    let has_group = |group| {
        seasons
            .values()
            .any(|season| season.contains_key(&(group, String::new())))
    };
    let hitting = has_group(Group::Hitting);
    let pitching = has_group(Group::Pitching);
    let history_fields = match (hitting, pitching, position) {
        (true, true, "Two-Way Player") => TWO_WAY_HISTORY,
        (_, true, "Pitcher") | (false, true, _) => PITCHING,
        (true, _, _) => HITTING,
        _ => &[],
    };
    let mut seasons = seasons.into_iter().peekable();
    let Some((Reverse(latest), season)) = seasons.peek() else {
        return view! { <p class="empty">"No stats available."</p> }.into_any();
    };
    let title = format!("{latest} regular season");
    let latest_fields = if hitting && pitching && position == "Two-Way Player" {
        [HITTING, PITCHING].concat()
    } else {
        history_fields.to_vec()
    };
    let latest_highlights = latest_fields
        .into_iter()
        .filter(|(group, _, _)| season.contains_key(&(*group, String::new())))
        .map(|(group, key, label)| {
            let label = match stat_hint(key) {
                Some(hint) => view! { <abbr title=hint>{label}</abbr> }.into_any(),
                None => label.into_any(),
            };
            (label, highlight_value(season, group, key))
        })
        .collect::<Vec<_>>();
    let latest_details = year_details(season);

    let columns = history_fields
        .iter()
        .map(|&(_, key, label)| (key, stat_hint(key).unwrap_or(label)))
        .collect::<Vec<_>>();
    let rows = seasons.map(|(Reverse(year), season)| HistoryRow {
        year,
        team: history_team(&season, history_fields).to_string(),
        values: history_fields
            .iter()
            .map(|&(group, key, _)| highlight_value(&season, group, key))
            .collect(),
        details: season,
    });
    view! {
        <section class="detail-section seasonal-player-stats">
            <h2>{title}</h2>
            {(!latest_highlights.is_empty()).then(|| stat_highlights(latest_highlights))}
            <section class="season-stats">
                <h2>"Season stats"</h2>
                {latest_details}
            </section>
            {season_history("Season history, regular season", &columns, rows, |season| year_details(season).into_any())}
        </section>
    }
    .into_any()
}
