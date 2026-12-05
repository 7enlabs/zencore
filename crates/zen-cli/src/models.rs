use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use zen_core::{ChatMessage, ChatRequest, ChatResponse, LlmBackend, Usage};

pub struct CatalogModel {
    pub id: &'static str,
    pub provider: &'static str,
    pub context_window: u32,
    /// Exact model string the serving provider's endpoint accepts.
    /// Prefixed ids are only valid on the service that serves them,
    /// so a catalog id must never be sent to another gateway
    /// verbatim - that is what the gateway rejects with HTTP 400
    /// "Invalid Model Name". The free-pool ids are the wire ids.
    pub gateway_id: &'static str,
}

pub const FREE_MODEL_CATALOG: &[CatalogModel] = &[
    CatalogModel {
        // Default model: the free-pool entry verified live against
        // OpenRouter on 2026-11-23 (chat completions 200, including a
        // code-completion probe). The proposed default,
        // qwen/qwen3-coder:free, 404s there and is absent from the
        // listing, so it is not in the catalog at all. Context
        // window 1M tokens per the OpenRouter model listing; id and
        // gateway_id are the same here.
        id: "nvidia/nemotron-3-ultra-550b-a55b:free",
        provider: "openrouter",
        context_window: 1_000_000,
        gateway_id: "nvidia/nemotron-3-ultra-550b-a55b:free",
    },
    CatalogModel {
        // Second free-pool entry: listed free on OpenRouter
        // (2026-11-23); the endpoint routes to it (rate-limited,
        // HTTP 429, at verification time, not a 404). Its google/
        // prefix is also a registry provider, which keeps the
        // catalog-wins-over-direct-routing regression covered.
        id: "google/gemma-4-31b-it:free",
        provider: "openrouter",
        context_window: 262_144,
        gateway_id: "google/gemma-4-31b-it:free",
    },
];

/// Look a catalog entry up by its picker id.
pub fn catalog_entry(id: &str) -> Option<&'static CatalogModel> {
    FREE_MODEL_CATALOG.iter().find(|m| m.id == id)
}

/// Model string to put in the request for an id. Unknown ids (e.g. a
/// probed pool entry, which already is a gateway id for the current
/// provider) pass through unchanged.
pub fn gateway_model_id(id: &str) -> &str {
    catalog_entry(id).map(|m| m.gateway_id).unwrap_or(id)
}

/// Default context window when neither an explicit setting nor the
/// catalog knows the model (bug hunt B2).
pub const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

/// Effective context window for a session (bug hunt B2, direction (a),
/// Leader decision tin 9607): an explicit `context_window` setting wins,
/// else the catalog window of the configured model, else the 128k
/// default. The default model (nvidia/nemotron-3-ultra-550b-a55b:free,
/// 1M) used to compact at ~100k because the 128k default was used blindly.
pub fn effective_context_window(explicit: Option<u64>, model: &str) -> u64 {
    explicit
        .or_else(|| catalog_entry(model).map(|m| u64::from(m.context_window)))
        .unwrap_or(DEFAULT_CONTEXT_WINDOW)
}

/// Base URL of the free-model pool.
pub const FREE_POOL_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Canonical name of a provider, matched case-insensitively:
/// provider names are user-facing (`/provider <name>`), so casing
/// must not change the meaning. The source of truth is the
/// zen-agent provider registry (B-655): every provider it serves is
/// accepted here, not just the free-pool gateway. `None` for an
/// unknown provider.
pub fn canonical_provider(name: &str) -> Option<&'static str> {
    let name = name.to_ascii_lowercase();
    zen_agent::providers::provider_registry()
        .into_iter()
        .find(|p| p.key == name)
        .map(|p| p.key)
}

/// Provider names `--provider` accepts, in display order: ollama
/// first (the local runtime), then every provider in the zen-agent
/// registry (B-655). Used by the unknown-provider error so the list
/// can never drift from what `canonical_provider` accepts.
pub fn supported_provider_names() -> Vec<&'static str> {
    let mut names = vec!["ollama"];
    for info in zen_agent::providers::provider_registry() {
        if info.key != "ollama" {
            names.push(info.key);
        }
    }
    names
}

/// Whether a model string requests auto mode, matched
/// case-insensitively and ignoring surrounding whitespace: `auto` is
/// user-facing (`/model Auto`), so casing must not change the meaning
/// (PR #73 review follow-up), and `ZEN_MODEL` / a settings-file model
/// may carry stray spaces (PR #74 review follow-up).
pub fn is_auto_model(model: &str) -> bool {
    model.trim().eq_ignore_ascii_case("auto")
}

/// Shape of a model id the CLI will send to a provider (bug hunt R2,
/// issue #167): letters, digits and `- _ . / : @`, no whitespace or
/// control characters, no empty `/`- or `:`-separated part, and it
/// must start and end with a letter or digit.
///
/// This is format validation only, on purpose. The CLI deliberately
/// accepts model ids outside the 5-entry free catalog: any prefixed
/// id, any Ollama local model, any id a custom gateway serves (see
/// `gateway_model_id`, which passes unknown ids through unchanged),
/// so a catalog allowlist would reject models that work. A
/// well-formed id that does not exist still fails at the provider;
/// catching that locally would need a `/models` lookup, a network
/// call with its own failure modes. Returns the reason the id is
/// invalid, or `None` when it is fine.
pub fn invalid_model_reason(model: &str) -> Option<String> {
    if model.is_empty() {
        return Some("model id is empty".to_string());
    }
    if let Some(c) = model
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@')))
    {
        return Some(format!(
            "model id contains invalid character '{}' (allowed: letters, digits, - _ . / : @)",
            c.escape_debug()
        ));
    }
    if !model
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        || !model
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return Some("model id must start and end with a letter or digit".to_string());
    }
    for part in model.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Some(format!("model id has an empty or '.' part in '{model}'"));
        }
        let colon_parts: Vec<&str> = part.split(':').collect();
        if colon_parts.len() > 2 {
            return Some(format!("model id has more than one ':' in '{part}'"));
        }
        if colon_parts.iter().any(|p| p.is_empty()) {
            return Some(format!(
                "model id has an empty ':'-separated part in '{part}'"
            ));
        }
    }
    None
}

/// Full validation error message for an invalid model id, for the
/// exit-4 paths (config resolution, `eval --model`).
pub fn invalid_model_message(model: &str, reason: &str) -> String {
    format!(
        "invalid model '{model}': {reason} (model ids use letters, digits and - _ . / : @; run `zen models` to list the known free models)"
    )
}

/// Base URL of the provider that serves a catalog entry. `None` means
/// the current base URL stays.
///
/// The OpenAI-compatible endpoint wins when a provider has both: the
/// CLI's default transport is OpenAI-compatible, and the Anthropic
/// endpoint is only used by the Anthropic client. An Anthropic-only
/// provider (today just `anthropic`) resolves to its Anthropic URL.
/// A templated URL (today only cloudflare's `{ACCOUNT_ID}`) is
/// returned as-is; callers that route to it must resolve the template
/// first (see `provider_base_url_resolved`).
pub fn provider_base_url(provider: &str) -> Option<&'static str> {
    let provider = canonical_provider(provider)?;
    zen_agent::providers::find_provider(provider)
        .and_then(|info| info.openai_base_url.or(info.anthropic_base_url))
}

/// Resolved base URL for a provider: the registry endpoint with any
/// `{ACCOUNT_ID}` template filled from the environment. `None` when
/// the provider is unknown or its template cannot be resolved
/// (today only cloudflare needs `CLOUDFLARE_ACCOUNT_ID`).
pub fn provider_base_url_resolved(provider: &str) -> Option<String> {
    let base = provider_base_url(provider)?;
    zen_agent::providers::resolve_url_template(base)
}

/// Service serving a base URL: the default base is the free pool.
/// A custom base URL has no known provider, so catalog filtering
/// must not exclude anything there (catalog by real provider).
///
/// Every registry endpoint maps back to its provider (B-655), so the
/// key-required check and the auto-model routing see the provider
/// instead of an unknown base URL. Two exceptions, both deliberate:
/// ollama's local URL is NOT reverse-mapped — the ollama path routes
/// it, and mapping it would change fallback filtering, the /btw
/// fallback and the model list for local sessions; and a templated
/// URL (cloudflare's `{ACCOUNT_ID}`) matches by its resolved shape
/// (fixed prefix + suffix around the account id).
pub fn provider_for_base_url(base_url: &str) -> Option<&'static str> {
    // A hand-set base URL often arrives with a trailing slash or
    // stray whitespace (copy-paste); normalize before comparing so
    // the provider is still recognized (bug hunt C F4).
    let base_url = base_url.trim().trim_end_matches('/');
    for info in zen_agent::providers::provider_registry() {
        if info.key == "ollama" {
            continue;
        }
        for url in [info.openai_base_url, info.anthropic_base_url]
            .into_iter()
            .flatten()
        {
            if url == base_url {
                return Some(info.key);
            }
            // A templated URL never appears on the wire: match the
            // resolved shape (fixed prefix + suffix around the id).
            if let Some((prefix, suffix)) = url.split_once("{ACCOUNT_ID}")
                && base_url.starts_with(prefix)
                && base_url.ends_with(suffix)
            {
                return Some(info.key);
            }
        }
    }
    None
}

/// Catalog entries the provider really serves, in catalog order.
pub fn models_for_provider(provider: &str) -> Vec<&'static CatalogModel> {
    let provider = canonical_provider(provider);
    FREE_MODEL_CATALOG
        .iter()
        .filter(|m| Some(m.provider) == provider)
        .collect()
}

/// First catalog entry for a provider: the provider's default model.
pub fn provider_default_model(provider: &str) -> Option<&'static CatalogModel> {
    let provider = canonical_provider(provider)?;
    FREE_MODEL_CATALOG.iter().find(|m| m.provider == provider)
}

/// Environment variable holding the provider's API key. `None` means
/// keep the key the session already uses. Resolved from the
/// zen-agent registry (B-655): each provider names its own key env.
pub fn provider_api_key_env(provider: &str) -> Option<&'static str> {
    let provider = canonical_provider(provider)?;
    zen_agent::providers::find_provider(provider).and_then(|info| info.api_key_env)
}

