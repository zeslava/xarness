//! Explicit browser login and persistent OAuth for HTTP MCP connections.
use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use http::{HeaderName, HeaderValue};
use reqwest::Url;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, CredentialRefreshGuard, CredentialStore, OAuthClientConfig,
    OAuthHttpClient, OAuthHttpClientFuture, OAuthHttpRedirectPolicy, OAuthHttpRequest,
    StoredCredentials, default_oauth_http_client,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Origin;

use crate::config::{Config, McpOAuthConfig, McpServerConfig};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

#[cfg(test)]
mod tests;

// Never derive Debug: client secrets and token responses belong only in the credential file.
#[derive(Clone, Serialize, Deserialize)]
struct Identity {
    client_id: String,
    client_secret: Option<String>,
    redirect_uri: String,
    scopes: Vec<String>,
}

impl Identity {
    fn client(&self) -> OAuthClientConfig {
        let mut client = OAuthClientConfig::new(&self.client_id, &self.redirect_uri)
            .with_scopes(self.scopes.clone());
        client.client_secret = self.client_secret.clone();
        client
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    identity: Identity,
    credentials: StoredCredentials,
}

#[derive(Clone)]
struct FileStore {
    path: PathBuf,
    /// Only login supplies a new identity, committed together with the new tokens.
    identity: Option<Identity>,
}

impl FileStore {
    fn new(name: &str, url: &str, oauth: &McpOAuthConfig) -> Result<Self> {
        let base = dirs::data_local_dir().context("cannot locate OAuth credential directory")?;
        Self::at(&base.join("xarness/mcp-oauth"), name, url, oauth)
    }

    fn at(base: &Path, name: &str, url: &str, oauth: &McpOAuthConfig) -> Result<Self> {
        // A changed endpoint or client configuration must never inherit another session.
        let key = serde_json::to_vec(&(name, url, oauth))?;
        let digest = Sha256::digest(key);
        Ok(Self {
            path: base.join(format!("{digest:x}.json")),
            identity: None,
        })
    }

    fn read(&self) -> Result<Option<Saved>> {
        match std::fs::read(&self.path) {
            Ok(bytes) => Ok(Some(
                serde_json::from_slice(&bytes).context("invalid OAuth credential file")?,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("reading OAuth credentials"),
        }
    }

    fn write(&self, saved: &Saved) -> Result<()> {
        let bytes = serde_json::to_vec(saved)?;
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let temp = self
            .path
            .with_extension(format!("{}.{}.tmp", std::process::id(), stamp));
        let result = (|| -> Result<()> {
            let mut file = private_file(&temp, true)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&temp, &self.path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(temp);
        }
        result.context("saving OAuth credentials")
    }

    async fn lock(&self) -> Result<File> {
        let path = self.path.with_extension("lock");
        let parent = path
            .parent()
            .context("OAuth credential directory missing")?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent)?;
        let file = private_file(&path, false)?;
        // Coordinate token rotation across processes while keeping waits cancellable.
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(25)).await
                }
                Err(error) => return Err(error).context("locking OAuth credentials"),
            }
        }
    }
}

fn private_file(path: &Path, exclusive: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    if exclusive {
        options.create_new(true);
    } else {
        options.create(true).truncate(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

fn store_error(error: anyhow::Error) -> AuthError {
    AuthError::CredentialStoreError(error.to_string())
}

#[async_trait::async_trait]
impl CredentialStore for FileStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        self.read()
            .map(|saved| saved.map(|s| s.credentials))
            .map_err(store_error)
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let identity = match &self.identity {
            Some(identity) => identity.clone(),
            None => {
                self.read()
                    .map_err(store_error)?
                    .ok_or_else(|| {
                        AuthError::CredentialStoreError("OAuth client identity missing".into())
                    })?
                    .identity
            }
        };
        self.write(&Saved {
            identity,
            credentials,
        })
        .map_err(store_error)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(AuthError::CredentialStoreError(error.to_string())),
        }
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        Ok(Some(CredentialRefreshGuard::new(
            self.lock().await.map_err(store_error)?,
        )))
    }
}

fn settings(cfg: &McpServerConfig) -> Result<(&str, &McpOAuthConfig)> {
    let url = cfg
        .url
        .as_deref()
        .context("OAuth requires an HTTP MCP server (`url`)")?;
    if cfg.command.is_some() {
        bail!("OAuth requires `url` without `command`");
    }
    let parsed = Url::parse(url).context("invalid MCP URL")?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        bail!("OAuth MCP URL must not contain credentials or a fragment");
    }
    if parsed.scheme() != "https" && !(parsed.scheme() == "http" && loopback(&parsed)) {
        bail!("OAuth requires HTTPS (HTTP is allowed only on loopback)");
    }
    if cfg
        .headers
        .keys()
        .chain(cfg.headers_env.keys())
        .any(|key| key.eq_ignore_ascii_case("authorization"))
    {
        bail!("OAuth cannot be combined with an Authorization header");
    }
    let oauth = cfg
        .oauth
        .as_ref()
        .context("set `oauth: {}` for this MCP server first")?;
    if oauth.client_secret_env.is_some() && oauth.client_secret_file.is_some() {
        bail!("set only one of `client_secret_env` or `client_secret_file`");
    }
    if oauth.client_id.is_none()
        && (oauth.client_secret_env.is_some() || oauth.client_secret_file.is_some())
    {
        bail!("OAuth client secret requires `client_id`");
    }
    callback_address(&oauth.redirect_uri)?;
    Ok((url, oauth))
}

