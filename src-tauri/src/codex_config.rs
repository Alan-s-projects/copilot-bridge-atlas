//! Read-only Codex discovery and Atlas-owned model catalog generation.
use crate::config::get_home_dir;
use crate::error::AppError;
use crate::proxy::providers::copilot_model_map::{is_valid_model_id, CopilotProtocol};
use once_cell::sync::OnceCell;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(not(test))]
static CODEX_MODEL_CATALOG_TEMPLATE_CACHE: OnceCell<CodexCatalogTemplate> = OnceCell::new();

#[derive(Clone, Debug, PartialEq)]
struct CodexCatalogTemplate {
    compatibility: Value,
    instructions: serde_json::Map<String, Value>,
}

const OPENAI_INSTRUCTION_PROFILES: [&str; 8] = [
    "gpt-6-astra",
    "gpt-6-luna",
    "gpt-6-sol",
    "gpt-6.1-sol",
    "gpt-6.1-terra",
    "gpt-6.2-astra",
    "gpt-6.2-sol",
    "gpt-6.3-astra",
];
const OPENAI_FALLBACK_PROFILE: &str = "gpt-6-astra";

/// Get Codex configuration directory path
pub fn get_codex_config_dir() -> PathBuf {
    get_home_dir().join(".codex")
}

/// Get Codex config.toml path
pub fn get_codex_config_path() -> PathBuf {
    get_codex_config_dir().join("config.toml")
}

fn parse_codex_positive_u64(value: Option<&Value>) -> Option<u64> {
    match value {
        Some(Value::Number(n)) => n.as_u64().filter(|v| *v > 0),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok().filter(|v| *v > 0),
        _ => None,
    }
}

fn extract_codex_top_level_u64(config_text: &str, field: &str) -> Option<u64> {
    let doc = config_text.parse::<toml::Value>().ok()?;
    doc.get(field)
        .and_then(|value| value.as_integer())
        .and_then(|value| u64::try_from(value).ok())
        .filter(|value| *value > 0)
}

fn codex_catalog_input_modalities(model: &str, row: &Value) -> Vec<&'static str> {
    let strings = |key: &str| {
        row[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
    };
    let mut modalities = vec!["text"];
    if strings("inputModalities").any(|item| item.trim().eq_ignore_ascii_case("image")) {
        modalities.push("image");
    }
    // Copilot reports vision but omits this model's verified Responses audio input.
    if model.eq_ignore_ascii_case("gpt-6.3-astra")
        && strings("supportedEndpoints")
            .any(|path| CopilotProtocol::Responses.endpoint(path).is_some())
    {
        modalities.push("audio");
    }
    modalities
}

/// Canonical reasoning effort levels Codex understands. `none` disables thinking.
const CODEX_REASONING_LEVEL_DESCRIPTIONS: &[(&str, &str)] = &[
    ("none", "Disable Thinking"),
    ("minimal", "Minimal reasoning"),
    ("low", "Fast responses with lighter reasoning"),
    (
        "medium",
        "Balances speed and reasoning depth for everyday tasks",
    ),
    ("high", "Greater reasoning depth for complex problems"),
    ("xhigh", "Extra high reasoning depth for complex problems"),
    ("max", "Maximum reasoning depth for the hardest problems"),
    ("ultra", "Ultra reasoning depth"),
    ("persistent", "Keep working on long-running tasks"),
];

/// Canonical selectable target levels for Codex reasoning mode mapping (Ultra / Persistent).
pub(crate) const CODEX_REASONING_MAPPING_LEVELS: &[&str] =
    &["low", "medium", "high", "xhigh", "max"];

fn parse_reasoning_mapping_target(
    settings: &Value,
    key: &str,
    default: Option<&'static str>,
) -> Option<&'static str> {
    let Some(raw) = settings.get(key).and_then(Value::as_str).map(str::trim) else {
        return default;
    };
    if raw.eq_ignore_ascii_case("off") {
        return None;
    }
    CODEX_REASONING_MAPPING_LEVELS
        .iter()
        .copied()
        .find(|level| level.eq_ignore_ascii_case(raw))
        .or(default)
}

/// Parse the configured Ultra reasoning target level from provider settings.
/// Defaults to `"max"` (Level 5) when absent so legacy settings keep Ultra enabled.
pub(crate) fn ultra_reasoning_target(settings: &Value) -> Option<&'static str> {
    parse_reasoning_mapping_target(settings, "ultraReasoningEffort", Some("max"))
}

/// Parse the configured Persistent reasoning target level from provider settings.
/// Returns `None` when disabled (`"off"`) or absent.
pub(crate) fn persistent_reasoning_target(settings: &Value) -> Option<&'static str> {
    parse_reasoning_mapping_target(settings, "persistentReasoningEffort", None)
}

