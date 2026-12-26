//! The files, environment and processes of one scene. Nothing of the user's is
//! reachable through them: the environment is built from nothing, every
//! directory is new, and dropping the sandbox ends every process it started.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

use crate::model::{FakeModel, MODELS};
use crate::proxy::{self, Faults};
use crate::term::{DEADLINE, Term, poll_until};

/// Where `scripts/e2e-assets.sh` puts the downloads.
pub fn assets() -> PathBuf {
    if let Some(path) = std::env::var_os("EHT_E2E_ASSETS") {
        return std::path::absolute(path).expect("EHT_E2E_ASSETS");
    }
    // CARGO_TARGET_TMPDIR is `<target>/tmp`.
    Path::new(env!("CARGO_TARGET_TMPDIR"))
        .parent()
        .expect("target directory")
        .join("e2e-assets")
}

fn jcode() -> PathBuf {
    assets().join("jcode/jcode")
}

pub fn assets_present() -> bool {
    jcode().is_file()
}

/// The `eht` under test: the one `scripts/e2e.sh` built as it ships, else the
/// one cargo built for this test run.
fn eht() -> PathBuf {
    std::env::var_os("EHT_E2E_BIN").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_eht")),
        |path| std::path::absolute(path).expect("EHT_E2E_BIN"),
    )
}

pub struct Sandbox {
    dir: tempfile::TempDir,
    pub model: FakeModel,
    /// Set when `eht` talks to jcode through the proxy.
    socket: Option<PathBuf>,
    /// The halves of the runtime that the sandbox started itself.
    runtime: Vec<Child>,
}

impl Sandbox {
    pub fn new() -> Self {
        // Short: Unix socket paths have a limit of about 100 bytes.
        let dir = tempfile::Builder::new()
            .prefix("eht-e2e-")
            .tempdir_in("/tmp")
            .expect("sandbox directory");
        let model = FakeModel::start();
        let sandbox = Self {
            dir,
            model,
            socket: None,
            runtime: Vec::new(),
        };
        for name in ["home/.jcode", "home/.config/eht", "run", "tmp", "ws"] {
            std::fs::create_dir_all(sandbox.root().join(name)).expect("sandbox layout");
        }
        std::fs::set_permissions(
            sandbox.root().join("run"),
            std::fs::Permissions::from_mode(0o700),
        )
        .expect("runtime directory mode");
        sandbox.write("home/.jcode/config.toml", &sandbox.jcode_config());
        // A directory where jcode keeps its model usage database, so that there
        // is none. Reading it changes its files, jcode 1.11.7 takes that for a
        // changed model catalog, and `/model` then fails for a second or two
        // after a turn with "Model catalog changed repeatedly while building".
        std::fs::create_dir(sandbox.root().join("home/.jcode/model-usage-v1.sqlite3"))
            .expect("usage database placeholder");
        sandbox
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn workspace(&self) -> PathBuf {
        self.root().join("ws")
    }

    pub fn write(&self, name: &str, text: &str) {
        let path = self.root().join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, text).expect("sandbox file");
    }

    /// The fake model as a jcode provider profile, and everything that would
    /// reach out on its own turned off.
    fn jcode_config(&self) -> String {
        use std::fmt::Write as _;
        let port = self.model.port;
        let mut config = format!(
            r#"[provider]
default_provider = "fake"
default_model = "{first}"

[providers.fake]
type = "openai-compatible"
base_url = "http://127.0.0.1:{port}/v1"
auth = "none"
default_model = "{first}"
requires_api_key = false
model_catalog = false

[features]
check_updates = false
memory = false
"#,
            first = MODELS[0]
        );
        for id in MODELS {
            let _ = write!(config, "\n[[providers.fake.models]]\nid = \"{id}\"\n");
        }
        config
    }

