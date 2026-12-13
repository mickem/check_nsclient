//! Asking a language model to explain a failed check.
//!
//! This is the client side of what the fleet server does for `fleet explain`, for when there
//! is no fleet server: `checks execute-nagios --llm` hands the check's output and
//! the context the agent recorded with the failure to a model of your choosing and prints
//! its explanation. The providers, the prompt, the answer schema and the redaction are the
//! fleet server's (`crates/server/src/llm`), so an explanation reads the same either way.
//!
//! Three providers, chosen to cover the deployments rather than to enumerate vendors:
//!
//! | provider    | covers                                                                  |
//! |-------------|-------------------------------------------------------------------------|
//! | `anthropic` | the Claude API (Messages)                                               |
//! | `openai`    | OpenAI **and** every endpoint that speaks its Chat Completions shape — Azure OpenAI, vLLM, llama.cpp's server, Groq, an in-house gateway — via a base URL |
//! | `ollama`    | a local Ollama daemon: no key, nothing leaves your network              |
//!
//! Each one is handed a system prompt, a user message and a JSON schema, and uses its native
//! schema-constrained mode; [`extract_json`] is still defensive on top of that, because a
//! compatible-but-not-OpenAI server may ignore the field entirely. Errors are classified by
//! [`classify_status`] the same way for every provider.

pub mod anthropic;
pub mod commands;
pub mod ollama;
pub mod openai;
pub mod prompt;
pub mod redact;
pub mod usage;

use crate::config;
use async_trait::async_trait;
use serde::Serialize;
use std::fmt;
use std::time::Duration;

/// How long one model call may take. A reasoning model on a long prompt takes tens of
/// seconds, and a locally hosted model on modest hardware longer still.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Which provider's wire shape to speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    OpenAi,
    Ollama,
}

impl ProviderKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "anthropic" | "claude" => Some(Self::Anthropic),
            // The same wire shape with a different base URL.
            "openai" | "chatgpt" | "azure" | "openai-compatible" => Some(Self::OpenAi),
            "ollama" | "local" => Some(Self::Ollama),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Ollama => "ollama",
        }
    }

    /// The model used when none is named. The same defaults as the fleet server: the
    /// cheapest current Claude model, since explaining one error against a page of evidence
    /// is a short, well-specified task.
    pub fn default_model(self) -> &'static str {
        match self {
            Self::Anthropic => "claude-haiku-5-5",
            Self::OpenAi => "gpt-4o-mini",
            Self::Ollama => "llama3.1",
        }
    }

    /// Ollama is normally unauthenticated on a private network.
    pub fn requires_api_key(self) -> bool {
        !matches!(self, Self::Ollama)
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::Anthropic => "https://api.anthropic.com",
            Self::OpenAi => "https://api.openai.com/v1",
            Self::Ollama => "http://127.0.0.1:11434",
        }
    }
}

/// Everything needed to make one call.
#[derive(Clone, PartialEq)]
pub struct LlmConfig {
    pub provider: ProviderKind,
    pub model: String,
    /// Endpoint override. `None` means [`ProviderKind::default_base_url`].
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    /// The stored profile's `--daily-limit`, if it has one.
    pub daily_limit: Option<usage::DailyLimit>,
}

// By hand, so the key never ends up in a debug log.
impl fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmConfig")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "…"))
            .field("daily_limit", &self.daily_limit)
            .finish()
    }
}

