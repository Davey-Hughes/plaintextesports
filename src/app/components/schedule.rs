//! The schedule view: filter tabs/chips, the day/league sections, the up-next
//! bar, and the match-row rendering + progressive-reveal machinery.
use crate::app::prelude::*;
use leptos::prelude::*;
use leptos_router::components::A;
use std::collections::HashMap;
use std::collections::HashSet;

/// Keeps the schedule filter (games + events) in sync with the URL query so a
/// filtered view is shareable — `?g=cs2&e=<event>`; no filter ⇒ a clean URL. On
/// load it initialises the filter from the query (falling back to the saved
/// preference). Renders nothing. Must live inside the `Router`.
#[component]
pub(crate) fn FilterUrlSync() -> impl IntoView {
    let games = use_context::<Games>().expect("games context").0;
    let leagues = use_context::<Leagues>().expect("leagues context").0;
    let traditional = use_context::<SportMode>().expect("sport mode context").0;
    let _ = (games, leagues, traditional);
    #[cfg(feature = "hydrate")]
    {
        use leptos_router::NavigateOptions;
        use leptos_router::hooks::{use_location, use_navigate, use_query_map};

        fn parse_set(v: &str) -> HashSet<String> {
            v.split(',')
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect()
        }

        let query = use_query_map();
        let location = use_location();
        let navigate = use_navigate();

        // Initialise once: a query param wins (a shared link), else the saved
        // preference. (`get_untracked` ⇒ this effect runs a single time.)
        Effect::new(move |_| {
            let q = query.get_untracked();
            let g_param = q.get("g").filter(|v| !v.is_empty());
            let e_param = q.get("e").filter(|v| !v.is_empty());
            // The URL filter is already applied at render (`initial_games`/
            // `initial_leagues`). Only restore the saved (localStorage) filter when
            // the URL carries NO filter at all; if it carries any, the URL is
            // authoritative — so a shared/refreshed ?e=… link isn't polluted by a
            // stale saved sport filter, and nothing changes post-hydration (no flash
            // and no hydration churn).
            if g_param.is_none() && e_param.is_none() {
                games.set(load_str_set(keys::GAMES));
                leagues.set(load_str_set(keys::LEAGUES));
            }
            // Sport mode is already resolved at render (`initial_sport_mode`); re-
            // apply the URL's view here so an in-app navigation to a ?mode/?g link
            // still lands in the right mode. Same precedence, same value on load.
            if let Some(m) = q.get("mode").filter(|v| !v.is_empty()) {
                traditional.set(m == "sports");
            } else if let Some(v) = &g_param {
                let slugs = parse_set(v);
                if slugs.iter().any(|s| Sport::from_filter(s).is_some()) {
                    traditional.set(
                        slugs
                            .iter()
                            .any(|s| Sport::from_filter(s).is_some_and(Sport::traditional)),
                    );
                }
            }
        });

        // Mirror the active filter into the query, but only on the schedule pages
        // (home / day) where the filter applies — never touch other pages' URLs.
        Effect::new(move |_| {
            let path = location.pathname.get();
            let g = games.get();
            let l = leagues.get();
            let trad = traditional.get();
            if !(path == "/" || path.is_empty() || path.starts_with("/day")) {
                return;
            }
            let enc = |set: &HashSet<String>| {
                let mut v: Vec<String> = set.iter().cloned().collect();
                v.sort();
                v.iter()
                    .map(|s| {
                        js_sys::encode_uri_component(s)
                            .as_string()
                            .unwrap_or_default()
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let mut parts = Vec::new();
            // esports is the default, so only the sports mode is spelled out.
            if trad {
                parts.push("mode=sports".to_string());
            }
            if !g.is_empty() {
                parts.push(format!("g={}", enc(&g)));
            }
            if !l.is_empty() {
                parts.push(format!("e={}", enc(&l)));
            }
            let want = if parts.is_empty() {
                String::new()
            } else {
                format!("?{}", parts.join("&"))
            };
            // Skip a redundant navigation (also breaks any feedback loop).
            if location.search.get_untracked() == want {
                return;
            }
            let url = format!("{path}{want}");
            navigate(
                &url,
                NavigateOptions {
                    replace: true,
                    scroll: false,
                    ..Default::default()
                },
            );
        });
    }
}

/// Standings + bracket shown beneath the schedule when exactly one event is
/// selected (ambiguous for multiple, so only a single selection shows it).
#[component]
pub(crate) fn EventSection(leagues: RwSignal<HashSet<String>>) -> impl IntoView {
    // Only when exactly one event is selected; then show all of its stages
    // (every Swiss/group standings + playoff bracket), like the event page.
    let stages = Resource::new(
        move || {
            leagues.with(|s| {
                if s.len() == 1 {
                    s.iter().next().cloned().unwrap_or_default()
                } else {
                    String::new()
                }
            })
        },
        |lg| async move {
            if lg.is_empty() {
                Ok(Vec::new())
            } else {
                get_event_stages_by_league(lg).await
            }
        },
    );
    view! {
        // Transition, not Suspense: `stages` re-keys when the single-event filter
        // changes, so keep the current standings/bracket on screen while the next
        // event's load instead of flashing the panel out and back in.
        <Transition>
            {move || {
                stages
                    .get()
                    .and_then(Result::ok)
                    .filter(|v| !v.is_empty())
                    .map(|v| view! { <EventStages stages=v /> })
            }}
        </Transition>
    }
}

/// Bottom-of-schedule control for traditional sports: an expander that reveals
/// more future days, hidden once the forward window hits
/// `TRAD_FORWARD_MAX`. Renders nothing in esports mode.
#[component]
pub(crate) fn LaterControl() -> impl IntoView {
    let traditional = use_context::<SportMode>().expect("sport mode context").0;
    let later = use_context::<LaterDays>().expect("later context").0;
    let on_later = move |_| later.update(|n| *n += 2);
    move || {
        let at_cap =
            crate::types::TRAD_FORWARD_DAYS + later.get() >= crate::types::TRAD_FORWARD_MAX;
        (traditional.get() && !at_cap).then(|| {
            view! {
                <div class="history-bar history-bar-later">
                    <button class="linkish" aria-label="show later days" on:click=on_later>
                        "later ›"
                    </button>
                </div>
            }
        })
    }
}

/// Top-of-schedule control: an expander that reveals earlier days by default, or
/// the active calendar range with a "clear" when one is selected.
#[component]
pub(crate) fn EarlierControl() -> impl IntoView {
    let range = use_context::<DateRange>().expect("range context").0;
    let earlier = use_context::<EarlierDays>().expect("earlier context").0;
    let later = use_context::<LaterDays>().expect("later context").0;

    let on_earlier = move |_| earlier.update(|n| *n += 3);
    let on_reset = move |_| earlier.set(0);
    let on_clear = move |_| {
        earlier.set(0);
        later.set(0);
        range.set(None);
        #[cfg(feature = "hydrate")]
        save_range(None);
    };

    view! {
        <div class="history-bar">
            {move || {
                if let Some((s, e)) = range.get() {
                    view! {
                        <span class="history-label">{format!("{s} → {e}")}</span>
                        <button class="linkish" on:click=on_clear>"clear"</button>
                    }
                        .into_any()
                } else if earlier.get() > 0 {
                    view! {
                        <button
                            class="linkish"
                            aria-label="show earlier days"
                            on:click=on_earlier
                        >
                            "‹ earlier"
                        </button>
                        <button class="linkish" on:click=on_reset>"reset"</button>
                    }
                        .into_any()
                } else {
                    view! {
                        <button
                            class="linkish"
                            aria-label="show earlier days"
                            on:click=on_earlier
                        >
                            "‹ earlier"
                        </button>
                    }
                        .into_any()
                }
            }}
        </div>
    }
}

/// A row of filter tabs: the esports games (CS2/LoL) when `traditional_row` is
/// false, or the traditional sports (MLB/NHL/.../F1) when true. Each tab carries
/// a subscribe ★ for the whole sport and clicks to (de)select it; the row hides
/// itself in the other top-level mode. The `games`/`leagues` filter sets are
/// shared across both rows, so a selection narrows the schedule.
#[component]
pub(crate) fn FilterTabs(
    games: RwSignal<HashSet<String>>,
    leagues: RwSignal<HashSet<String>>,
    traditional_row: bool,
) -> impl IntoView {
    let traditional = use_context::<SportMode>().expect("sport mode context").0;
    // Filters are multi-select and additive: no selection means "all". Click a
    // sport to include it; click again to drop it.
    let toggle = move |value: &'static str| {
        games.update(|g| {
            if !g.remove(value) {
                g.insert(value.to_string());
            }
        });
        #[cfg(feature = "hydrate")]
        save_str_set(keys::GAMES, &games.get_untracked());
    };
    // A sport filter tab with an embedded ★ that subscribes to the whole sport.
    // The label clicks to filter; the ★ clicks to (un)subscribe.
    let with_star = move |sport: Sport, label: &'static str, value: &'static str| {
        view! {
            <span class="tab tab-with-star" class:active=move || games.with(|g| g.contains(value))>
                <button class="tab-label" on:click=move |_| toggle(value)>
                    {label}
                </button>
                <SubscribeStar kind="sport" sport=sport value=value.to_string() />
            </span>
        }
    };
    // A "clear" appears once any sport/event filter is active and resets them all.
    let any_active = move || games.with(|g| !g.is_empty()) || leagues.with(|l| !l.is_empty());
    let clear = move |_| {
        games.update(HashSet::clear);
        leagues.update(HashSet::clear);
        #[cfg(feature = "hydrate")]
        {
            save_str_set(keys::GAMES, &games.get_untracked());
            save_str_set(keys::LEAGUES, &leagues.get_untracked());
        }
    };
    // This row's games, in canonical order; the row hides when the active mode
    // isn't this row's (the two rows are exact inverses).
    let tabs = Sport::ALL
        .iter()
        .filter(|g| g.traditional() == traditional_row)
        .map(|g| with_star(*g, g.label(), g.slug()))
        .collect_view();
    let hidden = move || traditional.get() != traditional_row;
    view! {
        <div class="tabs" class:tabs-off=hidden>
            <div class="tabs-list">{tabs}</div>
            {move || {
                any_active()
                    .then(|| view! { <button class="filter-clear" on:click=clear>"clear"</button> })
            }}
        </div>
    }
}

#[component]
pub(crate) fn LeagueChips(
    leagues: Vec<(String, Option<Sport>)>,
    selected: RwSignal<HashSet<String>>,
) -> impl IntoView {
    // Remember the sport of a league when its chip is selected, so the chip (and
    // its ★) survives the league's events leaving the windowed view.
    let sports = use_context::<SelectedSports>().map(|s| s.0);
    // Multi-select: no active chip means all events. Click a chip's label to
    // include its league in the filter; click again to drop it. The embedded ★
    // subscribes to the whole chip via the `league` scope. For a single-edition
    // league like MLB that's the same match set as its "MLB" event, so the chip
    // ★ and the home league-header ★ share one key (`league|mlb|MLB`) and stay
    // in lock-step; for F1/WEC it spans every round, distinct from one GP's event.
    let chips = leagues
        .into_iter()
        .map(|(name, sport)| {
            let lc = league_color_class(&name);
            let sel_name = name.clone();
            let click_name = name.clone();
            let is_active = move || selected.with(|s| s.contains(&sel_name));
            // The ★ only when we know the league's sport — a persistent chip whose
            // events have left the window (and was never seen this session) renders
            // label-only, still clickable to clear.
            let star = sport.map(|sp| {
                view! { <SubscribeStar kind="league" sport=sp value=name.clone() /> }
            });
            view! {
                <span class=format!("chip chip-with-star {lc}") class:active=is_active>
                    <button
                        class="chip-label"
                        on:click=move |_| {
                            selected
                                .update(|s| {
                                    if !s.remove(&click_name) {
                                        s.insert(click_name.clone());
                                        // Remember the sport so the chip survives the
                                        // league's events leaving the window.
                                        if let (Some(sp), Some(ss)) = (sport, sports) {
                                            ss.update(|m| {
                                                m.insert(click_name.clone(), sp);
                                            });
                                        }
                                    }
                                });
                            #[cfg(feature = "hydrate")]
                            save_str_set(keys::LEAGUES, &selected.get_untracked());
                        }
                    >
                        {name}
                    </button>
                    {star}
                </span>
            }
        })
        .collect_view();

    view! { <div class="chips">{chips}</div> }
}

/// One day ready for the homepage's keyed `<For>`: the `DayGroup` plus a
/// content-sensitive `key`. The key covers what the day draws ([`day_content_hash`],
/// which explains how rows update scores and clocks), its position (first day hosts
/// the "earlier" control), and the cross-day "editions with an upcoming session"
/// set (a head ★ on a finished day depends on a later day) — so `<For>` re-renders
/// exactly the days that changed on a filter toggle or refresh and reuses the rest,
/// instead of rebuilding the whole list.
struct PreparedDay {
    key: String,
    is_first: bool,
    today_key: String,
    editions: std::sync::Arc<HashSet<(Sport, String, String)>>,
    day: DayGroup,
}

/// The competition chips for the current view and whether to show them. Borrows
/// the schedule (no clone), shared by the chip row and the day filter so both
/// agree on when the chip selection applies.
fn chip_state(
    s: &ScheduleView,
    games_set: &HashSet<String>,
    trad: bool,
) -> (Vec<(String, Sport)>, bool) {
    let available = leagues_for_games(s, games_set);
    let has_sub = s
        .days
        .iter()
        .flat_map(|d| &d.leagues)
        .flat_map(|lg| &lg.matches)
        .any(|m| {
            (games_set.is_empty() || games_set.contains(m.sport.slug()))
                && m.sport.has_sub_leagues()
        });
    // A game filter being active shows the chip(s) even for a single competition
    // (e.g. baseball → just MLB), so the competition you've narrowed to is always
    // named on screen rather than vanishing.
    let show_chips = if trad {
        !available.is_empty() && (available.len() > 1 || has_sub || !games_set.is_empty())
    } else {
        !available.is_empty()
    };
    (available, show_chips)
}

/// The chip list for the row: every available league (with its sport), then a chip
/// for each *selected* league that isn't in the current window — using its
/// remembered sport when known (full chip with ★), else `None` (label-only). So a
/// selected filter never disappears just because its events scrolled out of view.
fn chips_with_selected(
    available: &[(String, Sport)],
    selected: &HashSet<String>,
    sports: &HashMap<String, Sport>,
) -> Vec<(String, Option<Sport>)> {
    let mut out: Vec<(String, Option<Sport>)> = available
        .iter()
        .map(|(n, s)| (n.clone(), Some(*s)))
        .collect();
    for name in selected {
        if !available.iter().any(|(n, _)| n == name) {
            out.push((name.clone(), sports.get(name).copied()));
        }
    }
    // Fixed order: by game type (the canonical `Sport::ALL` / tab order), then league
    // name alphabetically (case-insensitive). A chip with an unknown sport — a
    // persisted out-of-window selection never seen this session — sorts last.
    let rank = |s: &Option<Sport>| {
        s.and_then(|sp| Sport::ALL.iter().position(|x| *x == sp))
            .unwrap_or(usize::MAX)
    };
    out.sort_by(|(an, asp), (bn, bsp)| {
        rank(asp)
            .cmp(&rank(bsp))
            .then_with(|| an.to_lowercase().cmp(&bn.to_lowercase()))
    });
    out
}

/// Order-independent fingerprint of the editions-with-upcoming set.
fn editions_signature(e: &HashSet<(Sport, String, String)>) -> u64 {
    use std::hash::{Hash, Hasher};
    e.iter()
        .map(|x| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            x.hash(&mut h);
            h.finish()
        })
        .fold(0u64, |a, b| a ^ b)
}

/// The schedule the home and day pages draw. Retained rows read their scores
/// and live detail from it on refresh.
#[derive(Clone, Copy)]
struct PageSchedule(Memo<HashMap<(Sport, i64), (RowScore, String)>>);

impl PageSchedule {
    fn new(resource: Resource<Result<ScheduleView, ServerFnError>>) -> Self {
        // Index the row data once per refresh without cloning the schedule.
        Self(Memo::new(move |_| {
            resource
                .map(|result| {
                    let mut matches = HashMap::new();
                    if let Ok(schedule) = result {
                        for m in schedule
                            .days
                            .iter()
                            .flat_map(|d| &d.leagues)
                            .flat_map(|lg| &lg.matches)
                        {
                            matches
                                .entry((m.sport, m.id))
                                .or_insert_with(|| (m.into(), m.live_detail.clone()));
                        }
                    }
                    matches
                })
                .unwrap_or_default()
        }))
    }

    /// IDs are unique within a sport.
    fn with_match<T>(
        self,
        sport: Sport,
        id: i64,
        read: impl FnOnce(RowScore, &str) -> T,
    ) -> Option<T> {
        self.0.with(|matches| {
            matches
                .get(&(sport, id))
                .map(|(score, detail)| read(*score, detail))
        })
    }
}

const DAY_TODAY_CLASS: &str = "day-title day-today";

/// ISO dates sort chronologically, so the first and last keys bound the span.
fn day_class(day: &DayGroup, today: &str) -> &'static str {
    let first = day.day_key.as_str();
    let last = day.last_day_key.as_deref().unwrap_or(first);
    if today.is_empty() || today < first {
        "day-title"
    } else if today > last {
        "day-title day-past"
    } else {
        DAY_TODAY_CLASS
    }
}

