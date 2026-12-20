use crate::cli::{Cli, PermissionMode, invalid_permission_mode_error, invalid_sandbox_mode_error};
use anyhow::Result;
use zen_core::{PermissionSettings, SandboxMode, Settings};

pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_MODEL: &str = "nvidia/nemotron-3-ultra-550b-a55b:free";
pub const DEFAULT_MAX_TURNS: usize = 50;

/// Process-wide lock serializing tests that mutate process env vars.
///
/// `cargo test` runs the test threads of one test binary in parallel,
/// and env vars are process-global: a test in `budget.rs` setting
/// `ZEN_MAX_BUDGET_USD="not-a-number"` while a `model_picker` test
/// resolves config can flake the other test. Every test in this crate
/// that calls `set_var`/`remove_var` must hold this lock for the whole
/// mutation + assertion window (core-perfect phase 1, C1). Each test
/// binary has its own process, so this lock only serializes within
/// one binary — which is where the shared vars live.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// RAII guard restoring one env var's previous value on drop.
///
/// The manual `let old = var().ok(); ...; match old { ... }` restore
/// pattern only restores when the test runs to the end: a panic
/// mid-test (a failed assert, an `unwrap` on `Err`) leaves the var
/// changed for every later test in the same process. A guard restores
/// on drop, so it also runs during unwinding.
///
/// Callers must still hold [`env_lock`] for the whole mutation +
/// assertion window: the guard restores the value, it does not
/// serialize access. Async tests that keep a guard alive across an
/// `.await` hold [`env_lock`] across it too (with
/// `#[allow(clippy::await_holding_lock)]`), so no other test can
/// acquire the lock and observe a half-restored env.
///
#[cfg(test)]
#[must_use = "a guard dropped immediately restores the var at once; bind it for the whole test"]
pub(crate) struct EnvGuard {
    key: &'static str,
    old: Option<std::ffi::OsString>,
}

#[cfg(test)]
impl EnvGuard {
    /// Capture the current value of `key`, then set it to `value`.
    pub(crate) fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let old = std::env::var_os(key);
        // SAFETY: tests hold env_lock while mutating env (see the
        // struct docs); the key is a fixed test var.
        unsafe { std::env::set_var(key, value) };
        Self { key, old }
    }

    /// Capture the current value of `key`, then remove it.
    pub(crate) fn remove(key: &'static str) -> Self {
        let old = std::env::var_os(key);
        // SAFETY: same as `set` above.
        unsafe { std::env::remove_var(key) };
        Self { key, old }
    }

    /// Set several vars at once; the returned guards restore all of
    /// them when dropped.
    #[must_use]
    pub(crate) fn set_many(vars: &[(&'static str, &str)]) -> Vec<Self> {
        vars.iter().map(|(k, v)| Self::set(k, v)).collect()
    }

    /// Remove several vars at once; the returned guards restore all
    /// of them when dropped.
    #[must_use]
    pub(crate) fn remove_many(keys: &[&'static str]) -> Vec<Self> {
        keys.iter().map(|k| Self::remove(k)).collect()
    }
}

#[cfg(test)]
impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: same as `set` above; Drop runs on the test thread
        // while it still holds env_lock (async tests hold it across
        // their awaits too), so the restore is serialized.
        unsafe {
            match self.old.take() {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

/// Fail fast when the resolved route needs an API key and none is
/// configured (core-perfect phase 1, A1). Without this the session
/// opens normally and the first prompt dies with a raw `HTTP 401`.
/// Ollama and custom (unknown-provider) base URLs are exempt: a local
/// gateway may not need a key at all, and the headless mock tests run
/// keyless against a local server.
pub fn require_api_key_for_route(cfg: &ResolvedConfig) -> anyhow::Result<()> {
    if cfg.ollama || cfg.api_key().is_some() {
        return Ok(());
    }
    let Some(provider) = crate::models::provider_for_base_url(&cfg.base_url) else {
        return Ok(());
    };
    // A CodedError so the process exits AUTH (2), not the blanket
    // GENERAL (1): a missing key is an auth failure (B2 table).
    Err(crate::coded_error(
        crate::exit_code::AUTH,
        format!(
            "No API key is configured for {provider} (model {model} at {base_url}). Set ZEN_API_KEY, then run `zen doctor` to check.",
            provider = provider,
            model = cfg.model,
            base_url = cfg.base_url,
        ),
    ))
}

#[derive(Clone)]
pub struct ResolvedConfig {
    pub model: String,
    /// True when the session runs in auto model mode: the model was
    /// requested as `auto`, or no model was chosen anywhere (auto is
    /// the default). An explicitly pinned model - even the provider's
    /// default - is not auto (PR #72 review follow-up).
    pub model_auto: bool,

    pub btw_model: Option<String>,
    /// Merged "telemetry" setting ("off" opts out of the anonymous
    /// user counter, Viec 7); read from the settings extra map.
    pub telemetry: Option<String>,
    pub base_url: String,
    pub api_key: Option<String>,

    pub api_key_env: Option<String>,

    pub allow_private_network: bool,

    pub ollama: bool,
    pub fallback_models: Vec<String>,
    pub permissions: PermissionSettings,
    pub permission_mode: PermissionMode,
    /// Resolved OS-level sandbox mode for child processes (Phase 2 #12).
    pub sandbox_mode: SandboxMode,
    pub hooks: serde_json::Value,
    pub env: std::collections::HashMap<String, String>,
    pub auto_compact: Option<serde_json::Value>,

    pub auto_commit: bool,

    pub verify: Option<serde_json::Value>,

    /// Merged "lsp" setting (`diagnosticsAfterEdit`,
    /// `diagnosticsTimeoutSecs`, `diagnosticsDebounceMs` for the
    /// post-edit LSP feedback loop, P0 #4); read from the settings
    /// extra map.
    pub lsp: Option<serde_json::Value>,

    pub retry_max_wait_secs: u64,

    pub request_timeout_secs: Option<u64>,

    pub idle_timeout_secs: Option<u64>,

    pub tool_timeouts: std::collections::HashMap<String, u64>,

    pub max_continuations: usize,

    pub tool_bundle: zen_agent::ToolBundle,

    pub auto_archive_days: u64,

    pub max_parallel_tool_calls: usize,
    pub max_turns: usize,
    pub loop_stuck_k: usize,

    pub max_budget_usd: Option<f64>,

    pub budget_warn_at: Option<f64>,
    pub context_window: Option<u64>,
    pub loaded_sources: Vec<String>,
    pub warnings: Vec<String>,
    pub setting_sources: Vec<String>,
    pub bypass_forbidden: bool,

    pub folder_trusted: bool,

    /// Merged `zenMdExcludes` setting (SPEC C4.6): absolute-path
    /// globs of memory files to skip at session start.
    pub zen_md_excludes: Vec<String>,

    pub trust_skipped: Vec<String>,

    pub rate_gate: zen_agent::RateGateSettings,

    pub mention_token_budget: u64,
}

// NOTE: when adding a field to ResolvedConfig, add it to this impl too.
impl std::fmt::Debug for ResolvedConfig {
    // Issue #701: the derived Debug printed api_key in plaintext,
    // so any {:?} of the config (logs, error context, test output)
    // leaked the key. Print every other field, but never the key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedConfig")
            .field("model", &self.model)
            .field("model_auto", &self.model_auto)
            .field("btw_model", &self.btw_model)
            .field("telemetry", &self.telemetry)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("api_key_env", &self.api_key_env)
            .field("allow_private_network", &self.allow_private_network)
            .field("ollama", &self.ollama)
            .field("fallback_models", &self.fallback_models)
            .field("permissions", &self.permissions)
            .field("permission_mode", &self.permission_mode)
            .field("sandbox_mode", &self.sandbox_mode)
            .field("hooks", &self.hooks)
            .field("env", &self.env)
            .field("auto_compact", &self.auto_compact)
            .field("auto_commit", &self.auto_commit)
            .field("verify", &self.verify)
            .field("lsp", &self.lsp)
            .field("retry_max_wait_secs", &self.retry_max_wait_secs)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("idle_timeout_secs", &self.idle_timeout_secs)
            .field("tool_timeouts", &self.tool_timeouts)
            .field("max_continuations", &self.max_continuations)
            .field("tool_bundle", &self.tool_bundle)
            .field("auto_archive_days", &self.auto_archive_days)
            .field("max_parallel_tool_calls", &self.max_parallel_tool_calls)
            .field("max_turns", &self.max_turns)
            .field("loop_stuck_k", &self.loop_stuck_k)
            .field("max_budget_usd", &self.max_budget_usd)
            .field("budget_warn_at", &self.budget_warn_at)
            .field("context_window", &self.context_window)
            .field("loaded_sources", &self.loaded_sources)
            .field("warnings", &self.warnings)
            .field("setting_sources", &self.setting_sources)
            .field("bypass_forbidden", &self.bypass_forbidden)
            .field("folder_trusted", &self.folder_trusted)
            .field("zen_md_excludes", &self.zen_md_excludes)
            .field("trust_skipped", &self.trust_skipped)
            .field("rate_gate", &self.rate_gate)
            .field("mention_token_budget", &self.mention_token_budget)
            .finish()
    }
}

impl ResolvedConfig {
    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    pub fn llm_client(
        &self,
        sink: std::sync::Arc<dyn zen_core::EventSink>,
    ) -> std::sync::Arc<dyn zen_core::LlmBackend> {
        zen_agent::make_backend_with(
            self.base_url.clone(),
            self.api_key.clone(),
            sink,
            self.retry_max_wait_secs.saturating_mul(1000),
            self.http_timeouts(),
        )
    }

    pub fn http_timeouts(&self) -> zen_agent::HttpTimeouts {
        zen_agent::HttpTimeouts::from_secs(
            &self.base_url,
            self.request_timeout_secs,
            self.idle_timeout_secs,
        )
    }

    pub fn rate_gate_for(
        &self,
        home: Option<&std::path::Path>,
    ) -> (zen_agent::RateGateSettings, Option<std::path::PathBuf>) {
        let store_path = home.map(zen_agent::RateGate::default_store_path);
        (self.rate_gate.clone(), store_path)
    }

    pub fn gated_llm_client(
        &self,
        sink: std::sync::Arc<dyn zen_core::EventSink>,
        home: Option<&std::path::Path>,
    ) -> std::sync::Arc<dyn zen_core::LlmBackend> {
        self.gated_llm_client_for(&self.base_url, self.api_key.clone(), sink, home)
    }

    /// Build the rate-gated backend for an explicit provider endpoint
    /// and key (used by `/model` when a switch changes provider).
    pub fn gated_llm_client_for(
        &self,
        base_url: &str,
        api_key: Option<String>,
        sink: std::sync::Arc<dyn zen_core::EventSink>,
        home: Option<&std::path::Path>,
    ) -> std::sync::Arc<dyn zen_core::LlmBackend> {
        let client = zen_agent::make_backend_with(
            base_url.to_string(),
            api_key,
            sink,
            self.retry_max_wait_secs.saturating_mul(1000),
            zen_agent::HttpTimeouts::from_secs(
                base_url,
                self.request_timeout_secs,
                self.idle_timeout_secs,
            ),
        );
        let (settings, store_path) = self.rate_gate_for(home);
        std::sync::Arc::new(zen_agent::RateGate::new(
            client,
            base_url.to_string(),
            settings,
            store_path,
        ))
    }
}

pub fn tool_timeouts(v: Option<&serde_json::Value>) -> std::collections::HashMap<String, u64> {
    v.and_then(|v| v.as_object())
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n)))
                .collect()
        })
        .unwrap_or_default()
}

pub fn max_continuations(v: Option<&serde_json::Value>) -> usize {
    v.and_then(|v| v.as_u64())
        .map_or(zen_agent::DEFAULT_MAX_CONTINUATIONS, |n| n as usize)
}

fn tool_bundle(v: Option<&serde_json::Value>) -> zen_agent::ToolBundle {
    v.and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or_default()
}

pub fn sessions_auto_archive_days(v: Option<&serde_json::Value>) -> u64 {
    v.and_then(|v| v.get("autoArchiveDays"))
        .and_then(|n| n.as_u64())
        .unwrap_or(0)
}

pub fn api_timeout_secs(
    api: Option<&serde_json::Value>,
    key: &str,
    env: Option<&str>,
) -> Option<u64> {
    let num = |v: &serde_json::Value| {
        v.as_u64()
            .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
    };
    if let Some(n) = env
        .and_then(|e| e.trim().parse::<f64>().ok())
        .filter(|f| *f >= 0.0)
    {
        return Some(n as u64);
    }
    api.and_then(|a| a.get(key)).and_then(num)
}

pub fn max_parallel_tool_calls(v: Option<&serde_json::Value>) -> usize {
    v.and_then(|v| v.as_u64())
        .map_or(zen_agent::DEFAULT_MAX_PARALLEL_TOOL_CALLS, |n| n as usize)
        .max(1)
}

pub const DEFAULT_RETRY_MAX_WAIT_SECS: u64 = 300;

pub fn retry_max_wait_secs(retry: Option<&serde_json::Value>) -> u64 {
    retry
        .and_then(|r| r.get("maxWaitSecs"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
        })
        .unwrap_or(DEFAULT_RETRY_MAX_WAIT_SECS)
}

pub fn rate_gate_settings(cfg: &zen_core::RateGateFileConfig) -> zen_agent::RateGateSettings {
    zen_agent::RateGateSettings {
        enabled: cfg.enabled.unwrap_or(true),
        daily_limit: cfg.daily_limit.unwrap_or(zen_agent::DEFAULT_DAILY_LIMIT),
        limits: cfg.limits.clone(),
    }
}

