//! Recovering a lane's diff for `review-policy --lane`'s risk
//! classification (card `20260930-b-eb20d3`), including a merged or
//! reclaimed lane's tip (card `20261015-fixer-ea95a9`), and for the
//! `dispatch --dry-run` reviewer card's own diff metadata (card
//! `20261102-b-82436e`) — port of Python's `worktrees.lane_diff` /
//! `worktrees._merged_lane_tip` (`multiverse/worktrees.py`). `LaneDiff`
//! now carries Python's full shape — `base`, `stat_text`, `truncated`,
//! alongside `touched_files`/`body_text` — rather than only the subset
//! `mv_cli::commands::review_policy::format_lane_risk` needed before this
//! card; that caller still only reads `touched_files`/`body_text`, via
//! [`crate::risk_paths::risk_areas_touched`].
//!
//! This task's write scope is `mv-cli/src/commands/review_policy.rs`,
//! `mv-cli/src/commands/dispatch.rs`, and the `mv-engine` code they call —
//! not `mv-state`, whose own `worktrees::lane_touched_files` already
//! covers the live-branch case and explicitly defers merged-lane recovery
//! as a separate, larger port (see that function's own doc comment).
//! Rather than edit `mv-state`, this module duplicates its minimal
//! branch/base-ref git plumbing and extends it with merged-lane tip
//! recovery: the `refs/multiverse/merged/<task>` ref written by
//! `worktrees --merge`, then a merge-commit subject search (both
//! `Merge lane <task-id>` and the older `Merge branch '<branch>'`
//! form), then a `Task:` trailer fallback.

use std::path::Path;
use std::process::Command;

/// Why [`lane_diff`]/[`fix_round_commits`] could not resolve a lane.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LaneDiffError {
    /// `task_id` names no branch this repo can diff, and no merged-lane
    /// tip recovers one either — either it was never dispatched as a
    /// writer, or its lane's branch is gone with nothing left to recover.
    #[error(
        "{task_id:?} has no branch to diff against — it may never have been \
         dispatched as a writer, or its lane was already reclaimed"
    )]
    NoLaneDiff { task_id: String },
    /// Both ends of the lane resolved but git could not list what changed
    /// between them. Never reported as a lane that touched nothing: that
    /// would classify a risky lane as low risk.
    #[error("could not list the files {task_id:?} changed: git diff {range} failed")]
    ChangedFilesUnreadable { task_id: String, range: String },
    /// Git could not read a commit or range the review needs. Never
    /// reported as an empty diff: a reviewer would approve it unseen.
    #[error("could not read what changed in {range}: git failed")]
    DiffUnreadable { range: String },
    /// A `--commits` value (or a fix-round sha) this repo cannot resolve.
    #[error("{commit:?} does not name a commit in this repository")]
    UnknownCommit { commit: String },
}

/// Port of Python's `worktrees.LaneDiff` — see this module's doc comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneDiff {
    /// The commit this diff is measured from, as `git rev-parse --short`
    /// renders it — a short sha, for a brief a human might also read, even
    /// when `base` resolved from a ref name (`refs/multiverse/base/<task>`)
    /// rather than a bare sha.
    pub base: String,
    /// `git diff --stat`'s own output, never truncated — it is already a
    /// one-line-per-file summary, not the thing `max_lines` caps.
    pub stat_text: String,
    pub touched_files: Vec<String>,
    /// The unified diff, truncated to at most `max_lines` lines.
    pub body_text: String,
    /// Whether `body_text` is missing lines the real diff had.
    pub truncated: bool,
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `git diff` as a reviewer needs it, whatever the user's own git config
/// says: no external diff tool, no colour codes, and every path taken as a
/// file name rather than a pathspec pattern.
fn git_diff(root: &Path, args: &[&str]) -> Option<String> {
    let mut full = vec!["--literal-pathspecs", "diff", "--no-ext-diff", "--no-color"];
    full.extend(args);
    git(root, &full)
}

/// The full sha `revision` names.
fn resolve_commit(root: &Path, revision: &str) -> Option<String> {
    git(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{revision}^{{commit}}"),
        ],
    )
    .map(|sha| sha.trim().to_owned())
    .filter(|sha| !sha.is_empty())
}

/// The paths in `-z --name-only` output, which git never quotes.
fn nul_separated_paths(output: &str) -> impl Iterator<Item = String> + '_ {
    output
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
}

