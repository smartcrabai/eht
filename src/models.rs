//! The `/model` list: the runtime's routes, narrowed to logged-in Providers,
//! then the models of the jcode config's provider profiles.
//!
//! `JcodeClient::list_models` names no Provider, so the list is built from the
//! routes of the runtime info. A route's `available` only says that some
//! credential exists, so `jcode auth status` also has to accept its login.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::de::IgnoredAny;
use serde::de::value::{Error as ValueError, MapAccessDeserializer, StrDeserializer};
use serde::{Deserialize, Serialize};

use jcode_sdk::api::ModelRouteInfo;

use crate::jcode::ProviderStatus;
use crate::types::ReasoningEffort;

/// One row of a choice list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    /// What the command takes as its argument.
    pub value: String,
    pub name: String,
    /// The login a model is reached through; empty for other commands.
    #[serde(default)]
    pub provider: String,
    /// The model the Session uses now.
    #[serde(default)]
    pub current: bool,
}

/// The prefixes with which a `/model` argument names a connection: jcode's
/// routes and its built-in OpenAI-compatible profiles.
const CONNECTIONS: &[&str] = &[
    "302ai",
    "alibaba-coding-plan",
    "anthropic",
    "anthropic-api",
    "antigravity",
    "azure",
    "baseten",
    "bedrock",
    "belvedir",
    "celeris",
    "cerebras",
    "chutes",
    "claude",
    "claude-api",
    "claude-oauth",
    "comtegra",
    "conifer",
    "copilot",
    "cortecs",
    "cursor",
    "deepinfra",
    "deepseek",
    "fireworks",
    "firmware",
    "fpt",
    "gemini",
    "gemini-api",
    "google",
    "grok-build",
    "groq",
    "huggingface",
    "jcode",
    "kimi",
    "lmstudio",
    "meta-muse",
    "minimax",
    "mistral",
    "moonshotai",
    "muse-subscription",
    "nebius",
    "novita",
    "nvidia-nim",
    "ollama",
    "openai",
    "openai-api",
    "openai-compatible",
    "openai-oauth",
    "opencode",
    "opencode-go",
    "openrouter",
    "orcarouter",
    "perplexity",
    "scaleway",
    "stackit",
    "togetherai",
    "venice",
    "xai",
    "xiaomi-mimo",
    "yolo-auto",
    "zai",
];

/// The model id of a `/model` argument, to show it. A `:` that belongs to the
/// id, as in `vendor/model:free`, stays.
#[must_use]
pub fn model_name(spec: &str) -> &str {
    let Some((prefix, model)) = spec.split_once(':') else {
        return spec;
    };
    // `claude-oauth@account` names one of several logins.
    let connection = prefix.split_once('@').map_or(prefix, |(method, _)| method);
    if CONNECTIONS.contains(&connection) {
        model
    } else {
        spec
    }
}

#[cfg(not(test))]
pub(crate) fn jcode_config() -> Option<PathBuf> {
    Some(crate::auth::jcode_home()?.join("config.toml"))
}

/// Tests never read the user's home.
#[cfg(test)]
#[expect(clippy::unnecessary_wraps, reason = "the shape of the real one")]
pub(crate) fn jcode_config() -> Option<PathBuf> {
    Some(crate::dirs::test_state_root().join("jcode-home/config.toml"))
}

/// Whether the jcode config at `path` has a `[providers.<name>]` table. A file
/// that is missing, unreadable or invalid has none. Only the names are read,
/// and no error is kept: the file can hold API keys.
fn has_profile(path: &Path, name: &str) -> bool {
    #[derive(Deserialize)]
    #[expect(clippy::zero_sized_map_values, reason = "no value is ever kept")]
    struct JcodeConfig {
        #[serde(default)]
        providers: BTreeMap<String, IgnoredAny>,
    }
    // Reading a pipe would wait for a writer.
    path.is_file()
        && std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| toml::from_str::<JcodeConfig>(&raw).ok())
            .is_some_and(|config| config.providers.contains_key(name))
}

