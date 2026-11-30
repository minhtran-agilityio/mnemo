// Acceptance tests for #204 [LIB-03b] Import from the bookmark-places list.
// Run: MNEMO_NESTED=1 node --test --test-isolation=none tests/acceptance/lib-03b-bookmark-places.test.mjs
// Black box, from the ticket and the owner's "Confirmed decisions" (owner, 2026-11-27, on #29). Two parts:
// 1. Rust. The owner's check runs `cargo test --manifest-path src-tauri/Cargo.toml bookmark_places`. It must
//    exit 0, and each criterion is found by its words in the names (full paths) of the tests that passed in
//    that run. At 2977d0c no Rust test matched `bookmark_places`, so every passing test in the run is new.
//    Put the new tests in a module or under names that hold `bookmark_places`.
// 2. Static. Decision: "`gh` runs from a small reader in the `system` module behind a trait (tests use a fake):
//    one `gh api repos/<repo>/contents/links.jsonl` call, no token read or stored". The Rust core in
//    src-tauri/src must hold that call in its `system` module and must not read a GitHub token.
// Fixture (made-up records only, no private links) for the implementer's tests:
//   fixtures/lib-03b-links.jsonl: 9 lines in the bookmark-places shape (id, url, title, category, tags, note,
//     source, added, status):
//     5 records to import:
//       bp-001 category "AI/Skills", 2 tags, a note (reason, a guess), added 2025-03-14T09:30:00Z
//       bp-002 note "content unknown" (dropped: no reason), category "Tools"
//       bp-003 category "Dev/Rust" and 7 tags: past the limit of 6 with the category, extra tags dropped and counted
//       bp-004 category "AI/Agents" (reuses the label "AI" made for bp-001), empty note
//       bp-005 http (not https) link, no category, no note, no tags
//     4 lines skipped and counted: bp-006 bad JSON, bp-007 no url, bp-008 ftp url, bp-009 mailto url.
//   Every record also has `id`, `source` and `status`, which are not imported.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { join, dirname, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..', '..');
const p = (...a) => join(ROOT, ...a);
const CARGO_TOML = p('src-tauri', 'Cargo.toml');

// ================================================================ Rust: cargo test bookmark_places
const RUST = { timeout: 1200000 };
let gateRun = null;
function gate() {
  if (!gateRun) {
    const r = spawnSync('cargo', ['test', '--manifest-path', CARGO_TOML, 'bookmark_places'], { encoding: 'utf8', timeout: 580000, maxBuffer: 64 * 1024 * 1024 });
    const passed = [...(r.stdout || '').matchAll(/^test (\S+) \.\.\. ok$/gm)].map((m) => m[1]);
    gateRun = { status: r.status, signal: r.signal, out: `${r.stdout}\n${r.stderr}`, passed };
  }
  assert.notEqual(gateRun.signal, 'SIGTERM', 'cargo test bookmark_places did not finish (hang)');
  assert.equal(gateRun.status, 0, `cargo test --manifest-path src-tauri/Cargo.toml bookmark_places exit ${gateRun.status}:\n${gateRun.out.slice(-4000)}`);
  return gateRun.passed;
}
/** A test that passed in `cargo test bookmark_places` has a name that matches every check (regex or function). */
function proved(checks, what) {
  const pool = gate();
  const hit = (n) => checks.every((c) => (typeof c === 'function' ? c(n.toLowerCase()) : c.test(n.toLowerCase())));
  assert.ok(pool.some(hit), `no passing test in 'cargo test bookmark_places' checks ${what}. Passing tests: ${JSON.stringify(pool)}`);
}
const GH_FAIL_STOPS = /stop|before_any_change|no_change|nothing_(is_)?(saved|added|changed|imported|written)|adds_nothing|changes_nothing|untouched/;
const ONE_LINE = /one_line|single_line|reason|message/;

// AC1: "A `links.jsonl` file from bookmark-places imports with the mapping above. A test uses a fixture copy of
// real records (made-up content, no private links)."
test('AC1: a passing bookmark_places test imports a links.jsonl fixture of made-up records', RUST, () =>
  proved([/fixture|jsonl/, /import/], 'an import of a links.jsonl fixture'));
// Mapping: "`url` → `bookmark.url` (duplicate key from #28)", "`title` → `bookmark.title`".
test('AC1: a passing bookmark_places test maps url and title to the bookmark url and title', RUST, () =>
  proved([/url/, /title/], 'url and title mapped to the bookmark'));
// Mapping: "`added` → `created_at` (keep the real date)".
test('AC1: a passing bookmark_places test keeps the added date as created_at', RUST, () =>
  proved([/added|created_at|real_date|_date/], 'added kept as created_at'));
