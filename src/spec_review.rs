//! Formal-spec verification and diagram rendering (PR6, ADR-0019).
//!
//! Process supervision and the Quint/Alloy tool pipeline are adapted from
//! smartcrabai/cruise (`src/formal_verify/`, `src/quint_workflow/`), Apache-2.0;
//! see NOTICE. The flow: the model submits a spec through `eht_spec`, EHT
//! verifies it (Quint typecheck + tests, Alloy command execution) and renders
//! the review artifact — a bounded PNG state diagram for Quint, the formatted
//! source for Alloy — which the user then approves or sends back with
//! revision feedback.

use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

/// Largest accepted spec source (cruise `MODEL_LIMIT`).
pub const MODEL_LIMIT: usize = 64 * 1024;
/// Largest accepted review image (cruise `MAX_PNG`).
pub const MAX_PNG: usize = 1024 * 1024;
/// Largest tool log kept for the transcript.
const LOG_LIMIT: usize = 64 * 1024;

const QUINT_PACKAGES: [(&str, &str); 3] = [
    ("@informalsystems/quint", "0.33.0"),
    ("@viz-js/viz", "3.31.0"),
    ("@resvg/resvg-js", "2.6.2"),
];
/// Embedded copy of `scripts/render_quint.cjs` (Apache-2.0, see NOTICE).
const RENDERER: &str = include_str!("../scripts/render_quint.cjs");

const ALLOY_JAR_URL: &str = "https://github.com/AlloyTools/org.alloytools.alloy/releases/download/v6.2.0/org.alloytools.alloy.dist.jar";
const ALLOY_JAR_SHA256: &str = "6b8c1cb5bc93bedfc7c61435c4e1ab6e688a242dc702a394628d9a9801edb78d";

/// One verified spec review, ready for the user's decision.
pub struct Review {
    /// `image/png` bytes for Quint, empty for Alloy.
    pub png: Option<Vec<u8>>,
    /// Combined tool log for the transcript.
    pub log: String,
}

/// The spec languages `eht_spec` accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecLanguage {
    /// Quint state machine; verified and rendered to a PNG diagram.
    Quint,
    /// Alloy relational model; verified by command execution. Alloy has no
    /// quint-style state diagram, so the review artifact is the source.
    Alloy,
}

