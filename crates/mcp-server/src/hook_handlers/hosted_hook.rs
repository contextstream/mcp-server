//! Optional calls to the endpoint named in a session's workspace hook rules.
use super::{hook_rules::Saving, journal::upload::UploadEntry};
use mcp_client::hook_rules::{self, Client, HookRules, MAX_BYTES};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Serialize)]
pub(crate) struct StopBody<'a> {
    // Keep the validated scope together with the request. Only the HTTP
    // headers use it, and no later config read can change the destination.
    #[serde(skip)]
    pub(super) client: Client<'a>,
    pub(super) session_key: &'a str,
    pub(super) turn: u32,
    pub(super) message: &'a str,
    pub(super) stop_hook_active: bool,
    pub(super) tree: Option<String>,
    pub(super) repo_key: Option<String>,
    pub(super) entries: Vec<UploadEntry>,
    /// Left out when there is none to name ([`super::hook_rules::Cache::runs`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) runs: Vec<uuid::Uuid>,
    /// Left out where the server does not take it.
    #[serde(flatten)]
    pub(super) saving: Option<Saving>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StopAnswer {
    pub(super) decision: Option<String>,
    pub(super) reason: Option<String>,
    pub(super) system_message: Option<String>,
}

/// `request_id` gets the server's id for this request as soon as an answer
/// begins, so that it is known also of one that says nothing usable or does
/// not end in time.
pub(crate) async fn stop_call(
    rules: &HookRules,
    mut body: StopBody<'_>,
    wait: Duration,
    request_id: &mut Option<String>,
) -> Option<StopAnswer> {
    let url = &rules.calls.stop.as_ref()?.url;
    if wait.is_zero() {
        return None;
    }
    body.client.timeout = wait;
    let mut response = body.client.answer(url, &body).await?;
    *request_id = hook_rules::request_id(&response);
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len().checked_add(chunk.len())? > MAX_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The answer begins in time and does not end: nothing of it is used, and
    /// the id it named is known.
    #[tokio::test]
    async fn an_answer_that_stalls_leaves_the_id_of_the_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nx-request-id: example-1\r\nContent-Length: 100\r\n\r\n{",
                )
                .await
                .unwrap();
            // Open until the call has given up.
            let _ = held.await;
        });
        let rules: HookRules =
            serde_json::from_value(json!({"version":1,"calls":{"stop":{"url":url}}})).unwrap();
        let body = StopBody {
            client: Client {
                api_url: &url,
                api_key: "example-key",
                workspace_id: None,
                project_id: None,
                timeout: Duration::ZERO,
            },
            session_key: "example",
            turn: 0,
            message: "Ready.",
            stop_hook_active: false,
            tree: None,
            repo_key: None,
            entries: Vec::new(),
            runs: Vec::new(),
            saving: None,
        };
        let mut id = None;
        let answer = stop_call(&rules, body, Duration::from_secs(1), &mut id).await;
        assert!(answer.is_none());
        assert_eq!(id.as_deref(), Some("example-1"));
        release.send(()).unwrap();
        server.await.unwrap();
    }
}