/// Resolve a mapped target level against a model's supported reasoning levels.
/// Prefers an exact match, otherwise clamps downward to the nearest lower
/// non-`none` canonical level, falling back upward only if all supported levels
/// are higher than the target.
pub(crate) fn clamp_mapped_reasoning_effort<'a>(
    target: &str,
    supported: &'a [String],
) -> Option<&'a str> {
    const CANONICAL_LEVELS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];
    let find_supported = |candidate: &str| {
        supported
            .iter()
            .find(|level| level.eq_ignore_ascii_case(candidate))
            .map(String::as_str)
    };
    if let Some(exact) = find_supported(target) {
        return Some(exact);
    }
    let target_idx = CANONICAL_LEVELS
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(target));
    target_idx
        .and_then(|idx| {
            CANONICAL_LEVELS[..idx]
                .iter()
                .rev()
                .find_map(|candidate| find_supported(candidate))
        })
        .or_else(|| {
            target_idx.and_then(|idx| {
                CANONICAL_LEVELS[idx + 1..]
                    .iter()
                    .find_map(|candidate| find_supported(candidate))
            })
        })
        .or_else(|| {
            supported
                .iter()
                .rev()
                .find(|level| {
                    !level.eq_ignore_ascii_case("none")
                        && !level.eq_ignore_ascii_case("ultra")
                        && !level.eq_ignore_ascii_case("persistent")
                        && !level.eq_ignore_ascii_case("disabled")
                })
                .map(String::as_str)
        })
}

fn codex_reasoning_level_description(effort: &str) -> Option<&'static str> {
    CODEX_REASONING_LEVEL_DESCRIPTIONS
        .iter()
        .find(|(candidate, _)| *candidate == effort)
        .map(|(_, description)| *description)
}

/// User-declared levels reduced to the canonical efforts Codex understands,
/// in canonical (lowest → highest) order regardless of declaration order.
/// Unknown efforts are dropped so a typo can never produce an entry Codex
/// would reject.
fn codex_canonical_efforts(levels: &[String]) -> Vec<&str> {
    CODEX_REASONING_LEVEL_DESCRIPTIONS
        .iter()
        .filter(|(effort, _)| levels.iter().any(|candidate| candidate == effort))
        .map(|(effort, _)| *effort)
        .collect()
}

/// Build a `supported_reasoning_levels` array from user-declared effort values.
fn codex_supported_reasoning_levels(levels: &[String]) -> Value {
    let entries: Vec<Value> = codex_canonical_efforts(levels)
        .into_iter()
        .map(|effort| {
            let description = codex_reasoning_level_description(effort)
                .expect("canonical effort always has a description");
            json!({ "effort": effort, "description": description })
        })
        .collect();
    json!(entries)
}

/// Apply a per-model reasoning-level override onto a catalog entry. Returns
/// true when the override was applied (so callers can skip further work).
/// `template_default` is the base entry's `default_reasoning_level` (from the
/// model template) used as the fallback when the
/// user did not declare one explicitly.
fn apply_codex_reasoning_level_override(
    entry_obj: &mut serde_json::Map<String, Value>,
    template_default: Option<&str>,
    spec: &CodexCatalogModelSpec,
) -> bool {
    let levels = spec.reasoning_levels.as_deref().unwrap_or(&[]);
    let canonical = codex_canonical_efforts(levels);
    if canonical.is_empty() {
        entry_obj.insert(
            "supported_reasoning_levels".into(),
            codex_supported_reasoning_levels(&["none".into()]),
        );
        entry_obj.insert("default_reasoning_level".into(), json!("none"));
        entry_obj.insert("supports_reasoning_summaries".into(), json!(false));
        return true;
    }
    let supported = codex_supported_reasoning_levels(levels);
    entry_obj.insert("supported_reasoning_levels".to_string(), supported);

    // Default: explicit user value wins; otherwise keep the base default when
    // it is still supported; otherwise fall back to the highest supported
    // non-persistent level in canonical order. All candidates are validated
    // against the canonical set so the default can never reference a dropped
    // effort or unexpectedly default to persistent mode.
    let default_level = spec
        .default_reasoning_level
        .as_deref()
        .filter(|level| *level != "persistent" && canonical.contains(level))
        .or_else(|| template_default.filter(|level| canonical.contains(level)))
        .or_else(|| {
            canonical
                .iter()
                .rev()
                .copied()
                .find(|level| *level != "persistent")
        })
        .or_else(|| canonical.last().copied());
    if let Some(default_level) = default_level {
        entry_obj.insert("default_reasoning_level".to_string(), json!(default_level));
    }
    if let Some(multi_agent_effort) = spec.multi_agent_reasoning_effort.as_deref() {
        entry_obj.insert(
            "multi_agent_reasoning_effort".to_string(),
            json!(multi_agent_effort),
        );
    }
    true
}