impl SpecLanguage {
    /// Parses the tool input value.
    ///
    /// # Errors
    ///
    /// Returns an error for any other string.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "quint" => Ok(Self::Quint),
            "alloy" => Ok(Self::Alloy),
            other => Err(format!(
                "eht_spec: language must be \"quint\" or \"alloy\", not \"{other}\""
            )),
        }
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut out, b| {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// A valid PNG inside the review budget (cruise `ensure_png`).
///
/// # Errors
///
/// Returns an error when the bytes are not a bounded PNG.
pub fn ensure_png(bytes: &[u8]) -> Result<(), String> {
    const MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.len() < MAGIC.len() + 64 || bytes.len() > MAX_PNG || bytes[..8] != MAGIC {
        return Err("spec renderer did not produce a bounded PNG".to_string());
    }
    Ok(())
}

/// True when the Quint source has no `import` — review requires a
/// self-contained model (cruise `self_contained`).
#[must_use]
pub fn self_contained(source: &[u8]) -> bool {
    let mut cursor = 0;
    while let Some(&byte) = source.get(cursor) {
        match (byte, source.get(cursor + 1).copied()) {
            (b'/', Some(b'/')) => {
                cursor += source[cursor..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .unwrap_or(source.len() - cursor);
            }
            (b'/', Some(b'*')) => {
                let tail = cursor + 2;
                cursor = source[tail..]
                    .windows(2)
                    .position(|p| p == b"*/")
                    .map_or(source.len(), |end| tail + end + 2);
            }
            (b'"', _) => {
                cursor += 1;
                while let Some(&part) = source.get(cursor) {
                    cursor += 1;
                    if part == b'"' {
                        break;
                    }
                    if part == b'\\' {
                        cursor += 1;
                    }
                }
            }
            (b, _) if b.is_ascii_alphabetic() || b == b'_' => {
                let start = cursor;
                cursor += 1;
                while source
                    .get(cursor)
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
                {
                    cursor += 1;
                }
                if &source[start..cursor] == b"import" {
                    return false;
                }
            }
            _ => cursor += 1,
        }
    }
    true
}

pub(crate) struct Outcome {
    pub exit: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// Bounded child process: combined output caps, wall-clock timeout, kill on
/// expiry (simplified port of cruise's `run_bounded` without its cancellation
/// token — EHT tool handlers are already blocking worker threads).
pub(crate) fn run_bounded(mut command: Command, timeout: Duration) -> Result<Outcome, String> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("could not spawn {}: {e}", command.get_program().display()))?;
    let start = Instant::now();
    // Read while the child runs: it blocks on a full pipe.
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("could not poll the child: {e}"))?
        {
            let stdout = stdout.join().unwrap_or_default();
            let stderr = stderr.join().unwrap_or_default();
            return Ok(Outcome {
                exit: status.code(),
                stdout: String::from_utf8_lossy(&stdout)
                    .chars()
                    .take(LOG_LIMIT)
                    .collect(),
                stderr: String::from_utf8_lossy(&stderr)
                    .chars()
                    .take(LOG_LIMIT)
                    .collect(),
                timed_out: false,
            });
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Outcome {
                exit: None,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: true,
            });
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    })
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Result<Self, String> {
        let dir =
            std::env::temp_dir().join(format!("eht-{tag}-{:x}", uuid::Uuid::new_v4().as_u128()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("could not create scratch dir: {e}"))?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The pinned Quint render toolchain directory, or the install instructions.
///
/// Resolution order: `EHT_QUINT_TOOLS`, `$XDG_DATA_HOME/eht/quint-tools`, then
/// a cruise install of the same pins (`~/.local/share/cruise/quint-tools`).
fn quint_tools() -> Result<PathBuf, String> {
    let candidates: Vec<PathBuf> = [
        std::env::var_os("EHT_QUINT_TOOLS").map(PathBuf::from),
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .map(|data| data.join("eht/quint-tools")),
        std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(".local/share/cruise/quint-tools")),
    ]
    .into_iter()
    .flatten()
    .collect();
    for dir in &candidates {
        let all_present = QUINT_PACKAGES.iter().all(|(package, version)| {
            let manifest = dir.join("node_modules").join(package).join("package.json");
            std::fs::read(&manifest)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .is_some_and(|value| value["version"] == *version)
        });
        if all_present {
            return dir
                .canonicalize()
                .map_err(|e| format!("could not canonicalize the Quint tool path: {e}"));
        }
    }
    Err(format!(
        "Install the pinned Quint tools: npm install --prefix \"{}\" --save-exact @informalsystems/quint@0.33.0 @viz-js/viz@3.31.0 @resvg/resvg-js@2.6.2",
        candidates.first().map_or_else(
            || "eht/quint-tools".to_string(),
            |p| p.display().to_string()
        ),
    ))
}

fn node_run(dir: &Path, script: &Path, args: &[&str], stage: &str) -> Result<String, String> {
    let mut command = Command::new("node");
    command
        .args(["--max-old-space-size=256", "--no-warnings"])
        .arg(script)
        .args(args)
        .current_dir(dir)
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .env("NO_COLOR", "1");
    let outcome = run_bounded(command, Duration::from_secs(60))?;
    if outcome.timed_out {
        return Err(format!("{stage} timed out"));
    }
    if outcome.exit != Some(0) {
        return Err(format!(
            "{stage} failed ({:?}): {}{}",
            outcome.exit, outcome.stdout, outcome.stderr
        ));
    }
    Ok(format!("{}{}", outcome.stdout, outcome.stderr))
}

/// Verifies and renders a Quint spec (cruise `check`): typecheck, passing
/// tests with ITF traces, then the state-machine PNG.
///
/// # Errors
///
/// Returns user-readable errors for missing tools, invalid or failing specs,
/// and render failures — the model reads them and fixes the spec.
pub fn render_quint(source: &str) -> Result<Review, String> {
    if source.len() > MODEL_LIMIT {
        return Err(format!(
            "eht_spec: source exceeds the {MODEL_LIMIT} byte limit"
        ));
    }
    if !self_contained(source.as_bytes()) {
        return Err("Quint review requires a self-contained model without imports".to_string());
    }
    let tools = quint_tools()?;
    let scratch = Scratch::new("quint")?;
    let dir = &scratch.0;
    let model = dir.join("model.qnt");
    std::fs::write(&model, source).map_err(|e| format!("could not write the model: {e}"))?;
    let quint = tools.join("node_modules/@informalsystems/quint/dist/src/cli.js");
    let typecheck = node_run(dir, &quint, &["typecheck", "model.qnt"], "typecheck")?;
    let test = node_run(
        dir,
        &quint,
        &[
            "test",
            "model.qnt",
            "--backend",
            "typescript",
            "--seed",
            "57",
            "--out-itf",
            "test_{test}_{seq}.itf.json",
        ],
        "test",
    )?;
    let tests = test
        .lines()
        .find_map(|line| {
            let (count, _) = line.trim().split_once(" passing")?;
            count.parse::<usize>().ok().filter(|count| *count > 0)
        })
        .ok_or_else(|| "Quint must report at least one passing test".to_string())?;
    let mut log = format!(
        "quint typecheck model.qnt: exit 0\n{typecheck}\nquint test: exit 0, {tests} passing\n{test}"
    );
    let renderer = dir.join("render.cjs");
    std::fs::write(&renderer, RENDERER)
        .map_err(|e| format!("could not write the renderer: {e}"))?;
    let path = tools
        .to_str()
        .ok_or_else(|| "Quint tool path is not UTF-8".to_string())?;
    let diagram = node_run(dir, &renderer, &[".", path], "render")?;
    let _ = write!(log, "\nQuint diagram: {diagram}");
    let png = std::fs::read(dir.join("diagram.png"))
        .map_err(|e| format!("renderer did not produce diagram.png: {e}"))?;
    ensure_png(&png)?;
    Ok(Review {
        png: Some(png),
        log,
    })
}

fn java_major(output: &str) -> Result<u32, String> {
    let version = output
        .split('"')
        .nth(1)
        .ok_or("cannot parse Java version")?;
    let mut parts = version.split('.');
    let first = parts
        .next()
        .and_then(|v| v.parse::<u32>().ok())
        .ok_or("cannot parse Java version")?;
    if first == 1 {
        parts
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| "cannot parse Java version".into())
    } else {
        Ok(first)
    }
}

