//! Lists the skills of a Session, and loads the one the user calls (ADR-0030).

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use jcode_sdk::JcodeClient;
use jcode_sdk::api::RuntimeCommand;

use super::{EhtApp, Inner, RunControl, lock};
use crate::skills::{self, Skill};
use crate::types::Session;

/// How long a call waits for jcode, which refuses the list while it still
/// wraps up the turn before.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const BUSY_RETRY: Duration = Duration::from_millis(100);

/// The skills that completion and `/skills` show.
#[derive(Debug)]
pub struct SkillList {
    pub skills: Vec<Skill>,
    /// Why jcode's skills could not be read now. Then `skills` has the ones
    /// read before, if any.
    pub problem: Option<String>,
}

/// A skill that was read for a call.
pub(super) struct Call {
    /// What goes to the model with the arguments.
    pub(super) reminder: String,
    /// What the user is told.
    pub(super) line: String,
}

impl EhtApp {
    /// The skills of a Session's workspace and user. While a turn runs jcode
    /// does not list them, so the last list stands in.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown Session.
    pub fn list_skills(&self, session_id: &str) -> Result<SkillList> {
        let inner = &self.inner;
        let session = inner.require_session(session_id)?;
        let listed = inner.read_skills(&session);
        let (listed, problem) = match listed {
            Ok(listed) => {
                lock(&inner.skills).insert(session.id.clone(), listed.clone());
                (listed, None)
            }
            Err(error) => {
                let last = lock(&inner.skills).get(&session.id).cloned();
                (last.unwrap_or_default(), Some(format!("{error:#}")))
            }
        };
        Ok(SkillList {
            skills: inner.with_claude_skills(listed),
            problem,
        })
    }
}

impl Inner {
    fn with_claude_skills(&self, listed: Vec<Skill>) -> Vec<Skill> {
        let claude = self.claude_skills.as_deref().map(skills::claude_user);
        skills::merge(listed, claude.unwrap_or_default())
    }

    /// jcode's list, over the running turn's connection or an attached one.
    fn read_skills(&self, session: &Session) -> Result<Vec<Skill>> {
        let running = lock(&self.runs)
            .get(&session.id)
            .and_then(|run| run.control.connection());
        let (client, native_ref) = if let Some(connection) = running {
            connection
        } else {
            if session.native_ref.is_empty() {
                bail!("the Session has no jcode session yet");
            }
            let (client, attached) = self.attach_native(&session.id)?;
            (client, attached.native_ref)
        };
        jcode_skills(&client, &native_ref, session)
    }

    /// Read the skill `name` for a call, from a list read now.
    pub(super) fn load_skill(
        &self,
        client: &JcodeClient,
        native_ref: &str,
        session: &Session,
        control: &RunControl,
        name: &str,
    ) -> Result<Call> {
        let deadline = Instant::now() + BUSY_TIMEOUT;
        let listed = loop {
            match jcode_skills(client, native_ref, session) {
                Err(error)
                    if error.to_string().contains("busy")
                        && !control.is_cancelled()
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(BUSY_RETRY);
                }
                listed => break listed.context("jcode could not list the skills")?,
            }
        };
        let skill = self
            .with_claude_skills(listed)
            .into_iter()
            .find(|skill| skill.name == name)
            .context(
                "there is no command or skill of that name (a skill may be deleted or broken) \
                 · /help",
            )?;
        let body = skills::read_body(&skill.path)?;
        let dir = skills::clean(&skill.dir().display().to_string());
        Ok(Call {
            reminder: skills::reminder(&skill, &body),
            line: format!("Loaded skill {name} ({dir})"),
        })
    }
}

fn jcode_skills(client: &JcodeClient, native_ref: &str, session: &Session) -> Result<Vec<Skill>> {
    let output = client.runtime_command(native_ref, RuntimeCommand::Skills, Vec::new())?;
    skills::from_runtime(&output.data, &session.workspace.path)
}
