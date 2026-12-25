//! Inputs one Session has accepted but the model has not received yet.
//!
//! Every accepted input is in exactly one place: here, delivered, or returned
//! to the composer. Leaving the queue is the only way to become delivered or
//! returned, and each removal reports the ids it removed, so a caller cannot
//! deliver or return one input twice. `tests/formal/tui_session.qnt` models
//! the same transitions.

/// Where a queued input is on its way to the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// Only EHT knows it.
    Waiting,
    /// Part of the prompt of a turn whose message is not sent yet.
    Starting(u64),
    /// Handed to the running turn. `held` once the daemon confirmed it.
    Steered { held: bool },
}

/// Who made an input.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Origin {
    #[default]
    Typed,
    /// A repetition of `/loop`, which runs without some tools.
    Loop,
    /// A notification of this monitor: output of a command, not the user's.
    Monitor(String),
}

#[derive(Debug)]
struct Input {
    id: String,
    text: String,
    place: Place,
    origin: Origin,
}

impl Input {
    /// No other input starts with `/`: the composer runs it as a command.
    fn is_skill_call(&self) -> bool {
        crate::skills::invocation(&self.text).is_some()
    }

    /// Its turn holds nothing else.
    fn is_alone(&self) -> bool {
        self.origin != Origin::Typed || self.is_skill_call()
    }

    fn is_steered(&self) -> bool {
        matches!(self.place, Place::Steered { .. })
    }
}

/// The queue of one Session, in the order the user entered the inputs.
#[derive(Debug, Default)]
pub(crate) struct InputQueue(Vec<Input>);

impl InputQueue {
    #[cfg(test)]
    pub(crate) fn accept(&mut self, id: String, text: String) {
        self.accept_from(id, text, Origin::Typed);
    }

    pub(crate) fn accept_from(&mut self, id: String, text: String, origin: Origin) {
        let place = Place::Waiting;
        self.0.push(Input {
            id,
            text,
            place,
            origin,
        });
    }

    /// Whether the prompt of `turn` is a repetition.
    pub(crate) fn is_repetition(&self, turn: u64) -> bool {
        self.0
            .iter()
            .any(|input| input.origin == Origin::Loop && input.place == Place::Starting(turn))
    }

    /// The monitor whose notification the prompt of `turn` is.
    pub(crate) fn monitor_of(&self, turn: u64) -> Option<String> {
        self.0.iter().find_map(|input| match &input.origin {
            Origin::Monitor(id) if input.place == Place::Starting(turn) => Some(id.clone()),
            _ => None,
        })
    }

    /// Take the waiting notifications of `monitors`, which were stopped.
    pub(crate) fn take_monitors(&mut self, monitors: &[String]) -> Vec<String> {
        self.remove(|input| {
            input.place == Place::Waiting
                && matches!(&input.origin, Origin::Monitor(id) if monitors.contains(id))
        })
    }

    pub(crate) fn is_waiting(&self) -> bool {
        self.0.iter().any(|input| input.place == Place::Waiting)
    }

    /// Claim what waits as the prompt of `turn`. A skill call is a turn of its
    /// own, because its body goes with that one message, and so is a repetition
    /// of `/loop`, because its tools differ, and a notification of a monitor,
    /// which is not the user's.
    pub(crate) fn start(&mut self, turn: u64) -> Option<String> {
        let mut texts = Vec::new();
        for input in &mut self.0 {
            if input.place != Place::Waiting {
                continue;
            }
            let alone = input.is_alone();
            if alone && !texts.is_empty() {
                break;
            }
            input.place = Place::Starting(turn);
            texts.push(input.text.as_str());
            if alone {
                break;
            }
        }
        (!texts.is_empty()).then(|| texts.join("\n\n"))
    }

    /// Take the prompt of `turn`, which is not sent, to give it back.
    pub(crate) fn refuse(&mut self, turn: u64) -> Vec<String> {
        self.remove(|input| input.place == Place::Starting(turn))
    }

