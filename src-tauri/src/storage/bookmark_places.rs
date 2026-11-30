//! The bookmark-places list as an import source (#204, LIB-03b). One `links.jsonl` text, one
//! JSON object per line (`id`, `url`, `title`, `category`, `tags`, `note`, `source`, `added`,
//! `status`), read by the same code whether it came from a local file the owner picked or from
//! the `gh` reader in `system` (the text is handed in). Read-only: nothing is written to the repo.
//!
//! The mapping, by the owner's decisions (#204, #29):
//! - `url` is the link (checked like any import entry, so its #28 compare key is the duplicate
//!   key) and `title` its title.
//! - `added` is `created_at`, in UTC. A date that cannot be read, or that lies in the future, is
//!   not a real date: the import time is used.
//! - `note` is the reason, marked as a guess. A note that says "content unknown" is dropped (no
//!   reason). A note longer than the reason limit is cut at the limit.
//! - `category` `A/B` is the nested label A › B; a label of the same name is reused (ignoring
//!   case). The bookmark carries the last label of the path. It counts toward the limit of
//!   `MAX_TAGS` labels on one bookmark.
//! - `tags` are labels, as they are, in order, up to what is left of the limit; the rest are
//!   dropped and counted (`tags_dropped`), as is a tag or category that is not a valid label name
//!   or that Mnemo has no room to make.
//! - `id`, `source` and `status` are not imported.
//!
//! An entry that is not valid JSON, has no `url`, or whose link is not an http or https web
//! address is skipped and counted with the entries that are not links (`not_links`). Importing
//! the same text twice adds nothing the second time (the compare key finds each saved link).

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{params, OptionalExtension, Transaction};
use serde_json::Value;

use super::bookmarks::{top_label, MAX_REASON_CHARS, MAX_TAGS};
use super::error::StorageError;
use super::imports::{checked, Entry, ImportFile, ImportLimits};
use super::items::invalid;
use super::labels::{clean_name, MAX_LABELS};
use super::record::{format_utc, now_iso, RecordBase};

/// What a record gives besides its link and title: the parts that are stored with the bookmark.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlaceDetails {
    /// The real date the link was added, normalized to UTC, or `None` (the import time is used).
    pub created_at: Option<String>,
    /// The note as the reason (a guess), or `None`.
    pub reason: Option<String>,
    /// The category as a path of label names, outermost first. Empty for none.
    pub category: Vec<String>,
    /// The tags that fit the limit, in order, without a repeat.
    pub tags: Vec<String>,
    /// Labels left out: tags past the limit, and a tag or category that is not a valid name.
    pub dropped: u32,
}

/// True when `path` or the start of `text` says the file is a bookmark-places list rather than a
/// browser export or one link per line: a `.jsonl` or `.ndjson` name, or a first line that is a
/// JSON object.
pub(super) fn is_places(path: &Path, text: &str) -> bool {
    let named = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl") || e.eq_ignore_ascii_case("ndjson"));
    named || text.trim_start().starts_with('{')
}

/// True for a character that is kept out of labels, notes and titles: control characters and the
/// invisible and direction-changing ones (zero-width space, bidi marks and overrides, the byte
/// order mark), which make look-alike names and misleading text. The zero-width joiner and
/// non-joiner (U+200C, U+200D) are allowed: emoji sequences and some scripts need them.
pub(super) fn is_hidden_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}' | '\u{200E}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}' | '\u{FEFF}'
        )
}

/// A text of the list on one line: line breaks and tabs become spaces, other hidden characters
/// are left out, and the ends are trimmed. `None` when nothing is left.
pub(super) fn plain_text(text: &str) -> Option<String> {
    let text: String = text
        .chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if is_hidden_char(c) => None,
            c => Some(c),
        })
        .collect();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

/// The note as a reason: on one line; none when blank or when it says "content unknown" anywhere
/// (ignoring case); cut at the reason limit.
fn reason_of(note: Option<&str>) -> Option<String> {
    let note = plain_text(note?)?;
    if note.to_lowercase().contains("content unknown") {
        return None;
    }
    Some(note.chars().take(MAX_REASON_CHARS).collect())
}

/// Unix seconds of a civil date (days from civil, the inverse of `format_utc`).
fn unix_of(year: i64, month: i64, day: i64, secs: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe - 719_468) * 86_400 + secs
}

