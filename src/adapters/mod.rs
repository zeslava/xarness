pub mod lsp;
pub mod mcp;
pub mod openai;

use std::sync::Arc;

use futures::FutureExt;
use futures::future::{BoxFuture, join_all};

use crate::config::{Config, ModelConfig, ProviderConfig, ProviderKind, ThinkConfig};
use crate::domain::ports::{LlmProvider, RemoteModel};

pub fn build_provider(cfg: &ProviderConfig) -> Arc<dyn LlmProvider> {
    match cfg.kind {
        ProviderKind::Openai => Arc::new(openai::OpenAiProvider::new(
            &cfg.base_url,
            cfg.resolve_api_key(),
        )),
    }
}

/// A provider's startup fetch: its model list and the reported `reasoning_effort` levels.
type ModelFetch = BoxFuture<'static, (Vec<RemoteModel>, Option<Vec<String>>)>;

/// Providers without models of their own have the list fetched from the server, in parallel with
/// the `reasoning_effort` levels the server reports; an explicit list wins and no request is made.
/// A derived `think` is set only when the provider has no config `think` of its own. A server that
/// is unreachable or reports nothing leaves the provider without models or a derived `think`;
/// the app still starts.
pub async fn fill_models(config: &mut Config) {
    let mut names: Vec<String> = Vec::new();
    let mut fetches: Vec<ModelFetch> = Vec::new();
    for (name, p) in &config.providers {
        if p.models.is_empty() {
            let provider = build_provider(p);
            names.push(name.clone());
            fetches.push(
                async move {
                    let (models, levels) =
                        futures::join!(provider.list_models(), provider.reasoning_effort_levels());
                    (models, levels)
                }
                .boxed(),
            );
        }
    }
    if names.is_empty() {
        return;
    }
    for (name, (models, levels)) in names.into_iter().zip(join_all(fetches).await) {
        let Some(p) = config.providers.get_mut(&name) else {
            continue;
        };
        p.models = models
            .into_iter()
            .map(|m| ModelConfig {
                id: m.id,
                name: m.name,
                max_tokens: None,
                context_window: m.context_window,
                temperature: None,
                think: None,
                auto_compact: None,
            })
            .collect();
        if p.think.is_none()
            && let Some(levels) = levels
            && !levels.is_empty()
        {
            p.think = Some(ThinkConfig::from_reasoning_effort_levels(levels));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProviderKind, SkillsConfig};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Answers `/v1/models` with a vLLM-style list and `/props` with a 404, accepting both
    /// connections so the parallel `/props` fetch does not stall on its timeout. Records the
    /// Authorization header of the models request.
    async fn list_server() -> (String, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let auth_seen = Arc::new(AtomicBool::new(false));
        let auth = auth_seen.clone();
        tokio::spawn(async move {
            let models_body = serde_json::json!({
                "data": [
                    { "id": "server-model", "max_model_len": 128_000 },
                    { "id": "second", "name": "Second" }
                ]
            })
            .to_string();
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut bytes = Vec::new();
                let mut buf = [0; 4096];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buf[..n]);
                    if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&bytes).into_owned();
                let is_props = req.starts_with("GET /props");
                if !is_props
                    && req.lines().any(|l| {
                        l.split_once(':').is_some_and(|(k, v)| {
                            k.trim().eq_ignore_ascii_case("authorization")
                                && v.trim() == "Bearer secret-key"
                        })
                    })
                {
                    auth.store(true, Ordering::SeqCst);
                }
                let (status, body) = if is_props {
                    ("HTTP/1.1 404 Not Found", "")
                } else {
                    ("HTTP/1.1 200 OK", models_body.as_str())
                };
                let _ = stream
                    .write_all(
                        format!(
                            "{status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        (base, auth_seen)
    }

    #[tokio::test]
    async fn context_discovery_authenticates_and_selects_the_requested_model() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            let mut buf = [0; 1024];
            while !request.contains("\r\n\r\n") {
                let n = stream.read(&mut buf).await.unwrap();
                assert!(n > 0);
                request.push_str(std::str::from_utf8(&buf[..n]).unwrap());
            }
            assert!(request.starts_with("GET /props?model=org%2FQwen4 "));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer secret-key")
            );
            let body = r#"{"default_generation_settings":{"n_ctx":200000}}"#;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let provider = openai::OpenAiProvider::new(&base, Some("secret-key".into()));
        assert_eq!(provider.context_window("org/Qwen4").await, Some(200000));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn missing_props_falls_back_to_matching_model_only() {
        for (id, expected) in [("server-model", Some(128000)), ("other", None)] {
            let (base, _) = list_server().await;
            let provider = openai::OpenAiProvider::new(&base, None);
            assert_eq!(provider.context_window(id).await, expected);
        }
    }

    /// A llama.cpp-style server: `/v1/models` lists one model, `/props` answers with the given
    /// `chat_template_caps` (or a 404 when `None`). Returns the base URL and a `/props` hit counter.
    async fn llama_server(caps: Option<serde_json::Value>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let props_hits = Arc::new(AtomicUsize::new(0));
        let hits = props_hits.clone();
        tokio::spawn(async move {
            let models_body =
                serde_json::json!({ "data": [{ "id": "server-model", "max_model_len": 128_000 }] })
                    .to_string();
            let props_body = caps.map(|v| v.to_string());
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut bytes = Vec::new();
                let mut buf = [0; 4096];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buf[..n]);
                    if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&bytes).into_owned();
                let is_props = req.starts_with("GET /props");
                if is_props {
                    hits.fetch_add(1, Ordering::SeqCst);
                }
                let (status, body) = if is_props {
                    match &props_body {
                        Some(body) => ("HTTP/1.1 200 OK", body.as_str()),
                        None => ("HTTP/1.1 404 Not Found", ""),
                    }
                } else {
                    ("HTTP/1.1 200 OK", models_body.as_str())
                };
                let _ = stream
                    .write_all(
                        format!(
                            "{status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        (base, props_hits)
    }

    fn provider(
        base_url: String,
        api_key: Option<String>,
        models: Vec<ModelConfig>,
    ) -> ProviderConfig {
        ProviderConfig {
            kind: ProviderKind::Openai,
            base_url,
            api_key,
            api_key_env: None,
            models,
            think: None,
        }
    }

    fn explicit_model(id: &str) -> ModelConfig {
        ModelConfig {
            id: id.into(),
            name: None,
            max_tokens: None,
            context_window: None,
            temperature: None,
            think: None,
            auto_compact: None,
        }
    }

    #[tokio::test]
    async fn empty_providers_ask_the_server_while_explicit_lists_do_not() {
        let (filled_base, auth_seen) = list_server().await;
        // For the explicit provider: any connection means we asked it, which is forbidden.
        let explicit_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let explicit_base = format!("http://{}/v1", explicit_listener.local_addr().unwrap());
        let explicit_hit = Arc::new(AtomicBool::new(false));
        let hit = explicit_hit.clone();
        tokio::spawn(async move {
            let _ = explicit_listener.accept().await;
            hit.store(true, Ordering::SeqCst);
        });
        // A bound-then-dropped port: connections are refused.
        let dead = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            drop(l);
            format!("http://{addr}/v1")
        };

        let mut config = Config {
            default: None,
            providers: [
                (
                    "filled",
                    provider(filled_base, Some("secret-key".into()), Vec::new()),
                ),
                (
                    "explicit",
                    provider(explicit_base, None, vec![explicit_model("mine")]),
                ),
                ("dead", provider(dead, None, Vec::new())),
            ]
            .into_iter()
            .map(|(n, p)| (n.to_string(), p))
            .collect(),
            mcp: Default::default(),
            lsp: Default::default(),
            skills: SkillsConfig::default(),
            agents: Default::default(),
            agents_parallel: true,
            auto_compact: None,
            session_max_age_days: 30,
        };

        fill_models(&mut config).await;

        let filled = &config.providers["filled"];
        assert_eq!(
            filled
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["server-model", "second"]
        );
        assert_eq!(filled.models[0].context_window, Some(128_000));
        assert_eq!(filled.models[1].context_window, None);
        assert_eq!(filled.models[1].name.as_deref(), Some("Second"));
        assert!(
            auth_seen.load(Ordering::SeqCst),
            "the list request carries the api key"
        );

        assert_eq!(
            config.providers["explicit"].models[0].id, "mine",
            "an explicit list must not be replaced"
        );
        assert!(
            !explicit_hit.load(Ordering::SeqCst),
            "no request, models or /props, may go to a provider with an explicit list"
        );
        assert!(config.providers["dead"].models.is_empty());
    }

    #[tokio::test]
    async fn nothing_to_fetch_is_a_noop() {
        let mut config = Config {
            default: None,
            providers: [(
                "a",
                provider(
                    "http://127.0.0.1:1/v1".into(),
                    None,
                    vec![explicit_model("m")],
                ),
            )]
            .into_iter()
            .map(|(n, p)| (n.to_string(), p))
            .collect(),
            mcp: Default::default(),
            lsp: Default::default(),
            skills: SkillsConfig::default(),
            agents: Default::default(),
            agents_parallel: true,
            auto_compact: None,
            session_max_age_days: 30,
        };
        fill_models(&mut config).await;
        assert_eq!(config.providers["a"].models[0].id, "m");
    }

    #[tokio::test]
    async fn fetched_models_inherit_the_provider_think() {
        let (base, _auth) = list_server().await;
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "providers": { "local": {
                "base_url": base,
                "think": { "kind": "qwen", "default": "off", "levels": ["off", "high"] }
            } }
        }))
        .unwrap();
        fill_models(&mut config).await;
        let (_, model) = config.resolve_model("local/server-model").unwrap();
        let think = model
            .think
            .expect("server-fetched models inherit the provider's think");
        assert_eq!(think.default.as_deref(), Some("off"));
        assert_eq!(
            think.levels.keys().map(String::as_str).collect::<Vec<_>>(),
            ["off", "high"]
        );
    }

    #[tokio::test]
    async fn server_reported_levels_derive_a_think() {
        let (base, props_hits) = llama_server(Some(serde_json::json!({
            "chat_template_caps": { "reasoning_effort_levels": ["low", "high"] }
        })))
        .await;
        let mut config = Config {
            default: None,
            providers: [("local", provider(base, None, Vec::new()))]
                .into_iter()
                .map(|(n, p)| (n.to_string(), p))
                .collect(),
            mcp: Default::default(),
            lsp: Default::default(),
            skills: SkillsConfig::default(),
            agents: Default::default(),
            agents_parallel: true,
            auto_compact: None,
            session_max_age_days: 30,
        };
        fill_models(&mut config).await;
        let p = &config.providers["local"];
        assert_eq!(p.models.len(), 1, "models are still fetched");
        let think = p.think.as_ref().expect("reported levels derive a think");
        assert_eq!(think.default, None, "no client-chosen default is invented");
        assert_eq!(
            think.levels.keys().map(String::as_str).collect::<Vec<_>>(),
            ["low", "high"]
        );
        assert_eq!(
            &think.levels["high"],
            &serde_json::json!({ "reasoning_effort": "high" })
        );
        assert_eq!(
            props_hits.load(Ordering::SeqCst),
            1,
            "/props was fetched once"
        );
    }

    #[tokio::test]
    async fn config_think_is_not_overridden_by_server_levels() {
        let (base, _hits) = llama_server(Some(serde_json::json!({
            "chat_template_caps": { "reasoning_effort_levels": ["low", "high"] }
        })))
        .await;
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "providers": { "local": {
                "base_url": base,
                "think": { "kind": "qwen", "default": "off", "levels": ["off", "high"] }
            } }
        }))
        .unwrap();
        fill_models(&mut config).await;
        let p = &config.providers["local"];
        let think = p.think.as_ref().expect("the config think survives");
        assert_eq!(
            think.default.as_deref(),
            Some("off"),
            "a config default is never replaced by the server"
        );
        assert_eq!(
            think.levels.keys().map(String::as_str).collect::<Vec<_>>(),
            ["off", "high"],
            "config levels survive; server levels do not replace them"
        );
    }

    #[tokio::test]
    async fn empty_levels_keep_the_provider_without_think() {
        let (base, _hits) = llama_server(Some(serde_json::json!({
            "chat_template_caps": { "reasoning_effort_levels": [] }
        })))
        .await;
        let mut config = Config {
            default: None,
            providers: [("local", provider(base, None, Vec::new()))]
                .into_iter()
                .map(|(n, p)| (n.to_string(), p))
                .collect(),
            mcp: Default::default(),
            lsp: Default::default(),
            skills: SkillsConfig::default(),
            agents: Default::default(),
            agents_parallel: true,
            auto_compact: None,
            session_max_age_days: 30,
        };
        fill_models(&mut config).await;
        let p = &config.providers["local"];
        assert_eq!(p.models.len(), 1, "models are fetched");
        assert!(p.think.is_none(), "an empty level list derives no think");
    }

    #[tokio::test]
    async fn a_missing_props_endpoint_derives_nothing() {
        let (base, props_hits) = llama_server(None).await;
        let mut config = Config {
            default: None,
            providers: [("local", provider(base, None, Vec::new()))]
                .into_iter()
                .map(|(n, p)| (n.to_string(), p))
                .collect(),
            mcp: Default::default(),
            lsp: Default::default(),
            skills: SkillsConfig::default(),
            agents: Default::default(),
            agents_parallel: true,
            auto_compact: None,
            session_max_age_days: 30,
        };
        fill_models(&mut config).await;
        let p = &config.providers["local"];
        assert_eq!(
            p.models.len(),
            1,
            "models are fetched even when /props 404s"
        );
        assert!(p.think.is_none(), "a 404 /props derives no think");
        assert_eq!(
            props_hits.load(Ordering::SeqCst),
            1,
            "/props was attempted exactly once"
        );
    }
}
