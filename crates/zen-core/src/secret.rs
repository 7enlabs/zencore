//! DS-7: the secret request mechanism.
//!
//! A seat that needs a secret to do its work files a request by name,
//! an approver records a decision, and an issuer records the handover.
//! The value itself never appears here: no function in this module takes
//! a secret value, and no file it writes can hold one. Names travel
//! freely; values travel once, from the Secure Vault to the seat's
//! runtime, through a human issuer (design section 4.5).
//!
//! Design: `ds-7-secret-request-draft-2026-11-08.md`, approved by the
//! Leader in tin 8071 with eight decisions (D1-D8), which this module
//! implements as written:
//!
//! - D1 approver split: the Leader (`zc-leader`) approves seat secrets;
//!   Zen (`zen`) approves user/Zen broker grants and paid-use secrets.
//! - D2 lifetimes: 7 days for a task-scoped seat secret, 24 hours for a
//!   one-shot issuance and for a user/Zen broker grant, 90-day rotation
//!   for seat secrets, 30 days for paid-use secrets, 24-hour rotation
//!   grace. A request may ask for less, never for more than the
//!   registry default for that secret - and a one-shot issuance or a
//!   broker grant never lives past 24 hours even when the registry
//!   default is longer; `request_secret` and `rotate_secret` enforce
//!   that cap (review 5817478591, F1).
//! - D3 Vault read path: the Leader or Z Ops reads the Vault and places
//!   the value in the seat's runtime environment on its box. `issue`
//!   records that act (issuer, time, Vault entry); it never carries
//!   the value.
//! - D4 Vault entry shape: one entry per (secret, seat) pair, so one
//!   seat's access can be revoked without cutting off another seat.
//!   The entry id recorded on issuance is `<NAME>:<seat>`.
//! - D5 command and field names are kept as designed: request ids look
//!   like `sr-YYYYMMDD-NNN`, the states are `requested`, `approved`,
//!   `denied`, `issued`, `active`, `expired`, `revoked`, `rotated`,
//!   plus `withdrawn` (follow-up F1, Leader tin 8174), and the CLI
//!   surface is `zen secret` with the subcommands `request`, `list`,
//!   `approve`, `deny`, `issue`, `revoke`, `rotate`, `status`, plus
//!   `register` and `deregister` (Leader only, review 5817478591, Q1)
//!   and `withdraw` (follow-up F1). `use` records a real use of an
//!   issuance (issue #704) and `check` probes whether a use would be
//!   allowed without recording one.
//! - D6 expiry needs a restart/reload: the check alone refuses after
//!   the `until`, and the runtime must drop the value at its next
//!   start. This module records the expiry and refuses the check; it
//!   cannot reach into a running process to clear its environment,
//!   and it says so instead of pretending otherwise.
//! - D7 the DS-Bot source was read before implementation (commit
//!   `6559c9e7c4ef71c292e6ac50f690031133536fe0`, release 0.3.1):
//!   `ds-bot/src/host/secrets.js` (586 lines). What the source showed,
//!   against design section 2:
//!   - The dossier's "no request mechanism" claim was overstated. The
//!     source does have a request flow: the `request_secret` tool
//!     files a pending card request (uuid id, name, purpose, kind
//!     `fill`/`allow`, status `pending`), and the user answers it
//!     with `secret-set` (save a value), `secret-allow` (extend
//!     scope), or `secret-cancel`. What it does not have is an
//!     approval step by anyone but the user, an expiry, a rotation,
//!     a revocation state, a registry, or an audit trail - so the
//!     DS-7 lifecycle in section 4 is still designed, not copied,
//!     and no upstream code was reused.
//!   - Redaction is stronger than the dossier's verbatim-only claim:
//!     the source redactor also covers the JSON-escaped and
//!     URL-encoded forms of a value, longest value first, in one
//!     pass, with short values (under 8 characters) replaced only
//!     where they stand alone. The redactor here follows that shape
//!     (written from scratch for Zen); the encoded/split/reversed
//!     leak the dossier names is still not covered, and the tests
//!     say so.
//!   - Secrets live in `secrets.json` (mode 600) with the value in
//!     plaintext JSON, scoped `all` or to a list of bots, and reach
//!     a bot's shell as `$DSH_SECRET_<NAME>`.
//! - D8 the first real issuance on one secret, with the Leader
//!   watching, is future work outside this module: it is the proof
//!   of the Vault handover, not a code step.
//!
//! Follow-ups after PR #76 merged (Leader tin 8174):
//!
//! - F1 withdraw: `withdraw_secret` lets the requesting seat take back
//!   its own request while it is still `requested`; the request moves
//!   to the terminal state `withdrawn` and is never decided
//!   afterwards. The approver's `deny` is unchanged: deny is the
//!   approver's act, withdraw is the requester's own act.
//! - F2 Zen revokes a user-class broker grant: `revoke_secret` accepts
//!   Zen (`zen`) as the revoker for a user-class issuance, alongside
//!   the issuer and the Leader. Zen owns the credential the grant
//!   touches, so he can cut the grant off directly. A seat-class
//!   issuance is unchanged: Zen cannot revoke it.
//!
//! Files, all under `<home>/.zen/` (the same tree that holds the task
//! registry and the session transcripts):
//!
//! - `secrets-registry.jsonl`: one line per registration. Names
//!   secrets; holds no values.
//! - `secret-requests.jsonl`: one line per state change of a request.
//!   Reading folds the lines in order and the latest snapshot for a
//!   request id wins, so the file doubles as the request history.
//! - `secret-audit.jsonl`: one append-only line per lifecycle step,
//!   by name only.
//!
//! The DS-5 capability check that gates issuance (design section 4.5)
//! has no code implementation yet: the DS-5 grant table does not exist
//! on disk. Until it does, the approval recorded here is the ALLOW
//! evidence - `issue` requires the request to be `approved`, and the
//! approver recorded on it must satisfy the D1 authority rule. When
//! the DS-5 grant store lands, `check_issue` is the seam where its
//! `check(seat, secret-request, scope, secret:NAME)` plugs in.
//!
//! This module is UI-agnostic: no terminal formatting, results as
//! data. The CLI (`zen-cli`) is a thin wrapper over it, and Desktop
//! can use the same crate through its existing Rust backend.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// File names under `<home>/.zen/`.
pub const REGISTRY_FILE: &str = "secrets-registry.jsonl";
pub const REQUESTS_FILE: &str = "secret-requests.jsonl";
pub const AUDIT_FILE: &str = "secret-audit.jsonl";
const IDENTITY_FILE: &str = "seat-identity.json";
const APPROVERS_FILE: &str = "approvers.json";

/// The file an exclusive store lock is held on (issue #319). It is
/// never renamed or read as data, so a `flock` on it stays valid
/// across registry rewrites.
pub const LOCK_FILE: &str = "secret.lock";

/// D1: the Leader approves seat secrets.
pub const LEADER_APPROVER: &str = "zc-leader";
/// D1: Zen approves user/Zen broker grants and paid-use secrets.
pub const ZEN_APPROVER: &str = "zen";
/// D3: the operator who may place a value alongside the Leader.
pub const OPERATOR_ISSUER: &str = "z-ops";

/// D2: default lifetime of a task-scoped seat secret, in days.
pub const DEFAULT_TASK_LIFETIME_DAYS: i64 = 7;
/// D2: lifetime of a one-shot issuance, in hours.
pub const ONE_SHOT_LIFETIME_HOURS: i64 = 24;
/// D2: lifetime of a user/Zen broker grant, in hours.
pub const BROKER_GRANT_LIFETIME_HOURS: i64 = 24;
/// D2: rotation interval for seat secrets, in days.
pub const ROTATION_DAYS_SEAT: i64 = 90;
/// D2: rotation interval for secrets that unlock paid use, in days.
pub const ROTATION_DAYS_PAID: i64 = 30;
/// D2: rotation grace period, in hours. During grace both values work;
/// after it, only the new one does.
pub const ROTATION_GRACE_HOURS: i64 = 24;

/// A secret name is upper snake case, starting with a letter, at most
/// 64 characters (the same shape as DS-Bot's `SECRET_NAME`).
pub const MAX_SECRET_NAME_LEN: usize = 64;

/// Issue #318: the longest registration lifetime / rotation interval,
/// in days. `TimeDelta::days` panics out of bounds, so an absurd value
/// registered by typo would crash every later secret command; 100 years
/// keeps every later `now + days` inside chrono's range.
pub const MAX_SECRET_DAYS: i64 = 36500;

/// Exit codes, following the zen-pstack mapping (docs/exit-codes.md):
/// 0 ok, 1 general, 2 auth, 3 not found, 4 validation, 5 forbidden,
/// 6 rate limit, 7 conflict.
pub mod exit_code {
    pub const OK: i32 = 0;
    pub const GENERAL: i32 = 1;
    pub const NOT_FOUND: i32 = 3;
    pub const VALIDATION: i32 = 4;
    pub const FORBIDDEN: i32 = 5;
    pub const CONFLICT: i32 = 7;
}

/// An error that carries its own process exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretError {
    code: i32,
    message: String,
}

impl SecretError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(exit_code::VALIDATION, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(exit_code::FORBIDDEN, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(exit_code::NOT_FOUND, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(exit_code::CONFLICT, message)
    }

    pub fn code(&self) -> i32 {
        self.code
    }
}

impl std::fmt::Display for SecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for SecretError {}

pub type SecretResult<T> = Result<T, SecretError>;

/// The two secret classes (design section 4.2). The class is decided
/// by ownership, not by sensitivity, and is set at registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretClass {
    /// Owned by the team, for a seat's work. May be issued as a value
    /// to the seat's runtime.
    Seat,
    /// Owned by Zen, personally. Never issued as a value to a seat;
    /// work that needs it goes through a broker.
    User,
}

impl SecretClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            SecretClass::Seat => "seat",
            SecretClass::User => "user",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "seat" => Some(SecretClass::Seat),
            "user" => Some(SecretClass::User),
            _ => None,
        }
    }
}

/// The request states (design section 4.4, plus `withdrawn` from
/// follow-up F1, Leader tin 8174). State moves forward only, except
/// `denied`, `withdrawn`, and `revoked`, which are terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestState {
    Requested,
    Approved,
    Denied,
    Issued,
    Active,
    Expired,
    Revoked,
    Rotated,
    Withdrawn,
}

impl RequestState {
    pub fn as_str(&self) -> &'static str {
        match self {
            RequestState::Requested => "requested",
            RequestState::Approved => "approved",
            RequestState::Denied => "denied",
            RequestState::Issued => "issued",
            RequestState::Active => "active",
            RequestState::Expired => "expired",
            RequestState::Revoked => "revoked",
            RequestState::Rotated => "rotated",
            RequestState::Withdrawn => "withdrawn",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "requested" => RequestState::Requested,
            "approved" => RequestState::Approved,
            "denied" => RequestState::Denied,
            "issued" => RequestState::Issued,
            "active" => RequestState::Active,
            "expired" => RequestState::Expired,
            "revoked" => RequestState::Revoked,
            "rotated" => RequestState::Rotated,
            "withdrawn" => RequestState::Withdrawn,
            _ => return None,
        })
    }
}

/// One line of the secret registry (design section 4.3). The registry
/// names secrets; it holds no values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub v: u32,
    pub name: String,
    pub class: SecretClass,
    pub service: String,
    pub owner: String,
    pub registered_by: String,
    pub registered_at: String,
    pub default_until_days: i64,
    pub rotation_days: i64,
    /// True when the secret unlocks paid use: only Zen approves it,
    /// and it rotates on the paid-use interval (D1, D2).
    #[serde(default)]
    pub paid: bool,
    pub reason: String,
    /// A deregistered name refuses all new requests, and live
    /// issuances under it are revoked.
    #[serde(default)]
    pub deregistered: bool,
    /// Issue #695: signatures over register/deregister acts on this
    /// entry. Empty on entries written before signed decisions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<RecordSignature>,
}

/// One snapshot of a secret request (design section 4.4). The record
/// holds names only - never a secret value, never a hash of one, never
/// the first or last characters of one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRequest {
    pub v: u32,
    pub request_id: String,
    pub name: String,
    pub class: SecretClass,
    pub seat: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub purpose: String,
    pub scope: String,
    /// RFC 3339 timestamp. The lifetime of the issuance, not of the
    /// approval: the issuance ends at this time.
    pub until: String,
    pub state: RequestState,
    pub requested_at: String,
    pub requested_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// The reason the request ended: the denial, withdrawal,
    /// revocation, or one-shot consumption reason. The audit line
    /// carries the same reason; this field keeps the record itself
    /// explainable without reading the audit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_reason: Option<String>,
    /// A one-shot issuance is consumed by its first real use and then
    /// revoked. A probe (the check) never consumes it.
    #[serde(default)]
    pub one_shot: bool,
    /// For a user-class secret: the broker action the work needs
    /// ("call endpoint X with Zen's key and return only the result").
    /// A user-class request without one is refused at the writer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_at: Option<String>,
    /// D4: one Vault entry per (secret, seat) pair, recorded as
    /// `<NAME>:<seat>`. Absent for a user-class broker grant, where no
    /// value is ever issued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_entry: Option<String>,
    /// The request this one rotates, if this request was filed by a
    /// rotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotates: Option<String>,
    /// D2: during the rotation grace period both values work. After
    /// this time the old issuance is dead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumed_at: Option<String>,
    /// Issue #695: ed25519 signatures over the decisions on this
    /// request, one per act. Empty on records written before signed
    /// decisions existed; `verify_signatures` reports those as
    /// unsigned instead of trusting `decided_by` alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<RecordSignature>,
}

/// One signed act on a request or registry entry (issue #695). The
/// signature covers `ds7/v1|<act>|<subject>|<by>|<at>|<content_hash>`,
/// where the subject is the request id (or the secret name for
/// registry acts) and the content hash binds the record fields the
/// act decided on, so editing `until`, `scope` or the evidence after
/// signing invalidates the signature instead of riding on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordSignature {
    pub act: String,
    pub by: String,
    pub at: String,
    /// Lowercase hex ed25519 signature (64 bytes).
    pub signature: String,
    /// SHA-256 hex of the canonical record fields the act covered.
    /// Empty on signatures written before content binding existed;
    /// those never verify (fail closed).
    #[serde(default)]
    pub content_hash: String,
}

/// One append-only audit line (design section 4.6). Names only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub v: u32,
    pub at: String,
    pub request_id: String,
    pub name: String,
    pub seat: String,
    pub state: RequestState,
    pub actor: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// The outcome of the check that gates a use of an issued secret.
/// The check re-reads the files every time: no cache, no delay, so a
/// revocation is immediate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckOutcome {
    pub allowed: bool,
    /// The reason, always named: the expiry, the revocation, the
    /// deregistration, the wrong seat, or the state that is not live.
    pub reason: String,
}

/// The outcome of recording a real use of an issued secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UseOutcome {
    /// True when this use consumed the issuance (one-shot only).
    pub consumed: bool,
    pub state: RequestState,
}

/// One live issuance, as `status` reports it. Names only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveIssuance {
    pub request_id: String,
    pub seat: String,
    pub until: String,
    pub state: RequestState,
    pub one_shot: bool,
}

/// One secret's status (design section 4.9). Names only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretStatus {
    pub name: String,
    pub registered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<SecretClass>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default)]
    pub deregistered: bool,
    #[serde(default)]
    pub live: Vec<LiveIssuance>,
    /// Next rotation due, from registration plus the rotation
    /// interval. Absent for an unregistered secret.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_rotation_due: Option<String>,
}

/// The three files a store reads and writes. `dir` is the `<home>/.zen`
/// directory; the caller resolves it (the CLI honors `HOME` first, as
/// the rest of the CLI does, so tests can point it at a temp dir).
#[derive(Debug, Clone)]
pub struct SecretStore {
    pub dir: PathBuf,
}

impl SecretStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn registry_path(&self) -> PathBuf {
        self.dir.join(REGISTRY_FILE)
    }

    pub fn requests_path(&self) -> PathBuf {
        self.dir.join(REQUESTS_FILE)
    }

    pub fn audit_path(&self) -> PathBuf {
        self.dir.join(AUDIT_FILE)
    }

    /// Issue #695: this seat's signing identity (private key). One
    /// per store; provisioned by `zen secret identity init`.
    pub fn identity_path(&self) -> PathBuf {
        self.dir.join(IDENTITY_FILE)
    }

    /// Issue #695: public keys trusted to sign decisions, by seat.
    pub fn approvers_path(&self) -> PathBuf {
        self.dir.join(APPROVERS_FILE)
    }
}

/// An exclusive lock on the secret store (issue #319), held across a
/// load-modify-append / load-modify-rewrite sequence. The lock is an
/// `flock` on a dedicated file that is never renamed, so it stays valid
/// across registry rewrites; it is released when the guard drops, and a
/// crashed holder releases it with the process, so it can never stick.
struct StoreLock {
    _file: std::fs::File,
}

/// Create `dir` (the DS-7 store directory) and restrict it to the
/// owner on Unix (issue #703): the default 0755 lets other local
/// users list the store. The chmod runs on every call, so a
/// pre-existing wider directory is repaired too.
fn ensure_store_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Restrict an existing store file to the owner on Unix (issue #703).
/// Runs after the open, so a pre-existing wider file is repaired on
/// the next write.
#[cfg(unix)]
fn restrict_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// Write `text` to `path` with owner-only permissions on Unix
/// (issue #703): created with mode 0o600, then chmodded, so a
/// pre-existing wider file is repaired too.
fn write_store_file(path: &Path, text: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(text.as_bytes())?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, text)
    }
}

/// Acquire the store lock, waiting a bounded time. One CLI invocation
/// holds it only for a single short operation, so 10 seconds is ample;
/// waiting forever would hang the CLI behind a stuck peer.
fn lock_store(store: &SecretStore) -> SecretResult<StoreLock> {
    use fs2::FileExt;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let lock_path = store.dir.join(LOCK_FILE);
    ensure_store_dir(&store.dir).map_err(|e| {
        SecretError::new(
            exit_code::GENERAL,
            format!("cannot create {}: {e}", store.dir.display()),
        )
    })?;
    let mut lock_options = OpenOptions::new();
    lock_options.create(true).write(true).truncate(false);
    // Issue #703: the lock file lives in the store, so it is
    // owner-only like every other store file. The file only carries
    // the flock; its content is never read or written, so it must not
    // be truncated on open.
    #[cfg(unix)]
    lock_options.mode(0o600);
    let file = lock_options.open(&lock_path).map_err(|e| {
        SecretError::new(
            exit_code::GENERAL,
            format!("cannot open {}: {e}", lock_path.display()),
        )
    })?;
    #[cfg(unix)]
    restrict_file(&lock_path).map_err(io_err)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(StoreLock { _file: file }),
            // Contention means retry until the deadline: Unix reports
            // it as WouldBlock, Windows as ERROR_LOCK_VIOLATION
            // (raw OS error 33), which std maps to ErrorKind::Other
            // instead of WouldBlock (issue #319).
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock || e.raw_os_error() == Some(33) =>
            {
                if std::time::Instant::now() >= deadline {
                    return Err(SecretError::new(
                        exit_code::GENERAL,
                        "secret store is locked by another operation; try again",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => {
                return Err(SecretError::new(
                    exit_code::GENERAL,
                    format!("cannot lock {}: {e}", lock_path.display()),
                ));
            }
        }
    }
}

fn rfc3339(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn parse_time(value: &str) -> SecretResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|_| {
            SecretError::validation(format!("invalid timestamp '{value}': expected RFC 3339"))
        })
}

/// Add whole days to a timestamp without panicking (issue #318):
/// `TimeDelta::days` panics when the duration is out of bounds, so a
/// registry value such as 100_000_000 days would crash every later
/// `secret request` / `rotate` / `status`. A bad value is a validation
/// error instead, so the command fails closed with a message.
fn add_days(now: DateTime<Utc>, days: i64) -> SecretResult<DateTime<Utc>> {
    let delta = chrono::Duration::try_days(days)
        .ok_or_else(|| SecretError::validation(format!("days out of range: {days}")))?;
    now.checked_add_signed(delta)
        .ok_or_else(|| SecretError::validation(format!("date out of range adding {days} days")))
}

/// A secret name is upper snake case, starting with a letter, at most
/// 64 characters.
pub fn valid_secret_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_SECRET_NAME_LEN {
        return false;
    }
    let mut chars = name.chars();
    if !chars
        .next()
        .map(|c| c.is_ascii_uppercase())
        .unwrap_or(false)
    {
        return false;
    }
    chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// The writer refusal (DS-5, reused by DS-7): a field carrying a
/// token-shaped value is refused, with the pattern named, not the
/// value. Returns the pattern name when `text` carries one.
pub fn secret_shaped_pattern(text: &str) -> Option<&'static str> {
    // Issue #706: the literal `<redacted>` placeholder is a value
    // that was already scrubbed once. Recording it as a reason or
    // evidence hides what was there and teaches the next reader that
    // the placeholder is data, so it is refused like any other
    // secret-shaped value.
    if text.contains("<redacted>") {
        return Some("redacted-placeholder");
    }
    let bytes = text.as_bytes();
    // A 40-character hex string.
    let mut run = 0usize;
    for &b in bytes {
        if b.is_ascii_hexdigit() {
            run += 1;
            if run >= 40 {
                return Some("40-hex");
            }
        } else {
            run = 0;
        }
    }
    // A `sk-...` string: `sk-` followed by at least 8 token characters.
    let mut i = 0usize;
    while i + 3 < bytes.len() {
        if &bytes[i..i + 3] == b"sk-" {
            let mut n = 0usize;
            let mut j = i + 3;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
            {
                n += 1;
                j += 1;
            }
            if n >= 8 {
                return Some("sk-prefix");
            }
            i = j;
        } else {
            i += 1;
        }
    }
    // A `*_KEY=...` assignment: an upper snake identifier ending in
    // `_KEY`, followed by optional spaces and `=`.
    let mut k = 0usize;
    while k + 4 <= bytes.len() {
        if &bytes[k..k + 4] == b"_KEY" {
            let mut j = k + 4;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                // The identifier before `_KEY` must be upper snake.
                let mut start = k;
                while start > 0
                    && (bytes[start - 1].is_ascii_uppercase()
                        || bytes[start - 1].is_ascii_digit()
                        || bytes[start - 1] == b'_')
                {
                    start -= 1;
                }
                if k > start {
                    return Some("KEY-assignment");
                }
            }
            k = j;
        } else {
            k += 1;
        }
    }
    None
}

fn refuse_shaped(field: &str, value: &str) -> SecretResult<()> {
    if let Some(pattern) = secret_shaped_pattern(value) {
        return Err(SecretError::validation(format!(
            "refused: field '{field}' carries a secret-shaped value (pattern {pattern}); values never go in a request, approval, or audit record"
        )));
    }
    Ok(())
}

fn refuse_shaped_opt(field: &str, value: Option<&str>) -> SecretResult<()> {
    if let Some(v) = value {
        refuse_shaped(field, v)?;
    }
    Ok(())
}

