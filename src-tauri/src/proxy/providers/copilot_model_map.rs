//! Model and automatic endpoint selection from the authenticated Copilot catalog.
use super::copilot_auth::CopilotModel;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopilotProtocol {
    Responses,
    Chat,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotTransport {
    pub protocol: CopilotProtocol,
    pub endpoint: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCopilotModel {
    pub id: String,
    pub vendor: String,
    pub transport: Option<CopilotTransport>,
    pub max_output_tokens: Option<u64>,
    pub supports_tool_calls: Option<bool>,
    pub supports_parallel_tool_calls: Option<bool>,
    pub reasoning_efforts: Option<Vec<String>>,
}

pub fn is_valid_model_id(model: &str) -> bool {
    let model = model.trim();
    !model.is_empty() && !model.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Only Grok's resolved outbound identity enables schema-guided tool repair.
pub(crate) fn is_grok_model(model: &str) -> bool {
    let model = model.rsplit('/').next().unwrap_or(model);
    model
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("grok-"))
}

pub fn is_selectable_model(model: &CopilotModel) -> bool {
    is_valid_model_id(&model.id)
        && model.model_picker_enabled
        && (model.model_type.is_empty() || model.model_type == "chat")
        && model.policy_state.as_deref() != Some("disabled")
        && transport_for(model).is_some()
}

/// Models shown in management include native decisions, not just chat choices.
pub fn is_manageable_model(model: &CopilotModel) -> bool {
    is_selectable_model(model)
        || (is_valid_model_id(&model.id)
            && model.model_type == "decisions"
            && model.policy_state.as_deref() != Some("disabled")
            && endpoint_transport(model, "/v1/systemone").is_some())
}

/// Saved catalogs predate type metadata. Keep those chat rows, but never expose
/// a native decision as chat, even when its type is missing or malformed.
pub(crate) fn is_saved_decision_model(row: &serde_json::Value) -> bool {
    row.get("modelType")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("decisions"))
        || row
            .get("supportedEndpoints")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|endpoints| {
                endpoints
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|endpoint| {
                        endpoint
                            .trim()
                            .split('?')
                            .next()
                            .unwrap_or("")
                            .trim_end_matches('/')
                            .eq_ignore_ascii_case("/v1/systemone")
                    })
            })
}

pub fn model_enabled_in_settings(settings: &serde_json::Value, model_id: &str) -> bool {
    !settings
        .pointer("/modelCatalog/models")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|rows| {
            rows.iter().any(|row| {
                row.get("model")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|id| id.eq_ignore_ascii_case(model_id))
                    && row.get("enabled").and_then(serde_json::Value::as_bool) == Some(false)
            })
        })
}

pub fn endpoint_transport(model: &CopilotModel, endpoint: &str) -> Option<&'static str> {
    let candidates: &[&str] = match endpoint {
        "/chat/completions" | "/v1/chat/completions" => {
            &["/chat/completions", "/v1/chat/completions"]
        }
        "/v1/systemone" => &["/v1/systemone"],
        "ws:/responses" => &["ws:/responses"],
        _ => return None,
    };
    candidates.iter().copied().find(|candidate| {
        model
            .supported_endpoints
            .iter()
            .any(|value| value == candidate)
    })
}

pub fn resolve_endpoint_model(
    model_id: &str,
    models: &[CopilotModel],
    endpoint: &str,
) -> Option<CopilotModel> {
    if !is_valid_model_id(model_id) {
        return None;
    }
    models
        .iter()
        .find(|model| {
            model.id.eq_ignore_ascii_case(model_id.trim())
                && model.policy_state.as_deref() != Some("disabled")
                && endpoint_transport(model, endpoint).is_some()
                && if endpoint == "/v1/systemone" {
                    model.model_type == "decisions"
                } else {
                    model.model_picker_enabled
                        && (model.model_type.is_empty() || model.model_type == "chat")
                }
        })
        .cloned()
}

pub fn resolve_model(client_id: &str, models: &[CopilotModel]) -> Option<ResolvedCopilotModel> {
    if !is_valid_model_id(client_id) {
        return None;
    }
    let model = models.iter().find(|model| {
        model.id.eq_ignore_ascii_case(client_id.trim()) && is_selectable_model(model)
    })?;
    Some(ResolvedCopilotModel {
        id: model.id.clone(),
        vendor: model.vendor.clone(),
        transport: transport_for(model),
        max_output_tokens: model.max_output_tokens,
        supports_tool_calls: model.supports_tool_calls,
        supports_parallel_tool_calls: model.supports_parallel_tool_calls,
        reasoning_efforts: model.reasoning_efforts.clone(),
    })
}

