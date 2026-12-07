//! Outbound inline-image trimming for oversized Codex proxy payloads.
//!
//! GitHub Copilot enforces tighter HTTP request-body caps on `/chat/completions`
//! (around 5 MiB) than on `/responses` (~32 MiB). Screenshot-heavy sessions
//! (such as browser or CUA loops) can exceed the HTTP body limit well before
//! token-based auto-compaction triggers.
//!
//! This module trims only the outbound JSON copy sent upstream, leaving client
//! conversation history intact:
//! - Proactive soft cap on Chat Completions (4.5 MiB) evicts older inline
//!   images in one batch while preserving the most recent tool-image turns, and
//!   records a sticky per-session watermark so subsequent turns keep a stable
//!   prompt-cache prefix.
//! - Reactive fallback on upstream HTTP 413 trims older inline images on both
//!   Chat Completions and Responses payloads and retries once.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

use super::forwarder::CodexUpstreamFormat;
use super::providers::codex_chat_history::is_call_output_item_type;

/// Soft byte threshold for proactive Chat Completions image eviction (4.5 MiB),
/// leaving headroom below GitHub Copilot's observed ~5 MiB gateway limit.
pub(crate) const CHAT_COMPLETIONS_SOFT_BODY_LIMIT_BYTES: usize = 4_500 * 1024;

/// Number of newest inline tool-image groups to keep during proactive trimming.
const PROACTIVE_KEEP_RECENT_TOOL_IMAGE_TURNS: usize = 2;

/// Number of newest inline tool-image groups to keep on the first reactive 413 pass.
const REACTIVE_KEEP_RECENT_TOOL_IMAGE_TURNS: usize = 1;

const OMITTED_TOOL_IMAGE_PLACEHOLDER: &str =
    "[copilot-bridge-atlas: earlier tool image omitted to stay under upstream request size limit]";
const OMITTED_USER_IMAGE_PLACEHOLDER: &str =
    "[copilot-bridge-atlas: earlier user image omitted to stay under upstream request size limit]";

const TOOL_MEDIA_HEADER_PREFIX: &str = "[copilot-bridge-atlas: media output of tool call ";
const MAX_TRACKED_SESSIONS: usize = 256;

/// Inline base64 image accounting for diagnostics and error reporting.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InlineImageStats {
    pub count: usize,
    pub bytes: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TrimReport {
    pub trimmed_images: usize,
    pub trimmed_tool_images: usize,
    pub trimmed_user_images: usize,
    pub reclaimed_bytes: usize,
    /// Highest evicted image-group key, persisted as a sticky session watermark
    /// when a session-keyed eviction happens.
    pub watermark: Option<String>,
}

impl TrimReport {
    pub(crate) fn changed(&self) -> bool {
        self.trimmed_images > 0
    }
}

/// Bounded per-session sticky watermark store so batch-evicted sessions keep a
/// stable prompt-cache prefix across subsequent turns until the next threshold.
#[derive(Debug, Default)]
pub(crate) struct SessionImageWatermarkStore {
    watermarks: HashMap<String, Vec<String>>,
    order: VecDeque<String>,
}

impl SessionImageWatermarkStore {
    pub(crate) fn evicted_keys(&self, session_id: &str) -> Option<&[String]> {
        if session_id.is_empty() {
            return None;
        }
        self.watermarks.get(session_id).map(Vec::as_slice)
    }

    pub(crate) fn record_evicted_keys(&mut self, session_id: &str, keys: Vec<String>) {
        if session_id.is_empty() || keys.is_empty() {
            return;
        }
        if let Some(existing) = self.watermarks.get_mut(session_id) {
            let existing_set: HashSet<String> = existing.iter().cloned().collect();
            for key in keys {
                if !existing_set.contains(&key) {
                    existing.push(key);
                }
            }
            return;
        }
        if self.watermarks.len() >= MAX_TRACKED_SESSIONS {
            if let Some(oldest) = self.order.pop_front() {
                self.watermarks.remove(&oldest);
            }
        }
        self.order.push_back(session_id.to_string());
        self.watermarks.insert(session_id.to_string(), keys);
    }
}