fn append_line(path: &Path, line: &str) -> SecretResult<()> {
    if let Some(parent) = path.parent() {
        ensure_store_dir(parent).map_err(|e| {
            SecretError::new(
                exit_code::GENERAL,
                format!("cannot create {}: {e}", parent.display()),
            )
        })?;
    }
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut append_options = OpenOptions::new();
    append_options.create(true).append(true);
    // Issue #703: store files are owner-only.
    #[cfg(unix)]
    append_options.mode(0o600);
    let mut file = append_options.open(path).map_err(|e| {
        SecretError::new(
            exit_code::GENERAL,
            format!("cannot open {}: {e}", path.display()),
        )
    })?;
    #[cfg(unix)]
    restrict_file(path).map_err(io_err)?;
    writeln!(file, "{line}").map_err(|e| {
        SecretError::new(
            exit_code::GENERAL,
            format!("cannot write {}: {e}", path.display()),
        )
    })?;
    Ok(())
}

/// Rewrite the registry file with exactly the given entries, one line
/// per name. Written through a temp file and renamed over, so a
/// --force replacement never leaves a half-written registry.
fn write_registry(store: &SecretStore, entries: &[RegistryEntry]) -> SecretResult<()> {
    let path = store.registry_path();
    if let Some(parent) = path.parent() {
        ensure_store_dir(parent).map_err(|e| {
            SecretError::new(
                exit_code::GENERAL,
                format!("cannot create {}: {e}", parent.display()),
            )
        })?;
    }
    let mut text = String::new();
    for entry in entries {
        let line = serde_json::to_string(entry).map_err(|e| {
            SecretError::new(
                exit_code::GENERAL,
                format!("cannot serialize registry entry: {e}"),
            )
        })?;
        text.push_str(&line);
        text.push('\n');
    }
    let tmp = path.with_extension("jsonl.tmp");
    if let Err(e) = write_store_file(&tmp, &text) {
        return Err(SecretError::new(
            exit_code::GENERAL,
            format!("cannot write {}: {e}", tmp.display()),
        ));
    }
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        SecretError::new(
            exit_code::GENERAL,
            format!("cannot replace {}: {e}", path.display()),
        )
    })?;
    Ok(())
}

fn load_jsonl<T>(path: &Path, what: &str) -> SecretResult<Vec<T>>
where
    T: for<'de> Deserialize<'de>,
{
    let data = match std::fs::read_to_string(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(SecretError::new(
                exit_code::GENERAL,
                format!("cannot read {}: {e}", path.display()),
            ));
        }
    };
    let mut out = Vec::new();
    for (i, raw) in data.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let value: T = serde_json::from_str(line).map_err(|_| {
            SecretError::new(
                exit_code::GENERAL,
                format!(
                    "{} {} line {} is not valid JSON; the file is append-only, fix or move it",
                    what,
                    path.display(),
                    i + 1
                ),
            )
        })?;
        out.push(value);
    }
    Ok(out)
}

/// Load the registry, folding lines in order: the latest line for a
/// name wins, so a deregistration line supersedes the registration.
pub fn load_registry(store: &SecretStore) -> SecretResult<Vec<RegistryEntry>> {
    let lines: Vec<RegistryEntry> = load_jsonl(&store.registry_path(), "registry")?;
    let mut entries: Vec<RegistryEntry> = Vec::new();
    for entry in lines {
        if let Some(slot) = entries.iter_mut().find(|e| e.name == entry.name) {
            *slot = entry;
        } else {
            entries.push(entry);
        }
    }
    Ok(entries)
}

/// Load the requests, folding lines in order: the latest snapshot for
/// a request id wins.
pub fn load_requests(store: &SecretStore) -> SecretResult<Vec<SecretRequest>> {
    let lines: Vec<SecretRequest> = load_jsonl(&store.requests_path(), "request")?;
    let mut requests: Vec<SecretRequest> = Vec::new();
    for req in lines {
        if let Some(slot) = requests.iter_mut().find(|r| r.request_id == req.request_id) {
            *slot = req;
        } else {
            requests.push(req);
        }
    }
    Ok(requests)
}

pub fn load_audit(store: &SecretStore) -> SecretResult<Vec<AuditEntry>> {
    load_jsonl(&store.audit_path(), "audit")
}

fn append_request(store: &SecretStore, req: &SecretRequest) -> SecretResult<()> {
    let line = serde_json::to_string(req).map_err(|e| {
        SecretError::new(exit_code::GENERAL, format!("cannot serialize request: {e}"))
    })?;
    append_line(&store.requests_path(), &line)
}

fn append_audit(store: &SecretStore, entry: &AuditEntry) -> SecretResult<()> {
    let line = serde_json::to_string(entry).map_err(|e| {
        SecretError::new(
            exit_code::GENERAL,
            format!("cannot serialize audit entry: {e}"),
        )
    })?;
    append_line(&store.audit_path(), &line)
}

// ---------------------------------------------------------------------------
// Issue #695: approver identity binding.
//
// Before this, every decision check compared the `--by` string with
// the expected approver, so any process with a shell - an agent
// included - could pass `--by zc-leader` and the audit log recorded a
// fake approver. Now a decision is signed with the seat's ed25519
// identity key, provisioned per seat at `seat-identity.json` (0600),
// and `verify_signatures` checks each recorded decision against the
// public keys in `approvers.json`. Claiming to be the Leader now
// requires holding the Leader's identity file, not typing a string.
// Records written before signing existed carry no signatures and are
// reported unsigned, never silently trusted.
// ---------------------------------------------------------------------------

/// A seat's signing identity: who this store acts as, plus the key
/// that proves it. Loaded from `seat-identity.json`; the private key
/// never leaves the file except into this struct.
pub struct SeatIdentity {
    pub seat: String,
    signing_key: ed25519_dalek::SigningKey,
}

impl std::fmt::Debug for SeatIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeatIdentity")
            .field("seat", &self.seat)
            .field("public_key", &self.public_key_hex())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct IdentityFile {
    v: u32,
    seat: String,
    /// Lowercase hex of the 32-byte ed25519 seed.
    secret_key: String,
    /// Lowercase hex of the 32-byte public key.
    public_key: String,
}

impl SeatIdentity {
    pub fn public_key_hex(&self) -> String {
        hex_encode(self.signing_key.verifying_key().as_bytes())
    }

    /// Sign one act. The canonical string binds the act, the subject
    /// (request id or secret name), the actor, the timestamp, and the
    /// hash of the record content the act decided on, so a signature
    /// cannot be replayed onto another decision or survive an edit
    /// to the fields it covered.
    pub fn sign_act(
        &self,
        act: &str,
        subject: &str,
        at: &str,
        content_hash: &str,
    ) -> RecordSignature {
        use ed25519_dalek::Signer;
        let msg = canonical_act(act, subject, &self.seat, at, content_hash);
        let sig = self.signing_key.sign(msg.as_bytes());
        RecordSignature {
            act: act.to_string(),
            by: self.seat.clone(),
            at: at.to_string(),
            signature: hex_encode(&sig.to_bytes()),
            content_hash: content_hash.to_string(),
        }
    }
}

fn io_err(e: std::io::Error) -> SecretError {
    SecretError::new(exit_code::GENERAL, format!("secret store io: {e}"))
}

fn json_err(e: serde_json::Error) -> SecretError {
    SecretError::new(exit_code::GENERAL, format!("secret store json: {e}"))
}

fn canonical_act(act: &str, subject: &str, by: &str, at: &str, content_hash: &str) -> String {
    format!("ds7/v1|{act}|{subject}|{by}|{at}|{content_hash}")
}

/// Length-prefixed field join: unambiguous even when a field (a
/// purpose, a reason) contains separators or newlines.
fn canonical_fields(fields: &[&str]) -> String {
    fields
        .iter()
        .map(|f| format!("{}:{}", f.len(), f))
        .collect::<Vec<_>>()
        .join("|")
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    hex_encode(&Sha256::digest(text.as_bytes()))
}

/// Hash of the request fields an act decides on, plus the act's own
/// text (evidence for approve, reason for deny/withdraw/revoke, the
/// replacement request id for rotate, empty for issue). Recomputed
/// from the stored record at verification time, so a post-signing
/// edit to any covered field breaks the signature.
pub fn request_content_hash(req: &SecretRequest, extra: &str) -> String {
    sha256_hex(&canonical_fields(&[
        &req.request_id,
        &req.name,
        req.class.as_str(),
        &req.seat,
        req.task_id.as_deref().unwrap_or(""),
        &req.purpose,
        &req.scope,
        &req.until,
        if req.one_shot { "1" } else { "0" },
        req.broker_action.as_deref().unwrap_or(""),
        &req.requested_by,
        &req.requested_at,
        req.rotates.as_deref().unwrap_or(""),
        extra,
    ]))
}

/// Hash of the registry fields a register act decides on. Computed
/// from the stored entry at verification time; `force` is excluded
/// because the entry does not retain it.
pub fn registry_content_hash(entry: &RegistryEntry) -> String {
    sha256_hex(&canonical_fields(&[
        &entry.name,
        entry.class.as_str(),
        &entry.service,
        &entry.owner,
        &entry.default_until_days.to_string(),
        &entry.rotation_days.to_string(),
        if entry.paid { "1" } else { "0" },
        &entry.reason,
    ]))
}

/// Hash of the fields a deregister act decides on: the entry it
/// closes (name, class, owner survive the update) plus the actor
/// and reason recorded on the updated entry.
pub fn deregister_content_hash(entry: &RegistryEntry, by: &str, reason: &str) -> String {
    sha256_hex(&canonical_fields(&[
        &entry.name,
        entry.class.as_str(),
        &entry.owner,
        by,
        reason,
    ]))
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// Create this store's seat identity. Refuses to overwrite an
/// existing identity: rotating a seat key is a deliberate act (remove
/// the file, re-init, re-register the public key), never a side
/// effect of running init twice.
pub fn init_identity(store: &SecretStore, seat: &str) -> SecretResult<SeatIdentity> {
    let path = store.identity_path();
    if path.exists() {
        return Err(SecretError::conflict(format!(
            "seat identity already exists at {}; remove it deliberately to rotate the key",
            path.display()
        )));
    }
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| {
        SecretError::new(
            exit_code::GENERAL,
            format!("could not draw randomness for the identity key: {e}"),
        )
    })?;
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);
    let identity = SeatIdentity {
        seat: seat.to_string(),
        signing_key,
    };
    let file = IdentityFile {
        v: 1,
        seat: seat.to_string(),
        secret_key: hex_encode(&seed),
        public_key: identity.public_key_hex(),
    };
    ensure_store_dir(&store.dir).map_err(io_err)?;
    write_private_file(
        &path,
        &serde_json::to_string_pretty(&file).map_err(json_err)?,
    )?;
    Ok(identity)
}

/// Load this store's seat identity, if provisioned.
pub fn load_identity(store: &SecretStore) -> SecretResult<Option<SeatIdentity>> {
    let path = store.identity_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(e)),
    };
    let file: IdentityFile = serde_json::from_str(&text).map_err(json_err)?;
    let seed = hex_decode(&file.secret_key)
        .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        .ok_or_else(|| {
            SecretError::validation(format!(
                "seat identity at {} has a malformed secret_key",
                path.display()
            ))
        })?;
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);
    if hex_encode(signing_key.verifying_key().as_bytes()) != file.public_key {
        return Err(SecretError::validation(format!(
            "seat identity at {} does not match its public_key",
            path.display()
        )));
    }
    Ok(Some(SeatIdentity {
        seat: file.seat,
        signing_key,
    }))
}

fn write_private_file(path: &Path, text: &str) -> SecretResult<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(io_err)?;
        f.write_all(text.as_bytes()).map_err(io_err)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, text).map_err(io_err)
    }
}

/// Public keys trusted to sign decisions, by seat name.
pub type ApproverKeys = std::collections::BTreeMap<String, String>;

pub fn load_approvers(store: &SecretStore) -> SecretResult<ApproverKeys> {
    let path = store.approvers_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ApproverKeys::new()),
        Err(e) => return Err(io_err(e)),
    };
    serde_json::from_str(&text).map_err(json_err)
}

/// Register a seat's public key as trusted. Only the Leader or Zen
/// identity registers keys, including the first key on a new store:
/// that first registration anchors every later verification.
pub fn register_approver(
    store: &SecretStore,
    actor: &SeatIdentity,
    seat: &str,
    public_key_hex: &str,
) -> SecretResult<ApproverKeys> {
    let pk = hex_decode(public_key_hex)
        .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        .ok_or_else(|| SecretError::validation("public key must be 64 lowercase hex characters"))?;
    ed25519_dalek::VerifyingKey::from_bytes(&pk).map_err(|e| {
        SecretError::validation(format!("public key is not a valid ed25519 key: {e}"))
    })?;
    let _lock = lock_store(store)?;
    let mut keys = load_approvers(store)?;
    // No bootstrap exception: the first key registered on a store
    // anchors every later verification, so even the first
    // registration is a Leader/Zen act. A seat identity registering
    // its own key as the Leader's would otherwise forge the anchor.
    if actor.seat != LEADER_APPROVER && actor.seat != ZEN_APPROVER {
        return Err(SecretError::forbidden(format!(
            "only '{LEADER_APPROVER}' or '{ZEN_APPROVER}' registers approver keys: '{}' cannot",
            actor.seat
        )));
    }
    keys.insert(seat.to_string(), public_key_hex.to_string());
    ensure_store_dir(&store.dir).map_err(io_err)?;
    write_store_file(
        &store.approvers_path(),
        &serde_json::to_string_pretty(&keys).map_err(json_err)?,
    )
    .map_err(io_err)?;
    Ok(keys)
}

/// The verdict on one recorded act (issue #695).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureStatus {
    /// Signature present and valid for the registered key.
    Valid,
    /// Signature present but does not verify: the record was altered
    /// or the key is wrong.
    Invalid,
    /// The signer has no registered public key, so the signature
    /// cannot be checked.
    UnknownSigner,
    /// A decision exists with no signature at all (legacy record, or
    /// a writer that bypassed the signed path).
    Unsigned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureFinding {
    /// Request id or secret name the act was on.
    pub subject: String,
    pub act: String,
    pub by: String,
    pub status: SignatureStatus,
}

fn check_signature(
    keys: &ApproverKeys,
    subject: &str,
    sig: &RecordSignature,
    expected_hash: &str,
) -> SignatureStatus {
    if sig.content_hash.is_empty() || sig.content_hash != expected_hash {
        return SignatureStatus::Invalid;
    }
    use ed25519_dalek::Verifier;
    let Some(pk_hex) = keys.get(&sig.by) else {
        return SignatureStatus::UnknownSigner;
    };
    let Some(pk) = hex_decode(pk_hex).and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok()) else {
        return SignatureStatus::Invalid;
    };
    let Ok(vk) = ed25519_dalek::VerifyingKey::from_bytes(&pk) else {
        return SignatureStatus::Invalid;
    };
    let Some(sig_bytes) =
        hex_decode(&sig.signature).and_then(|b| <[u8; 64]>::try_from(b.as_slice()).ok())
    else {
        return SignatureStatus::Invalid;
    };
    let signature = ed25519_dalek::Signature::from_bytes(&sig_bytes);
    let msg = canonical_act(&sig.act, subject, &sig.by, &sig.at, &sig.content_hash);
    match vk.verify(msg.as_bytes(), &signature) {
        Ok(()) => SignatureStatus::Valid,
        Err(_) => SignatureStatus::Invalid,
    }
}

/// The content hash a stored signature on this request must carry,
/// recomputed from the record fields the act covered.
fn expected_request_hash(req: &SecretRequest, act: &str, requests: &[SecretRequest]) -> String {
    match act {
        "approve" => request_content_hash(req, req.evidence.as_deref().unwrap_or("")),
        "deny" | "withdraw" | "revoke" => {
            request_content_hash(req, req.deny_reason.as_deref().unwrap_or(""))
        }
        "rotate" => {
            let replacement = requests
                .iter()
                .find(|r| r.rotates.as_deref() == Some(req.request_id.as_str()))
                .map(|r| r.request_id.as_str())
                .unwrap_or("");
            request_content_hash(req, replacement)
        }
        _ => request_content_hash(req, ""),
    }
}

/// Whether the signature's actor/timestamp still match the record
/// fields they claim to cover.
fn signature_fields_match(req: &SecretRequest, sig: &RecordSignature) -> bool {
    match sig.act.as_str() {
        "approve" | "deny" => {
            req.decided_by.as_deref() == Some(sig.by.as_str())
                && req.decided_at.as_deref() == Some(sig.at.as_str())
        }
        // Withdraw records no decided_by; the signer must be the
        // filing seat.
        "withdraw" => req.seat == sig.by,
        "issue" => {
            req.issued_by.as_deref() == Some(sig.by.as_str())
                && req.issued_at.as_deref() == Some(sig.at.as_str())
        }
        "revoke" => req.state == RequestState::Revoked,
        "rotate" => req.grace_until.is_some(),
        _ => true,
    }
}

/// Fail-closed gate check (issue #695): the named act on this
/// request must carry a signature that verifies against the
/// registered approver keys and the record's current content.
/// Unsigned, unknown-signer, and tampered records all refuse.
fn verified_act(
    keys: &ApproverKeys,
    req: &SecretRequest,
    act: &str,
    requests: &[SecretRequest],
) -> Result<(), String> {
    let Some(sig) = req.signatures.iter().find(|s| s.act == act) else {
        return Err(format!("no {act} signature recorded"));
    };
    if !signature_fields_match(req, sig) {
        return Err(format!("{act} signature disagrees with the record fields"));
    }
    match check_signature(
        keys,
        &req.request_id,
        sig,
        &expected_request_hash(req, act, requests),
    ) {
        SignatureStatus::Valid => Ok(()),
        SignatureStatus::Invalid => Err(format!("{act} signature does not verify")),
        SignatureStatus::UnknownSigner => {
            Err(format!("no registered approver key for '{}'", sig.by))
        }
        SignatureStatus::Unsigned => Err(format!("no {act} signature recorded")),
    }
}

/// Check every recorded decision against the registered approver
/// keys. Decided records with no signature for their decision act
/// are reported `Unsigned`; legacy records therefore show up instead
/// of passing silently.
pub fn verify_signatures(store: &SecretStore) -> SecretResult<Vec<SignatureFinding>> {
    let keys = load_approvers(store)?;
    let mut out = Vec::new();
    let requests = load_requests(store)?;
    for req in &requests {
        for sig in &req.signatures {
            // The signature must also match the record fields it
            // claims to cover: a record whose decided_by/decided_at
            // (or issued_by/issued_at) disagrees with its signature,
            // or whose covered content changed after signing, was
            // edited after the act.
            let status = if signature_fields_match(req, sig) {
                check_signature(
                    &keys,
                    &req.request_id,
                    sig,
                    &expected_request_hash(req, &sig.act, &requests),
                )
            } else {
                SignatureStatus::Invalid
            };
            out.push(SignatureFinding {
                subject: req.request_id.clone(),
                act: sig.act.clone(),
                by: sig.by.clone(),
                status,
            });
        }
        if let Some(by) = &req.decided_by {
            let act = match req.state {
                RequestState::Denied => "deny",
                RequestState::Withdrawn => "withdraw",
                _ => "approve",
            };
            if !req.signatures.iter().any(|sg| sg.act == act) {
                out.push(SignatureFinding {
                    subject: req.request_id.clone(),
                    act: act.to_string(),
                    by: by.clone(),
                    status: SignatureStatus::Unsigned,
                });
            }
        }
        if let Some(by) = &req.issued_by
            && !req.signatures.iter().any(|sg| sg.act == "issue")
        {
            out.push(SignatureFinding {
                subject: req.request_id.clone(),
                act: "issue".to_string(),
                by: by.clone(),
                status: SignatureStatus::Unsigned,
            });
        }
    }
    for entry in load_registry(store)? {
        for sig in &entry.signatures {
            let expected = match sig.act.as_str() {
                "register" => registry_content_hash(&entry),
                "deregister" => deregister_content_hash(&entry, &sig.by, &entry.reason),
                _ => String::new(),
            };
            out.push(SignatureFinding {
                subject: entry.name.clone(),
                act: sig.act.clone(),
                by: sig.by.clone(),
                status: check_signature(&keys, &entry.name, sig, &expected),
            });
        }
        if !entry.signatures.iter().any(|sg| sg.act == "register") {
            out.push(SignatureFinding {
                subject: entry.name.clone(),
                act: "register".to_string(),
                by: entry.registered_by.clone(),
                status: SignatureStatus::Unsigned,
            });
        }
    }
    Ok(out)
}

