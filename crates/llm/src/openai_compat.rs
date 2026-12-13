//! OpenAI-compatible chat provider — covers OpenAI, DeepSeek, OpenRouter and the
//! other backends that share the `POST {base}/chat/completions` wire format
//! (`Authorization: Bearer <key>`).
//!
//! A thin reqwest client (no SDK). The API key lives only here, injected from
//! backend config/env — never logged. One type, many instances: they differ
//! only in base URL, key, models, and the `backend`/label tag, plus
//! OpenRouter's privacy routing preferences.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::types::{truncate, ChatReply, ChatRequest, LlmError, Role, Tier, Usage};
use crate::LlmProvider;

pub struct OpenAiCompatProvider {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    /// Backend id for cost attribution / routing (`openai-api`, `deepseek-api`).
    backend: String,
    model_default: String,
    model_hard: String,
    model_cheap: String,
    label: String,
    /// OpenRouter `provider` preferences, sent with every request.
    provider_routing: Option<Value>,
}

/// OpenRouter routes to many upstream providers. Ask for providers that do not
/// collect user data and for zero-data-retention endpoints; a model without
/// such an endpoint fails. These fields cannot exclude Safety Retention
/// endpoints (abuse checks) if the account allows them: the owner must set the
/// account or key to ZDR-only.
/// <https://openrouter.ai/docs/features/provider-routing>,
/// <https://openrouter.ai/docs/features/zdr>
fn openrouter_privacy() -> Value {
    json!({ "data_collection": "deny", "zdr": true })
}

