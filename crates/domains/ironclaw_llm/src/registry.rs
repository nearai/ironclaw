//! Declarative LLM provider registry.
//!
//! Providers are defined in JSON (compiled-in defaults + optional user file)
//! so adding a new OpenAI-compatible provider requires zero Rust code changes.
//!
//! ```text
//!   ┌─────────────────────┐    ┌──────────────────────────┐
//!   │  providers.json     │    │ ~/.ironclaw/providers.json│
//!   │  (built-in, embed)  │    │ (user overrides/extras)  │
//!   └────────┬────────────┘    └────────────┬─────────────┘
//!            │                              │
//!            └──────────┬───────────────────┘
//!                       ▼
//!              ┌──────────────────┐
//!              │ ProviderRegistry │
//!              │  .find("groq")   │──▶ ProviderDefinition
//!              │  .all()          │        ├ protocol
//!              │  .selectable()   │        ├ default_base_url
//!              └──────────────────┘        ├ api_key_env
//!                                          └ ...
//! ```

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Error returned by fallible provider-registry loading.
#[derive(Debug, Error)]
pub enum ProviderRegistryLoadError {
    #[error("failed to read provider registry overlay `{path}`: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse provider registry overlay `{path}`: {source}")]
    Parse {
        path: String,
        #[source]
        source: serde_json::Error,
    },
}

impl ProviderRegistryLoadError {
    fn overlay_path(&self) -> &str {
        match self {
            Self::Read { path, .. } | Self::Parse { path, .. } => path,
        }
    }
}

/// API protocol a provider speaks.
///
/// Determines which provider constructor to use. Most variants identify
/// a rig-core client; the trailing four (`Bedrock`, `OpenAiCodex`,
/// `GeminiOauth`, `NearAi`) identify dedicated provider implementations
/// that don't fit the OpenAI-compat shape and have their own typed
/// config struct on [`crate::config::LlmConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocol {
    /// OpenAI Chat Completions API (`/v1/chat/completions`).
    /// Used by: OpenAI, Tinfoil, Groq, NVIDIA NIM, OpenRouter, etc.
    OpenAiCompletions,
    /// Anthropic Messages API.
    Anthropic,
    /// Ollama API (OpenAI-ish, no API key required).
    Ollama,
    /// GitHub Copilot API (OpenAI-compatible with token exchange).
    GithubCopilot,
    /// DeepSeek API. Routes through rig-core's dedicated DeepSeek client,
    /// which round-trips `reasoning_content` for thinking-mode models —
    /// the generic OpenAI client strips it. (#3201)
    DeepSeek,
    /// Google Gemini native API. Routes through rig-core's dedicated Gemini
    /// client, which round-trips `thought_signature` on tool calls —
    /// the OpenAI-compat shim strips it. (#3225)
    Gemini,
    /// OpenRouter (multi-model gateway). Routes through rig-core's dedicated
    /// OpenRouter client, which round-trips `reasoning`, `reasoning_details`
    /// (Summary / Encrypted / Text), and per-tool-call signatures —
    /// the generic OpenAI client strips all of them, breaking thinking-mode
    /// tool calling on every reasoning model OpenRouter exposes (Claude with
    /// thinking, OpenAI o-series, DeepSeek-R1, Gemini 2.5+, Qwen QwQ, …).
    OpenRouter,
    /// AWS Bedrock native Converse API (via `aws-sdk-bedrockruntime`).
    /// Reads its config from [`crate::config::LlmConfig::bedrock`].
    /// Feature-gated behind `--features bedrock`.
    Bedrock,
    /// OpenAI Codex Responses API (ChatGPT subscription OAuth).
    /// Reads its config from [`crate::config::LlmConfig::openai_codex`].
    ///
    /// Wire name is `"openai_codex"` (matches the backend identifier
    /// used by `LlmConfig::backend` and the gateway adapter field) —
    /// the snake_case derivation `"open_ai_codex"` is also accepted as
    /// an alias for forward compatibility.
    #[serde(rename = "openai_codex", alias = "open_ai_codex")]
    OpenAiCodex,
    /// Gemini OAuth via Cloud Code API (`generativelanguage.googleapis.com`
    /// or `cloudcode-pa.googleapis.com` depending on model).
    /// Reads its config from [`crate::config::LlmConfig::gemini_oauth`].
    GeminiOauth,
    /// NEAR AI Chat Completions with session-token or API-key auth.
    /// Reads its config from [`crate::config::LlmConfig::nearai`].
    ///
    /// Wire name is `"nearai"` (matches the historical backend
    /// identifier and gateway adapter string) — the snake_case
    /// derivation `"near_ai"` is also accepted as an alias.
    #[serde(rename = "nearai", alias = "near_ai")]
    NearAi,
}

impl ProviderProtocol {
    /// Returns true for protocols whose runtime configuration lives in a
    /// dedicated `LlmConfig` field rather than `LlmConfig::provider`
    /// (`RegistryProviderConfig`).
    ///
    /// Used by the resolver to decide which sub-config to populate, and by
    /// the wizard to recognise non-OpenAI-shape backends without matching
    /// on backend strings.
    pub fn has_dedicated_config(self) -> bool {
        matches!(
            self,
            Self::Bedrock | Self::OpenAiCodex | Self::GeminiOauth | Self::NearAi
        )
    }
}

