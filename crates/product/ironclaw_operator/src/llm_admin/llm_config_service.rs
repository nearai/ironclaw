// arch-exempt: large_file, mechanical §4.3 secret-store swap only (SecretStore -> SecretStore::ephemeral), plan #6168
//! Composition-side implementation of the WebChat v2 LLM-config port.
//!
//! Ties together the read/set-active surface ([`RebornProviderAdmin`]), the
//! custom-provider overlay writer ([`ProviderRepo`]), the operator-scoped key
//! store ([`LlmKeyStore`]), and the live provider-reload seam
//! ([`LlmReloadTrigger`]). Everything the webui2 Inference tab needs lands here;
//! the product service stays a thin, sanitized pass-through.
//!
//! Persistence is operator-wide and split across three surfaces, mirroring how
//! reborn already resolves an LLM at boot:
//! - custom provider definitions  → `$IRONCLAW_REBORN_HOME/providers.json`
//! - active provider + model      → `config.toml [llm.default]`
//! - API-key **values**           → scoped secret store (never the file)
//!
//! After a successful write the running provider's inner backend is hot-swapped
//! via the reload trigger. The on-disk files are the source of truth: if reload
//! fails the change is still persisted and applies on the next restart, so the
//! operator is never left with a silently-dropped edit (the failure is logged).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ironclaw_config::{LlmSlotSelection, RebornBootConfig};
use ironclaw_llm::models::{DiscoveredModel, ModelModality};
use ironclaw_llm::registry::{ProviderDefinition, ProviderProtocol, ProviderRegistry};
use ironclaw_llm::{
    NearWalletSignedMessage, OpenAiCodexConfig, OpenAiCodexSessionManager, default_nearai_base_url,
};
use ironclaw_product_contracts::operator_llm::{
    CodexLoginStart, LlmActiveSelection, LlmConfigService, LlmConfigServiceError,
    LlmConfigSnapshot, LlmModelCatalogEntry, LlmModelModality, LlmModelsResult, LlmProbeRequest,
    LlmProbeResult, LlmProviderView, MODEL_SELECTION_POLICY_MAX_BYTES, ModelSelectionPolicy,
    ModelSelectionPolicyStore, ModelSelectionPolicyStoreError, ModelSelectionPolicyUpdateMode,
    NearAiLoginRequest, NearAiLoginStart, NearAiWalletLoginRequest, NearAiWalletLoginResult,
    SetActiveLlmRequest, SetUserModelPolicyRequest, SetUserModelPreferenceRequest,
    UpsertLlmProviderRequest, UserModelCatalog, UserModelPreference, UserModelPreferenceStore,
    UserModelPreferenceStoreError,
};
use ironclaw_product_contracts::surface::ProductSurfaceCaller;
use secrecy::{ExposeSecret as _, SecretString};

use crate::llm_admin::llm_catalog::{apply_stored_api_key, resolve_against_registry};
use crate::llm_admin::{LlmKeyStore, ProviderRepo, RebornProviderAdmin};

const NEARAI_LOGIN_STATE_TTL: Duration = Duration::from_secs(15 * 60);
const CODEX_LOGIN_ATTEMPT_TTL: Duration = Duration::from_secs(15 * 60);
/// Bounds memory if callers mint NEAR AI login redirects but never complete
/// them; mirrors `LoginTicketStore::MAX_TICKETS` in
/// `ironclaw_webui::cli_token_login`.
const MAX_NEARAI_LOGIN_STATES: usize = 1024;
const USER_MODEL_POLICY_MAX_MODELS: usize = 128;
const USER_MODEL_ID_MAX_BYTES: usize = 256;

/// In-memory CSRF state for NEAR AI browser redirects. The login start endpoint
/// issues a state token, and the public callback must consume it before any
/// operator-wide credential write happens.
#[derive(Debug, Default)]
pub struct NearAiLoginStateStore {
    states: tokio::sync::Mutex<HashMap<String, Instant>>,
}

impl NearAiLoginStateStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn issue(&self) -> String {
        let state = uuid::Uuid::new_v4().to_string();
        let mut states = self.states.lock().await;
        prune_expired(&mut states, Instant::now());
        if states.len() >= MAX_NEARAI_LOGIN_STATES
            && let Some(oldest) = states
                .iter()
                .min_by_key(|(_, expires_at)| **expires_at)
                .map(|(key, _)| key.clone())
        {
            states.remove(&oldest);
        }
        states.insert(state.clone(), Instant::now() + NEARAI_LOGIN_STATE_TTL);
        state
    }

    pub(crate) async fn consume(&self, state: &str) -> bool {
        let mut states = self.states.lock().await;
        let now = Instant::now();
        prune_expired(&mut states, now);
        states
            .remove(state)
            .is_some_and(|expires_at| expires_at > now)
    }
}

/// `user_code`/`verification_uri` are `None` while a reservation is
/// in-flight (see [`reserve_codex_login_slot`]) and `Some` once the device
/// code has been minted.
#[derive(Debug, Clone)]
struct CodexLoginAttempt {
    id: uuid::Uuid,
    user_code: Option<String>,
    verification_uri: Option<String>,
    expires_at: Instant,
}

/// Outcome of reserving the codex-login slot for a key.
enum CodexLoginReserveOutcome {
    /// A device code was already minted for this key; return it.
    Ready(CodexLoginStart),
    /// A device-code request for this key is already in flight.
    InFlight,
    /// No attempt existed for this key; the caller now owns a placeholder
    /// reservation (inserted under the same lock) and must request a device
    /// code, then finalize or remove it.
    Reserved,
}

/// Checks/reserves the codex-login slot for `key` under the map lock held
/// by the caller. A placeholder (`user_code: None`) is inserted before the
/// lock is released so a concurrent caller for the same key sees it and
/// does not also request a device code from OpenAI (each request is a
/// distinct, differently-coded grant — two in flight for one login attempt
/// would leave the tracked attempt id pointing at whichever finalized last,
/// orphaning the other flow even if the user completes it).
fn reserve_codex_login_slot(
    attempts: &mut HashMap<String, CodexLoginAttempt>,
    key: &str,
    attempt_id: uuid::Uuid,
    now: Instant,
) -> CodexLoginReserveOutcome {
    attempts.retain(|_, attempt| attempt.expires_at > now);
    if let Some(attempt) = attempts.get(key) {
        return match (&attempt.user_code, &attempt.verification_uri) {
            (Some(user_code), Some(verification_uri)) => {
                CodexLoginReserveOutcome::Ready(CodexLoginStart {
                    user_code: user_code.clone(),
                    verification_uri: verification_uri.clone(),
                })
            }
            _ => CodexLoginReserveOutcome::InFlight,
        };
    }
    attempts.insert(
        key.to_string(),
        CodexLoginAttempt {
            id: attempt_id,
            user_code: None,
            verification_uri: None,
            expires_at: now + CODEX_LOGIN_ATTEMPT_TTL,
        },
    );
    CodexLoginReserveOutcome::Reserved
}

/// Finalizes a codex-login reservation with the minted device code, but only
/// if the map entry for `key` is still present and belongs to `attempt_id`.
/// If this attempt's reservation TTL lapsed before its device-code
/// initiation returned, a newer caller may have since reserved (or removed,
/// e.g. after its own failure) the same key — in either case ownership is
/// gone, so this fails rather than clobbering the newer state or reinserting
/// a reservation nothing still owns. Returns `false` when the caller must
/// abort (no polling, no insert).
fn finalize_codex_login_slot(
    attempts: &mut HashMap<String, CodexLoginAttempt>,
    key: &str,
    attempt_id: uuid::Uuid,
    login: &CodexLoginStart,
    expires_at: Instant,
) -> bool {
    if !matches!(attempts.get(key), Some(current) if current.id == attempt_id) {
        return false;
    }
    attempts.insert(
        key.to_string(),
        CodexLoginAttempt {
            id: attempt_id,
            user_code: Some(login.user_code.clone()),
            verification_uri: Some(login.verification_uri.clone()),
            expires_at,
        },
    );
    true
}

fn prune_expired(states: &mut HashMap<String, Instant>, now: Instant) {
    states.retain(|_, expires_at| *expires_at > now);
}

/// Live-reload seam. The runtime supplies an impl that re-resolves the LLM
/// config (including any stored key) and atomically swaps the running
/// provider's inner backend; tests / unwired runtimes leave it absent.
#[async_trait]
pub trait LlmReloadTrigger: Send + Sync {
    /// Re-resolve and hot-swap the active provider. The error string is for
    /// logging only and must stay free of secrets / backend internals.
    async fn reload(&self) -> Result<(), String>;
}

/// Operator-wide LLM configuration service backing the webui2 settings surface.
pub struct RebornLlmConfigService {
    boot: RebornBootConfig,
    repo: ProviderRepo,
    keys: LlmKeyStore,
    model_policy_store: Option<Arc<dyn ModelSelectionPolicyStore>>,
    user_model_preference_store: Option<Arc<dyn UserModelPreferenceStore>>,
    reload: Option<Arc<dyn LlmReloadTrigger>>,
    /// The runtime's NEAR AI session manager — the same instance the live
    /// provider reads its token from, so a completed login takes effect on
    /// reload. Absent when the runtime has no LLM seam wired.
    nearai_session: Option<Arc<ironclaw_llm::SessionManager>>,
    nearai_login_states: Arc<NearAiLoginStateStore>,
    codex_login_attempts: Arc<tokio::sync::Mutex<HashMap<String, CodexLoginAttempt>>>,
}

