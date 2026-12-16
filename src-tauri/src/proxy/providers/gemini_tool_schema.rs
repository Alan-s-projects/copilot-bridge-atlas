use serde_json::{json, Value};

/// Normalize schema nodes only. Property names, defaults, examples and enum
/// literals are user data and can themselves contain JSON Schema keywords.
pub(super) fn normalize(schema: &mut Value) {
    let Some(node) = schema.as_object_mut() else {
        return;
    };
    // Gemini rejects `items` alongside `$ref`. An empty schema adds no constraint.
    if node.get("$ref").is_some_and(Value::is_string)
        && node
            .get("items")
            .and_then(Value::as_object)
            .is_some_and(|items| items.is_empty())
    {
        node.remove("items");
    }
    for key in [
        "properties",
        "patternProperties",
        "$defs",
        "definitions",
        "dependentSchemas",
    ] {
        if let Some(children) = node.get_mut(key).and_then(Value::as_object_mut) {
            children.values_mut().for_each(normalize);
        }
    }
    for key in ["anyOf", "allOf", "oneOf", "prefixItems"] {
        if let Some(children) = node.get_mut(key).and_then(Value::as_array_mut) {
            children.iter_mut().for_each(normalize);
        }
    }
    for key in [
        "items",
        "additionalProperties",
        "contains",
        "not",
        "if",
        "then",
        "else",
        "propertyNames",
    ] {
        if let Some(child) = node.get_mut(key) {
            normalize(child);
        }
    }
    if only_type_or_null(node.get("type"), "array") {
        if let (Some(values), Some(items)) = (
            node.get("enum").and_then(Value::as_array),
            node.get("items"),
        ) {
            let ty = items.get("type").and_then(Value::as_str);
            if !values.is_empty()
                && items.get("enum").is_none()
                && values.iter().all(|v| match ty {
                    Some("string") => v.is_string(),
                    Some("integer") => v.is_i64() || v.is_u64(),
                    Some("number") => v.is_number(),
                    Some("boolean") => v.is_boolean(),
                    _ => false,
                })
            {
                // Gemini can emit quoted numbers for a numeric enum. Encode a
                // numeric choice as equal inclusive bounds so tool calls keep
                // their JSON number type. Keep other item constraints intact.
                let numeric = matches!(ty, Some("integer" | "number"))
                    && items
                        .as_object()
                        .unwrap()
                        .keys()
                        .all(|k| matches!(k.as_str(), "type" | "description" | "title"));
                if numeric {
                    let alternatives = values
                        .iter()
                        .map(|value| {
                            let mut arm = items.clone();
                            arm["minimum"] = value.clone();
                            arm["maximum"] = value.clone();
                            arm
                        })
                        .collect::<Vec<_>>();
                    node["items"] = json!({"anyOf": alternatives});
                    node.remove("enum");
                } else {
                    node["items"]["enum"] = node.remove("enum").unwrap();
                }
            }
        }
    }

    // Distribute the shared object constraints across the alternatives. Each
    // arm already requires an object, so the parent type adds no restriction.
    // Leave unfamiliar constraints intact rather than dropping validation.
    if !node
        .keys()
        .all(|k| matches!(k.as_str(), "anyOf" | "type" | "properties" | "required"))
        || !only_type_or_null(node.get("type"), "object")
        || node
            .get("properties")
            .is_some_and(|p| !p.as_object().is_some_and(|m| m.is_empty()))
    {
        return;
    }
    let valid_required = |r: &Value| r.as_array().is_some_and(|a| a.iter().all(Value::is_string));
    if node.get("required").is_some_and(|r| !valid_required(r)) {
        return;
    }
    let required = node
        .get("required")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(arms) = node.get_mut("anyOf").and_then(Value::as_array_mut) else {
        return;
    };
    if arms.is_empty()
        || !arms.iter().all(|arm| {
            arm.get("type").and_then(Value::as_str) == Some("object")
                && arm.get("required").is_none_or(valid_required)
        })
    {
        return;
    }
    for arm in arms.iter_mut() {
        if !required.is_empty() {
            let fields = arm
                .as_object_mut()
                .unwrap()
                .entry("required")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .unwrap();
            for name in &required {
                if !fields.contains(name) {
                    fields.push(name.clone());
                }
            }
        }
    }
    node.remove("type");
    node.remove("properties");
    node.remove("required");
}