/// How the setup wizard should collect credentials for this provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SetupHint {
    /// Collect an API key and store it in the encrypted secrets store.
    ApiKey {
        /// Key name in the secrets store (e.g., "llm_groq_api_key").
        secret_name: String,
        /// URL where the user can generate an API key.
        #[serde(default)]
        key_url: Option<String>,
        /// Human-readable name for display in the wizard.
        display_name: String,
        /// Whether this provider supports `/v1/models` listing.
        #[serde(default)]
        can_list_models: bool,
        /// Optional filter for model listing (e.g., "chat").
        #[serde(default)]
        models_filter: Option<String>,
    },
    /// Ollama-style setup: just a base URL, no API key.
    Ollama {
        display_name: String,
        #[serde(default)]
        can_list_models: bool,
    },
    /// Generic OpenAI-compatible: ask for base URL + optional API key.
    OpenAiCompatible {
        secret_name: String,
        display_name: String,
        #[serde(default)]
        can_list_models: bool,
    },
    /// AWS Bedrock setup: prompt for region (default us-east-1), optional
    /// cross-region prefix (us/eu/apac/global), and AWS named profile.
    /// Authentication delegates to the standard AWS credential chain
    /// (env, profile, instance role) — no API key collected.
    AwsCredentials {
        display_name: String,
        /// Whether the wizard should offer the cross-region inference prompt.
        #[serde(default)]
        supports_cross_region: bool,
        /// Whether the wizard should offer the AWS_PROFILE prompt.
        #[serde(default)]
        supports_profile: bool,
    },
    /// OAuth device-code or PKCE flow handled by [`crate::auth::start_login`].
    /// The wizard renders a `WizardAuthPrompt` and resumes after token return.
    OAuthDeviceCode {
        display_name: String,
        /// Identifier for [`crate::auth::AuthBackend`] in the auth service.
        backend: String,
    },
    /// Read credentials from a JSON / token file on disk (e.g. Gemini Cloud
    /// OAuth, where the user logs in once via `gemini auth` and we pick up
    /// `~/.gemini/oauth_creds.json`).
    FileBasedCredentials {
        display_name: String,
        #[serde(default)]
        default_path_hint: Option<String>,
    },
    /// Interactive session-token login (NEAR AI). The wizard delegates to
    /// the auth service for the OAuth-style session flow.
    SessionToken {
        display_name: String,
        /// URL where the user can manually obtain a session token.
        #[serde(default)]
        key_url: Option<String>,
        /// Whether this provider supports `/v1/models` listing.
        /// NEAR AI's `/v1/models` endpoint works with either a session
        /// token or an API key, so the configure UI should expose the
        /// Fetch models button.
        #[serde(default)]
        can_list_models: bool,
    },
}

impl SetupHint {
    pub fn display_name(&self) -> &str {
        match self {
            Self::ApiKey { display_name, .. } => display_name,
            Self::Ollama { display_name, .. } => display_name,
            Self::OpenAiCompatible { display_name, .. } => display_name,
            Self::AwsCredentials { display_name, .. } => display_name,
            Self::OAuthDeviceCode { display_name, .. } => display_name,
            Self::FileBasedCredentials { display_name, .. } => display_name,
            Self::SessionToken { display_name, .. } => display_name,
        }
    }

    pub fn can_list_models(&self) -> bool {
        match self {
            Self::ApiKey {
                can_list_models, ..
            } => *can_list_models,
            Self::Ollama {
                can_list_models, ..
            } => *can_list_models,
            Self::OpenAiCompatible {
                can_list_models, ..
            } => *can_list_models,
            Self::SessionToken {
                can_list_models, ..
            } => *can_list_models,
            Self::AwsCredentials { .. }
            | Self::OAuthDeviceCode { .. }
            | Self::FileBasedCredentials { .. } => false,
        }
    }

    pub fn accepts_api_key(&self) -> bool {
        matches!(self, Self::ApiKey { .. } | Self::OpenAiCompatible { .. })
    }

    pub fn secret_name(&self) -> Option<&str> {
        match self {
            Self::ApiKey { secret_name, .. } => Some(secret_name),
            Self::OpenAiCompatible { secret_name, .. } => Some(secret_name),
            Self::Ollama { .. }
            | Self::AwsCredentials { .. }
            | Self::OAuthDeviceCode { .. }
            | Self::FileBasedCredentials { .. }
            | Self::SessionToken { .. } => None,
        }
    }

    pub fn models_filter(&self) -> Option<&str> {
        match self {
            Self::ApiKey { models_filter, .. } => models_filter.as_deref(),
            _ => None,
        }
    }

    /// Wire-stable snake_case discriminator for this setup hint.
    ///
    /// Matches the `#[serde(tag = "kind", rename_all = "snake_case")]`
    /// representation, so the same string can be used as a typed
    /// identifier in JSON payloads (e.g. the web LLM providers payload's
    /// `credential_kind` field) without going through
    /// `serde_json::to_value`. Useful for callers that need to branch
    /// on which credential flow a backend uses (api_key, session_token,
    /// file_based_credentials, …) so the answer doesn't drift from
    /// what the wizard dispatches on.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ApiKey { .. } => "api_key",
            Self::Ollama { .. } => "ollama",
            Self::OpenAiCompatible { .. } => "open_ai_compatible",
            Self::AwsCredentials { .. } => "aws_credentials",
            Self::OAuthDeviceCode { .. } => "o_auth_device_code",
            Self::FileBasedCredentials { .. } => "file_based_credentials",
            Self::SessionToken { .. } => "session_token",
        }
    }

    /// For [`SetupHint::FileBasedCredentials`], the default path hint
    /// the wizard offers (may contain `~`); `None` for other variants.
    pub fn default_path_hint(&self) -> Option<&str> {
        match self {
            Self::FileBasedCredentials {
                default_path_hint, ..
            } => default_path_hint.as_deref(),
            _ => None,
        }
    }
}