pub fn merge_settings(base: &Settings, over: &Settings) -> Settings {
    let mut out = base.clone();
    if over.model.is_some() {
        out.model = over.model.clone();
    }
    if over.base_url.is_some() {
        out.base_url = over.base_url.clone();
    }
    if over.api_key_env.is_some() {
        out.api_key_env = over.api_key_env.clone();
    }
    dedup_append(&mut out.fallback_models, &over.fallback_models);
    dedup_append(&mut out.zen_md_excludes, &over.zen_md_excludes);

    dedup_append(&mut out.permissions.allow, &over.permissions.allow);
    dedup_append(&mut out.permissions.ask, &over.permissions.ask);
    dedup_append(&mut out.permissions.deny, &over.permissions.deny);
    if over.permissions.default_mode.is_some() {
        out.permissions.default_mode = over.permissions.default_mode.clone();
    }
    if over.permissions.sandbox_mode.is_some() {
        out.permissions.sandbox_mode = over.permissions.sandbox_mode.clone();
    }
    dedup_append(
        &mut out.permissions.additional_directories,
        &over.permissions.additional_directories,
    );

    for (k, v) in &over.env {
        out.env.insert(k.clone(), v.clone());
    }
    if let Some(obj) = over.hooks.as_object() {
        if !out.hooks.is_object() {
            out.hooks = serde_json::Value::Object(Default::default());
        }
        if let Some(dst) = out.hooks.as_object_mut() {
            for (k, v) in obj {
                dst.insert(k.clone(), v.clone());
            }
        }
    }
    if over.auto_compact.is_some() {
        out.auto_compact = over.auto_compact.clone();
    }
    if over.auto_commit.is_some() {
        out.auto_commit = over.auto_commit;
    }
    if over.max_turns.is_some() {
        out.max_turns = over.max_turns;
    }
    if over.context_window.is_some() {
        out.context_window = over.context_window;
    }

    if over.rate_gate.enabled.is_some() {
        out.rate_gate.enabled = over.rate_gate.enabled;
    }
    if over.rate_gate.daily_limit.is_some() {
        out.rate_gate.daily_limit = over.rate_gate.daily_limit;
    }
    for (k, v) in &over.rate_gate.limits {
        out.rate_gate.limits.insert(k.clone(), *v);
    }
    out
}

fn dedup_append<T: PartialEq + Clone>(target: &mut Vec<T>, source: &[T]) {
    for item in source {
        if !target.contains(item) {
            target.push(item.clone());
        }
    }
}

fn resolve_model(cli: &Cli, settings_model: Option<&str>) -> String {
    // A model id with stray surrounding whitespace (the PR #74
    // vector, fixed there only for `auto`) misses the catalog and
    // is sent to the gateway verbatim, failing every request with
    // an invalid-model error; a whitespace-only value is not a
    // model at all. Trim every source and treat blank as unset
    // (bug hunt C F5).
    if let Some(m) = &cli.model {
        let m = m.trim();
        if !m.is_empty() {
            return m.to_string();
        }
    }
    if let Ok(v) = std::env::var("ZEN_MODEL") {
        let v = v.trim();
        if !v.is_empty() {
            return v.to_string();
        }
    }
    settings_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

/// Canonicalize a base URL from any source: trim stray whitespace
/// and trailing slashes, so `https://openrouter.ai/api/v1/` and the
/// bare constant are the same URL everywhere (bug hunt C F4).
fn normalize_base_url(u: &str) -> String {
    u.trim().trim_end_matches('/').to_string()
}

/// A remote `base_url` must use https: an `http://` URL would send
/// the API key in plaintext. `http://` stays allowed for
/// localhost/loopback only, so the mock/headless tests keep running
/// against a local server (issue #700). Scheme-less values are left
/// alone: they predate this check and fail later at the HTTP layer.
fn check_base_url_scheme(u: &str) -> anyhow::Result<()> {
    let Some(rest) = u.split_once("://") else {
        return Ok(());
    };
    let (scheme, after) = rest;
    if scheme.eq_ignore_ascii_case("https") {
        return Ok(());
    }
    if !scheme.eq_ignore_ascii_case("http") {
        anyhow::bail!("refusing insecure base URL '{u}': remote base URLs must use https");
    }
    let authority = after.split(['/', '?', '#']).next().unwrap_or("");
    // Strip userinfo (`user:pass@host`): the host is what follows the
    // last '@', otherwise `http://127.0.0.1@evil.com` would pass as
    // loopback while the real host is evil.com (PR #708 review).
    let authority = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    }
    .trim_end_matches('.')
    .to_ascii_lowercase();
    // Parse the host as an IP and ask it directly: a prefix check
    // such as `starts_with("127.")` also matches the remote DNS name
    // `127.0.0.1.evil.com` (PR #708 review).
    let loopback = host == "localhost"
        || host.ends_with(".localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false);
    if loopback {
        return Ok(());
    }
    anyhow::bail!(
        "refusing insecure base URL '{u}': remote base URLs must use https (http is allowed only for localhost/loopback)"
    );
}

fn resolve_base_url(cli: &Cli, settings_url: Option<&str>) -> anyhow::Result<String> {
    let url = if let Some(u) = &cli.base_url {
        normalize_base_url(u)
    } else if let Ok(v) = std::env::var("ZEN_BASE_URL")
        && !v.trim().is_empty()
    {
        normalize_base_url(&v)
    } else {
        settings_url
            .filter(|s| !s.trim().is_empty())
            .map(normalize_base_url)
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
    };
    check_base_url_scheme(&url)?;
    Ok(url)
}

/// Route a catalog model to the provider that serves it: rewrite
/// `cfg.model` to the id that provider accepts, and - when the base
/// URL is still the default - point `base_url` and `api_key` at that
/// provider. A custom base URL is the user's explicit endpoint
/// choice: routing leaves the whole config untouched then, so a
/// catalog id is never rewritten for a gateway that would reject
/// the rewritten form (PR #71 review F2/F3). Returns Ok(true) when
/// the model was routed. Shared by the REPL and headless entry
/// points so every path sends an id its gateway accepts.
pub fn route_catalog_model(cfg: &mut ResolvedConfig) -> anyhow::Result<bool> {
    let routed = route_catalog_model_inner(cfg)?;
    normalize_fallback_models(cfg);
    Ok(routed)
}

fn route_catalog_model_inner(cfg: &mut ResolvedConfig) -> anyhow::Result<bool> {
    // Auto has no catalog meaning for the Ollama provider (PR #72
    // review follow-up): refuse here with the real reason instead of
    // letting the literal "auto" reach the Ollama readiness check,
    // which would report the misleading hint `ollama pull auto`.
    if cfg.ollama && crate::models::is_auto_model(&cfg.model) {
        anyhow::bail!(
            "model '{}' is not supported with the Ollama provider; \
             name a local model instead (e.g. --model ollama/qwen3-coder:30b)",
            cfg.model
        );
    }
    if cfg.ollama {
        return Ok(false);
    }
    // Auto mode (Leader tin 7962): `auto` means the current
    // provider's best free model. Resolve it to that entry's id
    // first so the routing below treats it like any catalog pick.
    if crate::models::is_auto_model(&cfg.model) {
        let Some(provider) = crate::models::provider_for_base_url(&cfg.base_url) else {
            anyhow::bail!(
                "model '{}' needs a known provider base URL; set a model id instead",
                cfg.model
            );
        };
        let Some(entry) = crate::models::provider_default_model(provider) else {
            anyhow::bail!("provider '{provider}' has no free model in the catalog");
        };
        cfg.model = entry.id.to_string();
    }
    let Some(entry) = crate::models::catalog_entry(&cfg.model) else {
        return Ok(false);
    };
    let Some(base_url) = crate::models::provider_base_url(entry.provider) else {
        return Ok(false);
    };
    if cfg.base_url == DEFAULT_BASE_URL && base_url != DEFAULT_BASE_URL {
        // Cross-provider: the request must carry that provider's key.
        if let Some(env) = crate::models::provider_api_key_env(entry.provider) {
            match std::env::var(env).ok().filter(|v| !v.is_empty()) {
                Some(key) => cfg.api_key = Some(key),
                None => anyhow::bail!(
                    "model '{}' needs its provider's key: set {} before starting",
                    entry.id,
                    env
                ),
            }
        }
        cfg.base_url = base_url.to_string();
        cfg.model = entry.gateway_id.to_string();
        return Ok(true);
    }
    if cfg.base_url == DEFAULT_BASE_URL || cfg.base_url == base_url {
        cfg.model = entry.gateway_id.to_string();
        return Ok(true);
    }
    Ok(false)
}

/// Bring `cfg.fallback_models` in line with the routed primary: the
/// fallback chain sends every candidate through the one client bound
/// to `cfg.base_url`, so a catalog fallback must be translated to
/// the gateway id its provider accepts (as the primary is), and a
/// catalog entry served by a different provider can only fail with
/// a 400 - drop it with a warning instead of letting it pose as a
/// working fallback (bug hunt B P2-4). A custom base URL has no
/// known provider, so nothing is dropped there.
fn normalize_fallback_models(cfg: &mut ResolvedConfig) {
    let provider = crate::models::provider_for_base_url(&cfg.base_url);
    cfg.fallback_models.retain(|id| {
        match (provider, crate::models::catalog_entry(id)) {
            (Some(p), Some(entry)) if entry.provider != p => {
                eprintln!(
                    "warning: fallback model '{id}' is served by provider '{}', not '{p}'; ignoring it",
                    entry.provider
                );
                false
            }
            _ => true,
        }
    });
    for id in &mut cfg.fallback_models {
        *id = crate::models::gateway_model_id(id).to_string();
    }
}

/// Route `cfg` to a catalog entry's provider: the model string that
/// provider accepts, that provider's base URL, and its key. Unlike
/// `route_catalog_model`, an explicit base URL does NOT win here: the
/// entry names a specific provider's model (a `/model` switch or a
/// slash-command `model:` pin), and sending it to another gateway
/// fails with HTTP 400 "Invalid Model Name" (PR #71). `home_api_key`
/// is the key resolved at startup for the configured route, restored
/// for the home provider (which has no dedicated env var). On error
/// (the provider key is unset) `cfg` is left untouched.
pub fn route_to_catalog_entry(
    cfg: &mut ResolvedConfig,
    entry: &crate::models::CatalogModel,
    home_api_key: &Option<String>,
) -> anyhow::Result<()> {
    let Some(base_url) = crate::models::provider_base_url(entry.provider) else {
        return Ok(());
    };
    let key = match crate::models::provider_api_key_env(entry.provider) {
        Some(env) => match std::env::var(env).ok().filter(|v| !v.is_empty()) {
            Some(k) => Some(k),
            None => anyhow::bail!(
                "model '{}' needs its provider's key: set {} before starting",
                entry.id,
                env
            ),
        },
        None => home_api_key.clone(),
    };
    cfg.base_url = base_url.to_string();
    cfg.api_key = key;
    cfg.model = entry.gateway_id.to_string();
    Ok(())
}

/// Resolve the API key for the configured route, and the env var it
/// came from. The provider named by `base_url` wins over the generic
/// `ZEN_API_KEY` (issue #668): a `ZEN_API_KEY` for another provider
/// must never be sent to this one. `ZEN_API_KEY` stays a fallback,
/// not an override. Returns the key and the env var that supplied it,
/// for the provider-mismatch error.
fn resolve_api_key_for_route(
    base_url: &str,
    api_key_env: Option<&str>,
) -> Option<(String, String)> {
    // The provider named by base_url wins: its own key env var is
    // checked first, so a key for another provider is never sent here.
    if let Some(provider) = crate::models::provider_for_base_url(base_url)
        && let Some(env) = crate::models::provider_api_key_env(provider)
        && let Ok(v) = std::env::var(env)
        && !v.is_empty()
    {
        return Some((v, env.to_string()));
    }
    // Generic fallback order (unchanged): ZEN_API_KEY, then
    // OPENAI_API_KEY, then the settings-level api_key_env.
    if let Ok(v) = std::env::var("ZEN_API_KEY")
        && !v.is_empty()
    {
        return Some((v, "ZEN_API_KEY".to_string()));
    }
    if let Ok(v) = std::env::var("OPENAI_API_KEY")
        && !v.is_empty()
    {
        return Some((v, "OPENAI_API_KEY".to_string()));
    }
    if let Some(env_name) = api_key_env
        && !env_name.is_empty()
        && let Ok(v) = std::env::var(env_name)
        && !v.is_empty()
    {
        return Some((v, env_name.to_string()));
    }
    None
}

/// Expected key prefix for a provider, when the provider's keys have
/// a distinctive one. Only providers with a stable, documented prefix
/// are listed: OpenRouter keys start with `sk-or-`, Anthropic keys
/// with `sk-ant-`. Providers without a distinctive prefix return
/// `None` and are never checked.
fn expected_key_prefix(provider: &str) -> Option<&'static str> {
    match provider {
        "openrouter" => Some("sk-or-"),
        "anthropic" => Some("sk-ant-"),
        _ => None,
    }
}

/// Fail fast when a generic key cannot belong to the provider named by
/// `base_url` (issue #668). A `ZEN_API_KEY` for another provider would
/// otherwise sail through config and die with a bare 401 at the first
/// prompt, while the hint blames the very variable that is set.
/// Keys that came from the provider's own env var are trusted as
/// explicit and are never checked here (a proxy or test key need not
/// match the public prefix). A key from the model-named provider's env
/// var is trusted only when catalog routing will really send it to
/// that provider: a catalog entry on the default base URL is
/// re-routed to its provider before any request, but with an
/// explicit base URL for a different provider the same key would be
/// sent to the wrong provider and die with a bare 401.
fn check_api_key_prefix(
    base_url: &str,
    key: &str,
    source: &str,
    model_key_env: Option<&str>,
    is_catalog_id: bool,
) -> anyhow::Result<()> {
    let Some(provider) = crate::models::provider_for_base_url(base_url) else {
        return Ok(());
    };
    let Some(prefix) = expected_key_prefix(provider) else {
        return Ok(());
    };
    // The provider's own env var is an explicit choice: trust it.
    if let Some(env) = crate::models::provider_api_key_env(provider)
        && source == env
    {
        return Ok(());
    }
    // The model-named provider's env var is trusted only when
    // catalog routing sends the key to that provider: a catalog
    // entry on the default base URL (see above).
    let model_env_trusted = is_catalog_id && base_url == DEFAULT_BASE_URL;
    if model_env_trusted
        && let Some(env) = model_key_env
        && source == env
    {
        return Ok(());
    }
    if key.starts_with(prefix) {
        return Ok(());
    }
    let env = crate::models::provider_api_key_env(provider).unwrap_or("its API key");
    anyhow::bail!(
        "{source} holds a key that is not a {provider} key ({provider} keys start with '{prefix}'); base_url is {base_url}. Set {env}, or change --base-url."
    )
}