/// The pinned Alloy jar, downloading and hash-checking it on first use.
/// `EHT_ALLOY_JAR` overrides the path (cruise `alloy_jar`).
fn alloy_jar() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("EHT_ALLOY_JAR").map(PathBuf::from) {
        return if path.is_absolute() {
            Ok(path)
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .map_err(|e| e.to_string())
        };
    }
    let dir = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .ok_or("no data dir for the Alloy jar")?
        .join("eht/formal-tools");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let jar = dir.join("alloy-6.2.0.jar");
    let digest_of = |path: &Path| -> Option<String> {
        let bytes = std::fs::read(path).ok()?;
        Some(sha256_hex(&bytes))
    };
    if digest_of(&jar).is_some_and(|d| d == ALLOY_JAR_SHA256) {
        return Ok(jar);
    }
    let part = dir.join(format!("alloy-{:x}.part", uuid::Uuid::new_v4().as_u128()));
    let result = (|| -> Result<(), String> {
        // No TLS stack in the dependency tree: the one-time download goes
        // through the system curl, bounded like every other tool call.
        let mut curl = Command::new("curl");
        curl.args(["-fSL", "--max-time", "300", "-o"])
            .arg(&part)
            .arg(ALLOY_JAR_URL);
        let outcome = run_bounded(curl, Duration::from_secs(320))?;
        if outcome.exit != Some(0) {
            return Err(format!("Alloy download failed: {}", outcome.stderr));
        }
        if digest_of(&part).ok_or("Alloy download unreadable")? != ALLOY_JAR_SHA256 {
            return Err("Alloy JAR SHA-256 mismatch".into());
        }
        std::fs::rename(&part, &jar).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result.map(|()| jar)
}

/// Verifies an Alloy spec: discovers the model's commands and executes each
/// with the pinned jar (cruise `formal_verify/alloy.rs`, reduced to pass/fail
/// for the review — the receipt is not persisted).
///
/// # Errors
///
/// Returns user-readable errors for missing tools and failing or invalid
/// models.
pub fn verify_alloy(source: &str) -> Result<Review, String> {
    if source.len() > MODEL_LIMIT {
        return Err(format!(
            "eht_spec: source exceeds the {MODEL_LIMIT} byte limit"
        ));
    }
    let java = run_bounded(
        {
            let mut c = Command::new("java");
            c.arg("-version");
            c
        },
        Duration::from_secs(30),
    )?;
    if java.exit != Some(0) {
        return Err(format!("java unavailable: {}", java.stderr));
    }
    if java_major(&java.stderr)? < 17 {
        return Err("Java 17 or newer required".to_string());
    }
    let jar = alloy_jar()?;
    let scratch = Scratch::new("alloy")?;
    let dir = &scratch.0;
    std::fs::write(dir.join("model.als"), source)
        .map_err(|e| format!("could not write the model: {e}"))?;

    let mut discovery = Command::new("java");
    discovery
        .current_dir(dir)
        .args(["-Xmx1g", "-Xss16m", "-jar"])
        .arg(&jar)
        .args(["commands", "model.als"]);
    let listing = run_bounded(discovery, Duration::from_secs(120))?;
    if listing.exit != Some(0) {
        return Err(format!(
            "Alloy rejected the model: {}{}",
            listing.stdout, listing.stderr
        ));
    }
    let mut log = format!("alloy commands: {}", listing.stdout);
    let mut ran = 0;
    for line in listing.stdout.lines().filter_map(|line| {
        let (index, description) = line.split_once('.')?;
        index.trim().parse::<usize>().ok()?;
        let kind = match description.split_whitespace().next()? {
            "Run" => "run",
            "Check" => "check",
            _ => return None,
        };
        Some((index.trim().to_string(), kind.to_string()))
    }) {
        let (index, kind) = line;
        let outdir = format!("out{index}");
        let mut exec = Command::new("java");
        exec.current_dir(dir)
            .args(["-Xmx1g", "-Xss16m", "-jar"])
            .arg(&jar)
            .args(["exec", "-c", &index, "-o", &outdir, "-f", "model.als"]);
        let outcome = run_bounded(exec, Duration::from_secs(120))?;
        if outcome.timed_out {
            return Err(format!("Alloy {kind} command {index} timed out"));
        }
        let receipt =
            std::fs::read_to_string(dir.join(&outdir).join("receipt.json")).map_err(|_| {
                format!(
                    "Alloy {kind} command {index} produced no receipt: {}{}",
                    outcome.stdout, outcome.stderr
                )
            })?;
        let verdict = alloy_receipt_verdict(&kind, &receipt);
        let _ = write!(
            log,
            "\nalloy exec {kind} {index}: {}",
            outcome.stdout.chars().take(2048).collect::<String>()
        );
        match verdict {
            AlloyVerdict::Passed => {}
            AlloyVerdict::Failed => {
                return Err(format!(
                    "Alloy {kind} command {index} failed — fix the model and resubmit"
                ));
            }
            AlloyVerdict::Error => {
                return Err(format!(
                    "Alloy {kind} command {index} gave an unreadable receipt"
                ));
            }
        }
        ran += 1;
    }
    if ran == 0 {
        return Err("the model declares no run/check commands".to_string());
    }
    Ok(Review { png: None, log })
}

/// True when the pinned Quint render toolchain resolves on this host.
#[must_use]
pub fn quint_tools_available() -> bool {
    quint_tools().is_ok()
}

enum AlloyVerdict {
    Passed,
    Failed,
    Error,
}

/// Port of cruise's `receipt_verdict`: a `run` passes when satisfiable, a
/// `check` when it has no counterexample; anything unreadable is an error.
fn alloy_receipt_verdict(kind: &str, json: &str) -> AlloyVerdict {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return AlloyVerdict::Error;
    };
    let Some((_, command)) = value
        .get("commands")
        .and_then(serde_json::Value::as_object)
        .and_then(|commands| commands.iter().next())
    else {
        return AlloyVerdict::Error;
    };
    if command.get("type").and_then(serde_json::Value::as_str) != Some(kind) {
        return AlloyVerdict::Error;
    }
    let sat = match command.get("solution") {
        None => false,
        Some(solutions) => {
            let Some(array) = solutions.as_array() else {
                return AlloyVerdict::Error;
            };
            !array.is_empty()
                && array.iter().all(|solution| {
                    solution
                        .get("instances")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|instances| !instances.is_empty())
                })
        }
    };
    match (kind, sat) {
        ("run", true) | ("check", false) => AlloyVerdict::Passed,
        ("run", false) | ("check", true) => AlloyVerdict::Failed,
        _ => AlloyVerdict::Error,
    }
}

