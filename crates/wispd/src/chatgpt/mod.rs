use crate::provider::{InferenceError, Input, Proposal, safe};
mod auth;
mod store;
use anyhow::{Context, Result, bail, ensure};
pub(crate) use auth::Sessions;
use reqwest::{Client, RequestBuilder, redirect::Policy};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::time::Duration;

fn client() -> Result<Client> {
    Client::builder()
        .https_only(true)
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .http2_keep_alive_interval(Duration::from_secs(15))
        .http2_keep_alive_while_idle(true)
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(55))
        .build()
        .context("Cannot initialize HTTPS")
}

async fn send(req: RequestBuilder) -> Result<reqwest::Response> {
    let res = req.send().await.map_err(|error| {
        InferenceError::connection(error, "Cannot reach OpenAI. Check your connection.")
    })?;
    match res.status().as_u16() {
        200 => (),
        401 => bail!("ChatGPT session expired or rejected. Run wisp login"),
        403 => bail!("ChatGPT plan or workspace does not permit this request"),
        429 => bail!(InferenceError::Transient(
            "ChatGPT usage limit reached. Try again later.".into()
        )),
        code => {
            return Err(InferenceError::http(
                res.status(),
                format!("OpenAI rejected the request (HTTP {code})"),
            ));
        }
    }
    Ok(res)
}