/// Validates unsupported_params during deserialization.
///
/// Only allows: "temperature", "max_tokens", "stop_sequences", "prompt_cache_key".
/// Invalid parameter names cause a deserialization error.
mod unsupported_params_de {
    use crate::provider::UnsupportedParam;
    use serde::{Deserialize, Deserializer};

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let params: Vec<String> = Deserialize::deserialize(deserializer)?;
        for param in &params {
            if !UnsupportedParam::is_valid_name(param) {
                return Err(serde::de::Error::custom(format!(
                    "unsupported parameter name '{}': must be one of: {}",
                    param,
                    UnsupportedParam::VALID_NAMES.join(", ")
                )));
            }
        }
        Ok(params)
    }
}

/// Declarative definition of an LLM provider.
///
/// One JSON object in `providers.json` maps to one `ProviderDefinition`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderDefinition {
    /// Unique identifier used in `LLM_BACKEND` (e.g., "groq", "tinfoil").
    pub id: String,
    /// Alternative names accepted in `LLM_BACKEND` (e.g., ["nvidia_nim", "nim"]).
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Which API protocol to use.
    pub protocol: ProviderProtocol,
    /// Default base URL. `None` means use the rig-core default for the protocol.
    #[serde(default)]
    pub default_base_url: Option<String>,
    /// Env var for base URL override (e.g., "OPENAI_BASE_URL").
    #[serde(default)]
    pub base_url_env: Option<String>,
    /// Whether a base URL is required (for generic openai_compatible).
    #[serde(default)]
    pub base_url_required: bool,
    /// Env var for the API key (e.g., "GROQ_API_KEY").
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Whether an API key is required to use this provider.
    #[serde(default)]
    pub api_key_required: bool,
    /// Env var for the model name (e.g., "GROQ_MODEL").
    pub model_env: String,
    /// Default model if none specified.
    pub default_model: String,
    /// Human-readable one-line description.
    pub description: String,
    /// Env var for extra HTTP headers (format: `Key:Value,Key2:Value2`).
    #[serde(default)]
    pub extra_headers_env: Option<String>,
    /// Setup wizard hints.
    #[serde(default)]
    pub setup: Option<SetupHint>,
    /// Parameter names that this provider does not support (e.g., `["temperature"]`).
    /// Supported keys: `"temperature"`, `"max_tokens"`, `"stop_sequences"`, `"prompt_cache_key"`.
    /// Listed parameters are stripped from requests before sending to avoid 400 errors.
    /// Invalid parameter names cause a deserialization error.
    #[serde(default, deserialize_with = "unsupported_params_de::deserialize")]
    pub unsupported_params: Vec<String>,
}

/// Registry of known LLM providers.
///
/// Built from compiled-in `providers.json` plus optional user overrides
/// from `~/.ironclaw/providers.json`.
pub struct ProviderRegistry {
    providers: Vec<ProviderDefinition>,
    /// Lowercase id/alias → index into `providers`.
    lookup: HashMap<String, usize>,
}

fn builtin_provider_definitions() -> Vec<ProviderDefinition> {
    serde_json::from_str(include_str!("../assets/providers.json"))
        .expect("built-in providers.json must be valid JSON") // safety: compile-time embedded file
}

impl ProviderRegistry {
    /// Build a registry from a list of provider definitions.
    ///
    /// Later entries with duplicate IDs/aliases override earlier ones.
    pub fn new(providers: Vec<ProviderDefinition>) -> Self {
        let mut lookup = HashMap::new();
        for (idx, def) in providers.iter().enumerate() {
            lookup.insert(def.id.to_lowercase(), idx);
            for alias in &def.aliases {
                lookup.insert(alias.to_lowercase(), idx);
            }
        }
        Self { providers, lookup }
    }

    /// Load the default registry: built-in providers + user overrides
    /// from `~/.ironclaw/providers.json` (v1's canonical location).
    ///
    /// Equivalent to `load_from_path(user_providers_path())`. Kept as
    /// the v1-default entry point so existing callers don't have to
    /// thread a path through.
    pub fn load() -> Self {
        Self::load_from_path(user_providers_path().as_deref())
    }

    /// Load the registry with a caller-supplied user-overlay path.
    ///
    /// Built-in providers are always loaded from the compiled-in
    /// `providers.json`. If `user_path` is `Some` and the file exists
    /// it is parsed and appended; later entries override earlier ones
    /// by id/alias. If parsing fails the file is skipped with a
    /// `tracing::warn`, preserving the v1 fail-open-with-log behavior
    /// so a malformed user file never breaks boot.
    ///
    /// Reborn's standalone composition root supplies
    /// `$IRONCLAW_REBORN_HOME/providers.json` here so the two binaries
    /// (v1 and Reborn-standalone) can have independent user catalogs
    /// without colliding on `~/.ironclaw/providers.json`.
    pub fn load_from_path(user_path: Option<&std::path::Path>) -> Self {
        match Self::try_load_from_path(user_path) {
            Ok(registry) => registry,
            Err(error) => {
                tracing::warn!(
                    path = %error.overlay_path(),
                    error = %error,
                    "Failed to load user providers.json, skipping"
                );
                Self::new(builtin_provider_definitions())
            }
        }
    }

