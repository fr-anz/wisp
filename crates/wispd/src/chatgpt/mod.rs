use crate::provider::{Input, Proposal, safe};
mod auth;
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder, redirect::Policy};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

fn client() -> Result<Client> {
    Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(55))
        .build()
        .context("Cannot initialize HTTPS")
}

async fn bytes(req: RequestBuilder) -> Result<Vec<u8>> {
    let mut res = req
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Cannot reach OpenAI. Check your connection."))?;
    match res.status().as_u16() {
        200 => (),
        401 => bail!("ChatGPT session expired or rejected. Run wisp login"),
        403 => bail!("ChatGPT plan or workspace does not permit this request"),
        429 => bail!("ChatGPT usage limit reached. Try again later."),
        code => bail!("OpenAI rejected the request (HTTP {code})"),
    }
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
    session: Option<auth::Session>,
    models: Vec<Model>,
}

impl Account {
    pub fn status(&self) -> String {
        match &self.session {
            None => "ChatGPT signed out · wisp login".into(),
            Some(s) if !s.direct => {
                "ChatGPT signed in · plan use disabled · wisp login --consent".into()
            }
            Some(_) => format!(
                "ChatGPT signed in · session only · {}",
                self.models
                    .first()
                    .map_or("model not loaded", |m| m.display_name.as_str())
            ),
        }
    }
    pub async fn login(&mut self, consent: bool) -> Result<String> {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .context("Missing state directory")?;
        ensure!(base.is_absolute(), "Expected absolute state directory");
        let path = base.join("wisp/chatgpt.json");
        let session = auth::Session::login(&path, consent).await?;
        self.session = Some(session);
        self.models.clear();
        Ok(self.status())
    }
    pub async fn logout(&mut self) -> Result<String> {
        self.models.clear();
        if let Some(s) = self.session.take() {
            s.revoke().await?;
        }
        Ok("Signed out of ChatGPT. Local commands remain available.".into())
    }
    async fn access(&mut self) -> Result<&str> {
        self.session
            .as_mut()
            .context("ChatGPT signed out. Run wisp login.")?
            .access()
            .await
    }
    pub async fn model(&mut self) -> Result<&str> {
        if self.models.is_empty() {
            let request = client()?
                .get("https://api.openai.com/v1/models")
                .bearer_auth(self.access().await?);
            let catalog: Catalog = read_json(request).await?;
            self.models = catalog
                .models
                .into_iter()
                .filter(|m| {
                    m.visibility == "list" && safe(&m.slug, 100) && safe(&m.display_name, 128)
                })
                .collect();
        }
        Ok(&self
            .models
            .first()
            .context("No available ChatGPT plan models")?
            .display_name)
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
                .position(|m| m.slug == slug)
                .context("Unknown model. Run wisp model")?;
            self.models.swap(0, index);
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
    pub async fn infer(
        &mut self,
        input: Input<'_>,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<Proposal> {
        let model = &self.models.first().context("Model selection expired")?.slug;
        let req = client()?
            .post("https://api.openai.com/v1/responses")
            .json(&request(model, input, self.effort.as_deref()))
            .bearer_auth(self.access().await?);
        check()?;
        completed(&bytes(req).await?)
    }
}
fn request(model: &str, input: Input<'_>, effort: Option<&str>) -> Value {
    let mut format = input.schema();
    format["type"] = json!("json_schema");
    let mut body = json!({"model":model,"store":false,"stream":true,"instructions":input.instructions(),
        "input":[{"role":"user","content":input.content(true)}],"text":{"format":format}});
    if let Some(value) = effort {
        body["reasoning"] = json!({"effort":value});
    }
    body
}

fn completed(body: &[u8]) -> Result<Proposal> {
    let mut output = None;
    for line in std::str::from_utf8(body)?.lines() {
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data == "[DONE]" {
            break;
        }
        let event: Value = serde_json::from_str(data).context("Invalid ChatGPT stream")?;
        match event["type"].as_str() {
            Some("error" | "response.failed" | "response.incomplete") => {
                bail!("ChatGPT did not complete the response")
            }
            Some("response.completed") => {
                let response = &event["response"];
                ensure!(
                    output.is_none() && response["status"] == "completed",
                    "Unexpected completion"
                );
                let items = response["output"]
                    .as_array()
                    .context("Missing response output")?;
                let mut messages = items.iter().filter(|i| i["type"] != "reasoning");
                let msg = messages.next().context("Missing assistant message")?;
                ensure!(
                    messages.next().is_none()
                        && msg["type"] == "message"
                        && msg["role"] == "assistant",
                    "Unexpected tool or multiple messages"
                );
                let content = msg["content"].as_array().context("Missing response text")?;
                ensure!(
                    content.len() == 1 && content[0]["type"] == "output_text",
                    "ChatGPT declined or returned multiple outputs"
                );
                let raw = content[0]["text"].as_str().context("Missing text")?;
                output = Some(Proposal::parse(raw)?);
            }
            _ => (),
        }
    }
    output.context("ChatGPT stream ended before completion")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(text: &str) -> String {
        let item = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]});
        let event = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning"},item]}});
        format!("event: response.completed\r\ndata: {event}\r\n\r\n")
    }
    #[test]
    fn only_complete_structured_responses() {
        let delta =
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"open calculator\"}\n\n";
        assert!(completed(delta.as_bytes()).is_err());
        let ok = event(r#"{"kind":"answer","text":"4"}"#);
        assert_eq!(
            completed(format!("{delta}{ok}").as_bytes()).unwrap().text,
            "4"
        );
        assert!(completed(format!("{ok}{ok}").as_bytes()).is_err());
        for raw in [
            r#"{"kind":"shell","text":"x"}"#,
            r#"{"kind":"answer","text":"x","extra":1}"#,
            r#"{"kind":"answer","text":"a\nb"}"#,
        ] {
            assert!(completed(event(raw).as_bytes()).is_err());
        }
    }
    #[test]
    fn stateless_desktop_payload() {
        let body = request(
            "selected",
            Input::Drive {
                goal: "What is 2 + 2?",
                png: b"abc",
            },
            None,
        );
        assert!(body.get("reasoning").is_none());
        assert_eq!(
            request(
                "selected",
                Input::Drive {
                    goal: "test",
                    png: b""
                },
                Some("high")
            )["reasoning"],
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
