//! Extract competetft.com's server-rendered data. The Next.js app embeds its
//! GraphQL results as RSC payload chunks (`self.__next_f.push([n,"…"])`); we
//! concatenate the decoded chunk strings and pull the typed objects we need out
//! of the resulting blob.

use jiff::Timestamp;

/// Concatenate the decoded `self.__next_f.push([n,"…"])` payload chunks into one
/// blob. Each chunk's payload is a JSON string literal (escaped); we decode it
/// with `serde_json` so `\uXXXX` / `\n` / `\"` come through correctly.
#[must_use]
pub fn rsc_blob(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    let marker = "self.__next_f.push([";
    while let Some(i) = rest.find(marker) {
        rest = &rest[i + marker.len()..];
        // Skip the leading `<n>,` and take the following JSON string literal.
        let Some(q) = rest.find('"') else { break };
        let after = &rest[q..];
        let bytes = after.as_bytes();
        // Find the matching closing quote, honoring backslash escapes. `"` and
        // `\` are ASCII, and UTF-8 continuation bytes are all >= 0x80, so this
        // byte walk never splits a multibyte char and `after[..=j]` stays on a
        // char boundary.
        let mut j = 1;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' => j += 2,
                b'"' => break,
                _ => j += 1,
            }
        }
        if j >= bytes.len() {
            break;
        }
        let literal = &after[..=j];
        if let Ok(s) = serde_json::from_str::<String>(literal) {
            out.push_str(&s);
        }
        rest = &after[j + 1..];
    }
    out
}

/// One broadcast day of a tournament, from competetft's schedule feed. The
/// `stage_id` joins to a tournament-overview stage tab (which carries the sheet
/// URL); the `date` is the precise broadcast start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompeteEvent {
    pub tournament_id: String,
    pub stage_id: String,
    pub date: Timestamp,
    pub event_type: String,
}

/// Pull the `"key":"value"` string field out of a flat JSON object slice.
fn str_field(obj: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let s = obj.find(&pat)? + pat.len();
    let e = obj[s..].find('"')? + s;
    Some(obj[s..e].to_string())
}

/// Parse the `/en-US/schedule` page into TFT broadcast events. Non-broadcast
/// milestones (registration, ladder/cup snapshots) are different `__typename`s
/// and are ignored; so are non-`tft` sports. Every `eventType` is kept: each
/// circuit has its own (Trials, Pro Circuit cups, …), and a broadcast dropped
/// here leaves its tournament on `derive_sessions`'s date-only fallback.
#[must_use]
pub fn parse_schedule(html: &str) -> Vec<CompeteEvent> {
    parse_schedule_blob(&rsc_blob(html))
}

/// [`parse_schedule`] over an already-decoded RSC blob. The schedule page is the
/// largest document this module handles (~250 KB), and its blob is wanted twice —
/// once here and once by [`parse_tournament_ids_blob`] — so callers with both in
/// mind decode once and pass it in.
#[must_use]
pub fn parse_schedule_blob(blob: &str) -> Vec<CompeteEvent> {
    let mut out = Vec::new();
    for chunk in blob
        .split("\"__typename\":\"CompeteEventScheduleItem\"")
        .skip(1)
    {
        // The item is a flat object (arrays use `]`, not `}`), so the first `}`
        // closes it.
        let obj = &chunk[..chunk.find('}').unwrap_or(chunk.len())];
        if str_field(obj, "sport").as_deref() != Some("tft") {
            continue;
        }
        let (Some(tournament_id), Some(stage_id), Some(date), Some(event_type)) = (
            str_field(obj, "esportsTournamentId"),
            str_field(obj, "esportsStageId"),
            str_field(obj, "date"),
            str_field(obj, "eventType"),
        ) else {
            continue;
        };
        let Ok(date) = date.parse::<Timestamp>() else {
            continue;
        };
        out.push(CompeteEvent {
            tournament_id,
            stage_id,
            date,
            event_type,
        });
    }
    out
}

