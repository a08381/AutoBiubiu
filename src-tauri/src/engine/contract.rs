use super::*;

pub(super) fn ipc_contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!("../../ipc-contract.json"))
            .expect("IPC contract must be valid JSON")
    })
}

fn contract_type_matches(value: &Value, expected: &Value) -> bool {
    let matches = |kind: &str| match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        "null" => value.is_null(),
        _ => false,
    };
    expected.as_str().is_some_and(matches)
        || expected
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind.as_str().is_some_and(matches)))
}

pub(super) fn contract_valid(value: &Value, schema: &Value) -> bool {
    if schema
        .get("type")
        .is_some_and(|kind| !contract_type_matches(value, kind))
    {
        return false;
    }
    if schema
        .get("const")
        .is_some_and(|expected| value != expected)
    {
        return false;
    }
    if schema
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|values| !values.contains(value))
    {
        return false;
    }
    if schema
        .get("minimum")
        .and_then(Value::as_f64)
        .is_some_and(|minimum| value.as_f64().is_some_and(|number| number < minimum))
        || schema
            .get("maximum")
            .and_then(Value::as_f64)
            .is_some_and(|maximum| value.as_f64().is_some_and(|number| number > maximum))
        || schema
            .get("minLength")
            .and_then(Value::as_u64)
            .is_some_and(|minimum| {
                value
                    .as_str()
                    .is_some_and(|text| text.chars().count() < minimum as usize)
            })
        || schema
            .get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|minimum| {
                value
                    .as_array()
                    .is_some_and(|items| items.len() < minimum as usize)
            })
        || schema
            .get("maxItems")
            .and_then(Value::as_u64)
            .is_some_and(|maximum| {
                value
                    .as_array()
                    .is_some_and(|items| items.len() > maximum as usize)
            })
    {
        return false;
    }
    if let Some(object) = value.as_object() {
        if schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| {
                required
                    .iter()
                    .any(|key| key.as_str().is_some_and(|key| !object.contains_key(key)))
            })
        {
            return false;
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            if schema.get("additionalProperties") == Some(&Value::Bool(false))
                && object.keys().any(|key| !properties.contains_key(key))
            {
                return false;
            }
            if object.iter().any(|(key, value)| {
                properties
                    .get(key)
                    .is_some_and(|property| !contract_valid(value, property))
            }) {
                return false;
            }
        }
    }
    if let (Some(items), Some(item_schema)) = (value.as_array(), schema.get("items")) {
        if items.iter().any(|item| !contract_valid(item, item_schema)) {
            return false;
        }
    }
    true
}

pub(super) fn validate_dispatch_contract(action: &str, payload: &Value) -> Result<(), String> {
    if !crate::ipc::ENGINE_ACTIONS.contains(&action)
        && !crate::ipc::SERVICE_ACTIONS.contains(&action)
    {
        return Err("操作不存在".to_owned());
    }
    let schema = ipc_contract()
        .get(action)
        .ok_or_else(|| "操作不存在".to_owned())?;
    if !contract_valid(payload, schema) {
        return Err("请求参数不符合 IPC 操作约定".to_owned());
    }
    Ok(())
}
