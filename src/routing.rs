//! Jev model routing (PR10, ADR-0023): one typed classification at skill-run
//! start picks the run's model from the configured candidates, through the
//! user's existing `OpenRouter` key. No routing key or no candidates means no
//! routing; a routing failure never blocks the run — the default model stays.
//!
//! Cost note: every classification is one paid `OpenRouter` call (fractions of
//! a cent). EHT never invokes it in tests, and it is inert unless the user
//! configures `routing.candidates` and provides `OPENROUTER_API_KEY`.

use serde_json::{Value, json};
use std::io::Write as _;
use std::process::{Command, Stdio};

/// One routing decision: the model Jev picked, verbatim from `candidates`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutingDecision {
    /// The chosen model id.
    pub model: String,
    /// Jev's one-line reason, for the transcript.
    pub reason: String,
}

/// The `OpenRouter` chat-completions endpoint Jev answers through.
const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
/// The decision model. Typesafe's Jev is trained for exactly this shape.
pub const DEFAULT_JEV_MODEL: &str = "typesafe/jev-1.13";

/// The structured-output schema the decision must satisfy: one of the
/// candidates, verbatim, plus a short reason.
#[must_use]
pub fn decision_schema(candidates: &[String]) -> Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "model_routing",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "model": {
                        "type": "string",
                        "enum": candidates,
                        "description": "One of the candidate model ids, verbatim",
                    },
                    "reason": {
                        "type": "string",
                        "description": "One short line: why this model fits the task",
                    },
                },
                "required": ["model", "reason"],
                "additionalProperties": false,
            },
        },
    })
}

/// The classification prompt: the task plus the candidate descriptions.
#[must_use]
pub fn decision_prompt(task: &str, candidates: &[String]) -> String {
    format!(
        "Pick the best model for this coding task. Candidates: {}. \
         Prefer the cheapest model that can do the task well.\n\nTask:\n{}",
        candidates.join(", "),
        task.chars().take(4096).collect::<String>()
    )
}

/// Parse Jev's structured reply; the model must be one of the candidates.
///
/// # Errors
///
/// Returns an error for malformed JSON or a model outside `candidates`.
pub fn parse_decision(content: &str, candidates: &[String]) -> Result<RoutingDecision, String> {
    let value: Value = serde_json::from_str(content)
        .map_err(|e| format!("routing: invalid decision JSON: {e}"))?;
    let model = value
        .get("model")
        .and_then(Value::as_str)
        .ok_or("routing: decision has no model")?;
    if !candidates.iter().any(|candidate| candidate == model) {
        return Err(format!(
            "routing: decision model {model} is not a candidate"
        ));
    }
    let reason = value
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(240)
        .collect();
    Ok(RoutingDecision {
        model: model.to_string(),
        reason,
    })
}

/// One `OpenRouter` round trip against `url` (the constant in production, a
/// loopback server in tests).
///
/// # Errors
///
/// Returns an error for transport failures, non-200 replies, malformed
/// responses, or decisions outside the candidate set.
pub fn decide_on(
    url: &str,
    api_key: &str,
    jev_model: &str,
    task: &str,
    candidates: &[String],
    count: &dyn Fn(u64),
) -> Result<RoutingDecision, String> {
    let body = json!({
        "model": jev_model,
        "messages": [{"role": "user", "content": decision_prompt(task, candidates)}],
        "response_format": decision_schema(candidates),
    });
    // No TLS stack in the dependency tree: the one-shot classification goes
    // through the system curl, exactly like the Alloy jar download. The key
    // travels in a stdin-fed curl config, never in the process arguments.
    let curl_config = format!(
        "header = \"Authorization: Bearer {api_key}\"\nheader = \"Content-Type: application/json\"\ndata = \"{}\"\nurl = \"{url}\"\n",
        body.to_string().replace('\\', "\\\\").replace('"', "\\\"")
    );
    let mut child = Command::new("curl")
        .args(["-fsS", "--max-time", "30", "-X", "POST", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("routing: could not spawn curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        // EPIPE means curl already exited; the exit status says more.
        let _ = stdin.write_all(curl_config.as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("routing: could not wait for curl: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "routing: `OpenRouter` call failed: {}",
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(200)
                .collect::<String>()
        ));
    }
    let reply: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("routing: unreadable `OpenRouter` reply: {e}"))?;
    // Paid for, whatever the decision turns out to be worth.
    let used = ["/usage/prompt_tokens", "/usage/completion_tokens"]
        .iter()
        .filter_map(|field| reply.pointer(field).and_then(Value::as_u64))
        .fold(0, u64::saturating_add);
    count(used);
    let content = reply
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .ok_or("routing: `OpenRouter` reply has no content")?;
    parse_decision(content, candidates)
}

/// Classify `task` once and return the routed model. Called at most once per
/// skill run, before its first prompt.
///
/// # Errors
///
/// Returns an error for transport or decision failures; the caller falls
/// back to the session default and never blocks the run on this.
pub fn decide(
    api_key: &str,
    jev_model: &str,
    task: &str,
    candidates: &[String],
    count: &dyn Fn(u64),
) -> Result<RoutingDecision, String> {
    // `EHT_OPENROUTER_URL` redirects the endpoint, for tests and proxies.
    let url = std::env::var("EHT_OPENROUTER_URL")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OPENROUTER_URL.to_string());
    decide_on(&url, api_key, jev_model, task, candidates, count)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn candidates() -> Vec<String> {
        vec!["cheap".to_string(), "strong".to_string()]
    }

    #[test]
    fn schema_constrains_the_model_to_the_candidates() {
        let schema = decision_schema(&candidates());
        let models = schema.pointer("/json_schema/schema/properties/model/enum/1");
        assert_eq!(models, Some(&json!("strong")));
    }

    #[test]
    fn parse_accepts_a_candidate_verbatim() {
        let decision =
            parse_decision(r#"{"model":"strong","reason":"hard task"}"#, &candidates()).unwrap();
        assert_eq!(decision.model, "strong");
        assert_eq!(decision.reason, "hard task");
    }

    #[test]
    fn parse_rejects_a_model_outside_the_candidates() {
        let error = parse_decision(r#"{"model":"other","reason":"x"}"#, &candidates()).unwrap_err();
        assert!(error.contains("not a candidate"), "{error}");
    }

    #[test]
    fn parse_rejects_malformed_json() {
        assert!(parse_decision("nope", &candidates()).is_err());
    }

    #[test]
    fn decide_round_trips_through_the_openrouter_shape() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 16384];
            let read = stream.read(&mut buffer).unwrap();
            // The curl stdin-config escaping must survive as valid JSON: the
            // body after the blank line parses with the task in it.
            let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
            let body_start = request.find("\r\n\r\n").expect("headers end");
            let posted: serde_json::Value =
                serde_json::from_str(&request[body_start + 4..]).expect("valid JSON body");
            assert_eq!(posted["model"], "typesafe/jev-1.13");
            assert!(
                posted["messages"][0]["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("fix a typo")),
                "{posted}"
            );
            let body = r#"{"choices":[{"message":{"content":"{\"model\":\"cheap\",\"reason\":\"simple\"}"}}],"usage":{"prompt_tokens":90,"completion_tokens":10}}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let url = format!("http://{address}");
        let used = std::cell::Cell::new(0);
        let decision = decide_on(
            &url,
            "key",
            "typesafe/jev-1.13",
            "fix a typo",
            &candidates(),
            &|tokens| used.set(tokens),
        )
        .unwrap();
        assert_eq!(used.get(), 100);
        assert_eq!(decision.model, "cheap");
        server.join().unwrap();
    }
}
