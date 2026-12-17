//! Extract a stable Codex session identity for usage and cache affinity.
use axum::http::HeaderMap;
use uuid::Uuid;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionIdSource {
    MetadataSessionId,
    PromptCacheKey,
    Header,
    Generated,
}
#[derive(Debug, Clone)]
pub struct SessionIdResult {
    pub session_id: String,
    pub source: SessionIdSource,
    pub client_provided: bool,
}
pub fn extract_session_id(headers: &HeaderMap, body: &serde_json::Value) -> SessionIdResult {
    extract_responses_session(headers, body, "codex").unwrap_or_else(generate_new_session_id)
}
fn extract_responses_session(
    headers: &HeaderMap,
    body: &serde_json::Value,
    prefix: &str,
) -> Option<SessionIdResult> {
    let header = |name: &str| {
        headers
            .get(name)?
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|s| s.len() > 20)
    };
    let field = |path: &str| {
        body.pointer(path)?
            .as_str()
            .map(str::trim)
            .filter(|s| s.len() > 10)
    };
    // A child thread can share its parent's session. Prefer the most specific
    // ID, with request-scoped IDs only as a last resort for older clients.
    let (id, source) = header("thread-id")
        .map(|s| (s, SessionIdSource::Header))
        .or_else(|| {
            field("/client_metadata/thread_id").map(|s| (s, SessionIdSource::MetadataSessionId))
        })
        .or_else(|| {
            ["session_id", "x-session-id", "session-id"]
                .into_iter()
                .find_map(header)
                .map(|s| (s, SessionIdSource::Header))
        })
        .or_else(|| {
            field("/client_metadata/session_id")
                .or_else(|| field("/metadata/session_id"))
                .map(|s| (s, SessionIdSource::MetadataSessionId))
        })
        .or_else(|| field("/prompt_cache_key").map(|s| (s, SessionIdSource::PromptCacheKey)))
        .or_else(|| header("x-client-request-id").map(|s| (s, SessionIdSource::Header)))?;
    // previous_response_id is a response cursor, never a session identity.
    Some(SessionIdResult {
        session_id: format!("{prefix}_{id}"),
        source,
        client_provided: true,
    })
}

fn generate_new_session_id() -> SessionIdResult {
    SessionIdResult {
        session_id: Uuid::new_v4().to_string(),
        source: SessionIdSource::Generated,
        client_provided: false,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn test_codex_previous_response_id_is_not_stable_session_identity() {
        let headers = HeaderMap::new();
        let body = json!({
            "input": "Write a function",
            "previous_response_id": "resp_abc123def456789"
        });

        let result = extract_session_id(&headers, &body);

        assert!(!result.session_id.is_empty());
        assert_eq!(result.source, SessionIdSource::Generated);
        assert!(!result.client_provided);
    }
    #[test]
    fn test_codex_keeps_existing_response_session_headers() {
        let body = json!({ "input": "Write a function" });

        for header_name in [
            "session_id",
            "x-session-id",
            "session-id",
            "thread-id",
            "x-client-request-id",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                header_name,
                "d937243f-2702-4f20-97b6-c9682235ab81".parse().unwrap(),
            );

            let result = extract_session_id(&headers, &body);

            assert_eq!(
                result.session_id,
                "codex_d937243f-2702-4f20-97b6-c9682235ab81"
            );
            assert_eq!(result.source, SessionIdSource::Header);
            assert!(result.client_provided);
        }
    }

    #[test]
    fn test_codex_extracts_session_id_from_prompt_cache_key() {
        let headers = HeaderMap::new();
        let body = json!({
            "input": "Write a function",
            "prompt_cache_key": "01a281bf-8a7f-7442-81e2-f1e52d6fd1cc"
        });
        let result = extract_session_id(&headers, &body);
        assert_eq!(
            result.session_id,
            "codex_01a281bf-8a7f-7442-81e2-f1e52d6fd1cc"
        );
        assert_eq!(result.source, SessionIdSource::PromptCacheKey);
        assert!(result.client_provided);
    }
    #[test]
    fn stable_thread_and_session_ids_survive_rotating_request_ids() {
        let mut headers = HeaderMap::new();
        for request in ["request-1111111111111111", "request-2222222222222222"] {
            headers.insert("x-client-request-id", request.parse().unwrap());
            let mut body = json!({"client_metadata":{"thread_id":"specific-thread", "session_id":"root-session"},"metadata":{"session_id":"legacy-session"},"prompt_cache_key":"shared-cache"});
            for (expected, path) in [
                ("specific-thread", "/client_metadata/thread_id"),
                ("root-session", "/client_metadata/session_id"),
                ("legacy-session", "/metadata/session_id"),
                ("shared-cache", "/prompt_cache_key"),
            ] {
                assert_eq!(
                    extract_session_id(&headers, &body).session_id,
                    format!("codex_{expected}")
                );
                *body.pointer_mut(path).unwrap() = json!("  ");
            }
        }
        headers.insert("session-id", "shared-parent-session-id".parse().unwrap());
        for child in ["child-thread-1", "child-thread-2"] {
            let body = json!({"client_metadata":{"thread_id":child}});
            assert_eq!(
                extract_session_id(&headers, &body).session_id,
                format!("codex_{child}")
            );
        }
    }
}