async fn bytes(req: RequestBuilder) -> Result<Vec<u8>> {
    let mut res = send(req).await?;
    let mut body = Vec::new();
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("OpenAI response interrupted"))?
    {
        ensure!(
            body.len() + chunk.len() <= 2_097_152,
            "OpenAI reply too large"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
async fn read_json<T: DeserializeOwned>(req: RequestBuilder) -> Result<T> {
    serde_json::from_slice(&bytes(req).await?)
        .map_err(|_| anyhow::anyhow!("Unexpected OpenAI response"))
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<Model>,
}
#[derive(Deserialize)]
struct Model {
    slug: String,
    display_name: String,
    visibility: String,
}

#[derive(Default)]
pub struct Account {
    pub(crate) effort: Option<String>,
    /// The slug the user chose. Until then, or if the account loses it, the catalog's first model is used.
    pub(crate) preferred: Option<String>,
    pub(crate) sessions: Sessions,
    models: Vec<Model>,
    http: Option<Client>,
    store: bool,
    last_response_id: Option<String>,
}

impl Account {
    fn client(&mut self) -> Result<&Client> {
        if self.http.is_none() {
            self.http = Some(client()?);
        }
        Ok(self.http.as_ref().unwrap())
    }

    pub async fn warm(&mut self) {
        if self.sessions.direct()
            && let Ok(http) = self.client()
        {
            let _ = http
                .head("https://api.openai.com/v1/models")
                .timeout(Duration::from_secs(2))
                .send()
                .await;
        }
    }

    pub fn set_chaining(&mut self, enabled: bool) {
        self.store = enabled;
        if !enabled {
            self.reset_chain();
        }
    }

    pub fn reset_chain(&mut self) {
        self.last_response_id = None;
    }

    pub fn status(&self) -> String {
        let mut status = self.sessions.status();
        if self.sessions.signed_in() && self.sessions.direct() {
            status.push_str(" · ");
            status.push_str(
                self.models
                    .first()
                    .map_or("model not loaded", |m| m.display_name.as_str()),
            );
        }
        status
    }
    pub async fn login(&mut self, consent: bool) -> Result<String> {
        self.sessions.login(consent).await?;
        self.set_chaining(false);
        self.models.clear();
        Ok(self.status())
    }
    pub async fn logout(&mut self) -> Result<String> {
        self.models.clear();
        self.set_chaining(false);
        self.sessions.logout().await?;
        Ok("Signed out of ChatGPT. Local commands remain available.".into())
    }
    async fn access(&self) -> Result<String> {
        self.sessions.access().await
    }
    pub async fn model(&mut self) -> Result<&str> {
        if self.models.is_empty() {
            let request = self
                .client()?
                .get("https://api.openai.com/v1/models")
                .bearer_auth(self.access().await?);
            let catalog: Catalog = read_json(request).await?;
            self.load(catalog);
        }
        Ok(&self
            .models
            .first()
            .context("No available ChatGPT plan models")?
            .display_name)
    }
    fn load(&mut self, catalog: Catalog) {
        self.models = catalog
            .models
            .into_iter()
            .filter(|m| m.visibility == "list" && safe(&m.slug, 100) && safe(&m.display_name, 128))
            .collect();
        if let Some(i) = self
            .models
            .iter()
            .position(|m| Some(&m.slug) == self.preferred.as_ref())
        {
            self.models.swap(0, i);
        }
    }
    #[cfg(test)]
    pub(crate) fn with_models(models: &[(&str, &str)], preferred: Option<&str>) -> Self {
        let mut account = Self {
            preferred: preferred.map(Into::into),
            ..Default::default()
        };
        account.load(Catalog {
            models: models
                .iter()
                .map(|(slug, name)| Model {
                    slug: (*slug).into(),
                    display_name: (*name).into(),
                    visibility: "list".into(),
                })
                .collect(),
        });
        account
    }
    pub async fn select(&mut self, slug: Option<String>) -> Result<String> {
        if slug.is_none() {
            let previous = std::mem::take(&mut self.models);
            if let Err(error) = self.model().await {
                self.models = previous;
                return Err(error);
            }
            if let Some(active) = previous.first()
                && let Some(i) = self.models.iter().position(|m| m.slug == active.slug)
            {
                self.models.swap(0, i);
            }
        } else {
            self.model().await?;
        }
        if let Some(slug) = slug {
            let index = self
                .models
                .iter()
                .position(|m| {
                    m.slug.eq_ignore_ascii_case(&slug) || m.display_name.eq_ignore_ascii_case(&slug)
                })
                .context("Unknown model. Run wisp model and use a name in brackets")?;
            self.models.swap(0, index);
            self.preferred = Some(self.models[0].slug.clone());
            self.reset_chain();
        }
        Ok(self
            .models
            .iter()
            .take(40)
            .enumerate()
            .map(|(i, m)| {
                format!(
                    "{} {} ({})",
                    if i == 0 { "*" } else { " " },
                    m.display_name,
                    m.slug
                )
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }
    /// Deltas are unvalidated previews. Only the completed proposal can be executed.
    pub async fn infer(
        &mut self,
        input: Input<'_>,
        check: impl FnOnce() -> Result<()>,
        mut on_delta: impl FnMut(&str),
    ) -> Result<Proposal> {
        let model = &self.models.first().context("Model selection expired")?.slug;
        let body = self.request(model, input, self.effort.as_deref())?;
        let req = self
            .client()?
            .post("https://api.openai.com/v1/responses")
            .json(&body)
            .bearer_auth(self.access().await?);
        check()?;
        let mut response = send(req).await?;
        let mut stream = ResponseStream::default();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| InferenceError::Transient("OpenAI response interrupted".into()))?
        {
            stream.push(&chunk, &mut on_delta)?;
            if stream.done {
                break;
            }
        }
        let (proposal, id) = stream.finish(&mut on_delta)?;
        if self.store {
            self.last_response_id = id;
        }
        Ok(proposal)
    }

    fn request(&self, model: &str, input: Input<'_>, effort: Option<&str>) -> Result<Value> {
        let mut format = input.schema();
        format["type"] = json!("json_schema");
        let mut body = json!({"model":model,"store":self.store,"stream":true,"instructions":input.instructions(),
        "input":[{"role":"user","content":input.content(true)?}],"text":{"format":format}});
        if let Some(value) = effort {
            body["reasoning"] = json!({"effort":value});
        }
        if self.store
            && let Some(id) = &self.last_response_id
        {
            body["previous_response_id"] = json!(id);
        }
        Ok(body)
    }
}

#[derive(Default)]
struct ResponseStream {
    line: Vec<u8>,
    received: usize,
    output: Option<(Proposal, Option<String>)>,
    done: bool,
}

impl ResponseStream {
    fn push(&mut self, chunk: &[u8], on_delta: &mut impl FnMut(&str)) -> Result<()> {
        self.received += chunk.len();
        ensure!(
            self.received <= 2_097_152,
            InferenceError::InvalidReply("too long")
        );
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            if self.done {
                break;
            }
            self.line.extend_from_slice(part);
            if part.ends_with(b"\n") {
                self.parse_line(on_delta)?;
                self.line.clear();
            }
        }
        Ok(())
    }

    fn finish(mut self, on_delta: &mut impl FnMut(&str)) -> Result<(Proposal, Option<String>)> {
        if !self.line.is_empty() {
            self.parse_line(on_delta)?;
        }
        self.output.context(InferenceError::Transient(
            "ChatGPT stream ended before completion".into(),
        ))
    }

    fn parse_line(&mut self, on_delta: &mut impl FnMut(&str)) -> Result<()> {
        let unreadable = || InferenceError::InvalidReply("unreadable provider response");
        let line = std::str::from_utf8(&self.line).map_err(|_| unreadable())?;
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            return Ok(());
        };
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let event: Value = serde_json::from_str(data).map_err(|_| unreadable())?;
        match event["type"].as_str() {
            Some("error" | "response.failed") => {
                bail!("ChatGPT did not complete the response")
            }
            Some("response.incomplete") => {
                bail!(InferenceError::InvalidReply("incomplete"))
            }
            Some("response.output_text.delta") => {
                ensure!(self.output.is_none(), unreadable());
                on_delta(event["delta"].as_str().context(unreadable())?);
            }
            Some("response.completed") => {
                self.output = Some(self.completion(&event)?);
            }
            _ => (),
        }
        Ok(())
    }
    fn completion(&self, event: &Value) -> Result<(Proposal, Option<String>)> {
        let invalid = InferenceError::InvalidReply;
        let response = &event["response"];
        ensure!(
            self.output.is_none() && response["status"] == "completed",
            invalid("unexpected completion")
        );
        let items = response["output"].as_array().context(invalid("empty"))?;
        let mut raw = String::new();
        for msg in items.iter().filter(|i| i["type"] != "reasoning") {
            ensure!(
                msg["type"] == "message" && msg["role"] == "assistant",
                invalid("tool call")
            );
            let content = msg["content"].as_array().context(invalid("empty"))?;
            ensure!(
                content.len() == 1 && content[0]["type"] == "output_text",
                invalid("refusal or several outputs")
            );
            let text = content[0]["text"].as_str().context(invalid("empty"))?;
            // The model may say what it is doing before its reply. Anything that looks like a
            // reply is kept, because an action there makes a later answer too early.
            if msg["phase"] == "commentary" && !text.trim_start().starts_with('{') {
                continue;
            }
            raw.push_str(text);
            raw.push('\n');
        }
        let id = response["id"]
            .as_str()
            .filter(|id| safe(id, 256))
            .map(str::to_owned);
        Ok((Proposal::parse(&raw)?, id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn completed(bytes: &[u8]) -> Result<Proposal> {
        let mut stream = ResponseStream::default();
        stream.push(bytes, &mut |_| {})?;
        Ok(stream.finish(&mut |_| {})?.0)
    }

    fn event(text: &str) -> String {
        let item = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]});
        let event = json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[{"type":"reasoning"},item]}});
        format!("event: response.completed\r\ndata: {event}\r\n\r\n")
    }
    #[tokio::test]
    async fn account_reuses_one_connection() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let server = async {
            let (socket, _) = listener.accept().await?;
            let mut conn = BufReader::new(socket);
            for _ in 0..2 {
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    ensure!(conn.read_line(&mut headers).await? > 0, "connection closed");
                }
                conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let client = async {
            let mut account = Account {
                http: Some(Client::builder().no_proxy().build()?),
                ..Default::default()
            };
            for _ in 0..2 {
                bytes(account.client()?.get(&url)).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(server, client)
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn chosen_model_survives_a_reload_and_ignores_case() {
        let models = [("gpt-a", "GPT-A"), ("gpt-b-mini", "GPT-B Mini")];
        let active = |account: &Account| account.models[0].slug.clone();
        let mut account = Account::with_models(&models, None);
        assert_eq!(active(&account), "gpt-a");
        for name in ["gpt-b-mini", "GPT-B-Mini", "gpt-b mini"] {
            account.select(Some("gpt-a".into())).await.unwrap();
            let listing = account.select(Some(name.into())).await.unwrap();
            assert!(listing.starts_with("* GPT-B Mini (gpt-b-mini)"), "{name}");
        }
        let error = account.select(Some("gpt-c".into())).await.unwrap_err();
        assert!(error.to_string().contains("in brackets"));
        assert_eq!(account.preferred.as_deref(), Some("gpt-b-mini"));

        let saved = account.preferred.as_deref();
        assert_eq!(active(&Account::with_models(&models, saved)), "gpt-b-mini");
        // A model the account no longer has falls back without failing.
        assert_eq!(active(&Account::with_models(&models[..1], saved)), "gpt-a");
    }

    #[test]
    fn malformed_completion_and_dropped_stream_are_distinct() {
        for data in [event("private invalid text"), "data: {".into()] {
            let error = completed(data.as_bytes()).err().unwrap();
            assert!(matches!(
                error.downcast_ref(),
                Some(InferenceError::InvalidReply(_))
            ));
            assert!(!error.to_string().contains("private"));
        }
        let error = completed(b"").err().unwrap();
        assert!(matches!(
            error.downcast_ref(),
            Some(InferenceError::Transient(_))
        ));
    }

    #[test]
    fn incremental_deltas_precede_validated_completion() -> Result<()> {
        let mut stream = ResponseStream::default();
        let mut preview = String::new();
        for byte in
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"café\"}\r\n\r\n".as_bytes()
        {
            stream.push(&[*byte], &mut |s| preview.push_str(s))?;
        }
        assert_eq!(preview, "café");
        assert!(stream.output.is_none());
        let end = event(r#"{"kind":"answer","text":"café"}"#);
        for chunk in end.trim_end().as_bytes().chunks(3) {
            stream.push(chunk, &mut |_| panic!())?;
        }
        let (proposal, id) = stream.finish(&mut |_| panic!())?;
        assert_eq!(proposal.text, "café");
        assert_eq!(id.as_deref(), Some("resp_1"));
        assert!(
            completed(format!("{end}data: {{\"type\":\"response.failed\"}}\n").as_bytes()).is_err()
        );
        assert!(completed(&vec![b'x'; 2_097_153]).is_err());
        Ok(())
    }

    #[test]
    fn chaining_is_opt_in_and_resettable() -> Result<()> {
        let mut account = Account::default();
        let payload = |a: &Account| {
            a.request(
                "model",
                Input::DriveFrame {
                    goal: "go",
                    image: None,
                },
                None,
            )
        };
        account.set_chaining(true);
        assert_eq!(payload(&account)?["store"], true);
        assert!(payload(&account)?.get("previous_response_id").is_none());
        account.last_response_id = Some("resp_1".into());
        assert_eq!(payload(&account)?["previous_response_id"], "resp_1");
        account.reset_chain();
        assert!(payload(&account)?.get("previous_response_id").is_none());
        account.set_chaining(false);
        assert_eq!(payload(&account)?["store"], false);
        Ok(())
    }

    #[test]
    fn only_complete_structured_responses() {
        let delta =
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"open calculator\"}\n\n";
        assert!(completed(delta.as_bytes()).is_err());
        let ok = event(r#"{"kind":"answer","text":"a\nb"}"#);
        assert_eq!(
            completed(format!("{delta}{ok}").as_bytes()).unwrap().text,
            "a b"
        );
        assert!(completed(format!("{ok}{ok}").as_bytes()).is_err());
        for raw in [
            r#"{"kind":"shell","text":"x"}"#,
            r#"{"kind":"answer","text":"x","extra":1}"#,
            r#"{"kind":"answer","text":"a\u0000b"}"#,
        ] {
            assert!(completed(event(raw).as_bytes()).is_err());
        }
    }
    #[test]
    fn a_remark_before_the_reply_is_skipped() {
        let reply = |messages: &[(&str, &str)]| {
            let output: Vec<_> = messages
                .iter()
                .map(|(phase, text)| {
                    json!({"type":"message","role":"assistant","phase":phase,
                        "content":[{"type":"output_text","text":text}]})
                })
                .collect();
            let event = json!({"type":"response.completed",
                "response":{"status":"completed","output":output}});
            completed(format!("data: {event}\n\n").as_bytes())
        };
        let action = r#"{"kind":"action","text":"","actions":["click 1 2"]}"#;
        let answer = r#"{"kind":"answer","text":"408","actions":[]}"#;
        let (remark, last) = ("commentary", "final_answer");
        for messages in [
            &[(remark, "It shows 408."), (last, action)][..],
            // The action must run before any answer is believed.
            &[(remark, action), (last, answer)],
            &[(last, action), (last, answer)],
        ] {
            assert_eq!(reply(messages).unwrap().steps(), ["click 1 2"]);
        }
        let done = reply(&[(remark, "Closing."), (last, answer)]).unwrap();
        assert_eq!(done.text, "408");
        for messages in [
            &[(remark, "It shows 408.")][..],
            &[(last, "It shows 408."), (last, action)],
            &[(remark, "{private"), (last, action)],
            &[(last, answer), (last, action)],
        ] {
            let error = reply(messages).err().unwrap();
            assert!(matches!(
                error.downcast_ref(),
                Some(InferenceError::InvalidReply(_))
            ));
        }
        let call = r#"data: {"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call"}]}}"#;
        assert!(completed(call.as_bytes()).is_err());
    }

    #[test]
    fn stateless_desktop_payload() {
        let body = Account::default()
            .request(
                "selected",
                Input::Drive {
                    goal: "What is 2 + 2?",
                    png: b"abc",
                },
                None,
            )
            .unwrap();
        assert!(body.get("reasoning").is_none());
        assert_eq!(
            Account::default()
                .request(
                    "selected",
                    Input::Drive {
                        goal: "test",
                        png: b""
                    },
                    Some("high")
                )
                .unwrap()["reasoning"],
            json!({"effort":"high"})
        );
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["input"],
            json!([{"role":"user","content":[{"type":"input_text","text":"What is 2 + 2?"},{"type":"input_image","image_url":"data:image/png;base64,YWJj"}]}])
        );
        assert!(body.get("tools").is_none());
        assert!(body.get("previous_response_id").is_none());
    }
}
