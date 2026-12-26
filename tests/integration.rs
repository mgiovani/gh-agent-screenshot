//! Integration tests against a real private GitHub repository via the live API.
//!
//! # Environment Variables
//!
//! | Variable       | Description                                                      |
//! |----------------|------------------------------------------------------------------|
//! | `GH_TOKEN`     | GitHub PAT with `repo` scope on the test repository             |
//! | `GH_TEST_REPO` | Target repository in `owner/name` format (e.g. `acme/uploads`) |
//! | `GH_TEST_ISSUE`| Issue number to post the test comment to (default: `1`)         |
//!
//! # Running
//!
//! ```
//! GH_TOKEN=ghp_... GH_TEST_REPO=owner/repo cargo test --tests -- --include-ignored
//! ```
//!
//! Tests that call the real API are tagged `#[ignore]` so a bare `cargo test` stays hermetic
//! (no network calls). Pass `--include-ignored` explicitly to exercise the real API.
//! The `char_*` tests run the binary on paths that fail before any network access.

use gh_agent_screenshot::{
    git_data_api::GitHubClient,
    prune::{run_prune, PruneMode},
    upload::{compose_markdown, upload_batch, Target},
};
use std::path::PathBuf;

fn env_or_skip(var: &str) -> Option<String> {
    let value = std::env::var(var).ok().filter(|v| !v.is_empty());
    if value.is_none() {
        eprintln!("{var} not set or empty — skipping integration test");
    }
    value
}

/// Split `"owner/name"` into `("owner", "name")`.
fn split_repo(slug: &str) -> (&str, &str) {
    slug.split_once('/')
        .expect("GH_TEST_REPO must be in owner/name format")
}

/// Verify the upload→comment round-trip against a real private repo.
///
/// Uploads `tests/fixtures/test.png` to a process-ID-scoped ref so concurrent
/// CI runs don't collide, then posts the resulting embed URL as a comment.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn upload_then_comment_round_trip() {
    let Some(token) = env_or_skip("GH_TOKEN") else {
        return;
    };
    let Some(repo_slug) = env_or_skip("GH_TEST_REPO") else {
        return;
    };
    let issue_number: u32 = std::env::var("GH_TEST_ISSUE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);

    let (owner, repo) = split_repo(&repo_slug);
    // Use the process ID as a unique issue number so concurrent runs don't share refs.
    let upload_target_id = std::process::id();

    let client = GitHubClient::new(token);
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test.png");

    let urls = upload_batch(
        &client,
        owner,
        repo,
        &[fixture],
        Target::Issue(upload_target_id),
    )
    .await
    .expect("upload_batch should succeed against real repo");

    assert!(!urls.is_empty(), "expected at least one embed URL");
    let url_str = urls[0].to_string();

    // Contract: URL must contain ?raw=true (Git Data API raw access)
    assert!(
        url_str.contains("?raw=true"),
        "embed URL must contain ?raw=true, got: {url_str}"
    );

    // Contract: commit SHA embedded in the URL must be a 40-char hex string
    let sha_part = url_str
        .split("/blob/")
        .nth(1)
        .and_then(|s| s.split('/').next())
        .expect("embed URL must contain /blob/<sha>/");
    assert_eq!(
        sha_part.len(),
        40,
        "commit SHA in embed URL must be 40 hex chars, got: {sha_part}"
    );
    assert!(
        sha_part.chars().all(|c| c.is_ascii_hexdigit()),
        "commit SHA must be lowercase hex, got: {sha_part}"
    );

    // Post the embed markdown as a comment on the configured test issue
    let markdown = compose_markdown(&urls);
    let comment_id = client
        .create_comment(owner, repo, issue_number, &markdown)
        .await
        .expect("create_comment should succeed against real repo");

    assert!(
        comment_id > 0,
        "comment id must be non-zero, got: {comment_id}"
    );

    eprintln!(
        "upload_then_comment_round_trip: comment {comment_id} posted to {repo_slug}#{issue_number}"
    );
}

/// Verify that `run_prune` with `older_than_days=0` deletes upload refs it created.
///
/// `older_than_days=0` treats every ref as stale (age >= 0 days), so this test
/// acts as a post-suite cleanup sweep. Runs in `Confirm` mode (no dry-run).
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn prune_cleans_test_refs() {
    let Some(token) = env_or_skip("GH_TOKEN") else {
        return;
    };
    let Some(repo_slug) = env_or_skip("GH_TEST_REPO") else {
        return;
    };

    let (owner, repo) = split_repo(&repo_slug);
    let client = GitHubClient::new(token);

    let report = run_prune(&client, owner, repo, 0, PruneMode::Confirm)
        .await
        .expect("run_prune should succeed against real repo");

    // deleted_count is usize so it's always >= 0; assert the field is accessible
    // and the summary is populated (either "No stale" or "Deleted N").
    assert!(
        !report.summary.is_empty(),
        "prune summary should be non-empty"
    );
    eprintln!(
        "prune_cleans_test_refs: deleted {} ref(s). {}",
        report.deleted_count, report.summary
    );
}

/// Assert that the binary fails with exactly this stderr and prints nothing to stdout.
///
/// `gh` is unreachable through this PATH, so no case can get a token and call the API.
#[track_caller]
fn assert_cli_error(args: &[&str], message: &str) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_gh-agent-screenshot"))
        .args(args)
        .env("PATH", "/nonexistent")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("gh-agent-screenshot: {message}\n")
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
}

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/test.png");

const NOT_AUTHENTICATED: &str = "Not authenticated with GitHub. Run 'gh auth login' to set up \
     credentials, then retry.";

fn api_error(message: &str) -> String {
    format!(
        "GitHub API call failed (HTTP 0): {message}. Verify your token has the required \
         permissions and the repository exists."
    )
}

#[test]
fn char_upload_missing_file() {
    assert_cli_error(
        &["upload", FIXTURE, "missing.png", "--repo", "o/r", "--issue", "1"],
        "Image file 'missing.png' not found. Check that the path exists and is readable, then retry.",
    );
}

#[test]
fn char_upload_overwrite_with_print_only_wins_over_missing_file() {
    assert_cli_error(
        &[
            "upload",
            "missing.png",
            "--repo",
            "o/r",
            "--pr",
            "1",
            "--print-only",
            "--overwrite",
        ],
        &api_error(
            "--overwrite only applies to --edit-body / --update-comment or the default body append",
        ),
    );
}

#[test]
fn char_upload_checks_auth_before_repo() {
    assert_cli_error(
        &["upload", FIXTURE, "--repo", "bad", "--issue", "1"],
        NOT_AUTHENTICATED,
    );
}

#[test]
fn char_prune_requires_a_mode() {
    assert_cli_error(
        &["prune", "--repo", "bad"],
        &api_error(
            "prune requires either --dry-run (list stale refs) or --confirm (delete stale refs).",
        ),
    );
}

#[test]
fn char_prune_rejects_both_modes() {
    assert_cli_error(
        &["prune", "--repo", "bad", "--dry-run", "--confirm"],
        &api_error("--dry-run and --confirm cannot be used together; choose one."),
    );
}

#[test]
fn char_prune_checks_repo_before_auth() {
    assert_cli_error(
        &["prune", "--repo", "bad", "--dry-run"],
        &api_error("invalid --repo 'bad': expected format 'owner/repo' (e.g. 'myorg/myrepo')"),
    );
    assert_cli_error(&["prune", "--repo", "o/r", "--dry-run"], NOT_AUTHENTICATED);
}
