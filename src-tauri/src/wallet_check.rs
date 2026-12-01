//! Parses the bundled runtime's `--wallet-check` self-check for Setup Doctor.
//!
//! Contract (runtime 2.7.0+): `evpoly-bot --wallet-check` reads the same env as a
//! normal start, places no orders, sends no transactions and prints exactly one
//! JSON line to stdout:
//! `{"ok":bool,"version":"2.7.0","wallet_type":"eoa|proxy|safe|deposit","signer":"0x..",
//!   "funder":"0x..","clob_auth":"ok|failed","collateral_usd":number|null,
//!   "approvals":{"complete":bool,"missing":[..]},"relayer_key":"present|missing","errors":[..]}`
//! Exit code 0 = ready, 2 = runs but setup incomplete, 1 = error.
//!
//! Older runtimes (2.6.3 and earlier) reject the unknown flag with a usage error
//! on stderr and no JSON on stdout; that is reported as `unsupported`, never as
//! "setup incomplete".
//!
//! The runtime sends missing trading approvals itself when the bot starts
//! (`EVPOLY_AUTO_APPROVE`, default on); the check only reports them. Setup
//! Doctor runs the check only while the bot is stopped (`skipped` otherwise).

use serde_json::{Map, Value};

pub const WALLET_CHECK_ARG: &str = "--wallet-check";

const MAX_TEXT_CHARS: usize = 240;
const MAX_LIST_ITEMS: usize = 12;

/// Raw outcome of one sidecar run.
#[derive(Clone, Debug, Default)]
pub struct WalletCheckRun {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub timed_out: bool,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct WalletCheckSummary {
    /// `ready`, `incomplete`, `error`, `unsupported`, or `skipped` (not run
    /// because the bot is running).
    pub state: String,
    pub message: String,
    pub exit_code: Option<i32>,
    pub version: Option<String>,
    pub wallet_type: Option<String>,
    pub signer: Option<String>,
    pub funder: Option<String>,
    pub clob_auth: Option<String>,
    pub collateral_usd: Option<f64>,
    pub approvals_complete: Option<bool>,
    pub missing_approvals: Vec<String>,
    pub relayer_key: Option<String>,
    pub errors: Vec<String>,
}

impl WalletCheckSummary {
    pub fn needs_user(&self) -> bool {
        matches!(self.state.as_str(), "incomplete" | "error")
    }

    /// Setup Doctor item status for this result.
    pub fn doctor_item_status(&self) -> &'static str {
        match self.state.as_str() {
            "ready" => "ok",
            "incomplete" => "missing_user",
            "unsupported" | "skipped" => "skipped",
            _ => "failed",
        }
    }
}

/// Summary when Setup Doctor leaves the check out because the bot is running:
/// the running bot already set (or tried to set) missing approvals at its start.
pub fn wallet_check_skipped_while_bot_runs() -> WalletCheckSummary {
    WalletCheckSummary {
        state: "skipped".to_string(),
        message: "Wallet check not run: it runs only while the bot is stopped. The bot sets missing approvals itself when it starts. Stop the bot and run Setup Doctor again to check the wallet.".to_string(),
        ..Default::default()
    }
}

/// Summary for a wallet check that could not be started at all.
pub fn wallet_check_spawn_error(error: &str) -> WalletCheckSummary {
    WalletCheckSummary {
        state: "error".to_string(),
        message: format!(
            "Could not start the bundled runtime for the wallet check: {}",
            clean_text(error)
        ),
        ..Default::default()
    }
}

fn find_result_object(stdout: &str) -> Option<Map<String, Value>> {
    stdout.lines().rev().find_map(|line| {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            return None;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Object(object)) if object.get("ok").map(Value::is_boolean) == Some(true) => {
                Some(object)
            }
            _ => None,
        }
    })
}

/// Shortens runtime text for display and masks anything shaped like a private
/// key (0x + 64 hex), as defence in depth: the runtime never prints secrets.
fn clean_text(raw: &str) -> String {
    let mut out = String::new();
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&mask_long_hex(word));
    }
    if out.chars().count() > MAX_TEXT_CHARS {
        let mut shortened: String = out.chars().take(MAX_TEXT_CHARS).collect();
        shortened.push_str("...");
        return shortened;
    }
    out
}