fn codex_catalog_model_entry(
    template: &CodexCatalogTemplate,
    spec: &CodexCatalogModelSpec,
    priority: usize,
    default_context_window: u64,
) -> Value {
    let mut entry = template.compatibility.clone();
    let entry_obj = entry
        .as_object_mut()
        .expect("validated compatibility object");
    let profile = template
        .instructions
        .get(&spec.model.to_ascii_lowercase())
        .unwrap_or(&template.instructions[OPENAI_FALLBACK_PROFILE]);
    let messages = &profile["modelMessages"];
    // Mirror the upstream literal template for older Codex clients, without rendering or trimming.
    entry_obj.insert(
        "base_instructions".into(),
        messages["instructions_template"].clone(),
    );
    entry_obj.insert("model_messages".into(), messages.clone());

    let display_name = spec.display_name.as_deref().unwrap_or(&spec.model);
    let advertised_input_limit = spec.context_window.unwrap_or(default_context_window);
    let context_window = spec
        .max_context_window
        .zip(spec.max_output_tokens)
        .and_then(|(total, output)| total.checked_sub(output))
        .filter(|budget| *budget > 0)
        .map_or(advertised_input_limit, |budget| {
            advertised_input_limit.min(budget)
        });
    let max_context_window = spec
        .max_context_window
        .unwrap_or(context_window)
        .max(context_window);
    entry_obj.insert("slug".to_string(), json!(spec.model));
    entry_obj.insert("display_name".to_string(), json!(display_name));
    entry_obj.insert("description".to_string(), json!(display_name));
    entry_obj.insert("context_window".to_string(), json!(context_window));
    entry_obj.insert("max_context_window".to_string(), json!(max_context_window));
    entry_obj.insert("priority".to_string(), json!(1000 + priority));
    entry_obj.insert("additional_speed_tiers".to_string(), json!([]));
    entry_obj.insert("service_tiers".to_string(), json!([]));
    entry_obj.insert("availability_nux".to_string(), Value::Null);
    entry_obj.insert("upgrade".to_string(), Value::Null);

    entry_obj.insert("input_modalities".to_string(), json!(spec.input_modalities));

    entry_obj.insert(
        "supports_parallel_tool_calls".to_string(),
        json!(spec.supports_parallel_tool_calls.unwrap_or(false)),
    );

    // Reasoning efforts come from the model, not the compatibility template.
    let template_default = template
        .compatibility
        .get("default_reasoning_level")
        .and_then(|value| value.as_str());
    apply_codex_reasoning_level_override(entry_obj, template_default, spec);

    entry
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CodexCatalogModelSpec {
    model: String,
    /// Display name; defaults to the model ID when absent.
    display_name: Option<String>,
    /// Saved context limit, capped by live Copilot metadata during refresh.
    context_window: Option<u64>,
    /// Total context limit from Copilot capability limits.
    max_context_window: Option<u64>,
    /// Maximum generation budget from Copilot capability limits.
    max_output_tokens: Option<u64>,
    /// Live Copilot parallel-tool declaration.
    supports_parallel_tool_calls: Option<bool>,
    input_modalities: Vec<&'static str>,
    /// Per-row override for the generated catalog's `supported_reasoning_levels`
    /// (e.g. ["none", "low", "medium", "high", "xhigh", "max"]). Missing
    /// declarations expose only `none`, never another model's efforts.
    reasoning_levels: Option<Vec<String>>,
    /// Per-row override for the generated catalog's `default_reasoning_level`.
    /// Only meaningful together with `reasoning_levels`; when absent the
    /// template default is kept if it is still in the list, otherwise the last
    /// (highest) declared level wins.
    default_reasoning_level: Option<String>,
    /// Resolved native reasoning effort Codex should use when Ultra mode is selected.
    multi_agent_reasoning_effort: Option<String>,
}

fn codex_catalog_model_specs(settings: &Value) -> Vec<CodexCatalogModelSpec> {
    let Some(models) = settings
        .get("modelCatalog")
        .and_then(|catalog| catalog.get("models"))
        .and_then(|models| models.as_array())
    else {
        return Vec::new();
    };
    let ultra_target = ultra_reasoning_target(settings);
    let persistent_enabled = persistent_reasoning_target(settings).is_some();
    let mut seen = std::collections::HashSet::new();
    let mut specs = Vec::new();

    for model_config in models {
        if model_config.get("enabled").and_then(Value::as_bool) == Some(false)
            || model_config.get("available").and_then(Value::as_bool) == Some(false)
            || crate::proxy::providers::copilot_model_map::is_saved_decision_model(model_config)
        {
            continue;
        }

        let Some(model) = model_config
            .get("model")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|model| is_valid_model_id(model))
        else {
            continue;
        };

        if !seen.insert(model.to_ascii_lowercase()) {
            continue;
        }

        let display_name = model_config
            .get("displayName")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        let context_window = parse_codex_positive_u64(model_config.get("contextWindow"));
        let max_context_window = parse_codex_positive_u64(model_config.get("maxContextWindow"));
        let max_output_tokens = parse_codex_positive_u64(model_config.get("maxOutputTokens"));

        let supports_parallel_tool_calls = model_config
            .get("supportsParallelToolCalls")
            .and_then(|value| value.as_bool());
        let input_modalities = codex_catalog_input_modalities(model, model_config);

        let mut reasoning_levels = model_config
            .get("reasoningLevels")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|level| !level.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|levels| !levels.is_empty());
        if let Some(supported) = model_config
            .get("supportedReasoningLevels")
            .and_then(Value::as_array)
        {
            let supported = supported
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>();
            reasoning_levels = Some(supported.into_iter().map(str::to_string).collect());
        }
        let mut multi_agent_reasoning_effort = None;
        if let Some(ref mut levels) = reasoning_levels {
            levels.retain(|level| level != "ultra" && level != "persistent");
            let has_reasoning = levels.iter().any(|l| l != "none");
            if has_reasoning {
                if let Some(target) = ultra_target {
                    multi_agent_reasoning_effort =
                        clamp_mapped_reasoning_effort(target, levels).map(str::to_owned);
                    levels.push("ultra".to_string());
                }
                if persistent_enabled {
                    levels.push("persistent".to_string());
                }
            }
        }
        let default_reasoning_level = model_config
            .get("defaultReasoningLevel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|level| !level.is_empty())
            .map(str::to_owned);

        specs.push(CodexCatalogModelSpec {
            model: model.to_string(),
            display_name,
            context_window,
            max_context_window,
            max_output_tokens,
            supports_parallel_tool_calls,
            input_modalities,
            reasoning_levels,
            default_reasoning_level,
            multi_agent_reasoning_effort,
        });
    }

    specs
}