fn loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

fn callback_address(redirect: &str) -> Result<(Url, SocketAddr)> {
    let url = Url::parse(redirect).context("invalid OAuth redirect_uri")?;
    if url.scheme() != "http"
        || !loopback(&url)
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!(
            "OAuth redirect_uri must be an HTTP loopback URL without credentials, query or fragment"
        );
    }
    let ip = match url.host_str() {
        Some("localhost") => IpAddr::V4(Ipv4Addr::LOCALHOST),
        Some(host) => host.trim_matches(['[', ']']).parse()?,
        None => bail!("OAuth callback host missing"),
    };
    let port = url.port().unwrap_or(80);
    Ok((url, SocketAddr::new(ip, port)))
}

/// The SDK's default OAuth HTTP client with the server's configured headers
/// added to requests addressed to the MCP server itself (discovery), but never
/// to the authorization server's own domain (registration, token exchange, refresh).
fn oauth_http_client(cfg: &McpServerConfig) -> Result<Arc<dyn OAuthHttpClient>> {
    let inner: Arc<dyn OAuthHttpClient> = Arc::new(default_oauth_http_client()?);
    let url = Url::parse(
        cfg.url
            .as_deref()
            .context("OAuth requires an HTTP MCP server (`url`)")?,
    )?;
    Ok(Arc::new(Headered {
        inner,
        headers: super::headers(cfg)?,
        origin: url.origin(),
    }))
}

struct Headered {
    inner: Arc<dyn OAuthHttpClient>,
    headers: HashMap<HeaderName, HeaderValue>,
    /// The MCP server's origin; configured headers are sent only there.
    origin: Origin,
}

impl Headered {
    /// Returns whether configured headers were added.
    fn apply(&self, request: &mut http::Request<Vec<u8>>) -> bool {
        if request
            .uri()
            .to_string()
            .parse::<Url>()
            .is_ok_and(|url| url.origin() == self.origin)
        {
            for (name, value) in &self.headers {
                request.headers_mut().insert(name, value.clone());
            }
            return !self.headers.is_empty();
        }
        false
    }
}

impl OAuthHttpClient for Headered {
    fn execute(&self, mut request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        if self.apply(&mut request.request) {
            // The inner client's automatic redirects retain arbitrary headers.
            // Stop here so gateway secrets cannot leave the MCP origin. The SDK
            // handles same-origin discovery redirects itself, checking each hop.
            request.redirect_policy = OAuthHttpRedirectPolicy::Stop;
        }
        Box::pin(self.inner.execute(request))
    }
}

/// No interactive authorization in the startup task or during a tool call.
pub async fn manager(name: &str, cfg: &McpServerConfig) -> Result<AuthorizationManager> {
    let (url, oauth) = settings(cfg)?;
    let store = FileStore::new(name, url, oauth)?;
    restore(cfg, url, store).await
}

async fn restore(
    cfg: &McpServerConfig,
    url: &str,
    store: FileStore,
) -> Result<AuthorizationManager> {
    let _guard = store.lock().await?;
    let saved = store.read()?.context("OAuth authorization required")?;
    let mut manager =
        AuthorizationManager::new_with_oauth_http_client(url, oauth_http_client(cfg)?).await?;
    manager.set_credential_store(store);
    if !manager.initialize_from_store().await? {
        bail!("OAuth authorization required");
    }
    // initialize_from_store restores only client_id; keep the registered secret and callback too.
    manager.configure_client(saved.identity.client())?;
    Ok(manager)
}

pub async fn login_server(config: &Config, name: &str, browser: bool) -> Result<()> {
    let cfg = config
        .mcp
        .get(name)
        .with_context(|| format!("unknown MCP server `{name}`"))?;
    let (url, oauth) = settings(cfg)?;
    let store = FileStore::new(name, url, oauth)?;
    tokio::time::timeout(LOGIN_TIMEOUT, login(cfg, url, oauth, store, browser))
        .await
        .context("OAuth login timed out after 300 seconds")??;
    println!("MCP {name}: signed in. Restart xarness; /mcp shows the connection status.");
    Ok(())
}

pub async fn logout_server(config: &Config, name: &str) -> Result<()> {
    let cfg = config
        .mcp
        .get(name)
        .with_context(|| format!("unknown MCP server `{name}`"))?;
    let (url, oauth) = settings(cfg)?;
    let store = FileStore::new(name, url, oauth)?;
    let _guard = store.lock().await?;
    store.clear().await?;
    println!(
        "MCP {name}: local OAuth credentials removed. Restart xarness to close existing connections."
    );
    Ok(())
}