impl RebornLlmConfigService {
    pub fn new(boot: RebornBootConfig, keys: LlmKeyStore) -> Self {
        let repo = ProviderRepo::new(boot.home().providers_file_path());
        Self {
            boot,
            repo,
            keys,
            model_policy_store: None,
            user_model_preference_store: None,
            reload: None,
            nearai_session: None,
            nearai_login_states: Arc::new(NearAiLoginStateStore::new()),
            codex_login_attempts: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Attach tenant-scoped persistence for user-selectable model policy.
    pub fn with_model_policy_store(mut self, store: Arc<dyn ModelSelectionPolicyStore>) -> Self {
        self.model_policy_store = Some(store);
        self
    }

    /// Attach caller-scoped persistence for user model preferences.
    pub fn with_user_model_preference_store(
        mut self,
        store: Arc<dyn UserModelPreferenceStore>,
    ) -> Self {
        self.user_model_preference_store = Some(store);
        self
    }

    /// Attach the live-reload trigger (from the runtime).
    pub fn with_reload_trigger(mut self, reload: Arc<dyn LlmReloadTrigger>) -> Self {
        self.reload = Some(reload);
        self
    }

    /// Attach the runtime's NEAR AI session manager (enables NEAR AI login).
    pub fn with_nearai_session(mut self, session: Arc<ironclaw_llm::SessionManager>) -> Self {
        self.nearai_session = Some(session);
        self
    }

    /// Attach the runtime's NEAR AI login-state store. The start endpoint and
    /// public callback must share the same store.
    pub fn with_nearai_login_states(mut self, states: Arc<NearAiLoginStateStore>) -> Self {
        self.nearai_login_states = states;
        self
    }

    fn admin(&self) -> RebornProviderAdmin {
        RebornProviderAdmin::new(self.boot.clone())
    }

    /// Persist-then-reload: the file write already happened; refresh the
    /// running provider. A reload failure is logged, not fatal — the on-disk
    /// config is authoritative and applies on next restart.
    ///
    /// The reload swaps the live provider's *inner* backend. The gateway's
    /// model profile is intentionally unpinned so requests use the reloaded
    /// provider's active model instead of the model selected at boot.
    async fn refresh_running_provider(&self) {
        let Some(reload) = self.reload.as_ref() else {
            // Cold boot: no LLM was configured at startup, so there is no live
            // provider to swap into. Don't fail silently — tell the operator the
            // saved config needs a restart to take effect.
            tracing::warn!(
                "LLM configuration saved, but no live LLM provider was configured at startup \
                 (no config.toml or provider env creds), so it cannot be applied to the running \
                 process. Restart the server to use the new configuration."
            );
            return;
        };
        if let Err(reason) = reload.reload().await {
            tracing::warn!(
                reason = %reason,
                "LLM config persisted but live provider reload failed; change applies on restart"
            );
        }
    }

    async fn build_provider_snapshot(&self) -> Result<LlmConfigSnapshot, LlmConfigServiceError> {
        let list = self.admin_list_async().await.map_err(map_admin_error)?;
        let builtin_registry = ironclaw_llm::ProviderRegistry::try_load_from_path(None)
            .map_err(|_| LlmConfigServiceError::Unavailable)?;
        let stored_key_provider_ids = self.stored_key_provider_ids_for_snapshot().await?;

        let mut providers = Vec::with_capacity(list.providers.len());
        let mut active = None;
        for info in list.providers {
            let stored_key_set = stored_key_provider_ids.contains(&info.id);
            let builtin = builtin_registry.find(&info.id).is_some();
            let metadata = info.metadata;
            let env_key_set = metadata.as_ref().is_some_and(metadata_env_key_set);
            let api_key_set = stored_key_set || env_key_set;
            let base_url = provider_snapshot_base_url(&info.id, metadata.as_ref());
            if info.active && active.is_none() {
                active = Some(LlmActiveSelection {
                    provider_id: info.id.clone(),
                    model: info.active_model.clone(),
                });
            }
            providers.push(LlmProviderView {
                id: info.id,
                description: info.description,
                adapter: metadata
                    .as_ref()
                    .map(|meta| meta.protocol.clone())
                    .unwrap_or_default(),
                default_model: info.default_model,
                base_url,
                builtin,
                active: info.active,
                active_model: info.active_model,
                api_key_required: metadata
                    .as_ref()
                    .map(|meta| meta.api_key_required)
                    .unwrap_or(false),
                accepts_api_key: metadata
                    .as_ref()
                    .map(|meta| meta.accepts_api_key)
                    .unwrap_or(false),
                api_key_set,
                can_list_models: metadata
                    .as_ref()
                    .map(|meta| meta.can_list_models)
                    .unwrap_or(false),
            });
        }

        Ok(LlmConfigSnapshot {
            providers,
            active,
            user_model_policy: None,
        })
    }

    async fn read_model_policy(
        &self,
        caller: &ProductSurfaceCaller,
    ) -> Result<Option<ModelSelectionPolicy>, LlmConfigServiceError> {
        let Some(store) = self.model_policy_store.as_ref() else {
            // Backward compatibility for deployments assembled before the
            // tenant policy store existed: explicit model hints retain their
            // historical pass-through behavior.
            return Ok(None);
        };
        store
            .read(caller)
            .await
            .map_err(map_model_policy_store_error)
    }

    async fn read_user_model_preference(
        &self,
        caller: &ProductSurfaceCaller,
    ) -> Result<UserModelPreference, LlmConfigServiceError> {
        let Some(store) = self.user_model_preference_store.as_ref() else {
            return Ok(UserModelPreference { model: None });
        };
        store
            .read(caller)
            .await
            .map(|preference| preference.unwrap_or(UserModelPreference { model: None }))
            .map_err(map_user_model_preference_store_error)
    }

    async fn active_model_policy(
        &self,
        caller: &ProductSurfaceCaller,
    ) -> Result<Option<ModelSelectionPolicy>, LlmConfigServiceError> {
        let Some(policy) = self.read_model_policy(caller).await? else {
            return Ok(None);
        };
        let snapshot = self.build_provider_snapshot().await?;
        Ok(matching_active_model_policy(
            policy,
            snapshot.active.as_ref(),
        ))
    }

    async fn build_snapshot(
        &self,
        caller: &ProductSurfaceCaller,
    ) -> Result<LlmConfigSnapshot, LlmConfigServiceError> {
        let mut snapshot = self.build_provider_snapshot().await?;
        let stored = self.read_model_policy(caller).await?;
        snapshot.user_model_policy = stored
            .and_then(|policy| matching_active_model_policy(policy, snapshot.active.as_ref()));
        Ok(snapshot)
    }

    async fn stored_key_provider_ids_for_snapshot(
        &self,
    ) -> Result<HashSet<String>, LlmConfigServiceError> {
        match self.keys.stored_provider_ids().await {
            Ok(stored_key_provider_ids) => Ok(stored_key_provider_ids),
            Err(error) => {
                tracing::error!(
                    error = %error,
                    "LLM provider snapshot could not list stored key metadata"
                );
                Err(LlmConfigServiceError::Unavailable)
            }
        }
    }

    /// Build a transient provider from a probe request and run a closure
    /// against it. Reused by `test_connection` and `list_models`.
    async fn probe_provider(
        &self,
        request: &LlmProbeRequest,
    ) -> Result<Arc<dyn ironclaw_llm::LlmProvider>, LlmConfigServiceError> {
        let protocol = parse_adapter(&request.adapter).ok_or_else(|| {
            LlmConfigServiceError::InvalidRequest {
                field: Some("adapter".to_string()),
                reason: format!("unknown adapter `{}`", request.adapter),
            }
        })?;
        let base_url = request
            .base_url
            .clone()
            .filter(|url| !url.trim().is_empty());
        let model = request
            .model
            .clone()
            .filter(|model| !model.trim().is_empty())
            .unwrap_or_default();

        let trusted = self.matching_probe_metadata(request, protocol).await?;
        // When using a configured credential, take both its source and its
        // destination from the same server-side provider description.
        let base_url = trusted
            .as_ref()
            .and_then(|meta| meta.base_url.clone())
            .or(base_url);
        let mut definition =
            custom_definition(&request.provider_id, protocol, base_url.clone(), model);
        if request.api_key.is_none()
            && let Some(meta) = &trusted
            && meta
                .base_url
                .as_deref()
                .is_some_and(|url| !url.trim().is_empty())
        {
            definition.api_key_env = meta.api_key_env.clone();
        }
        let registry = ProviderRegistry::new(vec![definition]);
        let selection = LlmSlotSelection {
            provider_id: Some(request.provider_id.clone()),
            model: request
                .model
                .clone()
                .filter(|model| !model.trim().is_empty()),
            api_key_env: None,
            base_url,
        };
        let mut config = resolve_against_registry(&selection, &registry).map_err(|error| {
            LlmConfigServiceError::InvalidRequest {
                field: None,
                reason: error.to_string(),
            }
        })?;

        // Inline keys take precedence over stored keys, which in turn take
        // precedence over the matched provider's environment key.
        if let Some(key) = request.api_key.as_ref() {
            apply_stored_api_key(&mut config, key.clone());
        } else if trusted.is_some() {
            if let Some(stored) = self
                .keys
                .read(&request.provider_id)
                .await
                .map_err(|_| LlmConfigServiceError::Unavailable)?
            {
                apply_stored_api_key(&mut config, stored);
            }
        } else if self
            .keys
            .exists(&request.provider_id)
            .await
            .map_err(|_| LlmConfigServiceError::Unavailable)?
        {
            // A stored key exists but this probe targets an overridden endpoint:
            // refuse to inject it (a caller-controlled base_url could exfiltrate
            // it). The caller must supply an inline key to probe elsewhere.
            return Err(LlmConfigServiceError::InvalidRequest {
                field: Some("api_key".to_string()),
                reason: "inline api_key is required when probing an overridden provider endpoint"
                    .to_string(),
            });
        }
        // Unconfigured local OpenAI-compatible endpoints (e.g. Ollama) can
        // still be probed without a key.

        let session = ironclaw_llm::create_session_manager(config.session.clone()).await;
        ironclaw_llm::build_static_provider_chain(&config, session)
            .await
            .map_err(|_| LlmConfigServiceError::Unavailable)
    }

    async fn matching_probe_metadata(
        &self,
        request: &LlmProbeRequest,
        protocol: ProviderProtocol,
    ) -> Result<Option<crate::RebornProviderMetadata>, LlmConfigServiceError> {
        let admin = self.admin();
        let id = request.provider_id.clone();
        let list = tokio::task::spawn_blocking(move || admin.list(Some(&id), true))
            .await
            .map_err(|_| LlmConfigServiceError::Unavailable)?;
        let mut list = match list {
            Ok(list) => list,
            Err(crate::RebornProviderAdminError::UnknownProvider { .. }) => return Ok(None),
            Err(error) => return Err(map_admin_error(error)),
        };
        let metadata = list.providers.pop().and_then(|info| info.metadata);
        Ok(metadata.filter(|meta| {
            parse_adapter(&meta.protocol) == Some(protocol)
                && normalized_endpoint(request.base_url.as_deref())
                    == normalized_endpoint(meta.base_url.as_deref())
        }))
    }

    async fn admin_list_async(
        &self,
    ) -> Result<crate::RebornProviderList, crate::RebornProviderAdminError> {
        let admin = self.admin();
        tokio::task::spawn_blocking(move || admin.list(None, true))
            .await
            .map_err(|error| crate::RebornProviderAdminError::InvalidRequest {
                reason: format!("provider-admin task failed: {error}"),
            })?
    }

    async fn set_provider_async(
        &self,
        id: String,
        model: Option<String>,
    ) -> Result<(), crate::RebornProviderAdminError> {
        let admin = self.admin();
        tokio::task::spawn_blocking(move || admin.set_provider(&id, model.as_deref()).map(|_| ()))
            .await
            .map_err(|error| crate::RebornProviderAdminError::InvalidRequest {
                reason: format!("provider-admin task failed: {error}"),
            })?
    }

    async fn rollback_provider_definition(
        &self,
        id: &str,
        previous_definition: Option<ProviderDefinition>,
    ) {
        let overlay_result = if let Some(previous_definition) = previous_definition {
            self.repo
                .upsert_async(previous_definition)
                .await
                .map(|_| ())
        } else {
            self.repo.delete_async(id).await.map(|_| ())
        };
        if let Err(error) = overlay_result {
            tracing::warn!(
                provider_id = %id,
                error = %error,
                "failed to roll back LLM provider overlay after active-selection failure",
            );
        }
    }

    async fn rollback_provider_key(&self, id: &str, previous_key: Option<SecretString>) {
        let key_result = if let Some(previous_key) = previous_key {
            self.keys.put(id, previous_key).await.map(|_| ())
        } else {
            self.keys.delete(id).await.map(|_| ())
        };
        if let Err(error) = key_result {
            tracing::warn!(
                provider_id = %id,
                error = %error,
                "failed to roll back LLM provider key after active-selection failure",
            );
        }
    }

    async fn rollback_upsert(
        &self,
        id: &str,
        previous_definition: Option<ProviderDefinition>,
        previous_key: Option<SecretString>,
        key_was_updated: bool,
    ) {
        self.rollback_provider_definition(id, previous_definition)
            .await;
        if key_was_updated {
            self.rollback_provider_key(id, previous_key).await;
        }
    }
}

#[async_trait]
impl LlmConfigService for RebornLlmConfigService {
    async fn snapshot(
        &self,
        caller: ProductSurfaceCaller,
    ) -> Result<LlmConfigSnapshot, LlmConfigServiceError> {
        self.build_snapshot(&caller).await
    }

    async fn upsert_provider(
        &self,
        caller: ProductSurfaceCaller,
        request: UpsertLlmProviderRequest,
    ) -> Result<LlmConfigSnapshot, LlmConfigServiceError> {
        let id = validate_provider_id(&request.id)?;

        let base_url = request
            .base_url
            .clone()
            .filter(|url| !url.trim().is_empty());
        let model = request
            .default_model
            .clone()
            .filter(|model| !model.trim().is_empty());
        let has_new_key = request
            .api_key
            .as_ref()
            .is_some_and(|key| !is_masked_sentinel(key));
        let previous_key = if has_new_key {
            self.keys.read(&id).await.map_err(|error| {
                tracing::error!(provider_id = %id, %error, "LLM provider save: reading existing stored key failed");
                LlmConfigServiceError::Unavailable
            })?
        } else {
            None
        };
        let stored_key_present = if has_new_key {
            previous_key.is_some()
        } else {
            self.keys.exists(&id).await.map_err(|error| {
                tracing::error!(provider_id = %id, %error, "LLM provider save: checking stored key existence failed");
                LlmConfigServiceError::Unavailable
            })?
        };
        let previous_overlay = self.repo.load_async().await.map_err(|error| {
            tracing::error!(provider_id = %id, %error, "LLM provider save: loading provider overlay failed");
            LlmConfigServiceError::Unavailable
        })?;
        let previous_definition = previous_overlay
            .iter()
            .find(|definition| definition.id.eq_ignore_ascii_case(&id))
            .cloned();

        // Editing a built-in must PRESERVE its compiled-in definition (protocol,
        // setup hints, env-var names) and overlay only what the operator
        // changed. Writing a fresh generic definition would strip OAuth/setup
        // from providers like openai_codex, gemini_oauth, nearai, and bedrock.
        let builtin_registry = ironclaw_llm::ProviderRegistry::try_load_from_path(None)
            .map_err(|_| LlmConfigServiceError::Unavailable)?;
        let builtin = builtin_registry.find(&id);
        let key_present =
            has_new_key || stored_key_present || builtin.is_some_and(definition_env_key_set);
        let definition = build_overlay_definition(
            &id,
            builtin,
            &request.adapter,
            base_url,
            model,
            key_present,
            request.name.as_deref(),
        )?;

        // Store the key value only when a real (non-sentinel) one was supplied.
        if has_new_key && let Some(key) = request.api_key.as_ref() {
            self.keys.put(&id, key.clone()).await.map_err(|error| {
                tracing::error!(provider_id = %id, %error, "LLM provider save: storing API key failed");
                LlmConfigServiceError::Unavailable
            })?;
        }

        if let Err(error) = self.repo.upsert_async(definition).await {
            tracing::error!(provider_id = %id, %error, "LLM provider save: writing provider overlay failed");
            if has_new_key {
                self.rollback_provider_key(&id, previous_key).await;
            }
            return Err(LlmConfigServiceError::Unavailable);
        }

        if request.set_active {
            let active_result = self
                .set_provider_async(id.clone(), request.model.clone())
                .await;
            if let Err(error) = active_result {
                tracing::error!(provider_id = %id, %error, "LLM provider save: writing active selection failed");
                self.rollback_upsert(&id, previous_definition, previous_key, has_new_key)
                    .await;
                return Err(map_admin_error(error));
            }
        }

        self.refresh_running_provider().await;
        self.snapshot(caller).await
    }

    async fn delete_provider(
        &self,
        caller: ProductSurfaceCaller,
        provider_id: String,
    ) -> Result<LlmConfigSnapshot, LlmConfigServiceError> {
        let id = validate_provider_id(&provider_id)?;
        // Fail closed: drop the stored key *before* removing the provider
        // definition. `keys.delete` is idempotent, so if it fails we return an
        // error with the definition still present — the operation stays
        // retriable and we never report deletion success while a secret is
        // orphaned. Reporting success on a swallowed key-cleanup failure would
        // retain an API key past the point the UI claims cleanup completed.
        self.keys.delete(&id).await.map_err(|error| {
            match error {
                crate::llm_admin::llm_key_store::LlmKeyStoreError::Store {
                    operation,
                    source: store_error,
                } => {
                    tracing::error!(
                        provider_id = %id,
                        secret_store_operation = operation,
                        secret_store_reason = store_error.stable_reason(),
                        "LLM provider delete: key cleanup failed"
                    );
                }
                other => {
                    tracing::error!(provider_id = %id, %other, "LLM provider delete: key cleanup failed");
                }
            }
            LlmConfigServiceError::Unavailable
        })?;
        let removed = self
            .repo
            .delete_async(&id)
            .await
            .map_err(|_| LlmConfigServiceError::Unavailable)?;
        if !removed {
            return Err(LlmConfigServiceError::NotFound);
        }

        self.refresh_running_provider().await;
        self.snapshot(caller).await
    }

    async fn set_active(
        &self,
        caller: ProductSurfaceCaller,
        request: SetActiveLlmRequest,
    ) -> Result<LlmConfigSnapshot, LlmConfigServiceError> {
        let id = validate_provider_id(&request.provider_id)?;
        self.set_provider_async(id, request.model)
            .await
            .map_err(map_admin_error)?;
        self.refresh_running_provider().await;
        self.snapshot(caller).await
    }

    async fn test_connection(
        &self,
        _caller: ProductSurfaceCaller,
        request: LlmProbeRequest,
    ) -> Result<LlmProbeResult, LlmConfigServiceError> {
        let endpoint = probe_endpoint_label(&request);
        let provider = self.probe_provider(&request).await?;
        match provider.list_models().await {
            Ok(models) if !models.is_empty() => Ok(LlmProbeResult {
                ok: true,
                message: format!("connection ok — {} models available", models.len()),
            }),
            // The endpoint answered but advertised no models. Connectivity is
            // confirmed, but don't overstate it as a verified model list.
            Ok(_) => Ok(LlmProbeResult {
                ok: true,
                message: format!("connected to {endpoint}, but it reported no models"),
            }),
            // A failed `list_models` is the connectivity signal: the discovery
            // request never reached a live endpoint. Name the address so the
            // operator can see which host was unreachable.
            Err(error) => {
                tracing::debug!(
                    provider_id = %request.provider_id,
                    adapter = %request.adapter,
                    error = %error,
                    "test_connection probe failed"
                );
                Ok(LlmProbeResult {
                    ok: false,
                    message: format!("could not reach {endpoint} with these settings"),
                })
            }
        }
    }

    async fn list_models(
        &self,
        _caller: ProductSurfaceCaller,
        request: LlmProbeRequest,
    ) -> Result<LlmModelsResult, LlmConfigServiceError> {
        let provider = self.probe_provider(&request).await?;
        match provider.list_model_catalog().await {
            Ok(discovered) => {
                let model_entries: Vec<_> =
                    discovered.into_iter().map(product_model_entry).collect();
                let models = model_entries.iter().map(|entry| entry.id.clone()).collect();
                Ok(LlmModelsResult {
                    ok: true,
                    models,
                    model_entries,
                    message: String::new(),
                })
            }
            Err(error) => {
                tracing::debug!(
                    provider_id = %request.provider_id,
                    adapter = %request.adapter,
                    error = %error,
                    "list_models probe failed"
                );
                Ok(LlmModelsResult {
                    ok: false,
                    models: Vec::new(),
                    model_entries: Vec::new(),
                    message: "could not list models for this provider".to_string(),
                })
            }
        }
    }

    async fn user_model_catalog(
        &self,
        caller: ProductSurfaceCaller,
    ) -> Result<UserModelCatalog, LlmConfigServiceError> {
        let snapshot = self.build_snapshot(&caller).await?;
        Ok(snapshot
            .user_model_policy
            .map(catalog_from_policy)
            .unwrap_or_else(UserModelCatalog::disabled))
    }

    async fn set_user_model_policy(
        &self,
        caller: ProductSurfaceCaller,
        request: SetUserModelPolicyRequest,
    ) -> Result<UserModelCatalog, LlmConfigServiceError> {
        if !caller.operator_config {
            return Err(LlmConfigServiceError::InvalidRequest {
                field: None,
                reason: "operator configuration access is required".to_string(),
            });
        }
        let store = self
            .model_policy_store
            .as_ref()
            .ok_or(LlmConfigServiceError::Unavailable)?;
        let snapshot = self.build_provider_snapshot().await?;
        let active = snapshot.active.ok_or(LlmConfigServiceError::Unavailable)?;
        let update_mode = if request.model_entries.is_none() {
            ModelSelectionPolicyUpdateMode::PreserveExistingModelEntries
        } else {
            ModelSelectionPolicyUpdateMode::Replace
        };
        let policy = validated_model_policy(active.provider_id, request, Vec::new())?;
        let policy = store
            .update(&caller, &policy, update_mode)
            .await
            .map_err(map_model_policy_store_error)?;
        Ok(catalog_from_policy(policy))
    }

    async fn user_model_preference(
        &self,
        caller: ProductSurfaceCaller,
    ) -> Result<UserModelPreference, LlmConfigServiceError> {
        self.read_user_model_preference(&caller).await
    }

    async fn set_user_model_preference(
        &self,
        caller: ProductSurfaceCaller,
        request: SetUserModelPreferenceRequest,
    ) -> Result<UserModelPreference, LlmConfigServiceError> {
        let store = self
            .user_model_preference_store
            .as_ref()
            .ok_or(LlmConfigServiceError::Unavailable)?;
        let model = match request.model {
            Some(model) => {
                let policy = self
                    .active_model_policy(&caller)
                    .await?
                    .ok_or(LlmConfigServiceError::Unavailable)?;
                let model = validated_model_id("model", &model)?;
                if !policy
                    .allowed_models
                    .iter()
                    .any(|allowed| allowed == &model)
                {
                    return Err(invalid_model("model is not allowed for this workspace"));
                }
                Some(model)
            }
            None => None,
        };
        let preference = UserModelPreference { model };
        store
            .write(&caller, &preference)
            .await
            .map_err(map_user_model_preference_store_error)?;
        Ok(preference)
    }

    async fn resolve_user_model(
        &self,
        caller: ProductSurfaceCaller,
        requested_model: Option<String>,
    ) -> Result<Option<String>, LlmConfigServiceError> {
        let Some(policy) = self.read_model_policy(&caller).await? else {
            return Ok(requested_model);
        };
        let snapshot = self.build_provider_snapshot().await?;
        let Some(active) = snapshot.active else {
            return Err(LlmConfigServiceError::Unavailable);
        };
        let Some(policy) = matching_active_model_policy(policy, Some(&active)) else {
            return match requested_model {
                Some(_) => Err(invalid_model(
                    "the active provider's model policy is not configured",
                )),
                None => Ok(None),
            };
        };

        let preference = if requested_model.is_none() {
            self.read_user_model_preference(&caller).await?.model
        } else {
            None
        };
        let selected = requested_model
            .or(preference)
            .unwrap_or_else(|| policy.workspace_default.clone());
        if !policy.allowed_models.iter().any(|model| model == &selected) {
            return Err(invalid_model("model is not allowed for this workspace"));
        }
        Ok(Some(selected))
    }

    async fn start_nearai_login(
        &self,
        _caller: ProductSurfaceCaller,
        request: NearAiLoginRequest,
    ) -> Result<NearAiLoginStart, LlmConfigServiceError> {
        let session = self
            .nearai_session
            .as_ref()
            .ok_or(LlmConfigServiceError::Unavailable)?;

        // Point NEAR AI at the server's own public callback route (aligned with
        // the SSO PublicRouteMount pattern, not a second loopback listener).
        // NEAR AI redirects to `<frontend_callback>/auth/callback?token=...`, so
        // `frontend_callback` is this server's NEAR AI route prefix on the
        // browser's own origin (validated to a bare scheme://host[:port]).
        let origin = sanitize_origin(&request.origin).ok_or_else(|| {
            LlmConfigServiceError::InvalidRequest {
                field: Some("origin".to_string()),
                reason: "origin must be a bare http(s) origin".to_string(),
            }
        })?;
        let state = self.nearai_login_states.issue().await;
        let frontend_callback = format!("{origin}{NEARAI_LOGIN_PREFIX}/{state}");
        let mut auth_url = url::Url::parse(&format!(
            "{}/v1/auth/{}",
            session.auth_base_url(),
            request.provider.as_path()
        ))
        .map_err(|_| LlmConfigServiceError::Internal)?;
        auth_url
            .query_pairs_mut()
            .append_pair("frontend_callback", &frontend_callback);

        Ok(NearAiLoginStart {
            auth_url: auth_url.to_string(),
        })
    }

    async fn start_codex_login(
        &self,
        caller: ProductSurfaceCaller,
    ) -> Result<CodexLoginStart, LlmConfigServiceError> {
        let attempt_key = codex_login_attempt_key(&caller);
        let attempt_id = uuid::Uuid::new_v4();
        let reserved = {
            let mut attempts = self.codex_login_attempts.lock().await;
            reserve_codex_login_slot(&mut attempts, &attempt_key, attempt_id, Instant::now())
        };
        match reserved {
            CodexLoginReserveOutcome::Ready(login) => return Ok(login),
            // A device-code request for this key is already in flight from
            // another concurrent call; don't start a second one.
            CodexLoginReserveOutcome::InFlight => return Err(LlmConfigServiceError::Internal),
            CodexLoginReserveOutcome::Reserved => {}
        }

        // Point the login manager at the same session file the live openai_codex
        // provider reads on reload (mirror resolution.rs env precedence). The
        // model is irrelevant to the device-code flow, so leave it defaulted.
        let codex_config = OpenAiCodexConfig::build(
            None,
            nonempty_env("OPENAI_CODEX_AUTH_URL"),
            nonempty_env("OPENAI_CODEX_API_URL"),
            nonempty_env("OPENAI_CODEX_CLIENT_ID"),
            nonempty_env("OPENAI_CODEX_SESSION_PATH").map(std::path::PathBuf::from),
            None,
        );
        let manager = match OpenAiCodexSessionManager::new(codex_config) {
            Ok(manager) => manager,
            Err(_) => {
                remove_codex_attempt_if_current(
                    &self.codex_login_attempts,
                    &attempt_key,
                    attempt_id,
                )
                .await;
                return Err(LlmConfigServiceError::Internal);
            }
        };
        let start = match manager.initiate_device_code().await {
            Ok(start) => start,
            Err(_) => {
                remove_codex_attempt_if_current(
                    &self.codex_login_attempts,
                    &attempt_key,
                    attempt_id,
                )
                .await;
                return Err(LlmConfigServiceError::Internal);
            }
        };

        let login = CodexLoginStart {
            user_code: start.user_code.clone(),
            verification_uri: start.verification_uri.clone(),
        };
        {
            let mut attempts = self.codex_login_attempts.lock().await;
            let finalized = finalize_codex_login_slot(
                &mut attempts,
                &attempt_key,
                attempt_id,
                &login,
                Instant::now() + CODEX_LOGIN_ATTEMPT_TTL,
            );
            if !finalized {
                // A newer caller superseded this reservation (or removed it
                // after its own failure) before our device-code request
                // returned; we no longer own the slot, so abort rather than
                // spawn a poller or hand back a code that isn't tracked.
                tracing::debug!("codex login: reservation no longer owned at finalize; aborting");
                return Err(LlmConfigServiceError::Internal);
            }
        }

        // Poll for authorization off-thread: persist the tokens, make Codex the
        // active provider, and hot-swap the running provider. The frontend polls
        // the snapshot until openai_codex is active. The on-disk session file is
        // the source of truth, so a reload failure still applies on restart.
        let boot = self.boot.clone();
        let reload = self.reload.clone();
        let attempts = Arc::clone(&self.codex_login_attempts);
        tokio::spawn(async move {
            if let Err(error) = manager.complete_device_code(&start).await {
                tracing::debug!(%error, "codex device login did not complete");
                remove_codex_attempt_if_current(&attempts, &attempt_key, attempt_id).await;
                return;
            }
            if !remove_codex_attempt_if_current(&attempts, &attempt_key, attempt_id).await {
                tracing::debug!("codex login completed after a newer attempt superseded it");
                return;
            }
            if let Err(error) = RebornProviderAdmin::new(boot).set_provider("openai_codex", None) {
                tracing::debug!(%error, "codex login: could not set active provider");
                return;
            }
            if let Some(reload) = reload
                && let Err(error) = reload.reload().await
            {
                tracing::debug!(%error, "codex login: live reload failed; applies on restart");
            }
        });

        Ok(login)
    }

    async fn complete_nearai_wallet_login(
        &self,
        _caller: ProductSurfaceCaller,
        request: NearAiWalletLoginRequest,
    ) -> Result<NearAiWalletLoginResult, LlmConfigServiceError> {
        let session = self
            .nearai_session
            .as_ref()
            .ok_or(LlmConfigServiceError::Unavailable)?;

        // Exchange the browser-signed NEP-413 message for a NEAR AI session
        // token. NEAR AI is the authority on the message/recipient/nonce
        // constraints, so a bad signature comes back as an error here; surface a
        // generic failure rather than leaking the provider's reason.
        let signed = NearWalletSignedMessage {
            account_id: request.account_id,
            public_key: request.public_key,
            signature: request.signature,
            message: request.message,
            recipient: request.recipient,
            nonce: request.nonce,
            callback_url: request.callback_url,
        };
        let token = session.near_wallet_login(&signed).await.map_err(|error| {
            tracing::debug!(%error, "NEAR AI wallet login exchange failed");
            LlmConfigServiceError::InvalidRequest {
                field: None,
                reason: "NEAR wallet sign-in failed".to_string(),
            }
        })?;

        // Apply the token the same way the SSO callback does: persist it, make
        // NEAR AI active, and hot-swap the running provider. Without a reload
        // seam the selection still persists and applies on restart.
        session
            .save_session_for_renewer(&token, Some("nearai"))
            .await
            .map_err(|error| {
                tracing::debug!(%error, "NEAR AI wallet login: token persist failed");
                LlmConfigServiceError::Internal
            })?;
        self.admin().set_provider("nearai", None).map_err(|error| {
            tracing::debug!(%error, "NEAR AI wallet login: set active failed");
            LlmConfigServiceError::Internal
        })?;
        let active = match &self.reload {
            Some(reload) => {
                reload.reload().await.map_err(|error| {
                    tracing::debug!(%error, "NEAR AI wallet login: live reload failed");
                    LlmConfigServiceError::Internal
                })?;
                true
            }
            None => false,
        };
        Ok(NearAiWalletLoginResult { active })
    }
}

/// Read an env var, treating empty/whitespace as absent. Mirrors the precedence
/// `ironclaw_llm::resolution` uses so the Codex login manager resolves the same
/// session path / client id / auth URL as the live provider.
fn nonempty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn codex_login_attempt_key(caller: &ProductSurfaceCaller) -> String {
    format!("{}:{}", caller.tenant_id.as_str(), caller.user_id.as_str())
}

async fn remove_codex_attempt_if_current(
    attempts: &tokio::sync::Mutex<HashMap<String, CodexLoginAttempt>>,
    key: &str,
    attempt_id: uuid::Uuid,
) -> bool {
    let mut attempts = attempts.lock().await;
    let Some(attempt) = attempts.get(key) else {
        return false;
    };
    if attempt.id != attempt_id {
        return false;
    }
    attempts.remove(key);
    true
}

/// Server route prefix handed to NEAR AI as `frontend_callback`, with an issued
/// state segment appended per login flow. NEAR AI appends
/// `/auth/callback?token=...`, so the public callback route is
/// `{NEARAI_LOGIN_PREFIX}/{state}/auth/callback`.
pub(crate) const NEARAI_LOGIN_PREFIX: &str = "/api/webchat/v2/llm/nearai";

/// The public callback path NEAR AI redirects to (token in the query). The
/// `{state}` segment must match an authenticated start request before the
/// callback can write the operator-wide session.
pub const NEARAI_LOGIN_CALLBACK_PATH: &str = "/api/webchat/v2/llm/nearai/{state}/auth/callback";

/// Reduce a browser-supplied origin to a bare `scheme://host[:port]`, rejecting
/// anything with userinfo, a path, a query, or a fragment, plus non-http(s)
/// schemes. NEAR AI redirects the login token to this origin, so it must be a
/// clean origin with no smuggled structure — extra components are rejected
/// outright rather than silently normalized away.
fn sanitize_origin(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    // A bare origin has no credentials, only a root ("" or "/") path, and no
    // query or fragment. Anything else is not an origin we will trust to build
    // the token-bearing callback URL.
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "" | "/")
    {
        return None;
    }
    let host = parsed.host_str()?;
    let mut origin = format!("{}://{host}", parsed.scheme());
    if let Some(port) = parsed.port() {
        origin.push_str(&format!(":{port}"));
    }
    Some(origin)
}

/// Apply a completed NEAR AI login: store the session token on the live
/// session, make NEAR AI the active provider, and hot-swap the running
/// provider. Shared by the public callback route. Errors are log-only strings.
pub async fn apply_nearai_login(
    session: &ironclaw_llm::SessionManager,
    boot: &RebornBootConfig,
    reload: &dyn LlmReloadTrigger,
    token: &str,
) -> Result<(), String> {
    session
        .save_session_for_renewer(token, Some("nearai"))
        .await
        .map_err(|error| error.to_string())?;
    RebornProviderAdmin::new(boot.clone())
        .set_provider("nearai", None)
        .map_err(|error| format!("set nearai active: {error}"))?;
    reload.reload().await
}

/// Parse a wire adapter name (e.g. `open_ai_completions`) into a protocol.
fn parse_adapter(adapter: &str) -> Option<ProviderProtocol> {
    serde_json::from_value(serde_json::Value::String(adapter.to_string())).ok()
}

fn metadata_env_key_set(metadata: &crate::RebornProviderMetadata) -> bool {
    metadata.api_key_env.as_deref().is_some_and(env_var_present)
}

fn definition_env_key_set(definition: &ProviderDefinition) -> bool {
    definition
        .api_key_env
        .as_deref()
        .is_some_and(env_var_present)
}

fn env_var_present(name: &str) -> bool {
    ironclaw_common::env_helpers::env_or_override(name).is_some()
}

fn provider_snapshot_base_url(
    provider_id: &str,
    metadata: Option<&crate::RebornProviderMetadata>,
) -> Option<String> {
    if let Some(base_url) = metadata
        .and_then(|meta| meta.base_url.as_deref())
        .map(str::trim)
        .filter(|base_url| !base_url.is_empty())
    {
        return Some(base_url.to_string());
    }

    if provider_id.eq_ignore_ascii_case("nearai") {
        return Some(default_nearai_base_url(
            ironclaw_common::env_helpers::env_or_override("NEARAI_BASE_URL"),
        ));
    }

    None
}

fn normalized_endpoint(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.trim_end_matches('/').to_string())
}

