//! Compact NFL season stats grouped by the type of play.
use super::season_stats::{DetailRow, HistoryRow, detail_table, season_history, stat_highlights};
use crate::types::{ALL_TEAMS, PlayerProfileTable};
use leptos::prelude::*;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;

// Provider key, history heading, and headline label.
type Headlines = &'static [(&'static str, &'static str, &'static str)];

fn headlines(group: &str) -> Headlines {
    match group {
        "Passing" => &[
            ("YDS", "YDS", "Pass yards"),
            ("TD", "TD", "Pass TDs"),
            ("RTG", "RTG", "Pass rating"),
        ],
        "Rushing" => &[
            ("YDS", "YDS", "Rush yards"),
            ("TD", "TD", "Rush TDs"),
            ("AVG", "AVG", "Yds/carry"),
        ],
        "Receiving" => &[
            ("REC", "REC", "Receptions"),
            ("YDS", "YDS", "Rec. yards"),
            ("TD", "TD", "Rec. TDs"),
        ],
        "Defense" => &[
            ("TOT", "TKL", "Tackles"),
            ("SACK", "SACK", "Sacks"),
            ("INT", "INT", "INTs"),
        ],
        "Kicking" => &[
            ("FG", "FG", "Field goals"),
            ("FG%", "FG%", "Field goal %"),
            ("PTS", "PTS", "Kicking pts"),
        ],
        "Punting" => &[
            ("PUNTS", "P", "Punts"),
            ("NET", "NET", "Net avg."),
            ("IN20", "IN20", "Inside 20"),
        ],
        _ => &[],
    }
}

fn preferred_group(position: &str) -> &str {
    match position {
        "Quarterback" => "Passing",
        "Running Back" | "Fullback" => "Rushing",
        "Wide Receiver" | "Tight End" => "Receiving",
        "Place Kicker" | "Kicker" => "Kicking",
        "Punter" => "Punting",
        "Cornerback" | "Safety" | "Defensive End" | "Defensive Tackle" | "Linebacker" => "Defense",
        _ => "",
    }
}

struct StatLine {
    team: String,
    values: Vec<String>,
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

struct SeasonGroup {
    title: Arc<str>,
    labels: Arc<[String]>,
    lines: Vec<StatLine>,
}

impl SeasonGroup {
    fn overview(&self) -> Option<&StatLine> {
        match self.lines.as_slice() {
            [line] => Some(line),
            lines => lines.iter().find(|line| line.team == ALL_TEAMS),
        }
    }

    fn value(&self, key: &str) -> &str {
        self.overview()
            .and_then(|line| {
                let index = self.labels.iter().position(|label| label == key)?;
                line.values.get(index)
            })
            .map_or("—", |value| display_value(value))
    }
}

fn seasons(tables: Vec<PlayerProfileTable>) -> BTreeMap<Reverse<String>, Vec<SeasonGroup>> {
    let mut seasons = BTreeMap::<_, Vec<_>>::new();
    for table in tables {
        let title: Arc<str> = table.title.into();
        let labels: Arc<[String]> = table.columns.into_iter().skip(2).collect();
        let mut years = BTreeMap::<_, Vec<_>>::new();
        for row in table.rows {
            let mut row = row.into_iter();
            let (Some(year), Some(team)) = (row.next(), row.next()) else {
                continue;
            };
            years.entry(Reverse(year)).or_default().push(StatLine {
                team,
                values: row.collect(),
            });
        }
        for (year, lines) in years {
            seasons.entry(year).or_default().push(SeasonGroup {
                title: title.clone(),
                labels: labels.clone(),
                lines,
            });
        }
    }
    seasons
}

fn display_value(value: &str) -> &str {
    match value {
        "" | "-" | "--" => "—",
        value => value,
    }
}

fn stat_label<'a>(group: &str, key: &'a str) -> &'a str {
    match (group, key) {
        ("Passing", "SACK") => "Sacks taken",
        ("Passing", "INT") => "INTs thrown",
        ("Punting", "ATT") => "Punt returns",
        ("Scoring", "PASS") => "Pass TDs",
        ("Scoring", "RUSH") => "Rush TDs",
        ("Scoring", "REC") => "Rec. TDs",
        ("Scoring", "RET") => "Return TDs",
        ("Scoring", "2PT") => "2-pt conv.",
        ("Scoring", "PAT") => "Extra points",
        (_, "GP") => "Games",
        (_, "CMP") => "Completions",
        (_, "ATT") => "Attempts",
        (_, "CMP%") => "Completion %",
        (_, "YDS") => "Yards",
        (_, "AVG") => "Average",
        (_, "LNG") => "Longest",
        (_, "RTG") => "Passer rating",
        (_, "CAR") => "Carries",
        (_, "FD") => "First downs",
        (_, "FUM") => "Fumbles",
        (_, "LST") => "Fumbles lost",
        (_, "REC") => "Receptions",
        (_, "TGTS") => "Targets",
        (_, "TOT") => "Tackles",
        (_, "SOLO") => "Solo tackles",
        (_, "AST") => "Assists",
        (_, "SACK") => "Sacks",
        (_, "INT") => "Interceptions",
        (_, "FF") => "Forced fumbles",
        (_, "FR") => "Fumble recoveries",
        (_, "Fumbles Recovered Yards") => "Fumble ret. yds",
        (_, "Interception Yards") => "INT return yds",
        (_, "PD") => "Passes defended",
        (_, "FG") => "Field goals",
        (_, "FG%") => "Field goal %",
        (_, "XPM") => "Extra pts made",
        (_, "XPA") => "Extra pts att.",
        (_, "PTS") => "Points",
        (_, "PUNTS") => "Punts",
        (_, "NET") => "Net avg.",
        (_, "IN20") => "Inside 20",
        (_, "Gross Average Punt Yards") => "Gross avg.",
        (_, "Average Punt Return Yards") => "Punt ret. avg.",
        (_, key) => key,
    }
}