fn load_codex_model_catalog_template_uncached() -> Result<CodexCatalogTemplate, AppError> {
    let compatibility: Value =
        serde_json::from_str(include_str!("resources/codex-model-template.json"))
            .map_err(|error| AppError::Config(format!("Invalid Atlas Codex template: {error}")))?;
    if !compatibility.is_object()
        || compatibility.get("base_instructions").is_some()
        || compatibility.get("model_messages").is_some()
    {
        return Err(AppError::Config(
            "Compatibility profile must not contain instruction overrides".into(),
        ));
    }
    let snapshot: Value = serde_json::from_str(include_str!(
        "resources/openai-codex-instructions.json"
    ))
    .map_err(|error| AppError::Config(format!("Invalid OpenAI instruction snapshot: {error}")))?;
    let instructions = snapshot
        .get("models")
        .and_then(Value::as_object)
        .ok_or_else(|| AppError::Config("OpenAI instruction profiles are missing".into()))?
        .clone();
    for profile in OPENAI_INSTRUCTION_PROFILES {
        if instructions
            .get(profile)
            .and_then(|profile| profile.pointer("/modelMessages/instructions_template"))
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(AppError::Config(format!(
                "OpenAI instruction profile {profile} is missing its template"
            )));
        }
    }
    Ok(CodexCatalogTemplate {
        compatibility,
        instructions,
    })
}

fn get_or_load_codex_model_catalog_template<F>(
    cache: &OnceCell<CodexCatalogTemplate>,
    loader: F,
) -> Result<CodexCatalogTemplate, AppError>
where
    F: FnOnce() -> Result<CodexCatalogTemplate, AppError>,
{
    cache.get_or_try_init(loader).cloned()
}

#[cfg(not(test))]
fn load_codex_model_catalog_template() -> Result<CodexCatalogTemplate, AppError> {
    get_or_load_codex_model_catalog_template(
        &CODEX_MODEL_CATALOG_TEMPLATE_CACHE,
        load_codex_model_catalog_template_uncached,
    )
}

#[cfg(test)]
fn load_codex_model_catalog_template() -> Result<CodexCatalogTemplate, AppError> {
    load_codex_model_catalog_template_uncached()
}

pub(crate) fn codex_model_catalog_from_settings(
    settings: &Value,
    config_text: &str,
) -> Result<Option<Value>, AppError> {
    let specs = codex_catalog_model_specs(settings);
    if specs.is_empty() {
        return Ok(None);
    }
    let default_context_window =
        extract_codex_top_level_u64(config_text, "model_context_window").unwrap_or(128_000);
    let template = load_codex_model_catalog_template()?;
    let entries = specs
        .iter()
        .enumerate()
        .map(|(index, spec)| {
            codex_catalog_model_entry(&template, spec, index, default_context_window)
        })
        .collect::<Vec<_>>();
    Ok(Some(json!({ "models": entries })))
}

const MAX_CODEX_CATALOG_BYTES: u64 = 32 * 1024 * 1024;

/// Safely read the file as a string and return an error if the byte limit is exceeded.
pub(crate) fn read_limited_string(path: &Path, max_bytes: u64) -> Result<String, AppError> {
    let metadata = fs::metadata(path).map_err(|error| AppError::io(path, error))?;
    if metadata.len() > max_bytes {
        return Err(AppError::Config(format!(
            "File {} exceeds size limit {} bytes",
            path.display(),
            max_bytes
        )));
    }
    fs::read_to_string(path).map_err(|error| AppError::io(path, error))
}