/// Count inline `data:image/...` payloads present in an outbound request body.
pub(crate) fn inspect_inline_images(body: &Value) -> InlineImageStats {
    let mut stats = InlineImageStats::default();
    collect_inline_image_stats(body, &mut stats);
    stats
}

fn collect_inline_image_stats(value: &Value, stats: &mut InlineImageStats) {
    match value {
        Value::String(text) => {
            if is_inline_image_data_url(text) {
                stats.count += 1;
                stats.bytes += text.len();
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_inline_image_stats(item, stats);
            }
        }
        Value::Object(map) => {
            for child in map.values() {
                collect_inline_image_stats(child, stats);
            }
        }
        _ => {}
    }
}

fn is_inline_image_data_url(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed
        .get(..11)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:image/"))
}

/// Apply any sticky session evictions first (keeping prompt-cache prefix stable),
/// then proactively batch-evict older tool images (and older user images if
/// still needed) when a Chat Completions body exceeds `soft_limit_bytes`.
pub(crate) fn apply_proactive_chat_trim(
    body: &mut Value,
    body_bytes: usize,
    soft_limit_bytes: usize,
    previously_evicted_keys: Option<&[String]>,
) -> (TrimReport, Vec<String>) {
    let mut total_report = TrimReport::default();
    let mut newly_evicted_keys = Vec::new();

    // 1. Re-apply any previously evicted tool-image keys for this session so
    //    subsequent turns keep the exact same prefix and preserve prompt cache.
    if let Some(keys) = previously_evicted_keys.filter(|keys| !keys.is_empty()) {
        let key_set: HashSet<&str> = keys.iter().map(String::as_str).collect();
        let sticky_report = evict_chat_tool_images_by_keys(body, &key_set);
        merge_report(&mut total_report, sticky_report);
    }

    let estimated_bytes = body_bytes.saturating_sub(total_report.reclaimed_bytes);
    if estimated_bytes <= soft_limit_bytes {
        return (total_report, newly_evicted_keys);
    }

    // 2. Batch-evict all older inline tool images, keeping the newest 2 groups.
    let (tool_report, evicted_keys) =
        evict_chat_tool_images_keep_recent(body, PROACTIVE_KEEP_RECENT_TOOL_IMAGE_TURNS);
    merge_report(&mut total_report, tool_report);
    newly_evicted_keys.extend(evicted_keys);

    let estimated_bytes = body_bytes.saturating_sub(total_report.reclaimed_bytes);
    if estimated_bytes <= soft_limit_bytes {
        return (total_report, newly_evicted_keys);
    }

    // 3. Still over soft cap: evict older user-uploaded inline images, keeping
    //    only the latest user message's images intact.
    let user_report = evict_chat_user_images_keep_latest(body);
    merge_report(&mut total_report, user_report);

    (total_report, newly_evicted_keys)
}

/// Reactive fallback when upstream rejects a request with HTTP 413.
/// Trims older tool images first (keeping only the latest 1 group), then older
/// user images if needed, and finally even the last tool image group if nothing
/// else could be reclaimed. Works for both Chat Completions and Responses.
pub(crate) fn trim_for_upstream_413(
    body: &mut Value,
    format: Option<CodexUpstreamFormat>,
    target_soft_bytes: Option<usize>,
    current_bytes: usize,
) -> (TrimReport, Vec<String>) {
    match format {
        Some(CodexUpstreamFormat::ChatCompletions) => {
            trim_chat_for_413(body, target_soft_bytes, current_bytes)
        }
        Some(CodexUpstreamFormat::NativeResponses | CodexUpstreamFormat::CompatibleResponses)
        | None => trim_responses_for_413(body, target_soft_bytes, current_bytes),
    }
}