fn ref_exists(root: &Path, reference: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--verify", "--quiet", reference])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Recovers a lane's last commit once its own branch is gone, searching
/// `HEAD`'s own history only (never `--all` — a ref this lane's commits
/// never actually merged into isn't this lane's history just because some
/// commit on it happens to match).
///
/// 1. `refs/multiverse/merged/<task_id>`, written by `worktrees --merge`
///    on every successful landing (ff or no-ff). Checked first because an
///    ff landing leaves no merge commit for the subject search below.
/// 2. The merge that brought it in, if there is one: a merge commit on
///    `HEAD` whose *subject* is exactly `"Merge lane <task_id>"` (the
///    current `worktrees --merge` message) or git's own default for
///    merging `branch` — `"Merge branch '<branch>'"` — each optionally
///    followed by `" into <x>"`. Compared against the whole subject, never
///    grepped as a substring (a substring match on the branch name alone
///    would also catch a merge of some other branch whose name contains
///    it). Its second parent is, by how a merge commit is built, the
///    branch tip as it stood at merge time — still live in the object
///    database as long as the merge commit itself is reachable, even
///    though no ref points at it directly any more. Both subjects are
///    accepted so history readers keep reading old on-disk forms.
/// 3. A lane that landed by fast-forward or cherry-pick and has no merged
///    ref leaves no such merge — a fast-forward just moves the branch
///    pointer, and a cherry-pick never creates one. Every writer lane is
///    told to stamp its own commits with a `Task: <task_id>` trailer, so
///    the newest `HEAD`-reachable commit carrying that exact line (a
///    fixed-string match against the whole line, not a substring search)
///    stands in as the tip instead — skipping any commit whose subject is
///    a `git revert` of another commit (`Revert "..."`): a revert on
///    `HEAD` carries the original's trailers right along with it, and is
///    the one commit that must never be mistaken for the lane tip it
///    undoes.
fn merged_lane_tip(root: &Path, task_id: &str, branch: &str) -> Option<String> {
    let merged_ref = format!("refs/multiverse/merged/{task_id}");
    if ref_exists(root, &merged_ref) {
        if let Some(tip) = git(root, &["rev-parse", "--verify", "--quiet", &merged_ref]) {
            let tip = tip.trim();
            if !tip.is_empty() {
                return Some(tip.to_owned());
            }
        }
    }

    let new_subject = format!("Merge lane {task_id}");
    let new_subject_into = format!("{new_subject} into ");
    let merge_subject = format!("Merge branch '{branch}'");
    let merge_subject_into = format!("{merge_subject} into ");
    let merges = git(root, &["log", "HEAD", "--merges", "--format=%H%x1f%s"])?;
    for line in merges.lines() {
        let Some((sha, subject)) = line.split_once('\u{1f}') else {
            continue;
        };
        if subject == new_subject
            || subject.starts_with(&new_subject_into)
            || subject == merge_subject
            || subject.starts_with(&merge_subject_into)
        {
            let tip = git(
                root,
                &["rev-parse", "--verify", "--quiet", &format!("{sha}^2")],
            )?;
            let tip = tip.trim();
            return (!tip.is_empty()).then(|| tip.to_owned());
        }
    }

    let needle = format!("Task: {task_id}");
    let log = git(root, &["log", "HEAD", "--format=%H%x1f%B%x1e"])?;
    for record in log.split('\u{1e}') {
        let record = record.trim_matches('\n');
        if record.is_empty() {
            continue;
        }
        let Some((sha, body)) = record.split_once('\u{1f}') else {
            continue;
        };
        let subject = body.lines().next().unwrap_or("");
        if subject.starts_with("Revert \"") {
            continue;
        }
        if body.lines().any(|line| line == needle) {
            return Some(sha.to_owned());
        }
    }
    None
}

/// `task_id`'s lane, diffed against its own cut point — the base/tip
/// resolution half of Python's `worktrees.lane_diff`. Reads directly off
/// the branch and the recorded base ref (`refs/multiverse/base/<task_id>`),
/// same as [`mv_state::worktrees::lane_touched_files`]; unlike that
/// function, this one also falls back to `merged_lane_tip` once the
/// branch itself is gone, so a lane `--prune` already reclaimed because it
/// landed cleanly still classifies instead of refusing outright. Still
/// refuses if either half is unavailable — no recorded base, or neither
/// recovery path finds a tip — same as a lane that was never dispatched as
/// a writer.
///
/// `max_lines` truncates `body_text` to at most that many lines, same cap
/// `[review_policy].max_diff_lines` already applies to the no-`--lane`
/// report's own diff reading.
pub fn lane_diff(root: &Path, task_id: &str, max_lines: u32) -> Result<LaneDiff, LaneDiffError> {
    let no_lane_diff = || LaneDiffError::NoLaneDiff {
        task_id: task_id.to_owned(),
    };
    let branch = mv_state::worktrees::branch_name(task_id).map_err(|_| no_lane_diff())?;
    let branch_ref = format!("refs/heads/{branch}");
    let base_ref = format!("refs/multiverse/base/{task_id}");
    let base_recorded = ref_exists(root, &base_ref);

    let (base, tip) = if ref_exists(root, &branch_ref) {
        let base = if base_recorded {
            base_ref
        } else {
            git(root, &["merge-base", "HEAD", &branch])
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "HEAD".to_owned())
        };
        (base, branch.clone())
    } else {
        if !base_recorded {
            return Err(no_lane_diff());
        }
        let tip = merged_lane_tip(root, task_id, &branch).ok_or_else(no_lane_diff)?;
        (base_ref, tip)
    };

    let range = format!("{base}..{tip}");
    // `--no-renames` lists a renamed file's old name as well as its new one.
    let names =
        git_diff(root, &["--name-only", "--no-renames", "-z", &range]).ok_or_else(|| {
            LaneDiffError::ChangedFilesUnreadable {
                task_id: task_id.to_owned(),
                range: range.clone(),
            }
        })?;
    let touched_files = nul_separated_paths(&names).collect();
    let unreadable = || LaneDiffError::DiffUnreadable {
        range: range.clone(),
    };
    let stat_text = git_diff(root, &["--stat", &range])
        .ok_or_else(unreadable)?
        .trim()
        .to_owned();
    let body_full = git_diff(root, &[&range]).ok_or_else(unreadable)?;
    let body_lines: Vec<&str> = body_full.lines().collect();
    let truncated = body_lines.len() > max_lines as usize;
    let body_text = body_lines[..body_lines.len().min(max_lines as usize)].join("\n");

    let base_display = git(root, &["rev-parse", "--short", &base])
        .map(|s| s.trim().to_owned())
        .unwrap_or(base);

    Ok(LaneDiff {
        base: base_display,
        stat_text,
        touched_files,
        body_text,
        truncated,
    })
}