fn mask_long_hex(word: &str) -> String {
    let mut result = String::new();
    let mut run = String::new();
    let flush = |run: &mut String, result: &mut String| {
        let digits = run.trim_start_matches("0x").trim_start_matches("0X");
        if digits.len() >= 64 && digits.chars().all(|c| c.is_ascii_hexdigit()) {
            result.push_str("[hidden]");
        } else {
            result.push_str(run);
        }
        run.clear();
    };
    for ch in word.chars() {
        if ch.is_ascii_hexdigit() || ((ch == 'x' || ch == 'X') && run == "0") {
            run.push(ch);
        } else {
            flush(&mut run, &mut result);
            result.push(ch);
        }
    }
    flush(&mut run, &mut result);
    result
}

fn text_field(object: &Map<String, Value>, key: &str) -> Option<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(clean_text)
        .filter(|value| !value.is_empty())
}

fn text_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(clean_text(text)),
                    Value::Null => None,
                    other => Some(clean_text(&other.to_string())),
                })
                .filter(|text| !text.is_empty())
                .take(MAX_LIST_ITEMS)
                .collect()
        })
        .unwrap_or_default()
}

fn wallet_type_label(wallet_type: Option<&str>) -> &'static str {
    match wallet_type
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("deposit") => "Deposit Wallet",
        Some("proxy") => "Proxy Wallet",
        Some("safe") => "Safe Wallet",
        Some("eoa") => "EOA",
        _ => "Wallet",
    }
}

fn smart_wallet(wallet_type: Option<&str>) -> bool {
    matches!(
        wallet_type
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("deposit") | Some("proxy") | Some("safe")
    )
}

fn wallet_type_name(wallet_type: Option<&str>) -> Option<String> {
    wallet_type.map(|value| value.trim().to_ascii_lowercase())
}

/// How the bot sends missing approvals at its next start, by wallet type.
fn approval_send_note(wallet_type: Option<&str>) -> &'static str {
    if smart_wallet(wallet_type) {
        "The bot sets them itself at its next start, gasless through your Relayer API key."
    } else if wallet_type_name(wallet_type).as_deref() == Some("eoa") {
        "The bot sets them itself at its next start and pays the gas in POL from this address, so keep a little POL there."
    } else {
        "The bot sets them itself at its next start."
    }
}

fn incomplete_message(summary: &WalletCheckSummary) -> String {
    let mut parts = Vec::new();
    let wallet_type = summary.wallet_type.as_deref();
    if !summary.missing_approvals.is_empty() {
        parts.push(format!(
            "Missing approvals: {}. {}",
            summary.missing_approvals.join(", "),
            approval_send_note(wallet_type)
        ));
    } else if summary.approvals_complete == Some(false) {
        parts.push(format!(
            "Some approvals are missing. {}",
            approval_send_note(wallet_type)
        ));
    }
    if summary.relayer_key.as_deref() == Some("missing") && smart_wallet(wallet_type) {
        parts.push(
            "No Relayer API key: the bot cannot set missing approvals or run redeem, merge and wrap for this wallet. Add it from polymarket.com -> Settings -> API Keys."
                .to_string(),
        );
    }
    if parts.is_empty() {
        parts.push("The runtime reported that setup is not complete yet.".to_string());
    }
    // Runtime 2.7.0 also lists setup problems here with exit 2 (for example a
    // RELAYER_API_KEY_ADDRESS that is not the signer address).
    parts.extend(summary.errors.iter().cloned());
    format!("Setup incomplete. {}", parts.join(" "))
}

fn ready_message(summary: &WalletCheckSummary) -> String {
    let mut message = format!(
        "{} ready",
        wallet_type_label(summary.wallet_type.as_deref())
    );
    if let Some(funder) = summary.funder.as_deref() {
        message.push_str(&format!(" ({funder})"));
    }
    message.push_str(": Polymarket login works and approvals are complete");
    if let Some(collateral) = summary.collateral_usd {
        message.push_str(&format!(", collateral ${collateral:.2}"));
    }
    message.push('.');
    message
}

fn error_message(summary: &WalletCheckSummary) -> String {
    if !summary.errors.is_empty() {
        return format!("Wallet check failed: {}", summary.errors.join("; "));
    }
    if summary.clob_auth.as_deref() == Some("failed") {
        return "Wallet check failed: Polymarket login (CLOB auth) failed. Check the private key, wallet type and wallet address.".to_string();
    }
    "Wallet check failed. Check the private key, wallet type and wallet address.".to_string()
}