/// Fingerprint of what a day draws: the keyed `<For>` keeps a day whose key is
/// unchanged, along with every value its heading and rows captured, so anything
/// left out here goes stale on screen. The time labels are in it because the
/// viewer's 12h/24h clock and timezone re-format them.
///
/// Scores, winners and live detail update through [`PageSchedule`]. Putting
/// those fields in the key would replace the whole day on a scoring or clock
/// update, taking keyboard focus and selected text with it.
fn day_content_hash(d: &DayGroup, today: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    d.day_label.hash(&mut h);
    // Past, today or later is all the heading shows of `today`; hashing the date
    // itself would replace every day at midnight.
    day_class(d, today).hash(&mut h);
    for lg in &d.leagues {
        lg.league.hash(&mut h);
        lg.series_name.hash(&mut h);
        for m in &lg.matches {
            m.sport.hash(&mut h);
            m.id.hash(&mut h);
            m.row_href.hash(&mut h);
            m.best_of.hash(&mut h);
            std::mem::discriminant(&m.status).hash(&mut h);
            for team in [&m.team_a, &m.team_b] {
                team.label.hash(&mut h);
                team.abbrev.hash(&mut h);
                team.name.hash(&mut h);
            }
            // Time-format/timezone-dependent display strings (the reveal-on-click
            // venue time included, so it too refreshes after a toggle).
            m.clock_label.hash(&mut h);
            m.venue_label.hash(&mut h);
        }
    }
    h.finish()
}

/// Apply the chip filter and turn the result into keyed [`PreparedDay`]s for the
/// homepage's `<For>`. Only the selections that correspond to a visible chip are
/// applied, so switching to a single-competition tab can't silently empty the view
/// (a stale selection from another sport is ignored) while a lone chip still
/// narrows.
/// Split a viewer-tz date label "Weekday, Month D" into (weekday, month, day).
fn parse_date_label(s: &str) -> Option<(&str, &str, &str)> {
    let (wd, md) = s.split_once(", ")?;
    let (mo, d) = md.rsplit_once(' ')?;
    Some((wd, mo, d))
}

/// The span label for a chained day group, from its first and last match's
/// viewer-tz date labels ("Friday, July 3"). One date → the plain label; across
/// days → a span ("Friday–Saturday, July 3–4", or across a month change
/// "Friday, June 30 – Saturday, July 1"). Mirrors the server-side day label.
fn span_from_date_labels(first: &str, last: &str) -> String {
    if last.is_empty() || first == last {
        return first.to_string();
    }
    if first.is_empty() {
        return last.to_string();
    }
    match (parse_date_label(first), parse_date_label(last)) {
        (Some((wd1, mo1, d1)), Some((wd2, mo2, d2))) if mo1 == mo2 => {
            format!("{wd1}–{wd2}, {mo1} {d1}–{d2}")
        }
        (Some((wd1, mo1, d1)), Some((wd2, mo2, d2))) => {
            format!("{wd1}, {mo1} {d1} – {wd2}, {mo2} {d2}")
        }
        _ => format!("{first} – {last}"),
    }
}

/// Keep weekday and month-day fragments together while leaving ordinary spaces
/// at the wrap points, so copied labels contain the original date text.
fn day_label_view(label: &str) -> impl IntoView + use<> {
    if label.ends_with(" – ") {
        return label.to_owned().into_any();
    }
    let mut fragments = Vec::new();
    let mut rest = label;
    while !rest.is_empty() {
        let (date, next) = rest.split_once(" – ").unwrap_or((rest, ""));
        let Some((weekday, _, day)) = parse_date_label(date) else {
            return label.to_owned().into_any();
        };
        if !day
            .split('–')
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            return label.to_owned().into_any();
        }
        let end = if next.is_empty() {
            date.len()
        } else {
            date.len() + " –".len()
        };
        for fragment in [&date[..=weekday.len()], &rest[weekday.len() + 2..end]] {
            if !fragments.is_empty() {
                fragments.push(" ".into_any());
            }
            fragments.push(
                leptos::html::span()
                    .class("day-label-part")
                    .child(fragment.to_owned())
                    .into_any(),
            );
        }
        rest = next;
    }
    fragments.into_any()
}

/// Merge a single event's day groups into broadcast "nights": consecutive matches
/// closer than [`crate::types::CHAIN_GAP_MS`] share a group even across midnight,
/// so a late slate that spills past 12 in the viewer's zone reads as one night —
/// the same chaining the event page does server-side. Only called when the
/// schedule is narrowed to one event — one `(sport, league, series)`, the sport
/// included because a chip name can span two games — so every match is the same
/// edition and each output group is a single `LeagueGroup` under one shared header.
fn chain_single_event_days(days: Vec<DayGroup>) -> Vec<DayGroup> {
    // The header alone: cloning the group would copy its rows too.
    let Some((league, series_name, event_url)) =
        days.iter().flat_map(|d| &d.leagues).next().map(|lg| {
            (
                lg.league.clone(),
                lg.series_name.clone(),
                lg.event_url.clone(),
            )
        })
    else {
        return days;
    };
    // Flatten to (source day_key, source date label, match) in time order.
    let mut all: Vec<(String, String, MatchView)> = Vec::new();
    for d in days {
        for lg in d.leagues {
            for m in lg.matches {
                all.push((d.day_key.clone(), d.day_label.clone(), m));
            }
        }
    }
    all.sort_by_key(|(_, _, m)| m.begin_at_ms);

    let mk_day = |run: Vec<(String, String, MatchView)>| -> DayGroup {
        let day_key = run.first().map_or_default(|(k, _, _)| k.clone());
        let last_day_key = run
            .last()
            .filter(|(k, _, _)| k != &day_key)
            .map(|(k, _, _)| k.clone());
        let first_label = run.first().map_or_default(|(_, l, _)| l.clone());
        let last_label = run.last().map_or_default(|(_, l, _)| l.clone());
        let matches: Vec<MatchView> = run.into_iter().map(|(_, _, m)| m).collect();
        let bo = {
            let first = matches.first().map_or_default(|m| m.best_of.clone());
            (!first.is_empty() && matches.iter().all(|m| m.best_of == first)).then_some(first)
        };
        DayGroup {
            day_key,
            last_day_key,
            day_label: span_from_date_labels(&first_label, &last_label),
            leagues: vec![crate::types::LeagueGroup {
                league: league.clone(),
                series_name: series_name.clone(),
                event_url: event_url.clone(),
                bo,
                matches,
            }],
        }
    };

    let mut out: Vec<DayGroup> = Vec::new();
    let mut run: Vec<(String, String, MatchView)> = Vec::new();
    let mut prev_ms: Option<i64> = None;
    for item in all {
        if prev_ms.is_some_and(|p| item.2.begin_at_ms - p >= crate::types::CHAIN_GAP_MS) {
            out.push(mk_day(std::mem::take(&mut run)));
        }
        prev_ms = Some(item.2.begin_at_ms);
        run.push(item);
    }
    if !run.is_empty() {
        out.push(mk_day(run));
    }
    out
}

/// The event filter actually applied for a selection: the selected events narrowed
/// to those on offer for the current games. An empty result ⇒ no event constraint
/// (i.e. "all"). Shared by [`prepare_days`] and [`any_day_survives`] so they narrow
/// identically.
fn effective_leagues(
    s: &ScheduleView,
    games_set: &HashSet<String>,
    leagues_sel: &HashSet<String>,
    trad: bool,
) -> HashSet<String> {
    let (available, _) = chip_state(s, games_set, trad);
    let available: HashSet<String> = available.into_iter().map(|(l, _)| l).collect();
    leagues_sel
        .iter()
        .filter(|l| available.contains(*l))
        .cloned()
        .collect()
}

/// Whether [`prepare_days`] would return anything — without building it.
///
/// The empty-state block only needs the yes/no, and `prepare_days` is the
/// expensive half of a render: it consumes a whole `ScheduleView` (so the caller
/// clones one), filters it, chains days, and hashes each one. This reaches the same
/// answer with a short-circuiting borrow.
///
/// Exact by construction rather than by restating the rules: the surviving-group
/// test is [`group_visible`] — the same predicate `filter_schedule` retains by —
/// and the event narrowing is [`effective_leagues`], the same one `prepare_days`
/// applies. `prepare_days` emits exactly one day per day that survives filtering
/// (`chain_single_event_days` only ever merges days, never drops the last one), so
/// "a group survives" and "a day is prepared" are the same question.
fn any_day_survives(
    s: &ScheduleView,
    games_set: &HashSet<String>,
    leagues_sel: &HashSet<String>,
    trad: bool,
) -> bool {
    let leagues_filter = effective_leagues(s, games_set, leagues_sel, trad);
    // Mirrors filter_schedule's short-circuit: with no constraint on either axis it
    // returns every day untouched, without dropping league-less ones.
    if games_set.is_empty() && leagues_filter.is_empty() {
        return !s.days.is_empty();
    }
    s.days.iter().any(|d| {
        d.leagues
            .iter()
            .any(|lg| group_visible(lg, games_set, &leagues_filter))
    })
}

fn prepare_days(
    s: ScheduleView,
    games_set: &HashSet<String>,
    leagues_sel: &HashSet<String>,
    trad: bool,
) -> Vec<PreparedDay> {
    let leagues_filter = effective_leagues(&s, games_set, leagues_sel, trad);
    let mut filtered = filter_schedule(s, games_set, &leagues_filter);
    // Narrowed to a single event? Chain its calendar days into broadcast nights
    // (a late slate that crosses midnight reads as one), like the event page. Only
    // for a single edition, so the gap rule is unambiguous.
    //
    // The sport is part of that test: a filter chip is a bare league name, and one
    // name can cover two games (CS2 and LoL both run an "Esports World Cup"). On
    // the name alone the two editions look like one, and chaining would fold both
    // games' matches into a single group under one game's header and event link.
    let single_event = {
        let mut eds = filtered.days.iter().flat_map(|d| &d.leagues).map(|lg| {
            (
                lg.matches.first().map(|m| m.sport),
                lg.league.as_str(),
                lg.series_name.as_str(),
            )
        });
        eds.next().is_some_and(|first| eds.all(|e| e == first))
    };
    if single_event {
        filtered.days = chain_single_event_days(std::mem::take(&mut filtered.days));
    }
    let today_key = filtered.today_key.clone();
    // Editions with an upcoming session anywhere in the (filtered) window — drives
    // the head ★, which can sit on a finished day of a still-live edition.
    let editions: HashSet<(Sport, String, String)> = filtered
        .days
        .iter()
        .flat_map(|d| &d.leagues)
        .filter(|lg| {
            lg.matches
                .iter()
                .any(|m| matches!(m.status, MatchStatus::Upcoming))
        })
        .map(|lg| {
            let sp = lg.matches.first().map_or_default(|m| m.sport);
            (sp, lg.league.clone(), lg.series_name.clone())
        })
        .collect();
    let ed_sig = editions_signature(&editions);
    let editions = std::sync::Arc::new(editions);
    filtered
        .days
        .into_iter()
        .enumerate()
        .map(|(i, day)| PreparedDay {
            key: format!(
                "{}|{}|{:x}|{:x}",
                day.day_key,
                i == 0,
                day_content_hash(&day, &today_key),
                ed_sig
            ),
            is_first: i == 0,
            today_key: today_key.clone(),
            editions: editions.clone(),
            day,
        })
        .collect()
}

