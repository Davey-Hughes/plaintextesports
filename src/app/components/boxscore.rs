//! The shared, sport-agnostic game-stats renderer. Every traditional sport (and,
//! later, esports) normalizes to `BoxScore` (`crate::types`), and this module is
//! the single place it's drawn — so all sports look identical. For a finished game
//! the structure and the values both always render, so column/card sizes are fixed
//! from first paint; the spoiler values are hidden via CSS `visibility` until
//! scores are revealed, so revealing never shifts the layout. Three things are
//! the exception: the plays, which render only once revealed, and the line
//! score's columns past regulation (they would give away an overtime), which
//! CSS removes with `display: none` until revealed, so revealing an overtime
//! game widens the grid. A game shorter than regulation shows padding columns
//! while hidden, which reveal removes. While the game is live, a hidden
//! section is its head alone. The "Game stats" title is a toggle button (same
//! pattern as the standings) that reveals it; the global scores toggle reveals it
//! too.
use crate::app::prelude::*;
use crate::types::{BoxScore, LeaderCard, LineRow, LineScore, PlayerTable, ScoreEvent, StatPair};
use leptos::prelude::*;
use leptos_router::components::A;

/// The game-stats section, rendered below the standings. The "Game stats" title
/// toggles a `key`-scoped, persisted section reveal (and the global scores toggle
/// reveals it too) — exactly like the standings section.
///
/// `live` is for a game still being played, whose box score changes with every
/// refetch. A box score still `pending` is treated the same, since the feed can
/// say final after the schedule does. Hidden, its section is the head alone, the
/// same HTML whatever the box score holds, so nothing on the page moves as the
/// game goes on. Revealed, it shows the body, or an empty-state line while the
/// box score is empty. A finished game's section renders nothing when the box
/// score is empty.
#[component]
// A `#[component]` prop. Leptos generates a props struct from this signature
// and `view!` builds it at the call site, so props are owned by construction —
// a borrowed prop would need a lifetime the macro has no way to name.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn BoxScoreView(
    box_score: BoxScore,
    key: String,
    live: bool,
    #[prop(optional_no_strip)] player_league: Option<&'static str>,
) -> impl IntoView {
    let live = live || box_score.pending;
    let unavailable = box_score.unavailable;
    let empty = box_score.line.is_none()
        && box_score.leaders.is_empty()
        && box_score.team_stats.is_empty()
        && box_score.player_tables.is_empty()
        && box_score.timeline.is_empty();
    // A finished game with nothing to show → render nothing (the caller also
    // guards, but be safe). A live game's section is there from the start, so
    // its appearing gives nothing away.
    if empty && !live {
        return ().into_any();
    }
    // Click the "Game stats" title to reveal/hide — same section-reveal machinery
    // as the standings (also revealed by the global scores toggle).
    let (revealed, toggle) = section_reveal(format!("boxscore:{key}"));
    let body = if live {
        // Built only while revealed: the hidden section mustn't depend on the box
        // score at all, or a refetch could change it.
        (move || {
            revealed.get().then(|| {
                if empty {
                    // A failed fetch reads differently from a game with no plays yet.
                    let text = if unavailable {
                        "Not available yet."
                    } else {
                        "Nothing yet."
                    };
                    view! {
                        <div class="boxscore-body">
                            <p class="boxscore-empty">{text}</p>
                        </div>
                    }
                    .into_any()
                } else {
                    view! { <BoxScoreBody box_score=box_score.clone() revealed=revealed player_league=player_league /> }
                        .into_eager_any()
                }
            })
        })
        .into_any()
    } else {
        view! { <BoxScoreBody box_score=box_score revealed=revealed player_league=player_league /> }
            .into_eager_any()
    };
    view! {
        <section class="detail-section boxscore">
            <div class="section-head">
                <button
                    class="section-title section-toggle"
                    class:on=move || revealed.get()
                    title=move || if revealed.get() { "Hide the game stats" } else { "Show the game stats" }
                    aria-expanded=move || if revealed.get() { "true" } else { "false" }
                    on:click=toggle
                >
                    "Game stats"
                </button>
                {move || (!revealed.get()).then(|| view! { <span class="section-hint">"hidden"</span> })}
            </div>
            {body}
        </section>
    }
    .into_any()
}

