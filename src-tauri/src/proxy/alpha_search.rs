//! Copilot `/v1/alpha/search` adapter backed by Copilot `/responses` `web_search`.
//!
//! GitHub Copilot does not expose a native `/alpha/search` endpoint, so when
//! Codex sends standalone web-search commands (for any model, including
//! Chat-bridged models like Gemini 4), Atlas translates those commands into a
//! Copilot `/responses` request with the hosted `web_search` tool and tracks
//! bounded session-local references and page snapshots for follow-up `open`,
//! `find`, and `click` operations.

use super::{
    handler_config::CODEX_PARSER_CONFIG,
    handler_context::RequestContext,
    providers::{
        copilot_auth::{CopilotAuthError, CopilotModel},
        copilot_model_map::{is_selectable_model, transport_for, CopilotProtocol},
    },
    response_processor::{log_usage, read_decoded_body},
    server::ProxyState,
    ProxyError,
};
use crate::commands::CopilotAuthState;
use axum::{http::HeaderMap, response::IntoResponse, Json};
use chrono::{DateTime, FixedOffset, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::Manager;

const SESSION_TTL: Duration = Duration::from_secs(60 * 60);
const MAX_SESSIONS: usize = 128;
const MAX_URL_REFERENCES: usize = 256;
const MAX_SNAPSHOTS: usize = 16;
const MAX_SNAPSHOT_CHARS: usize = 20_000;

const DEFAULT_SEARCH_MODELS: &[&str] = &[
    "gpt-6-luna",
    "gpt-6.1-sol",
    "gpt-6-sol",
    "gpt-6.2-sol",
    "gpt-6-astra",
    "gpt-6.2-astra",
    "gpt-5.6-luna",
    "gpt-5.6-sol",
    "gpt-5.3-codex",
];

const IMAGE_UNSUPPORTED: &str = "Unsupported by GitHub Copilot web search: image_query. Do not retry this operation; use search_query for image-source pages.";
const SCREENSHOT_UNSUPPORTED: &str = "Unsupported by GitHub Copilot web search: screenshot. Do not retry this operation; open the URL for text content.";

const KNOWN_COMMANDS: &[&str] = &[
    "search_query",
    "image_query",
    "open",
    "click",
    "find",
    "screenshot",
    "finance",
    "weather",
    "sports",
    "time",
    "response_length",
];

#[derive(Debug, Clone, Serialize)]
pub struct AlphaSearchTextResult {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub domain: String,
    pub ref_id: String,
    pub snippet: String,
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AlphaSearchResponse {
    pub encrypted_output: Option<String>,
    pub output: String,
    pub results: Vec<AlphaSearchTextResult>,
}

#[derive(Debug, Clone)]
struct WebSearchSource {
    url: String,
    title: String,
    snippet: Option<String>,
}

#[derive(Debug, Clone)]
struct PageSnapshot {
    ref_id: String,
    source: AlphaSearchTextResult,
    text: String,
    links: Vec<AlphaSearchTextResult>,
}

#[derive(Debug)]
struct SearchSession {
    next_turn: usize,
    touched_at: Instant,
    references_by_id: IndexMap<String, AlphaSearchTextResult>,
    references_by_url: HashMap<String, String>,
    snapshots: IndexMap<String, PageSnapshot>,
}

impl SearchSession {
    fn new(now: Instant) -> Self {
        Self {
            next_turn: 0,
            touched_at: now,
            references_by_id: IndexMap::new(),
            references_by_url: HashMap::new(),
            snapshots: IndexMap::new(),
        }
    }
}

#[derive(Default)]
pub struct AlphaSearchSessionStore {
    sessions: Mutex<IndexMap<String, SearchSession>>,
}

impl AlphaSearchSessionStore {
    fn with_session<T>(
        &self,
        session_id: &str,
        f: impl FnOnce(&mut SearchSession, usize) -> T,
    ) -> T {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        sessions.retain(|_, session| now.duration_since(session.touched_at) < SESSION_TTL);

        let mut session = if let Some(existing) = sessions.shift_remove(session_id) {
            existing
        } else {
            if sessions.len() >= MAX_SESSIONS {
                sessions.shift_remove_index(0);
            }
            SearchSession::new(now)
        };
        session.touched_at = now;
        let turn = session.next_turn;
        session.next_turn = session.next_turn.saturating_add(1);
        let result = f(&mut session, turn);
        sessions.insert(session_id.to_string(), session);
        result
    }

    fn update_session<T>(&self, session_id: &str, f: impl FnOnce(&mut SearchSession) -> T) -> T {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let mut session = sessions
            .shift_remove(session_id)
            .unwrap_or_else(|| SearchSession::new(now));
        session.touched_at = now;
        let result = f(&mut session);
        sessions.insert(session_id.to_string(), session);
        result
    }
}

#[derive(Debug, Clone)]
struct RemotePageOperation {
    kind: &'static str,
    source: AlphaSearchTextResult,
    lineno: Option<usize>,
    pattern: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SearchQueryCmd {
    q: String,
    #[serde(default)]
    recency: Option<u64>,
    #[serde(default)]
    domains: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct OpenCmd {
    ref_id: String,
    #[serde(default)]
    lineno: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct ClickCmd {
    ref_id: String,
    id: usize,
}

#[derive(Debug, Deserialize)]
struct FindCmd {
    ref_id: String,
    pattern: String,
}

#[derive(Debug, Deserialize)]
struct TimeCmd {
    utc_offset: String,
}

struct PlannedTurn {
    session_id: String,
    turn_number: usize,
    next_ref_index: usize,
    output: Vec<String>,
    warnings: Vec<String>,
    result_refs: IndexMap<String, AlphaSearchTextResult>,
    remote_operations: Vec<Value>,
    remote_pages: Vec<RemotePageOperation>,
    response_length: String,
    live_access_allowed: bool,
}

fn parse_http_url(value: &str) -> Option<String> {
    let parsed = url::Url::parse(value.trim()).ok()?;
    match parsed.scheme() {
        "http" | "https" => Some(parsed.to_string()),
        _ => None,
    }
}

fn url_domain(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(ToString::to_string))
        .unwrap_or_default()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn add_url_reference(
    session: &mut SearchSession,
    source: &WebSearchSource,
    turn_number: usize,
    next_ref_index: &mut usize,
) -> Option<AlphaSearchTextResult> {
    let url = parse_http_url(&source.url)?;
    if let Some(existing_id) = session.references_by_url.get(&url).cloned() {
        if let Some(existing) = session.references_by_id.get_mut(&existing_id) {
            if existing.title == existing.url && !source.title.trim().is_empty() {
                existing.title = source.title.trim().to_string();
            }
            if let Some(snippet) = source
                .snippet
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                existing.snippet = snippet.to_string();
            }
            return Some(existing.clone());
        }
    }

    if session.references_by_id.len() >= MAX_URL_REFERENCES {
        if let Some((_, evicted)) = session.references_by_id.shift_remove_index(0) {
            session.references_by_url.remove(&evicted.url);
        }
    }

    let ref_id = format!("turn{turn_number}search{}", *next_ref_index);
    *next_ref_index += 1;
    let title = if source.title.trim().is_empty() {
        url.clone()
    } else {
        source.title.trim().to_string()
    };
    let snippet = source
        .snippet
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| title.clone());
    let entry = AlphaSearchTextResult {
        kind: "text_result",
        domain: url_domain(&url),
        ref_id: ref_id.clone(),
        snippet,
        title,
        url: url.clone(),
    };
    session.references_by_url.insert(url, ref_id.clone());
    session.references_by_id.insert(ref_id, entry.clone());
    Some(entry)
}

fn resolve_url_reference(
    session: &mut SearchSession,
    ref_id: &str,
    turn_number: usize,
    next_ref_index: &mut usize,
) -> Option<AlphaSearchTextResult> {
    if let Some(stored) = session.references_by_id.get(ref_id) {
        return Some(stored.clone());
    }
    let url = parse_http_url(ref_id)?;
    add_url_reference(
        session,
        &WebSearchSource {
            title: url.clone(),
            url,
            snippet: None,
        },
        turn_number,
        next_ref_index,
    )
}

fn get_snapshot(session: &mut SearchSession, ref_id: &str) -> Option<PageSnapshot> {
    let snapshot = session.snapshots.shift_remove(ref_id)?;
    session
        .snapshots
        .insert(ref_id.to_string(), snapshot.clone());
    Some(snapshot)
}

fn find_snapshot_by_url(session: &mut SearchSession, url: &str) -> Option<PageSnapshot> {
    let key = session
        .snapshots
        .iter()
        .find(|(_, snapshot)| snapshot.source.url == url)
        .map(|(k, _)| k.clone())?;
    get_snapshot(session, &key)
}

fn add_snapshot(
    session: &mut SearchSession,
    source: AlphaSearchTextResult,
    turn_number: usize,
    index: usize,
    text: &str,
    links: Vec<AlphaSearchTextResult>,
) -> PageSnapshot {
    let truncated = truncate_chars(text, MAX_SNAPSHOT_CHARS);
    if let Some(existing_key) = session
        .snapshots
        .iter()
        .find(|(_, snap)| snap.source.url == source.url)
        .map(|(k, _)| k.clone())
    {
        if let Some(mut existing) = session.snapshots.shift_remove(&existing_key) {
            existing.text = truncated;
            existing.links = links;
            session.snapshots.insert(existing_key, existing.clone());
            return existing;
        }
    }
    if session.snapshots.len() >= MAX_SNAPSHOTS {
        session.snapshots.shift_remove_index(0);
    }
    let ref_id = format!("turn{turn_number}view{index}");
    let snapshot = PageSnapshot {
        ref_id: ref_id.clone(),
        source,
        text: truncated,
        links,
    };
    session.snapshots.insert(ref_id, snapshot.clone());
    snapshot
}

fn render_snapshot(snapshot: &PageSnapshot, lineno: Option<usize>) -> String {
    let lines: Vec<&str> = snapshot.text.lines().collect();
    let (start, end) = match lineno {
        None => (0, lines.len()),
        Some(line) if !lines.is_empty() => {
            let clamped = line.min(lines.len().saturating_sub(1));
            let start = clamped.saturating_sub(10);
            let end = (start + 21).min(lines.len());
            (start, end)
        }
        Some(_) => (0, 0),
    };
    let numbered = lines[start..end]
        .iter()
        .enumerate()
        .map(|(i, line)| format!("L{}: {line}", start + i))
        .collect::<Vec<_>>()
        .join("\n");
    let links = snapshot
        .links
        .iter()
        .enumerate()
        .map(|(i, link)| format!("[{i}] {} — {} ({})", link.title, link.url, link.ref_id))
        .collect::<Vec<_>>()
        .join("\n");

    let mut parts = vec![format!(
        "Open {} ({})",
        snapshot.ref_id, snapshot.source.url
    )];
    if !numbered.is_empty() {
        parts.push(numbered);
    }
    if !links.is_empty() {
        parts.push(format!("Links:\n{links}"));
    }
    parts.join("\n")
}

fn find_in_snapshot(snapshot: &PageSnapshot, pattern: &str) -> Option<String> {
    let needle = pattern.to_lowercase();
    let matches: Vec<String> = snapshot
        .text
        .lines()
        .enumerate()
        .filter(|(_, line)| line.to_lowercase().contains(&needle))
        .take(20)
        .map(|(index, line)| format!("L{index}: {line}"))
        .collect();
    if matches.is_empty() {
        return None;
    }
    let mut out = vec![format!(
        "Find results for {} in {}:",
        serde_json::to_string(pattern).unwrap_or_else(|_| format!("\"{pattern}\"")),
        snapshot.ref_id
    )];
    out.extend(matches);
    Some(out.join("\n"))
}

fn format_time_offset(utc_offset: &str, now: DateTime<Utc>) -> Option<String> {
    let bytes = utc_offset.as_bytes();
    if bytes.len() != 6 || (bytes[0] != b'+' && bytes[0] != b'-') || bytes[3] != b':' {
        return None;
    }
    let hours: i32 = utc_offset[1..3].parse().ok()?;
    let minutes: i32 = utc_offset[4..6].parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    let total_secs = (hours * 3600 + minutes * 60) * if bytes[0] == b'+' { 1 } else { -1 };
    let offset = FixedOffset::east_opt(total_secs)?;
    let local = now.with_timezone(&offset);
    Some(format!(
        "Time at UTC{utc_offset}: {}",
        local.format("%Y-%m-%d %H:%M:%S")
    ))
}

fn supports_live_access(body: &Value) -> bool {
    match body.pointer("/settings/external_web_access") {
        None | Some(Value::Null) | Some(Value::Bool(true)) => true,
        Some(Value::String(mode)) => mode.eq_ignore_ascii_case("live"),
        _ => false,
    }
}

fn unavailable_reference(ref_id: &str) -> String {
    format!(
        "Reference {} is unavailable or expired. Search or open the URL again.",
        serde_json::to_string(ref_id).unwrap_or_else(|_| format!("\"{ref_id}\""))
    )
}

fn plan_turn(store: &AlphaSearchSessionStore, body: &Value, now: DateTime<Utc>) -> PlannedTurn {
    let session_id = body
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    let live_access_allowed = supports_live_access(body);
    let commands = body.get("commands").and_then(Value::as_object);
    let response_length = commands
        .and_then(|c| c.get("response_length"))
        .and_then(Value::as_str)
        .unwrap_or("medium")
        .to_string();

    store.with_session(&session_id, |session, turn_number| {
        let mut next_ref_index = 0usize;
        let mut output = Vec::new();
        let mut warnings = Vec::new();
        let mut result_refs = IndexMap::new();
        let mut remote_operations = Vec::new();
        let mut remote_pages = Vec::new();

        if let Some(cmds) = commands {
            if let Some(items) = cmds.get("search_query").and_then(Value::as_array) {
                for item in items {
                    if let Ok(cmd) = serde_json::from_value::<SearchQueryCmd>(item.clone()) {
                        let mut op = Map::new();
                        op.insert("operation".into(), json!("search_query"));
                        op.insert("q".into(), json!(cmd.q));
                        if let Some(recency) = cmd.recency {
                            op.insert("recency".into(), json!(recency));
                        }
                        if let Some(domains) = cmd.domains {
                            op.insert("domains".into(), json!(domains));
                        }
                        remote_operations.push(Value::Object(op));
                    }
                }
            }

            if cmds
                .get("image_query")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                warnings.push(IMAGE_UNSUPPORTED.to_string());
            }

            if let Some(items) = cmds.get("open").and_then(Value::as_array) {
                for item in items {
                    if let Ok(cmd) = serde_json::from_value::<OpenCmd>(item.clone()) {
                        if let Some(snapshot) = get_snapshot(session, &cmd.ref_id) {
                            output.push(render_snapshot(&snapshot, cmd.lineno));
                            result_refs.insert(snapshot.source.url.clone(), snapshot.source);
                            continue;
                        }
                        let Some(source) =
                            resolve_url_reference(session, &cmd.ref_id, turn_number, &mut next_ref_index)
                        else {
                            output.push(unavailable_reference(&cmd.ref_id));
                            continue;
                        };
                        let bypass_cache =
                            live_access_allowed && parse_http_url(&cmd.ref_id).is_some();
                        if !bypass_cache {
                            if let Some(cached) = find_snapshot_by_url(session, &source.url) {
                                output.push(render_snapshot(&cached, cmd.lineno));
                                result_refs.insert(source.url.clone(), source);
                                continue;
                            }
                        }
                        let mut op = json!({
                            "operation": "open",
                            "url": source.url,
                        });
                        if let Some(lineno) = cmd.lineno {
                            op["lineno"] = json!(lineno);
                        }
                        remote_operations.push(op);
                        remote_pages.push(RemotePageOperation {
                            kind: "open",
                            source: source.clone(),
                            lineno: cmd.lineno,
                            pattern: None,
                        });
                        result_refs.insert(source.url.clone(), source);
                    }
                }
            }

            if let Some(items) = cmds.get("click").and_then(Value::as_array) {
                for item in items {
                    if let Ok(cmd) = serde_json::from_value::<ClickCmd>(item.clone()) {
                        let source = get_snapshot(session, &cmd.ref_id)
                            .and_then(|parent| parent.links.get(cmd.id).cloned());
                        let Some(source) = source else {
                            output.push(unavailable_reference(&format!(
                                "{} link {}",
                                cmd.ref_id, cmd.id
                            )));
                            continue;
                        };
                        if let Some(cached) = find_snapshot_by_url(session, &source.url) {
                            output.push(render_snapshot(&cached, None));
                            result_refs.insert(source.url.clone(), source);
                            continue;
                        }
                        remote_operations.push(json!({
                            "operation": "open",
                            "url": source.url,
                        }));
                        remote_pages.push(RemotePageOperation {
                            kind: "open",
                            source: source.clone(),
                            lineno: None,
                            pattern: None,
                        });
                        result_refs.insert(source.url.clone(), source);
                    }
                }
            }

            if let Some(items) = cmds.get("find").and_then(Value::as_array) {
                for item in items {
                    if let Ok(cmd) = serde_json::from_value::<FindCmd>(item.clone()) {
                        let direct = get_snapshot(session, &cmd.ref_id);
                        let source = direct
                            .as_ref()
                            .map(|s| s.source.clone())
                            .or_else(|| {
                                resolve_url_reference(
                                    session,
                                    &cmd.ref_id,
                                    turn_number,
                                    &mut next_ref_index,
                                )
                            });
                        let Some(source) = source else {
                            output.push(unavailable_reference(&cmd.ref_id));
                            continue;
                        };
                        let snapshot =
                            direct.or_else(|| find_snapshot_by_url(session, &source.url));
                        if let Some(local) =
                            snapshot.as_ref().and_then(|s| find_in_snapshot(s, &cmd.pattern))
                        {
                            output.push(local);
                            result_refs.insert(source.url.clone(), source);
                            continue;
                        }
                        remote_operations.push(json!({
                            "operation": "find",
                            "url": source.url,
                            "pattern": cmd.pattern,
                        }));
                        remote_pages.push(RemotePageOperation {
                            kind: "find",
                            source: source.clone(),
                            lineno: None,
                            pattern: Some(cmd.pattern),
                        });
                        result_refs.insert(source.url.clone(), source);
                    }
                }
            }

            if cmds
                .get("screenshot")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                warnings.push(SCREENSHOT_UNSUPPORTED.to_string());
            }

            for key in ["finance", "weather", "sports"] {
                if let Some(items) = cmds.get(key).and_then(Value::as_array) {
                    for item in items {
                        if let Some(obj) = item.as_object() {
                            let mut op = obj.clone();
                            op.insert("operation".into(), json!(key));
                            remote_operations.push(Value::Object(op));
                        }
                    }
                }
            }

            if let Some(items) = cmds.get("time").and_then(Value::as_array) {
                for item in items {
                    if let Ok(cmd) = serde_json::from_value::<TimeCmd>(item.clone()) {
                        if let Some(formatted) = format_time_offset(&cmd.utc_offset, now) {
                            output.push(formatted);
                        } else {
                            warnings.push(format!(
                                "Invalid utc_offset for time operation: {}",
                                cmd.utc_offset
                            ));
                        }
                    }
                }
            }

            for key in cmds.keys() {
                if !KNOWN_COMMANDS.contains(&key.as_str()) {
                    warnings.push(format!(
                        "Unsupported by GitHub Copilot web search: {key}. Do not retry this operation."
                    ));
                }
            }
        }

        // If no structured commands were provided, fall back to any text input.
        if remote_operations.is_empty() && output.is_empty() && warnings.is_empty() {
            if let Some(input_text) = extract_input_query_text(body.get("input")) {
                remote_operations.push(json!({
                    "operation": "search_query",
                    "q": input_text,
                }));
            }
        }

        if !remote_operations.is_empty() && !live_access_allowed {
            let mode = body
                .pointer("/settings/external_web_access")
                .cloned()
                .unwrap_or(Value::Null);
            warnings.push(format!(
                "GitHub Copilot alpha search supports live retrieval only; external_web_access={mode} is unsupported. Do not retry this request in this mode."
            ));
        }

        PlannedTurn {
            session_id: session_id.clone(),
            turn_number,
            next_ref_index,
            output,
            warnings,
            result_refs,
            remote_operations,
            remote_pages,
            response_length,
            live_access_allowed,
        }
    })
}

fn extract_input_query_text(input: Option<&Value>) -> Option<String> {
    match input? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(content) = item.get("content").and_then(Value::as_array) {
                    for block in content {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                parts.push(trimmed.to_string());
                            }
                        }
                    }
                } else if let Some(text) = item.get("text").and_then(Value::as_str) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_string());
                    }
                }
            }
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