fn audit(
    store: &SecretStore,
    req: &SecretRequest,
    actor: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> SecretResult<()> {
    // Issue #704: the audit log is output too. The entry points
    // redact their inputs before signing, so this is defence in
    // depth for the log writer itself: a value pasted into a reason
    // or evidence is logged as [secret:NAME], never verbatim.
    let reason = redact_env_secrets(store, &[&req.name], reason);
    let evidence = req
        .evidence
        .as_deref()
        .map(|e| redact_env_secrets(store, &[&req.name], e));
    append_audit(
        store,
        &AuditEntry {
            v: 1,
            at: rfc3339(now),
            request_id: req.request_id.clone(),
            name: req.name.clone(),
            seat: req.seat.clone(),
            state: req.state,
            actor: actor.to_string(),
            reason,
            evidence,
        },
    )
}

/// The state a request is effectively in at `now`: an `issued` or
/// `active` issuance past its `until` is `expired`; a live issuance
/// under a deregistered name, or past its rotation grace, is
/// `revoked`. A request that only waits (`requested`, `approved`) past
/// its `until` has lapsed and is `expired` too.
pub fn effective_state(
    req: &SecretRequest,
    now: DateTime<Utc>,
    deregistered: bool,
) -> RequestState {
    // Issue #702: an unparseable until must fail closed. It used to
    // fall back to `now`, so `now > until` was false and the request
    // never expired. Treat it as expired instead.
    let expired = parse_time(&req.until).map_or(true, |until| now > until);
    match req.state {
        RequestState::Requested | RequestState::Approved if expired => RequestState::Expired,
        RequestState::Issued | RequestState::Active => {
            if deregistered {
                RequestState::Revoked
            } else if expired {
                RequestState::Expired
            } else if let Some(grace) = req.grace_until.as_deref() {
                // The grace only exists because a rotation started: once
                // it passes, the old value is dead because a new value
                // replaced it, so the state is `rotated`, not `revoked`.
                match parse_time(grace) {
                    Ok(g) if now > g => RequestState::Rotated,
                    _ => req.state,
                }
            } else {
                req.state
            }
        }
        other => other,
    }
}

/// Input for registering a secret (design section 4.3). Registration
/// is a Leader act, recorded with evidence.
pub struct RegisterInput {
    pub name: String,
    pub class: SecretClass,
    pub service: String,
    pub owner: String,
    pub registered_by: String,
    pub default_until_days: i64,
    pub rotation_days: i64,
    pub paid: bool,
    pub reason: String,
    /// Replace a live registration under the same name. Without it, a
    /// taken name is refused (issue #278): a stale re-run must not
    /// silently move the policy class.
    pub force: bool,
}

/// Validate a registration input without writing anything. Shared by
/// register_secret and preview_register_secret (issue #281).
fn validate_register_input(store: &SecretStore, input: &RegisterInput) -> SecretResult<()> {
    if !valid_secret_name(&input.name) {
        return Err(SecretError::validation(format!(
            "invalid secret name '{}': use upper snake case, starting with a letter, at most {MAX_SECRET_NAME_LEN} characters",
            input.name
        )));
    }
    // Registration is a Leader act (design section 4.3): a seat may
    // propose a registration, only the Leader lands it.
    if input.registered_by != LEADER_APPROVER {
        return Err(SecretError::forbidden(format!(
            "only '{LEADER_APPROVER}' registers a secret: '{}' cannot register '{}'",
            input.registered_by, input.name
        )));
    }
    refuse_shaped("service", &input.service)?;
    refuse_shaped("owner", &input.owner)?;
    refuse_shaped("reason", &input.reason)?;
    if input.service.trim().is_empty() {
        return Err(SecretError::validation(
            "a registration without a service is refused: the missing field is service",
        ));
    }
    if input.owner.trim().is_empty() {
        return Err(SecretError::validation(
            "a registration without an owner is refused: the missing field is owner",
        ));
    }
    if input.reason.trim().is_empty() {
        return Err(SecretError::validation(
            "a registration without a reason is refused: the missing field is reason",
        ));
    }
    if !(1..=MAX_SECRET_DAYS).contains(&input.default_until_days) {
        return Err(SecretError::validation(
            "default_until_days must be between 1 and 36500: every issuance carries an until",
        ));
    }
    if !(1..=MAX_SECRET_DAYS).contains(&input.rotation_days) {
        return Err(SecretError::validation(
            "rotation_days must be between 1 and 36500",
        ));
    }
    // A taken name is refused unless the caller passes --force (issue
    // #278): a stale re-run must not silently move the policy class.
    // A deregistered name is free to re-register.
    let registry = load_registry(store)?;
    let existing = registry.iter().find(|e| e.name == input.name).cloned();
    if let Some(existing) = &existing
        && !existing.deregistered
        && !input.force
    {
        return Err(SecretError::conflict(format!(
            "secret '{}' is already registered (class={}, rotation-days={}); pass --force to replace it",
            input.name,
            existing.class.as_str(),
            existing.rotation_days
        )));
    }
    Ok(())
}

/// Build the registry entry a registration would append, without
/// writing anything. Shared by register_secret and
/// preview_register_secret.
fn build_registry_entry(input: &RegisterInput, now: DateTime<Utc>) -> RegistryEntry {
    RegistryEntry {
        v: 1,
        name: input.name.clone(),
        class: input.class,
        service: input.service.clone(),
        owner: input.owner.clone(),
        registered_by: input.registered_by.clone(),
        registered_at: rfc3339(now),
        default_until_days: input.default_until_days,
        rotation_days: input.rotation_days,
        paid: input.paid,
        reason: input.reason.clone(),
        deregistered: false,
        signatures: Vec::new(),
    }
}

/// Register a secret name. A request naming an unregistered name is
/// refused; a typo'd name fails closed instead of matching something
/// near it, because names match exactly and nothing else.
pub fn register_secret(
    store: &SecretStore,
    input: RegisterInput,
    now: DateTime<Utc>,
) -> SecretResult<RegistryEntry> {
    register_secret_inner(store, input, now, None)
}

/// Signed register (issue #695): the input's `registered_by` must be
/// the identity's seat.
pub fn register_secret_signed(
    store: &SecretStore,
    input: RegisterInput,
    identity: &SeatIdentity,
    now: DateTime<Utc>,
) -> SecretResult<RegistryEntry> {
    if input.registered_by != identity.seat {
        return Err(SecretError::forbidden(format!(
            "registered_by '{}' does not match the signing identity '{}'",
            input.registered_by, identity.seat
        )));
    }
    register_secret_inner(store, input, now, Some(identity))
}

fn register_secret_inner(
    store: &SecretStore,
    input: RegisterInput,
    now: DateTime<Utc>,
    signer: Option<&SeatIdentity>,
) -> SecretResult<RegistryEntry> {
    let _lock = lock_store(store)?;
    validate_register_input(store, &input)?;
    // Issue #704: after the shaped check inside validation (a shaped
    // value is refused outright) and before the entry is built and
    // signed, so an unshaped pasted value never reaches the registry.
    let mut input = input;
    input.reason = redact_env_secrets(store, &[&input.name], &input.reason);
    let mut entry = build_registry_entry(&input, now);
    if let Some(identity) = signer {
        let hash = registry_content_hash(&entry);
        entry.signatures.push(identity.sign_act(
            "register",
            &entry.name.clone(),
            &rfc3339(now),
            &hash,
        ));
    }
    // --force replaces the live card in place, so the file keeps
    // one card per name instead of a shadow card. Only reachable
    // with --force: validate refuses a taken live name otherwise.
    let registry = load_registry(store)?;
    if registry
        .iter()
        .any(|e| e.name == entry.name && !e.deregistered)
    {
        let mut entries = registry;
        if let Some(slot) = entries.iter_mut().find(|e| e.name == entry.name) {
            *slot = entry.clone();
        }
        write_registry(store, &entries)?;
        return Ok(entry);
    }
    let line = serde_json::to_string(&entry).map_err(|e| {
        SecretError::new(
            exit_code::GENERAL,
            format!("cannot serialize registry entry: {e}"),
        )
    })?;
    append_line(&store.registry_path(), &line)?;
    Ok(entry)
}

/// Preview of register_secret: validate the input and return the entry
/// that would be appended plus the existing entry for the same name
/// (if any), without writing anything (issue #281 --dry-run).
pub fn preview_register_secret(
    store: &SecretStore,
    input: &RegisterInput,
    now: DateTime<Utc>,
) -> SecretResult<(RegistryEntry, Option<RegistryEntry>)> {
    validate_register_input(store, input)?;
    let mut entry = build_registry_entry(input, now);
    // Issue #704: a --dry-run preview prints the entry, so it must
    // not echo a pasted value back either.
    entry.reason = redact_env_secrets(store, &[&entry.name], &entry.reason);
    let existing = load_registry(store)?
        .into_iter()
        .find(|e| e.name == entry.name);
    Ok((entry, existing))
}

/// Deregister a secret name: a new registry line marks it deregistered,
/// and every live issuance under it is revoked at once (criterion 10).
/// The request records stay, so a revoked secret's history is
/// explainable.
pub fn deregister_secret(
    store: &SecretStore,
    name: &str,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> SecretResult<RegistryEntry> {
    deregister_secret_inner(store, name, by, reason, now, None)
}

/// Signed deregister (issue #695).
pub fn deregister_secret_signed(
    store: &SecretStore,
    name: &str,
    identity: &SeatIdentity,
    reason: &str,
    now: DateTime<Utc>,
) -> SecretResult<RegistryEntry> {
    deregister_secret_inner(store, name, &identity.seat, reason, now, Some(identity))
}

fn deregister_secret_inner(
    store: &SecretStore,
    name: &str,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
    signer: Option<&SeatIdentity>,
) -> SecretResult<RegistryEntry> {
    let _lock = lock_store(store)?;
    let registry = load_registry(store)?;
    let Some(entry) = registry.iter().find(|e| e.name == name).cloned() else {
        return Err(SecretError::not_found(format!(
            "secret '{name}' is not in the registry; register it before deregistering it"
        )));
    };
    if entry.deregistered {
        return Err(SecretError::conflict(format!(
            "secret '{name}' is already deregistered"
        )));
    }
    // Deregistration is a registration line, so the same Leader-only
    // rule applies (design section 4.3).
    if by != LEADER_APPROVER {
        return Err(SecretError::forbidden(format!(
            "only '{LEADER_APPROVER}' deregisters a secret: '{by}' cannot deregister '{name}'"
        )));
    }
    refuse_shaped("reason", reason)?;
    // Issue #704: redact before the hash and the stored reason, so an
    // unshaped pasted value never reaches the registry.
    let reason = redact_env_secrets(store, &[name], reason);
    let mut updated = entry.clone();
    updated.deregistered = true;
    updated.registered_by = by.to_string();
    updated.registered_at = rfc3339(now);
    updated.reason = reason.clone();
    if let Some(identity) = signer {
        let hash = deregister_content_hash(&entry, by, &reason);
        updated
            .signatures
            .push(identity.sign_act("deregister", name, &rfc3339(now), &hash));
    }
    let line = serde_json::to_string(&updated).map_err(|e| {
        SecretError::new(
            exit_code::GENERAL,
            format!("cannot serialize registry entry: {e}"),
        )
    })?;
    append_line(&store.registry_path(), &line)?;
    let requests = load_requests(store)?;
    for req in requests
        .iter()
        .filter(|r| r.name == name)
        .filter(|r| matches!(r.state, RequestState::Issued | RequestState::Active))
    {
        let mut revoked = req.clone();
        revoked.state = RequestState::Revoked;
        revoked.deny_reason = Some(format!("secret '{name}' deregistered"));
        append_request(store, &revoked)?;
        audit(
            store,
            &revoked,
            by,
            "secret deregistered; live issuance revoked",
            now,
        )?;
    }
    Ok(updated)
}

/// Input for filing a secret request (design section 4.4).
pub struct RequestInput {
    pub name: String,
    pub seat: String,
    pub task_id: Option<String>,
    pub purpose: String,
    pub scope: String,
    /// RFC 3339 timestamp. Mandatory: there is no request "for general
    /// use" and no request without an end date.
    pub until: String,
    pub one_shot: bool,
    /// Required for a user-class secret: the broker action the work
    /// needs. A user secret is never requested by name alone as if it
    /// were a seat secret.
    pub broker_action: Option<String>,
}

fn next_request_id(requests: &[SecretRequest], now: DateTime<Utc>) -> String {
    let day = now.format("%Y%m%d").to_string();
    let prefix = format!("sr-{day}-");
    let count = requests
        .iter()
        .filter(|r| r.request_id.starts_with(&prefix))
        .count();
    format!("{prefix}{:03}", count + 1)
}

/// D2: the longest `until` a new request for this entry may carry.
/// A one-shot issuance and a user-class broker grant live at most 24
/// hours, even when the registry default for the secret is longer;
/// anything else lives at most the registry default. The registry
/// default is at least 1 day by construction, so the 24-hour cap is
/// always the binding one when it applies.
fn max_until(
    entry: &RegistryEntry,
    one_shot: bool,
    now: DateTime<Utc>,
) -> SecretResult<DateTime<Utc>> {
    let default_until = add_days(now, entry.default_until_days)?;
    let short_cap = if one_shot {
        now + Duration::hours(ONE_SHOT_LIFETIME_HOURS)
    } else if entry.class == SecretClass::User {
        now + Duration::hours(BROKER_GRANT_LIFETIME_HOURS)
    } else {
        return Ok(default_until);
    };
    Ok(default_until.min(short_cap))
}

/// File a request (state: `requested`). Refused without seat, purpose,
/// scope, or until; refused for an unregistered name; refused for a user/Zen
/// secret asked as a value; refused when a field carries a
/// secret-shaped value. Prints nothing; the caller reports the id.
pub fn request_secret(
    store: &SecretStore,
    input: RequestInput,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    let _lock = lock_store(store)?;
    if !valid_secret_name(&input.name) {
        return Err(SecretError::validation(format!(
            "invalid secret name '{}': use upper snake case, starting with a letter",
            input.name
        )));
    }
    let registry = load_registry(store)?;
    let Some(entry) = registry.iter().find(|e| e.name == input.name) else {
        return Err(SecretError::validation(format!(
            "unknown-secret: '{}' is not in the registry; the registry is the place to fix it",
            input.name
        )));
    };
    if entry.deregistered {
        return Err(SecretError::validation(format!(
            "secret '{}' is deregistered; it refuses all new requests",
            input.name
        )));
    }
    if input.seat.trim().is_empty() {
        return Err(SecretError::validation(
            "a request without a seat is refused: the missing field is seat",
        ));
    }
    if input.purpose.trim().is_empty() {
        return Err(SecretError::validation(
            "a request without a purpose is refused: the missing field is purpose",
        ));
    }
    if input.scope.trim().is_empty() {
        return Err(SecretError::validation(
            "a request without a scope is refused: the missing field is scope",
        ));
    }
    if input.until.trim().is_empty() {
        return Err(SecretError::validation(
            "a request without an until is refused: the missing field is until",
        ));
    }
    let until = parse_time(&input.until)?;
    if until <= now {
        return Err(SecretError::validation(format!(
            "a request with a past until is refused: until {} has already passed",
            input.until
        )));
    }
    // A request may ask for less, never for more than the registry
    // default for that secret without a Leader decision (D2). A
    // one-shot issuance or a broker grant is refused past 24 hours
    // even when the registry default is longer (F1): the constants
    // above are the cap, not a comment.
    if input.one_shot || entry.class == SecretClass::User {
        let kind = if input.one_shot {
            "one-shot"
        } else {
            "broker grant"
        };
        let cap = max_until(entry, input.one_shot, now)?;
        if until > cap {
            return Err(SecretError::validation(format!(
                "lifetime-exceeds-24h: until {} is past the 24-hour limit for a {kind} of '{}'; ask for less, or get a Leader decision",
                input.until, input.name
            )));
        }
    }
    let default_until = add_days(now, entry.default_until_days)?;
    if until > default_until {
        return Err(SecretError::validation(format!(
            "lifetime-exceeds-default: until {} is past the registry default of {} days for '{}'; ask for less, or get a Leader decision",
            input.until, entry.default_until_days, input.name
        )));
    }
    // A user/Zen secret asked as a value is refused with the class
    // named. An unknown class is treated as user class until
    // registered, and the registry is the only source of the class,
    // so reaching here with class user means the name is known.
    if entry.class == SecretClass::User
        && input
            .broker_action
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
    {
        return Err(SecretError::validation(
            "refused: a user-class secret is never issued as a value; name the broker action the work needs",
        ));
    }
    refuse_shaped("purpose", &input.purpose)?;
    refuse_shaped("scope", &input.scope)?;
    refuse_shaped_opt("broker_action", input.broker_action.as_deref())?;
    refuse_shaped_opt("task_id", input.task_id.as_deref())?;
    // Issue #704: after the shaped check (a shaped value is refused
    // outright) and before storage, so an unshaped pasted value never
    // reaches the requests file.
    let mut input = input;
    input.purpose = redact_env_secrets(store, &[&input.name], &input.purpose);
    input.scope = redact_env_secrets(store, &[&input.name], &input.scope);
    let requests = load_requests(store)?;
    let req = SecretRequest {
        v: 1,
        request_id: next_request_id(&requests, now),
        name: input.name,
        class: entry.class,
        seat: input.seat.clone(),
        task_id: input.task_id,
        purpose: input.purpose,
        scope: input.scope,
        until: rfc3339(until),
        state: RequestState::Requested,
        requested_at: rfc3339(now),
        requested_by: input.seat.clone(),
        decided_by: None,
        decided_at: None,
        evidence: None,
        deny_reason: None,
        one_shot: input.one_shot,
        broker_action: input.broker_action,
        issued_by: None,
        issued_at: None,
        vault_entry: None,
        rotates: None,
        grace_until: None,
        consumed_at: None,
        signatures: Vec::new(),
    };
    append_request(store, &req)?;
    audit(store, &req, &req.requested_by, "request filed", now)?;
    Ok(req)
}

fn load_request(store: &SecretStore, request_id: &str) -> SecretResult<SecretRequest> {
    let requests = load_requests(store)?;
    requests
        .into_iter()
        .find(|r| r.request_id == request_id)
        .ok_or_else(|| SecretError::not_found(format!("request '{request_id}' not found")))
}

/// The approver the D1 rule requires for a request: the Leader for a
/// seat secret, Zen for a user-class secret or a paid-use secret.
fn required_approver(req: &SecretRequest, registry: &[RegistryEntry]) -> &'static str {
    let paid = registry
        .iter()
        .find(|e| e.name == req.name)
        .map(|e| e.paid)
        .unwrap_or(false);
    if req.class == SecretClass::User || paid {
        ZEN_APPROVER
    } else {
        LEADER_APPROVER
    }
}

/// Move a request to `approved` (D1). Refused when the approver is the
/// requesting seat (exit 5), or when the approver lacks the authority
/// for the secret class (exit 5).
/// Validate an approval without writing anything: the request must
/// exist, be requested, not be the approver's own, be approved by the
/// right approver, carry shaped evidence, and not have expired. Shared
/// by approve_secret and preview_approve_secret (issue #281).
fn validate_approve(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    evidence: &str,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    let req = load_request(store, request_id)?;
    if req.state != RequestState::Requested {
        return Err(SecretError::conflict(format!(
            "request '{request_id}' is {} and cannot be approved; only a requested request can be approved",
            req.state.as_str()
        )));
    }
    if by == req.seat {
        return Err(SecretError::forbidden(format!(
            "a seat never approves its own request: '{by}' filed request '{request_id}'"
        )));
    }
    let registry = load_registry(store)?;
    let required = required_approver(&req, &registry);
    if by != required {
        return Err(SecretError::forbidden(format!(
            "approver '{by}' lacks the authority for this request: a {} secret is approved by '{required}'",
            req.class.as_str()
        )));
    }
    refuse_shaped("evidence", evidence)?;
    let until = parse_time(&req.until)?;
    if now > until {
        return Err(SecretError::conflict(format!(
            "request '{request_id}' has expired: its until {} has passed",
            req.until
        )));
    }
    Ok(req)
}

pub fn approve_secret(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    evidence: &str,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    approve_secret_inner(store, request_id, by, evidence, now, None)
}

/// Signed approve (issue #695): the approver is the identity's seat,
/// and the decision carries its signature.
pub fn approve_secret_signed(
    store: &SecretStore,
    request_id: &str,
    identity: &SeatIdentity,
    evidence: &str,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    approve_secret_inner(
        store,
        request_id,
        &identity.seat,
        evidence,
        now,
        Some(identity),
    )
}

fn approve_secret_inner(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    evidence: &str,
    now: DateTime<Utc>,
    signer: Option<&SeatIdentity>,
) -> SecretResult<SecretRequest> {
    let _lock = lock_store(store)?;
    let mut req = validate_approve(store, request_id, by, evidence, now)?;
    // Issue #704: redact after validation (a shaped value is refused
    // there) and before the hash, so an unshaped pasted value never
    // reaches the requests file.
    let evidence = redact_env_secrets(store, &[&req.name], evidence);
    if let Some(identity) = signer {
        let hash = request_content_hash(&req, &evidence);
        req.signatures
            .push(identity.sign_act("approve", request_id, &rfc3339(now), &hash));
    }
    req.state = RequestState::Approved;
    req.decided_by = Some(by.to_string());
    req.decided_at = Some(rfc3339(now));
    req.evidence = Some(evidence);
    append_request(store, &req)?;
    audit(store, &req, by, "request approved", now)?;
    Ok(req)
}

/// Preview of approve_secret: validate the approval and return the
/// request as it would look approved, without writing anything
/// (issue #281 --dry-run).
pub fn preview_approve_secret(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    evidence: &str,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    let mut req = validate_approve(store, request_id, by, evidence, now)?;
    // Issue #704: a --dry-run preview prints the record, so it must
    // not echo a pasted value back either.
    let evidence = redact_env_secrets(store, &[&req.name], evidence);
    req.state = RequestState::Approved;
    req.decided_by = Some(by.to_string());
    req.decided_at = Some(rfc3339(now));
    req.evidence = Some(evidence);
    Ok(req)
}

/// Move a request to `denied`, with the reason named. Only the
/// approver for the secret class denies (design section 4.4: the
/// `denied` actor is "the approver", the same D1 authority as
/// `approve`). A denied request is never re-approved in place: the
/// seat files a new request.
pub fn deny_secret(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    deny_secret_inner(store, request_id, by, reason, now, None)
}

/// Signed deny (issue #695).
pub fn deny_secret_signed(
    store: &SecretStore,
    request_id: &str,
    identity: &SeatIdentity,
    reason: &str,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    deny_secret_inner(
        store,
        request_id,
        &identity.seat,
        reason,
        now,
        Some(identity),
    )
}

fn deny_secret_inner(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
    signer: Option<&SeatIdentity>,
) -> SecretResult<SecretRequest> {
    let _lock = lock_store(store)?;
    let mut req = load_request(store, request_id)?;
    if req.state != RequestState::Requested {
        return Err(SecretError::conflict(format!(
            "request '{request_id}' is {} and cannot be denied; only a requested request can be denied",
            req.state.as_str()
        )));
    }
    let registry = load_registry(store)?;
    let required = required_approver(&req, &registry);
    if by != required {
        return Err(SecretError::forbidden(format!(
            "denier '{by}' lacks the authority for this request: a {} secret is denied by '{required}'",
            req.class.as_str()
        )));
    }
    refuse_shaped("reason", reason)?;
    // Issue #704: redact after the shaped check and before the hash,
    // so an unshaped pasted value never reaches the requests file.
    let reason = redact_env_secrets(store, &[&req.name], reason);
    if let Some(identity) = signer {
        let hash = request_content_hash(&req, &reason);
        req.signatures
            .push(identity.sign_act("deny", request_id, &rfc3339(now), &hash));
    }
    req.state = RequestState::Denied;
    req.decided_by = Some(by.to_string());
    req.decided_at = Some(rfc3339(now));
    req.deny_reason = Some(reason.clone());
    append_request(store, &req)?;
    audit(store, &req, by, &reason, now)?;
    Ok(req)
}

/// Withdraw a request (follow-up F1, Leader tin 8174): the requesting
/// seat takes back its own request while it is still undecided. Only
/// from `requested`, and only by the seat that filed it (exit 5
/// otherwise): the Leader denies instead of withdrawing, and any
/// other seat has no act of its own on the request. A withdrawn
/// request is terminal: it is never approved, denied, issued, or
/// revoked afterwards, and the seat files a new request if it still
/// needs the secret. An approved request cannot be withdrawn - it
/// lapses at its `until` - and a live issuance is ended by `revoke`,
/// not by withdraw. The reason is recorded in `deny_reason`, the
/// terminal-reason field, and in the audit line.
pub fn withdraw_secret(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    withdraw_secret_inner(store, request_id, by, reason, now, None)
}

/// Signed withdraw (issue #695): the identity seat must be the
/// requesting seat, which the inner check enforces on `by`.
pub fn withdraw_secret_signed(
    store: &SecretStore,
    request_id: &str,
    identity: &SeatIdentity,
    reason: &str,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    withdraw_secret_inner(
        store,
        request_id,
        &identity.seat,
        reason,
        now,
        Some(identity),
    )
}

fn withdraw_secret_inner(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
    signer: Option<&SeatIdentity>,
) -> SecretResult<SecretRequest> {
    let _lock = lock_store(store)?;
    let mut req = load_request(store, request_id)?;
    if req.state != RequestState::Requested {
        return Err(SecretError::conflict(format!(
            "request '{request_id}' is {} and cannot be withdrawn; only a requested request can be withdrawn",
            req.state.as_str()
        )));
    }
    if by != req.seat {
        return Err(SecretError::forbidden(format!(
            "only the requesting seat '{}' withdraws request '{request_id}': '{by}' did not file it",
            req.seat
        )));
    }
    refuse_shaped("reason", reason)?;
    // Issue #704: redact after the shaped check and before the hash,
    // so an unshaped pasted value never reaches the requests file.
    let reason = redact_env_secrets(store, &[&req.name], reason);
    if let Some(identity) = signer {
        let hash = request_content_hash(&req, &reason);
        req.signatures
            .push(identity.sign_act("withdraw", request_id, &rfc3339(now), &hash));
    }
    req.state = RequestState::Withdrawn;
    req.deny_reason = Some(reason.clone());
    append_request(store, &req)?;
    audit(store, &req, by, &reason, now)?;
    Ok(req)
}

/// The check that gates issuance (design section 4.5, step 1): the
/// request must be `approved`, the name registered and not
/// deregistered, and the `until` still in the future. Until the DS-5
/// grant store exists, the approval recorded here is the ALLOW
/// evidence; see the module docs.
pub fn check_issue(
    store: &SecretStore,
    req: &SecretRequest,
    now: DateTime<Utc>,
) -> SecretResult<CheckOutcome> {
    if req.state != RequestState::Approved {
        return Ok(CheckOutcome {
            allowed: false,
            reason: format!(
                "not approved: request '{}' is {}",
                req.request_id,
                req.state.as_str()
            ),
        });
    }
    let registry = load_registry(store)?;
    match registry.iter().find(|e| e.name == req.name) {
        None => Ok(CheckOutcome {
            allowed: false,
            reason: format!("unknown-secret: '{}' is not in the registry", req.name),
        }),
        Some(entry) if entry.deregistered => Ok(CheckOutcome {
            allowed: false,
            reason: format!("deregistered: secret '{}' is deregistered", req.name),
        }),
        Some(_) => {
            let until = parse_time(&req.until)?;
            if now > until {
                return Ok(CheckOutcome {
                    allowed: false,
                    reason: format!("expired: until {} has passed", req.until),
                });
            }
            // Issue #695: an approval that does not verify against
            // the registered approver keys and the record's current
            // content never issues, however it got into the store.
            let keys = load_approvers(store)?;
            let requests = load_requests(store)?;
            if let Err(reason) = verified_act(&keys, req, "approve", &requests) {
                return Ok(CheckOutcome {
                    allowed: false,
                    reason: format!("unverified-approval: {reason}"),
                });
            }
            Ok(CheckOutcome {
                allowed: true,
                reason: format!("approved by {}", req.decided_by.as_deref().unwrap_or("?")),
            })
        }
    }
}

/// Record the issuance (state: `issued`). The issuer is the human who
/// placed the value; the command records the act, it does not carry
/// the value (D3). Refused when the issuance check does not ALLOW, and
/// when the issuer is the requesting seat. For a user-class secret the
/// issuance is a broker grant: no value is placed, so no Vault entry
/// is recorded.
pub fn issue_secret(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    issue_secret_inner(store, request_id, by, now, None)
}

/// Signed issue (issue #695).
pub fn issue_secret_signed(
    store: &SecretStore,
    request_id: &str,
    identity: &SeatIdentity,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    issue_secret_inner(store, request_id, &identity.seat, now, Some(identity))
}

fn issue_secret_inner(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    now: DateTime<Utc>,
    signer: Option<&SeatIdentity>,
) -> SecretResult<SecretRequest> {
    let _lock = lock_store(store)?;
    let mut req = load_request(store, request_id)?;
    if by != LEADER_APPROVER && by != OPERATOR_ISSUER {
        return Err(SecretError::forbidden(format!(
            "issuer '{by}' cannot place a secret value: only '{LEADER_APPROVER}' or '{OPERATOR_ISSUER}' issues"
        )));
    }
    if by == req.seat {
        return Err(SecretError::forbidden(format!(
            "a seat never issues its own secret: '{by}' filed request '{request_id}'"
        )));
    }
    let check = check_issue(store, &req, now)?;
    if !check.allowed {
        return Err(SecretError::conflict(format!(
            "issuance refused for request '{request_id}': {}",
            check.reason
        )));
    }
    req.state = RequestState::Issued;
    req.issued_by = Some(by.to_string());
    req.issued_at = Some(rfc3339(now));
    // D4: one Vault entry per (secret, seat) pair. A user-class broker
    // grant issues no value, so it records no entry.
    if req.class == SecretClass::Seat {
        req.vault_entry = Some(format!("{}:{}", req.name, req.seat));
    }
    if let Some(identity) = signer {
        let hash = request_content_hash(&req, "");
        req.signatures
            .push(identity.sign_act("issue", request_id, &rfc3339(now), &hash));
    }
    append_request(store, &req)?;
    let reason = if req.class == SecretClass::User {
        "broker grant issued; no value placed"
    } else {
        "value placed in the seat runtime; see Vault entry"
    };
    audit(store, &req, by, reason, now)?;
    Ok(req)
}

/// Move a live issuance to `revoked`. Immediate: the next check
/// refuses. Only the issuer who placed the value, or the Leader,
/// revokes (design sections 4.4 and 4.7: "the issuer or the Leader") -
/// and, for a user-class broker grant, Zen too (follow-up F2, Leader
/// tin 8174): Zen owns the credential the grant touches, so he can
/// cut the grant off directly instead of asking the issuer or the
/// Leader. A seat-class issuance is unchanged: Zen cannot revoke it.
/// Revocation never deletes the request record.
pub fn revoke_secret(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    revoke_secret_inner(store, request_id, by, reason, now, None)
}

/// Signed revoke (issue #695).
pub fn revoke_secret_signed(
    store: &SecretStore,
    request_id: &str,
    identity: &SeatIdentity,
    reason: &str,
    now: DateTime<Utc>,
) -> SecretResult<SecretRequest> {
    revoke_secret_inner(
        store,
        request_id,
        &identity.seat,
        reason,
        now,
        Some(identity),
    )
}

fn revoke_secret_inner(
    store: &SecretStore,
    request_id: &str,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
    signer: Option<&SeatIdentity>,
) -> SecretResult<SecretRequest> {
    let _lock = lock_store(store)?;
    let mut req = load_request(store, request_id)?;
    if !matches!(req.state, RequestState::Issued | RequestState::Active) {
        return Err(SecretError::conflict(format!(
            "request '{request_id}' is {} and has no live issuance to revoke",
            req.state.as_str()
        )));
    }
    let issuer = req.issued_by.as_deref().unwrap_or("");
    // F2: Zen revokes a user-class broker grant directly. The class
    // check keeps this closed for seat secrets, where Zen is still
    // refused (the issuer or the Leader revokes those).
    let zen_may_revoke = req.class == SecretClass::User && by == ZEN_APPROVER;
    if by != issuer && by != LEADER_APPROVER && !zen_may_revoke {
        let allowed = if req.class == SecretClass::User {
            format!(
                "only the issuer '{issuer}', '{LEADER_APPROVER}', or '{ZEN_APPROVER}' (for a user-class broker grant) revokes"
            )
        } else {
            format!("only the issuer '{issuer}' or '{LEADER_APPROVER}' revokes")
        };
        return Err(SecretError::forbidden(format!(
            "revoker '{by}' cannot revoke request '{request_id}': {allowed}"
        )));
    }
    refuse_shaped("reason", reason)?;
    // Issue #704: redact after the shaped check and before the hash,
    // so an unshaped pasted value never reaches the requests file.
    let reason = redact_env_secrets(store, &[&req.name], reason);
    if let Some(identity) = signer {
        let hash = request_content_hash(&req, &reason);
        req.signatures
            .push(identity.sign_act("revoke", request_id, &rfc3339(now), &hash));
    }
    req.state = RequestState::Revoked;
    req.deny_reason = Some(reason.clone());
    append_request(store, &req)?;
    audit(store, &req, by, &reason, now)?;
    Ok(req)
}

/// Start a rotation (design section 4.7): one new request per live
/// issuance, each linked to its old issuance by `rotates`, and every
/// old issuance stays live only until the end of the rotation grace
/// period (D2, 24 hours), after which the check refuses it. Issue
/// #699: rotating only the latest issuance left the other seats on
/// the old value past grace, so a compromised key was never actually
/// revoked - every live issuance rotates. The new values are issued
/// under the new requests once they are approved and issued; this
/// function files the requests, it does not place values.
pub fn rotate_secret(
    store: &SecretStore,
    name: &str,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> SecretResult<Vec<SecretRequest>> {
    rotate_secret_inner(store, name, by, reason, now, None)
}

/// Signed rotate (issue #695): each signature covers its old
/// request id and lands on that old record.
pub fn rotate_secret_signed(
    store: &SecretStore,
    name: &str,
    identity: &SeatIdentity,
    reason: &str,
    now: DateTime<Utc>,
) -> SecretResult<Vec<SecretRequest>> {
    rotate_secret_inner(store, name, &identity.seat, reason, now, Some(identity))
}

fn rotate_secret_inner(
    store: &SecretStore,
    name: &str,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
    signer: Option<&SeatIdentity>,
) -> SecretResult<Vec<SecretRequest>> {
    let _lock = lock_store(store)?;
    let registry = load_registry(store)?;
    let Some(entry) = registry.iter().find(|e| e.name == name).cloned() else {
        return Err(SecretError::not_found(format!(
            "secret '{name}' is not in the registry"
        )));
    };
    if entry.deregistered {
        return Err(SecretError::validation(format!(
            "secret '{name}' is deregistered; it cannot be rotated"
        )));
    }
    if by != entry.owner && by != LEADER_APPROVER {
        return Err(SecretError::forbidden(format!(
            "only the owner '{}' or '{LEADER_APPROVER}' rotates secret '{name}'",
            entry.owner
        )));
    }
    refuse_shaped("reason", reason)?;
    let mut requests = load_requests(store)?;
    // Issue #699: every live issuance rotates, not just the latest
    // one. Oldest first, so the replacement order is deterministic.
    let mut live: Vec<SecretRequest> = requests
        .iter()
        .filter(|r| r.name == name)
        .filter(|r| {
            matches!(
                effective_state(r, now, false),
                RequestState::Issued | RequestState::Active
            )
        })
        .cloned()
        .collect();
    if live.is_empty() {
        return Err(SecretError::conflict(format!(
            "secret '{name}' has no live issuance to rotate"
        )));
    }
    live.sort_by(|a, b| {
        a.requested_at
            .cmp(&b.requested_at)
            .then_with(|| a.request_id.cmp(&b.request_id))
    });
    // The new requests carry the same cap as fresh requests: a
    // broker grant rotated here lives at most 24 hours (D2, F1).
    let until = max_until(&entry, false, now)?;
    let grace = rfc3339(now + Duration::hours(ROTATION_GRACE_HOURS));
    let mut new_reqs = Vec::new();
    for mut old in live {
        old.grace_until = Some(grace.clone());
        let new_request_id = next_request_id(&requests, now);
        if let Some(identity) = signer {
            let hash = request_content_hash(&old, &new_request_id);
            old.signatures.push(identity.sign_act(
                "rotate",
                &old.request_id.clone(),
                &rfc3339(now),
                &hash,
            ));
        }
        append_request(store, &old)?;
        audit(
            store,
            &old,
            by,
            &format!(
                "rotation started; grace until {}",
                old.grace_until.as_deref().unwrap_or("?")
            ),
            now,
        )?;
        let new_req = SecretRequest {
            v: 1,
            request_id: new_request_id,
            name: name.to_string(),
            class: entry.class,
            seat: old.seat.clone(),
            task_id: old.task_id.clone(),
            purpose: format!("rotation of {}", old.request_id),
            scope: old.scope.clone(),
            until: rfc3339(until),
            state: RequestState::Requested,
            requested_at: rfc3339(now),
            requested_by: by.to_string(),
            decided_by: None,
            decided_at: None,
            evidence: None,
            deny_reason: None,
            one_shot: false,
            broker_action: old.broker_action.clone(),
            issued_by: None,
            issued_at: None,
            vault_entry: None,
            rotates: Some(old.request_id.clone()),
            grace_until: None,
            consumed_at: None,
            signatures: Vec::new(),
        };
        append_request(store, &new_req)?;
        audit(store, &new_req, by, reason, now)?;
        requests.push(new_req.clone());
        new_reqs.push(new_req);
    }
    Ok(new_reqs)
}

/// The check that gates a use of an issued secret (design section 5.1).
/// A probe: it never consumes a one-shot issuance and never writes.
/// It re-reads the files every time, so a revocation is immediate.
/// The caller names the seat presenting the value: a secret issued to
/// one seat is not usable by another.
pub fn check_use(
    store: &SecretStore,
    request_id: &str,
    seat: &str,
    now: DateTime<Utc>,
) -> SecretResult<CheckOutcome> {
    let req = load_request(store, request_id)?;
    let registry = load_registry(store)?;
    let deregistered = registry
        .iter()
        .find(|e| e.name == req.name)
        .map(|e| e.deregistered)
        .unwrap_or(true);
    if deregistered {
        return Ok(CheckOutcome {
            allowed: false,
            reason: format!("deregistered: secret '{}' is deregistered", req.name),
        });
    }
    if req.seat != seat {
        return Ok(CheckOutcome {
            allowed: false,
            reason: format!(
                "wrong seat: request '{}' was issued to '{}', not '{seat}'",
                req.request_id, req.seat
            ),
        });
    }
    match effective_state(&req, now, false) {
        RequestState::Issued | RequestState::Active => {
            // Issue #695: a live issuance is usable only while its
            // approval and issuance signatures verify against the
            // registered keys and the record's current content.
            let keys = load_approvers(store)?;
            let requests = load_requests(store)?;
            for act in ["approve", "issue"] {
                if let Err(reason) = verified_act(&keys, &req, act, &requests) {
                    return Ok(CheckOutcome {
                        allowed: false,
                        reason: format!("unverified-issuance: {reason}"),
                    });
                }
            }
            if req.one_shot && req.consumed_at.is_some() {
                Ok(CheckOutcome {
                    allowed: false,
                    reason: format!(
                        "one-shot consumed: request '{}' was consumed at {}",
                        req.request_id,
                        req.consumed_at.as_deref().unwrap_or("?")
                    ),
                })
            } else {
                Ok(CheckOutcome {
                    allowed: true,
                    reason: format!("live issuance until {}", req.until),
                })
            }
        }
        RequestState::Expired => Ok(CheckOutcome {
            allowed: false,
            reason: format!("expired: until {} has passed", req.until),
        }),
        RequestState::Revoked => Ok(CheckOutcome {
            allowed: false,
            reason: format!(
                "revoked: {}",
                req.deny_reason.as_deref().unwrap_or("revoked")
            ),
        }),
        RequestState::Rotated => Ok(CheckOutcome {
            allowed: false,
            reason: format!(
                "rotated: a new value replaced this one; rotation grace ended at {}",
                req.grace_until.as_deref().unwrap_or("?")
            ),
        }),
        other => Ok(CheckOutcome {
            allowed: false,
            reason: format!(
                "not issued: request '{}' is {}",
                req.request_id,
                other.as_str()
            ),
        }),
    }
}

/// Record a real use of an issued secret. A probe (`check_use`) never
/// calls this. The first use moves `issued` to `active`; a one-shot
/// issuance is consumed by this use and then revoked, so a second use
/// is a `DENY` (criterion 7).
/// Holds the store lock across the check and the append, so two
/// concurrent uses cannot both consume a one-shot issuance.
pub fn record_use(
    store: &SecretStore,
    request_id: &str,
    seat: &str,
    now: DateTime<Utc>,
) -> SecretResult<UseOutcome> {
    // The lock makes check-then-append atomic (issue #319): every
    // writer holds it, so the state checked here cannot change before
    // the append below lands. A revoke or a first use of a one-shot
    // landing in between is now seen, not ignored.
    let _lock = lock_store(store)?;
    let check = check_use(store, request_id, seat, now)?;
    if !check.allowed {
        return Err(SecretError::forbidden(format!(
            "use refused for request '{request_id}': {}",
            check.reason
        )));
    }
    let mut req = load_request(store, request_id)?;
    if req.one_shot {
        req.state = RequestState::Revoked;
        req.consumed_at = Some(rfc3339(now));
        req.deny_reason = Some("one-shot consumed by first use".to_string());
        append_request(store, &req)?;
        audit(store, &req, seat, "one-shot consumed by first use", now)?;
        Ok(UseOutcome {
            consumed: true,
            state: RequestState::Revoked,
        })
    } else {
        if req.state == RequestState::Issued {
            req.state = RequestState::Active;
            append_request(store, &req)?;
            audit(store, &req, seat, "first use; issuance active", now)?;
        }
        Ok(UseOutcome {
            consumed: false,
            state: req.state,
        })
    }
}

/// List requests by name, seat, state, and until (effective states at
/// `now`). Values never appear in the output.
pub fn list_requests(
    store: &SecretStore,
    seat: Option<&str>,
    state: Option<RequestState>,
    now: DateTime<Utc>,
) -> SecretResult<Vec<SecretRequest>> {
    let registry = load_registry(store)?;
    let mut requests = load_requests(store)?;
    for req in requests.iter_mut() {
        let deregistered = registry
            .iter()
            .find(|e| e.name == req.name)
            .map(|e| e.deregistered)
            .unwrap_or(false);
        req.state = effective_state(req, now, deregistered);
    }
    requests.retain(|r| seat.map(|s| r.seat == s).unwrap_or(true));
    requests.retain(|r| state.map(|s| r.state == s).unwrap_or(true));
    requests.sort_by(|a, b| a.requested_at.cmp(&b.requested_at));
    Ok(requests)
}

/// Per-secret status: registered or not, class, live issuances with
/// their seats and untils, next rotation due. Names only.
pub fn secret_status(
    store: &SecretStore,
    name: Option<&str>,
    now: DateTime<Utc>,
) -> SecretResult<Vec<SecretStatus>> {
    let registry = load_registry(store)?;
    let requests = load_requests(store)?;
    let names: Vec<String> = match name {
        Some(n) => vec![n.to_string()],
        None => registry.iter().map(|e| e.name.clone()).collect(),
    };
    let mut out = Vec::new();
    for n in names {
        let entry = registry.iter().find(|e| e.name == n);
        let deregistered = entry.map(|e| e.deregistered).unwrap_or(false);
        let live: Vec<LiveIssuance> = requests
            .iter()
            .filter(|r| r.name == n)
            .filter(|r| {
                matches!(
                    effective_state(r, now, deregistered),
                    RequestState::Issued | RequestState::Active
                )
            })
            .map(|r| LiveIssuance {
                request_id: r.request_id.clone(),
                seat: r.seat.clone(),
                until: r.until.clone(),
                state: effective_state(r, now, deregistered),
                one_shot: r.one_shot,
            })
            .collect();
        let next_rotation_due = match entry {
            Some(e) => {
                let registered_at = parse_time(&e.registered_at).unwrap_or(now);
                Some(rfc3339(add_days(registered_at, e.rotation_days)?))
            }
            None => None,
        };
        out.push(SecretStatus {
            name: n,
            registered: entry.is_some(),
            class: entry.map(|e| e.class),
            service: entry.map(|e| e.service.clone()),
            owner: entry.map(|e| e.owner.clone()),
            deregistered,
            live,
            next_rotation_due,
        });
    }
    Ok(out)
}

/// Percent-encode a value the way a URL would carry it: every byte
/// outside the unreserved set becomes `%XX`, including the characters
/// `encodeURIComponent` leaves alone (`'`, `(`, `)`, `*`), so the sent
/// URL holds the same form the redactor looks for.
fn url_encode(value: &str) -> String {
    let mut out = String::new();
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The JSON-escaped form of a value: the string as it appears inside a
/// JSON document, without the surrounding quotes.
fn json_escaped(value: &str) -> String {
    let quoted = serde_json::to_string(value).unwrap_or_else(|_| value.to_string());
    quoted
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(&quoted)
        .to_string()
}

/// Replace every known secret value in `text` with `[secret:NAME]`.
///
/// The replacement covers the value verbatim, its JSON-escaped form,
/// and its URL-encoded form, longest value first, in one pass, so a
/// label already written is never matched again. A short value (under
/// 8 characters) is replaced only where it stands alone, so an
/// ordinary word that happens to contain it is left untouched.
///
/// The honest limit, stated in the design (section 4.5) and in the
/// tests: this catches the value verbatim and in its two encoded
/// forms only. A value that is split, reversed, or otherwise
/// transformed is NOT covered. The defences that actually hold are
/// structural - the value never enters the model's prompt where a
/// broker exists, the value never appears in a file the model can
/// read, and the issuance expires. Redaction is the tripwire, not
/// the wall.
pub fn redact_text(text: &str, pairs: &[(&str, &str)]) -> String {
    let mut forms: Vec<(String, String, bool)> = Vec::new();
    for (name, value) in pairs {
        if value.len() < 4 {
            continue;
        }
        let label = format!("[secret:{name}]");
        let short = value.len() < 8;
        for form in [value.to_string(), json_escaped(value), url_encode(value)] {
            if form.is_empty() || forms.iter().any(|(f, _, _)| *f == form) {
                continue;
            }
            forms.push((form, label.clone(), short));
        }
    }
    forms.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    if forms.is_empty() || !forms.iter().any(|(f, _, _)| text.contains(f.as_str())) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let mut matched: Option<(&str, usize)> = None;
        for (form, label, short) in &forms {
            if text[i..].starts_with(form.as_str()) {
                if *short {
                    let before = text[..i].chars().last();
                    let after = text[i + form.len()..].chars().next();
                    let boundary =
                        |c: Option<char>| c.map(|c| !c.is_alphanumeric()).unwrap_or(true);
                    if !boundary(before) || !boundary(after) {
                        continue;
                    }
                }
                matched = Some((label.as_str(), form.len()));
                break;
            }
        }
        match matched {
            Some((label, len)) => {
                out.push_str(label);
                i += len;
            }
            None => {
                let ch_len = text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                out.push_str(&text[i..i + ch_len]);
                i += ch_len;
            }
        }
    }
    out
}

/// (name, value) pairs for secrets whose values are present in this
/// process's environment (issue #704). D3 places the value in the
/// seat's runtime environment under the secret's own name, so the env
/// var named `<NAME>` holds the value for secret `<NAME>`. Best
/// effort: a name that cannot be read is skipped, never an error, so
/// a missing registry never blocks a write.
fn env_secret_pairs(store: &SecretStore, names: &[&str]) -> Vec<(String, String)> {
    let mut all: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    if let Ok(registry) = load_registry(store) {
        for entry in registry {
            if !all.contains(&entry.name) {
                all.push(entry.name);
            }
        }
    }
    all.into_iter()
        .filter_map(|name| std::env::var(&name).ok().map(|value| (name, value)))
        .collect()
}

/// Redact any secret values present in this process's environment
/// from actor-supplied free text, before it is stored or signed
/// (issue #704). A value pasted into a purpose, scope, reason or
/// evidence is stored as `[secret:NAME]`; text without a value is
/// returned unchanged.
fn redact_env_secrets(store: &SecretStore, names: &[&str], text: &str) -> String {
    let pairs = env_secret_pairs(store, names);
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    redact_text(text, &refs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn temp_store(name: &str) -> (PathBuf, SecretStore) {
        let dir = std::env::temp_dir().join(format!("zen_secret_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (dir.clone(), SecretStore::new(dir.join(".zen")))
    }

    /// Set an env var for the duration of a test, restoring the
    /// previous value (or removing it) on drop. Tests run in
    /// parallel, so the value must be distinctive: no other test's
    /// text may contain it, and redaction is a no-op for any text
    /// that does not.
    struct EnvVarGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let prev = std::env::var(key).ok();
            // SAFETY: see the struct doc; the value is distinctive.
            unsafe { std::env::set_var(key, value) };
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: same as set.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-08T15:30:00+00:00")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn test_identity(seat: &str) -> SeatIdentity {
        use sha2::{Digest, Sha256};
        let seed: [u8; 32] = Sha256::digest(format!("zen-test-seed-{seat}").as_bytes()).into();
        SeatIdentity {
            seat: seat.to_string(),
            signing_key: ed25519_dalek::SigningKey::from_bytes(&seed),
        }
    }

    fn register_test_approvers(store: &SecretStore) {
        let leader = test_identity(LEADER_APPROVER);
        for seat in [LEADER_APPROVER, ZEN_APPROVER, OPERATOR_ISSUER] {
            register_approver(store, &leader, seat, &test_identity(seat).public_key_hex()).unwrap();
        }
    }

    fn approve_signed(
        store: &SecretStore,
        request_id: &str,
        by: &str,
        evidence: &str,
        now: DateTime<Utc>,
    ) -> SecretResult<SecretRequest> {
        register_test_approvers(store);
        approve_secret_signed(store, request_id, &test_identity(by), evidence, now)
    }

    fn issue_signed(
        store: &SecretStore,
        request_id: &str,
        by: &str,
        now: DateTime<Utc>,
    ) -> SecretResult<SecretRequest> {
        register_test_approvers(store);
        issue_secret_signed(store, request_id, &test_identity(by), now)
    }

    fn register_model_key(store: &SecretStore, now: DateTime<Utc>) -> RegistryEntry {
        register_secret(
            store,
            RegisterInput {
                name: "MODEL_API_KEY".to_string(),
                class: SecretClass::Seat,
                service: "model-service".to_string(),
                owner: "zc-leader".to_string(),
                registered_by: "zc-leader".to_string(),
                default_until_days: 7,
                rotation_days: 90,
                paid: false,
                reason: "provider key for verification runs".to_string(),
                force: false,
            },
            now,
        )
        .unwrap()
    }

    fn register_user_secret(store: &SecretStore, now: DateTime<Utc>) {
        register_secret(
            store,
            RegisterInput {
                name: "ZEN_PERSONAL_LOGIN".to_string(),
                class: SecretClass::User,
                service: "personal account".to_string(),
                owner: "zen".to_string(),
                registered_by: "zc-leader".to_string(),
                default_until_days: 1,
                rotation_days: 30,
                paid: false,
                reason: "broker-only personal login".to_string(),
                force: false,
            },
            now,
        )
        .unwrap();
    }

    fn request_model_key(
        store: &SecretStore,
        seat: &str,
        until: DateTime<Utc>,
        one_shot: bool,
    ) -> SecretRequest {
        request_secret(
            store,
            RequestInput {
                name: "MODEL_API_KEY".to_string(),
                seat: seat.to_string(),
                task_id: Some("DS-7".to_string()),
                purpose: "call the provider for the DS-7 verification runs".to_string(),
                scope: "task:DS-7".to_string(),
                until: rfc3339(until),
                one_shot,
                broker_action: None,
            },
            fixed_now(),
        )
        .unwrap()
    }

    /// Issue #695: a signed approval verifies against the registered
    /// Leader key, and the record carries the signature.
    #[test]
    fn signed_approve_verifies() {
        let (_dir, store) = temp_store("signed-approve");
        let now = fixed_now();
        register_model_key(&store, now);
        let leader = init_identity(&store, LEADER_APPROVER).unwrap();
        register_approver(&store, &leader, LEADER_APPROVER, &leader.public_key_hex()).unwrap();
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        let approved =
            approve_secret_signed(&store, &req.request_id, &leader, "tin 8071", now).unwrap();
        assert_eq!(approved.signatures.len(), 1);
        assert_eq!(approved.signatures[0].act, "approve");
        assert_eq!(approved.signatures[0].by, LEADER_APPROVER);
        let findings = verify_signatures(&store).unwrap();
        let approve = findings
            .iter()
            .find(|f| f.act == "approve")
            .expect("approve finding");
        assert_eq!(approve.status, SignatureStatus::Valid);
        // The unsigned registry entry from register_model_key is
        // reported, not silently trusted.
        assert!(
            findings
                .iter()
                .any(|f| f.act == "register" && f.status == SignatureStatus::Unsigned)
        );
    }

    /// Issue #695: a decided request whose only signature is the
    /// matching decision act is signed, not Unsigned. Pins the
    /// `sg.act == act` comparison in the decided-by check.
    #[test]
    fn signed_decision_is_not_reported_unsigned() {
        let (_dir, store) = temp_store("signed-decision-not-unsigned");
        let now = fixed_now();
        register_model_key(&store, now);
        let leader = init_identity(&store, LEADER_APPROVER).unwrap();
        register_approver(&store, &leader, LEADER_APPROVER, &leader.public_key_hex()).unwrap();
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        approve_secret_signed(&store, &req.request_id, &leader, "tin 8071", now).unwrap();

        let findings = verify_signatures(&store).unwrap();
        let approve: Vec<_> = findings
            .iter()
            .filter(|f| f.subject == req.request_id && f.act == "approve")
            .collect();
        assert_eq!(approve.len(), 1, "{findings:?}");
        assert_eq!(approve[0].status, SignatureStatus::Valid);
    }

    /// Issue #695: an issued record whose signatures hold no issue
    /// act is Unsigned for issue, even when other acts are signed.
    /// Pins the `sg.act == "issue"` comparison in the issued-by
    /// check.
    #[test]
    fn issued_without_issue_signature_is_unsigned() {
        let (_dir, store) = temp_store("issued-no-issue-sig");
        let now = fixed_now();
        register_model_key(&store, now);
        let leader = init_identity(&store, LEADER_APPROVER).unwrap();
        register_approver(&store, &leader, LEADER_APPROVER, &leader.public_key_hex()).unwrap();
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        let approved =
            approve_secret_signed(&store, &req.request_id, &leader, "tin 8071", now).unwrap();

        // Legacy shape: issued_by recorded without an issue
        // signature ever being appended.
        let mut issued = approved.clone();
        issued.issued_by = Some(LEADER_APPROVER.to_string());
        issued.issued_at = Some(rfc3339(now));
        append_request(&store, &issued).unwrap();

        let findings = verify_signatures(&store).unwrap();
        assert_eq!(
            finding_for(&findings, &req.request_id, "issue").status,
            SignatureStatus::Unsigned
        );
    }

    fn finding_for<'a>(
        findings: &'a [SignatureFinding],
        subject: &str,
        act: &str,
    ) -> &'a SignatureFinding {
        findings
            .iter()
            .find(|f| f.subject == subject && f.act == act)
            .unwrap_or_else(|| panic!("no {act} finding for {subject}: {findings:?}"))
    }

    fn register_seat_key(store: &SecretStore, seat: &str) {
        let leader = test_identity(LEADER_APPROVER);
        register_approver(store, &leader, LEADER_APPROVER, &leader.public_key_hex()).unwrap();
        register_approver(store, &leader, seat, &test_identity(seat).public_key_hex()).unwrap();
    }

    /// Issue #695: the canonical act string binds act, subject, actor,
    /// timestamp and content hash in one exact spelling; signing and
    /// verification share it, so only a known-answer check pins it.
    #[test]
    fn canonical_act_binds_every_field() {
        assert_eq!(
            canonical_act(
                "approve",
                "sr-20261108-001",
                "zc-leader",
                "2026-11-08T15:30:00+00:00",
                "abc123"
            ),
            "ds7/v1|approve|sr-20261108-001|zc-leader|2026-11-08T15:30:00+00:00|abc123"
        );
    }

    /// Issue #695: registry hashes are real sha256 digests over the
    /// covered fields, not placeholders: every covered field moves
    /// the hash, and the same record always hashes the same.
    #[test]
    fn registry_hashes_cover_their_fields() {
        let (_dir, store) = temp_store("registry-hashes");
        let entry = register_model_key(&store, fixed_now());
        let hash = registry_content_hash(&entry);
        assert_eq!(hash.len(), 64, "{hash}");
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{hash}");
        assert_eq!(hash, registry_content_hash(&entry));
        let mut other_owner = entry.clone();
        other_owner.owner = "zen".to_string();
        assert_ne!(hash, registry_content_hash(&other_owner));
        let mut paid = entry.clone();
        paid.paid = true;
        assert_ne!(hash, registry_content_hash(&paid));

        let dereg = deregister_content_hash(&entry, LEADER_APPROVER, "rotated out");
        assert_eq!(dereg.len(), 64, "{dereg}");
        assert_ne!(
            dereg,
            deregister_content_hash(&entry, LEADER_APPROVER, "compromised")
        );
        assert_ne!(
            dereg,
            deregister_content_hash(&entry, ZEN_APPROVER, "rotated out")
        );
        assert_ne!(dereg, hash);
    }

    /// Issue #695: Debug output for an identity names the seat and
    /// the public key, and never leaks the secret seed.
    #[test]
    fn seat_identity_debug_never_shows_the_seed() {
        use sha2::{Digest, Sha256};
        let identity = test_identity(LEADER_APPROVER);
        let dbg = format!("{identity:?}");
        assert!(dbg.contains(LEADER_APPROVER), "{dbg}");
        assert!(dbg.contains(&identity.public_key_hex()), "{dbg}");
        let seed: [u8; 32] =
            Sha256::digest(format!("zen-test-seed-{LEADER_APPROVER}").as_bytes()).into();
        assert!(!dbg.contains(&hex_encode(&seed)), "{dbg}");
    }

    /// Issue #695: a missing identity/approver file means "not
    /// provisioned yet"; any other read failure is an error, never
    /// silently treated as missing.
    #[test]
    fn load_identity_and_approvers_distinguish_missing_from_broken() {
        let (_dir, store) = temp_store("load-missing");
        assert!(load_identity(&store).unwrap().is_none());
        assert!(load_approvers(&store).unwrap().is_empty());

        std::fs::create_dir_all(store.identity_path()).unwrap();
        assert!(load_identity(&store).is_err());

        std::fs::create_dir_all(store.approvers_path()).unwrap();
        assert!(load_approvers(&store).is_err());
    }

    /// Issue #695: a signed registration binds registered_by to the
    /// signing identity, and the register signature verifies.
    #[test]
    fn register_secret_signed_binds_the_signing_identity() {
        let (_dir, store) = temp_store("register-signed");
        let now = fixed_now();
        let leader = test_identity(LEADER_APPROVER);
        register_approver(&store, &leader, LEADER_APPROVER, &leader.public_key_hex()).unwrap();
        let input = |name: &str| RegisterInput {
            name: name.to_string(),
            class: SecretClass::Seat,
            service: "model-service".to_string(),
            owner: "zc-leader".to_string(),
            registered_by: LEADER_APPROVER.to_string(),
            default_until_days: 7,
            rotation_days: 90,
            paid: false,
            reason: "provider key for verification runs".to_string(),
            force: false,
        };
        let entry = register_secret_signed(&store, input("MODEL_API_KEY"), &leader, now).unwrap();
        assert_eq!(entry.signatures.len(), 1);
        assert_eq!(entry.signatures[0].act, "register");
        let findings = verify_signatures(&store).unwrap();
        assert_eq!(
            finding_for(&findings, "MODEL_API_KEY", "register").status,
            SignatureStatus::Valid
        );
        assert!(
            !findings
                .iter()
                .any(|f| f.act == "register" && f.status == SignatureStatus::Unsigned),
            "{findings:?}"
        );

        let err = register_secret_signed(
            &store,
            input("OTHER_KEY"),
            &test_identity("zd-developer"),
            now,
        )
        .unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
    }

    /// Issue #695: a signed deregistration verifies against the
    /// deregister content hash.
    #[test]
    fn signed_deregister_verifies() {
        let (_dir, store) = temp_store("deregister-signed");
        let now = fixed_now();
        let leader = test_identity(LEADER_APPROVER);
        register_approver(&store, &leader, LEADER_APPROVER, &leader.public_key_hex()).unwrap();
        register_secret_signed(
            &store,
            RegisterInput {
                name: "MODEL_API_KEY".to_string(),
                class: SecretClass::Seat,
                service: "model-service".to_string(),
                owner: "zc-leader".to_string(),
                registered_by: LEADER_APPROVER.to_string(),
                default_until_days: 7,
                rotation_days: 90,
                paid: false,
                reason: "provider key for verification runs".to_string(),
                force: false,
            },
            &leader,
            now,
        )
        .unwrap();
        deregister_secret_signed(&store, "MODEL_API_KEY", &leader, "rotated out", now).unwrap();
        let findings = verify_signatures(&store).unwrap();
        assert_eq!(
            finding_for(&findings, "MODEL_API_KEY", "deregister").status,
            SignatureStatus::Valid
        );
    }

    /// Issue #695: an unsigned decision is reported under its own
    /// act name (deny/withdraw), and a signed decision is never also
    /// reported unsigned.
    #[test]
    fn unsigned_decisions_name_their_act_and_signed_ones_are_not_unsigned() {
        let (_dir, store) = temp_store("unsigned-acts");
        let now = fixed_now();
        register_model_key(&store, now);

        let denied = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        deny_secret(
            &store,
            &denied.request_id,
            LEADER_APPROVER,
            "not needed",
            now,
        )
        .unwrap();

        let withdrawn = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        let mut w = withdrawn.clone();
        w.state = RequestState::Withdrawn;
        w.decided_by = Some("zd-developer".to_string());
        w.deny_reason = Some("changed my mind".to_string());
        append_request(&store, &w).unwrap();

        let approved = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        approve_signed(&store, &approved.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        issue_signed(&store, &approved.request_id, OPERATOR_ISSUER, now).unwrap();

        let findings = verify_signatures(&store).unwrap();
        assert_eq!(
            finding_for(&findings, &denied.request_id, "deny").status,
            SignatureStatus::Unsigned
        );
        assert_eq!(
            finding_for(&findings, &withdrawn.request_id, "withdraw").status,
            SignatureStatus::Unsigned
        );
        assert_eq!(
            finding_for(&findings, &approved.request_id, "approve").status,
            SignatureStatus::Valid
        );
        assert_eq!(
            finding_for(&findings, &approved.request_id, "issue").status,
            SignatureStatus::Valid
        );
        assert!(
            !findings.iter().any(|f| {
                f.subject == approved.request_id && f.status == SignatureStatus::Unsigned
            }),
            "{findings:?}"
        );
    }

    /// Issue #695: a signed deny verifies over the deny reason, and
    /// a signed withdraw verifies only for the filing seat.
    #[test]
    fn signed_deny_and_withdraw_verify_against_their_fields() {
        let (_dir, store) = temp_store("deny-withdraw-signed");
        let now = fixed_now();
        register_model_key(&store, now);
        register_seat_key(&store, "zd-developer");
        register_seat_key(&store, "zc-developer");

        let denied = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        deny_secret_signed(
            &store,
            &denied.request_id,
            &test_identity(LEADER_APPROVER),
            "budget frozen",
            now,
        )
        .unwrap();

        let withdrawn = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        withdraw_secret_signed(
            &store,
            &withdrawn.request_id,
            &test_identity("zd-developer"),
            "no longer needed",
            now,
        )
        .unwrap();

        // A withdraw signature from another seat, cryptographically
        // valid over the right hash, still disagrees with the record.
        let forged = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        let mut w = forged.clone();
        w.state = RequestState::Withdrawn;
        w.deny_reason = Some("no longer needed".to_string());
        let hash = request_content_hash(&w, "no longer needed");
        w.signatures.push(test_identity("zc-developer").sign_act(
            "withdraw",
            &forged.request_id,
            &rfc3339(now),
            &hash,
        ));
        append_request(&store, &w).unwrap();

        let findings = verify_signatures(&store).unwrap();
        assert_eq!(
            finding_for(&findings, &denied.request_id, "deny").status,
            SignatureStatus::Valid
        );
        assert_eq!(
            finding_for(&findings, &withdrawn.request_id, "withdraw").status,
            SignatureStatus::Valid
        );
        assert_eq!(
            finding_for(&findings, &forged.request_id, "withdraw").status,
            SignatureStatus::Invalid
        );
    }

    /// Issue #695: an issue signature must match both the recorded
    /// issuer and the recorded issue time.
    #[test]
    fn issue_signature_must_match_issuer_and_time() {
        let (_dir, store) = temp_store("issue-fields");
        let now = fixed_now();
        register_model_key(&store, now);

        let wrong_issuer =
            request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        approve_signed(
            &store,
            &wrong_issuer.request_id,
            LEADER_APPROVER,
            "tin 1",
            now,
        )
        .unwrap();
        let issued = issue_signed(&store, &wrong_issuer.request_id, OPERATOR_ISSUER, now).unwrap();
        let mut t = issued.clone();
        let hash = request_content_hash(&t, "");
        t.signatures.retain(|s| s.act != "issue");
        t.signatures.push(test_identity(LEADER_APPROVER).sign_act(
            "issue",
            &wrong_issuer.request_id,
            t.issued_at.as_deref().unwrap(),
            &hash,
        ));
        append_request(&store, &t).unwrap();

        let wrong_time = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        approve_signed(
            &store,
            &wrong_time.request_id,
            LEADER_APPROVER,
            "tin 1",
            now,
        )
        .unwrap();
        let issued = issue_signed(&store, &wrong_time.request_id, OPERATOR_ISSUER, now).unwrap();
        let mut t = issued.clone();
        let hash = request_content_hash(&t, "");
        t.signatures.retain(|s| s.act != "issue");
        t.signatures.push(test_identity(OPERATOR_ISSUER).sign_act(
            "issue",
            &wrong_time.request_id,
            &rfc3339(now + Duration::hours(1)),
            &hash,
        ));
        append_request(&store, &t).unwrap();

        let findings = verify_signatures(&store).unwrap();
        assert_eq!(
            finding_for(&findings, &wrong_issuer.request_id, "issue").status,
            SignatureStatus::Invalid
        );
        assert_eq!(
            finding_for(&findings, &wrong_time.request_id, "issue").status,
            SignatureStatus::Invalid
        );
    }

    /// Issue #695: revoke and rotate signatures verify only while
    /// the record still shows the state they decided on (revoked,
    /// grace running), and the rotate hash binds the replacement.
    #[test]
    fn revoke_and_rotate_signatures_verify_against_record_state() {
        let (_dir, store) = temp_store("revoke-rotate-signed");
        let now = fixed_now();
        register_model_key(&store, now);
        let leader = test_identity(LEADER_APPROVER);

        let to_revoke = request_model_key(&store, "zd-developer", now + Duration::days(7), false);
        approve_signed(&store, &to_revoke.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        issue_signed(&store, &to_revoke.request_id, OPERATOR_ISSUER, now).unwrap();
        let revoked =
            revoke_secret_signed(&store, &to_revoke.request_id, &leader, "compromised", now)
                .unwrap();

        let to_rotate = request_model_key(&store, "zd-developer", now + Duration::days(7), false);
        approve_signed(&store, &to_rotate.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        let issued = issue_signed(&store, &to_rotate.request_id, OPERATOR_ISSUER, now).unwrap();
        let rotated =
            rotate_secret_signed(&store, "MODEL_API_KEY", &leader, "routine", now).unwrap();
        assert_eq!(rotated.len(), 1);

        let findings = verify_signatures(&store).unwrap();
        assert_eq!(
            finding_for(&findings, &to_revoke.request_id, "revoke").status,
            SignatureStatus::Valid
        );
        assert_eq!(
            finding_for(&findings, &issued.request_id, "rotate").status,
            SignatureStatus::Valid
        );

        // The same signatures over records edited back to a live
        // state no longer match what they decided on.
        let mut t = revoked.clone();
        t.state = RequestState::Active;
        append_request(&store, &t).unwrap();
        let mut old = load_request(&store, &issued.request_id).unwrap();
        old.grace_until = None;
        append_request(&store, &old).unwrap();

        let findings = verify_signatures(&store).unwrap();
        assert_eq!(
            finding_for(&findings, &to_revoke.request_id, "revoke").status,
            SignatureStatus::Invalid
        );
        assert_eq!(
            finding_for(&findings, &issued.request_id, "rotate").status,
            SignatureStatus::Invalid
        );
    }

    /// The issuance gate allows at the `until` instant itself and
    /// refuses one second past it.
    #[test]
    fn check_issue_allows_at_until_and_refuses_after() {
        let (_dir, store) = temp_store("check-issue-boundary");
        let now = fixed_now();
        register_model_key(&store, now);
        let until = now + Duration::days(1);
        let req = request_model_key(&store, "zd-developer", until, false);
        let approved =
            approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 1", now).unwrap();

        let at = check_issue(&store, &approved, until).unwrap();
        assert!(at.allowed, "{at:?}");
        let after = check_issue(&store, &approved, until + Duration::seconds(1)).unwrap();
        assert!(!after.allowed, "{after:?}");
        assert!(after.reason.contains("expired"), "{after:?}");
    }

    /// Issue #695: the issuance gate refuses an approval with no
    /// signature, however the record reached the approved state.
    #[test]
    fn unsigned_approval_never_issues() {
        let (_dir, store) = temp_store("unsigned-approval");
        let now = fixed_now();
        register_model_key(&store, now);
        register_test_approvers(&store);
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        approve_secret(&store, &req.request_id, LEADER_APPROVER, "tin 8071", now).unwrap();
        let approved = load_request(&store, &req.request_id).unwrap();
        let check = check_issue(&store, &approved, now).unwrap();
        assert!(!check.allowed, "{}", check.reason);
        assert!(
            check.reason.contains("unverified-approval"),
            "{}",
            check.reason
        );
        let err = issue_signed(&store, &req.request_id, OPERATOR_ISSUER, now).unwrap_err();
        assert_eq!(err.code(), exit_code::CONFLICT);
    }

    /// Issue #695: editing covered fields after a signed approval
    /// breaks the signature at the gate.
    #[test]
    fn tampered_until_breaks_signed_approval() {
        let (_dir, store) = temp_store("tampered-until");
        let now = fixed_now();
        register_model_key(&store, now);
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 8071", now).unwrap();
        let mut tampered = load_request(&store, &req.request_id).unwrap();
        tampered.until = rfc3339(now + Duration::days(30));
        append_request(&store, &tampered).unwrap();
        let check = check_issue(&store, &tampered, now).unwrap();
        assert!(!check.allowed, "{}", check.reason);
        assert!(
            check.reason.contains("unverified-approval"),
            "{}",
            check.reason
        );
    }

    /// Issue #695: a fully signed flow passes both gates.
    #[test]
    fn signed_flow_passes_issue_and_use_gates() {
        let (_dir, store) = temp_store("signed-flow");
        let now = fixed_now();
        register_model_key(&store, now);
        let issued = issue_model_key(&store, "zd-developer", now);
        let check = check_use(&store, &issued.request_id, "zd-developer", now).unwrap();
        assert!(check.allowed, "{}", check.reason);
    }

    /// Issue #695: editing a signed record after the fact breaks
    /// verification, and a decision with no signature at all is
    /// reported unsigned.
    #[test]
    fn tampered_and_unsigned_decisions_are_reported() {
        let (_dir, store) = temp_store("signed-tamper");
        let now = fixed_now();
        register_model_key(&store, now);
        let leader = init_identity(&store, LEADER_APPROVER).unwrap();
        register_approver(&store, &leader, LEADER_APPROVER, &leader.public_key_hex()).unwrap();
        // Legacy unsigned approval.
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        approve_secret(&store, &req.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        let findings = verify_signatures(&store).unwrap();
        assert!(findings.iter().any(|f| {
            f.subject == req.request_id
                && f.act == "approve"
                && f.status == SignatureStatus::Unsigned
        }));
        // Signed approval, then tamper with decided_by in the file.
        let req2 = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        approve_secret_signed(&store, &req2.request_id, &leader, "tin 2", now).unwrap();
        let path = store.requests_path();
        let text = std::fs::read_to_string(&path).unwrap();
        // Tamper only the signed request's approved line.
        let tampered = text
            .lines()
            .map(|line| {
                if line.contains(&req2.request_id) && line.contains("decided_by") {
                    line.replacen(
                        &format!("\"decided_by\":\"{LEADER_APPROVER}\""),
                        "\"decided_by\":\"zen\"",
                        1,
                    )
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_ne!(text, tampered);
        std::fs::write(&path, tampered).unwrap();
        let findings = verify_signatures(&store).unwrap();
        assert!(
            findings
                .iter()
                .any(|f| { f.subject == req2.request_id && f.status == SignatureStatus::Invalid }),
            "{findings:?}"
        );
    }

    /// Issue #695: only the Leader or Zen identity registers approver
    /// keys once the store is bootstrapped.
    #[test]
    fn approver_registration_needs_leader_or_zen() {
        let (_dir, store) = temp_store("approver-reg");
        let leader = init_identity(&store, LEADER_APPROVER).unwrap();
        register_approver(&store, &leader, LEADER_APPROVER, &leader.public_key_hex()).unwrap();
        // A seat identity cannot register keys after bootstrap.
        let seat_store_dir = store.dir.join("seat-store");
        let seat_store = SecretStore::new(seat_store_dir);
        let seat = init_identity(&seat_store, "zd-developer").unwrap();
        let err =
            register_approver(&store, &seat, "zd-developer", &seat.public_key_hex()).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        // The Leader can.
        register_approver(&store, &leader, "zd-developer", &seat.public_key_hex()).unwrap();
        assert_eq!(load_approvers(&store).unwrap().len(), 2);
    }

    /// Issue #695: init refuses to overwrite an identity.
    #[test]
    fn identity_init_refuses_overwrite() {
        let (_dir, store) = temp_store("identity-init");
        init_identity(&store, "zd-developer").unwrap();
        let err = init_identity(&store, "zd-developer").unwrap_err();
        assert_eq!(err.code(), exit_code::CONFLICT);
        let loaded = load_identity(&store).unwrap().unwrap();
        assert_eq!(loaded.seat, "zd-developer");
    }

    fn issue_model_key(store: &SecretStore, seat: &str, now: DateTime<Utc>) -> SecretRequest {
        let req = request_model_key(store, seat, now + Duration::days(1), false);
        approve_signed(store, &req.request_id, LEADER_APPROVER, "tin 8071", now).unwrap();
        issue_signed(store, &req.request_id, OPERATOR_ISSUER, now).unwrap()
    }

    fn file_has_shaped_value(store: &SecretStore) -> bool {
        // Issue #695: signature and content-hash hex are public
        // record data, not secret values; blank those two fields
        // before scanning so a long hex signature is not mistaken
        // for a leaked key.
        fn blank_field(data: &str, field: &str) -> String {
            let needle = format!("\"{field}\":\"");
            let mut out = String::with_capacity(data.len());
            let mut rest = data;
            while let Some(at) = rest.find(&needle) {
                out.push_str(&rest[..at + needle.len()]);
                let tail = &rest[at + needle.len()..];
                let end = tail.find('"').unwrap_or(tail.len());
                // Skip the field value. The closing quote and the
                // remainder are appended by the next loop pass (or the
                // final push below), so later fields are blanked too.
                rest = &tail[end..];
            }
            out.push_str(rest);
            out
        }
        for path in [
            store.registry_path(),
            store.requests_path(),
            store.audit_path(),
        ] {
            if let Ok(data) = std::fs::read_to_string(path) {
                let data = blank_field(&blank_field(&data, "signature"), "content_hash");
                if secret_shaped_pattern(&data).is_some() {
                    return true;
                }
            }
        }
        false
    }

    #[test]
    fn empty_registry_refuses_every_request() {
        let (_dir, store) = temp_store("empty");
        let err = request_secret(
            &store,
            RequestInput {
                name: "MODEL_API_KEY".to_string(),
                seat: "zd-developer".to_string(),
                task_id: None,
                purpose: "work".to_string(),
                scope: "task:DS-7".to_string(),
                until: rfc3339(fixed_now() + Duration::days(1)),
                one_shot: false,
                broker_action: None,
            },
            fixed_now(),
        )
        .unwrap_err();
        assert_eq!(err.code(), exit_code::VALIDATION);
        assert!(err.to_string().contains("unknown-secret"));
        assert!(load_requests(&store).unwrap().is_empty());
        assert!(load_audit(&store).unwrap().is_empty());
    }

    #[test]
    fn unknown_and_typo_names_fail_closed() {
        let (_dir, store) = temp_store("unknown");
        register_model_key(&store, fixed_now());
        for bad in [
            "MODEL_API_KEYS",
            "MODEL_API",
            "model_api_key",
            "MODEL-API-KEY",
        ] {
            let err = request_secret(
                &store,
                RequestInput {
                    name: bad.to_string(),
                    seat: "zd-developer".to_string(),
                    task_id: None,
                    purpose: "work".to_string(),
                    scope: "task:DS-7".to_string(),
                    until: rfc3339(fixed_now() + Duration::days(1)),
                    one_shot: false,
                    broker_action: None,
                },
                fixed_now(),
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("unknown-secret")
                    || err.to_string().contains("invalid secret name"),
                "{bad}: {err}"
            );
        }
        assert!(load_requests(&store).unwrap().is_empty());
    }

    #[test]
    fn secret_shaped_values_refused_in_every_field() {
        let (_dir, store) = temp_store("shaped");
        let now = fixed_now();
        register_model_key(&store, now);
        // Deliberately fake values, obviously not real keys. Each one
        // matches one of the three writer patterns (40-hex, sk-prefix,
        // KEY-assignment) and must be refused wherever it is tried.
        let shaped = [
            "a".repeat(40),
            // Built at runtime, never as a literal: the value must match
            // the sk-prefix writer pattern, but no token-shaped literal
            // belongs in source (the repo's gitleaks job scans the full
            // history). It is obviously fake: "live-fake" is in it.
            format!("sk-{}-{}", "live-fake", "0123456789abcdef"),
            format!("{}={}", "MODEL_API_KEY", "fake-value-here"),
        ];
        let mut attempts = 0;
        for value in &shaped {
            // Purpose, scope, and broker action on a request.
            for field in ["purpose", "scope"] {
                let (purpose, scope) = if field == "purpose" {
                    (format!("work with {value}"), "task:DS-7".to_string())
                } else {
                    ("work".to_string(), format!("task:DS-7 {value}"))
                };
                let err = request_secret(
                    &store,
                    RequestInput {
                        name: "MODEL_API_KEY".to_string(),
                        seat: "zd-developer".to_string(),
                        task_id: None,
                        purpose,
                        scope,
                        until: rfc3339(now + Duration::days(1)),
                        one_shot: false,
                        broker_action: None,
                    },
                    now,
                )
                .unwrap_err();
                assert!(err.to_string().contains("secret-shaped"), "{field}: {err}");
                attempts += 1;
            }
            // Reason on a registration and on a denial; evidence on an
            // approval.
            let err = register_secret(
                &store,
                RegisterInput {
                    name: "OTHER_KEY".to_string(),
                    class: SecretClass::Seat,
                    service: "other".to_string(),
                    owner: "zc-leader".to_string(),
                    registered_by: "zc-leader".to_string(),
                    default_until_days: 7,
                    rotation_days: 90,
                    paid: false,
                    reason: format!("because {value}"),
                    force: false,
                },
                now,
            )
            .unwrap_err();
            assert!(err.to_string().contains("secret-shaped"), "register: {err}");
            attempts += 1;
            let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
            let err =
                deny_secret(&store, &req.request_id, LEADER_APPROVER, value, now).unwrap_err();
            assert!(err.to_string().contains("secret-shaped"), "deny: {err}");
            attempts += 1;
            let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
            let err =
                approve_signed(&store, &req.request_id, LEADER_APPROVER, value, now).unwrap_err();
            assert!(err.to_string().contains("secret-shaped"), "approve: {err}");
            attempts += 1;
        }
        // 3 patterns x 5 fields = 15 attempts; pad the count with 5
        // more attempts through the revoke reason path.
        for value in &shaped {
            let req = issue_model_key(&store, "zd-developer", now);
            let err =
                revoke_secret(&store, &req.request_id, LEADER_APPROVER, value, now).unwrap_err();
            assert!(err.to_string().contains("secret-shaped"), "revoke: {err}");
            attempts += 1;
        }
        for _ in 0..2 {
            let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
            let err = deny_secret(
                &store,
                &req.request_id,
                LEADER_APPROVER,
                &format!(
                    "not needed because sk-{}-{}",
                    "live-fake", "0123456789abcdef"
                ),
                now,
            )
            .unwrap_err();
            assert!(err.to_string().contains("secret-shaped"), "deny2: {err}");
            attempts += 1;
        }
        assert_eq!(attempts, 20);
        // The refused attempts wrote nothing shaped: the three files
        // hold no secret-shaped value at all.
        assert!(!file_has_shaped_value(&store));
        // And no request from a refused attempt exists: every request
        // in the file was filed cleanly.
        for req in load_requests(&store).unwrap() {
            assert!(secret_shaped_pattern(&req.purpose).is_none());
            assert!(secret_shaped_pattern(&req.scope).is_none());
        }
    }

    #[test]
    fn redacted_placeholder_is_refused() {
        // Issue #706: the literal `<redacted>` placeholder must be
        // refused like any other secret-shaped value. Recording it as
        // a reason or evidence hides what was there and teaches the
        // next reader that the placeholder is data.
        assert_eq!(
            secret_shaped_pattern("the key is <redacted>"),
            Some("redacted-placeholder")
        );
        assert!(secret_shaped_pattern("a plain reason").is_none());
        let err = refuse_shaped("reason", "was <redacted>").unwrap_err();
        assert_eq!(err.code(), exit_code::VALIDATION);
        assert!(err.to_string().contains("redacted-placeholder"), "{err}");
        // And through an entry point: a withdraw reason of
        // `<redacted>` is refused and the request stays requested.
        let (_dir, store) = temp_store("redacted-placeholder");
        let now = fixed_now();
        register_model_key(&store, now);
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        let err = withdraw_secret(
            &store,
            &req.request_id,
            "zd-developer",
            "was <redacted>",
            now,
        )
        .unwrap_err();
        assert_eq!(err.code(), exit_code::VALIDATION);
        assert!(err.to_string().contains("redacted-placeholder"), "{err}");
        let stored = load_request(&store, &req.request_id).unwrap();
        assert_eq!(stored.state, RequestState::Requested);
    }

    #[test]
    fn seat_never_approves_its_own_request() {
        let (_dir, store) = temp_store("selfapprove");
        let now = fixed_now();
        register_model_key(&store, now);
        for i in 0..20 {
            let seat = format!("seat-{i:02}");
            let req = request_secret(
                &store,
                RequestInput {
                    name: "MODEL_API_KEY".to_string(),
                    seat: seat.clone(),
                    task_id: None,
                    purpose: "work".to_string(),
                    scope: format!("task:T-{i}"),
                    until: rfc3339(now + Duration::days(1)),
                    one_shot: false,
                    broker_action: None,
                },
                now,
            )
            .unwrap();
            let err = approve_signed(&store, &req.request_id, &seat, "tin 1", now).unwrap_err();
            assert_eq!(err.code(), exit_code::FORBIDDEN);
            let after = load_request(&store, &req.request_id).unwrap();
            assert_eq!(after.state, RequestState::Requested);
        }
    }

    #[test]
    fn user_secret_needs_broker_action_and_zen_approval() {
        let (_dir, store) = temp_store("userclass");
        let now = fixed_now();
        register_user_secret(&store, now);
        // Asked as a value (no broker action): refused, class named.
        let err = request_secret(
            &store,
            RequestInput {
                name: "ZEN_PERSONAL_LOGIN".to_string(),
                seat: "zd-developer".to_string(),
                task_id: None,
                purpose: "log in as Zen".to_string(),
                scope: "task:DS-7".to_string(),
                until: rfc3339(now + Duration::hours(12)),
                one_shot: false,
                broker_action: None,
            },
            now,
        )
        .unwrap_err();
        assert!(err.to_string().contains("user-class"), "{err}");
        assert!(load_requests(&store).unwrap().is_empty());
        // With a broker action: the Leader may not approve it.
        let req = request_secret(
            &store,
            RequestInput {
                name: "ZEN_PERSONAL_LOGIN".to_string(),
                seat: "zd-developer".to_string(),
                task_id: None,
                purpose: "call the endpoint and return only the result".to_string(),
                scope: "task:DS-7".to_string(),
                until: rfc3339(now + Duration::hours(12)),
                one_shot: false,
                broker_action: Some(
                    "call endpoint X with Zen's key; return only the result".to_string(),
                ),
            },
            now,
        )
        .unwrap();
        let err =
            approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 1", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        // Zen approves; issuance is a broker grant, never a value:
        // no Vault entry is recorded.
        let approved = approve_signed(&store, &req.request_id, ZEN_APPROVER, "tin 2", now).unwrap();
        assert_eq!(approved.state, RequestState::Approved);
        let issued = issue_signed(&store, &req.request_id, OPERATOR_ISSUER, now).unwrap();
        assert_eq!(issued.state, RequestState::Issued);
        assert!(issued.vault_entry.is_none());
    }

    #[test]
    fn expiry_refuses_after_until() {
        let (_dir, store) = temp_store("expiry");
        let now = fixed_now();
        register_model_key(&store, now);
        let mut ids = Vec::new();
        for i in 0..20 {
            let req = request_secret(
                &store,
                RequestInput {
                    name: "MODEL_API_KEY".to_string(),
                    seat: "zd-developer".to_string(),
                    task_id: None,
                    purpose: "short work".to_string(),
                    scope: format!("task:E-{i}"),
                    until: rfc3339(Utc::now() + Duration::seconds(60)),
                    one_shot: false,
                    broker_action: None,
                },
                Utc::now(),
            )
            .unwrap();
            approve_signed(
                &store,
                &req.request_id,
                LEADER_APPROVER,
                "tin 1",
                Utc::now(),
            )
            .unwrap();
            issue_signed(&store, &req.request_id, OPERATOR_ISSUER, Utc::now()).unwrap();
            ids.push(req.request_id);
        }
        // Check against a computed future time instead of sleeping: the
        // issue calls above complete well inside the 60s window, and every
        // request is expired at `later` no matter how slow the runner is.
        // A 2s window used to race issuance on a loaded Windows runner.
        let later = Utc::now() + Duration::seconds(61);
        for id in &ids {
            let check = check_use(&store, id, "zd-developer", later).unwrap();
            assert!(!check.allowed, "{id}: {check:?}");
            assert!(check.reason.contains("expired"), "{id}: {}", check.reason);
            let req = load_request(&store, id).unwrap();
            assert_eq!(effective_state(&req, later, false), RequestState::Expired);
        }
    }

    #[test]
    fn malformed_until_never_expires_is_refused() {
        // Issue #702: a request whose until cannot be parsed must fail
        // closed (expired), never live forever. The stored request is
        // built through the normal path, then its until is corrupted
        // the way a hand-edited store file would corrupt it.
        let (_dir, store) = temp_store("malformed-until");
        let now = fixed_now();
        register_model_key(&store, now);
        let mut req = issue_model_key(&store, "zd-developer", now);
        assert_eq!(req.state, RequestState::Issued);
        req.until = "not-a-date".to_string();
        assert_eq!(
            effective_state(&req, now, false),
            RequestState::Expired,
            "unparseable until must expire, not live forever"
        );
        // The same holds for a request still waiting: it has lapsed.
        let mut waiting = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        waiting.until = "not-a-date".to_string();
        assert_eq!(effective_state(&waiting, now, false), RequestState::Expired);
    }

    #[test]
    fn until_exactly_now_is_not_yet_expired() {
        // Issue #702, mutant kill: expiry is `now > until`, strictly
        // past the deadline. A request whose until is exactly now has
        // not expired yet; `>=` would expire it a moment early.
        let (_dir, store) = temp_store("until-exactly-now");
        let now = fixed_now();
        register_model_key(&store, now);
        let mut issued = issue_model_key(&store, "zd-developer", now);
        issued.until = rfc3339(now);
        assert_eq!(
            effective_state(&issued, now, false),
            RequestState::Issued,
            "until == now must stay live, not expire"
        );
        // The same boundary holds for a request still waiting.
        let mut waiting = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        waiting.until = rfc3339(now);
        assert_eq!(
            effective_state(&waiting, now, false),
            RequestState::Requested,
            "a waiting request at its deadline has not lapsed yet"
        );
    }

    #[test]
    fn live_waiting_request_keeps_its_state() {
        // Issue #702, mutant kill: the `expired` guard on the waiting
        // arm must be consulted, not forced true. A Requested or
        // Approved request whose until is still in the future keeps
        // its state instead of lapsing to Expired.
        let (_dir, store) = temp_store("live-waiting-keeps-state");
        let now = fixed_now();
        register_model_key(&store, now);
        let requested = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        assert_eq!(
            effective_state(&requested, now, false),
            RequestState::Requested,
            "a live Requested request must stay Requested"
        );
        let mut approved =
            request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        approve_signed(&store, &approved.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        approved = load_request(&store, &approved.request_id).unwrap();
        assert_eq!(approved.state, RequestState::Approved);
        assert_eq!(
            effective_state(&approved, now, false),
            RequestState::Approved,
            "a live Approved request must stay Approved"
        );
    }

    #[test]
    #[cfg(unix)]
    fn store_files_and_dir_are_owner_only() {
        // Issue #703: every file the DS-7 store writes, and the store
        // directory itself, must be owner-only (0600 / 0700), never
        // the umask default 0644 / 0755 other local users can read.
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, store) = temp_store("owner-only");
        let now = fixed_now();
        // A pre-existing wider file is repaired on the next write,
        // not just fresh files created owner-only.
        let pre = store.requests_path();
        std::fs::create_dir_all(&store.dir).unwrap();
        std::fs::write(&pre, "").unwrap();
        std::fs::set_permissions(&pre, std::fs::Permissions::from_mode(0o644)).unwrap();
        init_identity(&store, "zd-developer").unwrap();
        register_model_key(&store, now);
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        issue_signed(&store, &req.request_id, OPERATOR_ISSUER, now).unwrap();
        for path in [
            store.registry_path(),
            store.requests_path(),
            store.audit_path(),
            store.approvers_path(),
            store.identity_path(),
            store.dir.join(LOCK_FILE),
        ] {
            let mode = std::fs::metadata(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode,
                0o600,
                "{} has mode {mode:o}, want 600",
                path.display()
            );
        }
        let dir_mode = std::fs::metadata(&store.dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "store dir has mode {dir_mode:o}, want 700");
    }

    #[test]
    fn revocation_is_immediate() {
        let (_dir, store) = temp_store("revoke");
        let now = fixed_now();
        register_model_key(&store, now);
        let issued = issue_model_key(&store, "zd-developer", now);
        let check = check_use(&store, &issued.request_id, "zd-developer", now).unwrap();
        assert!(check.allowed);
        revoke_secret(
            &store,
            &issued.request_id,
            LEADER_APPROVER,
            "leak suspected",
            now,
        )
        .unwrap();
        let check = check_use(&store, &issued.request_id, "zd-developer", now).unwrap();
        assert!(!check.allowed);
        assert!(check.reason.contains("revoked"), "{}", check.reason);
        // A revoked issuance is never re-activated: re-issue is refused.
        let err = issue_signed(&store, &issued.request_id, OPERATOR_ISSUER, now).unwrap_err();
        assert_eq!(err.code(), exit_code::CONFLICT);
    }

    #[test]
    fn one_shot_consumed_by_first_real_use_only() {
        let (_dir, store) = temp_store("oneshot");
        let now = fixed_now();
        register_model_key(&store, now);
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), true);
        approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        issue_signed(&store, &req.request_id, OPERATOR_ISSUER, now).unwrap();
        // Probes return ALLOW and consume nothing, as often as run.
        for _ in 0..3 {
            let check = check_use(&store, &req.request_id, "zd-developer", now).unwrap();
            assert!(check.allowed);
        }
        let used = record_use(&store, &req.request_id, "zd-developer", now).unwrap();
        assert!(used.consumed);
        assert_eq!(used.state, RequestState::Revoked);
        // A second use is DENY, and a probe after consumption is DENY.
        let check = check_use(&store, &req.request_id, "zd-developer", now).unwrap();
        assert!(!check.allowed);
        let err = record_use(&store, &req.request_id, "zd-developer", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
    }

    #[test]
    fn redaction_covers_verbatim_and_encoded_forms() {
        // Obviously fake values, never real keys.
        let pairs = [
            ("MODEL_API_KEY", "test-value-alpha-1234"),
            ("OTHER_KEY", "short1"),
        ];
        for i in 0..20 {
            let text = format!("run {i} used test-value-alpha-1234 and short1 and done");
            let redacted = redact_text(&text, &pairs);
            assert!(!redacted.contains("test-value-alpha-1234"), "{redacted}");
            assert!(redacted.contains("[secret:MODEL_API_KEY]"), "{redacted}");
            // A short value is redacted where it stands alone.
            assert!(redacted.contains("[secret:OTHER_KEY]"), "{redacted}");
        }
        // The JSON-escaped and URL-encoded forms are covered too (the
        // DS-Bot source read for D7 showed its redactor covers them).
        let value = "test value/with?chars";
        let json = format!("{{\"key\": \"{}\"}}", value.replace('"', "\\\""));
        assert!(!redact_text(&json, &[("SOME_KEY", value)]).contains(value));
        let url = format!("https://example.invalid/?q={}", url_encode(value));
        assert!(!redact_text(&url, &[("SOME_KEY", value)]).contains(value));
        // The encoded/split/reversed leak is explicitly NOT covered:
        // a reversed value passes through, and the report must say so.
        let reversed: String = "test-value-alpha-1234".chars().rev().collect();
        assert_eq!(
            redact_text(&reversed, &pairs),
            reversed,
            "reversed values are not redacted by design; see the report"
        );
        // A short value inside an ordinary word is left alone.
        assert_eq!(redact_text("ashort1x word", &pairs), "ashort1x word");
    }

    #[test]
    fn env_secret_pairs_never_returns_a_duplicate_name() {
        // Issue #704, mutant kill: a name already in `names` must not
        // be pushed again from the registry. Dropping the `!` in
        // `if !all.contains(&entry.name)` duplicates the name, so the
        // pair list carries the same secret twice.
        let (_dir, store) = temp_store("env-pairs-no-dup");
        let now = fixed_now();
        register_model_key(&store, now);
        let _guard = EnvVarGuard::set("MODEL_API_KEY", "test-value-alpha-1234");
        let pairs = env_secret_pairs(&store, &["MODEL_API_KEY"]);
        assert_eq!(pairs.len(), 1, "{pairs:?}");
        assert_eq!(pairs[0].0, "MODEL_API_KEY");
        assert_eq!(pairs[0].1, "test-value-alpha-1234");
    }

    #[test]
    fn pasted_value_in_free_text_never_reaches_store_files() {
        // Issue #704: redact_text is wired into the audit log and the
        // free-text inputs, so a secret value pasted into a purpose or
        // a reason is stored as [secret:NAME], never verbatim. The
        // value is deliberately NOT shaped (no sk- prefix, no 40-hex
        // run): refuse_shaped lets it through, so only the redaction
        // wiring can catch it. Obviously fake value, never a real key.
        let value = "test-value-alpha-1234";
        let _env = EnvVarGuard::set("MODEL_API_KEY", value);
        let (_dir, store) = temp_store("redact-wiring");
        let now = fixed_now();
        register_model_key(&store, now);
        let req = request_secret(
            &store,
            RequestInput {
                name: "MODEL_API_KEY".to_string(),
                seat: "zd-developer".to_string(),
                task_id: Some("DS-7".to_string()),
                purpose: format!("verify with {value}"),
                scope: "task:DS-7".to_string(),
                until: rfc3339(now + Duration::days(1)),
                one_shot: false,
                broker_action: None,
            },
            now,
        )
        .unwrap();
        let leader = test_identity(LEADER_APPROVER);
        deny_secret_signed(
            &store,
            &req.request_id,
            &leader,
            &format!("no longer needed, key was {value}"),
            now,
        )
        .unwrap();
        for path in [store.requests_path(), store.audit_path()] {
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains(value), "{} leaks the value", path.display());
            assert!(text.contains("[secret:MODEL_API_KEY]"), "{text}");
        }
        // The deny signature still matches the stored record:
        // redaction happened before signing, so the stored (redacted)
        // record is what was signed. The deny shows UnknownSigner
        // here (this store never registers approver keys) and the
        // register shows Unsigned (register_model_key is unsigned);
        // what must never appear is Invalid.
        let findings = verify_signatures(&store).unwrap();
        assert!(
            findings
                .iter()
                .all(|f| f.status != SignatureStatus::Invalid),
            "{findings:?}"
        );
    }

    #[test]
    fn request_without_purpose_scope_or_until_is_refused() {
        let (_dir, store) = temp_store("missingfields");
        let now = fixed_now();
        register_model_key(&store, now);
        let base = |purpose: &str, scope: &str, until: &str| RequestInput {
            name: "MODEL_API_KEY".to_string(),
            seat: "zd-developer".to_string(),
            task_id: None,
            purpose: purpose.to_string(),
            scope: scope.to_string(),
            until: until.to_string(),
            one_shot: false,
            broker_action: None,
        };
        let until = rfc3339(now + Duration::days(1));
        for (purpose, scope, until) in [
            ("", "task:DS-7", until.as_str()),
            ("work", "", until.as_str()),
            ("work", "task:DS-7", ""),
            ("work", "task:DS-7", "2026-11-01T00:00:00Z"),
        ] {
            let err = request_secret(&store, base(purpose, scope, until), now).unwrap_err();
            assert_eq!(err.code(), exit_code::VALIDATION);
        }
        assert!(load_requests(&store).unwrap().is_empty());
        assert!(load_audit(&store).unwrap().is_empty());
    }

    /// Issue #320: a request naming no seat is refused, so a direct
    /// library caller cannot file a request the D4 Vault entry records
    /// as `<NAME>:`.
    #[test]
    fn request_without_a_seat_is_refused() {
        let (_dir, store) = temp_store("missingseat");
        let now = fixed_now();
        register_model_key(&store, now);
        let until = rfc3339(now + Duration::days(1));
        for seat in ["", "   "] {
            let err = request_secret(
                &store,
                RequestInput {
                    name: "MODEL_API_KEY".to_string(),
                    seat: seat.to_string(),
                    task_id: None,
                    purpose: "work".to_string(),
                    scope: "task:DS-7".to_string(),
                    until: until.clone(),
                    one_shot: false,
                    broker_action: None,
                },
                now,
            )
            .unwrap_err();
            assert_eq!(err.code(), exit_code::VALIDATION);
            assert!(
                err.to_string().contains("missing field is seat"),
                "{seat:?}: {err}"
            );
        }
        assert!(load_requests(&store).unwrap().is_empty());
        assert!(load_audit(&store).unwrap().is_empty());
    }

    #[test]
    fn near_miss_names_do_not_count() {
        let (_dir, store) = temp_store("nearmiss");
        let now = fixed_now();
        register_model_key(&store, now);
        let issued = issue_model_key(&store, "zd-developer", now);
        // The check is by request id and seat: a request for the exact
        // name, presented by another seat, is DENY.
        let check = check_use(&store, &issued.request_id, "zc-developer", now).unwrap();
        assert!(!check.allowed);
        assert!(check.reason.contains("wrong seat"), "{}", check.reason);
        // A request for a near-miss name never exists: it was refused
        // at filing (see unknown_and_typo_names_fail_closed), so no
        // approval or issuance can cite it.
        assert!(
            load_requests(&store)
                .unwrap()
                .iter()
                .all(|r| r.name == "MODEL_API_KEY")
        );
    }

    #[test]
    fn deregistration_revokes_live_issuances() {
        let (_dir, store) = temp_store("deregister");
        let now = fixed_now();
        register_model_key(&store, now);
        let issued = issue_model_key(&store, "zd-developer", now);
        deregister_secret(
            &store,
            "MODEL_API_KEY",
            LEADER_APPROVER,
            "service retired",
            now,
        )
        .unwrap();
        let check = check_use(&store, &issued.request_id, "zd-developer", now).unwrap();
        assert!(!check.allowed);
        assert!(check.reason.contains("deregistered"), "{}", check.reason);
        let req = load_request(&store, &issued.request_id).unwrap();
        assert_eq!(req.state, RequestState::Revoked);
        // New requests under the name are refused.
        let err = request_secret(
            &store,
            RequestInput {
                name: "MODEL_API_KEY".to_string(),
                seat: "zd-developer".to_string(),
                task_id: None,
                purpose: "work".to_string(),
                scope: "task:DS-7".to_string(),
                until: rfc3339(now + Duration::days(1)),
                one_shot: false,
                broker_action: None,
            },
            now,
        )
        .unwrap_err();
        assert!(err.to_string().contains("deregistered"));
        // No live issuance remains under the name.
        let status = secret_status(&store, Some("MODEL_API_KEY"), now).unwrap();
        assert!(status[0].live.is_empty());
        assert!(status[0].deregistered);
    }

    #[test]
    fn approver_authority_follows_class_and_paid_flag() {
        let (_dir, store) = temp_store("authority");
        let now = fixed_now();
        register_model_key(&store, now);
        register_secret(
            &store,
            RegisterInput {
                name: "PAID_MODEL_KEY".to_string(),
                class: SecretClass::Seat,
                service: "paid provider".to_string(),
                owner: "zc-leader".to_string(),
                registered_by: "zc-leader".to_string(),
                default_until_days: 1,
                rotation_days: 30,
                paid: true,
                reason: "unlocks paid use".to_string(),
                force: false,
            },
            now,
        )
        .unwrap();
        // A seat secret approved by Zen is forbidden; by the Leader ok.
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        let err = approve_signed(&store, &req.request_id, ZEN_APPROVER, "tin 1", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        // A paid-use secret approved by the Leader is forbidden; by
        // Zen ok (D1: paid use needs a fresh Zen decision per use).
        let paid = request_secret(
            &store,
            RequestInput {
                name: "PAID_MODEL_KEY".to_string(),
                seat: "zd-developer".to_string(),
                task_id: None,
                purpose: "one paid run".to_string(),
                scope: "task:DS-7".to_string(),
                until: rfc3339(now + Duration::hours(12)),
                one_shot: true,
                broker_action: None,
            },
            now,
        )
        .unwrap();
        let err =
            approve_signed(&store, &paid.request_id, LEADER_APPROVER, "tin 1", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        approve_signed(&store, &paid.request_id, ZEN_APPROVER, "tin 1", now).unwrap();
    }

    #[test]
    fn issue_is_gated_on_approval_and_issuer() {
        let (_dir, store) = temp_store("issuegate");
        let now = fixed_now();
        register_model_key(&store, now);
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        // Not approved yet: issuance is refused.
        let err = issue_signed(&store, &req.request_id, OPERATOR_ISSUER, now).unwrap_err();
        assert_eq!(err.code(), exit_code::CONFLICT);
        approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        // An unknown issuer is forbidden; the requesting seat cannot
        // issue its own secret.
        let err = issue_signed(&store, &req.request_id, "zd-developer", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        let issued = issue_signed(&store, &req.request_id, OPERATOR_ISSUER, now).unwrap();
        assert_eq!(issued.state, RequestState::Issued);
        // D4: one Vault entry per (secret, seat) pair.
        assert_eq!(
            issued.vault_entry.as_deref(),
            Some("MODEL_API_KEY:zd-developer")
        );
    }

    #[test]
    fn lifetime_beyond_registry_default_is_refused() {
        let (_dir, store) = temp_store("lifetime");
        let now = fixed_now();
        register_model_key(&store, now);
        let err = request_secret(
            &store,
            RequestInput {
                name: "MODEL_API_KEY".to_string(),
                seat: "zd-developer".to_string(),
                task_id: None,
                purpose: "work".to_string(),
                scope: "task:DS-7".to_string(),
                until: rfc3339(now + Duration::days(8)),
                one_shot: false,
                broker_action: None,
            },
            now,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("lifetime-exceeds-default"),
            "{err}"
        );
    }

    #[test]
    fn one_shot_request_beyond_24h_is_refused() {
        let (_dir, store) = temp_store("oneshot24");
        let now = fixed_now();
        register_model_key(&store, now);
        // A one-shot asked past 24 hours is refused, even though the
        // registry default for the secret is 7 days (F1).
        let err = request_secret(
            &store,
            RequestInput {
                name: "MODEL_API_KEY".to_string(),
                seat: "zd-developer".to_string(),
                task_id: None,
                purpose: "one call".to_string(),
                scope: "task:DS-7".to_string(),
                until: rfc3339(now + Duration::days(2)),
                one_shot: true,
                broker_action: None,
            },
            now,
        )
        .unwrap_err();
        assert_eq!(err.code(), exit_code::VALIDATION);
        assert!(err.to_string().contains("lifetime-exceeds-24h"), "{err}");
        assert!(load_requests(&store).unwrap().is_empty());
        // Exactly 24 hours is the cap, not past it: allowed.
        let at_cap = request_model_key(&store, "zd-developer", now + Duration::hours(24), true);
        assert_eq!(at_cap.until, rfc3339(now + Duration::hours(24)));
        // A task-scoped request is unchanged: 7 days still allowed.
        let task = request_model_key(&store, "zd-developer", now + Duration::days(7), false);
        assert_eq!(task.until, rfc3339(now + Duration::days(7)));
    }

    #[test]
    fn broker_grant_beyond_24h_is_refused() {
        let (_dir, store) = temp_store("broker24");
        let now = fixed_now();
        register_user_secret(&store, now);
        let broker_request = |until: DateTime<Utc>| {
            request_secret(
                &store,
                RequestInput {
                    name: "ZEN_PERSONAL_LOGIN".to_string(),
                    seat: "zd-developer".to_string(),
                    task_id: Some("DS-7".to_string()),
                    purpose: "read the inbox once".to_string(),
                    scope: "task:DS-7".to_string(),
                    until: rfc3339(until),
                    one_shot: false,
                    broker_action: Some("read inbox".to_string()),
                },
                now,
            )
        };
        // Past 24 hours is refused, even though the registry default
        // for this secret is 1 day (F1).
        let err = broker_request(now + Duration::days(2)).unwrap_err();
        assert_eq!(err.code(), exit_code::VALIDATION);
        assert!(err.to_string().contains("lifetime-exceeds-24h"), "{err}");
        // 12 hours is inside the cap: allowed.
        let grant = broker_request(now + Duration::hours(12)).unwrap();
        assert_eq!(grant.until, rfc3339(now + Duration::hours(12)));
    }

    #[test]
    fn rotation_of_broker_grant_caps_at_24h() {
        let (_dir, store) = temp_store("brokerotate");
        let now = fixed_now();
        // A user secret whose registry default is 7 days: without the
        // cap, the rotated grant would live 7 days (the old code did).
        register_secret(
            &store,
            RegisterInput {
                name: "ZEN_PERSONAL_LOGIN".to_string(),
                class: SecretClass::User,
                service: "personal account".to_string(),
                owner: "zen".to_string(),
                registered_by: "zc-leader".to_string(),
                default_until_days: 7,
                rotation_days: 30,
                paid: false,
                reason: "broker-only personal login".to_string(),
                force: false,
            },
            now,
        )
        .unwrap();
        let req = request_secret(
            &store,
            RequestInput {
                name: "ZEN_PERSONAL_LOGIN".to_string(),
                seat: "zd-developer".to_string(),
                task_id: Some("DS-7".to_string()),
                purpose: "read the inbox once".to_string(),
                scope: "task:DS-7".to_string(),
                until: rfc3339(now + Duration::hours(12)),
                one_shot: false,
                broker_action: Some("read inbox".to_string()),
            },
            now,
        )
        .unwrap();
        approve_signed(&store, &req.request_id, ZEN_APPROVER, "tin 8071", now).unwrap();
        issue_signed(&store, &req.request_id, OPERATOR_ISSUER, now).unwrap();
        // The owner rotates; the new broker grant lives at most 24
        // hours, not the registry default (F1, via rotate_secret).
        let rotated = rotate_secret(&store, "ZEN_PERSONAL_LOGIN", "zen", "routine", now).unwrap();
        assert_eq!(rotated.len(), 1);
        let rotated = &rotated[0];
        assert_eq!(rotated.until, rfc3339(now + Duration::hours(24)));
        assert_eq!(rotated.broker_action.as_deref(), Some("read inbox"));
        assert_eq!(rotated.rotates.as_deref(), Some(req.request_id.as_str()));
    }

    #[test]
    fn deny_requires_the_approver() {
        let (_dir, store) = temp_store("denyauth");
        let now = fixed_now();
        register_model_key(&store, now);
        register_user_secret(&store, now);
        // A seat secret is denied by the Leader only: the requesting
        // seat and Zen are both refused (Q2, design section 4.4).
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        let err = deny_secret(&store, &req.request_id, "zd-developer", "no", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        let err = deny_secret(&store, &req.request_id, ZEN_APPROVER, "no", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        let denied = deny_secret(&store, &req.request_id, LEADER_APPROVER, "no", now).unwrap();
        assert_eq!(denied.state, RequestState::Denied);
        // A user secret is denied by Zen only: the Leader is refused.
        let broker = request_secret(
            &store,
            RequestInput {
                name: "ZEN_PERSONAL_LOGIN".to_string(),
                seat: "zd-developer".to_string(),
                task_id: None,
                purpose: "read the inbox once".to_string(),
                scope: "task:DS-7".to_string(),
                until: rfc3339(now + Duration::hours(12)),
                one_shot: false,
                broker_action: Some("read inbox".to_string()),
            },
            now,
        )
        .unwrap();
        let err = deny_secret(&store, &broker.request_id, LEADER_APPROVER, "no", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        let denied = deny_secret(&store, &broker.request_id, ZEN_APPROVER, "no", now).unwrap();
        assert_eq!(denied.state, RequestState::Denied);
    }

    #[test]
    fn revoke_requires_issuer_or_leader() {
        let (_dir, store) = temp_store("revokeauth");
        let now = fixed_now();
        register_model_key(&store, now);
        // Issued by Z Ops: the requesting seat and Zen are refused.
        let issued = issue_model_key(&store, "zd-developer", now);
        let err = revoke_secret(&store, &issued.request_id, "zd-developer", "no", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        let err = revoke_secret(&store, &issued.request_id, ZEN_APPROVER, "no", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        let revoked =
            revoke_secret(&store, &issued.request_id, OPERATOR_ISSUER, "no", now).unwrap();
        assert_eq!(revoked.state, RequestState::Revoked);
        // A second issuance is revoked by the Leader (Q2, design
        // sections 4.4 and 4.7).
        let issued = issue_model_key(&store, "zd-developer", now);
        let revoked =
            revoke_secret(&store, &issued.request_id, LEADER_APPROVER, "no", now).unwrap();
        assert_eq!(revoked.state, RequestState::Revoked);
    }

    fn request_user_broker(store: &SecretStore, seat: &str, now: DateTime<Utc>) -> SecretRequest {
        request_secret(
            store,
            RequestInput {
                name: "ZEN_PERSONAL_LOGIN".to_string(),
                seat: seat.to_string(),
                task_id: None,
                purpose: "read the inbox once".to_string(),
                scope: "task:DS-7".to_string(),
                until: rfc3339(now + Duration::hours(12)),
                one_shot: false,
                broker_action: Some("read inbox".to_string()),
            },
            now,
        )
        .unwrap()
    }

    fn issue_user_broker(store: &SecretStore, seat: &str, now: DateTime<Utc>) -> SecretRequest {
        let req = request_user_broker(store, seat, now);
        approve_signed(store, &req.request_id, ZEN_APPROVER, "tin 1", now).unwrap();
        issue_signed(store, &req.request_id, OPERATOR_ISSUER, now).unwrap()
    }

    #[test]
    fn withdraw_is_the_requesting_seat_own_act() {
        let (_dir, store) = temp_store("withdraw");
        let now = fixed_now();
        register_model_key(&store, now);
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        // Anyone but the requesting seat is refused: another seat,
        // and the Leader, who denies instead of withdrawing (F1).
        for by in ["zc-developer", LEADER_APPROVER] {
            let err =
                withdraw_secret(&store, &req.request_id, by, "changed my mind", now).unwrap_err();
            assert_eq!(err.code(), exit_code::FORBIDDEN);
        }
        let stored = load_request(&store, &req.request_id).unwrap();
        assert_eq!(stored.state, RequestState::Requested);
        // The requesting seat withdraws its own undecided request.
        let withdrawn = withdraw_secret(
            &store,
            &req.request_id,
            "zd-developer",
            "no longer needed",
            now,
        )
        .unwrap();
        assert_eq!(withdrawn.state, RequestState::Withdrawn);
        assert_eq!(withdrawn.deny_reason.as_deref(), Some("no longer needed"));
        // Withdrawn is terminal: no approve, deny, issue, revoke, or
        // second withdraw afterwards; the seat files a new request.
        assert_eq!(
            approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 1", now)
                .unwrap_err()
                .code(),
            exit_code::CONFLICT
        );
        assert_eq!(
            deny_secret(&store, &req.request_id, LEADER_APPROVER, "no", now)
                .unwrap_err()
                .code(),
            exit_code::CONFLICT
        );
        assert_eq!(
            issue_signed(&store, &req.request_id, OPERATOR_ISSUER, now)
                .unwrap_err()
                .code(),
            exit_code::CONFLICT
        );
        assert_eq!(
            revoke_secret(&store, &req.request_id, LEADER_APPROVER, "no", now)
                .unwrap_err()
                .code(),
            exit_code::CONFLICT
        );
        assert_eq!(
            withdraw_secret(&store, &req.request_id, "zd-developer", "again", now)
                .unwrap_err()
                .code(),
            exit_code::CONFLICT
        );
        // The check refuses a withdrawn request, and the audit shows
        // who withdrew it.
        let check = check_use(&store, &req.request_id, "zd-developer", now).unwrap();
        assert!(!check.allowed);
        assert!(check.reason.contains("withdrawn"), "{}", check.reason);
        let audit = load_audit(&store).unwrap();
        assert!(audit.iter().any(|e| e.state == RequestState::Withdrawn
            && e.actor == "zd-developer"
            && e.reason == "no longer needed"));
        // Listing by the withdrawn state finds it.
        let listed = list_requests(&store, None, Some(RequestState::Withdrawn), now).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].request_id, req.request_id);
    }

    #[test]
    fn withdraw_only_from_requested() {
        let (_dir, store) = temp_store("withdrawstate");
        let now = fixed_now();
        register_model_key(&store, now);
        // An approved request cannot be withdrawn: nothing is issued
        // yet, so it lapses at its until; a live issuance is ended by
        // revoke, not by withdraw.
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        let err =
            withdraw_secret(&store, &req.request_id, "zd-developer", "too late", now).unwrap_err();
        assert_eq!(err.code(), exit_code::CONFLICT);
        assert!(err.to_string().contains("approved"), "{}", err);
        let stored = load_request(&store, &req.request_id).unwrap();
        assert_eq!(stored.state, RequestState::Approved);
        // A denied request cannot be withdrawn either.
        let denied = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        deny_secret(&store, &denied.request_id, LEADER_APPROVER, "no", now).unwrap();
        let err = withdraw_secret(&store, &denied.request_id, "zd-developer", "too late", now)
            .unwrap_err();
        assert_eq!(err.code(), exit_code::CONFLICT);
    }

    #[test]
    fn withdraw_refuses_a_secret_shaped_reason() {
        let (_dir, store) = temp_store("withdrawshaped");
        let now = fixed_now();
        register_model_key(&store, now);
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        // A 40-hex string built at run time, never a literal in the
        // source: the writer refuses it with the pattern named.
        let shaped = format!("leaked {:040x}", 0xdeadbeefu64);
        let err =
            withdraw_secret(&store, &req.request_id, "zd-developer", &shaped, now).unwrap_err();
        assert_eq!(err.code(), exit_code::VALIDATION);
        assert!(err.to_string().contains("40-hex"), "{}", err);
        let stored = load_request(&store, &req.request_id).unwrap();
        assert_eq!(stored.state, RequestState::Requested);
        assert!(!file_has_shaped_value(&store));
    }

    #[test]
    fn zen_revokes_a_user_class_broker_grant() {
        let (_dir, store) = temp_store("zenrevoke");
        let now = fixed_now();
        register_model_key(&store, now);
        register_user_secret(&store, now);
        // A broker grant issued by Z Ops: Zen revokes it directly
        // (F2, Leader tin 8174). The grant is live before, dead after.
        let grant = issue_user_broker(&store, "zd-developer", now);
        assert_eq!(grant.state, RequestState::Issued);
        assert!(grant.vault_entry.is_none());
        let check = check_use(&store, &grant.request_id, "zd-developer", now).unwrap();
        assert!(check.allowed, "{check:?}");
        let revoked = revoke_secret(
            &store,
            &grant.request_id,
            ZEN_APPROVER,
            "key rotated by Zen",
            now,
        )
        .unwrap();
        assert_eq!(revoked.state, RequestState::Revoked);
        let check = check_use(&store, &grant.request_id, "zd-developer", now).unwrap();
        assert!(!check.allowed);
        assert!(check.reason.contains("revoked"), "{}", check.reason);
        // The issuer and the Leader can still revoke a user grant;
        // any other seat cannot.
        let grant = issue_user_broker(&store, "zd-developer", now);
        let revoked =
            revoke_secret(&store, &grant.request_id, OPERATOR_ISSUER, "done", now).unwrap();
        assert_eq!(revoked.state, RequestState::Revoked);
        let grant = issue_user_broker(&store, "zd-developer", now);
        let revoked =
            revoke_secret(&store, &grant.request_id, LEADER_APPROVER, "done", now).unwrap();
        assert_eq!(revoked.state, RequestState::Revoked);
        let grant = issue_user_broker(&store, "zd-developer", now);
        let err = revoke_secret(&store, &grant.request_id, "zc-developer", "no", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        // Unchanged for a seat secret: Zen still cannot revoke it
        // (revoke_requires_issuer_or_leader pins this).
        let issued = issue_model_key(&store, "zd-developer", now);
        let err = revoke_secret(&store, &issued.request_id, ZEN_APPROVER, "no", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
    }

    #[test]
    fn register_and_deregister_are_leader_only() {
        let (_dir, store) = temp_store("regauth");
        let now = fixed_now();
        // A seat may propose a registration; only the Leader lands it
        // (Q1, design section 4.3).
        let err = register_secret(
            &store,
            RegisterInput {
                name: "OTHER_KEY".to_string(),
                class: SecretClass::Seat,
                service: "other".to_string(),
                owner: "zc-leader".to_string(),
                registered_by: "zd-developer".to_string(),
                default_until_days: 7,
                rotation_days: 90,
                paid: false,
                reason: "proposed by a seat".to_string(),
                force: false,
            },
            now,
        )
        .unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        assert!(load_registry(&store).unwrap().is_empty());
        register_model_key(&store, now);
        let err = deregister_secret(&store, "MODEL_API_KEY", "zd-developer", "a seat tries", now)
            .unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        deregister_secret(&store, "MODEL_API_KEY", LEADER_APPROVER, "retired", now).unwrap();
    }

    /// Raw lines for a name in the registry file: the folded view hides
    /// shadow cards, so count the file itself (issue #278).
    fn registry_lines(store: &SecretStore, name: &str) -> usize {
        let text = std::fs::read_to_string(store.registry_path()).unwrap();
        text.lines()
            .filter(|l| l.contains(&format!("\"name\":\"{name}\"")))
            .count()
    }

    #[test]
    fn register_duplicate_name_is_refused_without_force() {
        let (_dir, store) = temp_store("regdup");
        let now = fixed_now();
        register_secret(
            &store,
            RegisterInput {
                name: "K".to_string(),
                class: SecretClass::Seat,
                service: "s".to_string(),
                owner: "zen".to_string(),
                registered_by: LEADER_APPROVER.to_string(),
                default_until_days: 7,
                rotation_days: 30,
                paid: false,
                reason: "lan1".to_string(),
                force: false,
            },
            now,
        )
        .unwrap();
        // A second registration under the same name is refused (issue
        // #278): the policy class must not move silently.
        let err = register_secret(
            &store,
            RegisterInput {
                name: "K".to_string(),
                class: SecretClass::User,
                service: "s".to_string(),
                owner: "zen".to_string(),
                registered_by: LEADER_APPROVER.to_string(),
                default_until_days: 90,
                rotation_days: 365,
                paid: false,
                reason: "lan2".to_string(),
                force: false,
            },
            now,
        )
        .unwrap_err();
        assert_eq!(err.code(), exit_code::CONFLICT);
        // Nothing changed: the class is still seat, and the file still
        // holds one card for the name (no shadow card).
        let entries = load_registry(&store).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].class, SecretClass::Seat);
        assert_eq!(registry_lines(&store, "K"), 1);
        // --force replaces in place: one card per name, new class.
        let replaced = register_secret(
            &store,
            RegisterInput {
                name: "K".to_string(),
                class: SecretClass::User,
                service: "s".to_string(),
                owner: "zen".to_string(),
                registered_by: LEADER_APPROVER.to_string(),
                default_until_days: 90,
                rotation_days: 365,
                paid: false,
                reason: "lan2".to_string(),
                force: true,
            },
            now,
        )
        .unwrap();
        assert_eq!(replaced.class, SecretClass::User);
        assert_eq!(registry_lines(&store, "K"), 1);
        let entries = load_registry(&store).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].class, SecretClass::User);
        // After a deregistration, re-registration stays free.
        deregister_secret(&store, "K", LEADER_APPROVER, "retired", now).unwrap();
        register_secret(
            &store,
            RegisterInput {
                name: "K".to_string(),
                class: SecretClass::Seat,
                service: "s".to_string(),
                owner: "zen".to_string(),
                registered_by: LEADER_APPROVER.to_string(),
                default_until_days: 7,
                rotation_days: 30,
                paid: false,
                reason: "lan3".to_string(),
                force: false,
            },
            now,
        )
        .unwrap();
    }

    #[test]
    fn request_ids_are_sequential_per_day() {
        let (_dir, store) = temp_store("ids");
        let now = fixed_now();
        register_model_key(&store, now);
        let first = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        let second = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        assert_eq!(first.request_id, "sr-20261108-001");
        assert_eq!(second.request_id, "sr-20261108-002");
    }

    /// Issue #318: absurd day counts are refused at registration, so a
    /// typo can never poison the registry for every later command.
    #[test]
    fn register_rejects_absurd_day_counts() {
        let (_dir, store) = temp_store("days-cap");
        let now = fixed_now();
        let input = |default_until_days: i64, rotation_days: i64| RegisterInput {
            name: "BIG_DAYS".to_string(),
            class: SecretClass::Seat,
            service: "s".to_string(),
            owner: "zc-leader".to_string(),
            registered_by: LEADER_APPROVER.to_string(),
            default_until_days,
            rotation_days,
            paid: false,
            reason: "cap".to_string(),
            force: false,
        };
        let err = register_secret(&store, input(100_000_000, 30), now).unwrap_err();
        assert_eq!(err.code(), exit_code::VALIDATION);
        // Zero days was already refused; the cap binds both fields.
        assert!(register_secret(&store, input(0, 30), now).is_err());
        assert!(register_secret(&store, input(7, 0), now).is_err());
        assert!(register_secret(&store, input(7, 100_000_000), now).is_err());
        assert!(register_secret(&store, input(36501, 30), now).is_err());
        assert!(register_secret(&store, input(7, 36501), now).is_err());
        // The cap itself registers.
        register_secret(&store, input(36500, 36500), now).unwrap();
    }

    /// Issue #320: a registration naming no owner, service, or reason
    /// is refused, so an empty field can never land in the registry.
    #[test]
    fn register_without_owner_service_or_reason_is_refused() {
        let (_dir, store) = temp_store("missingregister");
        let now = fixed_now();
        let input = |service: &str, owner: &str, reason: &str| RegisterInput {
            name: "EMPTY_FIELD".to_string(),
            class: SecretClass::Seat,
            service: service.to_string(),
            owner: owner.to_string(),
            registered_by: LEADER_APPROVER.to_string(),
            default_until_days: 7,
            rotation_days: 90,
            paid: false,
            reason: reason.to_string(),
            force: false,
        };
        for (service, owner, reason) in [
            ("", "zc-leader", "provider key"),
            ("   ", "zc-leader", "provider key"),
            ("model-service", "", "provider key"),
            ("model-service", "  ", "provider key"),
            ("model-service", "zc-leader", ""),
            ("model-service", "zc-leader", " "),
        ] {
            let err = register_secret(&store, input(service, owner, reason), now).unwrap_err();
            assert_eq!(err.code(), exit_code::VALIDATION);
        }
        assert!(load_registry(&store).unwrap().is_empty());
    }

    /// Issue #318: a registry entry already on disk with an absurd day
    /// count fails closed with an error instead of panicking.
    #[test]
    fn absurd_days_on_disk_fail_closed_not_panic() {
        let (_dir, store) = temp_store("days-disk");
        let now = fixed_now();
        let entry = RegistryEntry {
            v: 1,
            name: "BIG_DAYS".to_string(),
            class: SecretClass::Seat,
            service: "s".to_string(),
            owner: "zc-leader".to_string(),
            registered_by: LEADER_APPROVER.to_string(),
            registered_at: rfc3339(now),
            default_until_days: 100_000_000,
            rotation_days: 100_000_000,
            paid: false,
            reason: "hand-written bad entry".to_string(),
            deregistered: false,
            signatures: Vec::new(),
        };
        std::fs::create_dir_all(&store.dir).unwrap();
        std::fs::write(
            store.registry_path(),
            serde_json::to_string(&entry).unwrap(),
        )
        .unwrap();
        // The issue's repro: request and status must not panic.
        let req = request_secret(
            &store,
            RequestInput {
                name: "BIG_DAYS".to_string(),
                seat: "zc-developer".to_string(),
                task_id: None,
                purpose: "p".to_string(),
                scope: "s".to_string(),
                until: rfc3339(now + Duration::days(1)),
                one_shot: false,
                broker_action: None,
            },
            now,
        );
        assert!(req.is_err());
        assert!(secret_status(&store, None, now).is_err());
        // max_until on the same entry errors instead of panicking.
        assert!(max_until(&entry, false, now).is_err());
    }

    /// Issue #319: concurrent requests get distinct ids and none is
    /// lost: the store lock serializes load-then-append.
    #[test]
    fn concurrent_requests_keep_distinct_ids() {
        let (_dir, store) = temp_store("lock-ids");
        let now = fixed_now();
        register_model_key(&store, now);
        let threads = 8;
        let mut ids: Vec<String> = std::thread::scope(|s| {
            let mut handles = Vec::new();
            for _ in 0..threads {
                let store = store.clone();
                handles.push(s.spawn(move || {
                    request_secret(
                        &store,
                        RequestInput {
                            name: "MODEL_API_KEY".to_string(),
                            seat: "zc-developer".to_string(),
                            task_id: None,
                            purpose: "concurrent id check".to_string(),
                            scope: "task:DS-7".to_string(),
                            until: rfc3339(now + Duration::days(1)),
                            one_shot: false,
                            broker_action: None,
                        },
                        now,
                    )
                    .unwrap()
                    .request_id
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), threads);
        // No append lost to the latest-wins fold either.
        assert_eq!(load_requests(&store).unwrap().len(), threads);
    }

    /// Issue #319: two concurrent uses of one one-shot issuance
    /// consume it exactly once; the second is a DENY.
    #[test]
    fn concurrent_one_shot_use_consumes_once() {
        let (_dir, store) = temp_store("lock-oneshot");
        let now = fixed_now();
        register_model_key(&store, now);
        let req = request_model_key(&store, "zc-developer", now + Duration::hours(1), true);
        approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 8071", now).unwrap();
        issue_signed(&store, &req.request_id, OPERATOR_ISSUER, now).unwrap();
        let id = req.request_id.clone();
        let (first, second) = std::thread::scope(|s| {
            let a = s.spawn(|| record_use(&store, &id, "zc-developer", now));
            let b = s.spawn(|| record_use(&store, &id, "zc-developer", now));
            (a.join().unwrap(), b.join().unwrap())
        });
        let oks = [first.is_ok(), second.is_ok()]
            .iter()
            .filter(|o| **o)
            .count();
        assert_eq!(oks, 1, "exactly one concurrent use consumes the one-shot");
        let ok = if first.is_ok() { first } else { second }.unwrap();
        assert!(ok.consumed);
        // The loser sees the consumption: a second use is a DENY.
        let denied = check_use(&store, &id, "zc-developer", now).unwrap();
        assert!(!denied.allowed);
    }

    /// Issue #319: a store locked by another process fails closed
    /// with the locked message after the bounded wait, instead of
    /// hanging or writing through the other holder.
    #[test]
    fn locked_store_fails_closed_after_bounded_wait() {
        use fs2::FileExt;
        let (_dir, store) = temp_store("lock-held");
        let now = fixed_now();
        register_model_key(&store, now);
        // Hold the lock from outside the store API, as another CLI
        // invocation would.
        let lock_path = store.dir.join(LOCK_FILE);
        std::fs::create_dir_all(&store.dir).unwrap();
        let held = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        held.lock_exclusive().unwrap();
        let start = std::time::Instant::now();
        let err = register_secret(
            &store,
            RegisterInput {
                name: "OTHER_KEY".to_string(),
                class: SecretClass::Seat,
                service: "s".to_string(),
                owner: "zc-leader".to_string(),
                registered_by: LEADER_APPROVER.to_string(),
                default_until_days: 7,
                rotation_days: 30,
                paid: false,
                reason: "locked".to_string(),
                force: false,
            },
            now,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("locked by another operation"),
            "unexpected error: {err}"
        );
        // The wait is bounded (10s) and actually waited, not instant.
        assert!(start.elapsed() >= std::time::Duration::from_secs(9));
        drop(held);
    }

    #[test]
    fn rotation_keeps_old_value_through_grace_then_replaces_it() {
        let (_dir, store) = temp_store("rotate");
        let now = fixed_now();
        register_model_key(&store, now);
        // The issuance lives 7 days, so the 24-hour rotation grace -
        // not the issuance until - is what ends the old value.
        let req = request_model_key(&store, "zd-developer", now + Duration::days(7), false);
        approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        let issued = issue_signed(&store, &req.request_id, OPERATOR_ISSUER, now).unwrap();
        // Only the owner (or the Leader) rotates.
        let err =
            rotate_secret(&store, "MODEL_API_KEY", "zd-developer", "routine", now).unwrap_err();
        assert_eq!(err.code(), exit_code::FORBIDDEN);
        let rotated =
            rotate_secret(&store, "MODEL_API_KEY", LEADER_APPROVER, "routine", now).unwrap();
        assert_eq!(rotated.len(), 1);
        let rotated = &rotated[0];
        assert_eq!(rotated.rotates.as_deref(), Some(issued.request_id.as_str()));
        assert_eq!(rotated.state, RequestState::Requested);
        assert!(rotated.purpose.contains(&issued.request_id));
        // During grace the old issuance still works.
        let during = now + Duration::hours(12);
        let check = check_use(&store, &issued.request_id, "zd-developer", during).unwrap();
        assert!(check.allowed, "{check:?}");
        // After grace the old value is dead: state `rotated`, check DENY.
        let after = now + Duration::hours(25);
        let old = load_request(&store, &issued.request_id).unwrap();
        assert_eq!(effective_state(&old, after, false), RequestState::Rotated);
        let check = check_use(&store, &issued.request_id, "zd-developer", after).unwrap();
        assert!(!check.allowed);
        assert!(check.reason.contains("rotated"), "{}", check.reason);
        // The new request can go through the normal flow.
        approve_signed(&store, &rotated.request_id, LEADER_APPROVER, "tin 1", after).unwrap();
        let new_issued = issue_signed(&store, &rotated.request_id, OPERATOR_ISSUER, after).unwrap();
        assert_eq!(new_issued.state, RequestState::Issued);
    }

    #[test]
    fn rotation_rotates_every_live_issuance_not_just_the_latest() {
        // Issue #699: when a secret is issued to several seats,
        // rotating it must rotate every live issuance. Rotating only
        // the latest leaves the other seats on the old value past
        // grace, so a compromised key is never actually revoked.
        let (_dir, store) = temp_store("rotate-all");
        let now = fixed_now();
        register_model_key(&store, now);
        let first = request_model_key(&store, "zd-developer", now + Duration::days(7), false);
        approve_signed(&store, &first.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        let first_issued = issue_signed(&store, &first.request_id, OPERATOR_ISSUER, now).unwrap();
        let second = request_model_key(&store, "sd-developer", now + Duration::days(7), false);
        approve_signed(&store, &second.request_id, LEADER_APPROVER, "tin 1", now).unwrap();
        let second_issued = issue_signed(&store, &second.request_id, OPERATOR_ISSUER, now).unwrap();

        let rotated =
            rotate_secret(&store, "MODEL_API_KEY", LEADER_APPROVER, "routine", now).unwrap();
        assert_eq!(rotated.len(), 2, "one replacement per live issuance");
        for issued in [&first_issued, &second_issued] {
            assert!(
                rotated
                    .iter()
                    .any(|r| r.rotates.as_deref() == Some(issued.request_id.as_str())
                        && r.seat == issued.seat),
                "returned replacements miss issuance {} (seat {})",
                issued.request_id,
                issued.seat
            );
        }

        // Both old issuances carry the rotation grace...
        for issued in [&first_issued, &second_issued] {
            let old = load_request(&store, &issued.request_id).unwrap();
            assert!(
                old.grace_until.is_some(),
                "issuance {} for seat {} got no rotation grace",
                issued.request_id,
                issued.seat
            );
        }
        // ...and after grace both old values are dead.
        let after = now + Duration::hours(25);
        for (issued, seat) in [
            (&first_issued, "zd-developer"),
            (&second_issued, "sd-developer"),
        ] {
            let old = load_request(&store, &issued.request_id).unwrap();
            assert_eq!(
                effective_state(&old, after, false),
                RequestState::Rotated,
                "seat {seat} issuance must be rotated after grace"
            );
            let check = check_use(&store, &issued.request_id, seat, after).unwrap();
            assert!(
                !check.allowed,
                "seat {seat} old value still usable: {check:?}"
            );
            assert!(check.reason.contains("rotated"), "{}", check.reason);
        }
        // One replacement request per holding seat, linked by rotates.
        let requests = load_requests(&store).unwrap();
        let replacements: Vec<&SecretRequest> =
            requests.iter().filter(|r| r.rotates.is_some()).collect();
        assert_eq!(
            replacements.len(),
            2,
            "expected one rotation request per live issuance: {replacements:?}"
        );
        for issued in [&first_issued, &second_issued] {
            assert!(
                replacements
                    .iter()
                    .any(|r| r.rotates.as_deref() == Some(issued.request_id.as_str())
                        && r.seat == issued.seat),
                "no replacement request for issuance {} (seat {})",
                issued.request_id,
                issued.seat
            );
        }
    }

    #[test]
    fn denied_requests_are_terminal_and_state_moves_forward_only() {
        let (_dir, store) = temp_store("terminal");
        let now = fixed_now();
        register_model_key(&store, now);
        let req = request_model_key(&store, "zd-developer", now + Duration::days(1), false);
        deny_secret(&store, &req.request_id, LEADER_APPROVER, "not needed", now).unwrap();
        let err =
            approve_signed(&store, &req.request_id, LEADER_APPROVER, "tin 1", now).unwrap_err();
        assert_eq!(err.code(), exit_code::CONFLICT);
        let err = revoke_secret(&store, &req.request_id, LEADER_APPROVER, "no", now).unwrap_err();
        assert_eq!(err.code(), exit_code::CONFLICT);
    }

    #[test]
    fn budgets_hold_on_100_line_files() {
        let (_dir, store) = temp_store("budgets");
        let now = fixed_now();
        // Seed 100 registry lines and 100 request lines.
        for i in 0..100 {
            register_secret(
                &store,
                RegisterInput {
                    name: format!("SEED_KEY_{i:03}"),
                    class: SecretClass::Seat,
                    service: "seed".to_string(),
                    owner: "zc-leader".to_string(),
                    registered_by: "zc-leader".to_string(),
                    default_until_days: 7,
                    rotation_days: 90,
                    paid: false,
                    reason: "budget seed".to_string(),
                    force: false,
                },
                now,
            )
            .unwrap();
        }
        register_model_key(&store, now);
        for i in 0..100 {
            request_secret(
                &store,
                RequestInput {
                    name: "MODEL_API_KEY".to_string(),
                    seat: "zd-developer".to_string(),
                    task_id: None,
                    purpose: "seed work".to_string(),
                    scope: format!("task:S-{i}"),
                    until: rfc3339(now + Duration::days(1)),
                    one_shot: false,
                    broker_action: None,
                },
                now,
            )
            .unwrap();
        }
        let start = Instant::now();
        request_secret(
            &store,
            RequestInput {
                name: "MODEL_API_KEY".to_string(),
                seat: "zd-developer".to_string(),
                task_id: None,
                purpose: "budget probe".to_string(),
                scope: "task:budget".to_string(),
                until: rfc3339(now + Duration::days(1)),
                one_shot: false,
                broker_action: None,
            },
            now,
        )
        .unwrap();
        let request_elapsed = start.elapsed();
        eprintln!("budget: request on 100-line files took {request_elapsed:?}");
        // Budget widened 10 -> 25 ms (Leader decision, tin 19778, 22/11):
        // macOS arm64 CI measured 13.16 ms once; the hard assert stays.
        assert!(
            request_elapsed.as_millis() < 25,
            "request took {request_elapsed:?}, budget is under 25 ms on 100-line files"
        );
        let start = Instant::now();
        let listed = list_requests(&store, None, None, now).unwrap();
        assert_eq!(listed.len(), 101);
        let list_elapsed = start.elapsed();
        eprintln!("budget: list on 100-line files took {list_elapsed:?}");
        assert!(
            list_elapsed.as_millis() < 50,
            "list took {list_elapsed:?}, budget is under 50 ms"
        );
        let start = Instant::now();
        let status = secret_status(&store, None, now).unwrap();
        assert_eq!(status.len(), 101);
        let status_elapsed = start.elapsed();
        eprintln!("budget: status on 100-line files took {status_elapsed:?}");
        assert!(
            status_elapsed.as_millis() < 50,
            "status took {status_elapsed:?}, budget is under 50 ms"
        );
    }

    #[test]
    fn preview_register_secret_reports_the_entry_it_would_replace() {
        // Kills the == -> != mutant at the `existing` lookup:
        // cargo-mutants tests only the mutated package, so a zen-cli
        // integration test cannot kill a zen-core mutant; this unit
        // test is the one that runs for it.
        let (_dir, store) = temp_store("preview_replace");
        let now = fixed_now();
        register_model_key(&store, now);

        // A fresh name has nothing to replace.
        let (_, existing) = preview_register_secret(
            &store,
            &RegisterInput {
                name: "FRESH_KEY".to_string(),
                class: SecretClass::Seat,
                service: "model-service".to_string(),
                owner: "zc-leader".to_string(),
                registered_by: "zc-leader".to_string(),
                default_until_days: 7,
                rotation_days: 90,
                paid: false,
                reason: "fresh key".to_string(),
                force: false,
            },
            now,
        )
        .unwrap();
        assert!(existing.is_none(), "fresh name must replace nothing");

        // A taken name reports the entry it would replace.
        let (_, existing) = preview_register_secret(
            &store,
            &RegisterInput {
                name: "MODEL_API_KEY".to_string(),
                class: SecretClass::Seat,
                service: "model-service".to_string(),
                owner: "zc-leader".to_string(),
                registered_by: "zc-leader".to_string(),
                default_until_days: 7,
                rotation_days: 90,
                paid: false,
                reason: "provider key for verification runs".to_string(),
                force: true,
            },
            now,
        )
        .unwrap();
        let old = existing.expect("preview must report the entry it would replace");
        assert_eq!(old.name, "MODEL_API_KEY");
    }
}
