//! Spoiler-free schedule search in the sticky header.
use std::time::Duration;

use crate::app::prelude::*;
use leptos::leptos_dom::helpers::{set_timeout_with_handle, window_event_listener};
use leptos::prelude::*;

enum SearchState {
    Idle,
    Empty,
    Ready(SearchResults),
    Failed,
}

#[component]
pub(crate) fn Search() -> impl IntoView {
    let traditional = expect_context::<SportMode>().0;
    let open = RwSignal::new(false);
    let query = RwSignal::new(String::new());
    let revision = RwSignal::new(0_u64);
    let (state, loading) = watch_query(query, revision);
    let button = NodeRef::<leptos::html::Button>::new();
    let input = NodeRef::<leptos::html::Input>::new();

    let close = move || {
        open.set(false);
        revision.update(|n| *n += 1);
        query.set(String::new());
        state.set(SearchState::Idle);
    };
    let close_to_button = move || {
        close();
        if let Some(button) = button.get_untracked() {
            let _ = button.focus();
        }
    };
    Effect::new(move |_| {
        if open.get() {
            if let Some(input) = input.get() {
                let _ = input.focus();
            }
            let listener = window_event_listener(leptos::ev::keydown, move |ev| {
                if ev.key() == "Escape" && !ev.default_prevented() && open.get_untracked() {
                    ev.prevent_default();
                    close_to_button();
                }
            });
            on_cleanup(move || listener.remove());
            #[cfg(feature = "hydrate")]
            listen_for_dismissal(open);
        }
    });

    view! {
        <button
            type="button"
            class="toggle search-toggle"
            title="Search"
            aria-label="Search"
            aria-controls="header-search"
            aria-expanded=move || if open.get() { "true" } else { "false" }
            node_ref=button
            on:click=move |_| if open.get_untracked() { close_to_button(); } else { open.set(true); }
        >
            <svg aria-hidden="true" width="14" height="14" viewBox="0 0 16 16"
                fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round">
                <circle cx="6.5" cy="6.5" r="5"/>
                <path d="M10 10l4.5 4.5"/>
            </svg>
        </button>
        <div id="header-search" class="search-panel" role="search" hidden=move || !open.get()>
            <div class="search-field" aria-busy=move || loading.get().to_string()>
                <input
                    type="search"
                    aria-label="Search games, teams and events"
                    placeholder="Games, teams, events…"
                    autocomplete="off"
                    node_ref=input
                    prop:value=move || query.get()
                    on:input=move |ev| {
                        revision.update(|n| *n += 1);
                        query.set(event_target_value(&ev));
                    }
                />
            </div>
            <div class="search-results">
                <p class="search-status" role="status">
                    {move || state.with(|state| match state {
                        SearchState::Failed => "Search unavailable. Try again.",
                        SearchState::Empty => "No results.",
                        SearchState::Idle | SearchState::Ready(_) => "",
                    })}
                </p>
                {move || {
                    #[cfg(feature = "hydrate")]
                    if open.get_untracked()
                        && document().active_element().is_some_and(|element| {
                            element.matches("#header-search .search-results a").unwrap_or(false)
                        })
                        && let Some(input) = input.get_untracked()
                    {
                        // Move focus before this render replaces the old links.
                        let _ = input.focus();
                    }
                    state.with(|state| match state {
                        SearchState::Ready(results) => Some(search_results(results.clone(), traditional.get(), close)),
                        _ => None,
                    })
                }}
            </div>
        </div>
    }
}

#[cfg(feature = "hydrate")]
fn listen_for_dismissal(open: RwSignal<bool>) {
    use wasm_bindgen::JsCast;
    let dismiss = move |ev: leptos::ev::MouseEvent| {
        let Some(target) = ev
            .target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        else {
            return;
        };
        if let Ok(None) = target.closest("#header-search, .search-toggle") {
            open.set(false);
        } else if ev.type_() == "mousedown"
            && let Ok(Some(_)) = target.closest(".search-toggle, .search-results a")
        {
            // Keep the field's focus ring until the click closes the panel.
            ev.prevent_default();
        }
    };
    // Outside presses dismiss before focus transfers. Keyboard activation
    // and assistive technology can send a click without a mouse press.
    let press = window_event_listener(leptos::ev::mousedown, move |ev| {
        if ev.button() == 0 {
            dismiss(ev);
        }
    });
    let click = window_event_listener(leptos::ev::click, dismiss);
    on_cleanup(move || {
        press.remove();
        click.remove();
    });
}

fn watch_query(
    query: RwSignal<String>,
    revision: RwSignal<u64>,
) -> (RwSignal<SearchState>, RwSignal<bool>) {
    let tz = expect_context::<RwSignal<String>>();
    let hour24 = expect_context::<RwSignal<bool>>();
    let state = RwSignal::new(SearchState::Idle);
    // Keep the previous links mounted while the next request is in flight.
    let loading = RwSignal::new(false);
    Effect::new(move |_| {
        loading.set(false);
        let text = query.with(|q| q.trim().to_owned());
        if !(2..=64).contains(&text.chars().take(65).count()) {
            state.set(SearchState::Idle);
            return;
        }
        let (tz, hour24) = (tz.get(), hour24.get());
        revision.update(|n| *n += 1);
        let current = revision.get_untracked();
        if state.with_untracked(|s| matches!(s, SearchState::Empty | SearchState::Failed)) {
            state.set(SearchState::Idle);
        }
        let timer = set_timeout_with_handle(
            move || {
                loading.set(true);
                leptos::task::spawn_local(async move {
                    let result = get_search(text, tz, hour24).await;
                    // Typing or clearing invalidates in-flight work immediately,
                    // including when the same query is entered after reopening.
                    if revision.try_get_untracked() == Some(current) {
                        loading.set(false);
                        state.set(match result {
                            Ok(results)
                                if results.sports.is_empty() && results.esports.is_empty() =>
                            {
                                SearchState::Empty
                            }
                            Ok(results) => SearchState::Ready(results),
                            Err(_) => SearchState::Failed,
                        });
                    }
                });
            },
            Duration::from_millis(150),
        );
        match timer {
            Ok(timer) => on_cleanup(move || timer.clear()),
            Err(_) => state.set(SearchState::Failed),
        }
    });
    (state, loading)
}