impl LlmConfig {
    pub fn base(&self) -> &str {
        self.base_url
            .as_deref()
            .map(|u| u.trim().trim_end_matches('/'))
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| self.provider.default_base_url())
    }

    pub fn provider_impl(&self) -> Box<dyn LlmProvider> {
        match self.provider {
            ProviderKind::Anthropic => Box::new(anthropic::AnthropicProvider),
            ProviderKind::OpenAi => Box::new(openai::OpenAiProvider),
            ProviderKind::Ollama => Box::new(ollama::OllamaProvider),
        }
    }

    /// The model to use: the stored LLM profile (`profile`, or the default one), with
    /// `LLM_PROVIDER`, `LLM_MODEL`, `LLM_BASE_URL` and `LLM_API_KEY` overriding it field by
    /// field — the variables the fleet server reads. Without a profile, `LLM_PROVIDER`
    /// alone is enough for a local model.
    pub fn resolve(profile: Option<&str>) -> anyhow::Result<Self> {
        let stored = config::get_llm_profile(profile)?;
        if let (Some(id), None) = (profile, &stored) {
            anyhow::bail!("LLM profile '{id}' not found (see `check_nsclient llm list`).");
        }
        let stored_key = match &stored {
            Some(p) => config::get_llm_api_key(&p.id)?,
            None => None,
        };
        // The limit stays with the profile even when LLM_* variables override the rest of
        // it: a cost control should not quietly disappear.
        let daily_limit = match stored
            .as_ref()
            .and_then(|p| Some((p.id.clone(), p.daily_limit?)))
        {
            Some((profile, max)) => Some(usage::DailyLimit {
                profile,
                max,
                file: usage::usage_file()?,
            }),
            None => None,
        };
        let mut cfg = Self::from_parts(stored, stored_key, &|name| std::env::var(name).ok())?;
        cfg.daily_limit = daily_limit;
        Ok(cfg)
    }

    /// [`Self::resolve`] with the profile, its key and the environment handed in.
    fn from_parts(
        stored: Option<config::LlmProfile>,
        stored_key: Option<String>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> anyhow::Result<Self> {
        let env = |name: &str| env(name).filter(|v| !v.trim().is_empty());
        let raw = match (env("LLM_PROVIDER"), &stored) {
            (Some(p), _) => p,
            (None, Some(p)) => p.provider.clone(),
            (None, None) => anyhow::bail!(
                "No language model configured: add one with `check_nsclient llm login --provider anthropic|openai|ollama`, or set LLM_PROVIDER."
            ),
        };
        let provider = ProviderKind::parse(&raw)
            .ok_or_else(|| anyhow::anyhow!("'{raw}' is not one of anthropic, openai, ollama"))?;
        // A stored model or URL belongs to the stored provider: when LLM_PROVIDER names
        // another, they would only be sent somewhere they make no sense.
        let same_provider = stored
            .as_ref()
            .and_then(|p| ProviderKind::parse(&p.provider))
            == Some(provider);
        let stored = stored.filter(|_| same_provider);
        let api_key = env("LLM_API_KEY").or(stored_key.filter(|_| stored.is_some()));
        if provider.requires_api_key() && api_key.is_none() {
            anyhow::bail!(
                "{} needs an API key: store one with `check_nsclient llm login --provider {}`, or set LLM_API_KEY.",
                provider.as_str(),
                provider.as_str()
            );
        }
        Ok(Self {
            provider,
            model: env("LLM_MODEL")
                .or(stored.as_ref().and_then(|p| p.model.clone()))
                .unwrap_or_else(|| provider.default_model().to_string()),
            base_url: env("LLM_BASE_URL").or(stored.and_then(|p| p.base_url)),
            api_key,
            daily_limit: None,
        })
    }
}

/// One model call, provider-independent.
#[derive(Debug, Clone)]
pub struct LlmRequest {
    pub system: String,
    pub user: String,
    /// JSON Schema the answer must satisfy, kept to the subset every provider's
    /// constrained-decoding mode accepts.
    pub schema: serde_json::Value,
    pub max_output_tokens: u32,
}

#[derive(Debug, Clone)]
pub struct LlmResponse {
    /// The assistant's text, expected to be a JSON document matching the schema.
    pub text: String,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
}

