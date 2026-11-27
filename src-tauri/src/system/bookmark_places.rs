// The bookmark-places list through the owner's local `gh` CLI (#204, LIB-03b). One read-only call,
// `gh api repos/<repo>/contents/links.jsonl`, with a timeout and a size cap. Mnemo never reads or
// stores a GitHub token: `gh` holds its own sign-in, and this file never looks at the environment
// or at gh's config files. Nothing is written to the repo. The reader sits behind a trait so tests
// use a fake; the app uses `GhCli`.
//
// Every failure is one short line the owner can read (rule 1, honest failure). The text of gh's
// error output is only read to tell the three known causes apart; it is never kept, logged or
// shown, because it can hold account data.
//
// The text gh prints when it is signed out and its exit status (4) were seen on gh 2.97.0. The
// texts of a missing repo (HTTP 404) and of a refused one (HTTP 403) are **Unverified**: nothing
// may call the owner's real repo from tests, so they come from GitHub's documented status codes.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::ai::health::{install_dirs, is_executable};
use crate::ai::limits::{IMPORT_MAX_FILE_BYTES, PLACES_GH_TIMEOUT};
use crate::ai::process::{complete_text, run_bounded, Limits, ProcessError};

/// What a call to gh can leave the owner with. `message` is the one line the screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhProblem {
    /// The repo name is not `owner/name`.
    BadRepo,
    /// `gh` is not installed (or not found on the path).
    Missing,
    /// `gh` is installed but not signed in.
    SignedOut,
    /// The repo or the file does not exist for this account, or the account may not read it.
    NoAccess,
    /// The call ran past its timeout and was stopped.
    TimedOut,
    /// The answer was larger than an import file may be.
    TooLarge,
    /// Any other failure of the call, or an answer that is not text.
    Failed,
}

impl GhProblem {
    /// One line, with the reason and what to do. Safe to show.
    pub fn message(self) -> &'static str {
        match self {
            GhProblem::BadRepo => {
                "The repo name must look like owner/name, for example example-owner/example-links."
            }
            GhProblem::Missing => {
                "The gh command is not installed, so Mnemo cannot read the list from GitHub. Install gh, or pick a links.jsonl file instead."
            }
            GhProblem::SignedOut => {
                "gh is not signed in to GitHub. Run gh auth login in a terminal, or pick a links.jsonl file instead."
            }
            GhProblem::NoAccess => {
                "gh cannot read links.jsonl in that repo: it is not found, or this GitHub account has no access to it."
            }
            GhProblem::TimedOut => {
                "GitHub did not answer in time. Check your connection and try again."
            }
            GhProblem::TooLarge => {
                "links.jsonl in that repo is larger than an import file may be. Split it into smaller files."
            }
            GhProblem::Failed => {
                "gh could not read links.jsonl. Try again, or pick a links.jsonl file instead."
            }
        }
    }
}

/// Where the text of `links.jsonl` comes from. The app uses `GhCli`; tests use a fake.
pub trait PlacesSource: Send + Sync {
    /// The text of `links.jsonl` in `repo` (`owner/name`). Read-only.
    fn read(&self, repo: &str) -> Result<String, GhProblem>;
}

/// The most characters of one half of a repo name. GitHub's own limit is 100.
const MAX_PART_CHARS: usize = 100;

/// The repo name as it is stored and passed to gh: trimmed, `owner/name`, each half 1 to 100
/// characters of letters, digits, `.`, `_` or `-`, and neither half `.` or `..`. Anything else is
/// refused before gh is started, so the name can never change the path of the call.
pub fn checked_repo(repo: &str) -> Result<String, GhProblem> {
    let repo = repo.trim();
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(GhProblem::BadRepo);
    };
    let good = |p: &str| {
        !p.is_empty()
            && p.chars().count() <= MAX_PART_CHARS
            && p != "."
            && p != ".."
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    if good(owner) && good(name) {
        Ok(repo.to_string())
    } else {
        Err(GhProblem::BadRepo)
    }
}

/// The arguments of the one gh call for `repo`. The raw media type makes GitHub answer with the
/// file's text, not JSON with base64 in it.
fn gh_args(repo: &str) -> Vec<String> {
    vec![
        "api".to_string(),
        "-H".to_string(),
        "Accept: application/vnd.github.raw+json".to_string(),
        format!("repos/{repo}/contents/links.jsonl"),
    ]
}

/// Tells the three known causes apart from the start of gh's error output. The output itself is
/// dropped by the caller.
fn classify(stderr: &[u8]) -> GhProblem {
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    if text.contains("gh auth login")
        || text.contains("not logged in")
        || text.contains("http 401")
        || text.contains("bad credentials")
    {
        GhProblem::SignedOut
    } else if text.contains("http 404")
        || text.contains("http 403")
        || text.contains("not found")
        || text.contains("resource not accessible")
    {
        GhProblem::NoAccess
    } else {
        GhProblem::Failed
    }
}

