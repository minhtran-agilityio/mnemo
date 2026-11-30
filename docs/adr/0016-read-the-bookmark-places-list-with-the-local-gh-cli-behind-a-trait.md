---
ticket: 204
stage: implement
status: accepted
confidence: medium
decided_by: owner (decisions on #29, 2026-11-27); detail by claude (worker session for #204)
date: 2026-11-27
---

# 0016. Read the bookmark-places list with the local gh CLI, behind a trait

## Context

The owner keeps 52 links in a private GitHub repo (`links.jsonl`, one JSON object per line). Mnemo
must import them one way and read-only, and must never read or store a GitHub token (shared rule 4
is about the Claude token; the owner extended it to GitHub in the #29 decisions). The owner may
also have no GitHub, so a local `links.jsonl` file has to work with the same parser.

## Options

- Run the local `gh` CLI from the `system` module behind a trait, one `gh api` call (Recommended)
- Call the GitHub REST API from Rust with a token the owner pastes into Mnemo
- Clone the repo with `git` and read the file

## Decision

`system::bookmark_places::GhCli` runs one command: `gh api -H "Accept: application/vnd.github.raw+json"
repos/<repo>/contents/links.jsonl`. The trait `PlacesSource` hides it, so tests use a fake and a
script that stands in for `gh`. The call is read-only (no method, no field), has a timeout of 30
seconds (`ai::limits::PLACES_GH_TIMEOUT`) and a size cap of the import file limit (20 MB), and
runs through `ai::process::run_bounded` (process group kill, bounded output). `gh` holds the
sign-in; Mnemo never reads `GH_TOKEN`, `gh auth token` or `hosts.yml` (a static acceptance test
checks this). The repo name is a setting (`import_places_repo`), checked as `owner/name` before
`gh` starts, and the feature is off until it is saved. Each failure is one fixed line (not
installed, signed out, no access, timed out, too large, other); gh's own error text is read only to
tell the causes apart and is never kept, logged or shown. A local `links.jsonl` goes through the
same parser (`storage::bookmark_places`), picked by its name or by a first line that is a JSON object.
`gh` is found like `claude` is: on PATH, then in the usual install folders (Homebrew, `/usr/local/bin`,
`~/.local/bin`, shared with `ai::health::install_dirs`), because a Dock or Finder start has a short PATH.
Import stores exactly the list read at Check (kept in the import worker, used once), so a push to the
repo between Check and Import changes nothing the owner did not see.

## Why

`gh` already has the owner's sign-in, so Mnemo needs no token and no OAuth flow. One bounded call
is easy to test and to audit. The raw media type returns the file text, so no base64 code is needed.

## Consequences

- The Homebrew path on macOS from a Dock start is **Unverified** (no macOS machine here).
- The owner needs `gh` installed and signed in for the GitHub source; the file source needs nothing.
- **Unverified:** the texts gh prints for a missing repo (HTTP 404) and a refused one (HTTP 403).
  The signed-out text and exit status 4 were seen on gh 2.97.0 with no network. Nothing may call the
  owner's real repo from tests or from this ticket.
- The first read of a real repo may show a cause as "other" if gh words an error differently; the
  line then says gh could not read the file and offers the file source.

## How to reverse

Remove `system/bookmark_places.rs`, the `places` dependency of `ImportDeps` and the four commands.
The file source and the parser stay.
