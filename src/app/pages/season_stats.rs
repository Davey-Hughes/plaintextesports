//! Compact stat views shared by seasonal player profiles.
use leptos::prelude::*;

pub(super) struct DetailRow {
    pub label: String,
    pub values: Vec<String>,
    pub hint: Option<&'static str>,
}

pub(super) fn stat_table(
    title: &str,
    headings: &[&str],
    rows: Vec<DetailRow>,
) -> impl IntoView + use<> {
    let title = title.to_string();
    let headings = headings
        .iter()
        .map(|h| view! { <th scope="col">{(*h).to_string()}</th> })
        .collect_view();
    let rows = rows
        .into_iter()
        .map(|row| {
            let values = row
                .values
                .into_iter()
                .map(|value| view! { <td>{value}</td> })
                .collect_view();
            view! { <tr><th scope="row" title=row.hint>{row.label}</th>{values}</tr> }
        })
        .collect_view();
    view! {
        <table class="stat-table" aria-label=title>
            <thead><tr><th scope="col">"Stat"</th>{headings}</tr></thead>
            <tbody>{rows}</tbody>
        </table>
    }
}

pub(super) fn detail_table(
    title: &str,
    headings: &[&str],
    rows: Vec<DetailRow>,
) -> Option<AnyView> {
    (!rows.is_empty()).then(|| {
        view! {
            <section class="stat-group">
                <h3>{title.to_string()}</h3>
                {stat_table(title, headings, rows)}
            </section>
        }
        .into_any()
    })
}

pub(super) fn stat_highlights(
    stats: impl IntoIterator<Item = (impl IntoView, String)>,
) -> impl IntoView {
    view! {
        <dl class="stat-highlights">
            {stats.into_iter().map(|(label, value)| view! {
                <div><dt>{label}</dt><dd>{value}</dd></div>
            }).collect_view()}
        </dl>
    }
}

pub(super) struct HistoryRow<T> {
    pub year: String,
    pub team: String,
    pub values: Vec<String>,
    pub details: T,
}

pub(super) fn season_history<T: Send + Sync + 'static>(
    label: &'static str,
    columns: &[(&str, &str)],
    rows: impl IntoIterator<Item = HistoryRow<T>>,
    year_details: fn(&T) -> AnyView,
) -> AnyView {
    let open_season = RwSignal::new(None::<usize>);
    let colspan = (columns.len() + 1).to_string();
    let columns = columns
        .iter()
        .map(|(key, title)| view! { <th scope="col"><abbr title=title.to_string()>{key.to_string()}</abbr></th> })
        .collect_view();
    let history = rows
        .into_iter()
        .enumerate()
        .map(
            |(
                index,
                HistoryRow {
                    year,
                    team,
                    values,
                    details,
                },
            )| {
                let expanded = move || open_season.get() == Some(index);
                let values = values
                    .into_iter()
                    .map(|value| view! { <td>{value}</td> })
                    .collect_view();
                let details = StoredValue::new(details);
                let colspan = colspan.clone();
                view! {
                    <tr>
                        <th scope="row">
                            <button type="button" class="history-season"
                                aria-expanded=move || if expanded() { "true" } else { "false" }
                                on:click=move |_| open_season.update(|open| {
                                    *open = (*open != Some(index)).then_some(index);
                                })>
                                {year} " "
                                {(!team.is_empty()).then(|| view! { <small>{team}</small> })}
                            </button>
                        </th>
                        {values}
                    </tr>
                    {move || expanded().then(|| view! {
                        <tr>
                            <td class="history-detail" colspan=colspan.clone()>
                                {details.with_value(year_details)}
                            </td>
                        </tr>
                    })}
                }
            },
        )
        .collect_view();
    view! {
        <section class="season-history">
            <h2>"Season history"</h2>
            <table class="stat-table history-table" aria-label=label>
                <thead><tr><th scope="col">"Season"</th>{columns}</tr></thead>
                <tbody>{history}</tbody>
            </table>
        </section>
    }
    .into_any()
}
