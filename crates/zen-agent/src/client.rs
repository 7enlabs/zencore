use crate::safety::{self, ErrorClass, RateLimiter};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zen_core::lock_recovery::lock_or_recover;
use zen_core::*;

/// Retries of one model request: the first attempt plus this many
/// retries. Three retries (sleeps of 1 s, 2 s, 4 s, about 7 s
/// nominal and at most ~9 s with the +/-25% jitter) still cover a
/// transient blip, while a failing request no longer burns ~28 s
/// of the 120 s turn budget the way five retries did (bug hunt R2,
/// issue #166).
const MAX_ATTEMPTS: u32 = 4;

/// Total time one `chat()` call may spend sleeping between retries.
/// A server `Retry-After` larger than what is left of this budget
/// ends the request at once instead of being slept out (issue #166).
const MAX_RETRY_DELAY_TOTAL_MS: u64 = 10_000;

pub const MID_RESPONSE_MAX_RETRIES: u32 = 3;

const ERROR_BODY_CHARS: usize = 300;

pub const DEFAULT_MAX_TOTAL_WAIT_MS: u64 = 300_000;

pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 300;

pub const LOCAL_REQUEST_TIMEOUT_SECS: u64 = 900;

pub const CONNECT_TIMEOUT_SECS: u64 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpTimeouts {
    pub request: Option<Duration>,

    pub idle: Option<Duration>,

    pub connect: Duration,
}

impl HttpTimeouts {
    pub fn for_url(base_url: &str) -> Self {
        Self::from_secs(base_url, None, None)
    }

    pub fn from_secs(base_url: &str, request_secs: Option<u64>, idle_secs: Option<u64>) -> Self {
        let default = if is_local_url(base_url) || is_ollama_host(base_url) {
            LOCAL_REQUEST_TIMEOUT_SECS
        } else {
            DEFAULT_REQUEST_TIMEOUT_SECS
        };
        let secs = |v: u64| (v > 0).then(|| Duration::from_secs(v));
        Self {
            request: secs(request_secs.unwrap_or(default)),
            idle: idle_secs.and_then(secs),
            connect: Duration::from_secs(CONNECT_TIMEOUT_SECS),
        }
    }

    fn apply(&self, mut b: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        b = b.connect_timeout(self.connect);
        if let Some(t) = self.request {
            b = b.timeout(t);
        }
        if let Some(t) = self.idle {
            b = b.read_timeout(t);
        }
        b
    }

    fn describe(&self, elapsed: Duration) -> String {
        match (self.request, self.idle) {
            (Some(r), _) if elapsed + Duration::from_millis(50) >= r => {
                format!(
                    "request timed out after {} (settings api.timeoutSecs)",
                    fmt_secs(r)
                )
            }
            (_, Some(i)) => format!(
                "no data from the server for {} (settings api.idleTimeoutSecs)",
                fmt_secs(i)
            ),
            _ => format!("request timed out after {}", fmt_secs(elapsed)),
        }
    }
}

fn fmt_secs(d: Duration) -> String {
    if d.as_millis().is_multiple_of(1000) {
        format!("{} s", d.as_secs())
    } else {
        format!("{:.1} s", d.as_secs_f64())
    }
}

const REQUEST_ID_HEADERS: [&str; 5] = [
    "x-request-id",
    "request-id",
    "x-amzn-requestid",
    "x-amz-request-id",
    "x-correlation-id",
];

const REQUEST_ID_MARK: &str = "[request id: ";

fn clean_request_id(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_graphic() && c != '[' && c != ']'))
    .then(|| s.to_string())
}

pub(crate) fn request_id(headers: &reqwest::header::HeaderMap, body: &str) -> Option<String> {
    for h in REQUEST_ID_HEADERS {
        if let Some(v) = headers
            .get(h)
            .and_then(|v| v.to_str().ok())
            .and_then(clean_request_id)
        {
            return Some(v);
        }
    }
    let v: Value = serde_json::from_str(body).ok()?;
    ["/request_id", "/error/request_id", "/id"]
        .iter()
        .find_map(|p| {
            v.pointer(p)
                .and_then(|x| x.as_str())
                .and_then(clean_request_id)
        })
}

fn with_request_id(msg: String, id: Option<&str>) -> String {
    match id {
        Some(id) => format!("{} {}{}]", msg, REQUEST_ID_MARK, id),
        None => msg,
    }
}

pub fn request_id_from_error(msg: &str) -> Option<String> {
    let start = msg.rfind(REQUEST_ID_MARK)? + REQUEST_ID_MARK.len();
    let end = msg[start..].find(']')? + start;
    clean_request_id(&msg[start..end])
}

pub(crate) fn build_http(
    base_url: &str,
    timeouts: &HttpTimeouts,
    user_agent: bool,
) -> Result<reqwest::Client, reqwest::Error> {
    build_http_with_roots(
        base_url,
        timeouts,
        user_agent,
        zen_core::extra_root_pem().as_deref(),
    )
}

/// Issue #698: reqwest's default redirect policy follows up to 10
/// redirects and forwards custom credential headers (`x-api-key`)
/// across hosts - it strips only Authorization, Cookie,
/// Proxy-Authorization and WWW-Authenticate. Follow a redirect only
/// within the same origin (scheme, host, port) as the previous URL,
/// so a malicious or compromised endpoint cannot bounce the API key
/// to another host or downgrade it to plaintext.
/// Port used for origin comparison: the explicit port, or the
/// scheme default (80 for http, 443 for https).
fn effective_port(u: &reqwest::Url) -> Option<u16> {
    u.port().or(match u.scheme() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    })
}

pub fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        let Some(prev) = attempt.previous().last() else {
            return attempt.follow();
        };
        let next = attempt.url();
        let same_origin = prev.scheme() == next.scheme()
            && prev.host_str() == next.host_str()
            && effective_port(prev) == effective_port(next);
        if same_origin {
            attempt.follow()
        } else {
            attempt.error("cross-origin redirect refused (issue #698)")
        }
    })
}

fn build_http_with_roots(
    base_url: &str,
    timeouts: &HttpTimeouts,
    user_agent: bool,
    extra_roots: Option<&[u8]>,
) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = timeouts
        .apply(with_extra_roots(reqwest::Client::builder(), extra_roots))
        .redirect(same_origin_redirect_policy());
    if user_agent {
        builder = builder.user_agent(safety::user_agent());
    }
    if is_local_url(base_url) {
        builder = builder.no_proxy();
    }
    builder.build()
}

pub struct OpenAiClient {
    pub base_url: String,
    api_key: Option<String>,

    pub sink: Arc<dyn EventSink>,

    pub base_retry_delay_ms: u64,

    pub max_retry_delay_ms: u64,

    pub max_total_wait_ms: u64,

    timeouts: HttpTimeouts,
    http: reqwest::Client,

    pacer: Arc<Mutex<Option<RateLimiter>>>,

    recent_429s: Arc<Mutex<Vec<Instant>>>,

    provider_name: String,
}

fn with_extra_roots(mut b: reqwest::ClientBuilder, pem: Option<&[u8]>) -> reqwest::ClientBuilder {
    if let Some(pem) = pem
        && let Ok(certs) = reqwest::Certificate::from_pem_bundle(pem)
    {
        for c in certs {
            b = b.add_root_certificate(c);
        }
    }
    b
}

/// Exact host of a base URL, lowercased, or `None` when the URL does not
/// parse. `Url::parse` lowercases the host; one surrounding `[]` pair on
/// an IPv6 literal (`host_str()` keeps it in url 2.5) is stripped here, so
/// `[::1]` and `::1` compare equal.
fn url_host(url: &str) -> Option<String> {
    reqwest::Url::parse(url).ok().and_then(|u| {
        u.host_str().map(|h| {
            h.strip_prefix('[')
                .and_then(|inner| inner.strip_suffix(']'))
                .unwrap_or(h)
                .to_ascii_lowercase()
        })
    })
}

fn is_local_url(url: &str) -> bool {
    matches!(
        url_host(url).as_deref(),
        Some("localhost") | Some("127.0.0.1") | Some("::1")
    )
}

/// Bare `ollama` hostname (e.g. a Docker service name): the host is exactly
/// `ollama`, not merely a domain that contains the word.
fn is_ollama_host(url: &str) -> bool {
    url_host(url).as_deref() == Some("ollama")
}

/// Display label for rate-limit/quota messages: the configured base
/// URL's host, never a hardcoded provider name.
fn provider_name_for_url(url: &str) -> String {
    if is_ollama_host(url) || is_local_url(url) {
        return "local".to_string();
    }
    let lower = url.to_ascii_lowercase();
    let host = lower
        .rsplit("://")
        .next()
        .unwrap_or(&lower)
        .split('/')
        .next()
        .unwrap_or("")
        .split('@')
        .next_back()
        .unwrap_or("");
    if host.is_empty() {
        "provider".to_string()
    } else {
        host.to_string()
    }
}

impl OpenAiClient {
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        sink: Arc<dyn EventSink>,
    ) -> Self {
        let base_url = base_url.into();
        let timeouts = HttpTimeouts::for_url(&base_url);
        let http = match build_http(&base_url, &timeouts, true) {
            Ok(http) => http,
            Err(e) => panic!("failed to build HTTP client for {base_url}: {e}"),
        };

        let pacer = RateLimiter::for_provider(&base_url);
        let provider_name = provider_name_for_url(&base_url);
        Self {
            base_url,
            api_key,
            sink,
            base_retry_delay_ms: 1000,
            max_retry_delay_ms: 60_000,
            max_total_wait_ms: DEFAULT_MAX_TOTAL_WAIT_MS,
            timeouts,
            http,
            pacer: Arc::new(Mutex::new(pacer)),
            recent_429s: Arc::new(Mutex::new(Vec::new())),
            provider_name,
        }
    }

    pub fn set_timeouts(&mut self, timeouts: HttpTimeouts) {
        self.http = match build_http(&self.base_url, &timeouts, true) {
            Ok(http) => http,
            Err(e) => panic!("failed to rebuild HTTP client for {}: {e}", self.base_url),
        };
        self.timeouts = timeouts;
    }

    pub fn timeouts(&self) -> HttpTimeouts {
        self.timeouts
    }

    pub fn recent_429_count(&self) -> usize {
        let mut v = lock_or_recover(&self.recent_429s, "recent_429s");
        let cutoff = Instant::now() - Duration::from_secs(5 * 60);
        v.retain(|t| *t >= cutoff);
        v.len()
    }

    fn note_429(&self) {
        lock_or_recover(&self.recent_429s, "recent_429s").push(Instant::now());
    }

    fn update_pacer_from_headers(&self, headers: &reqwest::header::HeaderMap) {
        let mut guard = lock_or_recover(&self.pacer, "pacer");
        let Some(pacer) = guard.as_mut() else { return };
        for name in [
            "x-ratelimit-limit-requests",
            "anthropic-ratelimit-requests-limit",
            "x-ratelimit-limit",
        ] {
            if let Some(v) = headers.get(name).and_then(|h| h.to_str().ok())
                && let Ok(rpm) = v.trim().parse::<u64>()
                && rpm > 0
            {
                pacer.update_ceiling(rpm);
                return;
            }
        }
    }

    #[allow(dead_code)] // floor-guard: item kept intentionally, unused for now
    fn key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }

    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(k) if !k.is_empty() => {
                rb.header(reqwest::header::AUTHORIZATION, format!("Bearer {}", k))
            }
            _ => rb,
        }
    }
}

#[derive(Debug, Deserialize)]
struct WireResp {
    #[serde(default)]
    choices: Vec<WireChoice>,
    #[serde(default)]
    usage: Usage,
}
#[derive(Debug, Deserialize)]
struct WireChoice {
    // A gateway that omits `message` (or a tool call's `id` / function
    // `name`) must degrade to an empty message / unnamed call, not
    // fail the whole completion as "invalid" (bug hunt B P2-2).
    #[serde(default)]
    message: WireMsg,
    #[serde(default)]
    finish_reason: Option<String>,
}
#[derive(Debug, Default, Deserialize)]
struct WireMsg {
    #[serde(default)]
    content: Option<WireContent>,

    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<WireCall>>,
}

/// Message `content` as sent by OpenAI-compatible gateways: either a
/// plain string or an array of content parts (issue #339). Only `text`
/// parts carry message text; other parts (e.g. `reasoning`) are skipped.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum WireContent {
    Text(String),
    Parts(Vec<WirePart>),
}

/// One element of array-form message content.
#[derive(Debug, Deserialize)]
struct WirePart {
    /// `{"type":"text",...}` carries message text; other types do not.
    /// A part without `type` is treated as text (lenient for gateways
    /// that send bare `{"text": "..."}` parts).
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

impl WireContent {
    /// Plain-text view: the string itself, or the `text` parts joined
    /// in order (empty when there is no text part).
    fn text(&self) -> String {
        match self {
            WireContent::Text(s) => s.clone(),
            WireContent::Parts(parts) => parts
                .iter()
                .filter(|p| p.kind.as_deref().is_none_or(|t| t == "text"))
                .filter_map(|p| p.text.as_deref())
                .collect(),
        }
    }
}
#[derive(Debug, Deserialize)]
struct WireCall {
    #[serde(default)]
    id: String,
    function: WireFunc,
}
#[derive(Debug, Deserialize)]
struct WireFunc {
    #[serde(default)]
    name: String,

