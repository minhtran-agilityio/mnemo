//! Saved links with a summary and tags (#25, BM-01). This file owns the SQL of the
//! `bookmark.site` and `bookmark.summary_status` columns and of `bookmark_label`.
//!
//! A save stores the link at once, before any page read or AI work, so nothing is lost when
//! that work fails. A summary run holds a claim: a fresh token in `bookmark.claim`, set with
//! `reading` by the save (insert) or by "Summarize later"/"Paste the text" (one conditional
//! UPDATE), each with its read-back in one transaction. **Only the run that holds the current
//! claim may write, and every write names its token.** No row changed means the run lost the
//! claim: the owner edited the bookmark (any owner edit drops the claim), another run claimed it
//! since, or the owner deleted it. The run then stops and changes nothing (`Held::Lost`). The summary, the reason (always a guess) and the
//! tags are written together in one transaction, and only then is the status `done`. A tag is
//! a label found by name ignoring case (a top label first, else one the owner moved under a
//! parent), or a new top label (`label.parent_id` NULL).

use std::collections::HashSet;

use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};
use serde::{Deserialize, Serialize};

use super::error::StorageError;
use super::folders::{self, FolderPick};
use super::items::encoded_web_address;
use super::items::{invalid, optional_chars, required_text, web_address, MAX_TITLE_CHARS};
use super::labels::{clean_name, MAX_LABELS};
use super::link_key::compare_key;
use super::record::{now_iso, Cursor, Page, PageRequest, RecordBase};
use super::Storage;

/// Most tags on one bookmark.
pub const MAX_TAGS: usize = 6;
/// Longest summary, in characters.
pub const MAX_SUMMARY_CHARS: usize = 2000;
/// Longest reason, in characters.
pub const MAX_REASON_CHARS: usize = 500;

/// What the insert did, before a claim token is attached.
enum Inserted {
    New(SavedBookmark),
    Duplicate(SavedBookmark),
}

const BOOKMARK_NOT_FOUND: StorageError = StorageError::NotFound { kind: "bookmark" };

/// Where the summary of a bookmark stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryStatus {
    /// Stored, no summary yet: the save is starting, the site could not be reached for now, or
    /// the AI run gave no answer.
    Pending,
    /// Mnemo is reading the page or waiting on the AI run.
    Reading,
    /// The page could not be read: link only, no summary.
    Unreadable,
    /// AI was off or at the limit: link only, summary later.
    AiOff,
    /// The site could not be reached for now (any network failure, HTTP 408, 429 or 5xx): link
    /// only; the owner can ask for a new read or paste the text.
    NotReached,
    /// The summary, the tags and the reason are stored.
    Done,
}

impl SummaryStatus {
    fn as_str(self) -> &'static str {
        match self {
            SummaryStatus::Pending => "pending",
            SummaryStatus::Reading => "reading",
            SummaryStatus::Unreadable => "unreadable",
            SummaryStatus::AiOff => "ai_off",
            SummaryStatus::NotReached => "not_reached",
            SummaryStatus::Done => "done",
        }
    }

    fn parse(text: &str) -> Option<SummaryStatus> {
        [
            SummaryStatus::Pending,
            SummaryStatus::Reading,
            SummaryStatus::Unreadable,
            SummaryStatus::AiOff,
            SummaryStatus::NotReached,
            SummaryStatus::Done,
        ]
        .into_iter()
        .find(|s| s.as_str() == text)
    }
}

/// One tag of a bookmark: its label id and name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BookmarkTag {
    pub id: String,
    pub name: String,
}

/// A bookmark as the save-a-link screen shows it: the #14 fields plus the site, the summary
/// status and the tags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedBookmark {
    #[serde(flatten)]
    pub base: RecordBase,
    pub url: String,
    pub title: Option<String>,
    /// The host of the link, for example "example.org". Null when unknown.
    pub site: Option<String>,
    /// Null when there is no summary (honest failure).
    pub summary: Option<String>,
    pub reason: Option<String>,
    /// True when the app wrote the reason: it is shown as a guess.
    pub reason_is_guess: bool,
    pub summary_status: SummaryStatus,
    /// The tag names, in name order.
    pub tags: Vec<String>,
    /// The same tags with their label ids.
    pub labels: Vec<BookmarkTag>,
    /// The folder the bookmark is in (#26): its id and name. Unsorted when no other folder fits.
    pub folder_id: String,
    pub folder: String,
    /// Why the app chose the folder. Null when the app did not choose it.
    pub folder_reason: Option<String>,
    /// True when the app chose the folder: it is shown as a guess.
    pub folder_is_guess: bool,
}

/// What a finished summary run gives: the summary, the reason (a guess) and 1 to 6 tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookmarkSummary {
    pub summary: String,
    pub reason: String,
    pub tags: Vec<String>,
}

/// The token of one summary run. The claim and the save give it; every write of the run names it,
/// and only the run that holds the bookmark's current claim can write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimToken(String, SummaryStatus);

impl ClaimToken {
    fn new(from: SummaryStatus) -> Self {
        ClaimToken(uuid::Uuid::new_v4().to_string(), from)
    }

    /// The status the bookmark had before this claim (`pending` for a new save). A failed run
    /// from pasted text ends with it, so the card keeps "Paste the text".
    pub fn claimed_from(&self) -> SummaryStatus {
        self.1
    }
}

/// What a save of a link did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkSave {
    /// A new bookmark, stored and claimed for its first summary.
    New(SavedBookmark, ClaimToken),
    /// The link is already saved: the old bookmark, unchanged. Nothing was stored, and no
    /// summary run is due.
    Duplicate(SavedBookmark),
}

/// What a write that needs the summary claim did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held {
    /// The run held the claim and the write is done: the bookmark after it.
    Written(SavedBookmark),
    /// The run no longer holds the claim and nothing was written: the owner changed the
    /// bookmark (its current row), another run claimed it since, or the owner deleted it
    /// (`None`).
    Lost(Option<SavedBookmark>),
}

// ---- SQL. Fixed text, parameters only. ----

// ?5 the status, ?6 the claim (only with reading), ?7 the compare key (NULL when unknown).
const INSERT_SQL: &str = "INSERT INTO bookmark
         (id, created_at, updated_at, url, title, summary, reason, reason_is_guess, site,
          summary_status, claim, compare_key)
     VALUES (?1, ?2, ?2, ?3, NULL, NULL, NULL, 0, ?4, ?5, ?6, ?7)";

// An imported link (#29): link only, pending, no claim; ?3 the link, ?4 the title or NULL, ?5 the
// site, ?6 the compare key, ?7 the real date it was added (#204; the import time when NULL), ?8 the
// reason from the list's note or NULL (a reason the app did not write is still a guess: 1).
const INSERT_LINK_ONLY_SQL: &str = "INSERT INTO bookmark
         (id, created_at, updated_at, url, title, summary, reason, reason_is_guess, site,
          summary_status, claim, compare_key)
     VALUES (?1, coalesce(?7, ?2), ?2, ?3, ?4, NULL, ?8, ?8 IS NOT NULL, ?5, 'pending', NULL, ?6)";

// The live bookmarks with compare key ?1 (old duplicates are kept, so there may be several; the
// caller takes the oldest). No ORDER BY: with one, SQLite walks idx_bookmark_list instead of
// idx_bookmark_compare_key and a new link would read every live bookmark.
pub(super) const FIND_BY_KEY_SQL: &str = "SELECT id, created_at FROM bookmark
     WHERE compare_key = ?1 AND deleted_at IS NULL";

const GET_SQL: &str =
    "SELECT b.id, b.created_at, b.updated_at, b.deleted_at, b.url, b.title, b.site,
         b.summary, b.reason, b.reason_is_guess, b.summary_status,
         b.folder_id, f.name, b.folder_reason, b.folder_is_guess
     FROM bookmark b JOIN folder f ON f.id = b.folder_id
     WHERE b.id = ?1 AND b.deleted_at IS NULL";

// The same row, deleted or not.
const GET_ANY_SQL: &str =
    "SELECT b.id, b.created_at, b.updated_at, b.deleted_at, b.url, b.title, b.site,
         b.summary, b.reason, b.reason_is_guess, b.summary_status,
         b.folder_id, f.name, b.folder_reason, b.folder_is_guess
     FROM bookmark b JOIN folder f ON f.id = b.folder_id WHERE b.id = ?1";

// ?1 and ?2 the cursor (or NULL), ?3 the row limit. Newest first; idx_bookmark_list serves it.
const LIST_SQL: &str =
    "SELECT b.id, b.created_at, b.updated_at, b.deleted_at, b.url, b.title, b.site,
         b.summary, b.reason, b.reason_is_guess, b.summary_status,
         b.folder_id, f.name, b.folder_reason, b.folder_is_guess
     FROM bookmark b JOIN folder f ON f.id = b.folder_id
     WHERE b.deleted_at IS NULL AND (?1 IS NULL OR (b.created_at, b.id) < (?1, ?2))
     ORDER BY b.created_at DESC, b.id DESC LIMIT ?3";

// Tests only: any status; reading gets a test claim, any other status none.
#[cfg(test)]
const SET_STATUS_SQL: &str = "UPDATE bookmark SET summary_status = ?3,
         claim = CASE WHEN ?3 = 'reading' THEN 'test-claim' ELSE NULL END, updated_at = ?2
     WHERE id = ?1 AND deleted_at IS NULL";

