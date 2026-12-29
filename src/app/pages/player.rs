//! A player's season statistics or their results at a TFT tournament.
use super::mlb_player::mlb_player_stats;
use super::nba_player::nba_player_stats;
use super::nfl_player::nfl_player_stats;
use super::nhl_player::nhl_player_stats;
use super::soccer_player::soccer_player_stats;
use crate::app::eager::IntoEagerAny;
use crate::app::prelude::*;
use leptos::prelude::*;
use leptos_meta::Title;
use leptos_router::{components::A, hooks::use_params, params::Params};

#[derive(Clone, PartialEq, Params)]
struct PlayerParams {
    league: String,
    id: String,
    participant: Option<String>,
}

#[component]
pub(crate) fn PlayerPage() -> impl IntoView {
    let params = use_params::<PlayerParams>();
    let profile = json_resource(
        move || params.get().ok(),
        |p| async move {
            match p {
                Some(p) => get_player_profile(p.league, p.id, p.participant).await,
                None => Ok(None),
            }
        },
    );
    let sport_mode = use_context::<SportMode>().expect("sport mode context").0;
    Effect::new(move |_| {
        if let Ok(p) = params.get() {
            sport_mode.set(p.league != "tft");
        }
    });
    view! {
        <article class="detail player-profile">
            <A href="/">"← schedule"</A>
            <Suspense fallback=|| view! { <p class="loading">"loading player stats…"</p> }>
                {move || Suspend::new(async move {
                    match profile.await {
                        Ok(Some(player)) => player_profile_view(player).into_any(),
                        Ok(None) => view! { <p class="empty">"Player stats not available."</p> }.into_any(),
                        Err(_) => view! { <p class="error">"Could not load player stats."</p> }.into_any(),
                    }
                })}
            </Suspense>
        </article>
    }
}

fn player_profile_view(profile: PlayerProfile) -> impl IntoView {
    let stats = if profile.tables.is_empty() {
        view! { <p class="empty">"No stats available."</p> }.into_any()
    } else if profile.sport == Sport::Nba {
        nba_player_stats(profile.tables)
    } else if profile.sport == Sport::Nhl {
        nhl_player_stats(profile.tables, profile.subtitle == "G")
    } else if profile.sport == Sport::Mlb {
        mlb_player_stats(profile.tables, &profile.subtitle)
    } else if profile.sport == Sport::Nfl {
        nfl_player_stats(profile.tables, &profile.subtitle)
    } else if profile.sport == Sport::Soccer {
        soccer_player_stats(profile.tables, profile.subtitle == "Goalkeeper")
    } else {
        player_tables(profile.tables).into_eager_any()
    };
    let team = (!profile.team.is_empty()).then(|| {
        let link = team_link(profile.sport, profile.team.clone(), &profile.team);
        view! { " · " {link} }
    });
    let subtitle = (!profile.subtitle.is_empty()).then(|| format!(" · {}", profile.subtitle));
    view! {
        <Title text=profile.name.clone() />
        <h1 class="detail-title">{profile.name}</h1>
        <p class="detail-meta"><span>{profile.league}{team}{subtitle}</span></p>
        {stats}
    }
}