// Mapping: "`note` → `reason`, marked as a guess (`reason_is_guess = 1`)."
test('AC1: a passing bookmark_places test maps the note to a reason marked as a guess', RUST, () =>
  proved([/note|reason/, /guess/], 'the note as a reason marked as a guess'));
// Mapping: "Notes that say \"content unknown\" are dropped."
test('AC1: a passing bookmark_places test drops a note that says content unknown', RUST, () =>
  proved([/content_unknown/, /drop|no_reason|skip|ignor|without_reason|not_kept|empty/], 'a "content unknown" note dropped'));
// Mapping: "`category` (for example `AI/Skills`) → nested label `AI` › `Skills`".
test('AC1: a passing bookmark_places test turns a category A/B into the nested label A > B', RUST, () =>
  proved([/categor/, /nest|child|parent|slash|path|two_level|under/], 'a category A/B as a nested label'));
// Mapping: "... reuse a label with the same name". Decision: "reusing labels of the same name".
test('AC1: a passing bookmark_places test reuses a label with the same name', RUST, () =>
  proved([/reuse|existing|same_name|already/, /label|categor|tag/], 'a label of the same name reused'));
// Mapping: "`tags` → labels, as they are".
test('AC1: a passing bookmark_places test imports the tags as labels', RUST, () =>
  proved([/tag/, /label/], 'tags imported as labels'));
// Decision: "it counts toward the limit of 6, tags past the limit are dropped and counted."
test('AC1: a passing bookmark_places test counts the category toward the limit of 6 and drops and counts extra tags', RUST, () => {
  proved([/categor/, /limit|six|6|max/], 'the category counted toward the limit of 6');
  proved([/tag/, /limit|six|6|max|extra|past|over|too_many/, /drop|count/], 'tags past the limit dropped and counted');
});
// Mapping: "`status`, `id`, `source` are not imported."
test('AC1: a passing bookmark_places test does not import status, id or source', RUST, () =>
  proved([/status/, /id|source/, /not_import|ignor|drop|skip|not_kept|not_stored|not_saved/], 'status, id and source not imported'));

// AC2: "A bad JSON line, or a record with no `url` or a non-http(s) URL, is skipped and counted."
test('AC2: a passing bookmark_places test skips and counts a bad JSON line', RUST, () =>
  proved([/bad_json|invalid_json|broken_json|malformed|not_json|bad_line|json_error/, /skip|count/], 'a bad JSON line skipped and counted'));
test('AC2: a passing bookmark_places test skips and counts a record with no url', RUST, () =>
  proved([/no_url|missing_url|without_url|url_missing|empty_url/, /skip|count/], 'a record with no url skipped and counted'));
test('AC2: a passing bookmark_places test skips and counts a record with a non-http(s) url', RUST, () =>
  proved([/non_http|not_http|ftp|mailto|scheme|javascript|file_url|other_url/, /skip|count/], 'a non-http(s) url skipped and counted'));

// AC3: "Running the same `links.jsonl` import twice adds nothing the second time."
test('AC3: a passing bookmark_places test runs the same import twice and the second run adds nothing', RUST, () =>
  proved([/twice|second|again|repeat|rerun|re_run/, /nothing|no_new|adds_none|zero|0_added|none_added|no_dup|skip/], 'a second import adding nothing'));

// AC4: "If `gh` is missing, signed out, or has no access to the repo, the import stops before any change and
// shows one line with the reason."
test('AC4: a passing bookmark_places test stops before any change when gh is missing', RUST, () =>
  proved([/gh/, /missing|not_installed|not_found|absent|no_gh/, GH_FAIL_STOPS], 'gh missing stopping the import before any change'));
test('AC4: a passing bookmark_places test stops before any change when gh is signed out', RUST, () =>
  proved([/signed_out|not_signed_in|logged_out|not_logged_in|unauth|auth/, GH_FAIL_STOPS], 'gh signed out stopping the import before any change'));
test('AC4: a passing bookmark_places test stops before any change when gh has no access to the repo', RUST, () =>
  proved([/no_access|forbidden|denied|not_found|404|403|private|cannot_read|cant_read|unreachable/, /repo|access/, GH_FAIL_STOPS], 'gh with no access to the repo stopping the import before any change'));
test('AC4: a passing bookmark_places test shows one line with the reason when gh fails', RUST, () =>
  proved([/gh|repo/, ONE_LINE, /fail|missing|signed_out|no_access|error|stop/], 'one line with the reason when gh fails'));
// AC4: "The local-file import still works."
test('AC4: a passing bookmark_places test imports a local links.jsonl file while gh is not available', RUST, () =>
  proved([/local|file/, /gh|without|still|no_github|offline/], 'the local-file import working without gh'));

