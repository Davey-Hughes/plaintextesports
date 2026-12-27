//! Reminder subscribe controls: the sport/event ★ and the per-match ★.
use crate::app::prelude::*;
use leptos::prelude::*;
#[cfg(any(feature = "hydrate", test))]
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Arc;

/// `to_view` leaves the clock blank for date-only TFT, even though reminders
/// still use its noon UTC reference.
pub(crate) fn date_only_tft_begin_ms(m: &MatchView) -> Option<i64> {
    (m.sport == Sport::Tft && m.clock_label.is_empty()).then_some(m.begin_at_ms)
}

#[cfg(any(feature = "hydrate", test))]
fn star_cutoff_ms(begin_ms: i64, leads: &[i64]) -> Option<i64> {
    leads.iter().min().map(|lead| begin_ms - lead)
}

#[cfg(any(feature = "hydrate", test))]
fn star_has_time(cutoff_ms: Option<i64>, now_ms: i64) -> bool {
    cutoff_ms.is_some_and(|cutoff| cutoff > now_ms)
}

#[cfg(any(feature = "hydrate", test))]
fn match_star_cutoff_ms(
    begin_ms: i64,
    uid: &str,
    keys: &[String],
    subscribed: &HashSet<String>,
    overrides: &BTreeMap<String, Vec<i64>>,
    global: &[i64],
) -> Option<i64> {
    let mut cutoff = star_cutoff_ms(begin_ms, effective_lead_slice(uid, overrides, global));
    for key in keys {
        if subscribed.contains(key) {
            cutoff = cutoff.max(star_cutoff_ms(
                begin_ms,
                effective_lead_slice(key, overrides, global),
            ));
        }
    }
    cutoff
}

fn match_scope_keys(
    sport: Sport,
    league: &str,
    team_a: &str,
    team_b: &str,
    tft_event: Option<&str>,
) -> Vec<String> {
    let mut keys = vec![
        sub_key("sport", sport, sport.slug()),
        sub_key("league", sport, league),
        sub_key("team", sport, team_a),
        sub_key("team", sport, team_b),
    ];
    if let Some(event) = tft_event {
        keys.push(sub_key("event", sport, event));
    }
    keys
}

fn update_match_star(
    uid: &str,
    starred: RwSignal<HashSet<String>>,
    excluded: RwSignal<HashSet<String>>,
    covered: bool,
    want_on: bool,
    can_enable: bool,
) -> bool {
    if want_on {
        if !can_enable {
            return false;
        }
        // A covering subscription will resume arming its timers once the opt-out
        // is cleared. Only an uncovered match needs an individual star.
        excluded.update(|e| {
            e.remove(uid);
        });
        if !covered {
            starred.update(|s| {
                s.insert(uid.to_owned());
            });
        }
    } else {
        starred.update(|s| {
            s.remove(uid);
        });
        if covered {
            excluded.update(|e| {
                e.insert(uid.to_owned());
            });
        }
    }
    true
}

#[cfg(feature = "hydrate")]
fn watch_star_cutoff(cutoff: impl Fn() -> Option<i64> + 'static) -> RwSignal<bool> {
    // Hydrate the visible SSR button before applying the browser's cutoff.
    let can_enable = RwSignal::new(true);
    let tick = RwSignal::new(());
    Effect::new(move |_| {
        tick.track();
        let now = now_ms();
        let cutoff = cutoff();
        can_enable.set(star_has_time(cutoff, now));
        if let Some(remaining) = cutoff.map(|end| end - now).filter(|&ms| ms > 0) {
            // JS timeouts take a signed 32-bit delay. Wake early for distant
            // dates and check the clock again before declaring expiration.
            let delay = u64::try_from(remaining.min(i64::from(i32::MAX))).unwrap_or_default();
            if let Ok(handle) = set_timeout_with_handle(
                move || {
                    tick.try_update(|()| {});
                },
                std::time::Duration::from_millis(delay),
            ) {
                on_cleanup(move || handle.clear());
            }
        }
    });
    can_enable
}

