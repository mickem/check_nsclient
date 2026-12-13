//! A local Ollama daemon, over `POST /api/chat`.
//!
//! This is the provider for the deployment that cannot call anything: an on-prem install on
//! a network with no egress, where the monitoring data is precisely the data that is not
//! allowed to leave. Ollama runs the model on the same machine or the next one over, takes
//! no credential, and supports schema-constrained output through its `format` field — so
//! the air-gapped case gets the same structured description as the hosted one rather than a
//! degraded version of it.
//!
//! Ollama's own API is used rather than its OpenAI-compatible endpoint because `format`
//! takes the JSON schema directly and is honoured by the runner, which is more reliable
//! than the compatibility layer's `response_format` on small local models.

use async_trait::async_trait;

use super::{LlmConfig, LlmError, LlmProvider, LlmRequest, LlmResponse, classify_status};

pub struct OllamaProvider;

/// Context windows asked for, smallest first.
///
/// A few fixed sizes rather than the exact need: the daemon reloads a model whenever the
/// window it is asked for changes, so a size per request would reload on nearly every call.
/// The largest holds the biggest prompt `prompt.rs` will build, at its character budgets,
/// with the full output allowance beside it.
const CONTEXT_WINDOWS: [u32; 3] = [8_192, 16_384, 32_768];

/// Bytes of prompt per token, rounded down so the estimate runs high. Prose is nearer four,
/// but the evidence is dotted metric keys, paths and long numbers, which tokenise worse.
const BYTES_PER_TOKEN: usize = 3;

/// The context window (`num_ctx`) to ask for: the prompt, the schema and the answer.
///
/// This has to be said on every request. The daemon's default window is a few thousand
/// tokens whatever the model was trained with, and a prompt over it is not refused: it is
/// cut, silently, from the front. The front of this prompt is the error and the check's own
/// output, so the model is left with the tail — the inventory facts — and explains those,
/// confidently and about something else entirely.
fn context_window(req: &LlmRequest) -> u32 {
    let prompt_bytes = req.system.len() + req.user.len() + req.schema.to_string().len();
    let needed = (prompt_bytes / BYTES_PER_TOKEN) as u64 + u64::from(req.max_output_tokens);
    CONTEXT_WINDOWS
        .into_iter()
        .find(|w| u64::from(*w) >= needed)
        .unwrap_or(CONTEXT_WINDOWS[CONTEXT_WINDOWS.len() - 1])
}

#[async_trait]
impl LlmProvider for OllamaProvider {
    async fn complete(
        &self,
        http: &reqwest::Client,
        cfg: &LlmConfig,
        req: &LlmRequest,
    ) -> Result<LlmResponse, LlmError> {
        let url = format!("{}/api/chat", cfg.base());

        let body = serde_json::json!({
            "model": cfg.model,
            // Without this the daemon streams NDJSON, and the answer is only usable once
            // it parses as a whole.
            "stream": false,
            "messages": [
                { "role": "system", "content": req.system },
                { "role": "user", "content": req.user },
            ],
            "format": req.schema,
            "options": {
                "num_ctx": context_window(req),
                "num_predict": req.max_output_tokens,
                // Local models drift more than hosted ones on a structured task; a low
                // temperature is what keeps a 7B model emitting the schema rather than an
                // essay about it.
                "temperature": 0.2
            }
        });

        // Ollama is usually unauthenticated on a private network, but a reverse proxy in
        // front of it may not be — so a key is sent when one is configured and omitted
        // otherwise, rather than being refused outright.
        let mut r = http
            .post(&url)
            .header("content-type", "application/json")
            .json(&body);
        if let Some(key) = cfg.api_key.as_deref().filter(|k| !k.is_empty()) {
            r = r.bearer_auth(key);
        }

        let resp = r
            .send()
            .await
            .map_err(|e| LlmError::Transport(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .map_err(|e| LlmError::Transport(e.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(classify_status(status, &text));
        }

        let v: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| LlmError::Malformed(e.to_string()))?;

        let answer = v
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .unwrap_or_default();
        if answer.trim().is_empty() {
            return Err(LlmError::Malformed("the reply carried no content".into()));
        }

        Ok(LlmResponse {
            text: answer.to_string(),
            // Ollama reports token counts under its own names. Both are optional here, so
            // a runner that omits them costs us accounting detail and nothing else.
            input_tokens: v.get("prompt_eval_count").and_then(|t| t.as_i64()),
            output_tokens: v.get("eval_count").and_then(|t| t.as_i64()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(user_bytes: usize) -> LlmRequest {
        LlmRequest {
            system: super::super::prompt::SYSTEM_PROMPT.to_string(),
            user: "x".repeat(user_bytes),
            schema: super::super::prompt::answer_schema(),
            max_output_tokens: super::super::prompt::MAX_OUTPUT_TOKENS,
        }
    }

    #[test]
    fn the_window_asked_for_holds_the_prompt_and_the_answer() {
        // The daemon's default cut a real prompt of this size down to its last 2,000 tokens,
        // which were the inventory facts and not the error.
        for user_bytes in [200, 5_000, 20_000, 34_000] {
            let req = request(user_bytes);
            let prompt_tokens = (req.system.len() + req.user.len()) / BYTES_PER_TOKEN;
            let window = context_window(&req) as usize;
            assert!(
                window >= prompt_tokens + req.max_output_tokens as usize,
                "{user_bytes} bytes of evidence need more than {window} tokens"
            );
        }
    }

    #[test]
    fn the_window_is_one_of_a_few_sizes_so_the_model_is_not_reloaded_per_call() {
        assert_eq!(context_window(&request(200)), 8_192);
        assert_eq!(context_window(&request(300)), 8_192);
        assert_eq!(context_window(&request(20_000)), 16_384);
        assert_eq!(context_window(&request(21_000)), 16_384);
        assert_eq!(
            context_window(&request(10_000_000)),
            32_768,
            "bounded: the prompt is bounded upstream, and a window is memory"
        );
    }
}
