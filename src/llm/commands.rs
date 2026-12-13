//! `check_nsclient llm`: the language models `checks execute --llm` and `checks execute-nagios --llm` can use.

use super::{ProviderKind, usage};
use crate::cli::LlmCommands;
use crate::config::{self, LlmProfile};
use crate::rendering::Rendering;
use serde::Serialize;
use tabled::Tabled;

/// One stored model, as `llm list` shows it. The key itself is never shown.
#[derive(Debug, Serialize, Tabled)]
struct LlmProfileRow {
    id: String,
    provider: String,
    model: String,
    url: String,
    api_key: String,
    daily_limit: String,
    default: String,
}

pub async fn route_llm(output: Rendering, command: &LlmCommands) -> anyhow::Result<()> {
    match command {
        LlmCommands::Login {
            id,
            provider,
            model,
            url,
            api_key,
            daily_limit,
        } => {
            let kind = ProviderKind::parse(provider).ok_or_else(|| {
                anyhow::anyhow!("'{provider}' is not one of anthropic, openai, ollama")
            })?;
            let api_key = match api_key {
                Some(key) => Some(key.trim().to_string()),
                // Prompted for rather than taken from the command line, so it stays out of
                // shell history. A local model needs none.
                None if kind.requires_api_key() => Some(
                    rpassword::prompt_password(format!("{} API key: ", kind.as_str()))?
                        .trim()
                        .to_string(),
                ),
                None => None,
            }
            .filter(|key| !key.is_empty());
            if kind.requires_api_key() && api_key.is_none() {
                anyhow::bail!("{} needs an API key", kind.as_str());
            }
            let profile = LlmProfile {
                id: id.clone(),
                provider: kind.as_str().to_string(),
                model: model.clone().filter(|m| !m.trim().is_empty()),
                base_url: url.clone().filter(|u| !u.trim().is_empty()),
                daily_limit: *daily_limit,
            };
            let shown_model = profile
                .model
                .clone()
                .unwrap_or_else(|| kind.default_model().to_string());
            config::add_llm_profile(profile, api_key.as_deref())?;
            let limit = match daily_limit {
                Some(max) => format!(", at most {} a day (UTC)", usage::explanations(*max)),
                None => String::new(),
            };
            output.print(&format!(
                "Stored {}/{shown_model} as LLM profile '{id}'{limit}",
                kind.as_str()
            ));
        }
        LlmCommands::Logout { id } => {
            config::remove_llm_profile(id)?;
            output.print(&format!("LLM profile '{id}' removed"));
        }
        LlmCommands::List {} => {
            let (profiles, default) = config::list_llm_profiles()?;
            if profiles.is_empty() && output.is_text() {
                output.print(
                    "No LLM profiles: add one with `check_nsclient llm login --provider anthropic|openai|ollama`",
                );
                return Ok(());
            }
            let usage_file = usage::usage_file()?;
            let today = usage::today_utc();
            let mut rows = Vec::new();
            for p in &profiles {
                let kind = ProviderKind::parse(&p.provider);
                rows.push(LlmProfileRow {
                    id: p.id.clone(),
                    provider: p.provider.clone(),
                    model: p
                        .model
                        .clone()
                        .or(kind.map(|k| k.default_model().to_string()))
                        .unwrap_or_default(),
                    url: p
                        .base_url
                        .clone()
                        .or(kind.map(|k| k.default_base_url().to_string()))
                        .unwrap_or_default(),
                    api_key: if config::get_llm_api_key(&p.id)?.is_some() {
                        "stored".to_string()
                    } else {
                        "none".to_string()
                    },
                    daily_limit: match p.daily_limit {
                        Some(max) => format!(
                            "{} of {max} used today",
                            usage::used_today(&usage_file, &p.id, &today)
                        ),
                        None => "none".to_string(),
                    },
                    default: if default.as_deref() == Some(p.id.as_str()) {
                        "yes".to_string()
                    } else {
                        String::new()
                    },
                });
            }
            output.render_rows(&rows, &false, &[])?;
        }
    }
    Ok(())
}
