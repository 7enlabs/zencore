use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use zen_core::{ChatRequest, ChatResponse, LlmBackend};

pub const DEFAULT_DAILY_LIMIT: u64 = 50;

pub const STORE_FILE_NAME: &str = "rategate.json";

#[derive(Debug, Clone)]
pub struct RateGateSettings {
    pub enabled: bool,

    pub daily_limit: u64,

    pub limits: HashMap<String, u64>,
}

impl Default for RateGateSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            daily_limit: DEFAULT_DAILY_LIMIT,
            limits: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaStatus {
    pub provider: String,
    pub used: u64,
    pub limit: u64,
    pub date: String,
}

impl QuotaStatus {
    pub fn remaining(&self) -> u64 {
        self.limit.saturating_sub(self.used)
    }
    pub fn exhausted(&self) -> bool {
        self.used >= self.limit
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct GateStoreFile {
    #[serde(default)]
    date: String,
    #[serde(default)]
    counts: HashMap<String, u64>,
}

pub struct RateGate {
    inner: Arc<dyn LlmBackend>,
    base_url: String,
    settings: RateGateSettings,

    store_path: Option<PathBuf>,
}

/// Process-wide lock for the quota store. `gated_llm_client_for` builds a
/// fresh `RateGate` per client, all sharing one store file, so a per-instance
/// mutex cannot serialize reservations across instances; this lock does.
/// Separate processes sharing the file can still race: closing that window
/// needs an OS file lock, which is out of scope for this fix.
static STORE_LOCK: Mutex<()> = Mutex::new(());

fn lock_store() -> std::sync::MutexGuard<'static, ()> {
    STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

impl RateGateSettings {
    /// The daily limit for one provider: its per-provider entry wins,
    /// otherwise the configured default.
    pub fn limit_for(&self, provider: &str) -> u64 {
        self.limits
            .get(provider)
            .copied()
            .unwrap_or(self.daily_limit)
    }
}

impl RateGate {
    pub fn new(
        inner: Arc<dyn LlmBackend>,
        base_url: String,
        settings: RateGateSettings,
        store_path: Option<PathBuf>,
    ) -> Self {
        Self {
            inner,
            base_url,
            settings,
            store_path,
        }
    }

    pub fn default_store_path(home: &Path) -> PathBuf {
        home.join(".zen").join(STORE_FILE_NAME)
    }

    pub fn provider_key(base_url: &str) -> Option<String> {
        let lower = base_url.to_ascii_lowercase();
        if lower.contains("://127.0.0.1")
            || lower.contains("://localhost")
            || lower.contains("://[::1]")
        {
            return None;
        }
        let after_scheme = base_url.split("://").nth(1).unwrap_or(base_url);
        let host_port = after_scheme.split('/').next().unwrap_or(after_scheme);
        let host_port = host_port.split('@').next_back().unwrap_or(host_port);
        let host = host_port.split(':').next().unwrap_or(host_port);
        let host = host.trim().trim_start_matches('[').trim_end_matches(']');

        if host.is_empty() || host.chars().any(|c| c.is_whitespace()) {
            None
        } else {
            Some(host.to_ascii_lowercase())
        }
    }

    fn gated_limit(&self, provider: &str, model: &str) -> Option<u64> {
        // Issue #358: match the budget's free check (`budget::price_per_1m`
        // lowercases before testing `:free`), so `x:FREE` is gated exactly
        // like `x:free` instead of dodging the daily quota.
        if !model.trim().to_ascii_lowercase().ends_with(":free") {
            return None;
        }
        if self.settings.limits.contains_key(provider) || provider == "openrouter.ai" {
            Some(self.limit_for(provider))
        } else {
            None
        }
    }

    fn limit_for(&self, provider: &str) -> u64 {
        self.settings.limit_for(provider)
    }

    fn read_store(&self) -> GateStoreFile {
        let Some(path) = self.store_path.as_deref() else {
            return GateStoreFile::default();
        };
        let Ok(bytes) = std::fs::read(path) else {
            return GateStoreFile::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    fn write_store(&self, state: &GateStoreFile) {
        let Some(path) = self.store_path.as_deref() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let tmp = path.with_extension("json.tmp");
        let Ok(bytes) = serde_json::to_vec_pretty(state) else {
            return;
        };
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn fresh_state(&self) -> GateStoreFile {
        let mut state = self.read_store();
        let today = today_utc();
        if state.date != today {
            state.date = today;
            state.counts.clear();
        }
        state
    }

    /// Reserve one request of quota atomically: the check, the increment and
    /// the write happen under a single lock acquisition, before the network
    /// call. Two concurrent chats can no longer both read the same count and
    /// both send, and no reservation is lost to a stale re-read.
    /// Returns the used count after the reservation, or the current used
    /// count when the quota is already exhausted.
    fn try_reserve(&self, provider: &str, limit: u64) -> Result<u64, u64> {
        let _guard = lock_store();
        let mut state = self.fresh_state();
        let used = state.counts.get(provider).copied().unwrap_or(0);
        if used >= limit {
            return Err(used);
        }
        let used = used + 1;
        state.counts.insert(provider.to_string(), used);
        self.write_store(&state);
        Ok(used)
    }

    pub fn quota_status(&self) -> Vec<QuotaStatus> {
        let _guard = lock_store();
        let state = self.fresh_state();
        let mut out: Vec<QuotaStatus> = state
            .counts
            .iter()
            .map(|(provider, &used)| {
                let limit = self.limit_for(provider);
                QuotaStatus {
                    provider: provider.clone(),
                    used,
                    limit,
                    date: state.date.clone(),
                }
            })
            .collect();
        if let Some(provider) = Self::provider_key(&self.base_url)
            && !out.iter().any(|q| q.provider == provider)
        {
            out.push(QuotaStatus {
                used: 0,
                limit: self.limit_for(&provider),
                provider,
                date: state.date.clone(),
            });
        }
        out.sort_by(|a, b| a.provider.cmp(&b.provider));
        out
    }

    pub fn quota_report(&self) -> String {
        format_quota_report(&self.quota_status(), self.settings.enabled)
    }
}

pub fn quota_report_for(store_path: Option<&Path>, settings: &RateGateSettings) -> String {
    let Some(path) = store_path else {
        return "RateGate: no home directory; quota tracking is memory-only for this run.".into();
    };
    let state: GateStoreFile = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let today = today_utc();
    let status: Vec<QuotaStatus> = if state.date == today {
        let mut v: Vec<QuotaStatus> = state
            .counts
            .iter()
            .map(|(provider, &used)| QuotaStatus {
                provider: provider.clone(),
                used,
                // Issue #363: the limit comes from the configured
                // settings (per-provider entry, else daily_limit) -
                // it was hardcoded to DEFAULT_DAILY_LIMIT (50) for
                // every provider, so /quota and doctor misreported
                // any configured limit.
                limit: settings.limit_for(provider),
                date: state.date.clone(),
            })
            .collect();
        v.sort_by(|a, b| a.provider.cmp(&b.provider));
        v
    } else {
        Vec::new()
    };
    if status.is_empty() {
        format!("RateGate: no usage recorded today ({today} UTC).")
    } else {
        format_quota_report(&status, true)
    }
}

fn format_quota_report(status: &[QuotaStatus], enabled: bool) -> String {
    let mut lines = Vec::new();
    let date = status.first().map(|s| s.date.as_str()).unwrap_or("");
    lines.push(format!(
        "RateGate quota ({} UTC){}:",
        date,
        if enabled { "" } else { " [disabled]" }
    ));
    for q in status {
        lines.push(format!(
            "  {}: {}/{} used ({} remaining){}",
            q.provider,
            q.used,
            q.limit,
            q.remaining(),
            if q.exhausted() { " - EXHAUSTED" } else { "" }
        ));
    }
    lines.join("\n")
}

pub fn key_info_url(base_url: &str) -> Option<String> {
    let lower = base_url.trim().to_ascii_lowercase();
    lower
        .contains("openrouter.ai")
        .then(|| format!("{}/key", base_url.trim().trim_end_matches('/')))
}

#[derive(Debug, Clone, PartialEq)]
pub struct KeyQuota {
    pub free_used: Option<u64>,
    pub free_limit: Option<u64>,
    pub free_remaining: Option<u64>,

    pub credit_limit: Option<f64>,
    pub credit_remaining: Option<f64>,

    pub usage_daily: Option<f64>,
    pub is_free_tier: Option<bool>,
}

impl KeyQuota {
    pub fn from_body(body: &str) -> anyhow::Result<Self> {
        let v: serde_json::Value = serde_json::from_str(body)
            .map_err(|e| anyhow::anyhow!("invalid /key response: {e}"))?;
        let d = v
            .get("data")
            .filter(|d| d.is_object())
            .ok_or_else(|| anyhow::anyhow!("invalid /key response: no `data` object"))?;
        let free = d.get("free_model_daily_requests");
        let fu = |k: &str| {
            free.and_then(|f| f.get(k))
                .and_then(serde_json::Value::as_u64)
        };
        let ff = |k: &str| d.get(k).and_then(serde_json::Value::as_f64);
        Ok(Self {
            free_used: fu("used"),
            free_limit: fu("limit"),
            free_remaining: fu("remaining"),
            credit_limit: ff("limit"),
            credit_remaining: ff("limit_remaining"),
            usage_daily: ff("usage_daily"),
            is_free_tier: d.get("is_free_tier").and_then(serde_json::Value::as_bool),
        })
    }

    pub fn report(&self) -> String {
        let mut lines = vec![format!(
            "Free-pool quota ({} UTC, live from /api/v1/key):",
            today_utc()
        )];
        match (self.free_used, self.free_limit, self.free_remaining) {
            (Some(u), Some(l), r) => {
                let r = r.unwrap_or_else(|| l.saturating_sub(u));
                lines.push(format!(
                    "  free-model requests: used {u} / limit {l} (remaining {r}){}",
                    if r == 0 { " - EXHAUSTED" } else { "" }
                ));
            }
            _ => lines.push("  free-model requests: not reported for this key".into()),
        }
        match (self.credit_limit, self.credit_remaining) {
            (Some(l), Some(r)) => {
                lines.push(format!("  key credit limit: {l:.2} (remaining {r:.2})"))
            }
            _ => lines.push("  key credit limit: none".into()),
        }
        if let Some(u) = self.usage_daily {
            lines.push(format!("  credits used today: {u:.4}"));
        }
        lines.join("\n")
    }
}

pub async fn fetch_key_quota(key_url: &str, api_key: Option<&str>) -> anyhow::Result<KeyQuota> {
    let timeouts = crate::client::HttpTimeouts::from_secs(key_url, Some(15), None);
    let http = crate::client::build_http(key_url, &timeouts, true)
        .map_err(|e| anyhow::anyhow!("quota lookup failed: failed to build HTTP client: {e}"))?;
    let mut rb = http.get(key_url);
    if let Some(k) = api_key.filter(|k| !k.is_empty()) {
        rb = rb.header(reqwest::header::AUTHORIZATION, format!("Bearer {k}"));
    }
    let resp = rb
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("quota lookup failed: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let msg = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| {
                v.pointer("/error/message")
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| body.chars().take(200).collect());
        return Err(anyhow::anyhow!("quota lookup failed: HTTP {status}: {msg}"));
    }
    KeyQuota::from_body(&body)
}

pub async fn quota_command_report(
    key_url: Option<&str>,
    api_key: Option<&str>,
    store_path: Option<&Path>,
    settings: &RateGateSettings,
) -> String {
    let local = quota_report_for(store_path, settings);
    match key_url {
        None => local,
        Some(url) => match fetch_key_quota(url, api_key).await {
            Ok(q) => format!("{}\n{}", q.report(), local),
            Err(e) => format!("{e}\n{local}"),
        },
    }
}

fn today_utc() -> String {
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0) as i64;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[async_trait]
impl LlmBackend for RateGate {
    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        let Some(provider) = Self::provider_key(&self.base_url) else {
            return self.inner.chat(req).await;
        };
        if !self.settings.enabled {
            return self.inner.chat(req).await;
        }

        let Some(limit) = self.gated_limit(&provider, &req.model) else {
            return self.inner.chat(req).await;
        };
        // Reserve before the await: the quota is spent whether the call
        // succeeds or fails, and the reservation is atomic, so concurrent
        // chats cannot overshoot the limit or lose a count.
        if let Err(used) = self.try_reserve(&provider, limit) {
            return Err(anyhow::anyhow!(
                "rategate: daily quota exhausted for provider '{provider}' ({used}/{limit} requests used, UTC day); \
                 switch to a fallback model or wait until tomorrow"
            ));
        }

        self.inner.chat(req).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zen_core::ChatMessage;

    struct ScriptBackend {
        calls: AtomicUsize,
        fail: bool,
    }

    impl ScriptBackend {
        fn ok() -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                fail: false,
            })
        }
        fn failing() -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                fail: true,
            })
        }
    }

    #[async_trait]
    impl LlmBackend for ScriptBackend {
        async fn chat(&self, _req: ChatRequest) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(anyhow::anyhow!("boom"));
            }
            Ok(ChatResponse {
                message: ChatMessage::assistant(Some("ok".into()), None),
                usage: Default::default(),
                finish_reason: None,
            })
        }
    }

    fn tmp_store(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "zen-rategate-test-{}-{}.json",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn req() -> ChatRequest {
        req_for("vendor/m:free")
    }

    fn req_for(model: &str) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            messages: vec![],
            tools: vec![],
            max_tokens: None,
        }
    }

    fn gate(inner: Arc<dyn LlmBackend>, url: &str, limit: u64, store: PathBuf) -> RateGate {
        RateGate::new(
            inner,
            url.into(),
            RateGateSettings {
                enabled: true,
                daily_limit: limit,
                limits: HashMap::new(),
            },
            Some(store),
        )
    }

    #[tokio::test]
    async fn uppercase_free_suffix_is_gated_like_budget() {
        // Issue #358: budget prices `x:FREE` at $0 (it lowercases before
        // checking `:free`), but the rategate checked the raw suffix, so
        // an uppercase free model dodged the daily quota entirely.
        let store = tmp_store("free-upper");
        let inner = ScriptBackend::ok();
        let g = gate(inner.clone(), "https://openrouter.ai/api/v1", 1, store);
        assert!(g.chat(req_for("vendor/m:FREE")).await.is_ok());
        let err = g
            .chat(req_for("vendor/m:Free"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("daily quota exhausted"), "err was: {err}");
        assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn paid_models_and_unknown_hosts_are_never_gated() {
        let inner = ScriptBackend::ok();
        let g = gate(
            inner.clone(),
            "https://openrouter.ai/api/v1",
            1,
            tmp_store("paid"),
        );
        for _ in 0..3 {
            assert!(
                g.chat(req_for("openai/gpt-5")).await.is_ok(),
                "paid model must not be gated"
            );
        }
        let g2 = gate(
            inner.clone(),
            "https://gateway.example/v1",
            1,
            tmp_store("gw"),
        );
        for _ in 0..3 {
            assert!(
                g2.chat(req()).await.is_ok(),
                "unknown host without a limits entry must not be gated"
            );
        }
    }

    #[test]
    fn provider_key_extracts_host() {
        assert_eq!(
            RateGate::provider_key("https://openrouter.ai/api/v1"),
            Some("openrouter.ai".into())
        );
        assert_eq!(
            RateGate::provider_key("https://api.deepseek.com/v1/"),
            Some("api.deepseek.com".into())
        );
        assert_eq!(
            RateGate::provider_key("http://example.com:8080/x"),
            Some("example.com".into())
        );

        assert_eq!(RateGate::provider_key("http://localhost:1234/v1"), None);
        assert_eq!(RateGate::provider_key("http://127.0.0.1:8080/"), None);
        assert_eq!(RateGate::provider_key("http://[::1]/v1"), None);
        assert_eq!(RateGate::provider_key("not a url at all"), None);
    }

    #[test]
    fn civil_from_days_known_dates() {
        assert_eq!(civil_from_days(20743), (2026, 10, 17));
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(18628), (2021, 1, 1));
    }

    /// Backend that yields once mid-call so two concurrent `chat()` calls
    /// interleave at the await, the way two live network calls would.
    struct YieldingBackend {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl LlmBackend for YieldingBackend {
        async fn chat(&self, _req: ChatRequest) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Ok(ChatResponse {
                message: ChatMessage::assistant(Some("ok".into()), None),
                usage: Default::default(),
                finish_reason: None,
            })
        }
    }

    #[tokio::test]
    async fn concurrent_reservations_do_not_exceed_quota_across_instances() {
        // Regression test for #344: `gated_llm_client_for` builds a fresh
        // RateGate per client, all sharing one store file, so the race was
        // cross-instance, not just cross-task. With limit 1 and two gates
        // on one store, exactly one of the two concurrent chats may send.
        let store = tmp_store("race");
        let inner = Arc::new(YieldingBackend {
            calls: AtomicUsize::new(0),
        });
        let g1 = Arc::new(gate(
            inner.clone(),
            "https://openrouter.ai/api/v1",
            1,
            store.clone(),
        ));
        let g2 = Arc::new(gate(
            inner.clone(),
            "https://openrouter.ai/api/v1",
            1,
            store.clone(),
        ));
        let (r1, r2) = tokio::join!(g1.chat(req()), g2.chat(req()));
        assert_ne!(
            r1.is_ok(),
            r2.is_ok(),
            "exactly one chat may send; got {r1:?} and {r2:?}"
        );
        assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
        assert_eq!(g1.quota_status()[0].used, 1);
    }

    #[tokio::test]
    async fn counts_requests_and_blocks_at_limit() {
        let store = tmp_store("block");
        let inner = ScriptBackend::ok();
        let g = gate(inner.clone(), "https://openrouter.ai/api/v1", 2, store);
        assert!(g.chat(req()).await.is_ok());
        assert!(g.chat(req()).await.is_ok());
        assert_eq!(inner.calls.load(Ordering::SeqCst), 2);

        let err = g.chat(req()).await.unwrap_err().to_string();
        assert!(err.contains("daily quota exhausted"), "err was: {err}");
        assert!(err.contains("openrouter.ai"));
        assert_eq!(inner.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn failures_count_against_quota() {
        let store = tmp_store("fail");
        let inner = ScriptBackend::failing();
        let g = gate(inner, "https://openrouter.ai/api/v1", 1, store);
        assert!(g.chat(req()).await.is_err());

        let err = g.chat(req()).await.unwrap_err().to_string();
        assert!(err.contains("daily quota exhausted"), "err was: {err}");
    }

    #[tokio::test]
    async fn local_gateways_are_not_gated() {
        let store = tmp_store("local");
        let inner = ScriptBackend::ok();
        let g = gate(inner.clone(), "http://localhost:1234/v1", 1, store);
        for _ in 0..5 {
            assert!(g.chat(req()).await.is_ok());
        }
        assert_eq!(inner.calls.load(Ordering::SeqCst), 5);

        assert!(g.quota_status().is_empty());
    }

    #[tokio::test]
    async fn disabled_gate_passes_through() {
        let store = tmp_store("disabled");
        let inner = ScriptBackend::ok();
        let g = RateGate::new(
            inner.clone(),
            "https://openrouter.ai/api/v1".into(),
            RateGateSettings {
                enabled: false,
                ..Default::default()
            },
            Some(store),
        );
        for _ in 0..5 {
            assert!(g.chat(req()).await.is_ok());
        }
        assert_eq!(inner.calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn per_provider_limits_override_default() {
        let store = tmp_store("perprovider");
        let inner = ScriptBackend::ok();
        let g = RateGate::new(
            inner,
            "https://openrouter.ai/api/v1".into(),
            RateGateSettings {
                enabled: true,
                daily_limit: 100,
                limits: [("openrouter.ai".to_string(), 1)].into_iter().collect(),
            },
            Some(store),
        );
        assert!(g.chat(req()).await.is_ok());
        let err = g.chat(req()).await.unwrap_err().to_string();
        assert!(err.contains("1/1"), "err was: {err}");
    }

    #[tokio::test]
    async fn stale_date_rolls_over() {
        let store = tmp_store("rollover");

        std::fs::write(
            &store,
            r#"{"date":"2000-01-01","counts":{"openrouter.ai":49}}"#,
        )
        .unwrap();
        let inner = ScriptBackend::ok();
        let g = gate(inner, "https://openrouter.ai/api/v1", 50, store);

        assert!(g.chat(req()).await.is_ok());
        let status = g.quota_status();
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].used, 1);
        assert_eq!(status[0].date, today_utc());
    }

    #[tokio::test]
    async fn quota_status_reports_usage() {
        let store = tmp_store("status");
        let inner = ScriptBackend::ok();
        let g = gate(inner, "https://openrouter.ai/api/v1", 50, store);

        let s = g.quota_status();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].provider, "openrouter.ai");
        assert_eq!(s[0].used, 0);
        assert_eq!(s[0].remaining(), 50);
        assert!(!s[0].exhausted());
        g.chat(req()).await.unwrap();
        let s = g.quota_status();
        assert_eq!(s[0].used, 1);
        assert!(g.quota_report().contains("openrouter.ai: 1/50"));
    }

    #[test]
    fn quota_report_for_uses_configured_limits_not_hardcoded_50() {
        // Issue #363: quota_report_for hardcoded DEFAULT_DAILY_LIMIT (50)
        // for every provider, so a configured daily_limit of 100 or a
        // per-provider limit of 7 was reported as 50.
        let p = tmp_store("limits-report");
        std::fs::write(
            &p,
            format!(
                "{{\"date\":\"{}\",\"counts\":{{\"special.example\":3,\"other.example\":2}}}}",
                today_utc()
            ),
        )
        .unwrap();
        let settings = RateGateSettings {
            enabled: true,
            daily_limit: 100,
            limits: [("special.example".to_string(), 7)].into_iter().collect(),
        };
        let r = quota_report_for(Some(&p), &settings);
        assert!(r.contains("special.example: 3/7"), "was: {r}");
        assert!(r.contains("other.example: 2/100"), "was: {r}");
        assert!(!r.contains("/50"), "was: {r}");
    }

    #[test]
    fn quota_report_for_empty_store() {
        let p = tmp_store("empty-report");
        let r = quota_report_for(Some(&p), &RateGateSettings::default());
        assert!(r.contains("no usage recorded"), "was: {r}");
    }

    #[test]
    fn quota_report_for_none_path() {
        assert!(quota_report_for(None, &RateGateSettings::default()).contains("memory-only"));
    }
}
