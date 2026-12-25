//! `/monitor`, the monitors in the status line, and their notifications on the
//! way into the Session (ADR-0034).

use std::fmt::Write as _;

use super::{Action, EntryKind, Model};
use crate::monitor::{Notification, View};

const USAGE: &str = "Usage: /monitor · /monitor stop <id> · /monitor stop all";

impl Model {
    /// The latest [`View`]s of the app.
    pub(crate) fn set_monitors(&mut self, monitors: Vec<View>) {
        if self.monitors != monitors {
            self.monitors = monitors;
            self.revision += 1;
        }
    }

    /// The Session that may take a notification now, as far as the UI knows:
    /// no turn, question, permission or waiting input.
    pub(crate) fn monitor_due(&self) -> Option<String> {
        let session = self.current()?;
        let waiting = self
            .monitors
            .iter()
            .any(|monitor| monitor.ready && monitor.session_id == session.id);
        (waiting
            && !self.quit
            && self.questions.is_empty()
            && !self.looping.turn_running()
            && self.is_free(&session.id))
        .then(|| session.id.clone())
    }

    /// Send `notification` as the Session's next input.
    pub(crate) fn send_notification(&mut self, notification: &Notification) -> Option<Action> {
        // It must not move a transcript the user is reading.
        let scroll = self.scroll;
        let action = self.send_input(&notification.text);
        self.scroll = scroll;
        if let Some(Action::Send { input_id, .. }) = &action {
            self.monitor_inputs.insert(input_id.clone());
        }
        action
    }

    /// Run `/monitor`.
    pub(crate) fn monitor_command(&mut self, arguments: &[&str]) -> Option<Action> {
        match arguments {
            [] => {
                let text = self.describe_monitors();
                let session_ref = self
                    .current()
                    .map_or_else(String::new, |session| session.native_ref.clone());
                self.push(&session_ref, EntryKind::Card, &text);
                self.scroll = None;
                None
            }
            // Also with none running: one may wait for its approval.
            ["stop", "all"] => Some(Action::MonitorStop(None)),
            ["stop", id] => {
                if self.monitors.iter().any(|monitor| monitor.id == *id) {
                    Some(Action::MonitorStop(Some((*id).to_string())))
                } else {
                    self.notice = Some(format!("No monitor {id} is running"));
                    None
                }
            }
            _ => {
                self.notice = Some(USAGE.to_string());
                None
            }
        }
    }

    fn describe_monitors(&self) -> String {
        if self.monitors.is_empty() {
            return "No monitor is running".to_string();
        }
        let mut text = "Monitors".to_string();
        for monitor in &self.monitors {
            let _ = write!(
                text,
                "\n{} · {} · {} min left · {} notifications left this hour, {} in all",
                monitor.id,
                monitor.description,
                monitor.minutes_left,
                monitor.hour_left,
                monitor.total_left,
            );
            if monitor.held_lines > 0 {
                let _ = write!(text, " · {} lines waiting", monitor.held_lines);
            }
            if monitor.exited {
                text.push_str(" · the command has ended");
            }
            let _ = write!(
                text,
                "\n  $ {}",
                crate::trust::printable(&monitor.command).replace("\\\\", "\\")
            );
        }
        text.push_str("\n/monitor stop <id> · /monitor stop all");
        text
    }

    /// The status line of the monitors, while any runs: the nearest deadline
    /// and the fewest notifications left.
    pub(crate) fn monitor_status(&self, narrow: bool) -> Option<String> {
        let minutes = self.monitors.iter().map(|m| m.minutes_left).min()?;
        let hour = self.monitors.iter().map(|m| m.hour_left).min()?;
        let total = self.monitors.iter().map(|m| m.total_left).min()?;
        let count = self.monitors.len();
        Some(match (narrow, count) {
            (true, 1) => format!("mon {minutes}m {hour}/h {total}"),
            (true, _) => format!("{count} mon {minutes}m {hour}/h {total}"),
            (false, 1) => format!("monitor {minutes}m · {hour}/h · {total} left"),
            (false, _) => format!("{count} monitors {minutes}m · {hour}/h · {total} left"),
        })
    }
}