    /// Load the registry with a caller-supplied user-overlay path,
    /// failing if the explicit overlay exists but cannot be read/parsed.
    ///
    /// Reborn uses this because operator boot config is fail-closed: if an
    /// explicit `$IRONCLAW_REBORN_HOME/providers.json` is present, a syntax
    /// error must not silently fall back to compiled-in defaults.
    pub fn try_load_from_path(
        user_path: Option<&std::path::Path>,
    ) -> Result<Self, ProviderRegistryLoadError> {
        let mut all = builtin_provider_definitions();

        if let Some(user_path) = user_path {
            let contents = match std::fs::read_to_string(user_path) {
                Ok(contents) => Some(contents),
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => None,
                Err(source) => {
                    return Err(ProviderRegistryLoadError::Read {
                        path: user_path.display().to_string(),
                        source,
                    });
                }
            };
            if let Some(contents) = contents {
                let user_defs = serde_json::from_str::<Vec<ProviderDefinition>>(&contents)
                    .map_err(|source| ProviderRegistryLoadError::Parse {
                        path: user_path.display().to_string(),
                        source,
                    })?;
                tracing::info!(
                    count = user_defs.len(),
                    path = %user_path.display(),
                    "Loaded user provider definitions"
                );
                all.extend(user_defs);
            }
        }

        Ok(Self::new(all))
    }

    /// Look up a provider by ID or alias (case-insensitive).
    pub fn find(&self, id: &str) -> Option<&ProviderDefinition> {
        self.lookup
            .get(&id.to_lowercase())
            .map(|&idx| &self.providers[idx])
    }

    /// All registered providers (built-in + user).
    pub fn all(&self) -> &[ProviderDefinition] {
        &self.providers
    }

    /// Providers that should appear in the setup wizard's selection menu.
    ///
    /// Returns all providers that have a `setup` hint, in registry order.
    /// NearAI is not in the registry (handled specially) so it won't appear here.
    pub fn selectable(&self) -> Vec<&ProviderDefinition> {
        // Deduplicate: only keep the last definition for each ID
        let mut seen = HashMap::new();
        for def in &self.providers {
            seen.insert(def.id.as_str(), def);
        }
        // Preserve order of first appearance, but use the last (overridden)
        // definition for each ID. A user override that adds `setup` to a
        // provider that previously lacked it will be included correctly.
        let mut result = Vec::new();
        let mut emitted = std::collections::HashSet::new();
        for def in &self.providers {
            if emitted.insert(def.id.as_str()) {
                let final_def = seen[def.id.as_str()];
                if final_def.setup.is_some() {
                    result.push(final_def);
                }
            }
        }
        result
    }

    /// Check whether a backend string is a known provider.
    ///
    /// Includes both OpenAI-shape registry providers and the dedicated
    /// backends (NearAI, Bedrock, OpenAI Codex, Gemini OAuth) whose
    /// protocol returns `has_dedicated_config() == true`.
    pub fn is_known(&self, backend: &str) -> bool {
        self.find(backend).is_some()
    }

    /// Get the model env var for a backend string.
    ///
    /// Returns the registry provider's `model_env`, or `"LLM_MODEL"` for
    /// unknown backends (the generic openai-compatible fallback path).
    pub fn model_env_var(&self, backend: &str) -> &str {
        self.find(backend)
            .map(|def| def.model_env.as_str())
            .unwrap_or("LLM_MODEL")
    }
}