fn trim_chat_for_413(
    body: &mut Value,
    target_soft_bytes: Option<usize>,
    current_bytes: usize,
) -> (TrimReport, Vec<String>) {
    let mut total = TrimReport::default();
    let mut evicted_keys = Vec::new();

    let (r1, keys1) =
        evict_chat_tool_images_keep_recent(body, REACTIVE_KEEP_RECENT_TOOL_IMAGE_TURNS);
    merge_report(&mut total, r1);
    evicted_keys.extend(keys1);

    let still_over = |reclaimed: usize| {
        target_soft_bytes.is_some_and(|limit| current_bytes.saturating_sub(reclaimed) > limit)
    };

    if !total.changed() || still_over(total.reclaimed_bytes) {
        let r2 = evict_chat_user_images_keep_latest(body);
        merge_report(&mut total, r2);
    }

    if !total.changed() || still_over(total.reclaimed_bytes) {
        let (r3, keys3) = evict_chat_tool_images_keep_recent(body, 0);
        merge_report(&mut total, r3);
        evicted_keys.extend(keys3);
    }

    (total, evicted_keys)
}

fn trim_responses_for_413(
    body: &mut Value,
    target_soft_bytes: Option<usize>,
    current_bytes: usize,
) -> (TrimReport, Vec<String>) {
    let mut total = TrimReport::default();

    let r1 = evict_responses_tool_images_keep_recent(body, REACTIVE_KEEP_RECENT_TOOL_IMAGE_TURNS);
    merge_report(&mut total, r1);

    let still_over = |reclaimed: usize| {
        target_soft_bytes.is_some_and(|limit| current_bytes.saturating_sub(reclaimed) > limit)
    };

    if !total.changed() || still_over(total.reclaimed_bytes) {
        let r2 = evict_responses_user_images_keep_latest(body);
        merge_report(&mut total, r2);
    }

    if !total.changed() || still_over(total.reclaimed_bytes) {
        let r3 = evict_responses_tool_images_keep_recent(body, 0);
        merge_report(&mut total, r3);
    }

    (total, Vec::new())
}

fn merge_report(dst: &mut TrimReport, src: TrimReport) {
    dst.trimmed_images += src.trimmed_images;
    dst.trimmed_tool_images += src.trimmed_tool_images;
    dst.trimmed_user_images += src.trimmed_user_images;
    dst.reclaimed_bytes += src.reclaimed_bytes;
    if src.watermark.is_some() {
        dst.watermark = src.watermark;
    }
}

/// Identify whether a Chat Completions message is a synthetic user message
/// emitted by `tool_media::flush_pending_chat_tool_media`, and extract the
/// tool-call IDs referenced in its headers.
fn chat_tool_media_message_keys(message: &Value) -> Option<Vec<String>> {
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let parts = message.get("content").and_then(Value::as_array)?;
    let mut keys = Vec::new();
    for part in parts {
        if part.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                if let Some(rest) = text.strip_prefix(TOOL_MEDIA_HEADER_PREFIX) {
                    if let Some(call_id) = rest.strip_suffix(']') {
                        if !call_id.is_empty() {
                            keys.push(call_id.to_string());
                        }
                    }
                }
            }
        }
    }
    if keys.is_empty() {
        None
    } else {
        Some(keys)
    }
}

fn chat_part_inline_image_bytes(part: &Value) -> Option<usize> {
    if part.get("type").and_then(Value::as_str) != Some("image_url") {
        return None;
    }
    let url = part
        .get("image_url")
        .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)))?;
    if is_inline_image_data_url(url) {
        Some(url.len())
    } else {
        None
    }
}