fn only_type_or_null(ty: Option<&Value>, expected: &str) -> bool {
    ty.is_some_and(|t| {
        t == expected
            || t.as_array().is_some_and(|types| {
                types.iter().any(|v| v == expected)
                    && types.iter().all(|v| v == expected || v == "null")
            })
    })
}

#[cfg(test)]
mod tests {
    use super::super::transform_codex_chat::responses_to_chat_completions;
    use super::*;

    #[test]
    fn gemini_removes_only_empty_items_next_to_a_reference() {
        let schema = json!({"type":"object","properties":{
            "names":{"type":"array","items":{"type":"string"}},
            "options":{"type":"object","properties":{
                "add":{"$ref":"#/properties/names","description":"Names to add","items":{}},
                "remove":{"$ref":"#/properties/names","items":{"type":"string"}},
                "other":{"type":"array","items":{}}
            }}
        }});
        for model in ["gemini-4-neon", "other"] {
            let body = responses_to_chat_completions(json!({"model":model,"input":"hi","tools":[
                {"type":"function","name":"sample","parameters":schema}
            ]}))
            .unwrap();
            let mut expected = schema.clone();
            if model == "gemini-4-neon" {
                expected["properties"]["options"]["properties"]["add"]
                    .as_object_mut()
                    .unwrap()
                    .remove("items");
            }
            assert_eq!(body["tools"][0]["function"]["parameters"], expected);
        }
    }

    #[test]
    fn gemini_keeps_branch_requirements_and_enum_values_in_nested_tools() {
        let branches = json!([
            {"type":"object","properties":{"label":{"type":"string"}},"required":["label"]},
            {"type":"object","properties":{"id":{"type":"integer"}}}
        ]);
        let schema = json!({"type":"object","properties":{
            "sizes":{"type":["array","null"],"items":{"type":"integer"},"enum":[1,2]},
            "filters":{"type":"array","items":{"type":["object","null"],"properties":{},
                "required":["kind"],"anyOf":branches}}
        }});
        for model in ["google/Gemini-4-neon", "other"] {
            let body = responses_to_chat_completions(json!({"model":model,"input":"hello","tools":[
                {"type":"namespace","name":"sample","tools":[{"type":"function","name":"lookup","parameters":schema}]}
            ]})).unwrap();
            let out = &body["tools"][0]["function"]["parameters"];
            if model == "other" {
                assert_eq!(out, &schema);
            } else {
                assert_eq!(
                    out.pointer("/properties/sizes/items/anyOf"),
                    Some(&json!([
                        {"type":"integer","minimum":1,"maximum":1},
                        {"type":"integer","minimum":2,"maximum":2}
                    ]))
                );
                assert!(out.pointer("/properties/sizes/enum").is_none());
                let items = &out["properties"]["filters"]["items"];
                assert_eq!(items.as_object().unwrap().len(), 1);
                assert_eq!(items["anyOf"][0]["required"], json!(["label", "kind"]));
                assert_eq!(items["anyOf"][1]["required"], json!(["kind"]));
            }
        }
    }

    #[test]
    fn leaves_literal_data_valid_array_enums_and_extra_constraints_intact() {
        for schema in [
            json!({"type":"array","items":{"type":"integer"},"enum":[[1],[2]]}),
            json!({"type":"object","additionalProperties":false,"anyOf":[{"type":"object"}]}),
            json!({"type":"object","anyOf":[{"type":["object","null"]}]}),
            json!({"default":{"type":"array","items":{"type":"integer"},"enum":[1,2]}}),
        ] {
            let mut out = schema.clone();
            normalize(&mut out);
            assert_eq!(out, schema);
        }
    }
}
