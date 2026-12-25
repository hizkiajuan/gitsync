use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use crate::domain::{ErrorKind, StashSummary, UnpushedBranch};

use super::command::{CancellationToken, CommandRunner};
use super::{GitError, command_error, failed_output};

/// Room for one line per commit in a repository that was never pushed.
const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;

const BRANCH_FORMAT: &str = "%(refname)%00%(HEAD)%00%(upstream)%00%(upstream:track,nobracket)";
const BRANCH_PREFIX: &str = "refs/heads/";
const STASH_REFERENCE: &str = "refs/stash";

/// Work that exists only on this computer, besides the checked-out branch.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct OtherWork {
    pub branches: Vec<UnpushedBranch>,
    pub stashes: Option<StashSummary>,
}

/// Finds commits on other branches that are on no remote, and stashes.
///
/// `head_is_compared` says that the checked-out branch is already compared
/// with a remote, so its commits are not reported again under a branch that
/// shares them.
pub(super) fn look_at_other_work(
    root: &Path,
    head_is_compared: bool,
    runner: &CommandRunner,
    cancellation: &CancellationToken,
) -> Result<OtherWork, GitError> {
    let runner = runner.with_output_limit(OUTPUT_LIMIT);
    let git = |arguments: Vec<OsString>| {
        let output = runner
            .run_git(Some(root), arguments, cancellation)
            .map_err(command_error)?;
        if !output.status.success() {
            return Err(failed_output(output, ErrorKind::UnknownGitFailure));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    };

    let references = parse_references(&git(vec![
        "for-each-ref".into(),
        format!("--format={BRANCH_FORMAT}").into(),
        BRANCH_PREFIX.into(),
        STASH_REFERENCE.into(),
    ])?);

    let branches = if references.candidates.is_empty() {
        Vec::new()
    } else {
        let mut arguments: Vec<OsString> = vec![
            "log".into(),
            "--no-show-signature".into(),
            "--format=%S".into(),
        ];
        arguments.extend(references.candidates.iter().map(OsString::from));
        arguments.extend(["--not".into(), "--remotes".into()]);
        if head_is_compared {
            arguments.push("HEAD".into());
        }
        arguments.push("--".into());
        count_commits(&git(arguments)?)
    };
    let stashes = if references.has_stash {
        parse_stashes(&git(vec![
            "log".into(),
            "--no-show-signature".into(),
            "--walk-reflogs".into(),
            "--format=%ct".into(),
            STASH_REFERENCE.into(),
            "--".into(),
        ])?)
    } else {
        None
    };

    Ok(OtherWork { branches, stashes })
}

#[derive(Debug, Default, Eq, PartialEq)]
struct References {
    /// Branches that can have commits no remote has.
    candidates: Vec<String>,
    has_stash: bool,
}

fn parse_references(output: &str) -> References {
    let mut references = References::default();
    for line in output.lines() {
        let mut fields = line.split('\0');
        let name = fields.next().unwrap_or_default();
        let checked_out = fields.next() == Some("*");
        let upstream = fields.next().unwrap_or_default();
        let track = fields.next().unwrap_or_default();
        if name == STASH_REFERENCE {
            references.has_stash = true;
            continue;
        }
        // A deleted remote branch usually means that its pull request merged.
        let merged = track == "gone";
        let on_remote =
            upstream.starts_with("refs/remotes/") && !merged && !track.contains("ahead");
        if !checked_out && !merged && !on_remote {
            references.candidates.push(name.to_owned());
        }
    }
    references
}

/// Counts one line per commit, each naming the branch it was reached from,
/// with the most commits first. A commit on several branches counts once.
fn count_commits(output: &str) -> Vec<UnpushedBranch> {
    let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
    for reference in output.lines().filter(|line| !line.is_empty()) {
        let name = reference.strip_prefix(BRANCH_PREFIX).unwrap_or(reference);
        *counts.entry(name).or_default() += 1;
    }
    let mut branches: Vec<UnpushedBranch> = counts
        .into_iter()
        .map(|(name, commits)| UnpushedBranch {
            name: name.to_owned(),
            commits,
        })
        .collect();
    branches.sort_by_key(|branch| std::cmp::Reverse(branch.commits));
    branches
}

/// One commit time per stash.
fn parse_stashes(output: &str) -> Option<StashSummary> {
    let times: Vec<u64> = output
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect();
    let newest = times.iter().max()?;
    Some(StashSummary {
        count: u32::try_from(times.len()).unwrap_or(u32::MAX),
        newest_at: UNIX_EPOCH + Duration::from_secs(*newest),
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::{count_commits, parse_references, parse_stashes};
    use crate::domain::{StashSummary, UnpushedBranch};

    #[test]
    fn only_branches_that_can_hold_unpushed_commits_are_candidates() {
        let references = parse_references(
            "refs/heads/main\0*\0refs/remotes/origin/main\0ahead 2\n\
             refs/heads/pushed\0 \0refs/remotes/origin/pushed\0\n\
             refs/heads/behind\0 \0refs/remotes/origin/behind\0behind 3\n\
             refs/heads/merged\0 \0refs/remotes/origin/merged\0gone\n\
             refs/heads/ahead\0 \0refs/remotes/origin/ahead\0ahead 1, behind 4\n\
             refs/heads/on-main\0 \0refs/heads/main\0\n\
             refs/heads/spike\0 \0\0\n\
             refs/stash\0 \0\0\n",
        );

        assert_eq!(
            references.candidates,
            ["refs/heads/ahead", "refs/heads/on-main", "refs/heads/spike"]
        );
        assert!(references.has_stash);
        assert!(!parse_references("refs/heads/main\0*\0\0\n").has_stash);
    }

    #[test]
    fn commits_are_counted_per_branch_with_the_most_first() {
        let branch = |name: &str, commits| UnpushedBranch {
            name: name.to_owned(),
            commits,
        };
        assert_eq!(
            count_commits("refs/heads/a\nrefs/heads/fix/z\nrefs/heads/b\nrefs/heads/fix/z\n"),
            [branch("fix/z", 2), branch("a", 1), branch("b", 1)]
        );
        assert!(count_commits("").is_empty());
    }

    #[test]
    fn stashes_report_the_newest_time() {
        assert_eq!(
            parse_stashes("100\n300\n200\n"),
            Some(StashSummary {
                count: 3,
                newest_at: UNIX_EPOCH + Duration::from_secs(300),
            })
        );
        assert_eq!(parse_stashes(""), None);
    }
}
