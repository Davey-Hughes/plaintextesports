//! The match-detail page: the detail view, streams, per-game series rows, and
//! the F1 / motorsport result views.
use crate::app::pages::home::motorsport_watch;
use crate::app::prelude::*;
use leptos::prelude::*;
use leptos_router::components::A;
use leptos_router::hooks::use_params;
use leptos_router::params::Params;

#[derive(Params, PartialEq, Clone)]
pub(crate) struct DetailParams {
    /// The sport slug segment, e.g. `"mlb"` (see [`crate::types::match_path`]).
    sport: String,
    /// The source match id segment.
    id: i64,
}

/// Stable in-page anchor for an F1 session/section (e.g. "Practice 1" →
/// "f1sec-practice-1"), shared by the section ids and the jump-to nav.
pub(crate) fn f1_anchor(name: &str) -> String {
    format!("f1sec-{}", name.to_lowercase().replace(' ', "-"))
}

#[component]
pub(crate) fn F1Results(results: Vec<F1Result>, season: i64, round: i64) -> impl IntoView {
    motorsport_results(
        results
            .into_iter()
            .map(|F1Result { session, rows }| ResultSection {
                anchor: f1_anchor(&session),
                key: format!("f1res:{season}:{round}:{session}"),
                title: session,
                rows: rows
                    .into_iter()
                    .map(|row| ResultRow {
                        pos: row.pos,
                        name: row.driver,
                        codriver: String::new(),
                        team: row.constructor,
                        time: row.detail,
                        flag: row.flag,
                        logo: row.constructor_logo,
                        abbrev: row.constructor_abbrev,
                    })
                    .collect(),
            })
            .collect(),
    )
}

/// Stable in-page anchor for a motorsport result section (e.g. "Overall
/// classification" → "motorsec-overall-classification"), shared by the section
/// ids and the event page's jump-to nav.
pub(crate) fn motor_anchor(name: &str) -> String {
    format!("motorsec-{}", name.to_lowercase().replace(' ', "-"))
}

/// Finished WRC/WEC/MotoGP classifications. The event edition or match id in
/// `key_prefix` keeps each page's reveals distinct.
#[component]
// A `#[component]` prop. Leptos generates a props struct from this signature
// and `view!` builds it at the call site, so props are owned by construction —
// a borrowed prop would need a lifetime the macro has no way to name.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn MotorResultsView(results: Vec<MotorResult>, key_prefix: String) -> impl IntoView {
    motorsport_results(
        results
            .into_iter()
            .map(|MotorResult { title, rows }| ResultSection {
                anchor: motor_anchor(&title),
                key: format!("{key_prefix}:{title}"),
                title,
                rows: rows
                    .into_iter()
                    .map(|row| ResultRow {
                        pos: row.pos,
                        name: row.name,
                        codriver: row.codriver,
                        team: row.team,
                        time: row.time,
                        flag: row.flag,
                        logo: String::new(),
                        abbrev: String::new(),
                    })
                    .collect(),
            })
            .collect(),
    )
}

struct ResultSection {
    anchor: String,
    key: String,
    title: String,
    rows: Vec<ResultRow>,
}

struct ResultRow {
    pos: String,
    name: String,
    codriver: String,
    team: String,
    time: String,
    flag: String,
    logo: String,
    abbrev: String,
}

fn motorsport_results(results: Vec<ResultSection>) -> impl IntoView {
    let sections = results
        .into_iter()
        .map(|ResultSection { anchor, key, title, rows }| {
            let (revealed, toggle) = section_reveal(key);
            let count = rows.len();
            let rows = StoredValue::new(rows);
            // Keep positions visible so revealing doesn't shift the page.
            // Names, times, flags and logos can all give away the result.
            let order = move || {
                let show = revealed.get();
                rows.with_value(|rows| {
                    rows.iter()
                        .map(|row| {
                            view! {
                                <li class="f1-row">
                                    <span class="f1-pos">{row.pos.clone()}</span>
                                    <span class="f1-driver">
                                        {show.then(|| (team_logo(&row.flag, "f1-flag"), row.name.clone()))}
                                        {(show && !row.codriver.is_empty()).then(|| {
                                            view! { <span class="motor-codriver">{row.codriver.clone()}</span> }
                                        })}
                                    </span>
                                    <span class="f1-con">
                                        {show.then(|| {
                                            (clogo_icon(&row.logo), team_cell(row.team.clone(), row.abbrev.clone()))
                                        })}
                                    </span>
                                    <span class="f1-detail">{show.then(|| row.time.clone())}</span>
                                </li>
                            }
                        })
                        .collect_view()
                })
            };
            view! {
                <div class="f1-session" id=anchor>
                    <button class="f1-session-head" on:click=toggle>
                        <span class="f1-session-name">{title}</span>
                        <span class="f1-session-toggle">
                            {move || {
                                if revealed.get() {
                                    "hide results".to_string()
                                } else {
                                    format!("show results ({count})")
                                }
                            }}
                        </span>
                    </button>
                    <ol class="f1-order">{order}</ol>
                </div>
            }
        })
        .collect_view();
    view! {
        <section class="detail-section">
            <h2 class="section-title f1-results-title">"Results"</h2>
            {sections}
        </section>
    }
}

/// A results load: the match uid it was for, and what came back.
type ResultsLoad = Result<(String, MatchResults), ServerFnError>;

/// The last good results load, as `(uid it was for, results)`, once another
/// load lands: a good load replaces it; a failed one keeps it, so a blip doesn't
/// blank the sections that render from it.
fn after_load(
    last: Option<(String, MatchResults)>,
    loaded: Option<ResultsLoad>,
) -> Option<(String, MatchResults)> {
    match loaded {
        Some(Ok(load)) => Some(load),
        _ => last,
    }
}

/// The results to render for the match on screen: the last good load, only if
/// it was for that match, so another match's results never show.
fn results_for(last: Option<&(String, MatchResults)>, uid: &str) -> Option<MatchResults> {
    last.filter(|(u, _)| u == uid).map(|(_, r)| r.clone())
}