struct ProbeTask {
    prompt: &'static str,
    check: fn(&str) -> f64,
}

fn check_exact_ok(out: &str) -> f64 {
    let t = out.trim();
    if t == "OK" {
        1.0
    } else if t.contains("OK") {
        0.5
    } else {
        0.15
    }
}

fn check_arithmetic(out: &str) -> f64 {
    let t = out.trim();
    if t == "4" {
        1.0
    } else if t.contains('4') {
        0.5
    } else {
        0.15
    }
}

fn check_code_completion(out: &str) -> f64 {
    if out.contains("a + b") || out.contains("a+b") {
        1.0
    } else if out.contains("return") {
        0.5
    } else {
        0.15
    }
}

const PROBE_TASKS: &[ProbeTask] = &[
    ProbeTask {
        prompt: "Reply with exactly: OK",
        check: check_exact_ok,
    },
    ProbeTask {
        prompt: "What is 2+2? Reply with just the number.",
        check: check_arithmetic,
    },
    ProbeTask {
        prompt: "Complete this Rust function, reply with code only:\nfn add(a: i32, b: i32) -> i32 {",
        check: check_code_completion,
    },
];

pub const PROBE_MAX_TOKENS: u32 = 32;

pub const PROBE_TIMEOUT_SECS: u64 = 30;

pub const PROBE_GAP: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelProbe {
    pub model: String,
    pub provider: String,
    pub context_window: Option<u32>,

    pub free: bool,

    pub latency_ms: u64,

    pub success: bool,

    pub score: f64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsCache {
    pub verified_at: String,

    pub base_url: String,
    pub results: Vec<ModelProbe>,
}

pub const CACHE_STALE_SECS: i64 = 24 * 3600;

pub fn cache_path(home: Option<&Path>) -> Option<PathBuf> {
    home.map(|h| h.join(".zen").join("models-cache.json"))
}

pub fn load_cache(home: Option<&Path>) -> Option<ModelsCache> {
    let path = cache_path(home)?;
    let text = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save_cache(home: Option<&Path>, cache: &ModelsCache) -> Result<()> {
    let path = cache_path(home).context("home directory not available")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(cache)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

pub fn cache_age_secs(cache: &ModelsCache) -> Option<i64> {
    let verified = chrono::DateTime::parse_from_rfc3339(&cache.verified_at).ok()?;
    Some(
        chrono::Utc::now()
            .signed_duration_since(verified)
            .num_seconds(),
    )
}

pub fn cache_is_stale(cache: &ModelsCache) -> bool {
    cache_age_secs(cache)
        .map(|a| a > CACHE_STALE_SECS)
        .unwrap_or(true)
}

// --- P0-2: free-model radar discipline -------------------------------------
//
// A fresh probe never replaces the cached pool silently:
//  1. the pool diff (added / removed / score-changed / best) is shown and
//     written to the radar log;
//  2. switching the pool needs the user's approval (default No);
//  3. the old pool is backed up before it is overwritten (a failed backup
//     refuses the switch), and can be restored with `zen models --restore`.

/// What changed between the cached pool and a freshly probed pool.
#[derive(Debug, Default, PartialEq)]
pub struct PoolDiff {
    /// Models present in the fresh probe but not in the cached pool.
    pub added: Vec<String>,
    /// Models present in the cached pool but missing from the fresh probe.
    pub removed: Vec<String>,
    /// Models present in both whose score moved: (model, old score, new score).
    pub score_changed: Vec<(String, f64, f64)>,
    /// Models present in both whose free status flipped:
    /// (model, was free, is free now).
    pub free_changed: Vec<(String, bool, bool)>,
}

impl PoolDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.score_changed.is_empty()
            && self.free_changed.is_empty()
    }
}

/// Score moves smaller than this are display noise, not a real change.
const SCORE_CHANGE_EPSILON: f64 = 0.005;

pub fn diff_pools(old: &[ModelProbe], new: &[ModelProbe]) -> PoolDiff {
    let mut diff = PoolDiff::default();
    for n in new {
        match old.iter().find(|o| o.model == n.model) {
            None => diff.added.push(n.model.clone()),
            Some(o) => {
                if (o.score - n.score).abs() > SCORE_CHANGE_EPSILON {
                    diff.score_changed.push((n.model.clone(), o.score, n.score));
                }
                if o.free != n.free {
                    diff.free_changed.push((n.model.clone(), o.free, n.free));
                }
            }
        }
    }
    for o in old {
        if !new.iter().any(|n| n.model == o.model) {
            diff.removed.push(o.model.clone());
        }
    }
    diff
}

/// One human-readable summary of a pool diff, for stderr and the radar log.
pub fn format_pool_diff(diff: &PoolDiff, old_best: Option<&str>, new_best: Option<&str>) -> String {
    if diff.is_empty() && old_best == new_best {
        return "free-model pool diff: no changes".to_string();
    }
    let mut lines = vec!["free-model pool diff (cached -> probed):".to_string()];
    for m in &diff.added {
        lines.push(format!("  + added: {}", m));
    }
    for m in &diff.removed {
        lines.push(format!("  - removed: {}", m));
    }
    for (m, o, n) in &diff.score_changed {
        lines.push(format!("  ~ score: {} {:.2} -> {:.2}", m, o, n));
    }
    for (m, was_free, is_free) in &diff.free_changed {
        lines.push(format!(
            "  ~ free: {} {} -> {}",
            m,
            if *was_free { "free" } else { "paid" },
            if *is_free { "free" } else { "paid" }
        ));
    }
    if old_best != new_best {
        lines.push(format!(
            "  best: {} -> {}",
            old_best.unwrap_or("(none)"),
            new_best.unwrap_or("(none)")
        ));
    }
    lines.join("\n")
}

/// Path of the pool backup: `models-cache.json.bak` next to the cache.
pub fn backup_path(home: Option<&Path>) -> Option<PathBuf> {
    cache_path(home).map(|p| p.with_extension("json.bak"))
}

/// Copy the current cache file to the backup path.
/// Returns Ok(true) when a cache file existed and was backed up,
/// Ok(false) when there was nothing to back up.
pub fn backup_cache(home: Option<&Path>) -> Result<bool> {
    let Some(path) = cache_path(home) else {
        return Ok(false);
    };
    if !path.is_file() {
        return Ok(false);
    }
    let bak = backup_path(home).context("home directory not available")?;
    std::fs::copy(&path, &bak)?;
    Ok(true)
}

/// Restore the pool from its backup file, returning the restored cache.
///
/// The backup is parsed and validated BEFORE the live cache is touched:
/// a corrupt `.bak` must not destroy a good pool. A failed restore leaves
/// the current cache exactly as it was.
pub fn restore_cache(home: Option<&Path>) -> Result<ModelsCache> {
    let bak = backup_path(home).context("home directory not available")?;
    if !bak.is_file() {
        anyhow::bail!("no model pool backup found (expected {})", bak.display());
    }
    let text = std::fs::read_to_string(&bak)?;
    let restored: ModelsCache =
        serde_json::from_str(&text).context("backup file is not a valid models cache")?;
    let path = cache_path(home).context("home directory not available")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(&bak, &path)?;
    Ok(restored)
}

/// Path of the append-only radar log: `~/.zen/models-radar.log`.
pub fn radar_log_path(home: Option<&Path>) -> Option<PathBuf> {
    home.map(|h| h.join(".zen").join("models-radar.log"))
}

/// Append one timestamped radar event line. Best-effort: callers warn on error.
pub fn append_radar_log(home: Option<&Path>, event: &str) -> Result<()> {
    let path = radar_log_path(home).context("home directory not available")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(file, "[{}] {}", chrono::Utc::now().to_rfc3339(), event)?;
    Ok(())
}

/// Ask the user to approve switching to a freshly probed pool.
/// Default is No: a non-terminal stdin, an unreadable answer, or anything
/// but y/yes refuses the switch.
pub fn confirm_pool_switch(reason: &str) -> bool {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return false;
    }
    eprint!("Free-model pool change: {}. Switch pool? [y/N] ", reason);
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    crate::session_mgmt::parse_confirmation_answer(&answer)
}

/// Outcome of the radar-discipline gate for a freshly probed pool.
pub enum SwitchOutcome {
    /// No old pool, or the switch was approved (old pool backed up).
    /// The caller may save the fresh cache.
    UseFresh,
    /// The switch was refused: keep the cached pool. Carries its results.
    UseOld(Vec<ModelProbe>),
}

/// Back up the old pool before it may be overwritten.
/// Returns false when the backup failed: the caller must then refuse the
/// switch, because overwriting without a backup would lose the old pool.
/// Returns true when the backup was saved or there was nothing to back up.
fn back_up_old_pool(home: Option<&Path>) -> bool {
    match backup_cache(home) {
        Ok(true) => {
            if let Err(e) = append_radar_log(home, "pool backup saved") {
                eprintln!("warning: could not write radar log: {:#}", e);
            }
            true
        }
        Ok(false) => true,
        Err(e) => {
            eprintln!("warning: could not back up old model pool: {:#}", e);
            false
        }
    }
}

fn log_radar(home: Option<&Path>, event: &str) {
    if let Err(e) = append_radar_log(home, event) {
        eprintln!("warning: could not write radar log: {:#}", e);
    }
}

