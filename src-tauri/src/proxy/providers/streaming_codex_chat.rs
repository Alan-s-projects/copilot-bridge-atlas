//! OpenAI Chat Completions SSE → OpenAI Responses SSE conversion.

use super::codex_responses_sse as sse;
use super::{
    codex_chat_common::extract_reasoning_field_text,
    transform_codex_chat::{
        chat_usage_to_responses_usage, custom_tool_input_from_chat_arguments,
        message_id_from_response_id, response_id_from_chat_id, response_status_from_finish_reason,
        response_tool_call_item_from_chat_name, response_tool_call_item_id_from_chat_name,
        CodexToolContext,
    },
};
use crate::proxy::json_canonical::canonicalize_tool_arguments_str;
use crate::proxy::sse::{strip_sse_field, SseBuffer};
use bytes::Bytes;
use futures::stream::{Stream, StreamExt};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Debug, Default)]
struct TextItemState {
    output_index: Option<u32>,
    item_id: String,
    text: String,
    added: bool,
    done: bool,
}

#[derive(Debug, Default)]
struct ReasoningItemState {
    output_index: Option<u32>,
    item_id: String,
    text: String,
    added: bool,
    done: bool,
}

#[derive(Debug, Default)]
struct ToolCallState {
    output_index: Option<u32>,
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
    reasoning_content: String,
    added: bool,
    done: bool,
}

#[derive(Debug)]
struct ChatToResponsesState {
    response_started: bool,
    completed: bool,
    response_id: String,
    model: String,
    created_at: u64,
    next_output_index: u32,
    text: TextItemState,
    reasoning: ReasoningItemState,
    tools: BTreeMap<usize, ToolCallState>,
    next_tool_index_to_add: usize,
    output_items: Vec<(u32, Value)>,
    latest_usage: Option<Value>,
    finish_reason: Option<String>,
    tool_context: CodexToolContext,
    /// The number of tool calls that were discarded this round due to lack of legal function names (see `finalize_tools`).
    dropped_tool_calls: usize,
}

impl Default for ChatToResponsesState {
    fn default() -> Self {
        Self {
            response_started: false,
            completed: false,
            response_id: "resp_copilot_bridge_atlas".to_string(),
            model: String::new(),
            created_at: 0,
            next_output_index: 0,
            text: TextItemState::default(),
            reasoning: ReasoningItemState::default(),
            tools: BTreeMap::new(),
            next_tool_index_to_add: 0,
            output_items: Vec::new(),
            latest_usage: None,
            finish_reason: None,
            tool_context: CodexToolContext::default(),
            dropped_tool_calls: 0,
        }
    }
}

impl ChatToResponsesState {
    fn with_tool_context(tool_context: CodexToolContext) -> Self {
        Self {
            tool_context,
            ..Self::default()
        }
    }

    fn handle_chat_chunk(&mut self, chunk: &Value) -> Vec<Bytes> {
        let mut events = Vec::new();

        if let Some(id) = chunk.get("id").and_then(|v| v.as_str()) {
            self.response_id = response_id_from_chat_id(Some(id));
        }
        if let Some(model) = chunk.get("model").and_then(|v| v.as_str()) {
            if !model.is_empty() {
                self.model = model.to_string();
            }
        }
        if let Some(created) = chunk.get("created").and_then(|v| v.as_u64()) {
            self.created_at = created;
        }

        events.extend(self.ensure_response_started());

        if let Some(usage) = chunk.get("usage").filter(|v| !v.is_null()) {
            self.latest_usage = Some(chat_usage_to_responses_usage(Some(usage)));
        }

        let Some(choice) = chunk
            .get("choices")
            .and_then(|v| v.as_array())
            .and_then(|choices| choices.first())
        else {
            return events;
        };

        if let Some(delta) = choice.get("delta") {
            if let Some(reasoning) = extract_reasoning_field_text(delta) {
                events.extend(self.push_reasoning_delta(&reasoning));
                self.append_reasoning_to_active_tools(&reasoning);
            }

            if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
                if !content.is_empty() {
                    events.extend(self.finalize_reasoning());
                    events.extend(self.push_text_delta(content));
                }
            }

            if let Some(tool_calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                let reasoning_for_tool_call = self.current_reasoning_text();
                events.extend(self.finalize_reasoning());
                for tool_call in tool_calls {
                    events.extend(
                        self.push_tool_call_delta(tool_call, reasoning_for_tool_call.as_deref()),
                    );
                }
            }
        }

        if let Some(finish_reason) = choice.get("finish_reason").and_then(|v| v.as_str()) {
            self.finish_reason = Some(finish_reason.to_string());
        }

