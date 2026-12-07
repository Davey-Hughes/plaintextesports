//! Soccer competition stats and recent domestic league history.
use super::season_stats::{DetailRow, HistoryRow, detail_table, season_history, stat_highlights};
use crate::types::PlayerProfileTable;
use leptos::prelude::*;
use std::collections::BTreeMap;

const GROUPS: [&str; 7] = [
    "Appearances",
    "Attack",
    "Passing",
    "Defense",
    "Goalkeeping",
    "Discipline",
    "Other stats",
];
const OUTFIELD: &[(&str, &str)] = &[("G", "Goals"), ("A", "Assists"), ("SHOT", "Shots")];
const KEEPING: &[(&str, &str)] = &[
    ("SV", "Saves"),
    ("CS", "Clean sheets"),
    ("GA", "Goals conceded"),
];

fn appearance_rows(value: &str) -> Vec<DetailRow> {
    let counts = value
        .strip_suffix(')')
        .and_then(|value| value.split_once(" ("))
        .filter(|(starts, subs)| starts.parse::<u32>().is_ok() && subs.parse::<u32>().is_ok());
    let rows = match counts {
        Some((starts, subs)) => vec![
            ("Starts", starts, None),
            ("Sub apps.", subs, Some("Substitute appearances")),
        ],
        None => vec![("Starts (sub)", value, None)],
    };
    rows.into_iter()
        .map(|(label, value, hint)| DetailRow {
            label: label.into(),
            values: vec![value.into()],
            hint,
        })
        .collect()
}

fn detail_label(key: &str) -> (&'static str, &str) {
    match key {
        "APP" => ("Appearances", "Matches"),
        "STRT" => ("Appearances", "Starts"),
        "SUB" => ("Appearances", "Sub apps."),
        "MIN" => ("Appearances", "Minutes"),
        "SOG" => ("Attack", "Shots on target"),
        "PKG" => ("Attack", "Penalty goals"),
        "BCC" => ("Attack", "Big chances"),
        "OFF" => ("Attack", "Offsides"),
        "PASS" => ("Passing", "Passes"),
        "AC.PASS" => ("Passing", "Completed"),
        "TKA" => ("Defense", "Tackles attempted"),
        "TKL" => ("Defense", "Tackles won"),
        "INT" => ("Defense", "Interceptions"),
        "CLR" => ("Defense", "Clearances"),
        "REC" => ("Defense", "Recoveries"),
        "SHBLK" => ("Defense", "Shots blocked"),
        "SHF" => ("Goalkeeping", "Shots faced"),
        "PKS" => ("Goalkeeping", "Penalties saved"),
        "CC" => ("Goalkeeping", "Crosses claimed"),
        "FC" => ("Discipline", "Fouls committed"),
        "FA" => ("Discipline", "Fouls drawn"),
        "YC" => ("Discipline", "Yellow cards"),
        "RC" => ("Discipline", "Red cards"),
        _ => ("Other stats", key),
    }
}

fn available(value: &str) -> bool {
    !matches!(value.trim(), "" | "-" | "--" | "—")
}

fn competition_stats(columns: &[String], values: &[String]) -> Option<AnyView> {
    let mut highlights = Vec::new();
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (key, value) in columns.iter().zip(values) {
        // ESPN placeholders are missing data, even for starts and sub appearances.
        if !available(value) {
            continue;
        }
        let label = match key.as_str() {
            "G" => "Goals".into_any(),
            "A" => "Assists".into_any(),
            "SHOT" => "Shots".into_any(),
            "SV" => "Saves".into_any(),
            "CS" => "Clean sheets".into_any(),
            "GA" => view! { <abbr title="Goals conceded">"Conceded"</abbr> }.into_any(),
            "START (SUB)" => {
                groups
                    .entry("Appearances")
                    .or_default()
                    .extend(appearance_rows(value.trim()));
                continue;
            }
            _ => {
                let (group, label) = detail_label(key);
                groups.entry(group).or_default().push(DetailRow {
                    label: label.into(),
                    values: vec![value.clone()],
                    hint: match key.as_str() {
                        "SUB" => Some("Substitute appearances"),
                        "BCC" => Some("Big chances created"),
                        _ => None,
                    },
                });
                continue;
            }
        };
        highlights.push((label, value.clone()));
    }
    if highlights.is_empty() && groups.is_empty() {
        return None;
    }
    let tables = GROUPS
        .into_iter()
        .filter_map(|title| detail_table(title, &["Season"], groups.remove(title)?))
        .collect_view();
    Some(
        view! {
            {(!highlights.is_empty()).then(|| stat_highlights(highlights))}
            <div class="stat-groups">{tables}</div>
        }
        .into_any(),
    )
}

fn competition_details(table: &PlayerProfileTable) -> AnyView {
    let rows = table
        .rows
        .iter()
        .filter_map(|row| competition_stats(&table.columns, row))
        .collect_view();
    view! { {rows} }.into_any()
}

pub(super) fn soccer_player_stats(
    mut tables: Vec<PlayerProfileTable>,
    goalkeeper: bool,
) -> AnyView {
    tables.retain(|table| {
        table.rows.iter().any(|row| {
            table
                .columns
                .iter()
                .zip(row)
                .any(|(_, value)| available(value))
        })
    });
    let Some(latest) = tables.first() else {
        return view! { <p class="empty">"No stats available."</p> }.into_any();
    };
    let title = latest.title.clone();
    let details = competition_details(latest);
    let history = (tables.len() > 1).then(|| {
        let columns = if goalkeeper { KEEPING } else { OUTFIELD };
        let rows = tables.into_iter().map(|table| HistoryRow {
            year: table.title.clone(),
            team: String::new(),
            values: columns
                .iter()
                .map(|(key, _)| {
                    table
                        .columns
                        .iter()
                        .position(|column| column == key)
                        .and_then(|index| table.rows.first()?.get(index))
                        .filter(|value| available(value))
                        .map_or_else(|| "—".into(), String::clone)
                })
                .collect(),
            details: table,
        });
        season_history(
            "Season history, domestic leagues",
            columns,
            rows,
            competition_details,
        )
    });
    view! {
        <div class="seasonal-player-stats">
            <section class="detail-section">
                <h2>{title}</h2>
                {details}
                {history}
            </section>
        </div>
    }
    .into_any()
}