/// What a match page's results-driven sections (the F1/motor results and the
/// game stats) render from. Once the match on screen has a good load they read
/// `shown`, which never suspends, so rebuilding [`detail_view`] on each live
/// tick leaves them in place whatever the resource is doing. Before that (the
/// server's render, a match's first load) they read the resource inside a
/// `Transition` with [`PageResults::first_load`].
#[derive(Clone, Copy)]
pub(crate) struct PageResults {
    resource: JsonResource<ResultsLoad>,
    last_good: RwSignal<Option<(String, MatchResults)>>,
}

impl PageResults {
    fn shown(self, uid: &str) -> Option<MatchResults> {
        self.last_good.with(|last| results_for(last.as_ref(), uid))
    }

    /// The results of the first load for the match on screen. It reads the
    /// resource, so call it inside a `Transition`.
    fn first_load(self, uid: &str) -> Option<MatchResults> {
        self.resource.with(|r| match r {
            Some(Ok((loaded_uid, results))) if loaded_uid == uid => Some(results.clone()),
            _ => None,
        })
    }
}

/// Whether the page's match is live — the page refetches every 15 s while it is.
fn match_is_live(d: &MatchDetail) -> bool {
    d.match_view
        .as_ref()
        .is_some_and(|m| m.status == MatchStatus::Live)
}

#[component]
pub(crate) fn MatchDetailPage() -> impl IntoView {
    let params = use_params::<DetailParams>();
    // Use the same uid as the rendered detail, including on older `/match/f1/`
    // links whose route sport differs from the canonical slug.
    let uid = Memo::new(move |_| {
        params
            .get()
            .ok()
            .and_then(|p| Sport::from_filter(&p.sport).map(|sport| match_uid(sport, p.id)))
            .unwrap_or_default()
    });
    let hour24 = use_context::<RwSignal<bool>>().expect("hour24 context");
    let tz = use_context::<RwSignal<String>>().expect("tz context");
    let detail = json_resource(
        move || (uid.get(), tz.get(), hour24.get()),
        |(uid, tz, h)| async move { get_match_detail(uid, tz, h).await },
    );
    // A live match refetches every 15 s; anything else stays put, as before.
    setup_autorefresh(detail, match_is_live, false);
    let last_detail = RwSignal::new(None);
    Effect::new(move |_| {
        if let Some(Ok(d)) = detail.get() {
            last_detail.set(d.found.then_some(d));
        }
    });
    // The on-demand results load on their own resource so a slow (or 500ing)
    // upstream never delays the header — see `detail_view`. Each load carries the
    // uid it was for.
    let resource = json_resource(
        move || (uid.get(), tz.get(), hour24.get()),
        |(uid, tz, h)| async move {
            get_match_results(uid.clone(), tz, h)
                .await
                .map(|r| (uid, r))
        },
    );
    // The last good load, kept on the client only: the server renders the first
    // load through a `Transition` (see `PageResults`).
    let last_good = RwSignal::new(None);
    Effect::new(move |_| {
        let loaded = resource.get();
        last_good.update(|last| *last = after_load(last.take(), loaded));
    });
    let results = PageResults {
        resource,
        last_good,
    };
    // The detail tells us to retry even if the first results request failed
    // or saw the match as upcoming. Only the feed can settle a loaded box score.
    let needs_refresh = Memo::new(move |_| {
        uid.with(|uid| {
            let pending = last_good.with(|r| match r {
                Some((loaded_uid, r)) if loaded_uid == uid => {
                    r.box_score.as_ref().map(|b| b.pending)
                }
                _ => None,
            });
            pending.unwrap_or_else(|| {
                last_detail.with(|d| {
                    d.as_ref().is_some_and(|d: &MatchDetail| {
                        d.has_box_score
                            && d.match_view.as_ref().is_some_and(|m| {
                                matches!(m.status, MatchStatus::Live | MatchStatus::Finished)
                                    && m.uid() == *uid
                            })
                    })
                })
            })
        })
    });
    setup_autorefresh_in_place(resource, needs_refresh);
    view! {
        // Transition, not Suspense: the resource is keyed on tz/hour24, so toggling
        // the timezone or 12/24h clock while reading a match refetches in place —
        // Transition keeps the match on screen instead of flashing "loading…".
        <Transition fallback=|| view! { <p class="loading">"loading…"</p> }>
            {move || {
                detail
                    .get()
                    .map(|res| {
                        let shown = match res {
                            Ok(d) => d.found.then_some(d),
                            Err(_) => uid.with_untracked(|uid| {
                                last_detail.with_untracked(|d| {
                                    d.as_ref()
                                        .filter(|d| d.match_view.as_ref().is_some_and(|m| m.uid() == *uid))
                                        .cloned()
                                })
                            }),
                        };
                        shown.map_or_else(
                            || view! { <p class="empty">"Match not found."</p> }.into_any(),
                            |d| detail_view(d, results).into_eager_any(),
                        )
                    })
            }}
        </Transition>
    }
}

