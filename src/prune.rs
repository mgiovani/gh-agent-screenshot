use chrono::Utc;
use futures::{stream, StreamExt, TryStreamExt};

use crate::error::{Error, Result};
use crate::git_data_api::GitHubClient;

pub enum PruneMode {
    DryRun,
    Confirm,
}

pub struct PruneReport {
    pub stale_lines: Vec<String>,
    pub deleted_count: usize,
    pub summary: String,
}

// GitHub allows 900 REST points a minute; ten reads at a time would pass that on a long list.
fn read_concurrency(ref_count: usize) -> usize {
    if ref_count <= 800 {
        10
    } else {
        3
    }
}

pub async fn run_prune(
    client: &GitHubClient,
    owner: &str,
    repo: &str,
    older_than_days: u64,
    mode: PruneMode,
) -> Result<PruneReport> {
    let refs = client.list_refs(owner, repo, "uploads/").await?;

    let threshold = i64::try_from(older_than_days).unwrap_or(i64::MAX);
    let concurrency = read_concurrency(refs.len());
    let mut stale: Vec<_> = stream::iter(refs)
        .map(|info| async move {
            let date = client
                .get_commit_date(owner, repo, &info.object_sha)
                .await?;
            Ok::<_, Error>((info, (Utc::now() - date).num_days()))
        })
        .buffered(concurrency)
        .try_collect()
        .await?;
    stale.retain(|(_, age_days)| *age_days >= threshold);

    if stale.is_empty() {
        return Ok(PruneReport {
            stale_lines: vec![],
            deleted_count: 0,
            summary: "No stale upload refs found.".into(),
        });
    }

    match mode {
        PruneMode::DryRun => Ok(PruneReport {
            stale_lines: stale
                .iter()
                .map(|(info, age_days)| {
                    format!(
                        "Upload ref {} is {} days old and would be deleted.",
                        info.ref_name, age_days
                    )
                })
                .collect(),
            deleted_count: 0,
            summary: String::new(),
        }),
        PruneMode::Confirm => {
            // Serial on purpose: GitHub throttles concurrent writes, and a failure stops the run cleanly.
            for (deleted, (info, _)) in stale.iter().enumerate() {
                let ref_no_prefix = info
                    .ref_name
                    .strip_prefix("refs/")
                    .unwrap_or(&info.ref_name);
                client
                    .delete_ref(owner, repo, ref_no_prefix)
                    .await
                    .map_err(|source| Error::PartialPrune {
                        deleted,
                        total: stale.len(),
                        source: Box::new(source),
                    })?;
            }
            Ok(PruneReport {
                stale_lines: vec![],
                deleted_count: stale.len(),
                summary: format!("Deleted {} stale upload ref(s).", stale.len()),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> GitHubClient {
        GitHubClient::with_base_url("t".into(), server.uri())
    }

    /// Mount the two-ref fixture: old ref (200 days) and new ref (10 days).
    async fn mount_two_refs(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/matching-refs/uploads/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "ref": "refs/uploads/issue/old",
                    "object": {"sha": "old123", "type": "commit", "url": "u"}
                },
                {
                    "ref": "refs/uploads/issue/new",
                    "object": {"sha": "new456", "type": "commit", "url": "u"}
                }
            ])))
            .mount(server)
            .await;

        mount_commit(server, "old123", 200).await;
        mount_commit(server, "new456", 10).await;
    }

    async fn mount_commit(server: &MockServer, sha: &str, age_days: i64) {
        let date = (Utc::now() - Duration::days(age_days)).to_rfc3339();
        Mock::given(method("GET"))
            .and(path(format!("/repos/o/r/git/commits/{sha}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sha": sha,
                "committer": {"date": date, "name": "x", "email": "y"},
                "message": "m",
                "tree": {"sha": "t", "url": "u"},
                "parents": []
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn dry_run_lists_only_stale_refs() {
        let server = MockServer::start().await;
        mount_two_refs(&server).await;

        // No DELETE must fire in dry-run mode.
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let report = run_prune(&client(&server), "o", "r", 90, PruneMode::DryRun)
            .await
            .unwrap();

        assert_eq!(report.stale_lines.len(), 1);
        assert!(report.stale_lines[0].contains("refs/uploads/issue/old"));
        assert!(report.stale_lines[0].contains("200 days"));
        assert_eq!(report.deleted_count, 0);
    }

    #[tokio::test]
    async fn confirm_deletes_only_stale_refs() {
        let server = MockServer::start().await;
        mount_two_refs(&server).await;

        // Only the stale ref's DELETE should be called.
        Mock::given(method("DELETE"))
            .and(path("/repos/o/r/git/refs/uploads/issue/old"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        // The recent ref must not be deleted.
        Mock::given(method("DELETE"))
            .and(path("/repos/o/r/git/refs/uploads/issue/new"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let report = run_prune(&client(&server), "o", "r", 90, PruneMode::Confirm)
            .await
            .unwrap();

        assert_eq!(report.deleted_count, 1);
        assert_eq!(report.summary, "Deleted 1 stale upload ref(s).");
    }

    #[tokio::test]
    async fn empty_list_prints_none_sentence() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/matching-refs/uploads/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        let report = run_prune(&client(&server), "o", "r", 90, PruneMode::DryRun)
            .await
            .unwrap();

        assert!(report.stale_lines.is_empty());
        assert_eq!(report.deleted_count, 0);
        assert_eq!(report.summary, "No stale upload refs found.");
    }

    async fn mount_refs(server: &MockServer, names: &[&str]) {
        let refs: Vec<_> = names
            .iter()
            .map(|n| json!({"ref": format!("refs/uploads/{n}"), "object": {"sha": n}}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/matching-refs/uploads/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(refs))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn stale_refs_keep_list_order_when_reads_finish_out_of_order() {
        let server = MockServer::start().await;
        mount_refs(&server, &["slow", "fast"]).await;
        mount_commit(&server, "fast", 200).await;
        let date = (Utc::now() - Duration::days(200)).to_rfc3339();
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/commits/slow"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"committer": {"date": date}}))
                    .set_delay(std::time::Duration::from_millis(200)),
            )
            .mount(&server)
            .await;

        let report = run_prune(&client(&server), "o", "r", 90, PruneMode::DryRun)
            .await
            .unwrap();

        assert_eq!(report.stale_lines.len(), 2);
        assert!(report.stale_lines[0].contains("refs/uploads/slow"));
        assert!(report.stale_lines[1].contains("refs/uploads/fast"));
    }

    #[tokio::test]
    async fn failed_date_read_deletes_nothing() {
        let server = MockServer::start().await;
        mount_refs(&server, &["stale", "broken"]).await;
        mount_commit(&server, "stale", 200).await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/commits/broken"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let result = run_prune(&client(&server), "o", "r", 90, PruneMode::Confirm).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn failed_delete_reports_how_many_were_deleted() {
        let server = MockServer::start().await;
        mount_refs(&server, &["a", "b", "c"]).await;
        for sha in ["a", "b", "c"] {
            mount_commit(&server, sha, 200).await;
        }
        for (name, status, calls) in [("a", 204, 1), ("b", 500, 1), ("c", 204, 0)] {
            Mock::given(method("DELETE"))
                .and(path(format!("/repos/o/r/git/refs/uploads/{name}")))
                .respond_with(ResponseTemplate::new(status))
                .expect(calls)
                .mount(&server)
                .await;
        }

        let err = run_prune(&client(&server), "o", "r", 90, PruneMode::Confirm)
            .await
            .err()
            .unwrap();

        assert!(err
            .to_string()
            .starts_with("Prune stopped after deleting 1 of 3 stale upload ref(s)."));
        assert!(err.to_string().contains("HTTP 500"));
    }

    #[test]
    fn long_ref_lists_are_read_more_slowly() {
        assert_eq!(read_concurrency(800), 10);
        assert_eq!(read_concurrency(801), 3);
    }

    #[tokio::test]
    async fn age_beyond_i64_deletes_nothing() {
        let server = MockServer::start().await;
        mount_two_refs(&server).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let report = run_prune(&client(&server), "o", "r", u64::MAX, PruneMode::Confirm)
            .await
            .unwrap();

        assert_eq!(report.deleted_count, 0);
    }
}
