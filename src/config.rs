use crate::security::{harden_secret_file_permissions, write_secret_file};
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::env;
use std::path::{Path, PathBuf};

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
pub struct Args {
    /// Run in simulation mode (no real trades)
    /// Default: simulation mode is disabled (false)
    #[arg(short, long, default_value_t = false)]
    pub simulation: bool,

    /// Run in production mode (execute real trades)
    /// This sets simulation to false
    #[arg(long)]
    pub no_simulation: bool,

    /// Print an equity snapshot (USDC collateral + MTM of portfolio tokens) and exit.
    #[arg(long)]
    pub equity: bool,

    /// Configuration file path
    #[arg(short, long, default_value = "config.json")]
    pub config: PathBuf,
}

impl Args {
    /// Get the effective simulation mode
    /// If --no-simulation is used, it overrides the default
    pub fn is_simulation(&self) -> bool {
        if self.no_simulation {
            false
        } else {
            self.simulation
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub polymarket: PolymarketConfig,
    pub trading: TradingConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolymarketConfig {
    pub gamma_api_url: String,
    pub clob_api_url: String,
    /// Private key for signing orders (optional, but may be required for order placement)
    /// Format: hex string (with or without 0x prefix) or raw private key
    #[serde(default, skip_serializing)]
    pub private_key: Option<String>,
    /// Proxy wallet address (Polymarket proxy wallet address where your balance is)
    /// If set, the bot will trade using this proxy wallet instead of the EOA (private key account)
    /// Format: Ethereum address (with or without 0x prefix)
    pub proxy_wallet_address: Option<String>,
    /// Deposit wallet address for new API users using POLY_1271.
    /// pUSD and conditional tokens must live in this wallet.
    pub deposit_wallet_address: Option<String>,
    /// Explicit CLOB funder override. For deposit wallets this should equal deposit_wallet_address.
    pub funder_wallet_address: Option<String>,
    /// Signature type for authentication (optional, defaults to EOA if not set)
    /// 0 = EOA (Externally Owned Account - private key account)
    /// 1 = Proxy (Polymarket proxy wallet)
    /// 2 = GnosisSafe (Gnosis Safe wallet)
    /// 3 = Deposit Wallet / POLY_1271
    /// If proxy_wallet_address is set, this should be 1 (Proxy)
    pub signature_type: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradingConfig {
    pub eth_condition_id: Option<String>,
    pub btc_condition_id: Option<String>,
    pub solana_condition_id: Option<String>,
    pub xrp_condition_id: Option<String>,
    pub check_interval_ms: u64,
    /// Fixed trade amount in USD for BTC Up token purchase
    /// Default: 1.0 ($1.00)
    pub fixed_trade_amount: f64,
    /// Price threshold to trigger buy (BTC Up token must reach this price)
    /// Default: 0.9 ($0.90)
    pub trigger_price: f64,
    /// Minimum minutes that must have elapsed before buying (after this time, check trigger_price)
    /// Default: 10 (10 minutes)
    pub min_elapsed_minutes: u64,
    /// Price at which to sell the token (sell when price reaches this)
    /// Default: 0.99 ($0.99)
    pub sell_price: f64,
    /// If true, never place active exits (profit/stop-loss); hold positions to market resolution/redeem.
    /// This is the single source of truth for hold-to-resolution behavior.
    #[serde(default = "default_hold_to_resolution")]
    pub hold_to_resolution: bool,
    /// Optional per-mode override for ladder entries.
    /// If unset, falls back to hold_to_resolution.
    #[serde(default)]
    pub hold_to_resolution_ladder: Option<bool>,
    /// Optional per-mode override for reactive entries.
    /// If unset, falls back to hold_to_resolution.
    #[serde(default)]
    pub hold_to_resolution_reactive: Option<bool>,
    /// Maximum price to buy at (don't buy if price exceeds this)
    /// Default: 0.95 ($0.95)
    /// Buy when: trigger_price <= bid_price <= max_buy_price
    pub max_buy_price: Option<f64>,
    /// Stop-loss price - sell if price drops below this (stop-loss protection)
    /// Default: 0.85 ($0.85) - sell if price drops 5% below purchase price
    /// If None, stop-loss is disabled
    pub stop_loss_price: Option<f64>,
    /// Hedge price - limit buy price for opposite token when buying at $0.9+ (hedging strategy)
    /// Default: 0.5 ($0.50) - place limit buy order for opposite token at this price
    /// If None, hedging is disabled
    /// Strategy: When buying a token at $0.9+, also place a limit buy for the opposite token at $0.5
    /// This creates a hedge - if market reverses, you'll have both tokens at favorable prices
    pub hedge_price: Option<f64>,
    /// Interval for checking market closure and redemption retries after period ends
    /// Default: 10 (10 seconds) - faster retries for redemption
    pub market_closure_check_interval_seconds: u64,
    /// Minimum time remaining in seconds before allowing a buy
    /// Default: 30 (30 seconds) - don't buy if less than 30 seconds remain
    /// This prevents buying too close to market close when prices can be volatile
    pub min_time_remaining_seconds: Option<u64>,
    /// Enable ETH market trading
    /// Default: true (ETH trading enabled)
    /// If false, only BTC markets will be traded
    pub enable_eth_trading: bool,
    /// Enable Solana market trading
    /// Default: true (Solana trading enabled)
    /// If true, Solana Up/Down markets will also be traded
    pub enable_solana_trading: bool,
    /// Enable XRP market trading
    /// Default: true (XRP trading enabled)
    /// If true, XRP Up/Down markets will also be traded
    pub enable_xrp_trading: bool,
    /// Dual limit-start bot: fixed limit price for Up/Down orders
    pub dual_limit_price: Option<f64>,
    /// Dual limit-start bot: fixed number of shares per order
    pub dual_limit_shares: Option<f64>,
    /// Default TTL for LIMIT orders in seconds when no explicit expiration is provided
    /// Default: 1200 (20 minutes)
    pub order_ttl_seconds: Option<u64>,
}

const MARKET_CLOSURE_CHECK_INTERVAL_SECONDS_HARDCODED: u64 = 60;

const fn default_hold_to_resolution() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self {
            polymarket: PolymarketConfig {
                gamma_api_url: "https://gamma-api.polymarket.com".to_string(),
                clob_api_url: "https://clob.polymarket.com".to_string(),
                private_key: None,
                proxy_wallet_address: None,
                deposit_wallet_address: None,
                funder_wallet_address: None,
                signature_type: None,
            },
            trading: TradingConfig {
                eth_condition_id: None,
                btc_condition_id: None,
                solana_condition_id: None,
                xrp_condition_id: None,
                check_interval_ms: 1000,
                fixed_trade_amount: 1.0,                          // $1.00
                trigger_price: 0.9,                               // $0.90 trigger price
                min_elapsed_minutes: 10,                          // 10 minutes must have elapsed
                sell_price: 0.99,                                 // Sell at $0.99
                hold_to_resolution: default_hold_to_resolution(), // Prefer redeem-at-resolution over active exits
                hold_to_resolution_ladder: None,
                hold_to_resolution_reactive: None,
                max_buy_price: Some(0.95), // Maximum price to buy at ($0.95)
                stop_loss_price: Some(0.85), // Stop-loss at $0.85 (sell if price drops below this)
                hedge_price: Some(0.5),    // Hedge price at $0.5 (limit buy for opposite token)
                market_closure_check_interval_seconds:
                    MARKET_CLOSURE_CHECK_INTERVAL_SECONDS_HARDCODED,
                min_time_remaining_seconds: Some(30), // 30 seconds - don't buy if less time remains
                enable_eth_trading: true,             // ETH trading enabled by default
                enable_solana_trading: true,          // Solana trading enabled by default
                enable_xrp_trading: true,             // XRP trading enabled by default
                dual_limit_price: None,
                dual_limit_shares: None,
                order_ttl_seconds: Some(1200),
            },
        }
    }
}

impl Config {
    pub fn load(path: &PathBuf) -> anyhow::Result<Self> {
        Self::load_with(path, true)
    }

    /// Like `load`, but never writes: a missing `path` means defaults + env (+ `.env`), and an
    /// existing file is only read. `--wallet-check` runs beside a live bot (the desktop starts it
    /// in the profile data dir, which has no config.json) and must not create or touch files.
    pub fn load_read_only(path: &PathBuf) -> anyhow::Result<Self> {
        Self::load_with(path, false)
    }

    fn load_with(path: &PathBuf, persist: bool) -> anyhow::Result<Self> {
        let path_exists = path.exists();

        let mut config = if path_exists {
            let content = std::fs::read_to_string(path)?;
            if persist {
                harden_secret_file_permissions(path)?;
            }
            serde_json::from_str(&content)?
        } else {
            Config::default()
        };

        // Load key=value pairs from local env files into process env (without overriding existing env vars).
        // Priority: shell/process env > .env.
        let loaded_env_files = Self::load_env_files(&[".env"])?;
        if !loaded_env_files.is_empty() {
            eprintln!(
                "🧾 Loaded env overrides from: {}",
                loaded_env_files.join(", ")
            );
        }

        // Apply env overrides to runtime config.
        config.apply_env_overrides();

        if !path_exists && persist {
            let content = serde_json::to_string_pretty(&config)?;
            write_secret_file(path, content)?;
        }

        Ok(config)
    }

    fn load_env_files(candidates: &[&str]) -> anyhow::Result<Vec<String>> {
        let mut loaded = Vec::new();
        for filename in candidates {
            if Self::load_env_file(filename)? {
                loaded.push((*filename).to_string());
            }
        }
        Ok(loaded)
    }

    fn load_env_file(filename: &str) -> anyhow::Result<bool> {
        let path = Path::new(filename);
        if !path.exists() {
            return Ok(false);
        }

        let content = std::fs::read_to_string(path)?;
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let Some((raw_key, raw_value)) = line.split_once('=') else {
                continue;
            };

            let key = raw_key.trim();
            if key.is_empty() || env::var_os(key).is_some() {
                continue;
            }

            // Support inline comments in the template style: VALUE  # comment
            let mut value = raw_value.trim().to_string();
            if let Some((before_comment, _)) = value.split_once(" #") {
                value = before_comment.trim().to_string();
            }

            // Strip single/double wrapping quotes.
            if value.len() >= 2 {
                let starts_quoted = value.starts_with('"') && value.ends_with('"');
                let starts_single_quoted = value.starts_with('\'') && value.ends_with('\'');
                if starts_quoted || starts_single_quoted {
                    value = value[1..value.len() - 1].to_string();
                }
            }

            env::set_var(key, value);
        }

        Ok(true)
    }

    fn apply_env_overrides(&mut self) {
        if let Some(v) = Self::env_string("POLY_GAMMA_API_URL") {
            self.polymarket.gamma_api_url = v;
        }
        if let Some(v) = Self::env_string("POLY_CLOB_API_URL") {
            self.polymarket.clob_api_url = v;
        }
        if let Some(v) = Self::env_string("POLY_PRIVATE_KEY") {
            self.polymarket.private_key = Some(v);
        }
        if let Some(v) = Self::env_string("POLY_PROXY_WALLET_ADDRESS") {
            self.polymarket.proxy_wallet_address = Some(v);
        }
        if let Some(v) = Self::env_string("POLY_DEPOSIT_WALLET_ADDRESS") {
            self.polymarket.deposit_wallet_address = Some(v);
        }
        if let Some(v) = Self::env_string("POLY_FUNDER_WALLET_ADDRESS") {
            self.polymarket.funder_wallet_address = Some(v);
        }
        if let Some(v) = Self::env_u8("POLY_SIGNATURE_TYPE") {
            self.polymarket.signature_type = Some(v);
        }

        if let Some(v) = Self::env_string("POLY_ETH_CONDITION_ID") {
            self.trading.eth_condition_id = Some(v);
        }
        if let Some(v) = Self::env_string("POLY_BTC_CONDITION_ID") {
            self.trading.btc_condition_id = Some(v);
        }
        if let Some(v) = Self::env_string("POLY_SOLANA_CONDITION_ID") {
            self.trading.solana_condition_id = Some(v);
        }
        if let Some(v) = Self::env_string("POLY_XRP_CONDITION_ID") {
            self.trading.xrp_condition_id = Some(v);
        }

        if let Some(v) = Self::env_u64("POLY_CHECK_INTERVAL_MS") {
            self.trading.check_interval_ms = v;
        }
        if let Some(v) = Self::env_f64("POLY_FIXED_TRADE_AMOUNT") {
            self.trading.fixed_trade_amount = v;
        }
        if let Some(v) = Self::env_f64("POLY_TRIGGER_PRICE") {
            self.trading.trigger_price = v;
        }
        if let Some(v) = Self::env_u64("POLY_MIN_ELAPSED_MINUTES") {
            self.trading.min_elapsed_minutes = v;
        }
        if let Some(v) = Self::env_f64("POLY_SELL_PRICE") {
            self.trading.sell_price = v;
        }
        if let Some(v) = Self::env_bool("POLY_HOLD_TO_RESOLUTION") {
            self.trading.hold_to_resolution = v;
        }
        if let Some(v) = Self::env_bool("POLY_HOLD_TO_RESOLUTION_LADDER") {
            self.trading.hold_to_resolution_ladder = Some(v);
        }
        if let Some(v) = Self::env_bool("POLY_HOLD_TO_RESOLUTION_REACTIVE") {
            self.trading.hold_to_resolution_reactive = Some(v);
        }
        if let Some(v) = Self::env_f64("POLY_MAX_BUY_PRICE") {
            self.trading.max_buy_price = Some(v);
        }
        if let Some(v) = Self::env_f64("POLY_STOP_LOSS_PRICE") {
            self.trading.stop_loss_price = Some(v);
        }
        if let Some(v) = Self::env_f64("POLY_HEDGE_PRICE") {
            self.trading.hedge_price = Some(v);
        }
        // Hardcoded by design to reduce balance-allowance pressure from closure polling.
        // Keep fixed regardless of config.json or env content.
        self.trading.market_closure_check_interval_seconds =
            MARKET_CLOSURE_CHECK_INTERVAL_SECONDS_HARDCODED;
        if let Some(v) = Self::env_u64("POLY_MIN_TIME_REMAINING_SECONDS") {
            self.trading.min_time_remaining_seconds = Some(v);
        }
        if let Some(v) = Self::env_bool("POLY_ENABLE_ETH_TRADING") {
            self.trading.enable_eth_trading = v;
        }
        if let Some(v) = Self::env_bool("POLY_ENABLE_SOLANA_TRADING") {
            self.trading.enable_solana_trading = v;
        }
        if let Some(v) = Self::env_bool("POLY_ENABLE_XRP_TRADING") {
            self.trading.enable_xrp_trading = v;
        }
        if let Some(v) = Self::env_f64("POLY_DUAL_LIMIT_PRICE") {
            self.trading.dual_limit_price = Some(v);
        }
        if let Some(v) = Self::env_f64("POLY_DUAL_LIMIT_SHARES") {
            self.trading.dual_limit_shares = Some(v);
        }
        if let Some(v) = Self::env_u64("POLY_ORDER_TTL_SECONDS") {
            self.trading.order_ttl_seconds = Some(v);
        }
    }

    fn env_string(key: &str) -> Option<String> {
        env::var(key).ok().and_then(|v| {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        })
    }

    fn env_u8(key: &str) -> Option<u8> {
        env::var(key).ok().and_then(|v| v.trim().parse::<u8>().ok())
    }

    fn env_u64(key: &str) -> Option<u64> {
        env::var(key)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    }

    fn env_f64(key: &str) -> Option<f64> {
        env::var(key)
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
    }

    fn env_bool(key: &str) -> Option<bool> {
        env::var(key).ok().and_then(|v| {
            let normalized = v.trim().to_ascii_lowercase();
            match normalized.as_str() {
                "1" | "true" | "yes" | "y" | "on" => Some(true),
                "0" | "false" | "no" | "n" | "off" => Some(false),
                _ => None,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn polymarket_private_key_deserializes_but_never_serializes() {
        let cfg = PolymarketConfig {
            gamma_api_url: "https://gamma.example".to_string(),
            clob_api_url: "https://clob.example".to_string(),
            private_key: Some("secret-key".to_string()),
            proxy_wallet_address: None,
            deposit_wallet_address: None,
            funder_wallet_address: None,
            signature_type: None,
        };

        let encoded = serde_json::to_string(&cfg).expect("serialize polymarket config");
        assert!(!encoded.contains("secret-key"));
        assert!(!encoded.contains("private_key"));

        let decoded: PolymarketConfig = serde_json::from_str(
            r#"{
                "gamma_api_url": "https://gamma.example",
                "clob_api_url": "https://clob.example",
                "private_key": "secret-key"
            }"#,
        )
        .expect("deserialize legacy private_key config");
        assert_eq!(decoded.private_key.as_deref(), Some("secret-key"));
    }
}