/// The `<name>:<id>` models of the `[[providers.<name>.models]]` entries of the
/// jcode config at `path`, profiles by name and models as written. A missing
/// file has none. Only names and ids are read, and the reason for a failure is
/// fixed text: the file can hold API keys, and a TOML error quotes it.
fn profile_models(path: &Path) -> Result<Vec<Choice>, &'static str> {
    #[derive(Deserialize)]
    struct JcodeConfig {
        #[serde(default)]
        providers: BTreeMap<String, Profile>,
    }
    #[derive(Deserialize)]
    struct Profile {
        #[serde(default)]
        models: Vec<Model>,
    }
    #[derive(Deserialize)]
    struct Model {
        #[serde(default)]
        id: String,
    }
    const UNREADABLE: &str =
        "cannot read jcode's config.toml, so its profile models are not listed";
    const INVALID: &str = "jcode's config.toml is not valid, so its profile models are not listed";

    match std::fs::metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        // Reading a pipe would wait for a writer.
        Ok(metadata) if metadata.is_file() => {}
        _ => return Err(UNREADABLE),
    }
    let raw = std::fs::read_to_string(path).map_err(|_| UNREADABLE)?;
    let config: JcodeConfig = toml::from_str(&raw).map_err(|_| INVALID)?;
    let mut models = Vec::new();
    for (provider, profile) in config.providers {
        for Model { id } in profile.models {
            if !id.is_empty() {
                models.push(Choice {
                    value: format!("{provider}:{id}"),
                    name: id,
                    provider: provider.clone(),
                    current: false,
                });
            }
        }
    }
    Ok(models)
}

/// Appends the profile models of the jcode config at `path` that are not listed
/// yet, marking the Session's `chosen` one. Returns why the file gave none.
pub(crate) fn add_profile_models(
    choices: &mut Vec<Choice>,
    chosen: Option<&str>,
    path: &Path,
) -> Option<&'static str> {
    let models = match profile_models(path) {
        Ok(models) => models,
        Err(reason) => return Some(reason),
    };
    for mut model in models {
        if choices.iter().all(|choice| choice.value != model.value) {
            model.current = chosen == Some(model.value.as_str());
            choices.push(model);
        }
    }
    None
}

/// No quotes or backticks: `config::parse_problem` cuts a message at them.
const NOT_AN_EFFORT: &str = "model suffix is not a reasoning effort, expected one of \
    none, minimal, low, medium, high, xhigh, max. If the colon is part of the model id, \
    write {model: your-model-id, reasoning_effort: low}";

/// A model as a user names it: its id and, optionally, a reasoning effort.
/// Written `id`, `id:effort` or `{model: id, reasoning_effort: effort}`, the
/// last taking `id` verbatim. jcode only ever gets `model`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelSpec {
    pub model: String,
    pub effort: Option<ReasoningEffort>,
}

impl ModelSpec {
    /// Reads `id` or `id:effort`.
    ///
    /// # Errors
    ///
    /// Returns an error when the text after the last `:` is neither an effort
    /// nor plausibly a part of the id.
    pub fn parse(spec: &str) -> Result<Self, &'static str> {
        Self::parse_with(spec, |name| {
            jcode_config().is_some_and(|path| has_profile(&path, name))
        })
    }

    /// [`ModelSpec::parse`], told which names are jcode provider profiles.
    fn parse_with(spec: &str, is_profile: impl Fn(&str) -> bool) -> Result<Self, &'static str> {
        let verbatim = || Self {
            model: spec.to_string(),
            effort: None,
        };
        // A connection or profile prefix is part of the id, not a suffix.
        let mut rest = model_name(spec);
        if rest == spec
            && let Some((prefix, model)) = spec.split_once(':')
            && is_profile(prefix.trim())
        {
            rest = model;
        }
        let Some((head, tail)) = rest.rsplit_once(':') else {
            return Ok(verbatim());
        };
        if let Ok(effort) = ReasoningEffort::deserialize(StrDeserializer::<ValueError>::new(tail)) {
            if head.is_empty() {
                return Err(NOT_AN_EFFORT);
            }
            return Ok(Self {
                model: spec[..spec.len() - tail.len() - 1].to_string(),
                effort: Some(effort),
            });
        }
        if spec.contains('/') || tail.contains(|c: char| c.is_ascii_digit()) || tail == "latest" {
            Ok(verbatim())
        } else {
            Err(NOT_AN_EFFORT)
        }
    }
}

