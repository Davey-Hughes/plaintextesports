//! The team schedule page.
use crate::app::eager::IntoEagerAny;
use crate::app::prelude::*;
use leptos::prelude::*;
use leptos_router::components::A;
use leptos_router::hooks::use_params;
use leptos_router::params::Params;

#[derive(Params, PartialEq, Clone)]
pub(crate) struct TeamParams {
    /// The sport slug segment, e.g. `"mlb"`. Part of the team's identity, not
    /// decoration: an org's name isn't unique across games, so the schedule is
    /// looked up by `(sport, name)`. An unknown slug matches any sport.
    sport: String,
    name: String,
}

/// A single team's schedule (past + upcoming), reachable from the match page.
/// Traditional team sports collapse past days behind [`EarlierControl`] while
/// showing every cached upcoming game; esports and motorsport teams show their
/// full cached history.
#[component]
pub(crate) fn TeamPage() -> impl IntoView {
    let params = use_params::<TeamParams>();
    let team = move || params.get().ok().map_or_default(|p| dec_segment(&p.name));
    let hour24 = use_context::<RwSignal<bool>>().expect("hour24 context");
    let tz = use_context::<RwSignal<String>>().expect("tz context");
    let earlier = use_context::<EarlierDays>().expect("earlier context").0;
    let sport_mode = use_context::<SportMode>().expect("sport mode context").0;
    let sport_slug = move || params.get().ok().map_or_default(|p| p.sport);
    let schedule = json_resource(
        move || (sport_slug(), team(), tz.get(), hour24.get()),
        |(sp, t, z, h)| async move { get_team_schedule(sp, t, z, h).await },
    );
    setup_autorefresh(schedule, view_has_live, true);

    // Persist the pinned "up next" bar's scroll-visibility across the per-refetch
    // subtree rebuild so a refresh doesn't flash the bar back on. See `UpNextSeen`.
    provide_context(UpNextSeen {
        day: RwSignal::new(false),
        foot: RwSignal::new(false),
    });

    // Keep the global sport mode in sync with the team being viewed, so the
    // header toggle/footer/windowing agree (client-only; never persisted).
    Effect::new(move |_| {
        if let Some(Ok(s)) = schedule.get() {
            sport_mode.set(schedule_is_traditional(&s));
        }
    });

    // Transition, not Suspense: the 60s auto-refresh and the header button
    // refetch the schedule in place, and Transition keeps the current page
    // visible while it reloads (Suspense would flash back to the fallback).
    view! {
        <Transition fallback=|| {
            view! {
                <article class="detail">
                    <A href="/">"← schedule"</A>
                    <p class="loading">"loading…"</p>
                </article>
            }
        }>
            {move || {
                let name = team();
                match schedule.get() {
                    Some(Ok(mut s)) => {
                        // The team's vector logo (NHL/MLB), from any of its matches.
                        let logo = team_logo_in_schedule(&s, &name);
                        // The team's sport (it plays one), read from any of its
                        // matches — scopes both its page URL and its subscribe key.
                        let team_sport = s
                            .days
                            .iter()
                            .flat_map(|d| &d.leagues)
                            .flat_map(|lg| &lg.matches)
                            .map(|m| m.sport)
                            .next()
                            .unwrap_or_default();
                        // Traditional team sports collapse past days behind
                        // `EarlierControl` while showing every cached upcoming
                        // game without a forward cap.
                        let window = window_team_schedule(&mut s, earlier.get());
                        // Read push here so the ★s appear once the VAPID key
                        // resolves after hydration (this closure re-runs then).
                        let push = use_context::<RwSignal<Option<String>>>()
                            .is_some_and(|v| v.get().is_some());
                        view! {
                            <article class="detail">
                                <A href="/">"← schedule"</A>
                                <div class="team-head">
                                    <SubscribeStar kind="team" sport=team_sport value=name.clone() />
                                    {team_logo(&logo, "team-logo-lg")}
                                    <h1 class="detail-title">{name.clone()}</h1>
                                </div>
                                <div id="sched" class="spy">
                                    {render_schedule(s, push, window)}
                                </div>
                            </article>
                        }
                            .into_eager_any()
                    }
                    _ => {
                        view! {
                            <article class="detail">
                                <A href="/">"← schedule"</A>
                                <p class="error">"Failed to load team."</p>
                            </article>
                        }
                            .into_any()
                    }
                }
            }}
        </Transition>
    }
}