fn stat_hint(group: &str, key: &str) -> Option<&'static str> {
    match (group, key) {
        ("Kicking", "FG" | "1-19" | "20-29" | "30-39" | "40-49" | "50+") => Some("Made–attempted"),
        ("Passing", "QBR") => Some("ESPN Total Quarterback Rating"),
        ("Passing", "RTG") => Some("Passer rating"),
        ("Rushing", "AVG") => Some("Yards per carry"),
        ("Defense", "INT") => Some("Interceptions"),
        _ => None,
    }
}

fn group_table(
    group: &SeasonGroup,
    title: &str,
    heading: &str,
    line: &StatLine,
) -> Option<AnyView> {
    let rows = group
        .labels
        .iter()
        .zip(&line.values)
        .map(|(key, value)| DetailRow {
            label: stat_label(&group.title, key).into(),
            values: vec![display_value(value).into()],
            hint: stat_hint(&group.title, key),
        })
        .collect();
    detail_table(title, &[heading], rows)
}

fn year_details(groups: &[SeasonGroup]) -> AnyView {
    let mut tables = Vec::new();
    let mut splits = Vec::new();
    let mut show_splits = false;
    for group in groups {
        let total = group.overview();
        if let Some(line) = total {
            tables.extend(group_table(group, &group.title, line.team_name(), line));
        }
        if group.lines.len() > 1 {
            show_splits |= total.is_none();
            splits.extend(
                group
                    .lines
                    .iter()
                    .filter(|line| line.team != ALL_TEAMS)
                    .filter_map(|line| {
                        let title = format!("{} · {}", group.title, line.team_name());
                        group_table(group, &title, "Value", line)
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
    .into_any()
}

fn summary_stats(tables: Vec<PlayerProfileTable>) -> AnyView {
    if tables.is_empty() {
        return view! { <p class="empty">"No stats available."</p> }.into_any();
    }
    view! {
        <section class="detail-section seasonal-player-stats">
            {tables.into_iter().map(|table| view! {
                <h2>{table.title}</h2>
                {table.rows.into_iter().map(|row| {
                    stat_highlights(table.columns.iter().zip(row).map(|(key, value)| {
                        (stat_label("", key).to_string(), display_value(&value).to_string())
                    }).collect::<Vec<_>>())
                }).collect_view()}
            }).collect_view()}
        </section>
    }
    .into_any()
}

fn history_team<'a>(groups: &'a [SeasonGroup], primary: Option<&'a SeasonGroup>) -> &'a str {
    if let Some(group) = primary {
        return group
            .overview()
            .map_or("Team splits", |line| line.team.as_str());
    }
    let mut teams = groups
        .iter()
        .flat_map(|group| &group.lines)
        .map(|line| line.team.as_str())
        .filter(|team| !team.is_empty());
    let first = teams.next().unwrap_or_default();
    if teams.all(|team| team == first) {
        first
    } else {
        ""
    }
}

pub(super) fn nfl_player_stats(tables: Vec<PlayerProfileTable>, position: &str) -> AnyView {
    let (tables, summary) = tables.into_iter().partition(|t| {
        matches!(t.columns.as_slice(), [season, team, ..] if season == "Season" && team == "Team")
    });
    let seasons = seasons(tables);
    let preferred = preferred_group(position);
    let mut groups = seasons.values().flatten();
    let history_group = if groups
        .clone()
        .any(|group| group.title.as_ref() == preferred)
    {
        preferred.to_string()
    } else {
        groups
            .find(|group| !headlines(&group.title).is_empty())
            .map_or_else(String::new, |group| group.title.to_string())
    };
    let fields = headlines(&history_group);
    let mut seasons = seasons.into_iter().peekable();
    let Some((Reverse(latest), groups)) = seasons.peek() else {
        return summary_stats(summary);
    };
    let title = format!("{latest} regular season");
    let latest_group = groups
        .iter()
        .find(|group| *group.title == history_group)
        .or_else(|| {
            groups
                .iter()
                .find(|group| !headlines(&group.title).is_empty())
        });
    let last_team = latest_group
        .and_then(SeasonGroup::overview)
        .map(|line| line.team.clone())
        .filter(|team| !team.is_empty());
    let highlights = latest_group.map(|group| {
        stat_highlights(
            headlines(&group.title)
                .iter()
                .map(|&(key, _, label)| {
                    let label = match stat_hint(&group.title, key) {
                        Some(hint) => view! { <abbr title=hint>{label}</abbr> }.into_any(),
                        None => label.into_any(),
                    };
                    (label, group.value(key).to_string())
                })
                .collect::<Vec<_>>(),
        )
    });
    let details = year_details(groups);
    let columns = fields
        .iter()
        .map(|&(field, key, label)| (key, stat_hint(&history_group, field).unwrap_or(label)))
        .collect::<Vec<_>>();
    let rows = seasons.map(|(Reverse(year), groups)| {
        let group = groups.iter().find(|group| *group.title == history_group);
        HistoryRow {
            year,
            team: history_team(&groups, group).into(),
            values: fields
                .iter()
                .map(|&(key, _, _)| group.map_or("—", |group| group.value(key)).into())
                .collect(),
            details: groups,
        }
    });
    view! {
        <section class="detail-section seasonal-player-stats">
            <h2>{title}</h2>
            {last_team.map(|team| view! { <p class="stats-team">{team}</p> })}
            {highlights}
            <section class="season-stats">
                <h2>"Season stats"</h2>
                {details}
            </section>
            {season_history("Season history, regular season", &columns, rows, |groups| year_details(groups))}
        </section>
    }
    .into_any()
}