/// Verifies and renders one spec by language.
///
/// # Errors
///
/// Returns the user-readable verification or tooling error.
pub fn verify(language: SpecLanguage, source: &str) -> Result<Review, String> {
    match language {
        SpecLanguage::Quint => render_quint(source),
        SpecLanguage::Alloy => verify_alloy(source),
    }
}

/// RFC 4648 base64, no padding differences — small enough to keep in-tree
/// instead of adding a dependency for one encode.
#[must_use]
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Name of the spec-review tool.
pub const EHT_SPEC_TOOL: &str = "eht_spec";

/// Model-facing input of `eht_spec`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpecInput {
    /// Quint or Alloy.
    pub language: SpecLanguage,
    /// Self-contained spec source.
    pub source: String,
    /// One-line summary of what the spec proves.
    pub summary: String,
}

/// The `eht_spec` tool definition; the handler owns validation, verification,
/// and the user review.
#[must_use]
pub fn spec_tool(
    on_spec: impl Fn(SpecInput) -> Result<serde_json::Value, String> + Send + Sync + 'static,
) -> crate::tools::EhtTool {
    crate::tools::EhtTool {
        name: EHT_SPEC_TOOL.to_string(),
        description: "Verify a formal specification of the plan and present it for user approval. \
             Write a self-contained Quint state machine (no imports) whose states carry \
             `diagram = [state |-> \"Name\", via |-> \"action\"]` annotations and at least one \
             passing test, or an Alloy model with run/check commands. The tool typechecks, \
             tests, and renders the spec, then asks the user. Approved means the plan may \
             proceed; any other answer is revision feedback — fix the spec and resubmit."
            .to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "language": {
                    "type": "string",
                    "enum": ["quint", "alloy"],
                    "description": "The specification language."
                },
                "source": {
                    "type": "string",
                    "description": "Self-contained spec source."
                },
                "summary": {
                    "type": "string",
                    "description": "One-line summary of what the spec proves."
                }
            },
            "required": ["language", "source", "summary"]
        }),
        handler: std::sync::Arc::new(move |input| {
            let fields = input
                .as_object()
                .ok_or_else(|| "eht_spec: input must be an object".to_string())?;
            let language = fields
                .get("language")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "eht_spec: language must be a string".to_string())
                .and_then(SpecLanguage::parse)?;
            let source = fields
                .get("source")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "eht_spec: source must be a nonempty string".to_string())?
                .to_string();
            let summary = fields
                .get("summary")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "eht_spec: summary must be a nonempty string".to_string())?
                .to_string();
            on_spec(SpecInput {
                language,
                source,
                summary,
            })
        }),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_command_with_a_lot_of_output_does_not_block() {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("head -c 300000 /dev/zero | tr '\\0' x; head -c 300000 /dev/zero | tr '\\0' y >&2; exit 3");
        let outcome = run_bounded(command, Duration::from_secs(20)).unwrap();
        assert!(!outcome.timed_out);
        assert_eq!(outcome.exit, Some(3));
        assert!(outcome.stdout.starts_with('x') && outcome.stderr.starts_with('y'));
    }

    #[test]
    fn self_contained_rejects_imports_but_not_comments_or_strings() {
        assert!(!self_contained(b"module x { import foo }"));
        assert!(!self_contained(b"imported\nimport bar"));
        assert!(self_contained(b"// import foo\nmodule x {}"));
        assert!(self_contained(b"val s = \"import foo\""));
        assert!(self_contained(b"/* import foo */ module x {}"));
        assert!(self_contained(b"val importer = 1"));
    }

    #[test]
    fn ensure_png_bounds_and_magic() {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend([0u8; 128]);
        assert!(ensure_png(&png).is_ok());
        assert!(ensure_png(b"tiny").is_err());
        assert!(ensure_png(&vec![0u8; 256]).is_err());
        assert!(ensure_png(&vec![0u8; MAX_PNG + 1]).is_err());
    }

    #[test]
    fn language_parsing() {
        assert_eq!(SpecLanguage::parse("quint").unwrap(), SpecLanguage::Quint);
        assert_eq!(SpecLanguage::parse("alloy").unwrap(), SpecLanguage::Alloy);
        assert!(SpecLanguage::parse("tla").is_err());
    }

    #[test]
    fn base64_roundtrip_shape() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    /// Alloy verification against the real pinned jar (downloaded once).
    /// Skips on hosts without java.
    #[test]
    fn verify_alloy_passes_valid_and_rejects_broken_models() {
        if run_bounded(
            {
                let mut c = Command::new("java");
                c.arg("-version");
                c
            },
            Duration::from_secs(30),
        )
        .is_err()
        {
            eprintln!("java unavailable; skipping");
            return;
        }
        let valid = "sig State {}
one sig Zero, Many extends State {}
sig Counter {
  current: one State
}
pred show { some Counter }
run show for 3
check { all c: Counter | one c.current } for 3
";
        let review = verify_alloy(valid).unwrap();
        assert!(review.png.is_none());
        assert!(
            review.log.contains("run 0") || review.log.contains("exec run"),
            "{}",
            review.log
        );

        let unsat = "sig Counter {
  current: one Int
}
pred show { all c: Counter | no c.current }
run { some c: Counter | no c.current } for 3
";
        assert!(verify_alloy(unsat).is_err());
        assert!(verify_alloy("sig broken {").is_err());
    }

    /// The real pipeline: typecheck, test, render through the pinned npm
    /// toolchain. Skips quietly on hosts without it — local verification only.
    #[test]
    fn render_quint_produces_a_bounded_png() {
        if quint_tools().is_err() {
            eprintln!("pinned Quint tools not installed; skipping");
            return;
        }
        let source = r#"module counter {
  var n: int
  var diagram: { state: str, via: str }
  action init = all {
    n' = 0,
    diagram' = { state: "zero", via: "init" },
  }
  action step = all {
    n' = n + 1,
    diagram' = { state: if (n >= 1) "many" else "one", via: "step" },
  }
  run counterTest = init.then(step).then(step)
}
"#;
        let review = render_quint(source).unwrap();
        let Some(png) = review.png else {
            panic!("quint review must render a png");
        };
        ensure_png(&png).unwrap();
        assert!(review.log.contains("passing"), "{}", review.log);

        let error = render_quint("module broken {").err().unwrap();
        assert!(error.contains("typecheck"), "{error}");
        let error = render_quint(&source.replace("run counterTest", "// no tests"))
            .err()
            .unwrap();
        assert!(
            error.contains("at least one passing test") || error.contains("test"),
            "{error}"
        );
    }
}