    #[serde(default)]
    arguments: Option<Value>,
}

pub(crate) fn normalize_arguments(v: Option<Value>) -> String {
    match v {
        None | Some(Value::Null) => "{}".to_string(),
        Some(Value::String(s)) if s.trim().is_empty() => "{}".to_string(),
        Some(Value::String(s)) => s,
        Some(other) => other.to_string(),
    }
}

/// Parse only the first JSON value in `body`, ignoring trailing content.
/// Services (observed 2026-11-10) may append a second JSON
/// payload after the completion JSON; `serde_json::from_str` rejects that
/// with "trailing characters". Same first-value approach as `parse_completion`.
/// A UTF-8 byte order mark at the start of a response body is not
/// part of the JSON document, but serde_json rejects it ("expected
/// value at line 1 column 1"), which used to fail the whole request
/// (bug hunt B P2-1). Strip it before parsing.
fn strip_bom(body: &str) -> &str {
    body.strip_prefix('\u{feff}').unwrap_or(body)
}

fn first_json_value(body: &str) -> Option<Value> {
    serde_json::Deserializer::from_str(strip_bom(body))
        .into_iter::<Value>()
        .next()?
        .ok()
}

fn server_retry_hint_ms(header: Option<&str>, body: &str) -> Option<u64> {
    if let Some(secs) = header.and_then(|h| h.trim().parse::<f64>().ok()) {
        return Some((secs.max(0.0) * 1000.0) as u64);
    }
    let v: Value = first_json_value(body)?;
    let secs = v
        .pointer("/error/retry_after_seconds")
        .or_else(|| v.get("retry_after_seconds"))
        .and_then(|s| {
            s.as_f64()
                .or_else(|| s.as_str().and_then(|t| t.parse().ok()))
        })?;
    Some((secs.max(0.0) * 1000.0) as u64)
}

fn ratelimit_reset_hint_ms(header: Option<&str>, now_ms: u64) -> Option<u64> {
    let v = header?.trim().parse::<f64>().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    let v = v as u64;
    Some(if v >= 1_000_000_000_000 {
        v.saturating_sub(now_ms)
    } else if v >= 1_000_000_000 {
        (v * 1000).saturating_sub(now_ms)
    } else {
        v * 1000
    })
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MidResponseError {
    pub code: Option<u16>,

    pub error_type: Option<String>,
    pub message: String,
}

impl MidResponseError {
    pub fn class(&self) -> ErrorClass {
        let ty = self.error_type.as_deref().unwrap_or("");
        match (self.code, ty) {
            (Some(429), _) | (_, "rate_limit_exceeded") => ErrorClass::RateLimit,
            (Some(402), _) | (_, "payment_required") => ErrorClass::QuotaExhausted,
            (_, "content_policy_violation" | "refusal") => ErrorClass::Fatal,
            (Some(c), _) if (400..500).contains(&c) && c != 408 => ErrorClass::Fatal,
            _ => ErrorClass::Transient,
        }
    }

    pub fn describe(&self) -> String {
        let code = self.code.map(|c| format!(" HTTP {c}")).unwrap_or_default();
        let ty = self
            .error_type
            .as_deref()
            .map(|t| format!(" ({t})"))
            .unwrap_or_default();
        let policy = matches!(
            self.error_type.as_deref(),
            Some("content_policy_violation" | "refusal")
        );
        let lead = if policy {
            "blocked by the provider's content filter mid-response:"
        } else {
            "provider error mid-response:"
        };
        format!(
            "{lead}{code}{ty}: {}",
            first_chars(&self.message, ERROR_BODY_CHARS)
        )
    }
}

pub(crate) fn mid_response_error(body: &str) -> Option<MidResponseError> {
    let v: Value = first_json_value(body)?;
    let choice = v
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first());
    let finish_error = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .is_some_and(|r| r.eq_ignore_ascii_case("error"));
    let err = choice
        .and_then(|c| c.get("error"))
        .filter(|e| e.is_object())
        .or_else(|| v.get("error").filter(|e| e.is_object()));
    let typed = err
        .and_then(|e| e.pointer("/metadata/error_type"))
        .and_then(Value::as_str);
    if !finish_error && typed.is_none() {
        return None;
    }
    let code = err
        .and_then(|e| e.get("code"))
        .and_then(|c| {
            c.as_u64()
                .or_else(|| c.as_str().and_then(|s| s.parse().ok()))
        })
        .and_then(|c| u16::try_from(c).ok());
    let message = err
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("the provider ended the response with finish_reason \"error\"")
        .to_string();
    Some(MidResponseError {
        code,
        error_type: typed.map(str::to_string),
        message,
    })
}

pub fn is_content_filtered(finish_reason: Option<&str>) -> bool {
    finish_reason.is_some_and(|r| {
        let r = r.to_ascii_lowercase();
        r == "content_filter" || r == "refusal"
    })
}

pub(crate) fn payment_required_reason(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let meta = v.pointer("/error/metadata")?;
    let get = |k: &str| {
        meta.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let what = match (get("reason"), get("limit_source")) {
        (Some("weight_exceeds_budget"), _) => {
            "this single request's estimated cost is larger than the whole credit budget (weight_exceeds_budget); retrying will not help, lower max_tokens or the prompt size"
        }
        (_, Some("openrouter_key_limit")) => {
            "the API key's credit limit is spent (openrouter_key_limit)"
        }
        (_, Some("openrouter_credits")) => {
            "the account balance cannot cover this request (openrouter_credits)"
        }
        (_, Some("openrouter_in_flight_budget")) => {
            "running requests fill the in-flight spending budget (openrouter_in_flight_budget)"
        }
        _ => return get("remedy_hint").map(str::to_string),
    };
    Some(match get("remedy_hint") {
        Some(h) => format!("{what}. {h}"),
        None => what.to_string(),
    })
}

fn is_in_flight_budget_402(code: u16, has_retry_after: bool, body: &str) -> bool {
    code == 402 && has_retry_after && body.contains("openrouter_in_flight_budget")
}

fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[async_trait]
impl LlmBackend for OpenAiClient {
    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        let url = self.endpoint();
        let mut waited_ms: u64 = 0;
        let mut slept_ms: u64 = 0;
        let mut attempt: u32 = 0;

        let mut warned_first_429 = false;

        let mut mid_response_errors: u32 = 0;

        loop {
            attempt += 1;

            let pace_wait = lock_or_recover(&self.pacer, "pacer")
                .as_mut()
                .map(|p| p.acquire())
                .unwrap_or(Duration::ZERO);
            if !pace_wait.is_zero() {
                tokio::time::sleep(pace_wait).await;
            }

            let rb = self.auth(self.http.post(&url).json(&req));
            let started = Instant::now();
            let outcome = rb.send().await;

            let mut timed_out_ms: u64 = 0;
            let mut timeout_text = |e: &reqwest::Error| -> String {
                let elapsed = started.elapsed();
                if e.is_timeout() {
                    timed_out_ms = elapsed.as_millis() as u64;
                    self.timeouts.describe(elapsed)
                } else {
                    format!("network error: {}", e)
                }
            };

            let mut mid_transient = false;

            let mut server_hint_ms: Option<u64> = None;
            enum Outcome {
                Parsed(anyhow::Result<ChatResponse>),
                Classified(ErrorClass, Option<u16>, String),
            }
            let outcome: Outcome = match outcome {
                Ok(resp) => {
                    let code = resp.status().as_u16();

                    self.update_pacer_from_headers(resp.headers());
                    let headers = resp.headers().clone();
                    if resp.status().is_success() {
                        match resp.text().await {
                            Err(e) => Outcome::Classified(
                                ErrorClass::Transient,
                                Some(code),
                                timeout_text(&e),
                            ),
                            Ok(body) => {
                                if let Some(mid) = mid_response_error(&body) {
                                    let class = mid.class();
                                    if class == ErrorClass::RateLimit {
                                        self.note_429();
                                    }
                                    if class == ErrorClass::Transient {
                                        mid_response_errors += 1;
                                        mid_transient = true;
                                    }
                                    Outcome::Classified(
                                        class,
                                        mid.code.or(Some(code)),
                                        with_request_id(
                                            mid.describe(),
                                            request_id(&headers, &body).as_deref(),
                                        ),
                                    )
                                } else {
                                    match transient_completion(&body) {
                                        Some(why) if attempt < MAX_ATTEMPTS => Outcome::Classified(
                                            ErrorClass::Transient,
                                            Some(code),
                                            with_request_id(
                                                why,
                                                request_id(&headers, &body).as_deref(),
                                            ),
                                        ),
                                        _ => Outcome::Parsed(parse_completion(&body)),
                                    }
                                }
                            }
                        }
                    } else {
                        let header = headers
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let reset = headers
                            .get("x-ratelimit-reset")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let body = resp.text().await.unwrap_or_default();
                        server_hint_ms = server_retry_hint_ms(header.as_deref(), &body);
                        if code == 429 && server_hint_ms.is_none() {
                            server_hint_ms =
                                ratelimit_reset_hint_ms(reset.as_deref(), now_unix_ms());
                        }
                        let mut class = safety::classify_error(Some(code), &body);

                        if is_in_flight_budget_402(code, header.is_some(), &body) {
                            class = ErrorClass::RateLimit;
                        }
                        if code == 429 {
                            self.note_429();
                        }
                        let mut text =
                            format!("HTTP {}: {}", code, first_chars(&body, ERROR_BODY_CHARS));
                        if code == 402
                            && let Some(why) = payment_required_reason(&body)
                        {
                            text = format!("HTTP 402: {why}");
                        }
                        Outcome::Classified(
                            class,
                            Some(code),
                            with_request_id(text, request_id(&headers, &body).as_deref()),
                        )
                    }
                }
                Err(e) => Outcome::Classified(ErrorClass::Transient, None, timeout_text(&e)),
            };
            // The retry budget bounds the whole effort, not just the
            // sleeps between attempts: the wall time an attempt spent
            // waiting for a (possibly slow) error response counts
            // too. Before this fix only reqwest timeouts accrued, so
            // HTTP error response time was invisible to the budget
            // and retry.maxWaitSecs was not a real bound (bug hunt
            // B P2-7; the same loop shape exists in both clients).
            waited_ms =
                waited_ms.saturating_add(timed_out_ms.max(started.elapsed().as_millis() as u64));

            let (class, status, err_text) = match outcome {
                Outcome::Parsed(r) => return r,
                Outcome::Classified(c, st, e) => (c, st, e),
            };

            match class {
                ErrorClass::QuotaExhausted => {
                    return Err(anyhow::anyhow!(safety::quota_exhausted_error(
                        &self.provider_name,
                        &err_text
                    )));
                }
                ErrorClass::Fatal => {
                    return Err(anyhow::anyhow!(err_text));
                }
                ErrorClass::RateLimit | ErrorClass::Overloaded | ErrorClass::Transient => {}
            }

            // The specific give-up reasons come first: when the
            // attempt cap and a budget (or the mid-response cap)
            // run out together, the error should say which bound
            // was hit instead of failing with the bare text.
            if mid_response_errors > MID_RESPONSE_MAX_RETRIES {
                return Err(anyhow::anyhow!(
                    "{} (gave up: the provider failed mid-response {} times in a row)",
                    err_text,
                    mid_response_errors
                ));
            }
            let budget_left = self.max_total_wait_ms.saturating_sub(waited_ms);

            if let Some(hint) = server_hint_ms.filter(|h| *h > budget_left) {
                return Err(anyhow::anyhow!(
                    "{} (not retried: the server asked to wait {} s, more than the {} s left of the retry budget; settings retry.maxWaitSecs)",
                    err_text,
                    hint.div_ceil(1000),
                    budget_left / 1000
                ));
            }
            if budget_left == 0 {
                return Err(anyhow::anyhow!(
                    "{} (gave up after {} attempts: retry wait budget of {} s spent; settings retry.maxWaitSecs)",
                    err_text,
                    attempt,
                    self.max_total_wait_ms / 1000
                ));
            }
            // The retry-delay budget caps the total sleep of this
            // one request (issue #166): even when the server asks
            // for a long wait, or the wall budget above still has
            // room, a single failing request must not burn more
            // than 10 s of the turn before the caller can react.
            let delay_budget_left = MAX_RETRY_DELAY_TOTAL_MS.saturating_sub(slept_ms);
            if let Some(hint) = server_hint_ms.filter(|h| *h > delay_budget_left) {
                return Err(anyhow::anyhow!(
                    "{} (not retried: the server asked to wait {} s, more than the {} s left of the per-request retry delay budget of {} s; issue #166)",
                    err_text,
                    hint.div_ceil(1000),
                    delay_budget_left / 1000,
                    MAX_RETRY_DELAY_TOTAL_MS / 1000
                ));
            }
            if delay_budget_left == 0 {
                return Err(anyhow::anyhow!(
                    "{} (gave up after {} attempts: retry delay budget of {} s spent; issue #166)",
                    err_text,
                    attempt,
                    MAX_RETRY_DELAY_TOTAL_MS / 1000
                ));
            }
            if attempt >= MAX_ATTEMPTS {
                return Err(anyhow::anyhow!(err_text));
            }

            if status == Some(429) && !warned_first_429 {
                warned_first_429 = true;
                eprintln!("{}", safety::first_429_notice(&self.provider_name));
            }

            let recent = self.recent_429_count();
            if recent > 3 {
                eprintln!(
                    "{}",
                    safety::repeated_429_warning(recent as u32, &self.provider_name)
                );
            }

            let jittered = safety::backoff_with_jitter(
                attempt,
                self.base_retry_delay_ms,
                self.max_retry_delay_ms,
                safety::jitter_now_nanos(),
            );

            let delay_ms = jittered
                .min(self.max_retry_delay_ms.max(self.base_retry_delay_ms))
                .max(server_hint_ms.unwrap_or(0))
                .min(budget_left)
                .min(delay_budget_left);

            let mut err_for_event = err_text.clone();
            if class == ErrorClass::Overloaded {
                err_for_event.push_str(" (provider overloaded - consider a fallback provider)");
            }
            self.sink.emit(AgentEvent::ApiRetry {
                attempt,
                max_retries: if mid_transient {
                    MID_RESPONSE_MAX_RETRIES
                } else {
                    MAX_ATTEMPTS - 1
                },
                retry_delay_ms: delay_ms,
                error_status: status,
                error: err_for_event,
            });
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            waited_ms = waited_ms.saturating_add(delay_ms);
            slept_ms = slept_ms.saturating_add(delay_ms);
        }
    }
}

/// True when an OpenAI message `content` value carries non-blank text,
/// whether it is a plain string or an array of content parts (issue
/// #339). Mirrors `WireContent::text`: only `text` parts count.
fn message_has_text(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(t)) => !t.trim().is_empty(),
        Some(Value::Array(parts)) => parts.iter().any(|p| {
            p.get("type")
                .and_then(Value::as_str)
                .is_none_or(|t| t == "text")
                && p.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.trim().is_empty())
        }),
        _ => false,
    }
}

pub(crate) fn transient_completion(body: &str) -> Option<String> {
    let v: Value = first_json_value(body)?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| err.to_string());
        return Some(format!(
            "gateway error in 200 response: {}",
            first_chars(&msg, ERROR_BODY_CHARS)
        ));
    }
    let first = match v
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
    {
        Some(c) => c,
        None => return Some("model returned no choices".into()),
    };

    if is_content_filtered(first.get("finish_reason").and_then(Value::as_str)) {
        return None;
    }
    let msg = first.get("message")?;
    let has_text = message_has_text(msg.get("content"));
    let has_calls = msg
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|c| !c.is_empty());
    (!has_text && !has_calls).then(|| "model returned an empty message".into())
}

/// Anthropic mirror of `transient_completion` (issue #336): a 200 whose
/// content carries no text and no `tool_use` block is not a successful
/// turn, and neither is a response the provider itself ended with
/// `stop_reason: "error"`. Returns the reason to retry with, or `None`
/// when the response carries usable content. A response carrying an
/// `error` object is left to `parse_anthropic_response`, which bails
/// on it (unchanged behaviour).
pub(crate) fn transient_anthropic_completion(body: &str) -> Option<String> {
    let v: Value = first_json_value(body)?;
    if v.get("error").is_some_and(|e| !e.is_null()) {
        return None;
    }
    if v.get("stop_reason")
        .and_then(Value::as_str)
        .is_some_and(|s| s == "error")
    {
        return Some("model returned stop_reason \"error\"".into());
    }
    let mut has_text = false;
    let mut has_calls = false;
    for block in v
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.trim().is_empty())
                {
                    has_text = true;
                }
            }
            Some("tool_use") => has_calls = true,
            _ => {}
        }
    }
    (!has_text && !has_calls).then(|| "model returned an empty message".into())
}

pub(crate) fn parse_completion(body: &str) -> anyhow::Result<ChatResponse> {
    // A service may append trailing content after the completion JSON
    // (observed 2026-11-10: leading blank lines + one completion JSON for
    // gen-1794290377-QQ8NMlUaKXWUfJ + a trailing second JSON). Parse only the
    // first JSON value and ignore whatever follows it.
    let mut values = serde_json::Deserializer::from_str(strip_bom(body)).into_iter::<WireResp>();
    let parsed: WireResp = match values.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            return Err(anyhow::anyhow!(
                "invalid completion response: {} (body: {})",
                e,
                first_chars(body, ERROR_BODY_CHARS)
            ));
        }
        None => {
            return Err(anyhow::anyhow!(
                "invalid completion response: empty body (body: {})",
                first_chars(body, ERROR_BODY_CHARS)
            ));
        }
    };
    let choice = parsed.choices.into_iter().next().ok_or_else(|| {
        anyhow::anyhow!(
            "model returned no choices (body: {})",
            first_chars(body, ERROR_BODY_CHARS)
        )
    })?;
    let tool_calls = choice.message.tool_calls.map(|calls| {
        calls
            .into_iter()
            .map(|c| ToolCall {
                id: c.id,
                call_type: "function".into(),
                function: FunctionCall {
                    name: c.function.name,
                    arguments: normalize_arguments(c.function.arguments),
                },
            })
            .collect::<Vec<_>>()
    });
    let content = match choice.message.content.map(|c| c.text()) {
        Some(s) if s.is_empty() && tool_calls.is_some() => None,
        other => other,
    };

    let content = match (content, choice.message.refusal) {
        (c, Some(r))
            if c.as_deref().is_none_or(|t| t.trim().is_empty()) && !r.trim().is_empty() =>
        {
            Some(r)
        }
        (c, _) => c,
    };
    let mut usage = parsed.usage;

    usage.cache_read_input_tokens = openai_cached_tokens(body);
    Ok(ChatResponse {
        message: ChatMessage::assistant(content, tool_calls),
        usage,
        finish_reason: choice.finish_reason,
    })
}