    /// The whole environment of every process of the scene.
    pub fn env(&self) -> Vec<(&'static str, OsString)> {
        let root = self.root();
        let path = |name: &str| root.join(name).into_os_string();
        let mut env: Vec<(&'static str, OsString)> = vec![
            ("HOME", path("home")),
            ("XDG_CONFIG_HOME", path("home/.config")),
            ("XDG_STATE_HOME", path("home/.state")),
            ("XDG_DATA_HOME", path("home/.data")),
            ("XDG_CACHE_HOME", path("home/.cache")),
            ("XDG_RUNTIME_DIR", path("run")),
            ("JCODE_HOME", path("home/.jcode")),
            ("JCODE_RUNTIME_DIR", path("run")),
            ("TMPDIR", path("tmp")),
            ("PATH", "/usr/bin:/bin".into()),
            ("SHELL", "/bin/sh".into()),
            ("LANG", "C.UTF-8".into()),
            ("TERM", "xterm-256color".into()),
            ("EHT_JCODE_BINARY", jcode().into_os_string()),
            ("JCODE_NO_TELEMETRY", "1".into()),
            ("JCODE_NO_AUTO_UPDATE", "1".into()),
            ("JCODE_NO_BROWSER", "1".into()),
            // Else jcode asks models.dev for prices.
            ("JCODE_DISABLE_PRICING_REFRESH", "1".into()),
            ("OTEL_SDK_DISABLED", "true".into()),
            // `jcode auth status` does not count provider profiles, and eht
            // starts no Session without a login: a made-up key for jcode's
            // built-in OpenAI-compatible login, also pointed at the fake.
            ("OPENAI_COMPAT_API_KEY", "not-a-real-key".into()),
            (
                "JCODE_OPENAI_COMPAT_API_BASE",
                format!("http://127.0.0.1:{}/login/v1", self.model.port).into(),
            ),
        ];
        if let Some(socket) = &self.socket {
            env.push(("JCODE_API_SOCKET", socket.clone().into_os_string()));
        }
        env
    }

    fn jcode_command(&self, arg: &str) -> Command {
        let mut command = Command::new(jcode());
        command
            .arg(arg)
            .env_clear()
            .envs(self.env())
            .current_dir(self.root())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// Start the runtime here and put the fault proxy between it and `eht`.
    pub fn through_proxy(&mut self) -> Faults {
        let bridge = self.root().join("run/jcode-api.sock");
        for half in ["serve", "api-bridge"] {
            let child = self.jcode_command(half).spawn().expect("start jcode");
            self.runtime.push(child);
            let socket = self.root().join(if half == "serve" {
                "run/jcode.sock"
            } else {
                "run/jcode-api.sock"
            });
            poll_until(&format!("jcode {half} listens"), || {
                std::os::unix::net::UnixStream::connect(&socket).is_ok()
            });
        }
        let front = self.root().join("run/proxy.sock");
        let faults = proxy::start(&front, &bridge);
        self.socket = Some(front);
        faults
    }

    /// `eht <args>` on a terminal of this size.
    pub fn start_eht(&self, args: &[&str], size: (u16, u16)) -> Term {
        let mut command = vec![eht().into_os_string()];
        command.extend(args.iter().map(OsString::from));
        Term::start(self, &command, size)
    }

    /// `eht` on the workspace, ready for input.
    pub fn open(&self, size: (u16, u16)) -> Term {
        let workspace = self.workspace();
        let mut term = self.start_eht(&[workspace.to_str().expect("utf-8 path")], size);
        term.wait_ready();
        term
    }

    /// The processes that run with this sandbox in their environment, which
    /// finds daemons and their children however they detached: (pid, command).
    pub fn processes(&self) -> Vec<(i32, String)> {
        processes_under(self.root())
    }
}

#[cfg(target_os = "linux")]
fn processes_under(root: &Path) -> Vec<(i32, String)> {
    let marker = root.as_os_str().as_encoded_bytes();
    let own = i32::try_from(std::process::id()).unwrap_or_default();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| *pid != own)
        .filter_map(|pid| {
            // A process that ended meanwhile, or a zombie, has neither.
            let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
            environ
                .windows(marker.len())
                .any(|window| window == marker)
                .then(|| {
                    let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                    (pid, String::from_utf8_lossy(&line).replace('\0', " "))
                })
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn processes_under(root: &Path) -> Vec<(i32, String)> {
    let marker = root.to_string_lossy().into_owned();
    let own = std::process::id().to_string();
    // `-E` adds each process's environment to its command.
    // A listing that fails would read as "nothing is left".
    let output = Command::new("/bin/ps")
        .args(["-axEww", "-o", "pid=,command="])
        .output()
        .expect("run ps");
    assert!(output.status.success(), "ps: {}", output.status);
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains(&marker))
        .filter_map(|line| line.trim_start().split_once(' '))
        .filter(|(pid, _)| *pid != own)
        .filter_map(|(pid, command)| Some((pid.parse().ok()?, command.chars().take(200).collect())))
        .collect()
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        for child in &mut self.runtime {
            let _ = child.kill();
            let _ = child.wait();
        }
        // A process can fork between a listing and its end: until none is left.
        let deadline = Instant::now() + DEADLINE;
        let mut left = self.processes();
        while !left.is_empty() && Instant::now() < deadline {
            for (pid, _) in &left {
                // SAFETY: the pid was just listed as a process of this sandbox.
                unsafe { libc::kill(*pid, libc::SIGKILL) };
            }
            std::thread::yield_now();
            left = self.processes();
        }
        if !left.is_empty() {
            let message = format!("processes survived the scene: {left:#?}");
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}