        events
    }

    fn ensure_response_started(&mut self) -> Vec<Bytes> {
        if self.response_started {
            return Vec::new();
        }

        self.response_started = true;
        let response = self.base_response("in_progress", Vec::new());

        vec![
            sse::response_created(&response),
            sse::response_in_progress(&response),
        ]
    }

    fn push_reasoning_delta(&mut self, delta: &str) -> Vec<Bytes> {
        let mut events = Vec::new();

        if !self.reasoning.added {
            let output_index = self.next_output_index();
            let item_id = format!("rs_{}", self.response_id);
            self.reasoning.output_index = Some(output_index);
            self.reasoning.item_id = item_id.clone();
            self.reasoning.added = true;

            events.push(sse::reasoning_item_added(output_index, &item_id));
            events.push(sse::reasoning_summary_part_added(output_index, &item_id));
        }

        self.reasoning.text.push_str(delta);
        let output_index = self.reasoning.output_index.unwrap_or(0);
        events.push(sse::reasoning_summary_text_delta(
            output_index,
            &self.reasoning.item_id,
            delta,
        ));

        events
    }

    fn push_text_delta(&mut self, delta: &str) -> Vec<Bytes> {
        let mut events = Vec::new();

        if !self.text.added {
            let output_index = self.next_output_index();
            let item_id = message_id_from_response_id(&self.response_id);
            self.text.output_index = Some(output_index);
            self.text.item_id = item_id.clone();
            self.text.added = true;

            events.push(sse::message_item_added(output_index, &item_id));
            events.push(sse::message_content_part_added(output_index, &item_id));
        }

        self.text.text.push_str(delta);
        let output_index = self.text.output_index.unwrap_or(0);
        events.push(sse::output_text_delta(
            output_index,
            &self.text.item_id,
            delta,
        ));

        events
    }

    fn current_reasoning_text(&self) -> Option<String> {
        (!self.reasoning.text.trim().is_empty()).then(|| self.reasoning.text.trim().to_string())
    }

    /// Key resolution when `index` is not issued by the upstream.
    ///
    /// `index` is a required field in the OpenAI Chat Completions protocol, but some third-party gateways will omit it.
    /// Without it, it is impossible to distinguish "arguments continuation frame of the same call" and "a new call" from the frame structure.
    /// So a new key is only allocated here if it can be confirmed that it is a new call: delta with non-empty `id`, and the id is the same as
    /// All known calls are different. All other cases will be classified into the last known key (0 when the map is empty), and keep
    /// Existing behavior - It would be better for two parallel calls to collapse into one than to explode the continuation frame of one call into multiple items.
    fn resolve_tool_key_without_index(&self, tool_call: &Value) -> usize {
        let last_key = self.tools.keys().next_back().copied();

        let Some(id) = tool_call
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
        else {
            return last_key.unwrap_or(0);
        };

        if let Some((key, _)) = self.tools.iter().find(|(_, state)| state.call_id == id) {
            return *key;
        }

        // The upstream can first send an explicit `index: usize::MAX` and then send the new id without index. this code
        // The reason for existence is to deal with malformed upstream, so you cannot use naked `+1` (panic under debug, panic under release)
        // Wraps around to 0 (overwriting existing calls). On overflow, return to the last known call, and this function
        // The orientation of "would rather collapse than explode" is consistent.
        match last_key {
            Some(key) => key.checked_add(1).unwrap_or(key),
            None => 0,
        }
    }

    fn push_tool_call_delta(&mut self, tool_call: &Value, reasoning: Option<&str>) -> Vec<Bytes> {
        let chat_index = match tool_call.get("index").and_then(|v| v.as_u64()) {
            Some(index) => index as usize,
            None => self.resolve_tool_key_without_index(tool_call),
        };
        let id_delta = tool_call
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let function = tool_call.get("function").unwrap_or(&Value::Null);
        let name_delta = function
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let args_delta = function
            .get("arguments")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let mut output_index = None;
        let mut item_id = String::new();
        let current_name: String;

        {
            let state = self.tools.entry(chat_index).or_default();
            if let Some(ref id) = id_delta {
                if !id.is_empty() {
                    state.call_id.clone_from(id);
                }
            }
            if let Some(ref name) = name_delta {
                if !name.is_empty() {
                    state.name.clone_from(name);
                }
            }
            if !args_delta.is_empty() {
                state.arguments.push_str(&args_delta);
            }
            if state.reasoning_content.is_empty() {
                if let Some(reasoning) = reasoning.map(str::trim).filter(|value| !value.is_empty())
                {
                    state.reasoning_content = reasoning.to_string();
                }
            }

            if state.added {
                output_index = state.output_index;
                item_id = state.item_id.clone();
            }
            current_name = state.name.clone();
        }

        let is_custom_tool = self.tool_context.is_custom_tool_chat_name(&current_name);
        let mut events = Vec::new();

        if !args_delta.is_empty()
            && !is_custom_tool
            && !self.tool_context.has_wrapped_arguments(&current_name)
            && !self.tool_context.should_buffer_arguments(&current_name)
        {
            if let Some(output_index) = output_index {
                events.push(sse::function_call_arguments_delta(
                    output_index,
                    &item_id,
                    &args_delta,
                ));
            }
        }

        events.extend(self.flush_ready_tool_calls());

        events
    }

    fn flush_ready_tool_calls(&mut self) -> Vec<Bytes> {
        // Release consecutive Chat indexes so late identity fragments cannot reorder calls.
        let mut events = Vec::new();
        loop {
            let key = self.next_tool_index_to_add;
            let Some(state) = self.tools.get(&key) else {
                break;
            };
            if state.added || state.done {
                self.next_tool_index_to_add += 1;
                continue;
            }
            if state.call_id.is_empty() || state.name.is_empty() {
                break;
            }

            let assigned = self.next_output_index();
            let Some(state) = self.tools.get_mut(&key) else {
                continue;
            };
            state.added = true;
            state.output_index = Some(assigned);
            state.item_id = response_tool_call_item_id_from_chat_name(
                &state.call_id,
                &state.name,
                &self.tool_context,
            );

            let item = response_tool_call_item_from_chat_name(
                &state.item_id,
                "in_progress",
                &state.call_id,
                &state.name,
                "",
                Some(&state.reasoning_content),
                &self.tool_context,
            );

            events.push(sse::output_item_added(assigned, &item));

            if !state.arguments.is_empty()
                && !self.tool_context.is_custom_tool_chat_name(&state.name)
                && !self.tool_context.has_wrapped_arguments(&state.name)
                && !self.tool_context.should_buffer_arguments(&state.name)
            {
                events.push(sse::function_call_arguments_delta(
                    assigned,
                    &state.item_id,
                    &state.arguments,
                ));
            }
            self.next_tool_index_to_add += 1;
        }

        events
    }

    fn append_reasoning_to_active_tools(&mut self, delta: &str) {
        if delta.trim().is_empty() {
            return;
        }

        for state in self.tools.values_mut().filter(|state| !state.done) {
            if state.reasoning_content.is_empty() {
                state.reasoning_content = delta.trim_start().to_string();
            } else {
                state.reasoning_content.push_str(delta);
            }
        }
    }

    fn has_substantive_output(&self) -> bool {
        !self.text.text.trim().is_empty()
            || !self.reasoning.text.trim().is_empty()
            || !self.output_items.is_empty()
            || self.tools.values().any(|state| {
                state.added
                    || !state.call_id.trim().is_empty()
                    || !state.name.trim().is_empty()
                    || !state.arguments.trim().is_empty()
                    || !state.reasoning_content.trim().is_empty()
            })
    }

    /// Whether there is at least one tool call item that can be recognized by Codex in the final output of this round.
    fn has_emitted_tool_call(&self) -> bool {
        self.output_items.iter().any(|(_, item)| {
            matches!(
                item.get("type").and_then(|v| v.as_str()),
                Some("function_call" | "custom_tool_call" | "tool_search_call")
            )
        })
    }

    /// Whether the final output contains at least one user-visible message or tool call
    /// (not merely reasoning or an empty output list).
    fn has_actionable_output(&self) -> bool {
        self.output_items.iter().any(|(_, item)| {
            matches!(
                item.get("type").and_then(|v| v.as_str()),
                Some("message" | "function_call" | "custom_tool_call" | "tool_search_call")
            )
        })
    }

    fn finalize(&mut self) -> Vec<Bytes> {
        if self.completed {
            return Vec::new();
        }

        let mut events = self.ensure_response_started();
        events.extend(self.finalize_reasoning());
        events.extend(self.finalize_text());
        events.extend(self.finalize_tools());

        let status = response_status_from_finish_reason(self.finish_reason.as_deref());

        // When tool calls have been discarded and no tool calls are left at the end, the Codex will receive a
        // "status=completed but there is no tool call in the output", the agent loop must
        // Silent ending - this is exactly the form of #4341 "stop with one answer and zero error report". At this time, the error is reported truthfully.
        // Instead of lying about success. Codex would have continued as long as any legitimate tool calls remained,
        // The criterion is not established and the behavior remains unchanged.
        //
        // 🔴 Only effective for the round that should be `completed`: `finish_reason=length` (including after the stream is disconnected in advance
        // The synthetic length) has its own legitimate termination explanation. The tool call not getting the name is the result of truncation rather than
        // The upstream sent malformed data - reporting tool_call_dropped will give wrong attribution, and all the fixes are
        // The significance lies in the accuracy of diagnostic information.
        if status == "completed" && self.dropped_tool_calls > 0 && !self.has_emitted_tool_call() {
            let dropped = self.dropped_tool_calls;
            let message = format!(
                "Upstream returned {dropped} tool call(s) without a function name, \
                 leaving no usable tool call in this turn"
            );
            events.push(self.failed_event(message, Some("upstream_tool_call_dropped".to_string())));
            return events;
        }

        if status == "completed" && !self.has_actionable_output() {
            log::warn!(
                "[Codex] upstream chat stream completed with no visible output or tool calls: \
                 model={} finish_reason={} reasoning_chars={}",
                self.model,
                self.finish_reason.as_deref().unwrap_or("<none>"),
                self.reasoning.text.len(),
            );
            let message =
                "Upstream Chat Completions response completed with no assistant message or tool call"
                    .to_string();
            events.push(self.failed_event(message, Some("upstream_empty_output".to_string())));
            return events;
        }

        let mut response = self.base_response(status, self.completed_output_items());
        if status == "incomplete" {
            response["incomplete_details"] = json!({ "reason": "max_output_tokens" });
        }

        events.push(sse::response_completed(&response));
        self.completed = true;
        events
    }

    fn finalize_reasoning(&mut self) -> Vec<Bytes> {
        if !self.reasoning.added || self.reasoning.done {
            return Vec::new();
        }

        let output_index = self.reasoning.output_index.unwrap_or(0);
        let item_id = self.reasoning.item_id.clone();
        let text = self.reasoning.text.clone();
        let (events, item) = sse::reasoning_close(output_index, &item_id, &text);
        self.output_items.push((output_index, item));
        self.reasoning.done = true;
        events
    }

    fn finalize_text(&mut self) -> Vec<Bytes> {
        if !self.text.added || self.text.done {
            return Vec::new();
        }

        let output_index = self.text.output_index.unwrap_or(0);
        let item_id = self.text.item_id.clone();
        let text = self.text.text.clone();
        let (events, item) = sse::message_close(output_index, &item_id, &text);
        self.output_items.push((output_index, item));
        self.text.done = true;
        events
    }

    fn finalize_tools(&mut self) -> Vec<Bytes> {
        let mut events = Vec::new();
        let keys: Vec<usize> = self.tools.keys().copied().collect();

        for key in keys {
            let mut add_event: Option<Bytes> = None;
            if self.tools.get(&key).map(|state| state.done).unwrap_or(true) {
                continue;
            }

            // Skip tool calls with missing names (defensive: some models generate
            // tool call deltas without providing a valid function name)
            // A pure blank name also does not correspond to any published tool and must be treated the same as a blank name - otherwise it will
            // Disguise it as "there are still tool calls in this round" to bypass the failure criterion in finalize below.
            let has_bad_name = self
                .tools
                .get(&key)
                .map(|state| state.name.trim().is_empty())
                .unwrap_or(true);
            if has_bad_name {
                let (call_id_empty, args_bytes) = self
                    .tools
                    .get(&key)
                    .map(|state| (state.call_id.is_empty(), state.arguments.len()))
                    .unwrap_or((true, 0));
                if let Some(state) = self.tools.get_mut(&key) {
                    state.done = true;
                }
                self.dropped_tool_calls += 1;
                // Only structural information is recorded: arguments content may contain user code, and the front-end log exit is
                // allowlist desensitization, new fields will not be processed unless they are in the whitelist, so only the number of bytes is output.
                log::warn!(
                    "[Codex] dropped streaming tool call: model={} chat_index={} \
                     call_id_empty={} args_bytes={} finish_reason={} tools_total={}",
                    self.model,
                    key,
                    call_id_empty,
                    args_bytes,
                    self.finish_reason.as_deref().unwrap_or("<none>"),
                    self.tools.len()
                );
                continue;
            }

            if self
                .tools
                .get(&key)
                .map(|state| !state.added && !state.done)
                .unwrap_or(false)
            {
                let assigned = self.next_output_index();
                let Some(state) = self.tools.get_mut(&key) else {
                    continue;
                };
                state.added = true;
                if state.call_id.is_empty() {
                    state.call_id = format!("call_{key}");
                }
                state.output_index = Some(assigned);
                state.item_id = response_tool_call_item_id_from_chat_name(
                    &state.call_id,
                    &state.name,
                    &self.tool_context,
                );
                let item = response_tool_call_item_from_chat_name(
                    &state.item_id,
                    "in_progress",
                    &state.call_id,
                    &state.name,
                    "",
                    Some(&state.reasoning_content),
                    &self.tool_context,
                );
                add_event = Some(sse::output_item_added(assigned, &item));
            }

            if let Some(event) = add_event {
                events.push(event);
            }

            let Some(state) = self.tools.get_mut(&key) else {
                continue;
            };
            let output_index = state.output_index.unwrap_or(0);
            let arguments = if self.tool_context.should_buffer_arguments(&state.name) {
                if state.arguments.trim().is_empty() {
                    "{}".to_string()
                } else {
                    state.arguments.clone()
                }
            } else {
                canonicalize_tool_arguments_str(&state.arguments)
            };
            let is_custom_tool = self.tool_context.is_custom_tool_chat_name(&state.name);
            let item = response_tool_call_item_from_chat_name(
                &state.item_id,
                "completed",
                &state.call_id,
                &state.name,
                &arguments,
                Some(&state.reasoning_content),
                &self.tool_context,
            );
            state.done = true;
            self.output_items.push((output_index, item.clone()));

            if is_custom_tool {
                let input = custom_tool_input_from_chat_arguments(&arguments);
                if !input.is_empty() {
                    events.push(sse::custom_tool_call_input_delta(
                        output_index,
                        &state.item_id,
                        &input,
                    ));
                }
                events.push(sse::custom_tool_call_input_done(
                    output_index,
                    &state.item_id,
                    &input,
                ));
            } else {
                let arguments = if self.tool_context.should_buffer_arguments(&state.name) {
                    item.get("arguments")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            self.tool_context.unwrap_arguments(&state.name, &arguments)
                        })
                } else {
                    self.tool_context.unwrap_arguments(&state.name, &arguments)
                };
                if self.tool_context.has_wrapped_arguments(&state.name)
                    || self.tool_context.should_buffer_arguments(&state.name)
                {
                    events.push(sse::function_call_arguments_delta(
                        output_index,
                        &state.item_id,
                        &arguments,
                    ));
                }
                events.push(sse::function_call_arguments_done(
                    output_index,
                    &state.item_id,
                    &arguments,
                ));
            }
            events.push(sse::output_item_done(output_index, &item));
        }

        events
    }

    fn completed_output_items(&self) -> Vec<Value> {
        let mut output_items = self.output_items.clone();
        output_items.sort_by_key(|(output_index, _)| *output_index);
        output_items
            .into_iter()
            .map(|(_, item)| item)
            .collect::<Vec<_>>()
    }

    fn base_response(&self, status: &str, output: Vec<Value>) -> Value {
        json!({
            "id": self.response_id,
            "object": "response",
            "created_at": self.created_at,
            "status": status,
            "model": self.model,
            "output": output,
            "usage": self
                .latest_usage
                .clone()
                .unwrap_or_else(|| chat_usage_to_responses_usage(None))
        })
    }

    fn next_output_index(&mut self) -> u32 {
        let index = self.next_output_index;
        self.next_output_index += 1;
        index
    }

    fn failed_event(&mut self, message: String, error_type: Option<String>) -> Bytes {
        self.completed = true;
        let mut error = json!({ "message": message });
        if let Some(error_type) = error_type.filter(|value| !value.is_empty()) {
            error["type"] = json!(error_type);
        }

        let mut response = self.base_response("failed", self.completed_output_items());
        response["error"] = error;

        sse::response_failed(&response)
    }
}