pub(crate) fn openai_cached_tokens(body: &str) -> u64 {
    let v: Value = match first_json_value(body) {
        Some(v) => v,
        None => return 0,
    };
    v.pointer("/usage/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// True for failures that come from the provider account: a rejected
/// key (401), an exhausted quota (402) or a forbidden account (403).
/// Candidates in a fallback chain share one provider key and endpoint,
/// so these fail identically for every model in the chain. The client
/// formats provider failures as `HTTP <status>: <body>`; the quota
/// path uses its own wording ("Out of quota / billing issue").
fn is_account_level_error(text: &str) -> bool {
    text.contains("HTTP 401")
        || text.contains("HTTP 402")
        || text.contains("HTTP 403")
        || text.contains("Out of quota")
        || text.contains("unauthorized")
        || text.contains("authentication failed")
}

pub(crate) async fn chat_with_fallback(
    llm: &Arc<dyn LlmBackend>,
    primary: &str,
    fallbacks: &[String],
    messages: Vec<ChatMessage>,
    tools: Vec<ToolDefinition>,
    max_tokens: Option<u32>,
) -> anyhow::Result<(ChatResponse, u64, String)> {
    let mut candidates = Vec::with_capacity(fallbacks.len() + 1);
    candidates.push(primary.to_string());
    candidates.extend(fallbacks.iter().cloned());

    let mut first_err: Option<String> = None;
    let mut last_err: Option<String> = None;
    let mut api_ms_total = 0u64;
    for model in candidates {
        let req = ChatRequest {
            model: model.clone(),
            messages: messages.clone(),
            tools: tools.clone(),
            max_tokens,
        };
        let started = Instant::now();
        let res = llm.chat(req).await;
        api_ms_total += started.elapsed().as_millis() as u64;
        match res {
            Ok(resp) => return Ok((resp, api_ms_total, model)),
            Err(e) => {
                let text = e.to_string();
                // An account-level failure hits every candidate the
                // same way; stop at once and surface the primary's
                // error instead of burying it under the last
                // fallback's identical copy (bug hunt B P2-3).
                if is_account_level_error(&text) {
                    return Err(e);
                }
                if first_err.is_none() {
                    first_err = Some(text.clone());
                }
                last_err = Some(text);
            }
        }
    }
    let last = last_err.unwrap_or_else(|| "model request failed".into());
    match first_err {
        Some(first) if first != last => Err(anyhow::anyhow!(
            "{first} (fallback models also failed; last error: {last})"
        )),
        _ => Err(anyhow::anyhow!(last)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_arguments_handles_gateway_quirks() {
        assert_eq!(normalize_arguments(None), "{}");
        assert_eq!(normalize_arguments(Some(Value::Null)), "{}");
        assert_eq!(normalize_arguments(Some(json!(""))), "{}");
        assert_eq!(normalize_arguments(Some(json!("  "))), "{}");
        assert_eq!(normalize_arguments(Some(json!(r#"{"a":1}"#))), r#"{"a":1}"#);
        assert_eq!(normalize_arguments(Some(json!({"a": 1}))), r#"{"a":1}"#);
    }

    #[test]
    fn parse_completion_tolerates_missing_message_and_call_fields() {
        // Bug hunt B P2-2: strict required fields turned a usable
        // completion into "invalid completion response" when a
        // gateway omitted message, a tool call's id, or its name.
        let r = parse_completion(r#"{"choices":[{"finish_reason":"stop"}]}"#).unwrap();
        assert_eq!(r.message.content, None);
        assert!(r.message.tool_calls.is_none());

        let body = r#"{"choices":[{"message":{"content":null,"tool_calls":[{"function":{"name":"get_weather","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#;
        let r = parse_completion(body).unwrap();
        let calls = r.message.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "");
        assert_eq!(calls[0].function.name, "get_weather");

        let body = r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"call_1","function":{"arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#;
        let r = parse_completion(body).unwrap();
        let calls = r.message.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].function.name, "");
    }

    #[test]
    fn parse_completion_nulls_empty_content_with_tool_calls() {
        let body = json!({
            "choices": [{
                "message": {
                    "content": "",
                    "tool_calls": [{ "id": "c", "function": { "name": "Read", "arguments": null } }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": { "prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7 }
        })
        .to_string();
        let r = parse_completion(&body).unwrap();
        assert!(r.message.content.is_none());
        assert_eq!(r.message.tool_calls.unwrap()[0].function.arguments, "{}");
        assert_eq!(r.usage.total_tokens, 7);
    }

    #[test]
    fn parse_completion_reads_openai_cached_tokens() {
        let body = json!({
            "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 2000,
                "completion_tokens": 2,
                "total_tokens": 2002,
                "prompt_tokens_details": {"cached_tokens": 1500, "audio_tokens": 0}
            }
        })
        .to_string();
        let r = parse_completion(&body).unwrap();
        assert_eq!(r.usage.prompt_tokens, 2000);
        assert_eq!(r.usage.cache_read_input_tokens, 1500);
        assert!(
            (zen_core::cache_hit_rate(r.usage.cache_read_input_tokens, r.usage.prompt_tokens)
                - 0.75)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn parse_completion_cached_tokens_absent_is_zero() {
        let body = json!({
            "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12 }
        })
        .to_string();
        let r = parse_completion(&body).unwrap();
        assert_eq!(r.usage.cache_read_input_tokens, 0);
    }

    #[test]
    fn parse_completion_errors_are_actionable() {
        let e = parse_completion("not json").unwrap_err().to_string();
        assert!(e.contains("invalid completion response"));
        assert!(e.contains("not json"));
        let e = parse_completion(r#"{"choices":[]}"#)
            .unwrap_err()
            .to_string();
        assert!(e.contains("no choices"));
    }

    #[test]
    fn parse_completion_tolerates_trailing_content_after_first_json() {
        // Regression: a 2026-11-10 response returned leading blank lines + one
        // completion JSON + a trailing second JSON (gen-1794290377-QQ8NMlUaKXWUfJ);
        // `serde_json::from_str` failed with "trailing characters".
        let completion = json!({
            "id": "gen-1794290377-QQ8NMlUaKXWUfJ",
            "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
        })
        .to_string();
        let trailing = json!({"id": "gen-1794290377-QQ8NMlUaKXWUfJ"}).to_string();
        let body = format!(
            "{}\n\n{}\n\n{}",
            "\n         ".repeat(24),
            completion,
            trailing
        );
        let r = parse_completion(&body).unwrap();
        assert_eq!(r.message.text_ref(), Some("hi"));
        assert_eq!(r.usage.total_tokens, 12);
    }

    #[test]
    fn parse_completion_tolerates_trailing_blank_lines_and_text() {
        let completion = json!({
            "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })
        .to_string();
        let body = format!("{completion}\n\ntrailing text\n");
        let r = parse_completion(&body).unwrap();
        assert_eq!(r.message.text_ref(), Some("hi"));
    }

    #[test]
    fn transient_completion_tolerates_trailing_content() {
        // Regression (bug hunt P1-2): a 2026-11-10 response appended a trailing
        // second JSON after the completion JSON; `serde_json::from_str` failed
        // with "trailing characters", so the empty-message / gateway-error
        // signals went blind. Same body shape as the PR #85 parse_completion test.
        let trailing = json!({"id": "gen-N"}).to_string();
        let empty = r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[]},"finish_reason":"stop"}]}"#;
        assert!(
            transient_completion(&format!("{empty} {trailing}"))
                .unwrap()
                .contains("empty message")
        );
        let err200 = r#"{"error":{"message":"slow down","code":500}}"#;
        assert!(
            transient_completion(&format!("{err200} {trailing}"))
                .unwrap()
                .contains("gateway error in 200 response: slow down")
        );
    }

    #[test]
    fn mid_response_error_tolerates_trailing_content() {
        let trailing = json!({"id": "gen-N"}).to_string();
        let body = r#"{"choices":[{"message":{"role":"assistant","content":""},"finish_reason":"error","error":{"message":"boom","code":500}}]}"#;
        let e = mid_response_error(&format!("{body} {trailing}")).unwrap();
        assert_eq!(e.code, Some(500));
        assert_eq!(e.message, "boom");
    }

    #[test]
    fn openai_cached_tokens_tolerates_trailing_content() {
        let trailing = json!({"id": "gen-N"}).to_string();
        let body = json!({
            "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 2000,
                "completion_tokens": 2,
                "total_tokens": 2002,
                "prompt_tokens_details": {"cached_tokens": 1500, "audio_tokens": 0}
            }
        })
        .to_string();
        assert_eq!(openai_cached_tokens(&format!("{body} {trailing}")), 1500);
    }

    #[test]
    fn bom_prefixed_body_parses_like_the_plain_body() {
        // Bug hunt B P2-1: a UTF-8 BOM before the JSON made
        // parse_completion fail the whole request, and blinded the
        // first_json_value helpers (transient, mid-response error and
        // cached-token signals all read as absent).
        let completion = json!({
            "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 2000,
                "completion_tokens": 2,
                "total_tokens": 2002,
                "prompt_tokens_details": {"cached_tokens": 1500}
            }
        })
        .to_string();
        let body = format!("\u{feff}{completion}");
        let r = parse_completion(&body).unwrap();
        assert_eq!(r.message.text_ref(), Some("hi"));
        assert_eq!(openai_cached_tokens(&body), 1500);
        let empty = "\u{feff}{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[]},\"finish_reason\":\"stop\"}]}";
        assert!(
            transient_completion(empty)
                .unwrap()
                .contains("empty message")
        );
        let err_body = "\u{feff}{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":\"error\",\"error\":{\"message\":\"boom\",\"code\":500}}]}";
        let e = mid_response_error(err_body).unwrap();
        assert_eq!(e.code, Some(500));
    }

    #[test]
    fn first_json_value_returns_the_parsed_value() {
        // Replacing this function with Some(Default::default()) must fail
        // here, fast, instead of surfacing as slow retry loops in the
        // client tests (mutants job timed out on this mutant).
        assert_eq!(first_json_value(r#"{"a":1}"#), Some(json!({"a": 1})));
        assert_eq!(first_json_value("not json"), None);
        assert_eq!(first_json_value(""), None);
        assert_eq!(first_json_value("\u{feff}{\"a\":1}"), Some(json!({"a": 1})));
    }

    #[test]
    fn server_retry_hint_tolerates_trailing_content() {
        let trailing = json!({"id": "gen-N"}).to_string();
        let body = r#"{"error":{"message":"slow down","retry_after_seconds":23}}"#;
        assert_eq!(
            server_retry_hint_ms(None, &format!("{body} {trailing}")),
            Some(23_000)
        );
    }

    #[tokio::test]
    async fn fallback_stops_on_account_level_errors() {
        use std::sync::Mutex;
        struct FailAll {
            status: u16,
            seen: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl LlmBackend for FailAll {
            async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
                self.seen.lock().unwrap().push(req.model.clone());
                anyhow::bail!("HTTP {} for {}", self.status, req.model)
            }
        }
        // 401 from the primary: the fallbacks share the same key, so
        // they are never tried and the primary's error comes back.
        let backend = Arc::new(FailAll {
            status: 401,
            seen: Mutex::new(vec![]),
        });
        let llm: Arc<dyn LlmBackend> = backend.clone();
        let err = chat_with_fallback(
            &llm,
            "primary",
            &["fb1".to_string(), "fb2".to_string()],
            vec![ChatMessage::user("hi")],
            vec![],
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "HTTP 401 for primary");
        assert_eq!(*backend.seen.lock().unwrap(), ["primary"]);
    }

    #[tokio::test]
    async fn fallback_reports_the_primary_error() {
        use std::sync::Mutex;
        struct FailAll {
            status: u16,
            seen: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl LlmBackend for FailAll {
            async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
                self.seen.lock().unwrap().push(req.model.clone());
                anyhow::bail!("HTTP {} for {}", self.status, req.model)
            }
        }
        // A retryable failure still walks the whole chain, but the
        // reported error leads with the primary model's failure.
        let backend = Arc::new(FailAll {
            status: 500,
            seen: Mutex::new(vec![]),
        });
        let llm: Arc<dyn LlmBackend> = backend.clone();
        let err = chat_with_fallback(
            &llm,
            "primary",
            &["fb1".to_string(), "fb2".to_string()],
            vec![ChatMessage::user("hi")],
            vec![],
            None,
        )
        .await
        .unwrap_err();
        let text = err.to_string();
        assert!(
            text.starts_with("HTTP 500 for primary"),
            "primary error must lead: {text}"
        );
        assert!(
            text.contains("last error: HTTP 500 for fb2"),
            "last error kept for detail: {text}"
        );
        assert_eq!(*backend.seen.lock().unwrap(), ["primary", "fb1", "fb2"]);
    }

    #[tokio::test]
    async fn fallback_stops_on_each_account_level_signal() {
        use std::sync::Mutex;
        struct FailWith {
            text: String,
            seen: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl LlmBackend for FailWith {
            async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
                self.seen.lock().unwrap().push(req.model.clone());
                anyhow::bail!("{}", self.text)
            }
        }
        // Each `||` arm of is_account_level_error must fire on its own
        // signal: one signal alone stops the chain at the primary.
        for signal in [
            "HTTP 402: out of quota",
            "HTTP 403: forbidden",
            "Out of quota / billing issue",
            "unauthorized: bad key",
            "authentication failed",
        ] {
            let backend = Arc::new(FailWith {
                text: signal.to_string(),
                seen: Mutex::new(vec![]),
            });
            let llm: Arc<dyn LlmBackend> = backend.clone();
            let err = chat_with_fallback(
                &llm,
                "primary",
                &["fb1".to_string(), "fb2".to_string()],
                vec![ChatMessage::user("hi")],
                vec![],
                None,
            )
            .await
            .unwrap_err();
            assert_eq!(err.to_string(), signal, "for {signal:?}");
            assert_eq!(*backend.seen.lock().unwrap(), ["primary"], "for {signal:?}");
        }
    }

    #[tokio::test]
    async fn fallback_reports_the_plain_error_when_all_failures_match() {
        use std::sync::Mutex;
        struct FailAll {
            seen: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl LlmBackend for FailAll {
            async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
                self.seen.lock().unwrap().push(req.model.clone());
                anyhow::bail!("boom")
            }
        }
        // Every candidate fails with the same text, so first == last and
        // the plain error comes back without the "(fallback models also
        // failed; ...)" suffix.
        let backend = Arc::new(FailAll {
            seen: Mutex::new(vec![]),
        });
        let llm: Arc<dyn LlmBackend> = backend.clone();
        let err = chat_with_fallback(
            &llm,
            "primary",
            &["fb1".to_string(), "fb2".to_string()],
            vec![ChatMessage::user("hi")],
            vec![],
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "boom");
        assert_eq!(*backend.seen.lock().unwrap(), ["primary", "fb1", "fb2"]);
    }

    #[tokio::test]
    async fn fallback_chain_reports_answering_model() {
        use std::sync::Mutex;
        struct Backend(Mutex<Vec<&'static str>>);
        #[async_trait]
        impl LlmBackend for Backend {
            async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
                let mut q = self.0.lock().unwrap();
                if q.is_empty() {
                    anyhow::bail!("out of scripted models")
                }
                let expected = q.remove(0);
                assert_eq!(req.model, expected);
                Ok(ChatResponse {
                    message: ChatMessage::assistant(Some("ok".into()), None),
                    usage: Usage::default(),
                    finish_reason: None,
                })
            }
        }
        let backend: Arc<dyn LlmBackend> = Arc::new(Backend(Mutex::new(vec!["fallback"])));

        struct FailOnce(Mutex<bool>, Arc<dyn LlmBackend>);
        #[async_trait]
        impl LlmBackend for FailOnce {
            async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
                let first = {
                    let mut failed = self.0.lock().unwrap();
                    !std::mem::replace(&mut *failed, true)
                };
                if first {
                    assert_eq!(req.model, "primary");
                    anyhow::bail!("primary down");
                }
                self.1.chat(req).await
            }
        }
        let llm: Arc<dyn LlmBackend> = Arc::new(FailOnce(Mutex::new(false), backend));
        let (resp, _ms, model) = chat_with_fallback(
            &llm,
            "primary",
            &["fallback".to_string()],
            vec![ChatMessage::user("hi")],
            vec![],
            None,
        )
        .await
        .unwrap();
        assert_eq!(model, "fallback");
        assert_eq!(resp.message.text_ref(), Some("ok"));
    }

    #[test]
    fn server_retry_hint_is_honoured_and_capped() {
        let body = r#"{"error":{"message":"slow down","retry_after_seconds":23}}"#;
        assert_eq!(server_retry_hint_ms(None, body), Some(23_000));
        assert_eq!(
            server_retry_hint_ms(Some("5"), body),
            Some(5_000),
            "header wins"
        );
        assert_eq!(
            server_retry_hint_ms(None, r#"{"retry_after_seconds":"2"}"#),
            Some(2_000)
        );
        assert_eq!(server_retry_hint_ms(None, "not json"), None);
        assert_eq!(
            server_retry_hint_ms(Some("Wed, 21 Oct 2026 07:28:00 GMT"), "{}"),
            None
        );

        use crate::safety::backoff_with_jitter;
        let b1 = backoff_with_jitter(1, 1000, 60_000, 42);
        assert!((750..=1250).contains(&b1), "b1={b1}");
        let b3 = backoff_with_jitter(3, 1000, 60_000, 42);
        assert!((3000..=5000).contains(&b3), "b3={b3}");
        let bcap = backoff_with_jitter(20, 1000, 60_000, 42);
        assert!(bcap <= 60_000, "bcap={bcap}");
    }

    #[test]
    fn local_url_detection() {
        assert!(is_local_url("http://127.0.0.1:8080/v1"));
        assert!(is_local_url("http://LOCALHOST:1234"));
        assert!(is_local_url("http://[::1]:5/v1"));
        assert!(!is_local_url("https://api.example.com"));
        // #343: a public host that merely contains a local marker is not local.
        assert!(!is_local_url("https://localhost.evil.com/v1"));
        assert!(!is_local_url("https://127.0.0.1.evil.com/v1"));
        assert!(!is_local_url("https://[::1].evil.com/v1"));
        assert!(!is_local_url(
            "https://evil.com/?next=http://localhost:11434"
        ));
    }

    #[test]
    fn http_timeouts_local_vs_remote() {
        // #343: a lookalike public host gets the 300 s remote timeout,
        // not the 900 s local one.
        assert_eq!(
            HttpTimeouts::for_url("http://localhost:11434").request,
            Some(Duration::from_secs(900))
        );
        assert_eq!(
            HttpTimeouts::for_url("http://ollama:11434").request,
            Some(Duration::from_secs(900))
        );
        assert_eq!(
            HttpTimeouts::for_url("https://localhost.evil.com/v1").request,
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            HttpTimeouts::for_url("https://ollama.example.com/api").request,
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            HttpTimeouts::for_url("https://api.openai.com/v1").request,
            Some(Duration::from_secs(300))
        );
    }

    #[test]
    fn c3_transient_completion_classifies_200_bodies() {
        let harmony = r#"{"error":{"message":"unexpected tokens remaining in message header: Some(\"to=functions.Read\")","code":400},"object":"chat.completion"}"#;
        assert!(
            transient_completion(harmony)
                .unwrap()
                .contains("unexpected tokens remaining")
        );
        assert!(
            transient_completion(r#"{"choices":[]}"#)
                .unwrap()
                .contains("no choices")
        );
        let empty = r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[]},"finish_reason":"stop"}]}"#;
        assert!(
            transient_completion(empty)
                .unwrap()
                .contains("empty message")
        );
        let blank = r#"{"choices":[{"message":{"content":"  \n"},"finish_reason":"stop"}]}"#;
        assert!(transient_completion(blank).is_some());
        let text = r#"{"choices":[{"message":{"content":"done"},"finish_reason":"stop"}]}"#;
        assert!(transient_completion(text).is_none());
        let call = r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"a","function":{"name":"Read","arguments":"{}"}}]}}]}"#;
        assert!(transient_completion(call).is_none());
        assert!(
            transient_completion("not json").is_none(),
            "malformed JSON stays a hard error"
        );
    }

    #[tokio::test]
    async fn c3_client_resamples_gateway_error_and_empty_message() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let bodies = [
            r#"{"error":{"message":"unexpected tokens remaining in message header: Some(\"to=functions.Bash\")"}}"#,
            r#"{"choices":[{"message":{"content":null,"tool_calls":[]},"finish_reason":"stop"}]}"#,
            r#"{"choices":[{"message":{"content":"fixed"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for b in bodies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let mut got = Vec::new();
                loop {
                    let n = sock.read(&mut buf).await.unwrap();
                    got.extend_from_slice(&buf[..n]);
                    let txt = String::from_utf8_lossy(&got);
                    if let Some(h) = txt.find("\r\n\r\n") {
                        let len = txt[..h]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if got.len() >= h + 4 + len {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    b.len(),
                    b
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        let sink = Arc::new(crate::testutil::CollectSink::default());
        let mut c = OpenAiClient::new(format!("http://{addr}/v1"), None, sink.clone());
        c.base_retry_delay_ms = 1;
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![ChatMessage::user("hi")],
            tools: vec![],
            max_tokens: None,
        };
        let r = c.chat(req).await.unwrap();
        assert_eq!(r.message.text_ref(), Some("fixed"));
        let retries = sink
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, AgentEvent::ApiRetry { .. }))
            .count();
        assert_eq!(retries, 2);
    }

    #[tokio::test]
    async fn retry_wait_budget_counts_slow_error_responses() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Every response is a 429 that takes ~250 ms to arrive. The
        // wait budget is 100 ms, so one slow attempt must exhaust
        // it: before the fix, HTTP error response time never accrued
        // to the budget and the client retried up to the attempt cap.
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits2 = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                hits2.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let mut got = Vec::new();
                    loop {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        got.extend_from_slice(&buf[..n]);
                        let txt = String::from_utf8_lossy(&got);
                        if let Some(h) = txt.find("\r\n\r\n") {
                            let len = txt[..h]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if got.len() >= h + 4 + len {
                                break;
                            }
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    let body = r#"{"error":{"message":"slow down"}}"#;
                    let resp = format!(
                        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let sink = Arc::new(crate::testutil::CollectSink::default());
        let mut c = OpenAiClient::new(format!("http://{addr}/v1"), None, sink);
        c.base_retry_delay_ms = 1;
        c.max_retry_delay_ms = 1;
        c.max_total_wait_ms = 100;
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![ChatMessage::user("hi")],
            tools: vec![],
            max_tokens: None,
        };
        let err = c.chat(req).await.unwrap_err();
        assert!(
            err.to_string().contains("retry wait budget"),
            "budget error expected: {err}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "one slow attempt spends the whole budget"
        );
    }

    /// Stub that always answers 429 immediately, counting hits.
    /// `retry_after` is sent as a `Retry-After` header when given.
    async fn always_429_server(
        retry_after: Option<&str>,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits2 = hits.clone();
        let header = retry_after.map(str::to_string);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                hits2.fetch_add(1, Ordering::SeqCst);
                let header = header.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let mut got = Vec::new();
                    loop {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        got.extend_from_slice(&buf[..n]);
                        let txt = String::from_utf8_lossy(&got);
                        if let Some(h) = txt.find("\r\n\r\n") {
                            let len = txt[..h]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if got.len() >= h + 4 + len {
                                break;
                            }
                        }
                    }
                    let body = r#"{"error":{"message":"slow down"}}"#;
                    let extra = header
                        .map(|v| format!("Retry-After: {v}\r\n"))
                        .unwrap_or_default();
                    let resp = format!(
                        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (addr, hits)
    }

    /// Stub that answers 429 once with the given `Retry-After`,
    /// then 200 with a fixed completion. Used for the boundary
    /// tests: a hint exactly at a budget must still be retried.
    async fn once_429_then_success_server(
        retry_after: &str,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits2 = hits.clone();
        let header = retry_after.to_string();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let n = hits2.fetch_add(1, Ordering::SeqCst);
                let header = header.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let mut got = Vec::new();
                    loop {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        got.extend_from_slice(&buf[..n]);
                        let txt = String::from_utf8_lossy(&got);
                        if let Some(h) = txt.find("\r\n\r\n") {
                            let len = txt[..h]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if got.len() >= h + 4 + len {
                                break;
                            }
                        }
                    }
                    let resp = if n == 0 {
                        let body = r#"{"error":{"message":"slow down"}}"#;
                        format!(
                            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nRetry-After: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            header,
                            body
                        )
                    } else {
                        let body = r#"{"choices":[{"message":{"content":"fixed"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (addr, hits)
    }

    fn chat_req() -> ChatRequest {
        ChatRequest {
            model: "m".into(),
            messages: vec![ChatMessage::user("hi")],
            tools: vec![],
            max_tokens: None,
        }
    }

    #[tokio::test]
    async fn retry_attempts_capped_at_three_and_delay_under_ten_seconds() {
        // Issue #166: five retries with 1/2/4/8/16 s backoff burned
        // ~28 s of the 120 s turn budget on every failing request.
        // With the default delays the whole failing request must now
        // finish in well under 10 s of sleep (1+2+4 s nominal).
        use std::sync::atomic::Ordering;
        use std::time::Instant;
        let (addr, hits) = always_429_server(None).await;
        let sink = Arc::new(crate::testutil::CollectSink::default());
        let c = OpenAiClient::new(format!("http://{addr}/v1"), None, sink);
        let started = Instant::now();
        let err = c.chat(chat_req()).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(err.to_string().contains("HTTP 429"), "err: {err}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            4,
            "one attempt plus three retries"
        );
        assert!(
            elapsed.as_millis() >= 5_000,
            "sleeps of 1+2+4 s expected, elapsed: {elapsed:?}"
        );
        assert!(
            elapsed.as_millis() < 12_000,
            "failing request must end well under 10 s of sleep, elapsed: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn retry_after_beyond_delay_budget_gives_up_at_once() {
        // Issue #166: the server asks to wait 60 s, far more than
        // the 10 s per-request retry delay budget, so the request
        // must fail after the first attempt instead of sleeping.
        use std::sync::atomic::Ordering;
        use std::time::Instant;
        let (addr, hits) = always_429_server(Some("60")).await;
        let sink = Arc::new(crate::testutil::CollectSink::default());
        let c = OpenAiClient::new(format!("http://{addr}/v1"), None, sink);
        let started = Instant::now();
        let err = c.chat(chat_req()).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(err.to_string().contains("not retried"), "err: {err}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "a 60 s Retry-After must not be waited out"
        );
        assert!(
            elapsed.as_millis() < 5_000,
            "gave up at once, elapsed: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn retry_after_equal_to_delay_budget_is_retried() {
        // Issue #166, mutant kill for client.rs:741 (`>` -> `>=`):
        // a 10 s Retry-After is exactly the 10 s per-request retry
        // delay budget, so it must still be waited out and retried,
        // not rejected at once. The `>=` mutant gives up here. The
        // 10 s sleep is the point: elapsed proves the hint was
        // honoured instead of skipped.
        use std::sync::atomic::Ordering;
        use std::time::Instant;
        let (addr, hits) = once_429_then_success_server("10").await;
        let sink = Arc::new(crate::testutil::CollectSink::default());
        let c = OpenAiClient::new(format!("http://{addr}/v1"), None, sink);
        let started = Instant::now();
        let r = c.chat(chat_req()).await;
        let elapsed = started.elapsed();
        let r = r.unwrap_or_else(|e| panic!("hint at the delay budget must be retried: {e}"));
        assert_eq!(r.message.text_ref(), Some("fixed"));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "one 429, then a retry that succeeds"
        );
        assert!(
            elapsed.as_millis() >= 9_000,
            "the 10 s hint must be slept, elapsed: {elapsed:?}"
        );
        assert!(elapsed.as_millis() < 15_000, "elapsed: {elapsed:?}");
    }

    /// C3: the 429 counter only changed its lock call, but the
    /// function-return mutants in `recent_429_count` and `note_429`
    /// were missed: no test observed the count moving. Noting a 429
    /// must raise the count, and the count starts at zero.
    #[test]
    fn c3_recent_429_count_tracks_noted_429s() {
        let client = OpenAiClient::new(
            "https://api.openai.com/v1",
            Some("test-key".into()),
            Arc::new(NullSink),
        );
        assert_eq!(client.recent_429_count(), 0);
        client.note_429();
        assert_eq!(client.recent_429_count(), 1);
        client.note_429();
        assert_eq!(client.recent_429_count(), 2);
    }

    /// C3: the pacer-header update only changed its lock call, but
    /// the `update_pacer_from_headers -> ()` mutant was missed. A
    /// `x-ratelimit-limit-requests: 1` header must drop the ceiling
    /// to 1 rpm, so the second acquire waits out the token refill
    /// instead of returning at once.
    #[test]
    fn c3_pacer_header_update_lowers_ceiling() {
        let client = OpenAiClient::new(
            "https://api.openai.com/v1",
            Some("test-key".into()),
            Arc::new(NullSink),
        );
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-ratelimit-limit-requests", "1".parse().unwrap());
        client.update_pacer_from_headers(&headers);
        let mut pacer = lock_or_recover(&client.pacer, "pacer");
        let pacer = pacer.as_mut().expect("openai url has a pacer");
        assert!(pacer.acquire() < Duration::from_secs(1));
        assert!(pacer.acquire() >= Duration::from_secs(30));
    }

    #[test]
    fn provider_name_for_url_returns_exact_host() {
        // PR #271 mutant kills (client.rs:224): the `-> String` mutant
        // returning String::new() and the one returning "xyzzy" both die
        // on these exact-value asserts.
        assert_eq!(
            provider_name_for_url("https://openrouter.ai/api/v1"),
            "openrouter.ai"
        );
        assert_eq!(
            provider_name_for_url("https://API.EXAMPLE.COM:8443/v1"),
            "api.example.com:8443"
        );
        assert_eq!(
            // Test fixture: fake userinfo on a non-existent domain, not a secret.
            provider_name_for_url("https://user:pass@api.example.com/v1"), // trufflehog:ignore
            "api.example.com"
        );
    }

    #[test]
    fn provider_name_for_url_local_on_either_condition() {
        // PR #271 mutant kill: the `||` -> `&&` mutant dies because each
        // URL here satisfies exactly one of the two conditions, so only
        // `||` returns "local" for all of them.
        // Ollama name, not a local URL.
        assert_eq!(provider_name_for_url("http://ollama:11434"), "local");
        // Local URL, no ollama name.
        assert_eq!(provider_name_for_url("http://localhost:11434"), "local");
        assert_eq!(provider_name_for_url("http://127.0.0.1:8080/v1"), "local");
    }

    #[test]
    fn provider_name_for_url_evil_lookalike_hosts_are_not_local() {
        // #343: substring matching treated these public hosts as local.
        assert_eq!(
            provider_name_for_url("https://localhost.evil.com/v1"),
            "localhost.evil.com"
        );
        assert_eq!(
            provider_name_for_url("https://ollama.example.com/api"),
            "ollama.example.com"
        );
        assert_eq!(
            provider_name_for_url("https://127.0.0.1.evil.com/v1"),
            "127.0.0.1.evil.com"
        );
    }

    #[test]
    fn provider_name_for_url_falls_back_to_provider_label() {
        assert_eq!(provider_name_for_url(""), "provider");
        assert_eq!(provider_name_for_url("https://"), "provider");
    }

    #[test]
    fn issue_342_build_http_propagates_invalid_root_cert_error() {
        // Issue #342: a PEM bundle that parses but holds no valid X.509
        // certificate used to make build_http silently fall back to
        // reqwest::Client::new(), discarding timeouts, no_proxy, the
        // user-agent and the extra roots. The build error must surface.
        let bad_pem = b"-----BEGIN CERTIFICATE-----\naGVsbG8=\n-----END CERTIFICATE-----\n";
        let timeouts = HttpTimeouts::for_url("https://example.com");
        let err = build_http_with_roots("https://example.com", &timeouts, true, Some(bad_pem))
            .expect_err("invalid extra root PEM must fail client construction");
        assert!(err.is_builder(), "expected a builder error, got: {err}");
    }

    #[test]
    fn issue_342_build_http_succeeds_without_extra_roots() {
        let timeouts = HttpTimeouts::for_url("https://example.com");
        assert!(build_http_with_roots("https://example.com", &timeouts, true, None).is_ok());
        assert!(build_http_with_roots("http://localhost:11434/v1", &timeouts, true, None).is_ok());
    }

    // Issue #698: reqwest's default redirect policy forwards custom
    // credential headers (x-api-key) to cross-host redirect targets.
    // The API client must refuse cross-origin redirects so a
    // malicious or compromised endpoint cannot capture the key, while
    // same-origin redirects keep working.
    #[tokio::test]
    async fn issue_698_cross_origin_redirect_does_not_carry_api_key() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Target on another port = another origin. Records any hit.
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(1);
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = target.accept().await {
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let _ = tx
                    .send(String::from_utf8_lossy(&buf[..n]).into_owned())
                    .await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await;
            }
        });
        // Redirector: answers 302 to the target origin.
        let redir = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = redir.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/v1/messages\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        let timeouts = HttpTimeouts::for_url(&format!("http://{redir_addr}"));
        let http =
            build_http_with_roots(&format!("http://{redir_addr}"), &timeouts, true, None).unwrap();
        let res = http
            .post(format!("http://{redir_addr}/v1/messages"))
            .header("x-api-key", "secret-key-698")
            .send()
            .await;
        assert!(
            res.is_err(),
            "cross-origin redirect must be refused, got: {res:?}"
        );
        match tokio::time::timeout(Duration::from_millis(300), rx.recv()).await {
            Err(_) | Ok(None) => {}
            Ok(Some(got)) => {
                panic!("redirect target received a request (key leak): {got}")
            }
        }
    }

    #[test]
    fn issue_698_effective_port_uses_scheme_defaults() {
        let http = reqwest::Url::parse("http://example.com/a").unwrap();
        assert_eq!(effective_port(&http), Some(80));
        let https = reqwest::Url::parse("https://example.com/a").unwrap();
        assert_eq!(effective_port(&https), Some(443));
        let explicit = reqwest::Url::parse("https://example.com:8443/a").unwrap();
        assert_eq!(effective_port(&explicit), Some(8443));
        let other = reqwest::Url::parse("ftp://example.com/a").unwrap();
        assert_eq!(effective_port(&other), None);
    }

    #[tokio::test]
    async fn issue_698_redirect_loop_is_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // Same-origin loop: every answer redirects to itself.
            for _ in 0..16 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 65536];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 302 Found
Location: /v1/loop
Content-Length: 0
Connection: close

",
                    )
                    .await;
            }
        });
        let timeouts = HttpTimeouts::for_url(&format!("http://{addr}"));
        let http = build_http_with_roots(&format!("http://{addr}"), &timeouts, true, None).unwrap();
        let res = http
            .get(format!("http://{addr}/v1/loop"))
            .header("x-api-key", "secret-key-698")
            .send()
            .await;
        assert!(res.is_err(), "redirect loop must be refused: {res:?}");
    }

    #[tokio::test]
    async fn issue_698_same_origin_redirect_is_followed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(1);
        tokio::spawn(async move {
            // First request: redirect within the same origin.
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 302 Found\r\nLocation: /v1/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            // Second request: record it and answer 200.
            let (mut sock, _) = listener.accept().await.unwrap();
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let _ = tx
                .send(String::from_utf8_lossy(&buf[..n]).into_owned())
                .await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await;
        });
        let timeouts = HttpTimeouts::for_url(&format!("http://{addr}"));
        let http = build_http_with_roots(&format!("http://{addr}"), &timeouts, true, None).unwrap();
        let resp = http
            .get(format!("http://{addr}/v1/start"))
            .header("x-api-key", "secret-key-698")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let second = rx.recv().await.unwrap();
        assert!(
            second.contains("/v1/final"),
            "same-origin redirect target not hit: {second}"
        );
        assert!(
            second
                .to_ascii_lowercase()
                .contains("x-api-key: secret-key-698"),
            "same-origin redirect should keep the header: {second}"
        );
    }
}