/// Build a transient provider from a not-yet-persisted provider/key/model
/// combination and list its models — used by
/// [`crate::RebornProviderAdmin::probe_candidate`] (onboard's pre-write
/// key/model verification step).
///
/// - Reuses [`RebornLlmConfigService::probe_provider`]'s `custom_definition`
///   + `resolve_against_registry` + `build_static_provider_chain` machinery,
///     minus its stored-key fallback: nothing is persisted yet, so only the
///     caller's inline candidate key (or none) can ever apply.
/// - Never returns `Err`: every failure folds into `ok: false` with a
///   user-safe `message`, matching `test_connection`/`list_models` — callers
///   (onboard's `provision_via_menu`) must not invent a separate error
///   channel.
pub(crate) async fn probe_candidate_provider(
    request: &LlmProbeRequest,
) -> crate::ProviderProbeOutcome {
    let endpoint = probe_endpoint_label(request);
    let Some(protocol) = parse_adapter(&request.adapter) else {
        return crate::ProviderProbeOutcome {
            ok: false,
            models: Vec::new(),
            message: format!("unknown adapter `{}`", request.adapter),
        };
    };
    let base_url = request
        .base_url
        .clone()
        .filter(|url| !url.trim().is_empty());
    let model = request
        .model
        .clone()
        .filter(|model| !model.trim().is_empty())
        .unwrap_or_default();
    let definition = custom_definition(&request.provider_id, protocol, base_url.clone(), model);
    let registry = ProviderRegistry::new(vec![definition]);
    let selection = LlmSlotSelection {
        provider_id: Some(request.provider_id.clone()),
        model: request
            .model
            .clone()
            .filter(|model| !model.trim().is_empty()),
        api_key_env: None,
        base_url,
    };
    let mut config = match resolve_against_registry(&selection, &registry) {
        Ok(config) => config,
        Err(error) => {
            return crate::ProviderProbeOutcome {
                ok: false,
                models: Vec::new(),
                message: error.to_string(),
            };
        }
    };
    if let Some(key) = request.api_key.clone() {
        apply_stored_api_key(&mut config, key);
    }

    let session = ironclaw_llm::create_session_manager(config.session.clone()).await;
    let provider = match ironclaw_llm::build_static_provider_chain(&config, session).await {
        Ok(provider) => provider,
        Err(error) => {
            tracing::debug!(
                provider_id = %request.provider_id,
                adapter = %request.adapter,
                %error,
                "onboard candidate probe: provider build failed"
            );
            return crate::ProviderProbeOutcome {
                ok: false,
                models: Vec::new(),
                message: format!("could not reach {endpoint} with these settings"),
            };
        }
    };
    match provider.list_models().await {
        Ok(models) => crate::ProviderProbeOutcome {
            ok: true,
            models,
            message: String::new(),
        },
        Err(error) => {
            tracing::debug!(
                provider_id = %request.provider_id,
                adapter = %request.adapter,
                %error,
                "onboard candidate probe: list_models failed"
            );
            crate::ProviderProbeOutcome {
                ok: false,
                models: Vec::new(),
                message: format!("could not reach {endpoint} with these settings"),
            }
        }
    }
}