/// `id` or `id:effort`, to show and to compare.
impl std::fmt::Display for ModelSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.effort {
            Some(effort) => write!(f, "{}:{}", self.model, effort.as_str()),
            None => f.write_str(&self.model),
        }
    }
}

impl<'de> Deserialize<'de> for ModelSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Split {
            model: String,
            reasoning_effort: Option<ReasoningEffort>,
        }

        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ModelSpec;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a model id or {model, reasoning_effort}")
            }

            fn visit_str<E: serde::de::Error>(self, spec: &str) -> Result<ModelSpec, E> {
                ModelSpec::parse(spec).map_err(E::custom)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<ModelSpec, A::Error> {
                let split = Split::deserialize(MapAccessDeserializer::new(map))?;
                Ok(ModelSpec {
                    model: split.model,
                    effort: split.reasoning_effort,
                })
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// Whether `/model` itself writes `value`, for one of these routes or for a
/// profile model.
pub(crate) fn offers(routes: &[ModelRouteInfo], value: &str) -> bool {
    routes.iter().any(|route| spec(route) == value)
        || jcode_config()
            .and_then(|path| profile_models(&path).ok())
            .is_some_and(|models| models.iter().any(|model| model.value == value))
}

/// The id `jcode auth status` uses for a route's login, if it has one.
fn login_id(route: &ModelRouteInfo) -> Option<&str> {
    let method = route.api_method.as_str();
    let method = method.split_once('@').map_or(method, |(method, _)| method);
    if let Some(profile) = method.strip_prefix("openai-compatible:") {
        return Some(profile);
    }
    Some(match method {
        "claude-oauth" => "claude",
        "claude-api" | "anthropic-api-key" => "anthropic-api",
        "openai-oauth" | "chatgpt-web" => "openai",
        "openai-api-key" | "openai-api" => "openai-api",
        "openrouter" => "openrouter",
        "copilot" => "copilot",
        "code-assist-oauth" => "gemini",
        "cursor" => "cursor",
        "bedrock" => "bedrock",
        "grok-build-acp" => "grok-build",
        "jcode-subscription" => "jcode",
        _ if route.provider == "Antigravity" => "antigravity",
        _ => return None,
    })
}

/// The argument `/model` takes to reach exactly this route, as jcode's own
/// picker writes it; a bare model id could run on another login.
fn spec(route: &ModelRouteInfo) -> String {
    let (method, model) = (route.api_method.as_str(), route.model.as_str());
    // A named OAuth account.
    if method.contains("-oauth@") {
        return format!("{method}:{model}");
    }
    if let Some(profile) = method.strip_prefix("openai-compatible:") {
        return format!("{profile}:{model}");
    }
    let prefix = match method {
        "claude-oauth" | "openai-oauth" | "copilot" | "cursor" | "bedrock" => method,
        "claude-api" | "anthropic-api-key" if route.provider == "Anthropic" => "claude-api",
        "openai-api-key" | "openai-api" => "openai-api",
        "grok-build-acp" => "grok-build",
        "openrouter" => {
            let id = openrouter_id(model);
            return if route.provider == "auto" {
                id
            } else {
                format!("{id}@{}", route.provider)
            };
        }
        _ if route.provider == "Antigravity" => "antigravity",
        _ => return model.to_string(),
    };
    let bare = model
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix(':'))
        .unwrap_or(model);
    format!("{prefix}:{bare}")
}

fn openrouter_id(model: &str) -> String {
    let openai = model.starts_with("gpt")
        || model
            .strip_prefix('o')
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    if model.contains('/') {
        model.to_string()
    } else if model.starts_with("claude") {
        format!("anthropic/{model}")
    } else if openai {
        format!("openai/{model}")
    } else {
        model.to_string()
    }
}

/// The route the runtime is on: `model` on the login `auth_method` names.
fn current_route<'a>(
    routes: &'a [ModelRouteInfo],
    model: &str,
    auth_method: Option<&str>,
) -> Option<&'a ModelRouteInfo> {
    let serves = |route: &&ModelRouteInfo| route.available && route.model == model;
    routes
        .iter()
        .filter(serves)
        .find(|route| {
            auth_method.is_some_and(|auth| route.api_method.contains("oauth") == (auth == "oauth"))
        })
        .or_else(|| routes.iter().find(serves))
}