fn build_instruction(operations: &[Value], response_length: &str) -> String {
    let ops_json = serde_json::to_string_pretty(operations).unwrap_or_else(|_| "[]".to_string());
    [
        "The Operations JSON below is the complete and exclusive request for this response.",
        "Use web_search to execute every listed operation and only those operations. Do not validate, infer, or mention operations absent from the JSON; the adapter already handled them.",
        "Return only grounded results and citations for these operations. Do not discuss unrelated tasks or conversations.",
        "For search operations, honor every query, recency, domain, market, date, league, team, and locale constraint.",
        "For open operations, open the exact URL and return grounded page text plus cited links.",
        "For find operations, find the exact pattern in the specified URL and return matching context.",
        &format!("Requested response length: {response_length}."),
        &format!("Operations:\n{ops_json}"),
    ]
    .join("\n")
}

fn build_responses_web_search_tool(settings: Option<&Value>) -> Value {
    let mut tool = Map::new();
    tool.insert("type".into(), json!("web_search"));
    if let Some(settings) = settings.and_then(Value::as_object) {
        if let Some(filters) = settings.get("filters").and_then(Value::as_object) {
            let mut f = Map::new();
            if let Some(allowed) = filters
                .get("allowed_domains")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                f.insert("allowed_domains".into(), Value::Array(allowed.clone()));
            }
            if let Some(blocked) = filters
                .get("blocked_domains")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                f.insert("blocked_domains".into(), Value::Array(blocked.clone()));
            }
            if !f.is_empty() {
                tool.insert("filters".into(), Value::Object(f));
            }
        }
        if let Some(location) = settings.get("user_location").filter(|v| v.is_object()) {
            tool.insert("user_location".into(), location.clone());
        }
        if let Some(size) = settings.get("search_context_size").and_then(Value::as_str) {
            tool.insert("search_context_size".into(), json!(size));
        }
    }
    Value::Object(tool)
}