/// Everything [`BoxScoreView`] has to show, below its head.
#[component]
fn BoxScoreBody(
    box_score: BoxScore,
    revealed: Memo<bool>,
    player_league: Option<&'static str>,
) -> impl IntoView {
    let BoxScore {
        line,
        leaders,
        team_stats,
        player_tables,
        timeline,
        ..
    } = box_score;
    // The away/home team names label the comparison's two columns (which team is
    // which side); taken from the line score's rows.
    let (away_name, home_name) = line
        .as_ref()
        .map_or_default(|l| (l.away.team.clone(), l.home.team.clone()));
    // Abbreviation -> full name, so the player-table titles can show the full team
    // name even for games cached (long) with the abbreviated title.
    let team_names: Vec<(String, String)> = line.as_ref().map_or_default(|l| {
        vec![
            (l.away.abbrev.clone(), l.away.team.clone()),
            (l.home.abbrev.clone(), l.home.team.clone()),
        ]
    });
    view! {
        // Structure AND values always render (so widths/heights are fixed); the
        // `.revealed` class flips the values' CSS visibility, so revealing fills
        // them in with no layout shift. The line score's overtime columns and
        // padding columns are the exception: CSS shows or hides them by `.revealed`.
        <div class="boxscore-body" class:revealed=move || revealed.get()>
            {line.map(|l| view! { <LineScoreGrid line=l /> })}
            {(!leaders.is_empty()).then(|| view! { <Leaders leaders=leaders player_league=player_league /> })}
            {(!team_stats.is_empty())
                .then(|| view! { <StatComparison stats=team_stats away=away_name home=home_name /> })}
            // The plays render only once revealed: even with their text hidden,
            // their rows would show how many there were and when.
            {move || {
                (revealed.get() && !timeline.is_empty())
                    .then(|| view! { <ScoringTimeline events=timeline.clone() /> })
            }}
            {(!player_tables.is_empty())
                .then(|| view! { <PlayerStatTables tables=player_tables team_names=team_names player_league=player_league /> })}
        </div>
    }
}

#[component]
fn LineScoreGrid(line: LineScore) -> impl IntoView {
    let LineScore {
        segments,
        away,
        home,
        totals,
        regulation,
    } = line;
    // Every column renders, so the HTML is the same whether or not the section
    // is revealed. CSS hides what would give the game away while it's hidden: the
    // columns past regulation (`ls-extra`: overtime, extra time, a shootout, extra
    // innings) and, for a game shorter than regulation, shows padding up to it
    // (`ls-pad`) until revealed. The totals' labels (R/H/E) aren't spoilers.
    let regulation = if regulation == 0 {
        segments.len()
    } else {
        regulation
    };
    let columns = segments.len().max(regulation);
    let played = segments.len();
    let class_of = move |i: usize| {
        if i >= played {
            Some("ls-pad")
        } else if i >= regulation {
            Some("ls-extra")
        } else {
            None
        }
    };
    let head = (0..columns)
        .map(|i| {
            let label = segments
                .get(i)
                .cloned()
                .unwrap_or_else(|| (i + 1).to_string());
            view! { <th class=class_of(i)>{label}</th> }
        })
        .collect_view();
    let total_head = totals
        .iter()
        .map(|t| view! { <th class="ls-total">{t.label.clone()}</th> })
        .collect_view();
    let row = |r: LineRow, totals: &[StatPair], home: bool| {
        let cells = (0..columns)
            .map(|i| {
                let v = r.segment_values.get(i).cloned().unwrap_or_default();
                view! { <td class=class_of(i)><span class="bx-spoiler">{v}</span></td> }
            })
            .collect_view();
        let tot = totals
            .iter()
            .map(|t| {
                let v = if home { t.home.clone() } else { t.away.clone() };
                view! { <td class="ls-total"><span class="bx-spoiler">{v}</span></td> }
            })
            .collect_view();
        // The team abbreviation isn't a spoiler — always shown.
        view! {
            <tr>
                <th class="ls-team">{r.abbrev}</th>
                {cells}
                {tot}
            </tr>
        }
    };
    view! {
        <div class="ls-wrap">
            <table class="linescore">
                <thead>
                    <tr>
                        <th></th>
                        {head}
                        {total_head}
                    </tr>
                </thead>
                <tbody>
                    {row(away, &totals, false)}
                    {row(home, &totals, true)}
                </tbody>
            </table>
        </div>
    }
}

