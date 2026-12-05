//! DS-7 `zen secret` commands.
//!
//! A thin wrapper over `zen_core::secret`: argument parsing and output
//! formatting only. All rules live in the engine - the request
//! lifecycle, the approver split, the writer refusal for secret-shaped
//! values, expiry, revocation, rotation, and redaction. No command in
//! this file ever prints a secret value, because no value ever passes
//! through it: `issue` records the human act of placing the value, it
//! does not carry the value.

use std::path::Path;

use anyhow::Result;
use chrono::Utc;

use crate::cli::{OutputFormat, SecretArgs, SecretIdentitySubcommand, SecretSubcommand};
use crate::{coded_error, exit_code};
use zen_core::secret::{
    RegisterInput, RegistryEntry, RequestInput, RequestState, SeatIdentity, SecretClass,
    SecretRequest, SecretStatus, SecretStore, SignatureStatus, approve_secret_signed, check_use,
    deny_secret_signed, deregister_secret_signed, init_identity, issue_secret_signed,
    list_requests, load_approvers, load_identity, preview_approve_secret, preview_register_secret,
    record_use, register_approver, register_secret_signed, request_secret, revoke_secret_signed,
    rotate_secret_signed, secret_status, verify_signatures, withdraw_secret_signed,
};

/// Issue #695: a decision command runs only under this store's seat
/// identity, and `--by` must name that seat. The identity key signs
/// the decision, so claiming another seat requires holding its key.
fn require_identity(store: &SecretStore, by: &str) -> Result<SeatIdentity> {
    let identity = load_identity(store).map_err(map_err)?.ok_or_else(|| {
        coded_error(
            exit_code::FORBIDDEN,
            "no seat identity provisioned: run `zen secret identity init --seat <seat>` first",
        )
    })?;
    if identity.seat != by {
        return Err(coded_error(
            exit_code::FORBIDDEN,
            format!(
                "--by '{by}' does not match this store's seat identity '{}': decisions are signed by the identity seat",
                identity.seat
            ),
        ));
    }
    Ok(identity)
}

fn print_json(value: &serde_json::Value, raw: bool) -> Result<()> {
    if raw {
        println!("{}", serde_json::to_string(value)?);
    } else {
        println!("{}", serde_json::to_string_pretty(value)?);
    }
    Ok(())
}

fn render_request_text(req: &SecretRequest) -> String {
    let mut line = format!(
        "{} {} {} {} until {}",
        req.request_id,
        req.name,
        req.seat,
        req.state.as_str(),
        req.until
    );
    if let Some(vault) = &req.vault_entry {
        line.push_str(&format!(" vault-entry {vault}"));
    }
    if let Some(rotates) = &req.rotates {
        line.push_str(&format!(" rotates {rotates}"));
    }
    line
}

fn render_status_text(status: &SecretStatus) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} registered={} class={} deregistered={} live={}",
        status.name,
        status.registered,
        status.class.map(|c| c.as_str()).unwrap_or("unregistered"),
        status.deregistered,
        status.live.len()
    ));
    if let Some(due) = &status.next_rotation_due {
        out.push_str(&format!(" next-rotation-due {due}"));
    }
    out.push('\n');
    for live in &status.live {
        out.push_str(&format!(
            "  {} {} {} until {}\n",
            live.request_id,
            live.seat,
            live.state.as_str(),
            live.until
        ));
    }
    out
}

fn render_entry_text(entry: &RegistryEntry) -> String {
    format!(
        "{} class={} service={} owner={} registered-by={} default-until-days={} rotation-days={} paid={} deregistered={}",
        entry.name,
        entry.class.as_str(),
        entry.service,
        entry.owner,
        entry.registered_by,
        entry.default_until_days,
        entry.rotation_days,
        entry.paid,
        entry.deregistered
    )
}

/// The seat filing a request: `--seat`, or the `ZEN_SEAT` environment
/// variable. There is no default seat: a request filed under the wrong
/// seat is worse than a request refused for naming none.
fn request_seat(flag: Option<&str>) -> Result<String> {
    if let Some(seat) = flag.filter(|s| !s.trim().is_empty()) {
        return Ok(seat.to_string());
    }
    if let Ok(seat) = std::env::var("ZEN_SEAT")
        && !seat.trim().is_empty()
    {
        return Ok(seat);
    }
    Err(coded_error(
        exit_code::VALIDATION,
        "no seat named: pass --seat, or set ZEN_SEAT",
    ))
}

fn map_err(e: zen_core::secret::SecretError) -> anyhow::Error {
    coded_error(e.code(), e.to_string())
}

