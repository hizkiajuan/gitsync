mod command;
mod discover;
mod inspect;
mod other_branches;
mod pull_requests;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub use command::CancellationToken;
pub use discover::{
    Discovery, discover_local_repositories, discover_remote_repositories, normalize_remote_root,
    normalize_ssh_destination,
};
pub use pull_requests::find_github_cli;

use command::{CommandError, CommandOutput, CommandRunner};
use inspect::{Head, LocalInspection, inspect_local};
use other_branches::look_at_other_work;
use pull_requests::{PullRequestLookup, look_up_pull_requests};

use crate::domain::{
    ErrorKind, Freshness, OfflineReason, RepositoryIssue, RepositorySnapshot, StaleReason,
    SynchronizationState,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_DIAGNOSTIC_BYTES: usize = 4 * 1024;

/// What Git, curl and OpenSSH print when a host cannot be reached right now.
/// The wording differs between macOS, Linux and curl versions.
const UNREACHABLE_MESSAGES: [&str; 14] = [
    "could not resolve host",
    "network is unreachable",
    "network is down",
    "no route to host",
    "host is down",
    "connection refused",
    "connection reset",
    "connection closed by",
    "timed out",
    "not responding",
    "couldn't connect to server",
    "could not connect to server",
    "kex_exchange_identification",
    "requested url returned error: 5",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FetchMode {
    Allowed,
    Offline(OfflineReason),
}

#[derive(Clone, Debug)]
pub struct RefreshOptions {
    pub git_executable: PathBuf,
    pub fetch_mode: FetchMode,
    pub timeout: Duration,
    /// The GitHub CLI used to count open pull requests. `None` turns the
    /// lookup off.
    pub github_cli: Option<PathBuf>,
    /// Also look for unpushed commits on other branches, and for stashes.
    pub other_branches: bool,
}

impl Default for RefreshOptions {
    fn default() -> Self {
        Self {
            git_executable: PathBuf::from("/usr/bin/git"),
            fetch_mode: FetchMode::Offline(OfflineReason::ConsentNotGranted),
            timeout: DEFAULT_TIMEOUT,
            github_cli: None,
            other_branches: true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitError {
    pub kind: ErrorKind,
    pub diagnostic: String,
}

impl GitError {
    fn new(kind: ErrorKind, diagnostic: impl Into<String>) -> Self {
        Self {
            kind,
            diagnostic: sanitize_diagnostic(&diagnostic.into(), false),
        }
    }
}

pub fn git_version(
    executable: PathBuf,
    timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<String, GitError> {
    let runner = CommandRunner::new(executable, timeout);
    let output = runner
        .run_git(None, [OsString::from("--version")], cancellation)
        .map_err(command_error)?;
    if !output.status.success() {
        return Err(failed_output(output, ErrorKind::GitUnavailable));
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if version.is_empty() {
        return Err(GitError::new(
            ErrorKind::GitUnavailable,
            "Git returned an empty version",
        ));
    }
    Ok(version.chars().take(120).collect())
}

/// Checks that `destination` accepts a batch-mode SSH login and reports the
/// remote Git version.
pub fn remote_git_version(
    destination: &str,
    timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<String, GitError> {
    let runner = CommandRunner::remote(destination.to_owned(), timeout);
    let output = runner
        .run_git(None, [OsString::from("--version")], cancellation)
        .map_err(command_error)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
        if stderr.contains("not found") {
            return Err(GitError::new(
                ErrorKind::GitUnavailable,
                "SSH works, but Git is not on the remote PATH for non-interactive logins",
            ));
        }
        return Err(failed_output(output, ErrorKind::NetworkUnavailable));
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(version.chars().take(120).collect())
}

pub fn refresh_repository(
    selected_path: &Path,
    options: &RefreshOptions,
    previous: Option<&RepositorySnapshot>,
    cancellation: &CancellationToken,
) -> RepositorySnapshot {
    let runner = CommandRunner::new(options.git_executable.clone(), options.timeout);
    refresh_with_runner(selected_path, options, previous, cancellation, runner)
}

pub fn refresh_remote_repository(
    destination: &str,
    selected_path: &Path,
    options: &RefreshOptions,
    previous: Option<&RepositorySnapshot>,
    cancellation: &CancellationToken,
) -> RepositorySnapshot {
    let runner = CommandRunner::remote(destination.to_owned(), options.timeout);
    refresh_with_runner(selected_path, options, previous, cancellation, runner)
}

fn refresh_with_runner(
    selected_path: &Path,
    options: &RefreshOptions,
    previous: Option<&RepositorySnapshot>,
    cancellation: &CancellationToken,
    runner: CommandRunner,
) -> RepositorySnapshot {
    let mut snapshot = refresh_sync_state(selected_path, options, previous, cancellation, &runner);
    // Pull requests belong to the repository, not to one branch, so the last
    // counts stay until a new lookup succeeds.
    snapshot.pull_requests = previous.and_then(|previous| previous.pull_requests);
    if let (Some(github_cli), FetchMode::Allowed, Some(root)) =
        (&options.github_cli, options.fetch_mode, &snapshot.root)
    {
        let remote = snapshot
            .upstream
            .as_ref()
            .map_or("origin", |upstream| upstream.remote.as_str());
        if let Some(url) = remote_url(&runner, root, remote, cancellation) {
            match look_up_pull_requests(github_cli, &url, options.timeout, cancellation) {
                PullRequestLookup::Found(summary) => snapshot.pull_requests = Some(summary),
                PullRequestLookup::NotGitHub => snapshot.pull_requests = None,
                PullRequestLookup::Failed => {}
            }
        }
    }
    if options.other_branches {
        add_other_work(&mut snapshot, previous, cancellation, &runner);
    } else {
        snapshot.other_branches.clear();
        snapshot.stashes = None;
    }
    snapshot
}

/// Adds other branches and stashes to a snapshot of a repository that this
/// check could read. Otherwise, or when Git fails, the last known ones stay.
fn add_other_work(
    snapshot: &mut RepositorySnapshot,
    previous: Option<&RepositorySnapshot>,
    cancellation: &CancellationToken,
    runner: &CommandRunner,
) {
    if let Some(previous) = previous {
        snapshot.other_branches.clone_from(&previous.other_branches);
        snapshot.stashes = previous.stashes;
    }
    // An unreachable SSH computer returns the previous snapshot. Asking it
    // again would only wait for another timeout.
    let was_read =
        snapshot.local_scanned_at != previous.and_then(|previous| previous.local_scanned_at);
    let Some(root) = snapshot.root.as_ref().filter(|_| was_read) else {
        return;
    };
    let head_is_compared = snapshot
        .upstream
        .as_ref()
        .is_none_or(|upstream| upstream.remote != ".");
    if let Ok(work) = look_at_other_work(root, head_is_compared, runner, cancellation) {
        snapshot.other_branches = work.branches;
        snapshot.stashes = work.stashes;
    }
}

/// The fetch URL of `remote`, after `insteadOf` rewrites.
fn remote_url(
    runner: &CommandRunner,
    root: &Path,
    remote: &str,
    cancellation: &CancellationToken,
) -> Option<String> {
    if remote == "." {
        return None;
    }
    let output = runner
        .run_git(
            Some(root),
            [
                OsString::from("remote"),
                OsString::from("get-url"),
                OsString::from(remote),
            ],
            cancellation,
        )
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8(output.stdout).ok()?;
    let url = url.lines().next()?.trim();
    (!url.is_empty()).then(|| url.to_owned())
}

fn refresh_sync_state(
    selected_path: &Path,
    options: &RefreshOptions,
    previous: Option<&RepositorySnapshot>,
    cancellation: &CancellationToken,
    runner: &CommandRunner,
) -> RepositorySnapshot {
    let local = match inspect_local(selected_path, runner, cancellation) {
        Ok(local) => local,
        // An SSH computer that cannot be reached says nothing about its
        // repositories, so what was last known about them stays.
        Err(error)
            if runner.is_remote()
                && matches!(
                    error.kind,
                    ErrorKind::NetworkUnavailable | ErrorKind::Timeout
                ) =>
        {
            return fetch_failed_snapshot(previous.cloned().unwrap_or_default(), previous, error);
        }
        Err(error) => return unavailable_snapshot(error),
    };
    let scanned_at = SystemTime::now();
    let mut snapshot = snapshot_from_local(&local, scanned_at);

    let Head::Branch(_) = &local.head else {
        snapshot.issue = Some(RepositoryIssue::DetachedHead);
        return snapshot;
    };
    let Some(upstream) = &local.upstream else {
        snapshot.issue = Some(RepositoryIssue::NoUpstream);
        return snapshot;
    };

    match options.fetch_mode {
        FetchMode::Offline(reason) => {
            snapshot.freshness = Freshness::Stale {
                last_successful_fetch_at: previous
                    .and_then(|snapshot| snapshot.freshness.last_successful_fetch_at()),
                reason: StaleReason::Offline(reason),
            };
            match calculate_synchronization(&local.root, runner, cancellation) {
                Ok(synchronization) => snapshot.synchronization = Some(synchronization),
                Err(error) => {
                    snapshot.issue = Some(RepositoryIssue::Unavailable {
                        kind: error.kind,
                        diagnostic: error.diagnostic,
                    });
                }
            }
            return snapshot;
        }
        FetchMode::Allowed if upstream.remote == "." => {
            match calculate_synchronization(&local.root, runner, cancellation) {
                Ok(synchronization) => {
                    snapshot.synchronization = Some(synchronization);
                    snapshot.freshness = Freshness::LocalUpstream { scanned_at };
                }
                Err(error) => {
                    snapshot.issue = Some(RepositoryIssue::Unavailable {
                        kind: error.kind,
                        diagnostic: error.diagnostic,
                    });
                }
            }
            return snapshot;
        }
        FetchMode::Allowed => {}
    }

    if !upstream.reference.starts_with("refs/remotes/")
        || !upstream.remote_reference.starts_with("refs/")
    {
        let error = GitError::new(
            ErrorKind::UnsupportedUpstream,
            "refusing to fetch into a reference that is not remote-tracking",
        );
        return fetch_failed_snapshot(snapshot, previous, error);
    }

    let refspec = format!("+{}:{}", upstream.remote_reference, upstream.reference);
    let fetch_output = runner.run_git(
        Some(&local.root),
        [
            OsString::from("fetch"),
            OsString::from("--no-tags"),
            OsString::from("--no-write-fetch-head"),
            OsString::from("--no-recurse-submodules"),
            OsString::from("--"),
            OsString::from(&upstream.remote),
            OsString::from(refspec),
        ],
        cancellation,
    );
    let fetch_error = match fetch_output {
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(failed_output(output, ErrorKind::UnknownGitFailure)),
        Err(error) => Some(command_error(error)),
    };
    if let Some(error) = fetch_error {
        let mut snapshot = fetch_failed_snapshot(snapshot, previous, error);
        // Commits made while the remote is out of reach still need a push, so
        // count against the last fetched upstream instead of keeping old counts.
        if let Ok(synchronization) = calculate_synchronization(&local.root, runner, cancellation) {
            snapshot.synchronization = Some(synchronization);
        }
        return snapshot;
    }

    let refreshed_local = match inspect_local(selected_path, runner, cancellation) {
        Ok(refreshed_local) => refreshed_local,
        Err(error) => return fetch_failed_snapshot(snapshot, previous, error),
    };
    let refreshed_at = SystemTime::now();
    let refreshed_snapshot = snapshot_from_local(&refreshed_local, refreshed_at);
    if !snapshot.has_same_comparison(&refreshed_snapshot) {
        return fetch_failed_snapshot(
            refreshed_snapshot,
            previous,
            GitError::new(
                ErrorKind::RepositoryChanged,
                "branch or upstream changed while the repository was being refreshed",
            ),
        );
    }
    snapshot = refreshed_snapshot;

    match calculate_synchronization(&refreshed_local.root, runner, cancellation) {
        Ok(synchronization) => {
            snapshot.synchronization = Some(synchronization);
            snapshot.freshness = Freshness::Fresh {
                fetched_at: SystemTime::now(),
            };
        }
        Err(error) => {
            snapshot.issue = Some(RepositoryIssue::Unavailable {
                kind: error.kind,
                diagnostic: error.diagnostic,
            });
        }
    }

    snapshot
}

fn snapshot_from_local(local: &LocalInspection, scanned_at: SystemTime) -> RepositorySnapshot {
    RepositorySnapshot {
        root: Some(local.root.clone()),
        branch: match &local.head {
            Head::Branch(branch) => Some(branch.clone()),
            Head::Detached => None,
        },
        upstream: local.upstream.clone(),
        synchronization: None,
        working_tree: local.working_tree,
        local_scanned_at: Some(scanned_at),
        freshness: Freshness::Unchecked,
        issue: None,
        pull_requests: None,
        other_branches: Vec::new(),
        stashes: None,
    }
}

fn unavailable_snapshot(error: GitError) -> RepositorySnapshot {
    RepositorySnapshot {
        issue: Some(RepositoryIssue::Unavailable {
            kind: error.kind,
            diagnostic: error.diagnostic,
        }),
        ..RepositorySnapshot::default()
    }
}

fn fetch_failed_snapshot(
    mut current: RepositorySnapshot,
    previous: Option<&RepositorySnapshot>,
    error: GitError,
) -> RepositorySnapshot {
    let last_successful_fetch_at =
        previous.and_then(|snapshot| snapshot.freshness.last_successful_fetch_at());
    if let Some(previous) = previous
        && current.has_same_comparison(previous)
    {
        current.synchronization = previous.synchronization;
    }
    current.freshness = Freshness::Stale {
        last_successful_fetch_at,
        reason: StaleReason::FetchFailed(error.kind),
    };
    current.issue = Some(RepositoryIssue::FetchFailed {
        kind: error.kind,
        diagnostic: error.diagnostic,
    });
    current
}

fn calculate_synchronization(
    root: &Path,
    runner: &CommandRunner,
    cancellation: &CancellationToken,
) -> Result<SynchronizationState, GitError> {
    let output = runner
        .run_git(
            Some(root),
            [
                OsString::from("rev-list"),
                OsString::from("--left-right"),
                OsString::from("--count"),
                OsString::from("HEAD...@{upstream}"),
            ],
            cancellation,
        )
        .map_err(command_error)?;
    if !output.status.success() {
        return Err(failed_output(output, ErrorKind::RemoteMissing));
    }

    let counts = std::str::from_utf8(&output.stdout).map_err(|_| {
        GitError::new(
            ErrorKind::UnknownGitFailure,
            "Git returned non-UTF-8 ahead/behind counts",
        )
    })?;
    let mut counts = counts.split_ascii_whitespace();
    let ahead = parse_count(counts.next(), "ahead")?;
    let behind = parse_count(counts.next(), "behind")?;
    if counts.next().is_some() {
        return Err(GitError::new(
            ErrorKind::UnknownGitFailure,
            "Git returned extra ahead/behind fields",
        ));
    }

    Ok(SynchronizationState::from_counts(ahead, behind))
}

fn parse_count(count: Option<&str>, name: &str) -> Result<u32, GitError> {
    count
        .ok_or_else(|| {
            GitError::new(
                ErrorKind::UnknownGitFailure,
                format!("Git omitted the {name} count"),
            )
        })?
        .parse()
        .map_err(|_| {
            GitError::new(
                ErrorKind::UnknownGitFailure,
                format!("Git returned an invalid {name} count"),
            )
        })
}

fn command_error(error: CommandError) -> GitError {
    match error {
        CommandError::Spawn(error) if error.kind() == std::io::ErrorKind::NotFound => {
            GitError::new(
                ErrorKind::GitUnavailable,
                "the Git executable was not found",
            )
        }
        CommandError::Spawn(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            GitError::new(
                ErrorKind::PermissionDenied,
                "the Git executable is not executable",
            )
        }
        CommandError::Spawn(error) | CommandError::Io(error) => GitError::new(
            ErrorKind::UnknownGitFailure,
            format!("failed to run Git: {error}"),
        ),
        CommandError::Timeout => GitError::new(ErrorKind::Timeout, "the Git command timed out"),
        CommandError::Cancelled => {
            GitError::new(ErrorKind::Cancelled, "the Git command was canceled")
        }
        CommandError::OutputTooLarge => GitError::new(
            ErrorKind::OutputTooLarge,
            "Git produced more output than GitSync accepts",
        ),
    }
}

fn failed_output(output: CommandOutput, default_kind: ErrorKind) -> GitError {
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    let lower = diagnostic.to_ascii_lowercase();
    let says_any = |messages: &[&str]| messages.iter().any(|message| lower.contains(message));
    let kind = if lower.contains("authentication failed")
        || lower.contains("permission denied (publickey")
        || lower.contains("could not read username")
        || lower.contains("terminal prompts disabled")
    {
        ErrorKind::AuthenticationRequired
    } else if says_any(&UNREACHABLE_MESSAGES) {
        ErrorKind::NetworkUnavailable
    } else if lower.contains("couldn't find remote ref") {
        ErrorKind::UpstreamGone
    } else if lower.contains("no such remote")
        || lower.contains("does not appear to be a git repository")
    {
        ErrorKind::RemoteMissing
    } else if lower.contains("permission denied") {
        ErrorKind::PermissionDenied
    } else {
        default_kind
    };

    GitError {
        kind,
        diagnostic: sanitize_diagnostic(&diagnostic, output.stderr_truncated),
    }
}

fn sanitize_diagnostic(input: &str, was_truncated: bool) -> String {
    let mut redacted = String::with_capacity(input.len().min(MAX_DIAGNOSTIC_BYTES));
    for segment in input.split_inclusive(char::is_whitespace) {
        let visible = segment.trim_end_matches(char::is_whitespace);
        let whitespace = &segment[visible.len()..];
        // Only the authority part (before the first `/` after the scheme) can
        // hold credentials; an `@` later in the path is not userinfo.
        if let Some(scheme_end) = visible.find("://")
            && let Some(at) = {
                let authority = &visible[scheme_end + 3..];
                let end = authority.find('/').unwrap_or(authority.len());
                authority[..end].find('@')
            }
        {
            redacted.push_str(&visible[..scheme_end + 3]);
            redacted.push_str("***@");
            redacted.push_str(&visible[scheme_end + 3 + at + 1..]);
        } else {
            redacted.push_str(visible);
        }
        redacted.push_str(whitespace);
    }

    let mut truncated = was_truncated;
    if redacted.len() > MAX_DIAGNOSTIC_BYTES {
        let mut end = MAX_DIAGNOSTIC_BYTES;
        while !redacted.is_char_boundary(end) {
            end -= 1;
        }
        redacted.truncate(end);
        truncated = true;
    }
    if truncated {
        redacted.push_str("\n[diagnostic truncated]");
    }
    redacted.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::{
        CancellationToken, CommandOutput, ErrorKind, failed_output, git_version,
        sanitize_diagnostic,
    };

    fn kind_of(stderr: &str) -> ErrorKind {
        use std::os::unix::process::ExitStatusExt as _;

        failed_output(
            CommandOutput {
                status: std::process::ExitStatus::from_raw(128 << 8),
                stdout: Vec::new(),
                stderr: stderr.as_bytes().to_vec(),
                stderr_truncated: false,
            },
            ErrorKind::UnknownGitFailure,
        )
        .kind
    }

    #[test]
    fn unreachable_hosts_are_network_errors_on_every_platform() {
        for message in [
            "ssh: connect to host github.com port 22: Operation timed out",
            "ssh: connect to host build-box port 22: Connection refused",
            "ssh: connect to host build-box port 22: No route to host",
            "ssh: connect to host build-box port 22: Host is down",
            "ssh: Could not resolve hostname build-box: nodename nor servname provided",
            "Connection closed by 10.0.0.4 port 22",
            "fatal: unable to access 'https://github.com/a/b/': Failed to connect to github.com port 443 after 3 ms: Could not connect to server",
            "fatal: unable to access 'https://github.com/a/b/': The requested URL returned error: 503",
        ] {
            assert_eq!(kind_of(message), ErrorKind::NetworkUnavailable, "{message}");
        }
        assert_eq!(
            kind_of("git@github.com: Permission denied (publickey)."),
            ErrorKind::AuthenticationRequired
        );
        assert_eq!(
            kind_of("ERROR: Repository not found."),
            ErrorKind::UnknownGitFailure
        );
    }

    #[test]
    fn redacts_url_userinfo() {
        assert_eq!(
            sanitize_diagnostic(
                "fatal: unable to access 'https://user:secret@example.com/repo': denied",
                false,
            ),
            "fatal: unable to access 'https://***@example.com/repo': denied"
        );
        assert_eq!(
            sanitize_diagnostic("see https://example.com/pkg@v1 for details", false),
            "see https://example.com/pkg@v1 for details"
        );
    }

    #[test]
    fn verifies_the_configured_git_executable() {
        let version = git_version(
            PathBuf::from("/usr/bin/git"),
            Duration::from_secs(5),
            &CancellationToken::default(),
        )
        .expect("system Git should be available");

        assert!(version.starts_with("git version "));
        assert!(
            git_version(
                PathBuf::from("/definitely/missing/git"),
                Duration::from_secs(1),
                &CancellationToken::default(),
            )
            .is_err()
        );
    }
}
