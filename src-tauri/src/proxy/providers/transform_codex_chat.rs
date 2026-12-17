//! Codex Responses ↔ OpenAI Chat Completions conversion.
//!
//! This module is used when the Codex client talks to Copilot Bridge Atlas through the
//! Responses API, while the selected upstream provider only exposes an
//! OpenAI-compatible Chat Completions endpoint.

use super::codex_chat_common::{
    append_reasoning_content, extract_reasoning_field_text, extract_reasoning_summary_text,
    response_function_call_item, response_function_call_item_with_namespace,
    validate_replayable_history,
};
use super::copilot_model_map::is_grok_model;
use super::tool_integer_repair::repair_integer_arguments;
use crate::proxy::{
    error::ProxyError,
    json_canonical::{
        canonical_json_string, canonicalize_json_string_if_parseable, canonicalize_tool_arguments,
        sanitize_tool_arguments_object, short_sha256_hex,
    },
    tool_media::{
        chat_file_from_input_file, flush_pending_chat_tool_media, plan_chat_tool_output_media,
        queue_chat_tool_output_media, strip_and_clamp_media_from_tool_value,
        TOOL_RESULT_MEDIA_MOVED_MARKER,
    },
};
use indexmap::IndexMap;
use serde_json::value::RawValue;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const EXTRA_CHAT_PASSTHROUGH_FIELDS: &[&str] = &[
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "metadata",
    "n",
    "parallel_tool_calls",
    "presence_penalty",
    "response_format",
    "seed",
    "service_tier",
    "stop",
    "stream_options",
    "top_logprobs",
    "user",
];

const TOOL_SEARCH_PROXY_NAME: &str = "tool_search";
const CUSTOM_TOOL_INPUT_FIELD: &str = "input";
const CHAT_TOOL_NAME_MAX_LEN: usize = 64;
const CUSTOM_TOOL_INPUT_DESCRIPTION: &str = "Raw string input for the original custom tool. Preserve formatting exactly and follow the original tool definition embedded in the description.";
const CUSTOM_TOOL_PRESERVED_METADATA_HEADING: &str = "Original tool definition:";
const SINGLE_CHANNEL_TURN_RULE: &str = "Any response without a tool call immediately ends your turn and returns control to the user, because this endpoint has no separate commentary channel for emitting a standalone intermediate message and continuing afterward. Even if a tool instruction asks for a standalone status, progress, or completion marker (such as `::browser-complete`) before another tool or final reply, never end a turn with only that marker or transitional text: include your next tool call or your complete final answer in the same response, and omit standalone markers.";
const SINGLE_CHANNEL_CUA_TOOL_RULE: &str = "Never emit any standalone status or progress marker message before another tool call or final reply—any response without a tool call immediately ends your turn. Proceed directly to your next tool call or deliver your complete final reply.";

/// Rewrite tool descriptions that instruct models to emit standalone
/// `::browser-complete` commentary messages, which terminate turns early on
/// single-channel Chat Completions endpoints. Deterministic for KV-cache
/// prefix stability.
fn rewrite_single_channel_tool_description(desc: &str) -> Option<String> {
    if !desc.contains("::browser-complete") {
        return None;
    }

    let mut out = desc.to_string();
    let replacements = [
        (
            "Each `cua_repl.js` call opens or continues a browser activity. Keep consecutive calls together. The activity stays open across messages until you emit completion commentary.",
            "Keep consecutive `cua_repl.js` calls together within the same task.",
        ),
        (
            "**Manual takeover takes priority over the table below.** For a required manual browser step, call the documented takeover API before asking the user to act, unless takeover is already pending. Explain the required step in your final reply. Tab marking alone does not transfer control. While waiting for the user to finish and return control, emit no completion and make no CUA calls, even when answering side questions. The takeover API returning does not end this wait. When the user returns or unblocks you, resume browser work and apply the table. If they cancel, replace, or no longer need the browser work, close the activity before answering, even without another CUA call.",
            "**Manual takeover takes priority.** For a required manual browser step, call the documented takeover API before asking the user to act, unless takeover is already pending, and explain the required step in your final reply. Tab marking alone does not transfer control. While waiting for the user to finish and return control, make no CUA calls, even when answering side questions. The takeover API returning does not end this wait. When the user returns or unblocks you, resume browser work. If the user cancels, replaces, or no longer needs the browser work, answer them directly in your final reply without making any extra CUA or marker-only messages.",
        ),
        (
            "Completion is a standalone assistant commentary message containing only `::browser-complete{title=\"<headline>\"}`. Never put it in a tool call or final reply. Use 3–6 words starting with a past-tense verb to describe the observed outcome. Omit identifiers.",
            "",
        ),
        (
            "After a user cancels pending browser work: commentary `::browser-complete{title=\"Stopped browser work\"}`, then the final acknowledgement. No browser call is needed.",
            "",
        ),
        (
            "For an open browser activity:\n\n| Next action                                   | Required output order                                                                     |\n| --------------------------------------------- | ----------------------------------------------------------------------------------------- |\n| Another CUA call                              | Continue without completion.                                                              |\n| A non-CUA tool, final reply, or chat question | Finish required tab marking, emit completion, then take that action in the same response. |",
            "",
        ),
        (
            "With no open activity, emit no completion. Later CUA use requires a fresh completion at the next table boundary.",
            "",
        ),
        (
            "If you need a one-time sign-in code, information, or confirmation from the user, follow the table and ask in chat. One-time code entry alone does not require takeover.",
            "If you need a one-time sign-in code, information, or confirmation from the user, ask in chat directly. One-time code entry alone does not require takeover.",
        ),
    ];

    for (from, to) in replacements {
        if out.contains(from) {
            out = out.replace(from, to);
        }
    }

    if out.contains("::browser-complete") {
        out = out
            .lines()
            .filter(|line| !line.contains("::browser-complete"))
            .collect::<Vec<_>>()
            .join("\n");
    }

    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    let mut out = out.trim().to_string();
    if !out.contains(SINGLE_CHANNEL_CUA_TOOL_RULE) {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(SINGLE_CHANNEL_CUA_TOOL_RULE);
    }

    Some(out)
}

/// Apply single-channel turn guidance to Chat Completions instructions when
/// the request carries dual-channel commentary instructions or CUA completion
/// marker tools (`::browser-complete`). Deterministic so the KV-cache prefix
/// remains identical across turns.
fn append_single_channel_turn_rule_if_needed(
    instructions: String,
    has_tools: bool,
    rewrote_cua_tool: bool,
) -> String {
    if !has_tools || instructions.contains(SINGLE_CHANNEL_TURN_RULE) {
        return instructions;
    }
    let references_dual_channel = rewrote_cua_tool
        || instructions.contains("`commentary` channel")
        || instructions.contains("commentary channel");
    if !references_dual_channel {
        return instructions;
    }
    let sep = if instructions.is_empty() || instructions.ends_with('\n') {
        ""
    } else {
        "\n\n"
    };
    format!("{instructions}{sep}{SINGLE_CHANNEL_TURN_RULE}")
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CodexToolKind {
    Function,
    Namespace,
    Custom,
    ToolSearch,
}

#[derive(Debug, Clone)]
pub(crate) struct CodexToolSpec {
    pub(crate) kind: CodexToolKind,
    pub(crate) name: String,
    pub(crate) namespace: Option<String>,
    pub(crate) parameters: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CodexToolContext {
    chat_tools: Vec<Value>,
    seen_chat_names: HashSet<String>,
    chat_name_to_spec: HashMap<String, CodexToolSpec>,
    namespace_name_to_chat_name: HashMap<(String, String), String>,
    wrapped_arguments: HashSet<String>,
    grok_integer_repair: bool,
}

impl CodexToolContext {
    pub(crate) fn enable_for_outbound_model(&mut self, outbound_model: Option<&str>) {
        self.grok_integer_repair = outbound_model.is_some_and(is_grok_model);
    }

    pub(crate) fn should_buffer_arguments(&self, name: &str) -> bool {
        self.grok_integer_repair
            && self
                .lookup_chat_name(name)
                .is_some_and(|spec| spec.parameters.is_some())
    }

    fn schema_for_recipient(&self, recipient: &str) -> Option<&Value> {
        self.lookup_chat_name(recipient)
            .or_else(|| {
                let (namespace, name) = recipient.split_once('.')?;
                let chat_name = self
                    .namespace_name_to_chat_name
                    .get(&(namespace.to_string(), name.to_string()))?;
                self.lookup_chat_name(chat_name)
            })
            .and_then(|spec| spec.parameters.as_ref())
    }

    pub(crate) fn repair_arguments(&self, name: &str, arguments: &str) -> String {
        if !self.grok_integer_repair {
            return arguments.to_string();
        }
        let Some(schema) = self
            .lookup_chat_name(name)
            .and_then(|spec| spec.parameters.as_ref())
        else {
            return arguments.to_string();
        };
        repair_integer_arguments(arguments, schema, &|recipient| {
            self.schema_for_recipient(recipient)
        })
    }

    pub(crate) fn has_wrapped_arguments(&self, name: &str) -> bool {
        self.wrapped_arguments.contains(name)
    }

    pub(crate) fn unwrap_arguments(&self, name: &str, arguments: &str) -> String {
        if self.has_wrapped_arguments(name) && !arguments.is_empty() {
            if self.grok_integer_repair {
                if let Ok(mut value) =
                    serde_json::from_str::<IndexMap<String, Box<RawValue>>>(arguments)
                {
                    if let Some(raw) = value.swap_remove("arguments") {
                        return serde_json::from_str::<String>(raw.get())
                            .unwrap_or_else(|_| raw.get().to_string());
                    }
                }
            }
            if let Ok(Value::Object(mut value)) = serde_json::from_str(arguments) {
                if let Some(arguments) = value.remove("arguments") {
                    // Some Chat gateways serialize the nested object again.
                    return canonicalize_tool_arguments(Some(&arguments));
                }
            }
        }
        arguments.to_string()
    }

    pub(crate) fn chat_tools(&self) -> &[Value] {
        &self.chat_tools
    }

    pub(crate) fn lookup_chat_name(&self, chat_name: &str) -> Option<&CodexToolSpec> {
        self.chat_name_to_spec.get(chat_name)
    }

    pub(crate) fn is_custom_tool_chat_name(&self, chat_name: &str) -> bool {
        self.lookup_chat_name(chat_name)
            .is_some_and(|spec| matches!(&spec.kind, CodexToolKind::Custom))
    }

    pub(crate) fn chat_name_for_response_function(
        &self,
        name: &str,
        namespace: Option<&str>,
    ) -> String {
        if let Some(namespace) = namespace.filter(|value| !value.is_empty()) {
            if let Some(chat_name) = self
                .namespace_name_to_chat_name
                .get(&(namespace.to_string(), name.to_string()))
            {
                return chat_name.clone();
            }
            return flatten_namespace_tool_name(namespace, name);
        }

        name.to_string()
    }

    fn add_chat_tool(&mut self, chat_name: String, spec: CodexToolSpec, chat_tool: Value) {
        if chat_name.trim().is_empty() || self.seen_chat_names.contains(&chat_name) {
            return;
        }
        self.seen_chat_names.insert(chat_name.clone());
        if let Some(namespace) = spec.namespace.as_ref() {
            self.namespace_name_to_chat_name
                .insert((namespace.clone(), spec.name.clone()), chat_name.clone());
        }
        self.chat_name_to_spec.insert(chat_name, spec);
        self.chat_tools.push(chat_tool);
    }

    fn add_function_tool(&mut self, tool: &Value, namespace: Option<&str>) {
        let Some(original_name) = responses_tool_name(tool) else {
            return;
        };
        let chat_name = namespace
            .map(|namespace| flatten_namespace_tool_name(namespace, &original_name))
            .unwrap_or_else(|| original_name.clone());

        let Some(mut chat_tool) = responses_function_tool_to_chat_tool(tool, &chat_name) else {
            return;
        };
        // Save the original schema before a Chat gateway envelope changes it.
        let original_parameters = tool
            .get("function")
            .and_then(|function| function.get("parameters"))
            .or_else(|| tool.get("parameters"))
            .filter(|parameters| parameters.is_object())
            .cloned();
        let parameters = &mut chat_tool["function"]["parameters"];
        if ["anyOf", "oneOf", "allOf"]
            .iter()
            .any(|key| parameters.get(key).is_some())
        {
            // Gemini rejects root combinators and treats nested unions as
            // strings. Retain the original schema in an explicit JSON envelope.
            let description = format!(
                "A JSON-encoded object of tool arguments. Return valid JSON inside this string, not key=value text or Markdown. The object must satisfy the original schema.\nOriginal JSON Schema:\n{}",
                canonical_json_string(parameters)
            );
            *parameters = json!({
                "type": "object",
                "properties": {"arguments": {"type":"string", "description":description}},
                "required": ["arguments"],
                "additionalProperties": false
            });
            self.wrapped_arguments.insert(chat_name.clone());
        }
        let spec = CodexToolSpec {
            kind: if namespace.is_some() {
                CodexToolKind::Namespace
            } else {
                CodexToolKind::Function
            },
            name: original_name,
            namespace: namespace.map(ToString::to_string),
            parameters: original_parameters,
        };
        self.add_chat_tool(chat_name, spec, chat_tool);
    }

    fn add_custom_tool(&mut self, tool: &Value) {
        let Some(name) = responses_tool_name(tool) else {
            return;
        };
        let description = json!(responses_custom_tool_description(tool));
        let chat_tool = json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": {
                    "type": "object",
                    "properties": {
                        CUSTOM_TOOL_INPUT_FIELD: {
                            "type": "string",
                            "description": CUSTOM_TOOL_INPUT_DESCRIPTION
                        }
                    },
                    "required": [CUSTOM_TOOL_INPUT_FIELD]
                }
            }
        });
        let spec = CodexToolSpec {
            kind: CodexToolKind::Custom,
            name: name.clone(),
            namespace: None,
            parameters: None,
        };
        self.add_chat_tool(name, spec, chat_tool);
    }

    fn add_tool_search_tool(&mut self) {
        let chat_tool = json!({
            "type": "function",
            "function": {
                "name": TOOL_SEARCH_PROXY_NAME,
                "description": "Search and load Codex tools, plugins, connectors, and MCP namespaces for the current task.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Search query for tools or connectors to load."
                        },
                        "limit": {
                            "type": "integer",
                            "description": "Maximum number of tool groups to return."
                        }
                    },
                    "required": ["query"]
                }
            }
        });
        let spec = CodexToolSpec {
            kind: CodexToolKind::ToolSearch,
            name: TOOL_SEARCH_PROXY_NAME.to_string(),
            namespace: None,
            parameters: None,
        };
        self.add_chat_tool(TOOL_SEARCH_PROXY_NAME.to_string(), spec, chat_tool);
    }

    fn add_namespace_tool(&mut self, namespace_tool: &Value) {
        let Some(namespace) = namespace_tool.get("name").and_then(|v| v.as_str()) else {
            return;
        };
        let Some(children) = namespace_tool
            .get("tools")
            .or_else(|| namespace_tool.get("children"))
            .and_then(|v| v.as_array())
        else {
            return;
        };

        for child in children {
            if child.get("type").and_then(|v| v.as_str()) == Some("function") {
                self.add_function_tool(child, Some(namespace));
            }
        }
    }

    fn add_response_tool(&mut self, tool: &Value) {
        match tool {
            Value::String(name) => {
                self.add_custom_tool(&json!({
                    "type": "custom",
                    "name": name
                }));
            }
            Value::Object(_) => match tool.get("type").and_then(|v| v.as_str()) {
                Some("function") => self.add_function_tool(tool, None),
                Some("custom") => self.add_custom_tool(tool),
                Some("tool_search") => self.add_tool_search_tool(),
                Some("namespace") => self.add_namespace_tool(tool),
                _ => {}
            },
            _ => {}
        }
    }
}

pub(crate) fn build_codex_tool_context_from_request(body: &Value) -> CodexToolContext {
    let mut context = CodexToolContext::default();

    if let Some(tools) = body.get("tools").and_then(|v| v.as_array()) {
        for tool in tools {
            context.add_response_tool(tool);
        }
    }

    if let Some(input) = body.get("input") {
        collect_input_declared_tools(input, &mut context);
    }

    context
}

/// Convert an OpenAI Responses request into an OpenAI Chat Completions request,
/// preserving the requested GPT reasoning effort.
pub fn responses_to_chat_completions(body: Value) -> Result<Value, ProxyError> {
    validate_replayable_history(body.get("input"))?;
    let mut result = json!({});
    let tool_context = build_codex_tool_context_from_request(&body);

    if let Some(model) = body.get("model") {
        result["model"] = model.clone();
    }

    let mut normalized_tools = tool_context.chat_tools().to_vec();
    let has_tools = !normalized_tools.is_empty();
    let mut rewrote_cua_tool = false;
    for tool in &mut normalized_tools {
        if let Some(desc) = tool
            .pointer("/function/description")
            .and_then(Value::as_str)
        {
            if let Some(rewritten) = rewrite_single_channel_tool_description(desc) {
                tool["function"]["description"] = Value::String(rewritten);
                rewrote_cua_tool = true;
            }
        }
    }

    let mut messages = Vec::new();

    if let Some(instructions) = body.get("instructions") {
        let instructions = instruction_text(instructions);
        if !instructions.is_empty() {
            let instructions = append_single_channel_turn_rule_if_needed(
                instructions,
                has_tools,
                rewrote_cua_tool,
            );
            messages.push(json!({
                "role": "system",
                "content": instructions
            }));
        }
    }

    if let Some(input) = body.get("input") {
        append_responses_input_as_chat_messages(input, &mut messages, &tool_context)?;
    }
    // Later instructions belong at their original turn boundary. Hoisting them
    // into the first system message rewrites previously sent context.
    result["messages"] = json!(messages);

    if let Some(max_tokens) = body.get("max_output_tokens") {
        result["max_tokens"] = max_tokens.clone();
    }
    if let Some(max_tokens) = body.get("max_tokens") {
        result["max_tokens"] = max_tokens.clone();
    }
    if let Some(max_tokens) = body.get("max_completion_tokens") {
        result["max_completion_tokens"] = max_tokens.clone();
    }

    for key in ["temperature", "top_p", "stream"] {
        if let Some(value) = body.get(key) {
            result[key] = value.clone();
        }
    }

    if let Some(effort) = body.pointer("/reasoning/effort") {
        result["reasoning_effort"] = effort.clone();
    }

    if !normalized_tools.is_empty() {
        result["tools"] = json!(normalized_tools);
        if body["model"].as_str().is_some_and(|model| {
            model
                .rsplit('/')
                .next()
                .unwrap_or(model)
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("gemini-"))
        }) {
            for tool in result["tools"].as_array_mut().unwrap() {
                if let Some(schema) = tool.pointer_mut("/function/parameters") {
                    super::gemini_tool_schema::normalize(schema);
                }
            }
        }
    }

    if let Some(tool_choice) = body.get("tool_choice") {
        result["tool_choice"] = responses_tool_choice_to_chat(tool_choice, &tool_context);
    }

    for key in EXTRA_CHAT_PASSTHROUGH_FIELDS {
        if let Some(value) = body.get(*key) {
            result[*key] = value.clone();
        }
    }

    // Strict OpenAI-compatible upstreams (vLLM, enterprise gateways) reject
    // requests that carry tool_choice or parallel_tool_calls without a non-empty
    // tools array. Drop both fields when tools ended up absent or empty after
    // conversion to avoid 503/400 from such providers.
    let has_tools = result
        .get("tools")
        .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()));
    if !has_tools {
        if let Some(obj) = result.as_object_mut() {
            obj.remove("tool_choice");
            obj.remove("parallel_tool_calls");
        }
    }
    // OpenAI compatible upstream does not return usage in SSE by default under streaming, and must be explicitly declared.
    // include_usage will spit out the usage chunk at the end. Codex CLI uses Responses protocol,
    // It does not have stream_options. The lack of this injection will cause GPT streaming requests.
    // The token/cost/cache hit rate are all missing (input/output/cache are all 0).
    inject_openai_stream_include_usage(&mut result);

    Ok(result)
}

