//! `--wallet-check`: a read-only wallet readiness report for the desktop/Linux apps and the CLI.
//!
//! Reads the same env/config as a normal start, places no orders, sends no transactions and
//! prints exactly one line of JSON to stdout:
//! `{"ok","version","wallet_type","signer","funder","clob_auth","collateral_usd","approvals":{"complete","missing"},"relayer_key","errors"}`.
//! Exit codes: 0 ready, 2 runs but setup incomplete (missing approvals, a Proxy/Safe/Deposit
//! wallet without a relayer key, or a RELAYER_API_KEY_ADDRESS that is not the signer, reported in
//! `errors`), 1 error (bad config, auth failed, a check could not run).
//! Secrets never appear in the output. It never sends an approval: the bot sends missing ones at
//! startup (EVPOLY_AUTO_APPROVE).
//!
//! It runs beside a live bot (the desktop starts it in the profile data dir with env only and no
//! config.json): it reads the config without writing it, and it returns before history.toml,
//! events.jsonl, tracking.db, data dirs, locks or the admin API exist.

use crate::api::PolymarketApi;
use crate::config::{Args, Config};
use clap::Parser;
use serde::Serialize;
use std::time::Duration;

pub const WALLET_CHECK_ARG: &str = "--wallet-check";
pub const EXIT_READY: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_SETUP_INCOMPLETE: i32 = 2;

const AUTH_TIMEOUT: Duration = Duration::from_secs(30);
const COLLATERAL_TIMEOUT: Duration = Duration::from_secs(20);
const APPROVALS_TIMEOUT: Duration = Duration::from_secs(90);

/// True when the process was started with `--wallet-check` (the first item is the binary).
pub fn requested<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .skip(1)
        .any(|arg| arg.as_ref() == WALLET_CHECK_ARG)
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct WalletCheckApprovals {
    pub complete: bool,
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct WalletCheckReport {
    pub ok: bool,
    pub version: String,
    /// "eoa" | "proxy" | "safe" | "deposit" ("unknown" for an invalid POLY_SIGNATURE_TYPE).
    pub wallet_type: String,
    /// Signer/owner address (EIP-55), empty when the key is missing or invalid.
    pub signer: String,
    /// Trading wallet address (EIP-55): the funder, or the signer for an EOA.
    pub funder: String,
    /// "ok" | "failed"
    pub clob_auth: String,
    pub collateral_usd: Option<f64>,
    pub approvals: WalletCheckApprovals,
    /// "present" | "missing"
    pub relayer_key: String,
    pub errors: Vec<String>,
    /// One of `errors` is the RELAYER_API_KEY_ADDRESS mismatch, which is a setup issue (exit 2).
    #[serde(skip)]
    pub relayer_address_mismatch: bool,
}

impl Default for WalletCheckReport {
    fn default() -> Self {
        Self {
            ok: false,
            version: env!("CARGO_PKG_VERSION").to_string(),
            wallet_type: "unknown".to_string(),
            signer: String::new(),
            funder: String::new(),
            clob_auth: "failed".to_string(),
            collateral_usd: None,
            approvals: WalletCheckApprovals::default(),
            relayer_key: "missing".to_string(),
            errors: Vec::new(),
            relayer_address_mismatch: false,
        }
    }
}

impl WalletCheckReport {
    fn deposit_wallet_address_error(&self) -> Option<&'static str> {
        (self.wallet_type == "deposit" && self.funder.eq_ignore_ascii_case(&self.signer)).then_some(
            "POLY_DEPOSIT_WALLET_ADDRESS equals the signer address; set it to the deposit wallet shown on polymarket.com",
        )
    }

    /// 1 when any check failed or could not run, else 2 when approvals are missing, a
    /// Proxy/Safe/Deposit wallet has no relayer key or its RELAYER_API_KEY_ADDRESS is not the
    /// signer, else 0.
    pub fn exit_code(&self) -> i32 {
        let blocking_errors = self
            .errors
            .len()
            .saturating_sub(usize::from(self.relayer_address_mismatch));
        if blocking_errors > 0 || self.clob_auth != "ok" {
            EXIT_ERROR
        } else if self.relayer_address_mismatch
            || !self.approvals.complete
            || (self.wallet_type != "eoa" && self.relayer_key != "present")
        {
            EXIT_SETUP_INCOMPLETE
        } else {
            EXIT_READY
        }
    }

    /// Sets `ok`, scrubs every secret from the error texts and returns the JSON line and the
    /// exit code.
    pub fn finish(mut self, secrets: &[String]) -> (String, i32) {
        self.errors = self
            .errors
            .iter()
            .map(|error| redact(error, secrets))
            .collect();
        let code = self.exit_code();
        self.ok = code == EXIT_READY;
        let line = serde_json::to_string(&self).unwrap_or_else(|_| {
            format!(
                "{{\"ok\":false,\"version\":\"{}\",\"errors\":[\"failed to encode the wallet check report\"]}}",
                env!("CARGO_PKG_VERSION")
            )
        });
        (line, code)
    }
}