/// `added` as UTC `YYYY-MM-DDTHH:MM:SSZ`, or `None` when it is not a date Mnemo can read or is not
/// before `now`. Takes `YYYY-MM-DD`, or `YYYY-MM-DDTHH:MM[:SS[.fraction]]` with `Z` or a
/// `±HH:MM` offset (no zone means UTC).
fn added_utc(added: Option<&str>, now: &str) -> Option<String> {
    let s = added?.trim();
    let num = |t: &str, lo: i64, hi: i64| -> Option<i64> {
        if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        t.parse::<i64>().ok().filter(|n| (lo..=hi).contains(n))
    };
    let (date, rest) = match s.split_once(['T', ' ']) {
        Some((d, r)) => (d, Some(r)),
        None => (s, None),
    };
    let mut d = date.split('-');
    let (y, m, day) = (
        num(d.next()?, 1970, 9999)?,
        num(d.next()?, 1, 12)?,
        num(d.next()?, 1, 31)?,
    );
    if d.next().is_some() {
        return None;
    }
    let mut secs = 0;
    let mut offset = 0;
    if let Some(rest) = rest {
        let (clock, zone) = match rest.find(['Z', 'z', '+', '-']) {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let clock = clock.split('.').next().unwrap_or("");
        let mut c = clock.split(':');
        let h = num(c.next()?, 0, 23)?;
        let mi = num(c.next()?, 0, 59)?;
        let se = match c.next() {
            Some(t) => num(t, 0, 59)?,
            None => 0,
        };
        if c.next().is_some() {
            return None;
        }
        secs = h * 3_600 + mi * 60 + se;
        if let Some(sign) = zone.chars().next().filter(|c| matches!(c, '+' | '-')) {
            let (oh, om) = zone[1..].split_once(':')?;
            let off = num(oh, 0, 23)? * 3_600 + num(om, 0, 59)? * 60;
            offset = if sign == '+' { off } else { -off };
        } else if !matches!(zone, "" | "Z" | "z") {
            return None;
        }
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let month_days = match m {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day > month_days {
        return None;
    }
    let at = u64::try_from(unix_of(y, m, day, secs) - offset).ok()?;
    let text = format_utc(at);
    (text.as_str() < now).then_some(text)
}

/// The most levels of a category path (`A/B/C`). A longer one is dropped and counted.
const MAX_CATEGORY_DEPTH: usize = 3;

/// The category path `A/B`: each name trimmed, empty parts left out. `Err(())` when a part is not
/// a valid label name or the path is deeper than `MAX_CATEGORY_DEPTH`.
fn category_path(category: &str) -> Result<Vec<String>, ()> {
    let path: Vec<String> = category
        .split('/')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| clean_name(p).map_err(|_| ()))
        .collect::<Result<_, _>>()?;
    if path.len() > MAX_CATEGORY_DEPTH {
        return Err(());
    }
    Ok(path)
}

/// The details of one record, with the labels cut to the limit: the category takes one place,
/// the tags the rest. A field of the wrong type is left out and counted with the labels left out
/// (`tags`, `category`) or ignored (`added`, `note`): the link itself is still imported.
fn details_of(record: &serde_json::Map<String, Value>, now: &str) -> PlaceDetails {
    let text = |key: &str| record.get(key).and_then(Value::as_str);
    let mut d = PlaceDetails {
        created_at: added_utc(text("added"), now),
        reason: reason_of(text("note")),
        ..PlaceDetails::default()
    };
    match record.get("category") {
        None | Some(Value::Null) => {}
        Some(Value::String(raw)) if raw.trim().is_empty() => {}
        Some(Value::String(raw)) => match category_path(raw) {
            Ok(path) => d.category = path,
            Err(()) => d.dropped += 1,
        },
        Some(_) => d.dropped += 1,
    }
    let mut room = MAX_TAGS - usize::from(!d.category.is_empty());
    // The label the category ends in is one label: a tag of the same name is the same one.
    let mut seen: HashSet<String> = d
        .category
        .last()
        .map(|c| c.to_lowercase())
        .into_iter()
        .collect();
    let tags: &[Value] = match record.get("tags") {
        None | Some(Value::Null) => &[],
        Some(Value::Array(a)) => a,
        Some(_) => {
            d.dropped += 1;
            &[]
        }
    };
    for tag in tags {
        let Some(Ok(name)) = tag.as_str().map(clean_name) else {
            d.dropped += 1;
            continue;
        };
        // A repeat is no label lost. Past the limit a new tag is only counted.
        if !seen.insert(name.to_lowercase()) {
            continue;
        }
        if room == 0 {
            d.dropped += 1;
        } else {
            room -= 1;
            d.tags.push(name);
        }
    }
    d
}

/// The entries of the text, one per non-blank line, at most one past `max_entries`. A line that
/// is not a JSON object, or has no `url` that is a string, becomes an entry with an empty link,
/// which the check counts as not a link.
fn entries(text: &str, max_entries: usize, now: &str) -> Vec<Entry> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(max_entries + 1)
        .map(|line| match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(record)) => Entry {
                details: Some(details_of(&record, now)),
                text: record
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                title: record
                    .get("title")
                    .and_then(Value::as_str)
                    .and_then(plain_text),
            },
            _ => Entry {
                text: String::new(),
                title: None,
                details: None,
            },
        })
        .collect()
}

/// Reads and checks the text of a `links.jsonl`. `file_name` is the base name shown to the owner.
/// Writes nothing.
pub fn parse_places(
    file_name: String,
    text: &str,
    limits: ImportLimits,
) -> Result<ImportFile, StorageError> {
    // A byte order mark is not part of the text.
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    if text.len() as u64 > limits.max_file_bytes {
        return Err(invalid(format!(
            "That list is larger than {} MB. Split it into smaller files.",
            limits.max_file_bytes / (1024 * 1024)
        )));
    }
    checked(
        file_name,
        entries(text, limits.max_entries, &now_iso()),
        limits.max_entries,
    )
}

// ---- Storing the labels of one bookmark ----

// The live child label named ?2 (ignoring case) under ?1.
const FIND_CHILD_SQL: &str = "SELECT id FROM label
     WHERE deleted_at IS NULL AND parent_id = ?1 AND name = ?2 COLLATE NOCASE
     ORDER BY created_at, id LIMIT 1";

// A live label named ?1 (ignoring case): a top label first, else the oldest one the owner moved
// under a parent (the same choice as a tag, `bookmarks::top_label`).
const FIND_TOP_SQL: &str = "SELECT id FROM label
     WHERE deleted_at IS NULL AND name = ?1 COLLATE NOCASE
     ORDER BY parent_id IS NOT NULL, created_at, id LIMIT 1";

const COUNT_LABELS_SQL: &str = "SELECT count(*) FROM label WHERE deleted_at IS NULL";

const INSERT_CHILD_SQL: &str =
    "INSERT INTO label (id, created_at, updated_at, name, parent_id) VALUES (?1, ?2, ?2, ?3, ?4)";

