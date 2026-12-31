# How it works

How the server gets its data and keeps it fresh, how the tier-1 filter decides what
to show, and what the free data tier can't do.
Back to the [README](../README.md).

- A background task polls the [PandaScore](https://pandascore.co) API,
  normalizes matches, applies the tier-1 filter, and caches the result in
  memory. Page requests read the cache — they never block on the API.
- Polling is **adaptive**: schedules change slowly (and the free tier has no
  live feed), so it idles at ~20 min and bursts to ~1 min only while a match is
  live or starts within ~15 min, to catch final scores/status.
- A **live fast lane** covers NFL, NBA, NHL, PWHL and MLB: while one of their games
  is live or starts within 5 min, a separate task polls just that day's
  scoreboard every `live_poll_secs` (default 10 s) and patches score, status and
  a period/clock label (`Q2 4:08`, `P1 INT`, `Bot 4th`) in memory. Open pages
  refetch every 15 s while a live game is on screen, so a live score trails the
  upstream feed by roughly 5–25 s. On the home and day schedules, keyboard focus
  and selections in unchanged text stay in place when only scores, winner
  styling or clock values change. Scores, winner styling and live clock labels
  stay hidden until revealed.
- The **PWHL playoff bracket** uses ESPN's matchups and series wins. Starting
  with the [2027 playoffs](https://www.thepwhl.com/en/news/2026/october/02/pwhl-announces-2026-27-regular-season-schedule),
  eight teams play a best-of-three first round, followed by best-of-five
  conference finals and a best-of-five Walter Cup Final. Through 2026, both
  the semifinals and the final were best of five. From 2027 the server waits
  for all four opening matchups before replacing the cached bracket. It checks
  a lone conference final against the standings and waits for both conference
  finals before showing the Cup Final. A later pairing can confirm a winner
  even if ESPN hasn't reported the deciding score. In that case the score
  stays blank. Saved reveals follow the teams as the bracket is reordered.
- Fetching is **depth-aware**: the idle cadence does a *deep scan*, paginating
  the upcoming feed across the whole `UPCOMING_DAYS` window so a tier-1 event is
  found even behind hundreds of low-tier matches; frequent active polls fetch
  only the first page. A rate-limited or failed later page returns a partial
  result and the SQLite cache fills the rest in on the next poll. All of this
  stays far under the free tier's 1,000 req/hr limit.
- Matches are also persisted to a small **SQLite** database (`DB_PATH`), keyed by
  `(id, sport)` and upserted each poll with a 2-day retention window. On restart
  the app serves the last-known data instantly (no re-fetch burst), and a match
  that finishes and drops out of the API window is retained until it ages out.
- Times are shown in the **viewer's own timezone** (auto-detected in the browser
  and sent to the server, which formats + groups by day accordingly). `DISPLAY_TZ`
  is the fallback used for the first server render / non-JS clients. A row whose source
  gives only a date (a TFT day with no broadcast time, or a WRC, WEC or MotoGP event
  without its session times) shows no clock until a real start time arrives.
- TFT broadcasts use exact CompeteTFT stage matches when available. For the
  March 2027 Regional Finals EMEA, the six ordered overview stages fill in missing
  labels when the six broadcasts fall on distinct UTC dates, Play-Ins matches the
  first date and every other known stage ID agrees with that order. Otherwise
  unmatched broadcasts keep the feed's event type as their label.
- Time format is toggleable **24h / 12h** (default 24h), remembered in
  `localStorage`. Each league/event gets a stable color, and can be filtered.
- **Scores are hidden by default** (spoiler guard). A top-right "show scores"
  toggle reveals all (persisted), or a per-event "show score" button reveals
  just one event — so it's not all-or-nothing.
- Each event header links to the **exact Liquipedia event page** when it can be
  resolved (looked up once per event via Liquipedia's search API and cached in
  SQLite, with validation + fallback so it never regresses to a worse link),
  else the official site or a Liquipedia search. Match rows link to the official
  stream.
- When neither a PandaScore token nor a saved schedule is available, the app
  serves built-in demo data. `DEMO=1` forces fixtures, bypasses SQLite and
  disables Web Push. Web Push is also disabled when the app falls back to
  fixtures. Fictional esports and Seattle sports matchups are dated relative
  to startup, so both schedules and cross-mode search work without live data.

## Tuning what counts as "tier 1"

Edit the allowlist/denylist in [`src/tiering.rs`](../src/tiering.rs):

- **Base:** keep matches whose PandaScore tournament tier is `S` or `A`.
- **Denylist** (substring on any slug): force-exclude noise tagged S/A
  (academy/challenger/qualifier/showmatch…).
- **Allowlist** (exact full-slug): force-include events the API mis-tiers.
- Precedence: allowlist > denylist > base. Covered by unit tests.

## Limitations

The PandaScore free tier has no real-time score feed, so "live" is inferred
(start time passed, not yet finished) and scores update on the next poll, not
instantly. Recent results depend on what the free tier returns.

A TFT row with only a date reads as live only if the source says so, since its start hour
is unknown. Otherwise it is upcoming until 10:00 UTC the next day, when the date has ended
at UTC−10, and then finished.

A WRC, WEC or MotoGP event with only dates keeps a blank clock and reads as LIVE
only when the source reports it. A subsequent scheduled report clears LIVE.
At 10:00 UTC the day after the last published date, an upcoming or live round
reads as finished and releases the next round, even after a missed poll or
restart. An absent, invalid or earlier end date uses the first date instead.
An older date-only row without a saved cutoff uses that same single-date fallback
and reads as unconfirmed unless the source reported a finish or cancellation.
The series stays eligible for fast timetable polling from 11:00 UTC on the first
day through the active window, until a finish, cancellation or the cutoff. This
uses the shared poll loop and daily request cap. WRC prioritizes the current rally's
timetable even if the source still says it is scheduled.

A timed WRC stage is estimated to end one hour after its start. MotoGP sessions and
WEC support sessions get two hours, WEC races get eight, and the 24 Hours of Le Mans
gets 24. An explicit live report keeps the session live until at least 15 minutes
after that report. WEC race confirmations last at least one idle loop interval
plus one fast series interval (25 minutes by default), so they can bridge the
idle ticks once a race is past the shared poller's five-hour fast window. The
cutoff is saved with the session, so a failed or skipped poll cannot renew it.
If a WEC or MotoGP response supplies no usable race start and a timed race was
saved, the saved race keeps its start and cutoff. In that case, a finish or
cancellation reported for the race takes precedence, with the event's finish
or cancellation as a fallback. Older rows labeled `Race` at exactly noon UTC
with no cutoff, results reference, or venue time zone are treated as placeholders:
those fields are the only way to distinguish a genuine noon start in that shape.
At the cutoff, the session reads as finished and no longer holds back the next
round. The series stays eligible for fast polling through the start and can make
one final attempt after expiry at the next loop tick on which the fast interval
has elapsed, within the existing daily request cap.

A timed F1 session uses Jolpica's start and OpenF1's scheduled end when exactly
one timetable entry matches the session name and UTC start and gives a plausible
end. The season timetable is cached for six hours; if a refresh fails or returns
no usable ends, the last usable timetable stays in use and the next attempt
waits at least 15 minutes.
An otherwise usable partial timetable keeps previous ends for omitted sessions,
including ends restored from the saved calendar at startup. A same-name entry
from the same race weekend supersedes the saved end, even if its start moved
or its end is unusable.
Without a usable end, a race gets three hours and any other session gets one.
These are scheduled windows, so they cannot confirm stoppages or delays. The
cutoff is saved with the row, and the session reads as finished at that time.
An F1 session with no start time keeps its UTC midnight anchor and has no
cutoff. A successful poll marks it finished more than three hours after that
anchor; a stale upcoming row reads as live for up to five hours.

A match that is still live at local midnight stays on the homepage under the day it
started. Timed motorsport sessions stay until their cutoff; the usual
carry-over is up to five hours from the start for inferred live matches, or eight
hours for a stored live status. A date-only motorsport round carries over only
with a confirmed live status, within eight hours of its noon UTC anchor. An
unconfirmed round can still hold its place as the current round after local
midnight even when its row no longer appears on the homepage. A TFT date-only
row carries over only with a stored live status. A page for a single day or a date
range lists a match only on the day it started.

Every schedule heading whose date or date range includes today in your time zone
is highlighted. An overnight group and a separate group later that day can both
be highlighted. A heading turns grey once its last date has passed.

When the first heading and its "‹ earlier" control do not fit on one line, the
control moves to its own line above the heading, aligned to the right.
