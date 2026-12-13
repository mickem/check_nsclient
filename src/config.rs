use crate::constants::SERVICE_NAME;
use crate::tokens;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug)]
pub struct NSClientProfile {
    pub(crate) id: String,
    #[serde(default = "String::default")]
    pub(crate) url: String,
    #[serde(default = "String::default")]
    pub(crate) username: String,
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    pub(crate) ca: Option<String>,
    pub(crate) insecure: bool,
}

/// A fleet server to talk to. Kept apart from NSClient++ profiles: it is a different
/// server with a different API, and its API key lives in the keyring under its own name.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FleetProfile {
    pub(crate) id: String,
    pub(crate) url: String,
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    pub(crate) ca: Option<String>,
    #[serde(default)]
    pub(crate) insecure: bool,
}

/// A language model to explain failed checks with (`llm login`). The API key, when the
/// provider needs one, lives in the keyring under its own name.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LlmProfile {
    pub(crate) id: String,
    /// `anthropic`, `openai` or `ollama`.
    pub(crate) provider: String,
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    pub(crate) model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    pub(crate) base_url: Option<String>,
    /// At most this many explanations a day (UTC); no limit when `None`.
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    pub(crate) daily_limit: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
struct NSClientConfig {
    #[serde(skip_serializing_if = "Vec::is_empty", default = "Vec::default")]
    nsclient_profiles: Vec<NSClientProfile>,
    default_nsclient_profile: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default = "Vec::default")]
    history: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default = "Vec::default")]
    fleet_profiles: Vec<FleetProfile>,
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    default_fleet_profile: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default = "Vec::default")]
    llm_profiles: Vec<LlmProfile>,
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    default_llm_profile: Option<String>,
}

/// The keyring name a fleet profile's API key is stored under. Prefixed so a fleet profile
/// and an NSClient++ profile with the same id do not share a credential.
fn fleet_key_id(id: &str) -> String {
    format!("fleet-{id}")
}

pub fn add_fleet_profile(
    id: &str,
    url: &str,
    insecure: bool,
    api_key: &str,
    ca: Option<String>,
) -> anyhow::Result<()> {
    let mut cfg: NSClientConfig = load_config()?;
    cfg.fleet_profiles.retain(|p| p.id != id);
    cfg.fleet_profiles.push(FleetProfile {
        id: id.to_string(),
        url: url.to_string(),
        ca,
        insecure,
    });
    if cfg.default_fleet_profile.is_none() {
        cfg.default_fleet_profile = Some(id.to_string());
    }
    confy::store(SERVICE_NAME, None, cfg)?;
    tokens::store_token(KeyType::Token, &fleet_key_id(id), api_key)
}

/// The fleet profile `id`, or the default one when no id is given. `None` when there is no
/// such profile (or no default).
pub fn get_fleet_profile(id: Option<&str>) -> anyhow::Result<Option<FleetProfile>> {
    let cfg: NSClientConfig = load_config()?;
    let Some(id) = id.map(str::to_string).or(cfg.default_fleet_profile) else {
        return Ok(None);
    };
    Ok(cfg.fleet_profiles.into_iter().find(|p| p.id == id))
}

pub fn get_fleet_api_key(id: &str) -> anyhow::Result<String> {
    match tokens::load_token(KeyType::Token, &fleet_key_id(id)) {
        Ok(token) => Ok(token),
        Err(e) => anyhow::bail!("Failed to load API key for fleet profile '{}': {:#}", id, e),
    }
}

pub fn remove_fleet_profile(id: &str) -> anyhow::Result<()> {
    let mut cfg: NSClientConfig = load_config()?;
    let Some(pos) = cfg.fleet_profiles.iter().position(|p| p.id == id) else {
        anyhow::bail!("Fleet profile with id '{}' does not exist", id);
    };
    cfg.fleet_profiles.remove(pos);
    if cfg.default_fleet_profile.as_deref() == Some(id) {
        cfg.default_fleet_profile = None;
    }
    confy::store(SERVICE_NAME, None, cfg)?;
    tokens::clear_token(&fleet_key_id(id))
}

/// The keyring name an LLM profile's API key is stored under.
fn llm_key_id(id: &str) -> String {
    format!("llm-{id}")
}

