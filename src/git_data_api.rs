use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::{DateTime, Utc};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};
use reqwest::{Method, RequestBuilder, Response};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::json;

use crate::error::{Error, Result};

const GITHUB_API: &str = "https://api.github.com";
const API_VERSION: &str = "2022-11-28";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
// Covers sending the image, so a large one on a slow link needs far longer than other calls.
const BLOB_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_RATE_LIMIT_WAIT_SECS: u64 = 120;

pub struct GitHubClient {
    pub http: reqwest::Client,
    pub base_url: String,
    pub token: String,
}

impl GitHubClient {
    pub fn new(token: String) -> Self {
        Self::with_base_url(token, GITHUB_API.to_string())
    }

    pub fn with_base_url(token: String, base_url: String) -> Self {
        Self {
            http: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .build()
                .expect("the TLS backend must initialize"),
            base_url,
            token,
        }
    }

    fn auth_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", self.token)).unwrap(),
        );
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "x-github-api-version",
            HeaderValue::from_static(API_VERSION),
        );
        headers.insert(USER_AGENT, HeaderValue::from_static("gh-agent-screenshot"));
        headers
    }

    async fn check_response(resp: Response) -> Result<Response> {
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status().as_u16();
        let header = |name| resp.headers().get(name).and_then(|v| v.to_str().ok());
        let quota_spent = header("x-ratelimit-remaining") == Some("0");
        let retry_after: Option<u64> = header("retry-after").and_then(|s| s.parse().ok());
        let message = resp.text().await.unwrap_or_default();
        let rate_limited =
            status == 429 || quota_spent || retry_after.is_some() || message.contains("rate limit");
        match status {
            401 => Err(Error::AuthFailure),
            403 | 429 if rate_limited => Err(Error::RateLimited {
                // GitHub asks for a minute when a secondary limit names no delay.
                retry_after: retry_after
                    .or((!quota_spent && message.contains("secondary rate limit")).then_some(60)),
            }),
            409 => Err(Error::EmptyRepo),
            _ => Err(Error::ApiError { status, message }),
        }
    }

    fn request(&self, method: Method, owner: &str, repo: &str, path: &str) -> RequestBuilder {
        self.http
            .request(
                method,
                format!("{}/repos/{owner}/{repo}/{path}", self.base_url),
            )
            .headers(self.auth_headers())
    }

    async fn send(req: RequestBuilder) -> Result<Response> {
        let retry = req.try_clone();
        match (Self::check_response(req.send().await?).await, retry) {
            // GitHub did not run the rejected request, so even a write is safe to repeat.
            (
                Err(Error::RateLimited {
                    retry_after: Some(secs),
                }),
                Some(retry),
            ) if secs <= MAX_RATE_LIMIT_WAIT_SECS => {
                eprintln!("GitHub rate limit reached; retrying in {secs} seconds.");
                tokio::time::sleep(Duration::from_secs(secs)).await;
                Self::check_response(retry.send().await?).await
            }
            (result, _) => result,
        }
    }

    async fn fetch<T: DeserializeOwned>(req: RequestBuilder) -> Result<T> {
        Ok(Self::send(req).await?.json().await?)
    }

    pub async fn create_blob(
        &self,
        owner: &str,
        repo: &str,
        content_bytes: &[u8],
    ) -> Result<String> {
        // A struct, not json!, which would copy the whole encoded image.
        #[derive(Serialize)]
        struct Body {
            content: String,
            encoding: &'static str,
        }
        let body = Body {
            content: STANDARD.encode(content_bytes),
            encoding: "base64",
        };
        let req = self
            .request(Method::POST, owner, repo, "git/blobs")
            .timeout(BLOB_TIMEOUT);
        Ok(Self::fetch::<Sha>(req.json(&body)).await?.sha)
    }

    pub async fn create_tree(
        &self,
        owner: &str,
        repo: &str,
        base_tree: Option<&str>,
        entries: &[TreeEntry],
    ) -> Result<String> {
        let tree: Vec<_> = entries
            .iter()
            .map(|e| json!({"path": e.path, "mode": "100644", "type": "blob", "sha": e.sha}))
            .collect();
        let mut body = json!({ "tree": tree });
        if let Some(base) = base_tree {
            body["base_tree"] = base.into();
        }
        let req = self.request(Method::POST, owner, repo, "git/trees");
        Ok(Self::fetch::<Sha>(req.json(&body)).await?.sha)
    }

    pub async fn create_commit(
        &self,
        owner: &str,
        repo: &str,
        message: &str,
        tree_sha: &str,
        parents: &[String],
    ) -> Result<String> {
        let body = json!({"message": message, "tree": tree_sha, "parents": parents});
        let req = self.request(Method::POST, owner, repo, "git/commits");
        Ok(Self::fetch::<Sha>(req.json(&body)).await?.sha)
    }

    pub async fn get_ref(
        &self,
        owner: &str,
        repo: &str,
        ref_no_prefix: &str,
    ) -> Result<Option<RefInfo>> {
        let path = format!("git/ref/{ref_no_prefix}");
        match Self::fetch::<RefResp>(self.request(Method::GET, owner, repo, &path)).await {
            Ok(r) => Ok(Some(r.into())),
            Err(Error::ApiError { status: 404, .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub async fn create_ref(
        &self,
        owner: &str,
        repo: &str,
        full_ref: &str,
        sha: &str,
    ) -> Result<()> {
        let req = self.request(Method::POST, owner, repo, "git/refs");
        Self::send(req.json(&json!({"ref": full_ref, "sha": sha}))).await?;
        Ok(())
    }

    pub async fn update_ref(
        &self,
        owner: &str,
        repo: &str,
        ref_no_prefix: &str,
        sha: &str,
        force: bool,
    ) -> Result<()> {
        let path = format!("git/refs/{ref_no_prefix}");
        let req = self.request(Method::PATCH, owner, repo, &path);
        Self::send(req.json(&json!({"sha": sha, "force": force}))).await?;
        Ok(())
    }

    pub async fn list_refs(
        &self,
        owner: &str,
        repo: &str,
        prefix_no_prefix: &str,
    ) -> Result<Vec<RefInfo>> {
        let path = format!("git/matching-refs/{prefix_no_prefix}");
        let refs: Vec<RefResp> = Self::fetch(self.request(Method::GET, owner, repo, &path)).await?;
        Ok(refs.into_iter().map(RefInfo::from).collect())
    }

    pub async fn get_commit_tree_sha(
        &self,
        owner: &str,
        repo: &str,
        commit_sha: &str,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct Commit {
            tree: Sha,
        }
        let path = format!("git/commits/{commit_sha}");
        let commit: Commit = Self::fetch(self.request(Method::GET, owner, repo, &path)).await?;
        Ok(commit.tree.sha)
    }

    pub async fn get_commit_date(
        &self,
        owner: &str,
        repo: &str,
        commit_sha: &str,
    ) -> Result<DateTime<Utc>> {
        #[derive(Deserialize)]
        struct Committer {
            date: DateTime<Utc>,
        }
        #[derive(Deserialize)]
        struct Commit {
            committer: Committer,
        }
        let path = format!("git/commits/{commit_sha}");
        let commit: Commit = Self::fetch(self.request(Method::GET, owner, repo, &path)).await?;
        Ok(commit.committer.date)
    }

    pub async fn delete_ref(&self, owner: &str, repo: &str, ref_no_prefix: &str) -> Result<()> {
        let path = format!("git/refs/{ref_no_prefix}");
        Self::send(self.request(Method::DELETE, owner, repo, &path)).await?;
        Ok(())
    }

    /// GitHub routes PR comments through /issues/{n}/comments — same endpoint for both.
    pub async fn create_comment(
        &self,
        owner: &str,
        repo: &str,
        issue_or_pr_number: u32,
        body: &str,
    ) -> Result<u64> {
        #[derive(Deserialize)]
        struct Comment {
            id: u64,
        }
        let path = format!("issues/{issue_or_pr_number}/comments");
        let req = self.request(Method::POST, owner, repo, &path);
        Ok(Self::fetch::<Comment>(req.json(&json!({ "body": body })))
            .await?
            .id)
    }

    async fn get_body(&self, owner: &str, repo: &str, path: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Resp {
            body: Option<String>,
        }
        let resp: Resp = Self::fetch(self.request(Method::GET, owner, repo, path)).await?;
        Ok(resp.body.unwrap_or_default())
    }

    async fn patch_body(&self, owner: &str, repo: &str, path: &str, body: &str) -> Result<()> {
        let req = self.request(Method::PATCH, owner, repo, path);
        Self::send(req.json(&json!({ "body": body }))).await?;
        Ok(())
    }

    // ponytail: read-then-PATCH is a TOCTOU race under concurrent edits; acceptable for a screenshot tool.
    async fn append(&self, owner: &str, repo: &str, path: &str, addition: &str) -> Result<()> {
        let existing = self.get_body(owner, repo, path).await?;
        self.patch_body(owner, repo, path, &append_body(&existing, addition))
            .await
    }

    pub async fn update_comment(
        &self,
        owner: &str,
        repo: &str,
        comment_id: u64,
        body: &str,
    ) -> Result<()> {
        self.patch_body(owner, repo, &format!("issues/comments/{comment_id}"), body)
            .await
    }

    pub async fn patch_issue_body(
        &self,
        owner: &str,
        repo: &str,
        issue_number: u32,
        body: &str,
    ) -> Result<()> {
        self.patch_body(owner, repo, &format!("issues/{issue_number}"), body)
            .await
    }

    pub async fn patch_pr_body(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u32,
        body: &str,
    ) -> Result<()> {
        self.patch_body(owner, repo, &format!("pulls/{pr_number}"), body)
            .await
    }

    pub async fn get_issue_body(
        &self,
        owner: &str,
        repo: &str,
        issue_number: u32,
    ) -> Result<String> {
        self.get_body(owner, repo, &format!("issues/{issue_number}"))
            .await
    }

    pub async fn get_pr_body(&self, owner: &str, repo: &str, pr_number: u32) -> Result<String> {
        self.get_body(owner, repo, &format!("pulls/{pr_number}"))
            .await
    }

    pub async fn get_comment_body(
        &self,
        owner: &str,
        repo: &str,
        comment_id: u64,
    ) -> Result<String> {
        self.get_body(owner, repo, &format!("issues/comments/{comment_id}"))
            .await
    }

    pub async fn append_issue_body(
        &self,
        owner: &str,
        repo: &str,
        issue_number: u32,
        addition: &str,
    ) -> Result<()> {
        self.append(owner, repo, &format!("issues/{issue_number}"), addition)
            .await
    }

    pub async fn append_pr_body(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u32,
        addition: &str,
    ) -> Result<()> {
        self.append(owner, repo, &format!("pulls/{pr_number}"), addition)
            .await
    }

    pub async fn append_comment(
        &self,
        owner: &str,
        repo: &str,
        comment_id: u64,
        addition: &str,
    ) -> Result<()> {
        self.append(
            owner,
            repo,
            &format!("issues/comments/{comment_id}"),
            addition,
        )
        .await
    }
}

/// Append `addition` after `existing`, blank-line separated. Empty existing → just addition.
pub fn append_body(existing: &str, addition: &str) -> String {
    if existing.trim().is_empty() {
        addition.to_string()
    } else {
        format!("{}\n\n{}", existing.trim_end(), addition)
    }
}

pub struct TreeEntry {
    pub path: String,
    pub sha: String,
}

pub struct RefInfo {
    pub ref_name: String,
    pub object_sha: String,
}

#[derive(Deserialize)]
struct Sha {
    sha: String,
}

#[derive(Deserialize)]
struct RefResp {
    #[serde(rename = "ref")]
    ref_name: String,
    object: Sha,
}

impl From<RefResp> for RefInfo {
    fn from(r: RefResp) -> Self {
        Self {
            ref_name: r.ref_name,
            object_sha: r.object.sha,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> GitHubClient {
        GitHubClient::with_base_url("test-token".into(), server.uri())
    }

    #[tokio::test]
    async fn create_blob_sends_base64_body_and_returns_sha() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/git/blobs"))
            .and(header("authorization", "Bearer test-token"))
            .and(header("user-agent", "gh-agent-screenshot"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(json!({"sha": "blobsha", "url": "x"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let sha = client(&server).create_blob("o", "r", b"hi").await.unwrap();
        assert_eq!(sha, "blobsha");
    }

    #[tokio::test]
    async fn create_blob_body_is_base64_encoded() {
        // "hi" base64 = "aGk="
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/git/blobs"))
            .and(wiremock::matchers::body_json(
                json!({"content": "aGk=", "encoding": "base64"}),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"sha": "abc"})))
            .expect(1)
            .mount(&server)
            .await;
        client(&server).create_blob("o", "r", b"hi").await.unwrap();
    }

    #[tokio::test]
    async fn create_tree_without_base_tree_omits_field() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/git/trees"))
            .and(wiremock::matchers::body_json(json!({
                "tree": [{"path":"img.png","mode":"100644","type":"blob","sha":"blobsha"}]
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"sha": "treesha"})))
            .expect(1)
            .mount(&server)
            .await;
        let sha = client(&server)
            .create_tree(
                "o",
                "r",
                None,
                &[TreeEntry {
                    path: "img.png".into(),
                    sha: "blobsha".into(),
                }],
            )
            .await
            .unwrap();
        assert_eq!(sha, "treesha");
    }

    #[tokio::test]
    async fn create_tree_with_base_tree_includes_field() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/git/trees"))
            .and(wiremock::matchers::body_json(json!({
                "base_tree": "xyz",
                "tree": [{"path":"img.png","mode":"100644","type":"blob","sha":"bs"}]
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"sha": "ts"})))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .create_tree(
                "o",
                "r",
                Some("xyz"),
                &[TreeEntry {
                    path: "img.png".into(),
                    sha: "bs".into(),
                }],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_commit_empty_parents_serializes_empty_array() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/git/commits"))
            .and(wiremock::matchers::body_json(
                json!({"message":"msg","tree":"ts","parents":[]}),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"sha": "csha"})))
            .expect(1)
            .mount(&server)
            .await;
        let sha = client(&server)
            .create_commit("o", "r", "msg", "ts", &[])
            .await
            .unwrap();
        assert_eq!(sha, "csha");
    }

    #[tokio::test]
    async fn create_commit_with_parent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/git/commits"))
            .and(wiremock::matchers::body_json(
                json!({"message":"m","tree":"t","parents":["p1"]}),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"sha": "c2"})))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .create_commit("o", "r", "m", "t", &["p1".to_string()])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn get_ref_returns_none_on_404() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/ref/uploads/issue/1"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message":"Not Found"})))
            .expect(1)
            .mount(&server)
            .await;
        let result = client(&server)
            .get_ref("o", "r", "uploads/issue/1")
            .await
            .unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn get_ref_returns_some_on_200() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/ref/uploads/issue/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ref": "refs/uploads/issue/1",
                "object": {"sha": "abc123", "type": "commit", "url": "x"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let info = client(&server)
            .get_ref("o", "r", "uploads/issue/1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.ref_name, "refs/uploads/issue/1");
        assert_eq!(info.object_sha, "abc123");
    }

    #[tokio::test]
    async fn create_ref_sends_full_ref_name() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/git/refs"))
            .and(wiremock::matchers::body_json(
                json!({"ref":"refs/uploads/issue/1","sha":"sha1"}),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .create_ref("o", "r", "refs/uploads/issue/1", "sha1")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn update_ref_uses_no_prefix_path_and_force_true() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/repos/o/r/git/refs/uploads/issue/1"))
            .and(wiremock::matchers::body_json(
                json!({"sha":"sha2","force":true}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .update_ref("o", "r", "uploads/issue/1", "sha2", true)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn list_refs_parses_array() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/matching-refs/uploads/issue"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"ref":"refs/uploads/issue/1","object":{"sha":"s1","type":"commit","url":"u"}}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let refs = client(&server)
            .list_refs("o", "r", "uploads/issue")
            .await
            .unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].ref_name, "refs/uploads/issue/1");
        assert_eq!(refs[0].object_sha, "s1");
    }

    #[tokio::test]
    async fn list_refs_returns_empty_vec_on_empty_array() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/matching-refs/uploads/issue"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let refs = client(&server)
            .list_refs("o", "r", "uploads/issue")
            .await
            .unwrap();
        assert!(refs.is_empty());
    }

    #[tokio::test]
    async fn delete_ref_accepts_204() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/repos/o/r/git/refs/uploads/issue/1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .delete_ref("o", "r", "uploads/issue/1")
            .await
            .unwrap();
    }

    // Error mapping tests

    async fn blob_error(response: ResponseTemplate) -> Error {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/git/blobs"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .create_blob("o", "r", b"x")
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn error_401_maps_to_auth_failure() {
        let err =
            blob_error(ResponseTemplate::new(401).set_body_json(json!({"message":"Bad creds"})))
                .await;
        assert!(matches!(err, Error::AuthFailure));
    }

    #[tokio::test]
    async fn error_403_with_rate_limit_header_zero_maps_to_rate_limited() {
        let err = blob_error(
            ResponseTemplate::new(403)
                .append_header("x-ratelimit-remaining", "0")
                .set_body_json(json!({"message":"Forbidden"})),
        )
        .await;
        assert!(matches!(err, Error::RateLimited { .. }));
    }

    #[tokio::test]
    async fn error_403_without_rate_limit_header_maps_to_api_error() {
        let err =
            blob_error(ResponseTemplate::new(403).set_body_json(json!({"message":"Forbidden"})))
                .await;
        assert!(matches!(err, Error::ApiError { status: 403, .. }));
    }

    #[tokio::test]
    async fn error_404_from_non_get_ref_maps_to_api_error() {
        let err =
            blob_error(ResponseTemplate::new(404).set_body_json(json!({"message":"Not Found"})))
                .await;
        assert!(matches!(err, Error::ApiError { status: 404, .. }));
    }

    #[tokio::test]
    async fn error_409_maps_to_empty_repo() {
        let err =
            blob_error(ResponseTemplate::new(409).set_body_json(json!({"message":"conflict"})))
                .await;
        assert!(matches!(err, Error::EmptyRepo));
    }

    #[tokio::test]
    async fn error_422_maps_to_api_error() {
        let err = blob_error(
            ResponseTemplate::new(422).set_body_json(json!({"message":"Unprocessable"})),
        )
        .await;
        assert!(matches!(err, Error::ApiError { status: 422, .. }));
    }

    #[tokio::test]
    async fn error_429_with_retry_after_header() {
        let err = blob_error(
            ResponseTemplate::new(429)
                .append_header("retry-after", "3600")
                .set_body_json(json!({"message":"too many requests"})),
        )
        .await;
        assert!(matches!(
            err,
            Error::RateLimited {
                retry_after: Some(3600)
            }
        ));
    }

    #[tokio::test]
    async fn status_403_with_rate_limit_text_maps_to_rate_limited() {
        let err =
            blob_error(ResponseTemplate::new(403).set_body_string("API rate limit exceeded for x"))
                .await;
        assert!(matches!(err, Error::RateLimited { retry_after: None }));
    }

    #[tokio::test]
    async fn secondary_limit_403_is_rate_limited_not_a_permissions_error() {
        let response = ResponseTemplate::new(403)
            .append_header("retry-after", "3600")
            .set_body_string("You have exceeded a secondary rate limit");
        let err = blob_error(response).await;
        assert!(matches!(
            err,
            Error::RateLimited {
                retry_after: Some(3600)
            }
        ));
    }

    #[tokio::test]
    async fn secondary_limit_without_a_delay_waits_a_minute() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_string("You have exceeded a secondary rate limit"),
            )
            .mount(&server)
            .await;
        let response = reqwest::get(server.uri()).await.unwrap();
        let err = GitHubClient::check_response(response).await.unwrap_err();
        assert!(matches!(
            err,
            Error::RateLimited {
                retry_after: Some(60)
            }
        ));
    }

    #[tokio::test]
    async fn rate_limited_request_waits_then_repeats_with_its_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).append_header("retry-after", "1"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::body_json(
                json!({"content": "eA==", "encoding": "base64"}),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"sha": "s"})))
            .expect(1)
            .mount(&server)
            .await;
        let start = std::time::Instant::now();
        let sha = client(&server).create_blob("o", "r", b"x").await.unwrap();
        assert_eq!(sha, "s");
        assert!(start.elapsed() >= Duration::from_secs(1));
    }

    #[tokio::test]
    async fn other_statuses_keep_code_and_raw_body() {
        for code in [304, 403, 404, 422, 500] {
            let body = if code == 304 { "" } else { "raw body" };
            let err = blob_error(ResponseTemplate::new(code).set_body_string(body)).await;
            assert!(
                matches!(&err, Error::ApiError { status, message } if *status == code && message == body),
                "{code}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn status_429_without_numeric_retry_after_has_none() {
        let date = "Wed, 21 Oct 2026 07:28:00 GMT";
        for response in [
            ResponseTemplate::new(429),
            ResponseTemplate::new(429).append_header("retry-after", date),
        ] {
            let err = blob_error(response).await;
            assert!(matches!(err, Error::RateLimited { retry_after: None }));
        }
    }

    #[tokio::test]
    async fn success_with_undecodable_body_maps_to_network() {
        let err = blob_error(ResponseTemplate::new(201)).await;
        assert!(matches!(err, Error::Network(_)));
    }

    #[tokio::test]
    async fn get_ref_maps_non_404_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(409))
            .mount(&server)
            .await;
        let result = client(&server).get_ref("o", "r", "x").await;
        assert!(matches!(result, Err(Error::EmptyRepo)));
    }

    #[tokio::test]
    async fn get_commit_tree_sha_reads_nested_sha_and_sends_api_headers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/commits/abc"))
            .and(header("authorization", "Bearer test-token"))
            .and(header("accept", "application/vnd.github+json"))
            .and(header("x-github-api-version", "2022-11-28"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"sha": "abc", "tree": {"sha": "treesha"}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let sha = client(&server)
            .get_commit_tree_sha("o", "r", "abc")
            .await
            .unwrap();
        assert_eq!(sha, "treesha");
    }

    #[tokio::test]
    async fn unit_methods_accept_empty_2xx_body() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200))
            .expect(6)
            .mount(&server)
            .await;
        let c = client(&server);
        c.create_ref("o", "r", "refs/x", "s").await.unwrap();
        c.update_ref("o", "r", "x", "s", false).await.unwrap();
        c.delete_ref("o", "r", "x").await.unwrap();
        c.update_comment("o", "r", 1, "b").await.unwrap();
        c.patch_issue_body("o", "r", 1, "b").await.unwrap();
        c.patch_pr_body("o", "r", 1, "b").await.unwrap();
    }

    #[tokio::test]
    async fn user_agent_header_sent_on_every_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/matching-refs/uploads"))
            .and(header("user-agent", "gh-agent-screenshot"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .list_refs("o", "r", "uploads")
            .await
            .unwrap();
    }

    // ── Issues/PRs REST API methods ────────────────────────────────────────────

    #[tokio::test]
    async fn create_comment_posts_to_issues_endpoint_and_returns_id() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/issues/42/comments"))
            .and(wiremock::matchers::body_json(json!({"body": "hello"})))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(json!({"id": 12345, "body": "hello"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let id = client(&server)
            .create_comment("o", "r", 42, "hello")
            .await
            .unwrap();
        assert_eq!(id, 12345);
    }

    #[tokio::test]
    async fn update_comment_patches_comment_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/repos/o/r/issues/comments/99"))
            .and(wiremock::matchers::body_json(json!({"body": "new"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": 99, "body": "new"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .update_comment("o", "r", 99, "new")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn patch_issue_body_patches_issue_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/repos/o/r/issues/42"))
            .and(wiremock::matchers::body_json(json!({"body": "text"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"number": 42})))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .patch_issue_body("o", "r", 42, "text")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn patch_pr_body_patches_pulls_endpoint_not_issues() {
        let server = MockServer::start().await;
        // Asserts the URL path is /pulls/, NOT /issues/ — PR bodies live on a
        // different endpoint than issue/PR comments, which both use /issues/.
        Mock::given(method("PATCH"))
            .and(path("/repos/o/r/pulls/7"))
            .and(wiremock::matchers::body_json(json!({"body": "text"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"number": 7})))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .patch_pr_body("o", "r", 7, "text")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn get_commit_date_parses_committer_date() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/git/commits/abc123"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sha": "abc123",
                "committer": {"date": "2024-01-15T12:34:56Z", "name": "x", "email": "y"},
                "author": {"date": "2024-01-15T12:34:56Z", "name": "x", "email": "y"},
                "message": "m",
                "tree": {"sha": "t", "url": "u"},
                "parents": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        let dt = client(&server)
            .get_commit_date("o", "r", "abc123")
            .await
            .unwrap();
        let expected = Utc.with_ymd_and_hms(2024, 1, 15, 12, 34, 56).unwrap();
        assert_eq!(dt, expected);
    }

    #[tokio::test]
    async fn create_comment_404_returns_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/o/r/issues/99/comments"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})))
            .mount(&server)
            .await;
        let err = client(&server)
            .create_comment("o", "r", 99, "body")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ApiError { status: 404, .. }));
    }

    // ── append_body / append_* ──────────────────────────────────────────────

    #[test]
    fn append_body_empty_existing_returns_addition_only() {
        assert_eq!(append_body("", "new"), "new");
        assert_eq!(append_body("   \n  ", "new"), "new");
    }

    #[test]
    fn append_body_non_empty_joins_with_blank_line() {
        assert_eq!(append_body("old", "new"), "old\n\nnew");
        assert_eq!(append_body("old\n", "new"), "old\n\nnew");
    }

    #[tokio::test]
    async fn get_issue_body_returns_empty_string_on_null_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/issues/42"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"number": 42, "body": null})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let body = client(&server).get_issue_body("o", "r", 42).await.unwrap();
        assert_eq!(body, "");
    }

    #[tokio::test]
    async fn get_pr_body_returns_empty_string_on_null_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/7"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"number": 7, "body": null})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let body = client(&server).get_pr_body("o", "r", 7).await.unwrap();
        assert_eq!(body, "");
    }

    #[tokio::test]
    async fn get_comment_body_returns_empty_string_on_null_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/issues/comments/99"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 99, "body": null})))
            .expect(1)
            .mount(&server)
            .await;
        let body = client(&server)
            .get_comment_body("o", "r", 99)
            .await
            .unwrap();
        assert_eq!(body, "");
    }

    #[tokio::test]
    async fn append_issue_body_gets_then_patches_joined_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/issues/42"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"number": 42, "body": "old"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/repos/o/r/issues/42"))
            .and(wiremock::matchers::body_json(json!({"body": "old\n\nnew"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"number": 42})))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .append_issue_body("o", "r", 42, "new")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn append_pr_body_gets_then_patches_joined_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/7"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"number": 7, "body": "old"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/repos/o/r/pulls/7"))
            .and(wiremock::matchers::body_json(json!({"body": "old\n\nnew"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"number": 7})))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .append_pr_body("o", "r", 7, "new")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn append_comment_gets_then_patches_joined_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/issues/comments/99"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": 99, "body": "old"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/repos/o/r/issues/comments/99"))
            .and(wiremock::matchers::body_json(json!({"body": "old\n\nnew"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 99})))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .append_comment("o", "r", 99, "new")
            .await
            .unwrap();
    }
}