/// Parse the `/en-US/schedule` page into the season's tournament ids — every
/// `Tournament` object the site lists, independent of broadcast windows. Each id
/// drives discovery (id → overview → published sheet). Order-preserving + deduped.
#[must_use]
pub fn parse_tournament_ids(html: &str) -> Vec<String> {
    parse_tournament_ids_blob(&rsc_blob(html))
}

/// [`parse_tournament_ids`] over an already-decoded RSC blob. See
/// [`parse_schedule_blob`] for why this split exists.
#[must_use]
pub fn parse_tournament_ids_blob(blob: &str) -> Vec<String> {
    let mut out = Vec::new();
    for chunk in blob.split("\"__typename\":\"Tournament\"").skip(1) {
        // The tournament's own `id` is the first field after the typename, so
        // truncating at the first `}` is enough to capture it — that brace closes
        // the nested `league` object, and `str_field` finds `id`, which precedes it.
        let obj = &chunk[..chunk.find('}').unwrap_or(chunk.len())];
        if let Some(id) = str_field(obj, "id")
            && !out.contains(&id)
        {
            out.push(id);
        }
    }
    out
}

/// A tournament's date span from the overview header (e.g. "Jul 10 – 12"). No
/// year — the overview text omits it; inferred later from context. Single-day
/// tournaments have `start == end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateRange {
    pub start: (u32, u32), // (month 1-12, day 1-31)
    pub end: (u32, u32),
}

/// Month number (1-12) for a 3+ letter English month abbreviation, else None.
// The position is an index into a 12-element array, so 0..=11.
#[allow(clippy::cast_possible_truncation)]
fn month_num(tok: &str) -> Option<u32> {
    const M: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let t = tok.get(..3)?;
    M.iter()
        .position(|m| t.eq_ignore_ascii_case(m))
        .map(|i| i as u32 + 1)
}

/// The leading run of ascii digits in a token as a number (drops trailing punctuation).
fn leading_num(tok: &str) -> Option<u32> {
    let digits: String = tok.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Strip HTML tags from a fragment, replacing each tag with a space.
fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// Parse a tournament date range from overview display text: "Jul 10 – 12",
/// "May 23 – Jun 7", or a single "Jul 10". Tolerates thin/nbsp spaces and en/em
/// dashes. Anchors on the first `<month> <day>` and reads an optional `- <end>`.
#[must_use]
pub fn parse_date_range(text: &str) -> Option<DateRange> {
    let norm: String = text
        .chars()
        .map(|c| match c {
            '\u{2009}' | '\u{00a0}' | '\u{202f}' => ' ',
            '\u{2013}' | '\u{2014}' => '-',
            other => other,
        })
        .collect();
    // Space out dashes so "10-12" tokenizes too.
    let norm = norm.replace('-', " - ");
    let toks: Vec<&str> = norm.split_whitespace().collect();
    let i = (0..toks.len().saturating_sub(1))
        .find(|&i| month_num(toks[i]).is_some() && leading_num(toks[i + 1]).is_some())?;
    let smon = month_num(toks[i])?;
    let sday = leading_num(toks[i + 1])?;
    let start = (smon, sday);
    let mut end = start;
    if toks.get(i + 2) == Some(&"-") {
        if let (Some(m), Some(d)) = (
            toks.get(i + 3).and_then(|t| month_num(t)),
            toks.get(i + 4).and_then(|t| leading_num(t)),
        ) {
            end = (m, d);
        } else if let Some(d) = toks.get(i + 3).and_then(|t| leading_num(t)) {
            end = (smon, d);
        }
    }
    Some(DateRange { start, end })
}

/// One stage tab of a tournament: its stage id (joins to a schedule event), its
/// display title ("Day 1"/"Finals"), and the published-sheet key + gid it links
/// (`sheet_key` empty when the tab links somewhere else).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompeteStage {
    pub stage_id: String,
    pub title: String,
    pub sheet_key: String,
    pub gid: Option<String>,
}