const ANTHROPIC_VERSION: &str = "2023-06-01";

const ANTHROPIC_CACHE_BETA: &str = "prompt-caching-2024-07-31";

const ANTHROPIC_DEFAULT_MAX_TOKENS: u32 = 4096;

pub fn is_anthropic_url(base_url: &str) -> bool {
    // Route on the parsed host and path, not on a substring: a
    // substring match accepts spoofed hosts such as
    // anthropic.com.evil.com, and misses the compatible Anthropic
    // endpoints the registry advertises (api.z.ai/api/anthropic,
    // api.moonshot.ai/anthropic, api.deepseek.com/anthropic), whose
    // host is not anthropic.com (issue #335).
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "api.anthropic.com" || host.ends_with(".anthropic.com") {
        return true;
    }
    url.path_segments()
        .map(|mut segments| {
            segments
                .rfind(|s| !s.is_empty())
                .map(|last| last.eq_ignore_ascii_case("anthropic"))
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

fn cache_control() -> Value {
    serde_json::json!({"type": "ephemeral"})
}

pub struct AnthropicClient {
    pub base_url: String,
    api_key: Option<String>,

    pub sink: Arc<dyn EventSink>,

    pub base_retry_delay_ms: u64,

    pub max_retry_delay_ms: u64,

    pub max_total_wait_ms: u64,
    timeouts: HttpTimeouts,
    http: reqwest::Client,
}

impl AnthropicClient {
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        sink: Arc<dyn EventSink>,
    ) -> Self {
        let base_url = base_url.into();
        let timeouts = HttpTimeouts::for_url(&base_url);
        let http = match build_http(&base_url, &timeouts, false) {
            Ok(http) => http,
            Err(e) => panic!("failed to build HTTP client for {base_url}: {e}"),
        };
        Self {
            base_url,
            api_key: api_key.filter(|k| !k.is_empty()),
            sink,
            base_retry_delay_ms: 1000,
            max_retry_delay_ms: 60_000,
            max_total_wait_ms: DEFAULT_MAX_TOTAL_WAIT_MS,
            timeouts,
            http,
        }
    }

    pub fn set_timeouts(&mut self, timeouts: HttpTimeouts) {
        self.http = match build_http(&self.base_url, &timeouts, false) {
            Ok(http) => http,
            Err(e) => panic!("failed to rebuild HTTP client for {}: {e}", self.base_url),
        };
        self.timeouts = timeouts;
    }

    pub fn timeouts(&self) -> HttpTimeouts {
        self.timeouts
    }

    fn messages_url(&self) -> String {
        format!("{}/messages", self.base_url.trim_end_matches('/'))
    }
}

pub(crate) fn anthropic_system_blocks(system_text: &str) -> Vec<Value> {
    let (stable, volatile) = zen_core::split_stable_volatile(system_text);
    let mut blocks = Vec::with_capacity(2);
    if !stable.is_empty() {
        blocks.push(serde_json::json!({
            "type": "text",
            "text": stable,
            "cache_control": cache_control(),
        }));
    }
    if !volatile.is_empty() {
        blocks.push(serde_json::json!({"type": "text", "text": volatile}));
    }
    blocks
}

/// Append plain user text to the in-progress message list,
/// merging into the trailing user message when there is one so
/// roles strictly alternate (issue #333).
fn push_user_text(messages: &mut Vec<Value>, text: String) {
    if let Some(last) = messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some("user")
        && let Some(content) = last.get_mut("content")
    {
        match content {
            Value::String(s) => {
                if !text.is_empty() {
                    if !s.is_empty() {
                        s.push_str("\n\n");
                    }
                    s.push_str(&text);
                }
                return;
            }
            Value::Array(blocks) => {
                if !text.is_empty() {
                    blocks.push(serde_json::json!({"type": "text", "text": text}));
                }
                return;
            }
            _ => {}
        }
    }
    messages.push(serde_json::json!({"role": "user", "content": text}));
}

/// Append a tool_result block to the in-progress message list,
/// merging into the trailing user message when there is one so
/// several tool results share one user message (issue #333).
fn push_tool_result(messages: &mut Vec<Value>, block: Value) {
    if let Some(last) = messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some("user")
        && let Some(content) = last.get_mut("content")
    {
        match content {
            Value::Array(blocks) => {
                blocks.push(block);
                return;
            }
            Value::String(s) => {
                let text = std::mem::take(s);
                *content = Value::Array(vec![
                    serde_json::json!({"type": "text", "text": text}),
                    block,
                ]);
                return;
            }
            _ => {}
        }
    }
    messages.push(serde_json::json!({"role": "user", "content": [block]}));
}

pub(crate) fn anthropic_request_body(req: &ChatRequest) -> Value {
    let mut system_parts: Vec<String> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    for m in &req.messages {
        match m.role.as_str() {
            "system" => {
                let text = m.text();
                if !text.is_empty() {
                    system_parts.push(text);
                }
            }
            // The Messages API requires roles to alternate and the
            // first message to be from the user, so consecutive
            // same-role turns merge into one message (issue #333).
            "tool" => {
                let block = serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id.as_deref().unwrap_or(""),
                    "content": m.text(),
                });
                push_tool_result(&mut messages, block);
            }
            "assistant" => {
                let mut blocks: Vec<Value> = Vec::new();
                let text = m.text();
                if !text.is_empty() {
                    blocks.push(serde_json::json!({"type": "text", "text": text}));
                }
                for tc in m.tool_calls.iter().flatten() {
                    let input: Value = serde_json::from_str(&tc.function.arguments)
                        .unwrap_or(serde_json::json!({}));
                    blocks.push(serde_json::json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.function.name,
                        "input": input,
                    }));
                }
                // An assistant turn with no blocks would emit
                // "content": [], which the API rejects; drop it.
                if blocks.is_empty() {
                    continue;
                }
                if let Some(last) = messages.last_mut()
                    && last.get("role").and_then(Value::as_str) == Some("assistant")
                    && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
                {
                    content.extend(blocks);
                    continue;
                }
                // A leading assistant turn has no preceding user turn
                // to answer; drop it so messages start with the user.
                if messages.is_empty() {
                    continue;
                }
                messages.push(serde_json::json!({"role": "assistant", "content": blocks}));
            }
            _ => {
                push_user_text(&mut messages, m.text());
            }
        }
    }

    let tools: Vec<Value> = req
        .tools
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let mut tool = serde_json::json!({
                "name": t.function.name,
                "description": t.function.description,
                "input_schema": t.function.parameters,
            });
            if i + 1 == req.tools.len() {
                tool["cache_control"] = cache_control();
            }
            tool
        })
        .collect();
    let mut body = serde_json::json!({
        "model": req.model,
        "max_tokens": req.max_tokens.unwrap_or(ANTHROPIC_DEFAULT_MAX_TOKENS),
        "messages": messages,
    });
    if !system_parts.is_empty() {
        let blocks = anthropic_system_blocks(&system_parts.join("\n\n"));
        if !blocks.is_empty() {
            body["system"] = Value::Array(blocks);
        }
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    body
}

