//! `agent-relay-node auth lease`: a short-lived, scoped provider credential
//! for the calling session, from its own session socket
//! (`relay::credential_lease`).
//!
//! ```sh
//! eval "$(agent-relay-node auth lease --provider gcp --scope prod:readonly)"
//! agent-relay-node auth lease --provider gcp --scope prod:write --approval-ref apv_…
//! agent-relay-node auth lease --list
//! agent-relay-node auth lease --revoke cls_…
//! ```
//!
//! The credential goes to standard output only (shell `export` lines, or
//! JSON with `--format json`) and nowhere else: never a file, never standard
//! error. When the owner must approve first, the approval link goes to
//! standard error and the exit status is 3. In the default `env` format
//! nothing is printed to standard output then, so `eval "$(…)"` never runs
//! anything else. With `--format json` the answer (its
//! approval_request_id, the redeemable approval_ref when the broker gave
//! one, and no credential) is printed for scripts to read.

use super::relay_commands::SessionSocket;
use crate::relay::credential_lease::{is_plain_id, Target, MAX_TTL_SECS, MIN_TTL_SECS};
use crate::relay::daemon::SafeError;
use anyhow::Result;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{json, Value};
use zeroize::{Zeroize, Zeroizing};

/// The exit status when the owner must approve (or has not decided yet).
pub const APPROVAL_EXIT: i32 = 3;

#[derive(Subcommand)]
pub enum Command {
    /// Lease a short-lived provider credential as the calling session, or
    /// list (--list) or revoke (--revoke) its leases.
    Lease(Lease),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Format {
    /// `export NAME='value'` lines, for `eval "$(…)"`.
    Env,
    /// The socket's JSON answer.
    Json,
}

#[derive(Args)]
pub struct Lease {
    /// The provider: gcp, cloudflare, azure or posthog.
    #[arg(long, requires = "scope", conflicts_with_all = ["target", "list", "revoke"])]
    provider: Option<String>,
    /// The environment and scope, as env:scope (such as prod:readonly).
    #[arg(long, requires = "provider")]
    scope: Option<String>,
    /// The whole target, provider:env:scope, instead of --provider and --scope.
    #[arg(long, conflicts_with_all = ["list", "revoke"])]
    target: Option<String>,
    /// How long the lease lasts, in seconds (60–3600; 900 when omitted).
    /// The broker may shorten it to its rule's limit.
    #[arg(long, value_parser = clap::value_parser!(u64).range(MIN_TTL_SECS..=MAX_TTL_SECS))]
    ttl: Option<u64>,
    /// How the credential is printed.
    #[arg(long, value_enum, default_value_t = Format::Env)]
    format: Format,
    /// The owner approval to redeem: the approval id (`apv_…`), or the
    /// approval request id (`apq_…`) an earlier answer named, where the broker
    /// accepts it.
    #[arg(long, conflicts_with_all = ["list", "revoke"])]
    approval_ref: Option<String>,
    /// Keep the lease fresh while Agent Relay runs, when the workspace's
    /// rule allows it without asking the owner.
    #[arg(long, conflicts_with_all = ["list", "revoke"])]
    refresh: bool,
    /// List the session's leases (held here, and the broker's active ones).
    #[arg(long, conflicts_with = "revoke")]
    list: bool,
    /// Revoke one of the session's leases by its id.
    #[arg(long, value_name = "LEASE_ID")]
    revoke: Option<String>,
    #[command(flatten)]
    socket: SessionSocket,
}

fn refuse(message: impl Into<String>) -> anyhow::Error {
    SafeError(message.into()).into()
}

/// The single request a `lease` makes: method, path and body.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct LeaseCall {
    pub method: &'static str,
    pub path: String,
    pub body: Value,
}