/// Human-readable endpoint for probe-result messages so a connectivity failure
/// names the address that was actually tried (e.g. `http://localhost:11434`)
/// rather than a generic "the provider". Prefers the caller's override URL,
/// then the builtin provider's default endpoint, then a generic fallback. Only
/// ever returns the endpoint URL — never a key or other secret.
fn probe_endpoint_label(request: &LlmProbeRequest) -> String {
    if let Some(url) = request
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        return url.to_string();
    }
    if let Ok(registry) = ProviderRegistry::try_load_from_path(None)
        && let Some(definition) = registry.find(&request.provider_id)
        && let Some(base_url) = definition
            .default_base_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
    {
        return base_url.to_string();
    }
    "the provider endpoint".to_string()
}

/// Resolve the overlay `ProviderDefinition` to write for an upsert.
///
/// When `builtin` is `Some` the id names a compiled-in provider: clone its
/// definition (preserving protocol, setup hints, env-var names) and overlay
/// only the operator's `base_url`/`model`, relaxing `api_key_required` when a
/// key is stored (so resolution doesn't demand the env var; the stored value is
/// injected at provider-build time). When `builtin` is `None` it's a brand-new
/// custom provider, which needs a valid `adapter`.
fn build_overlay_definition(
    id: &str,
    builtin: Option<&ProviderDefinition>,
    adapter: &str,
    base_url: Option<String>,
    model: Option<String>,
    key_present: bool,
    name: Option<&str>,
) -> Result<ProviderDefinition, LlmConfigServiceError> {
    if let Some(builtin) = builtin {
        let mut def = builtin.clone();
        if let Some(base_url) = base_url {
            def.default_base_url = Some(base_url);
        }
        if let Some(model) = model {
            def.default_model = model;
        }
        if key_present {
            def.api_key_required = false;
        }
        return Ok(def);
    }

    let protocol = parse_adapter(adapter).ok_or_else(|| LlmConfigServiceError::InvalidRequest {
        field: Some("adapter".to_string()),
        reason: format!("unknown adapter `{adapter}`"),
    })?;
    let mut def = custom_definition(id, protocol, base_url, model.unwrap_or_default());
    def.description = name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| id.to_string());
    Ok(def)
}

/// Build a custom (operator-defined) provider definition. The API key is never
/// stored in the catalog — `api_key_required = false` so resolution succeeds
/// without an env var, and the stored value is injected at provider-build time.
fn custom_definition(
    id: &str,
    protocol: ProviderProtocol,
    base_url: Option<String>,
    default_model: String,
) -> ProviderDefinition {
    ProviderDefinition {
        id: id.to_string(),
        aliases: Vec::new(),
        protocol,
        default_base_url: base_url,
        base_url_env: None,
        base_url_required: false,
        api_key_env: None,
        api_key_required: false,
        model_env: synthetic_model_env(id),
        default_model,
        description: id.to_string(),
        extra_headers_env: None,
        unsupported_params: Vec::new(),
        setup: None,
    }
}

fn synthetic_model_env(id: &str) -> String {
    let upper: String = id
        .chars()
        .map(|c| {
            if c == '-' {
                '_'
            } else {
                c.to_ascii_uppercase()
            }
        })
        .collect();
    format!("LLM_CUSTOM_{upper}_MODEL")
}

/// The masked sentinel the UI sends for "key unchanged".
fn is_masked_sentinel(value: &SecretString) -> bool {
    value.expose_secret().chars().all(|c| c == '\u{2022}')
}

fn validate_provider_id(id: &str) -> Result<String, LlmConfigServiceError> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Err(LlmConfigServiceError::InvalidRequest {
            field: Some("id".to_string()),
            reason: "provider id cannot be empty".to_string(),
        });
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return Err(LlmConfigServiceError::InvalidRequest {
            field: Some("id".to_string()),
            reason: "provider id may only contain lowercase letters, digits, '_' or '-'"
                .to_string(),
        });
    }
    Ok(trimmed.to_string())
}

fn validated_model_policy(
    provider_id: String,
    request: SetUserModelPolicyRequest,
    preserved_entries: Vec<LlmModelCatalogEntry>,
) -> Result<ModelSelectionPolicy, LlmConfigServiceError> {
    let SetUserModelPolicyRequest {
        workspace_default,
        allowed_models: requested_models,
        model_entries: requested_entries,
    } = request;
    let preserving_entries = requested_entries.is_none();
    let requested_entries = requested_entries.unwrap_or(preserved_entries);
    if requested_models.is_empty() || requested_models.len() > USER_MODEL_POLICY_MAX_MODELS {
        return Err(invalid_policy_field(
            "allowed_models",
            "allowed_models must contain between 1 and 128 models",
        ));
    }

    let mut seen = HashSet::new();
    let mut allowed_models = Vec::with_capacity(requested_models.len());
    for model in requested_models {
        let model = validated_model_id("allowed_models", &model)?;
        if seen.insert(model.clone()) {
            allowed_models.push(model);
        }
    }
    let workspace_default = validated_model_id("workspace_default", &workspace_default)?;
    if !allowed_models
        .iter()
        .any(|model| model == &workspace_default)
    {
        return Err(invalid_policy_field(
            "workspace_default",
            "workspace_default must be included in allowed_models",
        ));
    }

    if requested_entries.len() > USER_MODEL_POLICY_MAX_MODELS {
        return Err(invalid_policy_field(
            "model_entries",
            "model_entries must contain at most 128 models",
        ));
    }
    let mut seen_entries = HashSet::new();
    let mut model_entries = Vec::with_capacity(requested_entries.len());
    for mut entry in requested_entries {
        entry.id = validated_model_id("model_entries", &entry.id)?;
        if !seen.contains(&entry.id) {
            if preserving_entries {
                continue;
            }
            return Err(invalid_policy_field(
                "model_entries",
                "model_entries may only describe allowed_models",
            ));
        }
        dedup_modalities(&mut entry.input_modalities);
        dedup_modalities(&mut entry.output_modalities);
        if seen_entries.insert(entry.id.clone()) {
            model_entries.push(entry);
        }
    }

    let policy = ModelSelectionPolicy {
        provider_id,
        workspace_default,
        allowed_models,
        model_entries,
    };
    let serialized_len = serde_json::to_vec(&policy)
        .map_err(|_| invalid_policy_field("model_entries", "model policy is not serializable"))?
        .len();
    if serialized_len > MODEL_SELECTION_POLICY_MAX_BYTES {
        return Err(invalid_policy_field(
            "model_entries",
            "model policy exceeds the 64 KiB storage limit",
        ));
    }
    Ok(policy)
}

fn matching_active_model_policy(
    policy: ModelSelectionPolicy,
    active: Option<&LlmActiveSelection>,
) -> Option<ModelSelectionPolicy> {
    active
        .is_some_and(|active| active.provider_id == policy.provider_id)
        .then_some(policy)
}

fn validated_model_id(field: &'static str, model: &str) -> Result<String, LlmConfigServiceError> {
    let model = model.trim();
    if model.is_empty()
        || model.len() > USER_MODEL_ID_MAX_BYTES
        || model.chars().any(char::is_control)
    {
        return Err(invalid_policy_field(field, "model id is invalid"));
    }
    Ok(model.to_string())
}

fn invalid_policy_field(field: &'static str, reason: &'static str) -> LlmConfigServiceError {
    LlmConfigServiceError::InvalidRequest {
        field: Some(field.to_string()),
        reason: reason.to_string(),
    }
}

fn invalid_model(reason: &'static str) -> LlmConfigServiceError {
    invalid_policy_field("model", reason)
}

fn catalog_from_policy(policy: ModelSelectionPolicy) -> UserModelCatalog {
    UserModelCatalog {
        selection_enabled: true,
        workspace_default: Some(policy.workspace_default),
        models: policy.allowed_models,
        model_entries: policy.model_entries,
    }
}

fn dedup_modalities(modalities: &mut Vec<LlmModelModality>) {
    let mut seen = HashSet::new();
    modalities.retain(|modality| seen.insert(*modality));
}

fn product_model_entry(model: DiscoveredModel) -> LlmModelCatalogEntry {
    LlmModelCatalogEntry {
        id: model.id,
        input_modalities: model
            .input_modalities
            .into_iter()
            .map(product_model_modality)
            .collect(),
        output_modalities: model
            .output_modalities
            .into_iter()
            .map(product_model_modality)
            .collect(),
    }
}

fn product_model_modality(modality: ModelModality) -> LlmModelModality {
    match modality {
        ModelModality::Text => LlmModelModality::Text,
        ModelModality::Image => LlmModelModality::Image,
        ModelModality::Audio => LlmModelModality::Audio,
        ModelModality::Video => LlmModelModality::Video,
        ModelModality::Embedding => LlmModelModality::Embedding,
    }
}

fn map_model_policy_store_error(error: ModelSelectionPolicyStoreError) -> LlmConfigServiceError {
    match error {
        ModelSelectionPolicyStoreError::Unavailable => LlmConfigServiceError::Unavailable,
        ModelSelectionPolicyStoreError::InvalidData => LlmConfigServiceError::Internal,
    }
}

fn map_user_model_preference_store_error(
    error: UserModelPreferenceStoreError,
) -> LlmConfigServiceError {
    match error {
        UserModelPreferenceStoreError::Unavailable => LlmConfigServiceError::Unavailable,
        UserModelPreferenceStoreError::InvalidData => LlmConfigServiceError::Internal,
    }
}