/// ★ toggle to subscribe to a whole sport (`kind="sport"`, value "cs2"/"lol") or
/// a league/competition (`kind="league"`, value = league name). `sport` scopes
/// the persisted key (see [`sub_key`]). Used inside a sport filter tab and in
/// league/event headers. Hidden unless push is on.
#[component]
pub(crate) fn SubscribeStar(kind: &'static str, sport: Sport, value: String) -> impl IntoView {
    let subscribed = use_context::<Subscribed>().expect("subscribed context").0;
    let vapid = use_context::<RwSignal<Option<String>>>().expect("vapid context");
    let global = use_context::<GlobalTimers>()
        .expect("global timers context")
        .0;
    let overrides = use_context::<Overrides>().expect("overrides context").0;
    let key = sub_key(kind, sport, &value);
    let key_active = key.clone();
    let is_on = Memo::new(move |_| subscribed.with(|s| s.contains(&key_active)));
    let hidden = move || vapid.with(std::option::Option::is_none);

    let on_click = move |_| {
        let now_on = subscribed.with_untracked(|s| s.contains(&key));
        subscribed.update(|s| {
            if now_on {
                s.remove(&key);
            } else {
                s.insert(key.clone());
            }
        });
        #[cfg(feature = "hydrate")]
        {
            let keys: Vec<String> = subscribed.with_untracked(|s| s.iter().cloned().collect());
            let leads = effective_leads(&key, &overrides.get_untracked(), &global.get_untracked());
            // A whole-sport scope names its game in `value`; the rest carry it
            // separately, since their names repeat across games.
            let scope_sport = if kind == "sport" {
                String::new()
            } else {
                sport.slug().to_string()
            };
            subscribe_scope(
                kind.to_string(),
                scope_sport,
                value.clone(),
                !now_on,
                keys,
                vapid.get_untracked(),
                leads,
            );
        }
        #[cfg(not(feature = "hydrate"))]
        {
            let _ = (now_on, &value, vapid, global, overrides);
        }
    };

    view! {
        <button
            class="sub-star"
            class:on=move || is_on.get()
            class:event-hidden=hidden
            on:click=on_click
            title="Notify me about this"
            aria-label="Subscribe to notifications"
        >
            {move || if is_on.get() { "★" } else { "☆" }}
        </button>
    }
}