#[component]
fn StatComparison(stats: Vec<StatPair>, away: String, home: String) -> impl IntoView {
    // Team names head the two sides so it's clear which is which. Team names aren't
    // spoilers, so they show even while hidden. The away name sits over its (left)
    // value column, the home name over its (right) one.
    let header = (!away.is_empty() || !home.is_empty()).then(|| {
        view! {
            <div class="cmp-head">
                <span class="cmp-head-team">{away}</span>
                <span class="cmp-head-team">{home}</span>
            </div>
        }
    });
    let rows = stats
        .into_iter()
        .map(|s| {
            let away_share = s.away_share.unwrap_or(50);
            let home_share = 100u8.saturating_sub(away_share);
            // Values + bars are spoilers (the bar reveals who leads); the label is
            // not. `.bx-spoiler` / `.cmp-bar` hide via CSS until revealed.
            view! {
                <div class="cmp-row">
                    <span class="cmp-val cmp-away bx-spoiler">{s.away}</span>
                    <span class="cmp-mid">
                        <span class="cmp-label">{s.label}</span>
                        <span class="cmp-bars">
                            <span class="cmp-bar cmp-bar-away" style=format!("width:{away_share}%")></span>
                            <span class="cmp-bar cmp-bar-home" style=format!("width:{home_share}%")></span>
                        </span>
                    </span>
                    <span class="cmp-val cmp-home bx-spoiler">{s.home}</span>
                </div>
            }
        })
        .collect_view();
    view! { <div class="stat-compare">{header}{rows}</div> }
}

#[component]
fn Leaders(leaders: Vec<LeaderCard>, player_league: Option<&'static str>) -> impl IntoView {
    let cards = leaders
        .into_iter()
        .map(|l| {
            // The category reserves the card; name + line are spoilers. Rendering
            // them always (hidden via CSS) keeps each card its final size, so it
            // doesn't grow when revealed.
            view! {
                <div class="leader-card">
                    <span class="leader-cat">{l.category}</span>
                    <span class="leader-name bx-spoiler">
                        {player_name(l.name, player_league, l.player_id)} " " <span class="leader-team">{l.team}</span>
                    </span>
                    <span class="leader-line bx-spoiler">{l.line}</span>
                </div>
            }
        })
        .collect_view();
    view! { <div class="leaders">{cards}</div> }
}

/// The plays, in game order: when, team, what happened. Rendered only while the
/// section is revealed, so nothing in it waits on the `.revealed` class.
#[component]
fn ScoringTimeline(events: Vec<ScoreEvent>) -> impl IntoView {
    let rows = events
        .into_iter()
        .map(|e| {
            let when = [e.segment, e.clock]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            view! {
                <li class=format!("tl-row tl-{}", e.kind)>
                    <span class="tl-when">{when}</span>
                    <span class="tl-team">{e.team}</span>
                    <span class="tl-desc">{e.description}</span>
                </li>
            }
        })
        .collect_view();
    view! {
        <div class="timeline">
            <h3 class="boxscore-subhead">"Plays"</h3>
            <ol class="tl-list">{rows}</ol>
        </div>
    }
}

#[component]
fn PlayerStatTables(
    tables: Vec<PlayerTable>,
    team_names: Vec<(String, String)>,
    player_league: Option<&'static str>,
) -> impl IntoView {
    let mut prev_team: Option<String> = None;
    let out = tables
        .into_iter()
        .map(|t| {
            // A rule separates one team's tables (its batting + pitching) from the
            // next team's, so the two sides read as distinct blocks.
            let sep = prev_team
                .as_ref()
                .is_some_and(|p| p != &t.team)
                .then(|| view! { <hr class="boxscore-team-sep" /> });
            prev_team = Some(t.team.clone());
            // Show the full team name in the title: swap the trailing abbreviation
            // for the mapped full name (no-op when the title is already full).
            let title = team_names
                .iter()
                .find(|(abbr, _)| abbr == &t.team)
                .and_then(|(_, full)| t.title.strip_suffix(&t.team).map(|p| format!("{p}{full}")))
                .unwrap_or_else(|| t.title.clone());
            // Column headers + player names/positions reserve the table shape; the
            // stat values are the spoilers.
            let head = t
                .columns
                .iter()
                .map(|c| view! { <th>{c.clone()}</th> })
                .collect_view();
            let body = t
                .rows
                .into_iter()
                .map(|r| {
                    let vals = r
                        .values
                        .into_iter()
                        .map(|v| view! { <td><span class="bx-spoiler">{v}</span></td> })
                        .collect_view();
                    view! {
                        <tr>
                            <th class="ps-name">
                                {player_name(r.name, player_league, r.player_id)}
                                <span class="ps-note">{r.note}</span>
                            </th>
                            {vals}
                        </tr>
                    }
                })
                .collect_view();
            view! {
                {sep}
                <div class="player-table">
                    <div class="ps-wrap">
                        <table class="player-stats">
                            <thead>
                                <tr>
                                    // The "Batting/Pitching — Team" title heads the
                                    // name column, in line with the stat headers.
                                    <th class="ps-name boxscore-subhead">{title}</th>
                                    {head}
                                </tr>
                            </thead>
                            <tbody>{body}</tbody>
                        </table>
                    </div>
                </div>
            }
        })
        .collect_view();
    view! { <div class="player-tables">{out}</div> }
}