fn user_providers_path() -> Option<std::path::PathBuf> {
    Some(ironclaw_common::paths::ironclaw_base_dir().join("providers.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_registry_load_error_exposes_overlay_path() {
        let error = ProviderRegistryLoadError::Read {
            path: "/tmp/providers.json".to_string(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        };
        assert_eq!(error.overlay_path(), "/tmp/providers.json");
    }

    #[test]
    fn test_builtin_registry_loads() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        assert!(
            registry.all().len() >= 5,
            "should have at least 5 built-in providers"
        );
    }

    #[test]
    fn test_find_by_id() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        let openai = registry.find("openai").expect("openai should exist");
        assert_eq!(openai.id, "openai");
        assert_eq!(openai.protocol, ProviderProtocol::OpenAiCompletions);
    }

    #[test]
    fn test_find_by_alias() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        let openai = registry
            .find("open_ai")
            .expect("alias open_ai should resolve");
        assert_eq!(openai.id, "openai");
    }

    #[test]
    fn test_find_case_insensitive() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        assert!(registry.find("OpenAI").is_some());
        assert!(registry.find("GROQ").is_some());
        assert!(registry.find("Tinfoil").is_some());
    }

    #[test]
    fn test_find_unknown_returns_none() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        assert!(registry.find("nonexistent_provider").is_none());
    }

    #[test]
    fn test_selectable_has_setup_hints() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        let selectable = registry.selectable();
        assert!(!selectable.is_empty());
        for def in &selectable {
            assert!(
                def.setup.is_some(),
                "selectable provider {} must have setup hint",
                def.id
            );
        }
    }

    #[test]
    fn rejects_unknown_provider_fields() {
        // Compose the secret-shaped fixture at runtime so GitHub push
        // protection does not flag a direct source literal.
        let pasted_secret = format!("{}{}", "s", "k-proj-1234567890abcdef1234567890");
        let with_inline_secret_field = format!(
            r#"[
            {{
                "id": "custom",
                "protocol": "open_ai_completions",
                "default_base_url": "https://example.test/v1",
                "api_key": "{pasted_secret}",
                "api_key_env": "CUSTOM_API_KEY",
                "api_key_required": true,
                "model_env": "CUSTOM_MODEL",
                "default_model": "custom-model",
                "description": "Custom provider"
            }}
        ]"#
        );

        let err = serde_json::from_str::<Vec<ProviderDefinition>>(&with_inline_secret_field)
            .expect_err("unknown provider catalog fields must fail closed");
        assert!(
            err.to_string().contains("unknown field `api_key`"),
            "unexpected parse error: {err}"
        );
    }

    #[test]
    fn test_user_override_wins() {
        let builtins: Vec<ProviderDefinition> =
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap();
        let mut all = builtins;
        // Simulate user overriding tinfoil with a different default model
        all.push(ProviderDefinition {
            id: "tinfoil".to_string(),
            aliases: vec![],
            protocol: ProviderProtocol::OpenAiCompletions,
            default_base_url: Some("https://custom.tinfoil.example/v1".to_string()),
            base_url_env: None,
            base_url_required: false,
            api_key_env: Some("TINFOIL_API_KEY".to_string()),
            api_key_required: true,
            model_env: "TINFOIL_MODEL".to_string(),
            default_model: "custom-model".to_string(),
            description: "Custom tinfoil".to_string(),
            extra_headers_env: None,
            setup: None,
            unsupported_params: vec![],
        });
        let registry = ProviderRegistry::new(all);
        let tf = registry.find("tinfoil").expect("tinfoil should exist");
        assert_eq!(tf.default_model, "custom-model", "user override should win");
    }

    #[test]
    fn minimax_setup_exposes_model_discovery() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        let minimax = registry.find("minimax").expect("built-in MiniMax provider");
        assert!(
            minimax
                .setup
                .as_ref()
                .is_some_and(SetupHint::can_list_models)
        );
    }

    /// Regression for nearai/ironclaw#3734: NEAR AI is a dual-auth
    /// (session token + API key) provider whose `/v1/models` endpoint
    /// accepts either credential. Its `SetupHint::SessionToken` entry
    /// in `providers.json` must carry `can_list_models: true` so the
    /// configure UI exposes the "Fetch available models" button. Layer
    /// C (PR #3416) silently lost this when NEAR AI moved into the
    /// generic registry path because `SessionToken` did not yet expose
    /// the `can_list_models` field.
    #[test]
    fn test_nearai_setup_hint_can_list_models() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        let def = registry.find("nearai").expect("nearai should exist");
        let setup = def
            .setup
            .as_ref()
            .expect("nearai must carry a SetupHint after Layer C");
        assert!(
            matches!(setup, SetupHint::SessionToken { .. }),
            "nearai setup hint must remain SessionToken"
        );
        assert!(
            setup.can_list_models(),
            "nearai setup must report can_list_models=true so the \
             configure UI shows the Fetch models button (issue #3734)",
        );
    }

    /// SessionToken's `can_list_models` field has to be honoured by the
    /// `SetupHint::can_list_models()` accessor — the handler reads
    /// through that method, not the field directly.
    #[test]
    fn test_session_token_can_list_models_accessor() {
        let with = SetupHint::SessionToken {
            display_name: "T".into(),
            key_url: None,
            can_list_models: true,
        };
        assert!(with.can_list_models());

        let without = SetupHint::SessionToken {
            display_name: "T".into(),
            key_url: None,
            can_list_models: false,
        };
        assert!(!without.can_list_models());
    }

    #[test]
    fn setup_hint_accepts_api_key_marks_key_based_flows() {
        let api_key = SetupHint::ApiKey {
            secret_name: "llm_test_api_key".to_string(),
            key_url: None,
            display_name: "API Key".to_string(),
            can_list_models: false,
            models_filter: None,
        };
        let compatible = SetupHint::OpenAiCompatible {
            secret_name: "llm_compatible_api_key".to_string(),
            display_name: "Compatible".to_string(),
            can_list_models: false,
        };
        let session = SetupHint::SessionToken {
            display_name: "Session".to_string(),
            key_url: None,
            can_list_models: false,
        };

        assert!(api_key.accepts_api_key());
        assert!(compatible.accepts_api_key());
        assert!(!session.accepts_api_key());
    }

    #[test]
    fn test_model_env_var_nearai() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        assert_eq!(registry.model_env_var("nearai"), "NEARAI_MODEL");
        assert_eq!(registry.model_env_var("near_ai"), "NEARAI_MODEL");
    }

    #[test]
    fn test_model_env_var_registry_provider() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        assert_eq!(registry.model_env_var("groq"), "GROQ_MODEL");
        assert_eq!(registry.model_env_var("tinfoil"), "TINFOIL_MODEL");
        assert_eq!(registry.model_env_var("openai"), "OPENAI_MODEL");
    }

    #[test]
    fn test_model_env_var_unknown_fallback() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        assert_eq!(registry.model_env_var("nonexistent"), "LLM_MODEL");
    }

    #[test]
    fn test_is_known() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        assert!(registry.is_known("nearai"));
        assert!(registry.is_known("openai"));
        assert!(registry.is_known("groq"));
        assert!(!registry.is_known("nonexistent"));
    }

    #[test]
    fn test_all_providers_have_required_fields() {
        let providers: Vec<ProviderDefinition> =
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap();
        for def in &providers {
            assert!(!def.id.is_empty(), "provider must have an id");
            assert!(!def.model_env.is_empty(), "{}: model_env required", def.id);
            assert!(
                !def.default_model.is_empty(),
                "{}: default_model required",
                def.id
            );
            assert!(
                !def.description.is_empty(),
                "{}: description required",
                def.id
            );
        }
    }

    /// Regression for #3201 / #3225 and the OpenRouter generalisation:
    /// providers whose APIs return reasoning artifacts (DeepSeek's
    /// `reasoning_content`, Gemini's `thought_signature`, OpenRouter's
    /// `reasoning_details` + signatures) must NOT use the generic
    /// `OpenAiCompletions` protocol. The OpenAI-compat path goes through
    /// rig-core's OpenAI client, which strips those fields, breaking
    /// multi-turn tool calling for every thinking-mode model these
    /// providers expose. They must route through the dedicated rig-core
    /// clients which round-trip the artifacts on the next request.
    #[test]
    fn reasoning_aware_providers_use_dedicated_protocol_not_openai_compat() {
        let providers: Vec<ProviderDefinition> =
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap();
        let by_id = |id: &str| providers.iter().find(|p| p.id == id).cloned();

        let deepseek = by_id("deepseek").expect("deepseek entry must exist");
        assert_eq!(
            deepseek.protocol,
            ProviderProtocol::DeepSeek,
            "deepseek must use DeepSeek protocol — OpenAiCompletions strips \
             reasoning_content and breaks thinking-mode tool calling (#3201)",
        );

        let gemini = by_id("gemini").expect("gemini entry must exist");
        assert_eq!(
            gemini.protocol,
            ProviderProtocol::Gemini,
            "gemini must use Gemini protocol — OpenAiCompletions strips \
             thought_signature and breaks tool calling on thinking models (#3225)",
        );

        let openrouter = by_id("openrouter").expect("openrouter entry must exist");
        assert_eq!(
            openrouter.protocol,
            ProviderProtocol::OpenRouter,
            "openrouter must use OpenRouter protocol — OpenAiCompletions \
             strips reasoning_details and tool-call signatures, breaking \
             every thinking-mode model OpenRouter exposes (Claude with \
             thinking, OpenAI o-series, DeepSeek-R1, Gemini 2.5+, Qwen QwQ)",
        );
    }

    #[test]
    fn test_openai_compatible_providers_have_base_url() {
        let providers: Vec<ProviderDefinition> =
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap();
        for def in &providers {
            if def.protocol == ProviderProtocol::OpenAiCompletions
                && def.id != "openai"
                && def.id != "openai_compatible"
                && def.id != "bedrock"
                && def.id != "cloudflare"
            {
                assert!(
                    def.default_base_url.is_some(),
                    "{}: OpenAI-completions provider should have a default_base_url",
                    def.id
                );
            }
        }
    }

    #[test]
    fn test_models_filter_accessor() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );
        // Groq has models_filter: "chat"
        let groq = registry.find("groq").expect("groq should exist");
        let filter = groq
            .setup
            .as_ref()
            .and_then(|s| s.models_filter())
            .expect("groq should have models_filter");
        assert_eq!(filter, "chat");

        // OpenAI has no models_filter
        let openai = registry.find("openai").expect("openai should exist");
        assert!(
            openai
                .setup
                .as_ref()
                .and_then(|s| s.models_filter())
                .is_none(),
            "openai should not have models_filter"
        );

        // Ollama setup hint variant should return None
        let ollama = registry.find("ollama").expect("ollama should exist");
        assert!(
            ollama
                .setup
                .as_ref()
                .and_then(|s| s.models_filter())
                .is_none(),
            "ollama should not have models_filter"
        );
    }

    #[test]
    fn test_selectable_user_override_adds_setup() {
        // A built-in provider without setup hint should NOT appear in selectable().
        // But if a user override adds a setup hint, it SHOULD appear.
        let mut providers: Vec<ProviderDefinition> = vec![ProviderDefinition {
            id: "custom".to_string(),
            aliases: vec![],
            protocol: ProviderProtocol::OpenAiCompletions,
            default_base_url: Some("http://localhost/v1".to_string()),
            base_url_env: None,
            base_url_required: false,
            api_key_env: None,
            api_key_required: false,
            model_env: "CUSTOM_MODEL".to_string(),
            default_model: "m1".to_string(),
            description: "No setup".to_string(),
            extra_headers_env: None,
            setup: None, // no setup hint
            unsupported_params: vec![],
        }];

        let registry = ProviderRegistry::new(providers.clone());
        assert!(
            registry.selectable().is_empty(),
            "provider without setup should not be selectable"
        );

        // User override adds a setup hint
        providers.push(ProviderDefinition {
            id: "custom".to_string(),
            aliases: vec![],
            protocol: ProviderProtocol::OpenAiCompletions,
            default_base_url: Some("http://localhost/v1".to_string()),
            base_url_env: None,
            base_url_required: false,
            api_key_env: Some("CUSTOM_API_KEY".to_string()),
            api_key_required: true,
            model_env: "CUSTOM_MODEL".to_string(),
            default_model: "m1".to_string(),
            description: "Now with setup".to_string(),
            extra_headers_env: None,
            setup: Some(SetupHint::ApiKey {
                secret_name: "llm_custom_api_key".to_string(),
                key_url: None,
                display_name: "Custom".to_string(),
                can_list_models: false,
                models_filter: None,
            }),
            unsupported_params: vec![],
        });

        let registry = ProviderRegistry::new(providers);
        let selectable = registry.selectable();
        assert_eq!(
            selectable.len(),
            1,
            "user override with setup should appear"
        );
        assert_eq!(selectable[0].id, "custom");
        assert_eq!(
            selectable[0].description, "Now with setup",
            "should use the overridden definition"
        );
    }

    #[test]
    fn test_selectable_user_override_removes_setup() {
        // If a built-in has setup but user override removes it, it should
        // NOT appear in selectable().
        let providers = vec![
            ProviderDefinition {
                id: "provider_a".to_string(),
                aliases: vec![],
                protocol: ProviderProtocol::OpenAiCompletions,
                default_base_url: Some("http://a/v1".to_string()),
                base_url_env: None,
                base_url_required: false,
                api_key_env: Some("A_KEY".to_string()),
                api_key_required: true,
                model_env: "A_MODEL".to_string(),
                default_model: "m1".to_string(),
                description: "Has setup".to_string(),
                extra_headers_env: None,
                setup: Some(SetupHint::ApiKey {
                    secret_name: "a".to_string(),
                    key_url: None,
                    display_name: "A".to_string(),
                    can_list_models: false,
                    models_filter: None,
                }),
                unsupported_params: vec![],
            },
            // User override removes setup
            ProviderDefinition {
                id: "provider_a".to_string(),
                aliases: vec![],
                protocol: ProviderProtocol::OpenAiCompletions,
                default_base_url: Some("http://a/v1".to_string()),
                base_url_env: None,
                base_url_required: false,
                api_key_env: Some("A_KEY".to_string()),
                api_key_required: false,
                model_env: "A_MODEL".to_string(),
                default_model: "m1".to_string(),
                description: "No setup now".to_string(),
                extra_headers_env: None,
                setup: None,
                unsupported_params: vec![],
            },
        ];

        let registry = ProviderRegistry::new(providers);
        assert!(
            registry.selectable().is_empty(),
            "user override removing setup should exclude from selectable"
        );
        // But find() should still work (uses the override)
        let def = registry
            .find("provider_a")
            .expect("should still be findable");
        assert_eq!(def.description, "No setup now");
    }

    #[test]
    fn test_selectable_preserves_order_with_dedup() {
        // If providers A, B, C are defined, and a user override for B comes
        // later, selectable() should return A, B, C (not A, C, B).
        let providers = vec![
            ProviderDefinition {
                id: "aaa".to_string(),
                aliases: vec![],
                protocol: ProviderProtocol::OpenAiCompletions,
                default_base_url: Some("http://a/v1".to_string()),
                base_url_env: None,
                base_url_required: false,
                api_key_env: None,
                api_key_required: false,
                model_env: "A".to_string(),
                default_model: "m".to_string(),
                description: "A".to_string(),
                extra_headers_env: None,
                setup: Some(SetupHint::Ollama {
                    display_name: "A".to_string(),
                    can_list_models: false,
                }),
                unsupported_params: vec![],
            },
            ProviderDefinition {
                id: "bbb".to_string(),
                aliases: vec![],
                protocol: ProviderProtocol::OpenAiCompletions,
                default_base_url: Some("http://b/v1".to_string()),
                base_url_env: None,
                base_url_required: false,
                api_key_env: None,
                api_key_required: false,
                model_env: "B".to_string(),
                default_model: "m".to_string(),
                description: "B-original".to_string(),
                extra_headers_env: None,
                setup: Some(SetupHint::Ollama {
                    display_name: "B".to_string(),
                    can_list_models: false,
                }),
                unsupported_params: vec![],
            },
            ProviderDefinition {
                id: "ccc".to_string(),
                aliases: vec![],
                protocol: ProviderProtocol::OpenAiCompletions,
                default_base_url: Some("http://c/v1".to_string()),
                base_url_env: None,
                base_url_required: false,
                api_key_env: None,
                api_key_required: false,
                model_env: "C".to_string(),
                default_model: "m".to_string(),
                description: "C".to_string(),
                extra_headers_env: None,
                setup: Some(SetupHint::Ollama {
                    display_name: "C".to_string(),
                    can_list_models: false,
                }),
                unsupported_params: vec![],
            },
            // User override for B
            ProviderDefinition {
                id: "bbb".to_string(),
                aliases: vec![],
                protocol: ProviderProtocol::OpenAiCompletions,
                default_base_url: Some("http://b-new/v1".to_string()),
                base_url_env: None,
                base_url_required: false,
                api_key_env: None,
                api_key_required: false,
                model_env: "B".to_string(),
                default_model: "m".to_string(),
                description: "B-override".to_string(),
                extra_headers_env: None,
                setup: Some(SetupHint::Ollama {
                    display_name: "B".to_string(),
                    can_list_models: false,
                }),
                unsupported_params: vec![],
            },
        ];

        let registry = ProviderRegistry::new(providers);
        let selectable = registry.selectable();
        let ids: Vec<&str> = selectable.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec!["aaa", "bbb", "ccc"], "order should be preserved");
        assert_eq!(
            selectable[1].description, "B-override",
            "should use the overridden definition"
        );
    }

    #[test]
    fn test_unsupported_params_deserialized() {
        let providers: Vec<ProviderDefinition> =
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap();

        // Tinfoil should have temperature in unsupported_params
        let tinfoil = providers.iter().find(|p| p.id == "tinfoil").unwrap();
        assert!(
            tinfoil
                .unsupported_params
                .contains(&"temperature".to_string()),
            "tinfoil should have 'temperature' in unsupported_params"
        );

        // OpenAI should also have temperature in unsupported_params
        let openai = providers.iter().find(|p| p.id == "openai").unwrap();
        assert!(
            openai
                .unsupported_params
                .contains(&"temperature".to_string()),
            "openai should have 'temperature' in unsupported_params"
        );

        // Groq caching is automatic; its Chat Completions schema does not
        // accept OpenAI's explicit prompt_cache_key extension.
        let groq = providers.iter().find(|p| p.id == "groq").unwrap();
        assert!(
            groq.unsupported_params
                .contains(&"prompt_cache_key".to_string()),
            "groq should disable the unsupported prompt_cache_key extension"
        );

        // All entries should only contain valid param names
        // (Invalid names should be rejected at deserialization time)
        for def in &providers {
            for param in &def.unsupported_params {
                assert!(
                    !param.is_empty(),
                    "{}: unsupported_params contains empty string",
                    def.id
                );
                assert!(
                    crate::provider::UnsupportedParam::is_valid_name(param),
                    "{}: unsupported_params contains invalid parameter '{}'",
                    def.id,
                    param
                );
            }
        }
    }

    /// The dedicated-config backends (nearai/bedrock/codex/gemini_oauth)
    /// must be in the registry so:
    ///   - `is_known()` returns true (no string-list duplication elsewhere),
    ///   - `find()` resolves their aliases,
    ///   - `model_env_var()` returns the right env var,
    ///   - their protocol's `has_dedicated_config()` returns true (so the
    ///     OpenAI-shape resolver skips them),
    ///   - they appear in `selectable()` with the `SetupHint` variant the
    ///     wizard dispatches on (Layer C).
    #[test]
    fn dedicated_config_backends_are_in_registry_and_selectable() {
        let registry = ProviderRegistry::new(
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap(),
        );

        for (id, expected_protocol, alias_to_check, model_env, expected_hint) in [
            (
                "nearai",
                ProviderProtocol::NearAi,
                "near",
                "NEARAI_MODEL",
                "session_token",
            ),
            (
                "bedrock",
                ProviderProtocol::Bedrock,
                "aws_bedrock",
                "BEDROCK_MODEL",
                "aws_credentials",
            ),
            (
                "openai_codex",
                ProviderProtocol::OpenAiCodex,
                "codex",
                "OPENAI_CODEX_MODEL",
                "o_auth_device_code", // SetupHint kind, not protocol name
            ),
            (
                "gemini_oauth",
                ProviderProtocol::GeminiOauth,
                "gemini-oauth",
                "GEMINI_MODEL",
                "file_based_credentials",
            ),
        ] {
            assert!(registry.is_known(id), "{id} should be is_known");
            assert!(
                registry.is_known(alias_to_check),
                "alias '{alias_to_check}' should resolve to {id}",
            );
            let def = registry
                .find(id)
                .unwrap_or_else(|| panic!("{id} not found"));
            assert_eq!(def.protocol, expected_protocol);
            assert!(
                def.protocol.has_dedicated_config(),
                "{id} protocol must report has_dedicated_config()"
            );
            assert_eq!(registry.model_env_var(id), model_env);
            let setup = def
                .setup
                .as_ref()
                .unwrap_or_else(|| panic!("{id} must carry a SetupHint after Layer C"));
            let actual_hint = match setup {
                SetupHint::ApiKey { .. } => "api_key",
                SetupHint::Ollama { .. } => "ollama",
                SetupHint::OpenAiCompatible { .. } => "open_ai_compatible",
                SetupHint::AwsCredentials { .. } => "aws_credentials",
                SetupHint::OAuthDeviceCode { .. } => "o_auth_device_code",
                SetupHint::FileBasedCredentials { .. } => "file_based_credentials",
                SetupHint::SessionToken { .. } => "session_token",
            };
            assert_eq!(
                actual_hint, expected_hint,
                "{id} must use the {expected_hint} setup hint"
            );
        }

        // The four dedicated-config backends now appear in `selectable()`
        // and the wizard menu can iterate it without manual additions.
        let selectable_ids: Vec<&str> = registry
            .selectable()
            .iter()
            .map(|d| d.id.as_str())
            .collect();
        for id in ["nearai", "bedrock", "openai_codex", "gemini_oauth"] {
            assert!(
                selectable_ids.contains(&id),
                "{id} must appear in selectable() after Layer C"
            );
        }
    }

    /// `"prompt_cache_key"` is the kill switch for the OpenAI-compatible
    /// prompt-cache-key extension (chat-completions rig adapter, NEAR AI,
    /// GitHub Copilot) — it must deserialize as a valid `unsupported_params`
    /// entry, and an unrelated bogus name must still be rejected.
    #[test]
    fn test_unsupported_params_accepts_prompt_cache_key() {
        let valid_json = r#"[{
            "id": "test",
            "protocol": "open_ai_completions",
            "model_env": "TEST_MODEL",
            "default_model": "test-model",
            "description": "Test provider",
            "unsupported_params": ["prompt_cache_key"]
        }]"#;

        let providers: Vec<ProviderDefinition> =
            serde_json::from_str(valid_json).expect("prompt_cache_key must deserialize");
        assert_eq!(
            providers[0].unsupported_params,
            vec!["prompt_cache_key".to_string()]
        );

        let invalid_json = r#"[{
            "id": "test",
            "protocol": "open_ai_completions",
            "model_env": "TEST_MODEL",
            "default_model": "test-model",
            "description": "Test provider",
            "unsupported_params": ["prompt_cache_keyyy"]
        }]"#;
        let result: Result<Vec<ProviderDefinition>, _> = serde_json::from_str(invalid_json);
        assert!(
            result.is_err(),
            "a bogus parameter name must still be rejected"
        );
    }

    #[test]
    fn test_unsupported_params_validation_rejects_invalid() {
        // Invalid parameter names should cause deserialization error
        let invalid_json = r#"[{
            "id": "test",
            "protocol": "open_ai_completions",
            "model_env": "TEST_MODEL",
            "default_model": "test-model",
            "description": "Test provider",
            "unsupported_params": ["temperrature"]
        }]"#;

        let result: Result<Vec<ProviderDefinition>, _> = serde_json::from_str(invalid_json);
        assert!(
            result.is_err(),
            "should reject invalid parameter name 'temperrature'"
        );
        assert!(
            result.err().unwrap().to_string().contains("temperrature"),
            "error message should mention the invalid parameter"
        );
    }

    #[test]
    fn test_all_builtin_api_key_providers_have_api_key_env() {
        // Every built-in provider with SetupHint::ApiKey must have api_key_env
        // set, otherwise inject_llm_keys_from_secrets can't map the secret.
        let providers: Vec<ProviderDefinition> =
            serde_json::from_str(include_str!("../assets/providers.json")).unwrap();
        for def in &providers {
            if let Some(SetupHint::ApiKey { .. }) = &def.setup {
                assert!(
                    def.api_key_env.is_some(),
                    "{}: ApiKey setup hint requires api_key_env to be set",
                    def.id
                );
            }
        }
    }
}