/// A tournament's overview: name, Set label, date range + status, and its
/// stage → sheet map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompeteTournament {
    pub id: String,
    pub name: String,
    pub set_label: String,
    pub date_range: Option<DateRange>,
    pub status: String,
    pub stages: Vec<CompeteStage>,
    /// Every `Stage` object's id and name, in page order, to name a broadcast
    /// whose stage has no tab (True Damage CN's overview has none). Not part of
    /// `stages`: a `Stage` object need not be a tab (Regional Finals EMEA has
    /// six and one tab), and `derive_sessions` counts tabs against the days.
    pub stage_names: Vec<(String, String)>,
}

/// The published-sheet key and gid from a `…/d/e/<KEY>/pubhtml#gid=<GID>` URL.
fn sheet_key_gid(url: &str) -> Option<(String, Option<String>)> {
    let key = url.split("/d/e/").nth(1)?.split('/').next()?.to_string();
    let gid = url
        .split("gid=")
        .nth(1)
        .map(|g| g.trim_matches(|c: char| !c.is_ascii_digit()).to_string())
        .filter(|g| !g.is_empty());
    Some((key, gid))
}

/// The substring of `blob` between `start` and the next `end` char after it.
fn between(blob: &str, start: &str, end: char) -> Option<String> {
    let s = blob.find(start)? + start.len();
    let e = blob[s..].find(end)? + s;
    Some(blob[s..e].to_string())
}

/// Every `Stage` object's id and name, in page order (see
/// [`CompeteTournament::stage_names`]).
fn parse_stage_names(blob: &str) -> Vec<(String, String)> {
    let mut stage_names: Vec<(String, String)> = Vec::new();
    for chunk in blob.split("\"__typename\":\"Stage\"").skip(1) {
        // `id` and `name` come before the nested `sections`.
        let obj = &chunk[..chunk.find(['{', '[']).unwrap_or(chunk.len())];
        if let (Some(id), Some(name)) = (str_field(obj, "id"), str_field(obj, "name"))
            && !stage_names.iter().any(|(i, _)| *i == id)
        {
            stage_names.push((id, name));
        }
    }
    stage_names
}

