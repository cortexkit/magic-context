use cortexkit_role_tool_display::{InvalidParams, ViewReadRequest};
use serde_json::Value;
use subc_protocol::Principal;

use crate::tool_views::read::ReadError;

pub(crate) struct Request {
    pub runner: String,
    pub session: String,
    pub ids: Vec<(String, i64)>,
}

impl Request {
    pub fn parse(arguments: Value) -> Result<Self, ReadError> {
        object(&arguments, "arguments", &["call", "ids"])?;
        object(
            &arguments["call"],
            "call",
            &["runner", "session", "call_key"],
        )?;
        let principal = &arguments["call"]["runner"];
        // Principal is itself extensible. Check the fields of the supplied
        // variant, rather than letting serde silently ignore foreign fields.
        let runner: Principal =
            serde_json::from_value(principal.clone()).map_err(|_| invalid("call.runner"))?;
        let encoded = serde_json::to_value(&runner).map_err(|_| invalid("call.runner"))?;
        if let (Some(raw), Some(known)) = (principal.as_object(), encoded.as_object()) {
            if let Some(key) = raw.keys().find(|key| !known.contains_key(*key)) {
                return Err(invalid(format!("call.runner.{key}")));
            }
        }
        for field in ["session", "call_key"] {
            if !arguments["call"][field].is_string() {
                return Err(invalid(format!("call.{field}")));
            }
        }
        let ids = arguments["ids"].as_array().ok_or_else(|| invalid("ids"))?;
        if let Some(index) = ids.iter().position(|id| !id.is_string()) {
            return Err(invalid(format!("ids[{index}]")));
        }
        let typed: ViewReadRequest =
            serde_json::from_value(arguments).map_err(|_| invalid("arguments"))?;
        typed.validate().map_err(ReadError::InvalidParams)?;
        subc_protocol::tool_call::validate_call_key(&typed.call.call_key)
            .map_err(|_| invalid("call.call_key"))?;
        let Principal::Reserved { module_id } = typed.call.runner else {
            return Err(ReadError::ScopeUnavailable);
        };
        if module_id.is_empty() {
            return Err(invalid("call.runner"));
        }
        let ids = typed
            .ids
            .into_iter()
            .enumerate()
            .map(|(index, id)| {
                let n = id
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0 && id.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or_else(|| invalid(format!("ids[{index}]")))?;
                Ok((id, n))
            })
            .collect::<Result<_, ReadError>>()?;
        Ok(Self {
            runner: module_id,
            session: typed.call.session,
            ids,
        })
    }
}

fn object(value: &Value, path: &str, members: &[&str]) -> Result<(), ReadError> {
    let fields = value.as_object().ok_or_else(|| invalid(path))?;
    if let Some(key) = fields.keys().find(|key| !members.contains(&key.as_str())) {
        return Err(invalid(if path == "arguments" {
            key.clone()
        } else {
            format!("{path}.{key}")
        }));
    }
    Ok(())
}

fn invalid(field: impl Into<String>) -> ReadError {
    ReadError::InvalidParams(InvalidParams::new(field))
}