/// Store an LLM profile, replacing one with the same id. The first becomes the default.
/// Without an API key any key stored for the id before is removed, so a profile switched
/// to a local model does not keep sending the old provider's key.
pub fn add_llm_profile(profile: LlmProfile, api_key: Option<&str>) -> anyhow::Result<()> {
    let mut cfg: NSClientConfig = load_config()?;
    let id = profile.id.clone();
    cfg.llm_profiles.retain(|p| p.id != id);
    cfg.llm_profiles.push(profile);
    if cfg.default_llm_profile.is_none() {
        cfg.default_llm_profile = Some(id.clone());
    }
    confy::store(SERVICE_NAME, None, cfg)?;
    match api_key {
        Some(key) => tokens::store_token(KeyType::Token, &llm_key_id(&id), key),
        None => {
            if tokens::token_exists(KeyType::Token, &llm_key_id(&id)) {
                tokens::clear_token(&llm_key_id(&id))?;
            }
            Ok(())
        }
    }
}

/// The LLM profile `id`, or the default one when no id is given.
pub fn get_llm_profile(id: Option<&str>) -> anyhow::Result<Option<LlmProfile>> {
    let cfg: NSClientConfig = load_config()?;
    let Some(id) = id.map(str::to_string).or(cfg.default_llm_profile) else {
        return Ok(None);
    };
    Ok(cfg.llm_profiles.into_iter().find(|p| p.id == id))
}

/// Every LLM profile, and which one is the default.
pub fn list_llm_profiles() -> anyhow::Result<(Vec<LlmProfile>, Option<String>)> {
    let cfg: NSClientConfig = load_config()?;
    Ok((cfg.llm_profiles, cfg.default_llm_profile))
}

/// The API key stored with an LLM profile, `None` when it has none (a local model).
pub fn get_llm_api_key(id: &str) -> anyhow::Result<Option<String>> {
    if !tokens::token_exists(KeyType::Token, &llm_key_id(id)) {
        return Ok(None);
    }
    match tokens::load_token(KeyType::Token, &llm_key_id(id)) {
        Ok(token) => Ok(Some(token)),
        Err(e) => anyhow::bail!("Failed to load API key for LLM profile '{}': {:#}", id, e),
    }
}

pub fn remove_llm_profile(id: &str) -> anyhow::Result<()> {
    let mut cfg: NSClientConfig = load_config()?;
    let Some(pos) = cfg.llm_profiles.iter().position(|p| p.id == id) else {
        anyhow::bail!("LLM profile with id '{}' does not exist", id);
    };
    cfg.llm_profiles.remove(pos);
    if cfg.default_llm_profile.as_deref() == Some(id) {
        cfg.default_llm_profile = cfg.llm_profiles.first().map(|p| p.id.clone());
    }
    confy::store(SERVICE_NAME, None, cfg)?;
    if tokens::token_exists(KeyType::Token, &llm_key_id(id)) {
        tokens::clear_token(&llm_key_id(id))?;
    }
    Ok(())
}

fn load_config() -> anyhow::Result<NSClientConfig> {
    Ok(confy::load(SERVICE_NAME, None)?)
}

pub fn add_nsclient_profile(
    id: &str,
    url: &str,
    insecure: bool,
    username: &str,
    password: &str,
    api_key: &str,
    ca: Option<String>,
) -> anyhow::Result<()> {
    let mut cfg: NSClientConfig = load_config()?;
    cfg.nsclient_profiles.retain(|p| p.id != id);
    let profile = NSClientProfile {
        id: id.to_string(),
        url: url.to_string(),
        username: username.to_string(),
        insecure,
        ca,
    };
    cfg.nsclient_profiles.push(profile);
    if cfg.default_nsclient_profile.is_none() {
        cfg.default_nsclient_profile = Some(id.to_string());
    }
    confy::store(SERVICE_NAME, None, cfg)?;
    tokens::store_token(KeyType::Password, id, password)?;
    tokens::store_token(KeyType::Token, id, api_key)
}

pub fn set_default_nsclient_profile(id: &str) -> anyhow::Result<()> {
    let mut cfg: NSClientConfig = confy::load(SERVICE_NAME, None)?;
    if cfg.nsclient_profiles.iter().any(|p| p.id == id) {
        cfg.default_nsclient_profile = Some(id.to_string());
        confy::store(SERVICE_NAME, None, cfg)?;
        Ok(())
    } else {
        anyhow::bail!("Profile with id '{}' does not exist", id);
    }
}