impl OpenAiCompatProvider {
    /// Build a provider. Fails if the API key is empty. `backend` is the short id
    /// (e.g. `openai-api`); `provider` names it in the label (e.g. `openai`).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: &str,
        backend: impl Into<String>,
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model_default: impl Into<String>,
        model_hard: impl Into<String>,
        model_cheap: impl Into<String>,
    ) -> Result<Self, LlmError> {
        let api_key = api_key.into();
        if api_key.trim().is_empty() {
            return Err(LlmError::NotConfigured(format!(
                "{provider} API key is empty"
            )));
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()?;
        let model_default = model_default.into();
        let backend: String = backend.into();
        Ok(Self {
            provider_routing: (backend == "openrouter-api").then(openrouter_privacy),
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            backend,
            label: format!("{provider}:{model_default}"),
            model_default,
            model_hard: model_hard.into(),
            model_cheap: model_cheap.into(),
        })
    }

    /// Add the backend's fixed request fields to a request body.
    fn with_routing(&self, mut body: Value) -> Value {
        if let Some(routing) = &self.provider_routing {
            body["provider"] = routing.clone();
        }
        body
    }

    fn model_for(&self, tier: Tier) -> &str {
        match tier {
            Tier::Default => &self.model_default,
            Tier::Hard => &self.model_hard,
            Tier::Cheap => &self.model_cheap,
        }
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatProvider {
    fn label(&self) -> &str {
        &self.label
    }

    async fn chat_stream(
        &self,
        req: &ChatRequest,
        sink: crate::TextDeltaSink,
    ) -> Result<ChatReply, LlmError> {
        let model = req
            .model
            .clone()
            .unwrap_or_else(|| self.model_for(req.tier).to_string());
        let mut messages = Vec::new();
        if let Some(system) = &req.system {
            messages.push(json!({"role":"system","content":system}));
        }
        messages.extend(req.messages.iter().map(|m|json!({"role":match m.role { Role::User=>"user",Role::Assistant=>"assistant" },"content":m.content})));
        let mut response = self.http.post(format!("{}/chat/completions",self.base_url))
            .bearer_auth(&self.api_key).json(&self.with_routing(json!({"model":model,"messages":messages,"max_tokens":req.max_tokens,"stream":true,"stream_options":{"include_usage":true}})))
            .send().await?;
        if !response.status().is_success() {
            return Err(LlmError::Api {
                status: response.status().as_u16(),
                body: "stream request failed".into(),
            });
        }
        let mut parser = crate::stream::OpenAiStream::default();
        while let Some(chunk) = response.chunk().await? {
            parser.push(&chunk, &sink)?;
            if parser.done {
                break;
            }
        }
        if !parser.done || parser.finish.is_none() || parser.text.is_empty() {
            return Err(LlmError::Empty);
        }
        Ok(ChatReply {
            text: parser.text,
            model,
            backend: Some(self.backend.clone()),
            requested_route: None,
            actual_provider: None,
            fallback_count: 0,
            stop_reason: parser.finish,
            usage: parser.usage,
        })
    }

    async fn chat(&self, req: &ChatRequest) -> Result<ChatReply, LlmError> {
        let model = req
            .model
            .clone()
            .unwrap_or_else(|| self.model_for(req.tier).to_string());

        // OpenAI-style messages: the system prompt is the first `system` turn.
        let mut messages: Vec<Value> = Vec::with_capacity(req.messages.len() + 1);
        if let Some(system) = &req.system {
            messages.push(json!({ "role": "system", "content": system }));
        }
        messages.extend(req.messages.iter().map(|m| {
            json!({
                "role": match m.role { Role::User => "user", Role::Assistant => "assistant" },
                "content": m.content,
            })
        }));

        let body = self.with_routing(json!({
            "model": model,
            "max_tokens": req.max_tokens,
            "messages": messages,
        }));

        let resp = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .header("authorization", format!("Bearer {}", self.api_key))
            .header("content-type", "application/json")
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
        let (text, finish) = extract_choice(&v);
        // Content filters decline with an empty message + `content_filter`.
        if finish.as_deref() == Some("content_filter") && text.is_empty() {
            return Err(LlmError::Refused);
        }
        if text.is_empty() {
            return Err(LlmError::Empty);
        }
        let usage = v.get("usage").map(|u| {
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0) as u32;
            // `prompt_tokens` includes cached ones; split them out so cost can
            // bill cache reads at the cheaper rate.
            let cached = u
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let prompt = n("prompt_tokens");
            Usage {
                input_tokens: prompt.saturating_sub(cached),
                output_tokens: n("completion_tokens"),
                cache_read_tokens: cached,
                cache_write_tokens: 0,
            }
        });
        Ok(ChatReply {
            text,
            model,
            backend: Some(self.backend.clone()),
            requested_route: None,
            actual_provider: None,
            fallback_count: 0,
            stop_reason: finish,
            usage,
        })
    }
}

/// Pull the first choice's message text and finish reason from a completion.
pub(crate) fn extract_choice(v: &Value) -> (String, Option<String>) {
    let choice = v
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first());
    let text = choice
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let finish = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .map(String::from);
    (text, finish)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn real_http_stream_delivers_delta_before_final_response() {
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (observed, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (release, finish) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut byte = [0];
                socket.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
                assert!(request.len() < 16_384);
                if request.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let header = String::from_utf8(request).unwrap();
            assert!(header.starts_with("POST /v1/chat/completions "));
            let size: usize = header
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            assert!(size < 16_384);
            let mut body = vec![0; size];
            socket.read_exact(&mut body).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["stream"], true);
            assert_eq!(body["model"], "fixture-model");
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"Live.\",\"reasoning_content\":\"not public\"}}]}\n\n").await.unwrap();
            // The response cannot complete until the caller has received its
            // first delta: this distinguishes real streaming from splitting a
            // completed reply for presentation.
            finish.await.unwrap();
            socket.write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\" Done.\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n").await.unwrap();
        });
        let provider = OpenAiCompatProvider::new(
            "fixture",
            "openai-api",
            "fixture-only",
            format!("http://{address}/v1"),
            "fixture-model",
            "fixture-model",
            "fixture-model",
        )
        .unwrap();
        let generation = tokio::spawn(async move {
            provider
                .chat_stream(
                    &ChatRequest {
                        system: None,
                        messages: vec![crate::ChatMessage::user("question")],
                        tier: Tier::Default,
                        mode: crate::RoutingMode::Auto,
                        max_tokens: 64,
                        model: None,
                        provider: None,
                    },
                    Arc::new(move |text| {
                        observed.send(text.to_owned()).unwrap();
                    }),
                )
                .await
                .unwrap()
        });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await
                .unwrap()
                .unwrap(),
            "Live."
        );
        assert!(!generation.is_finished());
        release.send(()).unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), generation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.text, "Live. Done.");
        assert_eq!(reply.usage.unwrap().output_tokens, 2);
        server.await.unwrap();
    }

    /// Answer one request with `response` and hand back its JSON body.
    async fn capture_one(response: &'static [u8]) -> (String, tokio::task::JoinHandle<Value>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
                assert!(request.len() < 16_384);
            }
            let size: usize = String::from_utf8(request)
                .unwrap()
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            let mut body = vec![0; size];
            socket.read_exact(&mut body).await.unwrap();
            socket.write_all(response).await.unwrap();
            serde_json::from_slice(&body).unwrap()
        });
        (base, server)
    }

    fn request() -> ChatRequest {
        ChatRequest {
            system: None,
            messages: vec![crate::ChatMessage::user("question")],
            tier: Tier::Default,
            mode: crate::RoutingMode::Auto,
            max_tokens: 64,
            model: None,
            provider: None,
        }
    }

    fn fixture_provider(backend: &str, base: String) -> OpenAiCompatProvider {
        OpenAiCompatProvider::new("fixture", backend, "fixture-only", base, "m", "m", "m").unwrap()
    }

    #[tokio::test]
    async fn only_openrouter_requests_carry_the_privacy_routing() {
        const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}";
        const STREAM: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let private = json!({"data_collection": "deny", "zdr": true});
        for (backend, expected) in [("openrouter-api", &private), ("openai-api", &Value::Null)] {
            let (base, server) = capture_one(REPLY).await;
            fixture_provider(backend, base)
                .chat(&request())
                .await
                .unwrap();
            assert_eq!(&server.await.unwrap()["provider"], expected, "{backend}");

            let (base, server) = capture_one(STREAM).await;
            fixture_provider(backend, base)
                .chat_stream(&request(), std::sync::Arc::new(|_: &str| {}))
                .await
                .unwrap();
            let body = server.await.unwrap();
            assert_eq!(body["stream"], true);
            assert_eq!(&body["provider"], expected, "{backend} stream");
        }
    }

    #[test]
    fn extracts_message_and_finish_reason() {
        let v: Value = serde_json::from_str(
            r#"{"choices":[{"message":{"role":"assistant","content":" Hallo Gus. "},
                "finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":3}}"#,
        )
        .unwrap();
        let (text, finish) = extract_choice(&v);
        assert_eq!(text, "Hallo Gus.");
        assert_eq!(finish.as_deref(), Some("stop"));
    }

    #[test]
    fn empty_when_no_choices() {
        let v: Value = serde_json::from_str(r#"{"choices":[]}"#).unwrap();
        assert_eq!(extract_choice(&v).0, "");
    }

    #[test]
    fn rejects_empty_api_key() {
        let err = OpenAiCompatProvider::new(
            "openai",
            "openai-api",
            "",
            "https://api.openai.com/v1",
            "a",
            "b",
            "c",
        );
        assert!(matches!(err, Err(LlmError::NotConfigured(_))));
    }
}