/// Apply the team page's date window in place and return the matching
/// [`ScheduleWindow`] for [`render_schedule`].
///
/// Traditional team sports hide past days until [`EarlierControl`] reveals
/// them, without capping the forward horizon — a single team plays infrequently
/// enough that every cached upcoming game belongs on the page at once. Esports
/// and motorsport schedules show their full cached history.
fn window_team_schedule(s: &mut ScheduleView, earlier: i64) -> ScheduleWindow {
    if !schedule_needs_window(s) {
        return ScheduleWindow::None;
    }
    let lo = iso_add_days(&s.today_key, -earlier);
    s.days.retain(|d| d.day_key.as_str() >= lo.as_str());
    ScheduleWindow::EarlierOnly
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(day_key: &str, sport: Sport) -> DayGroup {
        let team = |label: &str, name: &str| TeamView {
            label: label.to_string(),
            name: name.to_string(),
            score: None,
            winner: false,
            logo: String::new(),
            abbrev: String::new(),
        };
        DayGroup {
            day_key: day_key.to_string(),
            last_day_key: None,
            day_label: day_key.to_string(),
            leagues: vec![LeagueGroup {
                league: "NHL".to_string(),
                series_name: String::new(),
                event_url: String::new(),
                bo: None,
                matches: vec![MatchView {
                    id: 1,
                    sport,
                    league: "NHL".to_string(),
                    series_name: String::new(),
                    status: MatchStatus::Upcoming,
                    clock_label: String::new(),
                    date_label: String::new(),
                    venue_label: String::new(),
                    venue_name: String::new(),
                    venue_location: String::new(),
                    best_of: String::new(),
                    team_a: team("DET", "Detroit Red Wings"),
                    team_b: team("TOR", "Toronto Maple Leafs"),
                    league_url: String::new(),
                    begin_at_ms: 0,
                    row_href: None,
                    live_detail: String::new(),
                }],
            }],
        }
    }

    fn team_schedule(today_key: &str, sport: Sport, keys: &[&str]) -> ScheduleView {
        ScheduleView {
            today_key: today_key.to_string(),
            days: keys.iter().map(|k| day(k, sport)).collect(),
            ..ScheduleView::default()
        }
    }

    fn day_keys(s: &ScheduleView) -> Vec<&str> {
        s.days.iter().map(|d| d.day_key.as_str()).collect()
    }

    #[test]
    fn traditional_team_shows_all_upcoming_days_and_hides_past() {
        let mut s = team_schedule(
            "2026-12-17",
            Sport::Nhl,
            &[
                "2026-12-10",
                "2026-12-16",
                "2026-12-17",
                "2026-12-19",
                "2026-12-25",
                "2027-01-12",
            ],
        );
        let window = window_team_schedule(&mut s, 0);
        assert_eq!(window, ScheduleWindow::EarlierOnly);
        assert_eq!(
            day_keys(&s),
            vec!["2026-12-17", "2026-12-19", "2026-12-25", "2027-01-12"]
        );
    }

    #[test]
    fn traditional_team_earlier_reveals_past_without_capping_upcoming() {
        let mut s = team_schedule(
            "2026-12-17",
            Sport::Nhl,
            &[
                "2026-12-13",
                "2026-12-14",
                "2026-12-16",
                "2026-12-17",
                "2026-12-25",
                "2027-01-12",
            ],
        );
        let window = window_team_schedule(&mut s, 3);
        assert_eq!(window, ScheduleWindow::EarlierOnly);
        assert_eq!(
            day_keys(&s),
            vec![
                "2026-12-14",
                "2026-12-16",
                "2026-12-17",
                "2026-12-25",
                "2027-01-12",
            ]
        );
    }

    #[test]
    fn traditional_team_with_only_past_games_keeps_earlier_control() {
        let mut s = team_schedule("2026-12-17", Sport::Nhl, &["2026-12-15", "2026-12-16"]);
        let window = window_team_schedule(&mut s, 0);
        assert_eq!(window, ScheduleWindow::EarlierOnly);
        assert_eq!(day_keys(&s), Vec::<&str>::new());
    }

    #[test]
    fn esports_and_empty_team_schedules_are_unwindowed() {
        let mut cs = team_schedule(
            "2026-12-17",
            Sport::Cs2,
            &["2026-12-01", "2026-12-17", "2027-01-12"],
        );
        assert_eq!(window_team_schedule(&mut cs, 0), ScheduleWindow::None);
        assert_eq!(
            day_keys(&cs),
            vec!["2026-12-01", "2026-12-17", "2027-01-12"]
        );

        let mut empty = team_schedule("2026-12-17", Sport::Nhl, &[]);
        assert_eq!(window_team_schedule(&mut empty, 0), ScheduleWindow::None);
    }
}