pub fn get_default_nsclient_profile() -> anyhow::Result<Option<NSClientProfile>> {
    let cfg: NSClientConfig = confy::load(SERVICE_NAME, None)?;
    if let Some(default_id) = cfg.default_nsclient_profile
        && let Some(profile) = cfg
            .nsclient_profiles
            .into_iter()
            .find(|p| p.id == default_id)
    {
        return Ok(Some(profile));
    }
    Ok(None)
}

pub fn get_nsclient_profile(id: &str) -> anyhow::Result<Option<NSClientProfile>> {
    let cfg: NSClientConfig = confy::load(SERVICE_NAME, None)?;
    if let Some(profile) = cfg.nsclient_profiles.into_iter().find(|p| p.id == id) {
        return Ok(Some(profile));
    }
    Ok(None)
}

pub fn get_api_key(id: &str) -> anyhow::Result<String> {
    match tokens::load_token(KeyType::Token, id) {
        Ok(token) => Ok(token),
        Err(e) => anyhow::bail!("Failed to load API key for profile '{}': {:#}", id, e),
    }
}

pub fn get_password(id: &str) -> anyhow::Result<String> {
    match tokens::load_token(KeyType::Password, id) {
        Ok(token) => Ok(token),
        Err(e) => anyhow::bail!("Failed to load password for profile '{}': {:#}", id, e),
    }
}

pub fn update_token(id: &str, token: &str) -> anyhow::Result<()> {
    tokens::store_token(KeyType::Token, id, token)
}

pub fn remove_nsclient_profile(id: &str) -> anyhow::Result<()> {
    let mut cfg: NSClientConfig = confy::load(SERVICE_NAME, None)?;
    if let Some(pos) = cfg.nsclient_profiles.iter().position(|p| p.id == id) {
        cfg.nsclient_profiles.remove(pos);
        if cfg.default_nsclient_profile.as_deref() == Some(id) {
            cfg.default_nsclient_profile = None;
        }
        confy::store(SERVICE_NAME, None, cfg)?;
        tokens::clear_token(id)
    } else {
        anyhow::bail!("Profile with id '{}' does not exist", id);
    }
}

pub fn list_nsclient_profiles() -> anyhow::Result<(Vec<NSClientProfile>, Option<String>)> {
    let cfg: NSClientConfig = confy::load(SERVICE_NAME, None)?;
    Ok((cfg.nsclient_profiles, cfg.default_nsclient_profile))
}

pub fn store_history(history: Vec<String>) -> anyhow::Result<()> {
    let mut cfg: NSClientConfig = confy::load(SERVICE_NAME, None)?;
    cfg.history = history;
    confy::store(SERVICE_NAME, None, cfg)?;
    Ok(())
}

pub fn load_history() -> anyhow::Result<Vec<String>> {
    let cfg: NSClientConfig = confy::load(SERVICE_NAME, None)?;
    Ok(cfg.history)
}

#[cfg(test)]
#[path = "custom_mock_keyring.rs"]
mod custom_mock_keyring;

use crate::tokens::KeyType;
#[cfg(test)]
use keyring::set_default_credential_builder;
#[cfg(test)]
use std::env;
#[cfg(test)]
use tempfile::{TempDir, tempdir};