/// Create a stream that converts Chat Completions SSE chunks into Responses SSE
/// events while restoring Codex tool namespace/custom/tool_search metadata.
pub fn create_responses_sse_stream_from_chat_with_context<E: std::error::Error + Send + 'static>(
    stream: impl Stream<Item = Result<Bytes, E>> + Send + 'static,
    tool_context: CodexToolContext,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    async_stream::stream! {
        let mut buffer = SseBuffer::default();
        let mut state = ChatToResponsesState::with_tool_context(tool_context);
        let mut stream_failed = false;

        tokio::pin!(stream);

        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    buffer.push_bytes(&bytes);

                    while let Some((block, _)) = buffer.next_block() {
                        if block.trim().is_empty() {
                            continue;
                        }

                        let mut event_name: Option<String> = None;
                        let mut data_parts: Vec<String> = Vec::new();
                        for line in block.lines() {
                            if let Some(event) = strip_sse_field(line, "event") {
                                event_name = Some(event.trim().to_string());
                            }
                            if let Some(data) = strip_sse_field(line, "data") {
                                data_parts.push(data.to_string());
                            }
                        }

                        if data_parts.is_empty() {
                            continue;
                        }

                        let data = data_parts.join("\n");
                        if data.trim() == "[DONE]" {
                            for event in state.finalize() {
                                yield Ok(event);
                            }
                            continue;
                        }

                        let chunk: Value = match serde_json::from_str(&data) {
                            Ok(value) => value,
                            Err(_) => continue,
                        };

                        if event_name.as_deref() == Some("error") || chunk.get("error").is_some() {
                            let (message, error_type) = extract_chat_sse_error(&chunk);
                            yield Ok(state.failed_event(message, error_type));
                            stream_failed = true;
                            break;
                        }

                        for event in state.handle_chat_chunk(&chunk) {
                            yield Ok(event);
                        }
                    }

                    if stream_failed {
                        break;
                    }
                }
                Err(e) => {
                    yield Ok(state.failed_event(
                        format!("Stream error: {e}"),
                        Some("stream_error".to_string()),
                    ));
                    stream_failed = true;
                    break;
                }
            }
        }

        if !stream_failed {
            if state.completed || state.finish_reason.is_some() {
                for event in state.finalize() {
                    yield Ok(event);
                }
            } else if state.has_substantive_output() {
                state.finish_reason = Some("length".to_string());
                for event in state.finalize() {
                    yield Ok(event);
                }
            } else {
                yield Ok(state.failed_event(
                    "Upstream Chat Completions stream ended before sending finish_reason".to_string(),
                    Some("stream_truncated".to_string()),
                ));
            }
        }
    }
}