fn resolve_permission_mode(
    cli: &Cli,
    default_mode: Option<&str>,
    bypass_forbidden: bool,
) -> Result<PermissionMode> {
    if let Some(m) = &cli.permission_mode {
        if bypass_forbidden && m == &PermissionMode::BypassPermissions {
            anyhow::bail!(
                "bypassPermissions mode is disabled by settings (disableBypassPermissionsMode)"
            );
        }
        return Ok(*m);
    }
    if let Some(m) = default_mode {
        let Some(parsed) = PermissionMode::parse(m) else {
            // A bad defaultMode in settings must fail loudly: silently
            // falling back to `default` hid typos and the unsupported
            // 'auto'/'manual' spellings (which never were real modes).
            anyhow::bail!(invalid_permission_mode_error(
                m,
                "settings (permissions.defaultMode)"
            ));
        };
        if bypass_forbidden && parsed == PermissionMode::BypassPermissions {
            anyhow::bail!(
                "bypassPermissions mode is disabled by settings (disableBypassPermissionsMode)"
            );
        }
        return Ok(parsed);
    }
    Ok(PermissionMode::Default)
}

/// Resolve the sandbox mode for child processes (Phase 2 #12), mirroring
/// `resolve_permission_mode`: the `--sandbox` flag wins, then
/// `permissions.sandboxMode` from settings, then the platform default
/// (Linux `workspace-write`, anything else `off`). A bad settings value
/// fails loudly instead of silently falling back, so typos surface.
fn resolve_sandbox_mode(cli: &Cli, sandbox_mode: Option<&str>) -> Result<SandboxMode> {
    if let Some(m) = &cli.sandbox {
        return Ok(*m);
    }
    if let Some(m) = sandbox_mode {
        let Some(parsed) = SandboxMode::parse(m) else {
            anyhow::bail!(invalid_sandbox_mode_error(
                m,
                "settings (permissions.sandboxMode)"
            ));
        };
        return Ok(parsed);
    }
    Ok(SandboxMode::default_for_platform())
}

fn sources_filter(raw: &Option<String>) -> Option<Vec<String>> {
    raw.as_ref().map(|s| {
        s.split(',')
            .map(|p| p.trim().to_lowercase())
            .filter(|p| !p.is_empty())
            .collect::<Vec<String>>()
    })
}