#[cfg(test)]
pub fn mock_test_config() -> TempDir {
    set_default_credential_builder(custom_mock_keyring::default_credential_builder());
    custom_mock_keyring::reset();
    let tmp = tempdir().unwrap();
    let fake_home = tmp.path();
    unsafe {
        if cfg!(windows) {
            env::set_var("APPDATA", fake_home);
        } else {
            env::set_var("HOME", fake_home);
            env::set_var("XDG_CONFIG_HOME", fake_home);
        }
    }
    tmp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial(config)]
    fn test_add_and_get_and_delete_profile() {
        let tmp = mock_test_config();
        let _ = add_nsclient_profile(
            "test1",
            "http://localhost:8080",
            false,
            "username",
            "password",
            "apikey1",
            None,
        );
        let profile = get_nsclient_profile("test1").unwrap().unwrap();
        assert_eq!(profile.id, "test1");
        assert_eq!(profile.url, "http://localhost:8080");
        assert!(!profile.insecure);
        let api_key = get_api_key("test1").unwrap();
        assert_eq!(api_key, "apikey1");
        assert_eq!(get_password("test1").unwrap(), "password");
        assert!(tokens::token_exists(KeyType::Token, "test1"));
        assert!(tokens::token_exists(KeyType::Password, "test1"));

        remove_nsclient_profile("test1").unwrap();
        let profile = get_nsclient_profile("test1").unwrap();
        assert!(profile.is_none());
        assert!(!tokens::token_exists(KeyType::Token, "test1"));
        assert!(!tokens::token_exists(KeyType::Password, "test1"));
        assert!(get_api_key("test1").is_err());
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_fleet_profiles_are_kept_apart_from_nsclient_profiles() {
        let tmp = mock_test_config();
        add_nsclient_profile(
            "prod",
            "https://agent:8443",
            false,
            "u",
            "p",
            "agent-key",
            None,
        )
        .unwrap();
        add_fleet_profile("prod", "https://fleet.example", false, "nsk_fleet", None).unwrap();

        // The first fleet profile becomes the default.
        let fleet = get_fleet_profile(None).unwrap().unwrap();
        assert_eq!(fleet.id, "prod");
        assert_eq!(fleet.url, "https://fleet.example");
        assert_eq!(get_fleet_api_key("prod").unwrap(), "nsk_fleet");
        assert_eq!(
            get_api_key("prod").unwrap(),
            "agent-key",
            "a fleet profile must not overwrite an NSClient++ profile's key of the same id"
        );

        remove_fleet_profile("prod").unwrap();
        assert!(get_fleet_profile(None).unwrap().is_none());
        assert!(get_fleet_api_key("prod").is_err());
        assert_eq!(get_api_key("prod").unwrap(), "agent-key");
        assert!(get_nsclient_profile("prod").unwrap().is_some());
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_llm_profiles_keep_their_key_apart_and_drop_it_when_switched_to_a_local_model() {
        let tmp = mock_test_config();
        add_fleet_profile("work", "https://fleet.example", false, "nsk_fleet", None).unwrap();
        let claude = LlmProfile {
            id: "work".into(),
            provider: "anthropic".into(),
            model: Some("claude-haiku-5-5".into()),
            base_url: None,
            daily_limit: None,
        };
        add_llm_profile(claude.clone(), Some("sk-ant-test")).unwrap();
        // The first LLM profile becomes the default.
        assert_eq!(get_llm_profile(None).unwrap(), Some(claude));
        assert_eq!(
            get_llm_api_key("work").unwrap().as_deref(),
            Some("sk-ant-test")
        );
        assert_eq!(get_fleet_api_key("work").unwrap(), "nsk_fleet");

        let local = LlmProfile {
            id: "work".into(),
            provider: "ollama".into(),
            model: None,
            base_url: Some("http://10.0.0.5:11434".into()),
            daily_limit: None,
        };
        add_llm_profile(local.clone(), None).unwrap();
        assert_eq!(get_llm_profile(Some("work")).unwrap(), Some(local));
        assert_eq!(get_llm_api_key("work").unwrap(), None);

        remove_llm_profile("work").unwrap();
        assert!(get_llm_profile(None).unwrap().is_none());
        assert!(remove_llm_profile("work").is_err());
        assert_eq!(get_fleet_api_key("work").unwrap(), "nsk_fleet");
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_add_should_replace_old_profile() {
        let tmp = mock_test_config();
        let _ = add_nsclient_profile("test2", "old-url", false, "username", "password", "", None);
        let profile = get_nsclient_profile("test2").unwrap().unwrap();
        assert_eq!(profile.url, "old-url");

        let _ = add_nsclient_profile("test2", "new-url", false, "username", "password", "", None);
        let profile = get_nsclient_profile("test2").unwrap().unwrap();
        assert_eq!(profile.url, "new-url");
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_set_and_get_default_profile() {
        let tmp = mock_test_config();
        let _ = add_nsclient_profile(
            "test3",
            "http://localhost:8081",
            true,
            "username",
            "password",
            "apikey2",
            None,
        );
        let _ = set_default_nsclient_profile("test3");
        let default_profile = get_default_nsclient_profile().unwrap().unwrap();
        assert_eq!(default_profile.id, "test3");
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_credentials_do_not_leak_between_tests() {
        let tmp = mock_test_config();
        assert!(!tokens::token_exists(KeyType::Token, "test1"));
        assert!(!tokens::token_exists(KeyType::Token, "test3"));
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_remove_default_profile_clears_default() {
        let tmp = mock_test_config();
        add_nsclient_profile("a", "url-a", false, "u", "p", "k", None).unwrap();
        add_nsclient_profile("b", "url-b", false, "u", "p", "k", None).unwrap();
        assert_eq!(get_default_nsclient_profile().unwrap().unwrap().id, "a");

        remove_nsclient_profile("a").unwrap();
        assert!(get_default_nsclient_profile().unwrap().is_none());
        // Removing a non-default profile keeps the default.
        set_default_nsclient_profile("b").unwrap();
        add_nsclient_profile("c", "url-c", false, "u", "p", "k", None).unwrap();
        remove_nsclient_profile("c").unwrap();
        assert_eq!(get_default_nsclient_profile().unwrap().unwrap().id, "b");
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_update_token_replaces_api_key() {
        let tmp = mock_test_config();
        add_nsclient_profile("t", "url", false, "u", "p", "old", None).unwrap();
        update_token("t", "new").unwrap();
        assert_eq!(get_api_key("t").unwrap(), "new");
        assert_eq!(get_password("t").unwrap(), "p");
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_history_round_trip() {
        let tmp = mock_test_config();
        assert!(load_history().unwrap().is_empty());
        store_history(vec!["ping".into(), "version".into()]).unwrap();
        assert_eq!(
            load_history().unwrap(),
            vec!["ping".to_string(), "version".to_string()]
        );
        // Storing history must not disturb profiles.
        add_nsclient_profile("h", "url", false, "u", "p", "k", None).unwrap();
        store_history(vec!["ping".into()]).unwrap();
        assert!(get_nsclient_profile("h").unwrap().is_some());
        assert_eq!(load_history().unwrap(), vec!["ping".to_string()]);
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_profile_stores_username_and_ca() {
        let tmp = mock_test_config();
        add_nsclient_profile(
            "full",
            "https://host:8443",
            true,
            "operator",
            "p",
            "k",
            Some("/etc/ca.pem".into()),
        )
        .unwrap();
        let profile = get_nsclient_profile("full").unwrap().unwrap();
        assert_eq!(profile.username, "operator");
        assert_eq!(profile.ca.as_deref(), Some("/etc/ca.pem"));
        assert!(profile.insecure);
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_set_nonexistent_default_profile() {
        let tmp = mock_test_config();
        let result = set_default_nsclient_profile("nonexistent");
        assert!(result.is_err());
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_get_no_default_profile() {
        let tmp = mock_test_config();
        let default_profile = get_default_nsclient_profile().unwrap();
        assert!(default_profile.is_none());
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_getting_nonexistent_profile() {
        let tmp = mock_test_config();
        let profile = get_nsclient_profile("nonexistent").unwrap();
        assert!(profile.is_none());
        drop(tmp);
    }
    #[test]
    #[serial_test::serial(config)]
    fn test_remove_nonexistent_profile() {
        let tmp = mock_test_config();
        let result = remove_nsclient_profile("nonexistent");
        assert!(result.is_err());
        drop(tmp);
    }

    #[test]
    #[serial_test::serial(config)]
    fn test_list_profiles() {
        let tmp = mock_test_config();
        let _ = add_nsclient_profile(
            "test1",
            "http://localhost:8080",
            false,
            "username",
            "password",
            "apikey1",
            None,
        );
        let _ = add_nsclient_profile(
            "test2",
            "http://localhost:9090",
            true,
            "username",
            "password",
            "apikey2",
            None,
        );

        let (profiles, default_id) = list_nsclient_profiles().unwrap();
        assert_eq!(profiles.len(), 2);
        let ids: Vec<String> = profiles.into_iter().map(|p| p.id).collect();
        assert!(ids.contains(&"test1".to_string()));
        assert!(ids.contains(&"test2".to_string()));
        assert_eq!(default_id.unwrap(), "test1".to_string());

        drop(tmp);
    }
}
