//! Single-registration public client. Only host and verified registration IDs persist.
use super::{client, read_json};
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
    path::Path,
    process::Stdio,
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

pub(super) struct Session {
    client_id: String,
    access: String,
    refresh: Option<String>,
    expires: Instant,
    pub direct: bool,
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
            subject,
        });
        host.save(path)?;
        Ok(Self {
            client_id: id,
            access: tokens.access_token,
            refresh: tokens.refresh_token,
            expires,
            direct,
        })
    }
    pub async fn access(&mut self) -> Result<&str> {
        ensure!(
            self.direct,
            "ChatGPT plan use was not granted. Run wisp login --consent"
        );
        if self.expires <= Instant::now() + Duration::from_secs(60) {
            let refresh = self
                .refresh
                .as_deref()
                .context("Session expired. Run wisp login")?;
            let tokens: Tokens = read_json(client()?.post(TOKEN).form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &self.client_id),
                ("refresh_token", refresh),
                ("resource", RESOURCE),
            ]))
            .await?;
            self.expires = expiry(&tokens)?;
            self.access = tokens.access_token;
            if tokens.refresh_token.is_some() {
                self.refresh = tokens.refresh_token;
            }
            if let Some(scope) = tokens.scope {
                self.direct = granted(&scope);
            }
            ensure!(self.direct, "Plan access lost. Run wisp login --consent");
        }
        Ok(&self.access)
    }
    pub async fn revoke(self) -> Result<()> {
        if let Some(token) = self.refresh {
            let res = client()?
                .post("https://auth.openai.com/api/accounts/oauth/revoke")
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

#[cfg(test)]
mod tests {
    use super::*;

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