pub(crate) fn transport_for(model: &CopilotModel) -> Option<CopilotTransport> {
    let supported = |expected: &[&str]| {
        model.supported_endpoints.iter().find_map(|endpoint| {
            let endpoint = endpoint.trim();
            let path = endpoint
                .split_once('?')
                .map_or(endpoint, |(path, _)| path)
                .trim_end_matches('/');
            expected
                .iter()
                .any(|candidate| path.eq_ignore_ascii_case(candidate))
                .then(|| path.to_string())
        })
    };

    let protocols = [CopilotProtocol::Responses, CopilotProtocol::Chat];
    protocols.iter().find_map(|&protocol| {
        let paths: &[&str] = match protocol {
            CopilotProtocol::Responses => &["/responses", "/v1/responses"],
            CopilotProtocol::Chat => &["/chat/completions", "/v1/chat/completions"],
        };
        supported(paths).map(|endpoint| CopilotTransport { protocol, endpoint })
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    fn model(id: &str, endpoints: &[&str]) -> CopilotModel {
        CopilotModel {
            id: id.into(),
            name: id.into(),
            vendor: "OpenAI".into(),
            model_picker_enabled: true,
            supported_endpoints: endpoints.iter().map(|value| value.to_string()).collect(),
            ..Default::default()
        }
    }
    #[test]
    fn decision_management_keeps_hidden_systemone_separate_from_chat() {
        let mut decision = model("microsoft-decision-1", &["/v1/systemone"]);
        decision.model_type = "decisions".into();
        decision.model_picker_enabled = false;
        assert!(is_manageable_model(&decision));
        assert!(!is_selectable_model(&decision));
        assert!(resolve_model(&decision.id, &[decision.clone()]).is_none());
        assert!(
            resolve_endpoint_model(&decision.id, &[decision.clone()], "/v1/systemone").is_some()
        );
        let mut blocked = decision.clone();
        blocked.policy_state = Some("disabled".into());
        let mut hidden = model("hidden", &["/responses"]);
        hidden.model_picker_enabled = false;
        let mut embedding = model("embedding", &["/responses"]);
        embedding.model_type = "embeddings".into();
        let mut unsupported = decision.clone();
        unsupported.supported_endpoints = vec!["/responses".into()];
        let mut invalid = decision;
        invalid.id = "bad id".into();
        for model in [blocked, hidden, embedding, unsupported, invalid] {
            assert!(!is_manageable_model(&model), "{}", model.id);
        }
        assert!(is_manageable_model(&model("chat", &["/responses"])));
    }

    #[test]
    fn selects_any_advertised_chat_model_and_automatically_chooses_its_protocol() {
        let models = vec![
            model("gpt-test", &["/responses", "/chat/completions"]),
            model("grok-4.7", &["/responses"]),
            model("gemini-3.8-flash", &["/chat/completions"]),
            model(
                "future-vendor/new-model",
                &["/chat/completions", "/responses"],
            ),
        ];
        let resolved = resolve_model("GPT-TEST", &models).unwrap();
        assert_eq!(resolved.id, "gpt-test");
        assert_eq!(
            resolved.transport.unwrap().protocol,
            CopilotProtocol::Responses
        );
        assert!(resolve_model("gpt-missing", &models).is_none());
        assert_eq!(
            resolve_model("gemini-3.8-flash", &models)
                .unwrap()
                .transport
                .unwrap()
                .protocol,
            CopilotProtocol::Chat
        );
        for id in ["grok-4.7", "future-vendor/new-model"] {
            assert_eq!(
                resolve_model(id, &models)
                    .unwrap()
                    .transport
                    .unwrap()
                    .protocol,
                CopilotProtocol::Responses
            );
        }
    }

    #[test]
    fn excludes_hidden_blocked_non_chat_and_unknown_protocol_models() {
        let mut hidden = model("hidden", &["/responses"]);
        hidden.model_picker_enabled = false;
        let mut blocked = model("blocked", &["/responses"]);
        blocked.policy_state = Some("disabled".into());
        let mut embedding = model("embedding", &["/responses"]);
        embedding.model_type = "embeddings".into();
        let unsupported = model("new-wire-format", &["/messages"]);
        let models = vec![hidden, blocked, embedding, unsupported];
        for model in &models {
            assert!(!is_selectable_model(model));
            assert!(resolve_model(&model.id, &models).is_none());
        }
        for id in ["", "   ", "bad\nid", "bad id"] {
            assert!(!is_valid_model_id(id));
        }
    }

    #[test]
    fn normalizes_advertised_paths_without_accepting_external_urls_or_websockets() {
        let model = model(
            "future",
            &[
                "ws:/responses",
                "https://example.com/responses",
                " /V1/RESPONSES/?version=1 ",
            ],
        );
        assert_eq!(transport_for(&model).unwrap().endpoint, "/V1/RESPONSES");
    }

    #[test]
    fn protocol_selection_matches_the_renderer_contract() {
        let cases: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/copilot-endpoint-cases.json"
        ))
        .unwrap();
        for case in cases.as_array().unwrap() {
            let endpoints: Vec<_> = case["endpoints"]
                .as_array()
                .unwrap()
                .iter()
                .map(|endpoint| endpoint.as_str().unwrap())
                .collect();
            let formats = case["formats"].as_array().unwrap();
            let expected = if formats.iter().any(|format| format == "openai_responses") {
                Some(CopilotProtocol::Responses)
            } else if formats.iter().any(|format| format == "openai_chat") {
                Some(CopilotProtocol::Chat)
            } else {
                None
            };
            assert_eq!(
                transport_for(&model("future-model", &endpoints))
                    .map(|transport| transport.protocol),
                expected,
                "{}",
                case["name"]
            );
        }
    }

    #[test]
    fn scopes_tool_integer_repair_to_grok_model_ids() {
        assert!(is_grok_model("grok-4.7"));
        assert!(is_grok_model("xai/GROK-4.7"));
        assert!(!is_grok_model("gpt-6-astra"));
        assert!(!is_grok_model("gemini-3.8-flash"));
        assert!(!is_grok_model("grokish-4.7"));
    }
}
