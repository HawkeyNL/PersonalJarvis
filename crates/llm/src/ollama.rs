//! Local Ollama provider (`POST /api/chat`) — the offline fallback brain.
//!
//! No API key, no cloud: runs against a local `ollama serve`. Used on its own
//! (`JARVIS_LLM_PROVIDER=ollama`) or as the fallback when the cloud brain fails.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::types::{truncate, ChatReply, ChatRequest, LlmError, Role, Usage};
use crate::LlmProvider;

pub struct OllamaProvider {
    http: reqwest::Client,
    base_url: String,
    model: String,
    label: String,
}

impl OllamaProvider {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Result<Self, LlmError> {
        // Local models can be slow on first token; allow a generous timeout.
        // Never follow a redirect: a loopback URL must not lead off the host.
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let model = model.into();
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            label: format!("ollama:{model}"),
            model,
        })
    }
}

/// How long Ollama may take to say where a model runs.
const SHOW_TIMEOUT: Duration = Duration::from_secs(1);

/// Whether an `/api/show` answer names a model on this host: an object with
/// the `details` and `model_info` every answer has (Ollama v0.40
/// `ShowResponse`) and no `remote_host` or `remote_model`, which a cloud
/// model the daemon forwards to ollama.com carries. Any other shape is no.
fn shown_on_host(show: &Value) -> bool {
    show.as_object().is_some_and(|show| {
        show.get("details").is_some_and(Value::is_object)
            && show.contains_key("model_info")
            && !show.contains_key("remote_host")
            && !show.contains_key("remote_model")
    })
}

#[async_trait]
impl LlmProvider for OllamaProvider {
    fn label(&self) -> &str {
        &self.label
    }

    async fn runs_on_host(&self, model: &str) -> bool {
        let shown = async {
            let response = self
                .http
                .post(format!("{}/api/show", self.base_url))
                .timeout(SHOW_TIMEOUT)
                .json(&json!({ "model": model }))
                .send()
                .await
                .ok()?;
            if !response.status().is_success() {
                return None;
            }
            response.json::<Value>().await.ok()
        };
        match tokio::time::timeout(2 * SHOW_TIMEOUT, shown).await {
            Ok(Some(show)) => shown_on_host(&show),
            _ => false,
        }
    }

    async fn chat(&self, req: &ChatRequest) -> Result<ChatReply, LlmError> {
        // The router may pick a specific local model; else use the configured one.
        let model = req.model.clone().unwrap_or_else(|| self.model.clone());
        // Ollama takes the system prompt inline as a leading message.
        let mut msgs: Vec<Value> = Vec::with_capacity(req.messages.len() + 1);
        if let Some(system) = &req.system {
            msgs.push(json!({ "role": "system", "content": system }));
        }
        for m in &req.messages {
            msgs.push(json!({
                "role": match m.role { Role::User => "user", Role::Assistant => "assistant" },
                "content": m.content,
            }));
        }

        let body = json!({
            "model": model,
            "messages": msgs,
            "stream": false,
            "options": { "num_predict": req.max_tokens },
        });

        let resp = self
            .http
            .post(format!("{}/api/chat", self.base_url))
            .json(&body)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(LlmError::Api {
                status: status.as_u16(),
                body: truncate(&text, 400),
            });
        }

        let v: Value = resp.json().await?;
        let text = v
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if text.is_empty() {
            return Err(LlmError::Empty);
        }
        let usage = Usage {
            input_tokens: v
                .get("prompt_eval_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            output_tokens: v.get("eval_count").and_then(Value::as_u64).unwrap_or(0) as u32,
            ..Default::default()
        };
        Ok(ChatReply {
            text,
            model,
            backend: Some("ollama".into()),
            requested_route: None,
            actual_provider: None,
            fallback_count: 0,
            stop_reason: v
                .get("done_reason")
                .and_then(Value::as_str)
                .map(String::from),
            usage: Some(usage),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn only_a_show_answer_without_a_remote_is_on_this_host() {
        let local = json!({"details": {"format": "gguf"}, "model_info": {"general.architecture": "llama"},
            "modelfile": "FROM x"});
        assert!(shown_on_host(&local));
        assert!(shown_on_host(&json!({"details": {}, "model_info": null})));
        for cloud in [
            json!({"details": {}, "model_info": {}, "remote_host": "https://ollama.com:443"}),
            json!({"details": {}, "model_info": {}, "remote_model": "gpt-oss:120b"}),
            json!({"details": {}, "model_info": {}, "remote_host": ""}),
            json!({"model_info": {}}),
            json!({"details": "x", "model_info": {}}),
            json!({"details": {}}),
            json!([]),
            json!("ok"),
            json!(null),
        ] {
            assert!(!shown_on_host(&cloud), "{cloud}");
        }
    }

    /// Answers one request with `response` and returns the base URL.
    async fn answer_once(response: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        url
    }

    #[tokio::test]
    async fn the_live_check_fails_closed() {
        let ok = |body: &str| {
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let local = ok(r#"{"details":{},"model_info":{}}"#).leak();
        let cloud =
            ok(r#"{"details":{},"model_info":{},"remote_host":"https://ollama.com"}"#).leak();
        let provider = |url: String| OllamaProvider::new(url, "m").unwrap();
        assert!(provider(answer_once(local).await).runs_on_host("m").await);
        assert!(!provider(answer_once(cloud).await).runs_on_host("m").await);
        // A redirect is never followed, an error status and a bad body are no.
        for response in [
            "HTTP/1.1 302 Found\r\nlocation: http://192.0.2.1/api/show\r\ncontent-length: 0\r\n\r\n",
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nnot",
        ] {
            assert!(!provider(answer_once(response).await).runs_on_host("m").await);
        }
        // Nothing listening is no.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        assert!(!provider(url).runs_on_host("m").await);
    }
}