    /// `turn` could not start.
    pub(crate) fn unstart(&mut self, turn: u64) {
        for input in &mut self.0 {
            if input.place == Place::Starting(turn) {
                input.place = Place::Waiting;
            }
        }
    }

    /// The prompt of `turn` was sent.
    pub(crate) fn started(&mut self, turn: u64) -> Vec<String> {
        self.remove(|input| input.place == Place::Starting(turn))
    }

    /// Claim the oldest waiting input for the running turn. Claiming comes
    /// before sending, so its injection can never be reported unknown.
    /// A skill call or a repetition waits for a turn of its own, and so does
    /// what follows it.
    pub(crate) fn steer(&mut self) -> Option<(String, String)> {
        let input = self.0.iter_mut().find(|i| i.place == Place::Waiting)?;
        if input.is_alone() {
            return None;
        }
        input.place = Place::Steered { held: false };
        Some((input.id.clone(), input.text.clone()))
    }

    pub(crate) fn steered(&self) -> Vec<String> {
        let steered = self.0.iter().filter(|i| i.is_steered());
        steered.map(|input| input.id.clone()).collect()
    }

    /// The daemon does not hold these inputs any more, and never injected them.
    pub(crate) fn unsteer(&mut self, ids: &[String]) {
        for input in &mut self.0 {
            if input.is_steered() && ids.contains(&input.id) {
                input.place = Place::Waiting;
            }
        }
    }

    /// The model received these inputs.
    pub(crate) fn injected(&mut self, ids: &[String]) -> Vec<String> {
        self.remove(|input| ids.contains(&input.id))
    }

    /// Take the inputs only EHT knows, to give them back to the user.
    pub(crate) fn take_waiting(&mut self) -> Vec<String> {
        self.remove(|input| input.place == Place::Waiting)
    }

    /// The daemon accepted this input.
    pub(crate) fn held(&mut self, id: &str) {
        for input in &mut self.0 {
            if input.is_steered() && input.id == id {
                input.place = Place::Steered { held: true };
            }
        }
    }

    /// The daemon says it does not hold these inputs. It injected those it had
    /// accepted; the others may never have reached it.
    pub(crate) fn gone(&mut self, ids: &[String]) -> Vec<String> {
        self.remove(|input| input.place == Place::Steered { held: true } && ids.contains(&input.id))
    }

    /// Take the inputs whose fate the daemon could not tell.
    pub(crate) fn take_steered(&mut self) -> Vec<String> {
        self.remove(Input::is_steered)
    }

    /// Take everything, to give it back to the user.
    pub(crate) fn take_all(&mut self) -> Vec<String> {
        self.remove(|_| true)
    }

    #[cfg(test)]
    pub(crate) fn texts(&self) -> Vec<String> {
        self.0.iter().map(|input| input.text.clone()).collect()
    }