#[derive(Debug)]
pub enum LlmError {
    /// The request never got an answer.
    Transport(String),
    RateLimited,
    Server(u16, String),
    /// Credentials: no amount of waiting fixes a revoked key.
    Auth(u16, String),
    /// The request itself is wrong — an unknown model, an unsupported parameter.
    BadRequest(u16, String),
    /// The model declined to answer.
    Refused(String),
    /// An answer arrived but was not usable.
    Malformed(String),
    /// No request was sent: the profile's daily limit is used up, or could not be counted.
    Limit(String),
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "could not reach the model provider: {e}"),
            Self::RateLimited => write!(f, "the model provider is rate limiting us"),
            Self::Server(status, body) => {
                write!(f, "the model provider returned {status}: {body}")
            }
            Self::Auth(status, body) => write!(
                f,
                "the model provider rejected our credentials ({status}): {body}"
            ),
            Self::BadRequest(status, body) => {
                write!(
                    f,
                    "the model provider rejected the request ({status}): {body}"
                )
            }
            Self::Refused(why) => write!(f, "the model declined to explain this error: {why}"),
            Self::Malformed(why) => write!(f, "the model's answer could not be read: {why}"),
            Self::Limit(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for LlmError {}

/// Map an HTTP status onto the errors above, the same for all three providers.
pub fn classify_status(status: u16, body: &str) -> LlmError {
    // Provider error text can be long, and it ends up in the output.
    let body: String = body.chars().take(400).collect();
    match status {
        401 | 403 => LlmError::Auth(status, body),
        429 => LlmError::RateLimited,
        // The two 4xx that genuinely are transient.
        408 | 409 => LlmError::Server(status, body),
        400..=499 => LlmError::BadRequest(status, body),
        _ => LlmError::Server(status, body),
    }
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Make the call. Implementations own their wire format and nothing else.
    async fn complete(
        &self,
        http: &reqwest::Client,
        cfg: &LlmConfig,
        req: &LlmRequest,
    ) -> Result<LlmResponse, LlmError>;
}

/// Pull the first JSON object out of a model's reply and parse it.
///
/// The common case is that `text` is exactly one JSON document. This exists for an
/// OpenAI-compatible server that ignores `response_format`, or a small local model that
/// wraps its answer in a ```json fence and a friendly sentence.
pub fn extract_json(text: &str) -> Result<serde_json::Value, LlmError> {
    let trimmed = text.trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Ok(v);
    }
    // Scan for a balanced object, tracking string state so a brace inside a string value —
    // a Windows path, a log line — does not end the scan early.
    let bytes = trimmed.as_bytes();
    if let Some(start) = bytes.iter().position(|&b| b == b'{') {
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        for (i, &b) in bytes.iter().enumerate().skip(start) {
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
                continue;
            }
            match b {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return serde_json::from_str(&trimmed[start..=i])
                            .map_err(|e| LlmError::Malformed(e.to_string()));
                    }
                }
                _ => {}
            }
        }
    }
    Err(LlmError::Malformed(format!(
        "no JSON object in a {}-character reply",
        trimmed.chars().count()
    )))
}

/// An explanation and who wrote it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExplainResult {
    #[serde(flatten)]
    pub explanation: prompt::Explanation,
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i64>,
}

