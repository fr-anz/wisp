//! Single-registration public client with a keyring-backed, rotating refresh session.
use super::{
    client, read_json,
    store::{Keyring, Store},
};
use crate::safe_message::SafeMessage;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    time::timeout,
};
use uuid::Uuid;

const ISSUER: &str = "https://auth.openai.com";
const TOKEN: &str = "https://auth.openai.com/api/accounts/oauth/token";
const RESOURCE: &str = "https://api.openai.com/v1";
const DIRECT: &str = "chatgpt.tokens.use.direct";
const DYNAMIC: &str = "dynamic_agent_client";

#[derive(Serialize, Deserialize)]
struct Host {
    host: Uuid,
    registration: Option<Registration>,
}
#[derive(Serialize, Deserialize)]
struct Registration {
    client_id: String,
    subject: String,
}

impl Host {
    fn save(&self, path: &Path) -> Result<()> {
        let dir = path.parent().context("Missing config directory")?;
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&serde_json::to_vec(self)?)?;
        tmp.persist(path)?;
        Ok(())
    }
    fn load(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let host = Self {
                    host: Uuid::new_v4(),
                    registration: None,
                };
                host.save(path)?;
                Ok(host)
            }
            Err(e) => Err(e.into()),
        }
    }
}

struct Attempt {
    state: String,
    nonce: String,
    verifier: String,
    redirect: String,
}
impl Attempt {
    fn new(port: u16) -> Self {
        let random = || format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        Self {
            state: random(),
            nonce: random(),
            verifier: random(),
            redirect: format!("http://127.0.0.1:{port}/auth/callback"),
        }
    }
    fn url(&self, host: &Host, consent: bool) -> Result<Url> {
        let mut url = Url::parse("https://auth.openai.com/api/accounts/authorize")?;
        let id = host.registration.as_ref().map_or(DYNAMIC, |r| &r.client_id);
        url.query_pairs_mut().extend_pairs([
            ("client_id", id),
            ("ext_agent_host_id", &host.host.urn().to_string()),
            ("response_type", "code"),
            ("redirect_uri", &self.redirect),
            (
                "scope",
                "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
            ),
            ("resource", RESOURCE),
            ("state", &self.state),
            ("nonce", &self.nonce),
            ("code_challenge_method", "S256"),
            (
                "code_challenge",
                &URL_SAFE_NO_PAD.encode(Sha256::digest(self.verifier.as_bytes())),
            ),
        ]);
        if id == DYNAMIC {
            url.query_pairs_mut().append_pair("agent_name_hint", "Wisp");
        }
        if consent {
            url.query_pairs_mut().append_pair("prompt", "consent");
        }
        Ok(url)
    }
    fn parse(&self, line: &str, host: &Host) -> Result<Option<(String, String)>> {
        let Some(path) = line
            .strip_prefix("GET ")
            .and_then(|s| s.split_once(' '))
            .map(|p| p.0)
        else {
            return Ok(None);
        };
        let Some(query) = path.strip_prefix("/auth/callback?") else {
            return Ok(None);
        };
        let mut params = std::collections::HashMap::new();
        for (k, v) in reqwest::Url::parse(&format!("{}?{query}", self.redirect))?.query_pairs() {
            if params.insert(k.into_owned(), v.into_owned()).is_some() {
                return Ok(None);
            }
        }
        if params.get("state") != Some(&self.state) {
            return Ok(None);
        }
        ensure!(
            !params.contains_key("error"),
            "ChatGPT authorization declined or failed"
        );
        let id = match &host.registration {
            Some(r) => {
                ensure!(
                    params.get("client_id").is_none_or(|i| i == &r.client_id),
                    "Registration mismatch"
                );
                r.client_id.clone()
            }
            None => params
                .remove("client_id")
                .context("Missing issued client ID")?,
        };
        ensure!(
            !id.is_empty() && id != DYNAMIC && id.len() < 512 && !id.chars().any(char::is_control),
            "Invalid issued client ID"
        );
        let code = params
            .remove("code")
            .filter(|s| !s.is_empty())
            .context("Missing authorization code")?;
        Ok(Some((code, id)))
    }
    async fn callback(&self, listener: TcpListener, host: &Host) -> Result<(String, String)> {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut line = String::new();
            let mut reader = BufReader::new((&mut socket).take(16384));
            if !matches!(
                timeout(Duration::from_secs(2), reader.read_line(&mut line)).await,
                Ok(Ok(_))
            ) || !line.ends_with('\n')
            {
                continue;
            }
            let result = self.parse(&line, host);
            let response = if matches!(result, Ok(None)) {
                "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nInvalid callback."
            } else {
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\nReturn to Wisp to check the sign-in result. You may close this tab."
            };
            let _ = socket.write_all(response.as_bytes()).await;
            if let Some(pair) = result? {
                return Ok(pair);
            }
        }
    }
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    token_type: String,
    expires_in: u64,
    scope: Option<String>,
}
#[derive(Deserialize)]
struct Claims {
    sub: String,
    nonce: String,
    azp: Option<String>,
}

fn validate(raw: &str, keys: &JwkSet, id: &str, nonce: &str) -> Result<String> {
    let header = decode_header(raw)?;
    ensure!(
        header.alg == Algorithm::RS256,
        "Unexpected signing algorithm"
    );
    let key = keys
        .find(&header.kid.context("Missing key ID")?)
        .context("Unknown signing key")?;
    let mut rules = Validation::new(Algorithm::RS256);
    rules.set_issuer(&[ISSUER]);
    rules.set_audience(&[id]);
    rules.set_required_spec_claims(&["exp", "iss", "sub", "aud"]);
    rules.leeway = 0;
    rules.validate_nbf = true;
    let c = decode::<Claims>(raw, &DecodingKey::from_jwk(key)?, &rules)?.claims;
    ensure!(
        c.nonce == nonce && !c.sub.is_empty() && c.azp.as_deref().is_none_or(|v| v == id),
        SafeMessage::CHATGPT_TOKEN_BINDING
    );
    Ok(c.sub)
}