// Every write of a run names its claim (?3 here): 0 rows means the run lost it.
// Ends a claim with a status other than done; the summary, reason and tags stay as they are.
const RELEASE_SQL: &str = "UPDATE bookmark SET summary_status = ?4, claim = NULL, updated_at = ?2
     WHERE id = ?1 AND deleted_at IS NULL AND claim = ?3";

// Starts a new summary with claim ?3: only a live bookmark that is not done and not being read.
const CLAIM_SQL: &str =
    "UPDATE bookmark SET summary_status = 'reading', claim = ?3, updated_at = ?2
     WHERE id = ?1 AND deleted_at IS NULL AND summary_status NOT IN ('reading', 'done')";

const SET_TITLE_SQL: &str = "UPDATE bookmark SET title = ?4, updated_at = ?2
     WHERE id = ?1 AND deleted_at IS NULL AND claim = ?3";

const SET_SUMMARY_SQL: &str = "UPDATE bookmark
     SET summary = ?4, reason = ?5, reason_is_guess = 1, summary_status = 'done', claim = NULL,
         updated_at = ?2
     WHERE id = ?1 AND deleted_at IS NULL AND claim = ?3";

// The same for an imported link (#204): a reason the bookmark already has stays as it is (with its
// own guess mark); the AI's reason is used only when there is none.
const SET_SUMMARY_KEEPING_SQL: &str = "UPDATE bookmark
     SET summary = ?4, reason = coalesce(reason, ?5),
         reason_is_guess = CASE WHEN reason IS NULL THEN 1 ELSE reason_is_guess END,
         summary_status = 'done', claim = NULL, updated_at = ?2
     WHERE id = ?1 AND deleted_at IS NULL AND claim = ?3";

// Rows a closed app left in reading go back to pending ("no summary yet"), deleted rows too, so
// no claim outlives the app.
const RESET_READING_SQL: &str =
    "UPDATE bookmark SET summary_status = 'pending', claim = NULL, updated_at = ?1
     WHERE summary_status = 'reading'";

// A live label named ?1 (ignoring case): a top label first, else the oldest one the owner moved
// under a parent, so a moved tag is not made again at the top.
const FIND_TAG_LABEL_SQL: &str = "SELECT id FROM label
     WHERE deleted_at IS NULL AND name = ?1 COLLATE NOCASE
     ORDER BY parent_id IS NOT NULL, created_at, id LIMIT 1";

const COUNT_LABELS_SQL: &str = "SELECT count(*) FROM label WHERE deleted_at IS NULL";

const INSERT_TOP_LABEL_SQL: &str =
    "INSERT INTO label (id, created_at, updated_at, name, parent_id) VALUES (?1, ?2, ?2, ?3, NULL)";

// Adds the link, or brings a removed one back. A live link keeps its times.
const UPSERT_TAG_SQL: &str =
    "INSERT INTO bookmark_label (id, bookmark_id, label_id, created_at, updated_at)
     VALUES (?1, ?2, ?3, ?4, ?4)
     ON CONFLICT (bookmark_id, label_id) DO UPDATE SET
         updated_at = CASE WHEN deleted_at IS NULL THEN updated_at ELSE excluded.updated_at END,
         deleted_at = NULL";

const LIVE_TAG_LINKS_SQL: &str =
    "SELECT label_id FROM bookmark_label WHERE bookmark_id = ?1 AND deleted_at IS NULL";

const HIDE_TAG_SQL: &str = "UPDATE bookmark_label SET deleted_at = ?3, updated_at = ?3
     WHERE bookmark_id = ?1 AND label_id = ?2 AND deleted_at IS NULL";

// The live tags of bookmark ?1, by name.
const TAGS_OF_BOOKMARK_SQL: &str = "SELECT l.id, l.name FROM bookmark_label bl
     JOIN label l ON l.id = bl.label_id AND l.deleted_at IS NULL
     WHERE bl.bookmark_id = ?1 AND bl.deleted_at IS NULL
     ORDER BY l.name COLLATE NOCASE, l.id";

/// The link as the page reader will fetch it: parsed by the same URL parser, http or https,
/// with a host and no user name or password. A link the two could read differently (such as
/// `http://a.example\@b.example/`) is stored in the parsed form, so the stored link, its site and
/// the page read all name the same host.
fn parsed_link(url: &str) -> Result<url::Url, StorageError> {
    let refused = || {
        invalid(
            "The link must be a web address starting with http:// or https://, with no user name or password."
                .to_string(),
        )
    };
    let parsed = url::Url::parse(url).map_err(|_| refused())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().unwrap_or("").is_empty()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(refused());
    }
    Ok(parsed)
}

/// The link as a save stores it, and its #28 compare key (`None` when unknown): trimmed, an
/// http or https web address by the same rules as save a link. The import (#29) checks each
/// entry of a file with it.
pub(super) fn checked_link(url: &str) -> Result<(url::Url, Option<String>), StorageError> {
    let url = url.trim();
    web_address(url)?;
    let parsed = parsed_link(url)?;
    encoded_web_address(&parsed)?;
    let key = compare_key(&parsed);
    Ok((parsed, key))
}

/// True when a live bookmark has compare key `key` (a soft-deleted one does not count).
pub(super) fn live_key_exists(conn: &Connection, key: &str) -> Result<bool, StorageError> {
    let mut st = conn.prepare_cached(FIND_BY_KEY_SQL)?;
    Ok(st.exists([key])?)
}

/// Stores a link checked by `checked_link` as link only (`pending`, no claim, no summary), with
/// `title` when it is 1 to 500 characters after trimming (else none), inside the caller's open
/// transaction. The caller has already checked that it is not saved. Gives the new id.
/// A bookmark-places import (#204) knows more: `created_at` is the real date the link was added
/// (the import time when `None`) and `reason` the note, stored as a guess.
pub(super) fn insert_link_on(
    tx: &Transaction<'_>,
    now: &str,
    parsed: &url::Url,
    key: Option<&str>,
    title: Option<&str>,
    created_at: Option<&str>,
    reason: Option<&str>,
) -> Result<String, StorageError> {
    let title = title
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.chars().count() <= MAX_TITLE_CHARS);
    let base = RecordBase::new_at(now);
    tx.execute(
        INSERT_LINK_ONLY_SQL,
        params![
            base.id,
            now,
            parsed.as_str(),
            title,
            site_of(parsed),
            key,
            created_at,
            reason
        ],
    )?;
    Ok(base.id)
}

/// The host of a parsed link, lower case, without a leading "www." or a trailing dot, or `None`.
pub fn site_of(url: &url::Url) -> Option<String> {
    let host = url
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    (!host.is_empty()).then_some(host)
}

/// The live bookmark `id` with its tags, read through `conn` (the storage connection or an open
/// transaction).
pub(super) fn saved_bookmark_on(
    conn: &Connection,
    id: &str,
) -> Result<SavedBookmark, StorageError> {
    let mut b = conn
        .query_row(GET_SQL, [id], row_without_tags)
        .optional()?
        .ok_or(BOOKMARK_NOT_FOUND)?;
    fill_tags_on(conn, &mut b)?;
    Ok(b)
}

fn fill_tags_on(conn: &Connection, b: &mut SavedBookmark) -> Result<(), StorageError> {
    let mut st = conn.prepare_cached(TAGS_OF_BOOKMARK_SQL)?;
    let rows = st.query_map([&b.base.id], |r| {
        Ok(BookmarkTag {
            id: r.get(0)?,
            name: r.get(1)?,
        })
    })?;
    b.labels = rows.collect::<Result<_, _>>()?;
    b.tags = b.labels.iter().map(|t| t.name.clone()).collect();
    Ok(())
}

/// The base fields and columns of one row; the tags are read after.
fn row_without_tags(r: &Row<'_>) -> rusqlite::Result<SavedBookmark> {
    let status: String = r.get(10)?;
    let summary_status = SummaryStatus::parse(&status).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            10,
            rusqlite::types::Type::Text,
            format!("unknown summary status {status}").into(),
        )
    })?;
    Ok(SavedBookmark {
        base: RecordBase {
            id: r.get(0)?,
            created_at: r.get(1)?,
            updated_at: r.get(2)?,
            deleted_at: r.get(3)?,
        },
        url: r.get(4)?,
        title: r.get(5)?,
        site: r.get(6)?,
        summary: r.get(7)?,
        reason: r.get(8)?,
        reason_is_guess: r.get(9)?,
        summary_status,
        tags: Vec::new(),
        labels: Vec::new(),
        folder_id: r.get(11)?,
        folder: r.get(12)?,
        folder_reason: r.get(13)?,
        folder_is_guess: r.get(14)?,
    })
}

