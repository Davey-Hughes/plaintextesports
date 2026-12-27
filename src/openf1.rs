//! Free-practice classifications from the keyless OpenF1 API (`api.openf1.org`).
//! Jolpica (Ergast) carries no practice data, so the GP event page sources its
//! practice timing sheets here instead: best lap per driver in FP1/FP2/FP3.
//!
//! OpenF1 keys everything by `meeting_key` (a Grand Prix weekend) and exposes no
//! round number, and its meeting order doesn't line up with Jolpica's rounds, so
//! we resolve the weekend by date — the meeting whose start falls in the few days
//! before the race. From there: practice sessions → driver map → each session's
//! classification (fastest lap per driver).
//!
//! A separate season timetable supplies scheduled ends for the calendar.

use crate::feed::NormalizedMatch;
use crate::http::USER_AGENT;
use crate::types::{F1Result, F1ResultRow, MatchStatus, Sport};
use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp, ToSpan};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const BASE: &str = "https://api.openf1.org/v1";
const TIMETABLE_TTL: Duration = Duration::from_hours(6);
const TIMETABLE_RETRY: Duration = Duration::from_mins(15);

static TIMETABLES: LazyLock<Mutex<TimetableCache>> = LazyLock::new(Mutex::default);

fn timetable_time<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Timestamp>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.and_then(|date| date.parse().ok()))
}

#[derive(Clone, Deserialize)]
struct TimetableSession {
    session_name: String,
    #[serde(default, deserialize_with = "timetable_time")]
    date_start: Option<Timestamp>,
    #[serde(default, deserialize_with = "timetable_time")]
    date_end: Option<Timestamp>,
    #[serde(default)]
    is_cancelled: bool,
}

#[derive(Default, Deserialize)]
#[serde(transparent)]
pub(crate) struct Timetable(Vec<TimetableSession>);

impl Timetable {
    /// A restart can reuse scheduled ends already saved with this season's rows.
    pub(crate) fn from_matches(matches: &[NormalizedMatch], season: i32) -> Self {
        Self(
            matches
                .iter()
                .filter(|m| {
                    m.sport == Sport::Motorsport
                        && m.league == "F1"
                        && m.id / crate::f1::SEASON_ID_FACTOR == i64::from(season)
                        && !m.date_only
                })
                .filter_map(|m| {
                    let end = m.motor_live_until?;
                    // A fallback estimate gives the same answer without a saved key.
                    (end != crate::f1::estimated_end(m)).then(|| TimetableSession {
                        session_name: m.team_a.label.clone(),
                        date_start: Some(m.begin_at),
                        date_end: Some(end),
                        is_cancelled: m.status == MatchStatus::Canceled,
                    })
                })
                .collect(),
        )
    }

    pub(crate) fn end(&self, name: &str, start: Timestamp) -> Option<Timestamp> {
        let mut matching = self
            .0
            .iter()
            .filter(|s| s.session_name == name && s.date_start == Some(start));
        let session = matching.next()?;
        // Even an invalid second end makes the start/name pair ambiguous.
        if matching.next().is_some() || session.is_cancelled {
            return None;
        }
        let end = session.date_end?;
        let duration = end.duration_since(start);
        let max = SignedDuration::from_hours(if name == "Race" { 4 } else { 2 });
        (duration.is_positive() && duration <= max).then_some(end)
    }

    fn has_usable_end(&self) -> bool {
        self.0.iter().any(|session| {
            session
                .date_start
                .is_some_and(|start| self.end(&session.session_name, start).is_some())
        })
    }

    fn retain_omitted_ends(&mut self, previous: &Self) {
        // Saved calendar rows have no OpenF1 meeting id. A same-named
        // session within a few days is evidence of a changed start in the same
        // race weekend. Matches still require exact starts.
        let weekend = SignedDuration::from_hours(3 * 24);
        let omitted: Vec<_> = previous
            .0
            .iter()
            .filter(|s| {
                s.date_start.is_some_and(|start| {
                    !self.0.iter().any(|fresh| {
                        fresh.session_name == s.session_name
                            && fresh
                                .date_start
                                .is_some_and(|new| (new - start).abs() <= weekend)
                    }) && previous.end(&s.session_name, start).is_some()
                })
            })
            .cloned()
            .collect();
        self.0.extend(omitted);
    }
}

struct CachedTimetable {
    next_attempt: Instant,
    timetable: Option<Arc<Timetable>>,
}