const LINK_LABEL_SQL: &str =
    "INSERT INTO bookmark_label (id, bookmark_id, label_id, created_at, updated_at)
     VALUES (?1, ?2, ?3, ?4, ?4)
     ON CONFLICT (bookmark_id, label_id) DO UPDATE SET
         updated_at = CASE WHEN deleted_at IS NULL THEN updated_at ELSE excluded.updated_at END,
         deleted_at = NULL";

/// The live label `name` under `parent`, reused when it exists, else made. `None` when a new label
/// would pass the label limit.
fn child_label(
    tx: &Transaction<'_>,
    now: &str,
    parent: &str,
    name: &str,
) -> Result<Option<String>, StorageError> {
    if let Some(id) = tx
        .query_row(FIND_CHILD_SQL, params![parent, name], |r| r.get(0))
        .optional()?
    {
        return Ok(Some(id));
    }
    let count: u32 = tx.query_row(COUNT_LABELS_SQL, [], |r| r.get(0))?;
    if count >= MAX_LABELS {
        return Ok(None);
    }
    let id = RecordBase::new_at(now).id;
    tx.execute(INSERT_CHILD_SQL, params![id, now, name, parent])?;
    Ok(Some(id))
}

/// The label the category path ends in: each name reused when a label of that name exists there
/// (the first one at the top), else made. `None` when a label could not be made.
fn category_label(
    tx: &Transaction<'_>,
    now: &str,
    path: &[String],
) -> Result<Option<String>, StorageError> {
    // The path is made in full or not at all: first count the labels it would have to make, so a
    // path that does not fit leaves no label behind that no bookmark carries.
    let mut at: Option<String> = None;
    let mut found = 0;
    for name in path {
        let next = match &at {
            None => tx
                .query_row(FIND_TOP_SQL, [name], |r| r.get::<_, String>(0))
                .optional()?,
            Some(parent) => tx
                .query_row(FIND_CHILD_SQL, params![parent, name], |r| r.get(0))
                .optional()?,
        };
        let Some(id) = next else { break };
        at = Some(id);
        found += 1;
    }
    let to_make = path.len() - found;
    if to_make > 0 {
        let count: u32 = tx.query_row(COUNT_LABELS_SQL, [], |r| r.get(0))?;
        if count as usize + to_make > MAX_LABELS as usize {
            return Ok(None);
        }
    }
    for name in &path[found..] {
        at = match &at {
            None => top_label(tx, now, name)?,
            Some(parent) => child_label(tx, now, parent, name)?,
        };
    }
    Ok(at)
}