impl Lease {
    /// The request this command makes, once its arguments are checked.
    pub(super) fn call(&self) -> Result<LeaseCall> {
        if self.list {
            return Ok(LeaseCall {
                method: "POST",
                path: "/credentials/list".into(),
                body: json!({}),
            });
        }
        if let Some(lease_id) = &self.revoke {
            if !is_plain_id(lease_id) {
                return Err(refuse("--revoke takes a lease id, as --list shows it."));
            }
            return Ok(LeaseCall {
                method: "POST",
                path: format!("/credentials/revoke?lease_id={lease_id}"),
                body: json!({}),
            });
        }
        let target =
            match (&self.target, &self.provider, &self.scope) {
                (Some(target), None, None) => target.clone(),
                (None, Some(provider), Some(scope)) => format!("{provider}:{scope}"),
                _ => return Err(refuse(
                    "Name what to lease: --provider and --scope, or --target provider:env:scope.",
                )),
            };
        let target = Target::parse(&target).map_err(refuse)?;
        if let Some(approval) = &self.approval_ref {
            if !is_plain_id(approval) {
                return Err(refuse(
                    "--approval-ref takes the reference the broker returned.",
                ));
            }
        }
        let mut body = json!({"target": target.to_string()});
        if let Some(ttl) = self.ttl {
            body["ttl_seconds"] = json!(ttl);
        }
        if let Some(approval) = &self.approval_ref {
            body["approval_ref"] = json!(approval);
        }
        if self.refresh {
            body["refresh"] = json!(true);
        }
        Ok(LeaseCall {
            method: "POST",
            path: "/credentials/lease".into(),
            body,
        })
    }
}