fn build_responses_payload(request: &Value, model: &str, instruction: &str) -> Value {
    let mut payload = json!({
        "model": model,
        "input": instruction,
        "tools": [build_responses_web_search_tool(request.get("settings"))],
        "tool_choice": "required",
        "store": false,
        "stream": false,
        "include": ["web_search_call.action.sources"],
    });
    if let Some(reasoning) = request.get("reasoning").filter(|v| v.is_object()) {
        payload["reasoning"] = reasoning.clone();
    }
    if let Some(max_tokens) = request.get("max_output_tokens").and_then(Value::as_u64) {
        payload["max_output_tokens"] = json!(max_tokens);
    }
    payload
}

fn extract_web_search_result(response: &Value) -> (String, Vec<WebSearchSource>) {
    let mut text_parts = Vec::new();
    let mut sources = Vec::new();
    let mut seen_urls = HashSet::new();

    if let Some(output) = response.get("output").and_then(Value::as_array) {
        for item in output {
            match item.get("type").and_then(Value::as_str) {
                Some("message") => {
                    if let Some(content) = item.get("content").and_then(Value::as_array) {
                        for block in content {
                            if block.get("type").and_then(Value::as_str) != Some("output_text") {
                                continue;
                            }
                            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                            if !text.is_empty() {
                                text_parts.push(text.to_string());
                            }
                            if let Some(annotations) =
                                block.get("annotations").and_then(Value::as_array)
                            {
                                for ann in annotations {
                                    if ann.get("type").and_then(Value::as_str)
                                        != Some("url_citation")
                                    {
                                        continue;
                                    }
                                    let Some(url) = ann
                                        .get("url")
                                        .and_then(Value::as_str)
                                        .filter(|u| !u.is_empty())
                                    else {
                                        continue;
                                    };
                                    if !seen_urls.insert(url.to_string()) {
                                        continue;
                                    }
                                    let title = ann
                                        .get("title")
                                        .and_then(Value::as_str)
                                        .filter(|t| !t.is_empty())
                                        .unwrap_or(url)
                                        .to_string();
                                    let snippet = snippet_around_citation(
                                        text,
                                        ann.get("start_index").and_then(Value::as_u64),
                                        ann.get("end_index").and_then(Value::as_u64),
                                    );
                                    sources.push(WebSearchSource {
                                        url: url.to_string(),
                                        title,
                                        snippet,
                                    });
                                }
                            }
                        }
                    }
                }
                Some("web_search_call") => {
                    if let Some(action_sources) =
                        item.pointer("/action/sources").and_then(Value::as_array)
                    {
                        for src in action_sources {
                            let Some(url) = src
                                .get("url")
                                .and_then(Value::as_str)
                                .filter(|u| !u.is_empty())
                            else {
                                continue;
                            };
                            if !seen_urls.insert(url.to_string()) {
                                continue;
                            }
                            let title = src
                                .get("title")
                                .and_then(Value::as_str)
                                .filter(|t| !t.is_empty())
                                .unwrap_or(url)
                                .to_string();
                            sources.push(WebSearchSource {
                                url: url.to_string(),
                                title,
                                snippet: None,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    (text_parts.join("\n\n"), sources)
}

fn snippet_around_citation(
    text: &str,
    start_idx: Option<u64>,
    end_idx: Option<u64>,
) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let start = start_idx
        .map(|s| (s as usize).min(len).saturating_sub(120))
        .unwrap_or(0);
    let end = end_idx
        .map(|e| ((e as usize).min(len) + 120).min(len))
        .unwrap_or(len);
    let slice: String = chars[start..end].iter().collect();
    let trimmed = slice.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn extract_markdown_links(text: &str) -> Vec<WebSearchSource> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' && (i == 0 || bytes[i - 1] != b'!') {
            if let Some(close_bracket) = text[i + 1..].find(']') {
                let title_end = i + 1 + close_bracket;
                let title = &text[i + 1..title_end];
                if !title.contains('\n') && text[title_end + 1..].starts_with('(') {
                    let url_start = title_end + 2;
                    if let Some(close_paren) = text[url_start..].find(')') {
                        let url = text[url_start..url_start + close_paren].trim();
                        if (url.starts_with("http://") || url.starts_with("https://"))
                            && !url.chars().any(char::is_whitespace)
                        {
                            out.push(WebSearchSource {
                                title: title.trim().to_string(),
                                url: url.to_string(),
                                snippet: None,
                            });
                            i = url_start + close_paren + 1;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    out
}

pub(crate) fn select_responses_search_model(
    requested_model: Option<&str>,
    models: &[CopilotModel],
) -> Option<String> {
    let supports_responses = |model: &CopilotModel| {
        is_selectable_model(model)
            && transport_for(model).is_some_and(|t| t.protocol == CopilotProtocol::Responses)
    };

    if let Some(requested) = requested_model.map(str::trim).filter(|m| !m.is_empty()) {
        if let Some(matched) = models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(requested) && supports_responses(m))
        {
            return Some(matched.id.clone());
        }
    }

    for candidate in DEFAULT_SEARCH_MODELS {
        if let Some(matched) = models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(candidate) && supports_responses(m))
        {
            return Some(matched.id.clone());
        }
    }

    models
        .iter()
        .find(|m| supports_responses(m))
        .map(|m| m.id.clone())
}

async fn resolve_copilot_search_model(
    state: &ProxyState,
    ctx: &RequestContext,
    requested_model: Option<&str>,
) -> Result<String, ProxyError> {
    #[cfg(test)]
    if let Ok(fixture) = super::forwarder::TEST_COPILOT.try_with(Clone::clone) {
        return select_responses_search_model(requested_model, &fixture.models).ok_or_else(|| {
            ProxyError::ConfigError(
                "No Copilot model supporting /responses is available for alpha search".into(),
            )
        });
    }

    let app_handle = state.app_handle.as_ref().ok_or_else(|| {
        ProxyError::ConfigError(
            "GitHub Copilot authentication is unavailable for alpha search".into(),
        )
    })?;
    let copilot_state = app_handle.state::<CopilotAuthState>();
    let copilot_auth = copilot_state.0.read().await;
    let account_id = ctx
        .provider
        .meta
        .as_ref()
        .and_then(|meta| meta.managed_account_id_for("github_copilot"));
    let models = match account_id.as_deref() {
        Some(id) => copilot_auth.load_cached_models_for_account(id).await,
        None => copilot_auth.load_cached_models().await,
    }
    .map_err(|err| match err {
        CopilotAuthError::AuthorizationPending
        | CopilotAuthError::AccessDenied
        | CopilotAuthError::ExpiredToken
        | CopilotAuthError::GitHubTokenInvalid
        | CopilotAuthError::NoCopilotSubscription
        | CopilotAuthError::AccountNotFound(_) => {
            ProxyError::AuthError(format!("GitHub Copilot authentication failed: {err}"))
        }
        _ => ProxyError::ForwardFailed(format!(
            "Failed to load GitHub Copilot models for alpha search: {err}"
        )),
    })?;

    select_responses_search_model(requested_model, &models).ok_or_else(|| {
        ProxyError::ConfigError(
            "No Copilot model supporting /responses is available for alpha search".into(),
        )
    })
}

pub async fn handle_copilot_alpha_search(
    state: ProxyState,
    mut ctx: RequestContext,
    body: Value,
    headers: HeaderMap,
) -> Result<axum::response::Response, ProxyError> {
    if !body.is_object() {
        return Err(ProxyError::InvalidRequest(
            "Alpha search requires a JSON object body".into(),
        ));
    }

    let mut plan = plan_turn(&state.alpha_search_sessions, &body, Utc::now());

    if !plan.remote_operations.is_empty() && plan.live_access_allowed {
        let requested_model = body.get("model").and_then(Value::as_str);
        let search_model = resolve_copilot_search_model(&state, &ctx, requested_model).await?;
        let instruction = build_instruction(&plan.remote_operations, &plan.response_length);
        let responses_payload = build_responses_payload(&body, &search_model, &instruction);

        let forwarder = ctx.create_forwarder(&state);
        let mut result = forwarder
            .forward_request(
                http::Method::POST,
                "/responses",
                responses_payload,
                headers,
                &ctx.provider,
                &mut ctx.reasoning_effort,
            )
            .await?;

        let _connection_guard = result.connection_guard.take();
        let outbound_model = result
            .outbound_model
            .take()
            .unwrap_or_else(|| search_model.clone());
        ctx.outbound_model = Some(outbound_model.clone());

        let (_, status, body_bytes) = read_decoded_body(result.response, ctx.tag).await?;
        let responses_json: Value = serde_json::from_slice(&body_bytes).map_err(|err| {
            ProxyError::TransformError(format!(
                "Failed to parse Copilot /responses web_search output: {err}"
            ))
        })?;

        if let Some(usage) = (CODEX_PARSER_CONFIG.response_parser)(&responses_json) {
            let latency_ms = ctx.start_time.elapsed().as_millis() as u64;
            let session_id = Some(ctx.session_id.clone());
            let client = ctx.client.clone();
            let reasoning_effort = ctx.reasoning_effort.clone();
            let provider_id = ctx.provider.id.clone();
            let request_model = ctx.request_model.clone();
            let state_clone = state.clone();
            tokio::spawn(async move {
                log_usage(
                    &state_clone,
                    &provider_id,
                    "codex",
                    &outbound_model,
                    &request_model,
                    usage,
                    latency_ms,
                    None,
                    false,
                    status.as_u16(),
                    session_id,
                    reasoning_effort,
                    client,
                )
                .await;
            });
        }

        let (answer_text, sources) = extract_web_search_result(&responses_json);
        let answer_text = if answer_text.trim().is_empty() {
            "GitHub Copilot web search returned no text.".to_string()
        } else {
            answer_text
        };

        let cited: Vec<WebSearchSource> = sources
            .iter()
            .filter(|s| s.snippet.is_some())
            .cloned()
            .collect();
        let relevant_sources = if !cited.is_empty() { cited } else { sources };

        state
            .alpha_search_sessions
            .update_session(&plan.session_id, |session| {
                let mut remote_refs = Vec::new();
                for source in &relevant_sources {
                    if let Some(entry) = add_url_reference(
                        session,
                        source,
                        plan.turn_number,
                        &mut plan.next_ref_index,
                    ) {
                        plan.result_refs.insert(entry.url.clone(), entry.clone());
                        remote_refs.push(entry);
                    }
                }

                if plan.remote_pages.is_empty() {
                    plan.output.push(answer_text.clone());
                    if !remote_refs.is_empty() {
                        let lines = std::iter::once("Sources:".to_string())
                            .chain(
                                remote_refs
                                    .iter()
                                    .map(|r| format!("- [{}] {} — {}", r.ref_id, r.title, r.url)),
                            )
                            .collect::<Vec<_>>()
                            .join("\n");
                        plan.output.push(lines);
                    }
                } else {
                    let mut md_refs = Vec::new();
                    for link in extract_markdown_links(&answer_text) {
                        if let Some(entry) = add_url_reference(
                            session,
                            &link,
                            plan.turn_number,
                            &mut plan.next_ref_index,
                        ) {
                            md_refs.push(entry);
                        }
                    }

                    for (idx, page) in plan.remote_pages.iter().enumerate() {
                        let target = add_url_reference(
                            session,
                            &WebSearchSource {
                                url: page.source.url.clone(),
                                title: page.source.title.clone(),
                                snippet: Some(answer_text.clone()),
                            },
                            plan.turn_number,
                            &mut plan.next_ref_index,
                        )
                        .unwrap_or_else(|| page.source.clone());
                        plan.result_refs.insert(target.url.clone(), target.clone());

                        let mut link_map: IndexMap<String, AlphaSearchTextResult> = IndexMap::new();
                        for candidate in md_refs.iter().chain(remote_refs.iter()) {
                            if candidate.url != target.url {
                                link_map
                                    .entry(candidate.url.clone())
                                    .or_insert_with(|| candidate.clone());
                            }
                        }
                        let links: Vec<AlphaSearchTextResult> = link_map.into_values().collect();

                        if page.kind == "find" {
                            let pattern = page.pattern.as_deref().unwrap_or("");
                            plan.output.push(format!(
                                "Find results for {} in {}:\n{answer_text}",
                                serde_json::to_string(pattern)
                                    .unwrap_or_else(|_| format!("\"{pattern}\"")),
                                target.url
                            ));
                            if find_snapshot_by_url(session, &target.url).is_none() {
                                add_snapshot(
                                    session,
                                    target,
                                    plan.turn_number,
                                    idx,
                                    &answer_text,
                                    links,
                                );
                            }
                        } else {
                            let snapshot = add_snapshot(
                                session,
                                target,
                                plan.turn_number,
                                idx,
                                &answer_text,
                                links,
                            );
                            plan.output.push(render_snapshot(&snapshot, page.lineno));
                        }
                    }
                }
            });
    }

    if !plan.warnings.is_empty() {
        let warning_block = plan
            .warnings
            .iter()
            .map(|w| format!("Warning: {w}"))
            .collect::<Vec<_>>()
            .join("\n");
        plan.output.push(warning_block);
    }

    let response = AlphaSearchResponse {
        encrypted_output: None,
        output: plan.output.join("\n\n"),
        results: plan.result_refs.into_values().collect(),
    };
    Ok(Json(response).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::{
        forwarder::{CopilotFixture, TEST_COPILOT},
        server::ProxyServer,
        types::ProxyConfig,
    };
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
        Router,
    };
    use std::sync::Arc;
    use tower::Service;

    fn copilot_model(id: &str, endpoints: &[&str]) -> CopilotModel {
        CopilotModel {
            id: id.into(),
            model_type: "chat".into(),
            model_picker_enabled: true,
            supported_endpoints: endpoints.iter().map(|e| e.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn selects_responses_model_and_redirects_chat_only_models() {
        let models = vec![
            copilot_model("gemini-4-neon", &["/chat/completions"]),
            copilot_model("gpt-6-luna", &["/responses"]),
            copilot_model("gpt-6.1-sol", &["/responses"]),
        ];
        assert_eq!(
            select_responses_search_model(Some("gemini-4-neon"), &models).as_deref(),
            Some("gpt-6-luna")
        );
        assert_eq!(
            select_responses_search_model(Some("gpt-6.1-sol"), &models).as_deref(),
            Some("gpt-6.1-sol")
        );
    }

    #[test]
    fn evaluates_time_and_warns_on_unsupported_commands() {
        let store = AlphaSearchSessionStore::default();
        let now = DateTime::parse_from_rfc3339("2026-12-06T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let plan = plan_turn(
            &store,
            &json!({
                "id": "s1",
                "model": "gemini-4-neon",
                "commands": {
                    "time": [{"utc_offset": "+08:00"}],
                    "image_query": [{"q": "cat"}],
                    "screenshot": [{"ref_id": "turn0view0", "pageno": 0}]
                }
            }),
            now,
        );
        assert!(plan.remote_operations.is_empty());
        assert_eq!(plan.output, vec!["Time at UTC+08:00: 2026-12-06 08:00:00"]);
        assert_eq!(plan.warnings.len(), 2);
    }

    #[tokio::test]
    async fn alpha_search_bridges_gemini_request_to_copilot_responses_and_tracks_refs() {
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let capture = captured.clone();
        let upstream = Router::new().fallback(move |req: Request<Body>| {
            let capture = capture.clone();
            async move {
                let (_, body) = req.into_parts();
                let value: Value =
                    serde_json::from_slice(&to_bytes(body, 1024 * 1024).await.unwrap()).unwrap();
                capture.lock().unwrap().push(value.clone());
                let input = value["input"].as_str().unwrap_or("");
                if input.contains("\"operation\": \"open\"") {
                    return Json(json!({
                        "id": "resp_open",
                        "model": "gpt-6-luna",
                        "output": [{
                            "type": "message",
                            "role": "assistant",
                            "content": [{
                                "type": "output_text",
                                "text": "Rust 1.100.1 release notes\nReleased November 27, 2026\nSee [Download](https://www.rust-lang.org/tools/install)",
                                "annotations": []
                            }]
                        }],
                        "usage": {"input_tokens": 10, "output_tokens": 20}
                    }))
                    .into_response();
                }
                Json(json!({
                    "id": "resp_search",
                    "model": "gpt-6-luna",
                    "output": [
                        {
                            "type": "web_search_call",
                            "status": "completed",
                            "action": {
                                "type": "search",
                                "query": "latest Rust release",
                                "sources": [{"url": "https://blog.rust-lang.org/2026/11/27/Rust-1.100.1/", "title": "Announcing Rust 1.100.1"}]
                            }
                        },
                        {
                            "type": "message",
                            "role": "assistant",
                            "content": [{
                                "type": "output_text",
                                "text": "Rust 1.100.1 was released on November 27, 2026.",
                                "annotations": [{
                                    "type": "url_citation",
                                    "url": "https://blog.rust-lang.org/2026/11/27/Rust-1.100.1/",
                                    "title": "Announcing Rust 1.100.1",
                                    "start_index": 0,
                                    "end_index": 47
                                }]
                            }]
                        }
                    ],
                    "usage": {"input_tokens": 12, "output_tokens": 18}
                }))
                .into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let db = Arc::new(crate::database::Database::memory().unwrap());
        let mut provider =
            crate::provider::Provider::with_id("copilot".into(), "Copilot".into(), json!({}));
        provider.meta = Some(crate::ProviderMeta {
            provider_type: Some("github_copilot".into()),
            ..Default::default()
        });
        db.save_provider("codex", &provider).unwrap();
        db.set_current_provider("codex", &provider.id).unwrap();
        let proxy = ProxyServer::new(ProxyConfig::default(), db, None);
        let mut app = proxy.build_router();

        let fixture = CopilotFixture {
            token: "test-token".into(),
            endpoint: format!("http://{addr}"),
            models: vec![
                copilot_model("gemini-4-neon", &["/chat/completions"]),
                copilot_model("gpt-6-luna", &["/responses"]),
            ],
            client: reqwest::Client::new(),
        };

        TEST_COPILOT
            .scope(fixture, async {
                // Turn 1: search_query from gemini-4-neon redirects to gpt-6-luna /responses
                let req = Request::post("/v1/alpha/search")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "id": "sess-1",
                            "model": "gemini-4-neon",
                            "commands": {
                                "search_query": [{"q": "latest Rust release"}]
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap();
                let resp = app.call(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let body: Value =
                    serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap())
                        .unwrap();
                assert!(body["output"].as_str().unwrap().contains("Rust 1.100.1"));
                let ref_id = body["results"][0]["ref_id"].as_str().unwrap().to_string();
                assert_eq!(ref_id, "turn0search0");
                assert_eq!(
                    body["results"][0]["url"],
                    "https://blog.rust-lang.org/2026/11/27/Rust-1.100.1/"
                );

                // Turn 2: open using the ref_id returned in Turn 1
                let req = Request::post("/v1/alpha/search")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "id": "sess-1",
                            "model": "gemini-4-neon",
                            "commands": {
                                "open": [{"ref_id": ref_id}]
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap();
                let resp = app.call(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let open_body: Value =
                    serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap())
                        .unwrap();
                assert!(open_body["output"]
                    .as_str()
                    .unwrap()
                    .contains("L0: Rust 1.100.1 release notes"));

                // Turn 3: find inside cached snapshot (no upstream call needed)
                let count_before = captured.lock().unwrap().len();
                let req = Request::post("/v1/alpha/search")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "id": "sess-1",
                            "model": "gemini-4-neon",
                            "commands": {
                                "find": [{"ref_id": "turn1view0", "pattern": "November"}]
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap();
                let resp = app.call(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let find_body: Value =
                    serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap())
                        .unwrap();
                assert!(find_body["output"]
                    .as_str()
                    .unwrap()
                    .contains("L1: Released November 27, 2026"));
                assert_eq!(captured.lock().unwrap().len(), count_before);
            })
            .await;

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0]["model"], "gpt-6-luna");
        assert_eq!(reqs[0]["tools"][0]["type"], "web_search");
    }
}