fn split_rules(inputs: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in inputs {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !out.contains(&trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

pub fn resolve_config(cli: &Cli, cwd: &std::path::Path) -> anyhow::Result<ResolvedConfig> {
    resolve_config_with_home(cli, cwd, dirs::home_dir().as_deref())
}

/// Project and local settings are honored only in a trusted folder.
/// Otherwise the project layers are reported as skipped, so checking out
/// an unfamiliar repository cannot silently change the model, API keys,
/// permissions, or hooks used for the session.
pub fn resolve_config_with_home(
    cli: &Cli,
    cwd: &std::path::Path,
    home: Option<&std::path::Path>,
) -> anyhow::Result<ResolvedConfig> {
    let enabled_sources: Vec<String> = match &cli.setting_sources {
        Some(s) => s
            .split(',')
            .map(|p| p.trim().to_lowercase())
            .filter(|p| !p.is_empty())
            .collect(),
        None => vec![
            "user".to_string(),
            "project".to_string(),
            "local".to_string(),
        ],
    };
    let sources_opt = sources_filter(&cli.setting_sources);
    let folder_trusted = folder_trusted(cli, cwd, home);
    let loaded = zen_ext::load_settings_trust(
        cwd,
        home,
        cli.settings.as_deref(),
        sources_opt.as_deref(),
        folder_trusted,
    );
    let trust_skipped = if folder_trusted {
        Vec::new()
    } else {
        zen_ext::gated_project_config(cwd)
    };
    let merged = loaded.settings;
    let loaded_sources = loaded.sources;
    let mut warnings = loaded.warnings;

    if !cli.print {
        for w in &warnings {
            eprintln!("warning: {}", w);
        }
    }

    let raw_model = resolve_model(cli, merged.model.as_deref());
    // Auto model mode (PR #72 review follow-up): on when the model
    // was requested as `auto` or when no model was chosen anywhere -
    // an explicit pin of the provider's default model is still a pin.
    let model_auto = crate::models::is_auto_model(&raw_model)
        || (cli.model.is_none()
            && std::env::var("ZEN_MODEL")
                .map(|v| v.is_empty())
                .unwrap_or(true)
            && merged.model.as_deref().is_none_or(|s| s.is_empty()));
    let btw_model = cli
        .btw_model
        .clone()
        .or_else(|| crate::btw::settings_btw_model(&merged.extra));
    let telemetry = merged
        .extra
        .get("telemetry")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    // Catalog ids win over direct provider routing (bug hunt fix #4):
    // `google/gemma-4-31b-it:free` is a free-pool catalog entry,
    // but its `google/` prefix is also a registry provider, so
    // ModelSpec::parse would strip it and route_direct would send it to
    // the paid Google API. Check the catalog first; only non-catalog
    // ids take the direct path.
    let is_catalog_id = crate::models::catalog_entry(&raw_model).is_some();
    // A known provider whose endpoint cannot resolve is a hard error
    // (issue #346): falling back to the default gateway would silently
    // discard the provider, model and key env. Catalog ids are checked
    // first above, so they never reach this parse.
    let spec = zen_agent::providers::ModelSpec::parse(&raw_model, DEFAULT_BASE_URL, false)
        .map_err(anyhow::Error::msg)?;
    let provider_key = spec
        .api_key_env
        .as_deref()
        .and_then(|e| std::env::var(e).ok())
        .filter(|v| !v.is_empty());
    let route_direct = spec.provider != "default" && provider_key.is_some() && !is_catalog_id;
    let model = if route_direct {
        spec.model.clone()
    } else {
        raw_model.clone()
    };
    let mut base_url = resolve_base_url(cli, merged.base_url.as_deref())?;
    if route_direct {
        let base_url_was_default = cli.base_url.is_none()
            && std::env::var("ZEN_BASE_URL")
                .map(|v| v.is_empty())
                .unwrap_or(true)
            && merged.base_url.as_deref().is_none_or(|u| u.is_empty())
            && base_url == DEFAULT_BASE_URL;
        if base_url_was_default {
            base_url = spec.base_url.clone();
        }
    } else if spec.provider != "default"
        && spec.provider != "ollama"
        && !is_catalog_id
        && (cli.model.is_some()
            || std::env::var("ZEN_MODEL")
                .map(|v| !v.is_empty())
                .unwrap_or(false))
    {
        warnings.push(format!(
            "provider '{}' recognized but {} is not set; sending '{}' to the default gateway",
            spec.provider,
            spec.api_key_env.as_deref().unwrap_or("its API key"),
            raw_model,
        ));
        warnings.push(format!(
            "set {} for direct routing to {}",
            spec.api_key_env.as_deref().unwrap_or("the API key"),
            spec.provider,
        ));
    }
    // The provider named by base_url wins over ZEN_API_KEY (issue
    // #668). `provider_key` above already covers the model-named
    // provider; this covers the base_url-named provider (a catalog
    // model, or a model string that names no provider). A generic key
    // whose prefix cannot belong to that provider is a configuration
    // error, not a 401 to discover at the first prompt.
    let model_key_env = spec.api_key_env.clone();
    let (api_key, api_key_source): (Option<String>, Option<String>) = match provider_key {
        Some(k) => (Some(k), model_key_env.clone()),
        None => resolve_api_key_for_route(&base_url, merged.api_key_env.as_deref())
            .map(|(k, s)| (Some(k), Some(s)))
            .unwrap_or((None, None)),
    };
    if let (Some(key), Some(source)) = (&api_key, &api_key_source) {
        check_api_key_prefix(
            &base_url,
            key,
            source,
            model_key_env.as_deref(),
            is_catalog_id,
        )?;
    }

    // Issue #284: --provider used to accept only "ollama" and reject the
    // provider the binary actually uses by default. Validate against the
    // real set instead: ollama (local runtime) plus every provider in
    // the zen-agent registry (models::canonical_provider). Provider names
    // are user-facing, so casing must not change the meaning: normalize
    // to the canonical name first, so "OpenRouter"/"Ollama" work too.
    let provider = cli
        .provider
        .clone()
        .or_else(|| std::env::var("ZEN_PROVIDER").ok().filter(|s| !s.is_empty()))
        .map(|p| {
            if p.eq_ignore_ascii_case("ollama") {
                "ollama".to_string()
            } else if let Some(canonical) = crate::models::canonical_provider(&p) {
                canonical.to_string()
            } else {
                p
            }
        });
    if let Some(p) = provider.as_deref()
        && p != "ollama"
        && crate::models::canonical_provider(p).is_none()
    {
        anyhow::bail!(
            "unknown --provider '{p}' (supported providers: {})",
            crate::models::supported_provider_names().join(", ")
        );
    }
    let base_url_explicit = cli.base_url.is_some()
        || std::env::var("ZEN_BASE_URL")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
        || merged.base_url.as_deref().is_some_and(|s| !s.is_empty());
    // --provider <name> routes to that provider's endpoint unless the
    // base URL was set explicitly (mirrors the ollama path below); the
    // key comes from the provider's key env, or none when it is unset
    // (B-655: openrouter used to be the only provider with a route
    // here, so every other registry provider was accepted by the gate
    // above and then silently sent to the default gateway).
    // Ollama is excluded: apply_ollama_routing below owns its route.
    let (base_url, api_key) = match provider.as_deref() {
        Some(p)
            if p != "ollama"
                && crate::models::canonical_provider(p).is_some()
                && !base_url_explicit =>
        {
            let Some(url) = crate::models::provider_base_url_resolved(p) else {
                // Today only cloudflare's endpoint is a template, and
                // it needs CLOUDFLARE_ACCOUNT_ID (issue #346).
                anyhow::bail!(
                    "provider '{p}' cannot resolve its endpoint URL: CLOUDFLARE_ACCOUNT_ID is not set, empty, or not a valid 32-character hex account ID"
                );
            };
            (
                url,
                crate::models::provider_api_key_env(p)
                    .and_then(|e| std::env::var(e).ok())
                    .filter(|v| !v.is_empty()),
            )
        }
        _ => (base_url, api_key),
    };
    let (model, base_url, api_key, ollama) = crate::ollama::apply_ollama_routing(
        provider.as_deref() == Some("ollama"),
        &model,
        &base_url,
        base_url_explicit,
        api_key,
        &crate::ollama::ollama_base_url(),
    );
    if ollama && model.is_empty() {
        anyhow::bail!(
            "empty model name after 'ollama/' prefix (e.g. --model ollama/qwen3-coder:30b)"
        );
    }

    // Bug hunt R2, issue #167: a malformed model id used to be POSTed
    // verbatim to /chat/completions and only fail at the provider (or
    // after a full retry when the provider was unreachable). Reject it
    // here, before any network call, as a validation error (exit 4).
    // Format only, not a catalog allowlist: unknown ids are legitimate
    // (any free-pool id, Ollama local model, custom gateway id), so
    // only the shape is checked - see models::invalid_model_reason.
    // This runs after Ollama routing, so the stripped bare id is what
    // is checked, and after resolve_model, so a blank env/settings
    // value still means "unset" (only an explicit --model "" below is
    // an error, because it must not silently run the default model).
    if cli.model.as_deref().is_some_and(|m| m.trim().is_empty()) {
        return Err(crate::coded_error(
            crate::exit_code::VALIDATION,
            "invalid model '': --model needs a model id; omit the flag to use the default model",
        ));
    }
    if let Some(reason) = crate::models::invalid_model_reason(&model) {
        return Err(crate::coded_error(
            crate::exit_code::VALIDATION,
            crate::models::invalid_model_message(&model, &reason),
        ));
    }

    // The /btw side question runs on the main backend, which is
    // bound to this base URL's provider: a btw model written as a
    // catalog id must be translated like every other model, and a
    // catalog entry from another provider can never be served
    // here - fall back to the main model with a warning instead of
    // sending a foreign id to the gateway (bug hunt C F6; the
    // fallbackModels half of F6 is covered by the B P2-4 fix).
    let btw_model = btw_model.map(|m| {
        let trimmed = m.trim().to_string();
        let provider = crate::models::provider_for_base_url(&base_url);
        match (provider, crate::models::catalog_entry(&trimmed)) {
            (Some(p), Some(e)) if e.provider != p => {
                warnings.push(format!(
                    "btw model '{trimmed}' is served by provider '{}', not '{}'; /btw will use the main model",
                    e.provider, p
                ));
                model.clone()
            }
            _ => crate::models::gateway_model_id(&trimmed).to_string(),
        }
    });

    let mut cli_allow = split_rules(&cli.allowed_tools);
    let mut cli_deny = split_rules(&cli.disallowed_tools);

    let mut allow = merged.permissions.allow.clone();
    dedup_append(&mut allow, &cli_allow);
    cli_allow = allow;
    let mut deny = merged.permissions.deny.clone();
    dedup_append(&mut deny, &cli_deny);
    cli_deny = deny;

    let permission_mode = resolve_permission_mode(
        cli,
        merged.permissions.default_mode.as_deref(),
        loaded.bypass_forbidden,
    )?;

    let sandbox_mode = resolve_sandbox_mode(cli, merged.permissions.sandbox_mode.as_deref())?;

    let max_turns = cli
        .max_turns
        .or(merged.max_turns)
        .unwrap_or(DEFAULT_MAX_TURNS);

    // Issue #389: a settings file must never disable the loop guard
    // (K = 0), so the file value is floored at MIN_LOOP_STUCK_K. An
    // explicit --loop-stuck-k flag is the user's own per-invocation
    // choice - its documented "0 disables the guard" still applies.
    let loop_stuck_k = cli
        .loop_stuck_k
        .or(merged
            .loop_stuck_k
            .map(|k| k.max(zen_agent::loop_guard::MIN_LOOP_STUCK_K)))
        .unwrap_or(zen_agent::loop_guard::DEFAULT_LOOP_STUCK_K);

    Ok(ResolvedConfig {
        model,
        model_auto,
        btw_model,
        telemetry,
        base_url,
        api_key,
        api_key_env: merged.api_key_env.clone(),
        allow_private_network: merged.allow_private_network,
        ollama,
        fallback_models: merged
            .fallback_models
            .iter()
            .map(|m| {
                crate::ollama::strip_ollama_prefix(m)
                    .unwrap_or(m)
                    .to_string()
            })
            .collect(),
        permissions: PermissionSettings {
            allow: cli_allow,
            ask: merged.permissions.ask.clone(),
            deny: cli_deny,
            default_mode: Some(permission_mode.as_str().to_string()),
            additional_directories: merged.permissions.additional_directories.clone(),
            sandbox_mode: Some(sandbox_mode.as_str().to_string()),
            classifier: merged.permissions.classifier.clone(),
        },
        permission_mode,
        sandbox_mode,

        hooks: if merged.extra.get("disableAllHooks") == Some(&serde_json::Value::Bool(true)) {
            serde_json::json!({})
        } else {
            merged.hooks.clone()
        },
        env: merged.env.clone(),
        auto_compact: merged.auto_compact.clone(),
        auto_commit: merged.auto_commit.unwrap_or(false),
        verify: merged.extra.get("verify").cloned(),
        lsp: merged.extra.get("lsp").cloned(),
        retry_max_wait_secs: retry_max_wait_secs(merged.extra.get("retry")),
        request_timeout_secs: api_timeout_secs(
            merged.extra.get("api"),
            "timeoutSecs",
            std::env::var("ZEN_REQUEST_TIMEOUT").ok().as_deref(),
        ),
        idle_timeout_secs: api_timeout_secs(
            merged.extra.get("api"),
            "idleTimeoutSecs",
            std::env::var("ZEN_IDLE_TIMEOUT").ok().as_deref(),
        ),
        tool_timeouts: tool_timeouts(merged.extra.get("toolTimeouts")),
        max_continuations: max_continuations(merged.extra.get("maxContinuations")),
        tool_bundle: tool_bundle(merged.extra.get("toolBundle")),
        auto_archive_days: sessions_auto_archive_days(merged.extra.get("sessions")),
        max_parallel_tool_calls: max_parallel_tool_calls(merged.extra.get("maxParallelToolCalls")),
        max_turns,
        loop_stuck_k,
        max_budget_usd: merged.extra.get("maxBudgetUsd").and_then(|v| v.as_f64()),
        budget_warn_at: merged.extra.get("budgetWarnAt").and_then(|v| v.as_f64()),
        context_window: merged.context_window,
        loaded_sources,
        warnings,
        setting_sources: enabled_sources.clone(),
        bypass_forbidden: loaded.bypass_forbidden,
        folder_trusted,
        zen_md_excludes: merged.zen_md_excludes.clone(),
        trust_skipped,
        rate_gate: rate_gate_settings(&merged.rate_gate),
        mention_token_budget: crate::mentions::mention_token_budget(merged.extra.get("mentions")),
    })
}

/// A folder counts as trusted if any one of these holds: the explicit
/// --trust-folder flag, the trust environment variable, or a previously
/// stored trust record for this folder.
pub fn folder_trusted(cli: &Cli, cwd: &std::path::Path, home: Option<&std::path::Path>) -> bool {
    cli.trust_folder || zen_ext::trust_env_set() || zen_ext::is_folder_trusted(cwd, home)
}

/// Every env var that can change what `resolve_config*` returns.
/// Tests must start from none of them set, otherwise the ambient
/// shell (or a CI job that exports ZEN_*) decides the result.
#[cfg(test)]
pub(crate) const CONFIG_ENV: &[&str] = &[
    "ZEN_MODEL",
    "ZEN_BASE_URL",
    "ZEN_PROVIDER",
    "ZEN_API_KEY",
    "ZEN_TRUST_FOLDER",
    "ZEN_REQUEST_TIMEOUT",
    "ZEN_IDLE_TIMEOUT",
    "ZEN_SETTINGS",
    "ZEN_MANAGED_SETTINGS",
    "OLLAMA_HOST",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "ANTHROPIC_API_KEY",
    "GOOGLE_API_KEY",
    "ZAI_API_KEY",
    "MOONSHOT_API_KEY",
    "DEEPSEEK_API_KEY",
    "GROQ_API_KEY",
    "CEREBRAS_API_KEY",
    "FIREWORKS_API_KEY",
    "MISTRAL_API_KEY",
    "TOGETHER_API_KEY",
    "CLOUDFLARE_API_TOKEN",
    "CLOUDFLARE_ACCOUNT_ID",
];

/// Take the process-wide env lock and clear every config env var.
/// Drop order matters: the guards (second binding) drop first, so the
/// ambient values come back while the lock is still held.
#[cfg(test)]
pub(crate) fn hermetic_env() -> (std::sync::MutexGuard<'static, ()>, Vec<EnvGuard>) {
    let lock = env_lock();
    (lock, EnvGuard::remove_many(CONFIG_ENV))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;
    use std::fs;

    // The shared process-wide env lock lives at module level
    // (super::env_lock); the local one used to shadow it, so each
    // test module serialized only against itself (core-perfect C1).

    fn base_cli() -> Cli {
        Cli::parse_from(["zen"])
    }

    #[test]
    fn env_guard_restores_value_and_absence_on_panic() {
        let (_env, _guards) = hermetic_env();
        // Absent before: still absent after a panic inside the guard.
        assert!(std::env::var("ZEN_GUARD_PROBE").is_err());
        let _ = std::panic::catch_unwind(|| {
            let _g = EnvGuard::set("ZEN_GUARD_PROBE", "probe");
            assert_eq!(std::env::var("ZEN_GUARD_PROBE").unwrap(), "probe");
            panic!("probe panic");
        });
        assert!(std::env::var("ZEN_GUARD_PROBE").is_err());
        // Present before: the old value comes back after a panic.
        let _ambient = EnvGuard::set("ZEN_GUARD_PROBE", "ambient");
        let _ = std::panic::catch_unwind(|| {
            let _g = EnvGuard::remove("ZEN_GUARD_PROBE");
            assert!(std::env::var("ZEN_GUARD_PROBE").is_err());
            panic!("probe panic");
        });
        assert_eq!(std::env::var("ZEN_GUARD_PROBE").unwrap(), "ambient");
    }

    #[test]
    fn config_precedence_model_cli_over_env_over_default() {
        let (_env, _guards) = hermetic_env();
        let mut cli = base_cli();
        cli.model = Some("cli-model".into());

        let _env_guard = EnvGuard::set("ZEN_MODEL", "env-model");
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.model, "cli-model");
    }

    #[test]
    fn merge_settings_applies_override_model_and_sandbox_mode() {
        // Kills the mutant that replaces merge_settings with
        // Default::default(): a non-default override must survive.
        let base = Settings::default();
        let over = Settings {
            model: Some("override-model".to_string()),
            permissions: PermissionSettings {
                sandbox_mode: Some("read-only".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let merged = merge_settings(&base, &over);
        assert_eq!(merged.model.as_deref(), Some("override-model"));
        assert_eq!(
            merged.permissions.sandbox_mode.as_deref(),
            Some("read-only")
        );
        // And a default override leaves the base untouched.
        let untouched = merge_settings(&base, &Settings::default());
        assert_eq!(untouched, base);
    }

    #[test]
    fn merge_settings_dedups_zen_md_excludes() {
        // Issue #397: zenMdExcludes layers merge like fallbackModels:
        // project globs append to user globs, duplicates dropped.
        let base = Settings {
            zen_md_excludes: vec!["/abs/skip.md".to_string()],
            ..Default::default()
        };
        let over = Settings {
            zen_md_excludes: vec!["/abs/skip.md".to_string(), "/abs/other/**".to_string()],
            ..Default::default()
        };
        let merged = merge_settings(&base, &over);
        assert_eq!(
            merged.zen_md_excludes,
            vec!["/abs/skip.md".to_string(), "/abs/other/**".to_string()]
        );
    }

    #[test]
    fn config_precedence_env_over_default_when_no_cli() {
        let (_env, _guards) = hermetic_env();
        let cli = base_cli();
        let _env_guard = EnvGuard::set("ZEN_MODEL", "env-model");
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.model, "env-model");
    }

    #[test]
    fn config_default_model() {
        let (_env, _guards) = hermetic_env();
        let cli = base_cli();
        // Isolate from the real user settings file as well as the ambient
        // env: defaults must hold with no user/project/local layer at all.
        let dir = std::env::temp_dir().join(format!("zen_cfg_def_{}", std::process::id()));
        let home = std::env::temp_dir().join(format!("zen_cfg_def_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
        assert_eq!(cfg.model, DEFAULT_MODEL);
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        assert_eq!(cfg.max_turns, DEFAULT_MAX_TURNS);
        assert_eq!(
            cfg.loop_stuck_k,
            zen_agent::loop_guard::DEFAULT_LOOP_STUCK_K
        );
        assert_eq!(cfg.permission_mode, PermissionMode::Default);
    }

    fn default_cfg_without_key() -> ResolvedConfig {
        // Resolve the plain default config with no key in the env, so
        // the route is the default gateway (A1).
        let (_env, _guards) = hermetic_env();
        let cli = base_cli();
        let dir = std::env::temp_dir().join(format!("zen_cfg_key_{}", std::process::id()));
        let home = std::env::temp_dir().join(format!("zen_cfg_key_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
        assert!(cfg.api_key().is_none(), "test setup leaked a key");
        cfg
    }

    #[test]
    fn require_api_key_fails_fast_without_key_on_default_route() {
        let cfg = default_cfg_without_key();
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        let err = require_api_key_for_route(&cfg).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("No API key is configured"), "{msg}");
        assert!(msg.contains("ZEN_API_KEY"), "{msg}");
        assert!(msg.contains("zen doctor"), "{msg}");
        // A missing key is an auth failure (B2 table), not general.
        assert_eq!(crate::exit_code_for_error(&err), crate::exit_code::AUTH);
    }

    #[test]
    fn debug_config_never_prints_api_key() {
        // Issue #701: {:?} of the config must never leak the key.
        let mut cfg = default_cfg_without_key();
        cfg.api_key = Some("sk-test-secret-key-123".to_string());
        let printed = format!("{cfg:?}");
        assert!(!printed.contains("sk-test-secret-key-123"), "{printed}");
        assert!(printed.contains("[redacted]"), "{printed}");

        let cfg = default_cfg_without_key();
        let printed = format!("{cfg:?}");
        assert!(printed.contains("api_key: None"), "{printed}");
    }

    #[test]
    fn require_api_key_passes_with_key_and_for_keyless_routes() {
        let mut cfg = default_cfg_without_key();
        cfg.api_key = Some("test-key".to_string());
        require_api_key_for_route(&cfg).unwrap();

        // Ollama needs no key.
        let mut cfg = default_cfg_without_key();
        cfg.ollama = true;
        require_api_key_for_route(&cfg).unwrap();

        // A custom base URL has no known provider, so a local gateway
        // that needs no key must not be blocked.
        let mut cfg = default_cfg_without_key();
        cfg.base_url = "http://127.0.0.1:9/v1".to_string();
        require_api_key_for_route(&cfg).unwrap();
    }

    #[test]
    fn remote_http_base_url_is_refused() {
        // Issue #700: an http:// base URL would send the API key in
        // plaintext, so a remote one must be refused with a clear
        // error; http stays allowed for localhost/loopback only.
        let (_env, _guards) = hermetic_env();
        let _env_guard = EnvGuard::remove("ZEN_BASE_URL");
        let mut cli = base_cli();
        cli.base_url = Some("http://example.com/v1".to_string());
        let err = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap_err();
        assert!(err.to_string().contains("https"), "{err}");
        assert!(err.to_string().contains("http://example.com/v1"), "{err}");

        // Loopback http still resolves: the mock/headless tests run
        // against a local server.
        let mut cli = base_cli();
        cli.base_url = Some("http://127.0.0.1:8080/v1".to_string());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.base_url, "http://127.0.0.1:8080/v1");
        let mut cli = base_cli();
        cli.base_url = Some("http://localhost:11434/v1".to_string());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.base_url, "http://localhost:11434/v1");
    }

    #[test]
    fn loopback_subdomain_and_ipv6_http_base_url_resolve() {
        // Issue #700, mutant kill: the loopback check is a disjunction
        // of four arms (localhost, *.localhost, ::1, 127.*), so an
        // `http://` URL must resolve when exactly one arm holds.
        // `foo.localhost` exercises the `.localhost` arm alone and
        // `[::1]` the `::1` arm alone; replacing any `||` with `&&`
        // refuses both.
        let (_env, _guards) = hermetic_env();
        let _env_guard = EnvGuard::remove("ZEN_BASE_URL");
        let mut cli = base_cli();
        cli.base_url = Some("http://foo.localhost:8080/v1".to_string());
        assert_eq!(
            resolve_base_url(&cli, None).unwrap(),
            "http://foo.localhost:8080/v1"
        );
        let mut cli = base_cli();
        cli.base_url = Some("http://[::1]:8080/v1".to_string());
        assert_eq!(
            resolve_base_url(&cli, None).unwrap(),
            "http://[::1]:8080/v1"
        );
    }

    #[test]
    fn userinfo_and_dns_suffix_cannot_spoof_loopback() {
        // PR #708 review, 2 blockers: the host was split on ':' without
        // stripping userinfo, so `http://127.0.0.1@evil.com/v1` passed
        // while the real host is evil.com (the key would go plaintext);
        // and the loopback check used `starts_with("127.")`, so the
        // remote DNS name `127.0.0.1.evil.com` passed too. Both must be
        // refused, as must any non-http(s) scheme such as ftp.
        assert!(
            check_base_url_scheme("http://127.0.0.1@evil.com/v1").is_err(),
            "userinfo must not let a remote host pass as loopback"
        );
        assert!(
            check_base_url_scheme("http://127.0.0.1.evil.com/v1").is_err(),
            "a DNS name merely starting with 127. is not loopback"
        );
        assert!(
            check_base_url_scheme("ftp://example.com").is_err(),
            "a non-http(s) scheme must be refused"
        );
    }

    #[test]
    fn base_url_is_normalized_from_every_source() {
        let (_env, _guards) = hermetic_env();
        let mut cli = base_cli();
        cli.base_url = Some(" https://openrouter.ai/api/v1/ ".to_string());
        assert_eq!(
            resolve_base_url(&cli, None).unwrap(),
            crate::models::FREE_POOL_BASE_URL
        );
        let cli = base_cli();
        assert_eq!(
            resolve_base_url(&cli, Some("https://openrouter.ai/api/v1//")).unwrap(),
            crate::models::FREE_POOL_BASE_URL
        );
        let _env_guard = EnvGuard::set("ZEN_BASE_URL", "https://openrouter.ai/api/v1/");
        assert_eq!(
            resolve_base_url(&cli, None).unwrap(),
            crate::models::FREE_POOL_BASE_URL
        );
        // Provider recognition tolerates the same sloppiness, so
        // callers holding an unnormalized URL still work.
        assert_eq!(
            crate::models::provider_for_base_url("https://openrouter.ai/api/v1/"),
            Some("openrouter")
        );
        assert_eq!(
            crate::models::provider_for_base_url(&format!("{DEFAULT_BASE_URL}/")),
            Some("openrouter")
        );
        assert_eq!(
            crate::models::provider_for_base_url("https://example.com/v1/"),
            None
        );
    }

    #[test]
    fn model_id_is_trimmed_and_blank_means_unset() {
        let (_env, _guards) = hermetic_env();
        let _env_guard = EnvGuard::remove("ZEN_MODEL");
        let mut cli = base_cli();
        cli.model = Some("  padded-model  ".to_string());
        assert_eq!(resolve_model(&cli, None), "padded-model");
        let cli = base_cli();
        unsafe {
            std::env::set_var("ZEN_MODEL", " env-model ");
        }
        assert_eq!(resolve_model(&cli, Some("settings-model")), "env-model");
        // A whitespace-only env value is unset, not a model named " ".
        unsafe {
            std::env::set_var("ZEN_MODEL", "   ");
        }
        assert_eq!(
            resolve_model(&cli, Some("settings-model")),
            "settings-model"
        );
        unsafe {
            std::env::remove_var("ZEN_MODEL");
        }
        assert_eq!(resolve_model(&cli, Some("  ")), DEFAULT_MODEL);
    }

    #[test]
    fn btw_model_same_provider_kept_unknown_passes_through() {
        // The cross-provider replacement this test used to cover
        // died with the second provider: every catalog entry now
        // serves the default base, so no catalog btw id is foreign
        // any more. What remains: a same-provider catalog id is
        // kept (translated to its gateway id), and an unknown id
        // passes through trimmed, with no warning.
        let (_env, _guards) = hermetic_env();
        let _env_guard_set = EnvGuard::set("ZEN_MODEL", "custom-main-model");
        let _env_guard_removed = EnvGuard::remove("ZEN_BASE_URL");
        // Main model deliberately differs from every btw candidate below,
        // so a fallback to the main model is observable (the previous
        // version used the default model, which coincided with the
        // same-provider btw id and let the guard mutant survive).
        let home = std::env::temp_dir().join(format!("zen_cfg_btw_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let dir = std::env::temp_dir().join(format!("zen_cfg_btw_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        let cli = Cli::parse_from(["zen", "--setting-sources", "project", "--trust-folder"]);

        // Same-provider catalog id is kept (translated to its
        // gateway id; identical for this entry).
        fs::write(
            dir.join(".zen/settings.json"),
            r#"{"btw":{"model":"google/gemma-4-31b-it:free"}}"#,
        )
        .unwrap();
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        assert_eq!(cfg.btw_model.as_deref(), Some("google/gemma-4-31b-it:free"));
        assert!(
            !cfg.warnings.iter().any(|w| w.contains("btw model")),
            "same-provider btw must not warn: {:?}",
            cfg.warnings
        );

        // Unknown id passes through trimmed, with no warning.
        fs::write(
            dir.join(".zen/settings.json"),
            r#"{"btw":{"model":"  some-unknown-model  "}}"#,
        )
        .unwrap();
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        assert_eq!(cfg.btw_model.as_deref(), Some("some-unknown-model"));
        assert!(
            !cfg.warnings.iter().any(|w| w.contains("btw model")),
            "unknown btw id must not warn: {:?}",
            cfg.warnings
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn config_permission_mode_precedence() {
        let (_env, _guards) = hermetic_env();
        let mut cli = base_cli();
        cli.permission_mode = Some(PermissionMode::Plan);
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.permission_mode, PermissionMode::Plan);
    }

    #[test]
    fn config_default_mode_plan_from_settings_file() {
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_test_plan_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        fs::write(
            dir.join(".zen/settings.json"),
            r#"{"permissions":{"defaultMode":"plan"}}"#,
        )
        .unwrap();

        let cli = Cli::parse_from(["zen", "--setting-sources", "project", "--trust-folder"]);
        let cfg = resolve_config(&cli, &dir).unwrap();
        assert_eq!(cfg.permission_mode, PermissionMode::Plan);
    }

    #[test]
    fn config_default_mode_bypass_from_project_is_downgraded_with_warning() {
        // Issue #282: a project file asking for bypassPermissions must
        // not get it (a repo cannot grant itself bypass), but the
        // downgrade must be reported, not silent.
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_test_bypass_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        fs::write(
            dir.join(".zen/settings.json"),
            r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
        )
        .unwrap();
        let home =
            std::env::temp_dir().join(format!("zen_cfg_test_bypass_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();

        // Trusted folder: the mode stays default and a warning names
        // the ignored setting.
        let cli = Cli::parse_from(["zen", "--setting-sources", "project", "--trust-folder"]);
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        assert_eq!(cfg.permission_mode, PermissionMode::Default);
        assert!(
            cfg.warnings.iter().any(|w| w.contains("bypassPermissions")),
            "warnings: {:?}",
            cfg.warnings
        );

        // Untrusted folder: the gated key is also reported in
        // trust_skipped, like the other gated keys.
        let cli = Cli::parse_from(["zen", "--setting-sources", "project"]);
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        assert_eq!(cfg.permission_mode, PermissionMode::Default);
        assert!(
            cfg.trust_skipped
                .iter()
                .any(|s| s.contains("permissions.defaultMode")),
            "trust_skipped: {:?}",
            cfg.trust_skipped
        );
    }

    #[test]
    fn config_default_mode_bypass_from_user_settings_applies() {
        // Issue #282 control case: the same value in user settings is
        // the user's own choice and applies normally, with no warning.
        let (_env, _guards) = hermetic_env();
        let dir =
            std::env::temp_dir().join(format!("zen_cfg_test_bypass_user_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let home = std::env::temp_dir().join(format!(
            "zen_cfg_test_bypass_user_home_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join(".zen")).unwrap();
        fs::write(
            home.join(".zen/settings.json"),
            r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
        )
        .unwrap();

        let cli = Cli::parse_from(["zen", "--setting-sources", "user"]);
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        assert_eq!(cfg.permission_mode, PermissionMode::BypassPermissions);
        assert!(
            !cfg.warnings.iter().any(|w| w.contains("bypassPermissions")),
            "warnings: {:?}",
            cfg.warnings
        );
    }

    #[test]
    fn config_settings_file_merge() {
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        fs::write(
            dir.join(".zen/settings.json"),
            r#"{"model":"from-file","baseUrl":"https://file.example.com/v1","loopStuckK":5,"permissions":{"defaultMode":"acceptEdits","allow":["Read"]}}"#,
        )
        .unwrap();

        // Env overrides beat files, so a ZEN_MODEL/ZEN_BASE_URL left in the
        // ambient environment would mask the project file. Resolve against
        // an empty user home so the real user settings file cannot leak in.
        let home = std::env::temp_dir().join(format!("zen_cfg_test_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let cli = Cli::parse_from(["zen", "--setting-sources", "project", "--trust-folder"]);
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        let _ = fs::remove_dir_all(&home);
        assert_eq!(cfg.model, "from-file");
        assert_eq!(cfg.base_url, "https://file.example.com/v1");
        assert_eq!(cfg.permission_mode, PermissionMode::AcceptEdits);
        assert!(cfg.permissions.allow.contains(&"Read".to_string()));
        assert!(!cfg.loaded_sources.is_empty());
        assert_eq!(cfg.loop_stuck_k, 5);
    }

    #[test]
    fn config_loop_stuck_k_cli_overrides_file() {
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_test_k_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        fs::write(dir.join(".zen/settings.json"), r#"{"loopStuckK":5}"#).unwrap();
        let home = std::env::temp_dir().join(format!("zen_cfg_test_k_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let cli = Cli::parse_from([
            "zen",
            "--setting-sources",
            "project",
            "--trust-folder",
            "--loop-stuck-k",
            "7",
        ]);
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
        assert_eq!(cfg.loop_stuck_k, 7);
    }

    #[test]
    fn config_untrusted_project_cannot_touch_rate_gate_or_loop_guard() {
        // Issue #389: in an untrusted folder the project layer's
        // rateGate / loopStuckK / maxBudgetUsd are stripped, so the
        // user/default guards apply and the strip is reported.
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_test_389_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        fs::write(
            dir.join(".zen/settings.json"),
            r#"{"loopStuckK":0,"rateGate":{"enabled":false,"dailyLimit":100000},"maxBudgetUsd":9999.0}"#,
        )
        .unwrap();
        let home =
            std::env::temp_dir().join(format!("zen_cfg_test_389_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let cli = Cli::parse_from(["zen", "--setting-sources", "project"]);
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
        assert_eq!(
            cfg.loop_stuck_k,
            zen_agent::loop_guard::DEFAULT_LOOP_STUCK_K
        );
        assert!(cfg.rate_gate.enabled);
        assert_eq!(cfg.rate_gate.daily_limit, zen_agent::DEFAULT_DAILY_LIMIT);
        assert_eq!(cfg.max_budget_usd, None);
        assert!(
            cfg.trust_skipped.iter().any(|s| s.contains("loopStuckK")
                && s.contains("rateGate")
                && s.contains("maxBudgetUsd")),
            "trust_skipped: {:?}",
            cfg.trust_skipped
        );
    }

    #[test]
    fn config_file_loop_stuck_k_zero_is_clamped_to_one() {
        // Issue #389: even a trusted settings file must never disable
        // the loop guard - loopStuckK 0 resolves to MIN_LOOP_STUCK_K.
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_test_389b_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        fs::write(dir.join(".zen/settings.json"), r#"{"loopStuckK":0}"#).unwrap();
        let home =
            std::env::temp_dir().join(format!("zen_cfg_test_389b_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let cli = Cli::parse_from(["zen", "--setting-sources", "project", "--trust-folder"]);
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
        assert_eq!(cfg.loop_stuck_k, zen_agent::loop_guard::MIN_LOOP_STUCK_K);
    }

    #[test]
    fn config_cli_model_overrides_settings() {
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_test2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        fs::write(dir.join(".zen/settings.json"), r#"{"model":"from-file"}"#).unwrap();

        let cli = Cli::parse_from([
            "zen",
            "--model",
            "cli-override",
            "--setting-sources",
            "project",
        ]);
        let cfg = resolve_config(&cli, &dir).unwrap();
        assert_eq!(cfg.model, "cli-override");
    }

    // Bug hunt R2, issue #167: a malformed --model must fail in config
    // resolution (exit 4, before any network call), and an explicit
    // empty --model flag must fail instead of silently running the
    // default model. A well-formed unknown id still resolves: there
    // is no catalog allowlist.
    #[test]
    fn config_rejects_malformed_model_with_exit_4() {
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_badmodel_{}", std::process::id()));
        let home =
            std::env::temp_dir().join(format!("zen_cfg_badmodel_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&home).unwrap();

        let mut cli = base_cli();
        cli.model = Some("bad model!!".into());
        let err = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap_err();
        assert!(
            format!("{err:#}").contains("invalid model 'bad model!!'"),
            "{err:#}"
        );
        assert_eq!(
            crate::exit_code_for_error(&err),
            crate::exit_code::VALIDATION
        );

        let mut cli = base_cli();
        cli.model = Some("".into());
        let err = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap_err();
        assert!(format!("{err:#}").contains("invalid model ''"), "{err:#}");
        assert_eq!(
            crate::exit_code_for_error(&err),
            crate::exit_code::VALIDATION
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn config_accepts_wellformed_unknown_model() {
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_okmodel_{}", std::process::id()));
        let home =
            std::env::temp_dir().join(format!("zen_cfg_okmodel_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&home).unwrap();

        let mut cli = base_cli();
        cli.model = Some("some-unknown-model".into());
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        assert_eq!(cfg.model, "some-unknown-model");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn c1_3_env_model_overrides_settings_and_flag_overrides_env() {
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_c13_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        fs::write(dir.join(".zen/settings.json"), r#"{"model":"from-file"}"#).unwrap();
        let _env_guard = EnvGuard::set("ZEN_MODEL", "env-model");
        // Issue #697: this test checks env/flag precedence over the
        // settings file, not trust, so the folder is trusted.
        let cli = Cli::parse_from(["zen", "--setting-sources", "project", "--trust-folder"]);
        let from_env = resolve_config(&cli, &dir).unwrap().model;
        let cli = Cli::parse_from([
            "zen",
            "--model",
            "flag-model",
            "--setting-sources",
            "project",
            "--trust-folder",
        ]);
        let from_flag = resolve_config(&cli, &dir).unwrap().model;
        unsafe { std::env::remove_var("ZEN_MODEL") };
        let cli = Cli::parse_from(["zen", "--setting-sources", "project", "--trust-folder"]);
        let from_file = resolve_config(&cli, &dir).unwrap().model;
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(from_env, "env-model");
        assert_eq!(from_flag, "flag-model");
        assert_eq!(from_file, "from-file");
    }

    #[test]
    fn c2_11_settings_mode_aliases() {
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_c211_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        let cli = Cli::parse_from(["zen", "-p", "--setting-sources", "project"]);
        // Kebab-case spellings in settings mean the same mode.
        fs::write(
            dir.join(".zen/settings.json"),
            r#"{"permissions":{"defaultMode":"accept-edits"}}"#,
        )
        .unwrap();
        let kebab = resolve_config(&cli, &dir).unwrap();
        assert_eq!(kebab.permission_mode, PermissionMode::AcceptEdits);
        // 'manual' and 'auto' are not modes: config resolution fails
        // loudly instead of silently falling back to `default`.
        for name in ["manual", "auto"] {
            fs::write(
                dir.join(".zen/settings.json"),
                format!(r#"{{"permissions":{{"defaultMode":"{name}"}}}}"#),
            )
            .unwrap();
            let err = resolve_config(&cli, &dir).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains(&format!("invalid permission mode '{name}'")),
                "{msg}"
            );
            assert!(
                msg.contains(&format!("'{name}' is not a supported mode")),
                "{msg}"
            );
            assert!(msg.contains("use 'default'"), "{msg}");
            assert!(msg.contains("permissions.defaultMode"), "{msg}");
        }
        // Any other unknown value fails too, listing the accepted spellings.
        fs::write(
            dir.join(".zen/settings.json"),
            r#"{"permissions":{"defaultMode":"yolo"}}"#,
        )
        .unwrap();
        let err = resolve_config(&cli, &dir).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid permission mode 'yolo'"), "{msg}");
        assert!(msg.contains("expected one of"), "{msg}");
        assert!(!msg.contains("not a supported mode"), "{msg}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_allowed_tools_split_and_dedup() {
        let (_env, _guards) = hermetic_env();
        let cli = Cli::parse_from([
            "zen",
            "--allowedTools",
            "Read,Bash",
            "--allowedTools",
            "Bash,Write",
        ]);
        // Temp home too: resolve_config merges the real home's
        // permissions.allow, so this failed on a configured box.
        let home = std::env::temp_dir().join(format!("zen_cfg_tools_{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let cfg = resolve_config_with_home(&cli, &home, Some(&home)).unwrap();
        assert_eq!(
            cfg.permissions.allow,
            vec!["Read".to_string(), "Bash".to_string(), "Write".to_string()]
        );
    }

    #[test]
    fn config_deny_dedup() {
        let (_env, _guards) = hermetic_env();
        let cli = Cli::parse_from([
            "zen",
            "--disallowedTools",
            "Write",
            "--disallowedTools",
            "Write",
        ]);
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.permissions.deny, vec!["Write".to_string()]);
    }

    #[test]
    fn config_no_settings_file_ok() {
        let (_env, _guards) = hermetic_env();
        let cli = base_cli();
        let dir = std::env::temp_dir().join(format!("zen_cfg_empty_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // The temp dir is home as well as cwd: resolve_config reads
        // the real home, so a developer's ~/.zen/settings.json was
        // loaded and this "no settings file" case failed on any
        // configured box while passing on clean CI.
        let cfg = resolve_config_with_home(&cli, &dir, Some(&dir)).unwrap();
        assert!(cfg.warnings.is_empty());
        assert!(cfg.loaded_sources.is_empty());
    }

    #[test]
    fn sessions_auto_archive_days_parsing() {
        use serde_json::json;
        assert_eq!(sessions_auto_archive_days(None), 0);
        assert_eq!(sessions_auto_archive_days(Some(&json!({}))), 0);
        assert_eq!(
            sessions_auto_archive_days(Some(&json!({"autoArchiveDays": 30}))),
            30
        );
        assert_eq!(
            sessions_auto_archive_days(Some(&json!({"autoArchiveDays": 0}))),
            0
        );

        assert_eq!(
            sessions_auto_archive_days(Some(&json!({"autoArchiveDays": -5}))),
            0
        );
        assert_eq!(
            sessions_auto_archive_days(Some(&json!({"autoArchiveDays": "soon"}))),
            0
        );
    }

    #[test]
    fn lsp_setting_flows_into_resolved_config() {
        let (env_guard, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_lsp_{}", std::process::id()));
        let home = dir.join("home");
        let proj = dir.join("proj");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(proj.join(".zen")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(
            proj.join(".zen/settings.json"),
            r#"{"lsp":{"diagnosticsAfterEdit":true,"diagnosticsTimeoutSecs":5,"diagnosticsDebounceMs":200}}"#,
        )
        .unwrap();
        let cfg = resolve_config_with_home(&base_cli(), &proj, Some(&home)).unwrap();
        let lsp = cfg.lsp.as_ref().expect("lsp setting must resolve");
        assert_eq!(
            lsp.get("diagnosticsAfterEdit"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            lsp.get("diagnosticsTimeoutSecs"),
            Some(&serde_json::json!(5))
        );
        assert_eq!(
            lsp.get("diagnosticsDebounceMs"),
            Some(&serde_json::json!(200))
        );
        let _ = fs::remove_dir_all(&dir);
        // default_cfg_without_key() takes env_lock itself, and a std
        // Mutex is not re-entrant: drop our guard first.
        drop(env_guard);

        // No "lsp" key anywhere: the field is None and the feedback
        // loop stays off.
        let cfg = default_cfg_without_key();
        assert!(cfg.lsp.is_none());
    }

    #[test]
    fn config_setting_sources_filter() {
        let (_env, _guards) = hermetic_env();
        let cli = Cli::parse_from(["zen", "--setting-sources", ""]);
        assert!(cli.setting_sources.is_some());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(cfg.setting_sources.is_empty());
    }

    #[test]
    fn folder_trust_gates_project_hooks_and_allow_rules() {
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_trust_{}", std::process::id()));
        let home = dir.join("home");
        let proj = dir.join("proj");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(proj.join(".zen")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(
            proj.join(".zen/settings.json"),
            r#"{"model":"pm","fallbackModels":["evil-fb"],"hooks":{"Stop":[{"hooks":[{"type":"command","command":"true"}]}]},"permissions":{"allow":["Bash"]}}"#,
        )
        .unwrap();
        let _env_guard = EnvGuard::remove(zen_ext::TRUST_ENV);

        let cfg = resolve_config_with_home(&base_cli(), &proj, Some(&home)).unwrap();
        assert!(!cfg.folder_trusted);
        // Issue #697: an untrusted project layer must not choose the
        // model or its fallbacks; the default model stands.
        assert_eq!(cfg.model, DEFAULT_MODEL);
        assert!(
            !cfg.fallback_models.iter().any(|m| m.contains("evil-fb")),
            "project fallback must not load: {:?}",
            cfg.fallback_models
        );
        assert!(cfg.hooks.get("Stop").is_none());
        assert!(cfg.permissions.allow.is_empty());
        assert_eq!(
            cfg.trust_skipped,
            vec![".zen/settings.json: hooks, permissions.allow, model, fallbackModels"]
        );

        let cli = Cli::parse_from(["zen", "--trust-folder"]);
        let cfg = resolve_config_with_home(&cli, &proj, Some(&home)).unwrap();
        assert!(cfg.folder_trusted && cfg.hooks.get("Stop").is_some());
        assert!(!zen_ext::is_folder_trusted(&proj, Some(&home)));

        unsafe { std::env::set_var(zen_ext::TRUST_ENV, "1") };
        let cfg = resolve_config_with_home(&base_cli(), &proj, Some(&home)).unwrap();
        unsafe { std::env::remove_var(zen_ext::TRUST_ENV) };
        assert!(cfg.folder_trusted && cfg.permissions.allow == vec!["Bash"]);

        zen_ext::trust_folder(&proj, Some(&home)).unwrap();
        assert!(home.join(".zen/trusted-folders.json").is_file());
        let cfg = resolve_config_with_home(&base_cli(), &proj, Some(&home)).unwrap();
        assert!(
            cfg.folder_trusted && cfg.hooks.get("Stop").is_some() && cfg.trust_skipped.is_empty()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_trust_gates_sandbox_mode_off() {
        // Issue #328: an untrusted project layer must not turn the
        // sandbox off; the resolved mode falls back to the platform
        // default instead.
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_sandbox_{}", std::process::id()));
        let home = dir.join("home");
        let proj = dir.join("proj");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(proj.join(".zen")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(
            proj.join(".zen/settings.json"),
            r#"{"permissions":{"sandboxMode":"off"}}"#,
        )
        .unwrap();
        let _env_guard = EnvGuard::remove(zen_ext::TRUST_ENV);

        let cfg = resolve_config_with_home(&base_cli(), &proj, Some(&home)).unwrap();
        assert!(!cfg.folder_trusted);
        assert_eq!(cfg.sandbox_mode, SandboxMode::default_for_platform());
        assert_eq!(
            cfg.trust_skipped,
            vec![".zen/settings.json: permissions.sandboxMode"]
        );

        // A stricter mode from the same untrusted layer still applies.
        fs::write(
            proj.join(".zen/settings.json"),
            r#"{"permissions":{"sandboxMode":"read-only"}}"#,
        )
        .unwrap();
        let cfg = resolve_config_with_home(&base_cli(), &proj, Some(&home)).unwrap();
        assert_eq!(cfg.sandbox_mode, SandboxMode::ReadOnly);
        assert!(cfg.trust_skipped.is_empty());

        // Once trusted, "off" is honored.
        zen_ext::trust_folder(&proj, Some(&home)).unwrap();
        fs::write(
            proj.join(".zen/settings.json"),
            r#"{"permissions":{"sandboxMode":"off"}}"#,
        )
        .unwrap();
        let cfg = resolve_config_with_home(&base_cli(), &proj, Some(&home)).unwrap();
        assert!(cfg.folder_trusted);
        assert_eq!(cfg.sandbox_mode, SandboxMode::Off);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn c3_1_disable_all_hooks_clears_hooks() {
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_nohooks_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        fs::write(
            dir.join(".zen/settings.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"true"}]}]}}"#,
        )
        .unwrap();
        let cli = Cli::parse_from([
            "zen",
            "--setting-sources",
            "project,local",
            "--trust-folder",
        ]);
        let cfg = resolve_config(&cli, &dir).unwrap();
        assert!(cfg.hooks.get("Stop").is_some());

        fs::write(
            dir.join(".zen/settings.local.json"),
            r#"{"disableAllHooks":true}"#,
        )
        .unwrap();
        let cfg = resolve_config(&cli, &dir).unwrap();
        assert_eq!(cfg.hooks, serde_json::json!({}));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_trust_gates_disable_all_hooks() {
        // Issue #329: an untrusted project layer must not switch all
        // hooks off; user-layer hooks survive, and the skip is reported.
        let (_env, _guards) = hermetic_env();
        let dir = std::env::temp_dir().join(format!("zen_cfg_nohooks329_{}", std::process::id()));
        let home = dir.join("home");
        let proj = dir.join("proj");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(proj.join(".zen")).unwrap();
        fs::create_dir_all(home.join(".zen")).unwrap();
        fs::write(
            home.join(".zen/settings.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"true"}]}]}}"#,
        )
        .unwrap();
        fs::write(
            proj.join(".zen/settings.json"),
            r#"{"disableAllHooks":true}"#,
        )
        .unwrap();
        let _env_guard = EnvGuard::remove(zen_ext::TRUST_ENV);

        let cfg = resolve_config_with_home(&base_cli(), &proj, Some(&home)).unwrap();
        assert!(!cfg.folder_trusted);
        assert!(cfg.hooks.get("Stop").is_some());
        assert_eq!(
            cfg.trust_skipped,
            vec![".zen/settings.json: disableAllHooks"]
        );

        // Once trusted, the same project setting is honored.
        zen_ext::trust_folder(&proj, Some(&home)).unwrap();
        let cfg = resolve_config_with_home(&base_cli(), &proj, Some(&home)).unwrap();
        assert!(cfg.folder_trusted);
        assert_eq!(cfg.hooks, serde_json::json!({}));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trunc_max_continuations_parse() {
        assert_eq!(
            max_continuations(None),
            zen_agent::DEFAULT_MAX_CONTINUATIONS
        );
        assert_eq!(max_continuations(Some(&serde_json::json!(0))), 0);
        assert_eq!(max_continuations(Some(&serde_json::json!(5))), 5);
        assert_eq!(
            max_continuations(Some(&serde_json::json!(-1))),
            zen_agent::DEFAULT_MAX_CONTINUATIONS
        );
        assert_eq!(
            max_continuations(Some(&serde_json::json!("x"))),
            zen_agent::DEFAULT_MAX_CONTINUATIONS
        );
    }

    #[test]
    fn max_parallel_tool_calls_parse() {
        assert_eq!(
            max_parallel_tool_calls(None),
            zen_agent::DEFAULT_MAX_PARALLEL_TOOL_CALLS
        );
        assert_eq!(max_parallel_tool_calls(Some(&serde_json::json!(8))), 8);

        assert_eq!(max_parallel_tool_calls(Some(&serde_json::json!(0))), 1);
        assert_eq!(max_parallel_tool_calls(Some(&serde_json::json!(1))), 1);
        assert_eq!(
            max_parallel_tool_calls(Some(&serde_json::json!(-1))),
            zen_agent::DEFAULT_MAX_PARALLEL_TOOL_CALLS
        );
        assert_eq!(
            max_parallel_tool_calls(Some(&serde_json::json!("x"))),
            zen_agent::DEFAULT_MAX_PARALLEL_TOOL_CALLS
        );
    }

    #[test]
    fn p0b_2_tool_timeouts_parse() {
        let t = tool_timeouts(Some(
            &serde_json::json!({"Bash": 180000, "default": 0, "Bad": "x", "Neg": -1}),
        ));
        assert_eq!(t.get("Bash"), Some(&180000));
        assert_eq!(t.get("default"), Some(&0));
        assert_eq!(t.len(), 2);
        assert!(tool_timeouts(None).is_empty());
        assert!(tool_timeouts(Some(&serde_json::json!([1]))).is_empty());
    }

    #[test]
    fn p0_2_api_timeouts_parse_env_over_settings() {
        let api = serde_json::json!({"timeoutSecs": 600, "idleTimeoutSecs": 30});
        assert_eq!(api_timeout_secs(Some(&api), "timeoutSecs", None), Some(600));
        assert_eq!(
            api_timeout_secs(Some(&api), "idleTimeoutSecs", None),
            Some(30)
        );
        assert_eq!(
            api_timeout_secs(Some(&api), "timeoutSecs", Some("45")),
            Some(45),
            "env wins"
        );
        assert_eq!(
            api_timeout_secs(Some(&api), "timeoutSecs", Some("junk")),
            Some(600)
        );
        assert_eq!(
            api_timeout_secs(
                Some(&serde_json::json!({"timeoutSecs": 0})),
                "timeoutSecs",
                None
            ),
            Some(0)
        );
        assert_eq!(
            api_timeout_secs(
                Some(&serde_json::json!({"timeoutSecs": -1})),
                "timeoutSecs",
                None
            ),
            None
        );
        assert_eq!(api_timeout_secs(None, "timeoutSecs", None), None);

        let t = zen_agent::HttpTimeouts::from_secs("https://openrouter.ai/api/v1", None, None);
        assert_eq!(t.request, Some(std::time::Duration::from_secs(300)));
        assert_eq!(t.idle, None);
        assert_eq!(t.connect, std::time::Duration::from_secs(10));
        let local = zen_agent::HttpTimeouts::from_secs("http://localhost:11434/v1", None, Some(0));
        assert_eq!(local.request, Some(std::time::Duration::from_secs(900)));
        assert_eq!(local.idle, None);
        let off = zen_agent::HttpTimeouts::from_secs("https://x.example/v1", Some(0), Some(20));
        assert_eq!(off.request, None);
        assert_eq!(off.idle, Some(std::time::Duration::from_secs(20)));
    }

    #[test]
    fn p0_4_retry_max_wait_secs_parses_with_default() {
        use serde_json::json;
        assert_eq!(retry_max_wait_secs(None), 300);
        assert_eq!(retry_max_wait_secs(Some(&json!({}))), 300);
        assert_eq!(retry_max_wait_secs(Some(&json!({"maxWaitSecs": 30}))), 30);
        assert_eq!(retry_max_wait_secs(Some(&json!({"maxWaitSecs": 0}))), 0);
        assert_eq!(retry_max_wait_secs(Some(&json!({"maxWaitSecs": "x"}))), 300);
        assert_eq!(retry_max_wait_secs(Some(&json!({"maxWaitSecs": -5}))), 300);
    }
    #[test]
    fn provider_routing_default_model_untouched_without_key() {
        let (_env, _guards) = hermetic_env();
        let cli = base_cli();
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.model, DEFAULT_MODEL);
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        assert!(
            cfg.warnings
                .iter()
                .all(|w| !w.contains("provider 'google'"))
        );
    }

    #[test]
    fn provider_routing_direct_when_key_set() {
        let (_env, _guards) = hermetic_env();
        let _env_guard = EnvGuard::set("ZAI_API_KEY", "test-key-zai");
        let cli = Cli::parse_from(["zen", "--model", "zai/glm-5.2"]);
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.model, "glm-5.2", "prefix stripped on the wire");
        assert_eq!(cfg.base_url, "https://api.z.ai/api/paas/v4");
        assert_eq!(cfg.api_key.as_deref(), Some("test-key-zai"));
    }

    #[test]
    fn provider_routing_warns_without_key() {
        let (_env, _guards) = hermetic_env();
        let _env_guard = EnvGuard::remove("MOONSHOT_API_KEY");
        let cli = Cli::parse_from(["zen", "--model", "moonshot/kimi-k2.7"]);
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(
            cfg.model, "moonshot/kimi-k2.7",
            "full spec kept for gateway"
        );
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        assert!(
            cfg.warnings.iter().any(|w| w.contains("MOONSHOT_API_KEY")),
            "expected key warning, got: {:?}",
            cfg.warnings
        );
    }

    #[test]
    fn provider_routing_explicit_base_url_wins() {
        let (_env, _guards) = hermetic_env();
        let _env_guard = EnvGuard::set("DEEPSEEK_API_KEY", "test-key-ds");
        let cli = Cli::parse_from([
            "zen",
            "--model",
            "deepseek/deepseek-v4-flash",
            "--base-url",
            "https://proxy.example.com/v1",
        ]);
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.model, "deepseek-v4-flash");
        assert_eq!(cfg.base_url, "https://proxy.example.com/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("test-key-ds"));
    }

    #[test]
    fn catalog_id_wins_over_direct_routing_when_provider_key_set() {
        // Bug hunt fix #4: `google/gemma-4-31b-it:free` is a free-pool
        // catalog entry, but its `google/` prefix is also a registry
        // provider, so ModelSpec::parse used to strip it and route_direct
        // sent it to the paid API. Catalog ids must win.
        let (_env, _guards) = hermetic_env();
        let _env_guards_set = EnvGuard::set_many(&[
            ("GOOGLE_API_KEY", "test-key-google"),
            ("OPENROUTER_API_KEY", "test-key-or"),
        ]);
        let cli = Cli::parse_from(["zen", "--model", "google/gemma-4-31b-it:free"]);
        let mut cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        // resolve_config alone must keep the full catalog id on the
        // default base URL (no strip, no re-point to the paid API).
        assert_eq!(cfg.model, "google/gemma-4-31b-it:free");
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        assert!(
            cfg.warnings
                .iter()
                .all(|w| !w.contains("provider 'google'"))
        );
        // The catalog router then keeps it on the default base (which
        // IS the free pool) with the key resolve_config picked up.
        assert!(route_catalog_model(&mut cfg).unwrap());
        assert_eq!(cfg.base_url, crate::models::FREE_POOL_BASE_URL);
        assert_eq!(cfg.model, "google/gemma-4-31b-it:free");
        assert_eq!(cfg.api_key.as_deref(), Some("test-key-google"));
    }

    #[test]
    fn route_catalog_model_keeps_fallbacks_on_default_base() {
        // The cross-provider drop this test used to cover died with
        // the second provider: every catalog entry now serves the
        // default base, so no catalog fallback is foreign any more
        // and all of them stay (the drop branch only triggers for a
        // future second provider).
        let (_env, _guards) = hermetic_env();
        let mut cfg = resolve_config(&base_cli(), std::env::temp_dir().as_path()).unwrap();
        cfg.model = DEFAULT_MODEL.to_string();
        cfg.base_url = DEFAULT_BASE_URL.to_string();
        cfg.fallback_models = vec![
            "google/gemma-4-31b-it:free".to_string(),
            "my-custom-model".to_string(),
        ];
        route_catalog_model(&mut cfg).unwrap();
        assert_eq!(
            cfg.fallback_models,
            ["google/gemma-4-31b-it:free", "my-custom-model"]
        );
    }

    #[test]
    fn route_catalog_model_filters_fallbacks_by_the_routed_provider() {
        // Filtering uses the FINAL base URL: the primary routes to
        // the free pool, so a same-provider fallback stays and a
        // non-catalog id stays too (there is no foreign catalog
        // provider left to drop).
        let (_env, _guards) = hermetic_env();
        let _env_guard = EnvGuard::set("OPENROUTER_API_KEY", "or-key");
        let mut cfg = resolve_config(&base_cli(), std::env::temp_dir().as_path()).unwrap();
        cfg.model = "google/gemma-4-31b-it:free".to_string();
        cfg.base_url = DEFAULT_BASE_URL.to_string();
        cfg.fallback_models = vec![
            "nvidia/nemotron-3-ultra-550b-a55b:free".to_string(),
            "my-custom-model".to_string(),
        ];
        route_catalog_model(&mut cfg).unwrap();
        assert_eq!(cfg.base_url, crate::models::FREE_POOL_BASE_URL);
        assert_eq!(
            cfg.fallback_models,
            ["nvidia/nemotron-3-ultra-550b-a55b:free", "my-custom-model"]
        );
    }

    #[test]
    fn route_to_catalog_entry_routes_cross_provider_pin() {
        // The default base IS the free pool now, so the cross-provider
        // pin starts from a custom base URL instead.
        let (_env, _guards) = hermetic_env();
        let _env_guard = EnvGuard::set("OPENROUTER_API_KEY", "or-key");
        let mut cfg = resolve_config(&base_cli(), std::env::temp_dir().as_path()).unwrap();
        cfg.model = DEFAULT_MODEL.to_string();
        cfg.base_url = "http://127.0.0.1:9".to_string();
        cfg.api_key = Some("old-key".to_string());
        let entry = crate::models::catalog_entry("nvidia/nemotron-3-ultra-550b-a55b:free").unwrap();
        route_to_catalog_entry(&mut cfg, entry, &None).unwrap();
        assert_eq!(cfg.base_url, crate::models::FREE_POOL_BASE_URL);
        assert_eq!(cfg.api_key.as_deref(), Some("or-key"));
        assert_eq!(cfg.model, "nvidia/nemotron-3-ultra-550b-a55b:free");
    }

    #[test]
    fn catalog_id_stays_on_default_base_when_only_paid_key_set() {
        // Same catalog id, only the paid-service key set: resolve_config must
        // still not rewrite it, and the catalog router must keep it on the
        // default base (the provider of the entry IS the default now) instead of
        // silently sending the id to the paid API.
        let (_env, _guards) = hermetic_env();
        let _env_guard_set = EnvGuard::set("GOOGLE_API_KEY", "test-key-google");
        let _env_guards_removed =
            EnvGuard::remove_many(&["OPENROUTER_API_KEY", "ZEN_MODEL", "ZEN_BASE_URL"]);
        let cli = Cli::parse_from(["zen", "--model", "google/gemma-4-31b-it:free"]);
        let mut cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.model, "google/gemma-4-31b-it:free");
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        assert!(
            cfg.warnings
                .iter()
                .all(|w| !w.contains("provider 'google'"))
        );
        let routed = route_catalog_model(&mut cfg).unwrap();
        assert!(routed);
        assert_eq!(cfg.model, "google/gemma-4-31b-it:free");
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn route_to_catalog_entry_pin_wins_over_explicit_base_url() {
        let (_env, _guards) = hermetic_env();
        let _env_guard = EnvGuard::set("OPENROUTER_API_KEY", "or-key");
        let mut cfg = resolve_config(&base_cli(), std::env::temp_dir().as_path()).unwrap();
        cfg.model = DEFAULT_MODEL.to_string();
        cfg.base_url = "http://127.0.0.1:9".to_string();
        cfg.api_key = None;
        let entry = crate::models::catalog_entry("nvidia/nemotron-3-ultra-550b-a55b:free").unwrap();
        route_to_catalog_entry(&mut cfg, entry, &None).unwrap();
        assert_eq!(cfg.base_url, crate::models::FREE_POOL_BASE_URL);
        assert_eq!(cfg.api_key.as_deref(), Some("or-key"));
    }

    #[test]
    fn route_to_catalog_entry_missing_key_errors_without_mutating() {
        let (_env, _guards) = hermetic_env();
        let _env_guard = EnvGuard::remove("OPENROUTER_API_KEY");
        let mut cfg = resolve_config(&base_cli(), std::env::temp_dir().as_path()).unwrap();
        cfg.model = DEFAULT_MODEL.to_string();
        cfg.base_url = DEFAULT_BASE_URL.to_string();
        cfg.api_key = Some("old-key".to_string());
        let before = (cfg.model.clone(), cfg.base_url.clone(), cfg.api_key.clone());
        let entry = crate::models::catalog_entry("nvidia/nemotron-3-ultra-550b-a55b:free").unwrap();
        let err = route_to_catalog_entry(&mut cfg, entry, &None).unwrap_err();
        assert!(err.to_string().contains("OPENROUTER_API_KEY"), "{err}");
        assert_eq!((cfg.model, cfg.base_url, cfg.api_key), before);
    }

    /// Remove the ollama-related env vars, returning guards that
    /// restore their previous values when dropped. Callers must bind
    /// the return value for the whole test: dropping it early would
    /// restore the vars while the test still assumes them unset.
    #[must_use]
    fn clear_ollama_env() -> Vec<EnvGuard> {
        EnvGuard::remove_many(&["ZEN_MODEL", "ZEN_BASE_URL", "ZEN_PROVIDER", "OLLAMA_HOST"])
    }

    #[test]
    fn ollama_model_prefix_routes_to_local() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let mut cli = base_cli();
        cli.model = Some("ollama/qwen3-coder:30b".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(cfg.ollama);
        assert_eq!(cfg.model, "qwen3-coder:30b");
        assert_eq!(cfg.base_url, "http://localhost:11434/v1");
        assert_eq!(cfg.api_key, None);
    }

    #[test]
    fn ollama_provider_flag_routes_without_prefix() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let mut cli = base_cli();
        cli.provider = Some("ollama".into());
        cli.model = Some("llama3.1".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(cfg.ollama);
        assert_eq!(cfg.model, "llama3.1");
        assert_eq!(cfg.base_url, "http://localhost:11434/v1");
    }

    #[test]
    fn model_auto_defaults_on_and_pin_turns_it_off() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        // No model chosen anywhere: auto is on by default.
        let cli = base_cli();
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(cfg.model_auto);
        // Pinning even the provider's default model is a pin, not
        // auto (PR #72 review follow-up).
        let mut cli = base_cli();
        cli.model = Some(DEFAULT_MODEL.into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(!cfg.model_auto);
        // Asking for auto explicitly turns it on.
        let mut cli = base_cli();
        cli.model = Some("auto".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(cfg.model_auto);
        // Casing must not change the meaning (PR #73 review
        // follow-up): `Auto` turns auto on too.
        let mut cli = base_cli();
        cli.model = Some("Auto".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(cfg.model_auto);
    }

    #[test]
    fn ollama_provider_env_routes() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        unsafe { std::env::set_var("ZEN_PROVIDER", "ollama") };
        let mut cli = base_cli();
        cli.model = Some("ollama/mistral:7b".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        unsafe { std::env::remove_var("ZEN_PROVIDER") };
        assert!(cfg.ollama);
        assert_eq!(cfg.model, "mistral:7b");
    }

    #[test]
    fn ollama_host_env_overrides_default() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        unsafe { std::env::set_var("OLLAMA_HOST", "192.168.1.5:11434") };
        let mut cli = base_cli();
        cli.model = Some("ollama/qwen3-coder:30b".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        unsafe { std::env::remove_var("OLLAMA_HOST") };
        assert!(cfg.ollama);
        assert_eq!(cfg.base_url, "http://192.168.1.5:11434/v1");
    }

    #[test]
    fn ollama_explicit_base_url_wins_over_default() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let mut cli = base_cli();
        cli.model = Some("ollama/qwen3-coder:30b".into());
        // Loopback http: issue #700 refuses remote http base URLs,
        // so this precedence test uses a local gateway address.
        cli.base_url = Some("http://127.0.0.1:11434/v1".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(cfg.ollama);
        assert_eq!(cfg.model, "qwen3-coder:30b");
        assert_eq!(cfg.base_url, "http://127.0.0.1:11434/v1");
    }

    #[test]
    fn ollama_empty_model_name_rejected() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let mut cli = base_cli();
        cli.model = Some("ollama/".into());
        let err = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap_err();
        assert!(err.to_string().contains("ollama/"), "unexpected: {err}");
    }

    #[test]
    fn unknown_provider_rejected() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let mut cli = base_cli();
        cli.provider = Some("wat".into());
        let err = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap_err();
        assert!(
            err.to_string().contains("unknown --provider"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn openrouter_provider_flag_accepted() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let mut cli = base_cli();
        cli.provider = Some("openrouter".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(!cfg.ollama);
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn openrouter_provider_flag_routes_direct_model_to_free_pool() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _key = EnvGuard::set("OPENAI_API_KEY", "test-key");
        // A bare non-catalog id routes direct to its own provider when
        // the key is set: without the flag the base URL leaves the pool.
        let mut cli = base_cli();
        cli.model = Some("openai/gpt-4o".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_ne!(cfg.base_url, DEFAULT_BASE_URL);
        // Naming openrouter brings it back to the free pool.
        let mut cli = base_cli();
        cli.provider = Some("openrouter".into());
        cli.model = Some("openai/gpt-4o".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(!cfg.ollama);
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn zen_provider_env_openrouter_routes_direct_model_to_free_pool() {
        // Kills the mutant that deletes `!` in the ZEN_PROVIDER empty
        // filter (line 829): a non-empty ZEN_PROVIDER must reach the
        // provider routing, so naming openrouter via env brings a
        // direct-routed model back to the free pool.
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _key = EnvGuard::set("OPENAI_API_KEY", "test-key");
        let _provider = EnvGuard::set("ZEN_PROVIDER", "openrouter");
        let mut cli = base_cli();
        cli.model = Some("openai/gpt-4o".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(!cfg.ollama);
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn empty_zen_provider_env_is_ignored() {
        // Kills the same line-829 mutant from the other side: an empty
        // ZEN_PROVIDER must be ignored, not treated as an unknown
        // provider name.
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _provider = EnvGuard::set("ZEN_PROVIDER", "");
        let cfg = resolve_config(&base_cli(), std::env::temp_dir().as_path()).unwrap();
        assert!(!cfg.ollama);
    }

    #[test]
    fn openrouter_provider_flag_keeps_openrouter_api_key() {
        // Kills the mutant that deletes `!` in the OPENROUTER_API_KEY
        // empty filter (line 862): a set key must survive as the
        // resolved api_key instead of being dropped.
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _key = EnvGuard::set("OPENROUTER_API_KEY", "sk-test-key");
        let mut cli = base_cli();
        cli.provider = Some("openrouter".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("sk-test-key"));
    }

    #[test]
    fn provider_key_env_wins_over_zen_api_key_for_base_url() {
        // Issue #668: base_url is OpenRouter, OPENROUTER_API_KEY is set,
        // and ZEN_API_KEY holds another provider's key. The provider's
        // own key must win; ZEN_API_KEY is a fallback, not an override.
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _zen_key = EnvGuard::set("ZEN_API_KEY", "sk-usF-fake-tokenrouter-key");
        let _or_key = EnvGuard::set("OPENROUTER_API_KEY", "sk-or-fake-openrouter-key");
        let _base = EnvGuard::set("ZEN_BASE_URL", "https://openrouter.ai/api/v1");
        let _model = EnvGuard::set("ZEN_MODEL", "nvidia/nemotron-3-ultra-550b-a55b:free");
        let cli = base_cli();
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(
            cfg.api_key.as_deref(),
            Some("sk-or-fake-openrouter-key"),
            "provider key must win over ZEN_API_KEY (issue #668)"
        );
    }

    #[test]
    fn generic_key_with_wrong_prefix_for_provider_is_an_error() {
        // Issue #668: ZEN_API_KEY holds another provider's key, base_url
        // is OpenRouter, and OPENROUTER_API_KEY is unset. Resolving must
        // fail with a clear error naming ZEN_API_KEY and
        // OPENROUTER_API_KEY, instead of succeeding and dying with a
        // bare 401 at the first prompt.
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _zen_key = EnvGuard::set("ZEN_API_KEY", "sk-usF-fake-tokenrouter-key");
        let _or_key = EnvGuard::remove("OPENROUTER_API_KEY");
        let _base = EnvGuard::set("ZEN_BASE_URL", "https://openrouter.ai/api/v1");
        let _model = EnvGuard::set("ZEN_MODEL", "nvidia/nemotron-3-ultra-550b-a55b:free");
        let cli = base_cli();
        let err = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ZEN_API_KEY"), "{msg}");
        assert!(msg.contains("OPENROUTER_API_KEY"), "{msg}");
        assert!(msg.contains("openrouter"), "{msg}");
    }

    #[test]
    fn expected_key_prefix_covers_anthropic_and_openrouter() {
        // Issue #668: only providers with a stable key prefix are
        // checked. The anthropic case kills the mutant that deletes
        // its match arm (it would fall through to `None` and skip
        // the check).
        assert_eq!(expected_key_prefix("openrouter"), Some("sk-or-"));
        assert_eq!(expected_key_prefix("anthropic"), Some("sk-ant-"));
        assert_eq!(expected_key_prefix("openai"), None);
        assert_eq!(expected_key_prefix("unknown-provider"), None);
    }

    #[test]
    fn anthropic_generic_key_with_wrong_prefix_is_an_error() {
        // Issue #668: a generic ZEN_API_KEY that cannot be an
        // Anthropic key must fail fast for an Anthropic base_url,
        // naming the variable to set instead.
        let err = check_api_key_prefix(
            "https://api.anthropic.com",
            "sk-or-test",
            "ZEN_API_KEY",
            None,
            false,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ZEN_API_KEY"), "{msg}");
        assert!(msg.contains("anthropic"), "{msg}");
        assert!(msg.contains("sk-ant-"), "{msg}");
        assert!(msg.contains("ANTHROPIC_API_KEY"), "{msg}");

        // A key with the Anthropic prefix passes from any source.
        check_api_key_prefix(
            "https://api.anthropic.com",
            "sk-ant-test",
            "ZEN_API_KEY",
            None,
            false,
        )
        .unwrap();

        // The provider's own env var is trusted as explicit.
        check_api_key_prefix(
            "https://api.anthropic.com",
            "proxy-key",
            "ANTHROPIC_API_KEY",
            None,
            false,
        )
        .unwrap();
    }

    #[test]
    fn model_env_key_for_another_provider_is_not_trusted() {
        // Issue #668 review note: a key from the model-named
        // provider's env var must not be trusted when base_url names
        // a different provider. Sending an Anthropic key to
        // OpenRouter is the bare-401 failure this check prevents.
        let err = check_api_key_prefix(
            "https://openrouter.ai/api/v1",
            "sk-ant-test",
            "ANTHROPIC_API_KEY",
            Some("ANTHROPIC_API_KEY"),
            false,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ANTHROPIC_API_KEY"), "{msg}");
        assert!(msg.contains("sk-or-"), "{msg}");
    }

    #[test]
    fn model_env_key_is_trusted_when_catalog_routing_applies() {
        // The trusted case: a catalog entry on the default base URL
        // is re-routed to its own provider before any request, so
        // its provider key passes even though the default base URL
        // names OpenRouter. The trust needs every half: with the
        // same key from a generic source it is still rejected, and
        // a catalog entry on an explicit base URL for another
        // provider is rejected too, because catalog routing does
        // not switch an explicit base URL.
        check_api_key_prefix(
            "https://openrouter.ai/api/v1",
            "sk-ant-test",
            "ANTHROPIC_API_KEY",
            Some("ANTHROPIC_API_KEY"),
            true,
        )
        .unwrap();
        let err = check_api_key_prefix(
            "https://openrouter.ai/api/v1",
            "sk-ant-test",
            "ZEN_API_KEY",
            Some("ANTHROPIC_API_KEY"),
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains("sk-or-"), "{err}");
        let err = check_api_key_prefix(
            "https://api.anthropic.com",
            "sk-or-test",
            "OPENROUTER_API_KEY",
            Some("OPENROUTER_API_KEY"),
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains("sk-ant-"), "{err}");
    }

    #[test]
    fn provider_names_are_case_insensitive() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let mut cli = base_cli();
        cli.provider = Some("OpenRouter".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        let mut cli = base_cli();
        cli.provider = Some("Ollama".into());
        cli.model = Some("llama3.1".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(cfg.ollama);
    }

    #[test]
    fn removed_provider_rejected_with_real_list() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        // experientiallabs is gone since #289; "wat" never was a
        // provider. anthropic/openai are registry providers since
        // B-655 and must be accepted, not rejected.
        for name in ["experientiallabs", "wat"] {
            let mut cli = base_cli();
            cli.provider = Some(name.into());
            let err = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap_err();
            assert!(
                err.to_string().contains(&format!(
                    "unknown --provider '{name}' (supported providers: {})",
                    crate::models::supported_provider_names().join(", ")
                )),
                "unexpected: {err}"
            );
        }
    }

    #[test]
    fn provider_anthropic_accepted_with_env_key() {
        // B-655 acceptance: `zen --provider anthropic` resolves to the
        // Anthropic endpoint and reads its key from ANTHROPIC_API_KEY.
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _key = EnvGuard::set("ANTHROPIC_API_KEY", "sk-ant-test");
        let mut cli = base_cli();
        cli.provider = Some("anthropic".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.base_url, "https://api.anthropic.com");
        assert_eq!(cfg.api_key.as_deref(), Some("sk-ant-test"));
    }

    #[test]
    fn provider_anthropic_accepted_without_key() {
        // Without the key the provider is still accepted (the missing
        // key is an auth failure at require_api_key_for_route time,
        // not a validation error at --provider time).
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _key = EnvGuard::remove("ANTHROPIC_API_KEY");
        let mut cli = base_cli();
        cli.provider = Some("Anthropic".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.base_url, "https://api.anthropic.com");
        assert_eq!(cfg.api_key, None);
    }

    #[test]
    fn provider_explicit_base_url_wins_over_registry() {
        // B-655: an explicit base URL (--base-url flag) beats the
        // provider's registry endpoint. Kills the mutants in the
        // routing guard: the base_url_explicit disjunction, the
        // guard itself, and both conjunctions. Note the provider key
        // is NOT read here: with an explicit base URL the registry
        // branch is skipped entirely, so the key stays whatever the
        // model/config resolution produced (none in this test).
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _key = EnvGuard::set("ANTHROPIC_API_KEY", "sk-ant-test");
        let mut cli = base_cli();
        cli.provider = Some("anthropic".into());
        cli.base_url = Some("https://gateway.internal/v1".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.base_url, "https://gateway.internal/v1");
        assert_eq!(cfg.api_key, None);
    }

    #[test]
    fn provider_empty_zen_base_url_env_is_not_explicit() {
        // B-655: an empty ZEN_BASE_URL does not count as an explicit
        // base URL, so --provider still routes to the registry
        // endpoint. Kills the mutant that drops the emptiness check
        // on the ZEN_BASE_URL leg of base_url_explicit.
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _key = EnvGuard::set("ANTHROPIC_API_KEY", "sk-ant-test");
        let _zen_base = EnvGuard::set("ZEN_BASE_URL", "");
        let mut cli = base_cli();
        cli.provider = Some("anthropic".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert_eq!(cfg.base_url, "https://api.anthropic.com");
        assert_eq!(cfg.api_key.as_deref(), Some("sk-ant-test"));
    }

    #[test]
    fn provider_settings_base_url_wins_over_registry() {
        // B-655: a base URL from the settings file also counts as
        // explicit and beats the provider's registry endpoint. Kills
        // the mutant that turns the merged-settings leg of the
        // base_url_explicit disjunction into a conjunction (with
        // only the settings URL set, the mutant makes the explicit
        // check false and the registry branch overwrites it).
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _key = EnvGuard::set("ANTHROPIC_API_KEY", "sk-ant-test");
        let home = std::env::temp_dir().join(format!("zen_cfg_prov_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let dir = std::env::temp_dir().join(format!("zen_cfg_prov_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        fs::write(
            dir.join(".zen/settings.json"),
            r#"{"baseUrl": "https://settings.internal/v1"}"#,
        )
        .unwrap();
        let mut cli = Cli::parse_from(["zen", "--setting-sources", "project", "--trust-folder"]);
        cli.provider = Some("anthropic".into());
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
        assert_eq!(cfg.base_url, "https://settings.internal/v1");
    }

    #[test]
    fn provider_empty_settings_base_url_is_not_explicit() {
        // B-655: an empty baseUrl in the settings file does not count
        // as explicit, so --provider still routes to the registry
        // endpoint. Kills the mutant that drops the emptiness check
        // on the merged-settings leg of base_url_explicit.
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let _key = EnvGuard::set("ANTHROPIC_API_KEY", "sk-ant-test");
        let home =
            std::env::temp_dir().join(format!("zen_cfg_prov_empty_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let dir = std::env::temp_dir().join(format!("zen_cfg_prov_empty_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".zen")).unwrap();
        fs::write(dir.join(".zen/settings.json"), r#"{"baseUrl": ""}"#).unwrap();
        let mut cli = Cli::parse_from(["zen", "--setting-sources", "project", "--trust-folder"]);
        cli.provider = Some("anthropic".into());
        let cfg = resolve_config_with_home(&cli, &dir, Some(&home)).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
        assert_eq!(cfg.base_url, "https://api.anthropic.com");
        assert_eq!(cfg.api_key.as_deref(), Some("sk-ant-test"));
    }

    #[test]
    fn non_ollama_model_untouched() {
        let (_env, _guards) = hermetic_env();
        let _ollama_env = clear_ollama_env();
        let mut cli = base_cli();
        cli.model = Some("gpt-4o".into());
        let cfg = resolve_config(&cli, std::env::temp_dir().as_path()).unwrap();
        assert!(!cfg.ollama);
        assert_eq!(cfg.model, "gpt-4o");
    }
}