// AC5: "Imported tags, the category label and the note reason survive the AI summary."
// Decision: "Imported tags, category and reason are kept when the AI summary is written; the AI adds only the
// summary (and tags up to 6)."
const AFTER_SUMMARY = /summar/;
const KEPT = /surviv|kept|keep|stay|unchanged|not_overwrit|not_replac|preserv/;
test('AC5: a passing bookmark_places test keeps the imported tags after the AI summary', RUST, () =>
  proved([AFTER_SUMMARY, KEPT, /tag|label/], 'imported tags kept after the AI summary'));
test('AC5: a passing bookmark_places test keeps the category label after the AI summary', RUST, () =>
  proved([AFTER_SUMMARY, KEPT, /categor/], 'the category label kept after the AI summary'));
test('AC5: a passing bookmark_places test keeps the note reason after the AI summary', RUST, () =>
  proved([AFTER_SUMMARY, KEPT, /reason|note/], 'the note reason kept after the AI summary'));
// Decision: "the AI adds only the summary (and tags up to 6)."
test('AC5: a passing bookmark_places test lets the AI add tags only up to 6 next to the imported ones', RUST, () =>
  proved([/(^|_|:)ai(_|:|$)|summar/, /tag/, /limit|six|6|up_to|max/], 'AI tags added only up to 6'));

// Decision: "The repo name is a setting; the feature is off by default."
test('Decision: a passing bookmark_places test shows the repo import is off by default until the repo name is set', RUST, () =>
  proved([/off|disabled|default|not_set|unset|no_repo|empty/, /setting|repo/], 'the repo import off by default'));
// Decision: "one `gh api repos/<repo>/contents/links.jsonl` call, ... a timeout".
test('Decision: a passing bookmark_places test stops a gh call that runs past its timeout', RUST, () =>
  proved([/timeout|time_out|timed_out|hang|too_long|slow/], 'the gh call timeout'));
test('Decision: a passing bookmark_places test makes one gh api repos/<repo>/contents/links.jsonl call', RUST, () =>
  proved([/gh|reader|api/, /one_call|single_call|once|contents|args|command/], 'one gh api contents call'));

// ================================================================ Static: the gh reader and no token
function files(dir, ext) {
  if (!existsSync(dir)) return [];
  const out = [];
  for (const n of readdirSync(dir)) {
    const f = join(dir, n);
    if (statSync(f).isDirectory()) out.push(...files(f, ext));
    else if (ext.test(n)) out.push(f);
  }
  return out;
}

// Decision: "`gh` runs from a small reader in the `system` module ...: one `gh api
// repos/<repo>/contents/links.jsonl` call". The core's modules are `storage/`, `ai/`, `scheduler/`, `system/`
// (.claude/rules/backend.md).
test('Decision: the gh call for contents/links.jsonl lives in the system module of the Rust core', () => {
  const sys = files(p('src-tauri', 'src', 'system'), /\.rs$/);
  const holders = sys.filter((f) => /contents\/links\.jsonl/.test(readFileSync(f, 'utf8')));
  assert.ok(holders.length > 0, `no file in src-tauri/src/system holds the gh api call for contents/links.jsonl (looked at ${sys.length} files)`);
  const elsewhere = files(p('src-tauri', 'src'), /\.rs$/)
    .filter((f) => !f.startsWith(p('src-tauri', 'src', 'system')))
    .filter((f) => /Command::new\(\s*"gh"\s*\)/.test(readFileSync(f, 'utf8')));
  assert.deepEqual(elsewhere.map((f) => relative(ROOT, f)), [], 'gh is started outside the system module');
});

// Ticket: "Mnemo never reads or stores a GitHub token." Decision: "no token read or stored".
// Together with the test above, this fails until the gh reader exists, and then fails if the reader reads a token.
test('AC4: the gh reader exists and no code of the app reads or stores a GitHub token', () => {
  const sys = files(p('src-tauri', 'src', 'system'), /\.rs$/);
  assert.ok(sys.some((f) => /contents\/links\.jsonl/.test(readFileSync(f, 'utf8'))), 'the gh reader is missing in src-tauri/src/system');
  const READS = [
    /var(_os)?\(\s*"(GH_TOKEN|GITHUB_TOKEN|GH_ENTERPRISE_TOKEN|GITHUB_ENTERPRISE_TOKEN)"\s*\)/,
    /"auth"\s*,\s*"token"/,
    /gh auth token/,
    /hosts\.yml/,
    /oauth_token/,
  ];
  const app = [...files(p('src-tauri', 'src'), /\.rs$/), ...files(p('ui', 'src'), /\.(ts|tsx|js|mjs)$/)];
  const hits = [];
  for (const f of app) {
    const text = readFileSync(f, 'utf8');
    for (const re of READS) if (re.test(text)) hits.push(`${relative(ROOT, f)}: ${re}`);
  }
  assert.deepEqual(hits, [], 'app code reads a GitHub token');
});