pub(crate) fn inject_openai_stream_include_usage(result: &mut Value) {
    let is_stream = result
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !is_stream {
        return;
    }
    match result.get_mut("stream_options") {
        Some(Value::Object(opts)) => {
            opts.insert("include_usage".to_string(), json!(true));
        }
        _ => {
            result["stream_options"] = json!({ "include_usage": true });
        }
    }
}

fn instruction_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(|v| v.as_str())
                    .or_else(|| part.as_str())
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        other => other.as_str().unwrap_or_default().to_string(),
    }
}

fn append_responses_input_as_chat_messages(
    input: &Value,
    messages: &mut Vec<Value>,
    tool_context: &CodexToolContext,
) -> Result<(), ProxyError> {
    let mut pending_tool_calls = Vec::new();
    let mut pending_media = Vec::new();
    let mut pending_reasoning: Option<String> = None;
    let mut last_assistant_index: Option<usize> = None;

    match input {
        Value::String(text) => {
            messages.push(json!({
                "role": "user",
                "content": text
            }));
        }
        Value::Array(items) => {
            for item in items {
                append_responses_item_as_chat_message(
                    item,
                    messages,
                    &mut pending_tool_calls,
                    &mut pending_media,
                    &mut pending_reasoning,
                    &mut last_assistant_index,
                    tool_context,
                )?;
            }
        }
        Value::Object(_) => {
            append_responses_item_as_chat_message(
                input,
                messages,
                &mut pending_tool_calls,
                &mut pending_media,
                &mut pending_reasoning,
                &mut last_assistant_index,
                tool_context,
            )?;
        }
        _ => {}
    }

    // If a later assistant tool-call batch was accumulated after an earlier
    // media-bearing result, the synthetic user media belongs before that next
    // assistant turn.
    flush_pending_chat_tool_media(messages, &mut pending_media);
    flush_pending_tool_calls(
        messages,
        &mut pending_tool_calls,
        &mut pending_media,
        &mut pending_reasoning,
        &mut last_assistant_index,
    );
    // The pending reasoning that remains after the entire input is processed belongs to the "real tail" thinking.
    // (There are no further message/function_calls that can be attached forward), and the attachment is traced back to the last one.
    // assistant; appended when the target already has reasoning_content to retain the embedded of the same turn
    // reasoning and trailing reasoning.
    attach_pending_reasoning_to_previous_assistant(
        messages,
        last_assistant_index,
        &mut pending_reasoning,
    );
    Ok(())
}

fn has_conversation_started(messages: &[Value]) -> bool {
    messages
        .iter()
        .any(|message| message.get("role").and_then(Value::as_str) != Some("system"))
}

fn append_responses_item_as_chat_message(
    item: &Value,
    messages: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<Value>,
    pending_media: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
    last_assistant_index: &mut Option<usize>,
    tool_context: &CodexToolContext,
) -> Result<(), ProxyError> {
    let item_type = item.get("type").and_then(|v| v.as_str());
    match item_type {
        Some("function_call") => {
            append_unique_pending_reasoning(pending_reasoning, responses_item_reasoning_text(item));
            pending_tool_calls.push(responses_function_call_to_chat_tool_call(
                item,
                tool_context,
            ));
        }
        Some("custom_tool_call") => {
            append_unique_pending_reasoning(pending_reasoning, responses_item_reasoning_text(item));
            pending_tool_calls.push(responses_custom_tool_call_to_chat_tool_call(item));
        }
        Some("tool_search_call") => {
            append_unique_pending_reasoning(pending_reasoning, responses_item_reasoning_text(item));
            pending_tool_calls.push(responses_tool_search_call_to_chat_tool_call(item));
        }
        Some("function_call_output") => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_media,
                pending_reasoning,
                last_assistant_index,
            );
            let call_id = item
                .get("call_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let media_plan = item
                .get("output")
                .cloned()
                .and_then(plan_chat_tool_output_media);
            if call_id.is_empty() {
                // Synthetic Codex outputs (e.g. model-authored heartbeats or
                // send_message_to_thread deliveries) arrive as standalone
                // `function_call_output` items with no `call_id` and no prior
                // `function_call`. Emitting `role: "tool"` with an empty
                // `tool_call_id` causes Gemini and strict Chat Completions
                // backends to reject or ignore the message, so preserve it as
                // a user turn instead.
                flush_pending_chat_tool_media(messages, pending_media);
                attach_pending_reasoning_to_previous_assistant(
                    messages,
                    *last_assistant_index,
                    pending_reasoning,
                );
                let content = match media_plan {
                    Some(media_plan) => {
                        let mut parts = Vec::new();
                        if !media_plan.tool_content.is_empty() {
                            parts.push(json!({
                                "type": "text",
                                "text": media_plan.tool_content
                            }));
                        }
                        parts.extend(media_plan.media_parts);
                        Value::Array(parts)
                    }
                    None => Value::String(responses_function_output_text(item)),
                };
                let message = json!({
                    "role": "user",
                    "content": content
                });
                update_last_assistant_index(messages, &message, last_assistant_index);
                messages.push(message);
                return Ok(());
            }
            let output = if let Some(media_plan) = media_plan {
                queue_chat_tool_output_media(pending_media, call_id, media_plan.media_parts);
                media_plan.tool_content
            } else {
                responses_function_output_text(item)
            };
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": output
            }));
        }
        Some("custom_tool_call_output") | Some("tool_search_output") => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_media,
                pending_reasoning,
                last_assistant_index,
            );
            let call_id = item.get("call_id").and_then(|v| v.as_str()).unwrap_or("");
            let mut transformed_item = item.clone();
            let replacement_block = json!({
                "type": "text",
                "text": TOOL_RESULT_MEDIA_MOVED_MARKER
            });
            let mut media_parts = Vec::new();
            let replaced = transformed_item
                .get_mut("output")
                .map(|output| {
                    strip_and_clamp_media_from_tool_value(
                        output,
                        &mut media_parts,
                        &replacement_block,
                        TOOL_RESULT_MEDIA_MOVED_MARKER,
                    )
                })
                .unwrap_or(0);
            let output = if replaced > 0 {
                queue_chat_tool_output_media(pending_media, call_id, media_parts);
                canonical_json_string(&transformed_item)
            } else {
                // Preserve the legacy whole-item representation exactly.
                canonical_json_string(item)
            };
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": output
            }));
        }
        Some("reasoning") => {
            // reasoning always enters pending_reasoning first, and is forward-attached to the subsequent
            // message / function_call (the latter is consumed by flush_pending_tool_calls).
            // Previously, when pending_tool_calls was empty, it was directly traced back to the previous assistant.
            // A new round of thinking will be mistakenly spelled into the old message, resulting in the loss of the following plain text assistant
            // reasoning_content, thereby losing the thinking history across multiple rounds of dialogue.
            // The real tail remainder is determined by the closing logic at the end of the input, or the round boundary message (user, etc.)
            // Backtracking attachment on arrival, see attach_pending_reasoning_to_previous_assistant.
            append_pending_reasoning(pending_reasoning, responses_reasoning_item_text(item));
        }
        // An `additional_tools` carrier declares tools for this request; its
        // nested tools are lifted via `build_codex_tool_context_from_request`
        // and the carrier itself is not a message. It carries a `role` but no
        // `content`, so letting it fall through the generic message arm used
        // to fabricate a `content: null` system message that strict chat
        // gateways reject with `messages[N]: missing field "content"`.
        Some("additional_tools") => {}
        Some("configuration_update") => {}
        Some("input_text" | "input_image" | "input_file" | "input_audio") => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_media,
                pending_reasoning,
                last_assistant_index,
            );
            // `flush_pending_tool_calls` intentionally returns early when
            // there is no new assistant batch. A previous tool result may
            // still have media waiting, so flush it before this new message.
            flush_pending_chat_tool_media(messages, pending_media);
            let role = item
                .get("role")
                .and_then(|v| v.as_str())
                .map(|r| responses_role_to_chat_role(r, has_conversation_started(messages)))
                .unwrap_or("user");
            let content =
                responses_content_to_chat_content(role, &Value::Array(vec![item.clone()]))?;
            let message = json!({
                "role": role,
                "content": content
            });
            if role == "assistant" {
                let mut message = message;
                attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
                update_last_assistant_index(messages, &message, last_assistant_index);
                messages.push(message);
                return Ok(());
            } else {
                // Turn boundary messages for non-assistants (user, etc.): pending reasoning is no longer straightforward
                // Discard, give priority to backtracking and attach to the previous assistant; when it already has reasoning_content
                // Append tail reasoning. reasoning does not allow cross-user turns to leak into subsequent
                // assistant message; no previous assistant can be discarded naturally when attached (equivalent to the original behavior).
                attach_pending_reasoning_to_previous_assistant(
                    messages,
                    *last_assistant_index,
                    pending_reasoning,
                );
            }
            update_last_assistant_index(messages, &message, last_assistant_index);
            messages.push(message);
        }
        Some("message") | None => {
            if item.get("role").is_some() || item.get("content").is_some() {
                flush_pending_tool_calls(
                    messages,
                    pending_tool_calls,
                    pending_media,
                    pending_reasoning,
                    last_assistant_index,
                );
                flush_pending_chat_tool_media(messages, pending_media);
                let message = responses_message_item_to_chat_message(
                    item,
                    pending_reasoning,
                    messages,
                    *last_assistant_index,
                )?;
                update_last_assistant_index(messages, &message, last_assistant_index);
                messages.push(message);
            } else if pending_media.is_empty() {
                // Preserve legacy no-media ordering: inert message-like items
                // used to close a pending tool-call batch.
                flush_pending_tool_calls(
                    messages,
                    pending_tool_calls,
                    pending_media,
                    pending_reasoning,
                    last_assistant_index,
                );
            }
        }
        _ => {
            if item.get("role").is_some() || item.get("content").is_some() {
                flush_pending_tool_calls(
                    messages,
                    pending_tool_calls,
                    pending_media,
                    pending_reasoning,
                    last_assistant_index,
                );
                flush_pending_chat_tool_media(messages, pending_media);
                let message = responses_message_item_to_chat_message(
                    item,
                    pending_reasoning,
                    messages,
                    *last_assistant_index,
                )?;
                update_last_assistant_index(messages, &message, last_assistant_index);
                messages.push(message);
            } else if pending_media.is_empty() {
                // Preserve legacy no-media ordering without letting an inert
                // unknown item flush a media-bearing result batch.
                flush_pending_tool_calls(
                    messages,
                    pending_tool_calls,
                    pending_media,
                    pending_reasoning,
                    last_assistant_index,
                );
            }
        }
    }

    Ok(())
}

fn responses_function_output_text(item: &Value) -> String {
    // Cache-sensitive no-media fallback: keep these expressions
    // byte-for-byte equivalent to the pre-fix conversion.
    match item.get("output") {
        Some(Value::String(s)) => canonicalize_json_string_if_parseable(s),
        Some(v) => canonical_json_string(v),
        None => String::new(),
    }
}

fn flush_pending_tool_calls(
    messages: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<Value>,
    pending_media: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
    last_assistant_index: &mut Option<usize>,
) {
    if pending_tool_calls.is_empty() {
        return;
    }

    // One Responses model turn can contain an assistant commentary message
    // directly followed by function-call items. Keep them on the same Chat
    // assistant message: a standalone text-only assistant turn teaches Chat
    // models to stop after a progress update instead of emitting the expected
    // tool call.
    if merge_pending_tool_calls_into_adjacent_assistant(
        messages,
        pending_tool_calls,
        pending_reasoning,
    ) {
        *last_assistant_index = Some(messages.len() - 1);
        return;
    }

    // Media from the preceding tool-result batch must be presented before a
    // new assistant tool-call turn. Consecutive outputs do not enter here
    // because `pending_tool_calls` is empty after the first output.
    flush_pending_chat_tool_media(messages, pending_media);
    let mut message = json!({
        "role": "assistant",
        "content": null,
        "tool_calls": std::mem::take(pending_tool_calls)
    });
    attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
    *last_assistant_index = Some(messages.len());
    messages.push(message);
}

/// Merge pending Chat tool calls into a directly adjacent assistant message
/// that does not carry tool calls yet. The Responses input preserves both the
/// commentary text and the calls as separate items of the same model turn;
/// serializing them as two consecutive assistant messages lets Chat models
/// imitate the first text-only message as a complete turn.
fn merge_pending_tool_calls_into_adjacent_assistant(
    messages: &mut [Value],
    pending_tool_calls: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
) -> bool {
    let Some(message) = messages.last_mut() else {
        return false;
    };
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    let has_tool_calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    if has_tool_calls {
        return false;
    }

    let Some(obj) = message.as_object_mut() else {
        return false;
    };
    obj.insert(
        "tool_calls".to_string(),
        Value::Array(std::mem::take(pending_tool_calls)),
    );
    attach_pending_reasoning_to_assistant_unique(message, pending_reasoning);
    true
}

fn attach_pending_reasoning_to_assistant_unique(
    message: &mut Value,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    let existing_text = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let existing_segments: Vec<&str> = existing_text
        .split("\n\n")
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect();
    let missing_segments: Vec<&str> = reasoning
        .split("\n\n")
        .map(str::trim)
        .filter(|segment| !segment.is_empty() && !existing_segments.contains(segment))
        .collect();
    if missing_segments.is_empty() {
        return;
    }

    let merged = if existing_segments.is_empty() {
        missing_segments.join("\n\n")
    } else {
        let existing = existing_segments.join("\n\n");
        let missing = missing_segments.join("\n\n");
        format!("{existing}\n\n{missing}")
    };
    if let Some(obj) = message.as_object_mut() {
        obj.insert("reasoning_content".to_string(), Value::String(merged));
    }
}

fn responses_message_item_to_chat_message(
    item: &Value,
    pending_reasoning: &mut Option<String>,
    messages: &mut [Value],
    last_assistant_index: Option<usize>,
) -> Result<Value, ProxyError> {
    let role = item.get("role").and_then(|v| v.as_str()).unwrap_or("user");
    let chat_role = responses_role_to_chat_role(role, has_conversation_started(messages));
    let content = item
        .get("content")
        .map(|value| responses_content_to_chat_content(chat_role, value))
        .transpose()?
        .unwrap_or(Value::Null);

    let mut message = json!({
        "role": chat_role,
        "content": content
    });

    if chat_role == "assistant" {
        append_pending_reasoning(pending_reasoning, responses_message_reasoning_text(item));
        attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
    } else {
        // Non-assistant turn boundary messages (user, etc.): pending reasoning is no longer directly discarded.
        // Backtrack and attach to the previous assistant; if it already has reasoning_content, append the tail
        // reasoning, while preventing reasoning from leaking to subsequent assistant messages across user rounds.
        attach_pending_reasoning_to_previous_assistant(
            messages,
            last_assistant_index,
            pending_reasoning,
        );
    }

    Ok(message)
}

fn responses_role_to_chat_role(role: &str, conversation_started: bool) -> &'static str {
    match role {
        // Keep leading system/developer instructions as "system", but map
        // mid-conversation developer/system updates (such as Persistent mode's
        // `<current_time_reminder>`) to "user". Gemini bridges hoist every
        // "system" message into the top-level `systemInstruction`, which
        // mutates the prompt prefix and busts the entire conversation cache on
        // every turn if mid-conversation updates carry `role: "system"`.
        "system" | "developer" if !conversation_started => "system",
        "system" | "developer" => "user",
        "assistant" => "assistant",
        "tool" => "tool",
        "user" | "latest_reminder" => "user",
        _ => "user",
    }
}

fn update_last_assistant_index(
    messages: &[Value],
    message: &Value,
    last_assistant_index: &mut Option<usize>,
) {
    match message.get("role").and_then(|v| v.as_str()) {
        Some("assistant") => {
            *last_assistant_index = Some(messages.len());
        }
        Some("tool") => {}
        _ => {
            *last_assistant_index = None;
        }
    }
}

fn append_pending_reasoning(pending_reasoning: &mut Option<String>, reasoning: Option<String>) {
    let Some(reasoning) = reasoning else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    match pending_reasoning {
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(reasoning);
        }
        _ => {
            *pending_reasoning = Some(reasoning.to_string());
        }
    }
}

fn append_unique_pending_reasoning(
    pending_reasoning: &mut Option<String>,
    reasoning: Option<String>,
) {
    let Some(reasoning) = reasoning else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }

    match pending_reasoning {
        Some(existing) if existing.contains(reasoning) => {}
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(reasoning);
        }
        _ => {
            *pending_reasoning = Some(reasoning.to_string());
        }
    }
}

fn attach_pending_reasoning_to_assistant(
    message: &mut Value,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    if reasoning.trim().is_empty() {
        return;
    }

    if let Some(obj) = message.as_object_mut() {
        append_reasoning_content(obj, &reasoning);
    }
}

/// Attach the pending reasoning that has not been consumed back to the previous assistant message.
///
/// Only two "real tail" scenario calls are allowed:
/// 1. After the entire input is processed, there is still pending_reasoning left - nothing can be done after that.
///    Forward attached message/function_call;
/// 2. When the user waits for the round boundary message to arrive, pending_reasoning is not empty - reasoning is not allowed
///    Cross-user rounds leak to subsequent assistant messages, and attributable thoughts cannot be discarded directly.
///
/// This is already at the tail/boundary ending point, not the forward belonging path of ordinary reasoning;
/// If the target already has reasoning_content, append the tail reasoning to keep the same assistant turn
/// Embedded reasoning and trailing reasoning appear simultaneously in . Regardless of whether the attachment is successful or not,
/// Pending will be consumed (taken away) and will never be left to the next assistant.
fn attach_pending_reasoning_to_previous_assistant(
    messages: &mut [Value],
    last_assistant_index: Option<usize>,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }
    let Some(message) = last_assistant_index.and_then(|index| messages.get_mut(index)) else {
        return;
    };
    if message.get("role").and_then(|v| v.as_str()) != Some("assistant") {
        return;
    }
    if let Some(obj) = message.as_object_mut() {
        append_reasoning_content(obj, reasoning);
    }
}

