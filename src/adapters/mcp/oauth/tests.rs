use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct Fixture {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    reject_refresh: Arc<AtomicBool>,
    rotate_refresh: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
    dir: PathBuf,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_registration_redirect(None).await
    }

    async fn with_registration_redirect(redirect: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reject_refresh = Arc::new(AtomicBool::new(false));
        let rotate_refresh = Arc::new(AtomicBool::new(true));
        let (origin, recorded, reject, rotate) = (
            base.clone(),
            requests.clone(),
            reject_refresh.clone(),
            rotate_refresh.clone(),
        );
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buf = [0; 4096];
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&bytes[..end]);
                        let length = header
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let request = String::from_utf8(bytes).unwrap();
                let target = request.split_whitespace().nth(1).unwrap();
                let (status, body) = if target.starts_with("/.well-known/oauth-protected-resource")
                {
                    (
                        200,
                        json!({"resource": format!("{origin}/mcp"), "authorization_servers": [origin]}),
                    )
                } else if target.starts_with("/.well-known/") {
                    (
                        200,
                        json!({
                            "issuer": origin, "authorization_endpoint": format!("{origin}/authorize"),
                            "token_endpoint": format!("{origin}/token"), "registration_endpoint": format!("{origin}/register"),
                            "response_types_supported": ["code"], "code_challenge_methods_supported": ["S256"],
                            "token_endpoint_auth_methods_supported": ["client_secret_post"], "scopes_supported": ["openid"]
                        }),
                    )
                } else if target == "/register" {
                    if redirect.is_some() {
                        (307, json!({}))
                    } else {
                        (
                            200,
                            json!({"client_id":"registered", "client_secret":"registered-secret", "redirect_uris":["http://127.0.0.1/callback"]}),
                        )
                    }
                } else if target == "/token" {
                    if request.contains("grant_type=refresh_token") && reject.load(Ordering::SeqCst)
                    {
                        (400, json!({"error":"invalid_grant"}))
                    } else {
                        let mut token = json!({"access_token":"fresh-access", "token_type":"Bearer", "expires_in":3600});
                        if rotate.load(Ordering::SeqCst) {
                            token["refresh_token"] = json!("rotated-refresh");
                        }
                        (200, token)
                    }
                } else {
                    (404, json!({"error":"not_found"}))
                };
                let location = if target == "/register" {
                    redirect
                        .as_ref()
                        .map(|url| format!("Location: {url}\r\n"))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                recorded.lock().unwrap().push(request);
                let body = body.to_string();
                stream.write_all(format!("HTTP/1.1 {status} Test\r\n{location}Content-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("xarness-oauth-{}-{stamp}", std::process::id()));
        Self {
            base,
            requests,
            reject_refresh,
            rotate_refresh,
            task,
            dir,
        }
    }

    fn store(&self) -> FileStore {
        FileStore::at(
            &self.dir,
            "test",
            &format!("{}/mcp", self.base),
            &serde_json::from_value(json!({})).unwrap(),
        )
        .unwrap()
    }

    async fn seed(&self) -> FileStore {
        let mut store = self.store();
        let _guard = store.lock().await.unwrap();
        store.identity = Some(Identity {
            client_id: "client".into(),
            client_secret: Some("secret".into()),
            redirect_uri: "http://localhost:3118/callback".into(),
            scopes: vec!["openid".into()],
        });
        let credentials: StoredCredentials = serde_json::from_value(json!({
            "client_id":"client", "token_response": {"access_token":"expired", "refresh_token":"old-refresh", "token_type":"Bearer", "expires_in":1},
            "token_received_at":1, "granted_scopes":["openid"], "issuer":self.base
        })).unwrap();
        store.save(credentials).await.unwrap();
        // Normal startup must recover the identity from disk, including the secret.
        store.identity = None;
        store
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn callbacks_require_loopback_path_and_unique_state() {
    for bad in [
        "https://localhost/callback",
        "http://example.com/callback",
        "http://0.0.0.0/callback",
        "http://user@localhost/callback",
        "http://localhost/callback?x=1",
    ] {
        assert!(callback_address(bad).is_err(), "{bad}");
    }
    for good in [
        "http://localhost:3118/callback",
        "http://127.0.0.1:0/callback",
        "http://[::1]:4000/callback",
    ] {
        assert!(callback_address(good).is_ok(), "{good}");
    }
    let redirect = Url::parse("http://localhost:3118/callback").unwrap();
    for bad in [
        "GET /favicon.ico?state=ok HTTP/1.1",
        "GET /callback?code=x&state=no HTTP/1.1",
        "GET //evil/callback?state=ok HTTP/1.1",
        "GET /callback?state=ok&state=no HTTP/1.1",
        "POST /callback?state=ok HTTP/1.1",
    ] {
        assert!(parse_callback(bad, &redirect, "ok").is_err(), "{bad}");
    }
    assert!(parse_callback("GET /callback?code=x&state=ok HTTP/1.1", &redirect, "ok").is_ok());
}

#[test]
fn oauth_rejects_ambiguous_auth_and_isolates_credentials() {
    let mut cfg: McpServerConfig =
        serde_json::from_value(json!({"url":"https://example.com/mcp", "oauth":{}})).unwrap();
    assert!(settings(&cfg).is_ok());
    cfg.headers
        .insert("authorization".into(), "Bearer secret".into());
    assert!(settings(&cfg).is_err());
    cfg.headers.clear();
    cfg.command = Some("server".into());
    assert!(settings(&cfg).is_err());
    let oauth = cfg.oauth.as_ref().unwrap();
    let store = FileStore::at(Path::new("/tmp"), "a", "https://a/mcp", oauth).unwrap();
    assert_ne!(
        store.path,
        FileStore::at(Path::new("/tmp"), "a", "https://b/mcp", oauth)
            .unwrap()
            .path
    );
    let other = serde_json::from_value(json!({"client_id":"other"})).unwrap();
    assert_ne!(
        store.path,
        FileStore::at(Path::new("/tmp"), "a", "https://a/mcp", &other)
            .unwrap()
            .path
    );
}

#[tokio::test]
async fn restores_secret_refreshes_and_persists_rotated_tokens() {
    let f = Fixture::new().await;
    let store = f.seed().await;
    let cfg: McpServerConfig =
        serde_json::from_value(json!({"url": format!("{}/mcp", f.base)})).unwrap();
    let manager = restore(&cfg, &format!("{}/mcp", f.base), store.clone())
        .await
        .unwrap();
    assert_eq!(manager.get_access_token().await.unwrap(), "fresh-access");
    let saved = store.read().unwrap().unwrap();
    let token = serde_json::to_value(saved.credentials.token_response).unwrap();
    assert_eq!(token["refresh_token"], "rotated-refresh");
    assert_eq!(saved.identity.client_secret.as_deref(), Some("secret"));
    let requests = f.requests.lock().unwrap();
    let refresh = requests
        .iter()
        .find(|r| r.starts_with("POST /token"))
        .unwrap();
    assert!(refresh.contains("client_secret=secret"));
    assert!(refresh.contains("refresh_token=old-refresh"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&store.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&f.dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[tokio::test]
async fn credential_lock_waits_are_cancellable() {
    let f = Fixture::new().await;
    let store = f.store();
    let guard = store.lock().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), store.lock())
            .await
            .is_err()
    );
    drop(guard);
    let _guard = tokio::time::timeout(Duration::from_secs(1), store.lock())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn refresh_preserves_token_when_provider_omits_replacement_and_keeps_rejected_credentials() {
    let f = Fixture::new().await;
    f.rotate_refresh.store(false, Ordering::SeqCst);
    let store = f.seed().await;
    let cfg: McpServerConfig =
        serde_json::from_value(json!({"url": format!("{}/mcp", f.base)})).unwrap();
    let manager = restore(&cfg, &format!("{}/mcp", f.base), store.clone())
        .await
        .unwrap();
    manager.refresh_token().await.unwrap();
    let before = std::fs::read(&store.path).unwrap();
    let token = serde_json::to_value(store.load().await.unwrap().unwrap().token_response).unwrap();
    assert_eq!(token["refresh_token"], "old-refresh");
    f.reject_refresh.store(true, Ordering::SeqCst);
    assert!(manager.refresh_token().await.is_err());
    assert_eq!(std::fs::read(&store.path).unwrap(), before);
    store.clear().await.unwrap();
    assert!(store.load().await.unwrap().is_none());
}

#[tokio::test]
async fn callback_ignores_wrong_state_then_exchanges_pkce_code() {
    let f = Fixture::new().await;
    let mut store = f.store();
    let _guard = store.lock().await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect = Url::parse(&format!(
        "http://{}/callback",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let mut manager = AuthorizationManager::new(format!("{}/mcp", f.base))
        .await
        .unwrap();
    manager.set_metadata(manager.resolve_metadata().await.unwrap().metadata);
    let client = manager
        .register_client("xarness", redirect.as_str(), &["openid"])
        .await
        .unwrap();
    store.identity = Some(Identity {
        client_id: client.client_id,
        client_secret: client.client_secret,
        redirect_uri: client.redirect_uri,
        scopes: vec!["openid".into()],
    });
    manager.set_credential_store(store.clone());
    let auth_url = Url::parse(&manager.get_authorization_url(&["openid"]).await.unwrap()).unwrap();
    let params = auth_url
        .query_pairs()
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(params["code_challenge_method"], "S256");
    let state = params["state"].as_ref();
    let send = async {
        let client = reqwest::Client::new();
        let mut callback = redirect.clone();
        callback
            .query_pairs_mut()
            .append_pair("code", "code")
            .append_pair("state", "wrong");
        assert_eq!(client.get(callback).send().await.unwrap().status(), 400);
        let mut callback = redirect.clone();
        callback
            .query_pairs_mut()
            .append_pair("code", "code")
            .append_pair("state", state)
            .append_pair("iss", &f.base);
        assert_eq!(client.get(callback).send().await.unwrap().status(), 200);
    };
    let (result, ()) = tokio::join!(
        receive_callback(&listener, &redirect, state, &manager),
        send
    );
    result.unwrap();
    assert!(
        store
            .load()
            .await
            .unwrap()
            .unwrap()
            .token_response
            .is_some()
    );
    let requests = f.requests.lock().unwrap();
    let token_calls = requests
        .iter()
        .filter(|r| r.starts_with("POST /token"))
        .collect::<Vec<_>>();
    assert_eq!(token_calls.len(), 1);
    assert!(token_calls[0].contains("code_verifier="));
    assert!(token_calls[0].contains("client_secret=registered-secret"));
}

#[test]
fn configured_headers_go_only_to_the_mcp_origin() {
    let headers = HashMap::from([(
        HeaderName::from_static("x-gateway-secret"),
        HeaderValue::from_static("top"),
    )]);
    let headered = Headered {
        inner: Arc::new(default_oauth_http_client().unwrap()),
        headers,
        origin: Url::parse("https://gateway.example/mcp").unwrap().origin(),
    };
    let mut same = http::Request::builder()
        .uri("https://gateway.example/.well-known/oauth-protected-resource")
        .body(Vec::new())
        .unwrap();
    let mut other = http::Request::builder()
        .uri("https://auth.example/token")
        .body(Vec::new())
        .unwrap();
    headered.apply(&mut same);
    headered.apply(&mut other);
    assert!(same.headers().contains_key("x-gateway-secret"));
    assert!(!other.headers().contains_key("x-gateway-secret"));
}

#[tokio::test]
async fn registration_redirect_cannot_forward_configured_headers_to_another_origin() {
    for with_secret in [true, false] {
        let target = Fixture::new().await;
        let source =
            Fixture::with_registration_redirect(Some(format!("{}/register", target.base))).await;
        let mut cfg: McpServerConfig = serde_json::from_value(json!({
            "url": format!("{}/mcp", source.base), "oauth": {}
        }))
        .unwrap();
        if with_secret {
            cfg.headers
                .insert("x-gateway-secret".into(), "private-key".into());
        }
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            cfg.url.as_ref().unwrap(),
            oauth_http_client(&cfg).unwrap(),
        )
        .await
        .unwrap();
        manager.set_metadata(manager.resolve_metadata().await.unwrap().metadata);
        let result = manager
            .register_client("xarness", "http://127.0.0.1/callback", &[])
            .await;
        let requests = source.requests.lock().unwrap();
        let registration = requests
            .iter()
            .find(|r| r.starts_with("POST /register "))
            .unwrap();
        assert_eq!(
            registration
                .to_ascii_lowercase()
                .contains("x-gateway-secret: private-key"),
            with_secret
        );
        let forwarded = target.requests.lock().unwrap();
        if with_secret {
            assert!(result.is_err(), "registration must stop at the redirect");
            assert!(
                forwarded.is_empty(),
                "gateway headers must stay at the MCP origin"
            );
        } else {
            result.unwrap();
            assert_eq!(forwarded.len(), 1);
            assert!(forwarded[0].starts_with("POST /register "));
        }
    }
}