    fn remove(&mut self, which: impl Fn(&Input) -> bool) -> Vec<String> {
        self.0
            .extract_if(.., |input| which(input))
            .map(|input| input.id)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(ids: &[&str]) -> InputQueue {
        let mut queue = InputQueue::default();
        for id in ids {
            queue.accept((*id).to_string(), format!("text {id}"));
        }
        queue
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn a_turn_starts_with_everything_that_waits_and_only_once() {
        let mut queue = queue(&["a", "b"]);
        assert_eq!(queue.start(1).as_deref(), Some("text a\n\ntext b"));
        assert_eq!(queue.start(2), None);
        queue.accept("c".into(), "late".into());
        assert_eq!(queue.started(2), ids(&[]), "another turn's prompt");
        queue.unstart(1);
        assert_eq!(queue.start(3).as_deref(), Some("text a\n\ntext b\n\nlate"));
        queue.accept("d".into(), "later".into());
        assert_eq!(queue.started(3), ids(&["a", "b", "c"]));
        assert_eq!(queue.take_all(), ids(&["d"]));
    }

    #[test]
    fn a_repetition_is_a_turn_of_its_own_and_is_never_steered() {
        let mut queue = queue(&["a"]);
        queue.accept_from("r".into(), "check".into(), Origin::Loop);
        queue.accept("b".into(), "text b".into());
        assert_eq!(queue.start(1).as_deref(), Some("text a"));
        assert!(!queue.is_repetition(1));
        assert_eq!(queue.started(1), ids(&["a"]));
        assert_eq!(queue.steer(), None);
        assert_eq!(queue.start(2).as_deref(), Some("check"));
        assert!(queue.is_repetition(2));
    }

    #[test]
    fn a_notification_is_a_turn_of_its_own_and_goes_with_its_monitor() {
        let mut queue = queue(&["a"]);
        queue.accept_from("n".into(), "| out".into(), Origin::Monitor("m1".into()));
        assert_eq!(queue.start(1).as_deref(), Some("text a"));
        assert_eq!(queue.started(1), ids(&["a"]));
        assert_eq!(queue.steer(), None);
        assert_eq!(queue.take_monitors(&ids(&["m2"])), ids(&[]));
        assert_eq!(queue.start(2).as_deref(), Some("| out"));
        assert_eq!(queue.monitor_of(2).as_deref(), Some("m1"));
        queue.unstart(2);
        assert_eq!(queue.take_monitors(&ids(&["m1"])), ids(&["n"]));
    }

    #[test]
    fn a_skill_call_is_a_turn_of_its_own_and_is_never_steered() {
        let mut queue = queue(&["a"]);
        queue.accept("s".into(), "/review this".into());
        queue.accept("b".into(), "text b".into());
        assert_eq!(queue.steer(), Some(("a".into(), "text a".into())));
        assert_eq!(queue.steer(), None, "the call holds back what follows");
        queue.unsteer(&ids(&["a"]));
        assert_eq!(queue.start(1).as_deref(), Some("text a"));
        assert_eq!(queue.started(1), ids(&["a"]));
        assert_eq!(queue.start(2).as_deref(), Some("/review this"));
        assert_eq!(queue.refuse(2), ids(&["s"]));
        assert_eq!(queue.start(3).as_deref(), Some("text b"));
    }

    #[test]
    fn a_taken_back_input_keeps_its_place_in_the_order() {
        let mut queue = queue(&["a", "b", "c"]);
        for id in ["a", "b"] {
            assert_eq!(queue.steer(), Some((id.into(), format!("text {id}"))));
        }
        assert_eq!(queue.take_waiting(), ids(&["c"]));
        queue.accept("d".into(), "text d".into());
        assert_eq!(queue.injected(&ids(&["a"])), ids(&["a"]));
        queue.unsteer(&ids(&["a", "b"]));
        assert_eq!(queue.steered(), ids(&[]));
        assert_eq!(queue.take_waiting(), ids(&["b", "d"]));
    }

    #[test]
    fn only_a_confirmed_input_can_be_gone_into_the_turn() {
        let mut queue = queue(&["a", "b", "c"]);
        queue.steer();
        queue.held("a");
        queue.steer();
        queue.held("c");
        assert_eq!(queue.gone(&ids(&["a", "b", "c"])), ids(&["a"]));
        assert_eq!(queue.steered(), ids(&["b"]), "no reply: maybe never sent");
        assert_eq!(queue.take_waiting(), ids(&["c"]), "never handed over");
    }

    #[test]
    fn an_input_leaves_the_queue_once() {
        let mut queue = queue(&["a", "b"]);
        queue.steer();
        assert_eq!(queue.injected(&ids(&["a", "unknown"])), ids(&["a"]));
        assert_eq!(queue.injected(&ids(&["a"])), ids(&[]));
        queue.steer();
        assert_eq!(queue.take_steered(), ids(&["b"]));
        assert_eq!(queue.injected(&ids(&["b"])), ids(&[]));
        assert_eq!(queue.take_all(), ids(&[]));
    }
}