fn responses_message_reasoning_text(item: &Value) -> Option<String> {
    responses_item_reasoning_text(item)
}

fn responses_item_reasoning_text(item: &Value) -> Option<String> {
    extract_reasoning_field_text(item)
}

fn responses_reasoning_item_text(item: &Value) -> Option<String> {
    extract_reasoning_summary_text(item)
}

fn responses_content_to_chat_content(_role: &str, content: &Value) -> Result<Value, ProxyError> {
    if content.is_null() || content.is_string() {
        return Ok(content.clone());
    }

    let Some(parts) = content.as_array() else {
        return Ok(content.clone());
    };

    let mut chat_parts: Vec<Value> = Vec::new();
    let mut has_non_text_part = false;

    for part in parts {
        let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match part_type {
            "input_text" | "output_text" | "text" => {
                if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        chat_parts.push(json!({
                            "type": "text",
                            "text": text
                        }));
                    }
                }
            }
            "refusal" => {
                if let Some(text) = part.get("refusal").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        chat_parts.push(json!({
                            "type": "text",
                            "text": text
                        }));
                    }
                }
            }
            "input_image" => {
                if let Some(image_url) = part.get("image_url") {
                    let mut image_url = if image_url.is_object() {
                        image_url.clone()
                    } else {
                        json!({ "url": image_url.as_str().unwrap_or_default() })
                    };
                    if let Some(detail) = part.get("detail") {
                        image_url
                            .as_object_mut()
                            .expect("Chat image URL is an object")
                            .entry("detail")
                            .or_insert_with(|| detail.clone());
                    }
                    chat_parts.push(json!({
                        "type": "image_url",
                        "image_url": image_url
                    }));
                    has_non_text_part = true;
                } else if part.get("file_id").is_some() {
                    return Err(ProxyError::InvalidRequest(
                        "Chat Completions cannot represent input_image with only file_id; supply an image_url or data URL, or use the Responses protocol."
                            .to_string(),
                    ));
                }
            }
            "input_file" => {
                if let Some(file) = responses_input_file_to_chat_file(part) {
                    chat_parts.push(json!({
                        "type": "file",
                        "file": file
                    }));
                    has_non_text_part = true;
                }
            }
            "input_audio" => {
                if let Some(input_audio) = part.get("input_audio") {
                    chat_parts.push(json!({
                        "type": "input_audio",
                        "input_audio": input_audio.clone()
                    }));
                    has_non_text_part = true;
                }
            }
            _ => {}
        }
    }

    if !has_non_text_part {
        return Ok(Value::String(
            chat_parts
                .iter()
                .filter_map(|part| part.get("text").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("\n"),
        ));
    }

    Ok(Value::Array(chat_parts))
}

fn responses_input_file_to_chat_file(part: &Value) -> Option<Value> {
    chat_file_from_input_file(part)
}

/// Collect tools declared inline in the request `input` instead of top-level
/// `tools`: `tool_search_output` items (dynamically loaded tool groups) and
/// `additional_tools` carriers (Codex 0.154+ ships extra tools — the
/// `functions`/`collaboration` exec sandbox, plugins — in this Responses
/// private-extension carrier). Keep these tools in the Chat registry so their
/// names remain available when converting subsequent calls and results.
fn collect_input_declared_tools(value: &Value, context: &mut CodexToolContext) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_input_declared_tools(item, context);
            }
        }
        Value::Object(obj) => {
            if matches!(
                obj.get("type").and_then(|v| v.as_str()),
                Some("tool_search_output" | "additional_tools")
            ) {
                if let Some(tools) = obj.get("tools").and_then(|v| v.as_array()) {
                    for tool in tools {
                        context.add_response_tool(tool);
                    }
                }
            }
            for value in obj.values() {
                collect_input_declared_tools(value, context);
            }
        }
        _ => {}
    }
}

pub(crate) fn flatten_namespace_tool_name(namespace: &str, name: &str) -> String {
    let full_name = format!("{namespace}__{name}");
    if full_name.len() <= CHAT_TOOL_NAME_MAX_LEN {
        return full_name;
    }

    let hash = short_sha256_hex(full_name.as_bytes());
    let suffix = format!("__{hash}");
    let prefix_len = CHAT_TOOL_NAME_MAX_LEN.saturating_sub(suffix.len());
    let mut prefix = String::new();
    for ch in full_name.chars() {
        if prefix.len() + ch.len_utf8() > prefix_len {
            break;
        }
        prefix.push(ch);
    }
    format!("{prefix}{suffix}")
}

fn responses_tool_name(tool: &Value) -> Option<String> {
    tool.get("function")
        .and_then(|function| function.get("name"))
        .or_else(|| tool.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn responses_custom_tool_description(tool: &Value) -> String {
    let mut description = String::new();
    description.push_str(CUSTOM_TOOL_PRESERVED_METADATA_HEADING);
    description.push_str("\n```json\n");
    description.push_str(&serialize_tool_definition_for_description(tool));
    description.push_str("\n```");
    description
}

fn serialize_tool_definition_for_description(tool: &Value) -> String {
    // Keep the embedded definition compact to reduce tool-description token
    // overhead for chat-only upstreams, while remaining stable across map
    // storage order.
    canonical_json_string(tool)
}

/// Normalize a function's `parameters` JSON Schema so `type` is always `"object"`.
///
/// Some Responses tools carry `parameters: null` or `parameters: {"type": null}`,
/// but OpenAI Chat Completions strictly requires `{"type": "object", "properties": {...}}`.
fn normalize_function_parameters(params: Option<&Value>) -> Value {
    let mut params = match params {
        Some(Value::Object(obj)) => Value::Object(obj.clone()),
        _ => json!({"type": "object", "properties": {}}),
    };
    if let Some(obj) = params.as_object_mut() {
        // Root combinators are enveloped by CodexToolContext. Adding a type
        // here changes the schema and Gemini rejects type + anyOf together.
        if ["anyOf", "oneOf", "allOf"]
            .iter()
            .any(|key| obj.contains_key(*key))
        {
            return params;
        }
        match obj.get("type").and_then(|v| v.as_str()) {
            Some("object") => {}
            _ => {
                obj.insert("type".to_string(), json!("object"));
            }
        }
    }
    params
}

fn responses_function_tool_to_chat_tool(tool: &Value, chat_name: &str) -> Option<Value> {
    if tool.get("type").and_then(|v| v.as_str()) != Some("function") {
        return None;
    }

    if let Some(function) = tool.get("function") {
        let mut chat_tool = json!({
            "type": "function",
            "function": function.clone()
        });
        if let Some(obj) = chat_tool
            .get_mut("function")
            .and_then(|value| value.as_object_mut())
        {
            // Ensure parameters.type is "object" for strict OpenAI-compatible providers
            let parameters = normalize_function_parameters(obj.get("parameters"));
            obj.insert("parameters".to_string(), parameters);

            obj.insert("name".to_string(), json!(chat_name));
            if obj.get("description").is_some_and(Value::is_null) {
                obj.remove("description");
            }
            if let Some(strict) = tool.get("strict").cloned() {
                obj.entry("strict".to_string()).or_insert(strict);
            }
        }
        return Some(chat_tool);
    }

    let mut function = json!({
        "name": chat_name,
    });
    // Omit a missing description instead of serializing null — hosted tools
    // and undescribed custom tools reach this branch without the field, and
    // strict OpenAI-compatible upstreams reject the whole request on a null
    // value (400 "expected string, received null"). Keep the original
    // name/description/parameters order when the description is present.
    if let Some(description) = tool.get("description").filter(|d| !d.is_null()) {
        function["description"] = description.clone();
    }
    function["parameters"] = normalize_function_parameters(tool.get("parameters"));
    if let Some(strict) = tool.get("strict") {
        function["strict"] = strict.clone();
    }

    Some(json!({
        "type": "function",
        "function": function
    }))
}

pub(crate) fn responses_function_call_to_chat_tool_call(
    item: &Value,
    tool_context: &CodexToolContext,
) -> Value {
    let call_id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let namespace = item.get("namespace").and_then(|v| v.as_str());
    let chat_name = tool_context.chat_name_for_response_function(name, namespace);
    let (mut arguments, repaired) = sanitize_tool_arguments_object(item.get("arguments"));
    if repaired {
        let raw_bytes = item
            .get("arguments")
            .and_then(Value::as_str)
            .map(str::len)
            .unwrap_or(0);
        log::warn!(
            "[Codex Chat] Repaired malformed historical tool-call arguments to {{}} \
             (call_id={call_id}, tool={chat_name}, original_bytes={raw_bytes})"
        );
    }
    if tool_context.has_wrapped_arguments(&chat_name) {
        arguments = canonical_json_string(&json!({"arguments": arguments}));
    }

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": chat_name,
            "arguments": arguments
        }
    })
}

pub(crate) fn responses_custom_tool_call_to_chat_tool_call(item: &Value) -> Value {
    let call_id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let input = item.get("input").cloned().unwrap_or_else(|| json!(""));

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": name,
            "arguments": canonical_json_string(&json!({ CUSTOM_TOOL_INPUT_FIELD: input }))
        }
    })
}

pub(crate) fn responses_tool_search_call_to_chat_tool_call(item: &Value) -> Value {
    let call_id = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let (arguments, repaired) = sanitize_tool_arguments_object(item.get("arguments"));
    if repaired {
        log::warn!(
            "[Codex Chat] Repaired malformed historical tool_search arguments to {{}} \
             (call_id={call_id})"
        );
    }

    json!({
        "id": call_id,
        "type": "function",
        "function": {
            "name": TOOL_SEARCH_PROXY_NAME,
            "arguments": arguments
        }
    })
}

fn responses_tool_choice_to_chat(tool_choice: &Value, tool_context: &CodexToolContext) -> Value {
    match tool_choice {
        Value::Object(obj) if obj.get("type").and_then(|v| v.as_str()) == Some("function") => {
            let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let namespace = obj.get("namespace").and_then(|v| v.as_str());
            let chat_name = tool_context.chat_name_for_response_function(name, namespace);
            json!({
                "type": "function",
                "function": {
                    "name": chat_name
                }
            })
        }
        Value::Object(obj) if obj.get("type").and_then(|v| v.as_str()) == Some("tool_search") => {
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_SEARCH_PROXY_NAME
                }
            })
        }
        Value::Object(obj) if obj.get("type").and_then(|v| v.as_str()) == Some("custom") => {
            let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
            json!({
                "type": "function",
                "function": {
                    "name": name
                }
            })
        }
        _ => tool_choice.clone(),
    }
}

/// Convert a non-streaming Chat Completions response into a Responses response,
/// restoring Codex-specific tool names using the original Responses request.
pub(crate) fn chat_completion_to_response_with_context(
    body: Value,
    tool_context: &CodexToolContext,
) -> Result<Value, ProxyError> {
    let choices = body
        .get("choices")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ProxyError::TransformError("No choices in chat response".to_string()))?;
    let choice = choices
        .first()
        .ok_or_else(|| ProxyError::TransformError("Empty choices in chat response".to_string()))?;
    let message = choice
        .get("message")
        .ok_or_else(|| ProxyError::TransformError("No message in chat choice".to_string()))?;

    let response_id = response_id_from_chat_id(body.get("id").and_then(|v| v.as_str()));
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let created_at = body.get("created").and_then(|v| v.as_u64()).unwrap_or(0);
    let finish_reason = choice.get("finish_reason").and_then(|v| v.as_str());

    let reasoning = extract_reasoning_field_text(message);
    let mut output = Vec::new();
    if let Some(reasoning_item) =
        chat_reasoning_to_response_output_item(reasoning.as_deref(), &response_id)
    {
        output.push(reasoning_item);
    }
    if let Some(message_item) = chat_message_to_response_output_item(message, &response_id) {
        output.push(message_item);
    }
    let tool_calls =
        chat_tool_calls_to_response_output_items(message, reasoning.as_deref(), tool_context);

    // When tool calls have been discarded and no tool calls are left at the end, the Codex will receive a
    // For rounds with "status=completed but no tool calls in the output", the agent loop must be silent.
    // Closing (#4341). At this time, report the error truthfully instead of lying about the success. As long as there is any legal tool left
    // Called, Codex would have continued, the criterion would not hold, and the behavior would remain unchanged.
    //
    // 🔴 Consistent with the streaming branch, only takes effect on the round that should be `completed`: `finish_reason=length`
    // It is truncation. The missing name in the tool call is the result of truncation instead of the upstream sending malformed data. The report is successful.
    // tool_call_dropped will give wrong attribution.
    if response_status_from_finish_reason(finish_reason) == "completed"
        && tool_calls.dropped > 0
        && tool_calls.items.is_empty()
    {
        return Err(ProxyError::TransformError(format!(
            "Upstream returned {} tool call(s) without a function name, \
             leaving no usable tool call in this turn",
            tool_calls.dropped
        )));
    }
    output.extend(tool_calls.items);

    let has_actionable_output = output.iter().any(|item| {
        matches!(
            item.get("type").and_then(Value::as_str),
            Some("message" | "function_call" | "custom_tool_call" | "tool_search_call")
        )
    });
    if response_status_from_finish_reason(finish_reason) == "completed" && !has_actionable_output {
        return Err(ProxyError::TransformError(
            "Upstream Chat Completions response completed with no assistant message or tool call"
                .to_string(),
        ));
    }

    let mut response = json!({
        "id": response_id,
        "object": "response",
        "created_at": created_at,
        "status": response_status_from_finish_reason(finish_reason),
        "model": model,
        "output": output,
        "usage": chat_usage_to_responses_usage(body.get("usage"))
    });

    if finish_reason == Some("length") {
        response["incomplete_details"] = json!({ "reason": "max_output_tokens" });
    }

    Ok(response)
}

fn chat_reasoning_to_response_output_item(
    reasoning: Option<&str>,
    response_id: &str,
) -> Option<Value> {
    let reasoning = reasoning?;
    if reasoning.is_empty() {
        return None;
    }

    Some(json!({
        "id": format!("rs_{response_id}"),
        "type": "reasoning",
        "summary": [{
            "type": "summary_text",
            "text": reasoning
        }]
    }))
}