/// Apply the P0-2 radar discipline to a freshly probed pool.
///
/// Shows the diff, writes it to the radar log, asks for approval when the
/// best model, the free catalog, or the provider changed, and backs up the
/// old pool before it may be overwritten. A failed backup refuses the
/// switch: the old pool is never overwritten without a backup.
/// `auto_approve` (`--yes`) records an approval without prompting; it never
/// approves a switch to a paid model because `best_model` only ever picks
/// free models. The `confirm` callback is the prompt used when approval is
/// needed (pass `confirm_pool_switch` in production; tests pass a scripted
/// answer).
pub fn maybe_switch_pool(
    home: Option<&Path>,
    cached: Option<&ModelsCache>,
    fresh: &ModelsCache,
    auto_approve: bool,
    confirm: &dyn Fn(&str) -> bool,
) -> SwitchOutcome {
    let Some(old) = cached else {
        return SwitchOutcome::UseFresh;
    };
    // A provider switch replaces the whole pool, but the diff is still real
    // information (all added / all removed) and the switch still needs
    // approval like any other pool change — never silently.
    let provider_switched = old.base_url != fresh.base_url;

    let old_best = best_model(&old.results).map(|m| m.model.clone());
    let new_best = best_model(&fresh.results).map(|m| m.model.clone());
    let diff = diff_pools(&old.results, &fresh.results);

    if !diff.is_empty() || old_best != new_best {
        let summary = format_pool_diff(&diff, old_best.as_deref(), new_best.as_deref());
        eprintln!("{}", summary);
        log_radar(
            home,
            &format!("pool diff: {}", summary.replace('\n', " | ")),
        );
    }

    let catalog_changed = !diff.added.is_empty() || !diff.removed.is_empty();
    if old_best == new_best && !catalog_changed {
        // Scores moved only: no pool switch to approve, but still preserve
        // the old pool before the caller overwrites it.
        if !back_up_old_pool(home) {
            eprintln!("pool switch refused; could not back up the cached pool");
            log_radar(home, "pool switch refused: backup failed");
            return SwitchOutcome::UseOld(old.results.clone());
        }
        return SwitchOutcome::UseFresh;
    }

    let change = if old_best != new_best {
        format!(
            "best changes '{}' -> '{}'",
            old_best.as_deref().unwrap_or("(none)"),
            new_best.as_deref().unwrap_or("(none)")
        )
    } else {
        format!(
            "catalog changes ({} added, {} removed)",
            diff.added.len(),
            diff.removed.len()
        )
    };
    let reason = if provider_switched {
        format!(
            "provider switch '{}' -> '{}': {}",
            old.base_url, fresh.base_url, change
        )
    } else {
        change
    };
    let approved = auto_approve || confirm(&reason);
    let decision = if approved {
        if auto_approve {
            "approved (--yes)"
        } else {
            "approved (prompt)"
        }
    } else {
        "refused (default No; re-run with --yes to approve)"
    };
    if !approved {
        log_radar(home, &format!("pool switch {}: {}", decision, reason));
        eprintln!(
            "pool switch refused; keeping cached pool (best: {})",
            old_best.as_deref().unwrap_or("(none)")
        );
        return SwitchOutcome::UseOld(old.results.clone());
    }
    if !back_up_old_pool(home) {
        eprintln!("pool switch refused; could not back up the cached pool");
        log_radar(home, "pool switch refused: backup failed");
        return SwitchOutcome::UseOld(old.results.clone());
    }
    log_radar(home, &format!("pool switch {}: {}", decision, reason));
    SwitchOutcome::UseFresh
}

pub fn aggregate_score(qualities: &[f64], avg_latency_ms: u64) -> f64 {
    if qualities.is_empty() {
        return 0.0;
    }
    let mean_q = qualities.iter().sum::<f64>() / qualities.len() as f64;
    let secs = avg_latency_ms as f64 / 1000.0;
    (mean_q / (1.0 + secs / 30.0)).clamp(0.0, 1.0)
}

pub fn best_model(results: &[ModelProbe]) -> Option<&ModelProbe> {
    // P0-2: the pool only ever recommends a free model. A non-free result
    // (e.g. a catalog entry that lost its free status) is never picked,
    // even when it scores highest.
    results
        .iter()
        .filter(|r| r.success && r.free)
        .max_by(|a, b| a.score.partial_cmp(&b.score).unwrap_or(Ordering::Equal))
}

pub async fn probe_model(
    backend: &dyn LlmBackend,
    model_id: &str,
    provider: &str,
    context_window: Option<u32>,
    free: bool,
) -> ModelProbe {
    let mut qualities = Vec::with_capacity(PROBE_TASKS.len());
    let mut latencies = Vec::with_capacity(PROBE_TASKS.len());

    for task in PROBE_TASKS {
        let req = ChatRequest {
            model: model_id.to_string(),
            messages: vec![ChatMessage::user(task.prompt)],
            tools: vec![],
            max_tokens: Some(PROBE_MAX_TOKENS),
        };
        let start = Instant::now();
        match backend.chat(req).await {
            Ok(resp) => {
                let text = resp.message.text();
                latencies.push(start.elapsed().as_millis() as u64);
                qualities.push((task.check)(&text));
            }
            Err(e) => {
                return ModelProbe {
                    model: model_id.to_string(),
                    provider: provider.to_string(),
                    context_window,
                    free,
                    latency_ms: 0,
                    success: false,
                    score: 0.0,
                    last_error: Some(short_error(&e.to_string())),
                };
            }
        }
    }

    let avg_latency = latencies.iter().sum::<u64>() / latencies.len().max(1) as u64;
    ModelProbe {
        model: model_id.to_string(),
        provider: provider.to_string(),
        context_window,
        free,
        latency_ms: avg_latency,
        success: true,
        score: aggregate_score(&qualities, avg_latency),
        last_error: None,
    }
}

fn short_error(msg: &str) -> String {
    let first_line = msg.lines().next().unwrap_or(msg);
    let mut s: String = first_line.chars().take(120).collect();
    if first_line.chars().count() > 120 {
        s.push('…');
    }
    s
}

/// True when `msg` carries `code` as a standalone status token: the
/// characters around the match must not be alphanumeric, so "4010",
/// "1401" and ids like "gpt-401x" do not count as a 401 status.
fn contains_status_code(msg: &str, code: &str) -> bool {
    msg.match_indices(code).any(|(i, _)| {
        let before_ok = msg[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let after_ok = msg[i + code.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        before_ok && after_ok
    })
}

/// True when a probe failure is a rejected key (401 / unauthorized):
/// every model at the same base URL shares the key, so one such
/// failure means the rest will fail identically (issue #668). Only the
/// wrong-key shape fails fast; other failures (model not found, rate
/// limit, timeout) keep probing the remaining models. A 403 is
/// deliberately not a fail-fast shape here: it can gate a single
/// model (tier or data-policy limits) while the key still works for
/// the rest, unlike the doctor's key check, which probes the key
/// itself and treats 401/403 alike as a rejected key.
fn is_auth_probe_error(msg: &str) -> bool {
    contains_status_code(msg, "401")
        || msg.contains("Unauthorized")
        || msg.contains("unauthorized")
        || msg.contains("authentication failed")
}

/// True when a probe failed because the provider rejected the key
/// (issue #668): the same key serves every model at this base URL,
/// so `models_command` stops instead of repeating the failure.
fn probe_rejected_key(probe: &ModelProbe) -> bool {
    !probe.success && probe.last_error.as_deref().is_some_and(is_auth_probe_error)
}

pub struct ProbeClient {
    base_url: String,
    api_key: Option<String>,
    http: reqwest::Client,
}

impl ProbeClient {
    pub fn new(base_url: &str, api_key: Option<String>) -> Result<Self, reqwest::Error> {
        Self::with_extra_roots(base_url, api_key, zen_core::extra_root_pem().as_deref())
    }

    fn with_extra_roots(
        base_url: &str,
        api_key: Option<String>,
        extra_roots: Option<&[u8]>,
    ) -> Result<Self, reqwest::Error> {
        let http = build_probe_http(extra_roots)?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            http,
        })
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }
}

/// HTTP client for requests that carry a provider API key (key
/// checks, model listing). Issue #698: the same-origin redirect
/// policy keeps the key from following a cross-origin redirect.
fn credential_http_client(timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(zen_agent::same_origin_redirect_policy())
        .build()
}

/// Build the probe HTTP client. Extra roots are applied the same way as
/// in `zen-agent`'s `build_http_with_roots`: a PEM bundle that does not
/// parse is ignored, but a parsed certificate the TLS backend rejects
/// fails the build instead of silently falling back to a default client.
fn build_probe_http(extra_roots: Option<&[u8]>) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(PROBE_TIMEOUT_SECS))
        .redirect(zen_agent::same_origin_redirect_policy());
    if let Some(pem) = extra_roots
        && let Ok(certs) = reqwest::Certificate::from_pem_bundle(pem)
    {
        for c in certs {
            builder = builder.add_root_certificate(c);
        }
    }
    builder.build()
}

#[derive(Deserialize)]
struct ProbeChatResponse {
    #[serde(default)]
    choices: Vec<ProbeChoice>,
    #[serde(default)]
    usage: Option<ProbeUsage>,
}

#[derive(Deserialize)]
struct ProbeChoice {
    message: ProbeMessage,
}

#[derive(Deserialize)]
struct ProbeMessage {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Deserialize)]
struct ProbeUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

#[async_trait::async_trait]
impl LlmBackend for ProbeClient {
    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        let mut r = self.http.post(self.endpoint()).json(&serde_json::json!({
            "model": req.model,
            "messages": req.messages,
            "max_tokens": req.max_tokens,
        }));
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.is_empty()) {
            r = r.bearer_auth(key);
        }
        let resp = r.send().await?.error_for_status()?;
        let body: ProbeChatResponse = resp.json().await?;
        let choice = body
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("probe: empty choices in response"))?;
        let usage = body.usage.unwrap_or(ProbeUsage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
        });
        Ok(ChatResponse {
            message: ChatMessage::assistant(choice.message.content, None),
            usage: Usage {
                prompt_tokens: usage.prompt_tokens,
                completion_tokens: usage.completion_tokens,
                total_tokens: usage.total_tokens,
                ..Default::default()
            },
            finish_reason: None,
        })
    }
}

pub struct DiscoveredModel {
    pub id: String,
    pub free: bool,
}

fn id_looks_free(id: &str) -> bool {
    id.ends_with(":free")
}

/// Result of verifying an API key against a base URL (issue #668):
/// the doctor reports whether the key actually works, instead of
/// just "configured".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCheck {
    /// The provider accepted the key (2xx from GET /models).
    Valid,
    /// The provider rejected the key (401/403).
    Rejected,
    /// Could not tell (network error, timeout, other status).
    Unknown,
}

/// Verify an API key against a base URL by calling GET /models once.
/// Best-effort: never fails, and never takes long (5s timeout), so the
/// doctor stays usable offline.
pub async fn check_api_key(base_url: &str, api_key: &str) -> KeyCheck {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let http = match credential_http_client(Duration::from_secs(5)) {
        Ok(c) => c,
        Err(_) => return KeyCheck::Unknown,
    };
    let resp = match http.get(&url).bearer_auth(api_key).send().await {
        Ok(r) => r,
        Err(_) => return KeyCheck::Unknown,
    };
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        KeyCheck::Valid
    } else if status == 401 || status == 403 {
        KeyCheck::Rejected
    } else {
        KeyCheck::Unknown
    }
}