/// Read the copilot-bridge-atlas Codex model catalog file with a size cap.
pub(crate) fn read_codex_model_catalog_text(path: &Path) -> Result<String, AppError> {
    read_limited_string(path, MAX_CODEX_CATALOG_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_preserves_saved_reasoning_and_live_gpt_capabilities() {
        let settings = json!({"modelCatalog": {"models": [{
            "model": "gpt-6-luna",
            "contextWindow": 872000,
            "supportsParallelToolCalls": true,
            "inputModalities": ["text", "image"],
            "reasoningLevels": ["ultra", "low", "high", "low"],
            "defaultReasoningLevel": "ultra"
        }]}});
        let specs = codex_catalog_model_specs(&settings);
        let entry = codex_catalog_model_entry(
            &load_codex_model_catalog_template().unwrap(),
            &specs[0],
            0,
            128000,
        );
        assert_eq!(entry["context_window"], 872000);
        assert_eq!(entry["supports_parallel_tool_calls"], true);
        assert_eq!(entry["input_modalities"], json!(["text", "image"]));
        assert_eq!(entry["default_reasoning_level"], "ultra");
        let levels = entry["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["effort"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(levels, ["low", "high", "ultra"]);
        assert!(entry.get("base_instructions").is_some());
        assert!(entry.get("supports_reasoning_summaries").is_some());
    }

    #[test]
    fn audio_is_limited_to_astra_63_on_native_responses() {
        for (model, endpoints, audio) in [
            ("gpt-6.3-astra", json!(["/responses"]), true),
            (
                "GPT-6.3-ASTRA",
                json!(["/chat/completions", " /V1/RESPONSES/?api=1 "]),
                true,
            ),
            ("gpt-6.3-astra", json!(["/chat/completions"]), false),
            ("gpt-6.3-astra", json!(["ws:/responses"]), false),
            ("gpt-6.3-astra", Value::Null, false),
            ("gpt-6.3-astra-preview", json!(["/responses"]), false),
            ("gpt-6.2-astra", json!(["/responses"]), false),
            ("gpt-6.2-sol", json!(["/responses"]), false),
            ("gemini-4-neon", json!(["/chat/completions"]), false),
        ] {
            let row = json!({"supportedEndpoints":endpoints, "inputModalities":["text", "audio", "video"]});
            let expected = if audio {
                vec!["text", "audio"]
            } else {
                vec!["text"]
            };
            assert_eq!(
                codex_catalog_input_modalities(model, &row),
                expected,
                "{model} {endpoints}"
            );
        }
    }

    #[test]
    fn generated_chat_catalog_excludes_decisions_even_when_enabled() {
        let settings = json!({"modelCatalog":{"models":[
            {"model":"legacy-chat"},
            {"model":"decision-typed","enabled":true,"modelType":"decisions","supportedEndpoints":["/responses"]},
            {"model":"decision-legacy","enabled":true,"supportedEndpoints":["/v1/systemone"]},
            {"model":"decision-malformed","enabled":true,"modelType":"chat","supportedEndpoints":[" /V1/SYSTEMONE/?v=1 ","/responses"]}
        ]}});
        let catalog = codex_model_catalog_from_settings(&settings, "")
            .unwrap()
            .unwrap();
        assert_eq!(catalog["models"].as_array().unwrap().len(), 1);
        assert_eq!(catalog["models"][0]["slug"], "legacy-chat");
    }

    #[test]
    fn enabled_available_models_from_any_vendor_are_published_without_mutating_saved_rows() {
        let settings = json!({"modelCatalog": {"models": [
            {"model": "gpt-6-astra"}, {"model": "future-vendor/model"},
            {"model": "GPT-6-LUNA"}, {"model": "gpt-6-disabled", "enabled": false},
            {"model": ""}, {"model": "not-available", "available": false},
            {"model": "gemini-future"}, {"model": "GEMINI-FUTURE"}
        ]}});
        let specs = codex_catalog_model_specs(&settings);
        assert_eq!(
            specs
                .iter()
                .map(|spec| spec.model.as_str())
                .collect::<Vec<_>>(),
            [
                "gpt-6-astra",
                "future-vendor/model",
                "GPT-6-LUNA",
                "gemini-future"
            ]
        );
        assert_eq!(
            settings["modelCatalog"]["models"].as_array().unwrap().len(),
            8
        );
    }

    #[test]
    fn non_reasoning_and_future_model_catalogs_do_not_inherit_gpt_efforts() {
        let settings = json!({"modelCatalog": {"models": [
            {"model": "future/text-only", "inputModalities": ["text"], "supportsParallelToolCalls": false,
             "reasoningLevels": ["high", "ultra"], "supportedReasoningLevels": []},
            {"model": "gemini-future", "reasoningLevels": ["low", "high", "ultra"], "supportedReasoningLevels": ["low", "high"],
             "defaultReasoningLevel": "ultra", "contextWindow": 936000}
        ]}});
        let catalog = codex_model_catalog_from_settings(&settings, "")
            .unwrap()
            .unwrap();
        let first = &catalog["models"][0];
        assert_eq!(first["input_modalities"], json!(["text"]));
        assert_eq!(first["supports_parallel_tool_calls"], false);
        assert_eq!(first["default_reasoning_level"], "none");
        assert_eq!(
            first["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(first["supports_reasoning_summaries"], false);
        let second = &catalog["models"][1];
        assert_eq!(second["context_window"], 936000);
        assert_eq!(second["default_reasoning_level"], "ultra");
        assert_eq!(
            second["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            settings["modelCatalog"]["models"][0]["reasoningLevels"],
            json!(["high", "ultra"])
        );
    }

    #[test]
    fn catalog_keeps_input_and_total_context_limits_distinct() {
        let settings = json!({"modelCatalog":{"models":[{
            "model":"grok-4.7", "contextWindow":372000, "maxContextWindow":500000
        }]}});
        let catalog = codex_model_catalog_from_settings(&settings, "")
            .unwrap()
            .unwrap();
        assert_eq!(catalog["models"][0]["context_window"], 372000);
        assert_eq!(catalog["models"][0]["max_context_window"], 500000);
        assert_eq!(catalog["models"][0]["effective_context_window_percent"], 95);
    }

    #[test]
    fn catalog_reserves_output_space_without_raising_a_smaller_input_limit() {
        let settings = json!({"modelCatalog":{"models":[
            {"model":"gpt-6-astra", "contextWindow":1050000, "maxContextWindow":1050000, "maxOutputTokens":128000},
            {"model":"gpt-6.2-astra", "contextWindow":1050000, "maxContextWindow":1050000, "maxOutputTokens":128000},
            {"model":"gpt-6.2-sol", "contextWindow":1050000, "maxContextWindow":1050000, "maxOutputTokens":128000},
            {"model":"gpt-6.3-astra", "contextWindow":1050000, "maxContextWindow":1050000, "maxOutputTokens":128000},
            {"model":"gpt-6-luna", "contextWindow":872000, "maxContextWindow":1000000, "maxOutputTokens":128000},
            {"model":"smaller-prompt-limit", "contextWindow":800000, "maxContextWindow":1000000, "maxOutputTokens":128000},
            {"model":"missing-total", "contextWindow":32000, "maxOutputTokens":4096},
            {"model":"inconsistent-limits", "contextWindow":24000, "maxContextWindow":32000, "maxOutputTokens":64000}
        ]}});
        let catalog = codex_model_catalog_from_settings(&settings, "")
            .unwrap()
            .unwrap();
        let models = catalog["models"].as_array().unwrap();
        for (entry, (input, total)) in models.iter().zip([
            (922_000, 1_050_000),
            (922_000, 1_050_000),
            (922_000, 1_050_000),
            (922_000, 1_050_000),
            (872_000, 1_000_000),
            (800_000, 1_000_000),
            (32_000, 32_000),
            (24_000, 32_000),
        ]) {
            assert_eq!(entry["context_window"], input, "{}", entry["slug"]);
            assert_eq!(entry["max_context_window"], total, "{}", entry["slug"]);
        }
        assert_eq!(models.len(), 8);
    }

    #[test]
    fn ultra_is_always_exposed_even_for_legacy_disabled_settings() {
        let models = json!([
            {"model":"reasoning", "reasoningLevels":["low","high"], "supportedReasoningLevels":["low","high","max"]},
            {"model":"none-only", "supportedReasoningLevels":["none"]},
            {"model":"disabled", "enabled":false, "supportedReasoningLevels":["high"]}
        ]);
        for enabled in [false, true] {
            let settings = json!({
                "enableUltraReasoning":enabled,
                "modelCatalog":{"models":models}
            });
            let before = settings.clone();
            let catalog = codex_model_catalog_from_settings(&settings, "")
                .unwrap()
                .unwrap();
            let entries = catalog["models"].as_array().unwrap();
            assert_eq!(entries.len(), 2);
            let levels: Vec<_> = entries[0]["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|level| level["effort"].as_str().unwrap())
                .collect();
            assert_eq!(levels, vec!["low", "high", "max", "ultra"]);
            assert_eq!(
                entries[1]["supported_reasoning_levels"][0]["effort"],
                "none"
            );
            assert_eq!(
                entries[1]["supported_reasoning_levels"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(settings, before);
        }
    }

    #[test]
    fn ultra_reasoning_toggle_exposes_ultra_when_enabled() {
        let settings = json!({
            "enableUltraReasoning": true,
            "modelCatalog": {"models": [
                {"model": "gpt-6-astra", "supportedReasoningLevels": ["low", "high"]},
                {"model": "non-reasoning", "supportedReasoningLevels": []}
            ]}
        });
        let catalog = codex_model_catalog_from_settings(&settings, "")
            .unwrap()
            .unwrap();
        let astra = &catalog["models"][0];
        let efforts: Vec<&str> = astra["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["effort"].as_str())
            .collect();
        assert!(efforts.contains(&"ultra"));
        let non_reasoning = &catalog["models"][1];
        let non_efforts: Vec<&str> = non_reasoning["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["effort"].as_str())
            .collect();
        assert_eq!(non_efforts, vec!["none"]);
    }

    #[test]
    fn cached_model_template_loads_once_and_failed_loads_can_retry() {
        let cache = OnceCell::new();
        assert!(
            get_or_load_codex_model_catalog_template(&cache, || Err(AppError::Config(
                "temporary error".into()
            )))
            .is_err()
        );
        let template = load_codex_model_catalog_template_uncached().unwrap();
        assert_eq!(
            get_or_load_codex_model_catalog_template(&cache, || Ok(template.clone())).unwrap(),
            template
        );
        assert_eq!(
            get_or_load_codex_model_catalog_template(&cache, || panic!(
                "cached template must not reload"
            ))
            .unwrap(),
            template
        );
    }

    #[test]
    fn upstream_instruction_objects_are_unchanged_for_every_generated_model() {
        let template = load_codex_model_catalog_template_uncached().unwrap();
        for (model, profile) in [
            ("gpt-6-astra", "gpt-6-astra"),
            ("GPT-6-LUNA", "gpt-6-luna"),
            ("gpt-6-sol", "gpt-6-sol"),
            ("gpt-6.1-sol", "gpt-6.1-sol"),
            ("GPT-6.1-SOL", "gpt-6.1-sol"),
            ("gpt-6.1-terra", "gpt-6.1-terra"),
            ("GPT-6.1-TERRA", "gpt-6.1-terra"),
            ("gpt-6.2-astra", "gpt-6.2-astra"),
            ("GPT-6.2-SOL", "gpt-6.2-sol"),
            ("gpt-6.3-astra", "gpt-6.3-astra"),
            ("GPT-6.3-ASTRA", "gpt-6.3-astra"),
            ("gemini-3.8-flash", "gpt-6-astra"),
            ("grok-4.7", "gpt-6-astra"),
            ("gpt-5.5", "gpt-6-astra"),
            ("future-provider/model", "gpt-6-astra"),
        ] {
            let settings = json!({"modelCatalog":{"models":[{
                "model":model, "contextWindow":123456, "baseInstructions":"ignored legacy override",
                "inputModalities":["text"], "supportsParallelToolCalls":false
            }]}});
            let entry = &codex_model_catalog_from_settings(&settings, "")
                .unwrap()
                .unwrap()["models"][0];
            let upstream = &template.instructions[profile]["modelMessages"];
            assert_eq!(&entry["model_messages"], upstream, "{model}");
            assert_eq!(
                entry["base_instructions"], upstream["instructions_template"],
                "{model}"
            );
            assert_eq!(
                entry["base_instructions"].as_str().unwrap().ends_with('\n'),
                upstream["instructions_template"]
                    .as_str()
                    .unwrap()
                    .ends_with('\n'),
                "{model}"
            );
            assert_eq!(entry["slug"], model);
            assert_eq!(entry["context_window"], 123456);
            assert_eq!(entry["input_modalities"], json!(["text"]));
        }
        assert!(template.compatibility.get("slug").is_none());
        assert!(
            template.instructions[OPENAI_FALLBACK_PROFILE]["modelMessages"]
                ["instructions_template"]
                .as_str()
                .unwrap()
                .ends_with('\n')
        );
        assert_ne!(
            template.instructions["gpt-6.1-sol"]["modelMessages"]["instructions_template"],
            template.instructions[OPENAI_FALLBACK_PROFILE]["modelMessages"]
                ["instructions_template"]
        );
        for flag in [
            "supports_reasoning_summaries",
            "support_verbosity",
            "supports_image_detail_original",
            "supports_search_tool",
        ] {
            assert_eq!(template.compatibility[flag], false, "{flag}");
        }
    }

    #[test]
    fn pinned_openai_instruction_hashes_and_provenance_match() {
        use sha2::{Digest, Sha256};
        let snapshot: Value =
            serde_json::from_str(include_str!("resources/openai-codex-instructions.json")).unwrap();
        assert_eq!(
            snapshot["source"]["commit"],
            "1009efd55b938f3e7c7e04d2ca19e4e54b2d389d"
        );
        assert_eq!(snapshot["fallbackModel"], OPENAI_FALLBACK_PROFILE);
        for (slug, expected) in [
            (
                "gpt-6-astra",
                "4ddce5803b638f01342f657002289d1307634c677df840eeefdd4bc5b451276d",
            ),
            (
                "gpt-6-luna",
                "e52174f354e3970ad8de5935fff8d04ddf2890a35659283d163befb56490198c",
            ),
            (
                "gpt-6-sol",
                "a8567d97e0fb03f19942650430e0905fd2e092f102e8d98c03fc1b89995619c2",
            ),
            (
                "gpt-6.1-sol",
                "d12e6dbdfd4a4ddb26a1f6048b69a32b8b32f74e4add9791d1dff7f4cac0b032",
            ),
            (
                "gpt-6.1-terra",
                "4ddce5803b638f01342f657002289d1307634c677df840eeefdd4bc5b451276d",
            ),
            (
                "gpt-6.2-astra",
                "aa47d2dee261594c4944241b646088730d74d87afa4da8d2da0554540a5e7623",
            ),
            (
                "gpt-6.2-sol",
                "aa47d2dee261594c4944241b646088730d74d87afa4da8d2da0554540a5e7623",
            ),
            (
                "gpt-6.3-astra",
                "6e6fec53f844610a8e2283eb363f6796ac96ae04a6ac9cdbaab04edc1b968655",
            ),
        ] {
            let profile = &snapshot["models"][slug];
            let text = profile["modelMessages"]["instructions_template"]
                .as_str()
                .unwrap();
            assert_eq!(format!("{:x}", Sha256::digest(text.as_bytes())), expected);
            assert_eq!(profile["instructionsSha256"], expected);
            let canonical =
                crate::proxy::json_canonical::canonical_json_string(&profile["modelMessages"]);
            let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));
            assert_eq!(profile["modelMessagesSha256"], digest);
        }
    }

    #[test]
    fn undeclared_capabilities_are_not_borrowed_from_another_model() {
        let settings = json!({"modelCatalog": {"models": [{"model": "future-model"}]}});
        let catalog = codex_model_catalog_from_settings(&settings, "")
            .unwrap()
            .unwrap();
        let entry = &catalog["models"][0];
        assert_eq!(entry["input_modalities"], json!(["text"]));
        assert_eq!(entry["supports_parallel_tool_calls"], false);
        assert_eq!(entry["default_reasoning_level"], "none");
        assert_eq!(entry["apply_patch_tool_type"], "freeform");
        assert_eq!(entry["shell_type"], "shell_command");
    }

    #[test]
    #[ignore = "exports a catalog for opt-in installed-Codex contract checks"]
    fn export_catalog_compatibility_fixture() {
        let settings_path = std::env::var("ATLAS_CODEX_CATALOG_SETTINGS").unwrap();
        let output = std::env::var("ATLAS_CODEX_CATALOG_OUT").unwrap();
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(settings_path).unwrap()).unwrap();
        let catalog = codex_model_catalog_from_settings(&settings, "")
            .unwrap()
            .unwrap();
        fs::write(output, serde_json::to_string_pretty(&catalog).unwrap()).unwrap();
    }

    #[test]
    fn bounded_catalog_reads_reject_large_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("catalog.json");
        fs::write(&file, "{}").unwrap();
        assert_eq!(read_limited_string(&file, 2).unwrap(), "{}");
        assert!(read_limited_string(&file, 1).is_err());
    }

    #[test]
    fn persistent_reasoning_effort_gates_catalog_exposure_for_reasoning_models() {
        let models = json!([
            {"model": "gpt-6.3-astra", "supportedReasoningLevels": ["low", "medium", "high", "xhigh", "max"]},
            {"model": "gemini-4-carbon", "supportedReasoningLevels": ["low", "medium", "high"]},
            {"model": "non-reasoning", "supportedReasoningLevels": []}
        ]);
        for disabled_value in [json!(null), json!("off"), json!("unknown")] {
            let mut settings = json!({ "modelCatalog": { "models": models } });
            if !disabled_value.is_null() {
                settings["persistentReasoningEffort"] = disabled_value;
            }
            let catalog = codex_model_catalog_from_settings(&settings, "")
                .unwrap()
                .unwrap();
            for entry in catalog["models"].as_array().unwrap() {
                let efforts: Vec<&str> = entry["supported_reasoning_levels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|item| item["effort"].as_str())
                    .collect();
                assert!(!efforts.contains(&"persistent"), "{}", entry["slug"]);
            }
        }

        let enabled = json!({
            "persistentReasoningEffort": "high",
            "modelCatalog": { "models": models }
        });
        let catalog = codex_model_catalog_from_settings(&enabled, "")
            .unwrap()
            .unwrap();
        let entries = catalog["models"].as_array().unwrap();
        let astra_efforts: Vec<&str> = entries[0]["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["effort"].as_str())
            .collect();
        assert_eq!(
            astra_efforts,
            vec![
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent"
            ]
        );
        assert_eq!(entries[0]["default_reasoning_level"], "medium");
        let carbon_efforts: Vec<&str> = entries[1]["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["effort"].as_str())
            .collect();
        assert_eq!(
            carbon_efforts,
            vec!["low", "medium", "high", "ultra", "persistent"]
        );
        let non_efforts: Vec<&str> = entries[2]["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["effort"].as_str())
            .collect();
        assert_eq!(non_efforts, vec!["none"]);
    }

    #[test]
    fn ultra_reasoning_mapping_controls_catalog_exposure_and_multi_agent_effort() {
        let models = json!([
            {"model": "gpt-6.3-astra", "supportedReasoningLevels": ["low", "medium", "high", "xhigh", "max"]},
            {"model": "gemini-4-neon", "supportedReasoningLevels": ["low", "medium", "high", "xhigh"]},
            {"model": "gemini-4-carbon", "supportedReasoningLevels": ["low", "medium", "high"]},
            {"model": "non-reasoning", "supportedReasoningLevels": []}
        ]);

        let off_catalog = codex_model_catalog_from_settings(
            &json!({
                "ultraReasoningEffort": "off",
                "modelCatalog": { "models": models }
            }),
            "",
        )
        .unwrap()
        .unwrap();
        for entry in off_catalog["models"].as_array().unwrap() {
            let efforts: Vec<&str> = entry["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|item| item["effort"].as_str())
                .collect();
            assert!(!efforts.contains(&"ultra"), "{}", entry["slug"]);
            assert!(entry.get("multi_agent_reasoning_effort").is_none());
        }

        let max_catalog = codex_model_catalog_from_settings(
            &json!({
                "ultraReasoningEffort": "max",
                "modelCatalog": { "models": models }
            }),
            "",
        )
        .unwrap()
        .unwrap();
        let entries = max_catalog["models"].as_array().unwrap();
        assert_eq!(entries[0]["multi_agent_reasoning_effort"], "max");
        assert_eq!(entries[1]["multi_agent_reasoning_effort"], "xhigh");
        assert_eq!(entries[2]["multi_agent_reasoning_effort"], "high");
        assert!(entries[3].get("multi_agent_reasoning_effort").is_none());

        let medium_catalog = codex_model_catalog_from_settings(
            &json!({
                "ultraReasoningEffort": "medium",
                "modelCatalog": { "models": models }
            }),
            "",
        )
        .unwrap()
        .unwrap();
        let entries = medium_catalog["models"].as_array().unwrap();
        assert_eq!(entries[0]["multi_agent_reasoning_effort"], "medium");
        assert_eq!(entries[1]["multi_agent_reasoning_effort"], "medium");
        assert_eq!(entries[2]["multi_agent_reasoning_effort"], "medium");
    }
}