#[component]
// One component is one `view!` tree. Splitting it means inventing child
// components whose only job is to make this number smaller, which moves the
// markup somewhere else rather than simplifying it.
#[allow(clippy::too_many_lines)]
pub(crate) fn ScheduleSection(
    resource: Resource<Result<ScheduleView, ServerFnError>>,
    games: RwSignal<HashSet<String>>,
    leagues: RwSignal<HashSet<String>>,
    show_nav: bool,
) -> impl IntoView {
    let traditional = use_context::<SportMode>().expect("sport mode context").0;
    // In traditional mode, the single league the filters narrow the view to (its
    // tab, or a single soccer chip), mirroring the esports single-event bracket,
    // plus the F1 season when narrowed to F1. Empty/None when ambiguous (several
    // leagues) or in esports mode.
    //
    // Deriving these reads the schedule resource, which must happen inside an
    // effect — a bare memo reading a resource warns in hydrate about reading
    // outside <Suspense>. The effect writes plain signals the standings below key
    // off, and only on change so a background schedule refresh doesn't churn them.
    let single_league = RwSignal::new(String::new());
    let f1_home_season = RwSignal::new(None::<i64>);
    Effect::new(move |_| {
        let (league, season) = if !traditional.get() {
            (String::new(), None)
        } else if let Some(Ok(s)) = &*resource.read() {
            // Borrowed: `.get()` would copy every match on each refresh and
            // filter change.
            let available: Vec<String> = leagues_for_games(s, &games.get())
                .into_iter()
                .map(|(l, _)| l)
                .collect();
            let selected = leagues.get();
            let effective: Vec<String> = if selected.is_empty() {
                available
            } else {
                available
                    .into_iter()
                    .filter(|l| selected.contains(l))
                    .collect()
            };
            match effective.as_slice() {
                [only] if only == "F1" => (
                    "F1".to_string(),
                    f1_season_round(s).map(|(season, _)| season),
                ),
                [only] => (only.clone(), None),
                _ => (String::new(), None),
            }
        } else {
            (String::new(), None)
        };
        if single_league.get_untracked() != league {
            single_league.set(league);
        }
        if f1_home_season.get_untracked() != season {
            f1_home_season.set(season);
        }
    });
    // The stage (full event name) whose results to show below the schedule when a
    // single TFT *tournament* is in view — every TFT stage shares the league "TFT"
    // and a tournament's chip covers all its stages, so when exactly one tournament
    // is shown we surface its *current* stage: the started (live/finished) stage
    // with the latest session, else the earliest upcoming one. Empty when zero or
    // several tournaments are shown. Written from an effect (reads the resource)
    // and only on change, like the effect above.
    let single_tft_event = RwSignal::new(String::new());
    Effect::new(move |_| {
        let ev = if traditional.get() {
            String::new()
        } else {
            // `.with()` borrows the view in place; `.get()` here deep-cloned the
            // whole ScheduleView — the single largest allocation on the page — every
            // hydrate and every 60s autorefresh, to produce one event name. `None`
            // (still loading) means no single event yet, same as the Err arm.
            resource.with(|r| {
                let Some(Ok(s)) = r else {
                    return String::new();
                };
                let g = games.get();
                let l = leagues.get();
                // Per stage in view: (tournament, latest session ms, has it begun).
                let mut stages: HashMap<String, (String, i64, bool)> = HashMap::new();
                for day in &s.days {
                    for lg in &day.leagues {
                        let Some(sport) = lg.matches.first().map(|m| m.sport) else {
                            continue;
                        };
                        if sport != Sport::Tft {
                            continue;
                        }
                        // Respect the active game/league filters (the same axes the
                        // schedule itself is filtered by) so this tracks what's shown.
                        if !g.is_empty() && !g.contains(sport.slug()) {
                            continue;
                        }
                        if !l.is_empty() && !l.contains(chip_key(lg)) {
                            continue;
                        }
                        // Loop-invariant: one entry per league-group, not per
                        // match. `lg.matches` is non-empty — the `first()` above
                        // would have skipped the group otherwise — so seeding the
                        // session time with MIN is always overwritten below.
                        let e = stages
                            .entry(full_event_name(&lg.league, &lg.series_name))
                            .or_insert_with(|| (chip_key(lg).to_string(), i64::MIN, false));
                        for m in &lg.matches {
                            e.1 = e.1.max(m.begin_at_ms);
                            e.2 = e.2 || !matches!(m.status, MatchStatus::Upcoming);
                        }
                    }
                }
                let tournaments: std::collections::HashSet<&str> =
                    stages.values().map(|(t, _, _)| t.as_str()).collect();
                if tournaments.len() == 1 {
                    // The current stage: the started stage with the latest session,
                    // or (before anything's begun) the earliest upcoming one.
                    stages
                        .iter()
                        .filter(|(_, (_, _, begun))| *begun)
                        .max_by_key(|(_, (_, t, _))| *t)
                        .or_else(|| stages.iter().min_by_key(|(_, (_, t, _))| *t))
                        .map_or_default(|(ev_name, _)| ev_name.clone())
                } else {
                    String::new()
                }
            })
        };
        if single_tft_event.get_untracked() != ev {
            single_tft_event.set(ev);
        }
    });
    provide_context(PageSchedule::new(resource));
    // The team sports show their division/group tables; the motorsport series
    // (F1/WRC/WEC/MotoGP) have no such tables — they get championship standings
    // instead (handled below), so they're excluded here.
    let trad_standings_league = Memo::new(move |_| {
        let l = single_league.get();
        if matches!(l.as_str(), "F1" | "WRC" | "WEC" | "MotoGP") {
            String::new()
        } else {
            l
        }
    });
    // WRC/WEC/MotoGP (the non-F1 motorsport series) — their championship tables
    // from the ocblacktop poller cache, when the filters narrow to one of them.
    let motor_home_league = Memo::new(move |_| {
        let l = single_league.get();
        if matches!(l.as_str(), "WRC" | "WEC" | "MotoGP") {
            l
        } else {
            String::new()
        }
    });
    let motor_home_standings = Resource::new(
        move || motor_home_league.get(),
        |lg| async move {
            if lg.is_empty() {
                MotorStandings::default()
            } else {
                get_motor_standings(lg).await.unwrap_or_default()
            }
        },
    );
    // Round 0 has no standings, so `fetch_standings` falls back to the latest
    // completed round — i.e. the current championship picture. `f1_home_season`
    // is set by the effect above.
    let f1_home_standings = Resource::new(
        move || f1_home_season.get(),
        |season| async move {
            match season {
                Some(season) => get_f1_standings(season, 0).await.unwrap_or_default(),
                None => F1Standings::default(),
            }
        },
    );
    // Show ★ reminder buttons only when Web Push is configured. `vapid` is seeded
    // at render (from the shell <meta>), so this is settled before the first paint.
    let push =
        use_context::<RwSignal<Option<String>>>().is_some_and(|v| v.get_untracked().is_some());
    view! {
        // Transition (not Suspense) so re-keying the resource — e.g. when
        // `EarlierControl` extends the range — keeps the current schedule on screen
        // while the next loads, instead of blanking the page (which flashed the
        // footer up to the top).
        <Transition fallback=|| view! { <p class="loading">"loading…"</p> }>
            // The frame — chips, single-day nav, and the freshness/demo notices.
            // Reruns on any change (cheap: no rows), and reads the resource inside
            // the Transition so loading/refetch behaves as before.
            {move || {
                let trad = traditional.get();
                // The "last updated" label is written to a context signal, which must
                // happen outside the borrow below: `.with()` holds the resource's read
                // guard for the closure, and a signal write under it could re-enter.
                // Carried out rather than set in place.
                let mut fetched_label: Option<String> = None;
                let rendered = resource.with(|r| match r {
                    Some(Ok(s)) => {
                        let games_set = games.get();
                        let (available, mut show_chips) = chip_state(s, &games_set, trad);
                        // Keep a chip for every selected league, even one whose
                        // events have left the window, so the filter never vanishes
                        // until you clear it (and the row stays shown while selected).
                        let sel = leagues.get();
                        let sel_sports = use_context::<SelectedSports>()
                            .map_or_default(|s| s.0.get());
                        let chip_list = chips_with_selected(&available, &sel, &sel_sports);
                        show_chips = show_chips || !sel.is_empty();
                        fetched_label = Some(s.fetched_label.clone());
                        let nav = show_nav.then(|| {
                            let link = |date: Option<&str>, text: &'static str| {
                                let date = date.unwrap_or_default();
                                view! { <A href=format!("/day/{date}")>{text}</A> }.into_any()
                            };
                            let label = day_label_view(s.date_label.as_deref().unwrap_or_default());
                            view! {
                                <nav class="day-nav">
                                    {link(s.prev_date.as_deref(), "‹ prev")}
                                    <span class="day-nav-label">{label}</span>
                                    {link(s.next_date.as_deref(), "next ›")}
                                </nav>
                            }
                            .into_any()
                        });
                        let mut notes: Vec<&str> = Vec::new();
                        if s.demo_forced {
                            notes.push("demo mode (forced)");
                        } else if s.using_fixture {
                            notes.push("demo data — set PANDASCORE_TOKEN for live schedules");
                        }
                        if s.stale {
                            notes.push("data may be stale");
                        }
                        let note = notes.join(" · ");
                        view! {
                            {if show_chips {
                                view! { <LeagueChips leagues=chip_list selected=leagues /> }
                                    .into_any()
                            } else if !games_set.is_empty() {
                                // A game filter is active but matched no competition
                                // — keep a blank chip row (its reserved min-height)
                                // so the page doesn't shift between a populated and
                                // an empty filtered result.
                                view! { <div class="chips"></div> }.into_any()
                            } else {
                                ().into_any()
                            }}
                            {nav}
                            {(!note.is_empty())
                                .then(|| view! { <div class="status-line">{note}</div> })}
                        }
                            .into_any()
                    }
                    Some(Err(_)) => {
                        view! { <p class="error">"Failed to load schedule."</p> }.into_any()
                    }
                    None => ().into_any(),
                });
                if let (Some(l), Some(LastUpdated(lu))) =
                    (fetched_label, use_context::<LastUpdated>())
                {
                    lu.set(Some(l));
                }
                rendered
            }}
            // The day list: a keyed <For> so a filter toggle / 60s refresh diffs
            // (re-rendering only the days whose content key changed) instead of
            // rebuilding every row. `each` reads the resource inside the Transition.
            <For
                each=move || {
                    let trad = traditional.get();
                    match resource.get() {
                        Some(Ok(s)) => prepare_days(s, &games.get(), &leagues.get(), trad),
                        _ => Vec::new(),
                    }
                }
                key=|pd| pd.key.clone()
                children=move |pd| {
                    let today = StoredValue::new(pd.today_key);
                    render_day(pd.day, pd.is_first, today, &pd.editions, false, !show_nav, push)
                }
            />
            // Empty-state message + the homepage's earlier/later reveal controls.
            {move || {
                let trad = traditional.get();
                // Borrowed, and asking only for the yes/no: this used to clone the
                // whole view and run the entire `prepare_days` pipeline that the
                // <For> above had just run, purely to call `.is_empty()` on it.
                let empty = resource
                    .with(|r| match r {
                        Some(Ok(s)) => Some(!any_day_survives(s, &games.get(), &leagues.get(), trad)),
                        _ => None,
                    });
                match empty {
                    Some(empty) => {
                        // The homepage (no nav) reveals earlier/later days; the
                        // single-day view uses prev/next nav instead.
                        let show_earlier = !show_nav;
                        view! {
                            {(show_earlier && empty).then(|| view! { <EarlierControl /> })}
                            {empty
                                .then(|| {
                                    view! {
                                        <p class="empty">
                                            // Home/day: not a detail page, and always
                                            // windowed (a forward horizon, or one day).
                                            {move || empty_notice(false, true, traditional.get())}
                                        </p>
                                    }
                                })}
                            {show_earlier.then(|| view! { <LaterControl /> })}
                        }
                            .into_any()
                    }
                    _ => ().into_any(),
                }
            }}
        </Transition>
        // When exactly one esports event is selected, show its standings/bracket.
        {move || (!traditional.get()).then(|| view! { <EventSection leagues=leagues /> })}
        // A single TFT event in view shows its lobby standings + final placements,
        // the same pair the event page renders (empty when zero/multiple shown).
        <TftEventResults event=Signal::derive(move || single_tft_event.get()) />
        // Likewise, a single traditional league shows its division/group tables.
        <TraditionalStandings league=trad_standings_league />
        // F1 has no league table — when narrowed to it, show the current
        // drivers' + constructors' championship standings instead. Transition
        // (not Suspense) so re-keying on the season signal keeps the table up
        // while the next loads instead of blanking it.
        <Transition>
            {move || {
                let season = f1_home_season.get()?;
                let s = f1_home_standings.get()?;
                (!s.drivers.is_empty() || !s.constructors.is_empty()).then(|| {
                    let round = s.round;
                    view! { <F1StandingsView standings=s season=season round=round /> }
                })
            }}
        </Transition>
        // WRC/WEC get their championship tables (from ocblacktop) the same way.
        <Transition>
            {move || {
                let lg = motor_home_league.get();
                if lg.is_empty() {
                    return None;
                }
                let s = motor_home_standings.get()?;
                (!s.tables.is_empty()).then(|| view! { <MotorStandingsView standings=s league=lg /> })
            }}
        </Transition>
    }
}

/// The filter/chip identity for a league group. Normally the league name — but
/// every TFT stage shares the league "TFT", so a TFT group is keyed by its
/// tournament (one chip for the whole event, not one per stage). The TFT series is
/// `"<Tournament> - <Stage>"` (e.g. "Space Gods Tactician's Crown - Swiss Stage"), so
/// key on the part before the first " - ". Non-TFT groups are unaffected.
/// Borrows from `lg` rather than allocating: this runs for every league group on
/// every render (three times over, via the chip row and both `prepare_days`
/// passes), and most callers only compare the result.
pub(crate) fn chip_key(lg: &crate::types::LeagueGroup) -> &str {
    if lg.league == "TFT" {
        lg.series_name
            .split_once(" - ")
            .map_or(lg.series_name.as_str(), |(tournament, _)| tournament)
    } else {
        &lg.league
    }
}

/// The work this component does with a loaded `ScheduleView` on every render, as
/// one callable unit — for `examples/alloc_profile` and the benches.
///
/// Exposed for the same reason [`cache::homepage_render`] is: it's a measured unit
/// of per-request work. It's the *other half* of the request. `homepage_render`
/// builds the `ScheduleView`; this is what the component then does with it, on
/// every SSR render and again on every hydrate/refresh. Measuring only the first
/// half is how a regression in this half stays invisible.
///
/// Models the body's three reads of the schedule resource faithfully, clones
/// included — this must track what the component actually does, or the number it
/// reports is fiction:
///   1. the chip row — `chip_state` over a borrow (`.with()`),
///   2. the day list — `prepare_days`, which consumes a clone (`.get()`),
///   3. the empty-state check — `any_day_survives` over a borrow (`.with()`).
///
/// Only (2) clones. It's the one read that genuinely needs to own the view:
/// `filter_schedule` retains in place and hands it back.
///
/// [`cache::homepage_render`]: crate::cache::homepage_render
#[doc(hidden)]
// implicit_hasher exists so a downstream caller can bring its own hasher. There
// is no downstream caller: this is a `#[doc(hidden)]` hook that benches/request_
// pipeline.rs calls with the same `HashSet<String>` the render path builds, and
// every function it forwards to takes the concrete type. Generalising here would
// push an `S` parameter through `chip_state`, `prepare_days` and
// `any_day_survives` to serve nobody.
#[allow(clippy::implicit_hasher)]
#[must_use]
pub fn schedule_render_work(
    s: &ScheduleView,
    games_set: &HashSet<String>,
    leagues_sel: &HashSet<String>,
    trad: bool,
) -> usize {
    let (available, show) = chip_state(s, games_set, trad);
    let days = prepare_days(s.clone(), games_set, leagues_sel, trad);
    let empty = !any_day_survives(s, games_set, leagues_sel, trad);
    std::hint::black_box((&available, show, empty));
    days.len()
}

