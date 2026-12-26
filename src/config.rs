use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
pub struct Config {
    pub default: Option<String>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    pub mcp: BTreeMap<String, McpServerConfig>,
    #[serde(default)]
    pub lsp: BTreeMap<String, LspServerConfig>,
    #[serde(default)]
    pub skills: SkillsConfig,
    /// Runtime settings of subagents by name; their definitions are `agents/<name>.md` files.
    #[serde(default)]
    pub agents: BTreeMap<String, AgentConfig>,
    /// Whether consecutive `agent` calls run in parallel. A server with one slot (llama.cpp
    /// `-np 1`) serializes them anyway, and each one evicts the others' KV cache.
    #[serde(default = "enabled")]
    pub agents_parallel: bool,
    /// Fraction of the context window (e.g. `0.8`) at which history is compacted after a turn;
    /// absent = off.
    pub auto_compact: Option<f32>,
    /// Saved sessions untouched for more than this many days are deleted at startup;
    /// absent or `null` default to 30 days, `0` deletes everything.
    #[serde(default = "session_max_age_days", deserialize_with = "session_age")]
    pub session_max_age_days: u64,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    /// Other agents whose skill dirs are searched too, as `.<name>/skills` in the project and home.
    pub compat: Vec<String>,
    /// Skill names to skip.
    pub disabled: Vec<String>,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            compat: vec!["agents".into()],
            disabled: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[default]
    Openai,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderConfig {
    #[serde(default)]
    pub kind: ProviderKind,
    pub base_url: String,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    /// The provider's models; when empty, the list is fetched from the server at startup.
    #[serde(default)]
    pub models: Vec<ModelConfig>,
    /// Inherited by models that set no `think` of their own.
    pub think: Option<ThinkConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelConfig {
    pub id: String,
    pub name: Option<String>,
    pub max_tokens: Option<u32>,
    /// Actual model context size; requests pause rather than discard history when it fills.
    pub context_window: Option<u32>,
    pub temperature: Option<f32>,
    pub think: Option<ThinkConfig>,
    /// Overrides the top-level `auto_compact` for this model.
    pub auto_compact: Option<f32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "ThinkSpec")]
pub struct ThinkConfig {
    /// Level used when the model is selected; absent = server default.
    pub default: Option<String>,
    /// Level name → fields merged into the request body as-is, since every
    /// server/model spells reasoning control differently.
    pub levels: IndexMap<String, Value>,
}

impl ThinkConfig {
    /// Levels the server reports for `reasoning_effort`, with no client-chosen default.
    pub(crate) fn from_reasoning_effort_levels(names: Vec<String>) -> Self {
        Self {
            default: None,
            levels: effort_levels(names),
        }
    }
}

/// `think` accepts explicit patches, a preset name, or a list of `reasoning_effort` values.
/// A table can select a preset with `kind` and restrict its levels with a list.
#[derive(Deserialize)]
#[serde(untagged)]
enum ThinkSpec {
    Preset(String),
    Efforts(Vec<String>),
    Full {
        kind: Option<String>,
        default: Option<String>,
        levels: Option<Levels>,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Levels {
    Efforts(Vec<String>),
    Patches(IndexMap<String, Value>),
}

impl TryFrom<ThinkSpec> for ThinkConfig {
    type Error = String;

    fn try_from(spec: ThinkSpec) -> Result<Self, String> {
        Ok(match spec {
            ThinkSpec::Full {
                kind,
                default,
                levels,
            } => {
                let levels = match (kind.as_deref(), levels) {
                    (Some(kind), Some(Levels::Efforts(names))) => {
                        if kind == "reasoning_effort" {
                            effort_levels(names)
                        } else {
                            let mut preset = think_preset(kind)?;
                            let available = preset.keys().cloned().collect::<Vec<_>>().join(", ");
                            let mut selected = IndexMap::new();
                            for name in names {
                                let patch = preset.shift_remove(&name).ok_or_else(|| {
                                    format!("unknown or duplicate think level `{name}` for `{kind}`; available: {available}")
                                })?;
                                selected.insert(name, patch);
                            }
                            selected
                        }
                    }
                    (Some(kind), None) => think_preset(kind)?,
                    (Some(_), Some(Levels::Patches(_))) => {
                        return Err("think with `kind` expects `levels` to be a list".into());
                    }
                    (None, Some(Levels::Efforts(efforts))) => effort_levels(efforts),
                    (None, Some(Levels::Patches(levels))) => levels,
                    (None, None) => return Err("think requires `kind` or `levels`".into()),
                };
                if kind.is_some() && levels.is_empty() {
                    return Err("think `levels` must not be empty".into());
                }
                if kind.is_some()
                    && let Some(name) = &default
                    && !levels.contains_key(name)
                {
                    return Err(format!("default think level `{name}` is not in `levels`"));
                }
                Self { default, levels }
            }
            ThinkSpec::Preset(name) => Self {
                default: None,
                levels: if name == "qwen" {
                    // Preserve the original on/off shorthand without adding sampling fields.
                    qwen_switch_levels()
                } else {
                    think_preset(&name)?
                },
            },
            ThinkSpec::Efforts(efforts) => Self {
                default: None,
                levels: effort_levels(efforts),
            },
        })
    }
}

fn effort_levels(efforts: Vec<String>) -> IndexMap<String, Value> {
    efforts
        .into_iter()
        .map(|e| {
            let patch = json!({ "reasoning_effort": e });
            (e, patch)
        })
        .collect()
}

fn think_preset(name: &str) -> Result<IndexMap<String, Value>, String> {
    match name {
        "openai" => Ok(named_levels(
            &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            |level| json!({ "reasoning_effort": api_effort(level) }),
        )),
        // Google's OpenAI-compatible endpoint accepts the flat effort parameter too.
        "gemini" => Ok(named_levels(
            &["off", "minimal", "low", "medium", "high", "xhigh"],
            |level| json!({ "reasoning_effort": api_effort(level) }),
        )),
        "deepseek" => Ok(named_levels(&["off", "low", "high", "max"], |level| {
            if level == "off" {
                json!({ "thinking": { "type": "disabled" } })
            } else {
                json!({ "thinking": { "type": "enabled" }, "reasoning_effort": level })
            }
        })),
        // The Anthropic Chat Completions compatibility layer rejects adaptive thinking.
        // Use its supported budget-based form; budget_tokens must be below max_tokens.
        "claude" => Ok(named_levels(
            &["off", "low", "medium", "high", "xhigh"],
            |level| match level {
                "off" => json!({ "thinking": { "type": "disabled" } }),
                _ => {
                    let budget = match level {
                        "low" => 1024,
                        "medium" => 2048,
                        "high" => 4096,
                        _ => 8192,
                    };
                    json!({ "thinking": { "type": "enabled", "budget_tokens": budget } })
                }
            },
        )),
        "openrouter" => Ok(named_levels(
            &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            |level| json!({ "reasoning": { "effort": api_effort(level) } }),
        )),
        "reasoning_effort" => Ok(effort_levels(
            ["low", "medium", "high"].map(String::from).to_vec(),
        )),
        // Qwen-style thinking and sampling on llama.cpp, including Bonsai derivatives.
        "qwen" => Ok(["off", "low", "medium", "high", "xhigh"]
            .into_iter()
            .map(|level| {
                let enabled = level != "off";
                let mut patch = json!({
                    "temperature": if enabled { 1.0 } else { 0.7 },
                    "top_p": if enabled { 0.95 } else { 0.8 },
                    "top_k": 20,
                    "min_p": 0.0,
                    "presence_penalty": if enabled { 0.0 } else { 1.5 },
                    "repeat_penalty": 1.0,
                    "chat_template_kwargs": {
                        "enable_thinking": enabled,
                        "preserve_thinking": true
                    }
                });
                if enabled {
                    patch["reasoning_effort"] = json!(level);
                    let budget = match level {
                        "low" => Some(512),
                        "medium" => Some(1024),
                        "high" => Some(2048),
                        _ => None,
                    };
                    if let Some(budget) = budget {
                        patch["thinking_budget_tokens"] = json!(budget);
                        patch["reasoning_budget_message"] =
                            json!("Conclude your reasoning and provide the answer or tool call.");
                    }
                }
                (level.to_string(), patch)
            })
            .collect()),
        _ => Err(format!(
            "unknown think preset `{name}`; available: openai, qwen, deepseek, claude, gemini, openrouter, reasoning_effort"
        )),
    }
}

fn named_levels(names: &[&str], patch: impl Fn(&str) -> Value) -> IndexMap<String, Value> {
    names
        .iter()
        .map(|name| (name.to_string(), patch(name)))
        .collect()
}

fn api_effort(level: &str) -> &str {
    if level == "off" { "none" } else { level }
}

fn qwen_switch_levels() -> IndexMap<String, Value> {
    [("on", true), ("off", false)]
        .into_iter()
        .map(|(level, enabled)| {
            (
                level.to_string(),
                json!({ "chat_template_kwargs": {
                    "enable_thinking": enabled, "preserve_thinking": true
                } }),
            )
        })
        .collect()
}

/// One MCP server: `command` (stdio) or `url` (streamable HTTP), checked when connecting.
#[derive(Debug, Clone, Deserialize)]
pub struct McpServerConfig {
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Header name → environment variable holding its value, to keep secrets out of config.
    #[serde(default)]
    pub headers_env: BTreeMap<String, String>,
    /// Browser OAuth for HTTP MCP servers; login is explicit, outside the TUI.
    pub oauth: Option<McpOAuthConfig>,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub approval: McpApproval,
    /// Exact names of the server's tools to expose; absent = all.
    pub tools: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct McpOAuthConfig {
    /// Omit for dynamic client registration.
    pub client_id: Option<String>,
    pub client_secret_env: Option<String>,
    pub client_secret_file: Option<PathBuf>,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// HTTP loopback callback; port 0 chooses an available port during login.
    #[serde(default = "oauth_redirect_uri")]
    pub redirect_uri: String,
}

fn oauth_redirect_uri() -> String {
    "http://127.0.0.1:0/callback".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    #[serde(default = "enabled")]
    pub enabled: bool,
    /// `provider/model`; absent = the calling agent's model.
    pub model: Option<String>,
    /// Key of the model's `think.levels`.
    pub think: Option<String>,
    /// Merged into the request body after the `think` level.
    pub extra: Option<Value>,
}

fn enabled() -> bool {
    true
}

fn session_max_age_days() -> u64 {
    30
}

/// Accepts an explicit `null` as "not set", so the default also covers it.
fn session_age<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u64>::deserialize(deserializer)?.unwrap_or_else(session_max_age_days))
}

#[derive(Debug, Clone, Deserialize)]
pub struct LspServerConfig {
    #[serde(default = "enabled")]
    pub enabled: bool,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Extension (without a dot) to LSP language identifier.
    #[serde(default)]
    pub filetypes: BTreeMap<String, String>,
    pub initialization_options: Option<Value>,
    #[serde(default)]
    pub settings: Value,
}

pub fn validate_lsp(servers: &BTreeMap<String, LspServerConfig>) -> Result<()> {
    let mut extensions = BTreeMap::new();
    for (name, cfg) in servers.iter().filter(|(_, c)| c.enabled) {
        if cfg.command.trim().is_empty() {
            return Err(anyhow!("lsp.{name}: command must not be empty"));
        }
        for (ext, language) in &cfg.filetypes {
            if ext.is_empty() || ext.starts_with('.') || language.is_empty() {
                return Err(anyhow!(
                    "lsp.{name}: expected extension without a dot and nonempty language identifier"
                ));
            }
            if let Some(other) = extensions.insert(ext, name) {
                return Err(anyhow!(
                    "LSP extension `{ext}` is assigned to both `{other}` and `{name}`"
                ));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum McpApproval {
    /// Ask only for tools not annotated read-only.
    #[default]
    Auto,
    Always,
    Never,
}

impl ProviderConfig {
    pub fn resolve_api_key(&self) -> Option<String> {
        self.api_key.clone().or_else(|| {
            self.api_key_env
                .as_ref()
                .and_then(|v| std::env::var(v).ok())
        })
    }

    /// `m` with provider-wide settings filled in where it has none.
    fn model(&self, m: &ModelConfig) -> ModelConfig {
        let mut m = m.clone();
        if m.think.is_none() {
            m.think = self.think.clone();
        }
        m
    }
}

/// Written to the global layer on first run when no config exists anywhere.
const DEFAULT_CONFIG: &str = "{\n  \"providers\": {}\n}\n";

impl Config {
    /// Merges the global, project and local layers, later ones overriding earlier ones key by
    /// key. Objects merge recursively; anything else, arrays included, is replaced, so a layer
    /// that redefines a provider's `models` replaces the whole list.
    pub fn load() -> Result<Self> {
        // Not `dirs::config_dir()`: on macOS that is `~/Library/Application Support`.
        let global = dirs::home_dir().map(|h| h.join(".config/xarness"));
        Self::load_from(global, Path::new("."))
    }

    fn load_from(global: Option<PathBuf>, project: &Path) -> Result<Self> {
        let layers = [
            global
                .iter()
                .flat_map(|d| [d.join("config.json"), d.join("config.toml")])
                .collect(),
            [".xarness/config.json", ".xarness/config.toml"]
                .map(|p| project.join(p))
                .to_vec(),
            [".xarness/config.local.json", ".xarness/config.local.toml"]
                .map(|p| project.join(p))
                .to_vec(),
        ];
        let mut merged: Option<Value> = None;
        for path in layers
            .iter()
            .filter_map(|candidates: &Vec<PathBuf>| candidates.iter().find(|p| p.is_file()))
        {
            let layer = read_layer(path)?;
            match &mut merged {
                Some(m) => merge(m, layer),
                None => merged = Some(layer),
            }
        }
        let merged = merged.unwrap_or_else(|| {
            // Best effort: the template only helps the user get started, a failure to write it
            // must not stop the app from launching with no providers.
            if let Some(dir) = &global {
                let _ = std::fs::create_dir_all(dir)
                    .and_then(|()| std::fs::write(dir.join("config.json"), DEFAULT_CONFIG));
            }
            Value::Object(Default::default())
        });
        let config: Self = serde_json::from_value(merged).context("invalid config")?;
        validate_lsp(&config.lsp)?;
        Ok(config)
    }

    /// `spec` is `provider/model`; the model id itself may contain `/` (e.g. litellm's `openai/gpt-4o`).
    pub fn resolve_model(&self, spec: &str) -> Result<(String, ModelConfig)> {
        let (provider, model) = spec
            .split_once('/')
            .ok_or_else(|| anyhow!("expected provider/model, got `{spec}`"))?;
        let p = self
            .providers
            .get(provider)
            .ok_or_else(|| anyhow!("unknown provider `{provider}`"))?;
        let m = p
            .models
            .iter()
            .find(|m| m.id == model)
            .ok_or_else(|| anyhow!("unknown model `{model}` in provider `{provider}`"))?;
        Ok((provider.to_string(), p.model(m)))
    }

    /// `None` when no models are configured at all.
    pub fn default_model(&self) -> Result<Option<(String, ModelConfig)>> {
        if let Some(spec) = &self.default {
            return self.resolve_model(spec).map(Some);
        }
        Ok(self
            .providers
            .iter()
            .find_map(|(name, p)| p.models.first().map(|m| (name.clone(), p.model(m)))))
    }

    pub fn all_models(&self) -> impl Iterator<Item = String> + '_ {
        self.providers
            .iter()
            .flat_map(|(p, cfg)| cfg.models.iter().map(move |m| format!("{p}/{}", m.id)))
    }
}

fn read_layer(path: &Path) -> Result<Value> {
    let raw =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let parsed = if path.extension().is_some_and(|e| e == "json") {
        serde_json::from_str(&raw).map_err(anyhow::Error::from)
    } else {
        toml::from_str(&raw).map_err(anyhow::Error::from)
    };
    parsed.with_context(|| format!("parsing {}", path.display()))
}

pub(crate) fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(slot) => merge(slot, v),
                    None => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn api_presets_offer_named_levels_without_explicit_patches() {
        for (kind, names) in [
            (
                "openai",
                vec!["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            ),
            ("qwen", vec!["off", "low", "medium", "high", "xhigh"]),
            ("deepseek", vec!["off", "low", "high", "max"]),
            ("claude", vec!["off", "low", "medium", "high", "xhigh"]),
            (
                "gemini",
                vec!["off", "minimal", "low", "medium", "high", "xhigh"],
            ),
            (
                "openrouter",
                vec!["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            ),
        ] {
            let think: ThinkConfig = serde_json::from_value(json!({
                "kind": kind, "default": "high"
            }))
            .unwrap();
            assert_eq!(think.default.as_deref(), Some("high"), "{kind}");
            assert_eq!(
                think.levels.keys().map(String::as_str).collect::<Vec<_>>(),
                names,
                "{kind}"
            );
            if kind != "qwen" {
                let shorthand: ThinkConfig = serde_json::from_value(json!(kind)).unwrap();
                assert_eq!(shorthand.default, None);
                assert_eq!(shorthand.levels, think.levels, "{kind}");
            }
        }
    }

    #[test]
    fn server_reported_levels_build_a_think_with_no_default() {
        let think = ThinkConfig::from_reasoning_effort_levels(vec![
            "low".into(),
            "medium".into(),
            "high".into(),
        ]);
        assert_eq!(think.default, None);
        assert_eq!(
            think.levels.keys().map(String::as_str).collect::<Vec<_>>(),
            ["low", "medium", "high"]
        );
        assert_eq!(&think.levels["low"], &json!({ "reasoning_effort": "low" }));
        assert_eq!(
            &think.levels["high"],
            &json!({ "reasoning_effort": "high" })
        );
    }

    #[test]
    fn deepseek_levels_can_be_restricted_and_reordered() {
        let think: ThinkConfig = serde_json::from_value(json!({
            "kind": "deepseek", "default": "high", "levels": ["high", "off", "low"]
        }))
        .unwrap();
        assert_eq!(
            think.levels.keys().map(String::as_str).collect::<Vec<_>>(),
            ["high", "off", "low"]
        );
        assert_eq!(
            think.levels["low"],
            json!({"thinking": {"type": "enabled"}, "reasoning_effort": "low"})
        );
    }

    #[test]
    fn claude_levels_use_compatibility_budgets_instead_of_adaptive_thinking() {
        let think: ThinkConfig = serde_json::from_value(json!({ "kind": "claude" })).unwrap();
        assert_eq!(
            think.levels["low"],
            json!({ "thinking": { "type": "enabled", "budget_tokens": 1024 } })
        );
        assert_eq!(think.levels["medium"]["thinking"]["budget_tokens"], 2048);
        assert_eq!(think.levels["high"]["thinking"]["budget_tokens"], 4096);
        assert_eq!(think.levels["xhigh"]["thinking"]["budget_tokens"], 8192);
    }

    #[test]
    fn qwen_preset_expands_sampling_and_budgets() {
        let think: ThinkConfig = serde_json::from_value(json!({
            "kind": "qwen",
            "default": "medium",
            "levels": ["off", "low", "medium", "high", "xhigh"]
        }))
        .unwrap();
        assert_eq!(think.default.as_deref(), Some("medium"));
        assert_eq!(
            think.levels.keys().map(String::as_str).collect::<Vec<_>>(),
            ["off", "low", "medium", "high", "xhigh"]
        );
        assert_eq!(
            think.levels["off"],
            json!({
                "temperature": 0.7, "top_p": 0.8, "top_k": 20, "min_p": 0.0,
                "presence_penalty": 1.5, "repeat_penalty": 1.0,
                "chat_template_kwargs": { "enable_thinking": false, "preserve_thinking": true }
            })
        );
        assert_eq!(
            think.levels["low"],
            json!({
                "temperature": 1.0, "top_p": 0.95, "top_k": 20, "min_p": 0.0,
                "presence_penalty": 0.0, "repeat_penalty": 1.0,
                "reasoning_effort": "low",
                "chat_template_kwargs": { "enable_thinking": true, "preserve_thinking": true },
                "thinking_budget_tokens": 512,
                "reasoning_budget_message": "Conclude your reasoning and provide the answer or tool call."
            })
        );
        assert_eq!(think.levels["medium"]["thinking_budget_tokens"], 1024);
        assert_eq!(think.levels["high"]["thinking_budget_tokens"], 2048);
        for level in ["low", "medium", "high", "xhigh"] {
            assert_eq!(think.levels[level]["reasoning_effort"], level);
        }
        let xhigh = &think.levels["xhigh"];
        assert_eq!(xhigh["reasoning_effort"], "xhigh");
        assert_eq!(xhigh["chat_template_kwargs"]["enable_thinking"], true);
        for patch in think.levels.values() {
            assert_eq!(patch["chat_template_kwargs"]["preserve_thinking"], true);
        }
        assert!(
            !xhigh
                .as_object()
                .unwrap()
                .contains_key("thinking_budget_tokens")
        );
        assert!(
            !xhigh
                .as_object()
                .unwrap()
                .contains_key("reasoning_budget_message")
        );
    }

    #[test]
    fn typed_think_filters_levels_and_inherits_at_model_resolution() {
        let config: Config = serde_json::from_value(json!({
            "providers": { "local": {
                "base_url": "http://localhost/v1",
                "think": { "kind": "qwen", "default": "off", "levels": ["xhigh", "off"] },
                "models": [
                    { "id": "inherited" },
                    { "id": "override", "think": "qwen" }
                ]
            } }
        }))
        .unwrap();
        let (_, model) = config.resolve_model("local/inherited").unwrap();
        let think = model.think.unwrap();
        assert_eq!(think.default.as_deref(), Some("off"));
        assert_eq!(
            think.levels.keys().map(String::as_str).collect::<Vec<_>>(),
            ["xhigh", "off"]
        );
        let (_, model) = config.resolve_model("local/override").unwrap();
        let think = model.think.unwrap();
        assert_eq!(think.levels.len(), 2);
        assert_eq!(think.default, None);
        assert_eq!(
            think.levels["on"],
            json!({ "chat_template_kwargs": { "enable_thinking": true, "preserve_thinking": true } })
        );
    }

    #[test]
    fn think_keeps_legacy_forms_and_literal_effort_names() {
        let expected = json!({ "reasoning_effort": "custom" });
        for spec in [
            json!(["custom"]),
            json!({ "default": "custom", "levels": ["custom"] }),
            json!({ "default": "custom", "levels": { "custom": expected.clone() } }),
            json!({ "kind": "reasoning_effort", "levels": ["custom"] }),
        ] {
            let think: ThinkConfig = serde_json::from_value(spec).unwrap();
            assert_eq!(think.levels["custom"], expected);
        }
        let think: ThinkConfig = serde_json::from_value(json!("qwen")).unwrap();
        assert_eq!(think.default, None);
        assert_eq!(think.levels.len(), 2);
        assert_eq!(
            think.levels["off"],
            json!({ "chat_template_kwargs": { "enable_thinking": false, "preserve_thinking": true } })
        );
        let typed: ThinkConfig = serde_json::from_value(json!({ "kind": "qwen" })).unwrap();
        assert_eq!(
            typed.levels.keys().map(String::as_str).collect::<Vec<_>>(),
            ["off", "low", "medium", "high", "xhigh"]
        );
    }

    #[test]
    fn typed_think_rejects_invalid_presets_levels_and_defaults() {
        for (spec, message) in [
            (json!({ "kind": "unknown" }), "unknown think preset"),
            (
                json!({ "kind": "deepseek", "levels": ["medium"] }),
                "think level `medium`",
            ),
            (
                json!({ "kind": "gemini", "levels": ["max"] }),
                "think level `max`",
            ),
            (
                json!({ "kind": "openai", "levels": ["high", "high"] }),
                "duplicate think level",
            ),
            (
                json!({ "kind": "openrouter", "levels": ["low"], "default": "high" }),
                "default think level",
            ),
            (
                json!({ "kind": "claude", "levels": [] }),
                "must not be empty",
            ),
            (
                json!({ "kind": "reasoning_effort", "levels": [] }),
                "must not be empty",
            ),
            (
                json!({ "kind": "qwen", "levels": ["turbo"] }),
                "think level `turbo`",
            ),
            (
                json!({ "kind": "qwen", "levels": ["off", "off"] }),
                "duplicate think level",
            ),
            (
                json!({ "kind": "qwen", "levels": ["off"], "default": "low" }),
                "default think level",
            ),
            (
                json!({ "kind": "qwen", "levels": { "off": {} } }),
                "expects `levels` to be a list",
            ),
            (json!({}), "requires `kind` or `levels`"),
        ] {
            let error = serde_json::from_value::<ThinkConfig>(spec).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[test]
    fn json_takes_precedence_in_every_layer_with_toml_fallback() {
        let root = std::env::temp_dir().join(format!(
            "xarness-config-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let global = root.join("global");
        let project = root.join("project");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(project.join(".xarness")).unwrap();
        for (dir, stem, layer) in [
            (global.clone(), "config", "global"),
            (project.join(".xarness"), "config", "project"),
            (project.join(".xarness"), "config.local", "local"),
        ] {
            let json_path = dir.join(format!("{stem}.json"));
            let json = json!({"default": format!("{layer}-json")}).to_string();
            std::fs::write(&json_path, &json).unwrap();
            std::fs::write(
                dir.join(format!("{stem}.toml")),
                format!("default = '{layer}-toml'\n"),
            )
            .unwrap();
            let load = || Config::load_from(Some(global.clone()), &project);
            assert_eq!(load().unwrap().default.unwrap(), format!("{layer}-json"));
            std::fs::remove_file(&json_path).unwrap();
            assert_eq!(load().unwrap().default.unwrap(), format!("{layer}-toml"));
            std::fs::write(&json_path, "invalid json").unwrap();
            assert!(load().unwrap_err().to_string().contains("parsing"));
            std::fs::write(&json_path, &json).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merge_overrides_by_key() {
        let mut base = json!({
            "default": "a/x",
            "providers": { "a": { "base_url": "http://a", "models": [{ "id": "x" }, { "id": "y" }] } }
        });
        merge(
            &mut base,
            json!({ "default": "a/z", "providers": { "a": { "models": [{ "id": "z" }] }, "b": { "base_url": "http://b" } } }),
        );
        assert_eq!(
            base,
            json!({
                "default": "a/z",
                "providers": {
                    "a": { "base_url": "http://a", "models": [{ "id": "z" }] },
                    "b": { "base_url": "http://b" }
                }
            })
        );
    }

    #[test]
    fn lsp_config_layers_defaults_and_extension_conflicts() {
        let mut base = json!({"lsp":{"rust":{"command":"rust-analyzer","filetypes":{"rs":"rust"},"args":["old"],"env":{"A":"1"},"settings":{"rust-analyzer":{"cargo":{"allFeatures":false}}}}}});
        merge(
            &mut base,
            json!({"lsp":{"rust":{"args":["new"],"env":{"B":"2"},"settings":{"rust-analyzer":{"cargo":{"allFeatures":true}}}},"go":{"command":"gopls","filetypes":{"go":"go"}}}}),
        );
        let mut config: Config = serde_json::from_value(base).unwrap();
        validate_lsp(&config.lsp).unwrap();
        let rust = &config.lsp["rust"];
        assert!(rust.enabled);
        assert_eq!(rust.args, ["new"]);
        assert_eq!(rust.env.len(), 2);
        assert_eq!(rust.settings["rust-analyzer"]["cargo"]["allFeatures"], true);
        config.lsp.insert("other".into(), rust.clone());
        assert!(
            validate_lsp(&config.lsp)
                .unwrap_err()
                .to_string()
                .contains("both")
        );
        config.lsp.get_mut("other").unwrap().enabled = false;
        validate_lsp(&config.lsp).unwrap();
        let config: Config = serde_json::from_str("{}").unwrap();
        assert!(config.lsp.is_empty());
        let toml: LspServerConfig =
            toml::from_str("command = 'gopls'\nfiletypes = { go = 'go' }").unwrap();
        assert!(toml.enabled);
    }

    #[test]
    fn session_cleanup_defaults_to_thirty_days_and_null_counts_as_absent() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.session_max_age_days, 30);
        let config: Config = serde_json::from_str(r#"{"session_max_age_days": 7}"#).unwrap();
        assert_eq!(config.session_max_age_days, 7);
        let config: Config = serde_json::from_str(r#"{"session_max_age_days": 0}"#).unwrap();
        assert_eq!(config.session_max_age_days, 0);
        // An explicit null is the same as leaving the field out.
        let config: Config = serde_json::from_str(r#"{"session_max_age_days": null}"#).unwrap();
        assert_eq!(config.session_max_age_days, 30);
        let toml: Config = toml::from_str("session_max_age_days = 14").unwrap();
        assert_eq!(toml.session_max_age_days, 14);
    }
}