#[derive(Default)]
struct TimetableCache(HashMap<i32, CachedTimetable>);

impl TimetableCache {
    async fn refresh<F: Future<Output = Option<Timetable>>>(
        &mut self,
        season: i32,
        now: Instant,
        saved: impl FnOnce() -> Timetable,
        fetch: impl FnOnce() -> F,
    ) -> Option<Arc<Timetable>> {
        let entry = self.0.entry(season).or_insert_with(|| {
            let timetable = saved();
            CachedTimetable {
                next_attempt: now,
                timetable: timetable.has_usable_end().then(|| Arc::new(timetable)),
            }
        });
        if now >= entry.next_attempt {
            entry.next_attempt = now + TIMETABLE_RETRY;
            if let Some(mut timetable) = fetch().await.filter(Timetable::has_usable_end) {
                if let Some(previous) = entry.timetable.as_deref() {
                    timetable.retain_omitted_ends(previous);
                }
                entry.timetable = Some(Arc::new(timetable));
                entry.next_attempt = now + TIMETABLE_TTL;
            }
        }
        entry.timetable.clone()
    }
}

pub(crate) async fn timetable(client: &reqwest::Client, season: i32) -> Option<Arc<Timetable>> {
    TIMETABLES
        .lock()
        .await
        .refresh(
            season,
            Instant::now(),
            || crate::cache::f1_saved_timetable(season),
            || async {
                // The calendar can proceed without an end time. Bound the optional
                // request (including its body) and leave retries to later polls.
                client
                    .get(format!("{BASE}/sessions?year={season}"))
                    .header(reqwest::header::USER_AGENT, USER_AGENT)
                    .timeout(Duration::from_secs(3))
                    .send()
                    .await
                    .ok()?
                    .error_for_status()
                    .ok()?
                    .json()
                    .await
                    .ok()
            },
        )
        .await
}

// The field names are the OpenF1 wire keys verbatim (no `#[serde(rename)]`
// on this struct), so dropping the prefix means adding a rename attribute to
// each field restating the name it just lost.
#[allow(clippy::struct_field_names)]
#[derive(Deserialize)]
struct Meeting {
    meeting_key: i64,
    #[serde(default)]
    meeting_name: String,
    #[serde(default)]
    date_start: String,
}

// The field names are the OpenF1 wire keys verbatim (no `#[serde(rename)]`
// on this struct), so dropping the prefix means adding a rename attribute to
// each field restating the name it just lost.
#[allow(clippy::struct_field_names)]
#[derive(Deserialize)]
struct Session {
    session_key: i64,
    #[serde(default)]
    session_name: String,
    #[serde(default)]
    date_start: String,
}

// The field names are the OpenF1 wire keys verbatim (no `#[serde(rename)]`
// on this struct), so dropping the prefix means adding a rename attribute to
// each field restating the name it just lost.
#[allow(clippy::struct_field_names)]
#[derive(Deserialize)]
struct Driver {
    driver_number: i64,
    #[serde(default)]
    full_name: String,
    #[serde(default)]
    first_name: Option<String>,
    #[serde(default)]
    last_name: Option<String>,
    #[serde(default)]
    team_name: String,
}

#[derive(Deserialize)]
struct SessionResult {
    session_key: i64,
    #[serde(default)]
    position: Option<i64>,
    #[serde(default)]
    driver_number: i64,
    /// The driver's fastest lap, in seconds (e.g. 76.363). Lenient because the
    /// meeting-wide result list mixes session types: practice is a single number,
    /// but qualifying is an array (Q1/Q2/Q3) — kept as raw JSON and read as a
    /// scalar only where it is one (the practice rows we use).
    #[serde(default)]
    duration: serde_json::Value,
}

/// GET + parse JSON, retrying a few times on a rate-limit (429) or server hiccup
/// — OpenF1 throttles bursts, so a short backoff lets the weekend's handful of
/// calls through. Returns `None` on a clean client error or once retries run out.
async fn get_json<T: DeserializeOwned>(client: &reqwest::Client, url: &str) -> Option<T> {
    for attempt in 0u32..4 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500 * u64::from(attempt))).await;
        }
        let Ok(resp) = client
            .get(url)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .send()
            .await
        else {
            continue; // network blip — retry
        };
        let status = resp.status();
        if status.as_u16() == 429 || status.is_server_error() {
            continue; // throttled / transient — retry
        }
        return resp.error_for_status().ok()?.json().await.ok();
    }
    None
}