/// Distinct competition chips among groups whose sport passes the filter (empty
/// set = all games), in first-appearance order. Drives the event chip list, so the
/// chips reflect the selected games. Keyed by [`chip_key`] (per-event for TFT).
pub(crate) fn leagues_for_games(s: &ScheduleView, games: &HashSet<String>) -> Vec<(String, Sport)> {
    let mut out: Vec<(String, Sport)> = Vec::new();
    for day in &s.days {
        for lg in &day.leagues {
            let Some(sport) = lg.matches.first().map(|m| m.sport) else {
                continue;
            };
            let key = chip_key(lg);
            let game_ok = games.is_empty() || games.contains(sport.slug());
            // Allocate only on push — once per distinct chip, not once per group.
            if game_ok && !out.iter().any(|(l, _)| l == key) {
                out.push((key.to_string(), sport));
            }
        }
    }
    // Order is first-appearance across the (chronological, sport-grouped) days —
    // the exact same iteration the schedule renders, so the chips read in the same
    // order the leagues appear as you scroll.
    out
}

/// Keep only groups matching the selected games AND events (empty set = no
/// constraint on that axis); drop days left empty.
/// Whether one league group passes the selected games AND events (empty set = no
/// constraint on that axis).
///
/// The single definition of "shown": [`filter_schedule`] retains by it and
/// [`any_day_survives`] tests by it, so the cheap emptiness check can't drift from
/// the filtering it predicts.
fn group_visible(
    lg: &crate::types::LeagueGroup,
    games: &HashSet<String>,
    leagues: &HashSet<String>,
) -> bool {
    let game_ok = games.is_empty()
        || lg
            .matches
            .first()
            .is_some_and(|m| games.contains(m.sport.slug()));
    let league_ok = leagues.is_empty() || leagues.contains(chip_key(lg));
    game_ok && league_ok
}

pub(crate) fn filter_schedule(
    mut s: ScheduleView,
    games: &HashSet<String>,
    leagues: &HashSet<String>,
) -> ScheduleView {
    if games.is_empty() && leagues.is_empty() {
        return s;
    }
    for day in &mut s.days {
        day.leagues.retain(|lg| group_visible(lg, games, leagues));
    }
    s.days.retain(|d| !d.leagues.is_empty());
    s
}

/// Persists the up-next bar's "scrolled past" visibility across the event/team
/// page's per-refetch subtree rebuilds. Those pages rebuild their whole content
/// subtree when the schedule resource resolves, which re-creates [`UpNextBar`]
/// with fresh signals — defaulting to *visible* until its `IntersectionObservers`
/// re-fire a frame later, so a scrolled-past (hidden) bar would blink back on
/// every 60s refresh / manual refresh. Providing these signals from the page
/// (which is itself *not* rebuilt) lets a fresh bar mount in the last-known state
/// instead of flashing.
#[derive(Clone, Copy)]
pub(crate) struct UpNextSeen {
    pub(crate) day: RwSignal<bool>,
    pub(crate) foot: RwSignal<bool>,
}

/// A compact "up next" bar pinned to the bottom of the event page, previewing
/// the current/next day's matches. Clicking it scrolls to that day in the list;
/// it hides once that day scrolls into view, so it never duplicates what's shown.
/// How many matches the up-next bar previews before collapsing the rest into
/// a "+N more" — it sits above the schedule, so it stays slim.
const UPNEXT_CAP: usize = 2;

#[component]
// One component is one `view!` tree. Splitting it means inventing child
// components whose only job is to make this number smaller, which moves the
// markup somewhere else rather than simplifying it.
#[allow(clippy::too_many_lines)]
pub(crate) fn UpNextBar(
    day: DayGroup,
    /// Whether `day` still has a match to play, from [`up_next_day`].
    upcoming: bool,
) -> impl IntoView {
    let anchor = format!("day-{}", day.day_key);
    // The bar hides when its target day scrolls into view (you're already there)
    // or when the footer does (so it never covers the footer at the page bottom).
    // Prefer the page-provided signals (event/team pages) so this state survives
    // the page's per-refetch subtree rebuild — a fresh bar then mounts already in
    // its hidden state instead of flashing visible for a frame. See [`UpNextSeen`].
    let UpNextSeen {
        day: day_seen,
        foot: foot_seen,
    } = use_context::<UpNextSeen>().unwrap_or_else(|| UpNextSeen {
        day: RwSignal::new(false),
        foot: RwSignal::new(false),
    });
    let all: Vec<MatchView> = day.leagues.into_iter().flat_map(|lg| lg.matches).collect();
    // "Up next" while the day has a match on now or still to come; "Latest" when no
    // day does and the bar points at the most recent one instead.
    let prefix = if upcoming {
        "▸ Up next · "
    } else {
        "▸ Latest · "
    };
    let label = day_label_view(&day.day_label);
    let more = all.len().saturating_sub(UPNEXT_CAP);
    let rows = all
        .into_iter()
        .take(UPNEXT_CAP)
        .map(|m| {
            let muid = crate::types::match_uid(m.sport, m.id);
            let mpath = crate::types::match_path(m.sport, m.id);
            let sep = versus_sep(m.sport);
            // F1 (single-entity) has no opponent: show just the session label, with
            // no "at"/"vs" separator and no empty second team.
            let teams = if m.sport.single_entity() {
                view! {
                    <span class="upnext-team upnext-solo">{m.team_a.label}</span>
                }
                .into_any()
            } else {
                view! {
                    <span class="upnext-team">{m.team_a.label}</span>
                    <span class="upnext-vs">{sep}</span>
                    <span class="upnext-team">{m.team_b.label}</span>
                }
                .into_any()
            };
            // A match scrolls to (and flashes) its row in the schedule when it's on
            // the page — same as a bracket name — and otherwise opens its page.
            // Stop propagation so the bar's own jump-to-day doesn't also fire.
            view! {
                <a
                    class="upnext-match"
                    href=mpath
                    on:click=move |e: leptos::ev::MouseEvent| {
                        e.stop_propagation();
                        #[cfg(feature = "hydrate")]
                        if flash_match_row(&muid) {
                            e.prevent_default();
                        }
                        #[cfg(not(feature = "hydrate"))]
                        let _ = &muid;
                    }
                >
                    <span class="upnext-time">{m.clock_label}</span>
                    {teams}
                </a>
            }
            .into_any()
        })
        .collect_view();

    let jump = {
        let anchor = anchor.clone();
        move |_| {
            let _ = &anchor;
            #[cfg(feature = "hydrate")]
            if let Some(el) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(&anchor))
            {
                el.scroll_into_view();
            }
        }
    };

    #[cfg(feature = "hydrate")]
    {
        use wasm_bindgen::JsCast;
        use wasm_bindgen::closure::Closure;
        type Observer = (
            web_sys::IntersectionObserver,
            Closure<dyn FnMut(js_sys::Array)>,
        );
        Effect::new(move |_| {
            let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
                return;
            };
            // Observe an element; mirror its visibility into `sig`. Returns the
            // observer with the callback it calls, which must outlive it.
            let observe = |el: web_sys::Element, sig: RwSignal<bool>| -> Option<Observer> {
                let cb = Closure::<dyn FnMut(js_sys::Array)>::new(move |entries: js_sys::Array| {
                    let first = entries
                        .get(0)
                        .unchecked_into::<web_sys::IntersectionObserverEntry>();
                    sig.set(first.is_intersecting());
                });
                let obs = web_sys::IntersectionObserver::new(cb.as_ref().unchecked_ref()).ok()?;
                obs.observe(&el);
                Some((obs, cb))
            };
            let observers: Vec<Observer> = [
                doc.get_element_by_id(&anchor)
                    .and_then(|el| observe(el, day_seen)),
                doc.get_element_by_id("site-footer")
                    .and_then(|el| observe(el, foot_seen)),
            ]
            .into_iter()
            .flatten()
            .collect();
            // The bar is rebuilt on every schedule refetch and the footer outlives
            // it, so an observer left running piles up one per refresh, each still
            // firing on every footer scroll. Disconnect them as the bar unmounts.
            // The handles aren't Send, hence a local StoredValue; it is still
            // alive here because an owner runs its cleanups before disposing its
            // values. Taking the queued records first stops an already-queued
            // callback from firing into the closure dropped after it.
            let observers = StoredValue::new_local(observers);
            on_cleanup(move || {
                observers.update_value(|obs| {
                    for (o, _cb) in obs.drain(..) {
                        o.take_records();
                        o.disconnect();
                    }
                });
            });
        });
    }

    view! {
        <div
            class="upnext"
            class:upnext-hidden=move || day_seen.get() || foot_seen.get()
            on:click=jump
            title="Jump to these matches"
        >
            <div class="upnext-head">{prefix}{label}</div>
            <div class="upnext-list">
                {rows}
                {(more > 0)
                    .then(|| view! { <span class="upnext-more">{format!("+{more} more")}</span> })}
            </div>
        </div>
    }
}

/// The notice shown when a schedule renders no matches.
///
/// Only claims a window when one exists. The home/day views are always windowed,
/// and a detail page (event or team) is windowed only when `schedule_needs_window`
/// applies — traditional team-sport event pages cap both ends and team pages hide
/// past days behind [`EarlierControl`], while an esports/motorsport page shows its
/// whole history. Saying "in this window" on an unwindowed page names a filter
/// that isn't running and implies [`EarlierControl`]/[`LaterControl`] would help,
/// when the real cause is that nothing matched the page at all. "tier-1" is an
/// esports framing, so it's reserved for where the tier filter actually runs (the
/// traditional leagues already imply their scope, and detail pages aren't
/// tier-filtered).
fn empty_notice(event_mode: bool, windowed: bool, traditional: bool) -> &'static str {
    if event_mode && !windowed {
        "No matches to show."
    } else if event_mode || traditional {
        "No matches in this window."
    } else {
        "No tier-1 matches in this window."
    }
}

/// Which date-window expanders [`render_schedule`] renders around a detail
/// page's schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScheduleWindow {
    /// Unwindowed (esports/motorsport): full cached schedule, no expanders.
    None,
    /// Past-only window (traditional team page): [`EarlierControl`] reveals
    /// older games while every cached upcoming game is already shown.
    EarlierOnly,
    /// Bounded on both ends (traditional league/event page): both
    /// [`EarlierControl`] and [`LaterControl`].
    Both,
}

impl ScheduleWindow {
    pub(crate) const fn show_earlier(self) -> bool {
        !matches!(self, Self::None)
    }

    pub(crate) const fn show_later(self) -> bool {
        matches!(self, Self::Both)
    }
}

/// Whether `m`, in the day group `day_key`, is on now or still to come for the
/// reader. A row with no time stays upcoming until its date is over in the far
/// west, so on a day already past for the reader it is not next. A timed row there
/// still is: a group that runs past midnight keeps its first day's key.
fn is_up_next(m: &MatchView, day_key: &str, today_key: &str) -> bool {
    match m.status {
        MatchStatus::Live => true,
        MatchStatus::Upcoming => !m.clock_label.is_empty() || day_key >= today_key,
        _ => false,
    }
}

/// The day the "up next" bar points at, and whether it has a match to play: the
/// earliest day with one that [`is_up_next`], else the most recent day.
fn up_next_day(days: &[DayGroup], today_key: &str) -> Option<(DayGroup, bool)> {
    let next = days.iter().find(|d| {
        d.leagues
            .iter()
            .flat_map(|lg| &lg.matches)
            .any(|m| is_up_next(m, &d.day_key, today_key))
    });
    next.map(|d| (d, true))
        .or_else(|| days.last().map(|d| (d, false)))
        .map(|(d, upcoming)| (d.clone(), upcoming))
}

/// This is the event/team pages' renderer specifically: both call sites are
/// detail pages, which is why there is no `event_mode` switch and no day-nav
/// here. The homepage and the `/day/{date}` page go through [`ScheduleSection`]
/// instead, and that is where the prev/next day nav lives.
pub(crate) fn render_schedule(
    s: ScheduleView,
    push: bool,
    window: ScheduleWindow,
) -> impl IntoView {
    let ScheduleView {
        days,
        today_key,
        fetched_label,
        stale,
        using_fixture,
        demo_forced,
        ..
    } = s;
    let today_key = StoredValue::new(today_key);

    let empty = days.iter().all(|d| d.leagues.is_empty());
    // `EarlierControl` rides every windowed detail page (event and team);
    // `LaterControl` only rides event pages, which cap their forward horizon.
    let show_earlier = window.show_earlier();
    let show_later = window.show_later();
    let has_days = !days.is_empty();

    // Surface the current/next day in a pinned "up next" bar so it's reachable
    // without scrolling past the whole history.
    let upnext_day = today_key.with_value(|t| up_next_day(&days, t));

    // A league head's ★ tracks the whole EVENT EDITION (an F1 GP weekend, an IEM
    // tournament — keyed by sport + league + series), not a single day of it. So
    // a day whose own sessions are all finished still shows the ★ while a later
    // day of the same edition is upcoming (Friday practice is done but Sunday's
    // race isn't). Collect every edition with an upcoming match anywhere in the
    // loaded window; a head whose edition is absent is wholly over → grey bar.
    let editions_with_upcoming: HashSet<(Sport, String, String)> = days
        .iter()
        .flat_map(|d| &d.leagues)
        .filter(|lg| {
            lg.matches
                .iter()
                .any(|m| matches!(m.status, MatchStatus::Upcoming))
        })
        .map(|lg| {
            let sp = lg.matches.first().map_or_default(|m| m.sport);
            (sp, lg.league.clone(), lg.series_name.clone())
        })
        .collect();

    let day_sections = days
        .into_iter()
        .enumerate()
        .map(|(idx, d)| {
            // `true` is `event_mode`: this renderer only serves event/team pages.
            render_day(
                d,
                idx == 0,
                today_key,
                &editions_with_upcoming,
                true,
                show_earlier,
                push,
            )
        })
        .collect_view();

    // The header shows the server's data-freshness time; here we keep only the
    // warning notices (demo / stale), when there are any.
    if let Some(LastUpdated(lu)) = use_context::<LastUpdated>() {
        lu.set(Some(fetched_label));
    }
    let mut notes: Vec<&str> = Vec::new();
    if demo_forced {
        notes.push("demo mode (forced)");
    } else if using_fixture {
        notes.push("demo data — set PANDASCORE_TOKEN for live schedules");
    }
    if stale {
        notes.push("data may be stale");
    }
    let note = notes.join(" · ");

    view! {
        {(!note.is_empty()).then(|| view! { <div class="status-line">{note}</div> })}
        // With no days to host it inline, the control stands alone above the notice.
        {(show_earlier && !has_days).then(|| view! { <EarlierControl /> })}
        {day_sections}
        {empty
            .then(|| {
                let traditional = use_context::<SportMode>().map(|m| m.0);
                view! {
                    <p class="empty">
                        {move || {
                            empty_notice(true, show_earlier, traditional.is_some_and(|t| t.get()))
                        }}
                    </p>
                }
            })}
        // Traditional event pages cap the forward window; let the reader reveal
        // more (LaterControl self-hides in esports mode and at the 1-week cap).
        {show_later.then(|| view! { <LaterControl /> })}
        {upnext_day.map(|(day, upcoming)| view! { <UpNextBar day=day upcoming=upcoming /> })}
    }
}