#[derive(Clone)]
pub(super) struct Session {
    client_id: String,
    subject: String,
    access: String,
    refresh: Option<String>,
    expires: Instant,
    direct: bool,
}
impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Session { credentials: [redacted] }")
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    client_id: String,
    refresh_token: String,
    direct: bool,
    subject: String,
}
impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Saved { credentials: [redacted] }")
    }
}
fn granted(scope: &str) -> bool {
    scope.split_ascii_whitespace().any(|s| s == DIRECT)
}
fn expiry(tokens: &Tokens) -> Result<Instant> {
    ensure!(
        tokens.token_type.eq_ignore_ascii_case("bearer")
            && !tokens.access_token.is_empty()
            && tokens.expires_in > 0,
        SafeMessage::CHATGPT_TOKEN_RESPONSE
    );
    Instant::now()
        .checked_add(Duration::from_secs(tokens.expires_in))
        .context("Invalid expiry")
}
impl Session {
    pub async fn login(path: &Path, consent: bool) -> Result<Self> {
        let mut host = Host::load(path)?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let attempt = Attempt::new(listener.local_addr()?.port());
        let mut browser = Command::new("xdg-open")
            .arg(attempt.url(&host, consent)?.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Cannot start xdg-open")?;
        let (code, id) = {
            let callback = attempt.callback(listener, &host);
            tokio::pin!(callback);
            tokio::select! {
                res=&mut callback=>res?,
                status=browser.wait()=>{ensure!(status?.success(),"Could not open your browser"); callback.await?}
            }
        };
        let http = client()?;
        let tokens: Tokens = read_json(http.post(TOKEN).form(&[
            ("grant_type", "authorization_code"),
            ("client_id", &id),
            ("code", &code),
            ("code_verifier", &attempt.verifier),
            ("redirect_uri", &attempt.redirect),
            ("resource", RESOURCE),
        ]))
        .await?;
        let keys: JwkSet =
            read_json(http.get("https://auth.openai.com/.well-known/jwks.json")).await?;
        let subject = validate(
            tokens
                .id_token
                .as_deref()
                .ok_or(SafeMessage::CHATGPT_MISSING_TOKEN)?,
            &keys,
            &id,
            &attempt.nonce,
        )
        .map_err(|_| anyhow::anyhow!("ChatGPT identity verification failed"))?;
        ensure!(
            host.registration
                .as_ref()
                .is_none_or(|r| r.subject == subject),
            "Different ChatGPT identity"
        );
        let expires = expiry(&tokens)?;
        let direct = tokens.scope.as_deref().is_some_and(granted);
        host.registration = Some(Registration {
            client_id: id.clone(),
            subject: subject.clone(),
        });
        host.save(path)?;
        Ok(Self {
            client_id: id,
            subject,
            access: tokens.access_token,
            refresh: tokens.refresh_token,
            expires,
            direct,
        })
    }
    async fn renew(
        &mut self,
        http: &reqwest::Client,
        endpoint: &str,
    ) -> std::result::Result<(), RefreshError> {
        let refresh = self
            .refresh
            .as_deref()
            .ok_or(RefreshError::Failed("Session expired. Run wisp login"))?;
        let mut response = http
            .post(endpoint)
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &self.client_id),
                ("refresh_token", refresh),
                ("resource", RESOURCE),
            ])
            .send()
            .await
            .map_err(|_| RefreshError::Failed("Cannot refresh ChatGPT. Check your connection."))?;
        let status = response.status();
        if matches!(status.as_u16(), 400 | 401) {
            return Err(RefreshError::Rejected);
        }
        if status.is_server_error() {
            return Err(RefreshError::Failed(
                "Cannot refresh ChatGPT. Try again later.",
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| RefreshError::Failed("OpenAI response interrupted"))?
        {
            if body.len() + chunk.len() > 2_097_152 {
                return Err(RefreshError::Failed("OpenAI reply too large"));
            }
            body.extend_from_slice(&chunk);
        }
        let value = serde_json::from_slice::<serde_json::Value>(&body).ok();
        if value
            .as_ref()
            .is_some_and(|v| v["error"] == "invalid_grant")
        {
            return Err(RefreshError::Rejected);
        }
        if !status.is_success() {
            return Err(RefreshError::Failed(
                "Cannot refresh ChatGPT. Try again later.",
            ));
        }
        let value = value.ok_or(RefreshError::Failed("Unexpected OpenAI response"))?;
        // Preserve rotation even when the other fields of a successful reply are damaged.
        if let Some(refresh) = value["refresh_token"].as_str().filter(|v| !v.is_empty()) {
            self.refresh = Some(refresh.to_owned());
        }
        self.expires = Instant::now();
        self.access.clear();
        let tokens: Tokens = serde_json::from_value(value)
            .map_err(|_| RefreshError::UpdatedButInvalid("Unexpected OpenAI response"))?;
        let expires = expiry(&tokens)
            .map_err(|_| RefreshError::UpdatedButInvalid("Unexpected OpenAI response"))?;
        if tokens.refresh_token.as_ref().is_some_and(String::is_empty) {
            return Err(RefreshError::UpdatedButInvalid(
                "Invalid OAuth token response",
            ));
        }
        self.expires = expires;
        self.access = tokens.access_token;
        if let Some(scope) = tokens.scope {
            self.direct = granted(&scope);
        }
        Ok(())
    }
    pub async fn revoke(self, http: Option<&reqwest::Client>, endpoint: &str) -> Result<()> {
        if let Some(token) = self.refresh {
            let http = match http {
                Some(http) => http.clone(),
                None => client()?,
            };
            let res = http
                .post(endpoint)
                .form(&[
                    ("token", token.as_str()),
                    ("token_type_hint", "refresh_token"),
                    ("client_id", &self.client_id),
                ])
                .send()
                .await;
            if !res.is_ok_and(|r| r.status() == 200) {
                bail!("Signed out locally. Remote revocation unconfirmed. Check ChatGPT settings.")
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum RefreshError {
    Rejected,
    Failed(&'static str),
    UpdatedButInvalid(&'static str),
}

type Completion = Option<std::result::Result<(), &'static str>>;
type Pending = tokio::sync::watch::Receiver<Completion>;

#[derive(Default)]
struct State {
    session: Option<Session>,
    loaded: bool,
    persistent: bool,
    pending: Option<Pending>,
    deletion_failed: bool,
}

struct Inner {
    state: Mutex<State>,
    // All keyring reads/writes and refreshes share this gate, including across reloads.
    gate: tokio::sync::Mutex<()>,
    store: Arc<dyn Store>,
    path: Option<PathBuf>,
    http: Option<reqwest::Client>,
    endpoint: String,
    revoke_endpoint: String,
}

#[derive(Clone)]
pub(crate) struct Sessions(Arc<Inner>);

impl Default for Sessions {
    fn default() -> Self {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")));
        Self(Arc::new(Inner {
            state: Mutex::new(State {
                loaded: cfg!(test),
                ..Default::default()
            }),
            gate: tokio::sync::Mutex::new(()),
            store: Arc::new(Keyring),
            path: base.map(|base| base.join("wisp/chatgpt.json")),
            http: None,
            endpoint: TOKEN.into(),
            revoke_endpoint: "https://auth.openai.com/api/accounts/oauth/revoke".into(),
        }))
    }
}

impl std::fmt::Debug for Sessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sessions { credentials: [redacted] }")
    }
}

impl Sessions {
    pub fn signed_in(&self) -> bool {
        self.0.state.lock().unwrap().session.is_some()
    }

    pub fn direct(&self) -> bool {
        self.0
            .state
            .lock()
            .unwrap()
            .session
            .as_ref()
            .is_some_and(|s| s.direct)
    }

    pub fn status(&self) -> String {
        let state = self.0.state.lock().unwrap();
        if state.session.is_none() {
            return if state.deletion_failed {
                "ChatGPT signed out · saved sign-in could not be deleted; unlock the system keyring and run wisp logout".into()
            } else {
                "ChatGPT signed out · wisp login".into()
            };
        }
        let storage = if state.persistent {
            "system keyring"
        } else {
            "session only"
        };
        let consent = if state.session.as_ref().is_some_and(|s| s.direct) {
            ""
        } else {
            " · plan use disabled · wisp login --consent"
        };
        let warning = if state.deletion_failed {
            " · saved sign-in could not be deleted; run wisp logout"
        } else {
            ""
        };
        format!("ChatGPT signed in · {storage}{consent}{warning}")
    }

    fn decode(&self, bytes: &[u8]) -> Option<Session> {
        let saved: Saved = serde_json::from_slice(bytes).ok()?;
        let host: Host = serde_json::from_slice(&fs::read(self.0.path.as_ref()?).ok()?).ok()?;
        let registration = host.registration?;
        if saved.client_id != registration.client_id
            || saved.subject != registration.subject
            || !crate::provider::safe(&saved.client_id, 511)
            || !crate::provider::safe(&saved.subject, 4096)
            || saved.refresh_token.is_empty()
            || saved.refresh_token.len() > 65_536
            || !saved.refresh_token.bytes().all(|c| c.is_ascii_graphic())
        {
            return None;
        }
        Some(Session {
            client_id: saved.client_id,
            subject: saved.subject,
            refresh: Some(saved.refresh_token),
            access: String::new(),
            expires: Instant::now(),
            direct: saved.direct,
        })
    }

    // Called only under gate. A failed noninteractive load remains retryable.
    async fn load(&self, prompt: bool) -> std::result::Result<(), &'static str> {
        if self.0.state.lock().unwrap().loaded {
            return Ok(());
        }
        let path = self.0.path.as_deref().ok_or("Missing state directory")?;
        if !path.is_absolute() {
            return Err("Expected absolute state directory");
        }
        let bytes =
            self.0.store.load(prompt).await.map_err(
                |_| "Cannot restore ChatGPT. Unlock the system keyring or run wisp login.",
            )?;
        let session = bytes.as_deref().and_then(|bytes| self.decode(bytes));
        if bytes.is_some() && session.is_none() {
            self.0.store.delete(prompt).await
                .map_err(|_| "Invalid ChatGPT sign-in could not be deleted. Unlock the system keyring and run wisp logout.")?;
        }
        let mut state = self.0.state.lock().unwrap();
        state.persistent = session.is_some();
        state.session = session;
        state.loaded = true;
        Ok(())
    }

    pub fn restore(&self) {
        if self.0.state.lock().unwrap().loaded {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let _gate = this.0.gate.lock().await;
            let _ = this.load(false).await;
        });
    }

    async fn save(&self, session: &Session) -> bool {
        let Some(refresh) = &session.refresh else {
            return false;
        };
        let saved = Saved {
            client_id: session.client_id.clone(),
            subject: session.subject.clone(),
            refresh_token: refresh.clone(),
            direct: session.direct,
        };
        let Ok(bytes) = serde_json::to_vec(&saved) else {
            return false;
        };
        self.0.store.save(&bytes).await.is_ok()
    }

    async fn install(&self, session: Session) {
        let _gate = self.0.gate.lock().await;
        let persistent = self.save(&session).await;
        // Do not leave an older, now rotated token available for the next daemon.
        let deletion_failed = !persistent && self.0.store.delete(true).await.is_err();
        let mut state = self.0.state.lock().unwrap();
        state.session = Some(session);
        state.loaded = true;
        state.pending = None;
        state.persistent = persistent;
        state.deletion_failed = deletion_failed;
    }

    pub async fn login(&self, consent: bool) -> Result<()> {
        let path = self.0.path.as_deref().context("Missing state directory")?;
        ensure!(path.is_absolute(), "Expected absolute state directory");
        let session = Session::login(path, consent).await?;
        let this = self.clone();
        // Installing the new session must also survive a disconnected login caller.
        tokio::spawn(async move { this.install(session).await })
            .await
            .map_err(|_| anyhow::anyhow!("Cannot save ChatGPT sign-in"))?;
        Ok(())
    }

    async fn refresh(&self) -> std::result::Result<(), &'static str> {
        let _gate = self.0.gate.lock().await;
        self.load(true).await?;
        {
            let state = self.0.state.lock().unwrap();
            let session = state
                .session
                .as_ref()
                .ok_or("ChatGPT signed out. Run wisp login.")?;
            if !session.direct {
                return Err("ChatGPT plan use was not granted. Run wisp login --consent");
            }
            if session.expires > Instant::now() + Duration::from_secs(60) {
                return Ok(());
            }
            if session.refresh.is_none() {
                return Err("Session expired. Run wisp login");
            }
        }
        let http = match &self.0.http {
            Some(http) => http.clone(),
            None => client().map_err(|_| "Cannot initialize HTTPS")?,
        };
        // The gate prevents login/logout/load from touching this session during rotation.
        let mut session = self
            .0
            .state
            .lock()
            .unwrap()
            .session
            .clone()
            .ok_or("ChatGPT signed out. Run wisp login.")?;
        let result = session.renew(&http, &self.0.endpoint).await;
        match result {
            Ok(()) | Err(RefreshError::UpdatedButInvalid(_)) => {
                let invalid = match result {
                    Err(RefreshError::UpdatedButInvalid(message)) => Some(message),
                    _ => None,
                };
                let persistent = self.save(&session).await;
                let deletion_failed = !persistent && self.0.store.delete(true).await.is_err();
                let direct = session.direct;
                let mut state = self.0.state.lock().unwrap();
                state.session = Some(session);
                state.persistent = persistent;
                state.deletion_failed = deletion_failed;
                if let Some(message) = invalid {
                    return Err(message);
                }
                if !direct {
                    return Err("Plan access lost. Run wisp login --consent");
                }
                Ok(())
            }
            Err(RefreshError::Rejected) => {
                let failed = self.0.store.delete(true).await.is_err();
                let mut state = self.0.state.lock().unwrap();
                state.session = None;
                state.persistent = false;
                state.deletion_failed = failed;
                if failed {
                    Err(
                        "ChatGPT session rejected; saved sign-in could not be deleted. Unlock the system keyring and run wisp logout.",
                    )
                } else {
                    Err("ChatGPT session expired or rejected. Run wisp login")
                }
            }
            Err(RefreshError::Failed(message)) => {
                self.0.state.lock().unwrap().session = Some(session);
                Err(message)
            }
        }
    }

    pub async fn access(&self) -> Result<String> {
        let mut receiver = {
            let mut state = self.0.state.lock().unwrap();
            if state.pending.is_none()
                && let Some(session) = &state.session
                && session.direct
                && session.expires > Instant::now() + Duration::from_secs(60)
            {
                return Ok(session.access.clone());
            }
            if let Some(pending) = &state.pending {
                pending.clone()
            } else {
                let (sender, receiver) = tokio::sync::watch::channel(None);
                state.pending = Some(receiver.clone());
                let this = self.clone();
                tokio::spawn(async move {
                    let result = this.refresh().await;
                    let _ = sender.send_replace(Some(result));
                });
                receiver
            }
        };
        let result = loop {
            if let Some(result) = *receiver.borrow_and_update() {
                break result;
            }
            receiver
                .changed()
                .await
                .map_err(|_| anyhow::anyhow!("ChatGPT refresh interrupted"))?;
        };
        let mut state = self.0.state.lock().unwrap();
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.same_channel(&receiver))
        {
            state.pending = None;
        }
        result.map_err(anyhow::Error::msg)?;
        let session = state
            .session
            .as_ref()
            .context("ChatGPT signed out. Run wisp login.")?;
        ensure!(session.direct, "Plan access lost. Run wisp login --consent");
        Ok(session.access.clone())
    }

    pub async fn logout(&self) -> Result<()> {
        let this = self.clone();
        tokio::spawn(async move {
            let _gate = this.0.gate.lock().await;
            let needs_load = this.0.state.lock().unwrap().session.is_none();
            let (saved, revocation_unknown) = if needs_load {
                match this.0.store.load(true).await {
                    Ok(Some(bytes)) => {
                        let session = this.decode(&bytes);
                        let unknown = session.is_none();
                        (session, unknown)
                    }
                    Ok(None) => (None, false),
                    Err(_) => (None, true),
                }
            } else {
                (None, false)
            };
            // Delete before any network call, even if startup never loaded the item.
            if this.0.store.delete(true).await.is_err() {
                this.0.state.lock().unwrap().deletion_failed = true;
                bail!("ChatGPT saved sign-in could not be deleted; it may still be stored. Unlock the system keyring and run wisp logout again.");
            }
            let session = {
                let mut state = this.0.state.lock().unwrap();
                state.loaded = true;
                state.pending = None;
                state.persistent = false;
                state.deletion_failed = false;
                state.session.take().or(saved)
            };
            if let Some(session) = session {
                session.revoke(this.0.http.as_ref(), &this.0.revoke_endpoint).await?;
            } else if revocation_unknown {
                bail!("Signed out locally. Remote revocation unconfirmed. Check ChatGPT settings.");
            }
            Ok(())
        }).await.map_err(|_| anyhow::anyhow!("ChatGPT logout interrupted"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chatgpt::store::Operation;
    use tokio::sync::Notify;

    const OLD: &str = "private-old-refresh";
    const NEW: &str = "private-new-refresh";
    const ACCESS: &str = "private-access";
    const ROTATED: &str = r#"{"access_token":"private-access","refresh_token":"private-new-refresh","token_type":"Bearer","expires_in":3600,"scope":"chatgpt.tokens.use.direct"}"#;

    #[derive(Default)]
    struct MemoryState {
        bytes: Option<Vec<u8>>,
        locked: bool,
        fail_load: bool,
        fail_save: bool,
        fail_delete: bool,
        pause_load: bool,
        pause_save: bool,
        prompts: Vec<bool>,
        events: Vec<&'static str>,
    }

    #[derive(Default)]
    struct Memory {
        state: Mutex<MemoryState>,
        load_started: Notify,
        load_release: Notify,
        save_started: Notify,
        save_release: Notify,
    }

    impl Store for Memory {
        fn load(&self, prompt: bool) -> Operation<'_, Option<Vec<u8>>> {
            Box::pin(async move {
                let (bytes, pause, fail) = {
                    let mut state = self.state.lock().unwrap();
                    state.prompts.push(prompt);
                    state.events.push("load");
                    (
                        state.bytes.clone(),
                        std::mem::take(&mut state.pause_load),
                        state.fail_load || (state.locked && !prompt),
                    )
                };
                self.load_started.notify_one();
                if pause {
                    self.load_release.notified().await;
                }
                if fail {
                    bail!("private-old-refresh: private remote store error");
                }
                Ok(bytes)
            })
        }

        fn save<'a>(&'a self, bytes: &'a [u8]) -> Operation<'a, ()> {
            Box::pin(async move {
                let pause = {
                    let mut state = self.state.lock().unwrap();
                    state.events.push("save");
                    std::mem::take(&mut state.pause_save)
                };
                self.save_started.notify_one();
                if pause {
                    self.save_release.notified().await;
                }
                let mut state = self.state.lock().unwrap();
                if state.fail_save {
                    bail!("private-new-refresh: private remote store error");
                }
                state.bytes = Some(bytes.to_vec());
                Ok(())
            })
        }

        fn delete(&self, _: bool) -> Operation<'_, ()> {
            Box::pin(async move {
                let mut state = self.state.lock().unwrap();
                state.events.push("delete");
                if state.fail_delete {
                    bail!("private-old-refresh: private remote store error");
                }
                state.bytes = None;
                Ok(())
            })
        }
    }

    fn saved(refresh: &str) -> Vec<u8> {
        serde_json::to_vec(&Saved {
            client_id: "issued".into(),
            subject: "account".into(),
            refresh_token: refresh.into(),
            direct: true,
        })
        .unwrap()
    }

    fn session(refresh: &str) -> Session {
        Session {
            client_id: "issued".into(),
            subject: "account".into(),
            refresh: Some(refresh.into()),
            access: ACCESS.into(),
            expires: Instant::now() + Duration::from_secs(3600),
            direct: true,
        }
    }

    fn fixture(store: Arc<Memory>, endpoint: &str) -> (tempfile::TempDir, Sessions) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chatgpt.json");
        Host {
            host: Uuid::new_v4(),
            registration: Some(Registration {
                client_id: "issued".into(),
                subject: "account".into(),
            }),
        }
        .save(&path)
        .unwrap();
        let sessions = Sessions(Arc::new(Inner {
            state: Mutex::new(State::default()),
            gate: tokio::sync::Mutex::new(()),
            store,
            path: Some(path),
            http: Some(
                reqwest::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(2))
                    .build()
                    .unwrap(),
            ),
            endpoint: endpoint.into(),
            revoke_endpoint: endpoint.into(),
        }));
        (dir, sessions)
    }

    impl Sessions {
        pub(crate) fn isolated() -> Self {
            Self(Arc::new(Inner {
                state: Mutex::new(State {
                    loaded: true,
                    ..Default::default()
                }),
                gate: tokio::sync::Mutex::new(()),
                store: Arc::new(Memory::default()),
                path: None,
                http: None,
                endpoint: TOKEN.into(),
                revoke_endpoint: "https://auth.openai.com/api/accounts/oauth/revoke".into(),
            }))
        }

        pub(crate) async fn sign_in_session_only(&self) {
            let mut session = session(NEW);
            session.refresh = None;
            self.install(session).await;
        }
    }

    fn memory() -> Arc<Memory> {
        let store = Arc::new(Memory::default());
        store.state.lock().unwrap().bytes = Some(saved(OLD));
        store
    }

    async fn within<T>(future: impl Future<Output = T>) -> T {
        timeout(Duration::from_secs(5), future)
            .await
            .expect("test timed out")
    }

    // A zero response closes the socket; u16::MAX leaves it pending for timeout tests.
    async fn token_server(
        replies: &[(u16, &str)],
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let replies: Vec<_> = replies
            .iter()
            .map(|(status, body)| (*status, (*body).to_owned()))
            .collect();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in replies {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert!(socket.read_line(&mut headers).await.unwrap() > 0);
                }
                let len: usize = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .map(str::to_owned)
                    })
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut bytes = vec![0; len];
                socket.read_exact(&mut bytes).await.unwrap();
                requests.push(String::from_utf8(bytes).unwrap());
                if status == 0 {
                    continue;
                }
                if status == u16::MAX {
                    std::future::pending::<()>().await;
                }
                let response = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        (endpoint, task)
    }

    #[tokio::test]
    async fn restored_concurrent_requests_refresh_once_and_save_before_use() {
        within(async {
            let (endpoint, server) = token_server(&[(200, ROTATED)]).await;
            let store = memory();
            store.state.lock().unwrap().pause_save = true;
            let (_dir, sessions) = fixture(store.clone(), &endpoint);
            sessions.restore();
            store.load_started.notified().await;
            let first = tokio::spawn({
                let sessions = sessions.clone();
                async move { sessions.access().await }
            });
            let second = tokio::spawn({
                let sessions = sessions.clone();
                async move { sessions.access().await }
            });
            store.save_started.notified().await;
            assert!(!first.is_finished() && !second.is_finished());
            assert_eq!(store.state.lock().unwrap().bytes, Some(saved(OLD)));
            store.save_release.notify_one();
            assert_eq!(first.await.unwrap().unwrap(), ACCESS);
            assert_eq!(second.await.unwrap().unwrap(), ACCESS);
            assert_eq!(store.state.lock().unwrap().bytes, Some(saved(NEW)));
            let requests = server.await.unwrap();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].contains("refresh_token=private-old-refresh"));
            assert_eq!(store.state.lock().unwrap().prompts, [false]);
            let stored = store.state.lock().unwrap().bytes.clone().unwrap();
            assert!(!String::from_utf8(stored).unwrap().contains(ACCESS));
            assert!(sessions.status().contains("system keyring"));

            // A new daemon has only the refresh token: its first use refreshes again.
            let (endpoint, server) = token_server(&[(200, ROTATED)]).await;
            let (_dir, restarted) = fixture(store.clone(), &endpoint);
            assert_eq!(restarted.access().await.unwrap(), ACCESS);
            assert!(server.await.unwrap()[0].contains("refresh_token=private-new-refresh"));
        })
        .await;
    }

    #[tokio::test]
    async fn dropped_refresh_caller_still_saves_and_next_caller_gets_result() {
        within(async {
            let (endpoint, server) = token_server(&[(200, ROTATED)]).await;
            let store = memory();
            store.state.lock().unwrap().pause_save = true;
            let (_dir, sessions) = fixture(store.clone(), &endpoint);
            let caller = tokio::spawn({
                let sessions = sessions.clone();
                async move { sessions.access().await }
            });
            store.save_started.notified().await;
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
            store.save_release.notify_one();
            assert_eq!(sessions.access().await.unwrap(), ACCESS);
            assert_eq!(store.state.lock().unwrap().bytes, Some(saved(NEW)));
            assert_eq!(server.await.unwrap().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn rejected_refresh_deletes_but_network_and_server_errors_keep_session() {
        within(async {
            for status in [400, 401, 403] {
                let body = if status == 403 {
                    r#"{"error":"invalid_grant","detail":"private-old-refresh"}"#
                } else {
                    "private-old-refresh non-JSON rejection"
                };
                let (endpoint, server) = token_server(&[(status, body)]).await;
                let store = memory();
                let (_dir, sessions) = fixture(store.clone(), &endpoint);
                let error = sessions.access().await.unwrap_err();
                assert!(!format!("{error:?}").contains(OLD));
                assert!(store.state.lock().unwrap().bytes.is_none());
                assert!(!sessions.signed_in());
                assert!(sessions.access().await.is_err());
                server.await.unwrap();
            }
            for status in [0, 500] {
                let (endpoint, server) = token_server(&[
                    (
                        status,
                        r#"{"error":"invalid_grant","detail":"private-old-refresh"}"#,
                    ),
                    (200, ROTATED),
                ])
                .await;
                let store = memory();
                let (_dir, sessions) = fixture(store.clone(), &endpoint);
                let error = sessions.access().await.unwrap_err();
                assert!(!format!("{error:?}").contains(OLD));
                assert_eq!(store.state.lock().unwrap().bytes, Some(saved(OLD)));
                assert!(sessions.signed_in());
                assert_eq!(sessions.access().await.unwrap(), ACCESS);
                assert_eq!(server.await.unwrap().len(), 2);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn refresh_timeout_keeps_saved_session() {
        within(async {
            let (endpoint, server) = token_server(&[(u16::MAX, "")]).await;
            let store = memory();
            let (_dir, sessions) = fixture(store.clone(), &endpoint);
            assert!(sessions.access().await.is_err());
            assert_eq!(store.state.lock().unwrap().bytes, Some(saved(OLD)));
            assert!(sessions.signed_in());
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        })
        .await;
    }

    #[tokio::test]
    async fn missing_locked_and_unavailable_keyrings_are_retryable() {
        within(async {
            let store = Arc::new(Memory::default());
            let (_dir, sessions) = fixture(store.clone(), "");
            assert!(
                sessions
                    .access()
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("signed out")
            );
            assert!(!sessions.signed_in());
            sessions.logout().await.unwrap();

            let (endpoint, server) = token_server(&[(200, ROTATED)]).await;
            let store = memory();
            store.state.lock().unwrap().locked = true;
            let (_dir, sessions) = fixture(store.clone(), &endpoint);
            {
                let _gate = sessions.0.gate.lock().await;
                assert!(sessions.load(false).await.is_err());
            }
            assert_eq!(sessions.access().await.unwrap(), ACCESS);
            assert_eq!(store.state.lock().unwrap().prompts, [false, true]);
            server.await.unwrap();

            let store = memory();
            store.state.lock().unwrap().fail_load = true;
            let (_dir, sessions) = fixture(store.clone(), "");
            assert!(sessions.load(false).await.is_err());
            let error = sessions.access().await.unwrap_err();
            assert!(!format!("{error:?}").contains(OLD));
            assert_eq!(store.state.lock().unwrap().bytes, Some(saved(OLD)));
            store.state.lock().unwrap().fail_load = false;
            sessions.install(session(NEW)).await;
            assert_eq!(sessions.access().await.unwrap(), ACCESS);
        })
        .await;
    }

    #[tokio::test]
    async fn login_and_later_save_failures_report_session_only() {
        within(async {
            let store = memory();
            store.state.lock().unwrap().fail_save = true;
            let (_dir, sessions) = fixture(store.clone(), "");
            sessions.install(session(NEW)).await;
            assert!(
                sessions
                    .status()
                    .starts_with("ChatGPT signed in · session only")
            );
            assert_eq!(sessions.access().await.unwrap(), ACCESS);
            assert!(store.state.lock().unwrap().bytes.is_none());

            let store = memory();
            {
                let mut state = store.state.lock().unwrap();
                state.fail_load = true;
                state.fail_save = true;
                state.fail_delete = true;
            }
            let (_dir, sessions) = fixture(store, "");
            sessions.install(session(NEW)).await;
            assert!(sessions.status().contains("session only"));
            assert!(sessions.status().contains("could not be deleted"));
            assert_eq!(sessions.access().await.unwrap(), ACCESS);

            let (endpoint, server) = token_server(&[(200, ROTATED)]).await;
            let store = memory();
            let (_dir, sessions) = fixture(store.clone(), &endpoint);
            sessions.load(false).await.unwrap();
            assert!(sessions.status().contains("system keyring"));
            store.state.lock().unwrap().fail_save = true;
            assert_eq!(sessions.access().await.unwrap(), ACCESS);
            assert!(sessions.status().contains("session only"));
            assert!(store.state.lock().unwrap().bytes.is_none());
            server.await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn offline_logout_deletes_even_without_restore_and_failed_delete_is_explicit() {
        within(async {
            for loaded in [false, true] {
                let (endpoint, server) = token_server(&[(0, "")]).await;
                let store = memory();
                let (_dir, sessions) = fixture(store.clone(), &endpoint);
                if loaded {
                    sessions.load(false).await.unwrap();
                }
                let error = sessions.logout().await.unwrap_err();
                assert!(error.to_string().contains("Remote revocation unconfirmed"));
                assert!(store.state.lock().unwrap().bytes.is_none());
                assert!(!sessions.signed_in());
                assert!(server.await.unwrap()[0].contains("token=private-old-refresh"));
                assert_eq!(store.state.lock().unwrap().events.last(), Some(&"delete"));
            }

            let (endpoint, server) = token_server(&[(200, "")]).await;
            let store = memory();
            let (_dir, sessions) = fixture(store.clone(), &endpoint);
            sessions.logout().await.unwrap();
            assert!(store.state.lock().unwrap().bytes.is_none());
            assert!(server.await.unwrap()[0].contains("token_type_hint=refresh_token"));

            let store = memory();
            store.state.lock().unwrap().fail_delete = true;
            let (_dir, sessions) = fixture(store.clone(), "");
            let error = sessions.logout().await.unwrap_err();
            assert!(error.to_string().contains("may still be stored"));
            assert!(!format!("{error:?}").contains(OLD));
            assert_eq!(store.state.lock().unwrap().bytes, Some(saved(OLD)));
            assert!(sessions.status().contains("could not be deleted"));

            let unreadable = memory();
            unreadable.state.lock().unwrap().fail_load = true;
            let (_dir, sessions) = fixture(unreadable.clone(), "");
            assert!(
                sessions
                    .logout()
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("Remote revocation unconfirmed")
            );
            assert!(unreadable.state.lock().unwrap().bytes.is_none());

            // A rejected token must not conceal a failed delete either.
            let (endpoint, server) = token_server(&[(401, "")]).await;
            let (_dir, sessions) = fixture(store.clone(), &endpoint);
            assert!(
                sessions
                    .access()
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("could not be deleted")
            );
            assert!(store.state.lock().unwrap().bytes.is_some());
            server.await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn login_during_background_load_wins_and_reload_reuses_it() {
        within(async {
            let store = memory();
            store.state.lock().unwrap().pause_load = true;
            let (dir, sessions) = fixture(store.clone(), "");
            sessions.restore();
            store.load_started.notified().await;
            let (started, waiting) = tokio::sync::oneshot::channel();
            let login = tokio::spawn({
                let sessions = sessions.clone();
                async move {
                    started.send(()).unwrap();
                    sessions.install(session(NEW)).await;
                }
            });
            waiting.await.unwrap();
            store.load_release.notify_one();
            login.await.unwrap();
            assert_eq!(store.state.lock().unwrap().bytes, Some(saved(NEW)));
            let account = crate::chatgpt::Account {
                sessions: sessions.clone(),
                ..Default::default()
            };
            drop(account);
            let account = crate::chatgpt::Account {
                sessions: sessions.clone(),
                ..Default::default()
            };
            sessions.restore();
            assert_eq!(account.access().await.unwrap(), ACCESS);
            assert!(account.status().contains("system keyring"));
            let registration = fs::read_to_string(dir.path().join("chatgpt.json")).unwrap();
            assert!(
                !registration.contains(OLD)
                    && !registration.contains(NEW)
                    && !registration.contains(ACCESS)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn mismatched_damaged_or_unbound_items_are_removed() {
        within(async {
            let mut cases = vec![b"private-old-refresh damaged json".to_vec(), vec![0xff]];
            for (field, value) in [
                ("client_id", "other"),
                ("subject", "other"),
                ("refresh_token", ""),
                ("refresh_token", "private\nrefresh"),
                ("unexpected", "private-old-refresh"),
            ] {
                let mut item: serde_json::Value = serde_json::from_slice(&saved(OLD)).unwrap();
                item[field] = value.into();
                cases.push(serde_json::to_vec(&item).unwrap());
            }
            for bytes in cases {
                let store = memory();
                store.state.lock().unwrap().bytes = Some(bytes);
                let (_dir, sessions) = fixture(store.clone(), "");
                sessions.load(false).await.unwrap();
                assert!(!sessions.signed_in());
                assert!(store.state.lock().unwrap().bytes.is_none());
            }
            for registration in ["{}", "damaged"] {
                let store = memory();
                let (dir, sessions) = fixture(store.clone(), "");
                fs::write(dir.path().join("chatgpt.json"), registration).unwrap();
                sessions.load(false).await.unwrap();
                assert!(!sessions.signed_in());
                assert!(store.state.lock().unwrap().bytes.is_none());
            }
        })
        .await;
    }

    #[tokio::test]
    async fn rotation_is_saved_even_with_invalid_access_or_lost_consent() {
        within(async {
            for body in [
                r#"{"refresh_token":"private-new-refresh","access_token":"private-access","token_type":"Bearer","expires_in":0}"#,
                r#"{"refresh_token":"private-new-refresh"}"#,
                r#"{"refresh_token":"private-new-refresh","access_token":"private-access","token_type":"Bearer","expires_in":3600,"scope":"openid"}"#,
            ] {
                let (endpoint, server) = token_server(&[(200, body)]).await;
                let store = memory();
                let (_dir, sessions) = fixture(store.clone(), &endpoint);
                let error = sessions.access().await.unwrap_err();
                assert!(!format!("{error:?}").contains(ACCESS));
                let bytes = store.state.lock().unwrap().bytes.clone().unwrap();
                let saved: Saved = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(saved.refresh_token, NEW);
                assert!(!String::from_utf8(bytes).unwrap().contains(ACCESS));
                server.await.unwrap();
            }
        }).await;
    }

    #[tokio::test]
    async fn secrets_are_redacted_from_debug_errors_and_provider_status() {
        within(async {
            let store = memory();
            let (_dir, sessions) = fixture(store.clone(), "");
            sessions.install(session(NEW)).await;
            let account = crate::chatgpt::Account {
                sessions: sessions.clone(),
                ..Default::default()
            };
            let provider = crate::provider::Provider::ChatGpt(account);
            let snapshot = provider.status_snapshot();
            assert!(snapshot.signed_in);
            let mut output = format!(
                "{sessions:?} {:?} {:?}",
                session(NEW),
                serde_json::from_slice::<Saved>(&saved(NEW)).unwrap()
            );
            output.push_str(&snapshot.summary);
            {
                let mut state = sessions.0.state.lock().unwrap();
                state.session.as_mut().unwrap().direct = false;
            }
            let snapshot = provider.status_snapshot();
            assert!(snapshot.signed_in && snapshot.plan_use_disabled);
            output.push_str(&snapshot.summary);
            store.state.lock().unwrap().fail_delete = true;
            output.push_str(&format!("{:?}", sessions.logout().await.unwrap_err()));
            for secret in [OLD, NEW, ACCESS] {
                assert!(!output.contains(secret));
            }
        })
        .await;
    }

    #[test]
    fn callback_is_bound_to_attempt_and_registration() {
        let mut host = Host {
            host: Uuid::new_v4(),
            registration: None,
        };
        let a = Attempt::new(4567);
        let callback =
            |query: &str| format!("GET /auth/callback?state={}&{query} HTTP/1.1\r\n", a.state);
        let url = a.url(&host, false).unwrap();
        assert!(!url.as_str().contains(&a.verifier));
        assert!(url.as_str().contains("agent_name_hint=Wisp"));
        assert!(
            a.parse("GET /auth/callback?state=wrong&code=x HTTP/1.1", &host)
                .unwrap()
                .is_none()
        );
        assert!(
            a.parse(&callback("error=access_denied&code=x"), &host)
                .is_err()
        );
        assert!(a.parse(&callback("code=x"), &host).is_err());
        assert!(
            a.parse(&callback("code=x&client_id=dynamic_agent_client"), &host)
                .is_err()
        );
        assert_eq!(
            a.parse(&callback("code=x&client_id=issued"), &host)
                .unwrap()
                .unwrap()
                .1,
            "issued"
        );
        host.registration = Some(Registration {
            client_id: "issued".into(),
            subject: "test".into(),
        });
        assert!(
            !a.url(&host, false)
                .unwrap()
                .as_str()
                .contains("agent_name_hint")
        );
        assert!(a.parse(&callback("code=x&client_id=wrong"), &host).is_err());
        assert_eq!(
            a.parse(&callback("code=x"), &host).unwrap().unwrap().1,
            "issued"
        );
        assert!(
            a.parse(&callback("code=x&code=y"), &host)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn direct_scope_must_be_exact() {
        assert!(granted("resource.invoke chatgpt.tokens.use.direct openid"));
        assert!(!granted("openid chatgpt.tokens.use.direct.extra"));
        assert!(!granted("openid resource.invoke"));
    }
}