fn player_tables(tables: Vec<PlayerProfileTable>) -> impl IntoView {
    tables
        .into_iter()
        .map(|table| {
            let headers = table
                .columns
                .into_iter()
                .map(|column| view! { <th scope="col">{column}</th> })
                .collect_view();
            let rows = table
                .rows
                .into_iter()
                .map(|row| {
                    let cells = row
                        .into_iter()
                        .map(|value| view! { <td>{value}</td> })
                        .collect_view();
                    view! { <tr>{cells}</tr> }
                })
                .collect_view();
            view! {
                <section class="detail-section">
                    <h2 class="section-title">{table.title}</h2>
                    <div class="ps-wrap">
                        <table class="player-stats">
                            <thead><tr>{headers}</tr></thead>
                            <tbody>{rows}</tbody>
                        </table>
                    </div>
                </section>
            }
        })
        .collect_view()
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;

    fn render_profile(sport: Sport, position: &str, tables: Vec<PlayerProfileTable>) -> String {
        Owner::new().with(|| {
            leptos_meta::provide_meta_context();
            player_profile_view(PlayerProfile {
                sport,
                name: "Test Player".into(),
                league: sport.label().into(),
                team: String::new(),
                subtitle: position.into(),
                tables,
            })
            .to_html()
        })
    }

    fn stats(title: &str, columns: &[&str], rows: &[&[&str]]) -> PlayerProfileTable {
        PlayerProfileTable {
            title: title.into(),
            columns: ["Season", "Team"]
                .into_iter()
                .chain(columns.iter().copied())
                .map(String::from)
                .collect(),
            rows: rows
                .iter()
                .map(|row| row.iter().copied().map(String::from).collect())
                .collect(),
        }
    }

    #[test]
    fn nba_player_history_keeps_per_game_headers_and_omits_unavailable_totals() {
        let html = render_profile(
            Sport::Nba,
            "Guard",
            vec![stats(
                "Regular Season Averages",
                &["PTS", "REB", "AST"],
                &[
                    &["2025–26", "Boston Celtics", "22.5", "5.0", "4.1"],
                    &["2024–25", "Boston Celtics", "18.6", "4.1", "3.1"],
                    &["2024–25", "Chicago Bulls", "16.4", "3.0", "2.9"],
                ],
            )],
        );
        let (_, history) = html.split_once("Season history").unwrap();
        assert!(history.contains("aria-label=\"Season history, per game\""));
        assert!(history.contains("title=\"Points per game\">PTS</abbr>"));
        assert!(history.contains("title=\"Rebounds per game\">REB</abbr>"));
        assert!(history.contains("title=\"Assists per game\">AST</abbr>"));
        assert!(history.contains(">22.5</td><td>5.0</td><td>4.1</td>"));
        assert!(history.contains(">—</td><td>—</td><td>—</td>"));
        assert_eq!(history.matches("aria-expanded=\"false\"").count(), 2);
        assert!(!history.contains("history-detail"));
        assert!(!history.contains(">Chicago Bulls<"));
    }

    #[test]
    fn nhl_player_page_leads_with_latest_skater_stats_before_history() {
        let html = render_profile(
            Sport::Nhl,
            "C",
            vec![
                stats(
                    "Regular season",
                    &["GP", "G", "A", "PTS"],
                    &[
                        &["2023–24", "Edmonton Oilers", "76", "32", "100", "132"],
                        &["2024–25", "Edmonton Oilers", "67", "26", "74", "100"],
                    ],
                ),
                stats(
                    "Playoffs",
                    &["GP", "G", "A", "PTS"],
                    &[&["2023–24", "Edmonton Oilers", "25", "8", "34", "42"]],
                ),
            ],
        );
        let (latest, history) = html
            .split_once("Season history")
            .expect("a visible history section follows the latest season");
        assert!(latest.contains("2024–25 regular season"));
        assert!(latest.contains(">Goals</dt>") && latest.contains(">26</dd>"));
        assert!(latest.contains(">Scoring</h3>"));
        assert!(!latest.contains(">Playoffs</th>"));
        assert!(history.contains("<small>Regular season</small></h2>"));
        assert!(history.contains("aria-label=\"Season history, regular season\""));
        assert!(history.find("2024–25").unwrap() < history.find("2023–24").unwrap());
        assert_eq!(history.matches("aria-expanded=\"false\"").count(), 2);
        assert!(!history.contains("history-detail"));
    }

    #[test]
    fn nhl_player_page_keeps_goalie_rates_and_stages_distinct() {
        let html = render_profile(
            Sport::Nhl,
            "G",
            vec![
                stats(
                    "Regular season",
                    &["W", "SO", "SV%", "GAA"],
                    &[&["2024–25", "Winnipeg Jets", "47", "0", "0.924613", "2.07891"]],
                ),
                stats(
                    "Playoffs",
                    &["W", "SO", "SV%", "GAA"],
                    &[&["2024–25", "Winnipeg Jets", "6", "", "0.86621", "3.08511"]],
                ),
            ],
        );
        assert!(html.contains(">Wins</dt>") && html.contains(">47</dd>"));
        assert!(html.contains(">.925</dd>") && html.contains(">2.08</dd>"));
        assert!(html.contains(">Regular season</th>") && html.contains(">Playoffs</th>"));
        assert!(html.contains(">.866</td>") && html.contains(">3.09</td>"));
        assert!(html.contains(">0</td><td>—</td>"));
        assert!(!html.contains(">Goals</dt>"));
    }

    #[test]
    fn nhl_player_page_does_not_present_one_team_stint_as_a_season_total() {
        let html = render_profile(
            Sport::Nhl,
            "R",
            vec![
                stats(
                    "Regular season",
                    &["G", "A", "PTS"],
                    &[
                        &["2022–23", "Chicago Blackhawks", "16", "29", "45"],
                        &["2022–23", "New York Rangers", "5", "7", "12"],
                    ],
                ),
                stats(
                    "Playoffs",
                    &["G", "A", "PTS"],
                    &[&["2022–23", "New York Rangers", "1", "5", "6"]],
                ),
            ],
        );
        assert_eq!(html.matches(">—</dd>").count(), 3);
        assert!(html.contains(">Team splits</summary>"));
        assert!(html.contains(">Chicago Blackhawks</h4>"));
        assert!(html.contains(">New York Rangers</h4>"));
        assert!(html.contains(">16</td>") && html.contains(">45</td>"));
        assert!(html.contains(">5</td>") && html.contains(">12</td>"));
        assert!(html.contains(">Playoffs · New York Rangers</p>"));
        assert_eq!(html.matches("aria-expanded=\"false\"").count(), 1);
    }

    #[test]
    fn nhl_player_page_labels_a_playoff_only_summary() {
        let html = render_profile(
            Sport::Nhl,
            "D",
            vec![stats(
                "Playoffs",
                &["G", "A", "PTS"],
                &[&["2024–25", "Dallas Stars", "3", "2", "5"]],
            )],
        );
        let (latest, history) = html.split_once("Season history").unwrap();
        assert!(latest.contains("2024–25 playoffs") && latest.contains(">5</dd>"));
        assert!(latest.contains(">Playoffs · Dallas Stars</p>"));
        assert!(history.contains("Playoffs only") && history.contains(">—</td>"));
    }

    #[test]
    fn mlb_player_page_shows_both_roles_and_each_fielding_position() {
        let html = render_profile(
            Sport::Mlb,
            "Two-Way Player",
            vec![
                stats(
                    "Hitting",
                    &["AVG", "HR", "OPS"],
                    &[
                        &["2024", "Los Angeles Dodgers", ".310", "54", "1.036"],
                        &["2026", "Los Angeles Dodgers", ".275", "30", ".889"],
                    ],
                ),
                stats(
                    "Pitching",
                    &["IP", "ERA", "K"],
                    &[&["2026", "Los Angeles Dodgers", "85.2", "1.79", "95"]],
                ),
                stats(
                    "Fielding",
                    &["Pos", "G"],
                    &[
                        &["2026", "Los Angeles Dodgers", "P", "14"],
                        &["2026", "Los Angeles Dodgers", "DH", "134"],
                    ],
                ),
            ],
        );
        let (latest, history) = html.split_once("Season history").unwrap();
        assert!(latest.contains("2026 regular season"));
        assert!(latest.contains(">30</dd>") && latest.contains(">1.79</dd>"));
        assert!(latest.contains(">Hitting</h3>") && latest.contains(">Pitching</h3>"));
        assert!(latest.contains(">Fielding · P</h3>") && latest.contains(">Fielding · DH</h3>"));
        assert!(latest.contains(">85.2</td>"));
        assert!(history.find("2026").unwrap() < history.find("2024").unwrap());
        assert_eq!(history.matches("aria-expanded=\"false\"").count(), 2);
        assert!(history.contains(">54</td><td>1.036</td><td>—</td>"));
    }

    #[test]
    fn mlb_player_page_keeps_pitching_as_the_pitchers_history() {
        let html = render_profile(
            Sport::Mlb,
            "Pitcher",
            vec![
                stats("Hitting", &["HR"], &[&["2015", "Pittsburgh Pirates", "0"]]),
                stats(
                    "Pitching",
                    &["ERA", "K", "WHIP"],
                    &[
                        &["2015", "Pittsburgh Pirates", "2.60", "202", "1.09"],
                        &["2023", "New York Yankees", "2.63", "222", "0.98"],
                    ],
                ),
            ],
        );
        let (latest, history) = html.split_once("Season history").unwrap();
        assert!(latest.contains(">2.63</dd>") && latest.contains(">222</dd>"));
        assert!(latest.contains(">Strikeouts</th><td>222</td>"));
        assert!(history.contains(">2.60</td><td>202</td><td>1.09</td>"));
        assert!(!history.contains(">HR</abbr>"));
    }

    #[test]
    fn mlb_player_page_keeps_combined_hitting_and_team_splits() {
        let html = render_profile(
            Sport::Mlb,
            "Outfielder",
            vec![
                stats(
                    "Hitting",
                    &["AVG", "HR", "OPS"],
                    &[
                        &["2022", "San Diego Padres", ".236", "6", ".778"],
                        &["2022", "All teams", ".242", "27", ".853"],
                        &["2022", "Washington Nationals", ".246", "21", ".893"],
                    ],
                ),
                stats(
                    "Fielding",
                    &["Pos", "G", "FPCT"],
                    &[
                        &["2022", "San Diego Padres", "RF", "52", ".991"],
                        &["2022", "All teams", "RF", "151", ".990"],
                        &["2022", "Washington Nationals", "RF", "99", ".990"],
                        &["2022", "Washington Nationals", "DH", "1", ".000"],
                    ],
                ),
            ],
        );
        let (latest, history) = html.split_once("Season history").unwrap();
        assert!(latest.contains(">.853</dd>") && latest.contains(">27</dd>"));
        assert!(latest.contains(">Team splits</summary>"));
        assert!(latest.contains(">Hitting · San Diego Padres</h3>"));
        assert!(latest.contains(">Hitting · Washington Nationals</h3>"));
        assert!(latest.contains(">Fielding · RF</h3>") && latest.contains(">151</td>"));
        assert!(latest.contains(">Fielding · DH</h3>") && latest.contains(">.000</td>"));
        assert_eq!(history.matches("aria-expanded=\"false\"").count(), 1);
        assert!(history.contains(">.242</td><td>27</td><td>.853</td>"));
    }

    #[test]
    fn mlb_player_page_does_not_substitute_a_pitching_stint_for_totals() {
        let html = render_profile(
            Sport::Mlb,
            "Pitcher",
            vec![stats(
                "Pitching",
                &["ERA", "K", "WHIP"],
                &[
                    &["2022", "Milwaukee Brewers", "4.24", "59", "1.12"],
                    &["2022", "San Diego Padres", "7.31", "22", "1.63"],
                ],
            )],
        );
        let (latest, history) = html.split_once("Season history").unwrap();
        assert_eq!(latest.matches(">—</dd>").count(), 3);
        assert!(latest.contains(">4.24</td>") && latest.contains(">7.31</td>"));
        assert!(history.contains(">—</td><td>—</td><td>—</td>"));
    }

    #[test]
    fn mlb_player_page_attributes_pitching_stats_to_the_pitching_team() {
        let html = render_profile(
            Sport::Mlb,
            "Pitcher",
            vec![
                stats(
                    "Hitting",
                    &["HR"],
                    &[
                        &["2022", "Tampa Bay Rays", "5"],
                        &["2022", "Baltimore Orioles", "0"],
                        &["2022", "All teams", "5"],
                    ],
                ),
                stats(
                    "Pitching",
                    &["ERA", "K", "WHIP"],
                    &[&["2022", "Tampa Bay Rays", "18.00", "0", "2.75"]],
                ),
            ],
        );
        let (_, history) = html.split_once("Season history").unwrap();
        assert!(history.contains(">Tampa Bay Rays</small>"));
        assert!(!history.contains(">All teams</small>"));
    }

    #[test]
    fn nfl_player_page_highlights_quarterback_passing_and_keeps_rushing_inline() {
        let html = render_profile(
            Sport::Nfl,
            "Quarterback",
            vec![
                stats(
                    "Passing",
                    &["YDS", "TD", "RTG", "SACK"],
                    &[
                        &["2018", "KC", "5,097", "50", "113.8", "26"],
                        &["2019", "KC", "4,031", "26", "105.3", "17"],
                    ],
                ),
                stats("Rushing", &["YDS", "TD"], &[&["2019", "KC", "218", "2"]]),
            ],
        );
        let (latest, history) = html.split_once("Season history").unwrap();
        assert!(latest.contains("2019 regular season"));
        assert!(latest.contains(">4,031</dd>") && latest.contains(">105.3</dd>"));
        assert!(latest.contains(">Rushing</h3>") && latest.contains(">218</td>"));
        assert!(latest.contains(">Sacks taken</th><td>17</td>"));
        assert!(history.find("2019").unwrap() < history.find("2018").unwrap());
        assert!(history.contains(">4,031</td><td>26</td><td>105.3</td>"));
        assert_eq!(history.matches("aria-expanded=\"false\"").count(), 2);
    }

    #[test]
    fn nfl_player_page_uses_provider_totals_without_losing_team_stints() {
        let html = render_profile(
            Sport::Nfl,
            "Wide Receiver",
            vec![stats(
                "Receiving",
                &["REC", "YDS", "TD"],
                &[
                    &["2024", "LV", "18", "209", "1"],
                    &["2024", "NYJ", "67", "854", "7"],
                    &["2024", "All teams", "85", "1,063", "8"],
                    &["2023", "LV", "103", "1,144", "8"],
                ],
            )],
        );
        let (latest, history) = html.split_once("Season history").unwrap();
        assert!(latest.contains(">85</dd>") && latest.contains(">1,063</dd>"));
        assert!(latest.contains(">Team splits</summary>"));
        assert!(latest.contains(">Receiving · LV</h3>") && latest.contains(">209</td>"));
        assert!(latest.contains(">Receiving · NYJ</h3>") && latest.contains(">854</td>"));
        assert!(history.contains(">All teams</small>"));
        assert!(history.contains(">85</td><td>1,063</td><td>8</td>"));
    }

    #[test]
    fn nfl_player_page_never_uses_a_single_stint_as_a_combined_line() {
        let html = render_profile(
            Sport::Nfl,
            "Wide Receiver",
            vec![stats(
                "Receiving",
                &["REC", "YDS", "TD"],
                &[
                    &["2024", "LV", "18", "209", "1"],
                    &["2024", "NYJ", "67", "854", "7"],
                ],
            )],
        );
        let (latest, history) = html.split_once("Season history").unwrap();
        assert_eq!(latest.matches(">—</dd>").count(), 3);
        assert!(latest.contains(">209</td>") && latest.contains(">854</td>"));
        assert!(history.contains(">—</td><td>—</td><td>—</td>"));
    }

    #[test]
    fn nfl_player_page_preserves_distinct_defensive_yardage_stats() {
        let html = render_profile(
            Sport::Nfl,
            "Linebacker",
            vec![stats(
                "Defense",
                &[
                    "TOT",
                    "SACK",
                    "Fumbles Recovered Yards",
                    "INT",
                    "Interception Yards",
                ],
                &[&["2026", "PIT", "31", "8.5", "0", "1", "35"]],
            )],
        );
        let (latest, history) = html.split_once("Season history").unwrap();
        assert!(latest.contains(">31</dd>") && latest.contains(">8.5</dd>"));
        assert!(latest.contains(">Fumble ret. yds</th><td>0</td>"));
        assert!(latest.contains(">INT return yds</th><td>35</td>"));
        assert!(history.contains(">31</td><td>8.5</td><td>1</td>"));
    }

    #[test]
    fn nfl_player_page_keeps_the_bio_summary_when_season_history_is_missing() {
        let html = render_profile(
            Sport::Nfl,
            "Place Kicker",
            vec![PlayerProfileTable {
                title: "2026 regular season stats".into(),
                columns: vec!["FG".into(), "FG%".into()],
                rows: vec![vec!["18-19".into(), "94.7".into()]],
            }],
        );
        assert!(html.contains(">2026 regular season stats</h2>"));
        assert!(html.contains(">18-19</dd>") && html.contains(">94.7</dd>"));
        assert!(!html.contains("Season history"));
    }

    #[test]
    fn nfl_player_page_labels_overlapping_stats_by_category() {
        let html = render_profile(
            Sport::Nfl,
            "Punter",
            vec![
                stats("Punting", &["ATT"], &[&["2026", "LV", "18"]]),
                stats("Kicking", &["FG"], &[&["2026", "LV", "25-27"]]),
                stats("Scoring", &["REC", "FG"], &[&["2026", "LV", "8", "25"]]),
            ],
        );
        assert!(html.contains(">Punt returns</th><td>18</td>"));
        assert!(html.contains("title=\"Made–attempted\">Field goals</th><td>25-27</td>"));
        assert!(html.contains("<th scope=\"row\">Field goals</th><td>25</td>"));
        assert!(html.contains(">Rec. TDs</th><td>8</td>"));
        assert!(!html.contains(">Receptions</th><td>8</td>"));
    }

    #[test]
    fn nfl_player_page_keeps_team_for_a_year_with_only_supplemental_stats() {
        let html = render_profile(
            Sport::Nfl,
            "Guard",
            vec![
                stats("Defense", &["TOT"], &[&["2013", "MIA", "1"]]),
                stats(
                    "Returning",
                    &["Kick Return Yards"],
                    &[&["2014", "MIA", "6"]],
                ),
            ],
        );
        let (_, history) = html.split_once("Season history").unwrap();
        assert!(history.contains(">—</td><td>—</td><td>—</td>"));
        assert_eq!(history.matches(">MIA</small>").count(), 2);
    }

    fn soccer_summary(title: &str, columns: &[&str], row: &[&str]) -> PlayerProfileTable {
        PlayerProfileTable {
            title: title.into(),
            columns: columns.iter().copied().map(String::from).collect(),
            rows: vec![row.iter().copied().map(String::from).collect()],
        }
    }

    #[test]
    fn soccer_player_page_leads_with_the_competition_and_outfield_stats() {
        let html = render_profile(
            Sport::Soccer,
            "Forward",
            vec![soccer_summary(
                "2026-27 Premier League Stats",
                &["START (SUB)", "G", "A", "SHOT"],
                &["14 (0)", "12", "0", "48"],
            )],
        );
        assert!(html.contains(">2026-27 Premier League Stats</h2>"));
        assert!(html.contains(">Goals</dt><dd>12</dd>"));
        assert!(html.contains(">Assists</dt><dd>0</dd>"));
        assert!(html.contains(">Shots</dt><dd>48</dd>"));
        assert!(html.contains(">Starts</th><td>14</td>"));
        assert!(html.contains(">Sub apps.</th><td>0</td>"));
        assert!(!html.contains("Season history"));
    }

    #[test]
    fn soccer_player_page_uses_keeper_stats_and_keeps_any_other_stats() {
        let html = render_profile(
            Sport::Soccer,
            "Goalkeeper",
            vec![soccer_summary(
                "2026-27 LALIGA Stats",
                &["START (SUB)", "SV", "CS", "GA", "PKSV"],
                &["15 (0)", "42", "5", "13", "2"],
            )],
        );
        assert!(html.contains(">Saves</dt><dd>42</dd>"));
        assert!(html.contains(">Clean sheets</dt><dd>5</dd>"));
        assert!(html.contains(">Conceded</abbr></dt><dd>13</dd>"));
        assert!(html.contains(">PKSV</th><td>2</td>"));
        assert!(!html.contains(">Goals</dt>"));
    }

    #[test]
    fn soccer_player_page_keeps_nonstandard_appearances_and_omits_missing_highlights() {
        let html = render_profile(
            Sport::Soccer,
            "Midfielder",
            vec![soccer_summary(
                "Club competition stats",
                &["START (SUB)", "G", "A"],
                &["9 starts, 2 sub apps", "5", ""],
            )],
        );
        assert!(html.contains(">Goals</dt><dd>5</dd>"));
        assert!(html.contains(">Starts (sub)</th><td>9 starts, 2 sub apps</td>"));
        assert!(!html.contains(">Assists</dt>"));
    }

    #[test]
    fn soccer_player_page_uses_the_empty_state_for_placeholder_only_summaries() {
        let html = render_profile(
            Sport::Soccer,
            "Forward",
            vec![soccer_summary(
                "Club competition stats",
                &["START (SUB)", "G", "A", "SHOT"],
                &["—", "--", "", "-"],
            )],
        );
        assert!(html.contains(">No stats available.</p>"));
        assert!(!html.contains(">Club competition stats</h2>"));
    }

    #[test]
    fn soccer_player_page_groups_richer_stats_and_adds_expandable_history() {
        let html = render_profile(
            Sport::Soccer,
            "Forward",
            vec![
                soccer_summary(
                    "2026-27 English Premier League",
                    &[
                        "G", "A", "SHOT", "APP", "STRT", "SUB", "MIN", "SOG", "PASS", "TKA", "TKL",
                        "FC",
                    ],
                    &[
                        "12", "0", "48", "14", "14", "0", "1250", "23", "189", "3", "1", "11",
                    ],
                ),
                soccer_summary(
                    "2025-26 English Premier League",
                    &["G", "A", "SHOT", "MIN"],
                    &["27", "8", "126", "2911"],
                ),
            ],
        );
        let (latest, history) = html.split_once("Season history").unwrap();
        assert!(latest.contains(">Minutes</th><td>1250</td>"));
        assert!(latest.contains(">Shots on target</th><td>23</td>"));
        assert!(latest.contains(">Passing</h3>") && latest.contains(">Passes</th><td>189</td>"));
        assert!(
            latest.contains(">Defense</h3>")
                && latest.contains(">Tackles attempted</th><td>3</td>")
        );
        assert!(latest.contains(">Discipline</h3>"));
        assert_eq!(history.matches("aria-expanded=\"false\"").count(), 2);
        assert!(history.contains("2025-26 English Premier League"));
        assert!(history.contains(">27</td><td>8</td><td>126</td>"));
    }

    #[test]
    fn soccer_player_page_shows_a_labeled_keeper_fallback_without_league_history() {
        let html = render_profile(
            Sport::Soccer,
            "Goalkeeper",
            vec![soccer_summary(
                "ESPN profile summary · 2026-27 LALIGA Stats",
                &["START (SUB)", "SV", "CS", "GA"],
                &["15 (0)", "42", "5", "13"],
            )],
        );
        assert!(html.contains(">ESPN profile summary · 2026-27 LALIGA Stats</h2>"));
        assert!(html.contains(">Saves</dt><dd>42</dd>"));
        assert!(!html.contains("Season history"));
    }
}