fn extract_chat_sse_error(value: &Value) -> (String, Option<String>) {
    let error = value.get("error").unwrap_or(value);
    let message = error
        .as_str()
        .map(ToString::to_string)
        .or_else(|| {
            error
                .get("message")
                .or_else(|| error.get("detail"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| error.to_string());
    let error_type = error
        .get("type")
        .or_else(|| error.get("code"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    (message, error_type)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{stream, StreamExt};

    async fn collect(chunks: Vec<&str>) -> String {
        collect_with_context(chunks, CodexToolContext::default()).await
    }

    async fn collect_with_context(chunks: Vec<&str>, tool_context: CodexToolContext) -> String {
        let chunks: Vec<Result<Bytes, std::io::Error>> = chunks
            .into_iter()
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk.as_bytes())))
            .collect();
        let upstream = stream::iter(chunks);
        let converted = create_responses_sse_stream_from_chat_with_context(upstream, tool_context);
        let bytes: Vec<Bytes> = converted.map(|item| item.unwrap()).collect().await;
        String::from_utf8(bytes.concat()).unwrap()
    }

    fn parse_sse_events(output: &str) -> Vec<Value> {
        output
            .split("\n\n")
            .filter_map(|block| {
                let data = block.lines().find_map(|line| line.strip_prefix("data: "))?;
                serde_json::from_str(data).ok()
            })
            .collect()
    }

    #[tokio::test]
    async fn grok_buffers_interleaved_tool_arguments_until_integer_repair_is_complete() {
        let request = json!({"tools":[{"type":"namespace","name":"functions","tools":[
            {"type":"function","name":"write_stdin","parameters":{"type":"object",
                "properties":{"session_id":{"type":"integer","format":"int32"}}}},
            {"type":"function","name":"exec_command","parameters":{"type":"object",
                "properties":{"yield_time_ms":{"type":"integer"}}}}
        ]}]});
        let mut context =
            super::super::transform_codex_chat::build_codex_tool_context_from_request(&request);
        context.enable_for_outbound_model(Some("grok-4.7"));

        let first = format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl_parallel","model":"grok-4.7","choices":[{
                "delta":{"tool_calls":[
                    {"index":0,"id":"call_poll","function":{"name":"functions__write_stdin",
                        "arguments":r#"{"session_id":48"#}},
                    {"index":1,"id":"call_start","function":{"name":"functions__exec_command",
                        "arguments":r#"{"yield_time_ms":120"#}}
                ]}
            }]})
        );
        let second = format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl_parallel","model":"grok-4.7","choices":[{
                "delta":{"tool_calls":[
                    {"index":1,"function":{"arguments":"000.0}"}},
                    {"index":0,"function":{"arguments":"76.0}"}}
                ]},
                "finish_reason":"tool_calls"
            }]})
        );
        let output = collect_with_context(vec![&first, &second, "data: [DONE]\n\n"], context).await;
        let events = parse_sse_events(&output);
        for (index, expected) in [
            (0, r#"{"session_id":4876}"#),
            (1, r#"{"yield_time_ms":120000}"#),
        ] {
            let for_index = |kind: &str| {
                events
                    .iter()
                    .filter(|event| event["type"] == kind && event["output_index"] == index)
                    .collect::<Vec<_>>()
            };
            let deltas = for_index("response.function_call_arguments.delta");
            let dones = for_index("response.function_call_arguments.done");
            let items = for_index("response.output_item.done");
            assert_eq!(deltas.len(), 1);
            assert_eq!(dones.len(), 1);
            assert_eq!(items.len(), 1);
            assert_eq!(deltas[0]["delta"], expected);
            assert_eq!(dones[0]["arguments"], expected);
            assert_eq!(items[0]["item"]["arguments"], expected);
            assert_eq!(items[0]["item"]["namespace"], "functions");
        }
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(
            completed["response"]["output"][0]["arguments"],
            r#"{"session_id":4876}"#
        );
        assert_eq!(
            completed["response"]["output"][1]["arguments"],
            r#"{"yield_time_ms":120000}"#
        );

        for other_model in ["gpt-6-astra", "gemini-3.8-flash"] {
            let mut other =
                super::super::transform_codex_chat::build_codex_tool_context_from_request(&request);
            other.enable_for_outbound_model(Some(other_model));
            let output =
                collect_with_context(vec![&first, &second, "data: [DONE]\n\n"], other).await;
            let events = parse_sse_events(&output);
            let done = events
                .iter()
                .find(|event| {
                    event["type"] == "response.function_call_arguments.done"
                        && event["output_index"] == 0
                })
                .unwrap();
            assert_eq!(done["arguments"], r#"{"session_id":4876.0}"#);
        }
    }

    #[tokio::test]
    async fn interrupted_grok_stream_does_not_publish_partial_tool_arguments() {
        let request = json!({"tools":[{"type":"function","name":"functions.write_stdin",
            "parameters":{"type":"object","properties":{"session_id":{"type":"integer"}}}}]});
        let mut context =
            super::super::transform_codex_chat::build_codex_tool_context_from_request(&request);
        context.enable_for_outbound_model(Some("grok-4.7"));
        let partial = format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl_interrupted","model":"grok-4.7",
            "choices":[{"delta":{"tool_calls":[{
                "index":0,"id":"call_poll",
                "function":{"name":"functions.write_stdin",
                    "arguments":r#"{"session_id":4876."#}
            }]}}]})
        );
        let upstream = stream::iter(vec![
            Ok(Bytes::from(partial)),
            Err(std::io::Error::other("connection lost")),
        ]);
        let output = create_responses_sse_stream_from_chat_with_context(upstream, context)
            .map(|event| event.unwrap())
            .collect::<Vec<_>>()
            .await;
        let output = String::from_utf8(output.concat()).unwrap();
        let events = parse_sse_events(&output);
        assert!(events
            .iter()
            .any(|event| event["type"] == "response.failed"));
        assert!(!events.iter().any(|event| {
            event["type"] == "response.function_call_arguments.delta"
                || event["type"] == "response.function_call_arguments.done"
                || event["type"] == "response.completed"
        }));
    }

    #[tokio::test]
    async fn review_streamed_message_ids_are_valid_and_stable_through_completion() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_switch\",\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_switch\",\"choices\":[{\"delta\":{\"content\":\" again\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let message = &completed["response"]["output"][0];
        let id = message["id"].as_str().unwrap();
        assert!(id.starts_with("msg_"), "{id}");
        assert_eq!(message["content"][0]["text"], "Hello again");
        for event in &events {
            if let Some(item_id) = event.get("item_id") {
                assert_eq!(item_id, id);
            }
            if event["item"]["type"] == "message" {
                assert_eq!(event["item"]["id"], id);
            }
        }
    }

    #[tokio::test]
    async fn converts_text_chat_sse_to_responses_sse() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_1\",\"created\":123,\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_1\",\"created\":123,\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2,\"total_tokens\":6,\"prompt_tokens_details\":{\"cached_tokens\":0},\"cache_read_input_tokens\":2}}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();

        assert!(output.contains("event: response.created"));
        assert!(output.contains("event: response.output_text.delta"));
        assert!(output.contains("\"text\":\"Hello\""));
        assert!(output.contains("event: response.completed"));
        assert!(output.contains("\"input_tokens\":4"));
        assert_eq!(
            completed["response"]["usage"]["input_tokens_details"]["cached_tokens"],
            2
        );
        assert_eq!(completed["response"]["usage"]["cache_read_input_tokens"], 2);
    }

    #[tokio::test]
    async fn converts_reasoning_content_chat_sse_to_responses_reasoning_events() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_reason\",\"created\":123,\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Need context. \"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_reason\",\"created\":123,\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"reasoning\":\"Now answer. \"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_reason\",\"created\":123,\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"content\":\"Done\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":6,\"total_tokens\":10,\"completion_tokens_details\":{\"reasoning_tokens\":3}}}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.reasoning_summary_part.added"));
        assert!(output.contains("event: response.reasoning_summary_text.delta"));
        assert!(output.contains("event: response.reasoning_summary_text.done"));
        assert!(output.contains("Need context. Now answer. "));
        assert!(output.contains("\"type\":\"reasoning\""));
        assert!(output.contains("\"text\":\"Done\""));
        assert!(output.contains("\"reasoning_tokens\":3"));

        let reasoning_pos = output.find("\"type\":\"reasoning\"").unwrap();
        let message_pos = output.find("\"type\":\"message\"").unwrap();
        assert!(reasoning_pos < message_pos);
    }

    #[tokio::test]
    async fn preserves_literal_think_tags_without_changing_structured_reasoning() {
        let fragments = [" \n<thi", "nk>\nAn example.</th", "ink>\n\nVisible answer."];
        let text = fragments.concat();
        let usage = json!({
            "prompt_tokens": 4,
            "completion_tokens": 6,
            "total_tokens": 10,
            "completion_tokens_details": {"reasoning_tokens": 3}
        });

        for reasoning in [None, Some("Preserve the supplied example verbatim.")] {
            let mut deltas = Vec::new();
            if let Some(reasoning) = reasoning {
                deltas.push(json!({"reasoning_content": reasoning}));
            }
            deltas.extend(fragments.iter().map(|text| json!({"content": text})));
            let mut chunks = deltas
                .into_iter()
                .map(|delta| {
                    format!(
                        "data: {}\n\n",
                        json!({
                            "id": "chatcmpl_literal", "created": 123, "model": "gpt-6-astra",
                            "choices": [{"delta": delta}]
                        })
                    )
                })
                .collect::<Vec<_>>();
            chunks.push(format!(
                "data: {}\n\n",
                json!({
                    "id": "chatcmpl_literal", "model": "gpt-6-astra",
                    "choices": [{"delta": {}, "finish_reason": "stop"}], "usage": usage
                })
            ));
            let output = collect(chunks.iter().map(String::as_str).collect()).await;
            let events = parse_sse_events(&output);
            let streamed = &events
                .iter()
                .find(|event| event["type"] == "response.completed")
                .unwrap()["response"];
            let response =
                super::super::transform_codex_chat::chat_completion_to_response_with_context(
                    json!({
                        "id": "chatcmpl_literal", "created": 123, "model": "gpt-6-astra",
                        "choices": [{
                            "message": {
                                "role": "assistant", "content": text,
                                "reasoning_content": reasoning
                            },
                            "finish_reason": "stop"
                        }],
                        "usage": usage
                    }),
                    &CodexToolContext::default(),
                )
                .unwrap();

            for response in [streamed, &response] {
                assert_eq!(response["model"], "gpt-6-astra");
                let items = response["output"].as_array().unwrap();
                let message = items.iter().find(|item| item["type"] == "message").unwrap();
                assert_eq!(message["content"][0]["text"], text);
                let summary = items.iter().find(|item| item["type"] == "reasoning");
                assert_eq!(
                    summary.and_then(|item| item["summary"][0]["text"].as_str()),
                    reasoning
                );
                assert_eq!(response["usage"]["output_tokens"], 6);
                assert_eq!(
                    response["usage"]["output_tokens_details"]["reasoning_tokens"],
                    3
                );
            }
            let streamed_text = events
                .iter()
                .filter(|event| event["type"] == "response.output_text.delta")
                .filter_map(|event| event["delta"].as_str())
                .collect::<String>();
            assert_eq!(streamed_text, text);
            assert_eq!(
                output.contains("event: response.reasoning_summary_text.delta"),
                reasoning.is_some()
            );
        }
    }

    #[tokio::test]
    async fn converts_tool_call_chat_sse_to_responses_sse() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_2\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_2\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"city\\\":\\\"Tokyo\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.function_call_arguments.delta"));
        assert!(output.contains("event: response.function_call_arguments.done"));
        assert!(output.contains("\"type\":\"function_call\""));
        assert!(output.contains("\"call_id\":\"call_1\""));
    }

    #[tokio::test]
    async fn preserves_tool_identity_across_empty_continuation_deltas() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_empty_continuation\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_empty_continuation\",\"type\":\"function\",\"function\":{\"name\":\"exec_command\",\"arguments\":\"{\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_empty_continuation\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"\",\"type\":\"function\",\"function\":{\"name\":\"\",\"arguments\":\"\\\"cmd\\\":\\\"date\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let added = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.added")
            .collect::<Vec<_>>();
        let done = events
            .iter()
            .find(|event| event["type"] == "response.output_item.done")
            .unwrap();
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();

        assert_eq!(added.len(), 1);
        for item in [&done["item"], &completed["response"]["output"][0]] {
            assert_eq!(item["type"], "function_call");
            assert_eq!(item["name"], "exec_command");
            assert_eq!(item["call_id"], "call_empty_continuation");
            assert_eq!(item["arguments"], r#"{"cmd":"date"}"#);
        }
        assert!(!output.contains(r#""name":"""#));
        assert!(!output.contains(r#""call_id":"""#));
    }

    #[tokio::test]
    async fn preserves_parallel_tool_order_when_earlier_name_arrives_late() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_parallel\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_first\",\"type\":\"function\",\"function\":{\"name\":\"\",\"arguments\":\"{\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_parallel\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_second\",\"type\":\"function\",\"function\":{\"name\":\"second_tool\",\"arguments\":\"{\\\"value\\\":2}\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_parallel\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"first_tool\",\"arguments\":\"\\\"value\\\":1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let added = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.added")
            .collect::<Vec<_>>();
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let items = completed["response"]["output"].as_array().unwrap();

        assert_eq!(added.len(), 2);
        assert_eq!(added[0]["output_index"], 0);
        assert_eq!(added[0]["item"]["name"], "first_tool");
        assert_eq!(added[1]["output_index"], 1);
        assert_eq!(added[1]["item"]["name"], "second_tool");
        assert_eq!(items[0]["name"], "first_tool");
        assert_eq!(items[0]["call_id"], "call_first");
        assert_eq!(items[0]["arguments"], r#"{"value":1}"#);
        assert_eq!(items[1]["name"], "second_tool");
        assert_eq!(items[1]["call_id"], "call_second");
        assert_eq!(items[1]["arguments"], r#"{"value":2}"#);
    }

    #[tokio::test]
    async fn finalization_keeps_valid_call_after_unnamed_earlier_call() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_parallel_missing\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_missing\",\"type\":\"function\",\"function\":{\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_parallel_missing\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_valid\",\"type\":\"function\",\"function\":{\"name\":\"exec_command\",\"arguments\":\"{\\\"cmd\\\":\\\"date\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let items = completed["response"]["output"].as_array().unwrap();

        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "exec_command");
        assert_eq!(items[0]["call_id"], "call_valid");
        assert_eq!(items[0]["arguments"], r#"{"cmd":"date"}"#);
        assert!(!output.contains("call_missing"));
    }

    /// #4341: When the upstream only provides malformed tool calls, not a single tool call will be left in this round after discarding.
    /// Codex will treat it as a normal completion and end silently. At this time, the error must be reported truthfully.
    #[tokio::test]
    async fn dropped_only_tool_call_emits_failed_without_completed() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_drop\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"content\":\"Let me continue working on this file\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_drop\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_bad\",\"type\":\"function\",\"function\":{\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.failed"));
        assert!(output.contains("upstream_tool_call_dropped"));
        assert!(!output.contains("event: response.completed"));
        // Text increments already pushed to the client are not affected, and users can still see what the model says.
        assert!(output.contains("Let me continue working on this file"));
    }

    /// When `finish_reason=length` (token truncation), the tool call often loses its name only halfway through.
    /// This is not "the upstream sent abnormal data", but truncation - the attribution must be incomplete and cannot be reported as successful.
    /// tool_call_dropped, otherwise the diagnostic information itself will be wrong.
    #[tokio::test]
    async fn truncated_turn_stays_incomplete_instead_of_failed() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_trunc\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"content\":\"Let me take a look\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_trunc\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_cut\",\"type\":\"function\",\"function\":{\"arguments\":\"{\\\"pa\"}}]},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.completed"));
        assert!(output.contains("\"status\":\"incomplete\""));
        assert!(!output.contains("event: response.failed"));
    }

    /// Purely blank function names do not correspond to any published tools and must be treated the same as empty names.
    /// Otherwise, it will pretend to be "there are still tool calls this round" and bypass the criterion.
    #[tokio::test]
    async fn whitespace_only_tool_name_is_dropped() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_ws\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_ws\",\"type\":\"function\",\"function\":{\"name\":\"   \",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.failed"));
        assert!(output.contains("upstream_tool_call_dropped"));
        assert!(!output.contains("event: response.completed"));
    }

    /// Plain text rounds (where tool call increments never occur) are not affected by the criterion.
    #[tokio::test]
    async fn text_only_turn_still_completes() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_text\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"content\":\"finished\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);

        assert!(output.contains("event: response.completed"));
        assert!(!output.contains("event: response.failed"));
        for event_type in ["response.created", "response.completed"] {
            let event = events
                .iter()
                .find(|event| event["type"] == event_type)
                .unwrap();
            assert_eq!(
                event["response"]["usage"]["input_tokens_details"]["cached_tokens"],
                0
            );
        }
    }

    /// When `index` is omitted from upstream, two calls with different ids must not collapse into one.
    #[tokio::test]
    async fn missing_index_with_distinct_ids_keeps_calls_separate() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_noidx\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_noidx\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"exec_command\",\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let items = completed["response"]["output"].as_array().unwrap();

        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["call_id"], "call_a");
        assert_eq!(items[0]["name"], "read_file");
        assert_eq!(items[0]["arguments"], r#"{"path":"a.txt"}"#);
        assert_eq!(items[1]["call_id"], "call_b");
        assert_eq!(items[1]["name"], "exec_command");
        assert_eq!(items[1]["arguments"], r#"{"cmd":"ls"}"#);
    }

    /// When `index` is omitted from the upstream, arguments without id must be included in the same call.
    /// It cannot be treated as a new call and exploded into multiple items.
    #[tokio::test]
    async fn missing_index_argument_fragments_stay_in_one_call() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_frag\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_frag\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"type\":\"function\",\"function\":{\"arguments\":\"\\\"a.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let items = completed["response"]["output"].as_array().unwrap();

        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["call_id"], "call_a");
        assert_eq!(items[0]["arguments"], r#"{"path":"a.txt"}"#);
    }

    /// When the upstream omits `index` and sends the same id repeatedly (some gateways repeat the entire header in every frame),
    /// Shall not be judged as a new call.
    #[tokio::test]
    async fn missing_index_repeated_same_id_stays_in_one_call() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_rep\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_rep\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"\\\"a.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let items = completed["response"]["output"].as_array().unwrap();

        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["call_id"], "call_a");
        assert_eq!(items[0]["arguments"], r#"{"path":"a.txt"}"#);
    }

    #[tokio::test]
    async fn finalization_keeps_non_contiguous_tool_index() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_sparse\",\"model\":\"gpt-6-astra\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":2,\"id\":\"call_sparse\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;
        let events = parse_sse_events(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let items = completed["response"]["output"].as_array().unwrap();

        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "read_file");
        assert_eq!(items[0]["call_id"], "call_sparse");
        assert_eq!(items[0]["arguments"], r#"{"path":"README.md"}"#);
    }

    #[tokio::test]
    async fn root_combinator_arguments_are_unwrapped_on_all_stream_events() {
        let request = json!({"tools":[{"type":"function","name":"lookup",
            "parameters":{"anyOf":[{"type":"object","properties":{"q":{"type":"string"}}}]}}]});
        let context =
            super::super::transform_codex_chat::build_codex_tool_context_from_request(&request);
        let output = collect_with_context(vec![
            "data: {\"id\":\"chatcmpl_wrapped\",\"model\":\"gemini-3.8-flash\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"arguments\\\":\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_wrapped\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"q\\\":\\\"hello\\\"}}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ], context).await;
        let events = parse_sse_events(&output);
        let deltas: String = events
            .iter()
            .filter(|e| e["type"] == "response.function_call_arguments.delta")
            .filter_map(|e| e["delta"].as_str())
            .collect();
        assert_eq!(deltas, r#"{"q":"hello"}"#);
        let done = events
            .iter()
            .find(|e| e["type"] == "response.function_call_arguments.done")
            .unwrap();
        assert_eq!(done["arguments"], r#"{"q":"hello"}"#);
        let completed = events
            .iter()
            .find(|e| e["type"] == "response.completed")
            .unwrap();
        assert_eq!(
            completed["response"]["output"][0]["arguments"],
            done["arguments"]
        );
    }

    #[tokio::test]
    async fn restores_custom_tool_input_stream_events() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{ "type": "custom", "name": "exec" }]
        });
        let context =
            super::super::transform_codex_chat::build_codex_tool_context_from_request(&request);
        let output = collect_with_context(
            vec![
                "data: {\"id\":\"chatcmpl_custom\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_custom\",\"type\":\"function\",\"function\":{\"name\":\"exec\"}}]}}]}\n\n",
                "data: {\"id\":\"chatcmpl_custom\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"input\\\":\"}}]}}]}\n\n",
                "data: {\"id\":\"chatcmpl_custom\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"ls -la\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ],
            context,
        )
        .await;

        assert!(output.contains("event: response.custom_tool_call_input.delta"));
        assert!(output.contains("event: response.custom_tool_call_input.done"));
        assert!(!output.contains("event: response.function_call_arguments.delta"));
        assert!(!output.contains("event: response.function_call_arguments.done"));
        assert!(output.contains("\"id\":\"ctc_call_custom\""));
        assert!(output.contains("\"type\":\"custom_tool_call\""));
        assert!(output.contains("\"name\":\"exec\""));
        assert!(output.contains("\"input\":\"ls -la\""));
    }

    #[tokio::test]
    async fn canonicalizes_streamed_tool_call_arguments_on_done_events() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_args\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_args\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{ \\\"b\\\": 2,\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_args\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\" \\\"a\\\": 1 }\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains(r#""arguments":"{\"a\":1,\"b\":2}""#));
    }

    #[tokio::test]
    async fn preserves_reasoning_content_on_streamed_tool_call_items() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_tool_reasoning\",\"model\":\"gpt-6-luna\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Need file.\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_tool_reasoning\",\"model\":\"gpt-6-luna\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_tool_reasoning\",\"model\":\"gpt-6-luna\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.output_item.done"));
        assert!(output.contains("\"type\":\"function_call\""));
        assert!(output.contains("\"reasoning_content\":\"Need file.\""));
    }

    #[tokio::test]
    async fn preserves_late_reasoning_content_on_streamed_tool_call_items() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_tool_late_reasoning\",\"model\":\"gpt-6-luna\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_tool_late_reasoning\",\"model\":\"gpt-6-luna\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"README.md\\\"}\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl_tool_late_reasoning\",\"model\":\"gpt-6-luna\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Need file.\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_tool_late_reasoning\",\"model\":\"gpt-6-luna\",\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.output_item.done"));
        assert!(output.contains("\"type\":\"function_call\""));
        assert!(output.contains("\"reasoning_content\":\"Need file.\""));
    }

    #[tokio::test]
    async fn restores_namespace_on_streamed_tool_call_items() {
        let request = json!({
            "model": "gpt-5.4",
            "input": [{
                "type": "tool_search_output",
                "call_id": "call_tool_search_1",
                "tools": [{
                    "type": "namespace",
                    "name": "mcp__codex_apps__gmail",
                    "tools": [{
                        "type": "function",
                        "name": "_search_emails",
                        "description": "Search Gmail.",
                        "parameters": {"type": "object"}
                    }]
                }]
            }]
        });
        let context =
            super::super::transform_codex_chat::build_codex_tool_context_from_request(&request);
        let output = collect_with_context(
            vec![
                "data: {\"id\":\"chatcmpl_gmail\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_gmail\",\"type\":\"function\",\"function\":{\"name\":\"mcp__codex_apps__gmail___search_emails\"}}]}}]}\n\n",
                "data: {\"id\":\"chatcmpl_gmail\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"query\\\":\\\"in:inbox\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ],
            context,
        )
        .await;

        assert!(output.contains("\"type\":\"function_call\""));
        assert!(output.contains("\"namespace\":\"mcp__codex_apps__gmail\""));
        assert!(output.contains("\"name\":\"_search_emails\""));
        assert!(output.contains(r#""arguments":"{\"query\":\"in:inbox\"}""#));
    }

    #[tokio::test]
    async fn restores_tool_search_on_streamed_tool_call_items() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": "Search for Gmail tools."
        });
        let context =
            super::super::transform_codex_chat::build_codex_tool_context_from_request(&request);
        let output = collect_with_context(
            vec![
                "data: {\"id\":\"chatcmpl_tool_search\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_tool_search_1\",\"type\":\"function\",\"function\":{\"name\":\"tool_search\"}}]}}]}\n\n",
                "data: {\"id\":\"chatcmpl_tool_search\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"query\\\":\\\"Gmail search emails\\\",\\\"limit\\\":10}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n",
            ],
            context,
        )
        .await;

        assert!(output.contains("\"type\":\"tool_search_call\""));
        assert!(output.contains("\"execution\":\"client\""));
        assert!(output.contains("\"call_id\":\"call_tool_search_1\""));
        assert!(output.contains("\"query\":\"Gmail search emails\""));
    }

    #[tokio::test]
    async fn stream_error_emits_failed_without_completed() {
        let upstream = stream::iter(vec![Err::<Bytes, std::io::Error>(std::io::Error::other(
            "boom",
        ))]);
        let converted = create_responses_sse_stream_from_chat_with_context(
            upstream,
            CodexToolContext::default(),
        );
        let bytes: Vec<Bytes> = converted.map(|item| item.unwrap()).collect().await;
        let output = String::from_utf8(bytes.concat()).unwrap();

        assert!(output.contains("event: response.failed"));
        assert!(!output.contains("event: response.completed"));
    }

    #[tokio::test]
    async fn stream_end_with_output_without_finish_reason_emits_incomplete_without_failed() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_truncated\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
        ])
        .await;

        assert!(output.contains("event: response.completed"));
        assert!(output.contains("\"status\":\"incomplete\""));
        assert!(output.contains("\"incomplete_details\":{\"reason\":\"max_output_tokens\"}"));
        assert!(!output.contains("event: response.failed"));
    }

    #[tokio::test]
    async fn stream_end_without_output_or_finish_reason_emits_failed_without_completed() {
        let output = collect(vec![
            "data: {\"id\":\"chatcmpl_truncated\",\"model\":\"gpt-5.4\",\"choices\":[{\"delta\":{}}]}\n\n",
        ])
        .await;

        assert!(output.contains("event: response.failed"));
        assert!(output.contains("stream_truncated"));
        assert!(!output.contains("event: response.completed"));
    }

    #[tokio::test]
    async fn chat_sse_error_event_emits_failed_without_completed() {
        let output = collect(vec![
            "event: error\ndata: {\"error\":{\"message\":\"bad request\",\"type\":\"invalid_request_error\"}}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.failed"));
        assert!(output.contains("bad request"));
        assert!(output.contains("invalid_request_error"));
        assert!(!output.contains("event: response.completed"));
    }

    #[tokio::test]
    async fn chat_sse_data_only_error_emits_failed_without_completed() {
        let output = collect(vec![
            "data: {\"error\":{\"message\":\"quota exceeded\",\"code\":\"rate_limit_exceeded\"}}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(output.contains("event: response.failed"));
        assert!(output.contains("quota exceeded"));
        assert!(output.contains("rate_limit_exceeded"));
        assert!(!output.contains("event: response.completed"));
    }

    #[tokio::test]
    async fn stream_completed_with_only_reasoning_or_empty_output_emits_failed() {
        let reasoning_only = collect(vec![
            "data: {\"id\":\"chatcmpl_reason_only\",\"model\":\"gemini-4-neon\",\"choices\":[{\"delta\":{\"reasoning_text\":\"Thinking through options...\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_reason_only\",\"model\":\"gemini-4-neon\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":4239,\"total_tokens\":4339}}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(reasoning_only.contains("event: response.failed"));
        assert!(reasoning_only.contains("upstream_empty_output"));
        assert!(!reasoning_only.contains("event: response.completed"));

        let empty_stop = collect(vec![
            "data: {\"id\":\"chatcmpl_empty_stop\",\"model\":\"gemini-4-neon\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":50,\"total_tokens\":150}}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(empty_stop.contains("event: response.failed"));
        assert!(empty_stop.contains("upstream_empty_output"));
        assert!(!empty_stop.contains("event: response.completed"));

        let truncated_reasoning_only = collect(vec![
            "data: {\"id\":\"chatcmpl_reason_len\",\"model\":\"gemini-4-neon\",\"choices\":[{\"delta\":{\"reasoning_text\":\"Cut off mid-thought\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl_reason_len\",\"model\":\"gemini-4-neon\",\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        ])
        .await;

        assert!(truncated_reasoning_only.contains("event: response.completed"));
        assert!(truncated_reasoning_only.contains("\"status\":\"incomplete\""));
        assert!(!truncated_reasoning_only.contains("event: response.failed"));
    }
}