/// Every path any of `commits` touches, sorted and de-duplicated — port of
/// Python's `worktrees._touched_paths_for_commits` (`worktrees.py:1089-1095`).
fn touched_paths_for_commits(
    root: &Path,
    commits: &[String],
) -> Result<Vec<String>, LaneDiffError> {
    let mut paths: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for sha in commits {
        let output = git(
            root,
            &[
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "--no-renames",
                "-z",
                "-r",
                sha.as_str(),
            ],
        )
        .ok_or_else(|| LaneDiffError::DiffUnreadable { range: sha.clone() })?;
        paths.extend(nul_separated_paths(&output));
    }
    Ok(paths.into_iter().collect())
}

/// The diff for exactly `commits` — a fix round's own commits
/// ([`fix_round_commits`]), or an explicit `--commits sha...` override
/// (`mv_cli::commands::dispatch`'s `RealDispatchStore::review_scope`) —
/// restricted to the paths those commits actually touch. Port of Python's
/// `worktrees.commit_set_diff` (`worktrees.py:1098-1154`).
///
/// Built as `git diff <first's parent>..<last> -- <touched paths>` rather
/// than a plain `since..branch` range: the point of naming an exact commit
/// set is to leave out whatever else happened on the branch in between (a
/// `git merge main` brought in to resolve a conflict, say), and restricting
/// the diff to only the files these commits touched is what keeps an
/// unrelated merge's own changes to other files from sweeping back in.
///
/// `commits` is trusted to be given oldest-first, on the lane's own
/// branch — the caller is responsible for that ordering; this does not
/// re-sort or validate it. A root commit (no `commits[0]^`) or an empty
/// touched set falls back to `commits[0]` itself / an empty diff, same as
/// Python. Unlike Python, a commit this repo does not have, or a diff git
/// cannot produce, is an error: an empty diff there would read as "nothing
/// changed".
pub fn commit_set_diff(
    root: &Path,
    commits: &[String],
    max_lines: u32,
) -> Result<LaneDiff, LaneDiffError> {
    if commits.is_empty() {
        return Ok(LaneDiff {
            base: "(none)".to_string(),
            stat_text: String::new(),
            touched_files: Vec::new(),
            body_text: String::new(),
            truncated: false,
        });
    }

    let commits = commits
        .iter()
        .map(|commit| {
            resolve_commit(root, commit).ok_or_else(|| LaneDiffError::UnknownCommit {
                commit: commit.clone(),
            })
        })
        .collect::<Result<Vec<String>, _>>()?;
    let touched = touched_paths_for_commits(root, &commits)?;
    let since =
        resolve_commit(root, &format!("{}^", commits[0])).unwrap_or_else(|| commits[0].clone());
    let until = &commits[commits.len() - 1];

    let (stat_text, body_text, truncated) = if touched.is_empty() {
        (String::new(), String::new(), false)
    } else {
        let unreadable = || LaneDiffError::DiffUnreadable {
            range: format!("{since}..{until}"),
        };
        let mut stat_args = vec!["--stat", since.as_str(), until.as_str(), "--"];
        stat_args.extend(touched.iter().map(String::as_str));
        let stat_text = git_diff(root, &stat_args)
            .ok_or_else(unreadable)?
            .trim()
            .to_owned();

        let mut diff_args = vec![since.as_str(), until.as_str(), "--"];
        diff_args.extend(touched.iter().map(String::as_str));
        let body_full = git_diff(root, &diff_args).ok_or_else(unreadable)?;
        let body_lines: Vec<&str> = body_full.lines().collect();
        let truncated = body_lines.len() > max_lines as usize;
        let body_text = body_lines[..body_lines.len().min(max_lines as usize)].join("\n");
        (stat_text, body_text, truncated)
    };

    let base_display = git(root, &["rev-parse", "--short", &since])
        .map(|s| s.trim().to_owned())
        .unwrap_or(since);

    Ok(LaneDiff {
        base: base_display,
        stat_text,
        touched_files: touched,
        body_text,
        truncated,
    })
}