/// Run one `zen secret` subcommand. `--quiet` silences stdout only:
/// the record is still written, errors still surface, and the exit
/// code never changes.
pub fn run_secret(
    args: &SecretArgs,
    format: &OutputFormat,
    quiet: bool,
    raw: bool,
    home: Option<&Path>,
) -> Result<i32> {
    let Some(home) = home else {
        anyhow::bail!("cannot determine home directory");
    };
    let store = SecretStore::new(home.join(".zen"));
    let now = Utc::now();
    match &args.command {
        SecretSubcommand::Request {
            name,
            purpose,
            scope,
            until,
            task,
            one_shot,
            broker_action,
            seat,
        } => {
            let seat = request_seat(seat.as_deref())?;
            // Issue #695: filing binds the request to the identity
            // seat, so a later withdraw can prove it is the filer.
            require_identity(&store, &seat)?;
            let req = request_secret(
                &store,
                RequestInput {
                    name: name.clone(),
                    seat,
                    task_id: task.clone(),
                    purpose: purpose.clone(),
                    scope: scope.clone(),
                    until: until.clone(),
                    one_shot: *one_shot,
                    broker_action: broker_action.clone(),
                },
                now,
            )
            .map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::to_value(&req)?, raw)?
                    }
                    OutputFormat::Text => println!("{}", render_request_text(&req)),
                }
            }
            Ok(0)
        }
        SecretSubcommand::List { seat, state } => {
            let state = match state {
                Some(s) => Some(RequestState::parse(s).ok_or_else(|| {
                    coded_error(
                        exit_code::VALIDATION,
                        format!(
                            "invalid state '{s}': expected one of requested, approved, denied, issued, active, expired, revoked, rotated, withdrawn"
                        ),
                    )
                })?),
                None => None,
            };
            let requests = list_requests(&store, seat.as_deref(), state, now).map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::json!({ "requests": requests }), raw)?
                    }
                    OutputFormat::Text => {
                        for req in &requests {
                            println!("{}", render_request_text(req));
                        }
                    }
                }
            }
            Ok(0)
        }
        SecretSubcommand::Approve {
            request,
            by,
            evidence,
            dry_run,
        } => {
            if *dry_run {
                let req =
                    preview_approve_secret(&store, request, by, evidence, now).map_err(map_err)?;
                if !quiet {
                    match format {
                        OutputFormat::Json | OutputFormat::StreamJson => {
                            print_json(&serde_json::to_value(&req)?, raw)?
                        }
                        OutputFormat::Text => {
                            println!("would approve {}", render_request_text(&req));
                            println!("  state: requested -> approved");
                            println!("(no change made; drop --dry-run to apply)");
                        }
                    }
                }
                return Ok(0);
            }
            let identity = require_identity(&store, by)?;
            let req = approve_secret_signed(&store, request, &identity, evidence, now)
                .map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::to_value(&req)?, raw)?
                    }
                    OutputFormat::Text => {
                        println!("approved {}", render_request_text(&req));
                    }
                }
            }
            Ok(0)
        }
        SecretSubcommand::Deny {
            request,
            by,
            reason,
        } => {
            let identity = require_identity(&store, by)?;
            let req =
                deny_secret_signed(&store, request, &identity, reason, now).map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::to_value(&req)?, raw)?
                    }
                    OutputFormat::Text => println!("denied {}", render_request_text(&req)),
                }
            }
            Ok(0)
        }
        SecretSubcommand::Withdraw {
            request,
            by,
            reason,
        } => {
            let identity = require_identity(&store, by)?;
            let req =
                withdraw_secret_signed(&store, request, &identity, reason, now).map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::to_value(&req)?, raw)?
                    }
                    OutputFormat::Text => println!("withdrawn {}", render_request_text(&req)),
                }
            }
            Ok(0)
        }
        SecretSubcommand::Issue { request, by } => {
            let identity = require_identity(&store, by)?;
            let req = issue_secret_signed(&store, request, &identity, now).map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::to_value(&req)?, raw)?
                    }
                    OutputFormat::Text => println!("issued {}", render_request_text(&req)),
                }
            }
            Ok(0)
        }
        SecretSubcommand::Use { request, seat } => {
            let seat = request_seat(seat.as_deref())?;
            // The seat reports its own use, so it proves it holds
            // this store's seat identity, like every other seat act.
            let _identity = require_identity(&store, &seat)?;
            let used = record_use(&store, request, &seat, now).map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::to_value(&used)?, raw)?
                    }
                    OutputFormat::Text => println!(
                        "used {}: state {}{}",
                        request,
                        used.state.as_str(),
                        if used.consumed {
                            " (one-shot consumed)"
                        } else {
                            ""
                        }
                    ),
                }
            }
            Ok(0)
        }
        SecretSubcommand::Check { request, seat } => {
            let seat = request_seat(seat.as_deref())?;
            let check = check_use(&store, request, &seat, now).map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::to_value(&check)?, raw)?
                    }
                    OutputFormat::Text => println!(
                        "{} request {request} for {seat}: {}",
                        if check.allowed { "allowed" } else { "refused" },
                        check.reason
                    ),
                }
            }
            if check.allowed {
                Ok(0)
            } else {
                Err(coded_error(exit_code::FORBIDDEN, check.reason))
            }
        }
        SecretSubcommand::Revoke {
            request,
            by,
            reason,
        } => {
            let identity = require_identity(&store, by)?;
            let req =
                revoke_secret_signed(&store, request, &identity, reason, now).map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::to_value(&req)?, raw)?
                    }
                    OutputFormat::Text => println!("revoked {}", render_request_text(&req)),
                }
            }
            Ok(0)
        }
        SecretSubcommand::Rotate { name, by, reason } => {
            let identity = require_identity(&store, by)?;
            // Issue #699: one replacement request per live issuance.
            let reqs =
                rotate_secret_signed(&store, name, &identity, reason, now).map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::to_value(&reqs)?, raw)?
                    }
                    OutputFormat::Text => {
                        for req in &reqs {
                            println!("rotation {}", render_request_text(req));
                        }
                    }
                }
            }
            Ok(0)
        }
        SecretSubcommand::Register {
            name,
            class,
            service,
            owner,
            by,
            default_until_days,
            rotation_days,
            paid,
            reason,
            force,
            dry_run,
        } => {
            let class = SecretClass::parse(class).ok_or_else(|| {
                coded_error(
                    exit_code::VALIDATION,
                    format!("invalid class '{class}': expected seat or user"),
                )
            })?;
            let input = RegisterInput {
                name: name.clone(),
                class,
                service: service.clone(),
                owner: owner.clone(),
                registered_by: by.clone(),
                default_until_days: *default_until_days,
                rotation_days: *rotation_days,
                paid: *paid,
                reason: reason.clone(),
                force: *force,
            };
            if *dry_run {
                let (entry, existing) =
                    preview_register_secret(&store, &input, now).map_err(map_err)?;
                if !quiet {
                    match format {
                        OutputFormat::Json | OutputFormat::StreamJson => print_json(
                            &serde_json::json!({
                                "dry_run": true,
                                "would_register": entry,
                                "replaces": existing,
                            }),
                            raw,
                        )?,
                        OutputFormat::Text => {
                            println!(
                                "would append registration for {} to {}",
                                entry.name,
                                store.registry_path().display()
                            );
                            println!("  {}", render_entry_text(&entry));
                            if let Some(old) = &existing {
                                println!("  replaces: {}", render_entry_text(old));
                            }
                            println!("(no change made; drop --dry-run to apply)");
                        }
                    }
                }
                return Ok(0);
            }
            let identity = require_identity(&store, by)?;
            let entry = register_secret_signed(&store, input, &identity, now).map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::to_value(&entry)?, raw)?
                    }
                    OutputFormat::Text => println!("registered {}", render_entry_text(&entry)),
                }
            }
            Ok(0)
        }
        SecretSubcommand::Deregister { name, by, reason } => {
            let identity = require_identity(&store, by)?;
            let entry =
                deregister_secret_signed(&store, name, &identity, reason, now).map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::to_value(&entry)?, raw)?
                    }
                    OutputFormat::Text => println!("deregistered {}", render_entry_text(&entry)),
                }
            }
            Ok(0)
        }
        SecretSubcommand::Identity { command } => match command {
            SecretIdentitySubcommand::Init { seat } => {
                let identity = init_identity(&store, seat).map_err(map_err)?;
                if !quiet {
                    match format {
                        OutputFormat::Json | OutputFormat::StreamJson => print_json(
                            &serde_json::json!({
                                "seat": identity.seat,
                                "public_key": identity.public_key_hex(),
                            }),
                            raw,
                        )?,
                        OutputFormat::Text => {
                            println!("identity {} {}", identity.seat, identity.public_key_hex());
                            println!(
                                "register this public key with the Leader: zen secret identity register --seat {} --public-key {}",
                                identity.seat,
                                identity.public_key_hex()
                            );
                        }
                    }
                }
                Ok(0)
            }
            SecretIdentitySubcommand::Show => {
                let identity = load_identity(&store).map_err(map_err)?;
                let keys = load_approvers(&store).map_err(map_err)?;
                if !quiet {
                    match format {
                        OutputFormat::Json | OutputFormat::StreamJson => print_json(
                            &serde_json::json!({
                                "identity": identity.as_ref().map(|i| serde_json::json!({
                                    "seat": i.seat,
                                    "public_key": i.public_key_hex(),
                                })),
                                "approvers": keys,
                            }),
                            raw,
                        )?,
                        OutputFormat::Text => {
                            match &identity {
                                Some(i) => println!("identity {} {}", i.seat, i.public_key_hex()),
                                None => println!("identity none"),
                            }
                            for (seat, pk) in &keys {
                                println!("approver {seat} {pk}");
                            }
                        }
                    }
                }
                Ok(0)
            }
            SecretIdentitySubcommand::Register { seat, public_key } => {
                let actor = load_identity(&store).map_err(map_err)?.ok_or_else(|| {
                    coded_error(
                        exit_code::FORBIDDEN,
                        "no seat identity provisioned: run `zen secret identity init --seat <seat>` first",
                    )
                })?;
                let keys = register_approver(&store, &actor, seat, public_key).map_err(map_err)?;
                if !quiet {
                    match format {
                        OutputFormat::Json | OutputFormat::StreamJson => {
                            print_json(&serde_json::json!({ "approvers": keys }), raw)?
                        }
                        OutputFormat::Text => println!("registered approver {seat}"),
                    }
                }
                Ok(0)
            }
        },
        SecretSubcommand::Verify => {
            let findings = verify_signatures(&store).map_err(map_err)?;
            let bad = findings
                .iter()
                .filter(|f| f.status == SignatureStatus::Invalid)
                .count();
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => print_json(
                        &serde_json::json!({
                            "findings": findings.iter().map(|f| serde_json::json!({
                                "subject": f.subject,
                                "act": f.act,
                                "by": f.by,
                                "status": match f.status {
                                    SignatureStatus::Valid => "valid",
                                    SignatureStatus::Invalid => "invalid",
                                    SignatureStatus::UnknownSigner => "unknown-signer",
                                    SignatureStatus::Unsigned => "unsigned",
                                },
                            })).collect::<Vec<_>>(),
                        }),
                        raw,
                    )?,
                    OutputFormat::Text => {
                        for f in &findings {
                            let status = match f.status {
                                SignatureStatus::Valid => "valid",
                                SignatureStatus::Invalid => "INVALID",
                                SignatureStatus::UnknownSigner => "unknown-signer",
                                SignatureStatus::Unsigned => "unsigned",
                            };
                            println!("{} {} by {}: {}", f.subject, f.act, f.by, status);
                        }
                        if findings.is_empty() {
                            println!("no decisions recorded");
                        }
                    }
                }
            }
            if bad > 0 {
                return Err(coded_error(
                    exit_code::FORBIDDEN,
                    format!("{bad} decision signature(s) do not verify"),
                ));
            }
            Ok(0)
        }
        SecretSubcommand::Status { name } => {
            let status = secret_status(&store, name.as_deref(), now).map_err(map_err)?;
            if !quiet {
                match format {
                    OutputFormat::Json | OutputFormat::StreamJson => {
                        print_json(&serde_json::json!({ "secrets": status }), raw)?
                    }
                    OutputFormat::Text => {
                        for s in &status {
                            print!("{}", render_status_text(s));
                        }
                    }
                }
            }
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use zen_core::secret::{
        RegisterInput, SecretClass, SecretStore as Store, load_registry, load_requests,
        register_secret,
    };

    fn temp_home(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("zen_secret_cli_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Issue #695: tests drive several seats through one store, so
    /// each seat's identity file is cached under the test home and
    /// swapped into the store on demand. Production stores hold
    /// exactly one identity; the swap exists only here.
    fn as_seat(home: &Path, seat: &str) {
        let store = Store::new(home.join(".zen"));
        let cache_dir = home.join("test-identities");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let cache = cache_dir.join(format!("{seat}.json"));
        if cache.exists() {
            std::fs::copy(&cache, store.identity_path()).unwrap();
        } else {
            let _ = std::fs::remove_file(store.identity_path());
            init_identity(&store, seat).unwrap();
            std::fs::copy(store.identity_path(), &cache).unwrap();
        }
    }

    /// Provision every test seat's identity and register all public
    /// keys (bootstrap as the Leader), ending as zd-developer, the
    /// seat the request helpers file as.
    fn seed_identities(home: &Path) {
        let store = Store::new(home.join(".zen"));
        let seats = ["zc-leader", "z-ops", "zen", "zd-developer", "zc-developer"];
        let mut keys = Vec::new();
        for seat in seats {
            as_seat(home, seat);
            keys.push((
                seat,
                load_identity(&store).unwrap().unwrap().public_key_hex(),
            ));
        }
        as_seat(home, "zc-leader");
        let leader = load_identity(&store).unwrap().unwrap();
        for (seat, pk) in &keys {
            register_approver(&store, &leader, seat, pk).unwrap();
        }
        as_seat(home, "zd-developer");
    }

    fn seed_registry(home: &Path) {
        let store = Store::new(home.join(".zen"));
        register_secret(
            &store,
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
            Utc::now(),
        )
        .unwrap();
        seed_identities(home);
    }

    fn seed_user_registry(home: &Path) {
        let store = Store::new(home.join(".zen"));
        register_secret(
            &store,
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
            Utc::now(),
        )
        .unwrap();
    }

    fn request_args(until: &str) -> SecretArgs {
        SecretArgs {
            command: SecretSubcommand::Request {
                name: "MODEL_API_KEY".to_string(),
                purpose: "verification runs".to_string(),
                scope: "task:DS-7".to_string(),
                until: until.to_string(),
                task: Some("DS-7".to_string()),
                one_shot: false,
                broker_action: None,
                seat: Some("zd-developer".to_string()),
            },
        }
    }

    #[test]
    fn secret_request_list_status_round_trip() {
        let home = temp_home("roundtrip");
        seed_registry(&home);
        let until =
            (Utc::now() + Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let code = run_secret(
            &request_args(&until),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        assert_eq!(code, 0);
        let requests = load_requests(&Store::new(home.join(".zen"))).unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].request_id, requests[0].request_id);
        assert!(requests[0].request_id.starts_with("sr-"));
        // Unknown names fail closed through the CLI too, exit 4.
        let bad = SecretArgs {
            command: SecretSubcommand::Request {
                name: "NOPE_KEY".to_string(),
                purpose: "work".to_string(),
                scope: "task:DS-7".to_string(),
                until,
                task: None,
                one_shot: false,
                broker_action: None,
                seat: Some("zd-developer".to_string()),
            },
        };
        let err = run_secret(&bad, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::VALIDATION);
    }

    /// Issue #695: `secret verify` exits forbidden when any recorded
    /// decision signature does not verify, and 0 when all do.
    #[test]
    fn secret_verify_refuses_tampered_decisions() {
        let home = temp_home("verify-tamper");
        seed_registry(&home);
        let until =
            (Utc::now() + Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        run_secret(
            &request_args(&until),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        let store = Store::new(home.join(".zen"));
        let id = load_requests(&store).unwrap()[0].request_id.clone();
        as_seat(&home, "zc-leader");
        let approve = SecretArgs {
            command: SecretSubcommand::Approve {
                request: id.clone(),
                by: "zc-leader".to_string(),
                evidence: "tin 8071".to_string(),
                dry_run: false,
            },
        };
        run_secret(&approve, &OutputFormat::Text, true, false, Some(&home)).unwrap();

        let verify = SecretArgs {
            command: SecretSubcommand::Verify,
        };
        assert_eq!(
            run_secret(&verify, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );

        // Tamper with decided_by after signing: verification must
        // refuse, however the record reached this state.
        let path = store.requests_path();
        let text = std::fs::read_to_string(&path).unwrap();
        let tampered = text
            .lines()
            .map(|line| {
                if line.contains(&id) && line.contains("decided_by") {
                    line.replacen("\"decided_by\":\"zc-leader\"", "\"decided_by\":\"zen\"", 1)
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_ne!(text, tampered);
        std::fs::write(&path, tampered).unwrap();

        let err = run_secret(&verify, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::FORBIDDEN);
        assert!(err.to_string().contains("do not verify"), "{err}");
    }

    #[test]
    fn secret_request_needs_a_seat() {
        // Hold the shared env lock: this test clears ZEN_SEAT
        // (core-perfect C1).
        let _env = crate::settings::env_lock();
        let home = temp_home("noseat");
        seed_registry(&home);
        let _env_guard = crate::settings::EnvGuard::remove("ZEN_SEAT");
        let args = SecretArgs {
            command: SecretSubcommand::Request {
                name: "MODEL_API_KEY".to_string(),
                purpose: "work".to_string(),
                scope: "task:DS-7".to_string(),
                until: (Utc::now() + Duration::days(1))
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                task: None,
                one_shot: false,
                broker_action: None,
                seat: None,
            },
        };
        let err = run_secret(&args, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::VALIDATION);
    }

    #[test]
    fn secret_full_lifecycle_through_cli() {
        let home = temp_home("lifecycle");
        seed_registry(&home);
        let until =
            (Utc::now() + Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        run_secret(
            &request_args(&until),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        let requests = load_requests(&Store::new(home.join(".zen"))).unwrap();
        let id = requests[0].request_id.clone();
        // Self-approval is forbidden, exit 5.
        let self_approve = SecretArgs {
            command: SecretSubcommand::Approve {
                request: id.clone(),
                by: "zd-developer".to_string(),
                evidence: "tin 1".to_string(),
                dry_run: false,
            },
        };
        let err =
            run_secret(&self_approve, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::FORBIDDEN);
        // Leader approves, Z Ops issues, then revoke.
        let approve = SecretArgs {
            command: SecretSubcommand::Approve {
                request: id.clone(),
                by: "zc-leader".to_string(),
                evidence: "tin 8071".to_string(),
                dry_run: false,
            },
        };
        as_seat(&home, "zc-leader");
        assert_eq!(
            run_secret(&approve, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );
        let issue = SecretArgs {
            command: SecretSubcommand::Issue {
                request: id.clone(),
                by: "z-ops".to_string(),
            },
        };
        as_seat(&home, "z-ops");
        assert_eq!(
            run_secret(&issue, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );
        let status = SecretArgs {
            command: SecretSubcommand::Status {
                name: Some("MODEL_API_KEY".to_string()),
            },
        };
        assert_eq!(
            run_secret(&status, &OutputFormat::Json, true, false, Some(&home)).unwrap(),
            0
        );
        let revoke = SecretArgs {
            command: SecretSubcommand::Revoke {
                request: id.clone(),
                by: "zc-leader".to_string(),
                reason: "no longer needed".to_string(),
            },
        };
        as_seat(&home, "zc-leader");
        assert_eq!(
            run_secret(&revoke, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );
        let requests = load_requests(&Store::new(home.join(".zen"))).unwrap();
        assert_eq!(requests[0].state, RequestState::Revoked);
    }

    #[test]
    fn secret_use_and_check_through_cli() {
        // Issue #704: `use` records a real use (issued -> active, a
        // one-shot issuance consumed) and `check` probes without
        // recording one.
        let home = temp_home("use-check");
        seed_registry(&home);
        let until =
            (Utc::now() + Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        run_secret(
            &request_args(&until),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        let store = Store::new(home.join(".zen"));
        let id = load_requests(&store).unwrap()[0].request_id.clone();
        let check = SecretArgs {
            command: SecretSubcommand::Check {
                request: id.clone(),
                seat: Some("zd-developer".to_string()),
            },
        };
        // A merely requested issuance cannot be used yet.
        let err = run_secret(&check, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::FORBIDDEN);
        // Leader approves, Z Ops issues.
        as_seat(&home, "zc-leader");
        run_secret(
            &SecretArgs {
                command: SecretSubcommand::Approve {
                    request: id.clone(),
                    by: "zc-leader".to_string(),
                    evidence: "tin 8071".to_string(),
                    dry_run: false,
                },
            },
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        as_seat(&home, "z-ops");
        run_secret(
            &SecretArgs {
                command: SecretSubcommand::Issue {
                    request: id.clone(),
                    by: "z-ops".to_string(),
                },
            },
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        // Check now allows, and use moves issued -> active.
        assert_eq!(
            run_secret(&check, &OutputFormat::Json, true, false, Some(&home)).unwrap(),
            0
        );
        as_seat(&home, "zd-developer");
        let use_args = SecretArgs {
            command: SecretSubcommand::Use {
                request: id.clone(),
                seat: Some("zd-developer".to_string()),
            },
        };
        assert_eq!(
            run_secret(&use_args, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );
        let requests = load_requests(&store).unwrap();
        assert_eq!(requests[0].state, RequestState::Active);
        // A one-shot issuance is consumed by its first use: the
        // second use and the check after it are refused.
        let one_shot_args = SecretArgs {
            command: SecretSubcommand::Request {
                name: "MODEL_API_KEY".to_string(),
                purpose: "verification runs".to_string(),
                scope: "task:DS-7".to_string(),
                until: until.clone(),
                task: Some("DS-7".to_string()),
                one_shot: true,
                broker_action: None,
                seat: Some("zd-developer".to_string()),
            },
        };
        run_secret(
            &one_shot_args,
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        let requests = load_requests(&store).unwrap();
        let one_id = requests
            .iter()
            .find(|r| r.one_shot)
            .unwrap()
            .request_id
            .clone();
        as_seat(&home, "zc-leader");
        run_secret(
            &SecretArgs {
                command: SecretSubcommand::Approve {
                    request: one_id.clone(),
                    by: "zc-leader".to_string(),
                    evidence: "tin 8071".to_string(),
                    dry_run: false,
                },
            },
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        as_seat(&home, "z-ops");
        run_secret(
            &SecretArgs {
                command: SecretSubcommand::Issue {
                    request: one_id.clone(),
                    by: "z-ops".to_string(),
                },
            },
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        as_seat(&home, "zd-developer");
        let use_one = SecretArgs {
            command: SecretSubcommand::Use {
                request: one_id.clone(),
                seat: Some("zd-developer".to_string()),
            },
        };
        assert_eq!(
            run_secret(&use_one, &OutputFormat::Json, true, false, Some(&home)).unwrap(),
            0
        );
        let requests = load_requests(&store).unwrap();
        let one = requests.iter().find(|r| r.request_id == one_id).unwrap();
        assert_eq!(one.state, RequestState::Revoked);
        let err = run_secret(&use_one, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::FORBIDDEN);
        let check_one = SecretArgs {
            command: SecretSubcommand::Check {
                request: one_id,
                seat: Some("zd-developer".to_string()),
            },
        };
        let err =
            run_secret(&check_one, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::FORBIDDEN);
    }

    fn register_args(by: &str, dry_run: bool) -> SecretArgs {
        register_args_full(by, false, dry_run)
    }

    fn register_args_force(by: &str, force: bool) -> SecretArgs {
        register_args_full(by, force, false)
    }

    fn register_args_full(by: &str, force: bool, dry_run: bool) -> SecretArgs {
        SecretArgs {
            command: SecretSubcommand::Register {
                name: "MODEL_API_KEY".to_string(),
                class: "seat".to_string(),
                service: "model-service".to_string(),
                owner: "zc-leader".to_string(),
                by: by.to_string(),
                default_until_days: 7,
                rotation_days: 90,
                paid: false,
                reason: "tin 8071".to_string(),
                force,
                dry_run,
            },
        }
    }

    #[test]
    fn secret_register_duplicate_name_is_refused_without_force() {
        let home = temp_home("regdupcli");
        as_seat(&home, "zc-leader");
        assert_eq!(
            run_secret(
                &register_args("zc-leader", false),
                &OutputFormat::Text,
                true,
                false,
                Some(&home)
            )
            .unwrap(),
            0
        );
        // A second registration under the same name is refused through
        // the CLI too (issue #278), exit 7, and the first card stands.
        let err = run_secret(
            &register_args("zc-leader", false),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::CONFLICT);
        let entries = zen_core::secret::load_registry(&Store::new(home.join(".zen"))).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].class, SecretClass::Seat);
        // --force replaces the live card in place.
        assert_eq!(
            run_secret(
                &register_args_force("zc-leader", true),
                &OutputFormat::Text,
                true,
                false,
                Some(&home)
            )
            .unwrap(),
            0
        );
        let entries = zen_core::secret::load_registry(&Store::new(home.join(".zen"))).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].class, SecretClass::Seat);
    }

    #[test]
    fn secret_register_deregister_round_trip() {
        let home = temp_home("regcli");
        as_seat(&home, "zc-leader");
        assert_eq!(
            run_secret(
                &register_args("zc-leader", false),
                &OutputFormat::Text,
                true,
                false,
                Some(&home)
            )
            .unwrap(),
            0
        );
        // The registry now holds the name: a request files cleanly.
        let until =
            (Utc::now() + Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        as_seat(&home, "zd-developer");
        run_secret(
            &request_args(&until),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        as_seat(&home, "zc-leader");
        let deregister = SecretArgs {
            command: SecretSubcommand::Deregister {
                name: "MODEL_API_KEY".to_string(),
                by: "zc-leader".to_string(),
                reason: "service retired".to_string(),
            },
        };
        assert_eq!(
            run_secret(&deregister, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );
        let entries = zen_core::secret::load_registry(&Store::new(home.join(".zen"))).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].deregistered);
        // A new request under the deregistered name is refused.
        as_seat(&home, "zd-developer");
        let err = run_secret(
            &request_args(&until),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::VALIDATION);
    }

    #[test]
    fn secret_register_is_leader_only_through_cli() {
        let home = temp_home("regauth");
        as_seat(&home, "zd-developer");
        let err = run_secret(
            &register_args("zd-developer", false),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::FORBIDDEN);
        // An unknown class is a validation error, not a registration.
        let bad_class = SecretArgs {
            command: SecretSubcommand::Register {
                name: "MODEL_API_KEY".to_string(),
                class: "shared".to_string(),
                service: "model-service".to_string(),
                owner: "zc-leader".to_string(),
                by: "zc-leader".to_string(),
                default_until_days: 7,
                rotation_days: 90,
                paid: false,
                reason: "tin 8071".to_string(),
                force: false,
                dry_run: false,
            },
        };
        let err =
            run_secret(&bad_class, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::VALIDATION);
    }

    #[test]
    fn secret_withdraw_round_trip_through_cli() {
        let home = temp_home("withdrawcli");
        seed_registry(&home);
        let until =
            (Utc::now() + Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        run_secret(
            &request_args(&until),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        let requests = load_requests(&Store::new(home.join(".zen"))).unwrap();
        let id = requests[0].request_id.clone();
        // Another seat cannot withdraw it, exit 5.
        let other = SecretArgs {
            command: SecretSubcommand::Withdraw {
                request: id.clone(),
                by: "zc-developer".to_string(),
                reason: "not mine".to_string(),
            },
        };
        as_seat(&home, "zc-developer");
        let err = run_secret(&other, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::FORBIDDEN);
        // The requesting seat withdraws it, exit 0.
        as_seat(&home, "zd-developer");
        let withdraw = SecretArgs {
            command: SecretSubcommand::Withdraw {
                request: id.clone(),
                by: "zd-developer".to_string(),
                reason: "no longer needed".to_string(),
            },
        };
        assert_eq!(
            run_secret(&withdraw, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );
        let requests = load_requests(&Store::new(home.join(".zen"))).unwrap();
        assert_eq!(requests[0].state, RequestState::Withdrawn);
        // Approving a withdrawn request is a conflict, exit 7.
        let approve = SecretArgs {
            command: SecretSubcommand::Approve {
                request: id.clone(),
                by: "zc-leader".to_string(),
                evidence: "tin 1".to_string(),
                dry_run: false,
            },
        };
        as_seat(&home, "zc-leader");
        let err = run_secret(&approve, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::CONFLICT);
    }

    fn user_request_args(until: &str) -> SecretArgs {
        SecretArgs {
            command: SecretSubcommand::Request {
                name: "ZEN_PERSONAL_LOGIN".to_string(),
                purpose: "read the inbox once".to_string(),
                scope: "task:DS-7".to_string(),
                until: until.to_string(),
                task: None,
                one_shot: false,
                broker_action: Some("read inbox".to_string()),
                seat: Some("zd-developer".to_string()),
            },
        }
    }

    #[test]
    fn secret_zen_revokes_user_broker_grant_through_cli() {
        let home = temp_home("zenrevokecli");
        seed_registry(&home);
        seed_user_registry(&home);
        // A user-class broker grant: Zen approves, Z Ops issues, Zen
        // revokes it directly (F2).
        let until =
            (Utc::now() + Duration::hours(12)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        run_secret(
            &user_request_args(&until),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        let requests = load_requests(&Store::new(home.join(".zen"))).unwrap();
        let id = requests[0].request_id.clone();
        let approve = SecretArgs {
            command: SecretSubcommand::Approve {
                request: id.clone(),
                by: "zen".to_string(),
                evidence: "tin 1".to_string(),
                dry_run: false,
            },
        };
        as_seat(&home, "zen");
        assert_eq!(
            run_secret(&approve, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );
        let issue = SecretArgs {
            command: SecretSubcommand::Issue {
                request: id.clone(),
                by: "z-ops".to_string(),
            },
        };
        as_seat(&home, "z-ops");
        assert_eq!(
            run_secret(&issue, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );
        let revoke = SecretArgs {
            command: SecretSubcommand::Revoke {
                request: id.clone(),
                by: "zen".to_string(),
                reason: "key rotated by Zen".to_string(),
            },
        };
        as_seat(&home, "zen");
        assert_eq!(
            run_secret(&revoke, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );
        let requests = load_requests(&Store::new(home.join(".zen"))).unwrap();
        assert_eq!(requests[0].state, RequestState::Revoked);
        // Unchanged for a seat secret: Zen cannot revoke it, exit 5.
        let seat_until =
            (Utc::now() + Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        as_seat(&home, "zd-developer");
        run_secret(
            &request_args(&seat_until),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        let requests = load_requests(&Store::new(home.join(".zen"))).unwrap();
        let seat_id = requests
            .iter()
            .find(|r| r.name == "MODEL_API_KEY")
            .unwrap()
            .request_id
            .clone();
        let approve = SecretArgs {
            command: SecretSubcommand::Approve {
                request: seat_id.clone(),
                by: "zc-leader".to_string(),
                evidence: "tin 1".to_string(),
                dry_run: false,
            },
        };
        as_seat(&home, "zc-leader");
        run_secret(&approve, &OutputFormat::Text, true, false, Some(&home)).unwrap();
        let issue = SecretArgs {
            command: SecretSubcommand::Issue {
                request: seat_id.clone(),
                by: "z-ops".to_string(),
            },
        };
        as_seat(&home, "z-ops");
        run_secret(&issue, &OutputFormat::Text, true, false, Some(&home)).unwrap();
        let revoke = SecretArgs {
            command: SecretSubcommand::Revoke {
                request: seat_id.clone(),
                by: "zen".to_string(),
                reason: "no".to_string(),
            },
        };
        as_seat(&home, "zen");
        let err = run_secret(&revoke, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::FORBIDDEN);
    }

    #[test]
    fn secret_decision_without_matching_identity_is_refused() {
        // Issue #695: passing --by zc-leader is no longer enough; the
        // store's identity seat must match.
        let home = temp_home("identityforge");
        seed_registry(&home);
        let until =
            (Utc::now() + Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        run_secret(
            &request_args(&until),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        let requests = load_requests(&Store::new(home.join(".zen"))).unwrap();
        let id = requests[0].request_id.clone();
        // Identity is zd-developer (seed default); claiming the
        // Leader is refused before any decision is recorded.
        let forge = SecretArgs {
            command: SecretSubcommand::Approve {
                request: id.clone(),
                by: "zc-leader".to_string(),
                evidence: "tin 1".to_string(),
                dry_run: false,
            },
        };
        let err = run_secret(&forge, &OutputFormat::Text, true, false, Some(&home)).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&err), exit_code::FORBIDDEN);
        // With the Leader identity the approval lands and verifies.
        as_seat(&home, "zc-leader");
        assert_eq!(
            run_secret(&forge, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );
        let verify = SecretArgs {
            command: SecretSubcommand::Verify,
        };
        assert_eq!(
            run_secret(&verify, &OutputFormat::Text, true, false, Some(&home)).unwrap(),
            0
        );
        let findings = zen_core::secret::verify_signatures(&Store::new(home.join(".zen"))).unwrap();
        assert!(findings.iter().any(|f| {
            f.subject == id
                && f.act == "approve"
                && f.status == zen_core::secret::SignatureStatus::Valid
        }));
    }

    #[test]
    fn secret_register_dry_run_writes_nothing() {
        let home = temp_home("register-dry-run");
        let store = Store::new(home.join(".zen"));
        assert_eq!(
            run_secret(
                &register_args("zc-leader", true),
                &OutputFormat::Text,
                false,
                false,
                Some(&home)
            )
            .unwrap(),
            0
        );
        assert!(load_registry(&store).unwrap().is_empty());
        // The real register still works after the dry run.
        as_seat(&home, "zc-leader");
        assert_eq!(
            run_secret(
                &register_args("zc-leader", false),
                &OutputFormat::Text,
                true,
                false,
                Some(&home)
            )
            .unwrap(),
            0
        );
        assert_eq!(load_registry(&store).unwrap().len(), 1);
    }

    #[test]
    fn secret_approve_dry_run_writes_nothing() {
        let home = temp_home("approve-dry-run");
        seed_registry(&home);
        let until =
            (Utc::now() + Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        run_secret(
            &request_args(&until),
            &OutputFormat::Text,
            true,
            false,
            Some(&home),
        )
        .unwrap();
        let store = Store::new(home.join(".zen"));
        let id = load_requests(&store).unwrap()[0].request_id.clone();
        let approve = |dry_run: bool| SecretArgs {
            command: SecretSubcommand::Approve {
                request: id.clone(),
                by: "zc-leader".to_string(),
                evidence: "tin 8071".to_string(),
                dry_run,
            },
        };
        assert_eq!(
            run_secret(
                &approve(true),
                &OutputFormat::Text,
                false,
                false,
                Some(&home)
            )
            .unwrap(),
            0
        );
        // Still requested, no decision recorded.
        let requests = load_requests(&store).unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].state, RequestState::Requested);
        // The real approve still works.
        as_seat(&home, "zc-leader");
        assert_eq!(
            run_secret(
                &approve(false),
                &OutputFormat::Text,
                true,
                false,
                Some(&home)
            )
            .unwrap(),
            0
        );
        assert_eq!(
            load_requests(&store).unwrap()[0].state,
            RequestState::Approved
        );
    }
}
