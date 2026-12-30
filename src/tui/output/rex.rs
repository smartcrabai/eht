use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc::Sender};
use std::time::Instant;

use serde_json::Value;

use super::{
    Notice,
    page::{Arrival, Launch},
};

pub(super) struct Host {
    rex: PathBuf,
    anchor: OsString,
    browser: PathBuf,
}

impl Host {
    pub(super) fn current() -> Option<Self> {
        // Inherited Rex variables do not identify a pane inside a multiplexer.
        if ["TMUX", "STY", "HERDR_PANE_ID", "ZELLIJ"]
            .iter()
            .any(|name| std::env::var_os(name).is_some())
        {
            return None;
        }
        let anchor = std::env::var_os("REX_BLOCK")?;
        if !anchor.to_str()?.starts_with("block:") {
            return None;
        }
        let rex = PathBuf::from(std::env::var_os("REX_BIN_DIR")?).join("rex");
        if !rex.is_absolute() || !rex.is_file() || !super::super::is_executable(&rex) {
            return None;
        }
        let paths = std::env::var_os("PATH")?;
        let browser = std::env::split_paths(&paths)
            .filter(|path| path.is_absolute())
            .map(|path| path.join("terminal-browser"))
            .find(|path| path.is_file() && super::super::is_executable(path))?;
        Some(Self {
            rex,
            anchor,
            browser,
        })
    }

    pub(super) fn split(
        &self,
        page: &OsStr,
        launch: Option<Arc<Launch>>,
        notify: &Sender<Notice>,
    ) -> bool {
        let output = launch.is_some();
        let mut command = Command::new(&self.rex);
        command
            .args([
                "--autostart=false",
                "split",
                "--json",
                "--split=right",
                "--shell=none",
                "-b",
            ])
            .arg(&self.anchor);
        if output {
            // Rex returns the placed block ID, then waits for that block's terminal to exit.
            command.args(["--focus=false", "--wait"]);
        }
        command
            .arg("--")
            .arg(&self.browser)
            .arg("open")
            .arg(page)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let notify = notify.clone();
        std::thread::Builder::new()
            .name("eht-rex-split".into())
            .spawn(move || {
                let Ok(mut child) = command.spawn() else {
                    if let Some(launch) = &launch {
                        launch.revoke();
                    }
                    let _ = notify.send(if output {
                        Notice::Ended
                    } else {
                        Notice::QuestionPlaced
                    });
                    return;
                };
                let placed = child.stdout.take().is_some_and(|pipe| {
                    let first =
                        serde_json::Deserializer::from_reader(std::io::BufReader::new(pipe))
                            .into_iter::<Value>()
                            .next();
                    first.is_some_and(|result| result.is_ok_and(|value| block(&value)))
                });
                match (&launch, placed) {
                    (Some(launch), true) => {
                        let now = Instant::now();
                        let _ = notify.send(Notice::Placed);
                        launch.arrive(Arrival::Placed, now, &notify);
                    }
                    (Some(launch), false) => launch.revoke(),
                    (None, true) => {
                        let _ = notify.send(Notice::QuestionPlaced);
                    }
                    (None, false) => {}
                }
                let _ = child.wait();
                if let Some(launch) = &launch {
                    launch.revoke();
                }
                if output || !placed {
                    let _ = notify.send(match (output, placed) {
                        (true, true) => Notice::Ended,
                        (true, false) => Notice::OutputUncertain,
                        (false, _) => Notice::QuestionUncertain,
                    });
                }
            })
            .is_ok()
    }
}

fn block(value: &Value) -> bool {
    value["block_ids"].as_array().is_some_and(|ids| {
        matches!(ids.as_slice(), [id] if id.as_str().is_some_and(|id| id.starts_with("block:") && id.len() > "block:".len()))
    })
}

#[cfg(test)]
mod output_pane_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_scoped_placement_receipt_settles_the_split() {
        assert!(block(&json!({"block_ids": ["block:abc"]})));
        assert!(!block(&json!({"block_ids": ["block:abc", "block:def"]})));
        assert!(!block(&json!({"block_ids": ["window:abc"]})));
        assert!(!block(&json!({"error": "connection lost"})));
    }
}