// One component is one `view!` tree. Splitting it means inventing child
// components whose only job is to make this number smaller, which moves the
// markup somewhere else rather than simplifying it.
#[allow(clippy::too_many_lines)]
pub(crate) fn detail_view(d: MatchDetail, results: PageResults) -> impl IntoView {
    let MatchDetail {
        match_view,
        has_box_score,
        streams,
        event,
        stages,
        series,
        source_link,
        ..
    } = d;
    let m = match_view.expect("found implies match_view");
    let player_league = player_league(m.sport, &m.league);
    // This match's time is the reveal "end" for every section reveal on the page
    // (its results, the series rows), so they prune ~a week past the match.
    provide_context(RevealEnd(m.begin_at_ms));
    // Per-page reveal key for a motorsport (WRC/MotoGP) result section.
    let motor_reveal_key = format!("motorres:{}", m.id);
    // For an F1 session page, derive (season, round) from the id encoding
    // (season*100_000 + round*100 + session_ord) so the results section shares
    // the GP event page's per-session reveal key.
    let (f1_season, f1_round) = (m.id / 100_000, (m.id / 100) % 1000);
    let status_label = match m.status {
        MatchStatus::Live => "LIVE",
        MatchStatus::Finished => "Final",
        MatchStatus::Canceled => "Canceled",
        MatchStatus::Upcoming => "",
    };
    // The meta line is split so the date+time can swap to the venue-local time on
    // click (blue), like the schedule rows. Lead = event name; the middle is the
    // clickable when; trail = best-of + status.
    let event_name = full_event_name(&m.league, &m.series_name);
    // The reveal for the event this match belongs to — the same switch its event
    // page carries, keyed by the event's canonical path: literally the path the
    // event link in the meta line below points at, so the key can't drift from the
    // event it names. Provided as context (before the gates below read it) so every
    // reveal on this page ORs it in, which is what makes a reveal turned on from the
    // event page still hold when you click through to one of its matches.
    //
    // The end recorded here is only this match's time, not the event's last — see
    // `reveal::upsert`, which keeps the later end so touching from here can't drag
    // the event's end backwards.
    let event_reveal = (!event_name.is_empty()).then(|| {
        // The registry has to exist before `page_reveal` captures it; the gates
        // below fill it in as they render, ahead of any click on the control.
        provide_context(PageRevealKeys::new());
        let (revealed, toggle) = page_reveal(&event_path(m.sport, &event_name), m.begin_at_ms);
        provide_context(PageScores(revealed));
        provide_context(FlashPageScores(RwSignal::new(0)));
        (revealed, toggle)
    });
    // Motorsport series have no per-event broadcast data; show the stable
    // per-series service link(s) (F1 TV, Rally.TV, WEC on YouTube, MotoGP
    // VideoPass) — the same links the event page carries. Empty for other sports.
    let motor_watch: Vec<(&'static str, &'static str)> = motorsport_watch(&m.league).to_vec();
    // WEC's race broadcast is its YouTube channel; live-badge it during a session.
    let wec_live = (m.league == "WEC").then(|| {
        json_resource(
            || (),
            |()| async move {
                get_youtube_live("@FIAWEC".to_string())
                    .await
                    .unwrap_or_default()
            },
        )
    });
    let when_local = [m.date_label.clone(), m.clock_label.clone()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let venue_when = m.venue_label.clone();
    // Where a live game is ("Q2 4:08"), appended to the trail while the score is
    // revealed — the same rule the schedule rows follow.
    let live_detail = m.live_detail.clone();
    let trail = [m.best_of.clone(), status_label.to_string()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    // "Venue · City, Country" (whichever the source provides); empty for esports.
    let venue_line = [m.venue_name.trim(), m.venue_location.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");

    // Shared venue-time toggle (same one the schedule rows use), so the date+time
    // swaps to the venue's local date+time when clicked.
    let show_venue = use_context::<ShowVenue>().map(|s| s.0);
    let has_venue = !venue_when.is_empty();
    let venue_shown = move || show_venue.is_some_and(|sv| sv.get());
    let toggle_venue = move |ev: leptos::ev::MouseEvent| {
        ev.prevent_default();
        ev.stop_propagation();
        if let Some(sv) = show_venue {
            sv.update(|v| *v = !*v);
        }
    };
    let venue_title = move || {
        if venue_shown() {
            "Click to hide the local time at the venue"
        } else {
            "Click to show the local time at the venue"
        }
    };

    let muid = m.uid();
    let motor_uid = muid.clone();
    let is_live = m.status == MatchStatus::Live;
    let live_box_score = is_live && has_box_score;
    let box_score_expected =
        has_box_score && matches!(m.status, MatchStatus::Live | MatchStatus::Finished);
    // Esports stream handling (call the live-stream enrichment resource + render
    // url-derived stream rows) — TFT joins CS2/LoL here: its CompeteTFT streams
    // enrich with Twitch/YouTube viewers the same way (co-stream discovery stays
    // CS2/LoL-only, gated separately in `live_streams_for`).
    let is_esports = m.sport.esports();
    let (sa, sb) = (m.team_a.score, m.team_b.score);
    let has_score = sa.is_some() && sb.is_some();
    // "Played" = under way or done (an upcoming match can still carry a 0-0
    // placeholder score, so a score alone isn't enough).
    let played = matches!(m.status, MatchStatus::Live | MatchStatus::Finished) && has_score;
    let (win_a, win_b) = (m.team_a.winner, m.team_b.winner);
    let sep = versus_sep(m.sport);
    // F1 (and any single-entity sport) has no opponent: the title is the one
    // session label, with no "vs"/"at" separator and no empty second team.
    let is_solo = m.sport.single_entity();
    let sport = m.sport;
    let star_begin_ms = date_only_tft_begin_ms(&m);
    let (team_a, team_b) = (m.team_a.label, m.team_b.label);
    let (name_a, name_b) = (m.team_a.name, m.team_b.name);
    let (logo_a, logo_b) = (m.team_a.logo, m.team_b.logo);

    // Per-match "remind me" ★ beside the title — the same control the schedule
    // rows carry, so a match can be subscribed to straight from its own page. Only
    // for an upcoming match (a past/live/finished one can't be reminded about) and
    // only once Web Push is available (read reactively, so it appears after the key
    // resolves). Captured here before the title view consumes the names.
    let star_upcoming = matches!(m.status, MatchStatus::Upcoming);
    let (star_id, star_game, star_league) = (m.id, m.sport, m.league.clone());
    let (star_a, star_b) = (name_a.clone(), name_b.clone());
    let star_event =
        (star_begin_ms.is_some() && !m.series_name.is_empty()).then(|| event_name.clone());
    let vapid_ctx = use_context::<RwSignal<Option<String>>>();
    let match_star = move || {
        let push = vapid_ctx.is_some_and(|v| v.with(std::option::Option::is_some));
        (star_upcoming && push).then(|| {
            view! {
                <StarButton
                    id=star_id
                    sport=star_game
                    league=star_league.clone()
                    team_a=star_a.clone()
                    team_b=star_b.clone()
                    date_only_tft_begin_ms=star_begin_ms
                    date_only_tft_event=star_event.clone()
                />
            }
        })
    };

    // Scores/standings/bracket are spoilers: reveal when a broad reveal is on (the
    // global toggle or this event's) or this match was individually revealed
    // (persisted, shared with the list).
    let global = use_context::<ShowScores>().map(|s| s.0);
    let revealed = use_context::<RevealedMatches>().map(|r| r.0);
    let (page, _) = page_scores_ctx();
    // Announce this match so the event switch's OFF clears its reveal too.
    register_page_match(&muid);
    let reveal = {
        let muid = muid.clone();
        Memo::new(move |_| {
            global.is_some_and(|g| g.get())
                || page.is_some_and(|p| p.get())
                || revealed.is_some_and(|r| r.with(|set| set.contains(&muid)))
        })
    };
    // Per-match reveal button (hidden when a broader reveal already shows all).
    let toggle = reveal_toggler(revealed, muid.clone(), m.begin_at_ms);
    // Hide the reveal toggle when a broader reveal already shows all — its own
    // switch is the one to turn off, and the event-scoped control next to the event
    // name below is where that happens — or when the match hasn't been played yet
    // (nothing to reveal).
    let toggle_hidden =
        move || global.is_some_and(|g| g.get()) || page.is_some_and(|p| p.get()) || !played;

    view! {
        <article class="detail">
            <A href="/">"← schedule"</A>
            <div class="detail-title-row">
                {match_star}
                <h1 class="detail-title match-title" class:detail-title-solo=is_solo>
                {if is_solo {
                    view! {
                        <span class="detail-team detail-solo">
                            {team_logo(&logo_a, "team-logo-lg")}
                            {team_a}
                        </span>
                    }
                    .into_any()
                } else {
                    view! {
                        <span
                            class="detail-team"
                            class:winner=move || reveal.get() && win_a
                            class:loser=move || reveal.get() && win_b
                        >
                            {team_logo(&logo_a, "team-logo-lg")}
                            {team_link(sport, team_a, &name_a)}
                        </span>
                        <span class="detail-score">
                            {move || {
                                if reveal.get() && has_score {
                                    format!("{} – {}", sa.unwrap_or(0), sb.unwrap_or(0))
                                } else {
                                    sep.to_string()
                                }
                            }}
                        </span>
                        <span
                            class="detail-team"
                            class:winner=move || reveal.get() && win_b
                            class:loser=move || reveal.get() && win_a
                        >
                            {team_link(sport, team_b, &name_b)}
                            {team_logo(&logo_b, "team-logo-lg")}
                        </span>
                    }
                    .into_any()
                }}
                </h1>
                // The per-match reveal toggle rides at the right end of the
                // matchup row (played matches only; never with the ★, which is
                // upcoming-only), instead of crowding the meta line below.
                {move || {
                    let toggle = toggle.clone();
                    (!toggle_hidden())
                        .then(move || {
                            view! {
                                <button class="toggle detail-scores-toggle" on:click=toggle>
                                    {move || if reveal.get() { "hide scores" } else { "show scores" }}
                                </button>
                            }
                        })
                }}
            </div>
            <div class="detail-meta">
                <span class="detail-meta-line">
                    <span class="detail-event">
                        <A href=event_path(sport, &event_name)>{event_name.clone()}</A>
                        // Sits with the event's name, not the matchup above: that's
                        // what tells you it covers the whole event, and why it's
                        // labelled the same bare "scores" as on the event page while
                        // the matchup's own button stays "show scores".
                        {event_reveal
                            .map(|(revealed, toggle)| {
                                view! {
                                    <PageScoresToggle
                                        revealed=revealed
                                        toggle=toggle
                                        class="meta-scores-toggle"
                                    />
                                }
                            })}
                        " · "
                    </span>
                    {if has_venue {
                        let local = when_local.clone();
                        let venue = venue_when.clone();
                        view! {
                            <span
                                class="detail-when row-time-tz"
                                class:on=venue_shown
                                title=venue_title
                                on:click=toggle_venue
                            >
                                {move || if venue_shown() { venue.clone() } else { local.clone() }}
                            </span>
                        }
                        .into_any()
                    } else {
                        view! { <span>{when_local.clone()}</span> }.into_any()
                    }}
                    {(!trail.is_empty()).then(|| format!(" · {trail}"))}
                    {move || {
                        (reveal.get() && !live_detail.is_empty())
                            .then(|| format!(" · {live_detail}"))
                    }}
                </span>
            </div>
            {(!venue_line.is_empty())
                .then(|| view! { <div class="detail-venue">{venue_line}</div> })}
            {source_link.map(|s| view! {
                <p class="event-link">
                    <a href=s.url target="_blank" rel="noreferrer">
                        {format!("view on {} ↗", s.label)}
                    </a>
                </p>
            })}
            {(!motor_watch.is_empty()).then(|| {
                let links = motor_watch
                    .iter()
                    .enumerate()
                    .map(|(i, (name, url))| view! {
                        {(i > 0).then(|| view! { <span class="sep">" · "</span> })}
                        <a href=*url target="_blank" rel="noreferrer">
                            {format!("{name} ↗")}
                        </a>
                    })
                    .collect_view();
                let wec_badge = wec_live.map(|res| view! {
                    <Transition fallback=|| ().into_any()>
                        {move || res.get().flatten().map(|v| {
                            let n = if v > 0 { format!(" · {}", fmt_viewers(v)) } else { String::new() };
                            view! { <span class="stream-live">"● live"{n}</span> }
                        })}
                    </Transition>
                });
                view! { <p class="event-link event-watch">"watch · "{links}{wec_badge}</p> }
            })}
            {if is_esports {
                let base = streams.clone();
                let uid_key = muid.clone();
                let live = json_resource(
                    move || uid_key.clone(),
                    |uid| async move { get_live_streams(uid).await.unwrap_or_default() },
                );
                let fallback_base = base.clone();
                view! {
                    // Transition: the snapshot streams show immediately; when the
                    // Twitch resource resolves, swap to the enriched list (live
                    // badges + co-streamers) without flashing a loader.
                    <Transition fallback=move || {
                        view! { <StreamsList streams=fallback_base.clone() /> }
                    }>
                        {move || {
                            let base = base.clone();
                            live.get().map(move |enriched| {
                                let list = if enriched.is_empty() { base.clone() } else { enriched };
                                view! { <StreamsList streams=list /> }
                            })
                        }}
                    </Transition>
                }
                .into_any()
            } else {
                view! { <StreamsList streams=streams /> }.into_any()
            }}
            // Results load on their own resource (not with the header), so a slow or
            // 500ing upstream never delays the title/meta. F1 → that session's
            // finishing order; WRC/WEC/MotoGP → its classification; a finished
            // result-bearing session with nothing to show → "results not available".
            // Spoiler-gated; absent for upcoming / non-result sessions. Rendered from
            // the last good load once there is one (see `PageResults`).
            {move || {
                if let Some(r) = results.shown(&motor_uid) {
                    results_section(r, f1_season, f1_round, motor_reveal_key.clone())
                } else {
                    let motor_key = motor_reveal_key.clone();
                    let uid = motor_uid.clone();
                    view! {
                        // Transition, not Suspense, for the first load only: once there is
                        // a copy, `results.shown` above renders it through a clock/timezone
                        // toggle's refetch, so the loading state never flashes again.
                        <Transition fallback=|| {
                            view! {
                                <section class="detail-section">
                                    <p class="loading">"loading…"</p>
                                </section>
                            }
                        }>
                            {move || {
                                results
                                    .first_load(&uid)
                                    .map(|r| results_section(r, f1_season, f1_round, motor_key.clone()))
                            }}
                        </Transition>
                    }
                    .into_any()
                }
            }}
            // MLB series between the two teams. Each sport row reveals on its own
            // (shared with the schedule); the record line waits until every played
            // sport is revealed, so it never leaks the leader ahead of the scores.
            {(!series.games.is_empty())
                .then(|| {
                    // Series games are MLB; key by uid like the per-match set.
                    let played_ids: Vec<String> = series
                        .games
                        .iter()
                        .filter(|g| {
                            matches!(g.status, MatchStatus::Live | MatchStatus::Finished)
                                && g.score_a.is_some()
                                && g.score_b.is_some()
                        })
                        .map(|g| crate::types::match_uid(Sport::Mlb, g.match_id))
                        .collect();
                    let global = use_context::<ShowScores>().map(|s| s.0);
                    let revealed = use_context::<RevealedMatches>().map(|r| r.0);
                    let (page, _) = page_scores_ctx();
                    // The series' other matches are on this page too, so the event
                    // switch's OFF clears their reveals with everything else.
                    for id in &played_ids {
                        register_page_match(id);
                    }
                    let record_reveal = Memo::new(move |_| {
                        global.is_some_and(|g| g.get())
                            || page.is_some_and(|p| p.get())
                            || (!played_ids.is_empty()
                                && revealed.is_some_and(|r| {
                                    r.with(|set| played_ids.iter().all(|id| set.contains(id)))
                                }))
                    });
                    view! { <SeriesSection series=series record_reveal=record_reveal /> }
                })}
            // The event's stage combo (Swiss grid/list + playoff bracket), same as
            // the event page; each section self-gates its own reveal (shared,
            // persisted). Empty sections render nothing.
            {(!event.is_empty())
                .then(|| view! { <EventStageCombo event=event swiss_grid=RwSignal::new(true) /> })}
            // MLB has no per-event standings; show the two teams' division tables.
            {(!stages.is_empty()).then(|| view! { <EventStages stages=stages /> })}
            // Game stats (box score) — shown automatically, below the standings. On
            // its own resource (like the results above) so a slow MLB API never
            // blocks the header; a tz/hour24 toggle refetches it in place. Rendered
            // from the last good load once there is one, so neither a detail rebuild
            // nor a failed refetch takes it off the page.
            {move || {
                let shown = results.shown(&muid);
                if shown.is_some() || live_box_score {
                    game_stats(shown, muid.clone(), is_live, box_score_expected, player_league).into_any()
                } else {
                    let key = muid.clone();
                    let fallback_key = key.clone();
                    view! {
                        <Transition fallback=move || game_stats(None, fallback_key.clone(), false, box_score_expected, player_league)>
                            {move || {
                                game_stats(results.first_load(&key), key.clone(), false, box_score_expected, player_league)
                            }}
                        </Transition>
                    }
                    .into_any()
                }
            }}
        </article>
    }
}

/// The results section for a session that has one: an F1 session's finishing
/// order, a WRC stage's or MotoGP/WEC session's classification, or a note that a
/// finished session's results aren't available. Nothing otherwise.
fn results_section(r: MatchResults, season: i64, round: i64, motor_key: String) -> AnyView {
    if let Some(fr) = r.f1_result {
        view! { <F1Results results=vec![fr] season=season round=round /> }.into_eager_any()
    } else if let Some(mr) = r.motor_result {
        view! { <MotorResultsView results=vec![mr] key_prefix=motor_key /> }.into_eager_any()
    } else if r.unavailable {
        view! {
            <section class="detail-section">
                <h2 class="section-title f1-results-title">"Results"</h2>
                <p class="empty">"results not available"</p>
            </section>
        }
        .into_any()
    } else {
        ().into_any()
    }
}

/// Keep the header visible while a supported game awaits its first box score.
fn game_stats(
    r: Option<MatchResults>,
    key: String,
    live: bool,
    expected: bool,
    player_league: Option<&'static str>,
) -> Option<impl IntoView> {
    r.and_then(|r| r.box_score)
        .or_else(|| {
            expected.then(|| BoxScore {
                pending: true,
                ..Default::default()
            })
        })
        .map(|bs| view! { <BoxScoreView box_score=bs key=key live=live player_league=player_league /> })
}

/// Split a stream URL into a friendly (site, channel), e.g.
/// "<https://www.twitch.tv/esl_csgo>" → ("Twitch", "`esl_csgo`").
pub(crate) fn stream_parts(url: &str) -> (String, String) {
    let after = url
        .split_once("//")
        .map_or(url, |(_, rest)| rest)
        .trim_end_matches('/');
    let (domain, path) = after.split_once('/').unwrap_or((after, ""));
    let domain = domain.trim_start_matches("www.");
    // The channel/handle is the path (drop any query string).
    let channel = path.split('?').next().unwrap_or("").trim_matches('/');
    if domain.contains("twitch") {
        ("Twitch".into(), channel.into())
    } else if domain.contains("youtube") || domain.contains("youtu.be") {
        ("YouTube".into(), youtube_channel(domain, channel))
    } else if domain.contains("kick") {
        ("Kick".into(), channel.into())
    } else if domain.contains("afreeca") || domain.contains("sooplive") || domain.contains("soop") {
        ("SOOP".into(), channel.into())
    } else if domain.contains("bilibili") {
        ("Bilibili".into(), channel.into())
    } else {
        (domain.into(), channel.into())
    }
}

/// The channel name to show for a YouTube stream URL, or "" when the link carries
/// none. PandaScore hands us per-video live links (`/watch?v=…`, `/embed/…`,
/// `/live/…`, `/shorts/…`, or a `youtu.be/<id>` short link) whose path is a
/// reserved word or an opaque id — not an account name. Showing "/watch" as if it
/// were the channel is the bug this guards against; a real handle or custom name
/// still comes through.
fn youtube_channel(domain: &str, channel: &str) -> String {
    // youtu.be/<id> is always an opaque video id, never a channel name.
    if domain.contains("youtu.be") {
        return String::new();
    }
    let mut segs = channel.split('/').filter(|s| !s.is_empty());
    let first = segs.next().unwrap_or("");
    match first {
        // /c/<name> and /user/<name> put the readable name in the next segment.
        "c" | "user" => segs.next().unwrap_or("").to_string(),
        // Reserved content paths (and /channel/<UC…>, an opaque id) — no name.
        "watch" | "embed" | "live" | "shorts" | "playlist" | "results" | "feed" | "channel" => {
            String::new()
        }
        // An @handle or a legacy custom-name channel URL.
        other => other.to_string(),
    }
}

/// Language + main/official tags for a stream, e.g. "EN · main".
pub(crate) fn stream_tags(s: &StreamView) -> String {
    let mut tags = Vec::new();
    if !s.language.is_empty() {
        tags.push(s.language.to_uppercase());
    }
    if s.main {
        tags.push("main".to_string());
    } else if s.official {
        tags.push("official".to_string());
    }
    tags.join(" · ")
}

/// Humanize a viewer count: `375` → "375", `12400` → "12.4k".
// f64 represents every integer up to 2^53 exactly; a concurrent-viewer count
// reaches ~10^7 at the largest events, so the division is exact in practice.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn fmt_viewers(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// The left-gutter language label for an esports stream's group, shown once per
/// group: `"costream:en"` → `"EN"`, unknown → `"Other"`, and the official block
/// shows just its language too — being the leading full-width row already sets it
/// apart, so it needs no "main"/"official" tag.
fn gutter_label(s: &StreamView) -> String {
    let lang = s
        .group
        .strip_prefix("costream:")
        .map_or_else(|| s.language.to_ascii_lowercase(), str::to_string);
    if lang.is_empty() {
        "Other".to_string()
    } else {
        lang.to_uppercase()
    }
}

/// Build `<li>` rows for one region of esports streams (the official lead, or a
/// co-stream column), tagged with `region_class` so the grid can place them. Each
/// row: a left-gutter language label (shown once per group), channel name, and
/// live/viewers.
fn stream_rows(streams: Vec<StreamView>, region_class: &'static str) -> Vec<AnyView> {
    let mut rows = Vec::new();
    let mut prev_group: Option<String> = None;
    for s in streams {
        let new_group = prev_group.as_deref() != Some(s.group.as_str());
        prev_group = Some(s.group.clone());
        let gutter = if new_group {
            gutter_label(&s)
        } else {
            String::new()
        };
        let (site, channel) = stream_parts(&s.url);
        let name_inner = view! {
            <span class="stream-site">{site}</span>
            {(!channel.is_empty())
                .then(|| view! { <span class="stream-chan">{format!("/{channel}")}</span> })}
        };
        let name = if s.url.is_empty() {
            view! { <span class="stream-name">{name_inner}</span> }.into_any()
        } else {
            view! {
                <a class="stream-name" href=s.url target="_blank" rel="noreferrer">
                    {name_inner}
                </a>
            }
            .into_any()
        };
        let mut cls = String::from("stream ");
        cls.push_str(region_class);
        if s.official {
            cls.push_str(" official");
        }
        let (live, viewers) = (s.live, s.viewers);
        rows.push(
            view! {
                <li class=cls>
                    <span class="stream-lang">{gutter}</span>
                    {name}
                    {live.then(|| {
                        let v = viewers.map_or_default(|n| format!(" {}", fmt_viewers(n)));
                        view! { <span class="stream-live">"●"{v}</span> }
                    })}
                </li>
            }
            .into_any(),
        );
    }
    rows
}

/// Traditional-sports broadcasts: a single column of `name · tag · live` rows, a
/// small gap between the TV / streaming / radio groups.
fn broadcast_list(title: &'static str, streams: Vec<StreamView>) -> AnyView {
    let mut prev_group: Option<String> = None;
    let items = streams
        .into_iter()
        .map(|s| {
            let gap = prev_group.as_deref().is_some_and(|g| g != s.group);
            prev_group = Some(s.group.clone());
            let (label, channel) = if s.name.is_empty() {
                stream_parts(&s.url)
            } else {
                (s.name.clone(), String::new())
            };
            let tags = if s.name.is_empty() {
                stream_tags(&s)
            } else {
                s.tag.clone()
            };
            let mut cls = String::from("stream");
            if gap {
                cls.push_str(" stream-group-start");
            }
            let name_inner = view! {
                <span class="stream-site">{label}</span>
                {(!channel.is_empty())
                    .then(|| view! { <span class="stream-chan">{format!("/{channel}")}</span> })}
            };
            let name = if s.url.is_empty() {
                view! { <span class="stream-name">{name_inner}</span> }.into_any()
            } else {
                view! {
                    <a class="stream-name" href=s.url target="_blank" rel="noreferrer">
                        {name_inner}
                    </a>
                }
                .into_any()
            };
            let (live, viewers) = (s.live, s.viewers);
            view! {
                <li class=cls>
                    {name}
                    {(!tags.is_empty()).then(|| view! { <span class="stream-tags">{tags}</span> })}
                    {live.then(|| {
                        let v = viewers.map_or_default(|n| format!(" {}", fmt_viewers(n)));
                        view! { <span class="stream-live">"●"{v}</span> }
                    })}
                </li>
            }
        })
        .collect_view();
    view! {
        <section class="detail-section">
            <h2 class="section-title">{title}</h2>
            <ul class="streams">{items}</ul>
        </section>
    }
    .into_any()
}

#[component]
pub(crate) fn StreamsList(streams: Vec<StreamView>) -> impl IntoView {
    if streams.is_empty() {
        return ().into_any();
    }
    // MLB broadcasts carry a network `name` (and sometimes a watch link); esports
    // streams carry a clickable `url`. Title the section to match what it lists.
    let broadcast = streams.iter().any(|s| !s.name.is_empty());
    let title = if broadcast { "Broadcasts" } else { "Streams" };
    if broadcast {
        return broadcast_list(title, streams);
    }
    // Esports: one grid holds the official lead (full-width, row 1) and the
    // co-streams, which flow into two columns on desktop / one on mobile. Keeping
    // them in a single grid lets the official's live line up with the left column,
    // while each column's tracks still size to their own content.
    let (official, mut rest): (Vec<StreamView>, Vec<StreamView>) =
        streams.into_iter().partition(|s| s.official);
    let mid = rest.len().div_ceil(2);
    let second = rest.split_off(mid);
    let mut items = stream_rows(official, "stream-lead");
    items.extend(stream_rows(rest, "stream-c1"));
    items.extend(stream_rows(second, "stream-c2"));
    view! {
        <section class="detail-section">
            <h2 class="section-title">{title}</h2>
            <ul class="streams-grid">{items}</ul>
        </section>
    }
    .into_any()
}

/// The MLB "Series" section: each game of the series between the two teams as a
/// schedule-style row — date, status badge ("Final"/"LIVE"), the matchup, and a
/// score you reveal by clicking the badge (no need to open the game first). Each
/// row gates on its OWN game's reveal (the same per-match set the schedule uses),
/// so revealing here reveals it on the homepage too, and vice versa. The series
/// record only shows once every played game in the series is revealed, so it
/// never leaks the leader ahead of the scores it's derived from.
#[component]
pub(crate) fn SeriesSection(series: Series, record_reveal: Memo<bool>) -> impl IntoView {
    let Series {
        games,
        game_label,
        record_label,
    } = series;
    // Whether any game can swap to a ballpark-local time (so the "venue time"
    // hint by the title only appears when there's actually a venue toggle here,
    // not just because some other page flipped the shared ShowVenue).
    let has_venue = games.iter().any(|g| !g.venue_label.is_empty());
    let rows = games
        .into_iter()
        .map(|g| view! { <SeriesRow game=g /> })
        .collect_view();
    // The record line is a spoiler (it names the leader). Show it (when present)
    // only once every played game in the series is revealed — `record_reveal`,
    // computed by the parent from the shared per-game reveal set. The line always
    // occupies its height (a blank placeholder when hidden) so revealing it never
    // shifts the page layout.
    let record = (!record_label.is_empty()).then(|| {
        view! {
            <p class="series-record" class:series-hidden=move || !record_reveal.get()>
                {move || if record_reveal.get() { record_label.clone() } else { "\u{00a0}".to_string() }}
            </p>
        }
    });
    let game_label =
        (!game_label.is_empty()).then(|| view! { <span class="series-meta">{game_label}</span> });
    // When the ballpark time is being shown (and this series has a venue toggle),
    // a small blue "venue time" hint by the title makes the swapped state obvious.
    let venue_hint = has_venue.then(|| {
        let show_venue = use_context::<ShowVenue>().map(|s| s.0);
        let shown = move || show_venue.is_some_and(|sv| sv.get());
        view! {
            {move || shown().then(|| view! { <span class="series-venue-hint">"venue time"</span> })}
        }
    });
    view! {
        <section class="detail-section">
            <h2 class="section-title">"Series" {game_label} {venue_hint}</h2>
            <div class="series-games">{rows}</div>
            {record}
        </section>
    }
}

/// One schedule-style row in the Series section. Mirrors `MatchRow`'s per-game
/// score reveal: the status badge is clickable to toggle just this game's score,
/// keyed on its own `match_id` in the shared `RevealedMatches` set (so it stays
/// in sync with the homepage). The whole row links to that game's detail page.
#[component]
pub(crate) fn SeriesRow(game: SeriesGame) -> impl IntoView {
    let SeriesGame {
        day_label,
        clock_label,
        venue_label,
        team_a,
        team_b,
        score_a,
        score_b,
        winner,
        status,
        current,
        match_id,
    } = game;
    let status_class = status.row_class();
    let badge = status.badge();
    let score = RowScore {
        points: score_a.zip(score_b),
        win_a: winner == "a",
        win_b: winner == "b",
    };
    let played =
        matches!(status, MatchStatus::Live | MatchStatus::Finished) && score.points.is_some();

    // This game's own reveal (global toggle OR this game individually revealed),
    // shared with the schedule via the per-match set keyed on its uid. Series
    // games are always MLB. A played game's badge is the reveal control.
    let muid = crate::types::match_uid(Sport::Mlb, match_id);
    // A series game has no timestamp of its own, so use the match page's reveal end
    // (the headline game's time) for all of the series' rows.
    let (reveal, toggle_reveal) = row_reveal(&muid, current_reveal_end());
    let meta_view = reveal_meta(
        reveal,
        toggle_reveal,
        status,
        status_class,
        badge,
        None,
        None,
        Signal::derive(move || played),
    );

    // Each row leads with its date and start time on one line, both in the
    // viewer's tz so they always agree. When the venue tz is known it's clickable
    // to *swap* the whole label to the ballpark's local date+time (rather than
    // appending it) — so the row width and the team highlighting stay put. The
    // toggle is the shared `ShowVenue` one the schedule uses.
    let when_text = if clock_label.is_empty() {
        day_label.clone()
    } else {
        format!("{day_label} · {clock_label}")
    };
    let when_view = venue_time_cell(
        "row-time series-when",
        when_text,
        venue_label,
        "Click to show the local time at the ballpark",
        "Showing the time at the ballpark — click for your local time",
    );
    let inner = view! {
        {when_view}
        {versus_row(
            reveal,
            Signal::derive(move || score),
            view! { {team_a} }.into_any(),
            view! { {team_b} }.into_any(),
            "at".to_string(),
        )}
        {meta_view}
    };

    // The row links to this game's detail page; the current game (this page)
    // isn't a link — it's marked instead. `display: contents` lets the body's
    // children sit in the row grid.
    let body = if current {
        view! { <span class="row-body">{inner}</span> }.into_any()
    } else {
        view! {
            <a class="row-body" href=crate::types::match_path(Sport::Mlb, match_id)>{inner}</a>
        }
        .into_any()
    };
    let mut row_cls = format!("row {status_class}");
    if current {
        row_cls.push_str(" series-current");
    }
    view! {
        <div class=format!("{row_cls} has-star")>
            {status_bar(status)}
            {body}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "ssr")]
    #[test]
    fn motorsport_results_keep_positions_and_hide_spoilers_until_their_key_is_revealed() {
        for (f1, key, anchor, pos, spoilers) in [
            (
                true,
                "f1res:2026:7:Practice 1",
                "f1sec-practice-1",
                "7",
                &[
                    "F1 Driver",
                    "Constructor",
                    "CTR",
                    "+2.974",
                    "f1.svg",
                    "constructor.svg",
                ][..],
            ),
            (
                false,
                "motorres:Rally:Overall classification",
                "motorsec-overall-classification",
                "8",
                &[
                    "Rally Driver",
                    "Co-driver",
                    "Rally Team",
                    "+51.800",
                    "rally.svg",
                ][..],
            ),
        ] {
            for revealed in [false, true] {
                let html = Owner::new().with(|| {
                    let keys = if revealed {
                        [key.to_string()].into()
                    } else {
                        std::collections::HashSet::new()
                    };
                    provide_context(crate::app::RevealedSections(RwSignal::new(keys)));
                    if f1 {
                        let results = vec![F1Result {
                            session: "Practice 1".into(),
                            rows: vec![F1ResultRow {
                                pos: pos.into(),
                                driver: "F1 Driver".into(),
                                constructor: "Constructor".into(),
                                constructor_abbrev: "CTR".into(),
                                detail: "+2.974".into(),
                                flag: "f1.svg".into(),
                                constructor_logo: "constructor.svg".into(),
                            }],
                        }];
                        view! { <F1Results results=results season=2026 round=7 /> }.to_html()
                    } else {
                        let results = vec![MotorResult {
                            title: "Overall classification".into(),
                            rows: vec![MotorResultRow {
                                pos: pos.into(),
                                name: "Rally Driver".into(),
                                codriver: "Co-driver".into(),
                                team: "Rally Team".into(),
                                time: "+51.800".into(),
                                flag: "rally.svg".into(),
                            }],
                        }];
                        view! { <MotorResultsView results=results key_prefix="motorres:Rally".into() /> }
                            .to_html()
                    }
                });
                assert!(html.contains(&format!("id=\"{anchor}\"")));
                assert!(html.contains(&format!("class=\"f1-pos\">{pos}</span>")));
                assert!(html.contains(if revealed {
                    "hide results"
                } else {
                    "show results (1)"
                }));
                for spoiler in spoilers {
                    assert_eq!(html.contains(spoiler), revealed, "{key}: {spoiler}");
                }
            }
        }
    }

    /// Results carrying a box score, told apart by its pending flag.
    fn with_box_score(pending: bool) -> MatchResults {
        MatchResults {
            box_score: Some(BoxScore {
                pending,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_failed_refetch_keeps_the_last_good_box_score() {
        let good = |uid: &str| Some(Ok((uid.to_string(), with_box_score(true))));
        let blip = || Some(Err(ServerFnError::new("blip")));
        let mut last = after_load(None, None);
        assert_eq!(results_for(last.as_ref(), "nhl-1"), None);
        last = after_load(last, good("nhl-1"));
        assert_eq!(
            results_for(last.as_ref(), "nhl-1"),
            Some(with_box_score(true))
        );
        // A failed refetch keeps the last good load for the same match...
        last = after_load(last, blip());
        assert_eq!(
            results_for(last.as_ref(), "nhl-1"),
            Some(with_box_score(true))
        );
        // ...and never shows it for another match.
        assert_eq!(results_for(last.as_ref(), "nhl-2"), None);
        // A good load without a box score replaces it.
        last = after_load(last, Some(Ok(("nhl-1".into(), MatchResults::default()))));
        last = after_load(last, blip());
        assert_eq!(
            results_for(last.as_ref(), "nhl-1"),
            Some(MatchResults::default())
        );
    }

    #[test]
    fn a_load_counts_only_for_the_match_it_was_for() {
        // The page has moved on to nhl-2 while the resource still holds nhl-1's
        // load: nothing shows for nhl-2 until its own load lands.
        let last = after_load(None, Some(Ok(("nhl-1".into(), with_box_score(false)))));
        assert_eq!(results_for(last.as_ref(), "nhl-2"), None);
        let last = after_load(last, Some(Ok(("nhl-2".into(), with_box_score(true)))));
        assert_eq!(
            results_for(last.as_ref(), "nhl-2"),
            Some(with_box_score(true))
        );
        assert_eq!(results_for(last.as_ref(), "nhl-1"), None);
    }

    #[test]
    fn fmt_viewers_humanizes() {
        assert_eq!(fmt_viewers(0), "0");
        assert_eq!(fmt_viewers(375), "375");
        assert_eq!(fmt_viewers(999), "999");
        assert_eq!(fmt_viewers(1000), "1.0k");
        assert_eq!(fmt_viewers(12400), "12.4k");
    }

    #[test]
    fn stream_parts_extracts_site_and_channel() {
        // Twitch and YouTube handle links carry the channel in the path.
        assert_eq!(
            stream_parts("https://www.twitch.tv/esl_csgo"),
            ("Twitch".into(), "esl_csgo".into())
        );
        assert_eq!(
            stream_parts("https://www.youtube.com/@Caedrel"),
            ("YouTube".into(), "@Caedrel".into())
        );
        assert_eq!(
            stream_parts("https://kick.com/someone"),
            ("Kick".into(), "someone".into())
        );
    }

    #[test]
    fn stream_parts_youtube_video_links_have_no_channel() {
        // PandaScore hands us per-video live links whose path is a reserved word
        // ("watch", "embed", "live", "shorts") or a youtu.be video id — none of
        // which is a channel name, so we show just "YouTube", not "/watch".
        for url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://www.youtube.com/channel/UCabc123",
        ] {
            assert_eq!(
                stream_parts(url),
                ("YouTube".into(), String::new()),
                "url: {url}"
            );
        }
        // Named channel forms still surface the name.
        assert_eq!(
            stream_parts("https://www.youtube.com/c/SomeChannel"),
            ("YouTube".into(), "SomeChannel".into())
        );
        assert_eq!(
            stream_parts("https://www.youtube.com/user/SomeUser"),
            ("YouTube".into(), "SomeUser".into())
        );
        assert_eq!(
            stream_parts("https://www.youtube.com/LEC"),
            ("YouTube".into(), "LEC".into())
        );
    }
}