fn replace_chat_images_in_message(message: &mut Value, placeholder: &str) -> (usize, usize) {
    let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
        return (0, 0);
    };
    let mut count = 0;
    let mut reclaimed = 0;
    for part in parts.iter_mut() {
        if let Some(img_bytes) = chat_part_inline_image_bytes(part) {
            *part = json!({
                "type": "text",
                "text": placeholder
            });
            count += 1;
            reclaimed += img_bytes.saturating_sub(placeholder.len());
        }
    }
    (count, reclaimed)
}

fn evict_chat_tool_images_by_keys(body: &mut Value, key_set: &HashSet<&str>) -> TrimReport {
    let mut report = TrimReport::default();
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return report;
    };
    for message in messages.iter_mut() {
        let Some(keys) = chat_tool_media_message_keys(message) else {
            continue;
        };
        if keys.iter().any(|k| key_set.contains(k.as_str())) {
            let (count, reclaimed) =
                replace_chat_images_in_message(message, OMITTED_TOOL_IMAGE_PLACEHOLDER);
            if count > 0 {
                report.trimmed_images += count;
                report.trimmed_tool_images += count;
                report.reclaimed_bytes += reclaimed;
                report.watermark = keys.into_iter().last();
            }
        }
    }
    report
}

fn evict_chat_tool_images_keep_recent(
    body: &mut Value,
    keep_recent_groups: usize,
) -> (TrimReport, Vec<String>) {
    let mut report = TrimReport::default();
    let mut evicted_keys = Vec::new();
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return (report, evicted_keys);
    };

    // Collect indices of synthetic tool-media messages that still contain inline images.
    let mut media_msg_indices: Vec<(usize, Vec<String>)> = Vec::new();
    for (idx, message) in messages.iter().enumerate() {
        let Some(keys) = chat_tool_media_message_keys(message) else {
            continue;
        };
        let has_inline_image = message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts
                    .iter()
                    .any(|p| chat_part_inline_image_bytes(p).is_some())
            });
        if has_inline_image {
            media_msg_indices.push((idx, keys));
        }
    }

    if media_msg_indices.len() <= keep_recent_groups {
        return (report, evicted_keys);
    }

    let evict_count = media_msg_indices.len() - keep_recent_groups;
    for (idx, keys) in media_msg_indices.into_iter().take(evict_count) {
        let (count, reclaimed) =
            replace_chat_images_in_message(&mut messages[idx], OMITTED_TOOL_IMAGE_PLACEHOLDER);
        if count > 0 {
            report.trimmed_images += count;
            report.trimmed_tool_images += count;
            report.reclaimed_bytes += reclaimed;
            report.watermark = keys.last().cloned();
            evicted_keys.extend(keys);
        }
    }

    (report, evicted_keys)
}

fn evict_chat_user_images_keep_latest(body: &mut Value) -> TrimReport {
    let mut report = TrimReport::default();
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return report;
    };

    let mut user_img_indices: Vec<usize> = Vec::new();
    for (idx, message) in messages.iter().enumerate() {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if chat_tool_media_message_keys(message).is_some() {
            continue;
        }
        let has_inline_image = message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts
                    .iter()
                    .any(|p| chat_part_inline_image_bytes(p).is_some())
            });
        if has_inline_image {
            user_img_indices.push(idx);
        }
    }

    let latest_message_idx = messages.len().saturating_sub(1);
    for idx in user_img_indices {
        // Never strip images attached directly to the current (final) user turn.
        if idx == latest_message_idx {
            continue;
        }
        let (count, reclaimed) =
            replace_chat_images_in_message(&mut messages[idx], OMITTED_USER_IMAGE_PLACEHOLDER);
        if count > 0 {
            report.trimmed_images += count;
            report.trimmed_user_images += count;
            report.reclaimed_bytes += reclaimed;
        }
    }

    report
}

// --- Responses API (`input[]`) trimming ---

fn responses_item_has_inline_image(value: &Value) -> bool {
    match value {
        Value::String(text) => is_inline_image_data_url(text),
        Value::Array(items) => items.iter().any(responses_item_has_inline_image),
        Value::Object(map) => map.values().any(responses_item_has_inline_image),
        _ => false,
    }
}