/// Turns one `--wallet-check` run into a summary for Setup Doctor.
pub fn parse_wallet_check_run(run: &WalletCheckRun) -> WalletCheckSummary {
    let Some(object) = find_result_object(&run.stdout) else {
        let message = if run.timed_out {
            "The wallet check did not finish in time. Check your internet connection and run Setup Doctor again.".to_string()
        } else {
            format!(
                "The bundled runtime did not return a wallet check result (exit code {}). It is probably older than 2.7.0 and does not support --wallet-check; update EVPoly to get the new runtime.",
                run.exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            )
        };
        return WalletCheckSummary {
            state: if run.timed_out {
                "error"
            } else {
                "unsupported"
            }
            .to_string(),
            message,
            exit_code: run.exit_code,
            ..Default::default()
        };
    };

    let ok = object.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let approvals = object.get("approvals").and_then(Value::as_object);
    let mut summary = WalletCheckSummary {
        state: String::new(),
        message: String::new(),
        exit_code: run.exit_code,
        version: text_field(&object, "version"),
        wallet_type: text_field(&object, "wallet_type"),
        signer: text_field(&object, "signer"),
        funder: text_field(&object, "funder"),
        clob_auth: text_field(&object, "clob_auth"),
        collateral_usd: object
            .get("collateral_usd")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite()),
        approvals_complete: approvals
            .and_then(|approvals| approvals.get("complete"))
            .and_then(Value::as_bool),
        missing_approvals: text_list(approvals.and_then(|approvals| approvals.get("missing"))),
        relayer_key: text_field(&object, "relayer_key"),
        errors: text_list(object.get("errors")),
    };

    let state = match run.exit_code {
        Some(0) if ok => "ready",
        Some(0) | Some(2) => "incomplete",
        None if !run.timed_out && ok => "ready",
        _ => "error",
    };
    summary.state = state.to_string();
    summary.message = match state {
        "ready" => ready_message(&summary),
        "incomplete" => incomplete_message(&summary),
        _ if run.timed_out => {
            "The wallet check did not finish in time. Check your internet connection and run Setup Doctor again.".to_string()
        }
        _ => error_message(&summary),
    };
    summary
}

#[cfg(test)]
mod tests {
    use super::{
        parse_wallet_check_run, wallet_check_skipped_while_bot_runs, wallet_check_spawn_error,
        WalletCheckRun,
    };

    fn run(exit_code: Option<i32>, stdout: &str) -> WalletCheckRun {
        WalletCheckRun {
            exit_code,
            stdout: stdout.to_string(),
            timed_out: false,
        }
    }

    #[test]
    fn ready_result_maps_to_ok_item() {
        let summary = parse_wallet_check_run(&run(
            Some(0),
            r#"{"ok":true,"version":"2.7.0","wallet_type":"deposit","signer":"0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed","funder":"0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359","clob_auth":"ok","collateral_usd":125.5,"approvals":{"complete":true,"missing":[]},"relayer_key":"present","errors":[]}"#,
        ));
        assert_eq!(summary.state, "ready");
        assert_eq!(summary.doctor_item_status(), "ok");
        assert!(!summary.needs_user());
        assert_eq!(summary.version.as_deref(), Some("2.7.0"));
        assert_eq!(summary.wallet_type.as_deref(), Some("deposit"));
        assert_eq!(summary.collateral_usd, Some(125.5));
        assert_eq!(summary.approvals_complete, Some(true));
        assert!(summary.message.contains("Deposit Wallet ready"));
        assert!(summary.message.contains("$125.50"));
    }

    #[test]
    fn exit_two_lists_missing_approvals_and_relayer_key() {
        let summary = parse_wallet_check_run(&run(
            Some(2),
            "runtime log line\n{\"ok\":false,\"version\":\"2.7.0\",\"wallet_type\":\"deposit\",\"signer\":\"0x1\",\"funder\":\"0x2\",\"clob_auth\":\"ok\",\"collateral_usd\":null,\"approvals\":{\"complete\":false,\"missing\":[\"ExchangeV3\",\"PositionManager\"]},\"relayer_key\":\"missing\",\"errors\":[]}\n",
        ));
        assert_eq!(summary.state, "incomplete");
        assert_eq!(summary.doctor_item_status(), "missing_user");
        assert!(summary.needs_user());
        assert_eq!(summary.collateral_usd, None);
        assert_eq!(
            summary.missing_approvals,
            vec!["ExchangeV3".to_string(), "PositionManager".to_string()]
        );
        assert!(summary.message.contains("ExchangeV3, PositionManager"));
        assert!(summary
            .message
            .contains("The bot sets them itself at its next start"));
        assert!(summary.message.contains("Relayer API key"));
        assert!(!summary.message.contains("never sends"));
        assert!(!summary.message.contains("approval prompts"));
    }