fn chat_message_to_response_output_item(message: &Value, response_id: &str) -> Option<Value> {
    let mut content = Vec::new();

    if let Some(text) = message.get("content").and_then(|v| v.as_str()) {
        if !text.is_empty() {
            content.push(json!({
                "type": "output_text",
                "text": text,
                "annotations": []
            }));
        }
    } else if let Some(parts) = message.get("content").and_then(|v| v.as_array()) {
        for part in parts {
            let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match part_type {
                "text" | "output_text" => {
                    if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                        if !text.is_empty() {
                            content.push(json!({
                                "type": "output_text",
                                "text": text,
                                "annotations": []
                            }));
                        }
                    }
                }
                "refusal" => {
                    if let Some(text) = part.get("refusal").and_then(|v| v.as_str()) {
                        if !text.is_empty() {
                            content.push(json!({
                                "type": "refusal",
                                "refusal": text
                            }));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(refusal) = message.get("refusal").and_then(|v| v.as_str()) {
        if !refusal.is_empty() {
            content.push(json!({
                "type": "refusal",
                "refusal": refusal
            }));
        }
    }

    if content.is_empty() {
        return None;
    }

    Some(json!({
        "id": message_id_from_response_id(response_id),
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": content
    }))
}

/// Non-streaming tools call the conversion results. `dropped` records the number of items discarded due to lack of legal function names.
/// For the caller to determine whether it is impossible for the Codex to continue this round (see #4341).
struct ChatToolCallItems {
    items: Vec<Value>,
    dropped: usize,
}

fn chat_tool_calls_to_response_output_items(
    message: &Value,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
) -> ChatToolCallItems {
    let mut output = Vec::new();
    let mut dropped = 0usize;

    if let Some(tool_calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
        for (index, tool_call) in tool_calls.iter().enumerate() {
            // Skip tool calls with missing function names (defensive: some models
            // may generate tool calls without providing a valid name)
            let function = tool_call.get("function").unwrap_or(&Value::Null);
            let name = function.get("name").and_then(|v| v.as_str()).unwrap_or("");
            // A pure blank name also does not correspond to any published tool and is treated the same as an empty name.
            if name.trim().is_empty() {
                dropped += 1;
                // Only the structure information is remembered, not the contents of arguments (which may include user code).
                let call_id_empty = tool_call
                    .get("id")
                    .and_then(|v| v.as_str())
                    .is_none_or(str::is_empty);
                let args_bytes = function
                    .get("arguments")
                    .and_then(|v| v.as_str())
                    .map(str::len)
                    .unwrap_or(0);
                log::warn!(
                    "[Codex] dropped tool call: index={index} call_id_empty={call_id_empty} \
                     args_bytes={args_bytes} tools_total={}",
                    tool_calls.len()
                );
                continue;
            }
            output.push(chat_tool_call_to_response_item(
                tool_call,
                index,
                reasoning,
                tool_context,
            ));
        }
    } else if let Some(function_call) = message.get("function_call") {
        match chat_legacy_function_call_to_response_item(function_call, reasoning, tool_context) {
            Some(item) => output.push(item),
            None => dropped += 1,
        }
    }

    ChatToolCallItems {
        items: output,
        dropped,
    }
}

fn chat_tool_call_to_response_item(
    tool_call: &Value,
    index: usize,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
) -> Value {
    let call_id = tool_call
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("call_{index}"));
    let function = tool_call.get("function").unwrap_or(&Value::Null);
    let name = function.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let arguments = serialized_chat_arguments(function, name, tool_context);

    let item_id = response_tool_call_item_id_from_chat_name(&call_id, name, tool_context);
    response_tool_call_item_from_chat_name(
        &item_id,
        "completed",
        &call_id,
        name,
        &arguments,
        reasoning,
        tool_context,
    )
}

fn chat_legacy_function_call_to_response_item(
    function_call: &Value,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
) -> Option<Value> {
    let call_id = function_call
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .unwrap_or("call_0");
    let name = function_call
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // Skip legacy function calls with missing names (defensive: some models
    // may generate function_call without providing a valid name)。
    // A pure blank name also does not correspond to any published tool and is treated the same as an empty name.
    if name.trim().is_empty() {
        // Only the structure information is remembered, not the contents of arguments (which may include user code).
        let args_bytes = function_call
            .get("arguments")
            .and_then(|v| v.as_str())
            .map(str::len)
            .unwrap_or(0);
        log::warn!(
            "[Codex] dropped legacy function_call: call_id={call_id} args_bytes={args_bytes}"
        );
        return None;
    }

    let arguments = serialized_chat_arguments(function_call, name, tool_context);

    let item_id = response_tool_call_item_id_from_chat_name(call_id, name, tool_context);
    Some(response_tool_call_item_from_chat_name(
        &item_id,
        "completed",
        call_id,
        name,
        &arguments,
        reasoning,
        tool_context,
    ))
}

pub(crate) fn response_tool_call_item_id_from_chat_name(
    call_id: &str,
    chat_name: &str,
    tool_context: &CodexToolContext,
) -> String {
    if tool_context.is_custom_tool_chat_name(chat_name) {
        format!("ctc_{call_id}")
    } else {
        format!("fc_{call_id}")
    }
}

pub(crate) fn response_tool_call_item_from_chat_name(
    item_id: &str,
    status: &str,
    call_id: &str,
    chat_name: &str,
    arguments: &str,
    reasoning: Option<&str>,
    tool_context: &CodexToolContext,
) -> Value {
    let unwrapped = tool_context.unwrap_arguments(chat_name, arguments);
    let repaired = tool_context.repair_arguments(chat_name, &unwrapped);
    let arguments = repaired.as_str();
    match tool_context.lookup_chat_name(chat_name) {
        Some(spec) if spec.kind == CodexToolKind::ToolSearch => {
            response_tool_search_call_item(call_id, status, arguments, reasoning)
        }
        Some(spec) if spec.kind == CodexToolKind::Custom => response_custom_tool_call_item(
            item_id, status, call_id, &spec.name, arguments, reasoning,
        ),
        Some(spec) => response_function_call_item_with_namespace(
            item_id,
            status,
            call_id,
            &spec.name,
            spec.namespace.as_deref(),
            arguments,
            reasoning,
        ),
        None => {
            response_function_call_item(item_id, status, call_id, chat_name, arguments, reasoning)
        }
    }
}

fn serialized_chat_arguments(
    function: &Value,
    name: &str,
    tool_context: &CodexToolContext,
) -> String {
    if tool_context.grok_integer_repair && !tool_context.is_custom_tool_chat_name(name) {
        if let Some(Value::String(arguments)) = function.get("arguments") {
            return if arguments.trim().is_empty() {
                "{}".to_string()
            } else {
                arguments.clone()
            };
        }
    }
    canonicalize_tool_arguments(function.get("arguments"))
}

fn response_tool_search_call_item(
    call_id: &str,
    status: &str,
    arguments: &str,
    reasoning: Option<&str>,
) -> Value {
    let parsed_arguments = parse_tool_arguments_object(arguments);
    let mut item = json!({
        "type": "tool_search_call",
        "call_id": call_id,
        "status": status,
        "execution": "client",
        "arguments": parsed_arguments
    });
    super::codex_chat_common::attach_optional_reasoning_content_field(&mut item, reasoning);
    item
}

fn response_custom_tool_call_item(
    item_id: &str,
    status: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
    reasoning: Option<&str>,
) -> Value {
    let input = custom_tool_input_from_chat_arguments(arguments);
    let mut item = json!({
        "id": item_id,
        "type": "custom_tool_call",
        "status": status,
        "call_id": call_id,
        "name": name,
        "input": input
    });
    super::codex_chat_common::attach_optional_reasoning_content_field(&mut item, reasoning);
    item
}

fn parse_tool_arguments_object(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str::<Value>(arguments)
        .ok()
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({ "query": arguments }))
}

pub(crate) fn custom_tool_input_from_chat_arguments(arguments: &str) -> String {
    if arguments.trim().is_empty() {
        return String::new();
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(obj)) => obj
            .get(CUSTOM_TOOL_INPUT_FIELD)
            .and_then(|value| value.as_str())
            .unwrap_or(arguments)
            .to_string(),
        _ => arguments.to_string(),
    }
}

pub(crate) fn chat_usage_to_responses_usage(usage: Option<&Value>) -> Value {
    let Some(usage) = usage.filter(|value| value.is_object() && !value.is_null()) else {
        return json!({
            "input_tokens": 0,
            "input_tokens_details": { "cached_tokens": 0 },
            "output_tokens": 0,
            "total_tokens": 0,
            "output_tokens_details": { "reasoning_tokens": 0 }
        });
    };

    let input_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let total_tokens = usage
        .get("total_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(input_tokens + output_tokens);

    let mut result = json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "total_tokens": total_tokens
    });

    let direct_cache_read = usage.get("cache_read_input_tokens").and_then(Value::as_u64);
    let cached = direct_cache_read
        .or_else(|| {
            usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
        })
        .or_else(|| {
            usage
                .pointer("/input_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
        })
        .unwrap_or(0);
    let cache_write = usage
        .pointer("/prompt_tokens_details/cache_write_tokens")
        .or_else(|| usage.pointer("/input_tokens_details/cache_write_tokens"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            usage
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0);
    if cached > 0 || cache_write > 0 {
        result["input_tokens_details"] = json!({
            "cached_tokens": cached,
            "cache_write_tokens": cache_write
        });
    } else {
        result["input_tokens_details"] = json!({ "cached_tokens": 0 });
    }

    if let Some(details) = usage
        .get("completion_tokens_details")
        .filter(|v| v.is_object())
    {
        let mut details = details.clone();
        if details.get("reasoning_tokens").is_none() {
            details["reasoning_tokens"] = json!(0);
        }
        result["output_tokens_details"] = details;
    } else {
        result["output_tokens_details"] = json!({ "reasoning_tokens": 0 });
    }

    if let Some(cache_read) = direct_cache_read {
        result["cache_read_input_tokens"] = json!(cache_read);
    }
    if cache_write > 0 {
        result["cache_creation_input_tokens"] = json!(cache_write);
    }

    result
}

pub(crate) fn message_id_from_response_id(response_id: &str) -> String {
    format!("msg_{response_id}")
}

/// Repair only Atlas's historical Chat message IDs, leaving native items and
/// opaque tool/reasoning data intact when a conversation switches protocols.
pub(crate) fn normalize_legacy_chat_message_ids(body: &mut Value) {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return;
    };
    let mut renamed = std::collections::HashMap::new();
    for item in input.iter_mut() {
        let is_message = item.get("type").and_then(Value::as_str) == Some("message")
            || (item.get("type").is_none()
                && item.get("role").and_then(Value::as_str) == Some("assistant"));
        if !is_message {
            continue;
        }
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(response_id) = id.strip_suffix("_msg").filter(|id| id.starts_with("resp_")) else {
            continue;
        };
        let new_id = message_id_from_response_id(response_id);
        renamed.insert(id.to_string(), new_id.clone());
        item["id"] = json!(new_id);
    }
    for item in input {
        if item.get("type").and_then(Value::as_str) == Some("item_reference") {
            if let Some(new_id) = item
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| renamed.get(id))
            {
                item["id"] = json!(new_id);
            }
        }
    }
}

pub(crate) fn response_id_from_chat_id(id: Option<&str>) -> String {
    let id = id.unwrap_or("copilot_bridge_atlas");
    if id.starts_with("resp_") {
        id.to_string()
    } else {
        format!("resp_{id}")
    }
}

pub(crate) fn response_status_from_finish_reason(finish_reason: Option<&str>) -> &'static str {
    match finish_reason {
        Some("length") => "incomplete",
        _ => "completed",
    }
}