/// Replaces every non-trivial secret value in `message` with `<redacted>`.
pub fn redact(message: &str, secrets: &[String]) -> String {
    let mut out = message.to_string();
    for secret in secrets {
        let secret = secret.trim();
        if secret.len() >= 8 {
            out = out.replace(secret, "<redacted>");
        }
    }
    out
}

fn secret_values(config: &Config) -> Vec<String> {
    let mut secrets = Vec::new();
    if let Some(key) = config.polymarket.private_key.as_deref() {
        let key = key.trim();
        secrets.push(key.to_string());
        if let Some(stripped) = key.strip_prefix("0x").or_else(|| key.strip_prefix("0X")) {
            secrets.push(stripped.to_string());
        }
    }
    if let Ok(relayer_key) = std::env::var("RELAYER_API_KEY") {
        secrets.push(relayer_key.trim().to_string());
    }
    secrets
}

/// Error text when a Proxy/Safe/Deposit wallet's RELAYER_API_KEY_ADDRESS is not the signer
/// (Polymarket issues the Relayer API key to the signer address). An EOA does not use the key.
pub fn relayer_address_mismatch_error(
    wallet_type: &str,
    signer: &str,
    relayer_key_address: Option<&str>,
) -> Option<String> {
    let relayer_key_address = relayer_key_address?;
    if wallet_type == "eoa" || signer.is_empty() || relayer_key_address.eq_ignore_ascii_case(signer)
    {
        return None;
    }
    Some(format!(
        "RELAYER_API_KEY_ADDRESS {} is not the signer address {}; use the Relayer API key created for this signer (polymarket.com > Settings > API Keys)",
        relayer_key_address, signer
    ))
}