/// The date part of an OpenF1 "2026-06-12T11:30:00+00:00" timestamp.
fn date_of(ts: &str) -> Option<Date> {
    ts.get(..10)
        .and_then(|d| Date::strptime("%Y-%m-%d", d).ok())
}

/// Format a lap time given in seconds, e.g. 76.363 → "1:16.363".
// A lap time in seconds from the wire. Rust defines float-to-int `as` as
// saturating (and NaN as 0), so a nonsense value formats as a nonsense time
// rather than wrapping to a plausible-looking one; `secs <= 0.0` is rejected
// above. Real laps are two to three digits of seconds.
#[allow(clippy::cast_possible_truncation)]
fn fmt_laptime(secs: f64) -> String {
    if secs <= 0.0 {
        return String::new();
    }
    let total_ms = (secs * 1000.0).round() as i64;
    let m = total_ms / 60_000;
    let s = (total_ms % 60_000) / 1000;
    let ms = total_ms % 1000;
    if m > 0 {
        format!("{m}:{s:02}.{ms:03}")
    } else {
        format!("{s}.{ms:03}")
    }
}

/// Title-case an ALL-CAPS surname fallback (e.g. "Oliver BEARMAN" → "Oliver
/// Bearman"); used only when first/last name fields are absent.
fn title_case(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first
                    .to_uppercase()
                    .chain(chars.flat_map(char::to_lowercase))
                    .collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn driver_display(d: &Driver) -> String {
    // OpenF1's names are inconsistently cased (some surnames are ALL-CAPS), so
    // title-case whichever form we use for a uniform look alongside the Jolpica
    // race/quali names.
    let name = match (&d.first_name, &d.last_name) {
        (Some(f), Some(l)) if !f.is_empty() && !l.is_empty() => format!("{f} {l}"),
        _ => d.full_name.clone(),
    };
    title_case(&name)
}

/// The OpenF1 meeting (GP weekend) for a Jolpica race date: a non-testing meeting
/// whose start falls within the few days before the race (FP1 is ~2 days before).
async fn meeting_for_date(client: &reqwest::Client, season: i64, race_date: Date) -> Option<i64> {
    let url = format!("{BASE}/meetings?year={season}");
    let meetings: Vec<Meeting> = get_json(client, &url).await?;
    let lo = race_date - 4.days();
    meetings
        .into_iter()
        .filter(|m| !m.meeting_name.to_lowercase().contains("testing"))
        .find(|m| date_of(&m.date_start).is_some_and(|d| d >= lo && d <= race_date))
        .map(|m| m.meeting_key)
}

/// Build one driver-number → (name, team) map for the weekend.
async fn driver_map(
    client: &reqwest::Client,
    meeting_key: i64,
) -> std::collections::HashMap<i64, (String, String)> {
    let url = format!("{BASE}/drivers?meeting_key={meeting_key}");
    let drivers: Vec<Driver> = get_json(client, &url).await.unwrap_or_default();
    let mut map = std::collections::HashMap::new();
    for d in drivers {
        map.entry(d.driver_number)
            .or_insert_with(|| (driver_display(&d), d.team_name.clone()));
    }
    map
}

/// One practice session's classification from the meeting-wide result list: best
/// lap per driver, ordered by position (detail = the fastest lap time).
fn session_rows(
    all: &[SessionResult],
    session_key: i64,
    drivers: &std::collections::HashMap<i64, (String, String)>,
) -> Vec<F1ResultRow> {
    let mut rows: Vec<&SessionResult> = all
        .iter()
        .filter(|r| r.session_key == session_key)
        .collect();
    // Classified order: by position, the unplaced (no lap) last.
    rows.sort_by_key(|r| r.position.unwrap_or(i64::MAX));
    rows.iter()
        .map(|r| {
            let (driver, constructor) = drivers
                .get(&r.driver_number)
                .cloned()
                .unwrap_or_else(|| (format!("#{}", r.driver_number), String::new()));
            F1ResultRow {
                pos: r.position.map_or_default(|p| p.to_string()),
                driver,
                constructor,
                detail: r.duration.as_f64().map_or_default(fmt_laptime),
                // Practice comes from OpenF1 (team names, not Ergast ids); flags +
                // constructor logos are only wired for the race/quali results.
                flag: String::new(),
                constructor_logo: String::new(),
                constructor_abbrev: String::new(),
            }
        })
        .collect()
}

/// Practice classifications (FP1/FP2/FP3) for the Grand Prix on `race_date`, as
/// [`F1Result`] sections in session order. Empty if the weekend can't be matched
/// or OpenF1 has no practice data for it (anything pre-2023, or upcoming).
pub async fn fetch_practice(
    client: &reqwest::Client,
    season: i64,
    race_date: Date,
) -> Vec<F1Result> {
    let Some(meeting_key) = meeting_for_date(client, season, race_date).await else {
        return Vec::new();
    };
    // Fetch the practice sessions, every session result for the weekend (one
    // meeting-wide call, not one per session), and the driver map — sequentially,
    // so OpenF1's burst throttle stays happy.
    let sessions_url = format!("{BASE}/sessions?meeting_key={meeting_key}&session_type=Practice");
    let results_url = format!("{BASE}/session_result?meeting_key={meeting_key}");
    let mut sessions: Vec<Session> = get_json(client, &sessions_url).await.unwrap_or_default();
    let results: Vec<SessionResult> = get_json(client, &results_url).await.unwrap_or_default();
    let drivers = driver_map(client, meeting_key).await;
    // FP1, FP2, FP3 in order.
    sessions.sort_by(|a, b| a.date_start.cmp(&b.date_start));
    let mut out = Vec::new();
    for s in sessions {
        let rows = session_rows(&results, s.session_key, &drivers);
        if !rows.is_empty() {
            out.push(F1Result {
                session: s.session_name,
                rows,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timetable_partial_refresh_keeps_only_omitted_ends() {
        let initial = r#"[
            {"session_name":"Race","date_start":"2026-06-28T13:00:00Z","date_end":"2026-06-28T15:00:00Z"},
            {"session_name":"Race","date_start":"2026-07-05T13:00:00Z","date_end":"2026-07-05T15:00:00Z"},
            {"session_name":"Practice 1","date_start":"2026-06-26T11:30:00Z","date_end":"2026-06-26T13:00:00Z"},
            {"session_name":"Practice 2","date_start":"2026-06-26T15:00:00Z","date_end":"2026-06-26T16:30:00Z"},
            {"session_name":"Qualifying","date_start":"2026-06-27T14:00:00Z","date_end":"2026-06-27T15:15:00Z"}
        ]"#;
        let partial = r#"[
            {"session_name":"Race","date_start":"2026-07-05T14:00:00Z","date_end":"2026-07-05T16:00:00Z"},
            {"session_name":"Practice 1","date_start":"2026-06-26T11:30:00+00:00","date_end":"2026-06-26T13:15:00Z","is_cancelled":true},
            {"session_name":"Practice 2","date_start":"2026-06-26T15:00:00Z","date_end":"bad end"},
            {"session_name":"Qualifying","date_start":"2026-06-27T14:00:00Z","date_end":"2026-06-27T15:00:00Z"},
            {"session_name":"Qualifying","date_start":"2026-06-27T14:00:00+00:00","date_end":null}
        ]"#;
        let now = Instant::now();
        for restored in [false, true] {
            let mut cache = TimetableCache::default();
            let seed = if restored {
                let initial: Timetable = serde_json::from_str(initial).unwrap();
                let rows: Vec<_> = initial
                    .0
                    .iter()
                    .enumerate()
                    .map(|(index, s)| {
                        let mut m = NormalizedMatch::team_sport(
                            202_600_000 + i64::try_from(index).unwrap(),
                            Sport::Motorsport,
                            "F1",
                            s.date_start.unwrap(),
                            MatchStatus::Live,
                            crate::feed::NormalizedTeam {
                                label: s.session_name.clone(),
                                name: String::new(),
                                abbrev: String::new(),
                                score: None,
                            },
                            crate::feed::NormalizedTeam {
                                label: String::new(),
                                name: String::new(),
                                abbrev: String::new(),
                                score: None,
                            },
                        );
                        m.motor_live_until = s.date_end;
                        m
                    })
                    .collect();
                let mut conn = crate::store::open(":memory:").unwrap();
                crate::store::upsert_and_prune(&mut conn, &rows, 0, 0, &[]).unwrap();
                let rows = crate::store::load_all(&conn).unwrap();
                Timetable::from_matches(&rows, 2026)
            } else {
                cache
                    .refresh(2026, now, Timetable::default, || async {
                        Some(serde_json::from_str(initial).unwrap())
                    })
                    .await
                    .unwrap();
                Timetable::default()
            };
            let refreshed = cache
                .refresh(
                    2026,
                    now + Duration::from_hours(6),
                    || {
                        assert!(restored, "a warm cache must not rebuild from the snapshot");
                        seed
                    },
                    || async { Some(serde_json::from_str(partial).unwrap()) },
                )
                .await
                .unwrap();
            for (name, start, end) in [
                ("Race", "2026-06-28T13:00:00Z", Some("2026-06-28T15:00:00Z")),
                ("Race", "2026-07-05T13:00:00Z", None),
                ("Race", "2026-07-05T14:00:00Z", Some("2026-07-05T16:00:00Z")),
                ("Practice 1", "2026-06-26T11:30:00Z", None),
                ("Practice 2", "2026-06-26T15:00:00Z", None),
                ("Qualifying", "2026-06-27T14:00:00Z", None),
            ] {
                assert_eq!(
                    refreshed.end(name, start.parse().unwrap()),
                    end.map(|end| end.parse().unwrap()),
                    "{name} at {start}, restored={restored}"
                );
            }
        }
    }

    #[tokio::test]
    async fn timetable_refresh_throttles_failures_and_keeps_the_last_seasons_data() {
        let mut cache = TimetableCache::default();
        let now = Instant::now();
        let retry = now + Duration::from_mins(15);
        let before_retry = retry.checked_sub(Duration::from_secs(1)).unwrap();
        let start = "2026-05-01T16:00:00Z".parse().unwrap();
        let expected_end = "2026-05-01T17:30:00Z".parse().unwrap();
        assert!(
            cache
                .refresh(2026, now, Timetable::default, || async { None })
                .await
                .is_none()
        );
        assert!(
            cache
                .refresh(2026, before_retry, Timetable::default, || async {
                    panic!("a cold outage retried too soon")
                })
                .await
                .is_none()
        );
        let cached = cache
            .refresh(2026, retry, Timetable::default, || async {
                Some(serde_json::from_str(
                    r#"[{"session_name":"Practice 1","date_start":"2026-05-01T16:00:00Z","date_end":"2026-05-01T17:30:00Z"}]"#,
                ).unwrap())
            })
            .await
            .unwrap();
        assert_eq!(cached.end("Practice 1", start), Some(expected_end));
        assert!(
            cache
                .refresh(2027, retry, Timetable::default, || async { None })
                .await
                .is_none()
        );

        let expiry = retry + Duration::from_hours(6);
        let next_retry = expiry + Duration::from_mins(15);
        let invalid = r#"[
            {"session_name":"Practice 1","date_start":"2026-05-01T16:00:00Z","date_end":"2026-05-01T16:00:00Z"}
        ]"#;
        let duplicate = r#"[
            {"session_name":"Practice 1","date_start":"2026-05-01T16:00:00Z","date_end":"2026-05-01T17:00:00Z"},
            {"session_name":"Practice 1","date_start":"2026-05-01T16:00:00+00:00","date_end":"2026-05-01T16:00:00Z"}
        ]"#;
        for (at, should_fetch, payload) in [
            (
                expiry.checked_sub(Duration::from_secs(1)).unwrap(),
                false,
                None,
            ),
            (expiry, true, Some(invalid)),
            (
                next_retry.checked_sub(Duration::from_secs(1)).unwrap(),
                false,
                None,
            ),
            (next_retry, true, Some(duplicate)),
            (next_retry + Duration::from_mins(15), true, None),
        ] {
            let mut fetched = false;
            let cached = cache
                .refresh(2026, at, Timetable::default, || {
                    fetched = true;
                    async { payload.map(|json| serde_json::from_str(json).unwrap()) }
                })
                .await
                .unwrap();
            assert_eq!(fetched, should_fetch);
            assert_eq!(cached.end("Practice 1", start), Some(expected_end));
        }
    }

    #[test]
    fn formats_lap_times() {
        assert_eq!(fmt_laptime(76.363), "1:16.363");
        assert_eq!(fmt_laptime(90.5), "1:30.500");
        assert_eq!(fmt_laptime(0.0), "");
    }

    #[test]
    fn title_cases_allcaps_surnames() {
        assert_eq!(title_case("Oliver BEARMAN"), "Oliver Bearman");
        assert_eq!(title_case("Kimi ANTONELLI"), "Kimi Antonelli");
    }

    #[test]
    fn parses_meeting_date() {
        assert_eq!(
            date_of("2026-06-12T11:30:00+00:00"),
            Some(jiff::civil::date(2026, 6, 12))
        );
    }
}