/// Render one day's `<section>`: its heading (a share link on the homepage, with
/// [`EarlierControl`] on the first day), then its league groups, each a
/// titled header (with the edition ★) over status-grouped row runs. Extracted from
/// [`render_schedule`] so the live homepage can drive the day list with a keyed
/// `<For>` (diffing across filter toggles and the 60s refresh) while the static
/// event/team/day pages keep mapping it straight through.
/// The side-bar kind of a schedule row. Consecutive rows of the same kind are
/// grouped into one run so each draws ONE continuous bar (on the wrapping
/// `.bar-run`) rather than per-row `.row-bar` segments, which could misalign or
/// show overlap seams at fractional zoom (Chrome/Firefox). Upcoming and other
/// rows form a bar-less run — their ☆/placeholder stays per-row.
#[derive(PartialEq, Clone, Copy)]
enum BarKind {
    Final,
    Live,
    None,
}

#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
// One component is one `view!` tree. Splitting it means inventing child
// components whose only job is to make this number smaller, which moves the
// markup somewhere else rather than simplifying it.
#[allow(clippy::too_many_lines)]
pub(crate) fn render_day(
    d: DayGroup,
    is_first: bool,
    today_key: StoredValue<String>,
    editions_with_upcoming: &HashSet<(Sport, String, String)>,
    event_mode: bool,
    show_earlier: bool,
    push: bool,
) -> AnyView {
    let day_cls = today_key.with_value(|t| day_class(&d, t));
    let leagues = d
        .leagues
        .into_iter()
        .map(|lg| {
            // The best-of always shows per row (right of each match); the
            // event title no longer repeats it.
            let show_bo = true;
            let league_name = lg.league.clone();
            // The group's sport (a league is single-sport) scopes the event
            // URL and the subscribe key. Read from any of its matches.
            let sport = lg.matches.first().map_or_default(|m| m.sport);
            // Title the group with the full event name (league + edition,
            // e.g. "IEM Katowice"); the subscribe key stays the short
            // league name, while the full name keys the event link.
            let series = lg.series_name.clone();
            // The ★ shows while the EDITION (not just this day) still has an
            // upcoming session to be reminded about; a wholly-finished edition
            // shows the grey bar. Keyed the same way as the edition set above.
            let lg_has_upcoming = editions_with_upcoming.contains(&(
                sport,
                lg.league.clone(),
                lg.series_name.clone(),
            ));
            // A "wholly over" group: every row finished AND the edition has no
            // upcoming session (so the header carries no ★). It gets one
            // continuous grey rail spanning the header *and* the rows (see
            // `.league-over`), instead of a blank header above the rows' bar.
            let lg_over = !lg_has_upcoming
                && !lg.matches.is_empty()
                && lg
                    .matches
                    .iter()
                    .all(|m| matches!(m.status, MatchStatus::Finished));
            // On the event page the page title already names the event, so we
            // drop the per-day league header, the colour-coded bar, and show
            // the best-of per row instead.
            let league_class = if event_mode {
                "league league-plain".to_string()
            } else {
                let mut c = format!("league {}", league_color_class(&lg.league));
                if lg_over {
                    c.push_str(" league-over");
                }
                c
            };
            let head = (!event_mode).then(move || {
                let display = full_event_name(&league_name, &series);
                // The full edition name keys its event page, so distinct
                // editions get distinct URLs.
                let event_href = event_path(sport, &display);
                // The ★ subscribes to the whole competition (`league|<name>`).
                // For a single-edition league like MLB/NHL/NBA/NFL this is the
                // same match set — and the same key — as its filter chip's ★,
                // so the two stay in lock-step; for F1/WEC it spans every round.
                // With nothing to subscribe to (the edition is wholly over) or
                // no push to deliver it, the header shows a blank slot the
                // width of the ★ (a transparent ☆) instead. The slot is always
                // reserved, as the rows reserve their ★/bar column whatever
                // `push` is (see `MatchRow`): without it the title sits ~22px
                // left of the row times, on the group's rail. That is also why
                // push off gets the spacer, not the ★: a ★ with no VAPID key
                // hides itself with `display: none`, slot and all.
                let star = if lg_has_upcoming && push {
                    view! {
                        <SubscribeStar kind="league" sport=sport value=league_name.clone() />
                    }
                    .into_any()
                } else {
                    // Invisible stand-in with the IDENTICAL box to a real ★
                    // (same <button class="sub-star">), so the title lines up
                    // exactly as in starred groups on every browser. A plain
                    // <span> ☆ renders in a different font/width than the
                    // <button> ☆ (notably on Firefox), which nudged the title
                    // off the time column below.
                    view! {
                        <button
                            class="sub-star league-head-spacer"
                            aria-hidden="true"
                            tabindex="-1"
                        >
                            "☆"
                        </button>
                    }
                    .into_any()
                };
                view! {
                    <div class="league-head">
                        {star}
                        <h3 class="league-title">
                            <A href=event_href>{display}</A>
                        </h3>
                    </div>
                }
            });
            let bar_kind = |s: MatchStatus| match s {
                MatchStatus::Finished => BarKind::Final,
                MatchStatus::Live => BarKind::Live,
                _ => BarKind::None,
            };
            let mut runs: Vec<(BarKind, Vec<_>)> = Vec::new();
            for m in lg.matches {
                let k = bar_kind(m.status);
                match runs.last_mut() {
                    Some((rk, ms)) if *rk == k => ms.push(m),
                    _ => runs.push((k, vec![m])),
                }
            }
            let rows = runs
                .into_iter()
                .map(|(k, ms)| {
                    let inner = ms
                        .into_iter()
                        .map(|m| view! { <MatchRow m=m show_bo=show_bo push=push /> })
                        .collect_view();
                    let cls = match k {
                        BarKind::Final => "bar-run run-final",
                        BarKind::Live => "bar-run run-live",
                        BarKind::None => "bar-run",
                    };
                    view! { <div class=cls>{inner}</div> }
                })
                .collect_view();
            view! {
                <div class=league_class>
                    {head}
                    <div class="rows">{rows}</div>
                </div>
            }
        })
        .collect_view();
    // On the homepage the date heading doubles as a share link: clicking it
    // writes #day-<date> to the URL (handy for the last days, which you
    // can't scroll far enough for the scrollspy to reach).
    let key = d.day_key.clone();
    // When venue time is shown, annotate each heading so it's clear the
    // times below are venue-local (the dates can differ from this heading).
    let show_venue = use_context::<ShowVenue>().map(|s| s.0);
    let venue_shown = move || show_venue.is_some_and(|sv| sv.get());
    let label = day_label_view(&d.day_label);
    let heading = view! {
        <h2
            class=day_cls
            class:day-share=!event_mode
            title=(!event_mode).then_some("Link to this day")
            on:click=move |_| {
                #[cfg(feature = "hydrate")]
                if !event_mode
                    && let Some(h) = web_sys::window().and_then(|w| w.history().ok()) {
                        let _ = h.replace_state_with_url(
                            &wasm_bindgen::JsValue::NULL,
                            "",
                            Some(&format!("#day-{key}")),
                        );
                    }
                #[cfg(not(feature = "hydrate"))]
                let _ = &key;
            }
        >
            {label}
            {move || {
                venue_shown()
                    .then(|| view! { <span class="day-venue-note">"venue time"</span> })
            }}
        </h2>
    }
    .into_any();
    // The first day carries `EarlierControl` beside its date.
    let head = if is_first && show_earlier {
        view! {
            <div class="day-head" class:day-today=day_cls == DAY_TODAY_CLASS>
                {heading}<EarlierControl />
            </div>
        }
        .into_any()
    } else {
        heading
    };
    view! {
        <section class="day" class:spy=!event_mode id=format!("day-{}", d.day_key)>
            {head}
            {leagues}
        </section>
    }
    .into_any()
}

/// A click handler that toggles whether match `uid`'s score is revealed in the
/// shared [`RevealedMatches`] set (and persists the set). Stops propagation +
/// prevents the default so the click doesn't fall through to an enclosing row
/// link (a no-op on a standalone reveal button). `None` `revealed` ⇒ inert.
pub(crate) fn reveal_toggler(
    revealed: Option<RwSignal<HashSet<String>>>,
    uid: String,
    end_ms: i64,
) -> impl Fn(leptos::ev::MouseEvent) + Clone {
    // Only consumed by the hydrate-only record write below.
    #[cfg(not(feature = "hydrate"))]
    let _ = end_ms;
    let global = use_context::<ShowScores>().map(|s| s.0);
    let flash = use_context::<FlashScores>().map(|f| f.0);
    let (page, flash_page) = page_scores_ctx();
    move |ev: leptos::ev::MouseEvent| {
        ev.prevent_default();
        ev.stop_propagation();
        // A hide can't take effect while a broader reveal is on — flash the switch
        // that's overriding it instead.
        if hide_deflected(global, flash, page, flash_page) {
            return;
        }
        if let Some(r) = revealed {
            let was = r.with_untracked(|s| s.contains(&uid));
            r.update(|s| {
                if was {
                    s.remove(&uid);
                } else {
                    s.insert(uid.clone());
                }
            });
            // Record/clear the localStorage reveal record so it carries the match's
            // end (for pruning) and a fresh touch timestamp.
            #[cfg(feature = "hydrate")]
            if was {
                remove_reveal(keys::REVEALED, &uid);
            } else {
                touch_reveals(keys::REVEALED, &[(uid.clone(), end_ms)], now_ms());
            }
        }
    }
}

/// A schedule/series row's time cell. `primary` is the viewer-tz label shown by
/// default; when `venue_label` is non-empty the cell becomes clickable to *swap*
/// the whole label to the venue-local time (the shared [`ShowVenue`] toggle, so
/// clicking any one reveals them all), rather than appending it — the row width
/// stays put. `base_class` is the cell class without the toggle modifier;
/// `show_title`/`hide_title` are the hover hints for the two states.
pub(crate) fn venue_time_cell(
    base_class: &'static str,
    primary: String,
    venue_label: String,
    show_title: &'static str,
    hide_title: &'static str,
) -> AnyView {
    if venue_label.is_empty() {
        return view! { <span class=base_class>{primary}</span> }.into_any();
    }
    let show_venue = use_context::<ShowVenue>().map(|s| s.0);
    let toggle_venue = move |ev: leptos::ev::MouseEvent| {
        // Don't let the click fall through to the row's match link.
        ev.prevent_default();
        ev.stop_propagation();
        if let Some(sv) = show_venue {
            sv.update(|v| *v = !*v);
        }
    };
    let shown = move || show_venue.is_some_and(|sv| sv.get());
    let title = move || if shown() { hide_title } else { show_title };
    view! {
        <span
            class=format!("{base_class} row-time-tz")
            class:on=shown
            title=title
            on:click=toggle_venue
        >
            {move || if shown() { venue_label.clone() } else { primary.clone() }}
        </span>
    }
    .into_any()
}

// ----- Shared schedule/series row pieces ------------------------------------
// MatchRow and SeriesRow render the same kind of row (time · teams · score/meta ·
// status bar) and shared all of the spoiler-reveal machinery below verbatim;
// these helpers are the single definition both call, so the reveal logic lives in
// one place.

/// A row's spoiler-reveal state, keyed on the match uid: a memo that's true when
/// the global toggle is on or this row was individually revealed, plus the click
/// handler that toggles just this row.
pub(crate) fn row_reveal(
    muid: &str,
    end_ms: i64,
) -> (Memo<bool>, impl Fn(leptos::ev::MouseEvent) + Clone + use<>) {
    let global = use_context::<ShowScores>().map(|s| s.0);
    let revealed = use_context::<RevealedMatches>().map(|r| r.0);
    let (page, _) = page_scores_ctx();
    // Announce this row so the event switch's OFF clears its reveal too (no-op on
    // the home schedule, which has no event switch above it).
    register_page_match(muid);
    let reveal = {
        let muid = muid.to_string();
        Memo::new(move |_| {
            global.is_some_and(|g| g.get())
                || page.is_some_and(|p| p.get())
                || revealed.is_some_and(|r| r.with(|set| set.contains(&muid)))
        })
    };
    // Viewing counts as interaction: if this row is a stored reveal being rendered,
    // refresh its touch (and re-capture its end) once on mount, so anything you
    // still look at stays revealed. Only the (few) rows actually in the revealed
    // set need this, so gate the effect's creation on that — a large schedule
    // otherwise spins up a reactive node per row at hydration for nothing. The
    // condition is read untracked (the original effect did too), so it's settled
    // once at mount, not re-evaluated.
    #[cfg(feature = "hydrate")]
    {
        let uid = muid.to_string();
        if revealed.is_some_and(|r| r.with_untracked(|s| s.contains(&uid))) {
            Effect::new(move |_| {
                touch_reveals(keys::REVEALED, &[(uid.clone(), end_ms)], now_ms());
            });
        }
    }
    let toggle = reveal_toggler(revealed, muid.to_string(), end_ms);
    (reveal, toggle)
}