pub async fn fetch_models_list(base_url: &str, api_key: Option<&str>) -> Vec<DiscoveredModel> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let http = credential_http_client(Duration::from_secs(15));
    let http = match http {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let mut req = http.get(&url);
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        req = req.bearer_auth(key);
    }
    let body: serde_json::Value = match req.send().await {
        Ok(r) => match r.error_for_status() {
            Ok(ok) => match ok.json().await {
                Ok(v) => v,
                Err(_) => return vec![],
            },
            Err(_) => return vec![],
        },
        Err(_) => return vec![],
    };
    let data = body
        .get("data")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    data.iter()
        .filter_map(|m| m.get("id")?.as_str().map(|s| s.to_string()))
        .map(|id| {
            let priced_zero = body_pointer_free(&body, &id);
            DiscoveredModel {
                free: id_looks_free(&id) || priced_zero,
                id,
            }
        })
        .collect()
}

fn body_pointer_free(body: &serde_json::Value, id: &str) -> bool {
    let entry = body.get("data").and_then(|d| d.as_array()).and_then(|arr| {
        arr.iter()
            .find(|m| m.get("id").and_then(|v| v.as_str()) == Some(id))
    });
    let pricing = match entry.and_then(|e| e.get("pricing")) {
        Some(p) => p,
        None => return false,
    };
    let zero = |v: &serde_json::Value| v.as_str() == Some("0");
    pricing.get("prompt").map(zero).unwrap_or(false)
        && pricing.get("completion").map(zero).unwrap_or(false)
}

pub struct Candidate {
    pub id: String,
    pub provider: String,
    pub context_window: Option<u32>,
    pub free: bool,
}

pub fn merge_candidates(
    catalog: &[CatalogModel],
    discovered: &[DiscoveredModel],
) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = catalog
        .iter()
        .map(|c| Candidate {
            id: c.id.to_string(),
            provider: c.provider.to_string(),
            context_window: Some(c.context_window),
            free: true,
        })
        .collect();
    for d in discovered {
        if let Some(existing) = out.iter_mut().find(|c| c.id == d.id) {
            // The live discovery signal wins over the static catalog: an id
            // the provider now reports as paid must not keep probing (and
            // ranking) as free.
            if !d.free {
                existing.free = false;
            }
            continue;
        }

        if d.free {
            out.push(Candidate {
                id: d.id.clone(),
                provider: "discovered".to_string(),
                context_window: None,
                free: true,
            });
        }
    }
    out
}

pub async fn models_command(
    cli: &crate::cli::Cli,
    cwd: &Path,
    home: Option<&Path>,
    args: &crate::cli::ModelsArgs,
) -> Result<()> {
    // P0-2: explicit rollback to the backed-up pool. This is the recovery
    // path when a probe went wrong; the flag itself is the confirmation.
    if args.restore {
        let restored = restore_cache(home)?;
        let best = best_model(&restored.results).map(|m| m.model.clone());
        if !cli.quiet {
            println!(
                "restored model pool from backup ({} model(s), best: {})",
                restored.results.len(),
                best.as_deref().unwrap_or("(none)")
            );
        }
        log_radar(home, "pool restored from backup");
        return Ok(());
    }

    let cfg = crate::settings::resolve_config_with_home(cli, cwd, home)?;

    let cached = load_cache(home);
    let cache_usable = cached.as_ref().is_some_and(|c| c.base_url == cfg.base_url);

    let results: Vec<ModelProbe> = if args.refresh || !cache_usable {
        if !args.best {
            eprintln!("probing free models at {} ...", cfg.base_url);
        }
        let discovered = fetch_models_list(&cfg.base_url, cfg.api_key.as_deref()).await;
        let candidates = merge_candidates(FREE_MODEL_CATALOG, &discovered);
        if candidates.is_empty() {
            anyhow::bail!(
                "no candidate free models found (static catalog is empty and /models discovery failed)"
            );
        }
        let backend = ProbeClient::new(&cfg.base_url, cfg.api_key.clone())
            .with_context(|| format!("failed to build probe HTTP client for {}", cfg.base_url))?;
        let mut results = Vec::with_capacity(candidates.len());
        for (i, cand) in candidates.iter().enumerate() {
            if !args.best {
                eprintln!("  [{}/{}] probing {} ...", i + 1, candidates.len(), cand.id);
            }
            let probe = probe_model(
                &backend,
                &cand.id,
                &cand.provider,
                cand.context_window,
                cand.free,
            )
            .await;
            if !args.best {
                eprintln!(
                    "           {}",
                    if probe.success {
                        format!(
                            "ok  score={:.2} latency={}ms",
                            probe.score, probe.latency_ms
                        )
                    } else {
                        format!(
                            "FAIL {}",
                            probe.last_error.as_deref().unwrap_or("unknown error")
                        )
                    }
                );
            }
            // Issue #668: one rejected key fails every probe identically
            // (same key, same base URL), so stop after the first 401
            // instead of repeating it for each model.
            if probe_rejected_key(&probe) {
                let provider = provider_for_base_url(&cfg.base_url);
                let env = provider
                    .and_then(provider_api_key_env)
                    .unwrap_or("ZEN_API_KEY");
                anyhow::bail!(
                    "API key rejected by {} ({}). The key does not belong to this provider: set {}, or change --base-url.",
                    cfg.base_url,
                    probe.last_error.as_deref().unwrap_or("unauthorized"),
                    env
                );
            }
            results.push(probe);
            if i + 1 < candidates.len() {
                tokio::time::sleep(PROBE_GAP).await;
            }
        }
        let fresh = ModelsCache {
            verified_at: chrono::Utc::now().to_rfc3339(),
            base_url: cfg.base_url.clone(),
            results: results.clone(),
        };
        // P0-2 radar discipline: a fresh probe never replaces the cached
        // pool silently (diff shown + logged, approval on best/catalog
        // change, old pool backed up). A refused switch keeps using the
        // cached pool for the rest of this command.
        match maybe_switch_pool(
            home,
            cached.as_ref(),
            &fresh,
            args.yes,
            &confirm_pool_switch,
        ) {
            SwitchOutcome::UseFresh => {
                if let Err(e) = save_cache(home, &fresh) {
                    eprintln!("warning: could not save models cache: {:#}", e);
                }
                results
            }
            SwitchOutcome::UseOld(old_results) => old_results,
        }
    } else {
        // cache_usable is true here, so the cache must be present —
        // but that invariant lives only in a comment, so fail with a
        // clear error instead of panicking if a later refactor breaks
        // it (core-perfect phase 1, C4). There is no static-catalog
        // fallback for probe results; re-probing is the recovery path.
        let Some(cache) = cached else {
            anyhow::bail!(
                "models cache is missing even though it was usable; run `zen models --refresh` to re-probe"
            );
        };
        if cache_is_stale(&cache) {
            let age = cache_age_secs(&cache).unwrap_or(-1);
            eprintln!(
                "warning: models cache is {} old (>24h); run `zen models --refresh` to re-probe",
                human_age(age)
            );
        }
        cache.results
    };

    if args.best {
        match best_model(&results) {
            Some(m) => {
                if !cli.quiet {
                    println!("{}", m.model);
                }
                Ok(())
            }
            None => {
                eprintln!(
                    "zen models: no working model found (all {} candidates failed probing)",
                    results.len()
                );
                std::process::exit(1);
            }
        }
    } else if (cli.json_output || cli.raw) && !cli.quiet {
        if cli.raw {
            println!("{}", serde_json::to_string(&results)?);
        } else {
            println!("{}", serde_json::to_string_pretty(&results)?);
        }
        Ok(())
    } else {
        if !cli.quiet {
            print_table(&results, &cfg.base_url);
        }
        Ok(())
    }
}

pub(crate) fn human_age(secs: i64) -> String {
    if secs < 0 {
        return "unknown age".to_string();
    }
    if secs < 90 {
        format!("{}s", secs)
    } else if secs < 5400 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

fn fmt_ctx(ctx: Option<u32>) -> String {
    match ctx {
        Some(c) if c >= 1_000_000 => format!("{}M", c / 1_000_000),
        Some(c) if c >= 1000 => format!("{}k", c / 1000),
        Some(c) => c.to_string(),
        None => "-".to_string(),
    }
}

fn fmt_latency(ms: u64, success: bool) -> String {
    if !success {
        return "-".to_string();
    }
    if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}ms", ms)
    }
}

fn print_table(results: &[ModelProbe], base_url: &str) {
    println!(
        "zen models - {} candidate(s) from {}",
        results.len(),
        base_url
    );
    println!(
        "  {:<40} {:<16} {:>6} {:>7} {:>8} {:>6}  STATUS",
        "MODEL", "PROVIDER", "CTX", "PRICE", "LATENCY", "SCORE"
    );
    let best = best_model(results).map(|m| m.model.clone());
    for r in results {
        let status = if Some(&r.model) == best.as_ref() {
            "✓ recommended"
        } else if r.success {
            "✓"
        } else {
            "✗ failed"
        };
        let detail = if !r.success {
            format!(" ({})", r.last_error.as_deref().unwrap_or("error"))
        } else {
            String::new()
        };
        println!(
            "  {:<40} {:<16} {:>6} {:>7} {:>8} {:>6}  {}{}",
            truncate(&r.model, 40),
            truncate(&r.provider, 16),
            fmt_ctx(r.context_window),
            if r.free { "$0.00" } else { "?" },
            fmt_latency(r.latency_ms, r.success),
            if r.success {
                format!("{:.2}", r.score)
            } else {
                "-".to_string()
            },
            status,
            detail,
        );
    }
    if best.is_none() {
        println!("  no working model found; run `zen models --refresh` to retry");
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        // Cut on a char boundary: slicing by bytes panics when the cut
        // point falls inside a multi-byte char (issue #450).
        let end = s.floor_char_boundary(max.saturating_sub(1));
        format!("{}…", &s[..end])
    }
}

