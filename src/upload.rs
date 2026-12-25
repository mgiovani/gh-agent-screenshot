use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::git_data_api::{GitHubClient, TreeEntry};

pub enum Target {
    Issue(u32),
    Pr(u32),
}

impl Target {
    pub fn ref_segment(&self) -> &'static str {
        match self {
            Target::Issue(_) => "issue",
            Target::Pr(_) => "pr",
        }
    }

    pub fn number(&self) -> u32 {
        match self {
            Target::Issue(n) | Target::Pr(n) => *n,
        }
    }
}

pub struct EmbedUrl(pub String);

impl std::fmt::Display for EmbedUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

fn percent_encode_path_component(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0xf) as usize] as char);
            }
        }
    }
    out
}

pub fn embed_url(owner: &str, repo: &str, commit_sha: &str, file_name: &str) -> EmbedUrl {
    let encoded = percent_encode_path_component(file_name);
    EmbedUrl(format!(
        "https://github.com/{}/{}/blob/{}/{}?raw=true",
        owner, repo, commit_sha, encoded
    ))
}

/// Upload multiple files as one atomic commit (all blobs in parallel, one tree, one commit).
/// Returns embed URLs in the same order as `file_paths`.
pub async fn upload_batch(
    client: &GitHubClient,
    owner: &str,
    repo: &str,
    file_paths: &[PathBuf],
    target: Target,
) -> Result<Vec<EmbedUrl>> {
    let file_names: Vec<String> = file_paths
        .iter()
        .map(|p| {
            p.file_name()
                .expect("file_path must have a file name component")
                .to_string_lossy()
                .to_string()
        })
        .collect();

    let contents = futures::future::try_join_all(file_paths.iter().map(tokio::fs::read)).await?;

    let ref_no_prefix = format!("uploads/{}/{}", target.ref_segment(), target.number());

    let lookup = async {
        let Some(r) = client.get_ref(owner, repo, &ref_no_prefix).await? else {
            return Ok((None, vec![]));
        };
        let tree_sha = client
            .get_commit_tree_sha(owner, repo, &r.object_sha)
            .await?;
        Ok((Some(tree_sha), vec![r.object_sha]))
    };
    let blobs = futures::future::try_join_all(
        contents
            .iter()
            .map(|bytes| client.create_blob(owner, repo, bytes)),
    );
    // If the lookup fails, GitHub garbage-collects the unreferenced blobs.
    let ((base_tree, parents), blob_shas) = futures::future::try_join(lookup, blobs).await?;

    // Sorted by path so the tree API body is deterministic
    let mut tree_entries: Vec<TreeEntry> = file_names
        .iter()
        .zip(blob_shas)
        .map(|(name, sha)| TreeEntry {
            path: name.clone(),
            sha,
        })
        .collect();
    tree_entries.sort_by(|a, b| a.path.cmp(&b.path));

    let tree_sha = client
        .create_tree(owner, repo, base_tree.as_deref(), &tree_entries)
        .await?;

    let commit_msg = if file_names.len() == 1 {
        format!("upload {}", file_names[0])
    } else {
        format!(
            "upload {} file(s): {}",
            file_names.len(),
            file_names.join(", ")
        )
    };

    let commit_sha = client
        .create_commit(owner, repo, &commit_msg, &tree_sha, &parents)
        .await?;

    if base_tree.is_some() {
        client
            .update_ref(owner, repo, &ref_no_prefix, &commit_sha, true)
            .await?;
    } else {
        client
            .create_ref(owner, repo, &format!("refs/{ref_no_prefix}"), &commit_sha)
            .await?;
    }

    Ok(file_names
        .iter()
        .map(|name| embed_url(owner, repo, &commit_sha, name))
        .collect())
}

/// Thin wrapper: upload a single file. Delegates to `upload_batch`.
pub async fn upload_single(
    client: &GitHubClient,
    owner: &str,
    repo: &str,
    file_path: &Path,
    target: Target,
) -> Result<EmbedUrl> {
    let mut urls = upload_batch(client, owner, repo, &[file_path.to_path_buf()], target).await?;
    Ok(urls.remove(0))
}