/// Ask the model to explain a failed check against its evidence. One call, no retries: a
/// revoked key or an unknown model fails the same way every time.
pub async fn explain(
    cfg: &LlmConfig,
    input: &prompt::ExplainInput<'_>,
) -> Result<ExplainResult, LlmError> {
    if let Some(limit) = &cfg.daily_limit {
        usage::take(limit, &usage::today_utc()).map_err(LlmError::Limit)?;
    }
    let http = reqwest::Client::builder()
        .timeout(CALL_TIMEOUT)
        .user_agent(concat!("check_nsclient/", env!("CARGO_PKG_VERSION")))
        // A model API has no reason to send one, and following it would send the key on.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| LlmError::Transport(e.to_string()))?;
    let request = LlmRequest {
        system: prompt::SYSTEM_PROMPT.to_string(),
        user: prompt::build_user_message(input),
        schema: prompt::answer_schema(),
        max_output_tokens: prompt::MAX_OUTPUT_TOKENS,
    };
    let response = cfg.provider_impl().complete(&http, cfg, &request).await?;
    let explanation = prompt::Explanation::from_json(&extract_json(&response.text)?)?;
    Ok(ExplainResult {
        explanation,
        provider: cfg.provider.as_str().to_string(),
        model: cfg.model.clone(),
        input_tokens: response.input_tokens,
        output_tokens: response.output_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn provider_names_people_actually_type_are_accepted() {
        assert_eq!(
            ProviderKind::parse("anthropic"),
            Some(ProviderKind::Anthropic)
        );
        assert_eq!(
            ProviderKind::parse("  Claude "),
            Some(ProviderKind::Anthropic)
        );
        assert_eq!(ProviderKind::parse("ChatGPT"), Some(ProviderKind::OpenAi));
        assert_eq!(ProviderKind::parse("AZURE"), Some(ProviderKind::OpenAi));
        assert_eq!(ProviderKind::parse("ollama"), Some(ProviderKind::Ollama));
        assert_eq!(ProviderKind::parse("gemini"), None);
        assert!(!ProviderKind::Ollama.requires_api_key());
        assert!(ProviderKind::OpenAi.requires_api_key());
    }

    #[test]
    fn base_url_overrides_the_default_and_loses_its_trailing_slash() {
        let mut cfg = LlmConfig {
            provider: ProviderKind::OpenAi,
            model: "m".into(),
            base_url: None,
            api_key: None,
            daily_limit: None,
        };
        assert_eq!(cfg.base(), "https://api.openai.com/v1");
        cfg.base_url = Some("https://gw.internal/v1/".into());
        assert_eq!(cfg.base(), "https://gw.internal/v1");
        cfg.base_url = Some("  ".into());
        assert_eq!(cfg.base(), "https://api.openai.com/v1");
    }

    #[test]
    fn the_key_is_left_out_of_debug_output() {
        let cfg = LlmConfig {
            provider: ProviderKind::Anthropic,
            model: "m".into(),
            base_url: None,
            api_key: Some("sk-ant-secret".into()),
            daily_limit: None,
        };
        assert!(!format!("{cfg:?}").contains("sk-ant-secret"));
    }

    #[test]
    #[serial_test::serial(config)]
    fn a_stored_daily_limit_survives_an_override_of_the_provider() {
        let tmp = config::mock_test_config();
        config::add_llm_profile(
            config::LlmProfile {
                id: "claude".into(),
                provider: "anthropic".into(),
                model: None,
                base_url: None,
                daily_limit: Some(50),
            },
            Some("sk-ant-test"),
        )
        .unwrap();
        let cfg = LlmConfig::resolve(Some("claude")).unwrap();
        let limit = cfg.daily_limit.unwrap();
        assert_eq!((limit.profile.as_str(), limit.max), ("claude", 50));
        assert!(limit.file.starts_with(tmp.path()), "{limit:?}");
        assert!(limit.file.ends_with("llm-usage.json"), "{limit:?}");
        drop(tmp);
    }

    fn profile(provider: &str, model: Option<&str>) -> config::LlmProfile {
        config::LlmProfile {
            id: "p".into(),
            provider: provider.into(),
            model: model.map(str::to_string),
            base_url: Some("https://gw.internal/v1".into()),
            daily_limit: None,
        }
    }

    fn resolve(
        stored: Option<config::LlmProfile>,
        key: Option<&str>,
        env: &[(&str, &str)],
    ) -> anyhow::Result<LlmConfig> {
        let env: HashMap<String, String> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        LlmConfig::from_parts(stored, key.map(str::to_string), &|name| {
            env.get(name).cloned()
        })
    }

    #[test]
    fn the_environment_overrides_the_stored_profile_field_by_field() {
        let cfg = resolve(Some(profile("openai", Some("gpt-x"))), Some("sk"), &[]).unwrap();
        assert_eq!(cfg.provider, ProviderKind::OpenAi);
        assert_eq!(cfg.model, "gpt-x");
        assert_eq!(cfg.base(), "https://gw.internal/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("sk"));

        let cfg = resolve(
            Some(profile("openai", Some("gpt-x"))),
            Some("sk"),
            &[("LLM_MODEL", "gpt-y"), ("LLM_API_KEY", "sk-env")],
        )
        .unwrap();
        assert_eq!(cfg.model, "gpt-y");
        assert_eq!(cfg.api_key.as_deref(), Some("sk-env"));
        assert_eq!(cfg.base(), "https://gw.internal/v1");
    }

    #[test]
    fn another_provider_from_the_environment_does_not_inherit_the_stored_endpoint_or_key() {
        let cfg = resolve(
            Some(profile("openai", Some("gpt-x"))),
            Some("sk-openai"),
            &[("LLM_PROVIDER", "ollama")],
        )
        .unwrap();
        assert_eq!(cfg.provider, ProviderKind::Ollama);
        assert_eq!(cfg.model, "llama3.1");
        assert_eq!(cfg.base(), "http://127.0.0.1:11434");
        assert_eq!(cfg.api_key, None);
    }

    #[test]
    fn missing_or_half_configurations_say_how_to_fix_them() {
        let err = resolve(None, None, &[]).unwrap_err().to_string();
        assert!(err.contains("llm login"), "{err}");
        let err = resolve(None, None, &[("LLM_PROVIDER", "anthropic")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("LLM_API_KEY"), "{err}");
        let err = resolve(None, None, &[("LLM_PROVIDER", "gemini")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("not one of"), "{err}");
        let cfg = resolve(None, None, &[("LLM_PROVIDER", "ollama")]).unwrap();
        assert_eq!(cfg.model, "llama3.1");
    }

    #[test]
    fn statuses_map_to_the_reason_the_person_asking_is_given() {
        assert!(matches!(classify_status(401, "x"), LlmError::Auth(401, _)));
        assert!(matches!(classify_status(403, "x"), LlmError::Auth(403, _)));
        assert!(matches!(
            classify_status(404, "no such model"),
            LlmError::BadRequest(404, _)
        ));
        assert!(matches!(classify_status(429, "x"), LlmError::RateLimited));
        assert!(matches!(
            classify_status(408, "x"),
            LlmError::Server(408, _)
        ));
        assert!(matches!(
            classify_status(503, "x"),
            LlmError::Server(503, _)
        ));
        let LlmError::Server(_, body) = classify_status(500, &"x".repeat(10_000)) else {
            panic!("expected a server error")
        };
        assert_eq!(body.chars().count(), 400);
    }

    #[test]
    fn json_is_recovered_from_prose_and_fences_but_not_invented() {
        assert_eq!(
            extract_json(r#"{"summary":"disk full"}"#).unwrap()["summary"],
            "disk full"
        );
        let v =
            extract_json("Sure! Here you go:\n```json\n{\"summary\":\"ok\"}\n```\nHope that helps")
                .unwrap();
        assert_eq!(v["summary"], "ok");
        let v =
            extract_json(r#"note: {"summary":"C:\\Program Files\\{GUID} is full","n":1}"#).unwrap();
        assert_eq!(v["summary"], "C:\\Program Files\\{GUID} is full");
        assert_eq!(
            extract_json(r#"answer: {"a":{"b":{"c":1}},"d":2} done"#).unwrap()["d"],
            2
        );
        assert!(extract_json("I cannot help with that.").is_err());
        assert!(extract_json("").is_err());
        assert!(extract_json("{\"unterminated\": ").is_err());
    }
}

#[cfg(test)]
mod provider_tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, header, header_exists, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn answer() -> String {
        json!({
            "summary": "C: is full because IIS logs grew.",
            "relevant_evidence": ["C:\\inetpub\\logs grew 12GB in the last hour"],
            "likely_causes": ["IIS log rotation is off"],
            "suggested_checks": ["Look at the newest files under C:\\inetpub\\logs"],
            "confidence": "high"
        })
        .to_string()
    }

    fn config(provider: ProviderKind, server: &MockServer, key: Option<&str>) -> LlmConfig {
        LlmConfig {
            provider,
            model: "test-model".into(),
            base_url: Some(server.uri()),
            api_key: key.map(str::to_string),
            daily_limit: None,
        }
    }

    fn input() -> prompt::ExplainInput<'static> {
        prompt::ExplainInput {
            error: "CRITICAL: C:\\ used 95.2% > 90%",
            host: "web01",
            failure: None,
            context: None,
            facts: &[],
        }
    }

    #[tokio::test]
    async fn anthropic_gets_the_key_the_version_and_the_schema_and_its_answer_is_read() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "sk-ant-test"))
            .and(header_exists("anthropic-version"))
            .and(body_partial_json(json!({
                "model": "test-model",
                "system": prompt::SYSTEM_PROMPT,
                "output_config": {"format": {"type": "json_schema"}}
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "content": [{"type": "text", "text": answer()}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1200, "output_tokens": 80}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let result = explain(
            &config(ProviderKind::Anthropic, &server, Some("sk-ant-test")),
            &input(),
        )
        .await
        .unwrap();
        assert_eq!(
            result.explanation.summary,
            "C: is full because IIS logs grew."
        );
        assert_eq!(result.explanation.confidence, "high");
        assert_eq!(result.provider, "anthropic");
        assert_eq!(result.model, "test-model");
        assert_eq!(result.input_tokens, Some(1200));
    }

    #[tokio::test]
    async fn a_refusal_and_a_rejected_key_are_reported_as_such() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "content": [],
                "stop_reason": "refusal",
                "stop_details": {"explanation": "not today"}
            })))
            .mount(&server)
            .await;
        let err = explain(
            &config(ProviderKind::Anthropic, &server, Some("k")),
            &input(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, LlmError::Refused(ref why) if why == "not today"),
            "{err}"
        );

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_string("invalid x-api-key"))
            .mount(&server)
            .await;
        let err = explain(&config(ProviderKind::OpenAi, &server, Some("k")), &input())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "the model provider rejected our credentials (401): invalid x-api-key"
        );
    }

    #[tokio::test]
    async fn openai_gets_a_bearer_token_and_a_fenced_answer_is_still_read() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("authorization", "Bearer sk-openai"))
            .and(body_partial_json(json!({
                "model": "test-model",
                "response_format": {"type": "json_schema"}
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": {"content": format!("Here you go:\n```json\n{}\n```", answer())}
                }],
                "usage": {"prompt_tokens": 900, "completion_tokens": 70}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let result = explain(
            &config(ProviderKind::OpenAi, &server, Some("sk-openai")),
            &input(),
        )
        .await
        .unwrap();
        assert_eq!(
            result.explanation.likely_causes,
            vec!["IIS log rotation is off"]
        );
        assert_eq!(result.output_tokens, Some(70));
    }

    #[tokio::test]
    async fn ollama_needs_no_key_and_is_asked_for_a_window_that_holds_the_prompt() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .and(body_partial_json(
                json!({"model": "test-model", "stream": false}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "message": {"role": "assistant", "content": answer()},
                "prompt_eval_count": 1500,
                "eval_count": 90
            })))
            .expect(1)
            .mount(&server)
            .await;

        let result = explain(&config(ProviderKind::Ollama, &server, None), &input())
            .await
            .unwrap();
        assert_eq!(result.explanation.suggested_checks.len(), 1);
        let requests: Vec<Request> = server.received_requests().await.unwrap();
        assert!(requests[0].headers.get("authorization").is_none());
        let body: serde_json::Value = requests[0].body_json().unwrap();
        assert!(body["options"]["num_ctx"].as_u64().unwrap() >= 8192);
        assert_eq!(body["format"], prompt::answer_schema());
    }

    #[tokio::test]
    async fn nothing_is_sent_once_the_daily_limit_is_used_up() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "message": {"role": "assistant", "content": answer()}
            })))
            .expect(2)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(ProviderKind::Ollama, &server, None);
        cfg.daily_limit = Some(usage::DailyLimit {
            profile: "local".into(),
            max: 2,
            file: dir.path().join("llm-usage.json"),
        });

        explain(&cfg, &input()).await.unwrap();
        explain(&cfg, &input()).await.unwrap();
        let err = explain(&cfg, &input()).await.unwrap_err();
        assert!(matches!(err, LlmError::Limit(_)), "{err:?}");
        assert!(
            err.to_string()
                .contains("LLM profile 'local' has used its 2 explanations for today"),
            "{err}"
        );
        // `.expect(2)`: the third call never reached the provider.
    }

    #[tokio::test]
    async fn an_answer_without_a_summary_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "message": {"content": "{\"summary\": \"\", \"confidence\": \"low\"}"}
            })))
            .mount(&server)
            .await;
        let err = explain(&config(ProviderKind::Ollama, &server, None), &input())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no summary"), "{err}");
    }
}