/// `model` as `/model` names it on the login in use.
#[must_use]
pub(crate) fn current_spec(
    routes: &[ModelRouteInfo],
    model: &str,
    auth_method: Option<&str>,
) -> String {
    current_route(routes, model, auth_method).map_or_else(|| model.to_string(), spec)
}

/// The `eht login` id of the login in use, if it has one.
pub(crate) fn login_of<'a>(
    routes: &'a [ModelRouteInfo],
    model: &str,
    auth_method: Option<&str>,
) -> Option<&'a str> {
    current_route(routes, model, auth_method).and_then(login_id)
}

/// The models to offer, with at most one marked as current: `chosen` is the
/// Session's own model, `runtime_model` and `auth_method` what jcode reports.
#[must_use]
pub fn choices(
    routes: &[ModelRouteInfo],
    logins: &[ProviderStatus],
    chosen: Option<&str>,
    runtime_model: Option<&str>,
    auth_method: Option<&str>,
) -> Vec<Choice> {
    let mut choices: Vec<Choice> = Vec::new();
    let mut shown: Vec<&ModelRouteInfo> = Vec::new();
    for route in routes.iter().filter(|route| route.available) {
        let login = login_id(route).and_then(|id| logins.iter().find(|login| login.id == id));
        if login.is_some_and(|login| !login.available) {
            continue;
        }
        let value = spec(route);
        if choices.iter().any(|choice| choice.value == value) {
            continue;
        }
        let name = login.map_or(route.provider.as_str(), |login| &login.display_name);
        let provider = if route.api_method == "openrouter" && route.provider != "auto" {
            format!("{} via OpenRouter", route.provider)
        } else if name == "auto" {
            "OpenRouter".to_string()
        } else {
            name.to_string()
        };
        shown.push(route);
        choices.push(Choice {
            value,
            name: route.model.clone(),
            provider,
            current: false,
        });
    }
    let model = chosen.or(runtime_model);
    let same_model = |index: &usize| Some(shown[*index].model.as_str()) == model;
    // `oauth` or `api_key`; tells two logins that serve one model apart.
    let same_auth = |index: &usize| {
        auth_method
            .is_some_and(|auth| shown[*index].api_method.contains("oauth") == (auth == "oauth"))
    };
    let current = choices
        .iter()
        .position(|choice| Some(choice.value.as_str()) == chosen)
        .or_else(|| (0..shown.len()).find(|i| same_model(i) && same_auth(i)))
        .or_else(|| (0..shown.len()).find(same_model));
    if let Some(index) = current {
        choices[index].current = true;
    }
    choices
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn route(model: &str, provider: &str, api_method: &str) -> ModelRouteInfo {
        serde_json::from_value(serde_json::json!({
            "model": model,
            "provider": provider,
            "api_method": api_method,
            "available": true,
            "detail": "",
        }))
        .unwrap_or_else(|error| panic!("{error}"))
    }

    fn login(id: &str, name: &str, available: bool) -> ProviderStatus {
        ProviderStatus {
            id: id.into(),
            display_name: name.into(),
            status: String::new(),
            available,
        }
    }

    #[test]
    fn only_routes_of_logged_in_providers_are_offered() {
        let mut unavailable = route("m", "Cursor", "cursor");
        unavailable.available = false;
        let routes = [
            route("claude-a", "Anthropic", "claude-oauth"),
            // A route can outlive an expired login.
            route("claude-a", "Anthropic", "claude-api"),
            route("gpt-a", "OpenAI", "openai-oauth"),
            unavailable,
            // No login of its own to ask: the route's word is taken.
            route("local", "My server", "remote-catalog"),
        ];
        let logins = [
            login("claude", "Claude", true),
            login("anthropic-api", "Anthropic API", false),
            login("openai", "OpenAI", false),
        ];
        let offered: Vec<_> = choices(&routes, &logins, None, None, None)
            .into_iter()
            .map(|choice| (choice.value, choice.provider))
            .collect();
        assert_eq!(
            offered,
            [
                ("claude-oauth:claude-a".to_string(), "Claude".to_string()),
                ("local".to_string(), "My server".to_string()),
            ]
        );
    }

    #[test]
    fn a_choice_names_its_route() {
        for (model, provider, method, expected) in [
            ("claude-a", "Anthropic", "claude-api", "claude-api:claude-a"),
            (
                "claude-a",
                "Anthropic",
                "claude-oauth@work",
                "claude-oauth@work:claude-a",
            ),
            ("gpt-a", "OpenAI", "openai-api-key", "openai-api:gpt-a"),
            ("gpt-a", "Copilot", "copilot", "copilot:gpt-a"),
            ("llama", "Groq", "openai-compatible:groq", "groq:llama"),
            ("claude-a", "auto", "openrouter", "anthropic/claude-a"),
            ("o3", "Azure", "openrouter", "openai/o3@Azure"),
            ("gemini-a", "Gemini", "code-assist-oauth", "gemini-a"),
        ] {
            assert_eq!(spec(&route(model, provider, method)), expected);
        }
    }

    #[test]
    fn a_spec_is_an_id_and_optionally_an_effort() {
        use ReasoningEffort::{High, Low, Max, Minimal, Xhigh};
        // (spec, id, effort); an id of None is an error.
        for (spec, id, effort) in [
            ("claude-opus-5-6", Some("claude-opus-5-6"), None),
            ("claude-opus-5-6:low", Some("claude-opus-5-6"), Some(Low)),
            ("claude-opus-5-6:max", Some("claude-opus-5-6"), Some(Max)),
            ("claude-opus-5-6:hgih", None, None),
            ("claude-opus-5-6:HIGH", None, None),
            ("claude-opus-5-6:", None, None),
            ("openai/gpt-5:free", Some("openai/gpt-5:free"), None),
            (
                "openai/gpt-5:free:xhigh",
                Some("openai/gpt-5:free"),
                Some(Xhigh),
            ),
            (
                "vendor/model:free@Azure",
                Some("vendor/model:free@Azure"),
                None,
            ),
            ("llama3:8b", Some("llama3:8b"), None),
            ("llama3:latest", Some("llama3:latest"), None),
            ("llama3:hgih", None, None),
            ("claude-api:sonnet", Some("claude-api:sonnet"), None),
            (
                "claude-api:sonnet:low",
                Some("claude-api:sonnet"),
                Some(Low),
            ),
            ("claude-api:sonnet:hgih", None, None),
            ("ollama:llama3:8b", Some("ollama:llama3:8b"), None),
            (
                "ollama:llama3:8b:high",
                Some("ollama:llama3:8b"),
                Some(High),
            ),
            ("ollama:mistral", Some("ollama:mistral"), None),
            (
                "claude-oauth@work:claude-opus-5-6",
                Some("claude-oauth@work:claude-opus-5-6"),
                None,
            ),
            (
                "claude-oauth@work:claude-opus-5-6:minimal",
                Some("claude-oauth@work:claude-opus-5-6"),
                Some(Minimal),
            ),
            ("openai-oauth@me:gpt-a", Some("openai-oauth@me:gpt-a"), None),
            ("openai-api:gpt-a", Some("openai-api:gpt-a"), None),
            ("copilot:gpt-a", Some("copilot:gpt-a"), None),
            ("cursor:gpt-a", Some("cursor:gpt-a"), None),
            ("grok-build:grok-a", Some("grok-build:grok-a"), None),
            ("antigravity:gemini-a", Some("antigravity:gemini-a"), None),
            ("anthropic/claude-a", Some("anthropic/claude-a"), None),
            ("openai/o3@Azure", Some("openai/o3@Azure"), None),
            ("anthropic:claude-a", Some("anthropic:claude-a"), None),
            ("profile:model", None, None),
            ("opus:hgih", None, None),
            ("sonnet:HIGH", None, None),
            ("my-proxy:model:low", Some("my-proxy:model"), Some(Low)),
            (
                "bedrock:us.anthropic.claude-a-v1:0",
                Some("bedrock:us.anthropic.claude-a-v1:0"),
                None,
            ),
            (
                "us.anthropic.claude-a-v1:0",
                Some("us.anthropic.claude-a-v1:0"),
                None,
            ),
            (
                "us.anthropic.claude-a-v1:0:high",
                Some("us.anthropic.claude-a-v1:0"),
                Some(High),
            ),
            (":low", None, None),
        ] {
            let read = ModelSpec::parse(spec).ok();
            assert_eq!(
                read.as_ref().map(|read| (read.model.as_str(), read.effort)),
                id.map(|id| (id, effort)),
                "{spec}"
            );
        }
    }

    #[test]
    fn a_configured_profile_prefix_is_part_of_the_id() {
        use ReasoningEffort::Low;
        // (spec, id and effort with the profile, id and effort without it).
        type Read = Option<(&'static str, Option<ReasoningEffort>)>;
        let cases: [(&str, Read, Read); 6] = [
            ("my-proxy:qwen", Some(("my-proxy:qwen", None)), None),
            (
                "my-proxy:qwen:low",
                Some(("my-proxy:qwen", Some(Low))),
                Some(("my-proxy:qwen", Some(Low))),
            ),
            ("my-proxy:qwen:hgih", None, None),
            (
                "my-proxy:low",
                Some(("my-proxy:low", None)),
                Some(("my-proxy", Some(Low))),
            ),
            ("other:qwen", None, None),
            ("opus:hgih", None, None),
        ];
        for (spec, with, without) in cases {
            for (profile, expected) in [("my-proxy", with), ("", without)] {
                let read = ModelSpec::parse_with(spec, |name| name == profile).ok();
                assert_eq!(
                    read.as_ref().map(|read| (read.model.as_str(), read.effort)),
                    expected,
                    "{spec} {profile:?}"
                );
            }
        }
    }

    #[test]
    fn profile_names_come_from_the_jcode_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(!has_profile(&path, "my-proxy"));
        std::fs::write(
            &path,
            "[provider]\ndefault_model = \"m\"\n\n[providers.my-proxy]\napi_key = \"k\"\n\
             [providers.\"two.words\"]\n",
        )
        .unwrap();
        for (name, known) in [("my-proxy", true), ("two.words", true), ("provider", false)] {
            assert_eq!(has_profile(&path, name), known, "{name}");
        }
        std::fs::write(&path, "[providers.my-proxy]\nbroken =").unwrap();
        assert!(!has_profile(&path, "my-proxy"));
        assert!(!has_profile(dir.path(), "my-proxy"));
    }

    const PROFILES: &str = r#"
[providers.my-proxy]
base_url = "https://secret.invalid/v1"
api_key = "sk-SECRET"
headers = { authorization = "SECRET" }

[[providers.my-proxy.models]]
id = "qwen"
reasoning_effort = "SECRET"

[[providers.my-proxy.models]]
id = "coder:instruct"

[[providers.my-proxy.models]]
id = "listed"

[[providers.box.models]]
id = "llama3:8b"

[providers.no-models]
"#;

    /// The list with one route on top of the jcode config `toml`.
    fn with_profiles(toml: &str, chosen: Option<&str>) -> (Vec<Choice>, Option<&'static str>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, toml).unwrap();
        let routes = [route("listed", "Mine", "openai-compatible:my-proxy")];
        let mut list = choices(&routes, &[], chosen, None, None);
        let problem = add_profile_models(&mut list, chosen, &path);
        (list, problem)
    }

    fn values(list: &[Choice]) -> Vec<&str> {
        list.iter().map(|choice| choice.value.as_str()).collect()
    }

    #[test]
    fn profile_models_follow_the_routes_without_duplicates_or_secrets() {
        let (list, problem) = with_profiles(PROFILES, Some("my-proxy:qwen"));
        assert_eq!(problem, None);
        assert_eq!(
            values(&list),
            [
                "my-proxy:listed",
                "box:llama3:8b",
                "my-proxy:qwen",
                "my-proxy:coder:instruct"
            ]
        );
        assert_eq!(
            list[2],
            Choice {
                value: "my-proxy:qwen".into(),
                name: "qwen".into(),
                provider: "my-proxy".into(),
                current: true,
            }
        );
        assert_eq!(list.iter().filter(|choice| choice.current).count(), 1);
        assert!(!format!("{list:?}").contains("SECRET"));
        assert!(!format!("{list:?}").contains("secret"));
        // A listed value the routes already had stays the one that is marked.
        let (list, _) = with_profiles(PROFILES, Some("my-proxy:listed"));
        assert!(list[0].current);
        assert_eq!(list.iter().filter(|choice| choice.current).count(), 1);
    }

    #[test]
    fn a_profile_model_takes_an_effort_suffix() {
        for choice in with_profiles(PROFILES, None).0 {
            let typed = format!("{}:low", choice.value);
            let read = ModelSpec::parse_with(&typed, |name| name == choice.provider);
            assert_eq!(
                read.map(|read| (read.model, read.effort)),
                Ok((choice.value, Some(ReasoningEffort::Low)))
            );
        }
    }

    #[test]
    fn a_broken_config_keeps_the_routes_and_quotes_nothing() {
        for toml in [
            "[providers.my-proxy]\napi_key = \"sk-SECRET",
            "[providers.my-proxy]\nmodels = \"sk-SECRET\"",
        ] {
            let (list, problem) = with_profiles(toml, None);
            assert_eq!(values(&list), ["my-proxy:listed"]);
            let problem = problem.unwrap();
            assert!(problem.contains("not valid"), "{problem}");
            assert!(!problem.contains("SECRET") && !problem.contains('\n'));
        }
    }

    #[test]
    fn a_missing_config_is_no_problem_but_an_unreadable_one_is() {
        let dir = tempfile::tempdir().unwrap();
        let mut list = Vec::new();
        let missing = dir.path().join("config.toml");
        assert_eq!(add_profile_models(&mut list, None, &missing), None);
        let problem = add_profile_models(&mut list, None, dir.path());
        assert!(problem.unwrap().contains("cannot read"));
        assert_eq!(list, Vec::new());
    }

    #[test]
    fn every_route_value_reads_back_as_itself() {
        for (model, provider, method) in [
            ("claude-a", "Anthropic", "claude-api"),
            ("claude-a", "Anthropic", "claude-oauth@work"),
            ("gpt-a", "OpenAI", "openai-api-key"),
            ("gpt-a", "Copilot", "copilot"),
            ("qwen", "Mine", "openai-compatible:my-proxy"),
            ("claude-a", "auto", "openrouter"),
            ("o3", "Azure", "openrouter"),
            ("us.anthropic.claude-a-v1:0", "Bedrock", "bedrock"),
            ("gemini-a", "Gemini", "code-assist-oauth"),
        ] {
            let value = spec(&route(model, provider, method));
            let read = ModelSpec::parse_with(&value, |name| name == "my-proxy")
                .map(|read| read.to_string());
            assert_eq!(read, Ok(value));
        }
    }

    #[test]
    fn the_shown_name_is_the_model_id_alone() {
        for (spec, shown) in [
            (
                "claude-oauth@claude-jdoe:claude-haiku-5-5",
                "claude-haiku-5-5",
            ),
            ("claude-api:claude-a", "claude-a"),
            ("openrouter:vendor/model:free", "vendor/model:free"),
            ("vendor/model:free", "vendor/model:free"),
            ("ollama:llama3:8b", "llama3:8b"),
            ("llama3:8b", "llama3:8b"),
            ("us.anthropic.claude-a-v1:0", "us.anthropic.claude-a-v1:0"),
            ("gpt-a", "gpt-a"),
        ] {
            assert_eq!(model_name(spec), shown);
        }
    }

    #[test]
    fn one_route_is_marked_as_current() {
        let routes = [
            route("claude-a", "Anthropic", "claude-oauth"),
            route("claude-a", "Anthropic", "claude-api"),
            route("claude-b", "Anthropic", "claude-api"),
        ];
        let current = |chosen, runtime, auth| {
            choices(&routes, &[], chosen, runtime, auth)
                .into_iter()
                .filter(|choice| choice.current)
                .map(|choice| choice.value)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            current(None, Some("claude-a"), Some("api_key")),
            ["claude-api:claude-a"]
        );
        assert_eq!(
            current(Some("claude-b"), Some("claude-a"), None),
            ["claude-api:claude-b"]
        );
        assert_eq!(
            current(Some("claude-api:claude-a"), None, Some("oauth")),
            ["claude-api:claude-a"]
        );
        assert_eq!(current(None, Some("other"), None), Vec::<String>::new());
    }
}