/// Convert Chat Completions upstream error bodies into OpenAI Responses API style error objects.
///
/// Compatible with two types of input:
/// 1. Standard OpenAI form `{"error": {"message": "...", "type": "...", "code": ...}}`
/// 2. The top level only has `message` / `detail` / minimal error of bare strings
///
/// The output is unified as `{"error": {"message", "type", "code", "param"}}`, which is the same as OpenAI Responses
/// API error responses are consistent; the Codex client's error handling only recognizes this shape.
pub fn chat_error_to_response_error(body: Option<&Value>) -> Value {
    let Some(value) = body else {
        return json!({
            "error": {
                "message": "Upstream returned an empty error response",
                "type": "upstream_error",
                "code": serde_json::Value::Null,
                "param": serde_json::Value::Null,
            }
        });
    };

    if let Some(text) = value.as_str() {
        return json!({
            "error": {
                "message": text,
                "type": "upstream_error",
                "code": serde_json::Value::Null,
                "param": serde_json::Value::Null,
            }
        });
    }

    let source = value.get("error").unwrap_or(value);

    let message = source
        .get("message")
        .or_else(|| source.get("detail"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .or_else(|| source.as_str().map(ToString::to_string))
        .unwrap_or_else(|| {
            // If the text cannot be extracted from the field, the entire JSON is serialized back to facilitate user troubleshooting.
            serde_json::to_string(source).unwrap_or_else(|_| "Upstream error".to_string())
        });

    let error_type = source
        .get("type")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| "upstream_error".to_string());

    let code = source
        .get("code")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    let param = source
        .get("param")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    json!({
        "error": {
            "message": message,
            "type": error_type,
            "code": code,
            "param": param,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    fn large_test_image_data_url() -> String {
        let bytes = b"COPILOT_BRIDGE_ATLAS_TOOL_MEDIA_SENTINEL".repeat(400);
        format!("data:image/png;base64,{}", STANDARD.encode(bytes))
    }

    fn message_roles(result: &Value) -> Vec<&str> {
        result["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message.get("role").and_then(Value::as_str))
            .collect()
    }

    fn test_function_call(call_id: &str) -> Value {
        json!({
            "type": "function_call",
            "call_id": call_id,
            "name": "view_image",
            "arguments": "{}"
        })
    }

    fn test_function_output(call_id: &str, output: Value) -> Value {
        json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": output
        })
    }

    fn convert_test_input(items: Vec<Value>) -> Value {
        responses_to_chat_completions(json!({
            "model": "gpt-chat",
            "input": items
        }))
        .unwrap()
    }

    fn result_messages(result: &Value) -> &[Value] {
        result["messages"].as_array().unwrap()
    }

    #[test]
    fn responses_request_with_stream_injects_include_usage() {
        let input = json!({
            "model": "gpt-chat.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "stream": true
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["stream"], true);
        assert_eq!(result["stream_options"]["include_usage"], true);
    }

    #[test]
    fn responses_request_without_stream_omits_stream_options() {
        let input = json!({
            "model": "gpt-chat.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(result.get("stream_options").is_none());
    }

    #[test]
    fn responses_request_merges_include_usage_into_existing_stream_options() {
        let input = json!({
            "model": "gpt-chat.6",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "stream": true,
            "stream_options": {"continuous_usage_stats": true}
        });

        let result = responses_to_chat_completions(input).unwrap();

        // Not only add include_usage, but also retain the client's original stream_options field.
        assert_eq!(result["stream_options"]["include_usage"], true);
        assert_eq!(result["stream_options"]["continuous_usage_stats"], true);
    }

    #[test]
    fn responses_request_maps_input_file_content_parts() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Summarize this."},
                    {
                        "type": "input_file",
                        "file_id": "file_123",
                        "file_url": "https://example.com/spec.pdf",
                        "filename": "spec.pdf"
                    },
                    {
                        "type": "input_audio",
                        "input_audio": {
                            "data": "UklGRg==",
                            "format": "wav"
                        }
                    }
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_array().unwrap();

        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "file");
        assert_eq!(content[1]["file"]["file_id"], "file_123");
        assert!(content[1]["file"].get("file_url").is_none());
        assert_eq!(content[1]["file"]["filename"], "spec.pdf");
        assert_eq!(content[2]["type"], "input_audio");
        assert_eq!(content[2]["input_audio"]["format"], "wav");
    }

    #[test]
    fn responses_request_does_not_emit_chat_file_for_url_only_input_file() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Summarize this URL file."},
                    {
                        "type": "input_file",
                        "file_url": "https://example.com/spec.pdf"
                    }
                ]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["messages"][0]["content"], "Summarize this URL file.");
    }

    #[test]
    fn responses_request_maps_top_level_input_file_item() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "input_file",
                    "file_id": "file_top",
                    "filename": "top.pdf"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let content = result["messages"][0]["content"].as_array().unwrap();

        assert_eq!(result["messages"][0]["role"], "user");
        assert_eq!(content[0]["type"], "file");
        assert_eq!(content[0]["file"]["file_id"], "file_top");
        assert_eq!(content[0]["file"]["filename"], "top.pdf");
    }

    #[test]
    fn responses_request_preserves_image_urls_and_detail_in_chat() {
        let cases = [
            (
                json!({
                    "type": "input_image",
                    "image_url": "https://example.com/image.png",
                    "detail": "high"
                }),
                json!({"url": "https://example.com/image.png", "detail": "high"}),
            ),
            (
                json!({
                    "type": "input_image",
                    "image_url": "data:image/png;base64,IMAGE_SENTINEL",
                    "detail": "low"
                }),
                json!({"url": "data:image/png;base64,IMAGE_SENTINEL", "detail": "low"}),
            ),
            (
                json!({
                    "type": "input_image",
                    "image_url": {"url": "https://example.com/image.png"},
                    "detail": "auto"
                }),
                json!({"url": "https://example.com/image.png", "detail": "auto"}),
            ),
            (
                json!({
                    "type": "input_image",
                    "image_url": {"url": "https://example.com/image.png", "detail": "low"},
                    "detail": "high"
                }),
                json!({"url": "https://example.com/image.png", "detail": "low"}),
            ),
            (
                json!({
                    "type": "input_image",
                    "image_url": "data:image/png;base64,ORIGINAL_SENTINEL",
                    "detail": "original",
                    "file_id": "file_alternative"
                }),
                json!({"url": "data:image/png;base64,ORIGINAL_SENTINEL", "detail": "original"}),
            ),
        ];

        for (image, expected_url) in cases {
            for item in [image.clone(), json!({"role": "user", "content": [image]})] {
                let result = responses_to_chat_completions(json!({
                    "model": "gpt-6-astra",
                    "input": [item]
                }))
                .unwrap();
                assert_eq!(result["messages"][0]["content"][0]["type"], "image_url");
                assert_eq!(
                    result["messages"][0]["content"][0]["image_url"],
                    expected_url
                );
            }
        }
    }

    #[test]
    fn responses_request_rejects_file_id_only_images_instead_of_dropping_them() {
        let image = json!({"type": "input_image", "file_id": "file_image"});
        for item in [
            image.clone(),
            json!({"role": "user", "content": [
                {"type": "input_text", "text": "Inspect this image."},
                image.clone()
            ]}),
            json!({"type": "message", "role": "user", "content": [image.clone()]}),
            json!({"type": "extension", "role": "user", "content": [image]}),
        ] {
            let error = responses_to_chat_completions(json!({
                "model": "gpt-6-astra",
                "input": [item]
            }))
            .unwrap_err();
            assert!(matches!(&error, ProxyError::InvalidRequest(_)));
            assert!(error.to_string().contains("input_image with only file_id"));
            assert!(error.to_string().contains("image_url or data URL"));
        }
    }

    #[test]
    fn responses_request_keeps_other_unknown_content_handling_unchanged() {
        let result = responses_to_chat_completions(json!({
            "model": "gpt-6-astra",
            "input": [{
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Keep this text."},
                    {"type": "unknown_part", "file_id": "opaque_metadata"},
                    {"type": "input_image"}
                ]
            }]
        }))
        .unwrap();
        assert_eq!(result["messages"][0]["content"], "Keep this text.");
    }

    #[test]
    fn top_level_user_content_part_clears_pending_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"text": "stale reasoning"}]
                },
                {
                    "type": "input_text",
                    "text": "Please run the tool."
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{}"
                }
            ],
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {"type": "object"}
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "Please run the tool.");
        assert_eq!(messages[1]["role"], "assistant");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_maps_messages_tools_and_limits() {
        let input = json!({
            "model": "gpt-5.4",
            "instructions": "You are concise.",
            "input": [
                {
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "Weather?"},
                        {"type": "input_image", "image_url": "data:image/png;base64,abc"},
                        {"type": "input_text", "text": "Use Celsius."}
                    ]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "get_weather",
                    "arguments": "{\"city\":\"Tokyo\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Sunny"
                }
            ],
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"},
                "strict": true
            }],
            "tool_choice": {"type": "function", "name": "get_weather"},
            "max_output_tokens": 100,
            "reasoning": {"effort": "high"},
            "stream": true
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["model"], "gpt-5.4");
        assert_eq!(result["messages"][0]["role"], "system");
        assert_eq!(result["messages"][1]["role"], "user");
        assert_eq!(result["messages"][1]["content"][0]["type"], "text");
        assert_eq!(result["messages"][1]["content"][1]["type"], "image_url");
        assert_eq!(result["messages"][1]["content"][2]["type"], "text");
        assert_eq!(result["messages"][1]["content"][2]["text"], "Use Celsius.");
        assert_eq!(result["messages"][2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(result["messages"][3]["role"], "tool");
        assert_eq!(result["tools"][0]["function"]["name"], "get_weather");
        assert_eq!(result["tools"][0]["function"]["strict"], true);
        assert_eq!(result["tool_choice"]["function"]["name"], "get_weather");
        assert_eq!(result["max_tokens"], 100);
        assert_eq!(result["reasoning_effort"], "high");
    }

    #[test]
    fn responses_request_to_chat_omits_missing_or_null_tool_descriptions() {
        for nested in [false, true] {
            let mut input = json!({
                "model": "gpt-5.4",
                "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "tools": [
                    {"type": "function", "name": "no_desc", "parameters": {"type": "object"}, "strict": true},
                    {"type": "function", "name": "null_desc", "description": null, "parameters": {"type": "object"}, "strict": false},
                    {"type": "function", "name": "with_desc", "description": "Has one", "parameters": {"type": "object"}}
                ]
            });
            if nested {
                for tool in input["tools"].as_array_mut().unwrap() {
                    let mut function = tool.take();
                    function.as_object_mut().unwrap().remove("type");
                    *tool = json!({"type": "function", "function": function});
                }
            }

            let result = responses_to_chat_completions(input).unwrap();
            let tools = result["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 3);
            assert!(tools[0]["function"].get("description").is_none());
            assert!(tools[1]["function"].get("description").is_none());
            assert_eq!(tools[2]["function"]["description"], "Has one");
            assert_eq!(tools[0]["function"]["strict"], true);
            assert_eq!(tools[1]["function"]["strict"], false);
            for tool in tools {
                assert_eq!(tool["function"]["parameters"], json!({"type": "object"}));
            }
        }
    }

    #[test]
    fn responses_request_to_chat_defaults_null_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "codex_app__automation_update",
                "description": "Update an automation.",
                "parameters": null
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_defaults_nested_null_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "codex_app__automation_update",
                    "description": "Update an automation.",
                    "parameters": null
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_defaults_nested_missing_tool_parameters() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "function": {
                    "name": "codex_app__automation_update",
                    "description": "Update an automation."
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(
            result["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn responses_request_to_chat_normalizes_explicit_null_tool_parameter_type() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "search",
                "parameters": {
                    "type": null,
                    "properties": {
                        "query": {"type": "string"}
                    },
                    "required": ["query"]
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();
        let parameters = &result["tools"][0]["function"]["parameters"];

        assert_eq!(parameters["type"], "object");
        assert_eq!(parameters["properties"]["query"]["type"], "string");
        assert_eq!(parameters["required"], json!(["query"]));
    }

    #[test]
    fn typed_union_siblings_and_local_references_survive_the_envelope() {
        let request = json!({"tools":[{"type":"function","name":"lookup","parameters":{
            "type":"object",
            "properties":{"q":{"type":"string"}},
            "required":["q"],
            "anyOf":[{"properties":{"q":{"$ref":"#/properties/q"}}}]
        }}]});
        let context = build_codex_tool_context_from_request(&request);
        let params = &context.chat_tools()[0]["function"]["parameters"];
        let nested = &params["properties"]["arguments"];
        assert_eq!(nested["type"], "string");
        let original: Value = serde_json::from_str(
            nested["description"]
                .as_str()
                .unwrap()
                .split_once("\nOriginal JSON Schema:\n")
                .unwrap()
                .1,
        )
        .unwrap();
        assert_eq!(original, request["tools"][0]["parameters"]);
    }

    #[test]
    fn root_combinator_tools_round_trip_arguments_without_changing_the_schema() {
        for combinator in ["anyOf", "allOf", "oneOf"] {
            let schema = json!({
                "$defs":{"query":{"type":"object","properties":{"q":{"type":"string"}}}},
                combinator:[{"$ref":"#/$defs/query"}]
            });
            let request = json!({"model":"gemini-3.8-flash",
                "tools":[{"type":"namespace","name":"functions","tools":[
                    {"type":"function","name":"lookup","parameters":schema}
                ]}],
                "input":[{"type":"function_call","call_id":"call_1","namespace":"functions","name":"lookup","arguments":"{\"q\":\"hello\"}"}]
            });
            let context = build_codex_tool_context_from_request(&request);
            let converted = responses_to_chat_completions(request).unwrap();
            let params = &converted["tools"][0]["function"]["parameters"];
            assert!(params.get(combinator).is_none());
            let original: Value = serde_json::from_str(
                params["properties"]["arguments"]["description"]
                    .as_str()
                    .unwrap()
                    .split_once("\nOriginal JSON Schema:\n")
                    .unwrap()
                    .1,
            )
            .unwrap();
            assert_eq!(original, schema);
            assert_eq!(
                converted["messages"][0]["tool_calls"][0]["function"]["arguments"],
                r#"{"arguments":"{\"q\":\"hello\"}"}"#
            );
            let restored = response_tool_call_item_from_chat_name(
                "fc_1",
                "completed",
                "call_1",
                "functions__lookup",
                r#"{"arguments":{"q":"hello"}}"#,
                None,
                &context,
            );
            assert_eq!(restored["arguments"], r#"{"q":"hello"}"#);
            assert_eq!(restored["namespace"], "functions");
            assert_eq!(restored["name"], "lookup");
            let stringified = context
                .unwrap_arguments("functions__lookup", r#"{"arguments":"{\"q\":\"hello\"}"}"#);
            assert_eq!(stringified, r#"{"q":"hello"}"#);
        }
    }

    #[test]
    fn responses_request_to_chat_defaults_top_level_one_of_tool_parameters_to_object() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {"id": {"type": "string"}}
                        },
                        {
                            "type": "object",
                            "properties": {"slug": {"type": "string"}}
                        }
                    ]
                }
            }],
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();
        let parameters = &result["tools"][0]["function"]["parameters"];

        assert_eq!(parameters["type"], "object");
        assert_eq!(
            serde_json::from_str::<Value>(
                parameters["properties"]["arguments"]["description"]
                    .as_str()
                    .unwrap()
                    .split_once("\nOriginal JSON Schema:\n")
                    .unwrap()
                    .1
            )
            .unwrap()["oneOf"],
            json!([
                {
                    "type": "object",
                    "properties": {"id": {"type": "string"}}
                },
                {
                    "type": "object",
                    "properties": {"slug": {"type": "string"}}
                }
            ])
        );
    }

    #[test]
    fn responses_request_to_chat_exposes_tool_search_and_loaded_namespace_tools() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": [
                {
                    "type": "tool_search_call",
                    "call_id": "call_tool_search_1",
                    "status": "completed",
                    "execution": "client",
                    "arguments": {"query": "Gmail search emails", "limit": 5}
                },
                {
                    "type": "tool_search_output",
                    "call_id": "call_tool_search_1",
                    "status": "completed",
                    "execution": "client",
                    "tools": [{
                        "type": "namespace",
                        "name": "mcp__codex_apps__gmail",
                        "description": "Find and reference emails from your inbox.",
                        "tools": [{
                            "type": "function",
                            "name": "_search_emails",
                            "description": "Search Gmail for emails matching a query.",
                            "strict": false,
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "query": {"type": "string"},
                                    "max_results": {"type": "integer"}
                                },
                                "required": ["query"]
                            }
                        }]
                    }]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Search unread inbox mail."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let tools = result["tools"].as_array().unwrap();
        let tool_names = tools
            .iter()
            .filter_map(|tool| tool.pointer("/function/name").and_then(|v| v.as_str()))
            .collect::<Vec<_>>();

        assert!(tool_names.contains(&"tool_search"));
        assert!(tool_names.contains(&"mcp__codex_apps__gmail___search_emails"));
        assert_eq!(
            result["messages"][0]["tool_calls"][0]["function"]["name"],
            "tool_search"
        );
        assert_eq!(result["messages"][1]["role"], "tool");
        assert_eq!(result["messages"][1]["tool_call_id"], "call_tool_search_1");
        assert!(result["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("mcp__codex_apps__gmail"));
    }

    #[test]
    fn responses_request_to_chat_maps_custom_tool_and_choice() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "Apply a patch to files."
            }],
            "tool_choice": {"type": "custom", "name": "apply_patch"},
            "input": [{
                "type": "custom_tool_call",
                "id": "ctc_1",
                "call_id": "call_patch",
                "name": "apply_patch",
                "input": "*** Begin Patch\n*** End Patch"
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert_eq!(result["tools"][0]["function"]["name"], "apply_patch");
        assert_eq!(
            result["tools"][0]["function"]["parameters"]["required"][0],
            "input"
        );
        assert_eq!(result["tool_choice"]["function"]["name"], "apply_patch");
        assert_eq!(
            result["messages"][0]["tool_calls"][0]["function"]["arguments"],
            r#"{"input":"*** Begin Patch\n*** End Patch"}"#
        );
    }

    #[test]
    fn responses_request_to_chat_preserves_custom_tool_metadata_in_description() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "Use the `apply_patch` tool to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON.",
                "format": {
                    "type": "grammar",
                    "syntax": "lark",
                    "definition": "start: begin_patch hunk+ end_patch"
                }
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let description = result["tools"][0]["function"]["description"]
            .as_str()
            .unwrap();

        assert!(description.starts_with("Original tool definition:"));
        assert!(!description.contains("Original Codex tool definition"));
        assert!(description.contains("\"type\":\"custom\""));
        assert!(description.contains("\"format\":"));
        assert!(description.contains("\"syntax\":\"lark\""));
    }

    #[test]
    fn legacy_message_id_repair_is_idempotent_and_scoped_to_inline_messages() {
        let mut request = json!({"input":[
            {"role":"assistant", "id":"resp_old_msg", "content":"old"},
            {"type":"message", "role":"assistant", "id":"msg_native", "content":"native"},
            {"type":"message", "role":"assistant", "id":"resp_other", "content":"unrelated"},
            {"type":"reasoning", "id":"resp_reason_msg", "encrypted_content":"opaque"},
            {"type":"item_reference", "id":"resp_unresolved_msg"}
        ]});
        let before = request.clone();
        normalize_legacy_chat_message_ids(&mut request);
        assert_eq!(request["input"][0]["id"], "msg_resp_old");
        for index in 1..5 {
            assert_eq!(request["input"][index], before["input"][index]);
        }
        let once = request.clone();
        normalize_legacy_chat_message_ids(&mut request);
        assert_eq!(request, once);
        for mut scalar in [json!({"input":"hello"}), json!({}), Value::Null] {
            let before = scalar.clone();
            normalize_legacy_chat_message_ids(&mut scalar);
            assert_eq!(scalar, before);
        }
    }

    #[test]
    fn review_chat_messages_have_replayable_responses_ids() {
        for id in ["chatcmpl_test", "resp_existing"] {
            let response = chat_completion_to_response_with_context(
                json!({
                    "id": id,
                    "choices": [{
                        "message": {"role": "assistant", "content": "Preserve this answer."},
                        "finish_reason": "stop"
                    }]
                }),
                &CodexToolContext::default(),
            )
            .unwrap();
            assert!(response["id"].as_str().unwrap().starts_with("resp_"));
            assert!(response["output"][0]["id"]
                .as_str()
                .unwrap()
                .starts_with("msg_"));
            assert_eq!(
                response["output"][0]["content"][0]["text"],
                "Preserve this answer."
            );
        }
    }

    #[test]
    fn chat_response_to_responses_extracts_reasoning_details() {
        let input = json!({
            "id": "chatcmpl_reasoning",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_details": [
                        {"type": "reasoning_text", "text": "Need to inspect the code."}
                    ],
                    "content": "Done"
                },
                "finish_reason": "stop"
            }]
        });

        let result =
            chat_completion_to_response_with_context(input, &CodexToolContext::default()).unwrap();

        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(
            result["output"][0]["summary"][0]["text"],
            "Need to inspect the code."
        );
        assert_eq!(result["output"][1]["content"][0]["text"], "Done");
    }

    #[test]
    fn responses_request_to_chat_normalizes_codex_internal_roles() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "developer",
                    "content": [
                        {"type": "input_text", "text": "Follow project instructions."}
                    ]
                },
                {
                    "type": "message",
                    "role": "latest_reminder",
                    "content": "Keep the reply brief."
                },
                {
                    "type": "message",
                    "role": "unknown_codex_role",
                    "content": "Fallback content."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "Follow project instructions.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "Keep the reply brief.");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"], "Fallback content.");
    }

    #[test]
    fn responses_request_to_chat_preserves_instruction_chronology() {
        let input = json!({
            "model": "gpt-5.4",
            "instructions": "You are Codex.",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Permissions block"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "AGENTS.md"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hello"}]},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Collaboration Mode: Default"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hello"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hello"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(
            messages
                .iter()
                .map(|message| (
                    message["role"].as_str().unwrap(),
                    message["content"].as_str().unwrap()
                ))
                .collect::<Vec<_>>(),
            [
                ("system", "You are Codex."),
                ("system", "Permissions block"),
                ("user", "AGENTS.md"),
                ("user", "Hello"),
                ("user", "Collaboration Mode: Default"),
                ("user", "Hello"),
                ("user", "Hello"),
            ]
        );
    }

    #[test]
    fn additional_tools_carrier_is_lifted_not_converted_to_a_message() {
        // Shape from #7451: Codex 0.154+ ships extra tools in an
        // `additional_tools` input carrier (role `developer`, no `content`).
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "additional_tools",
                    "id": "at_a8d5b9f5",
                    "role": "developer",
                    "tools": [
                        {
                            "type": "namespace",
                            "name": "functions",
                            "description": "",
                            "tools": [
                                {
                                    "type": "function",
                                    "name": "exec_command",
                                    "description": "Run a shell command.",
                                    "strict": false,
                                    "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}
                                }
                            ]
                        },
                        {
                            "type": "function",
                            "name": "wait",
                            "description": "Waits on a yielded exec cell.",
                            "strict": false,
                            "parameters": {"type": "object", "properties": {"cell_id": {"type": "string"}}, "required": ["cell_id"]}
                        }
                    ]
                },
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "You are Codex, a coding agent."}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hello"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        // The carrier is not a message: every emitted message must carry
        // real content, and the developer instruction must remain the only
        // system head.
        for (idx, message) in messages.iter().enumerate() {
            assert!(
                !matches!(message.get("content"), None | Some(Value::Null)),
                "messages[{idx}] lost its content: {message}"
            );
        }
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "You are Codex, a coding agent.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "Hello");

        // The carried tools survive as flattened chat tools.
        let tool_names: Vec<&str> = result["tools"]
            .as_array()
            .expect("carried tools must be lifted into top-level tools")
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert!(
            tool_names.contains(&"functions__exec_command"),
            "{tool_names:?}"
        );
        assert!(tool_names.contains(&"wait"), "{tool_names:?}");
    }

    #[test]
    fn additional_tools_carrier_tools_dedup_against_top_level_tools() {
        let input = json!({
            "model": "gpt-5.4",
            "tools": [
                {"type": "function", "name": "wait", "description": "Top-level wait.", "parameters": {"type": "object", "properties": {}}}
            ],
            "input": [
                {
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": [
                        {"type": "function", "name": "wait", "description": "Carried wait.", "parameters": {"type": "object", "properties": {}}}
                    ]
                },
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();

        let tools = result["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1, "duplicate carried tool must be dropped");
        assert_eq!(tools[0]["function"]["name"], "wait");
        assert_eq!(tools[0]["function"]["description"], "Top-level wait.");
    }

    #[test]
    fn plain_developer_messages_convert_without_additional_tools_carrier() {
        // No carrier present: developer messages keep mapping to system and
        // no tools array is fabricated.
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Instructions."}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "Instructions.");
        assert_eq!(messages[1]["role"], "user");
        assert!(result.get("tools").is_none());
    }

    #[test]
    fn responses_request_to_chat_passes_reasoning_content_back_to_assistant_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "Need to inspect the repo."}
                    ]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {"type": "output_text", "text": "I will check the files."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "I will check the files.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "Need to inspect the repo."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_attaches_trailing_reasoning_to_previous_assistant() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "I checked the files."
                },
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "The answer came from README."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "I checked the files.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "The answer came from README."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_keeps_embedded_assistant_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "reasoning_content": "I need to preserve thinking history.",
                    "content": "Done."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "Done.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "I need to preserve thinking history."
        );
    }

    #[test]
    fn responses_request_to_chat_preserves_trailing_reasoning_after_embedded_reasoning() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "reasoning_content": "Embedded thought.",
                    "content": "Done."
                },
                {
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "Trailing thought."}
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "Done.");
        assert_eq!(
            messages[0]["reasoning_content"],
            "Embedded thought.\n\nTrailing thought."
        );
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_attaches_reasoning_to_tool_call_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "reasoning",
                    "summary": "Need to read a file."
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_recovers_reasoning_from_function_call_item() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}",
                    "reasoning_content": "Need to read a file."
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_omits_reasoning_for_bare_tool_call() {
        // When no reasoning is available, keep tool calls without fabricating reasoning_content.
        let input = json!({
            "model": "gpt-chat-thinking",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert!(messages[0].get("reasoning_content").is_none());
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_attaches_trailing_reasoning_to_tool_call_message() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "reasoning",
                    "summary": "Need to read a file."
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "Need to read a file.");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[test]
    fn responses_request_to_chat_attaches_reasoning_forward_to_following_assistant() {
        // Regression: Reasoning must be attached forward to the subsequent assistant message and cannot be appended backwards.
        // Previous assistant. In the previous multiple rounds of sequence [r1, m1, r2, m2], r2 will be spelled into m1
        // The tail, m2 loses reasoning_content, thus losing the thinking history in multiple rounds of dialogue.
        let input = json!({
            "model": "gpt-chat-thinking",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "first thought"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "First answer."
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "second thought"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "Second answer."
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "First answer.");
        assert_eq!(messages[0]["reasoning_content"], "first thought");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"], "Second answer.");
        assert_eq!(messages[1]["reasoning_content"], "second thought");
        assert_eq!(messages[2]["role"], "user");
        assert!(messages[2].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_keeps_reasoning_on_final_answer_after_tool_call() {
        // Regression: [reasoning, function_call, output, reasoning, message]
        // The last plain text assistant must retain its own reasoning_content, and the reasoning
        // It must not be retroactively spelled into the previous tool-call message (otherwise, thoughts on the tool-call message in the upstream history
        // tainted, the final reply message has no reasoning_content).
        let input = json!({
            "model": "gpt-chat-thinking",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "need to read a file"}]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "now I can answer"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "The file says hello."
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "need to read a file");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "The file says hello.");
        assert_eq!(messages[2]["reasoning_content"], "now I can answer");
        assert_eq!(messages[3]["role"], "user");
        assert!(messages[3].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_keeps_multiple_tool_calls_adjacent_to_outputs() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                },
                {
                    "type": "function_call",
                    "call_id": "call_2",
                    "name": "list_files",
                    "arguments": "{\"path\":\"src\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "Readme content"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_2",
                    "output": ["main.rs", "lib.rs"]
                },
                {
                    "role": "user",
                    "content": "Continue"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["tool_calls"][1]["id"], "call_2");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_2");
        assert_eq!(messages[2]["content"], "[\"main.rs\",\"lib.rs\"]");
        assert_eq!(messages[3]["role"], "user");
    }

    #[test]
    fn responses_request_to_chat_canonicalizes_json_string_tool_payloads() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "lookup",
                    "arguments": "{ \"b\": 2, \"a\": 1 }"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "{ \"z\": true, \"a\": [2, 1] }"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["arguments"],
            r#"{"a":1,"b":2}"#
        );
        assert_eq!(messages[1]["content"], r#"{"a":[2,1],"z":true}"#);
    }

    #[test]
    fn responses_request_to_chat_preserves_plain_text_tool_output() {
        let input = json!({
            "model": "gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "not json"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "plain text result"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["tool_calls"][0]["function"]["arguments"], "{}");
        assert_eq!(messages[1]["content"], "plain text result");
    }

    #[test]
    fn responses_request_to_chat_sanitizes_truncated_and_non_object_tool_arguments() {
        let truncated = format!("{{\"cmd\":\"echo {}\"", "\\}".repeat(2048));
        let input = json!({
            "model": "gemini-4-neon",
            "tools": [
                {
                    "type": "function",
                    "name": "exec_command",
                    "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}
                },
                {
                    "type": "function",
                    "name": "union_tool",
                    "parameters": {
                        "anyOf": [
                            {"type": "object", "properties": {"id": {"type": "string"}}}
                        ]
                    }
                }
            ],
            "input": [
                {
                    "type": "function_call",
                    "call_id": "call_truncated",
                    "name": "exec_command",
                    "arguments": truncated
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_truncated",
                    "output": "failed to parse function arguments: EOF while parsing a string"
                },
                {
                    "type": "function_call",
                    "call_id": "call_array",
                    "name": "exec_command",
                    "arguments": "[1, 2, 3]"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_array",
                    "output": "invalid args"
                },
                {
                    "type": "function_call",
                    "call_id": "call_wrapped_bad",
                    "name": "union_tool",
                    "arguments": "{\"id\":\"unterminated"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_wrapped_bad",
                    "output": "failed to parse function arguments"
                },
                {
                    "type": "function_call",
                    "call_id": "call_valid",
                    "name": "exec_command",
                    "arguments": "{ \"b\": 2, \"a\": 1 }"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_valid",
                    "output": "ok"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(messages[0]["tool_calls"][0]["function"]["arguments"], "{}");
        assert_eq!(
            messages[1]["content"],
            "failed to parse function arguments: EOF while parsing a string"
        );
        assert_eq!(messages[2]["tool_calls"][0]["function"]["arguments"], "{}");
        assert_eq!(
            messages[4]["tool_calls"][0]["function"]["arguments"],
            r#"{"arguments":"{}"}"#
        );
        assert_eq!(
            messages[6]["tool_calls"][0]["function"]["arguments"],
            r#"{"a":1,"b":2}"#
        );
    }

    #[test]
    fn responses_request_to_chat_moves_tool_image_to_synthetic_user_message() {
        let data_url = large_test_image_data_url();
        let result = convert_test_input(vec![
            test_function_call("call_image"),
            test_function_output(
                "call_image",
                json!([
                    {"type": "input_text", "text": "screenshot follows"},
                    {"type": "input_image", "image_url": data_url.clone()}
                ]),
            ),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
        assert!(messages[1]["content"].is_string());
        let tool_content: Value =
            serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(tool_content[0]["text"], "screenshot follows");
        assert_eq!(tool_content[1]["type"], "text");
        assert_eq!(tool_content[1]["text"], TOOL_RESULT_MEDIA_MOVED_MARKER);
        assert!(!messages[1]["content"].as_str().unwrap().contains(&data_url));

        assert_eq!(
            messages[2]["content"][0]["text"],
            "[copilot-bridge-atlas: media output of tool call call_image]"
        );
        assert_eq!(messages[2]["content"][1]["type"], "image_url");
        assert_eq!(messages[2]["content"][1]["image_url"]["url"], data_url);
    }

    #[test]
    fn responses_request_to_chat_groups_parallel_media_after_all_tool_outputs() {
        let first_url = large_test_image_data_url();
        let second_payload = "MCP_TOOL_MEDIA_SENTINEL";
        let result = convert_test_input(vec![
            test_function_call("call_1"),
            test_function_call("call_2"),
            test_function_output(
                "call_1",
                json!({"type": "input_image", "image_url": first_url.clone()}),
            ),
            json!({
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "keep outputs adjacent"}]
            }),
            test_function_output(
                "call_2",
                json!({
                    "type": "image",
                    "mimeType": "image/webp",
                    "data": second_payload
                }),
            ),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "tool", "tool", "user"]
        );
        assert_eq!(messages[0]["reasoning_content"], "keep outputs adjacent");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
        assert_eq!(messages[2]["tool_call_id"], "call_2");
        assert!(messages[1]["content"].is_string());
        assert!(messages[2]["content"].is_string());
        assert!(!messages[1]["content"]
            .as_str()
            .unwrap()
            .contains(&first_url));
        assert!(!messages[2]["content"]
            .as_str()
            .unwrap()
            .contains(second_payload));
        assert_eq!(messages[3]["content"].as_array().unwrap().len(), 4);
        assert_eq!(
            messages[3]["content"][3]["image_url"]["url"],
            format!("data:image/webp;base64,{second_payload}")
        );
    }

    #[test]
    fn responses_request_to_chat_flushes_media_before_next_tool_call_batch() {
        let result = convert_test_input(vec![
            test_function_call("call_1"),
            test_function_output(
                "call_1",
                json!({
                    "type": "input_image",
                    "image_url": large_test_image_data_url()
                }),
            ),
            test_function_call("call_2"),
            test_function_output("call_2", json!("second result")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "tool", "user", "assistant", "tool"]
        );
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[3]["tool_calls"][0]["id"], "call_2");
        assert_eq!(messages[4]["tool_call_id"], "call_2");
    }

    #[test]
    fn responses_request_to_chat_flushes_media_before_real_user_messages() {
        let boundaries = [
            json!({"type": "input_text", "text": "continue"}),
            json!({"type": "future_message", "role": "user", "content": "continue"}),
        ];

        for boundary in boundaries {
            let result = convert_test_input(vec![
                test_function_call("call_1"),
                test_function_output(
                    "call_1",
                    json!({
                        "type": "input_image",
                        "image_url": large_test_image_data_url()
                    }),
                ),
                boundary,
            ]);
            let messages = result_messages(&result);

            assert_eq!(
                message_roles(&result),
                vec!["assistant", "tool", "user", "user"]
            );
            assert!(messages[2]["content"].is_array());
            assert_eq!(messages[3]["role"], "user");
        }
    }

    #[test]
    fn responses_request_to_chat_handles_raw_data_url_thresholds() {
        let large = large_test_image_data_url();
        let large_result = convert_test_input(vec![
            test_function_call("call_large"),
            test_function_output("call_large", Value::String(large.clone())),
        ]);
        let large_messages = result_messages(&large_result);

        assert_eq!(
            message_roles(&large_result),
            vec!["assistant", "tool", "user"]
        );
        assert_eq!(large_messages[1]["content"], TOOL_RESULT_MEDIA_MOVED_MARKER);
        assert_eq!(large_messages[2]["content"][1]["image_url"]["url"], large);

        let small = "data:image/png;base64,YWJj";
        let small_result = convert_test_input(vec![
            test_function_call("call_small"),
            test_function_output("call_small", json!(small)),
        ]);
        assert_eq!(message_roles(&small_result), vec!["assistant", "tool"]);
        assert_eq!(small_result["messages"][1]["content"], small);
    }

    #[test]
    fn responses_request_to_chat_maps_supported_structured_image_shapes() {
        let cases = vec![
            (
                json!({
                    "type": "input_image",
                    "image_url": {"url": "https://example.com/input.png"},
                    "detail": "high"
                }),
                "https://example.com/input.png",
                Some("high"),
            ),
            (
                json!({
                    "type": "image_url",
                    "image_url": "https://example.com/chat-string.png"
                }),
                "https://example.com/chat-string.png",
                None,
            ),
            (
                json!({
                    "type": "image_url",
                    "image_url": {
                        "url": "https://example.com/chat-object.png",
                        "detail": "low"
                    }
                }),
                "https://example.com/chat-object.png",
                Some("low"),
            ),
            (
                json!({"image_url": "data:image/gif;base64,LOOSE_SENTINEL"}),
                "data:image/gif;base64,LOOSE_SENTINEL",
                None,
            ),
            (
                json!({
                    "type": "image",
                    "source": {
                        "media_type": "image/jpeg",
                        "data": "SOURCE_SENTINEL"
                    }
                }),
                "data:image/jpeg;base64,SOURCE_SENTINEL",
                None,
            ),
            (
                json!({
                    "type": "image",
                    "mimeType": "image/webp",
                    "data": "MCP_SENTINEL"
                }),
                "data:image/webp;base64,MCP_SENTINEL",
                None,
            ),
        ];

        for (index, (output, expected_url, expected_detail)) in cases.into_iter().enumerate() {
            let call_id = format!("call_shape_{index}");
            let result = convert_test_input(vec![
                test_function_call(&call_id),
                test_function_output(&call_id, output),
            ]);
            let image = &result["messages"][2]["content"][1];

            assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
            assert_eq!(image["type"], "image_url");
            assert_eq!(image["image_url"]["url"], expected_url);
            match expected_detail {
                Some(detail) => assert_eq!(image["image_url"]["detail"], detail),
                None => assert!(image["image_url"].get("detail").is_none()),
            }
        }
    }

    #[test]
    fn responses_request_to_chat_extracts_media_from_json_string_and_content_wrapper() {
        let output = json!({
            "content": [
                {"type": "input_text", "text": "MCP response"},
                {
                    "type": "image",
                    "mimeType": "image/png",
                    "data": "STRING_MCP_SENTINEL"
                }
            ]
        })
        .to_string();
        let result = convert_test_input(vec![
            test_function_call("call_string"),
            test_function_output("call_string", Value::String(output)),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
        let tool_content: Value =
            serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(tool_content["content"][0]["text"], "MCP response");
        assert_eq!(
            tool_content["content"][1]["text"],
            TOOL_RESULT_MEDIA_MOVED_MARKER
        );
        assert!(!messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("STRING_MCP_SENTINEL"));
        assert_eq!(
            messages[2]["content"][1]["image_url"]["url"],
            "data:image/png;base64,STRING_MCP_SENTINEL"
        );
    }

    #[test]
    fn responses_request_to_chat_extracts_tool_files_and_audio() {
        let result = convert_test_input(vec![
            test_function_call("call_media"),
            test_function_output(
                "call_media",
                json!({
                    "content": [
                        {
                            "type": "input_file",
                            "file_id": "file_123",
                            "filename": "report.pdf"
                        },
                        {
                            "type": "input_audio",
                            "input_audio": {"data": "AUDIO_SENTINEL", "format": "wav"}
                        }
                    ]
                }),
            ),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
        assert_eq!(messages[2]["content"][1]["type"], "file");
        assert_eq!(messages[2]["content"][1]["file"]["file_id"], "file_123");
        assert_eq!(messages[2]["content"][2]["type"], "input_audio");
        assert_eq!(
            messages[2]["content"][2]["input_audio"]["data"],
            "AUDIO_SENTINEL"
        );
    }

    #[test]
    fn responses_request_to_chat_extracts_custom_and_tool_search_output_media() {
        let cases = [
            (
                json!({
                    "type": "custom_tool_call",
                    "call_id": "call_custom",
                    "name": "render",
                    "input": "draw"
                }),
                json!({
                    "type": "custom_tool_call_output",
                    "call_id": "call_custom",
                    "status": "completed",
                    "output": {
                        "content": [{
                            "type": "input_image",
                            "image_url": "data:image/png;base64,CUSTOM_SENTINEL"
                        }]
                    }
                }),
            ),
            (
                json!({
                    "type": "tool_search_call",
                    "call_id": "call_search",
                    "arguments": {"query": "image tool"}
                }),
                json!({
                    "type": "tool_search_output",
                    "call_id": "call_search",
                    "status": "completed",
                    "output": {
                        "content": [{
                            "type": "image",
                            "mimeType": "image/png",
                            "data": "SEARCH_SENTINEL"
                        }]
                    }
                }),
            ),
        ];

        for (call, output) in cases {
            let expected_type = output["type"].as_str().unwrap().to_string();
            let result = convert_test_input(vec![call, output]);
            let messages = result_messages(&result);
            let tool_content: Value =
                serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();

            assert_eq!(message_roles(&result), vec!["assistant", "tool", "user"]);
            assert_eq!(tool_content["type"], expected_type);
            assert_eq!(tool_content["status"], "completed");
            assert_eq!(
                tool_content["output"]["content"][0]["text"],
                TOOL_RESULT_MEDIA_MOVED_MARKER
            );
        }
    }

    #[test]
    fn responses_request_to_chat_clamps_stringified_custom_output_residual_base64() {
        let encoded_output = json!({
            "content": [
                {
                    "type": "input_image",
                    "image_url": "data:image/png;base64,CUSTOM_STRING_IMAGE_SENTINEL"
                },
                {
                    "type": "video",
                    "data": "A".repeat(20_000)
                }
            ]
        })
        .to_string();
        let result = convert_test_input(vec![
            json!({
                "type": "custom_tool_call",
                "call_id": "call_custom_string",
                "name": "render",
                "input": "draw"
            }),
            json!({
                "type": "custom_tool_call_output",
                "call_id": "call_custom_string",
                "status": "completed",
                "output": encoded_output
            }),
        ]);
        let messages = result_messages(&result);
        let tool_item: Value =
            serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        let rewritten = tool_item["output"].as_str().unwrap();

        assert!(rewritten.contains("[copilot-bridge-atlas: omitted 20000 bytes]"));
        assert!(!rewritten.contains(&"A".repeat(64)));
        assert!(!rewritten.contains("CUSTOM_STRING_IMAGE_SENTINEL"));
        assert_eq!(messages[2]["content"][1]["type"], "image_url");
    }

    #[test]
    fn responses_request_to_chat_rejects_false_positive_media_shapes() {
        let outputs = [
            json!({"type": "image", "name": "business metadata"}),
            json!({
                "type": "image",
                "mimeType": "text/plain",
                "data": "NOT_AN_IMAGE"
            }),
            json!({
                "image_url": {
                    "url": "https://example.com/search-thumbnail.png"
                }
            }),
        ];

        for (index, output) in outputs.into_iter().enumerate() {
            let call_id = format!("call_false_positive_{index}");
            let expected = canonical_json_string(&output);
            let result = convert_test_input(vec![
                test_function_call(&call_id),
                test_function_output(&call_id, output),
            ]);

            assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
            assert_eq!(result["messages"][1]["content"], expected);
        }
    }

    #[test]
    fn responses_request_to_chat_keeps_no_media_tool_output_bytes_stable() {
        let cases = [
            (Some(json!("plain text")), "plain text".to_string()),
            (
                Some(json!("{ \"z\": true, \"a\": [2, 1] }")),
                r#"{"a":[2,1],"z":true}"#.to_string(),
            ),
            (
                Some(json!(["main.rs", "lib.rs"])),
                r#"["main.rs","lib.rs"]"#.to_string(),
            ),
            (
                Some(json!({"z": true, "a": [2, 1]})),
                r#"{"a":[2,1],"z":true}"#.to_string(),
            ),
            (Some(json!([])), "[]".to_string()),
            (None, String::new()),
        ];

        for (index, (output, expected)) in cases.into_iter().enumerate() {
            let call_id = format!("call_stable_{index}");
            let mut item = json!({
                "type": "function_call_output",
                "call_id": call_id
            });
            if let Some(output) = output {
                item["output"] = output;
            }
            let result = convert_test_input(vec![test_function_call(&call_id), item]);

            assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
            assert_eq!(result["messages"][1]["content"], expected);
        }

        for item in [
            json!({
                "type": "custom_tool_call_output",
                "call_id": "call_custom",
                "status": "completed",
                "output": {"text": "unchanged"}
            }),
            json!({
                "type": "tool_search_output",
                "call_id": "call_search",
                "status": "completed",
                "output": []
            }),
        ] {
            let expected = canonical_json_string(&item);
            let result = convert_test_input(vec![item]);
            assert_eq!(result["messages"][0]["content"], expected);
        }
    }

    #[test]
    fn responses_request_to_chat_preserves_legacy_unknown_item_batch_boundary_without_media() {
        let result = convert_test_input(vec![
            test_function_call("call_1"),
            json!({"type": "future_metadata", "value": 1}),
            json!({
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "second batch reasoning"}]
            }),
            test_function_call("call_2"),
            test_function_output("call_1", json!("first result")),
            test_function_output("call_2", json!("second result")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "assistant", "tool", "tool"]
        );
        assert_eq!(messages[0]["tool_calls"].as_array().unwrap().len(), 1);
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert!(messages[0].get("reasoning_content").is_none());
        assert_eq!(messages[1]["tool_calls"].as_array().unwrap().len(), 1);
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_2");
        assert_eq!(messages[1]["reasoning_content"], "second batch reasoning");
    }

    #[test]
    fn responses_request_to_chat_coalesces_adjacent_commentary_with_tool_calls() {
        let mut call = test_function_call("call_1");
        call["reasoning_content"] = json!("need to update the file");

        let result = convert_test_input(vec![
            json!({
                "type": "reasoning",
                "summary": [
                    {"type": "summary_text", "text": "need to update the file"}
                ]
            }),
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Part 1 written. Appending sections 4-5."}
                ]
            }),
            call,
            test_function_output("call_1", json!("Success")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
        assert_eq!(
            messages[0]["content"],
            "Part 1 written. Appending sections 4-5."
        );
        let calls = messages[0]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "need to update the file");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
    }

    #[test]
    fn responses_request_to_chat_deduplicates_repeated_call_reasoning_segments() {
        let mut call_1 = test_function_call("call_1");
        call_1["reasoning_content"] = json!("need to update the file");
        let mut call_2 = test_function_call("call_2");
        call_2["reasoning_content"] = json!("second section planning");

        let result = convert_test_input(vec![
            json!({
                "type": "reasoning",
                "summary": [
                    {"type": "summary_text", "text": "need to update the file"}
                ]
            }),
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Part 1 written. Appending sections 4-5."}
                ]
            }),
            call_1,
            call_2,
            test_function_output("call_1", json!("Success 1")),
            test_function_output("call_2", json!("Success 2")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool", "tool"]);
        assert_eq!(
            messages[0]["reasoning_content"],
            "need to update the file\n\nsecond section planning"
        );
    }

    #[test]
    fn responses_request_to_chat_keeps_user_boundary_before_tool_call_turn() {
        let result = convert_test_input(vec![
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Done for now."}
                ]
            }),
            json!({
                "type": "message",
                "role": "user",
                "content": "Continue with the next file."
            }),
            test_function_call("call_next"),
            test_function_output("call_next", json!("Next result")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "user", "assistant", "tool"]
        );
        assert!(messages[0].get("tool_calls").is_none());
        assert_eq!(messages[0]["content"], "Done for now.");
        assert_eq!(messages[2]["content"], Value::Null);
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_next");
    }

    #[test]
    fn responses_request_to_chat_coalesces_when_reasoning_sits_between_commentary_and_call() {
        let mut call = test_function_call("call_1");
        call["reasoning_content"] = json!("need to update the file");

        let result = convert_test_input(vec![
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Part 1 written. Appending sections 4-5."}
                ]
            }),
            json!({
                "type": "reasoning",
                "summary": [
                    {"type": "summary_text", "text": "need to update the file"}
                ]
            }),
            call,
            test_function_output("call_1", json!("Success")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
        assert_eq!(
            messages[0]["content"],
            "Part 1 written. Appending sections 4-5."
        );
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[0]["reasoning_content"], "need to update the file");
    }

    #[test]
    fn responses_request_to_chat_omits_reasoning_for_coalesced_call_without_reasoning() {
        let result = convert_test_input(vec![
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Running the build now."}
                ]
            }),
            test_function_call("call_build"),
            test_function_output("call_build", json!("Build succeeded")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
        assert_eq!(messages[0]["content"], "Running the build now.");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_build");
        assert!(messages[0].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_to_chat_coalesces_custom_tool_call_with_commentary() {
        let input = json!({
            "model": "gpt-chat",
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "Apply a patch to files."
            }],
            "input": [
                json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {"type": "output_text", "text": "Applying the next patch."}
                    ]
                }),
                json!({
                    "type": "custom_tool_call",
                    "id": "ctc_1",
                    "call_id": "call_patch",
                    "name": "apply_patch",
                    "input": "*** Begin Patch\n*** End Patch"
                }),
                json!({
                    "type": "custom_tool_call_output",
                    "call_id": "call_patch",
                    "output": {"text": "Success"}
                })
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(message_roles(&result), vec!["assistant", "tool"]);
        assert_eq!(messages[0]["content"], "Applying the next patch.");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_patch");
        assert_eq!(messages[1]["tool_call_id"], "call_patch");
    }

    #[test]
    fn responses_request_to_chat_keeps_media_before_coalesced_commentary_tool_call() {
        let data_url = large_test_image_data_url();
        let result = convert_test_input(vec![
            test_function_call("call_media"),
            test_function_output(
                "call_media",
                json!({
                    "content": [{
                        "type": "input_image",
                        "image_url": data_url
                    }]
                }),
            ),
            json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "Viewing the image now."}
                ]
            }),
            test_function_call("call_next"),
            test_function_output("call_next", json!("Next result")),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "tool", "user", "assistant", "tool"]
        );
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_media");
        let media_content = messages[2]["content"].as_array().unwrap();
        assert!(media_content.iter().any(|part| part
            .get("image_url")
            .and_then(|value| value.get("url"))
            .and_then(Value::as_str)
            .is_some_and(|url| url == data_url)));
        assert_eq!(messages[3]["content"], "Viewing the image now.");
        assert_eq!(messages[3]["tool_calls"][0]["id"], "call_next");
        assert_eq!(messages[4]["tool_call_id"], "call_next");
    }

    #[test]
    fn responses_request_to_chat_multi_round_history_has_no_text_only_assistant_turns() {
        let mut items = vec![json!({
            "type": "message",
            "role": "user",
            "content": "Fix the failing build."
        })];
        for index in 1..=3 {
            let call_id = format!("call_round_{index}");
            items.push(json!({
                "type": "reasoning",
                "summary": [
                    {"type": "summary_text", "text": format!("round {index} reasoning")}
                ]
            }));
            items.push(json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": format!("Step {index}: checking the logs.")}
                ]
            }));
            let mut call = test_function_call(&call_id);
            call["reasoning_content"] = json!(format!("round {index} reasoning"));
            items.push(call);
            items.push(test_function_output(
                &call_id,
                json!(format!("round {index} result")),
            ));
        }
        items.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "output_text", "text": "Build fixed."}
            ]
        }));

        let result = convert_test_input(items);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec![
                "user",
                "assistant",
                "tool",
                "assistant",
                "tool",
                "assistant",
                "tool",
                "assistant"
            ]
        );
        for (index, message) in messages.iter().enumerate() {
            if message["role"] == "assistant" && index + 1 < messages.len() {
                assert!(
                    message["tool_calls"]
                        .as_array()
                        .is_some_and(|calls| !calls.is_empty()),
                    "assistant at index {index} must carry tool calls"
                );
            }
        }
        assert_eq!(messages[1]["content"], "Step 1: checking the logs.");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_round_1");
        assert_eq!(messages[1]["reasoning_content"], "round 1 reasoning");
        assert_eq!(messages[7]["content"], "Build fixed.");
        assert!(messages[7].get("tool_calls").is_none());
    }

    #[test]
    fn responses_request_to_chat_clamps_only_residual_base64ish_strings() {
        let data_url = large_test_image_data_url();
        let long_text = format!("{}end", "ordinary OCR text with spaces. ".repeat(3_500));
        let residual_base64 = "A".repeat(20_000);
        let encoded_output = json!([
            {"type": "input_image", "image_url": data_url.clone()},
            {"type": "text", "text": long_text.clone()},
            {"type": "video", "data": residual_base64}
        ])
        .to_string();
        let result = convert_test_input(vec![
            test_function_call("call_clamp"),
            test_function_output("call_clamp", json!(encoded_output)),
        ]);
        let tool_content_text = result["messages"][1]["content"].as_str().unwrap();
        let tool_content: Value = serde_json::from_str(tool_content_text).unwrap();

        assert_eq!(tool_content[1]["text"], long_text);
        assert!(tool_content[2]["data"]
            .as_str()
            .unwrap()
            .starts_with("[copilot-bridge-atlas: omitted 20000 bytes]"));
        assert!(!tool_content_text.contains(&data_url));
        assert!(!tool_content_text.contains("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"));
    }

    #[test]
    fn responses_request_to_chat_media_conversion_is_deterministic() {
        let input = json!({
            "model": "gpt-chat",
            "input": [
                test_function_call("call_repeat"),
                test_function_output(
                    "call_repeat",
                    json!({
                        "content": [{
                            "type": "input_image",
                            "image_url": large_test_image_data_url()
                        }]
                    })
                )
            ]
        });

        let first = responses_to_chat_completions(input.clone()).unwrap();
        let second = responses_to_chat_completions(input).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn chat_usage_to_responses_includes_required_input_token_details() {
        let usage = json!({
            "prompt_tokens": 13,
            "completion_tokens": 245,
            "total_tokens": 258,
            "prompt_tokens_details": { "cached_tokens": 0 }
        });

        let converted = chat_usage_to_responses_usage(Some(&usage));
        assert_eq!(
            converted["input_tokens_details"],
            json!({ "cached_tokens": 0 })
        );

        let fallback = chat_usage_to_responses_usage(None);
        assert_eq!(
            fallback["input_tokens_details"],
            json!({ "cached_tokens": 0 })
        );
    }

    #[test]
    fn chat_usage_to_responses_resolves_cache_read_precedence() {
        let direct_cache_usage = json!({
            "prompt_tokens": 100,
            "completion_tokens": 5,
            "prompt_tokens_details": { "cached_tokens": 0 },
            "cache_read_input_tokens": 40
        });
        let converted = chat_usage_to_responses_usage(Some(&direct_cache_usage));
        assert_eq!(converted["input_tokens_details"]["cached_tokens"], 40);
        assert_eq!(converted["cache_read_input_tokens"], 40);

        let direct_zero = json!({
            "prompt_tokens_details": { "cached_tokens": 12 },
            "cache_read_input_tokens": 0
        });
        let converted = chat_usage_to_responses_usage(Some(&direct_zero));
        assert_eq!(converted["input_tokens_details"]["cached_tokens"], 0);
        assert_eq!(converted["cache_read_input_tokens"], 0);

        let invalid_direct = json!({
            "prompt_tokens_details": { "cached_tokens": 12 },
            "cache_read_input_tokens": "invalid"
        });
        let converted = chat_usage_to_responses_usage(Some(&invalid_direct));
        assert_eq!(converted["input_tokens_details"]["cached_tokens"], 12);
        assert!(converted.get("cache_read_input_tokens").is_none());

        let invalid_prompt_details = json!({
            "prompt_tokens_details": { "cached_tokens": "invalid" },
            "input_tokens_details": { "cached_tokens": 7 }
        });
        let converted = chat_usage_to_responses_usage(Some(&invalid_prompt_details));
        assert_eq!(converted["input_tokens_details"]["cached_tokens"], 7);
    }

    #[test]
    fn chat_response_to_responses_maps_text_tool_calls_and_usage() {
        let input = json!({
            "id": "chatcmpl_1",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_content": "I should check the weather before answering.",
                    "content": "Let me check.",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Tokyo\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15,
                "prompt_tokens_details": {"cached_tokens": 3, "cache_write_tokens": 2}
            }
        });

        let result =
            chat_completion_to_response_with_context(input, &CodexToolContext::default()).unwrap();

        assert_eq!(result["id"], "resp_chatcmpl_1");
        assert_eq!(result["status"], "completed");
        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(
            result["output"][0]["summary"][0]["text"],
            "I should check the weather before answering."
        );
        assert_eq!(result["output"][1]["type"], "message");
        assert_eq!(result["output"][1]["content"][0]["text"], "Let me check.");
        assert_eq!(result["output"][2]["type"], "function_call");
        assert_eq!(result["output"][2]["call_id"], "call_1");
        assert_eq!(
            result["output"][2]["reasoning_content"],
            "I should check the weather before answering."
        );
        assert_eq!(result["usage"]["input_tokens"], 10);
        assert_eq!(result["usage"]["output_tokens"], 5);
        assert_eq!(result["usage"]["input_tokens_details"]["cached_tokens"], 3);
        assert_eq!(
            result["usage"]["input_tokens_details"]["cache_write_tokens"],
            2
        );
    }

    #[test]
    fn chat_response_to_responses_restores_loaded_namespace_tool_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": [{
                "type": "tool_search_output",
                "call_id": "call_tool_search_1",
                "status": "completed",
                "execution": "client",
                "tools": [{
                    "type": "namespace",
                    "name": "mcp__codex_apps__gmail",
                    "description": "Find and reference emails from your inbox.",
                    "tools": [{
                        "type": "function",
                        "name": "_search_emails",
                        "description": "Search Gmail for emails matching a query.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "query": {"type": "string"},
                                "label_ids": {"type": "array", "items": {"type": "string"}},
                                "max_results": {"type": "integer"}
                            }
                        }
                    }]
                }]
            }]
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_gmail",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_gmail",
                        "type": "function",
                        "function": {
                            "name": "mcp__codex_apps__gmail___search_emails",
                            "arguments": "{\"query\":\"-in:spam -in:trash\",\"label_ids\":[\"UNREAD\"],\"max_results\":5}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "function_call");
        assert_eq!(result["output"][0]["call_id"], "call_gmail");
        assert_eq!(result["output"][0]["namespace"], "mcp__codex_apps__gmail");
        assert_eq!(result["output"][0]["name"], "_search_emails");
        assert_eq!(
            result["output"][0]["arguments"],
            r#"{"label_ids":["UNREAD"],"max_results":5,"query":"-in:spam -in:trash"}"#
        );
    }

    #[test]
    fn chat_response_to_responses_restores_tool_search_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "tool_search"}],
            "input": "Find tools."
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_tool_search",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_tool_search_1",
                        "type": "function",
                        "function": {
                            "name": "tool_search",
                            "arguments": "{\"query\":\"Gmail search emails\",\"limit\":10}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "tool_search_call");
        assert_eq!(result["output"][0]["call_id"], "call_tool_search_1");
        assert_eq!(result["output"][0]["execution"], "client");
        assert_eq!(
            result["output"][0]["arguments"]["query"],
            "Gmail search emails"
        );
        assert_eq!(result["output"][0]["arguments"]["limit"], 10);
    }

    #[test]
    fn chat_response_to_responses_restores_custom_tool_call() {
        let request = json!({
            "model": "gpt-5.4",
            "tools": [{"type": "custom", "name": "apply_patch"}],
            "input": "Patch it."
        });
        let context = build_codex_tool_context_from_request(&request);
        let chat = json!({
            "id": "chatcmpl_custom",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_patch",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result = chat_completion_to_response_with_context(chat, &context).unwrap();

        assert_eq!(result["output"][0]["type"], "custom_tool_call");
        assert_eq!(result["output"][0]["id"], "ctc_call_patch");
        assert_eq!(result["output"][0]["call_id"], "call_patch");
        assert_eq!(result["output"][0]["name"], "apply_patch");
        assert_eq!(
            result["output"][0]["input"],
            "*** Begin Patch\n*** End Patch"
        );
    }

    /// #4341 (non-streaming path): When no tool calls are left after discarding, the error must be reported truthfully.
    /// Instead of returning a Codex it will be treated as a shell round that completed normally.
    #[test]
    fn chat_response_with_only_unnamed_tool_call_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_drop",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-chat",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Let me continue working on this file",
                    "tool_calls": [{
                        "id": "call_bad",
                        "type": "function",
                        "function": {"arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();
        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("without a function name"));
    }

    /// As long as there was one legitimate tool call left, the Codex would have continued and the behavior would have remained the same.
    #[test]
    fn chat_response_keeps_valid_tool_call_beside_unnamed_one() {
        let chat = json!({
            "id": "chatcmpl_mixed",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-chat",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [
                        {"id": "call_bad", "type": "function", "function": {"arguments": "{}"}},
                        {
                            "id": "call_good",
                            "type": "function",
                            "function": {"name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"}
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result =
            chat_completion_to_response_with_context(chat, &CodexToolContext::default()).unwrap();
        let output = result["output"].as_array().unwrap();

        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["name"], "exec_command");
        assert_eq!(output[0]["call_id"], "call_good");
        assert_eq!(result["status"], "completed");
    }

    /// The legacy `function_call` form is also protected by criteria.
    #[test]
    fn chat_response_with_unnamed_legacy_function_call_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_legacy",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-chat",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "function_call": {"id": "call_legacy", "arguments": "{}"}
                },
                "finish_reason": "function_call"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();
        assert!(matches!(err, ProxyError::TransformError(_)));
    }

    /// `finish_reason=length` is truncation, not "the upstream has sent abnormal data" - attribution must be maintained
    /// incomplete, cannot be reported as tool_call_dropped.
    #[test]
    fn chat_response_truncated_stays_incomplete_instead_of_error() {
        let chat = json!({
            "id": "chatcmpl_trunc",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-chat",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Let me take a look",
                    "tool_calls": [{
                        "id": "call_cut",
                        "type": "function",
                        "function": {"arguments": "{\"pa"}
                    }]
                },
                "finish_reason": "length"
            }]
        });

        let result =
            chat_completion_to_response_with_context(chat, &CodexToolContext::default()).unwrap();
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["incomplete_details"]["reason"], "max_output_tokens");
    }

    /// Purely blank function names must be treated the same as empty names, otherwise they will be disguised as "there are still tool calls this round".
    #[test]
    fn chat_response_whitespace_only_tool_name_is_an_error() {
        let chat = json!({
            "id": "chatcmpl_ws",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-chat",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_ws",
                        "type": "function",
                        "function": {"name": "   ", "arguments": "{}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
            .unwrap_err();
        assert!(matches!(err, ProxyError::TransformError(_)));
    }

    /// Plain text rounds (where tool calls never occur) are not affected by the criteria.
    #[test]
    fn chat_response_text_only_still_completes() {
        let chat = json!({
            "id": "chatcmpl_text",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-chat",
            "choices": [{
                "message": {"role": "assistant", "content": "finished"},
                "finish_reason": "stop"
            }]
        });

        let result =
            chat_completion_to_response_with_context(chat, &CodexToolContext::default()).unwrap();
        assert_eq!(result["status"], "completed");
    }

    #[test]
    fn chat_response_to_responses_canonicalizes_json_string_tool_arguments() {
        let input = json!({
            "id": "chatcmpl_args",
            "object": "chat.completion",
            "created": 123,
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "lookup",
                            "arguments": "{ \"b\": 2, \"a\": 1 }"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let result =
            chat_completion_to_response_with_context(input, &CodexToolContext::default()).unwrap();

        assert_eq!(result["output"][0]["type"], "function_call");
        assert_eq!(result["output"][0]["arguments"], r#"{"a":1,"b":2}"#);
    }

    #[test]
    fn chat_response_length_maps_to_incomplete_response() {
        let input = json!({
            "id": "chatcmpl_2",
            "model": "gpt-5.4",
            "choices": [{
                "message": {"role": "assistant", "content": "partial"},
                "finish_reason": "length"
            }]
        });

        let result =
            chat_completion_to_response_with_context(input, &CodexToolContext::default()).unwrap();

        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["incomplete_details"]["reason"], "max_output_tokens");
    }

    #[test]
    fn chat_error_to_response_error_normalizes_standard_openai_shape() {
        let input = json!({
            "error": {
                "message": "Invalid API key",
                "type": "invalid_request_error",
                "code": "invalid_api_key",
                "param": "api_key"
            }
        });

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "Invalid API key");
        assert_eq!(result["error"]["type"], "invalid_request_error");
        assert_eq!(result["error"]["code"], "invalid_api_key");
        assert_eq!(result["error"]["param"], "api_key");
    }

    #[test]
    fn chat_error_to_response_error_handles_plain_text_body() {
        let input = json!("Upstream timeout");

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "Upstream timeout");
        assert_eq!(result["error"]["type"], "upstream_error");
        assert!(result["error"]["code"].is_null());
        assert!(result["error"]["param"].is_null());
    }

    #[test]
    fn chat_error_to_response_error_handles_missing_body() {
        let result = chat_error_to_response_error(None);

        assert_eq!(
            result["error"]["message"],
            "Upstream returned an empty error response"
        );
        assert_eq!(result["error"]["type"], "upstream_error");
    }

    #[test]
    fn chat_error_to_response_error_falls_back_to_detail_field() {
        // Partial transfer puts errors in the top-level detail field (common in the OpenAI compatibility layer)
        let input = json!({
            "detail": "rate limit exceeded"
        });

        let result = chat_error_to_response_error(Some(&input));

        assert_eq!(result["error"]["message"], "rate limit exceeded");
        assert_eq!(result["error"]["type"], "upstream_error");
    }
    // Regression tests for tool_choice without tools guard
    // https://github.com/farion1231/copilot-bridge-atlas/issues/3557

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_no_tools() {
        // When tools is absent from the request, tool_choice must be dropped
        // to avoid 503/400 from strict OpenAI-compatible upstreams.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when tools is absent"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
        assert_eq!(result["model"], "gpt-5.4");
    }

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_tools_empty_array() {
        // When tools is an empty array, tool_choice must be dropped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [],
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when tools is empty"
        );
        assert!(
            result.get("tools").is_none(),
            "tools should be absent when input tools was empty"
        );
    }

    #[test]
    fn responses_request_to_chat_drops_parallel_tool_calls_when_no_tools() {
        // parallel_tool_calls must also be dropped when tools is absent,
        // as it is part of EXTRA_CHAT_PASSTHROUGH_FIELDS.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped"
        );
        assert!(
            result.get("parallel_tool_calls").is_none(),
            "parallel_tool_calls should be dropped"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
    }

    #[test]
    fn responses_request_to_chat_drops_tool_choice_when_all_tools_filtered() {
        // When all tools are filtered out (e.g., missing name), tool_choice must be dropped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [
                {"type": "function"}
            ],
            "tool_choice": "auto",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be dropped when all tools filtered"
        );
        assert!(
            result.get("tools").is_none(),
            "tools should be absent when all filtered"
        );
    }

    #[test]
    fn responses_request_to_chat_keeps_tool_choice_when_tools_present() {
        // When tools is present and non-empty, tool_choice must be preserved.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"}
            }],
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept when tools present"
        );
        assert_eq!(result["tool_choice"], "auto");
        assert!(
            result.get("parallel_tool_calls").is_some(),
            "parallel_tool_calls should be kept"
        );
        assert_eq!(result["parallel_tool_calls"], true);
        assert!(
            result
                .get("tools")
                .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty())),
            "tools should be present"
        );
        assert_eq!(result["tools"][0]["function"]["name"], "get_weather");
    }

    #[test]
    fn responses_request_to_chat_keeps_tool_choice_function_when_tools_present() {
        // When tools is present, function-type tool_choice must be preserved and mapped.
        let input = json!({
            "model": "gpt-5.4",
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object"}
            }],
            "tool_choice": {"type": "function", "name": "get_weather"},
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept"
        );
        assert_eq!(result["tool_choice"]["type"], "function");
        assert_eq!(result["tool_choice"]["function"]["name"], "get_weather");
    }

    #[test]
    fn responses_request_to_chat_no_tool_choice_no_tools_stays_clean() {
        // When neither tool_choice nor tools are present, the output should be clean.
        let input = json!({
            "model": "gpt-5.4",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice should be absent"
        );
        assert!(result.get("tools").is_none(), "tools should be absent");
        assert!(
            result.get("parallel_tool_calls").is_none(),
            "parallel_tool_calls should be absent"
        );
    }

    #[test]
    fn responses_request_to_chat_tool_choice_none_dropped_when_no_tools() {
        // Even tool_choice: "none" should be dropped when tools is absent,
        // because strict upstreams reject the combination regardless of value.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "none",
            "input": "hi"
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_none(),
            "tool_choice 'none' should be dropped when no tools"
        );
    }

    #[test]
    fn responses_request_to_chat_tool_search_output_provides_tools_keeps_tool_choice() {
        // When tool_search_output in input provides tools, tool_choice should be kept.
        let input = json!({
            "model": "gpt-5.4",
            "tool_choice": "auto",
            "input": [{
                "type": "tool_search_output",
                "call_id": "call_ts_1",
                "status": "completed",
                "execution": "client",
                "tools": [{
                    "type": "function",
                    "name": "search_docs",
                    "description": "Search documentation.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {"type": "string"}
                        }
                    }
                }]
            }]
        });

        let result = responses_to_chat_completions(input).unwrap();

        assert!(
            result.get("tool_choice").is_some(),
            "tool_choice should be kept when tool_search_output provides tools"
        );
        assert_eq!(result["tool_choice"], "auto");
        assert!(
            result
                .get("tools")
                .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty())),
            "tools should be present from tool_search_output"
        );
        assert_eq!(result["tools"][0]["function"]["name"], "search_docs");
    }
    #[test]
    fn appended_instructions_preserve_the_chat_prefix_and_tool_history() {
        let mut request = json!({
            "model": "gemini-3.8-flash",
            "instructions": "Stable base instructions.",
            "tools": [{"type":"function", "name":"read", "parameters":{"type":"object"}}],
            "input": [
                {"role":"user", "content":"Read the file."},
                {"type":"function_call", "call_id":"call_read", "name":"read", "arguments":"{}"},
                {"type":"function_call_output", "call_id":"call_read", "output":"Retain this fact."},
                {"role":"assistant", "content":"I have read it."}
            ]
        });
        let before = responses_to_chat_completions(request.clone()).unwrap();
        request["input"].as_array_mut().unwrap().extend([
            json!({"role":"developer", "content":"Collaboration Mode: Plan"}),
            json!({"role":"user", "content":"Continue using the earlier result."}),
        ]);
        let after = responses_to_chat_completions(request).unwrap();
        let prefix = before["messages"].as_array().unwrap();
        let messages = after["messages"].as_array().unwrap();
        assert_eq!(&messages[..prefix.len()], prefix);
        assert_eq!(after["tools"], before["tools"]);
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_read");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["content"], "Retain this fact.");
        assert_eq!(
            messages[prefix.len()]["content"],
            "Collaboration Mode: Plan"
        );
        assert_eq!(messages[prefix.len()]["role"], "user");
    }

    #[test]
    fn persistent_time_reminders_after_conversation_start_do_not_use_system_role() {
        let input = json!({
            "model": "gemini-4-neon",
            "instructions": "Stable base instructions.",
            "input": [
                {"role": "developer", "content": "Initial permissions."},
                {"role": "user", "content": "Monitor the build."},
                {"role": "assistant", "content": "Checking status."},
                {"role": "developer", "content": "<current_time_reminder>It is 2026-12-17 04:15:00 UTC.</current_time_reminder>"},
                {"role": "developer", "content": "<command_sessions>none</command_sessions>"},
                {"role": "user", "content": "Still running?"}
            ]
        });
        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();
        assert_eq!(
            messages
                .iter()
                .map(|m| m["role"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "system",
                "system",
                "user",
                "assistant",
                "user",
                "user",
                "user"
            ]
        );
    }

    #[test]
    fn chat_rejects_opaque_history_instead_of_dropping_it() {
        for item in [
            json!({"type":"compaction", "encrypted_content":"opaque"}),
            json!({"type":"item_reference", "id":"opaque_reference"}),
        ] {
            for input in [
                item.clone(),
                json!([item, {"role":"user", "content":"Continue"}]),
            ] {
                let error = responses_to_chat_completions(json!({
                    "model":"gemini-3.8-flash", "input":input
                }))
                .unwrap_err();
                assert!(matches!(error, ProxyError::InvalidRequest(_)));
                assert!(error.to_string().contains("Start a new chat"));
            }
        }
    }

    #[test]
    fn chat_keeps_text_compaction_and_opaque_shaped_tool_results() {
        let result = responses_to_chat_completions(json!({
            "input":[
                {"role":"user", "content":"Summary: keep this fact."},
                {"type":"function_call", "call_id":"call_read", "name":"read", "arguments":"{}"},
                {"type":"function_call_output", "call_id":"call_read",
                 "output":{"type":"compaction", "encrypted_content":"application data"}}
            ]
        }))
        .unwrap();
        assert_eq!(result["messages"][0]["content"], "Summary: keep this fact.");
        assert!(result["messages"][2]["content"]
            .as_str()
            .unwrap()
            .contains("application data"));
    }

    #[test]
    fn grok_repairs_namespaced_tool_calls_without_touching_other_models_or_custom_text() {
        let request = json!({
            "tools": [
                {"type":"namespace","name":"functions","tools":[
                    {"type":"function","name":"write_stdin","parameters":{"type":"object",
                        "properties":{"session_id":{"type":"integer","format":"int32"},
                            "large":{"type":"integer"}}}}
                ]},
                {"type":"custom","name":"apply_patch","format":{"type":"text"}}
            ]
        });
        let chat = json!({"id":"chatcmpl_grok","model":"grok-4.7","choices":[{
            "message":{"tool_calls":[
                {"id":"call_1","function":{"name":"functions__write_stdin",
                    "arguments":r#"{"session_id":4876.0,"large":9007199254740993.0}"#}},
                {"id":"call_2","function":{"name":"apply_patch",
                    "arguments":r#"{"input":"literal 4876.0"}"#}}
            ]},
            "finish_reason":"tool_calls"
        }]});

        for model in ["grok-4.7", "gpt-6-astra", "gemini-3.8-flash"] {
            let mut context = build_codex_tool_context_from_request(&request);
            context.enable_for_outbound_model(Some(model));
            let response = chat_completion_to_response_with_context(chat.clone(), &context)
                .expect("synthetic chat response converts");
            assert_eq!(response["output"][0]["namespace"], "functions");
            assert_eq!(response["output"][0]["name"], "write_stdin");
            if model == "grok-4.7" {
                assert_eq!(
                    response["output"][0]["arguments"],
                    r#"{"session_id":4876,"large":9007199254740993}"#
                );
            } else {
                assert!(
                    response["output"][0]["arguments"]
                        .as_str()
                        .unwrap()
                        .contains(r#""session_id":4876.0"#),
                    "{model} should stay on its existing path"
                );
            }
            assert_eq!(response["output"][1]["input"], "literal 4876.0");
        }
    }

    #[test]
    fn grok_unwraps_root_envelopes_and_resolves_parallel_tool_schemas() {
        let request = json!({
            "tools":[
                {"type":"namespace","name":"functions","tools":[
                    {"type":"function","name":"exec_command",
                        "parameters":{"type":"object","properties":{"yield_time_ms":{"type":"integer"}}}},
                    {"type":"function","name":"write_stdin",
                        "parameters":{"type":"object","properties":{"session_id":{"type":"integer"}}}}
                ]},
                {"type":"function","name":"multi_tool_use.parallel",
                    "parameters":{"type":"object","properties":{"tool_uses":{
                        "type":"array","items":{"type":"object","properties":{
                            "recipient_name":{"type":"string"},
                            "parameters":{"type":"object"}
                        }}
                    }}}},
                {"type":"function","name":"choose",
                    "parameters":{"oneOf":[
                        {"type":"object","required":["session_id"],"properties":{
                            "session_id":{"type":"integer"}}},
                        {"type":"object","required":["text"],"properties":{
                            "text":{"type":"string"}}}
                    ]}}
            ]
        });
        let mut context = build_codex_tool_context_from_request(&request);
        context.enable_for_outbound_model(Some("xai/GROK-4.7"));
        let arguments = r#"{"tool_uses":[{"recipient_name":"functions.write_stdin","parameters":{"session_id":4876.0}},{"recipient_name":"functions.exec_command","parameters":{"yield_time_ms":120000.0}}]}"#;
        assert_eq!(
            context.repair_arguments("multi_tool_use.parallel", arguments),
            arguments
                .replace("4876.0", "4876")
                .replace("120000.0", "120000")
        );
        let call = response_tool_call_item_from_chat_name(
            "fc_choose",
            "completed",
            "call_choose",
            "choose",
            r#"{"arguments":"{\"session_id\":4876.0}"}"#,
            None,
            &context,
        );
        assert_eq!(call["arguments"], r#"{"session_id":4876}"#);
    }

    #[test]
    fn responses_request_converts_synthetic_function_call_output_without_call_id_to_user_message() {
        let input = json!({
            "model": "gemini-4-neon",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": "Watch the workers."
                },
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "Waiting for the next check."}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": "Standing by."
                },
                {
                    "type": "function_call_output",
                    "id": "fco_heartbeat_1",
                    "name": "automation_update",
                    "namespace": "codex_app",
                    "output": "<heartbeat>Check active tasks.</heartbeat>"
                },
                {
                    "type": "function_call_output",
                    "id": "fco_delegation_1",
                    "call_id": "   ",
                    "name": "send_message_to_thread",
                    "namespace": "codex_app",
                    "output": "<codex_delegation>Continue the review.</codex_delegation>"
                }
            ]
        });

        let result = responses_to_chat_completions(input).unwrap();
        let messages = result["messages"].as_array().unwrap();

        assert_eq!(
            message_roles(&result),
            vec!["user", "assistant", "user", "user"]
        );
        assert_eq!(
            messages[1]["reasoning_content"],
            "Waiting for the next check."
        );
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(
            messages[2]["content"],
            "<heartbeat>Check active tasks.</heartbeat>"
        );
        assert!(messages[2].get("tool_call_id").is_none());
        assert_eq!(messages[3]["role"], "user");
        assert_eq!(
            messages[3]["content"],
            "<codex_delegation>Continue the review.</codex_delegation>"
        );
        assert!(messages[3].get("tool_call_id").is_none());
    }

    #[test]
    fn responses_request_synthetic_function_call_output_closes_trailing_reasoning_and_flushes_media(
    ) {
        let data_url = large_test_image_data_url();
        let result = convert_test_input(vec![
            test_function_call("call_1"),
            test_function_output(
                "call_1",
                json!({"type": "input_image", "image_url": data_url.clone()}),
            ),
            json!({
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "Inspecting screenshot."}]
            }),
            json!({
                "type": "function_call_output",
                "name": "automation_update",
                "namespace": "codex_app",
                "output": "<heartbeat>Next tick</heartbeat>"
            }),
            json!({
                "type": "message",
                "role": "assistant",
                "content": "Handled."
            }),
        ]);
        let messages = result_messages(&result);

        assert_eq!(
            message_roles(&result),
            vec!["assistant", "tool", "user", "user", "assistant"]
        );
        assert_eq!(messages[0]["reasoning_content"], "Inspecting screenshot.");
        assert_eq!(messages[1]["tool_call_id"], "call_1");
        assert_eq!(messages[2]["content"][1]["image_url"]["url"], data_url);
        assert_eq!(messages[3]["role"], "user");
        assert_eq!(messages[3]["content"], "<heartbeat>Next tick</heartbeat>");
        assert!(messages[4].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_request_rewrites_cua_browser_complete_and_adds_single_channel_rule() {
        let cua_desc = concat!(
            "Control native apps or browsers.\n\n",
            "Each `cua_repl.js` call opens or continues a browser activity. Keep consecutive calls together. The activity stays open across messages until you emit completion commentary.\n\n",
            "**Manual takeover takes priority over the table below.** For a required manual browser step, call the documented takeover API before asking the user to act, unless takeover is already pending. Explain the required step in your final reply. Tab marking alone does not transfer control. While waiting for the user to finish and return control, emit no completion and make no CUA calls, even when answering side questions. The takeover API returning does not end this wait. When the user returns or unblocks you, resume browser work and apply the table. If they cancel, replace, or no longer need the browser work, close the activity before answering, even without another CUA call.\n\n",
            "Completion is a standalone assistant commentary message containing only `::browser-complete{title=\"<headline>\"}`. Never put it in a tool call or final reply. Use 3–6 words starting with a past-tense verb to describe the observed outcome. Omit identifiers.\n\n",
            "After a user cancels pending browser work: commentary `::browser-complete{title=\"Stopped browser work\"}`, then the final acknowledgement. No browser call is needed.\n\n",
            "For an open browser activity:\n\n",
            "| Next action                                   | Required output order                                                                     |\n",
            "| --------------------------------------------- | ----------------------------------------------------------------------------------------- |\n",
            "| Another CUA call                              | Continue without completion.                                                              |\n",
            "| A non-CUA tool, final reply, or chat question | Finish required tab marking, emit completion, then take that action in the same response. |\n\n",
            "With no open activity, emit no completion. Later CUA use requires a fresh completion at the next table boundary.\n\n",
            "If you need a one-time sign-in code, information, or confirmation from the user, follow the table and ask in chat. One-time code entry alone does not require takeover."
        );
        let request = json!({
            "model": "gemini-4-neon",
            "instructions": "You have two channels:\n- You share updates in the `commentary` channel.\n- End your turn in `final`.",
            "tools": [
                {
                    "type": "function",
                    "name": "mcp__cua_repl__js",
                    "description": cua_desc,
                    "parameters": {"type": "object", "properties": {"code": {"type": "string"}}}
                },
                {
                    "type": "function",
                    "name": "exec_command",
                    "description": "Run a shell command.",
                    "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}
                }
            ],
            "input": [{"role": "user", "content": "Open example.com and summarize it."}]
        });

        let first = responses_to_chat_completions(request.clone()).unwrap();
        let second = responses_to_chat_completions(request).unwrap();
        assert_eq!(
            first, second,
            "single-channel rewrite must be deterministic"
        );

        let system_content = first["messages"][0]["content"].as_str().unwrap();
        assert!(system_content.contains(SINGLE_CHANNEL_TURN_RULE));

        let cua_out = first["tools"][0]["function"]["description"]
            .as_str()
            .unwrap();
        assert!(!cua_out.contains("::browser-complete"));
        assert!(cua_out.contains("Manual takeover takes priority."));
        assert!(cua_out.contains(SINGLE_CHANNEL_CUA_TOOL_RULE));
        assert_eq!(
            first["tools"][1]["function"]["description"],
            "Run a shell command."
        );
    }

    #[test]
    fn responses_request_single_channel_rule_only_applies_with_tools_and_dual_channel_or_cua() {
        let no_tools = responses_to_chat_completions(json!({
            "model": "gemini-4-neon",
            "instructions": "Share updates in the `commentary` channel.",
            "input": [{"role": "user", "content": "Hi"}]
        }))
        .unwrap();
        assert_eq!(
            no_tools["messages"][0]["content"],
            "Share updates in the `commentary` channel."
        );

        let with_dual_channel_and_tools = responses_to_chat_completions(json!({
            "model": "gemini-4-neon",
            "instructions": "Share updates in the `commentary` channel.",
            "tools": [{"type": "function", "name": "exec_command", "parameters": {"type": "object"}}],
            "input": [{"role": "user", "content": "Hi"}]
        }))
        .unwrap();
        assert!(with_dual_channel_and_tools["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains(SINGLE_CHANNEL_TURN_RULE));

        let custom_cua_variant = responses_to_chat_completions(json!({
            "model": "gemini-4-neon",
            "instructions": "Plain instructions.",
            "tools": [{
                "type": "function",
                "name": "mcp__lcu__js",
                "description": "Use browser.\nAlways send ::browser-complete{title=\"done\"} alone.\nKeep tabs clean.",
                "parameters": {"type": "object"}
            }],
            "input": [{"role": "user", "content": "Hi"}]
        }))
        .unwrap();
        let desc = custom_cua_variant["tools"][0]["function"]["description"]
            .as_str()
            .unwrap();
        assert!(!desc.contains("::browser-complete"));
        assert!(desc.contains("Keep tabs clean."));
        assert!(desc.contains(SINGLE_CHANNEL_CUA_TOOL_RULE));
        assert!(custom_cua_variant["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains(SINGLE_CHANNEL_TURN_RULE));
    }

    #[test]
    fn chat_response_completed_without_visible_output_or_tools_returns_error() {
        for message in [
            json!({"role": "assistant", "content": ""}),
            json!({"role": "assistant", "content": null}),
            json!({"role": "assistant", "content": null, "reasoning_text": "Thinking only."}),
            json!({"role": "assistant", "content": "", "reasoning_content": "Thinking only."}),
        ] {
            let chat = json!({
                "id": "chatcmpl_empty",
                "object": "chat.completion",
                "created": 123,
                "model": "gemini-4-neon",
                "choices": [{
                    "message": message,
                    "finish_reason": "stop"
                }]
            });
            let err = chat_completion_to_response_with_context(chat, &CodexToolContext::default())
                .unwrap_err();
            assert!(matches!(err, ProxyError::TransformError(_)));
        }

        let truncated_reasoning_only = json!({
            "id": "chatcmpl_len_only",
            "object": "chat.completion",
            "created": 123,
            "model": "gemini-4-neon",
            "choices": [{
                "message": {"role": "assistant", "content": null, "reasoning_text": "Long thought"},
                "finish_reason": "length"
            }]
        });
        let result = chat_completion_to_response_with_context(
            truncated_reasoning_only,
            &CodexToolContext::default(),
        )
        .unwrap();
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["output"][0]["type"], "reasoning");
        assert_eq!(result["output"][0]["summary"][0]["text"], "Long thought");
    }
}