/// `value` in single quotes for a POSIX shell.
/// `value` in single quotes for a POSIX shell, appended to `out` (no
/// intermediate copy of a secret).
fn push_shell_quoted(out: &mut String, value: &str) {
    out.push('\'');
    for c in value.chars() {
        if c == '\'' {
            out.push_str(r#"'\''"#);
        } else {
            out.push(c);
        }
    }
    out.push('\'');
}

/// What a lease answer prints: standard output, standard error and the exit
/// status (0 issued, 3 approval needed or pending).
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Printed {
    pub stdout: Zeroizing<String>,
    pub stderr: String,
    pub exit: i32,
}

/// How a mint `answer` is printed in `format`, or why it failed.
pub(super) fn print_lease(answer: &Value, format: Format) -> Result<Printed> {
    let target = answer["lease"]["target"].as_str().unwrap_or("the target");
    let json_out = || Zeroizing::new(format!("{answer:#}\n"));
    match answer["status"].as_str() {
        Some("issued") if answer["ok"] == true => {
            let env = answer["credential"]["env"]
                .as_object()
                .filter(|env| !env.is_empty())
                .ok_or_else(|| refuse("Agent Relay answered without a credential."))?;
            let stdout = match format {
                Format::Json => json_out(),
                Format::Env => {
                    let mut out = Zeroizing::new(String::new());
                    for (name, value) in env {
                        // The core checked each name; nothing else is ever
                        // written unquoted.
                        if name.is_empty()
                            || !name
                                .bytes()
                                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                        {
                            return Err(refuse(
                                "Agent Relay answered with an unusable credential.",
                            ));
                        }
                        let value = value.as_str().unwrap_or_default();
                        out.push_str("export ");
                        out.push_str(name);
                        out.push('=');
                        push_shell_quoted(&mut out, value);
                        out.push('\n');
                    }
                    out
                }
            };
            let cached = if answer["cached"] == true {
                " (held)"
            } else {
                ""
            };
            Ok(Printed {
                stdout,
                stderr: format!(
                    "Leased {target} until {} as {}{cached}.",
                    answer["lease"]["expires_at"].as_str().unwrap_or("?"),
                    answer["lease"]["lease_id"].as_str().unwrap_or("?"),
                ),
                exit: 0,
            })
        }
        Some(status @ ("approval_required" | "pending")) => {
            // A redeemable approval id (`apv_…`) when the broker gave one;
            // else only the approval request's id (`apq_…`).
            let redeemable = answer["approval_ref"].as_str();
            let request = answer["approval_request_id"]
                .as_str()
                .or(redeemable)
                .unwrap_or("?");
            let retry = match redeemable {
                Some(approval) => format!("run this again with --approval-ref {approval}"),
                None => format!(
                    "run this again with --approval-ref and the approval's own id (apv_…), which the owner's approval of request {request} names. A broker that resolves request ids also takes --approval-ref {request}"
                ),
            };
            let stderr = if status == "pending" {
                format!("The owner has not decided approval request {request} yet. Once they approve it, {retry}.")
            } else {
                let link = answer["approve_url"]
                    .as_str()
                    .map(|url| format!(" Approve it at {url}."))
                    .unwrap_or_default();
                format!("This lease needs the owner's approval (request {request}).{link} Once approved, {retry}.")
            };
            Ok(Printed {
                stdout: match format {
                    Format::Json => json_out(),
                    Format::Env => Zeroizing::new(String::new()),
                },
                stderr,
                exit: APPROVAL_EXIT,
            })
        }
        Some(status @ ("denied" | "unavailable")) => {
            let reason = answer["reason"].as_str().unwrap_or("refused");
            Err(refuse(if status == "denied" {
                format!("The credential broker refused this lease: {reason}.")
            } else if answer["approval_consumed"] == true {
                format!("The credential broker could not issue this lease ({reason}) after using the owner's approval. Ask again without --approval-ref for a new approval.")
            } else {
                format!("The credential broker could not issue this lease now: {reason}.")
            }))
        }
        _ => Err(refuse("Agent Relay answered with something unexpected.")),
    }
}

/// Why the session socket refused, from its `{"error":{"code","message"}}`.
fn socket_refusal(status: u16, body: &[u8]) -> anyhow::Error {
    let value: Value = serde_json::from_slice(body).unwrap_or_default();
    match value["error"]["message"].as_str() {
        Some(message) => refuse(message.to_string()),
        None => refuse(format!(
            "The session socket refused this request ({status})."
        )),
    }
}

/// A decoded answer whose strings are zeroed when it is dropped: the
/// credential's values among them.
pub(super) struct Wiped(pub Value);

impl Drop for Wiped {
    fn drop(&mut self) {
        fn wipe(value: &mut Value) {
            match value {
                Value::String(text) => text.zeroize(),
                Value::Array(items) => items.iter_mut().for_each(wipe),
                Value::Object(fields) => fields.values_mut().for_each(wipe),
                _ => {}
            }
        }
        wipe(&mut self.0);
    }
}

/// The route's own answer from a handled request's envelope,
/// `{"ok":true,"data":…}`.
pub(super) fn route_answer(body: &[u8]) -> Result<Wiped> {
    let unexpected = || refuse("Agent Relay answered with something unexpected.");
    let mut envelope = Wiped(serde_json::from_slice(body).map_err(|_| unexpected())?);
    if envelope.0["ok"] != true {
        return Err(unexpected());
    }
    match envelope.0.get_mut("data").map(Value::take) {
        Some(data @ Value::Object(_)) => Ok(Wiped(data)),
        _ => Err(unexpected()),
    }
}

/// What `--list` or `--revoke` prints, and an error when a revoke did not
/// revoke (refused or not asked), so a script never takes it for success.
pub(super) fn print_management(answer: &Value, revoke: bool) -> (String, Option<anyhow::Error>) {
    let out = format!("{answer:#}\n");
    if revoke && answer["ok"] != true {
        let reason = answer["reason"].as_str().unwrap_or("refused");
        let dropped = if answer["dropped"] == true {
            " It was dropped from this computer's memory."
        } else {
            ""
        };
        return (
            out,
            Some(refuse(format!(
                "The credential broker did not revoke this lease: {reason}.{dropped}"
            ))),
        );
    }
    (out, None)
}

pub fn run(command: Command) -> Result<()> {
    let Command::Lease(lease) = command;
    let exit = run_lease(&lease)?;
    if exit != 0 {
        std::process::exit(exit);
    }
    Ok(())
}

/// Runs `lease`; its exit status. Every copy of the answer is dropped (and
/// zeroed) before this returns.
fn run_lease(lease: &Lease) -> Result<i32> {
    use std::io::Write;
    let call = lease.call()?;
    let socket = lease.socket.resolve()?;
    let body = serde_json::to_vec(&call.body)?;
    // The answer may hold the credential: read in place, zeroed once printed.
    let (status, response) = crate::relay::cli::socket_response_sensitive(
        &socket,
        call.method,
        &call.path,
        &body,
        crate::relay::cli::SOCKET_TIMEOUT,
    )?;
    if !(200..300).contains(&status) {
        return Err(socket_refusal(status, &response));
    }
    let answer = route_answer(&response)?;
    if lease.list || lease.revoke.is_some() {
        let (out, failed) = print_management(&answer.0, lease.revoke.is_some());
        std::io::stdout().write_all(out.as_bytes())?;
        return failed.map_or(Ok(0), Err);
    }
    let printed = print_lease(&answer.0, lease.format)?;
    std::io::stdout().write_all(printed.stdout.as_bytes())?;
    std::io::stdout().flush()?;
    eprintln!("{}", printed.stderr);
    Ok(printed.exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Command,
    }

    fn lease(args: &[&str]) -> Result<Lease, clap::Error> {
        let argv = ["test", "lease"].iter().chain(args).copied();
        Cli::try_parse_from(argv).map(|cli| match cli.command {
            Command::Lease(lease) => lease,
        })
    }

    #[test]
    fn a_lease_names_one_target_by_provider_and_scope_or_whole() {
        let call = lease(&[
            "--provider",
            "gcp",
            "--scope",
            "prod:readonly",
            "--ttl",
            "600",
        ])
        .unwrap()
        .call()
        .unwrap();
        assert_eq!(
            call,
            LeaseCall {
                method: "POST",
                path: "/credentials/lease".into(),
                body: json!({"target": "gcp:prod:readonly", "ttl_seconds": 600}),
            }
        );
        let call = lease(&[
            "--target",
            "cloudflare:prod:deploy",
            "--approval-ref",
            "apv_7Q2abcdEF",
            "--refresh",
        ])
        .unwrap()
        .call()
        .unwrap();
        assert_eq!(
            call.body,
            json!({"target": "cloudflare:prod:deploy", "approval_ref": "apv_7Q2abcdEF", "refresh": true})
        );
        // Neither, both, half, or a bad target.
        assert!(lease(&[]).unwrap().call().is_err());
        assert!(lease(&["--provider", "gcp"]).is_err());
        assert!(lease(&[
            "--target",
            "gcp:prod:readonly",
            "--provider",
            "gcp",
            "--scope",
            "x:y"
        ])
        .is_err());
        assert!(lease(&["--target", "aws:prod:readonly"])
            .unwrap()
            .call()
            .is_err());
        assert!(lease(&["--target", "gcp:prod"]).unwrap().call().is_err());
        assert!(lease(&["--target", "gcp:prod:*"]).unwrap().call().is_err());
        assert!(
            lease(&["--target", "gcp:prod:readonly", "--approval-ref", "a&b"])
                .unwrap()
                .call()
                .is_err()
        );
        assert!(lease(&["--target", "gcp:prod:readonly", "--ttl", "59"]).is_err());
        assert!(lease(&["--target", "gcp:prod:readonly", "--ttl", "3601"]).is_err());
    }

    #[test]
    fn list_and_revoke_take_nothing_else() {
        assert_eq!(
            lease(&["--list"]).unwrap().call().unwrap().path,
            "/credentials/list"
        );
        assert_eq!(
            lease(&["--revoke", "cl_abc123"])
                .unwrap()
                .call()
                .unwrap()
                .path,
            "/credentials/revoke?lease_id=cl_abc123"
        );
        assert!(lease(&["--revoke", "cl_abc&x=1"]).unwrap().call().is_err());
        assert!(lease(&["--list", "--revoke", "cl_1"]).is_err());
        assert!(lease(&["--list", "--target", "gcp:prod:readonly"]).is_err());
    }

    fn issued() -> Value {
        json!({"ok": true, "status": "issued", "cached": false,
            "lease": {"lease_id": "cl_1", "target": "gcp:prod:readonly",
                "expires_at": "2026-12-23T12:00:00Z"},
            "credential": {"kind": "env", "env": {
                "CLOUDSDK_AUTH_ACCESS_TOKEN": "ya29.it's",
                "GOOGLE_OAUTH_ACCESS_TOKEN": "ya29.it's"}}})
    }

    #[test]
    fn an_issued_lease_prints_exports_on_stdout_only() {
        let printed = print_lease(&issued(), Format::Env).unwrap();
        assert_eq!(
            printed.stdout.as_str(),
            "export CLOUDSDK_AUTH_ACCESS_TOKEN='ya29.it'\\''s'\nexport GOOGLE_OAUTH_ACCESS_TOKEN='ya29.it'\\''s'\n"
        );
        assert_eq!(printed.exit, 0);
        assert!(!printed.stderr.contains("ya29"), "{}", printed.stderr);
        assert!(printed.stderr.contains("cl_1"));
        let json = print_lease(&issued(), Format::Json).unwrap();
        let back: Value = serde_json::from_str(&json.stdout).unwrap();
        assert_eq!(back, issued());
    }

    #[test]
    fn an_approval_prints_the_link_on_stderr_and_nothing_to_eval() {
        let answer = json!({"ok": false, "status": "approval_required",
            "approval_ref": "apv_7Q2abcdEF", "approve_url": "https://agentrelay.com/approve/apv_7Q2abcdEF"});
        let printed = print_lease(&answer, Format::Env).unwrap();
        assert_eq!(printed.stdout.as_str(), "");
        assert_eq!(printed.exit, APPROVAL_EXIT);
        assert!(printed
            .stderr
            .contains("https://agentrelay.com/approve/apv_7Q2abcdEF"));
        assert!(printed.stderr.contains("--approval-ref apv_7Q2abcdEF"));
        let pending = json!({"ok": false, "status": "pending", "approval_ref": "apv_7Q2abcdEF"});
        assert_eq!(
            print_lease(&pending, Format::Env).unwrap().exit,
            APPROVAL_EXIT
        );
        let denied = json!({"ok": false, "status": "denied", "reason": "no_matching_rule"});
        let error = print_lease(&denied, Format::Env).unwrap_err();
        assert!(error.to_string().contains("no_matching_rule"));
    }

    #[test]
    fn the_route_answer_is_read_from_the_socket_envelope() {
        let wrap = |data: Value| serde_json::to_vec(&json!({"ok": true, "data": data})).unwrap();
        let answer = route_answer(&wrap(issued())).unwrap();
        assert_eq!(print_lease(&answer.0, Format::Env).unwrap().exit, 0);
        let approval = json!({"ok": false, "status": "approval_required",
            "approval_ref": "apv_7Q2abcdEF", "approve_url": null});
        let answer = route_answer(&wrap(approval)).unwrap();
        assert_eq!(
            print_lease(&answer.0, Format::Env).unwrap().exit,
            APPROVAL_EXIT
        );
        // The route's answer itself, or a refused envelope, is not one.
        assert!(route_answer(&serde_json::to_vec(&issued()).unwrap()).is_err());
        assert!(route_answer(br#"{"ok":false,"error":{"code":"x","message":"m"}}"#).is_err());
        assert!(route_answer(br#"{"ok":true,"data":"text"}"#).is_err());
        assert!(route_answer(b"not json").is_err());
    }

    #[test]
    fn a_revoke_the_broker_refused_fails() {
        let (out, failed) = print_management(&json!({"ok": true, "dropped": true}), true);
        assert!(failed.is_none());
        assert!(out.contains("dropped"));
        let refused =
            json!({"ok": false, "dropped": true, "status": "denied", "reason": "not_found"});
        let (_, failed) = print_management(&refused, true);
        let message = failed.unwrap().to_string();
        assert!(message.contains("not_found"), "{message}");
        assert!(message.contains("dropped"), "{message}");
        // A list is never a failure.
        assert!(print_management(&json!({"ok": true, "held": []}), false)
            .1
            .is_none());
    }

    #[test]
    fn an_approval_request_id_is_never_printed_as_the_retry_ref() {
        let answer = json!({"ok": false, "status": "approval_required",
            "approval_request_id": "apq_9Zx8Yw7Vu6", "approval_ref": null,
            "approve_url": "https://agentrelay.com/approvals/apq_9Zx8Yw7Vu6"});
        let printed = print_lease(&answer, Format::Env).unwrap();
        assert_eq!(printed.exit, APPROVAL_EXIT);
        assert!(printed.stderr.contains("apv_"), "{}", printed.stderr);
        assert!(
            printed.stderr.contains("request apq_9Zx8Yw7Vu6"),
            "{}",
            printed.stderr
        );
        assert!(
            !printed
                .stderr
                .contains("run this again with --approval-ref apq_"),
            "{}",
            printed.stderr
        );
        // Nor while the owner has not decided yet.
        let pending = json!({"ok": false, "status": "pending",
            "approval_request_id": "apq_9Zx8Yw7Vu6", "approval_ref": null});
        let printed = print_lease(&pending, Format::Env).unwrap();
        assert_eq!(printed.exit, APPROVAL_EXIT);
        assert!(
            printed.stderr.contains("request apq_9Zx8Yw7Vu6"),
            "{}",
            printed.stderr
        );
        assert!(
            !printed
                .stderr
                .contains("run this again with --approval-ref apq_"),
            "{}",
            printed.stderr
        );
    }
}