/// Whether a response body is a structured Anthropic error
/// payload: a JSON object whose top-level `type` is `"error"` with
/// a non-null `error` field. A raw substring match is wrong here:
/// a successful completion can mention `"type":"error"` inside a
/// tool_use input (or any nested object), which must not turn the
/// completion into an error (issue #334).
fn is_anthropic_error_payload(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .map(|v| {
            v.get("type").and_then(Value::as_str) == Some("error")
                && v.get("error").map(|e| !e.is_null()).unwrap_or(false)
        })
        .unwrap_or(false)
}

pub(crate) fn parse_anthropic_response(body: &str) -> anyhow::Result<ChatResponse> {
    // Parse only the first JSON value and ignore whatever follows it,
    // stripping a leading BOM first, as `parse_completion` does
    // (issue #338; BOM strip and trailing tolerance come from bug
    // hunt B P2-1 on the OpenAI path, observed 2026-11-10).
    let mut values = serde_json::Deserializer::from_str(strip_bom(body)).into_iter::<Value>();
    let v: Value = match values.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            return Err(anyhow::anyhow!(
                "invalid anthropic response: {} (body: {})",
                e,
                first_chars(body, ERROR_BODY_CHARS)
            ));
        }
        None => {
            return Err(anyhow::anyhow!(
                "invalid anthropic response: empty body (body: {})",
                first_chars(body, ERROR_BODY_CHARS)
            ));
        }
    };
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| err.to_string());
        anyhow::bail!("anthropic error: {}", first_chars(&msg, ERROR_BODY_CHARS));
    }
    let mut text_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    for block in v
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    text_parts.push(t.to_string());
                }
            }
            Some("tool_use") => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let input = block.get("input").cloned().unwrap_or(Value::Null);
                tool_calls.push(ToolCall {
                    id,
                    call_type: "function".into(),
                    function: FunctionCall {
                        name,
                        arguments: serde_json::to_string(&input).unwrap_or_else(|_| "{}".into()),
                    },
                });
            }
            _ => {}
        }
    }
    let text = text_parts.join("");
    let content = if text.is_empty() && !tool_calls.is_empty() {
        None
    } else {
        Some(text)
    };
    let usage = v.get("usage");
    let u = |k: &str| {
        usage
            .and_then(|u| u.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    Ok(ChatResponse {
        message: ChatMessage::assistant(
            content,
            if tool_calls.is_empty() {
                None
            } else {
                Some(tool_calls)
            },
        ),
        usage: Usage {
            prompt_tokens: u("input_tokens"),
            completion_tokens: u("output_tokens"),
            total_tokens: u("input_tokens").saturating_add(u("output_tokens")),
            cache_read_input_tokens: u("cache_read_input_tokens"),
            cache_creation_input_tokens: u("cache_creation_input_tokens"),
        },
        finish_reason: v
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// Classify an Anthropic HTTP error the way the OpenAI client does
/// (issue #341): route through safety::classify_error so 402 becomes
/// QuotaExhausted with the shared quota wording instead of a raw
/// HTTP 402 error, and 429/5xx stay retryable. HTTP 408 is transient
/// by definition, so it retries here even though the shared classifier
/// still calls it Fatal (separate issue #357).
///
/// Returns (retryable, err_text); quota errors never retry.
fn classify_anthropic_http_error(
    code: u16,
    body: &str,
    detail: String,
    rid: Option<&str>,
    provider: &str,
) -> (bool, String) {
    let class = safety::classify_error(Some(code), body);
    let text = with_request_id(format!("HTTP {code}: {detail}"), rid);
    if class == ErrorClass::QuotaExhausted {
        return (false, safety::quota_exhausted_error(provider, &text));
    }
    let retryable = code == 408 || class.is_retryable();
    (retryable, text)
}

#[async_trait]
impl LlmBackend for AnthropicClient {
    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        let url = self.messages_url();
        let body = anthropic_request_body(&req);
        let mut attempt: u32 = 0;
        let mut waited_ms: u64 = 0;
        let mut slept_ms: u64 = 0;
        loop {
            attempt += 1;
            let mut rb = self.http.post(&url).json(&body);
            rb = rb.header("anthropic-version", ANTHROPIC_VERSION);
            rb = rb.header("anthropic-beta", ANTHROPIC_CACHE_BETA);
            if let Some(key) = &self.api_key {
                rb = rb.header("x-api-key", key);
            }
            let started = Instant::now();
            let res = rb.send().await;
            let mut timed_out_ms: u64 = 0;
            let mut timeout_text = |e: &reqwest::Error| -> String {
                let elapsed = started.elapsed();
                if e.is_timeout() {
                    timed_out_ms = elapsed.as_millis() as u64;
                    self.timeouts.describe(elapsed)
                } else {
                    format!("network error: {e}")
                }
            };
            let mut server_hint_ms: Option<u64> = None;
            let (retryable, long, status, err_text): (bool, bool, Option<u16>, String) = match res {
                Ok(resp) => 'resp: {
                    let code = resp.status().as_u16();
                    let headers = resp.headers().clone();
                    let resp_body = match resp.text().await {
                        Ok(b) => b,
                        Err(e) => break 'resp (true, false, Some(code), timeout_text(&e)),
                    };
                    let rid = request_id(&headers, &resp_body);
                    // Honour the server's Retry-After like the
                    // OpenAI client does (issue #166): this loop
                    // used to ignore it and sleep blind backoff.
                    let retry_after = headers
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    server_hint_ms = server_retry_hint_ms(retry_after.as_deref(), &resp_body);
                    if is_anthropic_error_payload(&resp_body) {
                        let msg = parse_anthropic_response(&resp_body)
                            .err()
                            .map(|e| e.to_string())
                            .unwrap_or_else(|| first_chars(&resp_body, ERROR_BODY_CHARS));
                        let (retryable, err_text) = classify_anthropic_http_error(
                            code,
                            &resp_body,
                            msg,
                            rid.as_deref(),
                            &provider_name_for_url(&self.base_url),
                        );
                        (retryable, retryable, Some(code), err_text)
                    } else if (200..300).contains(&code) {
                        // Mirror the OpenAI path (issue #336): an empty
                        // 200 with no tool call, or a provider-reported
                        // `stop_reason: "error"`, is transient, not a
                        // successful empty turn. The loop tail below caps
                        // retries at MAX_ATTEMPTS and applies the retry
                        // budgets, as for any other retryable failure.
                        match transient_anthropic_completion(&resp_body) {
                            Some(why) => (
                                true,
                                false,
                                Some(code),
                                with_request_id(why, rid.as_deref()),
                            ),
                            None => match parse_anthropic_response(&resp_body) {
                                Ok(parsed) => return Ok(parsed),
                                Err(e) => (
                                    false,
                                    false,
                                    Some(code),
                                    with_request_id(
                                        format!("bad anthropic body: {e}"),
                                        rid.as_deref(),
                                    ),
                                ),
                            },
                        }
                    } else {
                        let (retryable, err_text) = classify_anthropic_http_error(
                            code,
                            &resp_body,
                            first_chars(&resp_body, ERROR_BODY_CHARS),
                            rid.as_deref(),
                            &provider_name_for_url(&self.base_url),
                        );
                        (retryable, retryable, Some(code), err_text)
                    }
                }
                Err(e) => (true, false, None, timeout_text(&e)),
            };
            // The retry budget bounds the whole effort, not just the
            // sleeps between attempts: the wall time an attempt spent
            // waiting for a (possibly slow) error response counts
            // too. Before this fix only reqwest timeouts accrued, so
            // HTTP error response time was invisible to the budget
            // and retry.maxWaitSecs was not a real bound (bug hunt
            // B P2-7; the same loop shape exists in both clients).
            waited_ms =
                waited_ms.saturating_add(timed_out_ms.max(started.elapsed().as_millis() as u64));

            if !retryable {
                return Err(anyhow::anyhow!(err_text));
            }

            let _ = long;
            let attempt_cap = MAX_ATTEMPTS;
            let budget_left = self.max_total_wait_ms.saturating_sub(waited_ms);
            if budget_left == 0 {
                return Err(anyhow::anyhow!(
                    "{} (gave up after {} attempts: retry wait budget of {} s spent; settings retry.maxWaitSecs)",
                    err_text,
                    attempt,
                    self.max_total_wait_ms / 1000
                ));
            }
            // Same per-request retry-delay budget as the OpenAI
            // client (issue #166): at most 10 s of sleep per
            // request, and a server wait longer than what is left
            // ends the request at once.
            let delay_budget_left = MAX_RETRY_DELAY_TOTAL_MS.saturating_sub(slept_ms);
            if let Some(hint) = server_hint_ms.filter(|h| *h > budget_left) {
                return Err(anyhow::anyhow!(
                    "{} (not retried: the server asked to wait {} s, more than the {} s left of the retry budget; settings retry.maxWaitSecs)",
                    err_text,
                    hint.div_ceil(1000),
                    budget_left / 1000
                ));
            }
            if let Some(hint) = server_hint_ms.filter(|h| *h > delay_budget_left) {
                return Err(anyhow::anyhow!(
                    "{} (not retried: the server asked to wait {} s, more than the {} s left of the per-request retry delay budget of {} s; issue #166)",
                    err_text,
                    hint.div_ceil(1000),
                    delay_budget_left / 1000,
                    MAX_RETRY_DELAY_TOTAL_MS / 1000
                ));
            }
            if delay_budget_left == 0 {
                return Err(anyhow::anyhow!(
                    "{} (gave up after {} attempts: retry delay budget of {} s spent; issue #166)",
                    err_text,
                    attempt,
                    MAX_RETRY_DELAY_TOTAL_MS / 1000
                ));
            }
            // The specific give-up reasons above come first so the
            // error says which bound was hit when they run out
            // together (same order as the OpenAI client).
            if attempt >= attempt_cap {
                return Err(anyhow::anyhow!(err_text));
            }
            let delay_ms = safety::backoff_with_jitter(
                attempt.min(16),
                self.base_retry_delay_ms,
                self.max_retry_delay_ms,
                safety::jitter_now_nanos(),
            )
            .min(self.max_retry_delay_ms.max(self.base_retry_delay_ms))
            .max(server_hint_ms.unwrap_or(0))
            .min(budget_left)
            .min(delay_budget_left);
            self.sink.emit(AgentEvent::ApiRetry {
                attempt,
                max_retries: attempt_cap - 1,
                retry_delay_ms: delay_ms,
                error_status: status,
                error: err_text.clone(),
            });
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            waited_ms = waited_ms.saturating_add(delay_ms);
            slept_ms = slept_ms.saturating_add(delay_ms);
        }
    }
}

pub fn make_backend(
    base_url: impl Into<String>,
    api_key: Option<String>,
    sink: Arc<dyn EventSink>,
    max_total_wait_ms: u64,
) -> Arc<dyn LlmBackend> {
    let base_url = base_url.into();
    let timeouts = HttpTimeouts::for_url(&base_url);
    make_backend_with(base_url, api_key, sink, max_total_wait_ms, timeouts)
}

pub fn make_backend_with(
    base_url: impl Into<String>,
    api_key: Option<String>,
    sink: Arc<dyn EventSink>,
    max_total_wait_ms: u64,
    timeouts: HttpTimeouts,
) -> Arc<dyn LlmBackend> {
    let base_url = base_url.into();
    if is_anthropic_url(&base_url) {
        let mut c = AnthropicClient::new(base_url, api_key, sink);
        c.max_total_wait_ms = max_total_wait_ms;
        if c.timeouts != timeouts {
            c.set_timeouts(timeouts);
        }
        Arc::new(c)
    } else {
        let mut c = OpenAiClient::new(base_url, api_key, sink);
        c.max_total_wait_ms = max_total_wait_ms;
        if c.timeouts != timeouts {
            c.set_timeouts(timeouts);
        }
        Arc::new(c)
    }
}

#[cfg(test)]
mod anthropic_tests {
    use super::*;

    fn req() -> ChatRequest {
        ChatRequest {
            model: "claude-sonnet-4-5".to_string(),
            messages: vec![
                ChatMessage::system("You are helpful."),
                ChatMessage::user("hi"),
            ],
            tools: vec![],
            max_tokens: Some(500),
        }
    }

    #[test]
    fn is_anthropic_url_detection() {
        assert!(is_anthropic_url("https://api.anthropic.com"));
        assert!(is_anthropic_url("https://api.anthropic.com/v1"));
        assert!(!is_anthropic_url("https://openrouter.ai/api/v1"));
        assert!(!is_anthropic_url("https://api.openai.com/v1"));
        assert!(!is_anthropic_url("http://localhost:11434/v1"));
    }

    #[test]
    fn is_anthropic_url_matches_compatible_anthropic_endpoints() {
        // Issue #335: registry Anthropic endpoints whose host is not
        // anthropic.com must still route to AnthropicClient.
        assert!(is_anthropic_url("https://api.z.ai/api/anthropic"));
        assert!(is_anthropic_url("https://api.moonshot.ai/anthropic"));
        assert!(is_anthropic_url("https://api.deepseek.com/anthropic"));
        assert!(is_anthropic_url("https://api.deepseek.com/anthropic/"));
        // Any subdomain of anthropic.com routes to AnthropicClient,
        // not just the exact api host: this kills the || -> && mutant
        // on the host check (issue #335).
        assert!(is_anthropic_url("https://api.anthropic.com/v1"));
        assert!(is_anthropic_url("https://eu.anthropic.com/v1"));
    }

    #[test]
    fn is_anthropic_url_rejects_spoofed_hosts() {
        // Issue #335: substring matching accepted these as Anthropic.
        assert!(!is_anthropic_url("https://anthropic.com.evil.com/v1"));
        assert!(!is_anthropic_url("https://api.anthropic.com.evil.com/v1"));
        assert!(!is_anthropic_url("https://notanthropic.com/v1"));
        assert!(!is_anthropic_url("not a url"));
        assert!(!is_anthropic_url(""));
    }

    #[test]
    fn make_backend_routes_by_url() {
        let sink: Arc<dyn EventSink> = Arc::new(NullSink);

        let _ = make_backend("https://api.anthropic.com", None, sink.clone(), 1000);
        let _ = make_backend("https://openrouter.ai/api/v1", None, sink.clone(), 1000);
        let _ = make_backend("http://localhost:11434/v1", None, sink, 1000);
    }

    #[test]
    fn anthropic_client_messages_url() {
        let sink: Arc<dyn EventSink> = Arc::new(NullSink);
        let c = AnthropicClient::new("https://api.anthropic.com/", None, sink);
        assert_eq!(c.messages_url(), "https://api.anthropic.com/messages");
    }

    #[test]
    fn system_blocks_single_stable_block_gets_breakpoint() {
        let blocks = anthropic_system_blocks("You are helpful.");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "You are helpful.");
        assert_eq!(blocks[0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn system_blocks_split_stable_and_volatile() {
        let prompt = format!(
            "stable role prompt{}volatile: 2026-10-17",
            zen_core::CACHE_VOLATILE_MARKER
        );
        let blocks = anthropic_system_blocks(&prompt);
        assert_eq!(blocks.len(), 2);

        assert_eq!(blocks[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(blocks[0]["text"], "stable role prompt");
        assert!(blocks[1].get("cache_control").is_none());
        assert_eq!(blocks[1]["text"], "volatile: 2026-10-17");
    }

    #[test]
    fn request_body_uses_system_blocks_with_breakpoint() {
        let body = anthropic_request_body(&req());
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["max_tokens"], 500);
        let system = body["system"].as_array().unwrap();
        assert_eq!(system.len(), 1);
        assert_eq!(system[0]["text"], "You are helpful.");
        assert_eq!(system[0]["cache_control"]["type"], "ephemeral");
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");

        assert!(body.get("tools").is_none());
    }

    #[test]
    fn request_body_last_tool_gets_cache_breakpoint() {
        let mut r = req();
        r.tools = vec![
            ToolDefinition {
                tool_type: "function".to_string(),
                function: FunctionDefinition {
                    name: "Read".to_string(),
                    description: "Read a file".to_string(),
                    parameters: serde_json::json!({"type": "object"}),
                },
            },
            ToolDefinition {
                tool_type: "function".to_string(),
                function: FunctionDefinition {
                    name: "Bash".to_string(),
                    description: "Run a command".to_string(),
                    parameters: serde_json::json!({"type": "object"}),
                },
            },
        ];
        let body = anthropic_request_body(&r);
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);

        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(tools[1]["cache_control"]["type"], "ephemeral");
        assert_eq!(tools[1]["name"], "Bash");
    }

    #[test]
    fn request_body_is_deterministic_across_builds() {
        let mut r = req();
        r.messages.push(ChatMessage::system(format!(
            "role{}env",
            zen_core::CACHE_VOLATILE_MARKER
        )));
        r.tools = vec![ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "Read".to_string(),
                description: "Read a file".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {"p": {"type": "string"}}}),
            },
        }];
        let a = serde_json::to_string(&anthropic_request_body(&r)).unwrap();
        let b = serde_json::to_string(&anthropic_request_body(&r)).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn request_body_merges_consecutive_tool_results() {
        // Issue #333: one user message per tool result breaks the
        // Messages API alternation rule (400: roles must alternate).
        let mut r = req();
        r.messages.push(ChatMessage::assistant(
            Some("checking".to_string()),
            Some(vec![
                ToolCall {
                    id: "toolu_1".to_string(),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "Read".to_string(),
                        arguments: "{}".to_string(),
                    },
                },
                ToolCall {
                    id: "toolu_2".to_string(),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "Bash".to_string(),
                        arguments: "{}".to_string(),
                    },
                },
            ]),
        ));
        r.messages
            .push(ChatMessage::tool("toolu_1", "first result"));
        r.messages
            .push(ChatMessage::tool("toolu_2", "second result"));
        let body = anthropic_request_body(&r);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[2]["role"], "user");
        let blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "tool_result");
        assert_eq!(blocks[0]["tool_use_id"], "toolu_1");
        assert_eq!(blocks[1]["type"], "tool_result");
        assert_eq!(blocks[1]["tool_use_id"], "toolu_2");
    }

    #[test]
    fn request_body_tool_use_input_defaults_to_empty_object() {
        // Issue #340: empty or invalid tool arguments became JSON null,
        // which the Messages API rejects (input must be an object).
        let mut r = req();
        r.messages.push(ChatMessage::assistant(
            Some("checking".to_string()),
            Some(vec![
                ToolCall {
                    id: "toolu_empty".to_string(),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "Read".to_string(),
                        arguments: "".to_string(),
                    },
                },
                ToolCall {
                    id: "toolu_invalid".to_string(),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "Bash".to_string(),
                        arguments: "not json".to_string(),
                    },
                },
            ]),
        ));
        let body = anthropic_request_body(&r);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        let blocks = msgs[1]["content"].as_array().unwrap();
        let uses: Vec<&Value> = blocks.iter().filter(|b| b["type"] == "tool_use").collect();
        assert_eq!(uses.len(), 2);
        assert_eq!(uses[0]["id"], "toolu_empty");
        assert_eq!(uses[0]["input"], serde_json::json!({}));
        assert_eq!(uses[1]["id"], "toolu_invalid");
        assert_eq!(uses[1]["input"], serde_json::json!({}));
    }

    #[test]
    fn request_body_drops_empty_and_leading_assistant_turns() {
        // Issue #333: an assistant turn with no blocks emits
        // "content": [], and a leading assistant turn breaks the
        // must-start-with-user rule.
        let mut r = req();
        r.messages
            .insert(1, ChatMessage::assistant(Some("orphan".to_string()), None));
        r.messages.push(ChatMessage::assistant(None, None));
        r.messages
            .push(ChatMessage::assistant(Some(String::new()), None));
        let body = anthropic_request_body(&r);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"], "hi");
    }

    #[test]
    fn request_body_merges_consecutive_same_role_turns() {
        // Issue #333: consecutive user (or assistant) turns must
        // merge into one message so roles strictly alternate.
        let mut r = req();
        r.messages.push(ChatMessage::user("again"));
        r.messages
            .push(ChatMessage::assistant(Some("first".to_string()), None));
        r.messages
            .push(ChatMessage::assistant(Some("second".to_string()), None));
        let body = anthropic_request_body(&r);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"], "hi\n\nagain");
        assert_eq!(msgs[1]["role"], "assistant");
        let blocks = msgs[1]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["text"], "first");
        assert_eq!(blocks[1]["text"], "second");
    }

    #[test]
    fn request_body_merges_tool_result_into_plain_user_text() {
        // Issue #333: a tool result arriving after a plain user turn
        // (String content) must convert that message to blocks
        // [text, tool_result] instead of starting a second user
        // message, or roles stop alternating. Kills the mutant that
        // deletes the Value::String arm of push_tool_result.
        let mut r = req();
        r.messages.push(ChatMessage::tool("toolu_1", "result text"));
        let body = anthropic_request_body(&r);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
        let blocks = msgs[0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "hi");
        assert_eq!(blocks[1]["type"], "tool_result");
        assert_eq!(blocks[1]["tool_use_id"], "toolu_1");
    }

    #[test]
    fn request_body_appends_user_text_after_tool_results() {
        // Issue #333: user text after tool results must append as a
        // text block to the same user message (Array content), not
        // start a new user message. Kills the mutants that delete
        // the Value::Array arm of push_user_text and that flip its
        // !text.is_empty() guard.
        let mut r = req();
        r.messages.push(ChatMessage::assistant(
            Some("checking".to_string()),
            Some(vec![ToolCall {
                id: "toolu_1".to_string(),
                call_type: "function".to_string(),
                function: FunctionCall {
                    name: "Read".to_string(),
                    arguments: "{}".to_string(),
                },
            }]),
        ));
        r.messages
            .push(ChatMessage::tool("toolu_1", "first result"));
        r.messages.push(ChatMessage::user("follow-up"));
        let body = anthropic_request_body(&r);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[2]["role"], "user");
        let blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "tool_result");
        assert_eq!(blocks[0]["tool_use_id"], "toolu_1");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "follow-up");
    }

    #[test]
    fn request_body_translates_tool_calls_and_results() {
        let mut r = req();
        r.messages.push(ChatMessage::assistant(
            Some("let me check".to_string()),
            Some(vec![ToolCall {
                id: "toolu_1".to_string(),
                call_type: "function".to_string(),
                function: FunctionCall {
                    name: "Read".to_string(),
                    arguments: r#"{"path":"a.rs"}"#.to_string(),
                },
            }]),
        ));
        r.messages
            .push(ChatMessage::tool("toolu_1", "file contents"));
        r.tools = vec![ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "Read".to_string(),
                description: "Read a file".to_string(),
                parameters: serde_json::json!({"type": "object"}),
            },
        }];
        let body = anthropic_request_body(&r);
        let msgs = body["messages"].as_array().unwrap();

        assert_eq!(msgs.len(), 3);
        let blocks = msgs[1]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["id"], "toolu_1");
        assert_eq!(blocks[1]["name"], "Read");
        assert_eq!(blocks[1]["input"]["path"], "a.rs");
        let result_blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(result_blocks[0]["type"], "tool_result");
        assert_eq!(result_blocks[0]["tool_use_id"], "toolu_1");

        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "Read");
        assert!(tools[0].get("input_schema").is_some());
    }

    #[test]
    fn parse_response_text_and_tool_use() {
        let body = r#"{
            "id": "msg_1", "type": "message", "role": "assistant",
            "content": [
                {"type": "text", "text": "checking "},
                {"type": "tool_use", "id": "toolu_9", "name": "Bash", "input": {"command": "ls"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 120, "output_tokens": 30}
        }"#;
        let resp = parse_anthropic_response(body).unwrap();
        assert_eq!(resp.message.text_ref(), Some("checking "));
        let calls = resp.message.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "toolu_9");
        assert_eq!(calls[0].function.name, "Bash");
        assert!(calls[0].function.arguments.contains("ls"));
        assert_eq!(resp.usage.prompt_tokens, 120);
        assert_eq!(resp.usage.completion_tokens, 30);
        assert_eq!(resp.usage.total_tokens, 150);
        assert_eq!(resp.usage.cache_read_input_tokens, 0);
        assert_eq!(resp.usage.cache_creation_input_tokens, 0);
        assert_eq!(resp.finish_reason.as_deref(), Some("tool_use"));
    }

    #[test]
    fn parse_response_reads_cache_tokens() {
        let body = r#"{
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 10000,
                "output_tokens": 5,
                "cache_read_input_tokens": 9500,
                "cache_creation_input_tokens": 500
            }
        }"#;
        let resp = parse_anthropic_response(body).unwrap();
        assert_eq!(resp.usage.prompt_tokens, 10000);
        assert_eq!(resp.usage.cache_read_input_tokens, 9500);
        assert_eq!(resp.usage.cache_creation_input_tokens, 500);
        assert_eq!(resp.usage.total_tokens, 10005);

        assert!(
            (zen_core::cache_hit_rate(
                resp.usage.cache_read_input_tokens,
                resp.usage.prompt_tokens
            ) - 0.95)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn parse_response_text_only() {
        let body = r#"{
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }"#;
        let resp = parse_anthropic_response(body).unwrap();
        assert_eq!(resp.message.text_ref(), Some("done"));
        assert!(resp.message.tool_calls.is_none());
    }

    #[test]
    fn is_anthropic_error_payload_matches_structured_errors_only() {
        // Issue #334: only a top-level type/error pair counts.
        assert!(is_anthropic_error_payload(
            r#"{"type":"error","error":{"type":"authentication_error","message":"bad key"}}"#
        ));
        assert!(is_anthropic_error_payload(
            r#"{"type": "error", "error": {"type": "rate_limit_error", "message": "slow"}}"#
        ));
        // A success whose nested object mentions "type":"error".
        assert!(!is_anthropic_error_payload(
            r#"{"type":"message","content":[{"type":"tool_use","id":"toolu_1","name":"Explain","input":{"type":"error"}}]}"#
        ));
        // type "error" without an error object is not an error payload.
        assert!(!is_anthropic_error_payload(r#"{"type":"error"}"#));
        assert!(!is_anthropic_error_payload(r#"{"type":"message"}"#));
        assert!(!is_anthropic_error_payload("not json"));
    }

    #[test]
    fn parse_response_error_object_fails() {
        let body =
            r#"{"type": "error", "error": {"type": "authentication_error", "message": "bad key"}}"#;
        assert!(parse_anthropic_response(body).is_err());
    }

    #[test]
    fn parse_response_malformed_json_fails() {
        assert!(parse_anthropic_response("not json").is_err());
    }

    #[test]
    fn parse_response_total_tokens_sums_input_and_output() {
        // Issue #337: Anthropic sends no total; report input + output.
        let body = r#"{
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 120, "output_tokens": 30}
        }"#;
        let resp = parse_anthropic_response(body).unwrap();
        assert_eq!(resp.usage.total_tokens, 150);
    }

    #[test]
    fn parse_response_total_tokens_saturates_on_overflow() {
        let body = r#"{
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 18446744073709551615, "output_tokens": 1}
        }"#;
        let resp = parse_anthropic_response(body).unwrap();
        assert_eq!(resp.usage.total_tokens, u64::MAX);
    }

    #[test]
    fn parse_response_tolerates_bom_and_trailing_content() {
        // Issue #338: same BOM/trailing tolerance as `parse_completion`
        // (bug hunt B P2-1; trailing second JSON observed 2026-11-10).
        let body = r#"{
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }"#;
        let resp = parse_anthropic_response(&format!("\u{feff}{body}")).unwrap();
        assert_eq!(resp.message.text_ref(), Some("done"));
        let trailing = format!("{body} {{\"second\": \"json\"}}");
        let resp = parse_anthropic_response(&trailing).unwrap();
        assert_eq!(resp.message.text_ref(), Some("done"));
        let blank_trailing = format!("{body}\n\ntrailing text\n");
        let resp = parse_anthropic_response(&blank_trailing).unwrap();
        assert_eq!(resp.message.text_ref(), Some("done"));
    }

    #[test]
    fn transient_anthropic_completion_classifies_empty_and_error_stop() {
        // Issue #336: an empty 200 and a provider `stop_reason:
        // "error"` are transient, not a successful empty turn.
        let empty = r#"{
            "content": [], "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 0}
        }"#;
        assert_eq!(
            transient_anthropic_completion(empty).as_deref(),
            Some("model returned an empty message")
        );
        let whitespace = r#"{
            "content": [{"type": "text", "text": "   "}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 1}
        }"#;
        assert!(transient_anthropic_completion(whitespace).is_some());
        let error_stop = r#"{
            "content": [{"type": "text", "text": "partial"}],
            "stop_reason": "error",
            "usage": {"input_tokens": 10, "output_tokens": 1}
        }"#;
        assert_eq!(
            transient_anthropic_completion(error_stop).as_deref(),
            Some("model returned stop_reason \"error\"")
        );
        let text = r#"{
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }"#;
        assert!(transient_anthropic_completion(text).is_none());
        let call = r#"{
            "content": [{"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {}}],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }"#;
        assert!(transient_anthropic_completion(call).is_none());
        assert!(transient_anthropic_completion("not json").is_none());
        // A body carrying a real `error` object is left to
        // `parse_anthropic_response`, even when its content is empty:
        // the error branch must check `!is_null`, not `is_null`.
        let error_obj = r#"{
            "content": [], "stop_reason": "end_turn",
            "error": {"type": "overloaded_error", "message": "Overloaded"},
            "usage": {"input_tokens": 10, "output_tokens": 0}
        }"#;
        assert!(transient_anthropic_completion(error_obj).is_none());
        let null_error = r#"{
            "content": [], "stop_reason": "end_turn",
            "error": null,
            "usage": {"input_tokens": 10, "output_tokens": 0}
        }"#;
        assert!(transient_anthropic_completion(null_error).is_some());
    }

    #[tokio::test]
    async fn mock_server_receives_cache_control_and_beta_header() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let resp_body = r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":100,"output_tokens":5,"cache_read_input_tokens":90,"cache_creation_input_tokens":10}}"#;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let mut got = Vec::new();
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                got.extend_from_slice(&buf[..n]);
                let txt = String::from_utf8_lossy(&got);
                if let Some(h) = txt.find("\r\n\r\n") {
                    let len = txt[..h]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if got.len() >= h + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let req_text = String::from_utf8_lossy(&got).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            req_text
        });

        let sink: Arc<dyn EventSink> = Arc::new(crate::testutil::CollectSink::default());
        let mut c = AnthropicClient::new(format!("http://{addr}"), None, sink);
        c.base_retry_delay_ms = 1;
        let r = c
            .chat(ChatRequest {
                model: "m".into(),
                messages: vec![ChatMessage::system("stable"), ChatMessage::user("hi")],
                tools: vec![ToolDefinition {
                    tool_type: "function".to_string(),
                    function: FunctionDefinition {
                        name: "Read".to_string(),
                        description: "Read a file".to_string(),
                        parameters: serde_json::json!({"type": "object"}),
                    },
                }],
                max_tokens: None,
            })
            .await
            .unwrap();
        assert_eq!(r.message.text_ref(), Some("ok"));
        assert_eq!(r.usage.cache_read_input_tokens, 90);
        assert_eq!(r.usage.cache_creation_input_tokens, 10);

        let req_text = server.await.unwrap();

        assert!(
            req_text.contains("prompt-caching-2024-07-31"),
            "missing beta header"
        );

        assert!(req_text.contains("POST /messages"));

        let body_start = req_text.find("\r\n\r\n").unwrap() + 4;
        let body: Value = serde_json::from_str(&req_text[body_start..]).unwrap();
        let system = body["system"].as_array().unwrap();
        assert_eq!(system[0]["cache_control"]["type"], "ephemeral");
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["cache_control"]["type"], "ephemeral");
    }

    #[tokio::test]
    async fn anthropic_success_mentioning_error_payload_is_not_an_error() {
        // Issue #334: the old raw substring match on the response
        // body turned a successful completion whose text mentions
        // an error payload into "HTTP 200: <first 300 chars>".
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // The tool_use input {"type": "error"} puts the literal
        // substring "type":"error" in the raw body even though the
        // response is a successful completion, not an error payload.
        let resp_body = r#"{"content":[{"type":"tool_use","id":"toolu_1","name":"Explain","input":{"type":"error"}}],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":5}}"#;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let mut got = Vec::new();
            loop {
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
                let txt = String::from_utf8_lossy(&got);
                if let Some(h) = txt.find("\r\n\r\n") {
                    let len = txt[..h]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if got.len() >= h + 4 + len {
                        break;
                    }
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let sink: Arc<dyn EventSink> = Arc::new(NullSink);
        let mut c = AnthropicClient::new(format!("http://{addr}"), None, sink);
        c.base_retry_delay_ms = 1;
        let r = c.chat(req()).await.unwrap();
        let calls = r.message.tool_calls.expect("tool call survives");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "toolu_1");
        assert!(
            calls[0].function.arguments.contains("\"type\":\"error\""),
            "tool input: {}",
            calls[0].function.arguments
        );
    }

    /// Stub that always answers 429 to POST /messages, counting
    /// hits. `retry_after` is sent as a `Retry-After` header.
    async fn always_429_anthropic_server(
        retry_after: &str,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits2 = hits.clone();
        let retry_after = retry_after.to_string();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                hits2.fetch_add(1, Ordering::SeqCst);
                let retry_after = retry_after.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let mut got = Vec::new();
                    loop {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        got.extend_from_slice(&buf[..n]);
                        let txt = String::from_utf8_lossy(&got);
                        if let Some(h) = txt.find("\r\n\r\n") {
                            let len = txt[..h]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if got.len() >= h + 4 + len {
                                break;
                            }
                        }
                    }
                    let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
                    let resp = format!(
                        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nRetry-After: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        retry_after,
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (addr, hits)
    }

    /// Stub that answers 429 once with the given `Retry-After`,
    /// then 200 with a fixed Anthropic completion. Used for the
    /// boundary tests: a hint exactly at a budget must still be
    /// retried.
    async fn once_429_then_success_anthropic_server(
        retry_after: &str,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits2 = hits.clone();
        let retry_after = retry_after.to_string();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let n = hits2.fetch_add(1, Ordering::SeqCst);
                let retry_after = retry_after.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let mut got = Vec::new();
                    loop {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        got.extend_from_slice(&buf[..n]);
                        let txt = String::from_utf8_lossy(&got);
                        if let Some(h) = txt.find("\r\n\r\n") {
                            let len = txt[..h]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if got.len() >= h + 4 + len {
                                break;
                            }
                        }
                    }
                    let resp = if n == 0 {
                        let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
                        format!(
                            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nRetry-After: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            retry_after,
                            body
                        )
                    } else {
                        let body = r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":100,"output_tokens":5,"cache_read_input_tokens":90,"cache_creation_input_tokens":10}}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (addr, hits)
    }

    #[tokio::test]
    async fn anthropic_client_honours_retry_after_as_delay() {
        // Issue #166: this loop used to ignore Retry-After and sleep
        // blind backoff. With ~1 ms backoff configured, a 2 s hint
        // must drive the waits: three 2 s sleeps, four attempts.
        use std::sync::atomic::Ordering;
        use std::time::Instant;
        let (addr, hits) = always_429_anthropic_server("2").await;
        let sink: Arc<dyn EventSink> = Arc::new(crate::testutil::CollectSink::default());
        let mut c = AnthropicClient::new(format!("http://{addr}"), None, sink);
        c.base_retry_delay_ms = 1;
        c.max_retry_delay_ms = 1;
        let started = Instant::now();
        let err = c.chat(req()).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(err.to_string().contains("HTTP 429"), "err: {err}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            4,
            "one attempt plus three retries"
        );
        assert!(
            elapsed.as_millis() >= 4_000,
            "three 2 s Retry-After waits expected, elapsed: {elapsed:?}"
        );
        assert!(elapsed.as_millis() < 12_000, "elapsed: {elapsed:?}");
    }

    #[tokio::test]
    async fn anthropic_client_gives_up_when_retry_after_exceeds_delay_budget() {
        // Issue #166: a 60 s Retry-After is far beyond the 10 s
        // per-request retry delay budget, so the request must fail
        // after the first attempt instead of sleeping it out.
        use std::sync::atomic::Ordering;
        use std::time::Instant;
        let (addr, hits) = always_429_anthropic_server("60").await;
        let sink: Arc<dyn EventSink> = Arc::new(crate::testutil::CollectSink::default());
        let c = AnthropicClient::new(format!("http://{addr}"), None, sink);
        let started = Instant::now();
        let err = c.chat(req()).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(err.to_string().contains("not retried"), "err: {err}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "a 60 s Retry-After must not be waited out"
        );
        assert!(
            elapsed.as_millis() < 5_000,
            "gave up at once, elapsed: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn anthropic_retry_after_equal_to_delay_budget_is_retried() {
        // Issue #166, mutant kill for client.rs:2140 (`>` -> `>=`):
        // a 10 s Retry-After is exactly the 10 s per-request retry
        // delay budget, so it must still be waited out and retried,
        // not rejected at once. The `>=` mutant gives up here. The
        // 10 s sleep is the point: elapsed proves the hint was
        // honoured instead of skipped.
        use std::sync::atomic::Ordering;
        use std::time::Instant;
        let (addr, hits) = once_429_then_success_anthropic_server("10").await;
        let sink: Arc<dyn EventSink> = Arc::new(crate::testutil::CollectSink::default());
        let mut c = AnthropicClient::new(format!("http://{addr}"), None, sink);
        c.base_retry_delay_ms = 1;
        c.max_retry_delay_ms = 1;
        let started = Instant::now();
        let r = c.chat(req()).await;
        let elapsed = started.elapsed();
        let r = r.unwrap_or_else(|e| panic!("hint at the delay budget must be retried: {e}"));
        assert_eq!(r.message.text_ref(), Some("ok"));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "one 429, then a retry that succeeds"
        );
        assert!(
            elapsed.as_millis() >= 9_000,
            "the 10 s hint must be slept, elapsed: {elapsed:?}"
        );
        assert!(elapsed.as_millis() < 15_000, "elapsed: {elapsed:?}");
    }

    #[tokio::test]
    async fn anthropic_retry_after_equal_to_wall_budget_is_retried() {
        // Issue #166, mutant kill for client.rs:2229 (`>` -> `>=`,
        // rev1 line 2132): a Retry-After exactly equal to the
        // remaining wall retry budget must still be retried, not
        // rejected at once.
        //
        // The boundary is exactly 1 ms wide by construction: with
        // a 1000 ms budget and a 999 ms hint, the correct code
        // retries only when the first attempt costs exactly 1 ms
        // of wall time (999 <= 1000 - 1), while the `>=` mutant
        // gives up for any first attempt costing >= 1 ms, i.e.
        // essentially every round. A loopback attempt costs 1 ms
        // in the usual case but 2 ms or more under parallel load,
        // so one round is flaky: the rev2 test with 3 rounds
        // failed 2/5 runs under `cargo test -p zen-agent --lib
        // retry`. Failed rounds give up at once and cost only a
        // few ms, so the scenario is retried up to 30 times with
        // a 100 ms pause between rounds to sample different load
        // phases; a run fails only if all 30 rounds land on an
        // attempt of >= 2 ms. The mutant still fails every run:
        // it rejects all 30 rounds.
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};
        let mut last_err = String::new();
        for round in 0..30 {
            if round > 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let (addr, hits) = once_429_then_success_anthropic_server("0.999").await;
            let sink: Arc<dyn EventSink> = Arc::new(crate::testutil::CollectSink::default());
            let mut c = AnthropicClient::new(format!("http://{addr}"), None, sink);
            c.base_retry_delay_ms = 1;
            c.max_retry_delay_ms = 1;
            c.max_total_wait_ms = 1_000;
            let started = Instant::now();
            match c.chat(req()).await {
                Ok(r) => {
                    assert_eq!(r.message.text_ref(), Some("ok"));
                    assert_eq!(
                        hits.load(Ordering::SeqCst),
                        2,
                        "one 429, then a retry that succeeds"
                    );
                    assert!(
                        started.elapsed().as_millis() >= 900,
                        "the 999 ms hint must be slept, elapsed: {:?}",
                        started.elapsed()
                    );
                    return;
                }
                Err(e) => {
                    last_err = e.to_string();
                    // Only a wall-budget give-up is the timing race;
                    // anything else is a real failure, fail at once.
                    assert!(
                        last_err.contains("retry budget; settings retry.maxWaitSecs"),
                        "unexpected error: {last_err}"
                    );
                }
            }
        }
        panic!("hint at the wall budget was never retried in 30 rounds: {last_err}");
    }

    #[tokio::test]
    async fn anthropic_retry_after_beyond_wall_budget_gives_up_at_once() {
        // Issue #166, mutant kill for client.rs:2132 (`>` -> `==`):
        // a 60 s Retry-After is far beyond the 5 s wall retry
        // budget, so the request must fail after the first attempt
        // with the wall-budget reason, not the delay-budget one.
        // The `==` mutant skips the wall check (60 s != 5 s) and
        // falls through to the delay-budget give-up instead.
        use std::sync::atomic::Ordering;
        use std::time::Instant;
        let (addr, hits) = always_429_anthropic_server("60").await;
        let sink: Arc<dyn EventSink> = Arc::new(crate::testutil::CollectSink::default());
        let mut c = AnthropicClient::new(format!("http://{addr}"), None, sink);
        c.base_retry_delay_ms = 1;
        c.max_retry_delay_ms = 1;
        c.max_total_wait_ms = 5_000;
        let started = Instant::now();
        let err = c.chat(req()).await.unwrap_err();
        let elapsed = started.elapsed();
        let msg = err.to_string();
        assert!(msg.contains("not retried"), "err: {msg}");
        assert!(
            msg.contains("retry budget; settings retry.maxWaitSecs"),
            "wall-budget reason expected, err: {msg}"
        );
        assert!(
            !msg.contains("per-request retry delay budget"),
            "delay-budget reason must not fire here, err: {msg}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "a 60 s Retry-After must not be waited out"
        );
        assert!(
            elapsed.as_millis() < 5_000,
            "gave up at once, elapsed: {elapsed:?}"
        );
    }

    #[test]
    fn parse_completion_accepts_array_form_content() {
        // Issue #339: some gateways return message content as an array of
        // content parts instead of a plain string; the completion is valid
        // text and must parse, not fail as "invalid type: sequence".
        let body = r#"{"choices":[{"message":{"role":"assistant","content":[{"type":"text","text":"hi"}]},"finish_reason":"stop"}]}"#;
        let r = parse_completion(body).unwrap();
        assert_eq!(r.message.text_ref(), Some("hi"));
    }

    #[test]
    fn parse_completion_joins_multiple_array_text_parts() {
        // Issue #339: several text parts join in order; non-text parts
        // (e.g. reasoning) are skipped, not surfaced as message text.
        let body = r#"{"choices":[{"message":{"role":"assistant","content":[{"type":"text","text":"hel"},{"type":"reasoning","text":"think"},{"type":"text","text":"lo"}]},"finish_reason":"stop"}]}"#;
        let r = parse_completion(body).unwrap();
        assert_eq!(r.message.text_ref(), Some("hello"));
    }

    #[test]
    fn parse_completion_array_form_empty_content_with_tool_calls() {
        // Issue #339: array content joining to empty text follows the
        // same rule as an empty string: None when tool calls are present.
        let body = r#"{"choices":[{"message":{"role":"assistant","content":[{"type":"text","text":""}],"tool_calls":[{"id":"c1","function":{"name":"f","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#;
        let r = parse_completion(body).unwrap();
        assert_eq!(r.message.content, None);
        assert!(r.message.tool_calls.is_some());
    }

    #[test]
    fn transient_completion_array_form_content_is_not_empty() {
        // Issue #339: array text must count as has_text, so a valid
        // completion is not retried as "model returned an empty message".
        let body = r#"{"choices":[{"message":{"role":"assistant","content":[{"type":"text","text":"hi"}]},"finish_reason":"stop"}]}"#;
        assert_eq!(transient_completion(body), None);
    }

    #[test]
    fn transient_completion_array_form_empty_text_is_empty() {
        // Issue #339: array content with no usable text is still empty.
        let body = r#"{"choices":[{"message":{"role":"assistant","content":[{"type":"text","text":"  "}]},"finish_reason":"stop"}]}"#;
        assert!(
            transient_completion(body)
                .unwrap()
                .contains("empty message")
        );
    }
    const ANTHROPIC_OK_BODY: &str = r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":100,"output_tokens":5}}"#;

    fn anthropic_error_body(message: &str) -> String {
        serde_json::json!({
            "type": "error",
            "error": {"type": "api_error", "message": message}
        })
        .to_string()
    }

    async fn spawn_scripted_server(
        responses: Vec<(u16, String)>,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count2 = count.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 65536];
                let mut got = Vec::new();
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                    let txt = String::from_utf8_lossy(&got);
                    if let Some(h) = txt.find("\r\n\r\n") {
                        let len = txt[..h]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if got.len() >= h + 4 + len {
                            break;
                        }
                    }
                }
                let n = count2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (status, body) = responses
                    .get(n)
                    .or_else(|| responses.last())
                    .cloned()
                    .unwrap_or((500, "no scripted response".to_string()));
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    402 => "Payment Required",
                    408 => "Request Timeout",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (addr, count, handle)
    }

    fn anthropic_test_client(addr: std::net::SocketAddr) -> AnthropicClient {
        let sink: Arc<dyn EventSink> = Arc::new(crate::testutil::CollectSink::default());
        let mut c = AnthropicClient::new(format!("http://{addr}"), None, sink);
        c.base_retry_delay_ms = 1;
        c
    }

    #[tokio::test]
    async fn anthropic_408_error_payload_is_retried() {
        // Issue 341: 408 is transient by definition; the old
        // hardcoded retry set never retried it.
        let (addr, count, server) = spawn_scripted_server(vec![
            (408, anthropic_error_body("Request timed out")),
            (200, ANTHROPIC_OK_BODY.to_string()),
        ])
        .await;
        let c = anthropic_test_client(addr);
        let r = c.chat(req()).await.unwrap();
        assert_eq!(r.message.text_ref(), Some("ok"));
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn anthropic_408_plain_body_is_retried() {
        // Issue 341: the non-error-payload branch had the same
        // hardcoded retry set, so a plain 408 body never retried.
        let (addr, count, server) = spawn_scripted_server(vec![
            (408, "Request Timeout".to_string()),
            (200, ANTHROPIC_OK_BODY.to_string()),
        ])
        .await;
        let c = anthropic_test_client(addr);
        let r = c.chat(req()).await.unwrap();
        assert_eq!(r.message.text_ref(), Some("ok"));
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn anthropic_402_returns_quota_error_without_retry() {
        // Issue 341: 402 must surface the shared quota wording
        // (like the OpenAI client) and must not retry.
        let (addr, count, server) =
            spawn_scripted_server(vec![(402, anthropic_error_body("Payment required"))]).await;
        let c = anthropic_test_client(addr);
        let err = c.chat(req()).await.unwrap_err();
        assert!(
            err.to_string().contains("Out of quota / billing issue"),
            "unexpected error: {err}"
        );
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn anthropic_401_is_not_retried() {
        // Issue 341: routing through the shared classifier keeps
        // 401 Fatal, so it still returns at once, unretried.
        let (addr, count, server) =
            spawn_scripted_server(vec![(401, anthropic_error_body("Invalid API key"))]).await;
        let c = anthropic_test_client(addr);
        let err = c.chat(req()).await.unwrap_err();
        assert!(
            err.to_string().contains("HTTP 401"),
            "unexpected error: {err}"
        );
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
    }

    #[test]
    fn classify_anthropic_http_error_routes_through_shared_classifier() {
        // Issue 341: 408 retries, 402 gets quota wording, 429/5xx
        // retry, 401/403 do not.
        let (retryable, text) = classify_anthropic_http_error(
            408,
            "{}",
            "Request timed out".to_string(),
            None,
            "anthropic",
        );
        assert!(retryable);
        assert!(text.contains("HTTP 408"));
        let (retryable, text) = classify_anthropic_http_error(
            402,
            "{}",
            "Payment required".to_string(),
            None,
            "anthropic",
        );
        assert!(!retryable);
        assert!(text.contains("Out of quota / billing issue"));
        for code in [429, 500, 502, 503, 504, 529] {
            let (retryable, _) =
                classify_anthropic_http_error(code, "{}", "boom".to_string(), None, "anthropic");
            assert!(retryable, "code {code} should retry");
        }
        for code in [400, 401, 403, 404] {
            let (retryable, _) =
                classify_anthropic_http_error(code, "{}", "boom".to_string(), None, "anthropic");
            assert!(!retryable, "code {code} should not retry");
        }
    }
}
