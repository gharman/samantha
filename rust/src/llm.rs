//! OpenAI Responses API client.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::util::clip;

pub(crate) struct Llm {
    agent: ureq::Agent,
    api_key: String,
    model: String,
    base_url: String,
    timeout: f64,
}

impl Llm {
    /// `timeout` in seconds; 0 means no limit.
    pub(crate) fn new(api_key: &str, model: &str, base_url: &str, timeout: f64) -> Self {
        let base_url = base_url.trim_end_matches('/').to_string();
        // The system's certificates, and the proxy variables. ureq would also send a
        // plain http:// request (a local model server) to HTTPS_PROXY.
        let set = |name: &&str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        let for_http = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"];
        let proxy = if base_url.starts_with("https:") || for_http.iter().any(set) {
            ureq::Proxy::try_from_env()
        } else {
            None
        };
        let tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(Arc::new(cryptography()))
            .build();
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(proxy)
            .tls_config(tls)
            .user_agent(concat!("samantha-rust/", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent();
        Self {
            agent,
            api_key: api_key.to_string(),
            model: model.to_string(),
            base_url,
            timeout,
        }
    }

    /// One JSON object, in the schema of the task.
    pub(crate) fn complete(&self, content: &str, signature: &str) -> Result<Value, String> {
        let mut body = json!({
            "model": self.model,
            "input": [{"role": "user", "content": content}],
            "instructions": "Return a single valid JSON object and no markdown.",
        });
        if signature == "cold_start" {
            body["text"] = json!({"format": cold_start_format()});
        } else if signature.starts_with("wake:") {
            body["text"] = json!({"format": wake_format()});
        }
        let text = self.respond(body)?;
        if let Ok(value) = serde_json::from_str(&text) {
            return Ok(value);
        }
        // Another server can ignore the schema and put text around the object.
        match (text.find('{'), text.rfind('}')) {
            (Some(start), Some(end)) if start < end => {
                serde_json::from_str(&text[start..=end]).map_err(|error| error.to_string())
            }
            _ => Ok(json!({"assessment": text, "answer": text, "actions": []})),
        }
    }

    /// Free text.
    pub(crate) fn chat(&self, content: &str) -> Result<String, String> {
        self.respond(json!({
            "model": self.model,
            "input": [{"role": "user", "content": content}],
            "instructions": "You are Samantha, the resident intelligence in this program. \
                Respond naturally and directly to the operator. You can have an \
                ordinary conversation as well as discuss the supplied project context.",
        }))
    }

    /// Plan runtime operations with a strict schema that has no place for code.
    pub(crate) fn plan_action(&self, content: &str) -> Result<Value, String> {
        let text = self.respond(json!({
            "model": self.model,
            "input": [{"role": "user", "content": content}],
            "instructions": "Plan a direct response or audited operations over the supplied \
                live runtime paths. Never invent a path or claim an operation succeeded.",
            "text": {"format": action_plan_format()},
        }))?;
        serde_json::from_str(&text).map_err(|error| error.to_string())
    }

    /// Check the key, the connection, and the model, without a token of usage.
    pub(crate) fn check(&self) -> Result<(), String> {
        let timeout = if self.timeout > 0.0 {
            self.timeout.min(30.0)
        } else {
            30.0
        };
        let request = self
            .agent
            .get(format!("{}/v1/models/{}", self.base_url, self.model))
            .config()
            .timeout_global(Some(Duration::from_secs_f64(timeout)))
            .build()
            .header("Authorization", format!("Bearer {}", self.api_key));
        read(request.call()).map(drop)
    }

    fn respond(&self, body: Value) -> Result<String, String> {
        let limit = Some(self.timeout).filter(|timeout| *timeout > 0.0);
        let request = self
            .agent
            .post(format!("{}/v1/responses", self.base_url))
            .config()
            .timeout_global(limit.map(Duration::from_secs_f64))
            .build()
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json");
        let text = read(request.send(body.to_string()))?;
        let payload = serde_json::from_str(&text)
            .map_err(|error| format!("OpenAI returned a response that is not JSON: {error}"))?;
        output_text(&payload)
    }
}

/// ring and not aws-lc: the build of aws-lc takes much longer, and it needs a C cross
/// compiler for a static musl program. rustls marks ring as deprecated because it has no
/// post-quantum key exchange.
#[allow(deprecated)]
fn cryptography() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

type Answer = Result<ureq::http::Response<ureq::Body>, ureq::Error>;

fn read(answer: Answer) -> Result<String, String> {
    let mut response = answer.map_err(|error| error.to_string())?;
    let status = response.status();
    let text = response
        .body_mut()
        .with_config()
        .limit(64 * 1024 * 1024)
        .lossy_utf8(true)
        .read_to_string()
        .map_err(|error| error.to_string())?;
    if status.is_client_error() || status.is_server_error() {
        return Err(format!(
            "OpenAI API returned HTTP {}: {}",
            status.as_u16(),
            error_detail(&text)
        ));
    }
    Ok(text)
}

fn error_detail(text: &str) -> String {
    let payload: Value = serde_json::from_str(text).unwrap_or_default();
    let message = match &payload {
        Value::Object(_) => payload["error"]["message"].as_str().unwrap_or_default(),
        _ => text,
    };
    match clip(message, 500) {
        "" => "request rejected".into(),
        message => message.into(),
    }
}

/// The text in the output items; reasoning and tool records have none.
fn output_text(payload: &Value) -> Result<String, String> {
    if let Some(text) = payload["output_text"]
        .as_str()
        .filter(|text| !text.is_empty())
    {
        return Ok(text.to_string());
    }
    let mut refusals = Vec::new();
    for item in payload["output"].as_array().into_iter().flatten() {
        for content in item["content"].as_array().into_iter().flatten() {
            if let Some(text) = content["text"].as_str().filter(|text| !text.is_empty()) {
                return Ok(text.to_string());
            }
            refusals.extend(content["refusal"].as_str());
        }
    }
    if !refusals.is_empty() {
        return Err(format!(
            "OpenAI refused the response: {}",
            refusals.join("; ")
        ));
    }
    let details = &payload["incomplete_details"];
    let suffix = if details.is_null() {
        String::new()
    } else {
        format!(": {details}")
    };
    Err(format!(
        "OpenAI response contained no text (status={}){suffix}",
        payload["status"].as_str().unwrap_or("unknown")
    ))
}

fn text_type() -> Value {
    json!({"type": "string"})
}

/// Strict mode wants every property in `required`.
fn strict_object(properties: Value) -> Value {
    let names: Vec<Value> = properties
        .as_object()
        .map(|fields| fields.keys().map(|name| json!(name)).collect())
        .unwrap_or_default();
    json!({
        "type": "object",
        "properties": properties,
        "required": names,
        "additionalProperties": false,
    })
}

fn format(name: &str, properties: Value) -> Value {
    json!({
        "type": "json_schema",
        "name": name,
        "strict": true,
        "schema": strict_object(properties),
    })
}

fn cold_start_format() -> Value {
    let mut properties = Map::new();
    properties.insert("summary".into(), text_type());
    for name in [
        "architecture",
        "goals",
        "watching",
        "knob_candidates",
        "protected",
        "ambiguities",
    ] {
        properties.insert(name.into(), json!({"type": "array", "items": text_type()}));
    }
    format("samantha_cold_start_analysis", Value::Object(properties))
}

fn wake_format() -> Value {
    let action = strict_object(json!({
        "type": {"type": "string", "enum": ["flag", "question", "proposal", "resolve"]},
        "flag_id": text_type(),
        "summary": text_type(),
        "evidence": text_type(),
        "prediction": text_type(),
    }));
    format(
        "samantha_wake",
        json!({
            "assessment": text_type(),
            "actions": {"type": "array", "items": action, "maxItems": 3},
        }),
    )
}

fn action_plan_format() -> Value {
    let lifetime = json!({
        "type": "string",
        "enum": ["temporary", "process", "until_failure", "contextual"],
    });
    let optional_text = json!({"type": ["string", "null"]});
    let operation = strict_object(json!({
        "op": {
            "type": "string",
            "enum": ["search", "inspect", "set", "call", "emit", "revert"],
        },
        "effect": {"type": "string", "enum": ["read", "write"]},
        "path": optional_text,
        "query": optional_text,
        "value_json": optional_text,
        "args_json": optional_text,
        "kwargs_json": optional_text,
        "lifetime": lifetime,
        "duration_s": {"type": ["number", "null"]},
        "reason": text_type(),
    }));
    format(
        "samantha_runtime_plan",
        json!({
            "intent": {"type": "string", "enum": ["converse", "inspect", "act"]},
            "reply": text_type(),
            "done": {"type": "boolean"},
            "lifetime": lifetime,
            "operations": {"type": "array", "items": operation, "maxItems": 12},
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::model::{Model, Reply};

    fn client(model: &Model) -> Llm {
        Llm::new("sk-test-key", "test-model", &model.url, 5.0)
    }

    #[test]
    fn requests_have_the_model_the_key_and_a_strict_schema() {
        let model = Model::start(|request| match request.kind.as_str() {
            "check" => Reply::Text("{}".into()),
            "chat" => Reply::Text("hello".into()),
            kind => Reply::Json(json!({ "kind": kind })),
        });
        let llm = client(&model);
        llm.check().unwrap();
        assert_eq!(llm.chat("hi"), Ok("hello".into()));
        assert_eq!(
            llm.complete("c", "cold_start"),
            Ok(json!({"kind": "cold_start"}))
        );
        assert_eq!(llm.complete("w", "wake:gap"), Ok(json!({"kind": "wake"})));
        assert_eq!(llm.plan_action("p"), Ok(json!({"kind": "plan"})));
        let requests = model.requests();
        assert_eq!(requests[0].path, "/v1/models/test-model");
        assert!(requests
            .iter()
            .all(|r| r.authorization == "Bearer sk-test-key"));
        let plan = &requests[4].body;
        assert_eq!(plan["model"], "test-model");
        assert_eq!(plan["input"], json!([{"role": "user", "content": "p"}]));
        let schema = &plan["text"]["format"];
        assert_eq!(
            (&schema["strict"], &schema["type"]),
            (&json!(true), &json!("json_schema"))
        );
        let operation = &schema["schema"]["properties"]["operations"]["items"];
        assert_eq!(operation["additionalProperties"], false);
        assert_eq!(
            operation["properties"]["op"]["enum"],
            json!(["search", "inspect", "set", "call", "emit", "revert"])
        );
        assert_eq!(
            operation["required"].as_array().unwrap().len(),
            operation["properties"].as_object().unwrap().len()
        );
    }

    #[test]
    fn errors_say_what_the_server_said() {
        let model = Model::start(|request| match request.kind.as_str() {
            "check" => Reply::Error(401, json!({"error": {"message": "bad key"}}).to_string()),
            "chat" => Reply::Error(500, "plain".into()),
            _ => Reply::Text("no object here".into()),
        });
        let llm = client(&model);
        let failed = |detail: &str| Some(format!("OpenAI API returned HTTP {detail}"));
        assert_eq!(llm.check().err(), failed("401: bad key"));
        assert_eq!(llm.chat("hi").err(), failed("500: plain"));
        assert!(llm.plan_action("p").is_err());
        assert_eq!(llm.complete("w", "wake:x").unwrap()["actions"], json!([]));
    }

    /// SAMANTHA_TEST_TLS=1 asks the real server with a key that it refuses: this needs
    /// the system certificates, and the proxy if there is one.
    #[test]
    fn a_real_server_refuses_a_wrong_key() {
        if std::env::var_os("SAMANTHA_TEST_TLS").is_some() {
            let base_url = crate::config::DEFAULT_BASE_URL;
            let error = Llm::new("sk-wrong", "gpt-5.6-terra", base_url, 20.0).check();
            assert!(error
                .unwrap_err()
                .starts_with("OpenAI API returned HTTP 401"));
        }
    }

    #[test]
    fn output_is_found_after_reasoning_and_refusals_are_errors() {
        let payload = json!({"output": [
            {"type": "reasoning", "summary": []},
            {"type": "message", "content": [{"type": "output_text", "text": "ok"}]},
        ]});
        assert_eq!(output_text(&payload), Ok("ok".into()));
        let refused = json!({"output": [{"content": [{"refusal": "no"}]}]});
        assert_eq!(
            output_text(&refused),
            Err("OpenAI refused the response: no".into())
        );
        let cut = json!({"status": "incomplete", "incomplete_details": {"reason": "x"}});
        assert_eq!(
            output_text(&cut),
            Err("OpenAI response contained no text (status=incomplete): {\"reason\":\"x\"}".into())
        );
    }
}