/// A row's status/score meta cell. Keep the badge cluster mounted while the
/// score comes and goes; it's clickable only when a score is available.
/// `detail` contains only live detail the viewer has revealed.
// Each argument is a separate piece of the cell; a struct would only rename them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn reveal_meta(
    reveal: Memo<bool>,
    toggle: impl Fn(leptos::ev::MouseEvent) + 'static,
    status: MatchStatus,
    status_class: &str,
    badge: &'static str,
    bo: Option<String>,
    detail: Option<Memo<Option<String>>>,
    revealable: Signal<bool>,
) -> impl IntoView {
    let (show_title, hide_title) = if status == MatchStatus::Live {
        ("Show the live score", "Hide the live score")
    } else {
        ("Show the final score", "Hide the final score")
    };
    let badge_cls = format!("row-badge {status_class}");
    let bo_span = bo
        .filter(|s| !s.is_empty())
        .map(|b| view! { <span class="row-bo">{b}</span> });
    let detail_span = detail.map(|detail| {
        move || {
            detail
                .get()
                .map(|d| view! { <span class="row-detail">{d}</span> })
        }
    });
    view! {
        <span class="row-meta">
            <span
                class:reveal-meta=move || revealable.get()
                class:on=move || revealable.get() && reveal.get()
                style=move || (!revealable.get()).then_some("display: contents")
                title=move || revealable.get().then(|| if reveal.get() { hide_title } else { show_title })
                on:click=move |ev| {
                    if revealable.get_untracked() {
                        toggle(ev);
                    }
                }
            >
                <span class=badge_cls>{badge}</span>
                {bo_span}
                {detail_span}
            </span>
        </span>
    }
}