async fn login(
    cfg: &McpServerConfig,
    url: &str,
    oauth: &McpOAuthConfig,
    mut store: FileStore,
    browser: bool,
) -> Result<()> {
    let _guard = store.lock().await?;
    let (mut redirect, address) = callback_address(&oauth.redirect_uri)?;
    let listener = TcpListener::bind(address)
        .await
        .context("binding OAuth loopback callback")?;
    redirect
        .set_port(Some(listener.local_addr()?.port()))
        .map_err(|()| anyhow::anyhow!("invalid OAuth callback port"))?;
    let mut manager =
        AuthorizationManager::new_with_oauth_http_client(url, oauth_http_client(cfg)?).await?;
    let metadata = manager.resolve_metadata().await?;
    manager.set_metadata(metadata.metadata);
    let scopes = if oauth.scopes.is_empty() {
        manager.select_scopes(None, &[])
    } else {
        oauth.scopes.clone()
    };
    let scope_refs = scopes.iter().map(String::as_str).collect::<Vec<_>>();
    let client = if let Some(client_id) = &oauth.client_id {
        let mut client =
            OAuthClientConfig::new(client_id, redirect.as_str()).with_scopes(scopes.clone());
        client.client_secret = if let Some(var) = &oauth.client_secret_env {
            Some(
                std::env::var(var)
                    .with_context(|| format!("OAuth client secret: env var `{var}` is not set"))?,
            )
        } else if let Some(path) = &oauth.client_secret_file {
            Some(
                std::fs::read_to_string(path)
                    .context("reading OAuth client secret file")?
                    .trim_end()
                    .to_owned(),
            )
        } else {
            None
        };
        client
    } else {
        manager.register_client("xarness", redirect.as_str(), &scope_refs).await
            .context("OAuth client registration failed; configure `client_id` for a pre-registered client")?
    };
    manager.configure_client(client.clone())?;
    store.identity = Some(Identity {
        client_id: client.client_id,
        client_secret: client.client_secret,
        redirect_uri: client.redirect_uri,
        scopes: scopes.clone(),
    });
    manager.set_credential_store(store);
    let auth_url = manager.get_authorization_url(&scope_refs).await?;
    let state = Url::parse(&auth_url)?
        .query_pairs()
        .find(|(key, _)| key == "state")
        .context("OAuth authorization URL is missing state")?
        .1
        .into_owned();
    println!("Open this URL to sign in (waiting up to 5 minutes):\n{auth_url}");
    if browser {
        open_browser(&auth_url);
    }
    receive_callback(&listener, &redirect, &state, &manager).await
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut command = std::process::Command::new("xdg-open");
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::process::detach_terminal(&mut command);
    if let Ok(mut child) = command.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

fn parse_callback(request: &str, redirect: &Url, state: &str) -> Result<Url> {
    let mut parts = request
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace();
    if parts.next() != Some("GET") {
        bail!("expected GET");
    }
    let target = parts.next().context("missing callback target")?;
    if !target.starts_with('/') || target.starts_with("//") {
        bail!("invalid callback target");
    }
    let callback = redirect.join(target)?;
    if callback.path() != redirect.path() || callback.fragment().is_some() {
        bail!("wrong callback path");
    }
    let states = callback
        .query_pairs()
        .filter(|(key, _)| key == "state")
        .map(|(_, v)| v.into_owned())
        .collect::<Vec<_>>();
    if states != [state] {
        bail!("OAuth state mismatch");
    }
    Ok(callback)
}

async fn receive_callback(
    listener: &TcpListener,
    redirect: &Url,
    state: &str,
    manager: &AuthorizationManager,
) -> Result<()> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let request = tokio::time::timeout(Duration::from_secs(5), async {
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            while request.len() < 8192 {
                let n = stream.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                if request.windows(4).any(|s| s == b"\r\n\r\n") {
                    break;
                }
            }
            anyhow::Ok(String::from_utf8(request)?)
        })
        .await;
        let callback = match request {
            Ok(Ok(request)) => parse_callback(&request, redirect, state),
            _ => continue,
        };
        let Ok(callback) = callback else {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
            continue;
        };
        let result = if callback.query_pairs().any(|(key, _)| key == "error") {
            Err(anyhow::anyhow!("OAuth authorization was denied"))
        } else {
            match rmcp::transport::auth::AuthorizationCallback::from_redirect_url(callback.as_str())
            {
                Ok(callback) => manager
                    .exchange_code_for_token_with_issuer(
                        &callback.code,
                        &callback.csrf_token,
                        callback.issuer.as_deref(),
                    )
                    .await
                    .map(|_| ())
                    .map_err(Into::into),
                Err(error) => Err(error.into()),
            }
        };
        let (status, body) = if result.is_ok() {
            (
                "200 OK",
                "Signed in. You can close this tab and return to xarness.",
            )
        } else {
            (
                "400 Bad Request",
                "Sign-in failed. See the xarness terminal.",
            )
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        return result;
    }
}