fn replace_responses_inline_images(value: &mut Value, placeholder: &str) -> (usize, usize) {
    match value {
        Value::String(text) => {
            if is_inline_image_data_url(text) {
                let orig = text.len();
                *text = placeholder.to_string();
                (1, orig.saturating_sub(placeholder.len()))
            } else {
                (0, 0)
            }
        }
        Value::Array(items) => {
            let mut count = 0;
            let mut reclaimed = 0;
            for item in items.iter_mut() {
                if let Some(img_bytes) = responses_image_part_bytes(item) {
                    *item = json!({
                        "type": "input_text",
                        "text": placeholder
                    });
                    count += 1;
                    reclaimed += img_bytes.saturating_sub(placeholder.len());
                } else {
                    let (c, r) = replace_responses_inline_images(item, placeholder);
                    count += c;
                    reclaimed += r;
                }
            }
            (count, reclaimed)
        }
        Value::Object(map) => {
            let mut count = 0;
            let mut reclaimed = 0;
            for child in map.values_mut() {
                let (c, r) = replace_responses_inline_images(child, placeholder);
                count += c;
                reclaimed += r;
            }
            (count, reclaimed)
        }
        _ => (0, 0),
    }
}

fn responses_image_part_bytes(part: &Value) -> Option<usize> {
    let kind = part.get("type").and_then(Value::as_str)?;
    if kind != "input_image" && kind != "image_url" {
        return None;
    }
    let url = part
        .get("image_url")
        .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)))?;
    if is_inline_image_data_url(url) {
        Some(url.len())
    } else {
        None
    }
}

fn evict_responses_tool_images_keep_recent(
    body: &mut Value,
    keep_recent_items: usize,
) -> TrimReport {
    let mut report = TrimReport::default();
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return report;
    };

    let mut tool_img_indices: Vec<usize> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let is_tool_output = item
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(is_call_output_item_type);
        if is_tool_output && responses_item_has_inline_image(item) {
            tool_img_indices.push(idx);
        }
    }

    if tool_img_indices.len() <= keep_recent_items {
        return report;
    }

    let evict_count = tool_img_indices.len() - keep_recent_items;
    for idx in tool_img_indices.into_iter().take(evict_count) {
        let (count, reclaimed) =
            replace_responses_inline_images(&mut items[idx], OMITTED_TOOL_IMAGE_PLACEHOLDER);
        if count > 0 {
            report.trimmed_images += count;
            report.trimmed_tool_images += count;
            report.reclaimed_bytes += reclaimed;
        }
    }

    report
}