fn search_results(
    results: SearchResults,
    traditional: bool,
    close: impl Fn() + Copy + 'static,
) -> impl IntoView {
    let sports = search_group("Sports", results.sports, close);
    let esports = search_group("Esports", results.esports, close);
    let (first, second) = if traditional {
        (sports, esports)
    } else {
        (esports, sports)
    };
    let divider = first.is_some() && second.is_some();
    view! {
        {first}
        {divider.then(|| view! { <hr/> })}
        {second}
    }
}

fn search_group(
    label: &'static str,
    group: SearchGroup,
    close: impl Fn() + Copy + 'static,
) -> Option<impl IntoView> {
    if group.is_empty() {
        return None;
    }
    let match_link: fn(&SearchHit) -> Option<String> =
        |hit| hit.id.map(|id| match_path(hit.sport, id));
    let sections = [
        ("Live & upcoming", group.upcoming, match_link),
        ("Teams", group.teams, |hit| {
            Some(team_path(hit.sport, &hit.name))
        }),
        ("Events", group.events, |hit| {
            Some(event_path(hit.sport, &hit.name))
        }),
        ("Recent games", group.recent, match_link),
    ];
    let sections = sections
        .into_iter()
        .filter(|(_, rows, _)| !rows.is_empty())
        .map(|(heading, rows, href)| {
            let links = rows
                .into_iter()
                .filter_map(|hit| {
                    let href = href(&hit)?;
                    Some(view! {
                        <li>
                            <a href=href on:click=move |ev: leptos::ev::MouseEvent| {
                                if !(ev.alt_key() || ev.ctrl_key() || ev.meta_key() || ev.shift_key()) {
                                    close();
                                }
                            }>
                                <span>{hit.name}</span>
                                <span class="search-detail">{hit.detail}</span>
                            </a>
                        </li>
                    })
                })
                .collect_view();
            view! {
                <h2>{heading}</h2>
                <ul role="list">{links}</ul>
            }
        })
        .collect_view();
    Some(view! { <div role="group" aria-label=label>{sections}</div> })
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::search_results;
    use crate::types::{SearchGroup, SearchHit, SearchResults, Sport};
    use leptos::prelude::*;

    #[test]
    fn search_mode_order() {
        let hit = |sport, id, name: &str| SearchHit {
            sport,
            id,
            name: name.into(),
            detail: "League".into(),
        };
        let sports = SearchGroup {
            upcoming: vec![hit(Sport::Nhl, Some(41), "Kraken at Ducks")],
            teams: vec![hit(Sport::Nhl, None, "A/B & <C>")],
            ..SearchGroup::default()
        };
        let esports = SearchGroup {
            events: vec![hit(Sport::Cs2, None, "IEM / 2026")],
            recent: vec![hit(Sport::Cs2, Some(41), "G2 vs FURIA")],
            ..SearchGroup::default()
        };
        for (traditional, first, second) in
            [(true, "Sports", "Esports"), (false, "Esports", "Sports")]
        {
            let html = search_results(
                SearchResults {
                    sports: sports.clone(),
                    esports: esports.clone(),
                },
                traditional,
                || {},
            )
            .to_html();
            assert_eq!(html.matches("<hr").count(), 1, "{html}");
            let (before, after) = html.split_once("<hr").unwrap();
            assert!(
                before.contains(&format!("aria-label=\"{first}\"")),
                "{html}"
            );
            assert!(
                after.contains(&format!("aria-label=\"{second}\"")),
                "{html}"
            );
            for link in [
                r#"href="/match/nhl/41""#,
                r#"href="/match/cs2/41""#,
                r#"href="/team/nhl/A%2FB%20%26%20%3CC%3E""#,
                r#"href="/event/cs2/IEM%20%2F%202026""#,
                "A/B &amp; &lt;C&gt;",
            ] {
                assert!(html.contains(link), "{html}");
            }
            for title in [">Sports<", ">Esports<"] {
                assert!(!html.contains(title), "{html}");
            }
        }
        for (results, traditional, group, headings) in [
            (
                SearchResults {
                    sports,
                    ..SearchResults::default()
                },
                false,
                "Sports",
                ["Live &amp; upcoming", "Teams"],
            ),
            (
                SearchResults {
                    esports,
                    ..SearchResults::default()
                },
                true,
                "Esports",
                ["Events", "Recent games"],
            ),
        ] {
            let html = search_results(results, traditional, || {}).to_html();
            assert_eq!(html.matches("<hr").count(), 0, "{html}");
            assert!(html.contains(&format!("aria-label=\"{group}\"")), "{html}");
            assert_eq!(html.matches("<h2").count(), 2, "{html}");
            for heading in headings {
                assert!(html.contains(&format!(">{heading}</h2>")), "{html}");
            }
        }
    }
}
