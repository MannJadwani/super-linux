use async_trait::async_trait;
use reqwest::{Client, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: Option<String>,
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LlmResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn complete(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<LlmResponse, String>;
}

#[derive(Clone, Deserialize)]
pub enum ProviderConfig {
    OpenAiCompat { base_url: String, api_key: String },
    Anthropic { base_url: String, api_key: String },
}

impl ProviderConfig {
    pub fn build(self) -> Arc<dyn LlmProvider> {
        match self {
            Self::OpenAiCompat { base_url, api_key } => {
                Arc::new(OpenAiCompatProvider::new(base_url, api_key))
            }
            Self::Anthropic { base_url, api_key } => {
                Arc::new(AnthropicProvider::new(base_url, api_key))
            }
        }
    }
}

struct Endpoint {
    client: Client,
    url: String,
    key: String,
}

impl Endpoint {
    fn new(base: &str, key: String, route: &str) -> Self {
        let base = base.trim_end_matches('/');
        let url = if base.ends_with(route) {
            base.into()
        } else if base.ends_with("/v1") {
            format!("{base}{route}")
        } else {
            format!("{base}/v1{route}")
        };
        let client = Client::builder()
            .timeout(Duration::from_secs(300))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("initialize HTTP client");
        Self { client, url, key }
    }
}

async fn send(request: RequestBuilder, body: Value) -> Result<Value, String> {
    let response = request
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status();
    if !status.is_success() {
        let message = response.json::<Value>().await.unwrap_or_default();
        return Err(format!(
            "HTTP {status}: {}",
            message["error"]["message"]
                .as_str()
                .unwrap_or("request failed")
        ));
    }
    response.json().await.map_err(|e| e.to_string())
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .ok_or_else(|| format!("missing or invalid {key}"))
}

pub struct OpenAiCompatProvider(Endpoint);
impl OpenAiCompatProvider {
    pub fn new(base_url: impl AsRef<str>, api_key: impl Into<String>) -> Self {
        Self(Endpoint::new(
            base_url.as_ref(),
            api_key.into(),
            "/chat/completions",
        ))
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatProvider {
    async fn complete(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<LlmResponse, String> {
        let history: Vec<_> = messages.iter().map(|m| {
            let mut msg = json!({"role":m.role,"content":m.content});
            if let Some(id) = &m.tool_call_id {msg["tool_call_id"]=json!(id);}
            if !m.tool_calls.is_empty(){
                msg["tool_calls"]=m.tool_calls.iter().map(|c|json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":c.arguments.to_string()}})).collect();
            }
            msg
        }).collect();
        let mut body = json!({"model":model,"messages":history});
        if !tools.is_empty() {
            body["tools"] = tools
                .iter()
                .map(|t| json!({"type":"function","function":t}))
                .collect();
        }
        let ep = &self.0;
        let mut request = ep.client.post(&ep.url);
        if !ep.key.is_empty() {
            request = request.bearer_auth(&ep.key);
        }
        let data = send(request, body).await?;
        let msg = &data["choices"][0]["message"];
        let mut out = LlmResponse {
            content: msg["content"].as_str().map(String::from),
            prompt_tokens: data["usage"]["prompt_tokens"].as_u64().unwrap_or_default(),
            completion_tokens: data["usage"]["completion_tokens"]
                .as_u64()
                .unwrap_or_default(),
            ..Default::default()
        };
        if !msg["tool_calls"].is_null() {
            for call in msg["tool_calls"].as_array().ok_or("invalid tool_calls")? {
                let f = &call["function"];
                out.tool_calls.push(ToolCall {
                    id: field(call, "id")?.into(),
                    name: field(f, "name")?.into(),
                    arguments: serde_json::from_str(field(f, "arguments")?)
                        .map_err(|e| format!("invalid tool arguments: {e}"))?,
                });
            }
        }
        if out.content.is_none() && out.tool_calls.is_empty() {
            return Err("missing assistant response".into());
        }
        Ok(out)
    }
}

pub struct AnthropicProvider(Endpoint);
impl AnthropicProvider {
    pub fn new(base_url: impl AsRef<str>, api_key: impl Into<String>) -> Self {
        Self(Endpoint::new(
            base_url.as_ref(),
            api_key.into(),
            "/messages",
        ))
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    async fn complete(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<LlmResponse, String> {
        let mut system = Vec::new();
        let mut history = Vec::new();
        let mut results = Vec::new();
        for m in messages {
            let text = m.content.as_deref().unwrap_or_default();
            if m.role == "system" {
                system.push(text);
                continue;
            }
            if m.role == "tool" {
                let id = m.tool_call_id.as_ref().ok_or("missing tool_call_id")?;
                results.push(json!({"type":"tool_result","tool_use_id":id,"content":text}));
                continue;
            }
            if !results.is_empty() {
                history.push(json!({"role":"user","content":results}));
                results.clear();
            }
            let mut blocks = Vec::new();
            if !text.is_empty() {
                blocks.push(json!({"type":"text","text":text}));
            }
            blocks.extend(
                m.tool_calls.iter().map(
                    |c| json!({"type":"tool_use","id":c.id,"name":c.name,"input":c.arguments}),
                ),
            );
            history.push(json!({"role":m.role,"content":blocks}));
        }
        if !results.is_empty() {
            history.push(json!({"role":"user","content":results}));
        }
        let mut body = json!({"model":model,"max_tokens":4096,"messages":history});
        if !system.is_empty() {
            body["system"] = json!(system.join("\n"));
        }
        if !tools.is_empty() {
            body["tools"]=tools.iter().map(|t|json!({"name":t.name,"description":t.description,"input_schema":t.parameters})).collect();
        }
        let ep = &self.0;
        let data = send(
            ep.client
                .post(&ep.url)
                .header("x-api-key", &ep.key)
                .header("anthropic-version", "2023-06-01"),
            body,
        )
        .await?;
        let mut out = LlmResponse {
            prompt_tokens: data["usage"]["input_tokens"].as_u64().unwrap_or_default(),
            completion_tokens: data["usage"]["output_tokens"].as_u64().unwrap_or_default(),
            ..Default::default()
        };
        for b in data["content"].as_array().ok_or("invalid content")? {
            match field(b, "type")? {
                "text" => out
                    .content
                    .get_or_insert_with(String::new)
                    .push_str(field(b, "text")?),
                "tool_use" => out.tool_calls.push(ToolCall {
                    id: field(b, "id")?.into(),
                    name: field(b, "name")?.into(),
                    arguments: b.get("input").ok_or("missing input")?.clone(),
                }),
                _ => {}
            }
        }
        if out.content.is_none() && out.tool_calls.is_empty() {
            return Err("missing assistant response".into());
        }
        Ok(out)
    }
}