/// The leading status bar of a row: the live/final side bar, or an empty
/// placeholder so the column stays reserved (the layout never shifts).
pub(crate) fn status_bar(status: MatchStatus) -> AnyView {
    match status {
        MatchStatus::Live => {
            view! { <span class="row-bar live" aria-label="Live"></span> }.into_any()
        }
        MatchStatus::Finished => {
            view! { <span class="row-bar final" aria-label="Final"></span> }.into_any()
        }
        _ => view! { <span class="row-lead-empty"></span> }.into_any(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowScore {
    pub(crate) points: Option<(i64, i64)>,
    pub(crate) win_a: bool,
    pub(crate) win_b: bool,
}

impl From<&MatchView> for RowScore {
    fn from(m: &MatchView) -> Self {
        Self {
            points: m.team_a.score.zip(m.team_b.score),
            win_a: m.team_a.winner,
            win_b: m.team_b.winner,
        }
    }
}

/// The "team A — score/sep — team B" middle of a two-sided row, with the reactive
/// winner/loser/scored classes. `a`/`b` are the rendered team cells; `sep` is the
/// unrevealed middle ("vs"/"at"/…).
pub(crate) fn versus_row(
    reveal: Memo<bool>,
    score: Signal<RowScore>,
    a: AnyView,
    b: AnyView,
    sep: String,
) -> impl IntoView {
    let shown = Memo::new(move |_| {
        reveal
            .get()
            .then(|| score.get())
            .filter(|s| s.points.is_some())
    });
    view! {
        <span
            class="row-team row-a"
            class:winner=move || shown.get().is_some_and(|s| s.win_a)
            class:loser=move || shown.get().is_some_and(|s| s.win_b)
        >
            {a}
        </span>
        <span class="row-mid" class:scored=move || shown.get().is_some()>
            {move || {
                shown.get().and_then(|s| s.points)
                    .map_or_else(|| sep.clone(), |(a, b)| format!("{a} \u{2013} {b}"))
            }}
        </span>
        <span
            class="row-team row-b"
            class:winner=move || shown.get().is_some_and(|s| s.win_b)
            class:loser=move || shown.get().is_some_and(|s| s.win_a)
        >
            {b}
        </span>
    }
}

#[component]
pub(crate) fn MatchRow(m: MatchView, show_bo: bool, push: bool) -> impl IntoView {
    let star_begin_ms = date_only_tft_begin_ms(&m);
    let status_class = m.status.row_class();
    let badge = m.status.badge();

    let own_score = RowScore::from(&m);
    let sep = versus_sep(m.sport);
    let bo = if show_bo { m.best_of } else { String::new() };

    // Scores are spoilers: reveal only when the global toggle is on or this
    // match was individually revealed (by clicking its "Final · Bo3" cluster).
    let muid = crate::types::match_uid(m.sport, m.id);
    // Most rows link to their own /match page; a collapsed WRC "Day N" row instead
    // points at that day on the event page (where its stages are listed).
    let row_href = m
        .row_href
        .clone()
        .unwrap_or_else(|| crate::types::match_path(m.sport, m.id));
    // The match's own start time is its reveal "end" (matches are short; a week's
    // grace absorbs the duration).
    let (reveal, toggle_reveal) = row_reveal(&muid, m.begin_at_ms);
    // Share the lookup among the score, styling and reveal control. The row's
    // own data is the fallback on event and team pages without PageSchedule.
    let page = use_context::<PageSchedule>();
    let (sport, id, live, own_detail) =
        (m.sport, m.id, m.status == MatchStatus::Live, m.live_detail);
    let current = Memo::new(move |_| {
        let project = |score: RowScore, detail: &str| {
            let detail = (live && score.points.is_some() && reveal.get() && !detail.is_empty())
                .then(|| detail.to_owned());
            (score, detail)
        };
        page.and_then(|p| p.with_match(sport, id, project))
            .unwrap_or_else(|| project(own_score, &own_detail))
    });
    let score = Signal::derive(move || current.with(|(score, _)| *score));
    let detail = live.then(|| Memo::new(move |_| current.with(|(_, detail)| detail.clone())));
    // The bo rides beside the badge (only when present, so the reveal underline
    // doesn't extend into an empty cell on uniform events). Score-less rows
    // (upcoming, or a live match still at the 0-0 placeholder) get a static meta.
    let meta_view = reveal_meta(
        reveal,
        toggle_reveal,
        m.status,
        status_class,
        badge,
        Some(bo),
        detail,
        Signal::derive(move || score.get().points.is_some()),
    );

    // The time can toggle to also show the local time at the venue (MLB stadiums
    // carry a timezone; esports don't, so there it stays a plain label). The
    // toggle is shared, so clicking any one time reveals every venue time at
    // once. Clicking stops the row's navigation, like the score reveal.
    let time_view = venue_time_cell(
        "row-time",
        m.clock_label,
        m.venue_label,
        "Click to show the local time at each venue",
        "Click to hide the local time at each venue",
    );

    // F1 (and any single-entity sport) has no opponent: the one label is the
    // session (e.g. "Race"), spanning the team columns with no "vs"/score middle.
    let inner = if m.sport.single_entity() {
        view! {
            {time_view}
            <span class="row-team row-solo">{team_cell(m.team_a.label, m.team_a.abbrev)}</span>
            {meta_view}
        }
        .into_any()
    } else {
        view! {
            {time_view}
            {versus_row(
                reveal,
                score,
                team_cell(m.team_a.label, m.team_a.abbrev),
                team_cell(m.team_b.label, m.team_b.abbrev),
                sep.to_string(),
            )}
            {meta_view}
        }
        .into_any()
    };

    // The whole row links to the match detail page; `display: contents` lets its
    // children participate in the row grid alongside the ★ button. The score
    // reveal inside (`reveal-meta`) prevents this navigation when clicked.
    let body = view! {
        <a class="row-body" href=row_href>
            {inner}
        </a>
    };

    // The leading column is always reserved, so the layout never shifts when push
    // support (the ★) resolves after hydration — `push` only controls whether the
    // reminder ★ is shown, not the grid. The column holds the ★ (upcoming, push
    // enabled), or the shared status bar (the live/final side bar or an empty
    // placeholder).
    let lead = match m.status {
        MatchStatus::Upcoming if push => view! {
            <StarButton
                id=m.id
                sport=m.sport
                league=m.league.clone()
                team_a=m.team_a.name.clone()
                team_b=m.team_b.name.clone()
                date_only_tft_begin_ms=star_begin_ms
                date_only_tft_event=star_begin_ms
                    .filter(|_| !m.series_name.is_empty())
                    .map(|_| full_event_name(&m.league, &m.series_name))
            />
        }
        .into_any(),
        _ => status_bar(m.status),
    };
    view! {
        <div class=format!("row has-star {status_class}") id=format!("m-{muid}")>
            {lead}
            {body}
        </div>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{LeagueGroup, TeamView};
    use std::collections::{HashMap, HashSet};

    /// A league group of `n` upcoming matches for one sport/league/series.
    // Test fixture: `n` is the literal row count each test asks for.
    #[allow(clippy::cast_possible_wrap)]
    fn group(sport: Sport, league: &str, series: &str, n: usize) -> LeagueGroup {
        let mut lg = LeagueGroup {
            league: league.into(),
            series_name: series.into(),
            event_url: String::new(),
            bo: Some("Bo3".into()),
            matches: Vec::new(),
        };
        for i in 0..n {
            let mut m = dv(i as i64, "Friday, July 3");
            m.sport = sport;
            m.league = league.into();
            m.series_name = series.into();
            lg.matches.push(m);
        }
        lg
    }

    /// A two-day, three-league view spanning two sports (one of them TFT, whose
    /// chip key is its tournament rather than its league).
    fn mixed_view() -> ScheduleView {
        ScheduleView {
            days: vec![
                DayGroup {
                    day_key: "2026-07-03".into(),
                    last_day_key: None,
                    day_label: "Friday, July 3".into(),
                    leagues: vec![
                        group(Sport::Lol, "MSI", "2026", 2),
                        group(Sport::Tft, "TFT", "Space Gods Cup - Swiss Stage", 3),
                    ],
                },
                DayGroup {
                    day_key: "2026-07-04".into(),
                    last_day_key: None,
                    day_label: "Saturday, July 4".into(),
                    leagues: vec![group(Sport::Cs2, "IEM", "Cologne", 1)],
                },
            ],
            today_key: "2026-07-03".into(),
            fetched_at_ms: 0,
            fetched_label: String::new(),
            stale: false,
            using_fixture: false,
            demo_forced: false,
            date_label: None,
            prev_date: None,
            next_date: None,
        }
    }

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn any_day_survives_agrees_with_prepare_days() {
        // The empty-state check asks "would `prepare_days` return anything?" and
        // must answer without building it — that pipeline clones the whole view.
        // A cheap shortcut is only worth having if it's exact: drift here shows an
        // empty-state notice on a filter that has results, or hides one that
        // doesn't. So pin the two together across the filter matrix.
        let s = mixed_view();
        let cases: Vec<(HashSet<String>, HashSet<String>)> = vec![
            // No constraint on either axis (filter_schedule short-circuits).
            (set(&[]), set(&[])),
            // Game axis only: a hit, and a miss.
            (set(&["lol"]), set(&[])),
            (set(&["nfl"]), set(&[])),
            // Event axis only. "Space Gods Cup" exercises the TFT chip key, which
            // is the tournament, not the league.
            (set(&[]), set(&["MSI"])),
            (set(&[]), set(&["Space Gods Cup"])),
            (set(&[]), set(&["Nonexistent"])),
            // Both axes agreeing, and both axes contradicting each other.
            (set(&["lol"]), set(&["MSI"])),
            (set(&["cs2"]), set(&["MSI"])),
            (set(&["lol", "cs2"]), set(&["MSI", "IEM"])),
        ];
        for (games, leagues) in cases {
            let want = !prepare_days(s.clone(), &games, &leagues, false).is_empty();
            let got = any_day_survives(&s, &games, &leagues, false);
            assert_eq!(got, want, "games={games:?} leagues={leagues:?}");
        }
    }

    /// A filter chip is a bare league name, and one name can cover two games —
    /// CS2 and LoL both run an "Esports World Cup". Selecting that chip must not
    /// read as a single edition: chaining would fold both games' matches into one
    /// group under one game's header and event link.
    #[test]
    fn one_chip_name_covering_two_games_is_not_chained_as_a_single_event() {
        let s = ScheduleView {
            days: vec![DayGroup {
                day_key: "2026-08-12".into(),
                last_day_key: None,
                day_label: "Wednesday, August 12".into(),
                leagues: vec![
                    group(Sport::Cs2, "Esports World Cup", "2026", 2),
                    group(Sport::Lol, "Esports World Cup", "2026", 1),
                ],
            }],
            ..mixed_view()
        };
        let days = prepare_days(s, &set(&[]), &set(&["Esports World Cup"]), false);
        let groups: Vec<&LeagueGroup> = days.iter().flat_map(|d| &d.day.leagues).collect();
        assert_eq!(
            groups.len(),
            2,
            "the two games' editions must stay separate groups",
        );
        let sports: Vec<Option<Sport>> = groups
            .iter()
            .map(|lg| lg.matches.first().map(|m| m.sport))
            .collect();
        assert_eq!(sports, vec![Some(Sport::Cs2), Some(Sport::Lol)]);
        // Each keeps all of its own matches — nothing migrated between games.
        assert_eq!(groups[0].matches.len(), 2);
        assert_eq!(groups[1].matches.len(), 1);

        // One game alone still chains, exactly as before.
        let one = ScheduleView {
            days: vec![DayGroup {
                day_key: "2026-08-12".into(),
                last_day_key: None,
                day_label: "Wednesday, August 12".into(),
                leagues: vec![group(Sport::Cs2, "Esports World Cup", "2026", 2)],
            }],
            ..mixed_view()
        };
        let days = prepare_days(one, &set(&[]), &set(&["Esports World Cup"]), false);
        let groups: Vec<&LeagueGroup> = days.iter().flat_map(|d| &d.day.leagues).collect();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].matches.len(), 2);
    }

    #[test]
    fn any_day_survives_says_no_for_an_empty_schedule() {
        let mut s = mixed_view();
        s.days.clear();
        assert!(!any_day_survives(&s, &set(&[]), &set(&[]), false));
        assert!(prepare_days(s, &set(&[]), &set(&[]), false).is_empty());
    }

    #[test]
    fn schedule_window_controls_match_page_kind() {
        assert!(!ScheduleWindow::None.show_earlier());
        assert!(!ScheduleWindow::None.show_later());

        assert!(ScheduleWindow::EarlierOnly.show_earlier());
        assert!(!ScheduleWindow::EarlierOnly.show_later());

        assert!(ScheduleWindow::Both.show_earlier());
        assert!(ScheduleWindow::Both.show_later());
    }

    #[test]
    fn empty_notice_only_claims_a_window_when_one_exists() {
        // Detail pages (event + team) only have a date window when their schedule
        // is windowed — `schedule_needs_window` windows traditional team sports
        // (both ends on event pages, past days on team pages). An esports/motorsport
        // page shows its whole history, and a page whose name matched nothing has no
        // days at all, so "in this window" would point at a filter that isn't
        // running and imply `EarlierControl`/`LaterControl` apply.
        assert_eq!(empty_notice(true, false, false), "No matches to show.");
        assert_eq!(empty_notice(true, false, true), "No matches to show.");

        // Windowed detail page: the window is real and did the excluding.
        assert_eq!(
            empty_notice(true, true, false),
            "No matches in this window."
        );
        assert_eq!(empty_notice(true, true, true), "No matches in this window.");

        // Home/day view: always windowed. "tier-1" is an esports framing, so it
        // only appears where the tier filter actually runs.
        assert_eq!(
            empty_notice(false, true, true),
            "No matches in this window."
        );
        assert_eq!(
            empty_notice(false, true, false),
            "No tier-1 matches in this window."
        );
    }

    fn dv(ms: i64, date_label: &str) -> MatchView {
        MatchView {
            id: ms,
            sport: Sport::Lol,
            league: "MSI".into(),
            series_name: "2026".into(),
            status: MatchStatus::Upcoming,
            clock_label: String::new(),
            date_label: date_label.into(),
            venue_label: String::new(),
            venue_name: String::new(),
            venue_location: String::new(),
            best_of: "Bo3".into(),
            team_a: TeamView {
                label: "A".into(),
                name: "A".into(),
                score: None,
                winner: false,
                logo: String::new(),
                abbrev: String::new(),
            },
            team_b: TeamView {
                label: "B".into(),
                name: "B".into(),
                score: None,
                winner: false,
                logo: String::new(),
                abbrev: String::new(),
            },
            league_url: String::new(),
            begin_at_ms: ms,
            row_href: None,
            live_detail: String::new(),
        }
    }

    #[test]
    fn date_only_tft_star_uses_the_blank_clock() {
        let mut row = dv(43_200_000, "Thursday, January 1");
        assert_eq!(date_only_tft_begin_ms(&row), None);

        row.sport = Sport::Tft;
        assert_eq!(date_only_tft_begin_ms(&row), Some(43_200_000));

        row.clock_label = "12:00 PM".into();
        assert_eq!(date_only_tft_begin_ms(&row), None);
    }

    fn day(key: &str, label: &str, ms: &[(i64, &str)]) -> DayGroup {
        DayGroup {
            day_key: key.into(),
            last_day_key: None,
            day_label: label.into(),
            leagues: vec![LeagueGroup {
                league: "MSI".into(),
                series_name: "2026".into(),
                event_url: String::new(),
                bo: Some("Bo3".into()),
                matches: ms.iter().map(|(m, l)| dv(*m, l)).collect(),
            }],
        }
    }

    #[test]
    fn span_label_collapses_and_spans() {
        assert_eq!(
            span_from_date_labels("Friday, July 3", "Friday, July 3"),
            "Friday, July 3"
        );
        assert_eq!(
            span_from_date_labels("Friday, July 3", "Saturday, July 4"),
            "Friday–Saturday, July 3–4"
        );
        assert_eq!(
            span_from_date_labels("Friday, June 30", "Saturday, July 1"),
            "Friday, June 30 – Saturday, July 1"
        );
    }

    #[cfg(feature = "ssr")]
    fn rendered_day_heading(label: &str) -> String {
        let d = DayGroup {
            day_key: "2026-07-03".into(),
            last_day_key: None,
            day_label: label.into(),
            leagues: Vec::new(),
        };
        let html = day_html(d, "", false, false, HashSet::new(), false);
        let (_, heading) = html.split_once("<h2").expect("day heading");
        let (_, content) = heading.split_once('>').expect("heading opening tag");
        let (content, _) = content.split_once("</h2>").expect("heading closing tag");
        content.to_owned()
    }

    #[cfg(feature = "ssr")]
    #[test]
    fn day_heading_renders_clean_date_text() {
        for label in [
            "Friday–Saturday, July 3–4",
            "Friday, June 30 – Saturday, July 1",
            "Wednesday, June 24",
        ] {
            let html = rendered_day_heading(label);
            assert!(!html.contains(['\u{2060}', '\u{a0}']), "{html:?}");
            // The fixture text needs no HTML decoding. Skip tags and Leptos'
            // hydration markers while preserving the original spaces.
            let text: String = html
                .split('<')
                .map(|part| part.split_once('>').map_or(part, |(_, text)| text))
                .collect();
            assert_eq!(text, label);
        }
    }

    #[cfg(feature = "ssr")]
    #[test]
    fn day_heading_keeps_date_fragments_together() {
        for (label, fragments) in [
            ("Wednesday, June 24", &["Wednesday,", "June 24"][..]),
            (
                "Friday–Saturday, July 3–4",
                &["Friday–Saturday,", "July 3–4"],
            ),
            (
                "Friday, June 30 – Saturday, July 1",
                &["Friday,", "June 30 –", "Saturday,", "July 1"],
            ),
        ] {
            let html = rendered_day_heading(label);
            let expected = fragments
                .iter()
                .map(|part| format!(r#"<span class="day-label-part">{part}</span>"#))
                .collect::<Vec<_>>()
                .join(" ");
            assert!(html.contains(&expected), "expected {expected} in {html}");
        }
    }

    #[cfg(feature = "ssr")]
    #[test]
    fn day_heading_leaves_empty_and_non_date_labels_as_plain_text() {
        for label in ["", "Grand Finals", "Day 2"] {
            let html = rendered_day_heading(label).replace("<!>", "");
            assert_eq!(html, label);
        }
    }

    #[cfg(feature = "ssr")]
    #[test]
    fn day_heading_highlights_both_saturday_groups() {
        let days = chain_single_event_days(friday_saturday_days());
        assert_eq!(days.len(), 2);
        for (today, expected) in [("2026-07-04", "day-today"), ("2026-07-05", "day-past")] {
            for (i, day) in days.iter().enumerate() {
                let is_first = i == 0;
                let html = day_html(day.clone(), today, is_first, true, HashSet::new(), false);
                let (_, heading) = html.split_once("<h2").expect("day heading");
                let (tag, _) = heading.split_once('>').expect("heading opening tag");
                assert!(
                    tag.contains(&format!(" {expected}")),
                    "with today={today}, {} heading should have {expected}: <h2{tag}>",
                    day.day_label
                );
                if is_first {
                    assert!(html.contains(r#"id="day-2026-07-03""#));
                    let wrapper = if today == "2026-07-04" {
                        r#"<div class="day-head day-today">"#
                    } else {
                        r#"<div class="day-head">"#
                    };
                    assert!(
                        html.contains(wrapper),
                        "with today={today}, expected {wrapper}"
                    );
                }
            }
        }
    }

    fn friday_saturday_days() -> Vec<DayGroup> {
        let h = 3_600_000i64;
        let fri8 = 1_000_000_000_000i64;
        // Calendar-grouped input: Fri {8pm}, Sat {1am, 8pm}.
        let mut days = vec![
            day("2026-07-03", "Friday, July 3", &[(fri8, "Friday, July 3")]),
            day(
                "2026-07-04",
                "Saturday, July 4",
                &[
                    (fri8 + 5 * h, "Saturday, July 4"),  // Sat 1am (5h after Fri 8pm)
                    (fri8 + 24 * h, "Saturday, July 4"), // Sat 8pm (19h after Sat 1am)
                ],
            ),
        ];
        days[0].leagues[0].event_url = "https://example.com/msi".into();
        days
    }

    #[test]
    fn chain_single_event_merges_a_night_across_midnight() {
        let out = chain_single_event_days(friday_saturday_days());
        assert_eq!(out.len(), 2, "Fri8pm+Sat1am chain; Sat8pm is a new night");
        for night in &out {
            let lg = &night.leagues[0];
            assert_eq!(
                (
                    lg.league.as_str(),
                    lg.series_name.as_str(),
                    lg.event_url.as_str()
                ),
                ("MSI", "2026", "https://example.com/msi"),
            );
        }
        assert_eq!(out[0].leagues[0].matches.len(), 2);
        assert_eq!(out[0].day_key, "2026-07-03");
        assert_eq!(out[0].day_label, "Friday–Saturday, July 3–4");
        assert_eq!(out[0].last_day_key.as_deref(), Some("2026-07-04"));
        assert_eq!(out[1].last_day_key, None);
        assert_eq!(out[1].leagues[0].matches.len(), 1);
        assert_eq!(out[1].day_label, "Saturday, July 4");
    }

    #[test]
    fn up_next_skips_an_untimed_row_on_a_past_day() {
        let days = [
            day("2026-07-10", "Friday, July 10", &[(1, "Friday, July 10")]),
            day(
                "2026-07-11",
                "Saturday, July 11",
                &[(2, "Saturday, July 11")],
            ),
        ];
        let pick = |days: &[DayGroup], today: &str| {
            up_next_day(days, today).map(|(d, upcoming)| (d.day_key, upcoming))
        };
        let next = |key: &str| Some((key.to_string(), true));
        assert_eq!(pick(&days, "2026-07-10"), next("2026-07-10"));
        assert_eq!(pick(&days, "2026-07-11"), next("2026-07-11"));
        // Nothing left to play: the most recent day, not called next.
        assert_eq!(
            pick(&days, "2026-07-12"),
            Some(("2026-07-11".to_string(), false))
        );
        // A view with no today key skips nothing.
        assert_eq!(pick(&days, ""), next("2026-07-10"));
        assert_eq!(pick(&[], "2026-07-11"), None);

        // A live match counts on any day.
        let mut live = days.clone();
        live[0].leagues[0].matches[0].status = MatchStatus::Live;
        assert_eq!(pick(&live, "2026-07-11"), next("2026-07-10"));

        // So does a timed row: Friday's group can run past midnight into today.
        let mut late = days;
        late[0].leagues[0].matches[0].clock_label = "01:00".into();
        assert_eq!(pick(&late, "2026-07-11"), next("2026-07-10"));
    }

    #[test]
    fn chips_with_selected_orders_by_sport_then_name_and_keeps_selected() {
        // Mixed sports + out of order; one selected league is in the window (IEM),
        // one is out of window with a remembered sport (BLAST → Cs2), one out of
        // window with an unknown sport (Ghost → None).
        let available = vec![
            ("Worlds".to_string(), Sport::Lol),
            ("IEM".to_string(), Sport::Cs2),
            ("LCK".to_string(), Sport::Lol),
        ];
        let selected: HashSet<String> = ["IEM".into(), "BLAST".into(), "Ghost".into()]
            .into_iter()
            .collect();
        let mut sports = HashMap::new();
        sports.insert("BLAST".to_string(), Sport::Cs2); // remembered from a click
        let out = chips_with_selected(&available, &selected, &sports);
        let names: Vec<&str> = out.iter().map(|(n, _)| n.as_str()).collect();
        // Grouped by game type in Sport::ALL order (CS2 before LoL), alphabetical
        // within each; an out-of-window selection (BLAST) is sorted in; an
        // unknown-sport one (Ghost) sorts last; no duplicate for IEM.
        assert_eq!(names, vec!["BLAST", "IEM", "LCK", "Worlds", "Ghost"]);
        let by: HashMap<String, Option<Sport>> = out.iter().cloned().collect();
        assert_eq!(by.get("BLAST"), Some(&Some(Sport::Cs2)));
        assert_eq!(by.get("Ghost"), Some(&None));
    }

    /// A one-match day differing only in its formatted start time(s).
    fn day_with_time(clock: &str, venue: &str) -> DayGroup {
        let team = |label: &str| TeamView {
            label: label.into(),
            name: label.into(),
            score: None,
            winner: false,
            logo: String::new(),
            abbrev: String::new(),
        };
        DayGroup {
            day_key: "2026-06-21".into(),
            last_day_key: None,
            day_label: "Sunday, June 21".into(),
            leagues: vec![LeagueGroup {
                league: "LCK".into(),
                series_name: String::new(),
                event_url: String::new(),
                bo: None,
                matches: vec![MatchView {
                    id: 1,
                    sport: Sport::Lol,
                    league: "LCK".into(),
                    series_name: String::new(),
                    status: MatchStatus::Upcoming,
                    clock_label: clock.into(),
                    date_label: String::new(),
                    venue_label: venue.into(),
                    venue_name: String::new(),
                    venue_location: String::new(),
                    best_of: "Bo3".into(),
                    team_a: team("A"),
                    team_b: team("B"),
                    league_url: String::new(),
                    begin_at_ms: 0,
                    row_href: None,
                    live_detail: String::new(),
                }],
            }],
        }
    }

    #[test]
    fn day_key_follows_static_row_content() {
        type Change<'a> = &'a dyn Fn(&mut MatchView);
        let base = day_with_time("18:00", "");
        let key = |change: Change| {
            let mut d = base.clone();
            change(&mut d.leagues[0].matches[0]);
            day_content_hash(&d, "")
        };
        let same = key(&|_| ());
        let changes: [(&str, Change); 8] = [
            ("sport", &|m| m.sport = Sport::Cs2),
            ("opponent", &|m| m.team_b.label = "C".into()),
            ("opponent's short name", &|m| m.team_b.abbrev = "C".into()),
            ("opponent's full name", &|m| m.team_b.name = "C".into()),
            ("match ID", &|m| m.id += 1),
            ("best-of", &|m| m.best_of = "Bo5".into()),
            ("link", &|m| m.row_href = Some("/event/wrc/x".into())),
            ("status", &|m| m.status = MatchStatus::Finished),
        ];
        for (what, change) in changes {
            assert_ne!(key(change), same, "a new {what} must redraw the day");
        }
        let mut live = base;
        live.leagues[0].matches[0].status = MatchStatus::Live;
        let live_key = day_content_hash(&live, "");
        live.leagues[0].matches[0].status = MatchStatus::Finished;
        assert_ne!(day_content_hash(&live, ""), live_key);
    }

    #[test]
    fn day_key_ignores_live_values_and_final_corrections() {
        type Change<'a> = &'a dyn Fn(&mut MatchView);
        let changes: [(&str, Change); 6] = [
            ("clock tick", &|m| m.live_detail = "Q2 4:08".into()),
            ("first score", &|m| m.team_a.score = Some(2)),
            ("second score", &|m| m.team_b.score = Some(3)),
            ("missing score", &|m| m.team_b.score = None),
            ("winner reversed", &|m| {
                m.team_a.winner = false;
                m.team_b.winner = true;
            }),
            ("winner cleared", &|m| m.team_a.winner = false),
        ];
        let mut replaced = Vec::new();
        for status in [MatchStatus::Live, MatchStatus::Finished] {
            let mut day = day_with_time("18:00", "");
            let m = &mut day.leagues[0].matches[0];
            m.status = status;
            m.team_a.score = Some(1);
            m.team_b.score = Some(1);
            m.team_a.winner = true;
            let key = day_content_hash(&day, "");
            for (what, change) in changes {
                let mut updated = day.clone();
                change(&mut updated.leagues[0].matches[0]);
                if day_content_hash(&updated, "") != key {
                    replaced.push((status, what));
                }
            }
        }
        assert!(
            replaced.is_empty(),
            "these updates replace the day: {replaced:?}"
        );
    }

    #[test]
    fn day_key_follows_the_heading() {
        let mut d = day_with_time("18:00", "");
        let key = |today| day_content_hash(&d, today);
        assert_ne!(key("2026-06-20"), key("2026-06-21"));
        assert_ne!(key("2026-06-21"), key("2026-06-22"));
        assert_eq!(key("2026-06-22"), key("2026-06-23"));
        let before = key("2026-06-21");
        d.day_label = "Sunday–Monday, June 21–22".into();
        assert_ne!(day_content_hash(&d, "2026-06-21"), before);

        let mut span = day(
            "2026-12-31",
            "Thursday, December 31 – Saturday, January 2",
            &[],
        );
        span.last_day_key = Some("2027-01-02".into());
        assert_eq!(day_class(&span, ""), "day-title");
        assert_eq!(day_class(&span, "2026-12-30"), "day-title");
        let key = |today| day_content_hash(&span, today);
        assert_eq!(key("2026-12-31"), key("2027-01-01"));
        assert_eq!(key("2027-01-01"), key("2027-01-02"));
        assert_ne!(key("2027-01-02"), key("2027-01-03"));
    }

    /// Render an already-mounted row's own data against the updated schedule
    /// provided by [`ScheduleSection`].
    #[cfg(feature = "ssr")]
    async fn row_html(
        status: MatchStatus,
        own_scores: (Option<i64>, Option<i64>),
        update: Option<&dyn Fn(&mut MatchView)>,
        revealed: bool,
    ) -> String {
        // The resource needs an executor; another test may have set it already.
        let _ = any_spawner::Executor::init_tokio();
        let mut day = day_with_time("18:00", "");
        let row = &mut day.leagues[0].matches[0];
        row.status = status;
        row.live_detail = "Q2 4:08".into();
        (row.team_a.score, row.team_b.score) = own_scores;
        row.team_a.winner = status == MatchStatus::Finished;
        let m = row.clone();
        let owner = Owner::new();
        owner.set();
        provide_context(ShowScores(RwSignal::new(revealed)));
        if let Some(update) = update {
            update(row);
            // Ahead of the row, so matching on the id or the sport alone finds these.
            let other = |id, sport| MatchView {
                id,
                sport,
                live_detail: "another game's".into(),
                team_a: TeamView {
                    score: Some(8),
                    ..m.team_a.clone()
                },
                team_b: TeamView {
                    score: Some(9),
                    ..m.team_b.clone()
                },
                ..m.clone()
            };
            let others = [other(m.id, Sport::Cs2), other(m.id + 1, m.sport)];
            day.leagues[0].matches.splice(0..0, others);
            let schedule = ScheduleView {
                days: vec![day],
                ..ScheduleView::default()
            };
            let resource = Resource::new(|| (), move |()| std::future::ready(Ok(schedule.clone())));
            resource.await.expect("the schedule loads");
            provide_context(SportMode(RwSignal::new(false)));
            let none = RwSignal::new(HashSet::new());
            let _ = view! {
                <ScheduleSection resource=resource games=none leagues=none show_nav=false />
            };
        }
        view! { <MatchRow m=m show_bo=true push=false /> }.to_html()
    }

    #[cfg(feature = "ssr")]
    async fn live_row_html(page: Option<&dyn Fn(&mut MatchView)>, revealed: bool) -> String {
        row_html(MatchStatus::Live, (Some(1), Some(1)), page, revealed).await
    }

    #[cfg(feature = "ssr")]
    fn team_has_class(html: &str, side: char, class: &str) -> bool {
        let (_, tail) = html
            .split_once(&format!(r#"class="row-team row-{side}"#))
            .expect("the team cell is present");
        tail.split('"')
            .next()
            .is_some_and(|classes| classes.split_whitespace().any(|token| token == class))
    }

    #[cfg(feature = "ssr")]
    #[tokio::test]
    async fn a_live_row_shows_the_pages_detail_and_only_once_revealed() {
        let own = live_row_html(None, true).await;
        assert!(own.contains("Q2 4:08"), "no page schedule:\n{own}");
        let overtime = |m: &mut MatchView| m.live_detail = "OT 1:30".into();
        let ticked = live_row_html(Some(&overtime), true).await;
        assert!(
            ticked.contains("OT 1:30") && !ticked.contains("Q2 4:08"),
            "the page's detail replaces the row's own:\n{ticked}"
        );
        // The source can blank the detail between periods.
        let blank = live_row_html(Some(&|m| m.live_detail.clear()), true).await;
        assert!(!blank.contains("row-detail"), "{blank}");
        for page in [None, Some(&overtime as &dyn Fn(&mut MatchView))] {
            let hidden = live_row_html(page, false).await;
            assert!(
                !hidden.contains("row-detail"),
                "a hidden score hides its detail:\n{hidden}"
            );
        }
    }

    #[cfg(feature = "ssr")]
    #[tokio::test]
    async fn a_revealed_live_row_shows_both_current_scores() {
        let html = live_row_html(
            Some(&|m| {
                m.team_a.score = Some(2);
                m.team_b.score = Some(3);
            }),
            true,
        )
        .await;
        assert!(html.contains("2 – 3"), "current score missing:\n{html}");
        assert!(html.contains(r#"class="row-mid scored""#), "{html}");
    }

    #[cfg(feature = "ssr")]
    #[tokio::test]
    async fn a_live_row_with_new_scores_gains_a_reveal_control() {
        let html = row_html(
            MatchStatus::Live,
            (None, None),
            Some(&|m| {
                m.team_a.score = Some(2);
                m.team_b.score = Some(3);
            }),
            false,
        )
        .await;
        assert!(html.contains(r#"title="Show the live score""#), "{html}");
        assert!(!html.contains("2 – 3"), "{html}");
    }

    #[cfg(feature = "ssr")]
    #[tokio::test]
    async fn a_live_row_missing_either_score_loses_reveal_and_overtime() {
        let mut stale = Vec::new();
        for (a, b) in [(None, Some(3)), (Some(2), None)] {
            let html = live_row_html(
                Some(&|m| {
                    (m.team_a.score, m.team_b.score) = (a, b);
                    m.team_a.winner = true;
                    m.live_detail = "OT 1:30".into();
                }),
                true,
            )
            .await;
            if ["reveal-meta", "scored", "winner", "loser", "OT 1:30"]
                .iter()
                .any(|spoiler| html.contains(spoiler))
            {
                stale.push(((a, b), html));
            }
        }
        assert!(
            stale.is_empty(),
            "missing scores must hide spoilers: {stale:#?}"
        );
    }

    #[cfg(feature = "ssr")]
    #[tokio::test]
    async fn a_hidden_live_row_does_not_expose_current_scores_or_winners() {
        let html = live_row_html(
            Some(&|m| {
                m.team_a.score = Some(2);
                m.team_b.score = Some(3);
                m.team_b.winner = true;
                m.live_detail = "OT 1:30".into();
            }),
            false,
        )
        .await;
        assert!(html.contains(r#"title="Show the live score""#), "{html}");
        for spoiler in ["2 – 3", "scored", "winner", "loser", "OT 1:30"] {
            assert!(!html.contains(spoiler), "leaked {spoiler}:\n{html}");
        }
    }

    #[cfg(feature = "ssr")]
    #[tokio::test]
    async fn a_final_row_without_page_context_shows_its_own_result() {
        let html = row_html(MatchStatus::Finished, (Some(1), Some(1)), None, true).await;
        assert!(html.contains("1 – 1"), "{html}");
        assert!(team_has_class(&html, 'a', "winner"), "{html}");
        assert!(team_has_class(&html, 'b', "loser"), "{html}");
        assert!(html.contains(r#"title="Hide the final score""#), "{html}");
        assert!(!html.contains("row-detail"), "{html}");
    }

    #[cfg(feature = "ssr")]
    #[tokio::test]
    async fn a_final_row_shows_a_corrected_score() {
        let html = row_html(
            MatchStatus::Finished,
            (Some(1), Some(1)),
            Some(&|m| {
                m.team_a.score = Some(3);
                m.team_b.score = Some(2);
            }),
            true,
        )
        .await;
        assert!(html.contains("3 – 2"), "corrected score missing:\n{html}");
    }

    #[cfg(feature = "ssr")]
    #[tokio::test]
    async fn a_final_row_can_reverse_or_clear_the_winner_without_a_score_change() {
        let reversed = row_html(
            MatchStatus::Finished,
            (Some(1), Some(1)),
            Some(&|m| {
                m.team_a.winner = false;
                m.team_b.winner = true;
            }),
            true,
        )
        .await;
        let cleared = row_html(
            MatchStatus::Finished,
            (Some(1), Some(1)),
            Some(&|m| m.team_a.winner = false),
            true,
        )
        .await;
        assert!(reversed.contains("1 – 1") && cleared.contains("1 – 1"));
        assert_eq!(
            (
                team_has_class(&reversed, 'a', "loser"),
                team_has_class(&reversed, 'b', "winner"),
                cleared.contains("winner"),
                cleared.contains("loser"),
            ),
            (true, true, false, false),
            "winner reversed:\n{reversed}\nwinner cleared:\n{cleared}",
        );
    }

    #[test]
    fn day_content_hash_reflects_time_format() {
        // Flipping the 12h/24h clock reformats every row's time (e.g. "6:00 PM" →
        // "18:00"). The homepage `<For>` re-renders a day only when its content
        // hash changes, so the hash MUST fold in the formatted time — otherwise
        // toggling the clock leaves the on-screen times stale (the reported bug).
        let twelve = day_content_hash(&day_with_time("6:00 PM", "6:00 PM EDT"), "");
        let twenty_four = day_content_hash(&day_with_time("18:00", "18:00 EDT"), "");
        assert_ne!(
            twelve, twenty_four,
            "the formatted time must affect the day content hash"
        );
    }

    /// Server-renders `d` through `render_day` the way the home and day pages
    /// do (not event mode), with Web Push on or off. Provides the contexts the
    /// head and row ★s read, and the `<Router>` the title link needs.
    #[cfg(feature = "ssr")]
    fn day_html(
        d: DayGroup,
        today: &str,
        is_first: bool,
        show_earlier: bool,
        editions: HashSet<(Sport, String, String)>,
        push: bool,
    ) -> String {
        use leptos_router::{components::Router, location::RequestUrl};
        use std::collections::BTreeMap;
        Owner::new().with(|| {
            provide_context(RequestUrl::new("/"));
            provide_context(RwSignal::new(push.then(|| "test-vapid-key".to_string())));
            provide_context(Subscribed(RwSignal::new(HashSet::new())));
            // The per-match ★s' starred set.
            provide_context(RwSignal::new(HashSet::<String>::new()));
            provide_context(Excluded(RwSignal::new(HashSet::new())));
            provide_context(GlobalTimers(RwSignal::new(Vec::new())));
            provide_context(Overrides(RwSignal::new(BTreeMap::new())));
            provide_context(DateRange(RwSignal::new(None)));
            provide_context(EarlierDays(RwSignal::new(0)));
            provide_context(LaterDays(RwSignal::new(0)));
            let today = StoredValue::new(today.to_string());
            view! {
                <Router>{render_day(d, is_first, today, &editions, false, show_earlier, push)}</Router>
            }
            .to_html()
        })
    }

    /// The opening tag of the element ahead of each league head's title (its ★
    /// slot), or `None` for a head with nothing there.
    #[cfg(feature = "ssr")]
    fn head_slots(html: &str) -> Vec<Option<&str>> {
        html.split(r#"<div class="league-head">"#)
            .skip(1)
            .map(|head| {
                let title = head.find("<h3").expect("every league head has a title");
                first_element_tag(&head[..title])
            })
            .collect()
    }

    /// The first element's opening tag in `html`, skipping the comments and
    /// `<!>` markers the renderer leaves for hydration (they take no space).
    #[cfg(feature = "ssr")]
    fn first_element_tag(mut html: &str) -> Option<&str> {
        loop {
            let tag = &html[html.find('<')?..];
            if let Some(comment) = tag.strip_prefix("<!--") {
                html = &comment[comment.find("-->")? + 3..];
            } else if let Some(marker) = tag.strip_prefix("<!") {
                html = marker;
            } else {
                return Some(&tag[..=tag.find('>')?]);
            }
        }
    }

    /// The rows always reserve their leading ★/bar column (see `MatchRow`), so a
    /// league title only lines up with the row times below it when its head
    /// keeps the ★'s slot too. With push off a head used to have no slot at all:
    /// the title sat ~22px left of the times, on top of the group's grey rail.
    #[cfg(feature = "ssr")]
    #[test]
    fn league_heads_keep_the_star_slot_with_push_on_or_off() {
        // A wholly finished edition, then one with a session still to come.
        let mut over = group(Sport::Cs2, "IEM", "Cologne", 1);
        for m in &mut over.matches {
            m.status = MatchStatus::Finished;
        }
        let upcoming = group(Sport::Lol, "MSI", "2026", 2);
        let editions: HashSet<_> = [(Sport::Lol, "MSI".to_string(), "2026".to_string())].into();
        let d = DayGroup {
            day_key: "2026-07-03".into(),
            last_day_key: None,
            day_label: "Friday, July 3".into(),
            leagues: vec![over, upcoming],
        };
        let spacer = |t: &&str| {
            t.starts_with("<button") && t.contains(r#"class="sub-star league-head-spacer""#)
        };

        // Push on: the finished edition keeps the spacer and the upcoming one
        // shows the live ★.
        let on = day_html(d.clone(), "", false, false, editions.clone(), true);
        let slots = head_slots(&on);
        assert_eq!(slots.len(), 2, "two league heads in:\n{on}");
        assert!(
            slots[0].as_ref().is_some_and(spacer),
            "push on: the finished head keeps the spacer, got {:?}",
            slots[0],
        );
        assert!(
            slots[1].is_some_and(|t| t.starts_with("<button")
                && t.contains(r#"class="sub-star"#)
                && !t.contains("league-head-spacer")
                && !t.contains("event-hidden")),
            "push on: the upcoming head shows the live ★, got {:?}",
            slots[1],
        );

        // Push off: nothing to subscribe with, so both heads hold the invisible
        // spacer. Leaving the slot empty, or hiding the ★ with `display: none`,
        // would collapse it.
        let off = day_html(d, "", false, false, editions, false);
        let slots = head_slots(&off);
        assert!(
            slots.len() == 2 && slots.iter().all(|s| s.as_ref().is_some_and(spacer)),
            "push off: every head must keep the ★ slot as the spacer, got {slots:?}",
        );
    }
}