/// Gives the bookmark `bookmark_id` its category label and its tags, in the caller's open
/// transaction. Returns how many labels could not be made (counted as dropped).
pub(super) fn attach_labels(
    tx: &Transaction<'_>,
    now: &str,
    bookmark_id: &str,
    d: &PlaceDetails,
) -> Result<u32, StorageError> {
    let mut missed = 0;
    let link = |label_id: &str| -> Result<(), StorageError> {
        let link_id = RecordBase::new_at(now).id;
        tx.execute(LINK_LABEL_SQL, params![link_id, bookmark_id, label_id, now])?;
        Ok(())
    };
    if !d.category.is_empty() {
        match category_label(tx, now, &d.category)? {
            Some(id) => link(&id)?,
            None => missed += 1,
        }
    }
    for tag in &d.tags {
        match top_label(tx, now, tag)? {
            Some(id) => link(&id)?,
            None => missed += 1,
        }
    }
    Ok(missed)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::storage::bookmarks::{BookmarkSummary, Held, SavedBookmark};
    use crate::storage::imports::read_import_file;
    use crate::storage::testing::{open_temp, TempDir};
    use crate::storage::{PageRequest, Storage};

    /// The app's values (ai::limits); storage itself holds none.
    const LIMITS: ImportLimits = ImportLimits {
        max_file_bytes: 20 * 1024 * 1024,
        max_entries: 20_000,
        max_title_chars: 600,
    };
    const NOW: &str = "2026-11-27T10:00:00Z";

    fn fixture_path() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/acceptance/fixtures/lib-03b-links.jsonl")
    }

    fn fixture_text() -> String {
        fs::read_to_string(fixture_path()).unwrap()
    }

    fn fixture_file() -> ImportFile {
        parse_places("links.jsonl".to_string(), &fixture_text(), LIMITS).unwrap()
    }

    fn all(s: &Storage) -> Vec<SavedBookmark> {
        s.list_bookmark_cards(&PageRequest {
            after: None,
            limit: 100,
        })
        .unwrap()
        .items
    }

    fn by_url(s: &Storage, part: &str) -> SavedBookmark {
        all(s)
            .into_iter()
            .find(|b| b.url.contains(part))
            .unwrap_or_else(|| panic!("no bookmark with {part}"))
    }

    fn imported() -> (Storage, TempDir) {
        let (mut s, dir) = open_temp();
        s.start_import(&fixture_file(), false).unwrap();
        (s, dir)
    }

    /// One record line with the given extra JSON members.
    fn line(url: &str, extra: &str) -> String {
        format!(r#"{{"id":"x","url":"{url}","source":"made-up","status":"unread"{extra}}}"#)
    }

    fn parse(lines: &[String]) -> ImportFile {
        parse_places("links.jsonl".to_string(), &lines.join("\n"), LIMITS).unwrap()
    }

    fn only(file: &ImportFile) -> &PlaceDetails {
        file.links[0].details.as_ref().unwrap()
    }

    #[test]
    fn bookmark_places_fixture_import_stores_five_links_and_counts_the_four_skipped_lines() {
        let (mut s, _dir) = open_temp();
        let file = fixture_file();
        assert_eq!(
            (file.found, file.not_links, file.repeats_in_file),
            (9, 4, 0)
        );
        let view = s.start_import(&file, false).unwrap();
        assert_eq!(
            (view.found, view.added, view.not_links, view.already_saved),
            (9, 5, 4, 0)
        );
        assert_eq!(all(&s).len(), 5);
    }

    #[test]
    fn bookmark_places_fixture_import_maps_url_and_title_to_the_bookmark() {
        let (s, _dir) = imported();
        let b = by_url(&s, "agent-skills");
        assert_eq!(b.url, "https://example.org/guides/agent-skills");
        assert_eq!(b.title.as_deref(), Some("A short guide to agent skills"));
        assert_eq!(b.site.as_deref(), Some("example.org"));
        let plain = by_url(&s, "plain-page");
        assert_eq!(plain.url, "http://example.test/plain-page");
        assert_eq!(plain.title.as_deref(), Some("A plain page"));
    }

    #[test]
    fn bookmark_places_fixture_import_keeps_the_added_date_as_created_at() {
        let (s, _dir) = imported();
        assert_eq!(
            by_url(&s, "agent-skills").base.created_at,
            "2025-03-14T09:30:00Z"
        );
        assert_eq!(by_url(&s, "evals").base.created_at, "2025-06-11T12:45:00Z");
        // The list is ordered by the real dates, newest first.
        let dates: Vec<String> = all(&s).into_iter().map(|b| b.base.created_at).collect();
        let mut sorted = dates.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(dates, sorted);
        // The import time is when the row was last changed.
        assert!(by_url(&s, "agent-skills").base.updated_at.as_str() > "2026-01-01");
    }

    #[test]
    fn bookmark_places_added_date_is_read_in_utc_and_a_date_that_is_not_real_gives_the_import_time()
    {
        let at = |s: &str| added_utc(Some(s), NOW);
        assert_eq!(
            at("2025-03-14T09:30:00Z").as_deref(),
            Some("2025-03-14T09:30:00Z")
        );
        assert_eq!(at("2025-03-14").as_deref(), Some("2025-03-14T00:00:00Z"));
        assert_eq!(
            at("2025-03-14T09:30:00.250Z").as_deref(),
            Some("2025-03-14T09:30:00Z")
        );
        assert_eq!(
            at("2025-03-14T09:30:00+02:00").as_deref(),
            Some("2025-03-14T07:30:00Z")
        );
        assert_eq!(
            at("2025-03-14T01:30:00-05:00").as_deref(),
            Some("2025-03-14T06:30:00Z")
        );
        assert_eq!(at("2024-02-29").as_deref(), Some("2024-02-29T00:00:00Z"));
        for bad in [
            "",
            "yesterday",
            "2025-02-30",
            "2023-02-29",
            "2025-13-01",
            "2025-03-14T25:00:00Z",
            "2025-03-14T09:30:00+0200",
            "1969-12-31",
            "2025-03-14T09:30:00X",
            // Later than the import: not a real date.
            "2026-11-27T10:00:00Z",
            "2027-01-01",
        ] {
            assert_eq!(at(bad), None, "{bad:?}");
        }
        assert_eq!(added_utc(None, NOW), None);
        // Stored with no date, the bookmark has the import time.
        let (mut s, _dir) = open_temp();
        let file = parse(&[line("https://example.org/a", r#","added":"soon""#)]);
        s.start_import_at(NOW, &file, false).unwrap();
        assert_eq!(by_url(&s, "example.org/a").base.created_at, NOW);
    }

    #[test]
    fn bookmark_places_note_becomes_the_reason_marked_as_a_guess() {
        let (s, _dir) = imported();
        let b = by_url(&s, "agent-skills");
        assert_eq!(
            b.reason.as_deref(),
            Some("Clear walk-through of how skills load")
        );
        assert!(b.reason_is_guess);
        assert_eq!(
            by_url(&s, "error-handling").reason.as_deref(),
            Some("Covers thiserror and anyhow")
        );
        // A long note is cut at the reason limit, not refused.
        let long = "n".repeat(MAX_REASON_CHARS + 50);
        let file = parse(&[line(
            "https://example.org/l",
            &format!(r#","note":"{long}""#),
        )]);
        assert_eq!(
            only(&file).reason.as_deref().map(str::len),
            Some(MAX_REASON_CHARS)
        );
    }

    #[test]
    fn bookmark_places_note_that_says_content_unknown_is_dropped_and_leaves_no_reason() {
        let (s, _dir) = imported();
        let b = by_url(&s, "terminal-tricks");
        assert_eq!(b.reason, None);
        assert!(!b.reason_is_guess);
        // Empty and missing notes leave no reason either.
        assert_eq!(by_url(&s, "/agents/evals").reason, None);
        assert_eq!(by_url(&s, "plain-page").reason, None);
        for note in [
            "Content unknown",
            "content unknown.",
            "  CONTENT UNKNOWN - private repo ",
            "Private link, content unknown",
            "Saved from a thread (Content Unknown)",
        ] {
            assert_eq!(reason_of(Some(note)), None, "{note:?}");
        }
        assert_eq!(
            reason_of(Some("Unknown content, but a good title")).as_deref(),
            Some("Unknown content, but a good title")
        );
    }

    fn label_path(s: &Storage, tag_id: &str) -> String {
        let labels = s.list_labels().unwrap();
        let mut names = Vec::new();
        let mut at = Some(tag_id.to_string());
        while let Some(id) = at {
            let l = labels.iter().find(|l| l.base.id == id).unwrap();
            names.push(l.name.clone());
            at = l.parent_id.clone();
        }
        names.reverse();
        names.join(" > ")
    }

    #[test]
    fn bookmark_places_category_a_slash_b_is_stored_as_a_child_label_under_the_parent() {
        let (s, _dir) = imported();
        let b = by_url(&s, "agent-skills");
        let paths: Vec<String> = b.labels.iter().map(|t| label_path(&s, &t.id)).collect();
        assert!(paths.contains(&"AI > Skills".to_string()), "{paths:?}");
        // The bookmark carries the child label; the parent is the top label AI.
        assert!(b.tags.contains(&"Skills".to_string()));
        assert!(!b.tags.contains(&"AI".to_string()));
        let top: Vec<_> = s
            .list_labels()
            .unwrap()
            .into_iter()
            .filter(|l| l.parent_id.is_none())
            .map(|l| l.name)
            .collect();
        assert!(top.contains(&"AI".to_string()) && !top.contains(&"Skills".to_string()));
        // A category with no slash is a top label.
        let tools = by_url(&s, "terminal-tricks");
        assert!(tools.tags.contains(&"Tools".to_string()));
        assert_eq!(
            label_path(
                &s,
                &tools.labels.iter().find(|t| t.name == "Tools").unwrap().id
            ),
            "Tools"
        );
    }

    #[test]
    fn bookmark_places_category_reuses_an_existing_label_of_the_same_name() {
        let (s, _dir) = imported();
        // bp-001 AI/Skills and bp-004 AI/Agents share the one label AI.
        let labels = s.list_labels().unwrap();
        assert_eq!(labels.iter().filter(|l| l.name == "AI").count(), 1);
        let ai = labels.iter().find(|l| l.name == "AI").unwrap();
        let skills = labels.iter().find(|l| l.name == "Skills").unwrap();
        let agents = labels.iter().find(|l| l.name == "Agents").unwrap();
        assert_eq!(skills.parent_id.as_deref(), Some(ai.base.id.as_str()));
        assert_eq!(agents.parent_id.as_deref(), Some(ai.base.id.as_str()));
        // A label the owner already made is reused, ignoring case, also at the top.
        let (mut s, _dir) = open_temp();
        let mine = s.create_label(None, "ai").unwrap();
        let child = s.create_label(Some(&mine.base.id), "skills").unwrap();
        s.start_import(&fixture_file(), false).unwrap();
        let labels = s.list_labels().unwrap();
        assert_eq!(
            labels
                .iter()
                .filter(|l| l.name.eq_ignore_ascii_case("ai"))
                .count(),
            1
        );
        assert_eq!(
            labels
                .iter()
                .filter(|l| l.name.eq_ignore_ascii_case("skills"))
                .count(),
            1
        );
        let b = by_url(&s, "agent-skills");
        assert!(b.labels.iter().any(|t| t.id == child.base.id));
        // A tag of the same name as a label that exists is that label, not a second one.
        assert_eq!(labels.iter().filter(|l| l.name == "shell").count(), 1);
    }

    #[test]
    fn bookmark_places_tags_become_labels_as_they_are() {
        let (s, _dir) = imported();
        let b = by_url(&s, "agent-skills");
        // The two tags and the category label, in name order.
        assert_eq!(b.tags, vec!["agents", "prompting", "Skills"]);
        let labels = s.list_labels().unwrap();
        for name in ["agents", "prompting", "shell", "evals"] {
            let l = labels.iter().find(|l| l.name == name).unwrap();
            assert_eq!(l.parent_id, None, "a tag is a top label");
        }
        // No tags and no category: no label at all.
        assert!(by_url(&s, "plain-page").tags.is_empty());
    }

    #[test]
    fn bookmark_places_category_counts_toward_the_limit_of_six_labels_on_a_link() {
        let (s, _dir) = imported();
        // bp-003: Dev/Rust and 7 tags. The category takes one place, the first five tags the rest.
        let b = by_url(&s, "error-handling");
        assert_eq!(b.tags.len(), MAX_TAGS);
        assert!(b.tags.contains(&"Rust".to_string()));
        for kept in ["errors", "result", "traits", "testing", "clippy"] {
            assert!(b.tags.contains(&kept.to_string()), "{kept}");
        }
        // Without a category, six tags fit.
        let tags = r#","tags":["a","b","c","d","e","f","g"]"#;
        let file = parse(&[line("https://example.org/t", tags)]);
        assert_eq!(only(&file).tags.len(), 6);
        assert_eq!(only(&file).dropped, 1);
    }

    #[test]
    fn bookmark_places_tags_past_the_limit_are_dropped_and_counted() {
        let (mut s, _dir) = open_temp();
        let file = fixture_file();
        let preview = s.preview_import(&file).unwrap();
        assert_eq!(preview.tags_dropped, 2, "cargo and async of bp-003");
        let view = s.start_import(&file, false).unwrap();
        assert_eq!(view.tags_dropped, 2);
        let labels: Vec<String> = s
            .list_labels()
            .unwrap()
            .into_iter()
            .map(|l| l.name)
            .collect();
        assert!(!labels.contains(&"cargo".to_string()) && !labels.contains(&"async".to_string()));
        // Stored with the import: it survives a reopen.
        assert_eq!(s.latest_import().unwrap().unwrap().tags_dropped, 2);
        // A tag that is not a valid label name is dropped and counted too; a repeat is not extra.
        let file = parse(&[line(
            "https://example.org/v",
            r#","category":"A/B","tags":["ok","OK","b","", "x\ny"]"#,
        )]);
        let d = only(&file);
        assert_eq!(
            d.tags,
            vec!["ok".to_string()],
            "OK repeats ok, b is the category label"
        );
        assert_eq!(d.dropped, 2, "the empty tag and the two-line tag");
    }

    #[test]
    fn bookmark_places_status_id_and_source_are_not_imported() {
        let (s, _dir) = imported();
        let text = format!("{:?}", all(&s));
        for not_kept in ["bp-001", "made-up", "unread", "archived"] {
            assert!(!text.contains(not_kept), "{not_kept} was stored");
        }
        // None of the three is a tag or a label.
        let labels: Vec<String> = s
            .list_labels()
            .unwrap()
            .into_iter()
            .map(|l| l.name)
            .collect();
        assert!(labels
            .iter()
            .all(|l| !["unread", "read", "archived", "made-up"].contains(&l.as_str())));
    }

    #[test]
    fn bookmark_places_a_bad_json_line_is_skipped_and_counted() {
        let file = parse(&[
            line("https://example.org/ok", ""),
            r#"{"id":"b","url":"https://example.org/broken", "title": "x""#.to_string(),
            "not json at all".to_string(),
            r#"["an","array"]"#.to_string(),
            r#"{"url":5}"#.to_string(),
        ]);
        assert_eq!((file.found, file.not_links, file.links.len()), (5, 4, 1));
    }

    #[test]
    fn bookmark_places_a_record_with_no_url_is_skipped_and_counted() {
        let file = parse(&[
            r#"{"id":"a","title":"No url"}"#.to_string(),
            r#"{"id":"b","url":null}"#.to_string(),
            r#"{"id":"c","url":"   "}"#.to_string(),
            line("https://example.org/ok", ""),
        ]);
        assert_eq!((file.found, file.not_links, file.links.len()), (4, 3, 1));
    }

    #[test]
    fn bookmark_places_a_non_http_url_is_skipped_and_counted() {
        let urls = [
            "ftp://example.org/f.zip",
            "mailto:someone@example.org",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://user:pass@example.org/",
        ];
        let mut lines: Vec<String> = urls.iter().map(|u| line(u, "")).collect();
        lines.push(line("http://example.test/ok", ""));
        let file = parse(&lines);
        assert_eq!((file.not_links, file.links.len()), (5, 1));
    }

    #[test]
    fn bookmark_places_a_repeated_url_inside_the_list_is_counted_once_as_a_repeat() {
        let file = parse(&[
            line("https://example.org/a", r#","title":"First""#),
            line("https://www.example.org/a#top", r#","title":"Second""#),
        ]);
        assert_eq!(
            (file.found, file.repeats_in_file, file.links.len()),
            (2, 1, 1)
        );
        assert_eq!(file.links[0].title.as_deref(), Some("First"));
    }

    #[test]
    fn bookmark_places_the_same_jsonl_import_twice_adds_nothing_the_second_time() {
        let (mut s, _dir) = open_temp();
        let first = s.start_import(&fixture_file(), false).unwrap();
        assert_eq!(first.added, 5);
        // The first import is finished (no summaries), so another may start.
        let before = (all(&s).len(), s.list_labels().unwrap().len());
        let preview = s.preview_import(&fixture_file()).unwrap();
        assert_eq!(
            (preview.to_add, preview.already_saved, preview.tags_dropped),
            (0, 5, 0)
        );
        let second = s.start_import(&fixture_file(), false).unwrap();
        assert_eq!(
            (second.added, second.already_saved, second.tags_dropped),
            (0, 5, 0)
        );
        assert_eq!((all(&s).len(), s.list_labels().unwrap().len()), before);
    }

    #[test]
    fn bookmark_places_local_file_is_read_by_the_same_parser_as_the_gh_text() {
        let dir = TempDir::new();
        let (from_text, from_file) = {
            let text = parse_places("links.jsonl".into(), &fixture_text(), LIMITS).unwrap();
            let file = read_import_file(&fixture_path(), LIMITS).unwrap();
            (text, file)
        };
        // The same links and counts; only the name shown differs.
        assert_eq!(from_file.file_name, "lib-03b-links.jsonl");
        assert_eq!(
            ImportFile {
                file_name: "links.jsonl".to_string(),
                ..from_file.clone()
            },
            from_text
        );
        // A byte order mark and another name do not matter; a first line that is a JSON object is
        // enough when the name says nothing.
        let named = dir.path().join("my-list.txt");
        fs::write(&named, format!("\u{FEFF}{}", fixture_text())).unwrap();
        let by_shape = read_import_file(&named, LIMITS).unwrap();
        assert_eq!(by_shape.found, 9);
        assert_eq!(by_shape.file_name, "my-list.txt");
        assert_eq!(from_file.links.len(), 5);
        // A browser export and a text file of links are still read as before.
        let txt = dir.path().join("l.txt");
        fs::write(&txt, "https://example.org/x\n").unwrap();
        assert_eq!(
            read_import_file(&txt, LIMITS).unwrap().links[0].details,
            None
        );
        // A file that is too large is refused with a plain message and no path.
        let small = ImportLimits {
            max_file_bytes: 100,
            ..LIMITS
        };
        let e = parse_places("links.jsonl".into(), &fixture_text(), small).unwrap_err();
        assert!(e.to_string().contains("larger than"), "{e}");
    }

    #[test]
    fn bookmark_places_labels_past_the_label_limit_are_dropped_and_counted_not_refused() {
        let (mut s, _dir) = open_temp();
        for i in 0..MAX_LABELS {
            s.create_label(None, &format!("filler-{i}")).unwrap();
        }
        let file = parse(&[line(
            "https://example.org/full",
            r#","category":"New/Thing","tags":["filler-3","brand-new"]"#,
        )]);
        let view = s.start_import(&file, false).unwrap();
        assert_eq!(view.added, 1);
        // The category and the new tag could not be made; the tag that exists is kept.
        assert_eq!(view.tags_dropped, 2);
        assert_eq!(by_url(&s, "example.org/full").tags, vec!["filler-3"]);
    }

    #[test]
    fn bookmark_places_preview_counts_labels_that_pass_the_label_limit_as_the_import_does() {
        let (mut s, _dir) = open_temp();
        for i in 0..MAX_LABELS {
            s.create_label(None, &format!("filler-{i}")).unwrap();
        }
        let file = parse(&[
            line(
                "https://example.org/full",
                r#","category":"New/Thing","tags":["filler-3","brand-new"]"#,
            ),
            // The same new tag again does not make room: it is dropped here too.
            line("https://example.org/full2", r#","tags":["brand-new"]"#),
        ]);
        let before = (all(&s).len(), s.list_labels().unwrap().len());
        let preview = s.preview_import(&file).unwrap();
        assert_eq!(preview.tags_dropped, 3);
        // The preview stores nothing.
        assert_eq!((all(&s).len(), s.list_labels().unwrap().len()), before);
        // The figure at the end of the import is the one the Check step showed.
        let view = s.start_import(&file, false).unwrap();
        assert_eq!(view.tags_dropped, preview.tags_dropped);
    }

    fn summary(tags: &[&str]) -> BookmarkSummary {
        BookmarkSummary {
            summary: "The page explains one thing.".into(),
            reason: "It may help later.".into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
        }
    }

    /// The imported bookmark `part` after an AI summary that kept what the import gave.
    fn summarized_keeping(s: &mut Storage, part: &str, tags: &[&str]) -> SavedBookmark {
        let id = by_url(s, part).base.id;
        let (_, claim) = s.claim_bookmark_for_summary(&id).unwrap();
        match s
            .set_imported_bookmark_summary(&id, &claim, &summary(tags), None)
            .unwrap()
        {
            Held::Written(b) => b,
            Held::Lost(_) => panic!("lost the claim"),
        }
    }

    #[test]
    fn bookmark_places_summary_keeps_the_imported_tags_and_the_category_label() {
        let (mut s, _dir) = imported();
        let b = summarized_keeping(&mut s, "agent-skills", &["llm"]);
        assert_eq!(b.summary.as_deref(), Some("The page explains one thing."));
        // Imported: agents, prompting and the category label Skills. The AI added llm.
        assert_eq!(b.tags, vec!["agents", "llm", "prompting", "Skills"]);
    }

    #[test]
    fn bookmark_places_summary_keeps_the_note_reason_and_its_guess_mark() {
        let (mut s, _dir) = imported();
        let b = summarized_keeping(&mut s, "agent-skills", &["llm"]);
        assert_eq!(
            b.reason.as_deref(),
            Some("Clear walk-through of how skills load")
        );
        assert!(b.reason_is_guess);
        // A link whose note gave no reason takes the AI's reason, marked as a guess.
        let b = summarized_keeping(&mut s, "terminal-tricks", &["llm"]);
        assert_eq!(b.reason.as_deref(), Some("It may help later."));
        assert!(b.reason_is_guess);
    }

    #[test]
    fn bookmark_places_summary_adds_ai_tags_only_up_to_the_limit_of_six_with_the_imported_ones() {
        let (mut s, _dir) = imported();
        // bp-003 has six labels already: the AI adds none.
        let full = summarized_keeping(&mut s, "error-handling", &["llm", "fresh"]);
        assert_eq!(full.tags.len(), MAX_TAGS);
        assert!(!full.tags.contains(&"llm".to_string()));
        assert!(full.tags.contains(&"Rust".to_string()));
        // bp-001 has three: the AI adds three of its five.
        let b = summarized_keeping(&mut s, "agent-skills", &["agents", "a", "b", "c", "d"]);
        assert_eq!(b.tags.len(), 6, "{:?}", b.tags);
        assert!(
            b.tags.contains(&"Skills".to_string()) && b.tags.contains(&"prompting".to_string())
        );
        // The AI naming a tag the link has already (agents) takes no new place.
        assert!(b.tags.contains(&"a".to_string()) && b.tags.contains(&"b".to_string()));
        assert!(!b.tags.contains(&"d".to_string()));
    }

    #[test]
    fn bookmark_places_a_summary_that_does_not_keep_replaces_the_tags_as_before() {
        let (mut s, _dir) = imported();
        let id = by_url(&s, "agent-skills").base.id;
        let (_, claim) = s.claim_bookmark_for_summary(&id).unwrap();
        s.set_bookmark_summary_filed(&id, &claim, &summary(&["llm"]), None)
            .unwrap();
        assert_eq!(s.get_saved_bookmark(&id).unwrap().tags, vec!["llm"]);
    }

    #[test]
    fn bookmark_places_category_deeper_than_three_levels_is_dropped_and_counted() {
        let file = parse(&[
            line("https://example.org/d3", r#","category":"A/B/C""#),
            line("https://example.org/d4", r#","category":"A/B/C/D""#),
        ]);
        assert_eq!(file.links[0].details.as_ref().unwrap().category.len(), 3);
        let deep = file.links[1].details.as_ref().unwrap();
        assert!(deep.category.is_empty());
        assert_eq!(deep.dropped, 1);
    }

    #[test]
    fn bookmark_places_category_path_that_does_not_fit_the_label_limit_leaves_no_label_behind() {
        let (mut s, _dir) = open_temp();
        for i in 0..MAX_LABELS - 1 {
            s.create_label(None, &format!("filler-{i}")).unwrap();
        }
        // One place is left; the path needs two new labels: none is made.
        let file = parse(&[line("https://example.org/p", r#","category":"New/Thing""#)]);
        let view = s.start_import(&file, false).unwrap();
        assert_eq!((view.added, view.tags_dropped), (1, 1));
        assert_eq!(s.list_labels().unwrap().len(), (MAX_LABELS - 1) as usize);
    }

    #[test]
    fn bookmark_places_a_repeated_tag_after_the_limit_is_not_counted_as_dropped() {
        let tags = |list: &str| {
            let file = parse(&[line(
                "https://example.org/r",
                &format!(r#","category":"Dev/Rust","tags":{list}"#),
            )]);
            only(&file).clone()
        };
        // Category + a..e fill the six places; a repeat (any case) loses no label.
        let d = tags(r#"["a","b","c","d","e","a","B"]"#);
        assert_eq!((d.tags.len(), d.dropped), (5, 0));
        // A new tag past the limit is counted once, however often it repeats.
        let d = tags(r#"["a","b","c","d","e","f","f","a"]"#);
        assert_eq!((d.tags.len(), d.dropped), (5, 1));
    }

    #[test]
    fn bookmark_places_a_wrongly_typed_optional_field_keeps_the_link_and_counts_the_labels_left_out(
    ) {
        let file = parse(&[
            line(
                "https://example.org/typed",
                r#","title":"Kept","tags":"ai,tools","category":5,"added":1710408600,"note":["x"]"#,
            ),
            line(
                "https://example.org/mixed",
                r#","tags":["ok",7,null,{"a":1}]"#,
            ),
            line(
                "https://example.org/nulls",
                r#","tags":null,"category":null,"note":null,"added":null,"title":null"#,
            ),
        ]);
        assert_eq!((file.found, file.not_links, file.links.len()), (3, 0, 3));
        let d = only(&file).clone();
        assert_eq!(file.links[0].title.as_deref(), Some("Kept"));
        // The tags text and the category number are two labels left out; the rest is ignored.
        assert_eq!((d.dropped, d.created_at, d.reason), (2, None, None));
        assert!(d.tags.is_empty() && d.category.is_empty());
        let mixed = file.links[1].details.as_ref().unwrap();
        assert_eq!(
            (mixed.tags.clone(), mixed.dropped),
            (vec!["ok".to_string()], 3)
        );
        let nulls = file.links[2].details.as_ref().unwrap();
        assert_eq!(nulls.dropped, 0);
        // A url that is not a string is still not a link.
        let bad = parse(&[r#"{"url":["https://example.org/"]}"#.to_string()]);
        assert_eq!((bad.not_links, bad.links.len()), (1, 0));
    }

    #[test]
    fn bookmark_places_control_and_invisible_characters_are_refused_in_labels_and_stripped_from_notes_and_titles(
    ) {
        let file = parse(&[line(
            "https://example.org/h",
            r#","title":"Pa\u202Eyp\u200Bal","note":"Line one\nline\ttwo\u0007 \u2066hidden\u2069","category":"A\u200B/B","tags":["ok","\u202Eevil","zero\u200Bwidth","bell\u0007"]"#,
        )]);
        let d = only(&file);
        assert_eq!(file.links[0].title.as_deref(), Some("Paypal"));
        assert_eq!(d.reason.as_deref(), Some("Line one line two hidden"));
        // The category and three of the four tags are refused and counted.
        assert!(d.category.is_empty());
        assert_eq!((d.tags.clone(), d.dropped), (vec!["ok".to_string()], 4));
        // Plain text with accents and other scripts is kept.
        let file = parse(&[line(
            "https://example.org/u",
            r#","title":"Việt Nam – café","tags":["tiếng Việt","日本語"]"#,
        )]);
        assert_eq!(only(&file).tags.len(), 2);
        assert_eq!(file.links[0].title.as_deref(), Some("Việt Nam – café"));
    }

    #[test]
    fn bookmark_places_summary_does_not_add_a_second_label_of_the_name_of_the_category_label() {
        let (mut s, _dir) = open_temp();
        // The owner has a top label "Skills"; the import makes the child AI > Skills.
        s.create_label(None, "Skills").unwrap();
        s.start_import(&fixture_file(), false).unwrap();
        let before = by_url(&s, "agent-skills");
        assert_eq!(
            before.labels.iter().filter(|t| t.name == "Skills").count(),
            1
        );
        let b = summarized_keeping(&mut s, "agent-skills", &["skills", "llm"]);
        // The AI's "skills" is the label the bookmark has; no second one is added, "llm" is.
        assert_eq!(b.tags, vec!["agents", "llm", "prompting", "Skills"]);
    }

    #[test]
    fn bookmark_places_a_zero_width_joiner_emoji_is_a_valid_label_and_kept_in_titles_and_notes() {
        let emoji = "👩\u{200D}💻 dev";
        let (mut s, _dir) = open_temp();
        // An owner label and a rename with the emoji work, as on the base.
        let l = s.create_label(None, emoji).unwrap();
        s.rename_label(&l.base.id, "👨\u{200D}🚀 ops").unwrap();
        // An imported tag, title and note keep it.
        let file = parse(&[line(
            "https://example.org/emoji",
            &format!(r#","title":"{emoji}","note":"{emoji}","tags":["{emoji}"]"#),
        )]);
        assert_eq!(file.links[0].title.as_deref(), Some(emoji));
        let d = only(&file);
        assert_eq!(
            (d.reason.as_deref(), d.tags.clone(), d.dropped),
            (Some(emoji), vec![emoji.to_string()], 0)
        );
        s.start_import(&file, false).unwrap();
        // An AI tag with it is kept in the summary, not refused as a whole.
        let b = summarized_keeping(&mut s, "example.org/emoji", &[emoji, "llm"]);
        assert!(b.tags.contains(&emoji.to_string()), "{:?}", b.tags);
        // The zero-width space and the direction marks are still refused.
        assert!(s.create_label(None, "a\u{200B}b").is_err());
        assert!(s.create_label(None, "a\u{200F}b").is_err());
    }
}
