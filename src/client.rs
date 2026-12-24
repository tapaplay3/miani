use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio_stream::StreamExt;
use crate::config::Provider;
use crate::interrupt::Interrupt;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Message {
    pub role: String,
    pub content: String,
}

// Borrows the model name and the conversation so a request never has to clone
// the whole history (which grows with every turn).
#[derive(Debug, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [Message],
    stream: bool,
    temperature: f32,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    delta: Option<Delta>,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Delta {
    content: Option<String>,
}

pub struct LLMClient {
    client: reqwest::Client,
    provider: Provider,
    endpoint: String,
    model: String,
}

impl LLMClient {
    pub fn new(provider: Provider, endpoint: String, model: String) -> Self {
        // The endpoint is local, so skipping proxy detection avoids a needless
        // lookup, and TCP_NODELAY makes streamed tokens arrive without delay.
        let client = reqwest::Client::builder()
            .no_proxy()
            .tcp_nodelay(true)
            .build()
            .unwrap_or_default();

        Self {
            client,
            provider,
            endpoint,
            model,
        }
    }

    pub async fn get_loaded_model(&self) -> Result<String> {
        let url = format!("{}/models", self.endpoint);
        let response = self.client.get(&url).send().await?;

        #[derive(Deserialize)]
        struct ModelsResponse {
            data: Vec<ModelInfo>,
        }

        #[derive(Deserialize)]
        struct ModelInfo {
            id: String,
        }

        let models: ModelsResponse = response.json().await?;

        if let Some(model) = models.data.first() {
            Ok(model.id.clone())
        } else {
            Ok("No model loaded".to_string())
        }
    }

    pub fn get_provider_name(&self) -> &str {
        self.provider.name()
    }

    pub fn get_setup_hint(&self) -> &str {
        self.provider.setup_hint()
    }

    /// Streams the assistant reply. Returns as soon as `interrupt` fires (even
    /// while waiting for the first byte from the server), which closes the
    /// connection and stops the server from generating further tokens.
    pub async fn chat_stream<F>(
        &self,
        messages: &[Message],
        interrupt: &Interrupt,
        mut on_chunk: F,
    ) -> Result<String>
    where
        F: FnMut(&str),
    {
        let url = format!("{}/chat/completions", self.endpoint);
        let request = ChatRequest {
            model: &self.model,
            messages,
            stream: true,
            temperature: 0.7,
        };

        // Do not wait for the server to start answering if the user interrupts.
        let send = self.client.post(&url).json(&request).send();
        tokio::pin!(send);

        let response = tokio::select! {
            biased;
            _ = interrupt.wait() => return Ok(String::new()),
            result = &mut send => result
                .context(format!("Failed to send request to {}", self.provider.name()))?,
        };

        if !response.status().is_success() {
            anyhow::bail!("{} returned error: {}", self.provider.name(), response.status());
        }

        let mut stream = response.bytes_stream();
        let mut full_response = String::new();

        // Keep the not-yet-processed tail as raw bytes: a multi-byte UTF-8
        // character split across two network chunks is then never corrupted.
        let mut buffer: Vec<u8> = Vec::with_capacity(8 * 1024);
        let mut data = String::new();
        let mut has_data = false;

        // Pinned once so Ctrl+C wakes us up immediately instead of waiting for
        // the next token to arrive.
        let stopped = interrupt.wait();
        tokio::pin!(stopped);

        loop {
            let chunk = tokio::select! {
                biased;
                _ = &mut stopped => break,
                chunk = stream.next() => chunk,
            };

            let Some(chunk) = chunk else { break };
            let chunk = chunk.context("Error reading stream")?;
            buffer.extend_from_slice(&chunk);

            let mut consumed = 0usize;
            while let Some(offset) = buffer[consumed..].iter().position(|&b| b == b'\n') {
                let line_start = consumed;
                let line_end = consumed + offset;
                consumed = line_end + 1;

                let mut line = &buffer[line_start..line_end];
                if line.last() == Some(&b'\r') {
                    line = &line[..line.len() - 1];
                }

                // A blank line terminates one SSE event.
                if line.is_empty() {
                    if has_data {
                        let finished = handle_event(&data, &mut on_chunk, &mut full_response);
                        data.clear();
                        has_data = false;
                        if finished {
                            return Ok(full_response);
                        }
                    }
                    continue;
                }

                if let Some(payload) = line.strip_prefix(&b"data:"[..]) {
                    let payload = payload.strip_prefix(&b" "[..]).unwrap_or(payload);
                    if has_data {
                        data.push('\n');
                    }
                    data.push_str(&String::from_utf8_lossy(payload));
                    has_data = true;
                }
            }

            // Drop all handled lines in one move instead of re-allocating the
            // buffer for every single event (that was quadratic on long replies).
            if consumed > 0 {
                buffer.drain(..consumed);
            }
        }

        // Some servers close the stream without a trailing blank line.
        if has_data && !interrupt.is_set() {
            handle_event(&data, &mut on_chunk, &mut full_response);
        }

        Ok(full_response)
    }
}

/// Parses one SSE event and forwards the delta. Returns `true` when the reply
/// is finished.
fn handle_event<F>(data: &str, on_chunk: &mut F, full_response: &mut String) -> bool
where
    F: FnMut(&str),
{
    let json_str = data.trim();
    if json_str.is_empty() || json_str == "[DONE]" {
        return false;
    }

    let Ok(response) = serde_json::from_str::<ChatResponse>(json_str) else {
        return false;
    };

    let Some(choice) = response.choices.first() else {
        return false;
    };

    if let Some(content) = choice.delta.as_ref().and_then(|d| d.content.as_deref()) {
        if !content.is_empty() {
            on_chunk(content);
            full_response.push_str(content);
        }
    }

    choice.finish_reason.is_some()
}