#[cfg(test)]
mod tests {
    // Issue #698: the credential-bearing clients in this module must
    // refuse cross-origin redirects, like the zen-agent API client.
    #[tokio::test]
    async fn credential_client_refuses_cross_origin_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);
        tokio::spawn(async move {
            if target.accept().await.is_ok() {
                let _ = tx.send(()).await;
            }
        });
        let redir = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = redir.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/models\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        let http = credential_http_client(Duration::from_secs(5)).unwrap();
        let res = http
            .get(format!("http://{redir_addr}/models"))
            .bearer_auth("secret-key-698")
            .send()
            .await;
        assert!(
            res.is_err(),
            "cross-origin redirect must be refused: {res:?}"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), rx.recv())
                .await
                .is_err(),
            "redirect target must not be contacted"
        );
    }

    use super::*;
    use clap::Parser;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct MockBackend {
        queue: Mutex<VecDeque<anyhow::Result<String>>>,
    }

    impl MockBackend {
        fn replies(texts: Vec<&str>) -> Self {
            Self {
                queue: Mutex::new(texts.into_iter().map(|t| Ok(t.to_string())).collect()),
            }
        }
        fn errors(errs: Vec<&str>) -> Self {
            Self {
                queue: Mutex::new(
                    errs.into_iter()
                        .map(|e| Err(anyhow::anyhow!("{}", e)))
                        .collect(),
                ),
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmBackend for MockBackend {
        async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
            assert_eq!(
                req.max_tokens,
                Some(PROBE_MAX_TOKENS),
                "probes must stay cheap"
            );
            let text = self
                .queue
                .lock()
                .unwrap()
                .pop_front()
                .expect("mock: more probe calls than scripted replies")?;
            Ok(ChatResponse {
                message: ChatMessage::assistant(Some(text), None),
                usage: Usage {
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    total_tokens: 15,
                    ..Default::default()
                },
                finish_reason: Some("stop".into()),
            })
        }
    }

    fn probe(id: &str, success: bool, score: f64) -> ModelProbe {
        ModelProbe {
            model: id.to_string(),
            provider: "test".to_string(),
            context_window: None,
            free: true,
            latency_ms: if success { 1200 } else { 0 },
            success,
            score,
            last_error: if success {
                None
            } else {
                Some("boom".to_string())
            },
        }
    }

    // Issue #698 mutant guard: fetch_models_list must return the
    // models the endpoint lists, not an empty vec.
    #[tokio::test]
    async fn fetch_models_list_returns_listed_models() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(2);
        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let _ = tx
                    .send(String::from_utf8_lossy(&buf[..n]).into_owned())
                    .await;
                let body = r#"{"data":[{"id":"alpha-1"},{"id":"beta-2:free"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let base = format!("http://{addr}/v1");
        let models = fetch_models_list(&base, Some("test-key")).await;
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["alpha-1", "beta-2:free"]);
        assert!(models[1].free, ":free suffix must mark the model free");
        let req1 = rx.recv().await.unwrap();
        assert!(
            req1.to_lowercase()
                .contains("authorization: bearer test-key"),
            "non-empty key must be sent as Bearer, got: {req1}"
        );
        let _ = fetch_models_list(&base, Some("")).await;
        let req2 = rx.recv().await.unwrap();
        assert!(
            !req2.to_lowercase().contains("authorization:"),
            "empty key must not send an Authorization header, got: {req2}"
        );
    }

    #[tokio::test]
    async fn probe_all_tasks_pass_scores_high() {
        let b = MockBackend::replies(vec![
            "OK",
            "4",
            "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}",
        ]);
        let r = probe_model(&b, "m", "p", None, true).await;
        assert!(r.success);
        assert!(
            r.score > 0.9,
            "perfect replies should score near 1.0, got {}",
            r.score
        );
        assert!(r.last_error.is_none());
    }

    #[tokio::test]
    async fn probe_chatty_but_correct_gets_partial_credit() {
        let b = MockBackend::replies(vec!["Sure! OK", "The answer is 4.", "return a+b; // done"]);
        let r = probe_model(&b, "m", "p", None, true).await;
        assert!(r.success);
        assert!(
            r.score > 0.4 && r.score < 0.9,
            "partial credit expected, got {}",
            r.score
        );
    }

    #[tokio::test]
    async fn probe_error_fails_the_model() {
        let b = MockBackend::errors(vec!["timeout after 30s"]);
        let r = probe_model(&b, "m", "p", None, true).await;
        assert!(!r.success);
        assert_eq!(r.score, 0.0);
        assert_eq!(r.latency_ms, 0);
        assert!(r.last_error.unwrap().contains("timeout"));
    }

    #[tokio::test]
    async fn probe_second_task_error_fails_the_model() {
        let b = MockBackend {
            queue: Mutex::new(VecDeque::from([
                Ok("OK".to_string()),
                Err(anyhow::anyhow!("429 rate limited")),
            ])),
        };
        let r = probe_model(&b, "m", "p", None, true).await;
        assert!(!r.success);
        assert_eq!(r.score, 0.0);
    }

    #[tokio::test]
    async fn probe_client_carries_usage_from_response() {
        // Issue #685: ProbeClient mapped the provider usage into
        // Usage without any test asserting the three fields, so
        // deleting any of them (falling back to 0) stayed green. A
        // one-shot local HTTP server returns sentinel usage
        // 7/3/10; the chat response must carry all three.
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_server = seen.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                seen_server
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request).to_lowercase());
                let body = r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });
        let req = || ChatRequest {
            model: "probe-model".into(),
            messages: vec![],
            tools: vec![],
            max_tokens: Some(16),
        };
        let client = ProbeClient {
            base_url: format!("http://{addr}/v1"),
            api_key: None,
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        let resp = client.chat(req()).await.unwrap();
        assert_eq!(resp.usage.prompt_tokens, 7);
        assert_eq!(resp.usage.completion_tokens, 3);
        assert_eq!(resp.usage.total_tokens, 10);

        // A non-empty key must ride as a bearer header; the
        // delete-! mutant on the key filter would drop it.
        let authed = ProbeClient {
            base_url: format!("http://{addr}/v1"),
            api_key: Some("probe-key-685".into()),
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        let resp = authed.chat(req()).await.unwrap();
        assert_eq!(resp.usage.prompt_tokens, 7);
        assert_eq!(resp.usage.completion_tokens, 3);
        assert_eq!(resp.usage.total_tokens, 10);
        server.join().unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(
            !seen[0].contains("authorization:"),
            "keyless probe must not send an auth header: {}",
            seen[0]
        );
        assert!(
            seen[1].contains("authorization: bearer probe-key-685"),
            "keyed probe must send its bearer header: {}",
            seen[1]
        );
    }

    #[test]
    fn is_auth_probe_error_matches_each_auth_shape_alone() {
        // Issue #668 fail-fast: each auth shape on its own must match.
        // A single-shape message kills the `||` -> `&&` mutant on the
        // join before it, because the mutant then needs two shapes at
        // once; every case here also kills `-> false`.
        for msg in [
            "401",
            "HTTP 401 from provider",
            "status=401,",
            "(401)",
            "HTTP status client error (401 Unauthorized) for url",
            "Unauthorized",
            "unauthorized",
            "authentication failed",
            "request failed: authentication failed for key",
        ] {
            assert!(is_auth_probe_error(msg), "auth shape must match: {msg}");
        }
    }

    #[test]
    fn is_auth_probe_error_rejects_non_auth_failures() {
        // Only the wrong-key shape fails fast; other failures keep
        // probing. Each case kills the `-> true` mutant.
        for msg in [
            "",
            "model not found",
            "403 Forbidden",
            "429 rate limited",
            "timeout after 30s",
            "connection reset by peer",
            // Review note: a bare substring match on "401" also fires
            // inside longer digit runs and ids; only a standalone 401
            // status token is a rejected key.
            "4010",
            "1401",
            "a401",
            "401a",
            "HTTP 4010: too long",
            "error 14012 from provider",
            "model gpt-401x not found",
        ] {
            assert!(
                !is_auth_probe_error(msg),
                "non-auth failure must not match: {msg}"
            );
        }
    }

    async fn key_check_with_status(status: u16) -> KeyCheck {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status} Test\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        check_api_key(&format!("http://{addr}"), "test-key").await
    }

    #[tokio::test]
    async fn check_api_key_maps_status_to_key_check() {
        // Issue #668 doctor probe: 2xx accepts the key, 401/403 reject
        // it, anything else cannot tell. The 401 and 403 cases kill
        // the `||` -> `&&` mutant (it needs both statuses at once);
        // the 500 case kills both `==` -> `!=` mutants (each turns a
        // non-auth status into a rejection).
        assert_eq!(key_check_with_status(200).await, KeyCheck::Valid);
        assert_eq!(key_check_with_status(204).await, KeyCheck::Valid);
        assert_eq!(key_check_with_status(401).await, KeyCheck::Rejected);
        assert_eq!(key_check_with_status(403).await, KeyCheck::Rejected);
        assert_eq!(key_check_with_status(404).await, KeyCheck::Unknown);
        assert_eq!(key_check_with_status(429).await, KeyCheck::Unknown);
        assert_eq!(key_check_with_status(500).await, KeyCheck::Unknown);
    }

    #[tokio::test]
    async fn check_api_key_unreachable_is_unknown() {
        // Best-effort: a refused connection cannot tell, never fails.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        assert_eq!(
            check_api_key(&format!("http://{addr}"), "test-key").await,
            KeyCheck::Unknown
        );
    }

    #[test]
    fn probe_rejected_key_requires_failed_auth_probe() {
        // Issue #668: models_command stops after the first rejected
        // key. Only a failed probe with an auth error counts: the
        // failed non-auth case kills `&&` -> `||`, the failed auth
        // case kills deleting `!`.
        let mut failed_auth = probe("m", false, 0.0);
        failed_auth.last_error = Some("HTTP 401 Unauthorized".to_string());
        assert!(probe_rejected_key(&failed_auth));

        let mut failed_other = probe("m", false, 0.0);
        failed_other.last_error = Some("model not found".to_string());
        assert!(!probe_rejected_key(&failed_other));

        let mut failed_no_error = probe("m", false, 0.0);
        failed_no_error.last_error = None;
        assert!(!probe_rejected_key(&failed_no_error));

        let ok = probe("m", true, 1.0);
        assert!(!probe_rejected_key(&ok));

        let mut ok_with_auth_text = probe("m", true, 1.0);
        ok_with_auth_text.last_error = Some("HTTP 401 Unauthorized".to_string());
        assert!(!probe_rejected_key(&ok_with_auth_text));
    }

    #[test]
    fn aggregate_score_penalises_latency() {
        let fast = aggregate_score(&[1.0, 1.0, 1.0], 1_000);
        let slow = aggregate_score(&[1.0, 1.0, 1.0], 30_000);
        assert!(fast > slow);
        assert!(
            (slow - 0.5).abs() < 0.01,
            "30s latency should halve the score, got {}",
            slow
        );
    }

    #[test]
    fn aggregate_score_empty_is_zero() {
        assert_eq!(aggregate_score(&[], 100), 0.0);
    }

    #[test]
    fn best_model_picks_highest_score_and_skips_failures() {
        let results = vec![
            probe("low", true, 0.5),
            probe("dead", false, 0.0),
            probe("high", true, 0.9),
        ];
        assert_eq!(best_model(&results).unwrap().model, "high");
    }

    #[test]
    fn best_model_none_when_all_failed() {
        let results = vec![probe("a", false, 0.0), probe("b", false, 0.0)];
        assert!(best_model(&results).is_none());
    }

    #[test]
    fn merge_candidates_dedupes_and_keeps_catalog_metadata() {
        let discovered = vec![
            DiscoveredModel {
                id: "google/gemma-4-31b-it:free".to_string(),
                free: true,
            },
            DiscoveredModel {
                id: "new/model:free".to_string(),
                free: true,
            },
            DiscoveredModel {
                id: "paid/model".to_string(),
                free: false,
            },
        ];
        let merged = merge_candidates(FREE_MODEL_CATALOG, &discovered);
        assert_eq!(merged.len(), FREE_MODEL_CATALOG.len() + 1);
        let gemma = merged
            .iter()
            .find(|c| c.id == "google/gemma-4-31b-it:free")
            .unwrap();
        assert_eq!(gemma.provider, "openrouter");
        assert_eq!(gemma.context_window, Some(262_144));
        assert!(merged.iter().any(|c| c.id == "new/model:free"));
        assert!(!merged.iter().any(|c| c.id == "paid/model"));
    }

    #[test]
    fn cache_roundtrip_and_staleness() {
        let dir = std::env::temp_dir().join(format!("zen-models-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let fresh = ModelsCache {
            verified_at: chrono::Utc::now().to_rfc3339(),
            base_url: "https://x".to_string(),
            results: vec![probe("m", true, 0.8)],
        };
        save_cache(Some(&dir), &fresh).unwrap();
        let loaded = load_cache(Some(&dir)).unwrap();
        assert_eq!(loaded.results.len(), 1);
        assert_eq!(loaded.results[0].model, "m");
        assert!(!cache_is_stale(&loaded));

        let old = ModelsCache {
            verified_at: "2020-01-01T00:00:00Z".to_string(),
            ..fresh
        };
        assert!(cache_is_stale(&old));
        assert!(cache_age_secs(&old).unwrap() > CACHE_STALE_SECS);

        std::fs::write(dir.join(".zen").join("models-cache.json"), "not json").unwrap();
        assert!(load_cache(Some(&dir)).is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn short_error_truncates_long_messages() {
        let long = "e".repeat(500);
        assert!(short_error(&long).chars().count() <= 121);
        assert_eq!(short_error("one\ntwo"), "one");
    }

    #[test]
    fn truncate_stays_on_char_boundaries() {
        // Issue #450: truncate sliced by bytes, so a non-ASCII id whose
        // cut point falls inside a multi-byte char panicked. The cut must
        // land on a char boundary instead.
        assert_eq!(truncate("aébcdef", 3), "a…");
        assert_eq!(truncate("héllo", 3), "h…");
        assert_eq!(truncate("abcdef", 3), "ab…");
        assert_eq!(truncate("short", 100), "short");
    }

    #[test]
    fn id_looks_free_detection() {
        assert!(id_looks_free("foo/bar:free"));
        assert!(!id_looks_free("foo/bar"));
    }

    // Bug hunt R2, issue #167: malformed model ids must fail locally,
    // before any network call. Well-formed ids outside the catalog
    // stay valid: the CLI deliberately accepts any prefixed id,
    // Ollama local model or custom gateway id.
    #[test]
    fn invalid_model_reason_accepts_known_shapes() {
        for id in [
            "deepseek-v4.1-flash",
            "qwen/qwen3-coder:free",
            "deepseek/deepseek-r1:free",
            "auto",
            "Auto",
            "gpt-4o",
            "zai/glm-5.2",
            "qwen3-coder:30b",
            "meta-llama/llama-3.3-70b-instruct:free",
            "claude-sonnet-4@20250514",
            "a1_b2.c3-d4",
            "some-unknown-model",
        ] {
            assert_eq!(invalid_model_reason(id), None, "id {id:?} must be valid");
        }
    }

    #[test]
    fn invalid_model_reason_rejects_malformed_ids() {
        for id in [
            "",
            " ",
            "bad model",
            "model\tname",
            "model?",
            "model#x",
            "a//b",
            "/lead",
            "trail/",
            "a:b:c",
            "a::b",
            "-lead",
            "trail-",
            ".lead",
            "trail.",
            "ünïcode",
            "a/./b",
            "a/../b",
            "a/:b",
        ] {
            assert!(
                invalid_model_reason(id).is_some(),
                "id {id:?} must be invalid"
            );
        }
    }

    // --- P0-2 radar discipline ---

    fn test_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("zen-models-p02-{}-{}", name, std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cache_for(base_url: &str, results: Vec<ModelProbe>) -> ModelsCache {
        ModelsCache {
            verified_at: chrono::Utc::now().to_rfc3339(),
            base_url: base_url.to_string(),
            results,
        }
    }

    fn paid_probe(id: &str, score: f64) -> ModelProbe {
        ModelProbe {
            model: id.to_string(),
            provider: "test".to_string(),
            context_window: None,
            free: false,
            latency_ms: 100,
            success: true,
            score,
            last_error: None,
        }
    }

    #[test]
    fn diff_pools_lists_added_removed_and_score_changes() {
        let old = vec![
            probe("keep", true, 0.8),
            probe("gone", true, 0.6),
            probe("move", true, 0.8),
        ];
        let new = vec![
            probe("keep", true, 0.8),
            probe("move", true, 0.6),
            probe("new", true, 0.5),
        ];
        let diff = diff_pools(&old, &new);
        assert_eq!(diff.added, vec!["new".to_string()]);
        assert_eq!(diff.removed, vec!["gone".to_string()]);
        assert_eq!(diff.score_changed.len(), 1);
        assert_eq!(diff.score_changed[0].0, "move");
        assert!((diff.score_changed[0].1 - 0.8).abs() < 1e-9);
        assert!((diff.score_changed[0].2 - 0.6).abs() < 1e-9);
        assert!(!diff.is_empty());

        assert!(diff_pools(&old, &old).is_empty());
        // A tiny score wobble is display noise, not a change.
        let wobble = vec![
            probe("keep", true, 0.801),
            probe("gone", true, 0.6),
            probe("move", true, 0.8),
        ];
        assert!(diff_pools(&old, &wobble).is_empty());
    }

    #[test]
    fn format_pool_diff_reports_best_change() {
        let diff = PoolDiff {
            added: vec!["a".to_string()],
            removed: vec![],
            score_changed: vec![],
            free_changed: vec![],
        };
        let text = format_pool_diff(&diff, Some("old"), Some("new"));
        assert!(text.contains("+ added: a"));
        assert!(text.contains("best: old -> new"));
        assert_eq!(
            format_pool_diff(&PoolDiff::default(), Some("same"), Some("same")),
            "free-model pool diff: no changes"
        );
    }

    #[test]
    fn best_model_never_picks_a_paid_model() {
        let results = vec![
            probe("free-model", true, 0.5),
            paid_probe("expensive/model", 0.99),
        ];
        assert_eq!(best_model(&results).unwrap().model, "free-model");
        assert!(best_model(&[paid_probe("expensive/model", 0.99)]).is_none());
    }

    #[test]
    fn pool_switch_refused_keeps_old_pool() {
        let dir = test_dir("refused");
        let old = cache_for(
            "https://x",
            vec![probe("old-best", true, 0.9), probe("other", true, 0.5)],
        );
        save_cache(Some(&dir), &old).unwrap();
        let fresh = cache_for(
            "https://x",
            vec![probe("new-best", true, 0.95), probe("other", true, 0.5)],
        );
        let outcome = maybe_switch_pool(Some(&dir), Some(&old), &fresh, false, &|_| false);
        let kept = match outcome {
            SwitchOutcome::UseOld(r) => r,
            SwitchOutcome::UseFresh => panic!("refused switch must keep the old pool"),
        };
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].model, "old-best");
        // The cache file on disk is untouched and no backup was created.
        assert_eq!(load_cache(Some(&dir)).unwrap().results[0].model, "old-best");
        assert!(!backup_path(Some(&dir)).unwrap().is_file());
        let log = std::fs::read_to_string(radar_log_path(Some(&dir)).unwrap()).unwrap();
        assert!(
            log.contains("refused"),
            "radar log must record the refusal: {}",
            log
        );
        assert!(log.contains("old-best"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pool_switch_approved_backs_up_old_pool() {
        let dir = test_dir("approved");
        let old = cache_for("https://x", vec![probe("old-best", true, 0.9)]);
        save_cache(Some(&dir), &old).unwrap();
        let fresh = cache_for("https://x", vec![probe("new-best", true, 0.95)]);
        let outcome = maybe_switch_pool(Some(&dir), Some(&old), &fresh, false, &|_| true);
        assert!(matches!(outcome, SwitchOutcome::UseFresh));
        let bak = backup_path(Some(&dir)).unwrap();
        assert!(bak.is_file(), "backup must exist after an approved switch");
        let bak_text = std::fs::read_to_string(&bak).unwrap();
        assert!(bak_text.contains("old-best"));
        assert!(!bak_text.contains("new-best"));
        let log = std::fs::read_to_string(radar_log_path(Some(&dir)).unwrap()).unwrap();
        assert!(
            log.contains("approved (prompt)"),
            "radar log must record the approval: {}",
            log
        );
        assert!(
            log.contains("pool backup saved"),
            "radar log must record the backup: {}",
            log
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pool_switch_yes_flag_skips_prompt() {
        let dir = test_dir("yes");
        let old = cache_for("https://x", vec![probe("old-best", true, 0.9)]);
        save_cache(Some(&dir), &old).unwrap();
        let fresh = cache_for("https://x", vec![probe("new-best", true, 0.95)]);
        let outcome = maybe_switch_pool(Some(&dir), Some(&old), &fresh, true, &|_| {
            panic!("--yes must not prompt")
        });
        assert!(matches!(outcome, SwitchOutcome::UseFresh));
        assert!(backup_path(Some(&dir)).unwrap().is_file());
        let log = std::fs::read_to_string(radar_log_path(Some(&dir)).unwrap()).unwrap();
        assert!(
            log.contains("approved (--yes)"),
            "log must record the --yes approval: {}",
            log
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn score_only_change_needs_no_prompt_and_still_backs_up() {
        let dir = test_dir("score-only");
        let old = cache_for("https://x", vec![probe("m", true, 0.8)]);
        save_cache(Some(&dir), &old).unwrap();
        let fresh = cache_for("https://x", vec![probe("m", true, 0.6)]);
        let outcome = maybe_switch_pool(Some(&dir), Some(&old), &fresh, false, &|_| {
            panic!("score-only change must not prompt")
        });
        assert!(matches!(outcome, SwitchOutcome::UseFresh));
        assert!(backup_path(Some(&dir)).unwrap().is_file());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn diff_pools_reports_free_status_change() {
        let old = vec![probe("m", true, 0.8)];
        let mut flipped = probe("m", true, 0.8);
        flipped.free = false;
        let diff = diff_pools(&old, &[flipped]);
        assert_eq!(diff.free_changed.len(), 1);
        assert_eq!(diff.free_changed[0].0, "m");
        assert!(diff.free_changed[0].1);
        assert!(!diff.free_changed[0].2);
        assert!(!diff.is_empty());
        let text = format_pool_diff(&diff, Some("m"), Some("m"));
        assert!(
            text.contains("~ free: m free -> paid"),
            "diff must explain the free-status change: {}",
            text
        );
        assert!(diff_pools(&old, &old).free_changed.is_empty());
    }

    #[test]
    fn catalog_id_reported_paid_by_discovery_is_not_best() {
        // Critic #2: a catalog id the provider now reports as paid must
        // lose its free status, so it can never be picked as best even
        // when it scores highest.
        let discovered = vec![
            DiscoveredModel {
                id: "google/gemma-4-31b-it:free".to_string(),
                free: false,
            },
            DiscoveredModel {
                id: "other/model:free".to_string(),
                free: true,
            },
        ];
        let merged = merge_candidates(FREE_MODEL_CATALOG, &discovered);
        let gemma = merged
            .iter()
            .find(|c| c.id == "google/gemma-4-31b-it:free")
            .unwrap();
        assert!(
            !gemma.free,
            "discovery reporting paid must flip the catalog entry"
        );
        let other = merged.iter().find(|c| c.id == "other/model:free").unwrap();
        assert!(other.free);
        let results = vec![
            paid_probe("google/gemma-4-31b-it:free", 0.99),
            probe("other/model:free", true, 0.5),
        ];
        assert_eq!(
            best_model(&results).unwrap().model,
            "other/model:free",
            "the paid catalog entry must not be best"
        );
    }

    #[test]
    fn provider_switch_needs_approval_and_shows_diff() {
        // Critic #1: a base_url change goes through the same diff + approval
        // gate as any other pool change.
        let dir = test_dir("provider-switch");
        let old = cache_for("https://old-provider", vec![probe("old-best", true, 0.9)]);
        save_cache(Some(&dir), &old).unwrap();
        let fresh = cache_for("https://new-provider", vec![probe("new-best", true, 0.95)]);
        let outcome = maybe_switch_pool(Some(&dir), Some(&old), &fresh, false, &|_| false);
        let kept = match outcome {
            SwitchOutcome::UseOld(r) => r,
            SwitchOutcome::UseFresh => panic!("refused provider switch must keep the old pool"),
        };
        assert_eq!(kept[0].model, "old-best");
        assert_eq!(load_cache(Some(&dir)).unwrap().results[0].model, "old-best");
        assert!(!backup_path(Some(&dir)).unwrap().is_file());
        let log = std::fs::read_to_string(radar_log_path(Some(&dir)).unwrap()).unwrap();
        assert!(
            log.contains("provider switch"),
            "radar log must record the provider switch: {}",
            log
        );
        assert!(
            log.contains("+ added: new-best"),
            "log must show the diff: {}",
            log
        );
        assert!(
            log.contains("- removed: old-best"),
            "log must show the diff: {}",
            log
        );
        assert!(
            log.contains("refused"),
            "radar log must record the refusal: {}",
            log
        );

        let outcome = maybe_switch_pool(Some(&dir), Some(&old), &fresh, false, &|_| true);
        assert!(matches!(outcome, SwitchOutcome::UseFresh));
        assert!(backup_path(Some(&dir)).unwrap().is_file());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pool_switch_refused_when_backup_fails() {
        // Critic #4: a failed backup is fail-closed — the switch is refused
        // instead of overwriting the pool without a backup.
        let dir = test_dir("backup-fails");
        let old = cache_for("https://x", vec![probe("old-best", true, 0.9)]);
        save_cache(Some(&dir), &old).unwrap();
        // Make the backup path a directory so the copy fails.
        std::fs::create_dir_all(backup_path(Some(&dir)).unwrap()).unwrap();
        let fresh = cache_for("https://x", vec![probe("new-best", true, 0.95)]);
        let outcome = maybe_switch_pool(Some(&dir), Some(&old), &fresh, false, &|_| true);
        let kept = match outcome {
            SwitchOutcome::UseOld(r) => r,
            SwitchOutcome::UseFresh => panic!("switch must be refused when the backup fails"),
        };
        assert_eq!(kept[0].model, "old-best");
        assert_eq!(load_cache(Some(&dir)).unwrap().results[0].model, "old-best");
        let log = std::fs::read_to_string(radar_log_path(Some(&dir)).unwrap()).unwrap();
        assert!(
            log.contains("backup failed"),
            "radar log must record the backup failure: {}",
            log
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn score_only_change_refused_when_backup_fails() {
        // Critic #4 on the score-only path: same fail-closed rule.
        let dir = test_dir("backup-fails-score");
        let old = cache_for("https://x", vec![probe("m", true, 0.8)]);
        save_cache(Some(&dir), &old).unwrap();
        std::fs::create_dir_all(backup_path(Some(&dir)).unwrap()).unwrap();
        let fresh = cache_for("https://x", vec![probe("m", true, 0.6)]);
        let outcome = maybe_switch_pool(Some(&dir), Some(&old), &fresh, false, &|_| {
            panic!("score-only change must not prompt")
        });
        let kept = match outcome {
            SwitchOutcome::UseOld(r) => r,
            SwitchOutcome::UseFresh => panic!("switch must be refused when the backup fails"),
        };
        assert!((kept[0].score - 0.8).abs() < 1e-9, "old score must be kept");
        assert!((load_cache(Some(&dir)).unwrap().results[0].score - 0.8).abs() < 1e-9);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn restore_with_corrupt_backup_keeps_current_cache() {
        // Critic #5: the backup is validated before the live cache is
        // touched, so a corrupt .bak leaves the current pool intact.
        let dir = test_dir("restore-corrupt");
        let current = cache_for("https://x", vec![probe("current-best", true, 0.9)]);
        save_cache(Some(&dir), &current).unwrap();
        let bak = backup_path(Some(&dir)).unwrap();
        std::fs::write(&bak, "not json{").unwrap();
        assert!(restore_cache(Some(&dir)).is_err());
        assert_eq!(
            load_cache(Some(&dir)).unwrap().results[0].model,
            "current-best",
            "corrupt backup must not destroy the current cache"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn catalog_gateway_ids_match_what_each_provider_accepts() {
        // Free-pool entries keep their own id: it IS the wire id
        // there. (The bare-slug case died with the old default
        // gateway: every entry now carries its provider/model:free
        // id verbatim, so there is no slug translation left.)
        assert_eq!(
            gateway_model_id("google/gemma-4-31b-it:free"),
            "google/gemma-4-31b-it:free"
        );
        assert_eq!(
            gateway_model_id("nvidia/nemotron-3-ultra-550b-a55b:free"),
            "nvidia/nemotron-3-ultra-550b-a55b:free"
        );
        // Unknown ids (e.g. probed pool entries) pass through unchanged.
        assert_eq!(gateway_model_id("some-probed-model"), "some-probed-model");
    }

    #[test]
    fn catalog_provider_routing() {
        assert_eq!(provider_base_url("experientiallabs"), None);
        assert_eq!(
            provider_base_url("openrouter"),
            Some("https://openrouter.ai/api/v1")
        );
        assert_eq!(provider_base_url("unknown-provider"), None);
        assert_eq!(
            provider_api_key_env("openrouter"),
            Some("OPENROUTER_API_KEY")
        );
        assert_eq!(provider_api_key_env("experientiallabs"), None);
    }

    #[test]
    fn catalog_is_scoped_by_provider() {
        // The default base and the free-pool base are the same
        // service now, so both resolve to the one provider.
        assert_eq!(
            provider_for_base_url(crate::settings::DEFAULT_BASE_URL),
            Some("openrouter")
        );
        assert_eq!(
            provider_for_base_url(FREE_POOL_BASE_URL),
            Some("openrouter")
        );
        assert_eq!(provider_for_base_url("https://example.invalid/v1"), None);
        assert!(models_for_provider("experientiallabs").is_empty());
        assert!(provider_default_model("experientiallabs").is_none());
        let openrouter = models_for_provider("openrouter");
        assert_eq!(openrouter.len(), 2);
        assert!(openrouter.iter().all(|m| m.provider == "openrouter"));
        assert_eq!(
            provider_default_model("openrouter").unwrap().id,
            "nvidia/nemotron-3-ultra-550b-a55b:free"
        );
        assert!(provider_default_model("unknown-provider").is_none());
    }

    #[test]
    fn auto_model_is_case_insensitive() {
        // `/model Auto` must mean the same as `auto`
        // (PR #73 review follow-up).
        assert!(is_auto_model("auto"));
        assert!(is_auto_model("Auto"));
        assert!(is_auto_model("AUTO"));
        assert!(is_auto_model("aUtO"));
        // Surrounding whitespace must not change the meaning either
        // (PR #74 review follow-up): `ZEN_MODEL="Auto "` is auto.
        assert!(is_auto_model("auto "));
        assert!(is_auto_model(" Auto "));
        assert!(!is_auto_model("automatic"));
        assert!(!is_auto_model(""));
    }

    #[test]
    fn provider_names_are_case_insensitive() {
        // `/provider <Name>` must mean the same as `<name>`
        // (PR #72 review follow-up).
        assert_eq!(canonical_provider("OpenRouter"), Some("openrouter"));
        assert_eq!(canonical_provider("EXPERIENTIALLABS"), None);
        assert_eq!(canonical_provider("unknown-provider"), None);
        assert_eq!(
            provider_default_model("OpenRouter").map(|e| e.id),
            provider_default_model("openrouter").map(|e| e.id)
        );
        assert_eq!(provider_base_url("OpenRouter"), Some(FREE_POOL_BASE_URL));
        assert_eq!(
            models_for_provider("OpenRouter").len(),
            models_for_provider("openrouter").len()
        );
        assert_eq!(
            provider_api_key_env("OpenRouter"),
            Some("OPENROUTER_API_KEY")
        );
    }

    #[test]
    fn canonical_provider_accepts_every_registry_provider() {
        // B-655: the CLI rejected every provider except openrouter even
        // though the zen-agent registry already serves them.
        for info in zen_agent::providers::provider_registry() {
            assert_eq!(
                canonical_provider(info.key),
                Some(info.key),
                "provider {}",
                info.key
            );
            assert_eq!(
                canonical_provider(&info.key.to_ascii_uppercase()),
                Some(info.key),
                "provider {} (upper case)",
                info.key
            );
        }
        assert_eq!(canonical_provider("experientiallabs"), None);
        assert_eq!(canonical_provider("unknown-provider"), None);
    }

    #[test]
    fn registry_providers_resolve_key_env_and_base_url() {
        // B-655: each registry provider resolves its own key env and
        // base URL (OpenAI-compatible endpoint first, Anthropic-only
        // providers fall back to their Anthropic endpoint).
        for info in zen_agent::providers::provider_registry() {
            assert_eq!(
                provider_api_key_env(info.key),
                info.api_key_env,
                "key env {}",
                info.key
            );
            let expected = info.openai_base_url.or(info.anthropic_base_url);
            assert_eq!(
                provider_base_url(info.key),
                expected,
                "base url {}",
                info.key
            );
        }
        assert_eq!(provider_base_url("experientiallabs"), None);
        assert_eq!(provider_api_key_env("experientiallabs"), None);
    }

    #[test]
    fn provider_for_base_url_round_trips_registry_urls() {
        // B-655: every registry endpoint maps back to its provider, so
        // the key-required check and the auto-model routing see the
        // provider instead of an unknown base URL. Two providers may
        // share one endpoint (gemini is an alias of google): the
        // first provider in registry order wins the reverse mapping.
        let registry = zen_agent::providers::provider_registry();
        let first_for_url = |url: &str| {
            registry
                .iter()
                .find(|p| {
                    [p.openai_base_url, p.anthropic_base_url]
                        .into_iter()
                        .flatten()
                        .any(|u| u == url)
                })
                .map(|p| p.key)
        };
        for info in &registry {
            if info.key == "ollama" {
                // Deliberate: ollama's local URL is NOT reverse-mapped
                // (see provider_for_base_url) - the ollama path routes
                // it, and mapping it would change fallback filtering,
                // the /btw fallback and the model list for local
                // sessions. Its forward mapping is covered by
                // registry_providers_resolve_key_env_and_base_url.
                continue;
            }
            for url in [info.openai_base_url, info.anthropic_base_url]
                .into_iter()
                .flatten()
            {
                if url.contains("{ACCOUNT_ID}") {
                    // The template never appears on the wire; the
                    // resolved URL must still map back to the provider.
                    let resolved = url.replace("{ACCOUNT_ID}", "0123456789abcdef0123456789abcdef");
                    assert_eq!(
                        provider_for_base_url(&resolved),
                        first_for_url(url),
                        "resolved {url}"
                    );
                } else {
                    assert_eq!(provider_for_base_url(url), first_for_url(url), "base {url}");
                }
            }
        }
        assert_eq!(provider_for_base_url("https://example.invalid/v1"), None);
    }

    #[test]
    fn supported_provider_names_lists_ollama_then_registry() {
        // B-655: the --provider error lists every provider the CLI
        // accepts, ollama first (the local runtime), then the registry.
        let names = supported_provider_names();
        assert_eq!(names[0], "ollama");
        for info in zen_agent::providers::provider_registry() {
            assert!(names.contains(&info.key), "missing {}", info.key);
        }
        let mut deduped = names.clone();
        deduped.sort_unstable();
        deduped.dedup();
        assert_eq!(deduped.len(), names.len(), "no duplicates: {names:?}");
    }

    #[test]
    fn default_model_is_a_free_catalog_entry_with_gateway_id() {
        // Leader decision (tin 7887, 2026-11-08): the default must be a
        // free catalog entry, and the gateway must accept its gateway_id
        // verbatim. The HTTP 400 "Invalid Model Name" bug was a default
        // whose catalog id was sent to the gateway unchanged.
        let entry = catalog_entry(crate::settings::DEFAULT_MODEL)
            .expect("default model must be listed in FREE_MODEL_CATALOG");
        assert_eq!(entry.provider, "openrouter");
        assert_eq!(entry.gateway_id, "nvidia/nemotron-3-ultra-550b-a55b:free");
        assert_eq!(
            gateway_model_id(crate::settings::DEFAULT_MODEL),
            "nvidia/nemotron-3-ultra-550b-a55b:free"
        );
        assert!(zen_agent::budget::is_free_model(
            crate::settings::DEFAULT_MODEL
        ));
    }

    #[test]
    fn restore_cache_roundtrip() {
        let dir = test_dir("restore");
        let old = cache_for("https://x", vec![probe("old-best", true, 0.9)]);
        save_cache(Some(&dir), &old).unwrap();
        assert!(backup_cache(Some(&dir)).unwrap());
        let fresh = cache_for("https://x", vec![probe("new-best", true, 0.95)]);
        save_cache(Some(&dir), &fresh).unwrap();
        assert_eq!(load_cache(Some(&dir)).unwrap().results[0].model, "new-best");
        let restored = restore_cache(Some(&dir)).unwrap();
        assert_eq!(restored.results[0].model, "old-best");
        assert_eq!(load_cache(Some(&dir)).unwrap().results[0].model, "old-best");

        // No backup file at all: restore fails with a clear error.
        let empty = test_dir("restore-empty");
        assert!(restore_cache(Some(&empty)).is_err());
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&empty).ok();
    }

    #[tokio::test]
    async fn models_command_restore_returns_early_and_restores_pool() {
        // Mutants job on PR #185: the `if args.restore` early return in
        // models_command (line 930) had no test, so flipping it (or
        // dropping the early Ok(())) survived. Restoring must return Ok
        // without probing, and the live cache must become the backed-up
        // pool.
        let dir = test_dir("models-restore-cmd");
        let old = cache_for("https://x", vec![probe("old-best", true, 0.9)]);
        save_cache(Some(&dir), &old).unwrap();
        assert!(backup_cache(Some(&dir)).unwrap());
        let fresh = cache_for("https://x", vec![probe("new-best", true, 0.95)]);
        save_cache(Some(&dir), &fresh).unwrap();
        let cli = crate::cli::Cli::parse_from(["zen", "--quiet"]);
        let args = crate::cli::ModelsArgs {
            refresh: false,
            best: false,
            yes: false,
            restore: true,
        };
        models_command(&cli, &dir, Some(&dir), &args).await.unwrap();
        assert_eq!(
            load_cache(Some(&dir)).unwrap().results[0].model,
            "old-best",
            "restore must put the backed-up pool back as the live cache"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn effective_context_window_uses_catalog_window() {
        // Bug hunt B2, direction (a): the catalog window is the real one.
        assert_eq!(
            effective_context_window(None, "nvidia/nemotron-3-ultra-550b-a55b:free"),
            1_000_000
        );
        assert_eq!(
            effective_context_window(None, "google/gemma-4-31b-it:free"),
            262_144
        );
    }

    #[test]
    fn effective_context_window_explicit_setting_wins_over_catalog() {
        assert_eq!(
            effective_context_window(Some(50_000), "nvidia/nemotron-3-ultra-550b-a55b:free"),
            50_000
        );
    }

    #[test]
    fn effective_context_window_unknown_model_falls_back_to_default() {
        assert_eq!(
            effective_context_window(None, "some/unknown-model"),
            128_000
        );
        assert_eq!(effective_context_window(None, "auto"), 128_000);
    }

    #[test]
    fn issue_561_probe_client_propagates_invalid_root_cert_error() {
        // Issue #561: a PEM bundle that parses but holds no valid X.509
        // certificate used to make ProbeClient::new silently fall back to
        // reqwest::Client::new(), discarding the probe timeout, so a probe
        // could hang instead of failing fast. The build error must surface.
        let bad_pem = b"-----BEGIN CERTIFICATE-----\naGVsbG8=\n-----END CERTIFICATE-----\n";
        let err = match ProbeClient::with_extra_roots("https://example.com", None, Some(bad_pem)) {
            Ok(_) => panic!("invalid extra root PEM must fail probe client construction"),
            Err(e) => e,
        };
        assert!(err.is_builder(), "expected a builder error, got: {err}");
    }

    #[test]
    fn issue_561_probe_client_succeeds_without_extra_roots() {
        assert!(ProbeClient::with_extra_roots("https://example.com", None, None).is_ok());
        assert!(ProbeClient::with_extra_roots("http://localhost:11434/v1", None, None).is_ok());
    }
}
