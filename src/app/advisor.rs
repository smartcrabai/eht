//! Says on screen that the advisor failed (ADR-0022): one line per Session,
//! again only when the model or the kind changes, or after a success.

use std::collections::HashMap;
use std::sync::Mutex;

use jcode_fallback::{RetryClass, classify_retryable, is_auth_failure};

use super::{Inner, lock};
use crate::models::ModelSpec;
use crate::subagent::SubagentOutcome;

/// Longest model spec the line repeats from the config.
const MAX_SPEC_CHARS: usize = 120;

/// By Session id, the model spec and kind of the failure last shown.
pub(super) type Failures = Mutex<HashMap<String, (String, &'static str)>>;

/// The kind of a failed advisor call. Only these words reach the screen: the
/// error itself can hold a provider's payload.
fn kind(error: &str) -> &'static str {
    if is_auth_failure(error) {
        return "authentication";
    }
    if error.contains("timed out") {
        return "timeout";
    }
    match classify_retryable(error) {
        Some(RetryClass::RateLimit) => "rate limit",
        Some(RetryClass::ModelMissing | RetryClass::ModelUnusable) => "model not available",
        // However jcode words it, it refused to put the child on the model.
        None | Some(RetryClass::ClientError) if error.contains("could not set the child model") => {
            "model not available"
        }
        _ => "other",
    }
}

impl Inner {
    /// The advisor's opinion, or `None` after saying why there is none.
    pub(super) fn report_advisor(
        &self,
        session_id: &str,
        session_ref: &str,
        spec: &ModelSpec,
        outcome: Result<SubagentOutcome, String>,
    ) -> Option<String> {
        let error = match outcome {
            Ok(outcome) if !outcome.cancelled && !outcome.text.trim().is_empty() => {
                lock(&self.advisor_failures).remove(session_id);
                return Some(outcome.text);
            }
            Ok(outcome) => outcome.failure.unwrap_or_default(),
            Err(error) => error,
        };
        let spec: String = crate::skills::clean(&spec.to_string())
            .chars()
            .take(MAX_SPEC_CHARS)
            .collect();
        let shown = (spec.clone(), kind(&error));
        let previous = lock(&self.advisor_failures).insert(session_id.to_string(), shown.clone());
        if previous.as_ref() != Some(&shown) {
            self.notice(session_ref, format!("Advisor {spec} failed: {}.", shown.1));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::kind;

    #[test]
    fn an_error_is_named_by_its_kind_alone() {
        let model = "eht_subagent: could not set the child model: ";
        for (error, expected) in [
            (
                format!("{model}Internal: unknown model x"),
                "model not available",
            ),
            (
                format!("{model}Internal: no route for x"),
                "model not available",
            ),
            (format!("{model}connection closed"), "other"),
            ("status: 401 Unauthorized".to_string(), "authentication"),
            ("status: 429 Too Many Requests".to_string(), "rate limit"),
            ("timed out".to_string(), "timeout"),
            ("Internal: something broke".to_string(), "other"),
            (String::new(), "other"),
        ] {
            assert_eq!(kind(&error), expected, "{error}");
        }
    }
}