/// Render a slice of embed URLs as one `![](<url>)` per line joined by `\n`.
pub fn compose_markdown(urls: &[EmbedUrl]) -> String {
    urls.iter()
        .map(|u| format!("![]({})", u))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use serde_json::{json, Value};
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> GitHubClient {
        GitHubClient::with_base_url("test-token".into(), server.uri())
    }

    // ── embed_url tests ────────────────────────────────────────────────────────

    #[test]
    fn embed_url_basic_format() {
        let sha = "a".repeat(40);
        let url = embed_url("o", "r", &sha, "img.png");
        assert_eq!(
            url.to_string(),
            format!("https://github.com/o/r/blob/{}/img.png?raw=true", sha)
        );
    }

    #[test]
    fn embed_url_encodes_spaces() {
        let sha = "a".repeat(40);
        let url = embed_url("o", "r", &sha, "foo bar.png");
        assert_eq!(
            url.to_string(),
            format!("https://github.com/o/r/blob/{}/foo%20bar.png?raw=true", sha)
        );
    }

    #[test]
    fn embed_url_encodes_hash_and_question() {
        let sha = "b".repeat(40);
        let url = embed_url("o", "r", &sha, "file#1?.png");
        assert_eq!(
            url.to_string(),
            format!(
                "https://github.com/o/r/blob/{}/file%231%3F.png?raw=true",
                sha
            )
        );
    }

    #[test]
    fn embed_url_encodes_non_ascii() {
        let sha = "c".repeat(40);
        // é is UTF-8: 0xC3 0xA9
        let url = embed_url("o", "r", &sha, "café.png");
        let s = url.to_string();
        assert!(s.contains("%C3%A9"), "expected %C3%A9 for é, got: {}", s);
        assert!(s.starts_with("https://github.com/o/r/blob/"));
        assert!(s.ends_with("?raw=true"));
    }

    async fn mock_ref_missing(server: &MockServer, ref_no_prefix: &str) {
        Mock::given(method("GET"))
            .and(path(format!("/repos/o/r/git/ref/{ref_no_prefix}")))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})))
            .expect(1)
            .mount(server)
            .await;
    }

    /// The ref points at commit `oldcommit`, whose tree is `oldtree`.
    async fn mock_ref_exists(server: &MockServer, ref_no_prefix: &str) {
        Mock::given(method("GET"))
            .and(path(format!("/repos/o/r/git/ref/{ref_no_prefix}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ref": format!("refs/{ref_no_prefix}"),
                "object": {"sha": "oldcommit", "type": "commit", "url": "x"}
            })))
            .expect(1)
            .mount(server)
            .await;

        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/commits/oldcommit"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sha": "oldcommit",
                "tree": {"sha": "oldtree", "url": "x"},
                "parents": []
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    /// One blob per file, each with its own sha, so a sha paired with the wrong path fails.
    async fn mock_blobs(server: &MockServer, names: &[&str]) {
        for name in names {
            let request = json!({"content": STANDARD.encode(name), "encoding": "base64"});
            let response = json!({"sha": format!("blob-{name}"), "url": "x"});
            mock_post(server, "blobs", request, response).await;
        }
    }

    /// Expect exactly one POST to `git/<endpoint>` with exactly this body.
    async fn mock_post(server: &MockServer, endpoint: &str, request: Value, response: Value) {
        Mock::given(method("POST"))
            .and(path(format!("/repos/o/r/git/{endpoint}")))
            .and(body_json(request))
            .respond_with(ResponseTemplate::new(201).set_body_json(response))
            .expect(1)
            .mount(server)
            .await;
    }

    async fn mock_ref_force_update(server: &MockServer, ref_no_prefix: &str, sha: &str) {
        Mock::given(method("PATCH"))
            .and(path(format!("/repos/o/r/git/refs/{ref_no_prefix}")))
            .and(body_json(json!({"sha": sha, "force": true})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(server)
            .await;
    }

    fn tree_item(path: &str) -> Value {
        json!({"path": path, "mode": "100644", "type": "blob", "sha": format!("blob-{path}")})
    }

    /// Tests run in parallel and share the temp dir, so file names must be unique per test.
    fn write_tmp(name: &str) -> PathBuf {
        let file = std::env::temp_dir().join(name);
        std::fs::write(&file, name).unwrap();
        file
    }

    async fn run_single(server: &MockServer, name: &str, target: Target) -> String {
        let file = write_tmp(name);
        let result = upload_single(&client(server), "o", "r", &file, target).await;
        let _ = std::fs::remove_file(&file);
        result.unwrap().to_string()
    }

    async fn run_batch(server: &MockServer, names: &[&str], target: Target) -> Vec<String> {
        let files: Vec<PathBuf> = names.iter().map(|name| write_tmp(name)).collect();
        let result = upload_batch(&client(server), "o", "r", &files, target).await;
        for file in &files {
            let _ = std::fs::remove_file(file);
        }
        result.unwrap().iter().map(EmbedUrl::to_string).collect()
    }

    // ── upload_single flows ────────────────────────────────────────────────────

    #[tokio::test]
    async fn upload_single_first_upload_no_existing_ref() {
        let server = MockServer::start().await;
        mock_ref_missing(&server, "uploads/issue/42").await;
        mock_blobs(&server, &["test_first_upload.png"]).await;
        mock_post(
            &server,
            "trees",
            json!({"tree": [tree_item("test_first_upload.png")]}),
            json!({"sha": "treesha"}),
        )
        .await;
        mock_post(
            &server,
            "commits",
            json!({"message": "upload test_first_upload.png", "tree": "treesha", "parents": []}),
            json!({"sha": "commitsha"}),
        )
        .await;
        mock_post(
            &server,
            "refs",
            json!({"ref": "refs/uploads/issue/42", "sha": "commitsha"}),
            json!({}),
        )
        .await;

        assert_eq!(
            run_single(&server, "test_first_upload.png", Target::Issue(42)).await,
            "https://github.com/o/r/blob/commitsha/test_first_upload.png?raw=true"
        );
    }

    #[tokio::test]
    async fn upload_single_repeat_upload_ref_exists() {
        let server = MockServer::start().await;
        mock_ref_exists(&server, "uploads/issue/42").await;
        mock_blobs(&server, &["test_repeat_upload.png"]).await;
        mock_post(
            &server,
            "trees",
            json!({"base_tree": "oldtree", "tree": [tree_item("test_repeat_upload.png")]}),
            json!({"sha": "treesha"}),
        )
        .await;
        mock_post(
            &server,
            "commits",
            json!({
                "message": "upload test_repeat_upload.png",
                "tree": "treesha",
                "parents": ["oldcommit"]
            }),
            json!({"sha": "commitsha"}),
        )
        .await;
        mock_ref_force_update(&server, "uploads/issue/42", "commitsha").await;

        assert_eq!(
            run_single(&server, "test_repeat_upload.png", Target::Issue(42)).await,
            "https://github.com/o/r/blob/commitsha/test_repeat_upload.png?raw=true"
        );
    }

    #[tokio::test]
    async fn target_pr_variant_uses_singular_pr_in_ref_path() {
        let server = MockServer::start().await;
        mock_ref_missing(&server, "uploads/pr/7").await;
        mock_blobs(&server, &["test_pr_upload.png"]).await;
        mock_post(
            &server,
            "trees",
            json!({"tree": [tree_item("test_pr_upload.png")]}),
            json!({"sha": "treesha"}),
        )
        .await;
        mock_post(
            &server,
            "commits",
            json!({"message": "upload test_pr_upload.png", "tree": "treesha", "parents": []}),
            json!({"sha": "commitsha"}),
        )
        .await;
        mock_post(
            &server,
            "refs",
            json!({"ref": "refs/uploads/pr/7", "sha": "commitsha"}),
            json!({}),
        )
        .await;

        assert_eq!(
            run_single(&server, "test_pr_upload.png", Target::Pr(7)).await,
            "https://github.com/o/r/blob/commitsha/test_pr_upload.png?raw=true"
        );
    }

    // ── upload_batch flows ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn upload_batch_two_files_first_upload_no_base_tree() {
        let server = MockServer::start().await;
        let names = ["batch1_alpha.png", "batch1_zulu.png"];
        mock_ref_missing(&server, "uploads/issue/1").await;
        mock_blobs(&server, &names).await;
        mock_post(
            &server,
            "trees",
            json!({"tree": [tree_item("batch1_alpha.png"), tree_item("batch1_zulu.png")]}),
            json!({"sha": "treesha"}),
        )
        .await;
        mock_post(
            &server,
            "commits",
            json!({
                "message": "upload 2 file(s): batch1_alpha.png, batch1_zulu.png",
                "tree": "treesha",
                "parents": []
            }),
            json!({"sha": "commitsha"}),
        )
        .await;
        mock_post(
            &server,
            "refs",
            json!({"ref": "refs/uploads/issue/1", "sha": "commitsha"}),
            json!({}),
        )
        .await;

        assert_eq!(
            run_batch(&server, &names, Target::Issue(1)).await,
            [
                "https://github.com/o/r/blob/commitsha/batch1_alpha.png?raw=true",
                "https://github.com/o/r/blob/commitsha/batch1_zulu.png?raw=true",
            ]
        );
    }

    #[tokio::test]
    async fn upload_batch_two_files_repeat_upload_with_base_tree() {
        let server = MockServer::start().await;
        let names = ["batch2_alpha.png", "batch2_zulu.png"];
        mock_ref_exists(&server, "uploads/issue/2").await;
        mock_blobs(&server, &names).await;
        mock_post(
            &server,
            "trees",
            json!({
                "base_tree": "oldtree",
                "tree": [tree_item("batch2_alpha.png"), tree_item("batch2_zulu.png")]
            }),
            json!({"sha": "treesha"}),
        )
        .await;
        mock_post(
            &server,
            "commits",
            json!({
                "message": "upload 2 file(s): batch2_alpha.png, batch2_zulu.png",
                "tree": "treesha",
                "parents": ["oldcommit"]
            }),
            json!({"sha": "commitsha"}),
        )
        .await;
        mock_ref_force_update(&server, "uploads/issue/2", "commitsha").await;

        assert_eq!(
            run_batch(&server, &names, Target::Issue(2)).await,
            [
                "https://github.com/o/r/blob/commitsha/batch2_alpha.png?raw=true",
                "https://github.com/o/r/blob/commitsha/batch2_zulu.png?raw=true",
            ]
        );
    }

    #[tokio::test]
    async fn upload_batch_preserves_input_order() {
        // The tree is sorted by path; the commit message and the URLs keep input order.
        let server = MockServer::start().await;
        let names = ["order_c.png", "order_a.png", "order_b.png"];
        mock_ref_missing(&server, "uploads/issue/3").await;
        mock_blobs(&server, &names).await;
        mock_post(
            &server,
            "trees",
            json!({"tree": [
                tree_item("order_a.png"),
                tree_item("order_b.png"),
                tree_item("order_c.png")
            ]}),
            json!({"sha": "treesha"}),
        )
        .await;
        mock_post(
            &server,
            "commits",
            json!({
                "message": "upload 3 file(s): order_c.png, order_a.png, order_b.png",
                "tree": "treesha",
                "parents": []
            }),
            json!({"sha": "commitsha"}),
        )
        .await;
        mock_post(
            &server,
            "refs",
            json!({"ref": "refs/uploads/issue/3", "sha": "commitsha"}),
            json!({}),
        )
        .await;

        assert_eq!(
            run_batch(&server, &names, Target::Issue(3)).await,
            [
                "https://github.com/o/r/blob/commitsha/order_c.png?raw=true",
                "https://github.com/o/r/blob/commitsha/order_a.png?raw=true",
                "https://github.com/o/r/blob/commitsha/order_b.png?raw=true",
            ]
        );
    }

    #[tokio::test]
    async fn upload_batch_single_file_matches_upload_single_shape() {
        let server = MockServer::start().await;
        mock_ref_missing(&server, "uploads/issue/4").await;
        mock_blobs(&server, &["batch_shape_single.png"]).await;
        mock_post(
            &server,
            "trees",
            json!({"tree": [tree_item("batch_shape_single.png")]}),
            json!({"sha": "treesha"}),
        )
        .await;
        mock_post(
            &server,
            "commits",
            json!({"message": "upload batch_shape_single.png", "tree": "treesha", "parents": []}),
            json!({"sha": "commitsha"}),
        )
        .await;
        mock_post(
            &server,
            "refs",
            json!({"ref": "refs/uploads/issue/4", "sha": "commitsha"}),
            json!({}),
        )
        .await;

        assert_eq!(
            run_batch(&server, &["batch_shape_single.png"], Target::Issue(4)).await,
            ["https://github.com/o/r/blob/commitsha/batch_shape_single.png?raw=true"]
        );
    }

    // ── compose_markdown tests ─────────────────────────────────────────────────

    #[test]
    fn compose_markdown_joins_with_newline() {
        let sha = "a".repeat(40);
        let urls = vec![
            embed_url("o", "r", &sha, "c.png"),
            embed_url("o", "r", &sha, "a.png"),
            embed_url("o", "r", &sha, "b.png"),
        ];
        let md = compose_markdown(&urls);
        let lines: Vec<&str> = md.split('\n').collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("c.png"));
        assert!(lines[1].contains("a.png"));
        assert!(lines[2].contains("b.png"));
        assert!(lines[0].starts_with("![](") && lines[0].ends_with(')'));
    }

    #[test]
    fn compose_markdown_single_url() {
        let sha = "b".repeat(40);
        let urls = vec![embed_url("o", "r", &sha, "img.png")];
        let md = compose_markdown(&urls);
        assert_eq!(
            md,
            format!("![](https://github.com/o/r/blob/{}/img.png?raw=true)", sha)
        );
        assert!(
            !md.ends_with('\n'),
            "single URL must not have trailing newline"
        );
    }
}