/// `task_id`'s own commits after `since`, oldest first, excluding merges —
/// what [`commit_set_diff`] needs to build the auto-detected fix-round
/// diff. Port of Python's `worktrees.fix_round_commits` (`worktrees.py:1157-1180`).
///
/// `--first-parent` walks only the lane's own mainline, skipping commits
/// `main` itself made in between that a plain `since..branch` range would
/// otherwise sweep in the moment the lane merges `main` in to catch up;
/// `--no-merges` on top of that then drops the merge commit itself too,
/// leaving exactly the commits the fixer authored directly on the lane
/// after `since`. A branch that is gone, or a range git cannot walk, is an
/// error rather than "no commits since".
pub fn fix_round_commits(
    root: &Path,
    task_id: &str,
    since: &str,
) -> Result<Vec<String>, LaneDiffError> {
    let no_lane_diff = || LaneDiffError::NoLaneDiff {
        task_id: task_id.to_owned(),
    };
    let branch = mv_state::worktrees::branch_name(task_id).map_err(|_| no_lane_diff())?;
    if !ref_exists(root, &format!("refs/heads/{branch}")) {
        return Err(no_lane_diff());
    }
    let range = format!("{since}..{branch}");
    Ok(git(
        root,
        &[
            "rev-list",
            "--first-parent",
            "--no-merges",
            "--reverse",
            &range,
        ],
    )
    .ok_or(LaneDiffError::DiffUnreadable { range })?
    .lines()
    .filter(|line| !line.is_empty())
    .map(str::to_owned)
    .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn git_ok(dir: &Path, args: &[&str]) {
        let status = mv_state::worktrees::test_support::git()
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed in {dir:?}");
    }

    struct Repo(tempfile::TempDir);
    impl Repo {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            git_ok(dir.path(), &["init", "-q", "-b", "main"]);
            git_ok(dir.path(), &["config", "user.email", "t@example.invalid"]);
            git_ok(dir.path(), &["config", "user.name", "Test"]);
            git_ok(dir.path(), &["config", "commit.gpgsign", "false"]);
            fs::write(dir.path().join("README.md"), "hi\n").unwrap();
            git_ok(dir.path(), &["add", "."]);
            git_ok(dir.path(), &["commit", "-q", "-m", "initial"]);
            Self(dir)
        }

        fn path(&self) -> &Path {
            self.0.path()
        }

        fn record_base(&self, task: &str) {
            let sha = String::from_utf8(
                mv_state::worktrees::test_support::git()
                    .arg("-C")
                    .arg(self.path())
                    .args(["rev-parse", "HEAD"])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap();
            git_ok(
                self.path(),
                &[
                    "update-ref",
                    &format!("refs/multiverse/base/{task}"),
                    sha.trim(),
                ],
            );
        }

        fn write_commit(&self, path: &str, contents: &str, message: &str) {
            let full = self.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(&full, contents).unwrap();
            git_ok(self.path(), &["add", "."]);
            git_ok(self.path(), &["commit", "-q", "-m", message]);
        }

        fn head(&self) -> String {
            String::from_utf8(
                mv_state::worktrees::test_support::git()
                    .arg("-C")
                    .arg(self.path())
                    .args(["rev-parse", "HEAD"])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .trim()
            .to_owned()
        }
    }

    #[test]
    fn a_live_branch_diffs_against_its_recorded_base() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        repo.record_base(task);
        git_ok(
            repo.path(),
            &["checkout", "-q", "-b", &format!("multiverse/{task}")],
        );
        repo.write_commit("src/auth/login.rs", "fn login() {}\n", "work");
        git_ok(repo.path(), &["checkout", "-q", "main"]);

        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert_eq!(diff.touched_files, vec!["src/auth/login.rs".to_string()]);
        assert!(diff.body_text.contains("+fn login() {}"));
    }

    /// Finding A14: risk globs match these names, so a renamed file's old
    /// name must be listed and a non-ASCII one must not be quoted.
    #[test]
    fn touched_files_list_both_rename_names_and_unquoted_paths() {
        let repo = Repo::new();
        let task = "20261101-builder-abcdef";
        repo.write_commit("src/auth/login.rs", "fn login() {}\n", "seed");
        repo.record_base(task);
        git_ok(
            repo.path(),
            &["checkout", "-q", "-b", &format!("multiverse/{task}")],
        );
        git_ok(repo.path(), &["mv", "src/auth/login.rs", "src/entry.rs"]);
        repo.write_commit("src/\u{65e5}\u{672c}.rs", "fn x() {}\n", "work");

        let expected = [
            "src/auth/login.rs",
            "src/entry.rs",
            "src/\u{65e5}\u{672c}.rs",
        ];
        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert_eq!(diff.touched_files, expected);
        let diff = commit_set_diff(repo.path(), &[repo.head()], 1500).unwrap();
        assert_eq!(diff.touched_files, expected);
        assert!(diff.body_text.contains("+fn x() {}"), "{}", diff.body_text);
    }

    /// Finding A14: a diff git cannot produce is an error, not an empty
    /// (low-risk) file list.
    #[test]
    fn an_unreadable_lane_diff_is_an_error_not_an_empty_list() {
        let repo = Repo::new();
        let task = "20261101-builder-abcdef";
        repo.write_commit("a.rs", "fn a() {}\n", "work");
        git_ok(repo.path(), &["branch", &format!("multiverse/{task}")]);
        // A recorded base that names a blob: the ref resolves, the diff fails.
        git_ok(
            repo.path(),
            &[
                "update-ref",
                &format!("refs/multiverse/base/{task}"),
                "HEAD:a.rs",
            ],
        );
        let error = lane_diff(repo.path(), task, 1500).unwrap_err();
        assert!(
            matches!(error, LaneDiffError::ChangedFilesUnreadable { .. }),
            "{error}"
        );
    }

    /// Finding B11. Revert: drop `-z` and the quoted name comes back
    /// escaped; drop `--literal-pathspecs` and git reads the leading colon
    /// as pathspec magic and fails.
    #[test]
    fn a_quoted_name_and_a_pathspec_like_name_reach_the_diff() {
        // Windows allows neither character in a name; git quotes `é` too, and
        // `[` is pathspec magic as well.
        let (quoted, odd) = if cfg!(windows) {
            ("a é name.rs", "[odd].rs")
        } else {
            ("a \"quoted\" name.rs", ":odd.rs")
        };
        let repo = Repo::new();
        repo.write_commit(quoted, "fn quoted() {}\n", "seed");
        let first = repo.head();
        repo.write_commit(odd, "fn odd() {}\n", "work");
        let diff = commit_set_diff(repo.path(), &[first, repo.head()], 1500).unwrap();
        assert_eq!(diff.touched_files, [odd, quoted]);
        assert!(diff.body_text.contains("+fn quoted() {}"));
        assert!(diff.body_text.contains("+fn odd() {}"));
    }

    /// Finding B12. Revert: fold a failed git call into an empty string and
    /// a mistyped sha reviews as an empty diff.
    #[test]
    fn an_unknown_commit_is_an_error_not_an_empty_diff() {
        let repo = Repo::new();
        repo.write_commit("a.rs", "fn a() {}\n", "work");
        for unknown in ["deadbeef", "--stat", ""] {
            assert_eq!(
                commit_set_diff(repo.path(), &[repo.head(), unknown.to_string()], 1500),
                Err(LaneDiffError::UnknownCommit {
                    commit: unknown.to_string()
                })
            );
        }
    }

    /// Finding B12: the same for a fix round git cannot list.
    #[test]
    fn an_unreadable_fix_round_is_an_error_not_an_empty_list() {
        let repo = Repo::new();
        let task = "20261101-builder-abcdef";
        assert_eq!(
            fix_round_commits(repo.path(), task, "HEAD"),
            Err(LaneDiffError::NoLaneDiff {
                task_id: task.to_string()
            })
        );
        git_ok(repo.path(), &["branch", &format!("multiverse/{task}")]);
        assert_eq!(
            fix_round_commits(repo.path(), task, "deadbeef"),
            Err(LaneDiffError::DiffUnreadable {
                range: format!("deadbeef..multiverse/{task}")
            })
        );
    }

    /// Finding B12. Revert: drop `--no-ext-diff` and the body is whatever
    /// the user's diff tool prints; drop `--no-color` and it holds escapes.
    #[test]
    fn a_users_own_diff_config_never_changes_the_review_diff() {
        let repo = Repo::new();
        let task = "20261101-builder-abcdef";
        repo.record_base(task);
        git_ok(
            repo.path(),
            &["checkout", "-q", "-b", &format!("multiverse/{task}")],
        );
        repo.write_commit("a.rs", "fn a() {}\n", "work");
        git_ok(repo.path(), &["config", "diff.external", "true"]);
        git_ok(repo.path(), &["config", "color.ui", "always"]);
        for diff in [
            lane_diff(repo.path(), task, 1500).unwrap(),
            commit_set_diff(repo.path(), &[repo.head()], 1500).unwrap(),
        ] {
            assert!(diff.body_text.contains("+fn a() {}"), "{}", diff.body_text);
            assert!(!diff.body_text.contains('\u{1b}'), "{}", diff.body_text);
            assert!(!diff.stat_text.contains('\u{1b}'), "{}", diff.stat_text);
        }
    }

    #[test]
    fn no_branch_and_no_recorded_base_refuses() {
        let repo = Repo::new();
        let err = lane_diff(repo.path(), "20261101-fixer-abcdef", 1500).unwrap_err();
        assert_eq!(
            err,
            LaneDiffError::NoLaneDiff {
                task_id: "20261101-fixer-abcdef".into()
            }
        );
    }

    #[test]
    fn a_live_branch_without_a_recorded_base_falls_back_to_the_merge_base() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        let branch = format!("multiverse/{task}");
        git_ok(repo.path(), &["checkout", "-q", "-b", &branch]);
        repo.write_commit("src/auth/login.rs", "fn login() {}\n", "work");
        git_ok(repo.path(), &["checkout", "-q", "main"]);
        let merge_base = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(repo.path())
                .args(["merge-base", "HEAD", &branch])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        // Advance `main` past the fork point so a buggy fallback (e.g. one
        // that just diffed against `main`'s current `HEAD` instead of
        // computing a real merge-base) would resolve a different, wrong
        // base.
        repo.write_commit(
            "main_only.txt",
            "advance\n",
            "advance main past the fork point",
        );
        let expected_base = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(repo.path())
                .args(["rev-parse", "--short", &merge_base])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();

        // No `repo.record_base(task)` call — `base_recorded` is false, so
        // `lane_diff` must fall back to `git merge-base HEAD branch`.
        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert_eq!(diff.base, expected_base.trim());
        assert_eq!(diff.touched_files, vec!["src/auth/login.rs".to_string()]);
    }

    #[test]
    fn a_live_branch_without_a_recorded_base_and_no_common_ancestor_falls_back_to_head() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        let branch = format!("multiverse/{task}");
        // An orphan branch shares no history with `main` at all, so `git
        // merge-base HEAD branch` itself fails — the fallback-to-`"HEAD"`
        // branch, one step further than the previous test's successful
        // merge-base case.
        git_ok(repo.path(), &["checkout", "-q", "--orphan", &branch]);
        git_ok(repo.path(), &["rm", "-rf", "-q", "."]);
        repo.write_commit("src/orphan.rs", "fn orphan() {}\n", "orphan work");
        git_ok(repo.path(), &["checkout", "-q", "main"]);

        let expected_base = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(repo.path())
                .args(["rev-parse", "--short", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();

        // No `repo.record_base(task)` call, and no common ancestor either —
        // `lane_diff` must fall back all the way to `"HEAD"`.
        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert_eq!(diff.base, expected_base.trim());
        assert!(diff.touched_files.contains(&"src/orphan.rs".to_string()));
    }

    #[test]
    fn a_merged_lane_recovers_its_tip_from_the_merge_commit() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        let branch = format!("multiverse/{task}");
        repo.record_base(task);
        git_ok(repo.path(), &["checkout", "-q", "-b", &branch]);
        repo.write_commit("src/auth/login.rs", "fn login() {}\n", "work");
        git_ok(repo.path(), &["checkout", "-q", "main"]);
        git_ok(
            repo.path(),
            &[
                "merge",
                "--no-ff",
                "-m",
                &format!("Merge branch '{branch}'"),
                &branch,
            ],
        );
        // The lane's own branch is reclaimed once merged — exactly the
        // state `--prune` leaves behind.
        git_ok(repo.path(), &["branch", "-D", &branch]);

        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert_eq!(diff.touched_files, vec!["src/auth/login.rs".to_string()]);
        assert!(diff.body_text.contains("+fn login() {}"));
    }

    #[test]
    fn a_merged_lane_recovers_its_tip_from_the_new_merge_subject() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        let branch = format!("multiverse/{task}");
        repo.record_base(task);
        git_ok(repo.path(), &["checkout", "-q", "-b", &branch]);
        repo.write_commit("src/auth/login.rs", "fn login() {}\n", "work");
        git_ok(repo.path(), &["checkout", "-q", "main"]);
        git_ok(
            repo.path(),
            &[
                "merge",
                "--no-ff",
                "-m",
                &format!("Merge lane {task}"),
                &branch,
            ],
        );
        git_ok(repo.path(), &["branch", "-D", &branch]);

        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert_eq!(diff.touched_files, vec!["src/auth/login.rs".to_string()]);
        assert!(diff.body_text.contains("+fn login() {}"));
    }

    #[test]
    fn a_fast_forwarded_lane_recovers_its_tip_from_the_merged_ref() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        let branch = format!("multiverse/{task}");
        repo.record_base(task);
        git_ok(repo.path(), &["checkout", "-q", "-b", &branch]);
        // No `Task:` trailer and no merge commit: recovery must use the
        // merged ref, not the subject search or the trailer fallback.
        repo.write_commit("src.rs", "fn login() {}\n", "work");
        let tip = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let tip = tip.trim();
        git_ok(repo.path(), &["checkout", "-q", "main"]);
        git_ok(repo.path(), &["merge", "--ff-only", &branch]);
        git_ok(
            repo.path(),
            &["update-ref", &format!("refs/multiverse/merged/{task}"), tip],
        );
        git_ok(repo.path(), &["branch", "-D", &branch]);

        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert_eq!(diff.touched_files, vec!["src.rs".to_string()]);
        assert!(diff.body_text.contains("+fn login() {}"));
    }

    #[test]
    fn a_fast_forwarded_lane_recovers_its_tip_from_the_task_trailer() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        let branch = format!("multiverse/{task}");
        repo.record_base(task);
        git_ok(repo.path(), &["checkout", "-q", "-b", &branch]);
        fs::write(repo.path().join("src.rs"), "fn login() {}\n").unwrap();
        git_ok(repo.path(), &["add", "."]);
        git_ok(
            repo.path(),
            &[
                "commit",
                "-q",
                "-m",
                &format!("fix(cli): port login\n\nTask: {task}\n"),
            ],
        );
        git_ok(repo.path(), &["checkout", "-q", "main"]);
        git_ok(repo.path(), &["merge", "--ff-only", &branch]);
        git_ok(repo.path(), &["branch", "-D", &branch]);

        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert_eq!(diff.touched_files, vec!["src.rs".to_string()]);
        assert!(diff.body_text.contains("+fn login() {}"));
    }

    #[test]
    fn a_revert_carrying_the_same_trailer_does_not_shadow_the_original_tip() {
        // A `git revert` commit can carry the very same `Task:` trailer the
        // lane's own commit does — e.g. a correction round that stamps
        // every commit it writes, including a revert of its own mistake —
        // so without explicitly skipping a `Revert "..."` subject, the
        // revert (newer than the lane's own commit) would be picked as the
        // tip, and the recovered diff would show the lane's change undone
        // instead of the change itself. `git revert` does not add the
        // trailer on its own, so this constructs that commit explicitly,
        // same as the Python conformance fixture does.
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        let branch = format!("multiverse/{task}");
        repo.record_base(task);
        git_ok(repo.path(), &["checkout", "-q", "-b", &branch]);
        fs::write(repo.path().join("src.rs"), "fn login() {}\n").unwrap();
        git_ok(repo.path(), &["add", "."]);
        git_ok(
            repo.path(),
            &[
                "commit",
                "-q",
                "-m",
                &format!("work for {task}\n\nTask: {task}\n"),
            ],
        );
        let trailer_sha = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let trailer_sha = trailer_sha.trim();
        git_ok(repo.path(), &["checkout", "-q", "main"]);
        git_ok(repo.path(), &["merge", "--ff-only", &branch]);
        git_ok(repo.path(), &["branch", "-D", &branch]);

        git_ok(repo.path(), &["revert", "--no-edit", "-n", trailer_sha]);
        git_ok(
            repo.path(),
            &[
                "commit",
                "-q",
                "-m",
                &format!(
                    "Revert \"work for {task}\"\n\nThis reverts commit {trailer_sha}.\n\nTask: {task}\n"
                ),
            ],
        );

        // The revert is newer but skipped on its `Revert "..."` subject;
        // the lane's own trailer-carrying commit — still reachable from
        // `HEAD` since the revert only undoes its *content*, not its
        // ancestry — is recovered instead, so the diff still shows the
        // lane's real change rather than nothing (or the revert undone).
        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert_eq!(diff.touched_files, vec!["src.rs".to_string()]);
        assert!(diff.body_text.contains("+fn login() {}"));
    }

    #[test]
    fn body_text_truncates_to_max_lines() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        repo.record_base(task);
        git_ok(
            repo.path(),
            &["checkout", "-q", "-b", &format!("multiverse/{task}")],
        );
        repo.write_commit("many.txt", "a\nb\nc\nd\ne\n", "work");
        git_ok(repo.path(), &["checkout", "-q", "main"]);

        let diff = lane_diff(repo.path(), task, 2).unwrap();
        assert_eq!(diff.body_text.lines().count(), 2);
        assert!(diff.truncated);
    }

    #[test]
    fn truncated_is_false_when_the_diff_fits_under_max_lines() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        repo.record_base(task);
        git_ok(
            repo.path(),
            &["checkout", "-q", "-b", &format!("multiverse/{task}")],
        );
        repo.write_commit("few.txt", "a\n", "work");
        git_ok(repo.path(), &["checkout", "-q", "main"]);

        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert!(!diff.truncated);
    }

    #[test]
    fn base_is_the_recorded_base_ref_rendered_as_a_short_sha() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        repo.record_base(task);
        let expected_base = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(repo.path())
                .args(["rev-parse", "--short", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        git_ok(
            repo.path(),
            &["checkout", "-q", "-b", &format!("multiverse/{task}")],
        );
        repo.write_commit("src/auth/login.rs", "fn login() {}\n", "work");
        git_ok(repo.path(), &["checkout", "-q", "main"]);

        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert_eq!(diff.base, expected_base.trim());
    }

    #[test]
    fn stat_text_carries_git_diff_stats_own_summary_line() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        repo.record_base(task);
        git_ok(
            repo.path(),
            &["checkout", "-q", "-b", &format!("multiverse/{task}")],
        );
        repo.write_commit("src/auth/login.rs", "fn login() {}\n", "work");
        git_ok(repo.path(), &["checkout", "-q", "main"]);

        let diff = lane_diff(repo.path(), task, 1500).unwrap();
        assert!(diff.stat_text.contains("src/auth/login.rs"));
        assert!(diff.stat_text.contains("1 file changed"));
    }

    // -- task 20261106-fixer-fbf55c: `commit_set_diff` / `fix_round_commits` --

    #[test]
    fn commit_set_diff_restricts_to_the_touched_paths_of_exactly_the_named_commits() {
        let repo = Repo::new();
        repo.write_commit("a.rs", "fn a() {}\n", "commit A");
        let commit_a = repo.head();
        repo.write_commit("b.rs", "fn b() {}\n", "commit B");
        let commit_b = repo.head();

        let diff = commit_set_diff(repo.path(), &[commit_b], 1500).unwrap();
        assert_eq!(diff.touched_files, vec!["b.rs".to_string()]);
        assert!(diff.body_text.contains("+fn b() {}"));
        assert!(!diff.body_text.contains("+fn a() {}"));
        let expected_base = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .arg("-C")
                .arg(repo.path())
                .args(["rev-parse", "--short", &commit_a])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(diff.base, expected_base.trim());
    }

    #[test]
    fn commit_set_diff_leaves_out_an_intervening_merges_own_unrelated_file_changes() {
        // The whole point of naming an exact commit set rather than a
        // plain `since..until` range: a `git merge main` the lane pulled in
        // between two of its own commits (to resolve a conflict, say)
        // brings main's own file changes into that range too — restricting
        // the diff to the named commits' own touched paths (`-- touched`)
        // is what keeps that unrelated file out, even though an unscoped
        // `git diff since until` would show it.
        let repo = Repo::new();
        let initial = repo.head();
        repo.write_commit("fixer1.rs", "fn one() {}\n", "fixer commit 1");
        let commit_1 = repo.head();
        git_ok(repo.path(), &["branch", "other-work", &initial]);
        git_ok(repo.path(), &["checkout", "-q", "other-work"]);
        repo.write_commit("main.rs", "fn main_work() {}\n", "unrelated main work");
        git_ok(repo.path(), &["checkout", "-q", "main"]);
        git_ok(
            repo.path(),
            &[
                "merge",
                "--no-ff",
                "-m",
                "Merge branch 'other-work'",
                "other-work",
            ],
        );
        repo.write_commit("fixer2.rs", "fn two() {}\n", "fixer commit 2");
        let commit_2 = repo.head();

        // Sanity check: an unscoped diff over the same range does sweep in
        // the merge's own file, which is exactly what `commit_set_diff`
        // must avoid.
        let unscoped = git(
            repo.path(),
            &["diff", "--name-only", &format!("{initial}..{commit_2}")],
        )
        .unwrap();
        assert!(unscoped.contains("main.rs"));

        let diff = commit_set_diff(repo.path(), &[commit_1, commit_2], 1500).unwrap();
        assert_eq!(
            diff.touched_files,
            vec!["fixer1.rs".to_string(), "fixer2.rs".to_string()]
        );
        assert!(diff.body_text.contains("+fn one() {}"));
        assert!(diff.body_text.contains("+fn two() {}"));
        assert!(!diff.body_text.contains("main_work"));
    }

    #[test]
    fn commit_set_diff_is_empty_for_an_empty_commit_list() {
        let repo = Repo::new();
        let diff = commit_set_diff(repo.path(), &[], 1500).unwrap();
        assert_eq!(diff.base, "(none)");
        assert!(diff.touched_files.is_empty());
        assert!(diff.body_text.is_empty());
        assert!(!diff.truncated);
    }

    #[test]
    fn fix_round_commits_lists_only_the_lanes_own_commits_after_since_oldest_first() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        repo.record_base(task);
        let branch = format!("multiverse/{task}");
        git_ok(repo.path(), &["checkout", "-q", "-b", &branch]);
        repo.write_commit("a.rs", "fn a() {}\n", "commit A");
        let since = repo.head();
        repo.write_commit("b.rs", "fn b() {}\n", "commit B");
        let commit_b = repo.head();
        repo.write_commit("c.rs", "fn c() {}\n", "commit C");
        let commit_c = repo.head();
        git_ok(repo.path(), &["checkout", "-q", "main"]);

        let commits = fix_round_commits(repo.path(), task, &since).unwrap();
        assert_eq!(commits, vec![commit_b, commit_c]);
    }

    #[test]
    fn fix_round_commits_excludes_a_main_merge_brought_in_between() {
        let repo = Repo::new();
        let task = "20261101-fixer-abcdef";
        repo.record_base(task);
        let branch = format!("multiverse/{task}");
        git_ok(repo.path(), &["checkout", "-q", "-b", &branch]);
        repo.write_commit("a.rs", "fn a() {}\n", "commit A");
        let since = repo.head();
        git_ok(repo.path(), &["checkout", "-q", "main"]);
        repo.write_commit("main.rs", "fn main_work() {}\n", "main work");
        git_ok(repo.path(), &["checkout", "-q", &branch]);
        git_ok(
            repo.path(),
            &[
                "merge",
                "--no-ff",
                "-m",
                "Merge branch 'main' into lane",
                "main",
            ],
        );
        repo.write_commit("b.rs", "fn b() {}\n", "commit B");
        let commit_b = repo.head();
        git_ok(repo.path(), &["checkout", "-q", "main"]);

        let commits = fix_round_commits(repo.path(), task, &since).unwrap();
        assert_eq!(commits, vec![commit_b]);
    }
}