#[component]
// A `#[component]` prop. Leptos generates a props struct from this signature
// and `view!` builds it at the call site, so props are owned by construction —
// a borrowed prop would need a lifetime the macro has no way to name.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn StarButton(
    id: i64,
    sport: Sport,
    league: String,
    team_a: String,
    team_b: String,
    date_only_tft_begin_ms: Option<i64>,
    date_only_tft_event: Option<String>,
) -> impl IntoView {
    let starred = use_context::<RwSignal<HashSet<String>>>().expect("starred context");
    let subscribed = use_context::<Subscribed>().expect("subscribed context").0;
    let excluded = use_context::<Excluded>().expect("excluded context").0;
    let vapid = use_context::<RwSignal<Option<String>>>().expect("vapid context");
    let global = use_context::<GlobalTimers>()
        .expect("global timers context")
        .0;
    let overrides = use_context::<Overrides>().expect("overrides context").0;
    // The match's uid keys the star/exclude sets (ids aren't unique across games).
    let uid = crate::types::match_uid(sport, id);
    let keys = Arc::new(match_scope_keys(
        sport,
        &league,
        &team_a,
        &team_b,
        date_only_tft_event.as_deref(),
    ));
    // The ★ lights up if this match is starred individually *or* a subscription
    // covers it — unless it's been individually opted out (excluded) of that
    // coverage. So the star always reflects what you'll actually be notified of.
    let is_on = {
        let uid = uid.clone();
        let keys = Arc::clone(&keys);
        Memo::new(move |_| {
            !excluded.with(|e| e.contains(&uid))
                && (starred.with(|s| s.contains(&uid))
                    || subscribed.with(|s| keys.iter().any(|k| s.contains(k))))
        })
    };

    #[cfg(feature = "hydrate")]
    let cutoff = date_only_tft_begin_ms.map(|begin_ms| {
        let uid = uid.clone();
        let keys = Arc::clone(&keys);
        move || {
            subscribed.with(|s| {
                overrides
                    .with(|o| global.with(|g| match_star_cutoff_ms(begin_ms, &uid, &keys, s, o, g)))
            })
        }
    });
    #[cfg(feature = "hydrate")]
    let can_enable = cutoff.clone().map(watch_star_cutoff);
    #[cfg(not(feature = "hydrate"))]
    let can_enable: Option<RwSignal<bool>> = None;

    let on_click = move |_| {
        let covered = subscribed.with_untracked(|s| keys.iter().any(|k| s.contains(k)));
        let want_on = !is_on.get_untracked();
        #[cfg(feature = "hydrate")]
        let eligible = !want_on
            || cutoff
                .as_ref()
                .is_none_or(|cutoff| star_has_time(untrack(cutoff), now_ms()));
        #[cfg(not(feature = "hydrate"))]
        let eligible = true;
        if !update_match_star(&uid, starred, excluded, covered, want_on, eligible) {
            return;
        }
        #[cfg(feature = "hydrate")]
        {
            save_starred(&starred.get_untracked());
            save_excluded(&excluded.get_untracked());
            let leads = overrides
                .with_untracked(|o| global.with_untracked(|g| effective_leads(&uid, o, g)));
            sync_match_reminder(id, sport, want_on, covered, vapid.get_untracked(), leads);
        }
        #[cfg(not(feature = "hydrate"))]
        {
            let _ = (vapid, sport, global, overrides, date_only_tft_begin_ms);
        }
    };

    // A filled star still offers opt-out: covering subscriptions may have
    // pending timers of their own. A hidden star keeps the row's grid slot.
    let expired = move || can_enable.is_some_and(|can_enable| !can_enable.get()) && !is_on.get();
    view! {
        <button
            class="star"
            class:on=move || is_on.get()
            class:expired=expired
            on:click=on_click
            aria-label="Toggle reminder"
        >
            {move || if is_on.get() { "★" } else { "☆" }}
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn date_only_tft_star_cutoff() {
        let noon = 43_200_000;
        let global = [900_000, 0];
        let cutoff = star_cutoff_ms(noon, &global);
        assert_eq!(cutoff, Some(noon));
        assert!(star_has_time(cutoff, 43_199_999));
        assert!(!star_has_time(cutoff, noon));
        assert!(!star_has_time(cutoff, 43_200_001));

        let overrides = BTreeMap::from([("tft-1".to_string(), vec![900_000])]);
        let leads = effective_leads("tft-1", &overrides, &global);
        let cutoff = star_cutoff_ms(noon, &leads);
        assert_eq!(cutoff, Some(42_300_000));
        assert!(star_has_time(cutoff, 42_299_999));
        assert!(!star_has_time(cutoff, 42_300_000));
        assert_eq!(star_cutoff_ms(noon, &[]), None);
        assert!(!star_has_time(None, 42_299_999));
    }

    #[test]
    fn date_only_tft_star_can_undo_an_opt_out_until_the_event_timer() {
        Owner::new().with(|| {
            let uid = "tft-1";
            let keys = match_scope_keys(Sport::Tft, "TFT", "Day 1", "", Some("TFT Cup"));
            let subscribed = HashSet::from(["event|tft|TFT Cup".to_string()]);
            let overrides = BTreeMap::from([
                ("event|tft|TFT Cup".to_string(), vec![0]),
                ("event|tft|Other Cup".to_string(), vec![0]),
                ("sport|tft".to_string(), vec![60_000]),
            ]);
            let global = [900_000];
            let starred = RwSignal::new(HashSet::new());
            let excluded = RwSignal::new(HashSet::new());
            let covered = keys.iter().any(|key| subscribed.contains(key));
            let noon = 43_200_000;
            let now = 42_600_000; // 11:50 UTC; only the covering event's timer remains.
            let cutoff = |subscribed: &HashSet<String>| {
                match_star_cutoff_ms(noon, uid, &keys, subscribed, &overrides, &global)
            };
            assert!(covered);
            assert!(update_match_star(
                uid, starred, excluded, covered, false, false
            ));
            assert!(excluded.with_untracked(|set| set.contains(uid)));

            let cutoff_with_event = cutoff(&subscribed);
            assert_eq!(cutoff_with_event, Some(noon));
            assert!(!star_has_time(cutoff_with_event, noon));
            assert!(!star_has_time(cutoff(&HashSet::new()), now));
            assert_eq!(
                cutoff(&HashSet::from([
                    "sport|tft".to_string(),
                    "event|tft|Other Cup".to_string(),
                ])),
                Some(43_140_000)
            );
            assert!(update_match_star(
                uid,
                starred,
                excluded,
                covered,
                true,
                star_has_time(cutoff_with_event, now),
            ));
            assert!(!excluded.with_untracked(|set| set.contains(uid)));
            assert!(!starred.with_untracked(|set| set.contains(uid)));
        });
    }
}