fn player_name(name: String, league: Option<&str>, id: Option<i64>) -> AnyView {
    if let Some((league, id)) = league.zip(id) {
        view! { <A href=format!("/player/{league}/{id}")>{name}</A> }.into_any()
    } else {
        name.into_any()
    }
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;

    /// The section's server-rendered HTML. With no reveal context it renders
    /// hidden; `revealed` provides the top bar's scores toggle, switched on.
    fn render(box_score: BoxScore, live: bool, revealed: bool) -> String {
        Owner::new().with(|| {
            if revealed {
                provide_context(ShowScores(RwSignal::new(true)));
            }
            view! { <BoxScoreView box_score=box_score key="nhl-1".into() live=live /> }.to_html()
        })
    }

    /// A line score and one goal.
    fn sample() -> BoxScore {
        let row = |team: &str, abbrev: &str, values: [&str; 3], total: &str| LineRow {
            team: team.into(),
            abbrev: abbrev.into(),
            segment_values: values.map(String::from).to_vec(),
            total: total.into(),
        };
        BoxScore {
            line: Some(LineScore {
                segments: vec!["1".into(), "2".into(), "3".into()],
                away: row("San Jose Sharks", "SJS", ["0", "0", "1"], "1"),
                home: row("New York Islanders", "NYI", ["1", "1", "0"], "2"),
                totals: vec![StatPair {
                    label: "T".into(),
                    away: "1".into(),
                    home: "2".into(),
                    away_share: None,
                }],
                regulation: 3,
            }),
            timeline: vec![ScoreEvent {
                segment: "1st".into(),
                clock: "08:22".into(),
                team: "NYI".into(),
                kind: "goal".into(),
                description: "Goal: Emil Heineman (ev), assists Logan Stanley".into(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn player_names_link_only_when_the_league_has_player_stats() {
        use leptos_router::{components::Router, location::RequestUrl};

        let html = |league| {
            Owner::new().with(|| {
                provide_context(RequestUrl::new("/match/nhl/1"));
                let score = BoxScore {
                    leaders: vec![LeaderCard {
                        name: "Example Player".into(),
                        player_id: Some(123),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                view! {
                    <Router>
                        <BoxScoreView box_score=score key="nhl-1".into() live=false
                                      player_league=player_league(Sport::Nhl, league) />
                    </Router>
                }
                .to_html()
            })
        };

        let nhl = html("NHL");
        assert!(nhl.contains("href=\"/player/nhl/123\""));
        assert!(nhl.contains("leader-name bx-spoiler"));
        let pwhl = html("PWHL");
        assert!(pwhl.contains("Example Player"));
        assert!(!pwhl.contains("/player/"));
    }

    /// A finished game's line score over `segments`; the away team scores
    /// `away[i]` and the home team `home[i]` in segment `i`.
    fn finished_line(
        segments: &[&str],
        away: &[&str],
        home: &[&str],
        regulation: usize,
    ) -> BoxScore {
        let row = |team: &str, values: &[&str]| LineRow {
            team: team.into(),
            abbrev: team.into(),
            segment_values: values.iter().map(|v| (*v).to_string()).collect(),
            total: "9".into(),
        };
        BoxScore {
            line: Some(LineScore {
                segments: segments.iter().map(|s| (*s).to_string()).collect(),
                away: row("AWY", away),
                home: row("HOM", home),
                totals: vec![StatPair {
                    label: "T".into(),
                    away: "3".into(),
                    home: "3".into(),
                    away_share: None,
                }],
                regulation,
            }),
            ..Default::default()
        }
    }

    fn soccer_extra_time() -> BoxScore {
        finished_line(
            &["1H", "2H", "ET1", "ET2", "PK"],
            &["a1", "a2", "xa1", "xa2", "xa3"],
            &["h1", "h2", "xh1", "xh2", "xh3"],
            2,
        )
    }

    #[test]
    fn a_hidden_grid_marks_the_columns_past_regulation() {
        let html = render(soccer_extra_time(), false, false);
        for extra in ["ET1", "ET2", "PK"] {
            assert!(html.contains(&format!("<th class=\"ls-extra\">{extra}</th>")));
        }
        for regulation in ["1H", "2H"] {
            assert!(html.contains(&format!("<th class=\"\">{regulation}</th>")));
        }
        // Two regulation and three extra values per team (a regulation cell has an
        // empty class).
        assert_eq!(html.matches("<td class=\"\"><span").count(), 4);
        assert_eq!(html.matches("<td class=\"ls-extra\">").count(), 6);
        assert_eq!(html.matches("ls-pad").count(), 0);
    }

    #[test]
    fn a_revealed_grid_has_the_same_cells() {
        let hidden = render(soccer_extra_time(), false, false);
        let revealed = render(soccer_extra_time(), false, true);
        for shown in ["ET1", "ET2", "PK", "xa1", "xa2", "xa3", "xh1", "xh2", "xh3"] {
            assert!(revealed.contains(shown), "{shown} missing");
            assert!(
                hidden.contains(shown),
                "{shown} not rendered for CSS to hide"
            );
        }
    }

    #[test]
    fn a_short_game_pads_to_regulation() {
        let seven: Vec<String> = (1..=7).map(|n| n.to_string()).collect();
        let labels: Vec<&str> = seven.iter().map(String::as_str).collect();
        let html = render(
            finished_line(&labels, &["0"; 7], &["1"; 7], 9),
            false,
            false,
        );
        assert!(html.contains("<th class=\"ls-pad\">8</th>"));
        assert!(html.contains("<th class=\"ls-pad\">9</th>"));
        assert!(!html.contains("<th class=\"ls-pad\">7</th>"));
        assert_eq!(html.matches("<td class=\"ls-pad\">").count(), 4);
        assert!(!html.contains("ls-extra"));
    }

    #[test]
    fn the_stylesheet_hides_extra_and_padding_columns() {
        let css = include_str!("../../../style/main.scss");
        for selector in [
            ".boxscore-body:not(.revealed) .ls-extra",
            ".boxscore-body.revealed .ls-pad",
        ] {
            let at = css
                .find(selector)
                .unwrap_or_else(|| panic!("{selector} missing"));
            let block = &css[at..];
            let block = &block[..block.find('}').unwrap()];
            assert!(block.contains("display: none"), "{selector} does not hide");
        }
    }

    #[test]
    fn regulation_zero_shows_every_column() {
        let game = finished_line(&["1", "2", "3", "OT"], &["0"; 4], &["1"; 4], 0);
        let html = render(game, false, false);
        assert!(html.contains("OT"));
        assert!(!html.contains("ls-extra") && !html.contains("ls-pad"));
    }

    #[test]
    fn live_hidden_html_does_not_depend_on_the_box_score() {
        let empty = render(BoxScore::default(), true, false);
        let unavailable = render(
            BoxScore {
                unavailable: true,
                ..Default::default()
            },
            true,
            false,
        );
        let full = render(sample(), true, false);
        assert!(empty.contains("Game stats"));
        assert_eq!(empty, full);
        assert_eq!(empty, unavailable);
        assert!(!full.contains("tl-row") && !full.contains("linescore"));
    }

    #[test]
    fn finished_hidden_html_keeps_the_grid_but_no_plays() {
        let html = render(sample(), false, false);
        assert!(html.contains("linescore"));
        assert!(!html.contains("tl-row"));
        assert!(!html.contains("Plays"));
    }

    #[test]
    fn revealed_html_lists_the_plays() {
        for live in [true, false] {
            let html = render(sample(), live, true);
            assert!(html.contains("Plays"));
            assert!(html.contains("tl-row"));
        }
    }

    #[test]
    fn a_revealed_live_section_with_nothing_yet_says_so() {
        assert!(render(BoxScore::default(), true, true).contains("Nothing yet."));
    }

    #[test]
    fn a_revealed_unavailable_box_score_says_it_is_not_available() {
        let unavailable = BoxScore {
            unavailable: true,
            ..Default::default()
        };
        let html = render(unavailable, true, true);
        assert!(html.contains("Not available yet."));
        assert!(!html.contains("Nothing yet."));
    }

    #[test]
    fn a_finished_empty_box_score_renders_nothing() {
        assert!(!render(BoxScore::default(), false, false).contains("Game stats"));
    }

    #[test]
    fn a_pending_box_score_on_a_finished_page_hides_like_a_live_one() {
        let pending = BoxScore {
            pending: true,
            ..sample()
        };
        assert_eq!(
            render(pending, false, false),
            render(BoxScore::default(), true, false)
        );
    }
}