/// Where `gh` is looked for: in these folders in order, or at one fixed path (a test names a
/// script).
enum Program {
    InDirs(Vec<PathBuf>),
    #[cfg(test)]
    At(PathBuf),
}

/// The first executable `gh` in `dirs` (absolute folders only), in order.
fn locate_gh(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .filter(|d| d.is_absolute())
        .map(|d| d.join("gh"))
        .find(|p| is_executable(p))
}

/// Runs the local `gh`.
pub struct GhCli {
    program: Program,
    timeout: Duration,
    max_bytes: u64,
}

impl GhCli {
    /// The `gh` on PATH, then in the usual install folders (Homebrew, `/usr/local/bin`,
    /// `~/.local/bin`), as the `claude` program is found: a Dock or launcher start has a short
    /// PATH. The timeout and the size cap come from the config module.
    pub fn new() -> Self {
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        dirs.extend(install_dirs(std::env::var_os("HOME")));
        GhCli {
            program: Program::InDirs(dirs),
            timeout: PLACES_GH_TIMEOUT,
            max_bytes: IMPORT_MAX_FILE_BYTES,
        }
    }

    #[cfg(test)]
    fn with(program: PathBuf, timeout: Duration, max_bytes: u64) -> Self {
        GhCli {
            program: Program::At(program),
            timeout,
            max_bytes,
        }
    }

    /// The program to start, or `None` when `gh` is not installed.
    fn program(&self) -> Option<PathBuf> {
        match &self.program {
            Program::InDirs(dirs) => locate_gh(dirs),
            #[cfg(test)]
            Program::At(p) => Some(p.clone()),
        }
    }
}

impl Default for GhCli {
    fn default() -> Self {
        Self::new()
    }
}

