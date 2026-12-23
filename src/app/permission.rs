//! Permission requests of the daemon. They are questions with fixed answers:
//! they share the pending map, the dock and the status changes, but the answer
//! goes to jcode instead of a waiting tool handler.

use std::collections::HashMap;
use std::sync::Arc;

use jcode_sdk::JcodeClient;
use jcode_sdk::api::PermissionDecision;
use serde_json::json;

use super::{ActiveRun, Inner, PendingQuestion, lock, question_payload};
use crate::types::SessionStatus;

const DECISIONS: [(&str, PermissionDecision); 3] = [
    ("Allow", PermissionDecision::Allow),
    ("Allow always", PermissionDecision::AllowAlways),
    ("Deny", PermissionDecision::Deny),
];

/// Where the answer to a permission request goes.
#[derive(Clone)]
pub(super) struct Permission {
    client: JcodeClient,
    /// The id jcode knows the request by.
    request_id: String,
}

impl Inner {
    pub(super) fn request_permission(
        &self,
        session_id: &str,
        client: &JcodeClient,
        request_id: &str,
        tool_name: &str,
        description: &str,
    ) {
        let pending = PendingQuestion {
            request_id: uuid::Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            session_ref: self.session_ref(session_id),
            image_png: None,
            question: format!("Allow {tool_name}?\n{description}"),
            options: Some(DECISIONS.map(|(label, _)| label.to_string()).into()),
            answer: Arc::default(),
            permission: Some(Permission {
                client: client.clone(),
                request_id: request_id.to_string(),
            }),
        };
        // An interrupt marks the run first and then withdraws what is open.
        let runs = lock(&self.runs);
        if !Self::takes_requests(&runs, session_id) {
            return;
        }
        let mut questions = lock(&self.pending);
        // The daemon may repeat an unanswered request.
        let repeated = questions.values().any(|other| {
            other.session_id == session_id
                && other
                    .permission
                    .as_ref()
                    .is_some_and(|permission| permission.request_id == request_id)
        });
        if repeated {
            return;
        }
        questions.insert(pending.request_id.clone(), pending.clone());
        drop(questions);
        self.show_permission(&pending);
    }

    fn takes_requests(runs: &HashMap<String, ActiveRun>, session_id: &str) -> bool {
        runs.get(session_id)
            .is_some_and(|run| !run.control.is_cancelled())
    }

    /// Call it with `runs` locked.
    fn show_permission(&self, pending: &PendingQuestion) {
        if let Err(error) = self.set_status(&pending.session_id, SessionStatus::WaitingForInput) {
            tracing::warn!(%error, "could not mark the Session as waiting for a permission");
        }
        let mut payload = question_payload(
            &pending.request_id,
            &pending.session_id,
            &pending.session_ref,
            &pending.question,
            pending.options.as_ref(),
        );
        payload["permission"] = json!(true);
        self.sink.emit("tool.question", payload);
    }

    /// Tell jcode the decision. If that fails the request is open again.
    pub(super) fn answer_permission(
        &self,
        pending: &PendingQuestion,
        permission: &Permission,
        answer: &str,
    ) -> Result<(), String> {
        let Some((_, decision)) = DECISIONS.iter().find(|(label, _)| *label == answer) else {
            return Err(format!("Not an answer to a permission request: {answer}"));
        };
        // Whoever removes it answers it: an interrupt can come at the same time.
        if lock(&self.pending).remove(&pending.request_id).is_none() {
            return Err(format!("Question already answered: {}", pending.request_id));
        }
        if let Err(error) = self.stop_waiting(pending) {
            tracing::warn!(%error, "could not mark the Session as running");
        }
        self.emit_answered(pending);
        let sent = permission.client.respond_to_permission(
            &pending.session_ref,
            &permission.request_id,
            *decision,
        );
        if let Err(error) = sent {
            let runs = lock(&self.runs);
            if Self::takes_requests(&runs, &pending.session_id) {
                lock(&self.pending).insert(pending.request_id.clone(), pending.clone());
                self.show_permission(pending);
            }
            return Err(format!("could not answer the permission request: {error}"));
        }
        Ok(())
    }

    /// Withdraw the permission requests of a turn that ends.
    pub(super) fn withdraw_permissions(&self, session_id: &str) {
        let withdrawn: Vec<_> = lock(&self.pending)
            .extract_if(|_, question| {
                question.session_id == session_id && question.permission.is_some()
            })
            .collect();
        for (_, question) in withdrawn {
            self.reject_pending_question(&question);
        }
    }
}