/// Runs the read-only wallet check for `argv` (the process arguments, `--wallet-check`
/// included) and returns the JSON line and the exit code.
pub async fn run(argv: Vec<String>) -> (String, i32) {
    let mut report = WalletCheckReport::default();
    let args = match Args::try_parse_from(argv.into_iter().filter(|arg| arg != WALLET_CHECK_ARG)) {
        Ok(args) => args,
        Err(error) => {
            report
                .errors
                .push(format!("invalid arguments: {}", error.kind()));
            return report.finish(&[]);
        }
    };
    // Read-only: no config.json is created (env-only when it is missing).
    let config = match Config::load_read_only(&args.config) {
        Ok(config) => config,
        Err(error) => {
            report
                .errors
                .push(format!("failed to load config: {:#}", error));
            return report.finish(&[]);
        }
    };
    let secrets = secret_values(&config);
    let api = PolymarketApi::new(
        config.polymarket.gamma_api_url.clone(),
        config.polymarket.clob_api_url.clone(),
        config.polymarket.private_key.clone(),
        config.polymarket.proxy_wallet_address.clone(),
        config.polymarket.deposit_wallet_address.clone(),
        config.polymarket.funder_wallet_address.clone(),
        config.polymarket.signature_type,
    );
    report.wallet_type = api.wallet_type_label().to_string();

    match api.relayer_key_status() {
        Ok(status) => report.relayer_key = status.to_string(),
        Err(error) => report.errors.push(format!("{:#}", error)),
    }

    if let Ok(signer) = api.signer_address() {
        report.signer = signer;
    }
    match api.trading_wallet_addresses() {
        Ok((signer, funder)) => {
            report.signer = signer;
            report.funder = funder;
            if let Some(error) = report.deposit_wallet_address_error() {
                report.errors.push(error.to_string());
                return report.finish(&secrets);
            }
        }
        Err(error) => {
            report
                .errors
                .push(format!("wallet configuration: {:#}", error));
            return report.finish(&secrets);
        }
    }
    if let Ok(relayer_key_address) = api.relayer_api_key_address() {
        if let Some(error) = relayer_address_mismatch_error(
            report.wallet_type.as_str(),
            report.signer.as_str(),
            relayer_key_address.as_deref(),
        ) {
            report.errors.push(error);
            report.relayer_address_mismatch = true;
        }
    }

    match tokio::time::timeout(AUTH_TIMEOUT, api.authenticate()).await {
        Ok(Ok(())) => report.clob_auth = "ok".to_string(),
        Ok(Err(error)) => report
            .errors
            .push(format!("CLOB authentication failed: {:#}", error)),
        Err(_) => report
            .errors
            .push("CLOB authentication timed out".to_string()),
    }

    if report.clob_auth == "ok" {
        match tokio::time::timeout(COLLATERAL_TIMEOUT, api.check_usdc_balance_allowance()).await {
            Ok(Ok((balance_raw, _allowance_raw))) => {
                report.collateral_usd = (balance_raw / rust_decimal::Decimal::from(1_000_000u64))
                    .round_dp(6)
                    .to_string()
                    .parse::<f64>()
                    .ok();
            }
            Ok(Err(error)) => report
                .errors
                .push(format!("pUSD collateral check failed: {:#}", error)),
            Err(_) => report
                .errors
                .push("pUSD collateral check timed out".to_string()),
        }
    }

    match tokio::time::timeout(APPROVALS_TIMEOUT, api.check_wallet_setup_approvals()).await {
        Ok(Ok(status)) => {
            report.approvals = WalletCheckApprovals {
                complete: status.complete(),
                missing: status.missing,
            };
        }
        Ok(Err(error)) => report
            .errors
            .push(format!("approval check failed: {:#}", error)),
        Err(_) => report.errors.push("approval check timed out".to_string()),
    }

    report.finish(&secrets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn ready_report(wallet_type: &str) -> WalletCheckReport {
        WalletCheckReport {
            wallet_type: wallet_type.to_string(),
            signer: "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf".to_string(),
            funder: "0x1111111111111111111111111111111111111111".to_string(),
            clob_auth: "ok".to_string(),
            collateral_usd: Some(12.5),
            approvals: WalletCheckApprovals {
                complete: true,
                missing: Vec::new(),
            },
            relayer_key: "present".to_string(),
            ..WalletCheckReport::default()
        }
    }

    #[test]
    fn wallet_check_flag_is_detected_after_the_binary_name() {
        assert!(requested(["evpoly-bot", "--wallet-check"]));
        assert!(requested([
            "evpoly-bot",
            "--config",
            "runtime.config.json",
            "--wallet-check"
        ]));
        assert!(!requested(["--wallet-check"]));
        assert!(!requested(["evpoly-bot", "--no-simulation"]));
        assert!(!requested(["evpoly-bot", "--wallet-check=1"]));
    }

    #[test]
    fn wallet_check_json_is_one_line_with_the_contract_shape() {
        let (line, code) = ready_report("deposit").finish(&[]);
        assert_eq!(code, EXIT_READY);
        assert!(!line.contains('\n'));
        let value: Value = serde_json::from_str(&line).expect("json");
        let object = value.as_object().expect("object");
        let keys: Vec<&str> = object.keys().map(String::as_str).collect();
        let mut expected = vec![
            "ok",
            "version",
            "wallet_type",
            "signer",
            "funder",
            "clob_auth",
            "collateral_usd",
            "approvals",
            "relayer_key",
            "errors",
        ];
        let mut sorted_keys = keys.clone();
        sorted_keys.sort_unstable();
        expected.sort_unstable();
        assert_eq!(sorted_keys, expected);
        assert_eq!(value["ok"], Value::Bool(true));
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(value["wallet_type"], "deposit");
        assert_eq!(value["clob_auth"], "ok");
        assert_eq!(value["collateral_usd"], 12.5);
        assert_eq!(value["approvals"]["complete"], Value::Bool(true));
        assert!(value["approvals"]["missing"].as_array().unwrap().is_empty());
        assert_eq!(
            value["approvals"].as_object().unwrap().len(),
            2,
            "approvals has exactly complete + missing"
        );
        assert_eq!(value["relayer_key"], "present");
        assert!(value["errors"].as_array().unwrap().is_empty());

        let failed = WalletCheckReport::default();
        let (line, code) = failed.finish(&[]);
        let value: Value = serde_json::from_str(&line).expect("json");
        assert_eq!(code, EXIT_ERROR);
        assert_eq!(value["ok"], Value::Bool(false));
        assert_eq!(value["collateral_usd"], Value::Null);
        assert_eq!(value["clob_auth"], "failed");
    }

    #[test]
    fn wallet_check_exit_codes_follow_the_contract() {
        for wallet_type in ["eoa", "proxy", "safe", "deposit"] {
            assert_eq!(ready_report(wallet_type).exit_code(), EXIT_READY);
        }

        let mut missing_approvals = ready_report("deposit");
        missing_approvals.approvals = WalletCheckApprovals {
            complete: false,
            missing: vec!["pUSD allowance: Polymarket V2 Exchange".to_string()],
        };
        assert_eq!(missing_approvals.exit_code(), EXIT_SETUP_INCOMPLETE);

        for wallet_type in ["proxy", "safe", "deposit"] {
            let mut no_relayer = ready_report(wallet_type);
            no_relayer.relayer_key = "missing".to_string();
            assert_eq!(
                no_relayer.exit_code(),
                EXIT_SETUP_INCOMPLETE,
                "{wallet_type}"
            );
        }
        let mut eoa_no_relayer = ready_report("eoa");
        eoa_no_relayer.relayer_key = "missing".to_string();
        assert_eq!(eoa_no_relayer.exit_code(), EXIT_READY);

        let mut auth_failed = ready_report("deposit");
        auth_failed.clob_auth = "failed".to_string();
        auth_failed
            .errors
            .push("CLOB authentication failed".to_string());
        assert_eq!(auth_failed.exit_code(), EXIT_ERROR);

        let mut bad_config = missing_approvals.clone();
        bad_config.errors.push("wallet configuration".to_string());
        assert_eq!(bad_config.exit_code(), EXIT_ERROR);

        let (line, code) = missing_approvals.finish(&[]);
        assert_eq!(code, EXIT_SETUP_INCOMPLETE);
        let value: Value = serde_json::from_str(&line).expect("json");
        assert_eq!(value["ok"], Value::Bool(false));
        assert_eq!(
            value["approvals"]["missing"][0],
            "pUSD allowance: Polymarket V2 Exchange"
        );
    }

    #[test]
    fn wallet_check_output_never_contains_secrets() {
        // Synthetic values, never credentials.
        let key = "0x0000000000000000000000000000000000000000000000000000000000000001";
        let relayer = "relayer-test-key-0001";
        let mut report = ready_report("deposit");
        report
            .errors
            .push(format!("failed with {key} and {relayer}"));
        report
            .errors
            .push(format!("bare {}", key.trim_start_matches("0x")));
        let secrets = vec![
            key.to_string(),
            key.trim_start_matches("0x").to_string(),
            relayer.to_string(),
        ];
        let (line, code) = report.finish(&secrets);
        assert_eq!(code, EXIT_ERROR);
        assert!(!line.contains(key.trim_start_matches("0x")));
        assert!(!line.contains(relayer));
        assert!(line.contains("<redacted>"));
    }

    #[test]
    fn only_deposit_wallets_reject_the_signer_as_funder() {
        for wallet_type in ["eoa", "proxy", "safe", "deposit"] {
            let mut report = ready_report(wallet_type);
            assert!(report.deposit_wallet_address_error().is_none());
            report.funder = report.signer.to_ascii_lowercase();
            if wallet_type == "deposit" {
                let error = report
                    .deposit_wallet_address_error()
                    .expect("signer as deposit wallet");
                report.errors.push(error.to_string());
                assert_eq!(report.finish(&[]).1, EXIT_ERROR);
            } else {
                assert!(report.deposit_wallet_address_error().is_none());
            }
        }
    }

    #[test]
    fn relayer_key_address_other_than_the_signer_is_a_setup_error() {
        let signer = "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf";
        let other = "0x1111111111111111111111111111111111111111";
        for wallet_type in ["proxy", "safe", "deposit"] {
            assert!(relayer_address_mismatch_error(wallet_type, signer, Some(other)).is_some());
            // Any hex case of the signer matches.
            assert!(relayer_address_mismatch_error(
                wallet_type,
                signer,
                Some(signer.to_ascii_lowercase().as_str())
            )
            .is_none());
            assert!(relayer_address_mismatch_error(wallet_type, signer, None).is_none());
        }
        // An EOA does not use the relayer key.
        assert!(relayer_address_mismatch_error("eoa", signer, Some(other)).is_none());

        let mut report = ready_report("deposit");
        report.errors.push(
            relayer_address_mismatch_error("deposit", signer, Some(other)).expect("mismatch"),
        );
        report.relayer_address_mismatch = true;
        assert_eq!(report.exit_code(), EXIT_SETUP_INCOMPLETE);
        let (line, code) = report.clone().finish(&[]);
        assert_eq!(code, EXIT_SETUP_INCOMPLETE);
        let value: Value = serde_json::from_str(&line).expect("json");
        assert_eq!(value["ok"], Value::Bool(false));
        assert!(value["errors"][0]
            .as_str()
            .unwrap()
            .contains("RELAYER_API_KEY_ADDRESS"));
        // The flag is not part of the JSON contract.
        assert!(value.get("relayer_address_mismatch").is_none());

        // Any other error still means exit 1.
        report.errors.push("CLOB authentication failed".to_string());
        assert_eq!(report.exit_code(), EXIT_ERROR);
    }

    #[test]
    fn wallet_check_without_config_json_reads_env_and_writes_nothing() {
        let dir = std::env::temp_dir().join(format!(
            "evpoly-wallet-check-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let config_path = dir.join("config.json");

        // The desktop sets POLY_* env and never writes config.json: loading must not create it.
        let config = Config::load_read_only(&config_path).expect("env-only config");
        assert!(!config.polymarket.gamma_api_url.is_empty());
        assert!(!config_path.exists(), "load_read_only created config.json");

        // End to end without network: with no key in the environment the check stops at the
        // wallet configuration (exit 1) and still creates no file. Skipped when this process
        // has wallet env or a local .env, which would make it reach the network.
        let has_wallet_env = [
            "POLY_PRIVATE_KEY",
            "RELAYER_API_KEY",
            "RELAYER_API_KEY_ADDRESS",
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some());
        if !has_wallet_env && !std::path::Path::new(".env").exists() {
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            let (line, code) = rt.block_on(run(vec![
                "evpoly-bot".to_string(),
                WALLET_CHECK_ARG.to_string(),
                "--config".to_string(),
                config_path.to_string_lossy().to_string(),
            ]));
            assert_eq!(code, EXIT_ERROR);
            let value: Value = serde_json::from_str(&line).expect("json");
            assert!(value["errors"][0]
                .as_str()
                .unwrap()
                .contains("POLY_PRIVATE_KEY"));
            assert!(!config_path.exists(), "--wallet-check created config.json");
        }
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("read temp dir")
            .filter_map(|entry| entry.ok().map(|e| e.file_name()))
            .collect();
        assert!(leftovers.is_empty(), "files created: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