fn evict_responses_user_images_keep_latest(body: &mut Value) -> TrimReport {
    let mut report = TrimReport::default();
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return report;
    };

    let latest_idx = items.len().saturating_sub(1);
    for (idx, item) in items.iter_mut().enumerate() {
        if idx == latest_idx {
            continue;
        }
        let is_user_msg = item.get("role").and_then(Value::as_str) == Some("user");
        if !is_user_msg || !responses_item_has_inline_image(item) {
            continue;
        }
        let (count, reclaimed) =
            replace_responses_inline_images(item, OMITTED_USER_IMAGE_PLACEHOLDER);
        if count > 0 {
            report.trimmed_images += count;
            report.trimmed_user_images += count;
            report.reclaimed_bytes += reclaimed;
        }
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_jpeg(len: usize) -> String {
        format!("data:image/jpeg;base64,{}", "A".repeat(len))
    }

    fn chat_body_with_tool_screenshots(count: usize, img_len: usize) -> Value {
        let mut messages = vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "initial prompt"},
                {"type": "image_url", "image_url": {"url": fake_jpeg(img_len)}}
            ]
        })];
        for i in 0..count {
            messages.push(json!({
                "role": "tool",
                "tool_call_id": format!("call_{i}"),
                "content": "[copilot-bridge-atlas: tool result media moved to the following user message]"
            }));
            messages.push(json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": format!("[copilot-bridge-atlas: media output of tool call call_{i}]")},
                    {"type": "image_url", "image_url": {"url": fake_jpeg(img_len)}}
                ]
            }));
        }
        json!({
            "model": "gemini-4-neon",
            "messages": messages
        })
    }

    #[test]
    fn proactive_chat_trim_evicts_batch_keeps_newest_two_and_is_sticky() {
        let mut body = chat_body_with_tool_screenshots(6, 200_000);
        let body_bytes = serde_json::to_vec(&body).unwrap().len();
        let (report, keys) = apply_proactive_chat_trim(&mut body, body_bytes, 700_000, None);
        assert_eq!(report.trimmed_tool_images, 4);
        assert_eq!(report.trimmed_user_images, 0);
        assert_eq!(keys, vec!["call_0", "call_1", "call_2", "call_3"]);

        // Remaining inline images: 1 initial user image + 2 newest tool images = 3
        assert_eq!(inspect_inline_images(&body).count, 3);

        // Next turn arrives with one new screenshot (7 total), still below soft cap after sticky replay.
        let mut next_body = chat_body_with_tool_screenshots(7, 200_000);
        let next_bytes = serde_json::to_vec(&next_body).unwrap().len();
        let mut store = SessionImageWatermarkStore::default();
        store.record_evicted_keys("sess_1", keys);
        let (next_report, new_keys) = apply_proactive_chat_trim(
            &mut next_body,
            next_bytes,
            1_200_000,
            store.evicted_keys("sess_1"),
        );
        // Sticky replay evicted the exact same 4 older keys and did NOT touch call_4/5/6,
        // keeping the prompt-cache prefix identical across turns.
        assert_eq!(next_report.trimmed_tool_images, 4);
        assert!(new_keys.is_empty());
        assert_eq!(inspect_inline_images(&next_body).count, 4);
    }

    #[test]
    fn proactive_chat_trim_is_noop_when_under_soft_limit_and_no_watermark() {
        let mut body = chat_body_with_tool_screenshots(3, 10_000);
        let original = body.clone();
        let bytes = serde_json::to_vec(&body).unwrap().len();
        let (report, keys) = apply_proactive_chat_trim(
            &mut body,
            bytes,
            CHAT_COMPLETIONS_SOFT_BODY_LIMIT_BYTES,
            None,
        );
        assert!(!report.changed());
        assert!(keys.is_empty());
        assert_eq!(body, original);
    }

    #[test]
    fn reactive_responses_413_trim_evicts_older_tool_images_and_keeps_latest() {
        let mut body = json!({
            "model": "gpt-6.2-astra",
            "input": [
                {
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "start"},
                        {"type": "input_image", "image_url": fake_jpeg(100_000)}
                    ]
                },
                {
                    "type": "function_call_output",
                    "call_id": "c1",
                    "output": [
                        {"type": "input_image", "image_url": fake_jpeg(100_000)}
                    ]
                },
                {
                    "type": "function_call_output",
                    "call_id": "c2",
                    "output": [
                        {"type": "input_image", "image_url": fake_jpeg(100_000)}
                    ]
                },
                {
                    "type": "function_call_output",
                    "call_id": "c3",
                    "output": [
                        {"type": "input_image", "image_url": fake_jpeg(100_000)}
                    ]
                }
            ]
        });
        let bytes = serde_json::to_vec(&body).unwrap().len();
        let (report, _) = trim_for_upstream_413(
            &mut body,
            Some(CodexUpstreamFormat::NativeResponses),
            None,
            bytes,
        );
        assert_eq!(report.trimmed_tool_images, 2);
        assert_eq!(report.trimmed_user_images, 0);
        // Keeps initial user image + latest tool image (c3)
        assert_eq!(inspect_inline_images(&body).count, 2);
    }
}