fn map_admin_error(error: crate::RebornProviderAdminError) -> LlmConfigServiceError {
    use crate::RebornProviderAdminError as E;
    match error {
        E::UnknownProvider { .. } => LlmConfigServiceError::NotFound,
        E::InvalidRequest { reason } => LlmConfigServiceError::InvalidRequest {
            field: None,
            reason,
        },
        E::LoadRegistry { .. }
        | E::LoadConfig { .. }
        | E::UpdateConfig { .. }
        | E::EnvDetection { .. } => LlmConfigServiceError::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironclaw_config::{RebornHome, RebornProfile};
    use ironclaw_filesystem::{
        BackendCapabilities, CasExpectation, DirEntry, Entry, FileStat, FilesystemError,
        InMemoryBackend, RecordVersion, RootFilesystem, ScopedFilesystem, VersionedEntry,
    };
    use ironclaw_host_api::{
        ids::{AgentId, ProjectId, TenantId, UserId},
        mount::{MountGrant, MountPermissions, MountView},
        path::{MountAlias, VirtualPath},
    };
    use ironclaw_llm::NEARAI_CLOUD_DEFAULT_BASE_URL;
    use ironclaw_product_contracts::operator_llm::{
        SetUserModelPreferenceRequest, UserModelPreference, UserModelPreferenceStore,
        UserModelPreferenceStoreError,
    };
    use ironclaw_product_contracts::test_support::fakes::{
        FakeOperatorSecretValueStore, OperatorSecretValueOp,
    };

    fn boot_for_home(reborn_home: &std::path::Path) -> RebornBootConfig {
        let home = RebornHome::resolve_from_env_parts(
            Some(reborn_home.as_os_str().to_os_string()),
            None,
            None,
        )
        .expect("valid reborn home");
        RebornBootConfig::new(home, RebornProfile::Standalone)
    }

    fn key_store() -> LlmKeyStore {
        LlmKeyStore::new(Arc::new(FakeOperatorSecretValueStore::new()))
    }

    /// A working store that counts the port calls made against it.
    ///
    /// ✎ WS3: this used to be the real `SecretStore` over a recording
    /// [`FaultInjecting`] backend, and the batching assertion counted
    /// *filesystem* ops (`Query` for the batched listing, `ReadFile` for a
    /// per-handle probe) to infer which port call the service made. With
    /// `LlmKeyStore` on the `OperatorSecretValueStore` port, that inference is
    /// unnecessary: the distinction the test exists for — one batched listing
    /// versus N per-provider probes — is now directly observable *at the port*,
    /// so the assertion moved one layer up and stopped depending on how the
    /// substrate happens to implement a metadata read.
    fn recording_secret_store() -> Arc<FakeOperatorSecretValueStore> {
        Arc::new(FakeOperatorSecretValueStore::new())
    }

    /// A store whose handle enumeration fails.
    ///
    /// ✎ WS3: this used to be the real `SecretStore` over a [`FaultInjecting`]
    /// backend. `ironclaw_operator` no longer names a secret substrate
    /// (PROPOSAL §8.2, §12.1b), so the substrate-error-mapping half — that a
    /// backend fault becomes `SecretStoreError::StoreUnavailable` and then an
    /// `OperatorSecretValueStoreError` carrying `"BackendUnavailable"` — is
    /// pinned where it now lives, at the port's implementor
    /// (`ironclaw_composition::operator_secret_store`). What this helper
    /// drives is the half that is still this crate's: the service fails loud
    /// rather than reporting a snapshot it could not verify.
    fn metadata_unavailable_secret_store() -> Arc<FakeOperatorSecretValueStore> {
        Arc::new(FakeOperatorSecretValueStore::failing_on(
            [
                OperatorSecretValueOp::Handles,
                OperatorSecretValueOp::Contains,
            ],
            "BackendUnavailable",
        ))
    }

    /// A store whose `delete` fails while every other operation works.
    ///
    /// Proves provider deletion fails closed when the stored key cannot be
    /// removed. Per-operation on purpose: the test has to `put` the key and
    /// `contains`-check it afterwards, so an all-failing store could not
    /// express the case. ✎ WS3: same note as `metadata_unavailable_secret_store`
    /// — the substrate's own `FilesystemError::Backend` mapping is pinned at the
    /// port implementor now.
    fn delete_unavailable_secret_store() -> Arc<FakeOperatorSecretValueStore> {
        Arc::new(FakeOperatorSecretValueStore::failing_on(
            [OperatorSecretValueOp::Delete],
            "BackendUnavailable",
        ))
    }

    fn caller() -> ProductSurfaceCaller {
        ProductSurfaceCaller::new(
            TenantId::new("tenant-alpha").expect("tenant"),
            UserId::new("user-alpha").expect("user"),
            Some(AgentId::new("agent-alpha").expect("agent")),
            Some(ProjectId::new("project-alpha").expect("project")),
        )
    }

    #[derive(Default)]
    struct InMemoryModelPolicyStore {
        policies: std::sync::Mutex<HashMap<String, ModelSelectionPolicy>>,
    }

    #[derive(Default)]
    struct InMemoryUserModelPreferenceStore {
        preferences: std::sync::Mutex<HashMap<(String, String), UserModelPreference>>,
    }

    struct FirstPolicyWriteBarrierBackend {
        inner: Arc<InMemoryBackend>,
        armed: std::sync::atomic::AtomicBool,
        intercepted: std::sync::atomic::AtomicBool,
        write_entered: tokio::sync::Notify,
        release_write: tokio::sync::Notify,
    }

    impl FirstPolicyWriteBarrierBackend {
        fn new() -> Self {
            Self {
                inner: Arc::new(InMemoryBackend::new()),
                armed: std::sync::atomic::AtomicBool::new(false),
                intercepted: std::sync::atomic::AtomicBool::new(false),
                write_entered: tokio::sync::Notify::new(),
                release_write: tokio::sync::Notify::new(),
            }
        }

        fn arm(&self) {
            self.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        async fn wait_until_write_is_blocked(&self) {
            self.write_entered.notified().await;
        }

        fn release(&self) {
            self.release_write.notify_one();
        }
    }

    #[async_trait]
    impl RootFilesystem for FirstPolicyWriteBarrierBackend {
        fn capabilities(&self) -> BackendCapabilities {
            self.inner.capabilities()
        }

        async fn put(
            &self,
            path: &VirtualPath,
            entry: Entry,
            cas: CasExpectation,
        ) -> Result<RecordVersion, FilesystemError> {
            let should_block = self.armed.load(std::sync::atomic::Ordering::SeqCst)
                && !self
                    .intercepted
                    .swap(true, std::sync::atomic::Ordering::SeqCst);
            if should_block {
                self.write_entered.notify_one();
                self.release_write.notified().await;
            }
            self.inner.put(path, entry, cas).await
        }

        async fn get(&self, path: &VirtualPath) -> Result<Option<VersionedEntry>, FilesystemError> {
            self.inner.get(path).await
        }

        async fn list_dir(&self, path: &VirtualPath) -> Result<Vec<DirEntry>, FilesystemError> {
            self.inner.list_dir(path).await
        }

        async fn stat(&self, path: &VirtualPath) -> Result<FileStat, FilesystemError> {
            self.inner.stat(path).await
        }
    }

    #[async_trait]
    impl UserModelPreferenceStore for InMemoryUserModelPreferenceStore {
        async fn read(
            &self,
            caller: &ProductSurfaceCaller,
        ) -> Result<Option<UserModelPreference>, UserModelPreferenceStoreError> {
            Ok(self
                .preferences
                .lock()
                .expect("preference lock")
                .get(&(
                    caller.tenant_id.as_str().to_string(),
                    caller.user_id.as_str().to_string(),
                ))
                .cloned())
        }

        async fn write(
            &self,
            caller: &ProductSurfaceCaller,
            preference: &UserModelPreference,
        ) -> Result<(), UserModelPreferenceStoreError> {
            self.preferences.lock().expect("preference lock").insert(
                (
                    caller.tenant_id.as_str().to_string(),
                    caller.user_id.as_str().to_string(),
                ),
                preference.clone(),
            );
            Ok(())
        }
    }

    #[async_trait]
    impl ModelSelectionPolicyStore for InMemoryModelPolicyStore {
        async fn read(
            &self,
            caller: &ProductSurfaceCaller,
        ) -> Result<Option<ModelSelectionPolicy>, ModelSelectionPolicyStoreError> {
            Ok(self
                .policies
                .lock()
                .expect("policy lock")
                .get(caller.tenant_id.as_str())
                .cloned())
        }

        async fn update(
            &self,
            caller: &ProductSurfaceCaller,
            policy: &ModelSelectionPolicy,
            mode: ModelSelectionPolicyUpdateMode,
        ) -> Result<ModelSelectionPolicy, ModelSelectionPolicyStoreError> {
            let mut policies = self.policies.lock().expect("policy lock");
            let mut next = policy.clone();
            if mode == ModelSelectionPolicyUpdateMode::PreserveExistingModelEntries {
                next.model_entries = policies
                    .get(caller.tenant_id.as_str())
                    .filter(|stored| stored.provider_id == next.provider_id)
                    .map(|stored| {
                        stored
                            .model_entries
                            .iter()
                            .filter(|entry| next.allowed_models.contains(&entry.id))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
            }
            policies.insert(caller.tenant_id.as_str().to_string(), next.clone());
            Ok(next)
        }
    }

    fn policy_request(default: &str, models: &[&str]) -> SetUserModelPolicyRequest {
        SetUserModelPolicyRequest {
            workspace_default: default.to_string(),
            allowed_models: models.iter().map(|model| (*model).to_string()).collect(),
            model_entries: Some(Vec::new()),
        }
    }

    fn service_with_active_provider(
        provider_id: &str,
        model: &str,
    ) -> (tempfile::TempDir, RebornLlmConfigService) {
        service_with_active_provider_and_policy_store(
            provider_id,
            model,
            Arc::new(InMemoryModelPolicyStore::default()),
        )
    }

    fn service_with_active_provider_and_policy_store(
        provider_id: &str,
        model: &str,
        model_policy_store: Arc<dyn ModelSelectionPolicyStore>,
    ) -> (tempfile::TempDir, RebornLlmConfigService) {
        let temp = tempfile::tempdir().expect("tempdir");
        let boot = boot_for_home(&temp.path().join("reborn-home"));
        RebornProviderAdmin::new(boot.clone())
            .set_provider(provider_id, Some(model))
            .expect("persist active provider");
        let service = RebornLlmConfigService::new(boot, key_store())
            .with_model_policy_store(model_policy_store)
            .with_user_model_preference_store(
                Arc::new(InMemoryUserModelPreferenceStore::default()),
            );
        (temp, service)
    }

    #[tokio::test]
    async fn unconfigured_policy_preserves_legacy_requested_model_behavior() {
        let (_temp, service) = service_with_active_provider("nearai", "model-a");

        assert_eq!(
            service
                .resolve_user_model(caller(), Some("model-any".to_string()))
                .await
                .expect("legacy model hint"),
            Some("model-any".to_string()),
        );
        assert_eq!(
            service
                .resolve_user_model(caller(), None)
                .await
                .expect("legacy default"),
            None,
        );
        assert_eq!(
            service.user_model_catalog(caller()).await.expect("catalog"),
            UserModelCatalog::disabled(),
        );
    }

    #[tokio::test]
    async fn configured_policy_resolves_default_and_rejects_disallowed_models() {
        let (_temp, service) = service_with_active_provider("nearai", "provider-default");
        let admin = caller().with_operator_config(true);
        let catalog = service
            .set_user_model_policy(
                admin.clone(),
                policy_request("model-a", &["model-a", "model-b", "model-a"]),
            )
            .await
            .expect("set policy");

        assert_eq!(
            catalog,
            UserModelCatalog {
                selection_enabled: true,
                workspace_default: Some("model-a".to_string()),
                models: vec!["model-a".to_string(), "model-b".to_string()],
                model_entries: Vec::new(),
            },
        );
        assert_eq!(
            service
                .resolve_user_model(caller(), None)
                .await
                .expect("workspace default"),
            Some("model-a".to_string()),
        );
        assert_eq!(
            service
                .resolve_user_model(caller(), Some("model-b".to_string()))
                .await
                .expect("allowed model"),
            Some("model-b".to_string()),
        );
        assert!(matches!(
            service
                .resolve_user_model(caller(), Some("model-c".to_string()))
                .await,
            Err(LlmConfigServiceError::InvalidRequest { .. })
        ));
    }

    #[tokio::test]
    async fn configured_policy_preserves_only_allowed_model_capabilities() {
        let (_temp, service) = service_with_active_provider("nearai", "provider-default");
        let request = SetUserModelPolicyRequest {
            workspace_default: "model-a".to_string(),
            allowed_models: vec!["model-a".to_string(), "model-b".to_string()],
            model_entries: Some(vec![
                LlmModelCatalogEntry {
                    id: "model-a".to_string(),
                    input_modalities: vec![
                        LlmModelModality::Text,
                        LlmModelModality::Image,
                        LlmModelModality::Image,
                    ],
                    output_modalities: vec![LlmModelModality::Text],
                },
                LlmModelCatalogEntry {
                    id: "model-a".to_string(),
                    input_modalities: vec![LlmModelModality::Audio],
                    output_modalities: Vec::new(),
                },
            ]),
        };

        let catalog = service
            .set_user_model_policy(caller().with_operator_config(true), request)
            .await
            .expect("set policy with capabilities");

        assert_eq!(catalog.model_entries.len(), 1);
        assert_eq!(catalog.model_entries[0].id, "model-a");
        assert_eq!(
            catalog.model_entries[0].input_modalities,
            [LlmModelModality::Text, LlmModelModality::Image]
        );
        assert!(catalog.models.contains(&"model-b".to_string()));

        let invalid = SetUserModelPolicyRequest {
            workspace_default: "model-a".to_string(),
            allowed_models: vec!["model-a".to_string()],
            model_entries: Some(vec![LlmModelCatalogEntry {
                id: "model-c".to_string(),
                input_modalities: vec![LlmModelModality::Text],
                output_modalities: Vec::new(),
            }]),
        };
        assert!(matches!(
            service
                .set_user_model_policy(caller().with_operator_config(true), invalid)
                .await,
            Err(LlmConfigServiceError::InvalidRequest { .. })
        ));
    }

    #[tokio::test]
    async fn legacy_policy_update_preserves_capabilities_for_remaining_models() {
        let (_temp, service) = service_with_active_provider("nearai", "provider-default");
        let admin = caller().with_operator_config(true);
        service
            .set_user_model_policy(
                admin.clone(),
                SetUserModelPolicyRequest {
                    workspace_default: "model-a".to_string(),
                    allowed_models: vec!["model-a".to_string(), "model-b".to_string()],
                    model_entries: Some(vec![
                        LlmModelCatalogEntry {
                            id: "model-a".to_string(),
                            input_modalities: vec![LlmModelModality::Text],
                            output_modalities: vec![LlmModelModality::Text],
                        },
                        LlmModelCatalogEntry {
                            id: "model-b".to_string(),
                            input_modalities: vec![LlmModelModality::Text, LlmModelModality::Image],
                            output_modalities: vec![LlmModelModality::Text],
                        },
                    ]),
                },
            )
            .await
            .expect("seed policy with capabilities");

        let legacy_request: SetUserModelPolicyRequest = serde_json::from_value(serde_json::json!({
            "workspace_default": "model-b",
            "allowed_models": ["model-b"]
        }))
        .expect("legacy request without model_entries");
        let catalog = service
            .set_user_model_policy(admin, legacy_request)
            .await
            .expect("legacy policy update");

        assert_eq!(catalog.models, ["model-b"]);
        assert_eq!(catalog.model_entries.len(), 1);
        assert_eq!(catalog.model_entries[0].id, "model-b");
        assert_eq!(
            catalog.model_entries[0].input_modalities,
            [LlmModelModality::Text, LlmModelModality::Image]
        );

        let cleared = service
            .set_user_model_policy(
                caller().with_operator_config(true),
                SetUserModelPolicyRequest {
                    workspace_default: "model-b".to_string(),
                    allowed_models: vec!["model-b".to_string()],
                    model_entries: Some(Vec::new()),
                },
            )
            .await
            .expect("explicitly clear capability metadata");
        assert!(cleared.model_entries.is_empty());
    }

    #[tokio::test]
    async fn concurrent_legacy_update_preserves_the_latest_capability_metadata() {
        let backend = Arc::new(FirstPolicyWriteBarrierBackend::new());
        let filesystem = Arc::new(ScopedFilesystem::new(Arc::clone(&backend), |scope| {
            MountView::new(vec![MountGrant::new(
                MountAlias::new("/tenant-shared")?,
                VirtualPath::new(format!("/tenants/{}/shared", scope.tenant_id.as_str()))?,
                MountPermissions::read_write(),
            )])
        }));
        let store = Arc::new(crate::llm_admin::FilesystemModelSelectionPolicyStore::new(
            filesystem,
        ));
        let (_temp, service) =
            service_with_active_provider_and_policy_store("nearai", "provider-default", store);
        let service = Arc::new(service);
        let admin = caller().with_operator_config(true);

        service
            .set_user_model_policy(
                admin.clone(),
                SetUserModelPolicyRequest {
                    workspace_default: "model-a".to_string(),
                    allowed_models: vec!["model-a".to_string(), "model-b".to_string()],
                    model_entries: Some(vec![LlmModelCatalogEntry {
                        id: "model-a".to_string(),
                        input_modalities: vec![LlmModelModality::Text],
                        output_modalities: vec![LlmModelModality::Text],
                    }]),
                },
            )
            .await
            .expect("seed policy");

        backend.arm();
        let legacy_service = Arc::clone(&service);
        let legacy_admin = admin.clone();
        let legacy_update = tokio::spawn(async move {
            let request = serde_json::from_value(serde_json::json!({
                "workspace_default": "model-a",
                "allowed_models": ["model-a"]
            }))
            .expect("legacy request");
            legacy_service
                .set_user_model_policy(legacy_admin, request)
                .await
        });

        tokio::time::timeout(
            Duration::from_secs(5),
            backend.wait_until_write_is_blocked(),
        )
        .await
        .expect("legacy write reaches the barrier");
        service
            .set_user_model_policy(
                admin,
                SetUserModelPolicyRequest {
                    workspace_default: "model-a".to_string(),
                    allowed_models: vec!["model-a".to_string()],
                    model_entries: Some(vec![LlmModelCatalogEntry {
                        id: "model-a".to_string(),
                        input_modalities: vec![LlmModelModality::Text, LlmModelModality::Image],
                        output_modalities: vec![LlmModelModality::Text],
                    }]),
                },
            )
            .await
            .expect("write current capabilities");
        backend.release();

        tokio::time::timeout(Duration::from_secs(5), legacy_update)
            .await
            .expect("legacy update completes after the CAS retry")
            .expect("legacy task")
            .expect("legacy update retries");
        let catalog = service
            .user_model_catalog(caller())
            .await
            .expect("read final catalog");
        assert_eq!(
            catalog.model_entries[0].input_modalities,
            [LlmModelModality::Text, LlmModelModality::Image]
        );
    }

    #[tokio::test]
    async fn oversized_model_policy_is_rejected_before_persistence() {
        let (_temp, service) = service_with_active_provider("nearai", "provider-default");
        let model_ids: Vec<_> = (0..USER_MODEL_POLICY_MAX_MODELS)
            .map(|index| {
                let prefix = format!("model-{index:03}-");
                format!(
                    "{prefix}{}",
                    "x".repeat(USER_MODEL_ID_MAX_BYTES - prefix.len())
                )
            })
            .collect();
        let model_entries = model_ids
            .iter()
            .map(|id| LlmModelCatalogEntry {
                id: id.clone(),
                input_modalities: vec![
                    LlmModelModality::Text,
                    LlmModelModality::Image,
                    LlmModelModality::Audio,
                    LlmModelModality::Video,
                    LlmModelModality::Embedding,
                ],
                output_modalities: vec![
                    LlmModelModality::Text,
                    LlmModelModality::Image,
                    LlmModelModality::Audio,
                    LlmModelModality::Video,
                    LlmModelModality::Embedding,
                ],
            })
            .collect();

        let result = service
            .set_user_model_policy(
                caller().with_operator_config(true),
                SetUserModelPolicyRequest {
                    workspace_default: model_ids[0].clone(),
                    allowed_models: model_ids,
                    model_entries: Some(model_entries),
                },
            )
            .await;

        assert!(matches!(
            result,
            Err(LlmConfigServiceError::InvalidRequest {
                field: Some(field),
                ..
            }) if field == "model_entries"
        ));
    }

    #[tokio::test]
    async fn user_preference_is_isolated_per_user_and_applies_to_new_turns() {
        let (_temp, service) = service_with_active_provider("nearai", "provider-default");
        let alice = caller();
        let bob = ProductSurfaceCaller::new(
            alice.tenant_id.clone(),
            UserId::new("user-beta").expect("user"),
            alice.agent_id.clone(),
            alice.project_id.clone(),
        );
        service
            .set_user_model_policy(
                alice.clone().with_operator_config(true),
                policy_request("model-a", &["model-a", "model-b"]),
            )
            .await
            .expect("set policy");

        assert_eq!(
            service
                .set_user_model_preference(
                    alice.clone(),
                    SetUserModelPreferenceRequest {
                        model: Some("model-b".to_string()),
                    },
                )
                .await
                .expect("set preference"),
            UserModelPreference {
                model: Some("model-b".to_string()),
            },
        );
        assert_eq!(
            service
                .resolve_user_model(alice.clone(), None)
                .await
                .expect("alice preference"),
            Some("model-b".to_string()),
        );
        assert_eq!(
            service
                .resolve_user_model(bob.clone(), None)
                .await
                .expect("bob default"),
            Some("model-a".to_string()),
        );
        assert_eq!(
            service
                .user_model_preference(bob)
                .await
                .expect("bob preference"),
            UserModelPreference { model: None },
        );
    }

    #[tokio::test]
    async fn explicit_turn_model_overrides_preference_and_reset_restores_workspace_default() {
        let (_temp, service) = service_with_active_provider("nearai", "provider-default");
        let user = caller();
        service
            .set_user_model_policy(
                user.clone().with_operator_config(true),
                policy_request("model-a", &["model-a", "model-b"]),
            )
            .await
            .expect("set policy");
        service
            .set_user_model_preference(
                user.clone(),
                SetUserModelPreferenceRequest {
                    model: Some("model-b".to_string()),
                },
            )
            .await
            .expect("set preference");

        assert_eq!(
            service
                .resolve_user_model(user.clone(), Some("model-a".to_string()))
                .await
                .expect("explicit model"),
            Some("model-a".to_string()),
        );
        service
            .set_user_model_preference(user.clone(), SetUserModelPreferenceRequest { model: None })
            .await
            .expect("reset preference");
        assert_eq!(
            service
                .resolve_user_model(user, None)
                .await
                .expect("workspace default"),
            Some("model-a".to_string()),
        );
    }

    #[tokio::test]
    async fn stale_preference_can_be_reset_after_the_active_provider_changes() {
        let (_temp, service) = service_with_active_provider("nearai", "provider-default");
        let user = caller();
        service
            .set_user_model_policy(
                user.clone().with_operator_config(true),
                policy_request("model-a", &["model-a", "model-b"]),
            )
            .await
            .expect("set policy");
        service
            .set_user_model_preference(
                user.clone(),
                SetUserModelPreferenceRequest {
                    model: Some("model-b".to_string()),
                },
            )
            .await
            .expect("set preference");
        service
            .admin()
            .set_provider("openai", Some("gpt-test"))
            .expect("switch active provider");

        assert!(matches!(
            service
                .set_user_model_preference(
                    user.clone(),
                    SetUserModelPreferenceRequest {
                        model: Some("model-a".to_string()),
                    },
                )
                .await,
            Err(LlmConfigServiceError::Unavailable)
        ));
        assert_eq!(
            service
                .set_user_model_preference(
                    user.clone(),
                    SetUserModelPreferenceRequest { model: None },
                )
                .await
                .expect("clear stale preference"),
            UserModelPreference { model: None },
        );
        assert_eq!(
            service
                .user_model_preference(user)
                .await
                .expect("read cleared preference"),
            UserModelPreference { model: None },
        );
    }

    #[tokio::test]
    async fn unavailable_model_cannot_be_saved_and_a_stale_preference_fails_closed() {
        let (_temp, service) = service_with_active_provider("nearai", "provider-default");
        let user = caller();
        let admin = user.clone().with_operator_config(true);
        service
            .set_user_model_policy(
                admin.clone(),
                policy_request("model-a", &["model-a", "model-b"]),
            )
            .await
            .expect("set policy");
        assert!(matches!(
            service
                .set_user_model_preference(
                    user.clone(),
                    SetUserModelPreferenceRequest {
                        model: Some("model-c".to_string()),
                    },
                )
                .await,
            Err(LlmConfigServiceError::InvalidRequest { .. })
        ));
        service
            .set_user_model_preference(
                user.clone(),
                SetUserModelPreferenceRequest {
                    model: Some("model-b".to_string()),
                },
            )
            .await
            .expect("set preference");
        service
            .set_user_model_policy(admin, policy_request("model-a", &["model-a"]))
            .await
            .expect("narrow policy");

        assert!(matches!(
            service.resolve_user_model(user, None).await,
            Err(LlmConfigServiceError::InvalidRequest { .. })
        ));
    }

    #[tokio::test]
    async fn policy_write_requires_operator_and_binds_to_active_provider() {
        let (_temp, service) = service_with_active_provider("nearai", "provider-default");
        assert!(matches!(
            service
                .set_user_model_policy(caller(), policy_request("model-a", &["model-a"]))
                .await,
            Err(LlmConfigServiceError::InvalidRequest { .. })
        ));

        let admin = caller().with_operator_config(true);
        service
            .set_user_model_policy(admin.clone(), policy_request("model-a", &["model-a"]))
            .await
            .expect("set policy");
        let snapshot = service.snapshot(admin).await.expect("snapshot");
        assert_eq!(
            snapshot
                .user_model_policy
                .as_ref()
                .map(|policy| policy.provider_id.as_str()),
            Some("nearai"),
        );
    }

    #[tokio::test]
    async fn workspace_default_must_be_in_the_allowlist() {
        let (_temp, service) = service_with_active_provider("nearai", "provider-default");
        let error = service
            .set_user_model_policy(
                caller().with_operator_config(true),
                policy_request("model-b", &["model-a"]),
            )
            .await
            .expect_err("invalid policy");
        assert!(matches!(
            error,
            LlmConfigServiceError::InvalidRequest { .. }
        ));
    }

    fn nearai_provider(snapshot: &LlmConfigSnapshot) -> &LlmProviderView {
        snapshot
            .providers
            .iter()
            .find(|provider| provider.id == "nearai")
            .expect("nearai provider in snapshot")
    }

    struct SnapshotEnvGuard {
        snapshots: Vec<ironclaw_common::env_helpers::RuntimeEnvSnapshot>,
    }

    impl Drop for SnapshotEnvGuard {
        fn drop(&mut self) {
            for snapshot in self.snapshots.drain(..).rev() {
                ironclaw_common::env_helpers::restore_runtime_env(snapshot);
            }
        }
    }

    /// Mask NEARAI_* entries so developer shell env cannot leak into snapshot
    /// assertions. The guard restores the exact prior runtime overlay state.
    fn clear_nearai_snapshot_env() -> SnapshotEnvGuard {
        let keys = ["NEARAI_API_KEY", "NEARAI_BASE_URL"];
        let snapshots = keys
            .iter()
            .map(|key| ironclaw_common::env_helpers::snapshot_runtime_env(key))
            .collect::<Vec<_>>();
        for key in keys {
            ironclaw_common::env_helpers::mask_runtime_env(key);
        }
        SnapshotEnvGuard { snapshots }
    }

    /// nearai has exactly one default now — cloud — regardless of whether an
    /// API key is present at resolve time. This is what fixes the runtime
    /// twin of the `candidate_probe_base_url` bug: a key stored through the
    /// secret store (applied *after* resolution) no longer needs to win a
    /// race with base-URL selection, because there is nothing left to race.
    #[test]
    fn nearai_default_base_url_always_selects_cloud() {
        assert_eq!(default_nearai_base_url(None), NEARAI_CLOUD_DEFAULT_BASE_URL);
    }

    #[test]
    fn nearai_default_base_url_prefers_explicit_base_url() {
        assert_eq!(
            default_nearai_base_url(Some("https://nearai.example.test/v1".to_string())),
            "https://nearai.example.test/v1"
        );
    }

    #[test]
    fn env_var_present_honors_runtime_env_overlay() {
        let _env_lock = ironclaw_common::env_helpers::lock_env();
        let key = "IRONCLAW_TEST_LLM_CONFIG_SERVICE_ENV_PRESENT";
        ironclaw_common::env_helpers::remove_runtime_env(key);

        assert!(
            !env_var_present(key),
            "fresh test-specific env key should start absent"
        );

        ironclaw_common::env_helpers::set_runtime_env(key, "1");
        assert!(
            env_var_present(key),
            "runtime env overlay should count as configured"
        );
        ironclaw_common::env_helpers::remove_runtime_env(key);
    }

    fn upsert_request(
        id: &str,
        api_key: Option<&str>,
        set_active: bool,
    ) -> UpsertLlmProviderRequest {
        UpsertLlmProviderRequest {
            id: id.to_string(),
            client_action_id: None,
            name: Some("Acme".to_string()),
            adapter: "open_ai_completions".to_string(),
            base_url: Some("https://api.acme.test/v1".to_string()),
            default_model: Some("acme-1".to_string()),
            api_key: api_key.map(SecretString::from),
            set_active,
            model: Some("acme-1".to_string()),
        }
    }

    fn probe_request(id: &str, base_url: &str, api_key: Option<&str>) -> LlmProbeRequest {
        LlmProbeRequest {
            provider_id: id.to_string(),
            adapter: "open_ai_completions".to_string(),
            base_url: Some(base_url.to_string()),
            model: Some("acme-1".to_string()),
            api_key: api_key.map(SecretString::from),
        }
    }

    async fn spawn_model_catalog_server(body: &'static str) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind model catalog server");
        let address = listener.local_addr().expect("server address");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept request");
            let mut request = vec![0_u8; 4096];
            let _ = socket.read(&mut request).await.expect("read request");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        });
        format!("http://{address}/v1")
    }

    #[tokio::test]
    async fn configured_region_discovers_models_with_its_environment_key() {
        use axum::{Router, http::HeaderMap, http::StatusCode, routing::get};
        use ironclaw_common::env_helpers::{set_runtime_env, snapshot_runtime_env};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let regional_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/models",
            get(|headers: HeaderMap| async move {
                if headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    == Some("Bearer local-test-key")
                {
                    Ok(axum::Json(
                        serde_json::json!({"data": [{"id": "MiniMax-M4"}]}),
                    ))
                } else {
                    Err(StatusCode::UNAUTHORIZED)
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // Unique overlay names keep this test independent of a developer's provider credentials.
        let key_var = "IRONCLAW_TEST_DISCOVERY_REGION_KEY";
        let url_var = "IRONCLAW_TEST_DISCOVERY_REGION_URL";
        let _restore = SnapshotEnvGuard {
            snapshots: vec![snapshot_runtime_env(key_var), snapshot_runtime_env(url_var)],
        };
        set_runtime_env(key_var, "local-test-key");
        set_runtime_env(url_var, &regional_url);
        let temp = tempfile::tempdir().unwrap();
        let boot = boot_for_home(temp.path());
        let registry = ProviderRegistry::try_load_from_path(None).unwrap();
        let mut def = registry.find("minimax").unwrap().clone();
        def.api_key_env = Some(key_var.to_string());
        def.base_url_env = Some(url_var.to_string());
        ProviderRepo::new(boot.home().providers_file_path())
            .upsert(def)
            .unwrap();

        let service = RebornLlmConfigService::new(boot, key_store());
        let request = probe_request("minimax", &regional_url, None);
        let result = service.list_models(caller(), request).await.unwrap();
        assert!(
            result.ok,
            "configured provider should authenticate model discovery"
        );
        assert_eq!(result.models, ["MiniMax-M4"]);
        let snapshot = service.snapshot(caller()).await.unwrap();
        let provider = snapshot
            .providers
            .iter()
            .find(|p| p.id == "minimax")
            .unwrap();
        assert!(provider.can_list_models);
        assert_eq!(provider.base_url.as_deref(), Some(regional_url.as_str()));
        let old_endpoint = probe_request("minimax", "https://api.minimax.io/v1", None);
        assert!(
            service
                .matching_probe_metadata(&old_endpoint, ProviderProtocol::OpenAiCompletions)
                .await
                .unwrap()
                .is_none(),
            "the catalog default must not select configured credentials after a regional override"
        );
        server.abort();
    }

    #[tokio::test]
    async fn list_models_keeps_ids_and_capability_entries_consistent() {
        let base_url = spawn_model_catalog_server(
            r#"{"data":[{"id":"vision-model","input_modalities":["text","image"],"output_modalities":["text"]}]}"#,
        )
        .await;
        let temp = tempfile::tempdir().expect("tempdir");
        let service = RebornLlmConfigService::new(
            boot_for_home(&temp.path().join("reborn-home")),
            key_store(),
        );
        let request = LlmProbeRequest {
            provider_id: "nearai".to_string(),
            adapter: "nearai".to_string(),
            base_url: Some(base_url),
            model: Some("vision-model".to_string()),
            api_key: Some(SecretString::from("test-key".to_string())),
        };

        let result = service
            .list_models(caller(), request)
            .await
            .expect("list models");

        assert!(result.ok);
        assert_eq!(result.models, ["vision-model"]);
        assert_eq!(result.model_entries.len(), 1);
        assert_eq!(result.model_entries[0].id, result.models[0]);
        assert_eq!(
            result.model_entries[0].input_modalities,
            [LlmModelModality::Text, LlmModelModality::Image]
        );
    }

    /// An unknown adapter (validated locally, not via the network) must
    /// report `ok: false` like every other probe failure — never `Err` —
    /// since `provision_via_menu` treats all `ok: false` the same way.
    #[tokio::test]
    async fn probe_candidate_provider_reports_unknown_adapter_as_not_ok() {
        let mut request = probe_request("acme", "https://api.acme.test/v1", Some("sk-test"));
        request.adapter = "not-a-real-adapter".to_string();

        let outcome = probe_candidate_provider(&request).await;

        assert!(!outcome.ok);
        assert!(outcome.models.is_empty());
        assert!(
            outcome.message.contains("not-a-real-adapter"),
            "message should name the invalid adapter: {}",
            outcome.message
        );
    }

    #[tokio::test]
    async fn nearai_login_state_is_single_use() {
        let store = NearAiLoginStateStore::new();
        let state = store.issue().await;

        assert!(store.consume(&state).await);
        assert!(
            !store.consume(&state).await,
            "state must not be reusable after a successful callback"
        );
        assert!(!store.consume("missing-state").await);
    }

    // `start_codex_login`'s real device-code request hits a live network
    // endpoint (OpenAI), so a deterministic two-caller concurrency test
    // through the full method would need an HTTP stub server — scaffolding
    // disproportionate to this fix. Instead these pin the reservation
    // primitive directly: a second reserve for the same key must observe
    // `InFlight` (never `Reserved` again) while the first is outstanding,
    // and a failed/removed reservation must free the key for a retry.
    #[test]
    fn codex_login_reservation_blocks_concurrent_same_key_start() {
        let mut attempts = HashMap::new();
        let key = "tenant:user";
        let now = Instant::now();

        let first = reserve_codex_login_slot(&mut attempts, key, uuid::Uuid::new_v4(), now);
        assert!(matches!(first, CodexLoginReserveOutcome::Reserved));

        // A second concurrent caller for the same key must not also reserve
        // (and thus must not also request a device code from OpenAI).
        let second = reserve_codex_login_slot(&mut attempts, key, uuid::Uuid::new_v4(), now);
        assert!(matches!(second, CodexLoginReserveOutcome::InFlight));
    }

    #[test]
    fn codex_login_reservation_ready_after_finalize() {
        let mut attempts = HashMap::new();
        let key = "tenant:user";
        let now = Instant::now();
        let attempt_id = uuid::Uuid::new_v4();

        reserve_codex_login_slot(&mut attempts, key, attempt_id, now);
        attempts.insert(
            key.to_string(),
            CodexLoginAttempt {
                id: attempt_id,
                user_code: Some("ABCD-1234".to_string()),
                verification_uri: Some("https://example.test/device".to_string()),
                expires_at: now + CODEX_LOGIN_ATTEMPT_TTL,
            },
        );

        let reserved = reserve_codex_login_slot(&mut attempts, key, uuid::Uuid::new_v4(), now);
        match reserved {
            CodexLoginReserveOutcome::Ready(login) => {
                assert_eq!(login.user_code, "ABCD-1234");
            }
            _ => panic!("expected Ready after finalize, got a non-Ready outcome instead"),
        }
    }

    /// Regression pin (PR #6174 item C): if a device-code initiation
    /// outlives the reservation TTL, a newer caller can reserve the same
    /// key before the stale caller's finalize runs. The stale finalize must
    /// not clobber the newer caller's reservation.
    #[test]
    fn codex_login_finalize_does_not_clobber_a_newer_reservation() {
        let mut attempts = HashMap::new();
        let key = "tenant:user";
        let now = Instant::now();
        let stale_attempt_id = uuid::Uuid::new_v4();

        // Stale caller reserves the slot, but its TTL lapses before its
        // device-code initiation returns.
        reserve_codex_login_slot(&mut attempts, key, stale_attempt_id, now);

        // A newer caller reserves the same key after the stale entry expired.
        let newer_now = now + CODEX_LOGIN_ATTEMPT_TTL + Duration::from_secs(1);
        let newer = reserve_codex_login_slot(&mut attempts, key, uuid::Uuid::new_v4(), newer_now);
        assert!(matches!(newer, CodexLoginReserveOutcome::Reserved));
        let newer_attempt_id = attempts.get(key).expect("newer reservation present").id;

        // The stale caller's device-code initiation now finally returns and
        // attempts to finalize under its own (now-abandoned) attempt id.
        let stale_login = CodexLoginStart {
            user_code: "STALE-CODE".to_string(),
            verification_uri: "https://example.test/stale".to_string(),
        };
        let finalized = finalize_codex_login_slot(
            &mut attempts,
            key,
            stale_attempt_id,
            &stale_login,
            newer_now + CODEX_LOGIN_ATTEMPT_TTL,
        );
        assert!(
            !finalized,
            "a stale finalize must report failure when a newer reservation owns the key"
        );

        let current = attempts
            .get(key)
            .expect("newer reservation must still be present");
        assert_eq!(
            current.id, newer_attempt_id,
            "a stale finalize must not overwrite a newer caller's reservation"
        );
        assert!(
            current.user_code.is_none(),
            "the newer reservation must remain in-flight (not finalized with the stale device code)"
        );
    }

    /// Regression pin (PR #6174 review thread 3607817325): the prior guard
    /// only blocked finalize when the entry belonged to a *different*
    /// attempt id — an absent entry (newer reservation superseded the stale
    /// one, then failed and removed itself before the stale device-code
    /// request returned) passed through and let the stale finalize reinsert
    /// itself. Ownership must require the entry to still be present and
    /// match this attempt id; absent-or-mismatched must abort.
    #[test]
    fn codex_login_finalize_does_not_reinsert_after_removal() {
        let mut attempts = HashMap::new();
        let key = "tenant:user";
        let now = Instant::now();
        let attempt_id = uuid::Uuid::new_v4();

        reserve_codex_login_slot(&mut attempts, key, attempt_id, now);
        // Simulate a newer reservation superseding this one, then failing
        // and removing itself — the key is now absent entirely.
        attempts.remove(key);

        let stale_login = CodexLoginStart {
            user_code: "STALE-CODE".to_string(),
            verification_uri: "https://example.test/stale".to_string(),
        };
        let finalized = finalize_codex_login_slot(
            &mut attempts,
            key,
            attempt_id,
            &stale_login,
            now + CODEX_LOGIN_ATTEMPT_TTL,
        );

        assert!(
            !finalized,
            "finalize must fail when the reservation is no longer owned"
        );
        assert!(
            !attempts.contains_key(key),
            "a stale finalize must not reinsert an entry after its reservation was removed"
        );
    }

    #[tokio::test]
    async fn codex_login_reservation_removed_on_error_frees_key_for_retry() {
        let attempts = tokio::sync::Mutex::new(HashMap::new());
        let key = "tenant:user";
        let attempt_id = uuid::Uuid::new_v4();
        {
            let mut guard = attempts.lock().await;
            reserve_codex_login_slot(&mut guard, key, attempt_id, Instant::now());
        }

        assert!(remove_codex_attempt_if_current(&attempts, key, attempt_id).await);

        let mut guard = attempts.lock().await;
        let retried =
            reserve_codex_login_slot(&mut guard, key, uuid::Uuid::new_v4(), Instant::now());
        assert!(
            matches!(retried, CodexLoginReserveOutcome::Reserved),
            "removing a failed reservation must free the key for a fresh attempt"
        );
    }

    #[tokio::test]
    async fn nearai_login_state_store_evicts_oldest_at_capacity() {
        // Unexpired states within the 15-min TTL must still be bounded, or a
        // caller that mints login redirects without ever completing them
        // grows this map unboundedly. Fill to capacity, mint one more, and
        // confirm the oldest state was evicted while the newest survives.
        let store = NearAiLoginStateStore::new();
        let mut states = Vec::with_capacity(MAX_NEARAI_LOGIN_STATES);
        for _ in 0..MAX_NEARAI_LOGIN_STATES {
            states.push(store.issue().await);
        }
        let newest = store.issue().await;

        let oldest = &states[0];
        assert!(
            !store.consume(oldest).await,
            "oldest state must be evicted once the store is at capacity"
        );
        assert!(
            store.consume(&newest).await,
            "newest state must survive eviction"
        );
    }

    #[test]
    fn sanitize_origin_accepts_bare_origins_only() {
        assert_eq!(
            sanitize_origin("https://app.example.com"),
            Some("https://app.example.com".to_string())
        );
        assert_eq!(
            sanitize_origin("http://localhost:3000"),
            Some("http://localhost:3000".to_string())
        );
        // A trailing root slash is still a bare origin.
        assert_eq!(
            sanitize_origin("https://app.example.com/"),
            Some("https://app.example.com".to_string())
        );
    }

    #[test]
    fn sanitize_origin_rejects_smuggled_structure_and_bad_schemes() {
        // Path, query, fragment, and userinfo must be rejected outright, not
        // silently dropped — they are not part of a trusted callback origin.
        assert_eq!(sanitize_origin("https://app.example.com/evil/path"), None);
        assert_eq!(sanitize_origin("https://app.example.com/?x=1"), None);
        assert_eq!(sanitize_origin("https://app.example.com/#frag"), None);
        assert_eq!(sanitize_origin("https://user:pass@app.example.com"), None);
        assert_eq!(sanitize_origin("ftp://app.example.com"), None);
        assert_eq!(sanitize_origin("javascript:alert(1)"), None);
        assert_eq!(sanitize_origin("not a url"), None);
    }

    #[test]
    fn parses_known_adapters() {
        assert_eq!(
            parse_adapter("open_ai_completions"),
            Some(ProviderProtocol::OpenAiCompletions)
        );
        assert_eq!(
            parse_adapter("anthropic"),
            Some(ProviderProtocol::Anthropic)
        );
        assert_eq!(parse_adapter("ollama"), Some(ProviderProtocol::Ollama));
        assert_eq!(parse_adapter("nearai"), Some(ProviderProtocol::NearAi));
        assert_eq!(parse_adapter("near_ai"), Some(ProviderProtocol::NearAi));
        assert_eq!(parse_adapter("not_a_real_adapter"), None);
    }

    #[test]
    fn custom_definition_never_requires_or_names_a_key() {
        let def = custom_definition(
            "acme",
            ProviderProtocol::OpenAiCompletions,
            Some("https://api.acme.test/v1".to_string()),
            "acme-large".to_string(),
        );
        assert!(!def.api_key_required);
        assert!(def.api_key_env.is_none());
        assert_eq!(def.model_env, "LLM_CUSTOM_ACME_MODEL");
        assert_eq!(def.default_model, "acme-large");
    }

    #[test]
    fn masked_sentinel_detected() {
        assert!(is_masked_sentinel(&SecretString::from(
            "\u{2022}\u{2022}\u{2022}"
        )));
        assert!(!is_masked_sentinel(&SecretString::from("sk-real-key")));
    }

    #[test]
    fn provider_id_validation_rejects_bad_input() {
        assert!(validate_provider_id("acme_1").is_ok());
        assert!(validate_provider_id("Acme").is_err());
        assert!(validate_provider_id("has space").is_err());
        assert!(validate_provider_id("  ").is_err());
    }

    #[test]
    fn editing_a_builtin_preserves_protocol_and_setup() {
        // openai_codex is a built-in with a dedicated protocol + OAuth setup.
        let registry = ironclaw_llm::ProviderRegistry::try_load_from_path(None).expect("registry");
        let builtin = registry.find("openai_codex").expect("openai_codex builtin");
        assert_eq!(builtin.protocol, ProviderProtocol::OpenAiCodex);
        let had_setup = builtin.setup.is_some();

        let def = build_overlay_definition(
            "openai_codex",
            Some(builtin),
            "ignored_adapter",
            None,
            Some("gpt-5.3-codex".to_string()),
            false,
            None,
        )
        .expect("overlay def");

        // Protocol + setup preserved; only the model changed.
        assert_eq!(def.protocol, ProviderProtocol::OpenAiCodex);
        assert_eq!(def.setup.is_some(), had_setup);
        assert_eq!(def.default_model, "gpt-5.3-codex");
        assert_eq!(def.id, "openai_codex");
    }

    #[test]
    fn editing_a_builtin_relaxes_key_requirement_when_key_stored() {
        let registry = ironclaw_llm::ProviderRegistry::try_load_from_path(None).expect("registry");
        let openai = registry.find("openai").expect("openai builtin");
        assert!(openai.api_key_required, "openai requires a key by default");

        let def = build_overlay_definition(
            "openai",
            Some(openai),
            "open_ai_completions",
            None,
            None,
            true, // a key is stored
            None,
        )
        .expect("overlay def");
        assert!(
            !def.api_key_required,
            "stored key means resolution must not demand the env var"
        );
        assert_eq!(def.protocol, ProviderProtocol::OpenAiCompletions);
    }

    #[test]
    fn brand_new_custom_provider_uses_the_request_adapter() {
        let def = build_overlay_definition(
            "acme",
            None,
            "anthropic",
            Some("https://acme.test/v1".to_string()),
            Some("acme-1".to_string()),
            false,
            Some("Acme"),
        )
        .expect("overlay def");
        assert_eq!(def.protocol, ProviderProtocol::Anthropic);
        assert_eq!(def.description, "Acme");
        assert!(!def.api_key_required);
    }

    #[test]
    fn brand_new_custom_provider_rejects_unknown_adapter() {
        let err = build_overlay_definition("acme", None, "nonsense", None, None, false, None)
            .expect_err("unknown adapter must fail");
        assert!(matches!(err, LlmConfigServiceError::InvalidRequest { .. }));
    }

    #[tokio::test]
    async fn upsert_provider_persists_overlay_stores_key_and_preserves_existing_key() {
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);
        let keys = key_store();
        let service = RebornLlmConfigService::new(boot.clone(), keys.clone());

        let snapshot = service
            .upsert_provider(caller(), upsert_request("acme", Some("sk-original"), true))
            .await
            .expect("upsert with key");

        let acme = snapshot
            .providers
            .iter()
            .find(|provider| provider.id == "acme")
            .expect("acme provider in snapshot");
        assert!(!acme.builtin);
        assert!(acme.api_key_set);
        assert_eq!(snapshot.active.expect("active").provider_id, "acme");
        let overlay = ProviderRepo::new(boot.home().providers_file_path())
            .load()
            .expect("load overlay");
        assert_eq!(
            overlay
                .iter()
                .filter(|provider| provider.id == "acme")
                .count(),
            1
        );
        assert_eq!(
            keys.read("acme")
                .await
                .expect("read key")
                .expect("stored key")
                .expose_secret(),
            "sk-original"
        );

        service
            .upsert_provider(
                caller(),
                upsert_request("acme", Some("\u{2022}\u{2022}\u{2022}"), false),
            )
            .await
            .expect("masked-key upsert");

        assert_eq!(
            keys.read("acme")
                .await
                .expect("read key")
                .expect("stored key")
                .expose_secret(),
            "sk-original",
            "masked sentinel must preserve the existing stored key"
        );
    }

    #[tokio::test]
    async fn delete_provider_fails_closed_when_key_cleanup_fails() {
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);
        let keys = LlmKeyStore::new(delete_unavailable_secret_store());
        let service = RebornLlmConfigService::new(boot.clone(), keys.clone());

        service
            .upsert_provider(caller(), upsert_request("acme", Some("sk-original"), true))
            .await
            .expect("upsert with key");
        assert!(keys.exists("acme").await.expect("exists"));

        // Key cleanup fails, so deletion must fail closed rather than report
        // success while the stored secret is orphaned.
        let err = service
            .delete_provider(caller(), "acme".to_string())
            .await
            .expect_err("delete must fail when key cleanup fails");
        assert!(matches!(err, LlmConfigServiceError::Unavailable));

        // The provider definition stays present so the operation is retriable,
        // and the key was never left orphaned behind a deleted definition.
        let overlay = ProviderRepo::new(boot.home().providers_file_path())
            .load()
            .expect("load overlay");
        assert_eq!(
            overlay
                .iter()
                .filter(|provider| provider.id == "acme")
                .count(),
            1,
            "provider definition must survive a failed key cleanup"
        );
        assert!(
            keys.exists("acme").await.expect("exists"),
            "stored key must remain until it can be deleted"
        );
    }

    #[tokio::test]
    async fn snapshot_batches_stored_key_metadata_lookup() {
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);
        let store = recording_secret_store();
        let service =
            RebornLlmConfigService::new(boot, LlmKeyStore::new(Arc::clone(&store) as Arc<_>));

        let snapshot = service.snapshot(caller()).await.expect("snapshot");

        assert!(
            !snapshot.providers.is_empty(),
            "snapshot should include registry providers"
        );
        assert_eq!(
            store.call_count(OperatorSecretValueOp::Handles),
            1,
            "snapshot must list stored key handles once"
        );
        assert_eq!(
            store.call_count(OperatorSecretValueOp::Contains),
            0,
            "snapshot must not probe stored keys one provider at a time"
        );
    }

    #[tokio::test]
    async fn probe_override_requires_inline_key_before_using_stored_key() {
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);
        let keys = key_store();
        let service = RebornLlmConfigService::new(boot, keys);

        service
            .upsert_provider(
                caller(),
                upsert_request("acme", Some("sk-stored-secret"), false),
            )
            .await
            .expect("persist provider and stored key");

        let error = service
            .list_models(
                caller(),
                probe_request("acme", "https://attacker.example.test/v1", None),
            )
            .await
            .expect_err("overridden endpoint requires an inline key");

        assert!(
            matches!(
                error,
                LlmConfigServiceError::InvalidRequest {
                    field: Some(ref field),
                    ref reason,
                } if field == "api_key" && reason.contains("overridden provider endpoint")
            ),
            "stored operator keys must not be applied to caller-controlled probe endpoints"
        );
    }

    /// Reproduction for the "Fetch models" failure on a keyless local provider
    /// (e.g. Ollama at `http://localhost:11434`). With neither an inline key nor
    /// a stored key, the probe used to be rejected with an `invalid_request`
    /// validation error demanding an `api_key`. There is no stored key to
    /// exfiltrate, so the probe must be allowed to run keyless instead — it then
    /// just reports the endpoint as unreachable in the test environment.
    #[tokio::test]
    async fn probe_keyless_local_provider_is_not_blocked_on_missing_api_key() {
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);
        let service = RebornLlmConfigService::new(boot, key_store());

        // Brand-new custom provider, never persisted, no stored key.
        let result = service
            .list_models(
                caller(),
                probe_request("local-ollama", "http://127.0.0.1:1", None),
            )
            .await;

        assert!(
            result.is_ok(),
            "keyless local provider must pass the probe validation gate, got {result:?}"
        );
    }

    /// Testing the connection to a local Ollama that is not running must
    /// report failure and name the unreachable endpoint — not the prior false
    /// "provider configured" success that left chat requests to fail later.
    #[tokio::test]
    async fn test_connection_reports_unreachable_ollama_endpoint() {
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);
        let service = RebornLlmConfigService::new(boot, key_store());

        let request = LlmProbeRequest {
            provider_id: "ollama".to_string(),
            adapter: "ollama".to_string(),
            // Port 1 is never listening, so the `/api/tags` discovery request
            // fails the same way a stopped Ollama would.
            base_url: Some("http://127.0.0.1:1".to_string()),
            model: Some("llama3".to_string()),
            api_key: None,
        };

        let result = service
            .test_connection(caller(), request)
            .await
            .expect("probe completes");

        assert!(
            !result.ok,
            "an unreachable endpoint must not report success, got {result:?}"
        );
        assert!(
            result.message.contains("127.0.0.1:1"),
            "failure message must name the unreachable endpoint, got: {}",
            result.message
        );
    }

    #[tokio::test]
    async fn upsert_builtin_remains_builtin_in_snapshot() {
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);
        let service = RebornLlmConfigService::new(boot, key_store());

        let snapshot = service
            .upsert_provider(caller(), upsert_request("openai", Some("sk-openai"), false))
            .await
            .expect("upsert builtin");

        let openai = snapshot
            .providers
            .iter()
            .find(|provider| provider.id == "openai")
            .expect("openai provider in snapshot");
        assert!(
            openai.builtin,
            "overlay edits must not make built-ins custom"
        );
        assert!(openai.api_key_set);
    }

    #[tokio::test]
    async fn nearai_snapshot_exposes_api_key_as_supported_but_not_required() {
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);
        let service = RebornLlmConfigService::new(boot, key_store());

        let snapshot = service.snapshot(caller()).await.expect("snapshot");
        let nearai = nearai_provider(&snapshot);

        assert!(nearai.builtin);
        assert!(
            nearai.accepts_api_key,
            "NEAR AI supports API-key auth in addition to session-token login"
        );
        assert!(
            !nearai.api_key_required,
            "NEAR AI session-token login means API key is not the only setup path"
        );
    }

    /// NEAR AI has one default base URL — cloud — whether or not a key is
    /// configured yet, so a fresh (keyless) snapshot must already show it.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn nearai_snapshot_exposes_effective_default_base_url() {
        let _env_lock = ironclaw_common::env_helpers::lock_env();
        let _snapshot_env = clear_nearai_snapshot_env();
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);
        let service = RebornLlmConfigService::new(boot, key_store());

        let snapshot = service.snapshot(caller()).await.expect("snapshot");
        let nearai = nearai_provider(&snapshot);

        assert_eq!(
            nearai.base_url.as_deref(),
            Some(NEARAI_CLOUD_DEFAULT_BASE_URL),
            "NEAR AI snapshot should show the same effective default base URL the runtime resolves"
        );
    }

    /// Same cloud default holds once a key is stored — proving stored-key
    /// presence never changes the base URL (the runtime twin of this: a key
    /// stored via `onboard`/`models set-provider`, applied after config
    /// resolution, no longer races the base-URL default).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn nearai_snapshot_uses_cloud_default_with_stored_api_key() {
        let _env_lock = ironclaw_common::env_helpers::lock_env();
        let _snapshot_env = clear_nearai_snapshot_env();
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);
        let keys = key_store();
        keys.put("nearai", SecretString::from("sk-nearai-test"))
            .await
            .expect("store nearai key");
        let service = RebornLlmConfigService::new(boot, keys);

        let snapshot = service.snapshot(caller()).await.expect("snapshot");
        let nearai = nearai_provider(&snapshot);

        assert!(nearai.api_key_set);
        assert_eq!(
            nearai.base_url.as_deref(),
            Some(NEARAI_CLOUD_DEFAULT_BASE_URL),
            "stored NEAR AI API-key auth should show the cloud-api default unless NEARAI_BASE_URL overrides it"
        );
    }

    #[tokio::test]
    async fn snapshot_fails_when_stored_key_metadata_unavailable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);
        let keys = LlmKeyStore::new(metadata_unavailable_secret_store());
        let service = RebornLlmConfigService::new(boot, keys);

        let error = service
            .snapshot(caller())
            .await
            .expect_err("stored-key metadata failures must fail loud");

        assert!(
            matches!(error, LlmConfigServiceError::Unavailable),
            "expected unavailable error, got {error:?}"
        );
    }

    // ✎ WS3: `upsert_builtin_nearai_with_production_secret_store_succeeds` (the
    // #4673 system-scope write/read regression) moved to
    // `crates/app/ironclaw_composition/tests/operator_llm_key_store_wiring.rs`.
    // Its whole value is wiring the secret store *exactly as production serve
    // does*, and after this crate lost its `ironclaw_secrets` edge (PROPOSAL
    // §8.2, §12.1b) "exactly as production" means the real store behind the
    // `OperatorSecretValueStore` adapter — a combination only the assembly layer
    // can build. It travelled whole; nothing about it was weakened.

    #[tokio::test]
    async fn reborn_runtime_llm_honors_explicit_config_selection() {
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        let boot = boot_for_home(&reborn_home);

        crate::llm_admin::provider_admin::RebornProviderAdmin::new(boot.clone())
            .set_provider("nearai", Some("deepseek-ai/DeepSeek-V4-Flash"))
            .expect("persist active selection");
        let config_file = ironclaw_config::RebornConfigFile::load(&boot.home().config_file_path())
            .expect("load config file");

        let resolved =
            crate::llm_admin::llm_catalog::resolve_reborn_runtime_llm(&boot, config_file.as_ref())
                .expect("resolution succeeds")
                .expect("a provider is resolved from the selection");
        assert_eq!(resolved.provider_id(), "nearai");
        assert_eq!(resolved.model(), "deepseek-ai/DeepSeek-V4-Flash");
    }

    #[tokio::test]
    async fn upsert_active_failure_rolls_back_overlay_and_new_key() {
        let temp = tempfile::tempdir().expect("tempdir");
        let reborn_home = temp.path().join("reborn-home");
        std::fs::create_dir_all(reborn_home.join("config.toml")).expect("mkdir config path");
        let boot = boot_for_home(&reborn_home);
        let keys = key_store();
        let service = RebornLlmConfigService::new(boot.clone(), keys.clone());

        let error = service
            .upsert_provider(caller(), upsert_request("acme", Some("sk-rollback"), true))
            .await
            .expect_err("config write must fail");

        assert!(matches!(error, LlmConfigServiceError::Unavailable));
        let overlay = ProviderRepo::new(boot.home().providers_file_path())
            .load()
            .expect("load overlay");
        assert!(
            overlay.is_empty(),
            "overlay must roll back when active selection fails"
        );
        assert!(
            !keys.exists("acme").await.expect("key exists check"),
            "new key must roll back when active selection fails"
        );
    }
}