/// Parse a tournament `/overview` page into its name, Set label, and stage tabs.
/// The name comes from the page title (`Compete TFT | <name>`); the Set from the
/// `Set N Champion` heading; each stage is a `{id,title,url}` tab object, whose
/// URL gives the stage's sheet when it is a published Google Sheet.
#[must_use]
pub fn parse_tournament(id: &str, html: &str) -> CompeteTournament {
    let blob = rsc_blob(html);
    let name = between(&blob, "Compete TFT | ", '"').unwrap_or_default();
    let set_label =
        between(&blob, "\"children\":\"Set ", '"').map_or_default(|s| format!("Set {s}"));

    // Status + date range are rendered display text (the header pill + date),
    // not in the RSC blob. The status sits in the first `tt_uppercase` div; the
    // date range is the display text right after it (e.g. "… COMPLETED Jul 10 – 12").
    let status = between(html, "tt_uppercase\">", '<')
        .unwrap_or_default()
        .trim()
        .to_string();
    let date_range = html
        .find("tt_uppercase\">")
        // char-safe: take chars (the date text has multibyte thin-spaces/en-dashes),
        // never a byte slice that could split a codepoint. The window is generous
        // (the status badge's SVG icon varies by status); `parse_date_range` anchors
        // on the first `<month> <day>` after the status, so extra length only adds
        // safety margin, never an earlier false match.
        .map(|p| strip_tags(&html[p..].chars().take(2000).collect::<String>()))
        .and_then(|region| parse_date_range(&region));

    let stage_names = parse_stage_names(&blob);
    // Stage tabs are the flat `{"id":"<digits>","title":…,"url":…}` objects of
    // the navigation's `items` arrays, in tab order; its other links have
    // non-numeric ids ("participants"). A tab that links no sheet must also be
    // one of the page's `Stage` objects, which keeps out other `items` lists
    // (another tournament's id in a carousel). A tab's URL names the stage's sheet when
    // it is a published Google Sheet. A tab that links elsewhere (APAC's cups
    // link apactft.com) still names its stage, or the broadcast feed's stage ids
    // would join nothing and every day would share one fallback label.
    let mut stages: Vec<CompeteStage> = Vec::new();
    for items in blob.split("\"items\":[").skip(1) {
        let items = &items[..items.find(']').unwrap_or(items.len())];
        for chunk in items.split("{\"id\":\"").skip(1) {
            let obj = &chunk[..chunk.find('}').unwrap_or(chunk.len())];
            let Some((stage_id, rest)) = obj.split_once('"') else {
                continue;
            };
            if stage_id.is_empty()
                || !stage_id.bytes().all(|b| b.is_ascii_digit())
                || !rest.starts_with(",\"title\":\"")
            {
                continue;
            }
            let Some(title) = str_field(rest, "title") else {
                continue;
            };
            let (sheet_key, gid) = str_field(rest, "url")
                .and_then(|url| sheet_key_gid(&url))
                .unwrap_or_default();
            if sheet_key.is_empty() && !stage_names.iter().any(|(id, _)| id == stage_id) {
                continue;
            }
            // The page can carry the navigation twice; a copy that links the
            // sheet fills in one that doesn't.
            match stages.iter_mut().find(|s| s.stage_id == stage_id) {
                Some(s) => {
                    if s.sheet_key.is_empty() && !sheet_key.is_empty() {
                        s.sheet_key = sheet_key;
                        s.gid = gid;
                    }
                }
                None => stages.push(CompeteStage {
                    stage_id: stage_id.to_string(),
                    title,
                    sheet_key,
                    gid,
                }),
            }
        }
    }
    // A sheet link the navigation scan missed (another array, another key
    // order) still names its stage, as every sheet link always has.
    let anchor = "\"url\":\"https://docs.google.com/spreadsheets";
    let mut from = 0;
    while let Some(rel) = blob[from..].find(anchor) {
        let url_start = from + rel + "\"url\":\"".len();
        let url_end = blob[url_start..]
            .find('"')
            .map_or(blob.len(), |e| url_start + e);
        // The object's id + title precede its url; take the closest of each.
        let window = &blob[from..url_start];
        let back = |k: &str| -> Option<String> {
            let pat = format!("\"{k}\":\"");
            let s = window.rfind(&pat)? + pat.len();
            let e = window[s..].find('"')? + s;
            Some(window[s..e].to_string())
        };
        if let (Some(stage_id), Some(title), Some((sheet_key, gid))) = (
            back("id"),
            back("title"),
            sheet_key_gid(&blob[url_start..url_end]),
        ) {
            match stages.iter_mut().find(|s| s.stage_id == stage_id) {
                Some(s) => {
                    if s.sheet_key.is_empty() {
                        s.sheet_key = sheet_key;
                        s.gid = gid;
                    }
                }
                None => stages.push(CompeteStage {
                    stage_id,
                    title,
                    sheet_key,
                    gid,
                }),
            }
        }
        from = url_end;
    }
    CompeteTournament {
        id: id.to_string(),
        name,
        set_label,
        date_range,
        status,
        stages,
        stage_names,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tournament_overview() {
        let html = include_str!("../fixtures/competetft_tournament.html");
        let t = parse_tournament("116323184504995859", html);
        assert!(t.name.contains("Tactician"));
        assert!(t.set_label.contains("Set 17"));
        let day2 = t
            .stages
            .iter()
            .find(|s| s.stage_id == "116323184505454613")
            .unwrap();
        assert_eq!(day2.title, "Day 2");
        assert!(day2.sheet_key.starts_with("2PACX-"));
        assert_eq!(day2.gid.as_deref(), Some("532077851"));
        assert_eq!(t.stages.len(), 3);
    }

    #[test]
    fn parse_tournament_keeps_stage_tabs_without_a_sheet() {
        // Shaped like the K/DA Cup APAC overview, whose tabs link apactft.com
        // instead of a sheet; Day 1 links one here. Stages come from the tabs, not
        // the `Stage` objects (Regional Finals EMEA has six of those and one tab),
        // so "14", with no tab, is left out, and Day 1, with no Stage object,
        // stays first.
        let html = r#"<script>self.__next_f.push([1,"{\"__typename\":\"Stage\",\"id\":\"14\",\"name\":\"Day 3\",\"slug\":\"day_3\",\"sections\":[{\"__typename\":\"Section\",\"name\":\"Regional Championship\"}]},{\"__typename\":\"Stage\",\"id\":\"12\",\"name\":\"Day 2\",\"slug\":\"day_2\",\"sections\":[]},{\"__typename\":\"Stage\",\"id\":\"13\",\"name\":\"Finals\",\"slug\":\"finals\",\"sections\":[]}\n{\"items\":[{\"id\":\"11\",\"title\":\"Day 1\",\"badgeLabel\":\"$undefined\",\"url\":\"https://docs.google.com/spreadsheets/d/e/2PACX-KEY/pubhtml#gid=5\"},{\"id\":\"12\",\"title\":\"Day 2\",\"badgeLabel\":\"$undefined\",\"url\":\"https://set19.apactft.com/tpc1\"},{\"id\":\"13\",\"title\":\"Finals\",\"badgeLabel\":\"$undefined\",\"url\":\"https://set19.apactft.com/tpc1\"}]}"])</script>"#;
        let t = parse_tournament("10", html);
        let stages: Vec<(&str, &str, &str)> = t
            .stages
            .iter()
            .map(|s| (s.stage_id.as_str(), s.title.as_str(), s.sheet_key.as_str()))
            .collect();
        assert_eq!(
            stages,
            [
                ("11", "Day 1", "2PACX-KEY"),
                ("12", "Day 2", ""),
                ("13", "Finals", ""),
            ]
        );
        assert_eq!(t.stages[0].gid.as_deref(), Some("5"));
        let names: Vec<(&str, &str)> = t
            .stage_names
            .iter()
            .map(|(id, name)| (id.as_str(), name.as_str()))
            .collect();
        assert_eq!(names, [("14", "Day 3"), ("12", "Day 2"), ("13", "Finals")]);
    }

    #[test]
    fn parse_tournament_reads_stage_tabs_from_the_navigation_only() {
        // A numeric-id object outside the navigation's `items`, or in another
        // `items` list but not one of the page's stages, is not a tab, and a copy
        // of a tab that links the sheet fills in one that doesn't.
        let html = r#"<script>self.__next_f.push([1,"{\"__typename\":\"Stage\",\"id\":\"21\",\"name\":\"Day 1\",\"sections\":[]}\n{\"related\":[{\"id\":\"98\",\"title\":\"Other Cup\",\"url\":\"/en-US/tournament/98\"}]}\n{\"items\":[{\"id\":\"99\",\"title\":\"Other Cup\",\"url\":\"/en-US/tournament/99\"}]}\n{\"items\":[{\"id\":\"participants\",\"title\":\"Participating Players\",\"url\":\"/p\"},{\"id\":\"21\",\"title\":\"Day 1\"}]}\n{\"items\":[{\"id\":\"21\",\"title\":\"Day 1\",\"url\":\"https://docs.google.com/spreadsheets/d/e/2PACX-K2/pubhtml\"}]}"])</script>"#;
        let t = parse_tournament("20", html);
        let stages: Vec<(&str, &str)> = t
            .stages
            .iter()
            .map(|s| (s.stage_id.as_str(), s.sheet_key.as_str()))
            .collect();
        assert_eq!(stages, [("21", "2PACX-K2")]);
    }

    #[test]
    fn parse_tournament_takes_sheet_links_outside_the_navigation() {
        // A sheet link in another shape still names its stage; with no `Stage`
        // objects, an `items` entry that links no sheet is not a tab.
        let html = r#"<script>self.__next_f.push([1,"{\"items\":[{\"id\":\"41\",\"title\":\"Other Cup\",\"url\":\"/en-US/tournament/41\"}]}\n{\"title\":\"Day 1\",\"id\":\"31\",\"url\":\"https://docs.google.com/spreadsheets/d/e/2PACX-K3/pubhtml\"}"])</script>"#;
        let t = parse_tournament("30", html);
        let stages: Vec<(&str, &str, &str)> = t
            .stages
            .iter()
            .map(|s| (s.stage_id.as_str(), s.title.as_str(), s.sheet_key.as_str()))
            .collect();
        assert_eq!(stages, [("31", "Day 1", "2PACX-K3")]);
    }

    #[test]
    fn parses_schedule_feed() {
        let html = include_str!("../fixtures/competetft_schedule.html");
        let evs = parse_schedule(html);
        // Tactician's Crown = 3 broadcast days
        let tc: Vec<_> = evs
            .iter()
            .filter(|e| e.tournament_id == "116323184504995859")
            .collect();
        assert_eq!(tc.len(), 3);
        assert!(tc.iter().all(|e| e.event_type == "TACTICIANS_CROWN"));
        assert!(tc.iter().any(|e| e.stage_id == "116323184505454613"));
        // Every broadcast comes through whatever its eventType, Trials and Pro
        // Circuit cups included: the fixture's 81 CompeteEventScheduleItems. Its
        // registration and snapshot items are other typenames and stay out.
        assert_eq!(evs.len(), 81);
        for ty in [
            "TACTICIANS_CROWN",
            "REGIONAL_FINALS",
            "PRO_CIRCUIT",
            "TACTICIANS_TRIALS",
        ] {
            assert!(evs.iter().any(|e| e.event_type == ty), "{ty}");
        }
    }

    #[test]
    fn parse_tournament_ids_lists_the_whole_season() {
        let html = include_str!("../fixtures/competetft_schedule.html");
        let ids = parse_tournament_ids(html);
        // The schedule page embeds the full 20-tournament season.
        assert_eq!(ids.len(), 20);
        // Tactician's Crown is in the list.
        assert!(ids.iter().any(|i| i == "116323184504995859"));
        // Ids are unique (dedup held).
        let mut uniq = ids.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), ids.len());
    }

    #[test]
    fn parse_date_range_handles_same_month_cross_month_and_single() {
        // Same month, thin-space + en-dash (as the live overview renders it).
        assert_eq!(
            parse_date_range("Jul 10\u{2009}\u{2013}\u{2009}12"),
            Some(DateRange {
                start: (7, 10),
                end: (7, 12)
            })
        );
        // Cross-month.
        assert_eq!(
            parse_date_range("May 23 - Jun 7"),
            Some(DateRange {
                start: (5, 23),
                end: (6, 7)
            })
        );
        // Cross-month with thin-space + en-dash (the real-world rendered shape).
        assert_eq!(
            parse_date_range("May 23\u{2009}\u{2013}\u{2009}Jun 7"),
            Some(DateRange {
                start: (5, 23),
                end: (6, 7)
            })
        );
        // Single day (no dash).
        assert_eq!(
            parse_date_range("Jul 10"),
            Some(DateRange {
                start: (7, 10),
                end: (7, 10)
            })
        );
        // Garbage → None.
        assert_eq!(parse_date_range("no dates here"), None);
    }

    #[test]
    fn parse_tournament_reads_date_range_and_status() {
        let html = include_str!("../fixtures/competetft_tournament.html");
        let t = parse_tournament("116323184504995859", html);
        assert_eq!(
            t.date_range,
            Some(DateRange {
                start: (7, 10),
                end: (7, 12)
            })
        );
        assert!(
            !t.status.is_empty(),
            "status should be scraped (fixture: IN PROGRESS)"
        );
    }

    #[test]
    fn parse_tournament_ids_dedupes_repeats_and_keeps_order() {
        // A synthetic RSC payload with tournament 111 listed twice, then 222.
        // Mirrors the `self.__next_f.push([n,"<escaped json>"])` wrapping that
        // `rsc_blob` decodes. Would fail if the dedup guard were removed
        // (naive push → ["111", "111", "222"]).
        let html = r#"<script>self.__next_f.push([1,"[{\"__typename\":\"Tournament\",\"id\":\"111\",\"name\":\"A\",\"league\":{}},{\"__typename\":\"Tournament\",\"id\":\"111\",\"name\":\"A again\",\"league\":{}},{\"__typename\":\"Tournament\",\"id\":\"222\",\"name\":\"B\",\"league\":{}}]"])</script>"#;
        let ids = parse_tournament_ids(html);
        assert_eq!(ids, vec!["111".to_string(), "222".to_string()]);
    }
}