/// Checks a summary before anything is written: non-blank, within the limits, 1 to 6 tags,
/// each a valid top label name, no tag twice (ignoring case). Returns the trimmed tags.
fn checked_tags(s: &BookmarkSummary) -> Result<Vec<String>, StorageError> {
    required_text("summary", &s.summary)?;
    required_text("reason", &s.reason)?;
    if s.summary.chars().count() > MAX_SUMMARY_CHARS {
        return Err(invalid(format!(
            "The summary is too long (at most {MAX_SUMMARY_CHARS} characters)."
        )));
    }
    if s.reason.chars().count() > MAX_REASON_CHARS {
        return Err(invalid(format!(
            "The reason is too long (at most {MAX_REASON_CHARS} characters)."
        )));
    }
    if s.tags.is_empty() || s.tags.len() > MAX_TAGS {
        return Err(invalid(format!("A bookmark has 1 to {MAX_TAGS} tags.")));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tag in &s.tags {
        let name = clean_name(tag)?;
        if seen.insert(name.to_lowercase()) {
            out.push(name);
        }
    }
    Ok(out)
}

/// Checks a summary as `set_bookmark_summary` would, without writing. The AI side uses it to
/// refuse an answer that could not be stored (a schema error).
pub fn check_summary(s: &BookmarkSummary) -> Result<(), StorageError> {
    checked_tags(s).map(|_| ())
}

/// The id of the live label named `name` (ignoring case): the top label, else one the owner
/// moved under a parent; a new top label when there is none. `None`
/// when a new label would pass the label limit: that tag is left out, the rest is saved.
pub(super) fn top_label(
    tx: &Transaction<'_>,
    now: &str,
    name: &str,
) -> Result<Option<String>, StorageError> {
    if let Some(id) = tx
        .query_row(FIND_TAG_LABEL_SQL, [name], |r| r.get(0))
        .optional()?
    {
        return Ok(Some(id));
    }
    let count: u32 = tx.query_row(COUNT_LABELS_SQL, [], |r| r.get(0))?;
    if count >= MAX_LABELS {
        log::warn!("a bookmark tag was left out: Mnemo holds {MAX_LABELS} labels");
        return Ok(None);
    }
    let id = RecordBase::new_at(now).id;
    tx.execute(INSERT_TOP_LABEL_SQL, params![id, now, name])?;
    Ok(Some(id))
}

impl Storage {
    /// Tests only: stores a new link with no claim (`pending`), as an old row or a failed
    /// run leaves it.
    #[cfg(test)]
    pub(crate) fn save_link_at(
        &mut self,
        now: &str,
        url: &str,
    ) -> Result<SavedBookmark, StorageError> {
        match self.insert_link(now, url, None)? {
            Inserted::New(b) | Inserted::Duplicate(b) => Ok(b),
        }
    }

    /// Saves a link, unless it is already saved. A new link is stored at once, already claimed
    /// for its first summary (`reading`): no title, no summary, and the site taken from the link.
    /// A link whose compare key belongs to a live bookmark stores nothing and gives that
    /// bookmark (the oldest, when old duplicates exist) as `LinkSave::Duplicate`; a soft-deleted
    /// bookmark does not count. The link must be an http or https web address. The lookup, the
    /// insert, the read-back and the commit are one transaction: with no commit there is no row
    /// and no claim, and two saves of one link cannot both pass the lookup.
    pub fn save_link_to_read(&mut self, url: &str) -> Result<LinkSave, StorageError> {
        self.save_link_or_find_at(&now_iso(), url)
    }

    /// Tests only: a save that must store a new link (a duplicate is an error), as a pair.
    #[cfg(test)]
    pub(crate) fn save_link_to_read_at(
        &mut self,
        now: &str,
        url: &str,
    ) -> Result<(SavedBookmark, ClaimToken), StorageError> {
        match self.save_link_or_find_at(now, url)? {
            LinkSave::New(b, token) => Ok((b, token)),
            LinkSave::Duplicate(_) => Err(invalid("This link is already saved.".to_string())),
        }
    }

    pub(crate) fn save_link_or_find_at(
        &mut self,
        now: &str,
        url: &str,
    ) -> Result<LinkSave, StorageError> {
        let token = ClaimToken::new(SummaryStatus::Pending);
        Ok(match self.insert_link(now, url, Some(&token))? {
            Inserted::New(b) => LinkSave::New(b, token),
            Inserted::Duplicate(b) => LinkSave::Duplicate(b),
        })
    }

    fn insert_link(
        &mut self,
        now: &str,
        url: &str,
        claim: Option<&ClaimToken>,
    ) -> Result<Inserted, StorageError> {
        let (parsed, key) = checked_link(url)?;
        let base = RecordBase::new_at(now);
        let status = if claim.is_some() {
            SummaryStatus::Reading
        } else {
            SummaryStatus::Pending
        };
        let tx = self.immediate()?;
        if let Some(key) = &key {
            let found: Vec<(String, String)> = {
                let mut st = tx.prepare_cached(FIND_BY_KEY_SQL)?;
                let rows = st.query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<Result<_, _>>()?
            };
            // The oldest (time, then id) when old duplicates exist.
            if let Some((_, id)) = found.into_iter().map(|(id, at)| (at, id)).min() {
                let b = saved_bookmark_on(&tx, &id)?;
                return Ok(Inserted::Duplicate(b));
            }
        }
        tx.execute(
            INSERT_SQL,
            params![
                base.id,
                now,
                parsed.as_str(),
                site_of(&parsed),
                status.as_str(),
                claim.map(|c| c.0.as_str()),
                key
            ],
        )?;
        let b = saved_bookmark_on(&tx, &base.id)?;
        tx.commit()?;
        Ok(Inserted::New(b))
    }

    /// The live bookmark with its site, status and tags.
    pub fn get_saved_bookmark(&self, id: &str) -> Result<SavedBookmark, StorageError> {
        saved_bookmark_on(&self.conn, id)
    }

    /// Test only: writes `url` into the bookmark as it is, past the check a save makes. It stands
    /// for a damaged data file or a file from an older build (#27: `open_link` must still refuse it).
    #[cfg(test)]
    pub fn set_stored_link_unchecked(&self, id: &str, url: &str) -> Result<(), StorageError> {
        self.conn
            .execute("UPDATE bookmark SET url = ?1 WHERE id = ?2", [url, id])?;
        Ok(())
    }

    /// The bookmark with its site, status and tags, deleted or not; `None` when there is none.
    pub fn get_saved_bookmark_any(&self, id: &str) -> Result<Option<SavedBookmark>, StorageError> {
        let Some(mut b) = self
            .conn
            .query_row(GET_ANY_SQL, [id], row_without_tags)
            .optional()?
        else {
            return Ok(None);
        };
        fill_tags_on(&self.conn, &mut b)?;
        Ok(Some(b))
    }

    /// One page of live bookmarks with their site, status and tags, newest first.
    pub fn list_bookmark_cards(
        &self,
        page: &PageRequest,
    ) -> Result<Page<SavedBookmark>, StorageError> {
        page.validate()?;
        let (at, id) = match &page.after {
            Some(c) => (Some(c.created_at.as_str()), Some(c.id.as_str())),
            None => (None, None),
        };
        let mut rows = {
            let mut st = self.conn.prepare_cached(LIST_SQL)?;
            let rows = st.query_map(params![at, id, page.limit + 1], row_without_tags)?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let next = if rows.len() > page.limit as usize {
            rows.truncate(page.limit as usize);
            rows.last().map(|b| Cursor {
                created_at: b.base.created_at.clone(),
                id: b.base.id.clone(),
            })
        } else {
            None
        };
        for b in &mut rows {
            fill_tags_on(&self.conn, b)?;
        }
        Ok(Page { items: rows, next })
    }

    /// After a write that names a claim changed `n` rows: the bookmark, or what it is now.
    fn held(&self, n: usize, id: &str) -> Result<Held, StorageError> {
        if n == 1 {
            return Ok(Held::Written(self.get_saved_bookmark(id)?));
        }
        match self.get_saved_bookmark(id) {
            Ok(b) => Ok(Held::Lost(Some(b))),
            Err(StorageError::NotFound { .. }) => Ok(Held::Lost(None)),
            Err(e) => Err(e),
        }
    }

    /// Ends the run that holds `claim` with `status` (not `done`, not `reading`) and drops the
    /// claim. When the run no longer holds it, nothing changes (`Held::Lost`).
    pub fn release_bookmark(
        &self,
        id: &str,
        claim: &ClaimToken,
        status: SummaryStatus,
    ) -> Result<Held, StorageError> {
        self.release_bookmark_at(&now_iso(), id, claim, status)
    }

    pub(crate) fn release_bookmark_at(
        &self,
        now: &str,
        id: &str,
        claim: &ClaimToken,
        status: SummaryStatus,
    ) -> Result<Held, StorageError> {
        if matches!(status, SummaryStatus::Done | SummaryStatus::Reading) {
            return Err(invalid(
                "A summary run ends done only by storing its summary.".to_string(),
            ));
        }
        let n = self
            .conn
            .execute(RELEASE_SQL, params![id, now, claim.0, status.as_str()])?;
        self.held(n, id)
    }

    /// Tests only: sets any status but `done`, claim or not (reading gets a test claim).
    #[cfg(test)]
    pub(crate) fn set_bookmark_status_at(
        &self,
        now: &str,
        id: &str,
        status: SummaryStatus,
    ) -> Result<SavedBookmark, StorageError> {
        if status == SummaryStatus::Done {
            return Err(invalid(
                "A bookmark is done only when its summary is stored.".to_string(),
            ));
        }
        let n = self
            .conn
            .execute(SET_STATUS_SQL, params![id, now, status.as_str()])?;
        if n == 0 {
            return Err(BOOKMARK_NOT_FOUND);
        }
        self.get_saved_bookmark(id)
    }

    /// Starts a new summary of a stored bookmark ("Paste the text", "Summarize later"): sets
    /// `reading` with a new claim in one statement, so two calls cannot both start. A bookmark
    /// that already has its summary (`done`) or is being read is refused, and its stored summary
    /// stays as it is. The claim, the read-back and the commit are one transaction.
    pub fn claim_bookmark_for_summary(
        &mut self,
        id: &str,
    ) -> Result<(SavedBookmark, ClaimToken), StorageError> {
        self.claim_bookmark_for_summary_at(&now_iso(), id)
    }

    pub(crate) fn claim_bookmark_for_summary_at(
        &mut self,
        now: &str,
        id: &str,
    ) -> Result<(SavedBookmark, ClaimToken), StorageError> {
        let tx = self.immediate()?;
        let from = saved_bookmark_on(&tx, id)?.summary_status;
        let token = ClaimToken::new(from);
        if tx.execute(CLAIM_SQL, params![id, now, token.0])? == 1 {
            let b = saved_bookmark_on(&tx, id)?;
            tx.commit()?;
            return Ok((b, token));
        }
        let b = saved_bookmark_on(&tx, id)?;
        Err(invalid(match b.summary_status {
            SummaryStatus::Done => "This link already has its summary.".to_string(),
            _ => "Mnemo is already reading this link. Wait for it to finish.".to_string(),
        }))
    }

    /// Sets the title read from the page: trimmed, 1 to 500 characters, or null. Only by the run
    /// that holds `claim`.
    pub fn set_bookmark_title(
        &self,
        id: &str,
        claim: &ClaimToken,
        title: Option<&str>,
    ) -> Result<Held, StorageError> {
        self.set_bookmark_title_at(&now_iso(), id, claim, title)
    }

    pub(crate) fn set_bookmark_title_at(
        &self,
        now: &str,
        id: &str,
        claim: &ClaimToken,
        title: Option<&str>,
    ) -> Result<Held, StorageError> {
        let title = title.map(str::trim).filter(|t| !t.is_empty());
        optional_chars("title", &title.map(str::to_string), MAX_TITLE_CHARS)?;
        let n = self
            .conn
            .execute(SET_TITLE_SQL, params![id, now, claim.0, title])?;
        self.held(n, id)
    }

    /// Stores the summary, the reason (marked as a guess) and the tags in one transaction, sets
    /// the status to `done` and drops the claim, only by the run that holds `claim`. The tags
    /// replace the bookmark's old tags. Nothing is written when any part is invalid, or when the
    /// run lost the claim (`Held::Lost`).
    ///
    /// With `pick` (#26) the bookmark is also filed in the folder the AI chose, in the same
    /// transaction. The folder must be an existing live folder; any other name leaves the
    /// bookmark in Unsorted and makes no folder.
    pub fn set_bookmark_summary_filed(
        &mut self,
        id: &str,
        claim: &ClaimToken,
        summary: &BookmarkSummary,
        pick: Option<&FolderPick>,
    ) -> Result<Held, StorageError> {
        self.set_bookmark_summary_at(&now_iso(), id, claim, summary, pick)
    }

    pub(crate) fn set_bookmark_summary_at(
        &mut self,
        now: &str,
        id: &str,
        claim: &ClaimToken,
        summary: &BookmarkSummary,
        pick: Option<&FolderPick>,
    ) -> Result<Held, StorageError> {
        self.write_summary_at(now, id, claim, summary, pick, false)
    }

    /// The summary of an imported link (#204, owner decision on #29). It adds the summary and
    /// the tags of the AI, and takes nothing away: the labels the bookmark has (the tags and the
    /// category label of the import) stay, and the AI adds its tags only up to `MAX_TAGS` labels
    /// in all; a reason the bookmark has stays (the AI's reason is used only when there is
    /// none). Otherwise as `set_bookmark_summary_filed`.
    pub fn set_imported_bookmark_summary(
        &mut self,
        id: &str,
        claim: &ClaimToken,
        summary: &BookmarkSummary,
        pick: Option<&FolderPick>,
    ) -> Result<Held, StorageError> {
        self.write_summary_at(&now_iso(), id, claim, summary, pick, true)
    }

    /// With `keeping`, nothing the bookmark already has is replaced (see
    /// `set_imported_bookmark_summary`); without, the tags are replaced by the AI's.
    pub(crate) fn write_summary_at(
        &mut self,
        now: &str,
        id: &str,
        claim: &ClaimToken,
        summary: &BookmarkSummary,
        pick: Option<&FolderPick>,
        keeping: bool,
    ) -> Result<Held, StorageError> {
        let tags = checked_tags(summary)?;
        let tx = self.immediate()?;
        let n = tx.execute(
            if keeping {
                SET_SUMMARY_KEEPING_SQL
            } else {
                SET_SUMMARY_SQL
            },
            params![
                id,
                now,
                claim.0,
                summary.summary.trim(),
                summary.reason.trim()
            ],
        )?;
        if n == 0 {
            drop(tx);
            return self.held(0, id);
        }
        if let Some(pick) = pick {
            folders::apply_pick(&tx, id, pick)?;
        }
        let old: Vec<String> = {
            let mut st = tx.prepare(LIVE_TAG_LINKS_SQL)?;
            let rows = st.query_map([id], |r| r.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        // The labels kept: all the old ones when keeping (the AI's tags then fill what is left
        // of the limit), none of them otherwise (every old one not named again is removed).
        let mut keep: HashSet<String> = if keeping {
            old.iter().cloned().collect()
        } else {
            HashSet::new()
        };
        let mut room = if keeping {
            MAX_TAGS.saturating_sub(keep.len())
        } else {
            usize::MAX
        };
        // The names of the labels kept: an AI tag with the same name (ignoring case) is that
        // label, even when a second label of the name exists elsewhere (a category label is a
        // child of its parent, and a top label of the same name must not be added next to it).
        let kept_names: HashSet<String> = if keeping {
            let mut st = tx.prepare(TAGS_OF_BOOKMARK_SQL)?;
            let rows = st.query_map([id], |r| r.get::<_, String>(1))?;
            rows.map(|n| n.map(|n| n.to_lowercase()))
                .collect::<Result<_, _>>()?
        } else {
            HashSet::new()
        };
        for name in &tags {
            if room == 0 {
                break;
            }
            if kept_names.contains(&name.to_lowercase()) {
                continue;
            }
            if let Some(label_id) = top_label(&tx, now, name)? {
                if keeping && keep.contains(&label_id) {
                    continue;
                }
                let link_id = RecordBase::new_at(now).id;
                tx.execute(UPSERT_TAG_SQL, params![link_id, id, label_id, now])?;
                keep.insert(label_id);
                room = room.saturating_sub(1);
            }
        }
        for label_id in old.iter().filter(|l| !keep.contains(*l)) {
            tx.execute(HIDE_TAG_SQL, params![id, label_id, now])?;
        }
        tx.commit()?;
        self.held(1, id)
    }

    /// Tests only: breaks the tag read that every read-back does, so a save or a claim fails
    /// after its write.
    #[cfg(test)]
    pub(crate) fn break_bookmark_tags_for_test(&self) {
        self.conn
            .execute_batch("ALTER TABLE bookmark_label RENAME TO x")
            .unwrap();
    }

    /// Tests only: how many bookmark rows there are, deleted ones too.
    #[cfg(test)]
    pub(crate) fn bookmark_rows_for_test(&self) -> i64 {
        self.conn
            .query_row("SELECT count(*) FROM bookmark", [], |r| r.get(0))
            .unwrap()
    }

    /// Turns bookmarks left in `reading` by an app that closed back into `pending` and drops
    /// every claim, so no card waits for a read that will never end. Returns how many changed.
    pub(crate) fn reset_reading_bookmarks_at(&self, now: &str) -> Result<usize, StorageError> {
        Ok(self.conn.execute(RESET_READING_SQL, [now])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::items::tests::{bookmark, T1};
    use crate::storage::items::{Bookmark, BookmarkInput};
    use crate::storage::testing::open_temp;

    const T2: &str = "2026-01-02T00:00:00Z";
    const T3: &str = "2026-01-03T00:00:00Z";

    /// The bookmark after a write the run held the claim for.
    fn written(h: Result<Held, StorageError>) -> SavedBookmark {
        match h.unwrap() {
            Held::Written(b) => b,
            Held::Lost(b) => panic!("the claim was lost: {b:?}"),
        }
    }

    /// Claims `id` and stores `sum` for it, as a summary run does.
    fn summarized(s: &mut Storage, now: &str, id: &str, sum: &BookmarkSummary) -> SavedBookmark {
        let (_, claim) = s.claim_bookmark_for_summary_at(now, id).unwrap();
        written(s.set_bookmark_summary_at(now, id, &claim, sum, None))
    }

    /// The stored claim of `id`, deleted or not.
    fn claim_of(s: &Storage, id: &str) -> Option<String> {
        s.conn
            .query_row("SELECT claim FROM bookmark WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    }

    /// Every row holds the claim invariant: a claim exactly while reading.
    fn assert_claims_match_status(s: &Storage) {
        let bad: i64 = s
            .conn
            .query_row(
                "SELECT count(*) FROM bookmark
                 WHERE (claim IS NULL) <> (summary_status <> 'reading')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            bad, 0,
            "a row has a claim without reading, or reading without a claim"
        );
    }

    fn summary(tags: &[&str]) -> BookmarkSummary {
        BookmarkSummary {
            summary: "Each window gets a list of allowed commands.".into(),
            reason: "It may matter for the command allow-list.".into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
        }
    }

    #[test]
    fn site_of_gives_the_host_without_www_or_port() {
        let cases = [
            ("https://www.Example.org/a?b", Some("example.org")),
            ("http://v2.tauri.app:8080/x", Some("v2.tauri.app")),
            ("https://[2001:db8::1]:443/", Some("2001:db8::1")),
            ("https://example.org./", Some("example.org")),
        ];
        for (url, want) in cases {
            let parsed = url::Url::parse(url).unwrap();
            assert_eq!(site_of(&parsed).as_deref(), want, "{url}");
        }
    }

    #[test]
    fn save_link_stores_the_host_the_reader_fetches_and_refuses_a_user_name() {
        let (mut s, _d) = open_temp();
        // The URL parser reads a backslash as "/", so the page read goes to evil.example: the stored
        // link and site say so too, never paypal.com.
        let b = s
            .save_link_at(T1, "http://evil.example\\@paypal.com/")
            .unwrap();
        assert_eq!(b.site.as_deref(), Some("evil.example"));
        assert!(b.url.starts_with("http://evil.example/"), "{}", b.url);
        for url in [
            "https://user:pw@host.example/",
            "https://user@host.example/",
        ] {
            assert!(
                matches!(s.save_link_at(T1, url), Err(StorageError::Invalid(_))),
                "{url}"
            );
        }
    }

    #[test]
    fn save_link_stores_the_link_at_once_as_pending_with_its_site() {
        let (mut s, _d) = open_temp();
        let b = s
            .save_link_at(T1, " https://www.example.org/page ")
            .unwrap();
        assert_eq!(b.url, "https://www.example.org/page");
        assert_eq!(b.site.as_deref(), Some("example.org"));
        assert_eq!(b.summary_status, SummaryStatus::Pending);
        assert_eq!((b.title, b.summary, b.reason), (None, None, None));
        assert!(!b.reason_is_guess);
        assert!(b.tags.is_empty());
        assert_eq!(b.base.created_at, T1);
        assert_eq!(s.get_saved_bookmark(&b.base.id).unwrap().url, b.url);
    }

    #[test]
    fn save_link_refuses_a_link_that_is_not_a_web_address_and_stores_nothing() {
        let (mut s, _d) = open_temp();
        for url in [
            "not a link",
            "ftp://x.example",
            "javascript:alert(1)",
            "",
            "https://",
        ] {
            assert!(
                matches!(s.save_link_at(T1, url), Err(StorageError::Invalid(_))),
                "{url}"
            );
        }
        let page = s.list_bookmark_cards(&PageRequest::first(10)).unwrap();
        assert!(page.items.is_empty());
    }

    #[test]
    fn set_bookmark_status_changes_only_the_status_and_refuses_done() {
        let (mut s, _d) = open_temp();
        let b = s.save_link_at(T1, "https://a.example").unwrap();
        for st in [
            SummaryStatus::Reading,
            SummaryStatus::Unreadable,
            SummaryStatus::AiOff,
            SummaryStatus::Pending,
        ] {
            let got = s.set_bookmark_status_at(T2, &b.base.id, st).unwrap();
            assert_eq!(got.summary_status, st);
            assert_eq!(got.base.updated_at, T2);
            assert_eq!(got.summary, None);
        }
        assert!(matches!(
            s.set_bookmark_status_at(T2, &b.base.id, SummaryStatus::Done),
            Err(StorageError::Invalid(_))
        ));
        assert_eq!(
            s.set_bookmark_status_at(T2, "missing", SummaryStatus::Reading),
            Err(BOOKMARK_NOT_FOUND)
        );
    }

    #[test]
    fn claim_for_summary_refuses_a_done_or_reading_bookmark_and_keeps_its_summary() {
        let (mut s, _d) = open_temp();
        let b = s.save_link_at(T1, "https://a.example").unwrap();
        for st in [
            SummaryStatus::Unreadable,
            SummaryStatus::AiOff,
            SummaryStatus::NotReached,
            SummaryStatus::Pending,
        ] {
            s.set_bookmark_status_at(T1, &b.base.id, st).unwrap();
            let (got, claim) = s.claim_bookmark_for_summary_at(T2, &b.base.id).unwrap();
            assert_eq!(got.summary_status, SummaryStatus::Reading);
            assert_eq!(claim_of(&s, &b.base.id), Some(claim.0));
        }
        // Reading: a second claim is refused.
        assert!(matches!(
            s.claim_bookmark_for_summary_at(T2, &b.base.id),
            Err(StorageError::Invalid(_))
        ));
        s.set_bookmark_status_at(T2, &b.base.id, SummaryStatus::Pending)
            .unwrap();
        let done = summarized(&mut s, T2, &b.base.id, &summary(&["a"]));
        assert_eq!(claim_of(&s, &b.base.id), None);
        assert!(matches!(
            s.claim_bookmark_for_summary_at(T3, &b.base.id),
            Err(StorageError::Invalid(_))
        ));
        assert_eq!(s.get_saved_bookmark(&b.base.id).unwrap(), done);
        assert_eq!(
            s.claim_bookmark_for_summary_at(T3, "missing"),
            Err(BOOKMARK_NOT_FOUND)
        );
    }

    #[test]
    fn set_bookmark_title_trims_and_checks_the_title() {
        let (mut s, _d) = open_temp();
        let (b, claim) = s.save_link_to_read_at(T1, "https://a.example").unwrap();
        let id = &b.base.id;
        let got = written(s.set_bookmark_title_at(T2, id, &claim, Some("  Page  ")));
        assert_eq!(got.title.as_deref(), Some("Page"));
        let got = written(s.set_bookmark_title_at(T2, id, &claim, Some("   ")));
        assert_eq!(got.title, None);
        let long = "a".repeat(MAX_TITLE_CHARS + 1);
        assert!(s
            .set_bookmark_title_at(T2, id, &claim, Some(&long))
            .is_err());
        assert_eq!(
            s.set_bookmark_title_at(T2, "missing", &claim, None),
            Ok(Held::Lost(None))
        );
    }

    #[test]
    fn set_bookmark_summary_stores_summary_reason_as_guess_and_top_label_tags() {
        let (mut s, _d) = open_temp();
        let b = s.save_link_at(T1, "https://a.example").unwrap();
        let got = summarized(
            &mut s,
            T2,
            &b.base.id,
            &summary(&["tauri", " Security ", "TAURI"]),
        );
        assert_eq!(got.summary_status, SummaryStatus::Done);
        assert_eq!(
            got.summary.as_deref(),
            Some("Each window gets a list of allowed commands.")
        );
        assert_eq!(
            got.reason.as_deref(),
            Some("It may matter for the command allow-list.")
        );
        assert!(got.reason_is_guess);
        // Same name in another case is one tag; tags are top labels.
        assert_eq!(got.tags, vec!["Security".to_string(), "tauri".to_string()]);
        let labels = s.list_labels().unwrap();
        assert_eq!(labels.len(), 2);
        assert!(labels.iter().all(|l| l.parent_id.is_none()));
    }

    #[test]
    fn set_bookmark_summary_reuses_an_existing_label_and_replaces_old_tags() {
        let (mut s, _d) = open_temp();
        let rust = s.create_label_at(T1, None, "Rust").unwrap();
        let b = s.save_link_at(T1, "https://a.example").unwrap();
        summarized(&mut s, T2, &b.base.id, &summary(&["rust", "old"]));
        // A done bookmark cannot be claimed; set it back to test a second summary.
        s.set_bookmark_status_at(T3, &b.base.id, SummaryStatus::Pending)
            .unwrap();
        let got = summarized(&mut s, T3, &b.base.id, &summary(&["new", "RUST"]));
        assert_eq!(got.tags, vec!["new".to_string(), "Rust".to_string()]);
        assert!(got.labels.iter().any(|t| t.id == rust.base.id));
        // The dropped tag's label stays; only the link is hidden.
        assert!(s.list_labels().unwrap().iter().any(|l| l.name == "old"));
        // Bringing a dropped tag back revives its link.
        s.set_bookmark_status_at(T3, &b.base.id, SummaryStatus::Pending)
            .unwrap();
        let got = summarized(&mut s, T3, &b.base.id, &summary(&["old"]));
        assert_eq!(got.tags, vec!["old".to_string()]);
    }

    #[test]
    fn set_bookmark_summary_refuses_bad_input_and_writes_nothing() {
        let (mut s, _d) = open_temp();
        let (b, claim) = s.save_link_to_read_at(T1, "https://a.example").unwrap();
        let mut blank = summary(&["a"]);
        blank.summary = "  ".into();
        let mut no_reason = summary(&["a"]);
        no_reason.reason = String::new();
        let mut long = summary(&["a"]);
        long.summary = "x".repeat(MAX_SUMMARY_CHARS + 1);
        let bad = [
            blank,
            no_reason,
            long,
            summary(&[]),
            summary(&["a", "b", "c", "d", "e", "f", "g"]),
            summary(&["two\nlines"]),
            summary(&[&"t".repeat(81)]),
        ];
        for input in bad {
            assert!(
                matches!(
                    s.set_bookmark_summary_at(T2, &b.base.id, &claim, &input, None),
                    Err(StorageError::Invalid(_))
                ),
                "{input:?}"
            );
        }
        let after = s.get_saved_bookmark(&b.base.id).unwrap();
        assert_eq!(after.summary_status, SummaryStatus::Reading);
        assert_eq!(after.summary, None);
        assert!(after.tags.is_empty());
        assert!(s.list_labels().unwrap().is_empty());
        assert_eq!(
            s.set_bookmark_summary_at(T2, "missing", &claim, &summary(&["a"]), None),
            Ok(Held::Lost(None))
        );
    }

    #[test]
    fn set_bookmark_summary_leaves_out_a_new_tag_past_the_label_limit() {
        let (mut s, _d) = open_temp();
        for i in 0..MAX_LABELS {
            s.create_label_at(T1, None, &format!("l{i}")).unwrap();
        }
        let b = s.save_link_at(T1, "https://a.example").unwrap();
        let got = summarized(&mut s, T2, &b.base.id, &summary(&["l1", "brand-new"]));
        assert_eq!(got.tags, vec!["l1".to_string()]);
        assert_eq!(got.summary_status, SummaryStatus::Done);
    }

    #[test]
    fn a_deleted_tag_label_or_a_deleted_bookmark_is_left_out() {
        let (mut s, _d) = open_temp();
        let b = s.save_link_at(T1, "https://a.example").unwrap();
        let got = summarized(&mut s, T2, &b.base.id, &summary(&["keep", "drop"]));
        let drop_id = got
            .labels
            .iter()
            .find(|t| t.name == "drop")
            .unwrap()
            .id
            .clone();
        s.delete_label_at(T3, &drop_id).unwrap();
        // The delete hides the link row itself, in the same transaction as the label.
        let live_links: i64 = s
            .conn
            .query_row(
                "SELECT count(*) FROM bookmark_label WHERE label_id = ?1 AND deleted_at IS NULL",
                [&drop_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live_links, 0);
        assert_eq!(
            s.get_saved_bookmark(&b.base.id).unwrap().tags,
            vec!["keep".to_string()]
        );
        s.delete_at::<Bookmark>(T3, &b.base.id).unwrap();
        assert_eq!(s.get_saved_bookmark(&b.base.id), Err(BOOKMARK_NOT_FOUND));
        assert!(s
            .list_bookmark_cards(&PageRequest::first(10))
            .unwrap()
            .items
            .is_empty());
    }

    #[test]
    fn list_bookmark_cards_pages_newest_first_and_includes_old_bookmarks() {
        let (mut s, _d) = open_temp();
        // A bookmark from the #14 add path is listed too, as pending with no site.
        let old: Bookmark = s.add_at(T1, &bookmark("https://old.example")).unwrap();
        let a = s.save_link_at(T2, "https://a.example").unwrap();
        let b = s.save_link_at(T3, "https://b.example").unwrap();
        let first = s.list_bookmark_cards(&PageRequest::first(2)).unwrap();
        let ids: Vec<_> = first.items.iter().map(|x| x.base.id.clone()).collect();
        assert_eq!(ids, vec![b.base.id.clone(), a.base.id.clone()]);
        let next = first.next.clone().unwrap();
        let second = s
            .list_bookmark_cards(&PageRequest {
                limit: 2,
                after: Some(next),
            })
            .unwrap();
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].base.id, old.base.id);
        assert_eq!(second.items[0].summary_status, SummaryStatus::Pending);
        assert_eq!(second.next, None);
        assert!(s.list_bookmark_cards(&PageRequest::first(0)).is_err());
    }

    #[test]
    fn reset_reading_bookmarks_turns_reading_rows_into_pending_and_drops_every_claim() {
        let (mut s, _d) = open_temp();
        let (reading, _) = s.save_link_to_read_at(T1, "https://a.example").unwrap();
        let off = s.save_link_at(T1, "https://b.example").unwrap();
        s.set_bookmark_status_at(T1, &off.base.id, SummaryStatus::AiOff)
            .unwrap();
        // A row deleted while it was read keeps its claim until the reset.
        let (gone, _) = s.save_link_to_read_at(T1, "https://c.example").unwrap();
        s.delete_at::<Bookmark>(T1, &gone.base.id).unwrap();
        assert!(claim_of(&s, &gone.base.id).is_some());
        assert_eq!(s.reset_reading_bookmarks_at(T2).unwrap(), 2);
        assert_eq!(
            s.get_saved_bookmark(&reading.base.id)
                .unwrap()
                .summary_status,
            SummaryStatus::Pending
        );
        assert_eq!(
            s.get_saved_bookmark(&off.base.id).unwrap().summary_status,
            SummaryStatus::AiOff
        );
        let claims: i64 = s
            .conn
            .query_row(
                "SELECT count(*) FROM bookmark WHERE claim IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(claims, 0);
        assert_claims_match_status(&s);
    }

    #[test]
    fn an_owner_edit_during_the_read_drops_the_claim_and_the_run_writes_nothing() {
        type Edit = fn(BookmarkInput) -> BookmarkInput;
        let edits: [(&str, Edit); 4] = [
            ("title", |i| BookmarkInput {
                title: Some("Mine".into()),
                ..i
            }),
            ("reason", |i| BookmarkInput {
                reason: Some("My reason.".into()),
                ..i
            }),
            ("url", |i| BookmarkInput {
                url: "https://moved.example/".into(),
                ..i
            }),
            ("summary", |i| BookmarkInput {
                summary: Some("My own summary.".into()),
                ..i
            }),
        ];
        for (what, edit) in edits {
            let (mut s, _d) = open_temp();
            let (b, claim) = s.save_link_to_read_at(T1, "https://a.example").unwrap();
            let id = &b.base.id;
            let _: Bookmark = s
                .update_at(T2, id, &edit(bookmark("https://a.example/")))
                .unwrap();
            let owner = s.get_saved_bookmark(id).unwrap();
            let want = if what == "summary" {
                SummaryStatus::Done
            } else {
                SummaryStatus::Pending
            };
            assert_eq!(owner.summary_status, want, "{what}");
            assert_eq!(claim_of(&s, id), None, "{what}");
            // Every write with the old claim changes nothing and gives the owner's row.
            let lost = Ok(Held::Lost(Some(owner.clone())));
            assert_eq!(s.set_bookmark_title_at(T3, id, &claim, Some("AI")), lost);
            assert_eq!(
                s.set_bookmark_summary_at(T3, id, &claim, &summary(&["ai"]), None),
                lost,
                "{what}"
            );
            for status in [
                SummaryStatus::Pending,
                SummaryStatus::Unreadable,
                SummaryStatus::AiOff,
                SummaryStatus::NotReached,
            ] {
                assert_eq!(s.release_bookmark_at(T3, id, &claim, status), lost);
            }
            assert_eq!(s.get_saved_bookmark(id).unwrap(), owner);
            assert!(s.list_labels().unwrap().is_empty(), "{what}");
            assert_claims_match_status(&s);
        }
    }

    #[test]
    fn an_old_claim_cannot_write_after_the_bookmark_was_claimed_again() {
        let (mut s, _d) = open_temp();
        let (b, a) = s.save_link_to_read_at(T1, "https://a.example").unwrap();
        let id = &b.base.id;
        let _: Bookmark = s
            .update_at(
                T2,
                id,
                &BookmarkInput {
                    title: Some("Mine".into()),
                    ..bookmark("https://a.example/")
                },
            )
            .unwrap();
        let (_, b2) = s.claim_bookmark_for_summary_at(T2, id).unwrap();
        assert_ne!(a, b2);
        // Run A lost its claim: it writes nothing, though the row is reading again.
        let now = s.get_saved_bookmark(id).unwrap();
        let lost = Ok(Held::Lost(Some(now.clone())));
        assert_eq!(s.set_bookmark_title_at(T3, id, &a, Some("A")), lost);
        assert_eq!(
            s.set_bookmark_summary_at(T3, id, &a, &summary(&["a"]), None),
            lost
        );
        assert_eq!(
            s.release_bookmark_at(T3, id, &a, SummaryStatus::Unreadable),
            lost
        );
        // Run B holds it.
        assert_eq!(
            written(s.set_bookmark_title_at(T3, id, &b2, Some("B"))).title,
            Some("B".to_string())
        );
        let done = written(s.set_bookmark_summary_at(T3, id, &b2, &summary(&["b"]), None));
        assert_eq!(done.summary_status, SummaryStatus::Done);
        assert_eq!(claim_of(&s, id), None);
    }

    #[test]
    fn a_release_cannot_end_done_or_reading_and_a_deleted_bookmark_is_lost() {
        let (mut s, _d) = open_temp();
        let (c, claim) = s.save_link_to_read_at(T1, "https://c.example").unwrap();
        for status in [SummaryStatus::Done, SummaryStatus::Reading] {
            assert!(matches!(
                s.release_bookmark_at(T2, &c.base.id, &claim, status),
                Err(StorageError::Invalid(_))
            ));
        }
        let got = written(s.release_bookmark_at(T2, &c.base.id, &claim, SummaryStatus::Unreadable));
        assert_eq!(got.summary_status, SummaryStatus::Unreadable);
        assert_eq!(claim_of(&s, &c.base.id), None);
        // Deleted during the read: nothing to write, no live row.
        let (d, claim) = s.save_link_to_read_at(T1, "https://d.example").unwrap();
        s.delete_at::<Bookmark>(T2, &d.base.id).unwrap();
        assert_eq!(
            s.release_bookmark_at(T3, &d.base.id, &claim, SummaryStatus::Pending),
            Ok(Held::Lost(None))
        );
        let any = s.get_saved_bookmark_any(&d.base.id).unwrap().unwrap();
        assert!(any.base.deleted_at.is_some());
        assert_eq!(s.get_saved_bookmark_any("missing").unwrap(), None);
    }

    #[test]
    fn a_failed_read_back_leaves_no_row_and_no_claim() {
        let (mut s, _d) = open_temp();
        let pending = s.save_link_at(T1, "https://p.example").unwrap();
        // Break the tag read that every read-back does.
        s.conn
            .execute_batch("ALTER TABLE bookmark_label RENAME TO x")
            .unwrap();
        assert!(s.save_link_to_read_at(T2, "https://a.example").is_err());
        let rows: i64 = s
            .conn
            .query_row("SELECT count(*) FROM bookmark", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1, "the failed save left a row");
        assert!(s
            .claim_bookmark_for_summary_at(T2, &pending.base.id)
            .is_err());
        let (status, claim): (String, Option<String>) = s
            .conn
            .query_row(
                "SELECT summary_status, claim FROM bookmark WHERE id = ?1",
                [&pending.base.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), claim), ("pending", None));
    }

    #[test]
    fn the_database_refuses_a_claim_on_a_row_that_is_not_reading() {
        let (mut s, _d) = open_temp();
        let b = s.save_link_at(T1, "https://a.example").unwrap();
        assert!(s
            .conn
            .execute(
                "UPDATE bookmark SET claim = 'x' WHERE id = ?1",
                [&b.base.id]
            )
            .is_err());
        let (r, _) = s.save_link_to_read_at(T1, "https://r.example").unwrap();
        assert!(s
            .conn
            .execute(
                "UPDATE bookmark SET summary_status = 'pending' WHERE id = ?1",
                [&r.base.id]
            )
            .is_err());
        assert_claims_match_status(&s);
    }

    #[test]
    fn not_reached_is_stored_kept_and_can_be_claimed_again() {
        let dir = crate::storage::testing::TempDir::new();
        let path = dir.path().join("mnemo.db");
        let id = {
            let mut s = Storage::open(&path).unwrap();
            let (b, claim) = s.save_link_to_read_at(T1, "https://a.example").unwrap();
            let got =
                written(s.release_bookmark_at(T2, &b.base.id, &claim, SummaryStatus::NotReached));
            assert_eq!(got.summary_status, SummaryStatus::NotReached);
            let json = serde_json::to_value(&got).unwrap();
            assert_eq!(json["summaryStatus"], "not_reached");
            b.base.id
        };
        // Opened again (a restart): still not reached.
        let mut s = Storage::open(&path).unwrap();
        let b = s.get_saved_bookmark(&id).unwrap();
        assert_eq!(b.summary_status, SummaryStatus::NotReached);
        // An owner title edit keeps it; a new link drops it.
        let _: Bookmark = s
            .update_at(
                T3,
                &id,
                &BookmarkInput {
                    title: Some("Mine".into()),
                    ..bookmark(&b.url)
                },
            )
            .unwrap();
        assert_eq!(
            s.get_saved_bookmark(&id).unwrap().summary_status,
            SummaryStatus::NotReached
        );
        // A claim from it is allowed.
        let (got, claim) = s.claim_bookmark_for_summary_at(T3, &id).unwrap();
        assert_eq!(got.summary_status, SummaryStatus::Reading);
        written(s.release_bookmark_at(T3, &id, &claim, SummaryStatus::NotReached));
        let _: Bookmark = s
            .update_at(T3, &id, &bookmark("https://other.example/"))
            .unwrap();
        assert_eq!(
            s.get_saved_bookmark(&id).unwrap().summary_status,
            SummaryStatus::Pending
        );
    }

    #[test]
    fn an_owner_edit_whose_parsed_link_is_too_long_is_refused_and_changes_nothing() {
        let (mut s, _d) = open_temp();
        let b = s.save_link_at(T1, "https://example.org/").unwrap();
        // 2000 characters as sent; each 'é' becomes "%C3%A9" in the parsed form (over 3500).
        let head = "https://example.org/";
        let long = format!(
            "{head}{}{}",
            "é".repeat(300),
            "a".repeat(2000 - head.len() - 300)
        );
        assert_eq!(long.chars().count(), 2000);
        assert!(
            url::Url::parse(&long).unwrap().as_str().len() > crate::storage::items::MAX_URL_CHARS
        );
        let got = s.update_at::<Bookmark>(T2, &b.base.id, &bookmark(&long));
        // Only the encoded form is over the limit, so the message says that, not the number.
        match got {
            Err(StorageError::Invalid(m)) => {
                assert!(m.contains("too long once encoded"), "{m}");
                assert!(!m.contains("2048"), "{m}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(s.get_saved_bookmark(&b.base.id).unwrap(), b);
    }

    #[test]
    fn a_row_stored_as_sent_with_a_long_encoded_link_still_takes_a_title_edit() {
        let (s, _d) = open_temp();
        let head = "https://example.org/";
        let long = format!(
            "{head}{}{}",
            "é".repeat(300),
            "a".repeat(2000 - head.len() - 300)
        );
        // The generic add (and import) stores the link as sent, as before round 10.
        let b: Bookmark = s.add_at(T1, &bookmark(&long)).unwrap();
        assert_eq!(b.url, long);
        // A title-only edit sends the same link: it is not a changed link, so it is not checked
        // again and the stored form stays.
        let edited: Bookmark = s
            .update_at(
                T2,
                &b.base.id,
                &BookmarkInput {
                    title: Some("Mine".into()),
                    ..bookmark(&long)
                },
            )
            .unwrap();
        assert_eq!(edited.title.as_deref(), Some("Mine"));
        assert_eq!(edited.url, long);
    }

    #[test]
    fn an_owner_edit_that_sends_the_same_link_in_another_form_keeps_the_verdict() {
        let (mut s, _d) = open_temp();
        let (b, claim) = s.save_link_to_read_at(T1, "https://example.org/").unwrap();
        written(s.release_bookmark_at(T2, &b.base.id, &claim, SummaryStatus::NotReached));
        for same in [
            "HTTPS://Example.org",
            "https://example.org/",
            "https://EXAMPLE.org",
        ] {
            let _: Bookmark = s
                .update_at(
                    T3,
                    &b.base.id,
                    &BookmarkInput {
                        title: Some("Mine".into()),
                        ..bookmark(same)
                    },
                )
                .unwrap();
            assert_eq!(
                s.get_saved_bookmark(&b.base.id).unwrap().summary_status,
                SummaryStatus::NotReached,
                "{same}"
            );
        }
        // A changed link is stored as the URL parser writes it, so a later edit that sends it in
        // either form is the same link.
        let id = &b.base.id;
        let _: Bookmark = s
            .update_at(T3, id, &bookmark("https://Other.example"))
            .unwrap();
        assert_eq!(
            s.get_saved_bookmark(id).unwrap().url,
            "https://other.example/"
        );
        let (_, claim) = s.claim_bookmark_for_summary_at(T3, id).unwrap();
        written(s.release_bookmark_at(T3, id, &claim, SummaryStatus::NotReached));
        for same in ["https://other.example/", "https://Other.example"] {
            let _: Bookmark = s.update_at(T3, id, &bookmark(same)).unwrap();
            assert_eq!(
                s.get_saved_bookmark(id).unwrap().summary_status,
                SummaryStatus::NotReached,
                "{same}"
            );
        }
    }

    #[test]
    fn a_tag_the_owner_moved_under_a_parent_is_reused_not_made_again() {
        let (mut s, _d) = open_temp();
        let b = s.save_link_at(T1, "https://a.example").unwrap();
        summarized(&mut s, T1, &b.base.id, &summary(&["rust"]));
        let rust = s.list_labels().unwrap()[0].clone();
        let parent = s.create_label_at(T1, None, "Languages").unwrap();
        s.move_label_at(T2, &rust.base.id, Some(&parent.base.id))
            .unwrap();
        let c = s.save_link_at(T2, "https://c.example").unwrap();
        let done = summarized(&mut s, T3, &c.base.id, &summary(&["Rust"]));
        assert_eq!(done.labels[0].id, rust.base.id);
        assert_eq!(s.list_labels().unwrap().len(), 2);
        // A top label of that name still wins over a child one.
        let top = s.create_label_at(T3, None, "rust").unwrap();
        let d = s.save_link_at(T3, "https://d.example").unwrap();
        let done = summarized(&mut s, T3, &d.base.id, &summary(&["rust"]));
        assert_eq!(done.labels[0].id, top.base.id);
    }

    #[test]
    fn the_item_path_keeps_the_site_and_the_summary_status_true() {
        let (mut s, _d) = open_temp();
        // Added with no summary: pending, with its site.
        let plain: Bookmark = s.add_at(T1, &bookmark("https://www.a.example/x")).unwrap();
        let card = s.get_saved_bookmark(&plain.base.id).unwrap();
        assert_eq!(card.site.as_deref(), Some("a.example"));
        assert_eq!(card.summary_status, SummaryStatus::Pending);
        // The owner writes a summary: done, so no AI run takes it over.
        let owned = BookmarkInput {
            url: "https://b.example/y".into(),
            summary: Some("My own summary.".into()),
            ..bookmark("https://b.example/y")
        };
        let b: Bookmark = s.update_at(T2, &plain.base.id, &owned).unwrap();
        let card = s.get_saved_bookmark(&b.base.id).unwrap();
        assert_eq!(card.site.as_deref(), Some("b.example"));
        assert_eq!(card.summary_status, SummaryStatus::Done);
        assert!(s.claim_bookmark_for_summary_at(T2, &b.base.id).is_err());
        // The summary removed: no longer done.
        let _: Bookmark = s
            .update_at(T3, &b.base.id, &bookmark("https://b.example/y"))
            .unwrap();
        let card = s.get_saved_bookmark(&b.base.id).unwrap();
        assert_eq!(card.summary_status, SummaryStatus::Pending);
        // Unreadable stays unreadable when only the title changes.
        s.set_bookmark_status_at(T3, &b.base.id, SummaryStatus::Unreadable)
            .unwrap();
        let titled = BookmarkInput {
            title: Some("B".into()),
            ..bookmark("https://b.example/y")
        };
        let _: Bookmark = s.update_at(T3, &b.base.id, &titled).unwrap();
        let card = s.get_saved_bookmark(&b.base.id).unwrap();
        assert_eq!(card.summary_status, SummaryStatus::Unreadable);
        // Added with a summary: done.
        let with = BookmarkInput {
            summary: Some("Text.".into()),
            ..bookmark("https://c.example")
        };
        let c: Bookmark = s.add_at(T3, &with).unwrap();
        let card = s.get_saved_bookmark(&c.base.id).unwrap();
        assert_eq!(card.summary_status, SummaryStatus::Done);
        assert_eq!(card.site.as_deref(), Some("c.example"));
    }

    #[test]
    fn a_saved_bookmark_serialises_in_camel_case_with_its_status() {
        let (mut s, _d) = open_temp();
        let b = s.save_link_at(T1, "https://a.example").unwrap();
        let json = serde_json::to_value(&b).unwrap();
        assert_eq!(json["summaryStatus"], "pending");
        assert_eq!(json["site"], "a.example");
        assert_eq!(json["reasonIsGuess"], false);
        assert!(json["tags"].as_array().unwrap().is_empty());
        assert!(json.get("createdAt").is_some());
    }

    // ---- The duplicate check (#28, LIB-02) ----

    /// Saves `url` and says whether it was a duplicate of `of` (a live bookmark's id).
    fn saved_again(s: &mut Storage, url: &str, of: &str) -> bool {
        match s.save_link_or_find_at(T2, url).unwrap() {
            LinkSave::Duplicate(b) => {
                assert_eq!(b.base.id, of, "{url}");
                true
            }
            LinkSave::New(..) => false,
        }
    }

    fn live_rows(s: &Storage) -> i64 {
        s.conn
            .query_row(
                "SELECT count(*) FROM bookmark WHERE deleted_at IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn duplicate_save_of_the_same_link_twice_gives_the_old_bookmark_and_adds_nothing() {
        let (mut s, _d) = open_temp();
        let LinkSave::New(first, _) = s.save_link_or_find_at(T1, "https://example.org/a").unwrap()
        else {
            panic!("the first save is new");
        };
        let LinkSave::Duplicate(second) =
            s.save_link_or_find_at(T2, "https://example.org/a").unwrap()
        else {
            panic!("the second save is a duplicate");
        };
        // The old bookmark as it is now: its id, its time and its claim are unchanged.
        assert_eq!(second, s.get_saved_bookmark(&first.base.id).unwrap());
        assert_eq!(second.base.created_at, T1);
        assert_eq!(live_rows(&s), 1);
    }

    #[test]
    fn duplicate_planted_links_are_caught_with_www_utm_fragment_slash_host_case_fbclid_and_gclid() {
        let (mut s, _d) = open_temp();
        let first = s.save_link_at(T1, "https://example.org/read/me").unwrap();
        let id = first.base.id.as_str();
        for same in [
            "https://www.example.org/read/me",
            "https://example.org/read/me?utm_source=news&utm_medium=mail",
            "https://example.org/read/me#section-2",
            "https://example.org/read/me/",
            "https://EXAMPLE.org/read/me",
            "https://example.org/read/me?fbclid=abc",
            "https://example.org/read/me?gclid=abc",
            "https://example.org./read/me",
            "https://example.org:443/read/me",
        ] {
            assert!(saved_again(&mut s, same, id), "{same} is not caught");
        }
        assert_eq!(live_rows(&s), 1);
    }

    #[test]
    fn duplicate_check_keeps_two_different_pages_the_path_case_and_other_query_parameters_apart() {
        let (mut s, _d) = open_temp();
        let first = s.save_link_at(T1, "https://example.org/Read?id=7").unwrap();
        let id = first.base.id.as_str();
        for other in [
            "https://example.org/read?id=7",
            "https://example.org/Read?id=8",
            "https://example.org/Read",
            "https://example.org/Other?id=7",
            "https://example.org/Read?id=7&page=2",
            "https://sub.example.org/Read?id=7",
        ] {
            assert!(!saved_again(&mut s, other, id), "{other} is a duplicate");
        }
        assert_eq!(live_rows(&s), 7);
    }

    #[test]
    fn duplicate_check_keeps_http_and_https_and_another_parameter_order_apart() {
        let (mut s, _d) = open_temp();
        let first = s.save_link_at(T1, "https://example.org/a?x=1&y=2").unwrap();
        for other in [
            "http://example.org/a?x=1&y=2",
            "https://example.org/a?y=2&x=1",
        ] {
            assert!(!saved_again(&mut s, other, &first.base.id), "{other}");
        }
    }

    #[test]
    fn duplicate_check_ignores_a_soft_deleted_bookmark_and_saves_the_link_again() {
        let (mut s, _d) = open_temp();
        let first = s.save_link_at(T1, "https://example.org/a").unwrap();
        s.delete_at::<Bookmark>(T2, &first.base.id).unwrap();
        let LinkSave::New(again, _) = s
            .save_link_or_find_at(T3, "https://www.example.org/a#x")
            .unwrap()
        else {
            panic!("a deleted bookmark must not block a new save");
        };
        assert_ne!(again.base.id, first.base.id);
        // The new one is now the live bookmark of the link.
        assert!(saved_again(&mut s, "https://example.org/a", &again.base.id));
    }

    #[test]
    fn duplicate_check_finds_the_oldest_when_old_duplicates_exist_and_keeps_them() {
        let (mut s, _d) = open_temp();
        // Two live rows with one key, as old data (before the check) can hold.
        let a = s.save_link_at(T1, "https://example.org/a").unwrap();
        s.conn
            .execute(
                "INSERT INTO bookmark (id, created_at, updated_at, url, compare_key)
                 VALUES ('dup-2', ?1, ?1, 'https://example.org/a#again', 'https://example.org/a')",
                [T2],
            )
            .unwrap();
        assert!(saved_again(&mut s, "https://example.org/a", &a.base.id));
        assert_eq!(live_rows(&s), 2);
    }

    #[test]
    fn duplicate_edit_to_a_link_already_saved_is_allowed_and_only_updates_the_key() {
        let (mut s, _d) = open_temp();
        let a = s.save_link_at(T1, "https://example.org/a").unwrap();
        let b = s.save_link_at(T2, "https://example.org/b").unwrap();
        let edited: Bookmark = s
            .update_at(T3, &b.base.id, &bookmark("https://www.example.org/a/#top"))
            .unwrap();
        assert_eq!(edited.url, "https://www.example.org/a/#top");
        assert_eq!(
            s.compare_key_of_bookmark(&b.base.id).unwrap().as_deref(),
            Some("https://example.org/a")
        );
        // Both rows stay live, and a save of the link finds the older one.
        assert_eq!(live_rows(&s), 2);
        assert!(saved_again(&mut s, "https://example.org/a", &a.base.id));
        // The key follows the edit: the old link is free again.
        assert!(!saved_again(&mut s, "https://example.org/b", &a.base.id));
    }

    #[test]
    fn duplicate_key_is_stored_by_a_save_and_by_the_generic_add() {
        let (mut s, _d) = open_temp();
        let saved = s
            .save_link_at(T1, "https://WWW.Example.org/a/?utm_x=1")
            .unwrap();
        let added: Bookmark = s.add_at(T1, &bookmark("https://example.org/c#f")).unwrap();
        assert_eq!(
            s.compare_key_of_bookmark(&saved.base.id)
                .unwrap()
                .as_deref(),
            Some("https://example.org/a")
        );
        assert_eq!(
            s.compare_key_of_bookmark(&added.base.id)
                .unwrap()
                .as_deref(),
            Some("https://example.org/c")
        );
        // A link added the generic way is found by a later save.
        assert!(saved_again(&mut s, "https://example.org/c", &added.base.id));
    }

    #[test]
    fn duplicate_saves_of_one_link_from_many_connections_keep_one_bookmark() {
        let (_s, dir) = open_temp();
        let path = dir.path().join("mnemo.db");
        let results: Vec<bool> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let path = path.clone();
                    scope.spawn(move || {
                        let mut s = Storage::open(&path).unwrap();
                        matches!(
                            s.save_link_or_find_at(T1, "https://example.org/race")
                                .unwrap(),
                            LinkSave::New(..)
                        )
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|new| **new).count(), 1);
        let s = Storage::open(&path).unwrap();
        assert_eq!(live_rows(&s), 1);
    }

    #[test]
    fn duplicate_open_fills_the_key_of_an_old_bookmark_so_a_save_of_its_link_is_caught() {
        let (s, dir) = open_temp();
        // A row from before migration 10: no key.
        s.conn
            .execute(
                "INSERT INTO bookmark (id, created_at, updated_at, url) VALUES ('old', ?1, ?1, 'https://www.example.org/old/')",
                [T1],
            )
            .unwrap();
        assert_eq!(s.compare_key_of_bookmark("old").unwrap(), None);
        drop(s);
        let mut s = Storage::open(&dir.path().join("mnemo.db")).unwrap();
        assert_eq!(
            s.compare_key_of_bookmark("old").unwrap().as_deref(),
            Some("https://example.org/old")
        );
        assert!(saved_again(&mut s, "https://example.org/old#x", "old"));
    }
    #[test]
    fn duplicate_lookup_is_one_indexed_query_on_the_compare_key_index() {
        let (s, _d) = open_temp();
        let plan: Vec<String> = {
            let mut st = s
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {FIND_BY_KEY_SQL}"))
                .unwrap();
            let rows = st
                .query_map(["https://example.org/a"], |r| r.get::<_, String>(3))
                .unwrap();
            rows.map(Result::unwrap).collect()
        };
        assert!(
            plan.iter().any(|d| d.contains("idx_bookmark_compare_key")),
            "the lookup does not use idx_bookmark_compare_key: {plan:?}"
        );
    }
}