impl PlacesSource for GhCli {
    fn read(&self, repo: &str) -> Result<String, GhProblem> {
        let repo = checked_repo(repo)?;
        let program = self.program().ok_or(GhProblem::Missing)?;
        let mut command = Command::new(program);
        // gh never asks a question or checks for updates: nobody could answer, and the call must
        // end by itself. The environment is otherwise gh's own; Mnemo reads none of it.
        command
            .args(gh_args(&repo))
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1")
            .env_remove("GH_DEBUG")
            .stdin(Stdio::null());
        let out = run_bounded(
            command,
            Limits {
                timeout: self.timeout,
                // One byte past the cap tells a file that is too large from one at the cap.
                max_output: self.max_bytes + 1,
                drain: Duration::from_millis(500),
            },
        )
        .map_err(|e| {
            log::info!("the gh call for the bookmark-places list failed: {e}");
            match e {
                ProcessError::Spawn => GhProblem::Missing,
                ProcessError::Timeout => GhProblem::TimedOut,
                ProcessError::TooLarge => GhProblem::TooLarge,
                ProcessError::Read | ProcessError::Cancelled => GhProblem::Failed,
            }
        })?;
        if !out.status.success() {
            let problem = classify(&out.stderr);
            log::info!("the gh call for the bookmark-places list ended with {problem:?}");
            return Err(problem);
        }
        complete_text(out.stdout, out.finished, self.max_bytes + 1).map_err(|()| GhProblem::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// A script that stands in for gh: it writes `body` to stdout and `err` to stderr, then exits
    /// with `code`. It also writes its arguments, one per line, to `args.txt` beside it.
    fn fake_gh(dir: &std::path::Path, body: &str, err: &str, code: i32, pre: &str) -> PathBuf {
        let path = dir.join("gh");
        let script = format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\n{pre}\nprintf '%s' '{body}'\nprintf '%s' '{err}' >&2\nexit {code}\n",
            dir.join("args.txt").display()
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mnemo-places-gh-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn is_in(dir: &Path, found: &Option<PathBuf>) -> bool {
        found.as_deref() == Some(dir.join("gh").as_path())
    }

    fn cli(program: PathBuf) -> GhCli {
        GhCli::with(program, Duration::from_secs(10), 1024)
    }

    #[test]
    fn bookmark_places_gh_reader_makes_one_api_contents_call_and_gives_the_text() {
        let dir = temp();
        let gh = fake_gh(&dir, "line one\n", "", 0, "");
        let text = cli(gh).read("example-owner/example-links").unwrap();
        assert_eq!(text, "line one\n");
        let args = fs::read_to_string(dir.join("args.txt")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "api",
                "-H",
                "Accept: application/vnd.github.raw+json",
                "repos/example-owner/example-links/contents/links.jsonl"
            ],
            "one gh api call, read-only (no method, no field)"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bookmark_places_gh_missing_is_reported_as_not_installed_in_one_line() {
        let dir = temp();
        let none = dir.join("no-such-gh");
        assert_eq!(
            cli(none).read("example-owner/example-links"),
            Err(GhProblem::Missing)
        );
        let line = GhProblem::Missing.message();
        assert!(!line.contains('\n') && line.contains("not installed"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bookmark_places_gh_signed_out_is_reported_as_signed_out() {
        let dir = temp();
        let gh = fake_gh(
            &dir,
            "",
            "To get started with GitHub CLI, please run:  gh auth login",
            4,
            "",
        );
        assert_eq!(
            cli(gh).read("example-owner/example-links"),
            Err(GhProblem::SignedOut)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bookmark_places_gh_no_access_to_the_repo_covers_404_and_403() {
        for err in ["gh: Not Found (HTTP 404)", "gh: Forbidden (HTTP 403)"] {
            let dir = temp();
            let gh = fake_gh(&dir, "", err, 1, "");
            assert_eq!(
                cli(gh).read("example-owner/example-links"),
                Err(GhProblem::NoAccess),
                "{err}"
            );
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn bookmark_places_gh_other_failure_is_one_line_and_never_shows_the_output() {
        let dir = temp();
        let gh = fake_gh(&dir, "", "secret ghp_abc123 something broke", 1, "");
        let problem = cli(gh).read("example-owner/example-links").unwrap_err();
        assert_eq!(problem, GhProblem::Failed);
        assert!(!problem.message().contains("ghp_") && !problem.message().contains('\n'));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bookmark_places_gh_call_past_its_timeout_is_stopped() {
        let dir = temp();
        let gh = fake_gh(&dir, "late", "", 0, "sleep 30");
        let started = std::time::Instant::now();
        let slow = GhCli::with(gh, Duration::from_millis(300), 1024);
        assert_eq!(
            slow.read("example-owner/example-links"),
            Err(GhProblem::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bookmark_places_gh_answer_larger_than_the_cap_is_too_large() {
        let dir = temp();
        let big = "x".repeat(2000);
        let gh = fake_gh(&dir, &big, "", 0, "");
        assert_eq!(
            cli(gh).read("example-owner/example-links"),
            Err(GhProblem::TooLarge)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bookmark_places_repo_name_must_be_owner_slash_name_before_gh_is_started() {
        assert_eq!(
            checked_repo(" example-owner/example-links "),
            Ok("example-owner/example-links".to_string())
        );
        for bad in [
            "", "owner", "a/b/c", "../x", "a/..", "a/b c", "a/b?x=1", "a\nb/c", "/b", "a/",
        ] {
            assert_eq!(checked_repo(bad), Err(GhProblem::BadRepo), "{bad:?}");
        }
        // A leading dash cannot be read by gh as a flag: the argument starts with "repos/".
        assert!(checked_repo("-f/x").is_ok());
        // A bad name never starts gh: the program here does not exist, yet the problem is BadRepo.
        let dir = temp();
        assert_eq!(
            cli(dir.join("none")).read("not a repo"),
            Err(GhProblem::BadRepo)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bookmark_places_gh_is_found_in_path_order_then_the_install_folders() {
        let (a, b, c) = (temp(), temp(), temp());
        let put = |dir: &Path, mode: u32| {
            let f = dir.join("gh");
            fs::write(&f, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&f, fs::Permissions::from_mode(mode)).unwrap();
        };
        // The first folder holds a gh that cannot run: it is passed over.
        put(&a, 0o644);
        put(&b, 0o755);
        put(&c, 0o755);
        let dirs = vec![
            a.clone(),
            PathBuf::from("relative/dir"),
            b.clone(),
            c.clone(),
        ];
        let found = locate_gh(&dirs);
        assert!(is_in(&b, &found), "{found:?}");
        // PATH folders come before the install folders (the order `new` builds).
        let found = locate_gh(&[c.clone(), b.clone()]);
        assert!(is_in(&c, &found));
        assert_eq!(locate_gh(&[a.clone(), temp()]), None);
        assert_eq!(locate_gh(&[]), None);
        for d in [a, b, c] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn bookmark_places_gh_reader_looks_in_the_usual_install_folders_after_path() {
        // A Dock or Finder start has a short PATH: the Homebrew and local folders are searched too.
        let GhCli {
            program: Program::InDirs(dirs),
            ..
        } = GhCli::new()
        else {
            panic!("the app reader searches folders")
        };
        let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        let n = path_dirs.len();
        // Every PATH folder comes first, then the install folders.
        assert_eq!(&dirs[..n], &path_dirs[..]);
        for install in ["/opt/homebrew/bin", "/usr/local/bin"] {
            assert!(
                dirs[n..].iter().any(|d| d == Path::new(install)),
                "{install}"
            );
        }
    }
}