    #[test]
    fn eoa_without_relayer_key_does_not_ask_for_one() {
        let summary = parse_wallet_check_run(&run(
            Some(2),
            r#"{"ok":false,"wallet_type":"eoa","clob_auth":"ok","approvals":{"complete":false,"missing":["CTF Exchange"]},"relayer_key":"missing","errors":[]}"#,
        ));
        assert_eq!(summary.state, "incomplete");
        assert!(!summary.message.contains("Relayer API key"));
        assert!(summary
            .message
            .contains("The bot sets them itself at its next start"));
        assert!(summary.message.contains("a little POL"));
    }

    #[test]
    fn exit_two_shows_runtime_setup_errors_next_to_missing_approvals() {
        let summary = parse_wallet_check_run(&run(
            Some(2),
            r#"{"ok":false,"wallet_type":"safe","clob_auth":"ok","approvals":{"complete":false,"missing":["ExchangeV3"]},"relayer_key":"present","errors":["RELAYER_API_KEY_ADDRESS is not the signer address"]}"#,
        ));
        assert_eq!(summary.state, "incomplete");
        assert!(summary.message.contains("Missing approvals: ExchangeV3."));
        assert!(summary
            .message
            .contains("RELAYER_API_KEY_ADDRESS is not the signer address"));
    }

    #[test]
    fn skipped_while_bot_runs_is_a_skipped_item_not_a_user_task() {
        let summary = wallet_check_skipped_while_bot_runs();
        assert_eq!(summary.state, "skipped");
        assert_eq!(summary.doctor_item_status(), "skipped");
        assert!(!summary.needs_user());
        assert_eq!(summary.exit_code, None);
        assert!(summary.message.contains("only while the bot is stopped"));
    }

    #[test]
    fn exit_one_is_an_error_with_runtime_errors() {
        let summary = parse_wallet_check_run(&run(
            Some(1),
            r#"{"ok":false,"wallet_type":"proxy","clob_auth":"failed","collateral_usd":null,"approvals":{"complete":false,"missing":[]},"relayer_key":"present","errors":["CLOB auth failed: 401"]}"#,
        ));
        assert_eq!(summary.state, "error");
        assert_eq!(summary.doctor_item_status(), "failed");
        assert!(summary.needs_user());
        assert!(summary.message.contains("CLOB auth failed: 401"));
    }

    #[test]
    fn old_sidecar_usage_error_is_unsupported_not_incomplete() {
        // 2.6.3 (clap) rejects the unknown flag: usage text on stderr, exit 2, no stdout JSON.
        let summary = parse_wallet_check_run(&run(Some(2), ""));
        assert_eq!(summary.state, "unsupported");
        assert_eq!(summary.doctor_item_status(), "skipped");
        assert!(!summary.needs_user());
        assert!(summary.message.contains("older than 2.7.0"));

        let summary = parse_wallet_check_run(&run(
            Some(0),
            "Starting Polymarket bot\nnot json {\n{\"other\":1}\n",
        ));
        assert_eq!(summary.state, "unsupported");
    }

    #[test]
    fn timeout_without_result_is_an_error() {
        let summary = parse_wallet_check_run(&WalletCheckRun {
            exit_code: None,
            stdout: String::new(),
            timed_out: true,
        });
        assert_eq!(summary.state, "error");
        assert!(summary.message.contains("did not finish in time"));
    }

    #[test]
    fn long_hex_values_are_masked_in_runtime_text() {
        let key = format!("0x{}", "ab".repeat(32));
        let summary = parse_wallet_check_run(&run(
            Some(1),
            &format!(r#"{{"ok":false,"errors":["bad value {key} here"]}}"#),
        ));
        assert_eq!(summary.state, "error");
        assert!(!summary.message.contains(&key));
        assert!(summary.errors[0].contains("[hidden]"));
        // Addresses (40 hex) stay readable.
        let summary = parse_wallet_check_run(&run(
            Some(1),
            r#"{"ok":false,"errors":["funder 0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359 not deployed"]}"#,
        ));
        assert!(summary.errors[0].contains("0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359"));
    }

    #[test]
    fn spawn_error_is_reported_as_error() {
        let summary = wallet_check_spawn_error("sidecar init: not found");
        assert_eq!(summary.state, "error");
        assert!(summary.message.contains("sidecar init: not found"));
    }
}
