use crate::event_log::log_event;
use crate::models::*;
use crate::polymarket_ws::{SharedPolymarketWsState, WsOrderStatusSnapshot, WsTradeSnapshot};
use anyhow::{Context, Result};
use base64;
use base64::engine::general_purpose::URL_SAFE;
use base64::Engine as _;
use hex;
use hmac::{Hmac, Mac};
use log::{error, info, warn};
use reqwest::{Client, Proxy};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use rust_decimal::RoundingStrategy;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

// Official SDK imports for proper order signing
use alloy::dyn_abi::Eip712Domain;
use alloy::primitives::Address as AlloyAddress;
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::Signer as _;
use alloy::sol_types::{SolCall, SolStruct};
use chrono::{SecondsFormat, TimeZone, Utc};
use polymarket_client_sdk_v2::auth::state::Authenticated;
use polymarket_client_sdk_v2::auth::{Credentials, LocalSigner, Normal};
use polymarket_client_sdk_v2::clob::types::request::CancelMarketOrderRequest;
use polymarket_client_sdk_v2::clob::types::response::{CancelOrdersResponse, OpenOrderResponse};
use polymarket_client_sdk_v2::clob::types::{
    Amount, AssetType, OrderType, Side, SignatureType, SignedOrder as ClobSignedOrder,
};
use polymarket_client_sdk_v2::clob::{Client as ClobClient, Config as ClobConfig};
use polymarket_client_sdk_v2::{
    contract_config, derive_safe_wallet, is_v2_position_id, ToQueryParams as _, EXCHANGE_V3,
    POLYGON,
};

// CTF (Conditional Token Framework) imports for redemption
// Based on docs: https://docs.polymarket.com/developers/builders/relayer-client#redeem-positions
use alloy::primitives::{keccak256, B256, U256};
use alloy::providers::ProviderBuilder;

// Contract interfaces for direct RPC calls (like SDK example)
use alloy::sol;
use polymarket_client_sdk_v2::types::Address;

sol! {
    #[sol(rpc)]
    interface IERC20 {
        function approve(address spender, uint256 value) external returns (bool);
        function allowance(address owner, address spender) external view returns (uint256);
        function balanceOf(address owner) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IERC1155 {
        function setApprovalForAll(address operator, bool approved) external;
        function isApprovedForAll(address account, address operator) external view returns (bool);
    }

    struct ProxyCall {
        uint8 typeCode;
        address to;
        uint256 value;
        bytes data;
    }

    #[sol(rpc)]
    interface IProxyWalletFactory {
        function proxy(ProxyCall[] calls) external payable returns (bytes[] returnValues);
    }
}

const AUTO_REDEEM_OPERATOR_ADDRESS: &str = "0x05cD9922A5d37faE921Fc5Dee280A9dBc4C3b393";

/// Gamma list and slug filters return only CTF (v1) rows unless `version` is repeated for
/// both protocols (docs.polymarket.com/market-data/discover-markets.md).
pub const GAMMA_ALL_VERSIONS: [(&str, &str); 2] = [("version", "v1"), ("version", "v2")];

/// Gamma `/events` and `/events/keyset` serve pages above 50 rows gzip-only; this runtime's HTTP
/// client does not negotiate gzip, so keyset walks fetch at most 50 rows per request.
const GAMMA_EVENTS_UNCOMPRESSED_PAGE_MAX: u32 = 50;

/// Error context for a Gamma market row refused by version or outcome-id validation, as opposed
/// to a row that only failed to deserialize. Such a market must not be traded.
#[derive(Debug)]
pub struct GammaIdsRejected;

impl std::fmt::Display for GammaIdsRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gamma market ids rejected")
    }
}

/// Polymarket contracts a trading wallet must approve before it can trade CTF and Protocol V2
/// markets (docs.polymarket.com/trading/wallets-auth.md, approvals; resources/contracts.md).
/// At startup the bot sends any missing approval itself (EVPOLY_AUTO_APPROVE, default on).
const POLYMARKET_POSITION_MANAGER_ADDRESS: &str = "0x006F54F7f9A22e0000CC2AB60031000000ae9fEF";
/// The approvals list on wallets-auth.md names Neg Risk Adapter 0xd91E...; neg-risk merge and
/// redeem (trading/positions/manage.md) go through NegRiskCtfCollateralAdapter 0xadA2... (defined
/// below). Wallets set up on polymarket.com hold pUSD and Conditional Tokens approvals for BOTH
/// (read-only eth_call survey, 1 Dec 2026), so both are required and both are approved.
const WALLET_APPROVAL_RPC_CALL_TIMEOUT: Duration = Duration::from_secs(8);
/// Wait for one direct (EOA) approval transaction to be mined.
const WALLET_APPROVAL_EOA_RECEIPT_TIMEOUT: Duration = Duration::from_secs(180);
const POLYMARKET_PUSD_COLLATERAL_ADDRESS: &str = "0xC011a7E12a19f7B1f670d46F03B03f3342E82DFB";
/// Bridged USDC.e: the collateral of standard CTF positions and the only CollateralOnramp asset.
const POLYMARKET_USDCE_COLLATERAL_ADDRESS: &str = "0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174";
/// NegRiskCtfCollateralAdapter (docs.polymarket.com/trading/positions/manage): the relayer no
/// longer accepts calls to the retired Neg Risk Adapter 0xd91E80cF2E7be2e162c6513ceD06f1dD0dA35296.
const POLYMARKET_NEG_RISK_CTF_COLLATERAL_ADAPTER_ADDRESS: &str =
    "0xadA2005600Dec949baf300f4C6120000bDB6eAab";
/// Data API v1 retired on 2 Nov 2026 (HTTP 410); v2 reads send this user agent.
const DATA_API_USER_AGENT: &str = "api-client/1.0";
/// v2 `/v2/positions` field -> retired v1 `/positions` field still read by consumers.
const DATA_API_V2_POSITION_V1_ALIASES: &[(&str, &str)] = &[
    ("proxy_wallet", "proxyWallet"),
    ("token_id", "asset"),
    ("condition_id", "conditionId"),
    ("current_size", "size"),
    ("avg_price", "avgPrice"),
    ("entry_cost_usdc", "initialValue"),
    ("current_value", "currentValue"),
    ("current_price", "curPrice"),
    ("unrealized_pnl", "cashPnl"),
    ("percent_pnl", "percentPnl"),
    ("realized_pnl", "realizedPnl"),
    ("negative_risk", "negativeRisk"),
    ("event_id", "eventId"),
    ("event_slug", "eventSlug"),
    ("outcome_index", "outcomeIndex"),
    ("opposite_outcome", "oppositeOutcome"),
    ("opposite_token_id", "oppositeAsset"),
    ("end_date", "endDate"),
];
/// v2 `/v2/activity` field -> retired v1 `/activity` field still read by consumers.
const DATA_API_V2_ACTIVITY_V1_ALIASES: &[(&str, &str)] = &[
    ("proxy_wallet", "proxyWallet"),
    ("condition_id", "conditionId"),
    ("token_id", "asset"),
    ("usdc_size", "usdcSize"),
    ("transaction_hash", "transactionHash"),
    ("outcome_index", "outcomeIndex"),
    ("event_slug", "eventSlug"),
    ("profile_image", "profileImage"),
];
const USDC_BALANCE_CACHE_HIT_TTL_MS: i64 = 60_000;
const USDC_BALANCE_CACHE_FALLBACK_TTL_MS: i64 = 180_000;
const USDC_BALANCE_ALLOWANCE_UPDATE_TTL_MS: i64 = 30_000;
const USDC_BALANCE_ALLOWANCE_RL_BACKOFF_MS: i64 = 30_000;
const TICK_METADATA_RL_BACKOFF_BASE_MS: i64 = 1_000;
const TICK_METADATA_RL_BACKOFF_MAX_MS: i64 = 30_000;
const ACTIVE_MARKETS_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct RestOrderBookSnapshot {
    pub token_id: String,
    pub orderbook: OrderBook,
    pub source_ts_ms: Option<i64>,
    pub fetched_at_ms: i64,
    pub market: Option<String>,
    pub hash: Option<String>,
    pub tick_size: Option<Decimal>,
}

#[derive(Debug, Clone, Deserialize)]
struct RestOrderBookResponse {
    #[serde(default)]
    asset_id: Option<String>,
    #[serde(default)]
    market: Option<String>,
    #[serde(default)]
    timestamp: Option<Value>,
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    tick_size: Option<Decimal>,
    #[serde(default, rename = "tickSize")]
    tick_size_camel: Option<Decimal>,
    #[serde(default)]
    bids: Vec<OrderBookEntry>,
    #[serde(default)]
    asks: Vec<OrderBookEntry>,
}

fn parse_rest_orderbook_timestamp_ms(value: Option<&Value>) -> Option<i64> {
    let raw = match value? {
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|v| v.is_finite())
                .map(|v| v.round() as i64)
        })?,
        Value::String(text) => text.trim().parse::<f64>().ok()?.round() as i64,
        _ => return None,
    };
    if raw <= 0 {
        return None;
    }
    if raw >= 1_000_000_000_000_000 {
        Some(raw / 1_000)
    } else if raw >= 10_000_000_000 {
        Some(raw)
    } else if raw >= 1_000_000_000 {
        Some(raw.saturating_mul(1_000))
    } else {
        None
    }
}

fn active_markets_from_value(value: &Value) -> Result<Vec<Market>> {
    // A row refused by version/outcome-id validation is skipped (fail closed for that market
    // only); a row that does not deserialize still fails the page as before.
    fn parse_row(row: &Value, out: &mut Vec<Market>) -> Result<()> {
        match PolymarketApi::gamma_row_with_validated_ids(row.clone()) {
            Ok(row) => out.push(
                serde_json::from_value::<Market>(row)
                    .context("Failed to parse active market row")?,
            ),
            Err(error) => warn!(
                "Skipping Gamma market row slug={} (version/outcome ids rejected): {:#}",
                row.get("slug").and_then(Value::as_str).unwrap_or("?"),
                error
            ),
        }
        Ok(())
    }

    fn parse_events(events: &[Value]) -> Result<Vec<Market>> {
        let mut markets = Vec::new();
        for event_value in events {
            match event_value.get("markets") {
                None | Some(Value::Null) => {}
                Some(Value::Array(rows)) => {
                    for row in rows {
                        parse_row(row, &mut markets)?;
                    }
                }
                Some(_) => anyhow::bail!("Failed to parse active markets event row"),
            }
        }
        Ok(markets)
    }

    fn parse_markets(markets: &[Value]) -> Result<Vec<Market>> {
        let mut out = Vec::with_capacity(markets.len());
        for row in markets {
            parse_row(row, &mut out)?;
        }
        Ok(out)
    }

    if let Some(events) = value.get("events").and_then(Value::as_array) {
        return parse_events(events);
    }
    if let Some(markets) = value.get("markets").and_then(Value::as_array) {
        return parse_markets(markets);
    }
    if let Some(data) = value.get("data").and_then(Value::as_array) {
        if data.first().and_then(|row| row.get("markets")).is_some() {
            return parse_events(data);
        }
        return parse_markets(data);
    }
    if let Some(rows) = value.as_array() {
        if rows.first().and_then(|row| row.get("markets")).is_some() {
            return parse_events(rows);
        }
        return parse_markets(rows);
    }
    anyhow::bail!("active markets payload did not contain events, markets, data, or an array")
}

#[cfg(test)]
fn parse_active_markets_payload(bytes: &[u8]) -> Result<Vec<Market>> {
    let value: Value =
        serde_json::from_slice(bytes).context("Failed to parse active markets payload")?;
    active_markets_from_value(&value)
}

fn next_cursor_from_value(value: &Value) -> Option<String> {
    value
        .get("next_cursor")
        .or_else(|| value.get("nextCursor"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cursor| !cursor.is_empty() && *cursor != "null" && *cursor != "LTE=")
        .map(str::to_string)
}

pub struct ClobClientHandle {
    pub client: ClobClient<Authenticated<Normal>>,
    pub signer: PrivateKeySigner,
}

#[derive(Debug, Clone, Deserialize)]
struct ClobBalanceAllowanceCompatResponse {
    balance: Decimal,
    #[serde(default)]
    allowance: Option<Value>,
    #[serde(default)]
    allowances: HashMap<Address, String>,
}

impl ClobBalanceAllowanceCompatResponse {
    fn from_sdk_response(
        response: polymarket_client_sdk_v2::clob::types::response::BalanceAllowanceResponse,
    ) -> Self {
        Self {
            balance: response.balance,
            allowance: None,
            allowances: response.allowances,
        }
    }

    fn parse_allowance_value(value: &Value) -> Option<Decimal> {
        match value {
            Value::String(raw) => Self::parse_allowance_str(raw),
            Value::Number(raw) => Self::parse_allowance_str(&raw.to_string()),
            _ => None,
        }
    }

    fn parse_allowance_str(raw: &str) -> Option<Decimal> {
        match Decimal::from_str(raw) {
            Ok(value) => Some(value),
            Err(_) if raw.chars().all(|ch| ch.is_ascii_digit()) => Some(Decimal::MAX),
            Err(_) => None,
        }
    }

    fn effective_allowance_for_exchange(&self, exchange_address: Address) -> Decimal {
        if let Some(allowance) = self
            .allowance
            .as_ref()
            .and_then(Self::parse_allowance_value)
        {
            if allowance > Decimal::ZERO {
                return allowance;
            }
        }

        let mut allowance = self
            .allowances
            .get(&exchange_address)
            .and_then(|s| Self::parse_allowance_str(s))
            .unwrap_or(Decimal::ZERO);
        if allowance <= Decimal::ZERO {
            let max_reported_allowance = self
                .allowances
                .values()
                .filter_map(|raw| Self::parse_allowance_str(raw))
                .fold(
                    Decimal::ZERO,
                    |acc, value| {
                        if value > acc {
                            value
                        } else {
                            acc
                        }
                    },
                );
            if max_reported_allowance > allowance {
                allowance = max_reported_allowance;
            }
        }
        allowance
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ClobFeeModel {
    pub rate: f64,
    pub exponent: u32,
    pub taker_only: bool,
}

#[derive(Debug, Default)]
struct ClobAuthBackoffState {
    consecutive_failures: u32,
    retry_after_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct MmReadTelemetrySnapshot {
    pub proxy_attempts: u64,
    pub direct_attempts: u64,
    pub proxy_successes: u64,
    pub direct_successes: u64,
    pub proxy_429s: u64,
    pub direct_429s: u64,
    pub proxy_errors: u64,
    pub direct_errors: u64,
}

#[derive(Debug, Clone, Default)]
pub struct PlaceOrderTiming {
    pub total_api_ms: i64,
    pub attempts_used: u32,
    pub retry_count: u32,
    pub retry_policy: String,
    pub order_type_effective: String,
    pub get_client_ms: i64,
    pub prewarm_ms: i64,
    pub prewarm_cache_hit: bool,
    pub build_order_ms: i64,
    pub sign_ms: i64,
    pub build_sign_ms: i64,
    pub post_order_ms: i64,
    pub backoff_sleep_ms: i64,
    pub local_order_post_ms: i64,
    pub local_order_post_attempts: u32,
    pub order_attribution_mode: String,
    pub builder_code_configured: bool,
    pub signed_size: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct PlaceOrderHandleTiming {
    prewarm_ms: i64,
    prewarm_cache_hit: bool,
    build_order_ms: i64,
    sign_ms: i64,
    build_sign_ms: i64,
    post_order_ms: i64,
    local_order_post_ms: i64,
    local_order_post_attempts: u32,
    order_attribution_mode: String,
    builder_code_configured: bool,
    signed_size: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct PlaceOrderMetadataPolicy {
    require_cached_order_metadata: bool,
    allow_hot_metadata_prewarm: bool,
    skip_buy_collateral_preflight: bool,
}

impl PlaceOrderMetadataPolicy {
    fn cached_only() -> Self {
        Self {
            require_cached_order_metadata: true,
            allow_hot_metadata_prewarm: false,
            skip_buy_collateral_preflight: false,
        }
    }

    fn skip_buy_collateral_preflight(mut self) -> Self {
        self.skip_buy_collateral_preflight = true;
        self
    }
}

impl Default for PlaceOrderMetadataPolicy {
    fn default() -> Self {
        Self {
            require_cached_order_metadata: false,
            allow_hot_metadata_prewarm: true,
            skip_buy_collateral_preflight: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct LocalOrderPostStats {
    post_ms: i64,
    attempts: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrderSubmitLane {
    Default,
    Endgame,
}

#[derive(Debug, Clone)]
pub struct BatchPlaceOrderResult {
    pub response: Option<OrderResponse>,
    pub timing: PlaceOrderTiming,
    pub error: Option<String>,
}

#[derive(Debug)]
struct PreparedSignedOrder {
    signed_order: ClobSignedOrder,
    fallback_order_id: Option<String>,
    timing: PlaceOrderHandleTiming,
    effective_order_type: String,
    token_id: String,
    side: String,
    size: String,
    price: String,
}

#[derive(Debug, Clone, Copy)]
pub struct MarketConstraintSnapshot {
    pub accepting_orders: bool,
    pub active: bool,
    pub closed: bool,
    pub minimum_order_size: rust_decimal::Decimal,
    pub minimum_tick_size: rust_decimal::Decimal,
    pub min_size_shares: rust_decimal::Decimal,
}

#[derive(Debug, Clone)]
pub struct RedeemConditionRequest {
    pub condition_id: String,
    pub outcome_label: String,
}

#[derive(Debug, Clone)]
pub struct MergeConditionRequest {
    pub condition_id: String,
    pub pair_shares: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RewardsConfigEntry {
    #[serde(default, alias = "ratePerDay", alias = "rewardsDailyRate")]
    pub rate_per_day: Option<f64>,
    #[serde(default, alias = "startDate")]
    pub start_date: Option<String>,
    #[serde(default, alias = "endDate")]
    pub end_date: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RewardsMarketEntry {
    pub condition_id: String,
    pub market_slug: String,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub market_competitiveness: Option<f64>,
    #[serde(default)]
    pub rewards_max_spread: Option<f64>,
    #[serde(default)]
    pub rewards_min_size: Option<f64>,
    #[serde(default)]
    pub rewards_config: Vec<RewardsConfigEntry>,
    #[serde(default, alias = "sponsoredDailyRate")]
    pub sponsored_daily_rate: Option<f64>,
    #[serde(default, alias = "nativeDailyRate")]
    pub native_daily_rate: Option<f64>,
    #[serde(default, alias = "totalDailyRate")]
    pub total_daily_rate: Option<f64>,
    #[serde(default, alias = "sponsorsCount")]
    pub sponsors_count: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
struct RewardsMarketsApiResponse {
    #[serde(default)]
    data: Vec<RewardsMarketEntry>,
    #[serde(default, alias = "nextCursor")]
    next_cursor: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RewardsMarketsApiFetchReport {
    pub requested_pages: u32,
    pub attempted_pages: u32,
    pub successful_pages: u32,
    pub skipped_page_count: u32,
    pub partial_due_to_error: bool,
    pub attempts_exhausted: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoRedeemApprovalStatus {
    pub account: String,
    pub ctf_contract: String,
    pub operator: String,
    pub enabled: bool,
}

impl RewardsMarketEntry {
    pub fn reward_rate_hint(&self) -> f64 {
        self.rewards_config
            .iter()
            .filter_map(|entry| entry.rate_per_day)
            .filter(|v| v.is_finite() && *v > 0.0)
            .fold(0.0_f64, f64::max)
    }

    pub fn sponsored_daily_rate_hint(&self) -> f64 {
        self.sponsored_daily_rate
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0)
    }

    pub fn total_daily_rate_hint(&self) -> f64 {
        self.total_daily_rate
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or_else(|| {
                (self
                    .native_daily_rate
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(0.0)
                    + self.sponsored_daily_rate_hint())
                .max(self.reward_rate_hint())
            })
    }

    pub fn sponsored_reward_share(&self) -> Option<f64> {
        let sponsored = self.sponsored_daily_rate_hint();
        let total = self.total_daily_rate_hint();
        (sponsored > 0.0 && total > 0.0).then_some((sponsored / total).clamp(0.0, 1.0))
    }

    pub fn sponsored_reward_share_at_least(&self, min_share: f64) -> bool {
        let sponsors_positive = self
            .sponsors_count
            .filter(|v| v.is_finite() && *v > 0.0)
            .is_some()
            || self.sponsored_daily_rate_hint() > 0.0;
        sponsors_positive
            && self
                .sponsored_reward_share()
                .map(|share| share + 1e-9 >= min_share.clamp(0.0, 1.0))
                .unwrap_or(false)
    }
}

#[derive(Debug, Clone, Default)]
struct GammaRewardAccumulator {
    condition_id: String,
    market_slug: String,
    question: Option<String>,
    market_competitiveness: Option<f64>,
    rewards_max_spread: Option<f64>,
    rewards_min_size: Option<f64>,
    max_rate_per_day: f64,
}

/// One approval a trading wallet needs before it can trade; every one of `spenders` must hold it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletApprovalRequirement {
    /// Name reported in `missing` lists, e.g. "pUSD allowance: Polymarket V2 Exchange".
    pub name: &'static str,
    /// Short name of `token`, e.g. "pUSD", used in sent-approval logs.
    pub token_name: &'static str,
    /// The token contract that holds the approval (pUSD, Conditional Tokens, PositionManager).
    pub token: AlloyAddress,
    /// true: ERC-1155 `isApprovedForAll(wallet, spender)`; false: ERC-20
    /// `allowance(wallet, spender) > 0`.
    pub operator_approval: bool,
    /// (contract name, address) of each spender/operator.
    pub spenders: Vec<(&'static str, AlloyAddress)>,
}

/// One missing approval as a call on the token contract: ERC-20 `approve(spender, max)` or
/// ERC-1155 `setApprovalForAll(operator, true)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletApprovalCall {
    /// The `WalletApprovalRequirement::name` this call satisfies.
    pub requirement: &'static str,
    pub token_name: &'static str,
    pub token: AlloyAddress,
    pub spender_name: &'static str,
    pub spender: AlloyAddress,
    pub operator_approval: bool,
}

impl WalletApprovalCall {
    /// "pUSD -> Polymarket V2 Exchange", "Conditional Tokens -> NegRiskCtfCollateralAdapter", ...
    pub fn contract_label(&self) -> String {
        format!("{} -> {}", self.token_name, self.spender_name)
    }

    /// Hex calldata sent to `token`.
    pub fn call_data(&self) -> String {
        if self.operator_approval {
            PolymarketApi::encode_set_approval_for_all_call_data(self.spender, true)
        } else {
            PolymarketApi::encode_erc20_approve_call_data(self.spender, U256::MAX)
        }
    }
}

/// Result of the read-only wallet approval check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletApprovalStatus {
    /// The trading wallet that was checked (EIP-55).
    pub account: String,
    /// Names of the approvals that are missing; empty when the setup is complete.
    pub missing: Vec<String>,
    /// Each missing (token, spender) approval, in requirement order: what auto-approve sends.
    pub missing_calls: Vec<WalletApprovalCall>,
}

impl WalletApprovalStatus {
    pub fn complete(&self) -> bool {
        self.missing.is_empty() && self.missing_calls.is_empty()
    }
}

/// How the bot sends approvals for a wallet type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletApprovalRoute {
    /// Deposit Wallet (type 3): one signed relayer WALLET batch.
    RelayerWalletBatch,
    /// Proxy wallet (type 1): one relayer PROXY request.
    RelayerProxy,
    /// Safe wallet (type 2): one relayer SAFE (MultiSend) request.
    RelayerSafe,
    /// EOA (type 0): one direct transaction per approval, gas paid in POL by the signer.
    DirectEoa,
}

impl WalletApprovalRoute {
    /// Route for a `PolymarketApi::wallet_type_label`; None for an unknown wallet type.
    pub fn for_wallet_type(wallet_type: &str) -> Option<Self> {
        match wallet_type {
            "deposit" => Some(Self::RelayerWalletBatch),
            "proxy" => Some(Self::RelayerProxy),
            "safe" => Some(Self::RelayerSafe),
            "eoa" => Some(Self::DirectEoa),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RelayerWalletBatch => "relayer_wallet_batch",
            Self::RelayerProxy => "relayer_proxy",
            Self::RelayerSafe => "relayer_safe",
            Self::DirectEoa => "direct_eoa",
        }
    }

    /// Smart wallets submit through the Polymarket relayer, which needs the user's Relayer API
    /// key (RELAYER_API_KEY + RELAYER_API_KEY_ADDRESS).
    pub fn needs_relayer_key(self) -> bool {
        !matches!(self, Self::DirectEoa)
    }
}

/// What the startup wallet setup does with a completed approval check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalletSetupPlan {
    /// Every approval is in place: nothing is sent.
    Complete,
    /// EVPOLY_AUTO_APPROVE=false: report the missing approvals only.
    CheckOnly,
    /// A Proxy/Safe/Deposit wallet without a relayer key: report, send nothing.
    MissingRelayerKey,
    /// Unknown wallet type: report, send nothing.
    Unsupported,
    /// Send exactly these calls over `route`.
    Send {
        route: WalletApprovalRoute,
        calls: Vec<WalletApprovalCall>,
    },
}

/// Outcome of sending missing approvals.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WalletApprovalSendOutcome {
    Sent,
    /// EOA without enough POL for the approval gas; nothing was sent.
    InsufficientGas {
        balance_wei: U256,
        needed_wei: U256,
    },
}

#[derive(Debug, Clone)]
pub struct WalletRedeemablePosition {
    pub condition_id: String,
    pub token_id: String,
    pub shares: f64,
}

pub struct PolymarketApi {
    client: Client,
    mm_proxy_clients: Vec<Client>,
    mm_proxy_rr: AtomicUsize,
    mm_proxy_fallback_max: usize,
    http_read_semaphore: Arc<tokio::sync::Semaphore>,
    order_submit_semaphore: Arc<tokio::sync::Semaphore>,
    endgame_order_submit_semaphore: Arc<tokio::sync::Semaphore>,
    mm_read_proxy_attempts: AtomicU64,
    mm_read_direct_attempts: AtomicU64,
    mm_read_proxy_successes: AtomicU64,
    mm_read_direct_successes: AtomicU64,
    mm_read_proxy_429s: AtomicU64,
    mm_read_direct_429s: AtomicU64,
    mm_read_proxy_errors: AtomicU64,
    mm_read_direct_errors: AtomicU64,
    gamma_url: String,
    clob_url: String,
    private_key: Option<String>,
    // Proxy wallet configuration (for Polymarket proxy wallet)
    proxy_wallet_address: Option<String>,
    deposit_wallet_address: Option<String>,
    funder_wallet_address: Option<String>,
    signature_type: Option<u8>, // 0 = EOA, 1 = Proxy, 2 = GnosisSafe, 3 = Poly1271
    // Track if authentication was successful at startup
    authenticated: Arc<tokio::sync::Mutex<bool>>,
    cached_clob_client: Arc<tokio::sync::Mutex<Option<Arc<ClobClientHandle>>>>,
    clob_client_build_lock: Arc<tokio::sync::Mutex<()>>,
    clob_auth_backoff_state: Arc<tokio::sync::Mutex<ClobAuthBackoffState>>,
    cached_usdc_balance_allowance: Arc<tokio::sync::Mutex<Option<(Decimal, Decimal, i64)>>>,
    /// pUSD allowance the CLOB reported for Exchange V3 (Protocol V2 markets), written with
    /// `cached_usdc_balance_allowance`; `None` when the response had no Exchange V3 entry.
    cached_usdc_exchange_v3_allowance: Arc<tokio::sync::Mutex<Option<Decimal>>>,
    usdc_balance_allowance_fetch_lock: Arc<tokio::sync::Mutex<()>>,
    usdc_balance_allowance_retry_after_ms: Arc<tokio::sync::Mutex<i64>>,
    usdc_balance_allowance_update_lock: Arc<tokio::sync::Mutex<()>>,
    last_usdc_balance_allowance_update_ms: Arc<tokio::sync::Mutex<Option<i64>>>,
    prewarmed_order_metadata: Arc<tokio::sync::Mutex<HashSet<String>>>,
    prewarming_order_metadata: Arc<tokio::sync::Mutex<HashSet<String>>>,
    tick_metadata_retry_after_ms_by_token: Arc<tokio::sync::Mutex<HashMap<String, i64>>>,
    tick_metadata_rl_failures_by_token: Arc<tokio::sync::Mutex<HashMap<String, u32>>>,
    tick_metadata_retry_after_ms_global: Arc<tokio::sync::Mutex<i64>>,
    tick_metadata_rl_failures_global: Arc<tokio::sync::Mutex<u32>>,
    clob_fee_models_by_condition: Arc<tokio::sync::Mutex<HashMap<String, ClobFeeModel>>>,
    ws_state: Arc<tokio::sync::Mutex<Option<SharedPolymarketWsState>>>,
    ws_enabled: bool,
    ws_market_stale_ms: i64,
    ws_order_stale_ms: i64,
}

impl PolymarketApi {
    fn normalize_post_order_id(order_id: &str) -> Option<String> {
        let trimmed = order_id.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    /// EIP-712 domain of a V2-format order: the CTF Exchange V2 (or its neg-risk twin) with
    /// version "2", or Exchange V3 with version "3" for a Protocol V2 position ID. This is the same
    /// rule the vendored SDK signer applies for every signature type.
    fn order_v2_domain(neg_risk: bool, token_id: U256) -> Option<Eip712Domain> {
        let config = contract_config(POLYGON, neg_risk)?;
        let exchange = config.exchange_v2?;
        let mut domain = Eip712Domain {
            name: Some(Cow::Borrowed("Polymarket CTF Exchange")),
            version: Some(Cow::Borrowed("2")),
            chain_id: Some(U256::from(POLYGON)),
            verifying_contract: Some(exchange),
            ..Eip712Domain::default()
        };
        if is_v2_position_id(token_id) {
            domain.version = Some(Cow::Borrowed("3"));
            domain.verifying_contract = Some(EXCHANGE_V3);
        }
        Some(domain)
    }

    /// Local order hash used when a post response carries no orderID. `neg_risk` must be the
    /// flag the order was signed with, so the hash matches the signed domain.
    fn fallback_order_id_from_signed_order(
        signed_order: &ClobSignedOrder,
        neg_risk: bool,
    ) -> Option<String> {
        let order = signed_order.payload.as_v2()?;
        let domain = Self::order_v2_domain(neg_risk, order.tokenId)?;
        Some(format!("{:#x}", order.eip712_signing_hash(&domain)))
    }

    /// Outcome-token asset type for CLOB balance/allowance requests: `CONDITIONAL-V2` for a
    /// Polymarket Protocol V2 position ID, `CONDITIONAL` for a CTF token ID.
    fn conditional_asset_type(token_id: U256) -> AssetType {
        if is_v2_position_id(token_id) {
            AssetType::ConditionalV2
        } else {
            AssetType::Conditional
        }
    }

    fn posted_order_requires_order_id(effective_order_type: &str) -> bool {
        !matches!(
            effective_order_type.trim().to_ascii_uppercase().as_str(),
            "FAK" | "FOK" | "IOC"
        )
    }

    fn missing_post_order_id_error(
        context: &str,
        effective_order_type: &str,
        response_status: &str,
        token_id: &str,
        side: &str,
        size: &str,
    ) -> anyhow::Error {
        anyhow::anyhow!(
            "{} succeeded without orderID for resting order (type={}, status={}, token={}, side={}, size={})",
            context,
            effective_order_type,
            response_status,
            token_id,
            side,
            size
        )
    }

    fn estimate_limit_buy_total_cost_with_fees(
        requested_usdc: Decimal,
        price: Decimal,
        fee_rate: Decimal,
        fee_exponent: Decimal,
        builder_maker_fee_rate: Decimal,
    ) -> Result<Decimal> {
        if requested_usdc <= Decimal::ZERO {
            return Ok(Decimal::ZERO);
        }
        if price <= Decimal::ZERO {
            anyhow::bail!("BUY limit fee estimate requires positive price: {}", price);
        }

        let base = price * (Decimal::ONE - price);
        let base_f64: f64 = base.try_into().unwrap_or(0.0);
        let exp_f64: f64 = fee_exponent.try_into().unwrap_or(0.0);
        let platform_fee_rate =
            fee_rate * Decimal::try_from(base_f64.powf(exp_f64)).unwrap_or_default();
        let platform_fee = requested_usdc / price * platform_fee_rate;
        Ok(requested_usdc + platform_fee + requested_usdc * builder_maker_fee_rate)
    }

    async fn ensure_limit_buy_balance_covers_fee(
        &self,
        handle: &ClobClientHandle,
        token_id: U256,
        price: Decimal,
        requested_usdc: Decimal,
    ) -> Result<()> {
        if requested_usdc <= Decimal::ZERO {
            return Ok(());
        }
        let Some(balance) = self
            .fresh_cached_buy_collateral_balance_for_fee_sizing()
            .await
        else {
            log::debug!(
                "Skipping BUY limit fee reserve check without a fresh cached pUSD balance snapshot"
            );
            return Ok(());
        };
        let fee_probe_buffer = (requested_usdc * Decimal::new(20, 2)).max(Decimal::new(50, 2));
        if balance >= requested_usdc + fee_probe_buffer {
            return Ok(());
        }

        let market = handle
            .client
            .market_by_token(token_id)
            .await
            .context("Failed to resolve market for BUY limit fee sizing")?;
        let market_info = handle
            .client
            .clob_market_info(&market.condition_id.to_string())
            .await
            .context("Failed to resolve CLOB market fee details for BUY limit fee sizing")?;
        let fee = market_info.fee_details.unwrap_or_default();
        let builder_maker_fee_rate = match self.v2_builder_code()? {
            Some(code) if code != B256::ZERO => match handle.client.builder_fee_rate(code).await {
                Ok(rate) => {
                    Decimal::from(rate.builder_maker_fee_rate_bps) / Decimal::from(10_000_u32)
                }
                Err(e) => {
                    warn!(
                        "Failed to fetch builder maker fee rate for BUY limit fee sizing code={}; using default 0.2% builder maker fee: {}",
                        code, e
                    );
                    Decimal::new(2, 3)
                }
            },
            _ => Decimal::ZERO,
        };

        let min_order_size = market_info.min_order_size.max(Decimal::ZERO);
        if min_order_size > Decimal::ZERO && requested_usdc < min_order_size {
            anyhow::bail!(
                "BUY limit notional is below Polymarket minimum order size. requested_usdc={} minimum_order_size={} price={}",
                requested_usdc,
                min_order_size,
                price
            );
        }

        let required_total = Self::estimate_limit_buy_total_cost_with_fees(
            requested_usdc,
            price,
            fee.rate,
            Decimal::from(fee.exponent),
            builder_maker_fee_rate,
        )?;
        if balance < required_total {
            let fee_reserve = (required_total - requested_usdc).max(Decimal::ZERO);
            anyhow::bail!(
                "Available pUSD balance cannot cover BUY order plus fee reserve. requested_usdc={} available_pusd={} estimated_fee_reserve={} estimated_required_total={} minimum_order_size={} price={}",
                requested_usdc,
                balance,
                fee_reserve,
                required_total,
                min_order_size,
                price
            );
        }
        Ok(())
    }

    fn env_usize_clamped(key: &str, default: usize, min: usize, max: usize) -> usize {
        std::env::var(key)
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(default)
            .clamp(min, max)
    }

    fn env_u64_clamped(key: &str, default: u64, min: u64, max: u64) -> u64 {
        std::env::var(key)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(default)
            .clamp(min, max)
    }

    fn http_client_builder() -> reqwest::ClientBuilder {
        let idle_per_host =
            Self::env_usize_clamped("EVPOLY_HTTP_POOL_MAX_IDLE_PER_HOST", 6, 0, 128);
        let idle_timeout_sec =
            Self::env_u64_clamped("EVPOLY_HTTP_POOL_IDLE_TIMEOUT_SEC", 8, 1, 300);
        Client::builder()
            .timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(idle_per_host)
            .pool_idle_timeout(Duration::from_secs(idle_timeout_sec))
            .tcp_keepalive(Duration::from_secs(30))
    }

    pub fn new(
        gamma_url: String,
        clob_url: String,
        private_key: Option<String>,
        proxy_wallet_address: Option<String>,
        deposit_wallet_address: Option<String>,
        funder_wallet_address: Option<String>,
        signature_type: Option<u8>,
    ) -> Self {
        let client = Self::http_client_builder()
            .build()
            .expect("Failed to create HTTP client");
        let mm_proxy_clients = Self::build_mm_proxy_clients();
        let mm_proxy_fallback_max = std::env::var("EVPOLY_MM_PROXY_FALLBACK_MAX")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(2)
            .clamp(0, 8);
        let ws_enabled = Self::env_bool("EVPOLY_PM_WS_ENABLE", true);
        let ws_market_stale_ms = Self::env_i64("EVPOLY_PM_WS_MARKET_STALE_MS", 600).max(250);
        let ws_order_stale_ms = Self::env_i64("EVPOLY_PM_WS_ORDER_STALE_MS", 5_000).max(500);
        let normalized_proxy_wallet = Self::normalize_optional_address_string(proxy_wallet_address);
        let normalized_deposit_wallet =
            Self::normalize_optional_address_string(deposit_wallet_address);
        let normalized_funder_wallet =
            Self::normalize_optional_address_string(funder_wallet_address);
        Self {
            client,
            mm_proxy_clients,
            mm_proxy_rr: AtomicUsize::new(0),
            mm_proxy_fallback_max,
            http_read_semaphore: Arc::new(tokio::sync::Semaphore::new(Self::env_usize_clamped(
                "EVPOLY_HTTP_READ_CONCURRENCY",
                16,
                1,
                512,
            ))),
            order_submit_semaphore: Arc::new(tokio::sync::Semaphore::new(Self::env_usize_clamped(
                "EVPOLY_ORDER_SUBMIT_CONCURRENCY",
                16,
                1,
                128,
            ))),
            endgame_order_submit_semaphore: Arc::new(tokio::sync::Semaphore::new(
                Self::env_usize_clamped("EVPOLY_ENDGAME_SUBMIT_LANE_PERMITS", 1, 1, 16),
            )),
            mm_read_proxy_attempts: AtomicU64::new(0),
            mm_read_direct_attempts: AtomicU64::new(0),
            mm_read_proxy_successes: AtomicU64::new(0),
            mm_read_direct_successes: AtomicU64::new(0),
            mm_read_proxy_429s: AtomicU64::new(0),
            mm_read_direct_429s: AtomicU64::new(0),
            mm_read_proxy_errors: AtomicU64::new(0),
            mm_read_direct_errors: AtomicU64::new(0),
            gamma_url,
            clob_url,
            private_key,
            proxy_wallet_address: normalized_proxy_wallet,
            deposit_wallet_address: normalized_deposit_wallet,
            funder_wallet_address: normalized_funder_wallet,
            signature_type,
            authenticated: Arc::new(tokio::sync::Mutex::new(false)),
            cached_clob_client: Arc::new(tokio::sync::Mutex::new(None)),
            clob_client_build_lock: Arc::new(tokio::sync::Mutex::new(())),
            clob_auth_backoff_state: Arc::new(tokio::sync::Mutex::new(
                ClobAuthBackoffState::default(),
            )),
            cached_usdc_balance_allowance: Arc::new(tokio::sync::Mutex::new(None)),
            cached_usdc_exchange_v3_allowance: Arc::new(tokio::sync::Mutex::new(None)),
            usdc_balance_allowance_fetch_lock: Arc::new(tokio::sync::Mutex::new(())),
            usdc_balance_allowance_retry_after_ms: Arc::new(tokio::sync::Mutex::new(0)),
            usdc_balance_allowance_update_lock: Arc::new(tokio::sync::Mutex::new(())),
            last_usdc_balance_allowance_update_ms: Arc::new(tokio::sync::Mutex::new(None)),
            prewarmed_order_metadata: Arc::new(tokio::sync::Mutex::new(HashSet::new())),
            prewarming_order_metadata: Arc::new(tokio::sync::Mutex::new(HashSet::new())),
            tick_metadata_retry_after_ms_by_token: Arc::new(
                tokio::sync::Mutex::new(HashMap::new()),
            ),
            tick_metadata_rl_failures_by_token: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            tick_metadata_retry_after_ms_global: Arc::new(tokio::sync::Mutex::new(0)),
            tick_metadata_rl_failures_global: Arc::new(tokio::sync::Mutex::new(0)),
            clob_fee_models_by_condition: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            ws_state: Arc::new(tokio::sync::Mutex::new(None)),
            ws_enabled,
            ws_market_stale_ms,
            ws_order_stale_ms,
        }
    }

    fn build_mm_proxy_clients() -> Vec<Client> {
        let raw = std::env::var("POLY_MM_PROXIES")
            .ok()
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        if raw.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for proxy_url in raw
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .take(64)
        {
            match Proxy::all(proxy_url) {
                Ok(proxy) => match Self::http_client_builder().proxy(proxy).build() {
                    Ok(client) => out.push(client),
                    Err(e) => {
                        warn!(
                            "Ignoring invalid POLY_MM_PROXIES client ({}): {}",
                            proxy_url, e
                        );
                    }
                },
                Err(e) => {
                    warn!(
                        "Ignoring invalid POLY_MM_PROXIES entry ({}): {}",
                        proxy_url, e
                    );
                }
            }
        }
        out
    }

    fn mm_read_clients_order(&self) -> Vec<(&Client, bool)> {
        let fallback_count = self.mm_proxy_fallback_max.min(self.mm_proxy_clients.len());
        if fallback_count == 0 {
            return vec![(&self.client, false)];
        }
        let len = self.mm_proxy_clients.len();
        let start = self.mm_proxy_rr.fetch_add(1, Ordering::Relaxed) % len;
        // Direct first for speed; proxies are fallback for non-trading reads only.
        let mut clients = Vec::with_capacity(fallback_count + 1);
        clients.push((&self.client, false));
        for idx in 0..fallback_count {
            clients.push((&self.mm_proxy_clients[(start + idx) % len], true));
        }
        clients
    }

    async fn send_readonly_get_with_proxy_fallback<F>(
        &self,
        mut build_request: F,
    ) -> Result<reqwest::Response>
    where
        F: FnMut(&Client) -> reqwest::RequestBuilder,
    {
        let _read_permit = self
            .http_read_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("HTTP read concurrency limiter closed"))?;
        let read_timeout_ms = std::env::var("EVPOLY_MM_READ_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(2_500)
            .clamp(250, 15_000);
        let retry_base_ms = std::env::var("EVPOLY_MM_READ_RETRY_BASE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(120)
            .clamp(10, 5_000);
        let retry_jitter_ms = std::env::var("EVPOLY_MM_READ_RETRY_JITTER_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(100)
            .clamp(0, 5_000);

        let clients = self.mm_read_clients_order();
        let mut last_err: Option<anyhow::Error> = None;
        for (idx, (client, via_proxy)) in clients.iter().enumerate() {
            if *via_proxy {
                self.mm_read_proxy_attempts.fetch_add(1, Ordering::Relaxed);
            } else {
                self.mm_read_direct_attempts.fetch_add(1, Ordering::Relaxed);
            }
            let jitter_seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let retry_jitter = if retry_jitter_ms > 0 {
                jitter_seed.wrapping_add(idx as u64) % (retry_jitter_ms.saturating_add(1))
            } else {
                0
            };
            match build_request(client)
                .timeout(std::time::Duration::from_millis(read_timeout_ms))
                .send()
                .await
            {
                Ok(response) => {
                    if response.status().as_u16() == 429 && idx + 1 < clients.len() {
                        if *via_proxy {
                            self.mm_read_proxy_429s.fetch_add(1, Ordering::Relaxed);
                        } else {
                            self.mm_read_direct_429s.fetch_add(1, Ordering::Relaxed);
                        }
                        last_err = Some(anyhow::anyhow!("429 Too Many Requests"));
                        let sleep_ms = retry_base_ms.saturating_add(retry_jitter);
                        tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
                        continue;
                    }
                    if response.status().as_u16() == 429 {
                        if *via_proxy {
                            self.mm_read_proxy_429s.fetch_add(1, Ordering::Relaxed);
                        } else {
                            self.mm_read_direct_429s.fetch_add(1, Ordering::Relaxed);
                        }
                    } else if *via_proxy {
                        self.mm_read_proxy_successes.fetch_add(1, Ordering::Relaxed);
                    } else {
                        self.mm_read_direct_successes
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    return Ok(response);
                }
                Err(e) => {
                    if *via_proxy {
                        self.mm_read_proxy_errors.fetch_add(1, Ordering::Relaxed);
                    } else {
                        self.mm_read_direct_errors.fetch_add(1, Ordering::Relaxed);
                    }
                    last_err = Some(anyhow::anyhow!(e.to_string()));
                    if idx + 1 < clients.len() {
                        let sleep_ms = retry_base_ms.saturating_add(retry_jitter);
                        tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
                        continue;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("all read clients failed")))
    }

    pub fn mm_read_telemetry_snapshot(&self) -> MmReadTelemetrySnapshot {
        MmReadTelemetrySnapshot {
            proxy_attempts: self.mm_read_proxy_attempts.load(Ordering::Relaxed),
            direct_attempts: self.mm_read_direct_attempts.load(Ordering::Relaxed),
            proxy_successes: self.mm_read_proxy_successes.load(Ordering::Relaxed),
            direct_successes: self.mm_read_direct_successes.load(Ordering::Relaxed),
            proxy_429s: self.mm_read_proxy_429s.load(Ordering::Relaxed),
            direct_429s: self.mm_read_direct_429s.load(Ordering::Relaxed),
            proxy_errors: self.mm_read_proxy_errors.load(Ordering::Relaxed),
            direct_errors: self.mm_read_direct_errors.load(Ordering::Relaxed),
        }
    }

    fn env_nonempty(key: &str) -> Option<String> {
        std::env::var(key).ok().and_then(|v| {
            let trimmed = v.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        })
    }

    fn normalize_optional_address_string(value: Option<String>) -> Option<String> {
        value.and_then(|v| {
            let trimmed = v.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        })
    }

    fn env_bool(key: &str, default: bool) -> bool {
        std::env::var(key)
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .map(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
            .unwrap_or(default)
    }

    fn order_submit_verbose_logs() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| Self::env_bool("EVPOLY_ORDER_SUBMIT_VERBOSE_LOGS", false))
    }

    fn env_i64(key: &str, default: i64) -> i64 {
        std::env::var(key)
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(default)
    }

    fn data_api_base_url() -> String {
        std::env::var("EVPOLY_POLY_DATA_API_URL")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "https://data-api.polymarket.com".to_string())
    }

    fn market_constraints_retry_attempts() -> u32 {
        std::env::var("EVPOLY_MARKET_CONSTRAINTS_RETRY_ATTEMPTS")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(2)
            .clamp(1, 6)
    }

    fn market_constraints_retry_base_ms() -> u64 {
        std::env::var("EVPOLY_MARKET_CONSTRAINTS_RETRY_BASE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(120)
            .clamp(25, 5_000)
    }

    fn wallet_positions_retry_attempts() -> u32 {
        std::env::var("EVPOLY_WALLET_POSITIONS_RETRY_ATTEMPTS")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(3)
            .clamp(1, 6)
    }

    fn wallet_positions_retry_base_ms() -> u64 {
        std::env::var("EVPOLY_WALLET_POSITIONS_RETRY_BASE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(200)
            .clamp(25, 5_000)
    }

    fn parse_decimal_field(value: Option<&Value>) -> Option<rust_decimal::Decimal> {
        match value {
            Some(Value::Number(n)) => rust_decimal::Decimal::from_str(&n.to_string()).ok(),
            Some(Value::String(s)) => rust_decimal::Decimal::from_str(s.trim()).ok(),
            _ => None,
        }
    }

    fn relayer_api_key_primary_credentials(&self) -> Result<Option<(String, String)>> {
        let api_key = Self::env_nonempty("RELAYER_API_KEY");
        let api_key_address = Self::env_nonempty("RELAYER_API_KEY_ADDRESS");
        match (api_key, api_key_address) {
            (None, None) => Ok(None),
            (Some(_), None) | (None, Some(_)) => anyhow::bail!(
                "RELAYER_API_KEY and RELAYER_API_KEY_ADDRESS must both be set for relayer primary submit"
            ),
            (Some(key), Some(address_raw)) => {
                let parsed = Self::parse_hex_address(address_raw.as_str()).with_context(|| {
                    format!(
                        "invalid RELAYER_API_KEY_ADDRESS for relayer primary submit: {}",
                        address_raw
                    )
                })?;
                Ok(Some((key, format!("{:#x}", parsed))))
            }
        }
    }

    fn v2_builder_code(&self) -> Result<Option<B256>> {
        let raw = crate::builder_attribution::configured_builder_code();
        let code = B256::from_str(raw.trim())
            .with_context(|| format!("Invalid POLY_BUILDER_CODE: {}", raw))?;
        Ok(Some(code))
    }

    fn clob_client_config(&self) -> Result<ClobConfig> {
        if let Some(builder_code) = self.v2_builder_code()? {
            Ok(ClobConfig::builder().builder_code(builder_code).build())
        } else {
            Ok(ClobConfig::default())
        }
    }

    fn local_order_attribution(&self) -> Result<(String, bool)> {
        let builder_code_configured = self.v2_builder_code()?.is_some();
        let mode = if builder_code_configured {
            "local_v2_builder_code"
        } else {
            "none"
        };
        Ok((mode.to_string(), builder_code_configured))
    }

    fn parse_hex_address(address: &str) -> Result<AlloyAddress> {
        let clean = address.strip_prefix("0x").unwrap_or(address);
        let bytes = hex::decode(clean)
            .with_context(|| format!("Failed to decode hex address: {}", address))?;
        if bytes.len() != 20 {
            anyhow::bail!(
                "Invalid address length for {}: expected 20 bytes, got {}",
                address,
                bytes.len()
            );
        }
        Ok(AlloyAddress::from_slice(&bytes))
    }

    fn parse_u256_id(raw: &str, label: &str) -> Result<U256> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            anyhow::bail!("{} is empty", label);
        }
        U256::from_str(trimmed)
            .with_context(|| format!("Failed to parse {} as U256: {}", label, raw))
    }

    async fn invalidate_cached_usdc_balance_allowance(&self) {
        *self.cached_usdc_balance_allowance.lock().await = None;
        *self.cached_usdc_exchange_v3_allowance.lock().await = None;
    }

    /// pUSD allowance that gates a BUY of `token_id`: the Exchange V3 entry for a Protocol V2
    /// position ID when the CLOB reported one, otherwise the CTF exchange allowance.
    async fn buy_collateral_allowance_for_token(
        &self,
        token_id: U256,
        exchange_allowance: Decimal,
    ) -> Decimal {
        if !is_v2_position_id(token_id) {
            return exchange_allowance;
        }
        match *self.cached_usdc_exchange_v3_allowance.lock().await {
            Some(exchange_v3_allowance) => exchange_v3_allowance,
            None => {
                log::debug!(
                    "CLOB collateral response has no Exchange V3 allowance entry; using the reported exchange allowance for V2 token {}",
                    token_id
                );
                exchange_allowance
            }
        }
    }

    async fn set_usdc_balance_allowance_rate_limit_backoff(&self) -> i64 {
        let retry_after_ms = Utc::now().timestamp_millis() + USDC_BALANCE_ALLOWANCE_RL_BACKOFF_MS;
        *self.usdc_balance_allowance_retry_after_ms.lock().await = retry_after_ms;
        retry_after_ms
    }

    async fn clear_usdc_balance_allowance_rate_limit_backoff(&self) {
        *self.usdc_balance_allowance_retry_after_ms.lock().await = 0;
    }

    fn has_sufficient_buy_collateral_allowance(
        allowance_raw: Decimal,
        required_usdc_raw: Decimal,
    ) -> bool {
        allowance_raw >= required_usdc_raw
    }

    fn should_invalidate_collateral_cache_after_update_error(force: bool) -> bool {
        force
    }

    async fn update_balance_allowance_for_collateral(&self, force: bool) -> Result<()> {
        use polymarket_client_sdk_v2::clob::types::request::UpdateBalanceAllowanceRequest;

        let _update_guard = self.usdc_balance_allowance_update_lock.lock().await;
        let now_ms = Utc::now().timestamp_millis();
        if !force {
            let last_update = self.last_usdc_balance_allowance_update_ms.lock().await;
            if let Some(last_ms) = *last_update {
                if now_ms.saturating_sub(last_ms) <= USDC_BALANCE_ALLOWANCE_UPDATE_TTL_MS {
                    return Ok(());
                }
            }
        }

        let request = UpdateBalanceAllowanceRequest::builder()
            .asset_type(AssetType::Collateral)
            .build();
        let handle = self
            .get_or_create_clob_client()
            .await
            .context("Failed to authenticate for collateral update_balance_allowance")?;

        match handle
            .client
            .update_balance_allowance(request.clone())
            .await
        {
            Ok(_) => {
                *self.last_usdc_balance_allowance_update_ms.lock().await =
                    Some(Utc::now().timestamp_millis());
                self.invalidate_cached_usdc_balance_allowance().await;
                Ok(())
            }
            Err(first_err) => {
                let first_msg = first_err.to_string();
                let first_anyhow = anyhow::anyhow!(first_msg.clone());
                if Self::should_invalidate_auth_cache(&first_anyhow) {
                    warn!(
                        "Collateral update_balance_allowance auth failure: {}. Re-authenticating once.",
                        first_msg
                    );
                    self.invalidate_clob_client_cache().await;
                    let fresh_handle = self.get_or_create_clob_client().await.context(
                        "Failed to re-authenticate for collateral update_balance_allowance",
                    )?;
                    fresh_handle
                        .client
                        .update_balance_allowance(request)
                        .await
                        .with_context(|| {
                            format!(
                                "Failed to update collateral balance/allowance after auth refresh (first_error='{}')",
                                first_msg
                            )
                        })?;
                    *self.last_usdc_balance_allowance_update_ms.lock().await =
                        Some(Utc::now().timestamp_millis());
                    self.invalidate_cached_usdc_balance_allowance().await;
                    Ok(())
                } else {
                    if Self::should_invalidate_collateral_cache_after_update_error(force) {
                        self.invalidate_cached_usdc_balance_allowance().await;
                    }
                    Err(first_anyhow).context("Failed to update collateral balance/allowance cache")
                }
            }
        }
    }

    fn clob_l2_headers(
        handle: &ClobClientHandle,
        request: &reqwest::Request,
    ) -> Result<reqwest::header::HeaderMap> {
        let timestamp = Utc::now().timestamp();
        let credentials = handle.client.credentials();
        let secret = credentials.secret().expose_secret();
        let decoded_secret = URL_SAFE
            .decode(secret)
            .context("Failed to decode CLOB API secret for L2 signature")?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&decoded_secret)
            .context("Failed to initialize CLOB L2 HMAC signer")?;
        let body = request
            .body()
            .and_then(|body| body.as_bytes())
            .map(String::from_utf8_lossy)
            .map(|body| body.replace('\'', "\""))
            .unwrap_or_default();
        let message = format!(
            "{}{}{}{}",
            timestamp,
            request.method(),
            request.url().path(),
            body
        );
        mac.update(message.as_bytes());
        let signature = URL_SAFE.encode(mac.finalize().into_bytes());

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "POLY_ADDRESS",
            handle.client.address().to_checksum(None).parse()?,
        );
        headers.insert("POLY_API_KEY", credentials.key().to_string().parse()?);
        headers.insert(
            "POLY_PASSPHRASE",
            credentials.passphrase().expose_secret().parse()?,
        );
        headers.insert("POLY_SIGNATURE", signature.parse()?);
        headers.insert("POLY_TIMESTAMP", timestamp.to_string().parse()?);
        Ok(headers)
    }

    async fn fetch_clob_balance_allowance_compat(
        &self,
        handle: &ClobClientHandle,
        mut request: polymarket_client_sdk_v2::clob::types::request::BalanceAllowanceRequest,
    ) -> Result<ClobBalanceAllowanceCompatResponse> {
        let (_, signature_type) = self.resolve_clob_auth_config()?;
        if request.signature_type.is_none() {
            request.signature_type = signature_type;
        }
        let params = request.query_params(None);
        let url = format!(
            "{}/balance-allowance{}",
            self.clob_url.trim_end_matches('/'),
            params
        );
        let mut raw_request = self
            .client
            .request(reqwest::Method::GET, url)
            .build()
            .context("Failed to build CLOB balance-allowance request")?;
        *raw_request.headers_mut() = Self::clob_l2_headers(handle, &raw_request)?;

        let response = self
            .client
            .execute(raw_request)
            .await
            .context("Failed to send CLOB balance-allowance request")?;
        let status = response.status();
        let text = response
            .text()
            .await
            .context("Failed to read CLOB balance-allowance response")?;
        if !status.is_success() {
            anyhow::bail!("CLOB balance-allowance HTTP {}: {}", status, text);
        }
        serde_json::from_str::<ClobBalanceAllowanceCompatResponse>(&text)
            .with_context(|| format!("Failed to parse CLOB balance-allowance response: {}", text))
    }

    async fn get_collateral_balance_allowance_response(
        &self,
        handle: &ClobClientHandle,
        request: polymarket_client_sdk_v2::clob::types::request::BalanceAllowanceRequest,
    ) -> Result<ClobBalanceAllowanceCompatResponse> {
        if self.is_deposit_wallet_mode() {
            self.fetch_clob_balance_allowance_compat(handle, request)
                .await
        } else {
            handle
                .client
                .balance_allowance(request)
                .await
                .map(ClobBalanceAllowanceCompatResponse::from_sdk_response)
                .map_err(anyhow::Error::new)
        }
    }

    fn format_raw_usdc_for_display(value: Decimal) -> Decimal {
        value / Decimal::from(1_000_000u64)
    }

    async fn fresh_cached_buy_collateral_balance_for_fee_sizing(&self) -> Option<Decimal> {
        let now_ms = Utc::now().timestamp_millis();
        let cached_snapshot = self.cached_usdc_balance_allowance.lock().await.clone();
        let (balance, _, cached_ts_ms) = cached_snapshot?;
        if now_ms.saturating_sub(cached_ts_ms) <= USDC_BALANCE_CACHE_HIT_TTL_MS {
            Some(Self::format_raw_usdc_for_display(balance))
        } else {
            None
        }
    }

    async fn ensure_buy_collateral_ready(
        &self,
        required_usdc: Decimal,
        context_label: &str,
        token_id: U256,
    ) -> Result<()> {
        if required_usdc <= Decimal::ZERO {
            anyhow::bail!(
                "Invalid {} collateral requirement: {}",
                context_label,
                required_usdc
            );
        }

        let required_usdc_raw = required_usdc * Decimal::from(1_000_000u64);
        let (balance, allowance) = self
            .check_usdc_balance_allowance_inner(true)
            .await
            .with_context(|| format!("Failed to check pUSD collateral for {}", context_label))?;
        let allowance = self
            .buy_collateral_allowance_for_token(token_id, allowance)
            .await;

        if balance < required_usdc_raw {
            anyhow::bail!(
                "Insufficient pUSD balance for {}. Required: ${:.2}, available: ${:.2}",
                context_label,
                required_usdc,
                balance / Decimal::from(1_000_000u64)
            );
        }
        if Self::has_sufficient_buy_collateral_allowance(allowance, required_usdc_raw) {
            return Ok(());
        }

        if self.is_deposit_wallet_mode() {
            self.update_balance_allowance_for_collateral(true)
                .await
                .with_context(|| {
                    format!(
                        "Failed to sync pUSD collateral allowance before retry for {}",
                        context_label
                    )
                })?;
        }
        self.invalidate_cached_usdc_balance_allowance().await;
        let (balance_after, allowance_after) = self
            .check_usdc_balance_allowance_inner(true)
            .await
            .with_context(|| {
                format!(
                    "Failed to re-check pUSD collateral after allowance sync for {}",
                    context_label
                )
            })?;
        let allowance_after = self
            .buy_collateral_allowance_for_token(token_id, allowance_after)
            .await;
        if balance_after < required_usdc_raw {
            anyhow::bail!(
                "Insufficient pUSD balance for {} after sync. Required: ${:.2}, available: ${:.2}",
                context_label,
                required_usdc,
                balance_after / Decimal::from(1_000_000u64)
            );
        }
        if !Self::has_sufficient_buy_collateral_allowance(allowance_after, required_usdc_raw) {
            anyhow::bail!(
                "Insufficient pUSD allowance for {} after sync (exchange={}). Required: ${:.2}, allowance: ${:.2}. Finish the approval prompts on polymarket.com.",
                context_label,
                if is_v2_position_id(token_id) {
                    "Exchange V3"
                } else {
                    "CTF Exchange"
                },
                required_usdc,
                allowance_after / Decimal::from(1_000_000u64)
            );
        }
        Ok(())
    }

    async fn check_legacy_market_buy_collateral(&self, required_usdc: Decimal) -> Result<()> {
        let required_usdc_raw = required_usdc * Decimal::from(1_000_000u64);
        let (balance, allowance) = self
            .check_usdc_balance_allowance()
            .await
            .context("Failed to check pUSD collateral for market BUY order")?;
        if balance < required_usdc_raw {
            anyhow::bail!(
                "Insufficient pUSD balance for BUY order. Required: ${:.2}, available: ${:.2}",
                required_usdc,
                balance / Decimal::from(1_000_000u64)
            );
        }
        if allowance < required_usdc_raw {
            warn!(
                "pUSD allowance is below market BUY order amount; continuing for legacy signer mode. required_usdc={} allowance_usdc={}",
                required_usdc,
                allowance / Decimal::from(1_000_000u64)
            );
        }
        Ok(())
    }

    fn derive_proxy_wallet_address(
        owner: AlloyAddress,
        proxy_factory: AlloyAddress,
    ) -> Result<AlloyAddress> {
        // builder-relayer-client constant (POL chain).
        const PROXY_INIT_CODE_HASH: &str =
            "0xd21df8dc65880a8606f09fe0ce3df9b8869287ab0b058be05aa9e8af6330a00b";

        let init_hash = B256::from_str(
            PROXY_INIT_CODE_HASH
                .strip_prefix("0x")
                .unwrap_or(PROXY_INIT_CODE_HASH),
        )
        .context("Failed to parse PROXY_INIT_CODE_HASH")?;
        // JS SDK: keccak256(encodePacked(["address"], [owner]))
        let salt = keccak256(owner.as_slice());

        // CREATE2: keccak256(0xff ++ factory ++ salt ++ init_code_hash)[12:]
        let mut preimage = Vec::with_capacity(1 + 20 + 32 + 32);
        preimage.push(0xff);
        preimage.extend_from_slice(proxy_factory.as_slice());
        preimage.extend_from_slice(salt.as_slice());
        preimage.extend_from_slice(init_hash.as_slice());

        let create2_hash = keccak256(preimage);
        Ok(AlloyAddress::from_slice(&create2_hash.as_slice()[12..]))
    }

    fn build_proxy_struct_hash(
        from: AlloyAddress,
        to: AlloyAddress,
        data_hex: &str,
        gas_limit: u64,
        nonce: u64,
        relay_hub: AlloyAddress,
        relay: AlloyAddress,
    ) -> Result<B256> {
        // builder-relayer-client (proxy):
        // keccak256("rlx:" ++ from ++ to ++ data ++ txFee(32) ++ gasPrice(32) ++ gasLimit(32) ++ nonce(32) ++ relayHub ++ relay)
        let data = hex::decode(data_hex.strip_prefix("0x").unwrap_or(data_hex))
            .context("Failed to decode proxy data hex for struct hash")?;

        let mut payload = Vec::with_capacity(4 + 20 + 20 + data.len() + 32 * 4 + 20 + 20);
        payload.extend_from_slice(b"rlx:");
        payload.extend_from_slice(from.as_slice());
        payload.extend_from_slice(to.as_slice());
        payload.extend_from_slice(&data);
        payload.extend_from_slice(&U256::ZERO.to_be_bytes::<32>()); // txFee / relayerFee
        payload.extend_from_slice(&U256::ZERO.to_be_bytes::<32>()); // gasPrice
        payload.extend_from_slice(&U256::from(gas_limit).to_be_bytes::<32>());
        payload.extend_from_slice(&U256::from(nonce).to_be_bytes::<32>());
        payload.extend_from_slice(relay_hub.as_slice());
        payload.extend_from_slice(relay.as_slice());

        Ok(keccak256(payload))
    }

    fn polygon_rpc_http_urls() -> Vec<String> {
        let mut urls: Vec<String> = Vec::new();
        let mut push_unique = |url: String| {
            if !urls.iter().any(|v| v.eq_ignore_ascii_case(url.as_str())) {
                urls.push(url);
            }
        };

        if let Some(primary) = Self::env_nonempty("POLY_POLYGON_RPC_HTTP_URL") {
            push_unique(primary);
        }
        if let Some(fallback) = Self::env_nonempty("POLY_POLYGON_RPC_HTTP_FALLBACK_URL") {
            push_unique(fallback);
        }

        // Public Polygon RPC fallbacks validated for this runtime.
        // Keep env-configured URLs first, then use this pool as resilient backups.
        for fallback in [
            "https://polygon.publicnode.com",
            "https://polygon.drpc.org",
            "https://tenderly.rpc.polygon.community",
            "https://poly.api.pocket.network",
            "https://1rpc.io/matic",
            "https://polygon.api.onfinality.io/public",
        ] {
            push_unique(fallback.to_string());
        }
        urls
    }

    async fn estimate_proxy_relayer_gas_limit(
        &self,
        from: AlloyAddress,
        to: AlloyAddress,
        data_hex: &str,
    ) -> Result<u64> {
        let from_hex = format!("{:#x}", from);
        let to_hex = format!("{:#x}", to);
        let mut last_error: Option<anyhow::Error> = None;

        for rpc_url in Self::polygon_rpc_http_urls() {
            let estimate_req = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "eth_estimateGas",
                "params": [{
                    "from": from_hex,
                    "to": to_hex,
                    "value": "0x0",
                    "data": data_hex,
                }]
            });

            let resp = match self
                .client
                .post(rpc_url.as_str())
                .json(&estimate_req)
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(e) => {
                    last_error = Some(
                        anyhow::Error::new(e)
                            .context(format!("eth_estimateGas request failed via {}", rpc_url)),
                    );
                    continue;
                }
            };
            let status = resp.status();
            let text = match resp.text().await {
                Ok(text) => text,
                Err(e) => {
                    last_error = Some(anyhow::Error::new(e).context(format!(
                        "Failed to read eth_estimateGas response via {}",
                        rpc_url
                    )));
                    continue;
                }
            };
            if !status.is_success() {
                last_error = Some(anyhow::anyhow!(
                    "eth_estimateGas HTTP {} via {}: {}",
                    status,
                    rpc_url,
                    text
                ));
                continue;
            }
            let payload: serde_json::Value = match serde_json::from_str(text.as_str()) {
                Ok(payload) => payload,
                Err(e) => {
                    last_error = Some(anyhow::Error::new(e).context(format!(
                        "Failed to parse eth_estimateGas JSON via {}",
                        rpc_url
                    )));
                    continue;
                }
            };
            if let Some(err) = payload.get("error") {
                last_error = Some(anyhow::anyhow!(
                    "eth_estimateGas returned error via {}: {}",
                    rpc_url,
                    err
                ));
                continue;
            }
            let Some(raw_hex) = payload.get("result").and_then(|v| v.as_str()) else {
                last_error = Some(anyhow::anyhow!(
                    "eth_estimateGas missing result field via {}",
                    rpc_url
                ));
                continue;
            };
            let base_gas = match u64::from_str_radix(raw_hex.trim_start_matches("0x"), 16) {
                Ok(base_gas) => base_gas,
                Err(e) => {
                    last_error = Some(anyhow::Error::new(e).context(format!(
                        "Failed to parse eth_estimateGas result '{}' via {}",
                        raw_hex, rpc_url
                    )));
                    continue;
                }
            };
            // Keep the signed gas value realistic but with headroom.
            // Oversized gas values can trip RelayHub's gas-left precheck.
            let with_buffer = base_gas.saturating_mul(12).saturating_div(10);
            return Ok(with_buffer.clamp(120_000, 2_000_000));
        }

        Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!(
                "Failed to estimate proxy relayer gas: no usable Polygon RPC endpoints available"
            )
        }))
    }

    async fn build_proxy_relayer_request(
        &self,
        target_contract: AlloyAddress,
        call_data_hex: &str,
        metadata: &str,
    ) -> Result<serde_json::Value> {
        self.build_relayer_request_for_calls(
            vec![(target_contract, call_data_hex.to_string())],
            metadata,
        )
        .await
    }

    fn resolve_relayer_wallet_mode(&self) -> Result<&'static str> {
        match self.signature_type {
            Some(2) => Ok("SAFE"),
            Some(1) => Ok("PROXY"),
            Some(0) => anyhow::bail!(
                "Relayer redeem/merge is not supported when POLY_SIGNATURE_TYPE=0 (EOA). Use 1 (Proxy), 2 (Safe) or 3 (Deposit Wallet)."
            ),
            Some(3) => Ok("WALLET"),
            Some(other) => anyhow::bail!("Unsupported signature_type for relayer flow: {}", other),
            None => {
                if self.has_deposit_wallet_fields() {
                    anyhow::bail!(
                        "POLY_DEPOSIT_WALLET_ADDRESS/POLY_FUNDER_WALLET_ADDRESS require POLY_SIGNATURE_TYPE=3 and cannot use legacy relayer paths."
                    );
                }
                Ok("PROXY")
            }
        }
    }

    /// Wallet addresses are accepted in any hex case (explorers and wallets often show them in
    /// lowercase); the runtime always uses and prints the EIP-55 form.
    fn parse_configured_wallet_address(raw: &str, label: &str) -> Result<AlloyAddress> {
        AlloyAddress::from_str(raw.trim())
            .with_context(|| format!("Failed to parse {}: {}", label, raw))
    }

    fn configured_proxy_wallet_address(&self) -> Result<Option<AlloyAddress>> {
        if let Some(raw) = self
            .proxy_wallet_address
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Ok(Some(Self::parse_configured_wallet_address(
                raw,
                "POLY_PROXY_WALLET_ADDRESS",
            )?));
        }
        Ok(None)
    }

    /// Deposit wallet (signature type 3) funder: POLY_DEPOSIT_WALLET_ADDRESS, with
    /// POLY_FUNDER_WALLET_ADDRESS accepted as an alias. Both set to different wallets is refused.
    fn configured_deposit_funder_wallet_address(&self) -> Result<Option<AlloyAddress>> {
        let parse = |raw: Option<&str>, label: &str| -> Result<Option<AlloyAddress>> {
            match raw.map(str::trim).filter(|v| !v.is_empty()) {
                Some(raw) => Ok(Some(Self::parse_configured_wallet_address(raw, label)?)),
                None => Ok(None),
            }
        };
        let deposit = parse(
            self.deposit_wallet_address.as_deref(),
            "POLY_DEPOSIT_WALLET_ADDRESS",
        )?;
        let funder_alias = parse(
            self.funder_wallet_address.as_deref(),
            "POLY_FUNDER_WALLET_ADDRESS",
        )?;
        match (deposit, funder_alias) {
            (Some(deposit), Some(alias)) if deposit != alias => anyhow::bail!(
                "POLY_DEPOSIT_WALLET_ADDRESS ({}) and its alias POLY_FUNDER_WALLET_ADDRESS ({}) name different wallets; set one deposit wallet address",
                deposit,
                alias
            ),
            (Some(deposit), _) => Ok(Some(deposit)),
            (None, alias) => Ok(alias),
        }
    }

    fn has_deposit_wallet_fields(&self) -> bool {
        self.funder_wallet_address
            .as_deref()
            .map(str::trim)
            .is_some_and(|v| !v.is_empty())
            || self
                .deposit_wallet_address
                .as_deref()
                .map(str::trim)
                .is_some_and(|v| !v.is_empty())
    }

    fn is_deposit_wallet_mode(&self) -> bool {
        self.signature_type == Some(3) && self.has_deposit_wallet_fields()
    }

    pub fn supports_batch_order_posts(&self) -> bool {
        !self.is_deposit_wallet_mode()
    }

    fn require_no_deposit_wallet_fields_for_legacy_signature(&self) -> Result<()> {
        if self.has_deposit_wallet_fields() {
            anyhow::bail!(
                "POLY_DEPOSIT_WALLET_ADDRESS/POLY_FUNDER_WALLET_ADDRESS require POLY_SIGNATURE_TYPE=3"
            );
        }
        Ok(())
    }

    fn resolve_clob_auth_config(&self) -> Result<(Option<AlloyAddress>, Option<SignatureType>)> {
        let (funder, sig_type) = match self.signature_type {
            Some(0) => {
                self.require_no_deposit_wallet_fields_for_legacy_signature()?;
                if self.configured_proxy_wallet_address()?.is_some() {
                    anyhow::bail!(
                        "Invalid configuration: POLY_PROXY_WALLET_ADDRESS is set but POLY_SIGNATURE_TYPE=0 (EOA)"
                    );
                }
                (None, Some(SignatureType::Eoa))
            }
            Some(1) => {
                let funder = self.configured_proxy_wallet_address()?;
                if funder.is_none() {
                    anyhow::bail!("POLY_SIGNATURE_TYPE=1 requires POLY_PROXY_WALLET_ADDRESS");
                }
                (funder, Some(SignatureType::Proxy))
            }
            Some(2) => {
                let funder = self.configured_proxy_wallet_address()?;
                if funder.is_none() {
                    anyhow::bail!("POLY_SIGNATURE_TYPE=2 requires POLY_PROXY_WALLET_ADDRESS");
                }
                (funder, Some(SignatureType::GnosisSafe))
            }
            Some(3) => {
                let funder = self.configured_deposit_funder_wallet_address()?;
                if funder.is_none() {
                    anyhow::bail!(
                        "POLY_SIGNATURE_TYPE=3 requires POLY_DEPOSIT_WALLET_ADDRESS or POLY_FUNDER_WALLET_ADDRESS"
                    );
                }
                (funder, Some(SignatureType::Poly1271))
            }
            None => {
                if self.has_deposit_wallet_fields() {
                    anyhow::bail!(
                        "POLY_DEPOSIT_WALLET_ADDRESS/POLY_FUNDER_WALLET_ADDRESS require POLY_SIGNATURE_TYPE=3"
                    );
                }
                let funder = self.configured_proxy_wallet_address()?;
                if funder.is_some() {
                    (funder, Some(SignatureType::Proxy))
                } else {
                    (None, None)
                }
            }
            Some(n) => anyhow::bail!(
                "Invalid signature_type: {}. Must be 0 (EOA), 1 (Proxy), 2 (GnosisSafe), or 3 (Poly1271)",
                n
            ),
        };
        Ok((funder, sig_type))
    }

    fn resolve_safe_wallet_address(&self, owner: AlloyAddress) -> Result<AlloyAddress> {
        if let Some(configured) = self.configured_proxy_wallet_address()? {
            return Ok(configured);
        }
        let derived = derive_safe_wallet(owner, POLYGON).ok_or_else(|| {
            anyhow::anyhow!(
                "Failed to derive safe wallet address for owner {:#x} on chain {}",
                owner,
                POLYGON
            )
        })?;
        Ok(derived)
    }

    fn resolve_proxy_wallet_address(
        &self,
        owner: AlloyAddress,
        proxy_factory: AlloyAddress,
    ) -> Result<AlloyAddress> {
        if let Some(configured) = self.configured_proxy_wallet_address()? {
            return Ok(configured);
        }
        Self::derive_proxy_wallet_address(owner, proxy_factory)
    }

    /// The deposit wallet is always configured, never derived: wallets deployed before the
    /// 29 Jun 2026 beacon upgrade use an undocumented UUPS init code.
    fn resolve_deposit_wallet_address(&self) -> Result<AlloyAddress> {
        self.configured_deposit_funder_wallet_address()?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "POLY_SIGNATURE_TYPE=3 relayer actions require POLY_DEPOSIT_WALLET_ADDRESS (or POLY_FUNDER_WALLET_ADDRESS)"
                )
            })
    }

    fn parse_decimal_u256(raw: &str, label: &str) -> Result<U256> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            anyhow::bail!("{} is empty", label);
        }
        if trimmed.starts_with("0x") || trimmed.starts_with("0X") {
            U256::from_str(trimmed)
                .with_context(|| format!("Failed to parse {} as hex U256: {}", label, raw))
        } else {
            U256::from_str_radix(trimmed, 10)
                .with_context(|| format!("Failed to parse {} as decimal U256: {}", label, raw))
        }
    }

    fn pad_address_32(addr: AlloyAddress) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[12..].copy_from_slice(addr.as_slice());
        out
    }

    fn safe_domain_separator(chain_id: u64, verifying_contract: AlloyAddress) -> B256 {
        let domain_typehash =
            keccak256("EIP712Domain(uint256 chainId,address verifyingContract)".as_bytes());
        let mut payload = Vec::with_capacity(32 * 3);
        payload.extend_from_slice(domain_typehash.as_slice());
        payload.extend_from_slice(&U256::from(chain_id).to_be_bytes::<32>());
        payload.extend_from_slice(&Self::pad_address_32(verifying_contract));
        keccak256(payload)
    }

    fn safe_tx_struct_hash(
        to: AlloyAddress,
        data_hex: &str,
        operation: u8,
        nonce: U256,
    ) -> Result<B256> {
        let safe_tx_typehash = keccak256(
            "SafeTx(address to,uint256 value,bytes data,uint8 operation,uint256 safeTxGas,uint256 baseGas,uint256 gasPrice,address gasToken,address refundReceiver,uint256 nonce)"
                .as_bytes(),
        );
        let data = hex::decode(data_hex.strip_prefix("0x").unwrap_or(data_hex))
            .context("Failed to decode SAFE transaction call data")?;
        let data_hash = keccak256(data);
        let zero_address = AlloyAddress::ZERO;

        let mut payload = Vec::with_capacity(32 * 11);
        payload.extend_from_slice(safe_tx_typehash.as_slice());
        payload.extend_from_slice(&Self::pad_address_32(to));
        payload.extend_from_slice(&U256::ZERO.to_be_bytes::<32>()); // value
        payload.extend_from_slice(data_hash.as_slice()); // bytes data hashed
        payload.extend_from_slice(&U256::from(operation).to_be_bytes::<32>());
        payload.extend_from_slice(&U256::ZERO.to_be_bytes::<32>()); // safeTxGas
        payload.extend_from_slice(&U256::ZERO.to_be_bytes::<32>()); // baseGas
        payload.extend_from_slice(&U256::ZERO.to_be_bytes::<32>()); // gasPrice
        payload.extend_from_slice(&Self::pad_address_32(zero_address)); // gasToken
        payload.extend_from_slice(&Self::pad_address_32(zero_address)); // refundReceiver
        payload.extend_from_slice(&nonce.to_be_bytes::<32>());
        Ok(keccak256(payload))
    }

    fn safe_eip712_hash(chain_id: u64, safe_wallet: AlloyAddress, tx_struct_hash: B256) -> B256 {
        let domain_separator = Self::safe_domain_separator(chain_id, safe_wallet);
        let mut payload = Vec::with_capacity(2 + 32 + 32);
        payload.extend_from_slice(&[0x19, 0x01]);
        payload.extend_from_slice(domain_separator.as_slice());
        payload.extend_from_slice(tx_struct_hash.as_slice());
        keccak256(payload)
    }

    /// EIP-712 domain of a Polymarket Deposit Wallet batch: name "DepositWallet", version "1",
    /// verifyingContract = the deposit wallet itself.
    fn deposit_wallet_domain_separator(chain_id: u64, deposit_wallet: AlloyAddress) -> B256 {
        let domain_typehash = keccak256(
            "EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)"
                .as_bytes(),
        );
        let name_hash = keccak256("DepositWallet".as_bytes());
        let version_hash = keccak256("1".as_bytes());
        let mut payload = Vec::with_capacity(32 * 5);
        payload.extend_from_slice(domain_typehash.as_slice());
        payload.extend_from_slice(name_hash.as_slice());
        payload.extend_from_slice(version_hash.as_slice());
        payload.extend_from_slice(&U256::from(chain_id).to_be_bytes::<32>());
        payload.extend_from_slice(&Self::pad_address_32(deposit_wallet));
        keccak256(payload)
    }

    fn deposit_wallet_call_struct_hash(target: AlloyAddress, call_data_hex: &str) -> Result<B256> {
        let call_typehash = keccak256("Call(address target,uint256 value,bytes data)".as_bytes());
        let call_data = hex::decode(call_data_hex.strip_prefix("0x").unwrap_or(call_data_hex))
            .context("Failed to decode deposit wallet call data")?;
        let data_hash = keccak256(call_data);
        let mut payload = Vec::with_capacity(32 * 4);
        payload.extend_from_slice(call_typehash.as_slice());
        payload.extend_from_slice(&Self::pad_address_32(target));
        payload.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        payload.extend_from_slice(data_hash.as_slice());
        Ok(keccak256(payload))
    }

    fn deposit_wallet_batch_struct_hash(
        deposit_wallet: AlloyAddress,
        nonce: U256,
        deadline: U256,
        calls: &[(AlloyAddress, String)],
    ) -> Result<B256> {
        let batch_typehash = keccak256(
            "Batch(address wallet,uint256 nonce,uint256 deadline,Call[] calls)Call(address target,uint256 value,bytes data)"
                .as_bytes(),
        );
        let mut call_hashes = Vec::with_capacity(32 * calls.len());
        for (target, call_data_hex) in calls {
            call_hashes.extend_from_slice(
                Self::deposit_wallet_call_struct_hash(*target, call_data_hex.as_str())?.as_slice(),
            );
        }
        let calls_hash = keccak256(call_hashes);
        let mut payload = Vec::with_capacity(32 * 5);
        payload.extend_from_slice(batch_typehash.as_slice());
        payload.extend_from_slice(&Self::pad_address_32(deposit_wallet));
        payload.extend_from_slice(&nonce.to_be_bytes::<32>());
        payload.extend_from_slice(&deadline.to_be_bytes::<32>());
        payload.extend_from_slice(calls_hash.as_slice());
        Ok(keccak256(payload))
    }

    fn deposit_wallet_batch_eip712_hash(
        chain_id: u64,
        deposit_wallet: AlloyAddress,
        batch_struct_hash: B256,
    ) -> B256 {
        let domain_separator = Self::deposit_wallet_domain_separator(chain_id, deposit_wallet);
        let mut payload = Vec::with_capacity(2 + 32 + 32);
        payload.extend_from_slice(&[0x19, 0x01]);
        payload.extend_from_slice(domain_separator.as_slice());
        payload.extend_from_slice(batch_struct_hash.as_slice());
        keccak256(payload)
    }

    fn pack_safe_signature_for_relayer(signature_hex: &str) -> Result<String> {
        let bytes = hex::decode(signature_hex.strip_prefix("0x").unwrap_or(signature_hex))
            .context("Failed to decode SAFE signature hex")?;
        if bytes.len() != 65 {
            anyhow::bail!(
                "Invalid SAFE signature length: expected 65 bytes, got {}",
                bytes.len()
            );
        }
        let mut packed = bytes;
        let v = packed[64];
        packed[64] = match v {
            0 | 1 => v + 31,
            27 | 28 => v + 4,
            _ => anyhow::bail!("Invalid SAFE signature recovery id: {}", v),
        };
        Ok(format!("0x{}", hex::encode(packed)))
    }

    fn encode_safe_multisend_call(
        &self,
        calls: &[(AlloyAddress, String)],
    ) -> Result<(AlloyAddress, String, u8)> {
        const SAFE_MULTISEND: &str = "0xA238CBeb142c10Ef7Ad8442C6D1f9E89e07e7761";
        if calls.is_empty() {
            anyhow::bail!("SAFE multisend requires at least one call");
        }
        if calls.len() == 1 {
            return Ok((calls[0].0, calls[0].1.clone(), 0));
        }

        let mut transactions = Vec::new();
        for (target, call_data_hex) in calls {
            let call_data = hex::decode(call_data_hex.strip_prefix("0x").unwrap_or(call_data_hex))
                .context("Failed to decode SAFE inner call data")?;
            transactions.push(0u8); // OperationType.Call
            transactions.extend_from_slice(target.as_slice()); // address (20 bytes)
            transactions.extend_from_slice(&U256::ZERO.to_be_bytes::<32>()); // value
            transactions.extend_from_slice(&U256::from(call_data.len()).to_be_bytes::<32>());
            transactions.extend_from_slice(&call_data);
        }

        let selector = Self::function_selector("multiSend(bytes)");
        let mut payload = Vec::new();
        payload.extend_from_slice(&selector);
        payload.extend_from_slice(&U256::from(32).to_be_bytes::<32>()); // offset
        payload.extend_from_slice(&U256::from(transactions.len()).to_be_bytes::<32>()); // bytes length
        payload.extend_from_slice(&transactions);
        while payload.len() % 32 != 0 {
            payload.push(0);
        }

        let multisend = Self::parse_hex_address(SAFE_MULTISEND)?;
        Ok((multisend, format!("0x{}", hex::encode(payload)), 1))
    }

    async fn fetch_relayer_nonce(&self, address: &str, signer_type: &str) -> Result<String> {
        const RELAYER_NONCE_URL: &str = "https://relayer-v2.polymarket.com/nonce";
        let resp = self
            .client
            .get(RELAYER_NONCE_URL)
            .query(&[("address", address), ("type", signer_type)])
            .send()
            .await
            .context("Failed to request relayer nonce")?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .context("Failed to read relayer nonce response")?;
        if !status.is_success() {
            anyhow::bail!("Relayer nonce request failed (status {}): {}", status, text);
        }
        let payload: serde_json::Value =
            serde_json::from_str(text.as_str()).context("Failed to parse relayer nonce JSON")?;
        payload
            .get("nonce")
            .and_then(|v| {
                v.as_str()
                    .map(|s| s.to_string())
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            })
            .ok_or_else(|| anyhow::anyhow!("Relayer nonce response missing nonce: {}", payload))
    }

    fn relayer_nonce_from_payload(payload: &serde_json::Value) -> Option<String> {
        payload.get("nonce").and_then(|v| {
            v.as_str()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
    }

    /// WALLET nonce for the signer. Uses the documented endpoint
    /// (`GET /v1/account/transactions/params?address=<signer>&type=WALLET`, authenticated with
    /// the user's Relayer API key) and falls back to `GET /nonce?address=<signer>&type=WALLET`,
    /// the endpoint the official TS relayer client uses.
    async fn fetch_relayer_wallet_nonce_at(
        &self,
        relayer_base_url: &str,
        signer_address: &str,
        relayer_api_key: &str,
        relayer_api_key_address: &str,
    ) -> Result<String> {
        let base = relayer_base_url.trim_end_matches('/');
        let documented_url = format!("{}/v1/account/transactions/params", base);
        let documented: Result<String> = async {
            let resp = self
                .client
                .get(documented_url.as_str())
                .query(&[("address", signer_address), ("type", "WALLET")])
                .header("RELAYER_API_KEY", relayer_api_key)
                .header("RELAYER_API_KEY_ADDRESS", relayer_api_key_address)
                .header("Accept", "application/json")
                .send()
                .await
                .context("Failed to request relayer WALLET params")?;
            let status = resp.status();
            let text = resp
                .text()
                .await
                .context("Failed to read relayer WALLET params response")?;
            if !status.is_success() {
                anyhow::bail!(
                    "Relayer WALLET params request failed (status {}): {}",
                    status,
                    text.chars().take(200).collect::<String>()
                );
            }
            let payload: serde_json::Value = serde_json::from_str(text.as_str())
                .context("Failed to parse relayer WALLET params JSON")?;
            Self::relayer_nonce_from_payload(&payload).ok_or_else(|| {
                anyhow::anyhow!("Relayer WALLET params response missing nonce: {}", payload)
            })
        }
        .await;
        match documented {
            Ok(nonce) => Ok(nonce),
            Err(documented_err) => {
                warn!(
                    "Relayer WALLET nonce via {} failed ({}); falling back to /nonce",
                    documented_url, documented_err
                );
                let fallback_url = format!("{}/nonce", base);
                let resp = self
                    .client
                    .get(fallback_url.as_str())
                    .query(&[("address", signer_address), ("type", "WALLET")])
                    .send()
                    .await
                    .context("Failed to request relayer nonce")?;
                let status = resp.status();
                let text = resp
                    .text()
                    .await
                    .context("Failed to read relayer nonce response")?;
                if !status.is_success() {
                    anyhow::bail!(
                        "Relayer WALLET nonce failed on both endpoints: {}; /nonce status {}: {}",
                        documented_err,
                        status,
                        text.chars().take(200).collect::<String>()
                    );
                }
                let payload: serde_json::Value = serde_json::from_str(text.as_str())
                    .context("Failed to parse relayer nonce JSON")?;
                Self::relayer_nonce_from_payload(&payload).ok_or_else(|| {
                    anyhow::anyhow!("Relayer nonce response missing nonce: {}", payload)
                })
            }
        }
    }

    async fn build_safe_relayer_request_for_calls(
        &self,
        calls: Vec<(AlloyAddress, String)>,
        metadata: &str,
    ) -> Result<serde_json::Value> {
        let private_key = self
            .private_key
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Private key required to build SAFE relayer request"))?;
        let signer = PrivateKeySigner::from_str(private_key)
            .context("Failed to parse private key for SAFE relayer signing")?;
        let from = signer.address();
        let from_hex = format!("{:#x}", from);
        let safe_wallet = self.resolve_safe_wallet_address(from)?;
        let (safe_to, safe_data_hex, safe_operation) = self.encode_safe_multisend_call(&calls)?;
        let nonce_str = self.fetch_relayer_nonce(from_hex.as_str(), "SAFE").await?;
        let nonce_u256 = Self::parse_decimal_u256(nonce_str.as_str(), "relayer safe nonce")?;

        let tx_struct_hash =
            Self::safe_tx_struct_hash(safe_to, safe_data_hex.as_str(), safe_operation, nonce_u256)?;
        let safe_eip712_hash = Self::safe_eip712_hash(POLYGON, safe_wallet, tx_struct_hash);
        let sig = signer
            .sign_message(safe_eip712_hash.as_slice())
            .await
            .context("Failed to sign SAFE relayer struct hash")?;
        let packed_sig = Self::pack_safe_signature_for_relayer(sig.to_string().as_str())?;

        Ok(serde_json::json!({
            "from": from_hex,
            "to": format!("{:#x}", safe_to),
            "proxyWallet": format!("{:#x}", safe_wallet),
            "data": safe_data_hex,
            "nonce": nonce_str,
            "signature": packed_sig,
            "signatureParams": {
                "gasPrice": "0",
                "operation": safe_operation.to_string(),
                "safeTxnGas": "0",
                "baseGas": "0",
                "gasToken": format!("{:#x}", AlloyAddress::ZERO),
                "refundReceiver": format!("{:#x}", AlloyAddress::ZERO),
            },
            "type": "SAFE",
            "metadata": metadata
        }))
    }

    async fn build_proxy_relayer_request_for_calls(
        &self,
        calls: Vec<(AlloyAddress, String)>,
        metadata: &str,
    ) -> Result<serde_json::Value> {
        // POL chain config from builder-relayer-client.
        const RELAYER_PAYLOAD_URL: &str = "https://relayer-v2.polymarket.com/relay-payload";
        const PROXY_FACTORY: &str = "0xaB45c5A4B0c941a2F231C04C3f49182e1A254052";
        const RELAY_HUB: &str = "0xD216153c06E857cD7f72665E0aF1d7D82172F494";
        const FALLBACK_GAS_LIMIT: u64 = 500_000;
        if calls.is_empty() {
            anyhow::bail!("Proxy relayer request requires at least one call");
        }

        let private_key = self.private_key.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Private key required to build PROXY relayer request")
        })?;
        let signer = PrivateKeySigner::from_str(private_key)
            .context("Failed to parse private key for PROXY relayer signing")?;
        let from = signer.address();
        let from_hex = format!("{:#x}", from);

        let proxy_factory = Self::parse_hex_address(PROXY_FACTORY)?;
        let relay_hub = Self::parse_hex_address(RELAY_HUB)?;
        let proxy_wallet = self.resolve_proxy_wallet_address(from, proxy_factory)?;

        let mut proxy_calls: Vec<ProxyCall> = Vec::with_capacity(calls.len());
        for (target_contract, call_data_hex) in calls {
            let call_data_bytes = hex::decode(
                call_data_hex
                    .strip_prefix("0x")
                    .unwrap_or(call_data_hex.as_str()),
            )
            .context("Failed to decode target call data")?;
            proxy_calls.push(ProxyCall {
                typeCode: 1u8,
                to: target_contract,
                value: U256::ZERO,
                data: call_data_bytes.into(),
            });
        }

        // Encode ProxyFactory.proxy([Call]) where Call = (typeCode=1, to, value=0, data).
        let proxy_data = IProxyWalletFactory::proxyCall { calls: proxy_calls }.abi_encode();
        let proxy_data_hex = format!("0x{}", hex::encode(proxy_data));
        let estimated_gas_limit = match self
            .estimate_proxy_relayer_gas_limit(from, proxy_factory, proxy_data_hex.as_str())
            .await
        {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    "Proxy relayer gas estimation failed; falling back to {} gas: {}",
                    FALLBACK_GAS_LIMIT, e
                );
                FALLBACK_GAS_LIMIT
            }
        };

        let relay_payload_resp = self
            .client
            .get(RELAYER_PAYLOAD_URL)
            .query(&[("address", from_hex.as_str()), ("type", "PROXY")])
            .send()
            .await
            .context("Failed to request relayer payload")?;
        let relay_payload_status = relay_payload_resp.status();
        let relay_payload_text = relay_payload_resp
            .text()
            .await
            .context("Failed to read relayer payload response")?;
        if !relay_payload_status.is_success() {
            anyhow::bail!(
                "Relayer payload request failed (status {}): {}",
                relay_payload_status,
                relay_payload_text
            );
        }

        let relay_payload: serde_json::Value = serde_json::from_str(&relay_payload_text)
            .context("Failed to parse relayer payload JSON")?;
        let relay_address_str = relay_payload
            .get("address")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Relayer payload missing address"))?;
        let relay_nonce = relay_payload
            .get("nonce")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
            .ok_or_else(|| anyhow::anyhow!("Relayer payload missing/invalid nonce"))?;
        let relay_address = Self::parse_hex_address(relay_address_str)?;

        let struct_hash = Self::build_proxy_struct_hash(
            from,
            proxy_factory,
            proxy_data_hex.as_str(),
            estimated_gas_limit,
            relay_nonce,
            relay_hub,
            relay_address,
        )?;
        // Match polymarket builder-relayer-client behavior:
        // signMessage(bytes32 structHash), i.e. EIP-191 prefixed personal_sign over bytes.
        let signature = signer
            .sign_message(struct_hash.as_slice())
            .await
            .context("Failed to sign proxy relayer struct hash")?;

        Ok(serde_json::json!({
            "from": from_hex,
            "to": format!("{:#x}", proxy_factory),
            "proxyWallet": format!("{:#x}", proxy_wallet),
            "data": proxy_data_hex,
            "nonce": relay_nonce.to_string(),
            "signature": signature.to_string(),
            "signatureParams": {
                "gasPrice": "0",
                "relayerFee": "0",
                "gasLimit": estimated_gas_limit.to_string(),
                "relayHub": format!("{:#x}", relay_hub),
                "relay": format!("{:#x}", relay_address)
            },
            "type": "PROXY",
            "metadata": metadata
        }))
    }

    /// Signs a Deposit Wallet `Batch` (EIP-712 digest, no EIP-191 prefix) and builds the
    /// relayer `WALLET` submit body. Pure apart from signing so it can be checked against vectors.
    async fn deposit_wallet_relayer_request_body(
        signer: &PrivateKeySigner,
        deposit_wallet: AlloyAddress,
        nonce_str: &str,
        deadline_secs: u64,
        calls: Vec<(AlloyAddress, String)>,
        metadata: &str,
    ) -> Result<serde_json::Value> {
        const DEPOSIT_WALLET_FACTORY: &str = "0x00000000000Fb5C9ADea0298D729A0CB3823Cc07";
        if calls.is_empty() {
            anyhow::bail!("Deposit wallet relayer request requires at least one call");
        }
        let factory = Self::parse_hex_address(DEPOSIT_WALLET_FACTORY)?;
        let nonce_u256 = Self::parse_decimal_u256(nonce_str, "relayer wallet nonce")?;
        let batch_struct_hash = Self::deposit_wallet_batch_struct_hash(
            deposit_wallet,
            nonce_u256,
            U256::from(deadline_secs),
            &calls,
        )?;
        let digest =
            Self::deposit_wallet_batch_eip712_hash(POLYGON, deposit_wallet, batch_struct_hash);
        let signature = signer
            .sign_hash(&digest)
            .await
            .context("Failed to sign deposit wallet relayer batch hash")?;
        let wallet_calls: Vec<serde_json::Value> = calls
            .into_iter()
            .map(|(target, call_data_hex)| {
                serde_json::json!({
                    "target": format!("{:#x}", target),
                    "value": "0",
                    "data": call_data_hex,
                })
            })
            .collect();
        Ok(serde_json::json!({
            "type": "WALLET",
            "from": format!("{:#x}", signer.address()),
            "to": format!("{:#x}", factory),
            "nonce": nonce_str.trim(),
            "signature": signature.to_string(),
            "depositWalletParams": {
                "depositWallet": format!("{:#x}", deposit_wallet),
                "deadline": deadline_secs.to_string(),
                "calls": wallet_calls,
            },
            "metadata": metadata
        }))
    }

    async fn build_deposit_wallet_relayer_request_for_calls(
        &self,
        calls: Vec<(AlloyAddress, String)>,
        metadata: &str,
    ) -> Result<serde_json::Value> {
        const RELAYER_BASE_URL: &str = "https://relayer-v2.polymarket.com";
        const WALLET_BATCH_DEADLINE_SECS: u64 = 600;
        if calls.is_empty() {
            anyhow::bail!("Deposit wallet relayer request requires at least one call");
        }
        // Fail before any nonce read or signature when the gasless path cannot be submitted.
        let (relayer_api_key, relayer_api_key_address) =
            self.relayer_api_key_primary_credentials()?.ok_or_else(|| {
                anyhow::anyhow!(
                    "Deposit wallet on-chain actions (redeem/merge/wrap) need your Polymarket Relayer API key: set RELAYER_API_KEY and RELAYER_API_KEY_ADDRESS (polymarket.com > Settings > API Keys)"
                )
            })?;
        let private_key = self.private_key.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Private key required to build deposit wallet relayer request")
        })?;
        let signer = PrivateKeySigner::from_str(private_key)
            .context("Failed to parse private key for deposit wallet relayer signing")?;
        let from_hex = format!("{:#x}", signer.address());
        if !relayer_api_key_address.eq_ignore_ascii_case(from_hex.as_str()) {
            warn!(
                "RELAYER_API_KEY_ADDRESS {} differs from the signer {}; Polymarket expects the deposit wallet owner's address",
                relayer_api_key_address, from_hex
            );
        }
        let deposit_wallet = self.resolve_deposit_wallet_address()?;
        if deposit_wallet == signer.address() {
            anyhow::bail!(
                "POLY_DEPOSIT_WALLET_ADDRESS equals the signer address; set it to the deposit wallet shown on polymarket.com"
            );
        }
        let nonce_str = self
            .fetch_relayer_wallet_nonce_at(
                RELAYER_BASE_URL,
                from_hex.as_str(),
                relayer_api_key.as_str(),
                relayer_api_key_address.as_str(),
            )
            .await?;
        let deadline_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .context("system clock before unix epoch")?
            .as_secs()
            .saturating_add(WALLET_BATCH_DEADLINE_SECS);
        Self::deposit_wallet_relayer_request_body(
            &signer,
            deposit_wallet,
            nonce_str.as_str(),
            deadline_secs,
            calls,
            metadata,
        )
        .await
    }

    async fn build_relayer_request_for_calls(
        &self,
        calls: Vec<(AlloyAddress, String)>,
        metadata: &str,
    ) -> Result<serde_json::Value> {
        match self.resolve_relayer_wallet_mode()? {
            "WALLET" => {
                self.build_deposit_wallet_relayer_request_for_calls(calls, metadata)
                    .await
            }
            "SAFE" => {
                self.build_safe_relayer_request_for_calls(calls, metadata)
                    .await
            }
            _ => {
                self.build_proxy_relayer_request_for_calls(calls, metadata)
                    .await
            }
        }
    }

    /// Authenticate with Polymarket CLOB API at startup
    /// This verifies credentials (private_key + API credentials)
    /// Equivalent to JavaScript: new ClobClient(HOST, CHAIN_ID, signer, apiCreds, signatureType, funderAddress)
    pub async fn authenticate(&self) -> Result<()> {
        let _handle = self.get_or_create_clob_client().await?;
        *self.authenticated.lock().await = true;

        eprintln!("✅ Successfully authenticated with Polymarket CLOB API");
        eprintln!("   ✓ Private key: Valid");
        eprintln!("   ✓ API credentials: Valid");
        if self.signature_type == Some(3) {
            eprintln!("   Deposit wallet: {}", self.trading_account_address()?);
        } else if let Some(proxy_addr) = &self.proxy_wallet_address {
            eprintln!("   ✓ Proxy wallet: {}", proxy_addr);
        } else {
            eprintln!("   ✓ Trading account: EOA (private key account)");
        }
        let (attribution_mode, _) = self.local_order_attribution()?;
        eprintln!("   ✓ Order attribution: {}", attribution_mode);
        Ok(())
    }

    fn is_auth_error(error: &anyhow::Error) -> bool {
        let msg = error.to_string().to_ascii_lowercase();
        msg.contains("401")
            || msg.contains("403")
            || msg.contains("unauthorized")
            || msg.contains("forbidden")
    }

    // Keep cache invalidation strict so transient/WAF 403s don't trigger auth-rebuild storms.
    fn should_invalidate_auth_cache(error: &anyhow::Error) -> bool {
        let msg = error.to_string().to_ascii_lowercase();
        msg.contains("401")
            || msg.contains("unauthorized")
            || msg.contains("invalid api")
            || msg.contains("api key")
            || msg.contains("invalid signature")
    }

    fn is_transient_order_error(error: &anyhow::Error) -> bool {
        let msg = error.to_string().to_ascii_lowercase();
        msg.contains("429")
            || msg.contains("status: 500")
            || msg.contains("status 500")
            || msg.contains("status: 502")
            || msg.contains("status 502")
            || msg.contains("status: 503")
            || msg.contains("status 503")
            || msg.contains("status: 504")
            || msg.contains("status 504")
            || msg.contains("rate limit")
            || msg.contains("too many requests")
            || msg.contains("timeout")
            || msg.contains("timed out")
            || msg.contains("temporar")
            || msg.contains("service unavailable")
            || msg.contains("bad gateway")
            || msg.contains("gateway timeout")
            || msg.contains("connection reset")
            || msg.contains("connection aborted")
            || msg.contains("connection refused")
    }

    fn is_timeout_error(error: &anyhow::Error) -> bool {
        let msg = error.to_string().to_ascii_lowercase();
        msg.contains("timeout")
            || msg.contains("timed out")
            || msg.contains("gateway timeout")
            || msg.contains("deadline exceeded")
    }

    fn is_rate_limit_error(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            let msg = cause.to_string().to_ascii_lowercase();
            msg.contains("429")
                || msg.contains("1015")
                || msg.contains("rate limit")
                || msg.contains("too many requests")
        })
    }

    fn is_network_or_server_error(error: &anyhow::Error) -> bool {
        let msg = error.to_string().to_ascii_lowercase();
        msg.contains("status: 500")
            || msg.contains("status 500")
            || msg.contains("status: 502")
            || msg.contains("status 502")
            || msg.contains("status: 503")
            || msg.contains("status 503")
            || msg.contains("status: 504")
            || msg.contains("status 504")
            || msg.contains("service unavailable")
            || msg.contains("bad gateway")
            || msg.contains("gateway timeout")
            || msg.contains("connection reset")
            || msg.contains("connection aborted")
            || msg.contains("connection refused")
            || msg.contains("network is unreachable")
            || msg.contains("failed to connect")
            || msg.contains("dns")
            || msg.contains("no such host")
            || msg.contains("name resolution")
            || msg.contains("tls")
            || msg.contains("handshake")
    }

    fn order_retry_attempts() -> u32 {
        // Latency-critical submit path: single attempt by default.
        1
    }

    fn order_retry_base_delay_ms() -> u64 {
        250
    }

    fn is_no_match_fak_fok_error(error: &anyhow::Error) -> bool {
        let msg = error.to_string().to_ascii_lowercase();
        msg.contains("no orders found to match with fak order")
            || msg.contains("no orders found to match with fok order")
    }

    fn local_order_post_rate_limit_retry_attempts() -> u32 {
        1
    }

    fn local_order_post_rate_limit_retry_base_ms() -> u64 {
        75
    }

    fn local_order_post_rate_limit_backoff_ms(retry_idx: u32, base_ms: u64) -> u64 {
        let shift = retry_idx.min(6);
        base_ms.saturating_mul(1_u64 << shift)
    }

    fn clob_auth_build_backoff_ms(failures: u32, error: &anyhow::Error) -> i64 {
        let base_ms = if Self::is_rate_limit_error(error) {
            1_000_i64
        } else if Self::is_timeout_error(error) || Self::is_network_or_server_error(error) {
            500_i64
        } else {
            300_i64
        };
        let shift = failures.saturating_sub(1).min(6);
        base_ms
            .saturating_mul(1_i64 << shift)
            .clamp(250_i64, 60_000_i64)
    }

    fn align_fak_buy_usdc_notional_for_precision_caps(
        requested_usdc_notional: rust_decimal::Decimal,
        price: rust_decimal::Decimal,
        taker_probe_scale_hint: Option<u32>,
    ) -> rust_decimal::Decimal {
        const USDC_SCALE: u32 = 2;
        const TAKER_MAX_SCALE: u32 = 4;
        const MAX_ADJUST_STEPS: u32 = 200;

        if requested_usdc_notional <= rust_decimal::Decimal::ZERO
            || price <= rust_decimal::Decimal::ZERO
        {
            return requested_usdc_notional;
        }

        let one_cent = rust_decimal::Decimal::new(1, USDC_SCALE);
        let mut candidate = requested_usdc_notional
            .round_dp_with_strategy(USDC_SCALE, RoundingStrategy::MidpointAwayFromZero);
        let taker_probe_scale = taker_probe_scale_hint
            .unwrap_or_else(|| price.scale().saturating_add(2))
            .clamp(TAKER_MAX_SCALE, 8);

        for _ in 0..=MAX_ADJUST_STEPS {
            let taker_amount = (candidate / price)
                .trunc_with_scale(taker_probe_scale)
                .normalize();
            if taker_amount.scale() <= TAKER_MAX_SCALE {
                return candidate;
            }
            if candidate <= one_cent {
                break;
            }
            candidate -= one_cent;
        }

        requested_usdc_notional
            .round_dp_with_strategy(USDC_SCALE, RoundingStrategy::MidpointAwayFromZero)
    }

    fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
        while b != 0 {
            let r = a % b;
            a = b;
            b = r;
        }
        a
    }

    fn pow10_u128(exp: u32) -> Option<u128> {
        let mut value = 1_u128;
        for _ in 0..exp {
            value = value.checked_mul(10)?;
        }
        Some(value)
    }

    fn immediate_buy_legal_size_step_int(price: Decimal) -> Option<u128> {
        if price <= Decimal::ZERO {
            return None;
        }
        let normalized = price.normalize();
        let price_int = u128::try_from(normalized.mantissa()).ok()?;
        if price_int == 0 {
            return None;
        }
        let required_divisor = Self::pow10_u128(normalized.scale().saturating_add(2))?;
        let g = Self::gcd_u128(price_int, required_divisor).max(1);
        Some(required_divisor / g)
    }

    fn floor_size_to_step(size: Decimal, step_int: u128) -> Decimal {
        if size <= Decimal::ZERO || step_int == 0 {
            return Decimal::ZERO;
        }
        let mut size_q = size.max(Decimal::ZERO).trunc_with_scale(4);
        size_q.rescale(4);
        let size_int = size_q.mantissa();
        if size_int <= 0 {
            return Decimal::ZERO;
        }
        let Ok(step_i128) = i128::try_from(step_int) else {
            return Decimal::ZERO;
        };
        if step_i128 <= 0 {
            return Decimal::ZERO;
        }
        let adjusted_int = (size_int / step_i128) * step_i128;
        if adjusted_int <= 0 {
            return Decimal::ZERO;
        }
        Decimal::from_i128_with_scale(adjusted_int, 4).normalize()
    }

    fn immediate_buy_amounts_within_precision(size: Decimal, price: Decimal) -> bool {
        const TAKER_MAX_SCALE: u32 = 4;
        const MAKER_MAX_SCALE: u32 = 2;
        if size <= Decimal::ZERO || price <= Decimal::ZERO {
            return false;
        }
        let taker = size.normalize();
        if taker.scale() > TAKER_MAX_SCALE {
            return false;
        }
        let maker = (size * price).normalize();
        maker.scale() <= MAKER_MAX_SCALE
    }

    fn validate_immediate_buy_amounts_precision(size: Decimal, price: Decimal) -> Result<()> {
        if Self::immediate_buy_amounts_within_precision(size, price) {
            return Ok(());
        }
        let taker = size.normalize();
        let maker = (size * price).normalize();
        anyhow::bail!(
            "Invalid immediate BUY amounts after quantization: size={} (scale={}), price={}, maker_notional={} (scale={}); requires taker<=4dp and maker<=2dp",
            taker,
            taker.scale(),
            price.normalize(),
            maker,
            maker.scale()
        );
    }

    fn quantize_buy_size_for_immediate_tif(size: Decimal, price: Decimal) -> Decimal {
        if size <= Decimal::ZERO || price <= Decimal::ZERO {
            return size;
        }
        let Some(step_int) = Self::immediate_buy_legal_size_step_int(price) else {
            return size.trunc_with_scale(4).normalize();
        };
        Self::floor_size_to_step(size, step_int)
    }

    fn should_quantize_buy_size_for_order(
        side: &Side,
        order_type: &OrderType,
        post_only: bool,
    ) -> bool {
        matches!(side, &Side::Buy)
            && !post_only
            && matches!(order_type, OrderType::FAK | OrderType::FOK)
    }

    fn should_use_endgame_share_market_builder(
        submit_lane: OrderSubmitLane,
        order_type: &OrderType,
        side: &Side,
    ) -> bool {
        submit_lane == OrderSubmitLane::Endgame
            && matches!(order_type, OrderType::FAK | OrderType::FOK)
            && matches!(side, Side::Buy)
    }

    fn prewarm_token_cache_max() -> usize {
        std::env::var("EVPOLY_PREWARM_TOKEN_CACHE_MAX")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(10_000)
            .max(100)
    }

    async fn invalidate_clob_client_cache(&self) {
        *self.cached_clob_client.lock().await = None;
        self.prewarmed_order_metadata.lock().await.clear();
    }

    async fn authenticate_clob_client(
        &self,
        signer: &PrivateKeySigner,
    ) -> Result<ClobClient<Authenticated<Normal>>> {
        let mut auth_builder = ClobClient::new(&self.clob_url, self.clob_client_config()?)
            .context("Failed to create CLOB client")?
            .authentication_builder(signer);
        self.prewarming_order_metadata.lock().await.clear();

        // Optional nonce support: forces create/derive against a specific nonce.
        if let Some(raw_nonce) = Self::env_nonempty("EVPOLY_CLOB_AUTH_NONCE") {
            match raw_nonce.parse::<u32>() {
                Ok(nonce) => {
                    auth_builder = auth_builder.nonce(nonce);
                }
                Err(e) => {
                    warn!(
                        "Invalid EVPOLY_CLOB_AUTH_NONCE='{}': {}. Ignoring nonce override.",
                        raw_nonce, e
                    );
                }
            }
        }

        let (funder_address, sig_type) = self.resolve_clob_auth_config()?;
        if let Some(funder_address) = funder_address {
            auth_builder = auth_builder.funder(funder_address);
        }
        if let Some(sig_type) = sig_type {
            auth_builder = auth_builder.signature_type(sig_type);
        }

        match auth_builder.authenticate().await {
            Ok(client) => Ok(client),
            Err(e) => {
                let detail = e.to_string();
                let lowered = detail.to_ascii_lowercase();
                if lowered.contains("/auth/derive-api-key")
                    || lowered.contains("429")
                    || lowered.contains("1015")
                {
                    warn!(
                        "CLOB auth derive-api-key failed (likely rate-limited): {}",
                        detail
                    );
                } else {
                    warn!("CLOB auth failed: {}", detail);
                }
                Err(anyhow::Error::new(e)
                    .context(format!("Failed to authenticate with CLOB API: {}", detail)))
            }
        }
    }

    async fn build_authenticated_client(&self) -> Result<ClobClientHandle> {
        let private_key = self.private_key.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "Private key is required for authentication. Set POLY_PRIVATE_KEY in .env or process env"
            )
        })?;

        let signer = LocalSigner::from_str(private_key)
            .context("Failed to create signer from private key. Ensure private_key is a valid hex string.")?
            .with_chain_id(Some(POLYGON));

        let client = self.authenticate_clob_client(&signer).await?;

        Ok(ClobClientHandle { client, signer })
    }

    async fn get_or_create_clob_client(&self) -> Result<Arc<ClobClientHandle>> {
        if let Some(existing) = self.cached_clob_client.lock().await.as_ref().cloned() {
            return Ok(existing);
        }

        // Singleflight guard: prevent concurrent cache-miss auth builds from stampeding
        // /auth/derive-api-key and amplifying rate-limit loops.
        let _build_guard = self.clob_client_build_lock.lock().await;

        // Another task may have populated the cache while we waited.
        if let Some(existing) = self.cached_clob_client.lock().await.as_ref().cloned() {
            return Ok(existing);
        }

        let now_ms = Utc::now().timestamp_millis();
        {
            let backoff = self.clob_auth_backoff_state.lock().await;
            if backoff.retry_after_ms > now_ms {
                let retry_in_ms = backoff.retry_after_ms.saturating_sub(now_ms);
                anyhow::bail!(
                    "CLOB auth backoff active (retry_in_ms={}, consecutive_failures={})",
                    retry_in_ms,
                    backoff.consecutive_failures
                );
            }
        }

        let built = match self.build_authenticated_client().await {
            Ok(handle) => {
                let mut backoff = self.clob_auth_backoff_state.lock().await;
                backoff.consecutive_failures = 0;
                backoff.retry_after_ms = 0;
                Arc::new(handle)
            }
            Err(e) => {
                let now_ms = Utc::now().timestamp_millis();
                let mut backoff = self.clob_auth_backoff_state.lock().await;
                backoff.consecutive_failures = backoff.consecutive_failures.saturating_add(1);
                let backoff_ms = Self::clob_auth_build_backoff_ms(backoff.consecutive_failures, &e);
                backoff.retry_after_ms = now_ms.saturating_add(backoff_ms);
                warn!(
                    "CLOB auth build failed (streak={} backoff_ms={}): {}",
                    backoff.consecutive_failures, backoff_ms, e
                );
                return Err(e.context(format!("CLOB auth retry backoff set for {}ms", backoff_ms)));
            }
        };

        let mut cache = self.cached_clob_client.lock().await;
        if let Some(existing) = cache.as_ref().cloned() {
            return Ok(existing);
        }
        *cache = Some(built.clone());
        Ok(built)
    }

    pub async fn attach_ws_state(&self, ws_state: SharedPolymarketWsState) {
        *self.ws_state.lock().await = Some(ws_state);
    }

    pub fn ws_enabled(&self) -> bool {
        self.ws_enabled
    }

    pub fn ws_market_stale_ms(&self) -> i64 {
        self.ws_market_stale_ms
    }

    pub fn ws_order_stale_ms(&self) -> i64 {
        self.ws_order_stale_ms
    }

    pub async fn ws_auth_context(&self) -> Result<(Credentials, Address)> {
        let handle = self.get_or_create_clob_client().await?;
        Ok((handle.client.credentials().clone(), handle.client.address()))
    }

    async fn ws_state_snapshot(&self) -> Option<SharedPolymarketWsState> {
        self.ws_state.lock().await.clone()
    }

    pub async fn get_endgame_quote_cache_snapshot(
        &self,
        token_id: &str,
        max_age_ms: i64,
    ) -> Option<crate::endgame_quote_cache::EndgameQuoteSnapshot> {
        if !self.ws_enabled {
            return None;
        }
        let ws_state = self.ws_state_snapshot().await?;
        let cache = ws_state.endgame_quote_cache()?;
        let now_ms = Utc::now().timestamp_millis();
        let snapshot = cache.latest(token_id)?;
        if !snapshot.valid || snapshot.age_ms(now_ms) > max_age_ms {
            return None;
        }
        Some(snapshot)
    }

    /// Get all active markets (using events keyset endpoint)
    pub async fn get_all_active_markets(&self, limit: u32) -> Result<Vec<Market>> {
        self.get_all_active_markets_page(limit, 0).await
    }

    /// Get active markets page through events keyset pagination.
    pub async fn get_all_active_markets_page(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Market>> {
        self.get_all_active_markets_page_tagged(limit, offset, None)
            .await
    }

    /// Get active markets page from events keyset endpoint with optional Gamma tag filtering.
    ///
    /// The public API no longer accepts offset on the keyset endpoints, so the legacy
    /// `offset` argument is emulated by walking opaque cursors and skipping rows locally.
    pub async fn get_all_active_markets_page_tagged(
        &self,
        limit: u32,
        offset: u32,
        tag_slug: Option<&str>,
    ) -> Result<Vec<Market>> {
        let url = format!("{}/events/keyset", self.gamma_url);
        let page_limit = limit.clamp(1, GAMMA_EVENTS_UNCOMPRESSED_PAGE_MAX);
        let requested_limit = usize::try_from(limit).ok().unwrap_or(usize::MAX);
        let mut rows_to_skip = usize::try_from(offset).ok().unwrap_or(0);
        let mut all_markets = Vec::new();
        let mut after_cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let tag_slug = tag_slug
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        for page_idx in 0..200u32 {
            let mut query: Vec<(String, String)> = vec![
                ("active".to_string(), "true".to_string()),
                ("closed".to_string(), "false".to_string()),
                ("limit".to_string(), page_limit.to_string()),
            ];
            // List filters return only CTF (v1) rows unless both versions are requested.
            query.extend(
                GAMMA_ALL_VERSIONS
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string())),
            );
            if let Some(tag_slug) = tag_slug.as_ref() {
                query.push(("tag_slug".to_string(), tag_slug.clone()));
            }
            if let Some(cursor) = after_cursor.as_ref() {
                query.push(("after_cursor".to_string(), cursor.clone()));
            }

            let response = self
                .client
                .get(&url)
                .query(&query)
                .send()
                .await
                .context("Failed to fetch all active markets via keyset")?;

            let status = response.status();
            let body = response
                .bytes()
                .await
                .context("Failed to read active markets keyset response body")?;
            if body.len() > ACTIVE_MARKETS_MAX_RESPONSE_BYTES {
                anyhow::bail!(
                    "active markets payload too large: {} bytes (max {})",
                    body.len(),
                    ACTIVE_MARKETS_MAX_RESPONSE_BYTES
                );
            }

            if !status.is_success() {
                let response_text = String::from_utf8_lossy(&body);
                let truncated = response_text.chars().take(512).collect::<String>();
                log::warn!(
                    "Get all active markets keyset API returned error status {}: {}",
                    status,
                    truncated
                );
                anyhow::bail!("API returned error status {}: {}", status, truncated);
            }

            let payload: Value = serde_json::from_slice(&body)
                .context("Failed to parse active markets keyset payload")?;
            let page_markets = active_markets_from_value(&payload)?;
            if page_markets.is_empty() {
                break;
            }
            for market in page_markets {
                if rows_to_skip > 0 {
                    rows_to_skip = rows_to_skip.saturating_sub(1);
                    continue;
                }
                if all_markets.len() < requested_limit {
                    all_markets.push(market);
                }
            }

            if all_markets.len() >= requested_limit {
                break;
            }
            let Some(next) = next_cursor_from_value(&payload) else {
                break;
            };
            if !seen_cursors.insert(next.clone()) {
                warn!(
                    "Gamma events keyset returned duplicate cursor on page {}; stopping",
                    page_idx
                );
                break;
            }
            after_cursor = Some(next);
        }

        log::debug!(
            "Fetched {} active markets from events/keyset endpoint (limit={}, legacy_offset={})",
            all_markets.len(),
            limit,
            offset
        );
        Ok(all_markets)
    }

    /// Fetch CLOB markets with pagination cursor.
    /// Returns market detail rows that include reward metadata (`rewards.rates`, `min_size`, `max_spread`).
    pub async fn get_all_clob_markets(
        &self,
        page_limit: u32,
        max_pages: u32,
    ) -> Result<Vec<MarketDetails>> {
        let mut all_rows: Vec<MarketDetails> = Vec::new();
        let url = format!("{}/markets", self.clob_url);
        let mut next_cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let effective_page_limit = page_limit.clamp(50, 1_000);
        let effective_max_pages = max_pages.max(1);
        let window_rows = usize::try_from(effective_page_limit)
            .ok()
            .unwrap_or(1_000)
            .saturating_mul(usize::try_from(effective_max_pages).ok().unwrap_or(1));

        // CLOB `/markets` is cursor-ordered oldest -> newest. Start near the tail of the
        // dataset so recent/open markets are included in the scan window.
        let bootstrap = self
            .send_readonly_get_with_proxy_fallback(|client| {
                client
                    .get(&url)
                    .query(&[("limit", effective_page_limit.to_string())])
            })
            .await
            .context("Failed to fetch CLOB markets bootstrap page")?;
        let bootstrap_status = bootstrap.status();
        let bootstrap_body = bootstrap
            .text()
            .await
            .context("Failed to read CLOB markets bootstrap body")?;
        if !bootstrap_status.is_success() {
            anyhow::bail!(
                "Failed to fetch CLOB markets bootstrap page (status {}): {}",
                bootstrap_status,
                bootstrap_body
            );
        }
        let bootstrap_json: Value = serde_json::from_str(&bootstrap_body)
            .with_context(|| format!("Failed to parse CLOB bootstrap body: {}", bootstrap_body))?;
        let total_count = bootstrap_json
            .get("count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        if total_count > window_rows {
            let start_offset = total_count.saturating_sub(window_rows);
            let cursor = base64::engine::general_purpose::STANDARD
                .encode(start_offset.to_string().as_bytes());
            next_cursor = Some(cursor);
        }

        for _ in 0..effective_max_pages {
            let response = self
                .send_readonly_get_with_proxy_fallback(|client| {
                    let mut request = client
                        .get(&url)
                        .query(&[("limit", effective_page_limit.to_string())]);
                    if let Some(cursor) = next_cursor.as_deref() {
                        request = request.query(&[("next_cursor", cursor)]);
                    }
                    request
                })
                .await
                .context("Failed to fetch CLOB markets")?;
            let status = response.status();
            let body = response
                .text()
                .await
                .context("Failed to read CLOB markets response body")?;
            if !status.is_success() {
                anyhow::bail!("Failed to fetch CLOB markets (status {}): {}", status, body);
            }

            let json: Value = serde_json::from_str(&body)
                .with_context(|| format!("Failed to parse CLOB markets body: {}", body))?;
            let Some(rows) = json.get("data").and_then(Value::as_array) else {
                break;
            };
            if rows.is_empty() {
                break;
            }
            for row in rows {
                if let Ok(market) = serde_json::from_value::<MarketDetails>(row.clone()) {
                    all_rows.push(market);
                }
            }

            let next = json
                .get("next_cursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty() && *v != "LTE=" && *v != "null")
                .map(str::to_string);
            let Some(cursor) = next else {
                break;
            };
            if !seen_cursors.insert(cursor.clone()) {
                break;
            }
            next_cursor = Some(cursor);

            if all_rows.len() >= 50_000 {
                break;
            }
        }

        Ok(all_rows)
    }

    /// Polymarket rewards cursors are base64-encoded decimal offsets.
    fn advance_rewards_api_cursor(cursor: &str) -> Option<String> {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(cursor.trim())
            .ok()?;
        let offset = std::str::from_utf8(decoded.as_slice())
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()?;
        Some(
            base64::engine::general_purpose::STANDARD
                .encode(offset.saturating_add(100).to_string().as_bytes()),
        )
    }

    /// Load reward-ranked markets directly from Polymarket rewards API.
    pub async fn get_rewards_markets_api(
        &self,
        max_pages: u32,
        query: Option<&str>,
        tag_slug: Option<&str>,
        sponsored: bool,
    ) -> Result<Vec<RewardsMarketEntry>> {
        let (rows, _) = self
            .get_rewards_markets_api_with_report(max_pages, query, tag_slug, sponsored)
            .await?;
        Ok(rows)
    }

    /// Load reward-ranked markets directly from Polymarket rewards API with pagination metadata.
    pub async fn get_rewards_markets_api_with_report(
        &self,
        max_pages: u32,
        query: Option<&str>,
        tag_slug: Option<&str>,
        sponsored: bool,
    ) -> Result<(Vec<RewardsMarketEntry>, RewardsMarketsApiFetchReport)> {
        let url = "https://polymarket.com/api/rewards/markets";
        let effective_pages = max_pages.clamp(1, 200);
        let mut fetch_report = RewardsMarketsApiFetchReport {
            requested_pages: effective_pages,
            ..Default::default()
        };
        let mut all_rows = Vec::new();
        let mut next_cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut successful_pages = 0_u32;
        let mut attempts = 0_u32;
        let max_attempts = effective_pages
            .saturating_mul(4)
            .clamp(effective_pages, 800);

        while successful_pages < effective_pages && attempts < max_attempts {
            attempts = attempts.saturating_add(1);
            fetch_report.attempted_pages = attempts;
            let sponsored_value = if sponsored { "true" } else { "false" };
            let response = self
                .send_readonly_get_with_proxy_fallback(|client| {
                    let mut request = client
                        .get(url)
                        .version(reqwest::Version::HTTP_11)
                        .header("User-Agent", "Mozilla/5.0 EVPoly")
                        .header(reqwest::header::ACCEPT, "application/json")
                        .query(&[
                            ("orderBy", "rate_per_day"),
                            ("position", "DESC"),
                            ("requestPath", "/rewards"),
                            ("sponsored", sponsored_value),
                        ]);
                    if let Some(query_value) =
                        query.map(str::trim).filter(|value| !value.is_empty())
                    {
                        request = request.query(&[("query", query_value)]);
                    }
                    if let Some(tag_value) =
                        tag_slug.map(str::trim).filter(|value| !value.is_empty())
                    {
                        request = request.query(&[("tagSlug", tag_value)]);
                    }
                    if let Some(cursor) = next_cursor.as_deref() {
                        request = request.query(&[("nextCursor", cursor)]);
                    }
                    request
                })
                .await
                .context("Failed to fetch rewards markets API page")?;
            let status = response.status();
            let body = response
                .text()
                .await
                .context("Failed to read rewards markets API body")?;
            if !status.is_success() {
                if !all_rows.is_empty() {
                    if let Some(next) = next_cursor
                        .as_deref()
                        .and_then(Self::advance_rewards_api_cursor)
                    {
                        if seen_cursors.insert(next.clone()) {
                            fetch_report.skipped_page_count =
                                fetch_report.skipped_page_count.saturating_add(1);
                            warn!(
                                "Rewards API page at cursor {:?} returned {}; skipping to inferred cursor {}",
                                next_cursor, status, next
                            );
                            next_cursor = Some(next);
                            continue;
                        }
                    }
                    warn!(
                        "Rewards API page at cursor {:?} returned {}; using {} partial rows",
                        next_cursor,
                        status,
                        all_rows.len()
                    );
                    fetch_report.partial_due_to_error = true;
                    break;
                }
                anyhow::bail!(
                    "Failed to fetch rewards markets API (status {}): {}",
                    status,
                    body
                );
            }
            let parsed: RewardsMarketsApiResponse = match serde_json::from_str(&body) {
                Ok(parsed) => parsed,
                Err(err) => {
                    if !all_rows.is_empty() {
                        if let Some(next) = next_cursor
                            .as_deref()
                            .and_then(Self::advance_rewards_api_cursor)
                        {
                            if seen_cursors.insert(next.clone()) {
                                fetch_report.skipped_page_count =
                                    fetch_report.skipped_page_count.saturating_add(1);
                                warn!(
                                    "Failed to parse rewards API page at cursor {:?}: {}; skipping to inferred cursor {}",
                                    next_cursor, err, next
                                );
                                next_cursor = Some(next);
                                continue;
                            }
                        }
                        warn!(
                            "Failed to parse rewards API page at cursor {:?}: {}; using {} partial rows",
                            next_cursor,
                            err,
                            all_rows.len()
                        );
                        fetch_report.partial_due_to_error = true;
                        break;
                    }
                    return Err(err)
                        .with_context(|| format!("Failed to parse rewards API body: {}", body));
                }
            };
            if parsed.data.is_empty() {
                break;
            }
            all_rows.extend(parsed.data);
            successful_pages = successful_pages.saturating_add(1);
            fetch_report.successful_pages = successful_pages;

            let next = parsed
                .next_cursor
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty() && *value != "null")
                .map(str::to_string);
            let Some(cursor) = next else {
                break;
            };
            if !seen_cursors.insert(cursor.clone()) {
                break;
            }
            next_cursor = Some(cursor);
        }

        if successful_pages < effective_pages && attempts >= max_attempts && next_cursor.is_some() {
            fetch_report.attempts_exhausted = true;
            fetch_report.partial_due_to_error = true;
        }

        if all_rows.is_empty() {
            return Ok((all_rows, fetch_report));
        }

        let mut deduped = Vec::new();
        let mut seen = HashSet::new();
        for row in all_rows {
            let key = if !row.condition_id.trim().is_empty() {
                row.condition_id.trim().to_ascii_lowercase()
            } else {
                row.market_slug.trim().to_ascii_lowercase()
            };
            if key.is_empty() || !seen.insert(key) {
                continue;
            }
            deduped.push(row);
        }

        Ok((deduped, fetch_report))
    }

    /// Load current reward configs from the CLOB rewards API, walking every page
    /// (`next_cursor`; 500 rows per page, 18 pages on 1 Dec 2026; the last page answers
    /// `next_cursor: "LTE="`). A failed page fails the whole read.
    pub async fn get_current_rewards_markets_api(
        &self,
        sponsored: bool,
    ) -> Result<Vec<RewardsMarketEntry>> {
        self.get_current_rewards_markets_api_at(
            "https://clob.polymarket.com/rewards/markets/current",
            sponsored,
        )
        .await
    }

    async fn get_current_rewards_markets_api_at(
        &self,
        url: &str,
        sponsored: bool,
    ) -> Result<Vec<RewardsMarketEntry>> {
        const MAX_PAGES: usize = 200;
        let sponsored_value = if sponsored { "true" } else { "false" };
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        for _ in 0..MAX_PAGES {
            let response = self
                .send_readonly_get_with_proxy_fallback(|client| {
                    let request = client
                        .get(url)
                        .header("User-Agent", "Mozilla/5.0 EVPoly")
                        .query(&[("sponsored", sponsored_value)]);
                    match cursor.as_deref() {
                        Some(cursor) => request.query(&[("next_cursor", cursor)]),
                        None => request,
                    }
                })
                .await
                .context("Failed to fetch CLOB current rewards markets")?;
            let status = response.status();
            let body = response
                .text()
                .await
                .context("Failed to read CLOB current rewards body")?;
            if !status.is_success() {
                anyhow::bail!(
                    "Failed to fetch CLOB current rewards markets (status {}): {}",
                    status,
                    body
                );
            }
            let payload: Value = serde_json::from_str(&body)
                .with_context(|| format!("Failed to parse CLOB current rewards body: {}", body))?;
            let rows = payload
                .as_array()
                .cloned()
                .or_else(|| payload.get("data").and_then(Value::as_array).cloned())
                .or_else(|| payload.get("markets").and_then(Value::as_array).cloned())
                .unwrap_or_default();

            for row in rows {
                let Some(entry) = rewards_market_entry_from_value(&row) else {
                    continue;
                };
                let key = if !entry.condition_id.trim().is_empty() {
                    entry.condition_id.trim().to_ascii_lowercase()
                } else {
                    entry.market_slug.trim().to_ascii_lowercase()
                };
                if key.is_empty() || !seen.insert(key) {
                    continue;
                }
                out.push(entry);
            }

            let next = payload
                .get("next_cursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty() && *v != "LTE=" && *v != "null");
            let Some(next) = next else {
                return Ok(out);
            };
            if !seen_cursors.insert(next.to_string()) {
                warn!(
                    "CLOB current rewards repeated cursor {}; using {} rows",
                    next,
                    out.len()
                );
                return Ok(out);
            }
            cursor = Some(next.to_string());
        }
        warn!(
            "CLOB current rewards exceeded {} pages; using {} rows",
            MAX_PAGES,
            out.len()
        );
        Ok(out)
    }

    /// Load reward-ranked markets from Polymarket rewards page dehydrated payload.
    /// This returns the page's current market list (typically top 100 by `rate_per_day`).
    pub async fn get_rewards_markets_page(&self) -> Result<Vec<RewardsMarketEntry>> {
        if let Ok(rows) = self.get_rewards_markets_api(1, None, None, true).await {
            if !rows.is_empty() {
                return Ok(rows);
            }
        }

        let url = "https://polymarket.com/rewards?desc=true&id=rate_per_day&q=";
        let html = self
            .send_readonly_get_with_proxy_fallback(|client| {
                client.get(url).header("User-Agent", "Mozilla/5.0 EVPoly")
            })
            .await
            .context("Failed to fetch rewards page HTML")?
            .text()
            .await
            .context("Failed to read rewards page HTML")?;

        let script_marker = "<script id=\"__NEXT_DATA__\"";
        let Some(marker_idx) = html.find(script_marker) else {
            anyhow::bail!("Rewards page missing __NEXT_DATA__ marker");
        };
        let Some(script_tag_close_rel) = html[marker_idx..].find('>') else {
            anyhow::bail!("Rewards page malformed __NEXT_DATA__ tag");
        };
        let json_start = marker_idx + script_tag_close_rel + 1;
        let Some(script_end_rel) = html[json_start..].find("</script>") else {
            anyhow::bail!("Rewards page missing __NEXT_DATA__ closing tag");
        };
        let json_end = json_start + script_end_rel;
        let json_blob = &html[json_start..json_end];
        let next_data: Value = serde_json::from_str(json_blob)
            .context("Failed to parse rewards __NEXT_DATA__ JSON")?;

        let queries = next_data
            .get("props")
            .and_then(|v| v.get("pageProps"))
            .and_then(|v| v.get("dehydratedState"))
            .and_then(|v| v.get("queries"))
            .and_then(Value::as_array)
            .context("Rewards payload missing dehydrated queries")?;

        for query in queries {
            let Some(rows) = query
                .get("state")
                .and_then(|v| v.get("data"))
                .and_then(|v| v.get("data"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            if rows.is_empty() {
                continue;
            }
            let first_has_market_shape = rows
                .first()
                .and_then(Value::as_object)
                .map(|obj| obj.contains_key("market_slug") && obj.contains_key("condition_id"))
                .unwrap_or(false);
            if !first_has_market_shape {
                continue;
            }
            let mut parsed = Vec::with_capacity(rows.len());
            for row in rows {
                if let Ok(entry) = serde_json::from_value::<RewardsMarketEntry>(row.clone()) {
                    parsed.push(entry);
                }
            }
            if !parsed.is_empty() {
                return Ok(parsed);
            }
        }

        anyhow::bail!("Rewards payload did not contain market rows")
    }

    /// Load reward-eligible markets from Gamma `/markets/keyset` using high-volume ordering.
    /// This captures reward markets that may be absent from rewards-page top rows.
    pub async fn get_rewards_markets_gamma(
        &self,
        page_limit: u32,
        max_pages: u32,
    ) -> Result<Vec<RewardsMarketEntry>> {
        let url = format!("{}/markets/keyset", self.gamma_url);
        let effective_limit = page_limit.clamp(100, 500);
        let effective_pages = max_pages.max(1);
        let mut after_cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut out: HashMap<String, GammaRewardAccumulator> = HashMap::new();

        for page_idx in 0..effective_pages {
            let mut params: Vec<(String, String)> = vec![
                ("active".to_string(), "true".to_string()),
                ("closed".to_string(), "false".to_string()),
                ("acceptingOrders".to_string(), "true".to_string()),
                ("order".to_string(), "volumeNum".to_string()),
                ("ascending".to_string(), "false".to_string()),
                ("limit".to_string(), effective_limit.to_string()),
            ];
            if let Some(cursor) = after_cursor.as_ref() {
                params.push(("after_cursor".to_string(), cursor.clone()));
            }

            // Without `version` Gamma lists only CTF (v1) markets; V2 reward markets need both.
            let response = self
                .send_readonly_get_with_proxy_fallback(|client| {
                    client.get(&url).query(&params).query(&GAMMA_ALL_VERSIONS)
                })
                .await
                .context("Failed to fetch Gamma reward markets via keyset")?;
            let status = response.status();
            let body = response
                .text()
                .await
                .context("Failed to read Gamma reward markets keyset response body")?;
            if !status.is_success() {
                anyhow::bail!(
                    "Failed to fetch Gamma reward markets keyset (status {}): {}",
                    status,
                    body
                );
            }
            let rows: Value = serde_json::from_str(&body).with_context(|| {
                format!("Failed to parse Gamma reward markets keyset body: {}", body)
            })?;
            let markets = rows
                .get("markets")
                .or_else(|| rows.get("data"))
                .and_then(Value::as_array)
                .or_else(|| rows.as_array())
                .cloned()
                .unwrap_or_default();
            if markets.is_empty() {
                break;
            }

            for row in markets.iter() {
                let condition_id = value_string(row, &["conditionId", "condition_id"]);
                let market_slug = value_string(row, &["slug", "market_slug"]);
                if condition_id.trim().is_empty() || market_slug.trim().is_empty() {
                    continue;
                }

                let max_rate = reward_rate_from_gamma_row(row);
                let rewards_max_spread =
                    value_f64(row, &["rewardsMaxSpread", "rewards_max_spread"]);
                let rewards_min_size = value_f64(row, &["rewardsMinSize", "rewards_min_size"]);
                let reward_params_valid = rewards_max_spread
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .is_some()
                    && rewards_min_size
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .is_some();
                if !(max_rate.is_finite() && max_rate > 0.0 && reward_params_valid) {
                    continue;
                }

                let key = condition_id.to_ascii_lowercase();
                let entry = out.entry(key).or_insert_with(|| GammaRewardAccumulator {
                    condition_id: condition_id.clone(),
                    market_slug: market_slug.clone(),
                    question: value_string_opt(row, &["question"]),
                    market_competitiveness: value_f64(
                        row,
                        &["market_competitiveness", "competitive"],
                    ),
                    rewards_max_spread,
                    rewards_min_size,
                    max_rate_per_day: max_rate,
                });
                if max_rate > entry.max_rate_per_day {
                    entry.max_rate_per_day = max_rate;
                }
                if entry.rewards_max_spread.is_none() {
                    entry.rewards_max_spread = rewards_max_spread;
                }
                if entry.rewards_min_size.is_none() {
                    entry.rewards_min_size = rewards_min_size;
                }
                if entry.market_competitiveness.is_none() {
                    entry.market_competitiveness =
                        value_f64(row, &["market_competitiveness", "competitive"]);
                }
            }

            let Some(cursor) = next_cursor_from_value(&rows) else {
                break;
            };
            if !seen_cursors.insert(cursor.clone()) {
                warn!(
                    "Gamma markets keyset returned duplicate cursor on page {}; stopping",
                    page_idx
                );
                break;
            }
            after_cursor = Some(cursor);
        }

        let mut rows = out
            .into_values()
            .map(|entry| RewardsMarketEntry {
                condition_id: entry.condition_id,
                market_slug: entry.market_slug,
                question: entry.question,
                market_competitiveness: entry.market_competitiveness,
                rewards_max_spread: entry.rewards_max_spread,
                rewards_min_size: entry.rewards_min_size,
                rewards_config: vec![RewardsConfigEntry {
                    rate_per_day: Some(entry.max_rate_per_day),
                    start_date: None,
                    end_date: None,
                }],
                sponsored_daily_rate: None,
                native_daily_rate: None,
                total_daily_rate: None,
                sponsors_count: None,
            })
            .collect::<Vec<_>>();
        rows.sort_by(|a, b| b.reward_rate_hint().total_cmp(&a.reward_rate_hint()));
        Ok(rows)
    }

    /// Get market by slug (e.g., "btc-updown-15m-1767726000")
    /// The API returns an event object with a markets array
    pub async fn get_market_by_slug(&self, slug: &str) -> Result<Market> {
        let direct_url = format!("{}/markets/keyset", self.gamma_url);
        if let Ok(response) = self
            .client
            .get(&direct_url)
            .query(&[("slug", slug), ("limit", "1")])
            .query(&GAMMA_ALL_VERSIONS)
            .send()
            .await
        {
            if response.status().is_success() {
                if let Ok(json) = response.json::<Value>().await {
                    let rows = json
                        .get("markets")
                        .or_else(|| json.get("data"))
                        .and_then(|d| d.as_array())
                        .or_else(|| json.as_array());
                    // Only the row for the requested slug answers this lookup.
                    let market_json = rows.into_iter().flatten().find(|row| {
                        row.get("slug")
                            .and_then(Value::as_str)
                            .is_some_and(|found| found.eq_ignore_ascii_case(slug))
                    });
                    if let Some(market_json) = market_json {
                        match Self::parse_market_from_gamma_value(market_json.clone()) {
                            Ok(market) => return Ok(market),
                            // Version or outcome-id validation failed: fail closed.
                            Err(error) if Self::is_gamma_ids_rejected(&error) => {
                                return Err(error);
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
        }
        self.get_market_from_event_slug(slug, None).await
    }

    /// True when `error` refused a Gamma row by version or outcome-id validation
    /// (`GammaIdsRejected`); such a market must not be read again from another source.
    pub fn is_gamma_ids_rejected(error: &anyhow::Error) -> bool {
        error.downcast_ref::<GammaIdsRejected>().is_some()
    }

    /// Get a market from an event slug, optionally matching a specific market slug inside that event.
    pub async fn get_market_from_event_slug(
        &self,
        event_slug: &str,
        market_slug: Option<&str>,
    ) -> Result<Market> {
        let url = format!("{}/events/slug/{}", self.gamma_url, event_slug);
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .context(format!("Failed to fetch market by slug: {}", event_slug))?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!(
                "Failed to fetch market by slug: {} (status: {})",
                event_slug,
                status
            );
        }
        let json: Value = response
            .json()
            .await
            .context("Failed to parse market response")?;

        // The response is an event object with a "markets" array.
        if let Some(markets) = json.get("markets").and_then(|m| m.as_array()) {
            let selected = if let Some(target_slug) = market_slug {
                markets.iter().find(|entry| {
                    entry
                        .get("slug")
                        .and_then(|v| v.as_str())
                        .map(|slug| slug.eq_ignore_ascii_case(target_slug))
                        .unwrap_or(false)
                })
            } else {
                markets.first()
            };
            if let Some(market_json) = selected {
                match Self::parse_market_from_gamma_value(market_json.clone()) {
                    Ok(market) => return Ok(market),
                    Err(error) if Self::is_gamma_ids_rejected(&error) => return Err(error),
                    Err(_) => {}
                }
            }
            if let Some(target_slug) = market_slug {
                anyhow::bail!(
                    "Event slug {} does not contain market slug {}",
                    event_slug,
                    target_slug
                );
            }
        }

        anyhow::bail!("Invalid market response format: no markets array found")
    }

    /// Outcome ids to trade for one Gamma market row, chosen by its `version` as in
    /// docs.polymarket.com/migrate/polymarket-v2/api-integrations.md ("Choose the ID field by
    /// `version`", "Reject missing or unsupported versions, unmatched outcomes, and missing or
    /// non-decimal IDs"). Returns the row's ids as canonical decimals, one per outcome label:
    /// - "v2": `positionIds`: V2 position IDs whose outcome index (low byte) is their list
    ///   position and whose condition word (low byte cleared) is the row's `conditionId`; a
    ///   present `clobTokenIds` must list the same IDs in the same order.
    /// - "v1", or no `version` field (older captures): `clobTokenIds`, distinct decimal CTF
    ///   token IDs; `None` when the row has none.
    ///
    /// Anything else fails closed, including `version: null`. A "v1" row's own `positionIds`
    /// (migration IDs) are never used.
    pub fn gamma_v2_position_ids(
        version: Option<&Value>,
        condition_id: &Value,
        outcomes: &Value,
        clob_token_ids: &Value,
        position_ids: &Value,
    ) -> Result<Option<Vec<String>>> {
        let decode = |value: &Value| -> Option<Vec<String>> {
            match value {
                Value::String(text) => serde_json::from_str(text).ok(),
                Value::Array(_) => serde_json::from_value(value.clone()).ok(),
                _ => None,
            }
        };
        // A non-empty list of distinct decimal U256 IDs; hex, empty, overflowing, repeated or
        // undecodable IDs fail.
        let parse_ids = |value: &Value, field: &str| -> Result<Vec<U256>> {
            let ids =
                decode(value).with_context(|| format!("Gamma {field} is not a list of strings"))?;
            anyhow::ensure!(!ids.is_empty(), "Gamma {field} is empty");
            let mut parsed: Vec<U256> = Vec::with_capacity(ids.len());
            for id in &ids {
                anyhow::ensure!(
                    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()),
                    "Gamma {field} id {id:?} is not decimal"
                );
                let number = id
                    .parse::<U256>()
                    .with_context(|| format!("Gamma {field} id {id} is not a U256"))?;
                anyhow::ensure!(!parsed.contains(&number), "Gamma {field} repeats id {id}");
                parsed.push(number);
            }
            Ok(parsed)
        };
        let ids = match version.map(|version| (version, version.as_str())) {
            Some((_, Some("v2"))) => {
                let ids = parse_ids(position_ids, "positionIds")?;
                // Gamma serves the condition as bytes32 (bytes31 right-padded with a zero byte).
                let condition = condition_id
                    .as_str()
                    .and_then(|id| id.strip_prefix("0x"))
                    .and_then(|id| hex::decode(id).ok())
                    .and_then(|bytes| match bytes.len() {
                        32 => Some(U256::from_be_slice(&bytes)),
                        31 => Some(U256::from_be_slice(&bytes) << 8),
                        _ => None,
                    })
                    .context("Gamma v2 market has no hex conditionId")?;
                for (index, id) in ids.iter().enumerate() {
                    anyhow::ensure!(
                        is_v2_position_id(*id)
                            && (*id & U256::from(0xff_u64)) == U256::from(index as u64)
                            && ((*id >> 8) << 8) == condition,
                        "Gamma v2 positionIds are not one position per outcome of the row's condition"
                    );
                }
                if !clob_token_ids.is_null() {
                    anyhow::ensure!(
                        parse_ids(clob_token_ids, "clobTokenIds")? == ids,
                        "Gamma v2 clobTokenIds differ from positionIds"
                    );
                }
                ids
            }
            None | Some((_, Some("v1"))) => {
                if clob_token_ids.is_null() {
                    return Ok(None);
                }
                let ids = parse_ids(clob_token_ids, "clobTokenIds")?;
                anyhow::ensure!(
                    !ids.iter().any(|id| is_v2_position_id(*id)),
                    "Gamma CTF market has a V2 position id in clobTokenIds"
                );
                ids
            }
            Some((other, _)) => anyhow::bail!("unsupported Gamma market version {other}"),
        };
        let labels = decode(outcomes).context("Gamma market has no outcomes list")?;
        anyhow::ensure!(
            labels.len() == ids.len(),
            "Gamma market has {} ids for {} outcomes",
            ids.len(),
            labels.len()
        );
        let mut seen = HashSet::new();
        for label in &labels {
            // Compared without any whitespace and case-folded ("New York" == "newyork").
            let label = label
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_lowercase();
            anyhow::ensure!(
                !label.is_empty() && seen.insert(label),
                "Gamma outcome labels {labels:?} are empty or repeated"
            );
        }
        Ok(Some(ids.iter().map(U256::to_string).collect()))
    }

    /// A Gamma market row whose `clobTokenIds` is replaced by the ids `gamma_v2_position_ids`
    /// validated for its version (V2 rows: `positionIds`), serialized as Gamma's JSON string.
    /// Errors carry `GammaIdsRejected`.
    fn gamma_row_with_validated_ids(mut row: Value) -> Result<Value> {
        let Some(obj) = row.as_object_mut() else {
            return Err(
                anyhow::anyhow!("Gamma market row is not an object").context(GammaIdsRejected)
            );
        };
        let ids = Self::gamma_v2_position_ids(
            obj.get("version"),
            obj.get("conditionId").unwrap_or(&Value::Null),
            obj.get("outcomes").unwrap_or(&Value::Null),
            obj.get("clobTokenIds").unwrap_or(&Value::Null),
            obj.get("positionIds").unwrap_or(&Value::Null),
        )
        .context(GammaIdsRejected)?;
        // The validated list is the row's only outcome id source.
        obj.remove("tokens");
        if let Some(ids) = ids {
            obj.insert(
                "clobTokenIds".to_string(),
                Value::String(serde_json::to_string(&ids)?),
            );
        }
        Ok(row)
    }

    fn parse_market_from_gamma_value(market_json: Value) -> Result<Market> {
        let mut normalized = Self::gamma_row_with_validated_ids(market_json)?;
        if let Some(obj) = normalized.as_object_mut() {
            if let Some(clob_ids) = obj.get("clobTokenIds").cloned() {
                if clob_ids.is_array() {
                    obj.insert(
                        "clobTokenIds".to_string(),
                        Value::String(clob_ids.to_string()),
                    );
                }
            }
            if let Some(outcomes) = obj.get("outcomes").cloned() {
                if outcomes.is_array() {
                    obj.insert("outcomes".to_string(), Value::String(outcomes.to_string()));
                }
            }
            if obj.get("endDateISO").is_none() && obj.get("endDateIso").is_none() {
                if let Some(end_date) = obj.get("endDate").cloned() {
                    obj.insert("endDateISO".to_string(), end_date);
                }
            }
            if obj.get("active").is_none() {
                obj.insert("active".to_string(), Value::Bool(true));
            }
            if obj.get("closed").is_none() {
                obj.insert("closed".to_string(), Value::Bool(false));
            }
        }
        serde_json::from_value::<Market>(normalized).context("Failed to parse market response")
    }

    /// Get order book for a specific token
    pub async fn get_orderbook(&self, token_id: &str) -> Result<OrderBook> {
        if self.ws_enabled {
            if let Some(ws_state) = self.ws_state_snapshot().await {
                if let Some(book) = ws_state
                    .get_orderbook(token_id, self.ws_market_stale_ms)
                    .await
                {
                    return Ok(book);
                }
            }
        }

        self.get_orderbook_rest(token_id).await
    }

    pub async fn get_orderbook_rest(&self, token_id: &str) -> Result<OrderBook> {
        Ok(self.get_orderbook_rest_snapshot(token_id).await?.orderbook)
    }

    pub async fn get_orderbook_rest_snapshot(
        &self,
        token_id: &str,
    ) -> Result<RestOrderBookSnapshot> {
        let url = format!("{}/book", self.clob_url);
        let params = [("token_id", token_id)];

        let response = self
            .client
            .get(&url)
            .query(&params)
            .send()
            .await
            .context("Failed to fetch orderbook")?;

        let status = response.status();
        let body = response
            .text()
            .await
            .context("Failed to read orderbook response body")?;

        if !status.is_success() {
            if let Ok(v) = serde_json::from_str::<Value>(&body) {
                if let Some(err_msg) = v.get("error").and_then(Value::as_str) {
                    let err_lc = err_msg.to_ascii_lowercase();
                    if err_lc.contains("no orderbook exists") {
                        anyhow::bail!("no_orderbook: {}", err_msg);
                    }
                    anyhow::bail!("orderbook_api_error: {}", err_msg);
                }
            }
            anyhow::bail!("Failed to fetch orderbook (status {}): {}", status, body);
        }

        let book: RestOrderBookResponse = match serde_json::from_str(&body) {
            Ok(book) => book,
            Err(parse_err) => {
                if let Ok(v) = serde_json::from_str::<Value>(&body) {
                    if let Some(err_msg) = v.get("error").and_then(Value::as_str) {
                        let err_lc = err_msg.to_ascii_lowercase();
                        if err_lc.contains("no orderbook exists") {
                            anyhow::bail!("no_orderbook: {}", err_msg);
                        }
                        anyhow::bail!("orderbook_api_error: {}", err_msg);
                    }
                }
                return Err(parse_err)
                    .with_context(|| format!("Failed to parse orderbook: {}", body));
            }
        };
        let response_token_id = book.asset_id.as_deref().map(str::trim).unwrap_or_default();
        if !response_token_id.is_empty() && response_token_id != token_id.trim() {
            anyhow::bail!(
                "orderbook_asset_mismatch: requested_token_id={} response_token_id={}",
                token_id,
                response_token_id
            );
        }
        let source_ts_ms = parse_rest_orderbook_timestamp_ms(book.timestamp.as_ref());
        let tick_size = book.tick_size.or(book.tick_size_camel);

        Ok(RestOrderBookSnapshot {
            token_id: if response_token_id.is_empty() {
                token_id.trim().to_string()
            } else {
                response_token_id.to_string()
            },
            orderbook: OrderBook {
                bids: book.bids,
                asks: book.asks,
            },
            source_ts_ms,
            fetched_at_ms: Utc::now().timestamp_millis(),
            market: book.market,
            hash: book.hash,
            tick_size,
        })
    }

    pub async fn get_orderbooks_batch_rest(
        &self,
        token_ids: &[String],
    ) -> Result<Vec<RestOrderBookSnapshot>> {
        let mut unique = Vec::with_capacity(token_ids.len());
        let mut seen = HashSet::new();
        for token_id in token_ids {
            let token_id = token_id.trim();
            if !token_id.is_empty() && seen.insert(token_id.to_string()) {
                unique.push(token_id.to_string());
            }
        }
        if unique.is_empty() {
            return Ok(Vec::new());
        }

        let url = format!("{}/books", self.clob_url);
        let body = unique
            .iter()
            .map(|token_id| serde_json::json!({ "token_id": token_id }))
            .collect::<Vec<_>>();

        let response = self
            .client
            .post(url)
            .json(&body)
            .send()
            .await
            .context("Failed to fetch orderbooks batch")?;

        let status = response.status();
        let body_text = response
            .text()
            .await
            .context("Failed to read orderbooks batch response body")?;

        if !status.is_success() {
            if let Ok(v) = serde_json::from_str::<Value>(&body_text) {
                if let Some(err_msg) = v.get("error").and_then(Value::as_str) {
                    let err_lc = err_msg.to_ascii_lowercase();
                    if err_lc.contains("no orderbook exists") {
                        anyhow::bail!("no_orderbook: {}", err_msg);
                    }
                    anyhow::bail!("orderbooks_api_error: {}", err_msg);
                }
            }
            anyhow::bail!(
                "Failed to fetch orderbooks batch (status {}): {}",
                status,
                body_text
            );
        }

        let books: Vec<RestOrderBookResponse> = match serde_json::from_str(&body_text) {
            Ok(books) => books,
            Err(parse_err) => {
                if let Ok(v) = serde_json::from_str::<Value>(&body_text) {
                    if let Some(err_msg) = v.get("error").and_then(Value::as_str) {
                        let err_lc = err_msg.to_ascii_lowercase();
                        if err_lc.contains("no orderbook exists") {
                            anyhow::bail!("no_orderbook: {}", err_msg);
                        }
                        anyhow::bail!("orderbooks_api_error: {}", err_msg);
                    }
                }
                return Err(parse_err)
                    .with_context(|| format!("Failed to parse orderbooks batch: {}", body_text));
            }
        };
        let mut out = Vec::with_capacity(books.len());
        let requested = unique.iter().cloned().collect::<HashSet<_>>();
        for (idx, book) in books.into_iter().enumerate() {
            let token_id = book
                .asset_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_default();
            if token_id.is_empty() {
                log_event(
                    "rest_orderbooks_batch_asset_missing",
                    serde_json::json!({
                        "requested_token_id": unique.get(idx),
                        "response_index": idx,
                        "requested_tokens": unique.len()
                    }),
                );
                continue;
            }
            if !requested.contains(token_id.as_str()) {
                log_event(
                    "rest_orderbooks_batch_asset_mismatch",
                    serde_json::json!({
                        "response_token_id": token_id,
                        "requested_token_id": unique.get(idx),
                        "response_index": idx,
                        "requested_tokens": unique.len()
                    }),
                );
                continue;
            }
            let source_ts_ms = parse_rest_orderbook_timestamp_ms(book.timestamp.as_ref());
            let tick_size = book.tick_size.or(book.tick_size_camel);
            out.push(RestOrderBookSnapshot {
                token_id,
                orderbook: OrderBook {
                    bids: book.bids,
                    asks: book.asks,
                },
                source_ts_ms,
                fetched_at_ms: Utc::now().timestamp_millis(),
                market: book.market,
                hash: book.hash,
                tick_size,
            });
        }

        Ok(out)
    }

    /// Get market details by condition ID
    pub async fn get_market(&self, condition_id: &str) -> Result<MarketDetails> {
        let url = format!("{}/markets/{}", self.clob_url, condition_id);
        let response = self.client.get(&url).send().await.context(format!(
            "Failed to fetch market for condition_id: {}",
            condition_id
        ))?;

        let status = response.status();

        if !status.is_success() {
            anyhow::bail!("Failed to fetch market (status: {})", status);
        }

        let json_text = response
            .text()
            .await
            .context("Failed to read response body")?;

        let market: MarketDetails = serde_json::from_str(&json_text).map_err(|e| {
            log::error!(
                "Failed to parse market response: {}. Response was: {}",
                e,
                json_text
            );
            anyhow::anyhow!("Failed to parse market response: {}", e)
        })?;

        Ok(market)
    }

    /// MM/non-trading market details fetch with proxy pool fallback to reduce direct rate-limit pressure.
    pub async fn get_market_via_proxy_pool(&self, condition_id: &str) -> Result<MarketDetails> {
        let url = format!("{}/markets/{}", self.clob_url, condition_id);
        let response = self
            .send_readonly_get_with_proxy_fallback(|client| client.get(&url))
            .await
            .context(format!(
                "Failed to fetch market via proxy pool for condition_id: {}",
                condition_id
            ))?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("Failed to fetch market (status: {})", status);
        }
        let json_text = response
            .text()
            .await
            .context("Failed to read response body")?;
        let market: MarketDetails = serde_json::from_str(&json_text).map_err(|e| {
            log::error!(
                "Failed to parse market response: {}. Response was: {}",
                e,
                json_text
            );
            anyhow::anyhow!("Failed to parse market response: {}", e)
        })?;
        Ok(market)
    }

    /// Fetch only order-constraint fields with tolerant parsing.
    /// This avoids brittle deserialization failures on unrelated market fields.
    pub async fn get_market_constraints(
        &self,
        condition_id: &str,
    ) -> Result<MarketConstraintSnapshot> {
        let attempts = Self::market_constraints_retry_attempts();
        let retry_base_ms = Self::market_constraints_retry_base_ms();
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 1..=attempts {
            match self.get_market_constraints_once(condition_id).await {
                Ok(snapshot) => return Ok(snapshot),
                Err(err) => {
                    let with_attempt = err.context(format!(
                        "market constraints fetch failed for {} (attempt {}/{})",
                        condition_id, attempt, attempts
                    ));
                    last_err = Some(with_attempt);
                    if attempt < attempts {
                        let shift = attempt.saturating_sub(1).min(6);
                        let delay_ms = retry_base_ms.saturating_mul(1u64 << shift);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            anyhow::anyhow!(
                "market constraints fetch failed after {} attempts for {}",
                attempts,
                condition_id
            )
        }))
    }

    async fn get_market_constraints_once(
        &self,
        condition_id: &str,
    ) -> Result<MarketConstraintSnapshot> {
        let url = format!("{}/markets/{}", self.clob_url, condition_id);
        let response = self
            .send_readonly_get_with_proxy_fallback(|client| client.get(&url))
            .await
            .with_context(|| {
                format!(
                    "Failed to fetch market constraints for condition_id: {}",
                    condition_id
                )
            })?;

        let status = response.status();
        let body = response
            .bytes()
            .await
            .context("Failed to read market constraints response body")?;
        let body_preview = String::from_utf8_lossy(body.as_ref())
            .chars()
            .take(320)
            .collect::<String>();
        if !status.is_success() {
            anyhow::bail!(
                "Failed to fetch market constraints (status {}): {}",
                status,
                body_preview
            );
        }

        let json: Value = serde_json::from_slice(body.as_ref()).with_context(|| {
            format!(
                "Failed to parse market constraints body ({} bytes): {}",
                body.len(),
                body_preview
            )
        })?;
        let accepting_orders = json
            .get("accepting_orders")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let active = json.get("active").and_then(Value::as_bool).unwrap_or(false);
        let closed = json.get("closed").and_then(Value::as_bool).unwrap_or(false);

        // Use conservative defaults if fields are missing; exchange-side checks still enforce final validity.
        let minimum_order_size = Self::parse_decimal_field(json.get("minimum_order_size"))
            .or_else(|| Self::parse_decimal_field(json.get("minimumOrderSize")))
            .unwrap_or_else(|| rust_decimal::Decimal::from(5u64));
        let minimum_tick_size = Self::parse_decimal_field(json.get("minimum_tick_size"))
            .or_else(|| Self::parse_decimal_field(json.get("minimumTickSize")))
            .unwrap_or_else(|| rust_decimal::Decimal::new(1, 2));
        let min_size_shares = json
            .get("rewards")
            .and_then(|v| v.get("min_size"))
            .and_then(|v| Self::parse_decimal_field(Some(v)))
            .unwrap_or(rust_decimal::Decimal::ZERO);

        Ok(MarketConstraintSnapshot {
            accepting_orders,
            active,
            closed,
            minimum_order_size,
            minimum_tick_size,
            min_size_shares,
        })
    }

    /// Get price for a token (for trading)
    /// side: "BUY" or "SELL"
    pub async fn get_price(&self, token_id: &str, side: &str) -> Result<rust_decimal::Decimal> {
        let url = format!("{}/price", self.clob_url);
        let params = [("side", side), ("token_id", token_id)];

        log::debug!(
            "Fetching price from: {}?side={}&token_id={}",
            url,
            side,
            token_id
        );

        let response = self
            .client
            .get(&url)
            .query(&params)
            .send()
            .await
            .context("Failed to fetch price")?;

        let status = response.status();
        let body = response
            .text()
            .await
            .context("Failed to read price response body")?;

        let json: serde_json::Value = serde_json::from_str(&body)
            .with_context(|| format!("Failed to parse price response: {}", body))?;

        if let Some(err_msg) = json.get("error").and_then(Value::as_str) {
            let err_lc = err_msg.to_ascii_lowercase();
            if err_lc.contains("no orderbook exists") {
                anyhow::bail!("no_price: {}", err_msg);
            }
            anyhow::bail!("price_api_error: {}", err_msg);
        }

        if !status.is_success() {
            anyhow::bail!("Failed to fetch price (status {}): {}", status, body);
        }

        let price_str = json
            .get("price")
            .and_then(|p| p.as_str())
            .ok_or_else(|| anyhow::anyhow!("Invalid price response format: {}", body))?;

        let price = rust_decimal::Decimal::from_str(price_str)
            .context(format!("Failed to parse price: {}", price_str))?;

        log::debug!("Price for token {} (side={}): {}", token_id, side, price);

        Ok(price)
    }

    /// Get best bid/ask prices for a token (from orderbook)
    pub async fn get_best_price(&self, token_id: &str) -> Result<Option<TokenPrice>> {
        if self.ws_enabled {
            if let Some(ws_state) = self.ws_state_snapshot().await {
                if let Some(best) = ws_state
                    .get_best_price(token_id, self.ws_market_stale_ms)
                    .await
                {
                    return Ok(Some(best));
                }
            }
        }

        let orderbook = self.get_orderbook(token_id).await?;
        let (best_bid, best_ask) = Self::best_bid_ask_from_orderbook(&orderbook);

        if best_ask.is_some() || best_bid.is_some() {
            Ok(Some(TokenPrice {
                token_id: token_id.to_string(),
                bid: best_bid,
                ask: best_ask,
            }))
        } else {
            Ok(None)
        }
    }

    fn timeframe_seconds_for_proxy_resolution(timeframe: &str) -> Option<u64> {
        match timeframe.trim().to_ascii_lowercase().as_str() {
            "5m" => Some(300),
            "15m" => Some(900),
            "1h" => Some(3_600),
            "4h" => Some(14_400),
            "1d" | "d1" | "24h" | "daily" => Some(86_400),
            _ => None,
        }
    }

    async fn fetch_coinbase_open_close(
        &self,
        symbol: &str,
        timeframe: &str,
        period_open_ts: u64,
        period_close_ts: u64,
    ) -> Result<Option<(f64, f64)>> {
        let Some(granularity) = Self::coinbase_granularity_for_proxy_resolution(timeframe) else {
            return Ok(None);
        };

        let start_iso =
            Self::coinbase_query_timestamp(period_open_ts).context("invalid coinbase start ts")?;
        let end_iso =
            Self::coinbase_query_timestamp(period_close_ts).context("invalid coinbase end ts")?;
        let product = format!("{}-USD", symbol.trim().to_ascii_uppercase());
        let url = format!(
            "https://api.exchange.coinbase.com/products/{}/candles",
            product
        );
        let cache_bust = Utc::now().timestamp_millis().to_string();

        let response = self
            .client
            .get(&url)
            .header(
                reqwest::header::USER_AGENT,
                "EVPOLY/1.0 (+https://www.evplus.ai)",
            )
            .header(reqwest::header::CACHE_CONTROL, "no-cache")
            .query(&[
                ("granularity", granularity.to_string()),
                ("start", start_iso),
                ("end", end_iso),
                ("_", cache_bust),
            ])
            .send()
            .await
            .with_context(|| format!("coinbase candles request failed product={}", product))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .context("coinbase candles body read failed")?;
        if !status.is_success() {
            anyhow::bail!(
                "coinbase candles status={} product={} body={}",
                status,
                product,
                body
            );
        }

        let rows: Vec<Vec<Value>> = serde_json::from_str(&body)
            .with_context(|| format!("coinbase candles parse failed body={}", body))?;
        Ok(Self::coinbase_open_close_from_candle_rows(
            rows,
            period_open_ts as i64,
            period_close_ts as i64,
        ))
    }

    fn coinbase_open_close_from_candle_rows(
        rows: Vec<Vec<Value>>,
        start_ts: i64,
        end_ts: i64,
    ) -> Option<(f64, f64)> {
        if rows.is_empty() {
            return None;
        }

        let mut candles: Vec<(i64, f64, f64)> = Vec::new(); // (open_ts, open, close)
        for row in rows {
            if row.len() < 5 {
                continue;
            }
            let open_ts = row.first().and_then(Value::as_i64);
            let open_px = row.get(3).and_then(Value::as_f64);
            let close_px = row.get(4).and_then(Value::as_f64);
            if let (Some(ts), Some(open), Some(close)) = (open_ts, open_px, close_px) {
                if open.is_finite() && close.is_finite() && open > 0.0 && close > 0.0 {
                    candles.push((ts, open, close));
                }
            }
        }
        if candles.is_empty() {
            return None;
        }
        candles.sort_by_key(|row| row.0);

        let mut in_window = candles
            .into_iter()
            .filter(|(ts, _, _)| *ts >= start_ts && *ts < end_ts)
            .collect::<Vec<_>>();
        if in_window.is_empty() {
            return None;
        }
        in_window.sort_by_key(|row| row.0);
        let open_px = in_window
            .iter()
            .find(|(ts, _, _)| *ts == start_ts)
            .map(|row| row.1);
        let close_px = in_window.last().map(|row| row.2);
        open_px.zip(close_px)
    }

    fn coinbase_granularity_for_proxy_resolution(timeframe: &str) -> Option<u64> {
        match timeframe.trim().to_ascii_lowercase().as_str() {
            "5m" | "15m" | "1h" | "4h" => Some(60),
            // Daily EVcurve periods are noon-to-noon ET, so compose from 1h buckets
            // instead of relying on exchange-native daily alignment.
            "1d" | "d1" | "24h" | "daily" => Some(3_600),
            _ => None,
        }
    }

    fn coinbase_query_timestamp(ts: u64) -> Result<String> {
        let dt = Utc
            .timestamp_opt(ts as i64, 0)
            .single()
            .ok_or_else(|| anyhow::anyhow!("invalid timestamp"))?;
        Ok(dt.to_rfc3339_opts(SecondsFormat::Secs, true))
    }

    fn binance_interval_for_proxy_resolution(
        symbol: &str,
        timeframe: &str,
    ) -> Option<(&'static str, u64)> {
        let timeframe = timeframe.trim().to_ascii_lowercase();
        if symbol.trim().eq_ignore_ascii_case("HYPE") {
            return match timeframe.as_str() {
                "5m" | "15m" | "1h" | "4h" => Some(("1m", 60)),
                "1d" | "d1" | "24h" | "daily" => Some(("1h", 3_600)),
                _ => None,
            };
        }
        match timeframe.as_str() {
            "5m" | "15m" => Some(("1s", 1)),
            "1h" | "4h" => Some(("1m", 60)),
            "1d" | "d1" | "24h" | "daily" => Some(("1h", 3_600)),
            _ => None,
        }
    }

    async fn fetch_binance_open_close(
        &self,
        symbol: &str,
        timeframe: &str,
        period_open_ts: u64,
        period_close_ts: u64,
    ) -> Result<Option<(f64, f64)>> {
        let Some((interval, interval_secs)) =
            Self::binance_interval_for_proxy_resolution(symbol, timeframe)
        else {
            return Ok(None);
        };
        let normalized_symbol = symbol.trim().to_ascii_uppercase();
        let pair = format!("{}USDT", normalized_symbol);
        let url = if normalized_symbol == "HYPE" {
            "https://fapi.binance.com/fapi/v1/klines"
        } else {
            "https://api.binance.com/api/v3/klines"
        };
        let start_ms = (period_open_ts as i64).saturating_mul(1_000);
        let end_ms = (period_close_ts as i64).saturating_mul(1_000);
        let period_secs = period_close_ts.saturating_sub(period_open_ts).max(1);
        let limit = period_secs
            .saturating_div(interval_secs.max(1))
            .saturating_add(2)
            .clamp(2, 1_000);

        let response = self
            .client
            .get(url)
            .query(&[
                ("symbol", pair.clone()),
                ("interval", interval.to_string()),
                ("startTime", start_ms.to_string()),
                ("endTime", end_ms.to_string()),
                ("limit", limit.to_string()),
            ])
            .send()
            .await
            .with_context(|| format!("binance kline request failed symbol={}", pair))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .context("binance kline body read failed")?;
        if !status.is_success() {
            anyhow::bail!(
                "binance klines status={} symbol={} body={}",
                status,
                pair,
                body
            );
        }

        let rows: Vec<Vec<Value>> = serde_json::from_str(&body)
            .with_context(|| format!("binance klines parse failed body={}", body))?;
        Ok(Self::binance_open_close_from_kline_rows(
            rows, start_ms, end_ms,
        ))
    }

    fn binance_open_close_from_kline_rows(
        rows: Vec<Vec<Value>>,
        start_ms: i64,
        end_ms: i64,
    ) -> Option<(f64, f64)> {
        if rows.is_empty() {
            return None;
        }

        let mut parsed: Vec<(i64, f64, f64)> = Vec::new(); // (open_ms, open, close)
        for row in rows {
            if row.len() < 5 {
                continue;
            }
            let open_ms = row.first().and_then(Value::as_i64);
            let open_px = row
                .get(1)
                .and_then(Value::as_str)
                .and_then(|v| v.parse::<f64>().ok());
            let close_px = row
                .get(4)
                .and_then(Value::as_str)
                .and_then(|v| v.parse::<f64>().ok());
            if let (Some(ts), Some(open), Some(close)) = (open_ms, open_px, close_px) {
                if open.is_finite() && close.is_finite() && open > 0.0 && close > 0.0 {
                    parsed.push((ts, open, close));
                }
            }
        }
        if parsed.is_empty() {
            return None;
        }
        parsed.sort_by_key(|row| row.0);
        let mut in_window = parsed
            .into_iter()
            .filter(|(open_ms, _, _)| *open_ms >= start_ms && *open_ms < end_ms)
            .collect::<Vec<_>>();
        if in_window.is_empty() {
            return None;
        }
        in_window.sort_by_key(|row| row.0);
        let open_px = in_window
            .iter()
            .find(|(open_ms, _, _)| *open_ms == start_ms)
            .map(|row| row.1);
        let close_px = in_window.last().map(|row| row.2);
        open_px.zip(close_px)
    }

    pub async fn fetch_coinbase_period_open_price(
        &self,
        symbol: &str,
        timeframe: &str,
        period_open_ts: u64,
    ) -> Result<Option<f64>> {
        let Some(period_secs) = Self::timeframe_seconds_for_proxy_resolution(timeframe) else {
            return Ok(None);
        };
        let period_close_ts = period_open_ts.saturating_add(period_secs);
        if period_close_ts <= period_open_ts {
            return Ok(None);
        }
        Ok(self
            .fetch_coinbase_open_close(symbol, timeframe, period_open_ts, period_close_ts)
            .await?
            .map(|(open_px, _)| open_px))
    }

    pub async fn fetch_binance_period_open_price(
        &self,
        symbol: &str,
        timeframe: &str,
        period_open_ts: u64,
    ) -> Result<Option<f64>> {
        let Some(period_secs) = Self::timeframe_seconds_for_proxy_resolution(timeframe) else {
            return Ok(None);
        };
        let period_close_ts = period_open_ts.saturating_add(period_secs);
        if period_close_ts <= period_open_ts {
            return Ok(None);
        }
        Ok(self
            .fetch_binance_open_close(symbol, timeframe, period_open_ts, period_close_ts)
            .await?
            .map(|(open_px, _)| open_px))
    }

    /// Settlement fallback for crypto Up/Down markets when CLOB winner flags are delayed.
    /// Reads Polymarket's own result for `market_slug` from Gamma (`/events/slug/<slug>`):
    /// the final `outcomePrices` once the market is closed and resolved, otherwise the
    /// Chainlink start/final prices Polymarket publishes in `eventMetadata`
    /// (`priceToBeat`, `finalPrice`; Up when final >= start). Returns `Some(true)` when Up
    /// won, `Some(false)` when Down won and `None` when Polymarket has no answer yet.
    /// Never uses exchange candles: callers keep waiting for the CLOB winner instead.
    pub async fn fetch_gamma_updown_outcome(&self, market_slug: &str) -> Result<Option<bool>> {
        let slug = market_slug.trim();
        if slug.is_empty()
            || !slug
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Ok(None);
        }
        let url = format!("{}/events/slug/{}", self.gamma_url, slug);
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .with_context(|| format!("gamma event request failed slug={}", slug))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            anyhow::bail!("gamma event status={} slug={}", status, slug);
        }
        let event: Value = response
            .json()
            .await
            .with_context(|| format!("gamma event parse failed slug={}", slug))?;
        Ok(Self::gamma_updown_outcome_from_event(
            &event,
            slug,
            Utc::now().timestamp(),
        ))
    }

    /// Pure parser behind [`Self::fetch_gamma_updown_outcome`]. Only markets whose outcomes
    /// are exactly Up and Down qualify; anything ambiguous returns `None`.
    pub fn gamma_updown_outcome_from_event(
        event: &Value,
        market_slug: &str,
        now_ts: i64,
    ) -> Option<bool> {
        fn string_array(value: Option<&Value>) -> Option<Vec<String>> {
            match value? {
                Value::Array(items) => items
                    .iter()
                    .map(|item| match item {
                        Value::String(s) => Some(s.trim().to_string()),
                        Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    })
                    .collect(),
                Value::String(raw) => serde_json::from_str::<Vec<String>>(raw)
                    .ok()
                    .map(|items| items.into_iter().map(|s| s.trim().to_string()).collect()),
                _ => None,
            }
        }
        fn positive_finite(value: Option<&Value>) -> Option<f64> {
            let parsed = match value? {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                _ => None,
            }?;
            (parsed.is_finite() && parsed > 0.0).then_some(parsed)
        }

        let markets = event.get("markets")?.as_array()?;
        let market = markets
            .iter()
            .find(|m| {
                m.get("slug")
                    .and_then(Value::as_str)
                    .is_some_and(|slug| slug.trim().eq_ignore_ascii_case(market_slug.trim()))
            })
            .or_else(|| (markets.len() == 1).then(|| &markets[0]))?;

        let outcomes = string_array(market.get("outcomes"))?;
        if outcomes.len() != 2 {
            return None;
        }
        let up_idx = outcomes.iter().position(|o| o.eq_ignore_ascii_case("up"))?;
        let down_idx = outcomes
            .iter()
            .position(|o| o.eq_ignore_ascii_case("down"))?;

        // 1) Final settlement prices once Polymarket closed and resolved the market.
        let closed = market
            .get("closed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let resolved = market
            .get("umaResolutionStatus")
            .and_then(Value::as_str)
            .is_some_and(|status| status.trim().eq_ignore_ascii_case("resolved"));
        if closed && resolved {
            if let Some(prices) = string_array(market.get("outcomePrices")) {
                let price_at = |idx: usize| {
                    prices
                        .get(idx)
                        .and_then(|raw| raw.parse::<f64>().ok())
                        .filter(|p| p.is_finite())
                };
                match (price_at(up_idx), price_at(down_idx)) {
                    (Some(up), Some(down)) if up == 1.0 && down == 0.0 => return Some(true),
                    (Some(up), Some(down)) if up == 0.0 && down == 1.0 => return Some(false),
                    _ => {}
                }
            }
        }

        // 2) Chainlink start/final prices published by Polymarket after the window ends.
        //    Up/Down markets resolve Up when final >= start (a tie is Up).
        let end_ts = market
            .get("endDate")
            .or_else(|| event.get("endDate"))
            .and_then(Value::as_str)
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw.trim()).ok())
            .map(|dt| dt.timestamp())?;
        if now_ts < end_ts {
            return None;
        }
        let metadata = event.get("eventMetadata")?;
        let price_to_beat = positive_finite(metadata.get("priceToBeat"))?;
        let final_price = positive_finite(metadata.get("finalPrice"))?;
        Some(final_price >= price_to_beat)
    }

    fn best_bid_ask_from_orderbook(
        orderbook: &OrderBook,
    ) -> (Option<rust_decimal::Decimal>, Option<rust_decimal::Decimal>) {
        // CLOB /book arrays are not guaranteed best-first; derive extrema explicitly.
        let best_bid = orderbook
            .bids
            .iter()
            .filter(|level| {
                level.price > rust_decimal::Decimal::ZERO
                    && level.size > rust_decimal::Decimal::ZERO
            })
            .map(|level| level.price)
            .max();
        let best_ask = orderbook
            .asks
            .iter()
            .filter(|level| {
                level.price > rust_decimal::Decimal::ZERO
                    && level.size > rust_decimal::Decimal::ZERO
            })
            .map(|level| level.price)
            .min();
        (best_bid, best_ask)
    }

    /// Place an order using the official SDK with proper private key signing
    ///
    /// This method uses the official polymarket_client_sdk_v2 to:
    /// 1. Create signer from private key
    /// 2. Authenticate with the CLOB API
    /// 3. Create and sign the order
    /// 4. Post the signed order
    ///
    /// Equivalent to JavaScript: client.createAndPostOrder(userOrder)
    pub async fn place_order(&self, order: &OrderRequest) -> Result<OrderResponse> {
        let (response, _) = self.place_order_with_timing(order).await?;
        Ok(response)
    }

    pub async fn place_order_with_timing(
        &self,
        order: &OrderRequest,
    ) -> Result<(OrderResponse, PlaceOrderTiming)> {
        self.place_order_with_timing_with_metadata_policy(
            order,
            PlaceOrderMetadataPolicy::default(),
            OrderSubmitLane::Default,
        )
        .await
    }

    pub async fn place_order_with_timing_cached_metadata_only(
        &self,
        order: &OrderRequest,
    ) -> Result<(OrderResponse, PlaceOrderTiming)> {
        self.place_order_with_timing_with_metadata_policy(
            order,
            PlaceOrderMetadataPolicy::cached_only(),
            OrderSubmitLane::Default,
        )
        .await
    }

    pub async fn place_order_with_timing_no_buy_collateral_preflight(
        &self,
        order: &OrderRequest,
    ) -> Result<(OrderResponse, PlaceOrderTiming)> {
        self.place_order_with_timing_with_metadata_policy(
            order,
            PlaceOrderMetadataPolicy::default().skip_buy_collateral_preflight(),
            OrderSubmitLane::Default,
        )
        .await
    }

    pub async fn place_order_with_timing_cached_metadata_only_endgame(
        &self,
        order: &OrderRequest,
    ) -> Result<(OrderResponse, PlaceOrderTiming)> {
        self.place_order_with_timing_with_metadata_policy(
            order,
            PlaceOrderMetadataPolicy::cached_only().skip_buy_collateral_preflight(),
            OrderSubmitLane::Endgame,
        )
        .await
    }

    async fn place_order_with_timing_with_metadata_policy(
        &self,
        order: &OrderRequest,
        metadata_policy: PlaceOrderMetadataPolicy,
        submit_lane: OrderSubmitLane,
    ) -> Result<(OrderResponse, PlaceOrderTiming)> {
        let (effective_order_type, retry_policy, attempts) =
            Self::retry_policy_for_order_type(order.order_type.as_str());
        let base_delay_ms = Self::order_retry_base_delay_ms();
        let mut last_err: Option<anyhow::Error> = None;
        let mut timing = PlaceOrderTiming::default();
        timing.order_type_effective = effective_order_type;
        timing.retry_policy = retry_policy.to_string();
        let (attribution_mode, builder_code_configured) = self.local_order_attribution()?;
        timing.order_attribution_mode = attribution_mode;
        timing.builder_code_configured = builder_code_configured;
        let started = Instant::now();
        for attempt in 1..=attempts {
            let get_client_started = Instant::now();
            let handle = self.get_or_create_clob_client().await?;
            timing.get_client_ms += get_client_started.elapsed().as_millis() as i64;
            match self
                .place_order_with_handle(&handle, order, metadata_policy, submit_lane)
                .await
            {
                Ok((resp, handle_timing)) => {
                    timing.attempts_used = attempt;
                    timing.retry_count = attempt.saturating_sub(1);
                    timing.prewarm_ms += handle_timing.prewarm_ms;
                    timing.prewarm_cache_hit = handle_timing.prewarm_cache_hit;
                    timing.build_order_ms += handle_timing.build_order_ms;
                    timing.sign_ms += handle_timing.sign_ms;
                    timing.build_sign_ms += handle_timing.build_sign_ms;
                    timing.post_order_ms += handle_timing.post_order_ms;
                    timing.local_order_post_ms += handle_timing.local_order_post_ms;
                    timing.local_order_post_attempts = timing
                        .local_order_post_attempts
                        .saturating_add(handle_timing.local_order_post_attempts);
                    timing.order_attribution_mode = handle_timing.order_attribution_mode;
                    timing.builder_code_configured = handle_timing.builder_code_configured;
                    timing.signed_size = handle_timing.signed_size;
                    timing.total_api_ms = started.elapsed().as_millis() as i64;
                    return Ok((resp, timing));
                }
                Err(e) => {
                    let is_auth = Self::is_auth_error(&e);
                    let is_transient = Self::is_transient_order_error(&e);
                    if Self::should_invalidate_auth_cache(&e) {
                        self.invalidate_clob_client_cache().await;
                    }
                    if (is_auth || is_transient) && attempt < attempts {
                        let shift = attempt.saturating_sub(1).min(6);
                        let delay_ms = base_delay_ms.saturating_mul(1u64 << shift);
                        warn!(
                            "Transient place_order failure (attempt {}/{}): {}. Retrying in {}ms",
                            attempt, attempts, e, delay_ms
                        );
                        last_err = Some(e);
                        timing.backoff_sleep_ms += delay_ms as i64;
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        continue;
                    }
                    return Err(e);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("place_order failed after retries")))
    }

    pub async fn place_orders_with_timing_batch(
        &self,
        orders: &[OrderRequest],
    ) -> Result<Vec<BatchPlaceOrderResult>> {
        if orders.is_empty() {
            anyhow::bail!("place_orders_with_timing_batch called with empty order list");
        }
        let mut all_results: Vec<BatchPlaceOrderResult> = Vec::with_capacity(orders.len());
        for chunk in orders.chunks(15) {
            let chunk_results = self.place_orders_with_timing_batch_chunk(chunk).await?;
            all_results.extend(chunk_results);
        }
        Ok(all_results)
    }

    async fn place_orders_with_timing_batch_chunk(
        &self,
        orders: &[OrderRequest],
    ) -> Result<Vec<BatchPlaceOrderResult>> {
        if orders.is_empty() {
            return Ok(Vec::new());
        }
        let all_fak = orders.iter().all(|order| {
            let (effective_order_type, _, _) =
                Self::retry_policy_for_order_type(order.order_type.as_str());
            effective_order_type == "FAK"
        });
        let attempts = if all_fak {
            1
        } else {
            Self::order_retry_attempts()
        };
        let retry_policy = if all_fak {
            "batch_fak_no_retry"
        } else {
            "batch_default_retry"
        };
        let base_delay_ms = Self::order_retry_base_delay_ms();
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 1..=attempts {
            let get_client_started = Instant::now();
            let handle = self.get_or_create_clob_client().await?;
            let get_client_ms = get_client_started.elapsed().as_millis() as i64;
            match self.place_orders_with_handle(&handle, orders).await {
                Ok(mut results) => {
                    for result in results.iter_mut() {
                        result.timing.attempts_used = attempt;
                        result.timing.retry_count = attempt.saturating_sub(1);
                        result.timing.retry_policy = retry_policy.to_string();
                        result.timing.get_client_ms += get_client_ms;
                    }
                    return Ok(results);
                }
                Err(e) => {
                    let is_auth = Self::is_auth_error(&e);
                    let is_transient = Self::is_transient_order_error(&e);
                    if Self::should_invalidate_auth_cache(&e) {
                        self.invalidate_clob_client_cache().await;
                    }
                    if (is_auth || is_transient) && attempt < attempts {
                        let shift = attempt.saturating_sub(1).min(6);
                        let delay_ms = base_delay_ms.saturating_mul(1u64 << shift);
                        warn!(
                            "Transient batch place_order failure (attempt {}/{}): {}. Retrying in {}ms",
                            attempt, attempts, e, delay_ms
                        );
                        last_err = Some(e);
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        continue;
                    }
                    return Err(e);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            anyhow::anyhow!("place_orders_with_timing_batch failed after retries")
        }))
    }

    fn retry_policy_for_order_type(order_type: &str) -> (String, &'static str, u32) {
        let effective_order_type = match order_type.trim().to_ascii_uppercase().as_str() {
            "IOC" => "FAK".to_string(),
            "" => "LIMIT".to_string(),
            other => other.to_string(),
        };
        if effective_order_type == "FAK" {
            (effective_order_type, "fak_no_retry", 1)
        } else {
            (
                effective_order_type,
                "default_retry",
                Self::order_retry_attempts(),
            )
        }
    }

    async fn prewarm_order_metadata(
        &self,
        client: &ClobClient<Authenticated<Normal>>,
        token_id: U256,
    ) -> Result<bool> {
        let token_key = token_id.to_string();
        {
            let cache = self.prewarmed_order_metadata.lock().await;
            if cache.contains(token_key.as_str()) {
                return Ok(true);
            }
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        if let Some(retry_after_ms) = self.tick_metadata_retry_after_ms(token_key.as_str()).await {
            if now_ms < retry_after_ms {
                let remaining_ms = retry_after_ms.saturating_sub(now_ms);
                warn!(
                    "Tick metadata prewarm backoff active token={} remaining_ms={}",
                    token_key, remaining_ms
                );
                anyhow::bail!(
                    "tick metadata backoff active token={} remaining_ms={}",
                    token_key,
                    remaining_ms
                );
            }
            self.clear_tick_metadata_backoff(token_key.as_str()).await;
        }
        loop {
            {
                let cache = self.prewarmed_order_metadata.lock().await;
                if cache.contains(token_key.as_str()) {
                    return Ok(true);
                }
            }
            let mut inflight = self.prewarming_order_metadata.lock().await;
            if !inflight.contains(token_key.as_str()) {
                inflight.insert(token_key.clone());
                break;
            }
            drop(inflight);
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let (tick_size, fee_rate, neg_risk) = tokio::join!(
            client.tick_size(token_id),
            client.fee_rate_bps(token_id),
            client.neg_risk(token_id)
        );
        {
            let mut inflight = self.prewarming_order_metadata.lock().await;
            inflight.remove(token_key.as_str());
        }
        if let Err(e) = tick_size {
            let err_anyhow = anyhow::anyhow!(e.to_string());
            if Self::is_rate_limit_error(&err_anyhow) {
                let retry_after_ms = self.set_tick_metadata_backoff(token_key.as_str()).await;
                let remaining_ms =
                    retry_after_ms.saturating_sub(chrono::Utc::now().timestamp_millis());
                anyhow::bail!(
                    "tick metadata prewarm rate-limited token={} remaining_ms={} source=tick_size err={}",
                    token_key,
                    remaining_ms.max(0),
                    err_anyhow
                );
            }
            anyhow::bail!("Failed to prewarm tick_size: {}", e);
        }
        if let Err(e) = fee_rate {
            let err_anyhow = anyhow::anyhow!(e.to_string());
            if Self::is_rate_limit_error(&err_anyhow) {
                let retry_after_ms = self.set_tick_metadata_backoff(token_key.as_str()).await;
                let remaining_ms =
                    retry_after_ms.saturating_sub(chrono::Utc::now().timestamp_millis());
                anyhow::bail!(
                    "tick metadata prewarm rate-limited token={} remaining_ms={} source=fee_rate err={}",
                    token_key,
                    remaining_ms.max(0),
                    err_anyhow
                );
            }
            anyhow::bail!("Failed to prewarm fee_rate: {}", e);
        }
        if let Err(e) = neg_risk {
            let err_anyhow = anyhow::anyhow!(e.to_string());
            if Self::is_rate_limit_error(&err_anyhow) {
                let retry_after_ms = self.set_tick_metadata_backoff(token_key.as_str()).await;
                let remaining_ms =
                    retry_after_ms.saturating_sub(chrono::Utc::now().timestamp_millis());
                anyhow::bail!(
                    "tick metadata prewarm rate-limited token={} remaining_ms={} source=neg_risk err={}",
                    token_key,
                    remaining_ms.max(0),
                    err_anyhow
                );
            }
            anyhow::bail!("Failed to prewarm neg_risk: {}", e);
        }
        let mut cache = self.prewarmed_order_metadata.lock().await;
        let max_entries = Self::prewarm_token_cache_max();
        if cache.len() >= max_entries {
            cache.clear();
        }
        cache.insert(token_key);
        Ok(false)
    }

    async fn invalidate_prewarmed_order_metadata(&self, token_id: U256) {
        let token_key = token_id.to_string();
        let mut cache = self.prewarmed_order_metadata.lock().await;
        cache.remove(token_key.as_str());
        drop(cache);
        let mut inflight = self.prewarming_order_metadata.lock().await;
        inflight.remove(token_key.as_str());
    }

    pub async fn prewarm_token_metadata(&self, token_id: &str) -> Result<bool> {
        let token_id = Self::parse_u256_id(token_id, "token_id")?;
        let handle = self.get_or_create_clob_client().await?;
        self.prewarm_order_metadata(&handle.client, token_id).await
    }

    pub async fn has_prewarmed_token_metadata(&self, token_id: &str) -> bool {
        match Self::parse_u256_id(token_id, "token_id") {
            Ok(parsed) => {
                let key = parsed.to_string();
                self.prewarmed_order_metadata
                    .lock()
                    .await
                    .contains(key.as_str())
            }
            Err(_) => false,
        }
    }

    pub async fn get_clob_fee_model(&self, condition_id: &str) -> Result<ClobFeeModel> {
        let condition_id = condition_id.trim();
        if condition_id.is_empty() {
            anyhow::bail!("condition_id is required for CLOB fee model lookup");
        }
        {
            let cache = self.clob_fee_models_by_condition.lock().await;
            if let Some(model) = cache.get(condition_id).copied() {
                return Ok(model);
            }
        }

        let handle = self.get_or_create_clob_client().await?;
        let info = handle
            .client
            .clob_market_info(condition_id)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))
            .with_context(|| format!("Failed to fetch CLOB market info for {}", condition_id))?;
        let model = info
            .fee_details
            .as_ref()
            .map(|fd| ClobFeeModel {
                rate: fd.rate.to_f64().unwrap_or(0.0).max(0.0),
                exponent: fd.exponent,
                taker_only: fd.taker_only,
            })
            .unwrap_or_default();

        self.clob_fee_models_by_condition
            .lock()
            .await
            .insert(condition_id.to_string(), model);
        Ok(model)
    }

    pub async fn cached_clob_fee_model(&self, condition_id: &str) -> Option<ClobFeeModel> {
        let condition_id = condition_id.trim();
        if condition_id.is_empty() {
            return None;
        }
        self.clob_fee_models_by_condition
            .lock()
            .await
            .get(condition_id)
            .copied()
    }

    pub async fn prewarm_endgame_submit_path(&self, condition_id: &str) -> Result<()> {
        let condition_id = condition_id.trim();
        if condition_id.is_empty() {
            anyhow::bail!("condition_id is required for Endgame submit path prewarm");
        }
        let _ = self.get_or_create_clob_client().await?;
        let _ = self.get_clob_fee_model(condition_id).await?;
        Ok(())
    }

    async fn tick_metadata_retry_after_ms(&self, token_id: &str) -> Option<i64> {
        let token_retry_after_ms = self
            .tick_metadata_retry_after_ms_by_token
            .lock()
            .await
            .get(token_id)
            .copied()
            .unwrap_or(0);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let global_retry_after_ms = {
            let mut global_failures = self.tick_metadata_rl_failures_global.lock().await;
            let mut global_retry_after = self.tick_metadata_retry_after_ms_global.lock().await;
            if *global_retry_after <= now_ms {
                *global_retry_after = 0;
                *global_failures = 0;
                0
            } else {
                *global_retry_after
            }
        };
        let retry_after_ms = token_retry_after_ms.max(global_retry_after_ms);
        (retry_after_ms > now_ms).then_some(retry_after_ms)
    }

    async fn set_tick_metadata_backoff(&self, token_id: &str) -> i64 {
        let token_failures = {
            let mut guard = self.tick_metadata_rl_failures_by_token.lock().await;
            let next = guard
                .get(token_id)
                .copied()
                .unwrap_or(0)
                .saturating_add(1)
                .min(32);
            guard.insert(token_id.to_string(), next);
            next
        };
        let token_shift = token_failures.saturating_sub(1).min(8);
        let token_backoff_ms = TICK_METADATA_RL_BACKOFF_BASE_MS
            .saturating_mul(1_i64 << token_shift)
            .clamp(
                TICK_METADATA_RL_BACKOFF_BASE_MS,
                TICK_METADATA_RL_BACKOFF_MAX_MS,
            );
        let now_ms = chrono::Utc::now().timestamp_millis();
        let token_retry_after_ms = now_ms.saturating_add(token_backoff_ms);
        self.tick_metadata_retry_after_ms_by_token
            .lock()
            .await
            .insert(token_id.to_string(), token_retry_after_ms);
        let global_failures = {
            let mut guard = self.tick_metadata_rl_failures_global.lock().await;
            let next = guard.saturating_add(1).min(32);
            *guard = next;
            next
        };
        let global_shift = global_failures.saturating_sub(1).min(8);
        let global_backoff_ms = TICK_METADATA_RL_BACKOFF_BASE_MS
            .saturating_mul(1_i64 << global_shift)
            .clamp(
                TICK_METADATA_RL_BACKOFF_BASE_MS,
                TICK_METADATA_RL_BACKOFF_MAX_MS,
            );
        let global_retry_after_ms = now_ms.saturating_add(global_backoff_ms);
        {
            let mut guard = self.tick_metadata_retry_after_ms_global.lock().await;
            if global_retry_after_ms > *guard {
                *guard = global_retry_after_ms;
            }
        }
        warn!(
            "Tick metadata backoff set token={} token_backoff_ms={} token_failures={} global_backoff_ms={} global_failures={}",
            token_id,
            token_backoff_ms,
            token_failures,
            global_backoff_ms,
            global_failures
        );
        token_retry_after_ms.max(global_retry_after_ms)
    }

    async fn clear_tick_metadata_backoff(&self, token_id: &str) {
        self.tick_metadata_retry_after_ms_by_token
            .lock()
            .await
            .remove(token_id);
        self.tick_metadata_rl_failures_by_token
            .lock()
            .await
            .remove(token_id);
    }

    async fn heartbeat_ok_endpoint(&self) -> Result<()> {
        let url = format!("{}/ok", self.clob_url.trim_end_matches('/'));
        let response = self
            .client
            .get(url.as_str())
            .send()
            .await
            .context("heartbeat /ok request failed")?
            .error_for_status()
            .context("heartbeat /ok returned non-success status")?;
        let body = response
            .text()
            .await
            .context("heartbeat /ok body read failed")?;
        let normalized = body.trim().trim_matches('"').trim();
        if normalized.eq_ignore_ascii_case("OK") {
            Ok(())
        } else {
            anyhow::bail!("heartbeat /ok returned unexpected body");
        }
    }

    pub async fn heartbeat_closed_only_mode(&self) -> Result<()> {
        let first = self.get_or_create_clob_client().await?;
        match first.client.ok().await {
            Ok(_) => Ok(()),
            Err(e) => {
                let err = anyhow::anyhow!(e.to_string());
                if self.heartbeat_ok_endpoint().await.is_ok() {
                    return Ok(());
                }
                if Self::should_invalidate_auth_cache(&err) {
                    self.invalidate_clob_client_cache().await;
                    let second = self.get_or_create_clob_client().await?;
                    if second.client.ok().await.is_err() {
                        self.heartbeat_ok_endpoint().await?;
                    }
                    Ok(())
                } else {
                    Err(err).context("heartbeat ok failed")
                }
            }
        }
    }

    async fn place_order_with_handle(
        &self,
        handle: &ClobClientHandle,
        order: &OrderRequest,
        metadata_policy: PlaceOrderMetadataPolicy,
        submit_lane: OrderSubmitLane,
    ) -> Result<(OrderResponse, PlaceOrderHandleTiming)> {
        let mut prepared = self
            .build_and_sign_order_with_handle(handle, order, metadata_policy, submit_lane)
            .await?;
        let post_started = Instant::now();
        let mut post_stats = LocalOrderPostStats::default();
        let rate_limit_retry_attempts = Self::local_order_post_rate_limit_retry_attempts();
        let rate_limit_retry_base_ms = Self::local_order_post_rate_limit_retry_base_ms();
        let mut response: Option<
            polymarket_client_sdk_v2::clob::types::response::PostOrderResponse,
        > = None;
        let mut last_error: Option<anyhow::Error> = None;

        for retry_idx in 0..=rate_limit_retry_attempts {
            match self
                .post_signed_order_local(
                    handle,
                    prepared.signed_order,
                    &mut post_stats,
                    submit_lane,
                )
                .await
            {
                Ok(resp) => {
                    response = Some(resp);
                    last_error = None;
                    break;
                }
                Err(err) => {
                    if Self::is_rate_limit_error(&err) && retry_idx < rate_limit_retry_attempts {
                        let delay_ms = Self::local_order_post_rate_limit_backoff_ms(
                            retry_idx,
                            rate_limit_retry_base_ms,
                        );
                        warn!(
                            "Local CLOB order post rate-limited; retrying in {}ms (retry {}/{})",
                            delay_ms,
                            retry_idx + 1,
                            rate_limit_retry_attempts
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        prepared = self
                            .build_and_sign_order_with_handle(
                                handle,
                                order,
                                metadata_policy,
                                submit_lane,
                            )
                            .await
                            .context(
                                "Failed to rebuild order for local order post rate-limit retry",
                            )?;
                        continue;
                    }
                    last_error = Some(err);
                    break;
                }
            }
        }

        let response = response.ok_or_else(|| {
            last_error.unwrap_or_else(|| {
                anyhow::anyhow!("Local CLOB order post failed with unknown error")
            })
        })?;
        let post_order_ms = post_started.elapsed().as_millis() as i64;
        self.clear_tick_metadata_backoff(prepared.token_id.as_str())
            .await;

        if !response.success {
            let error_msg = response.error_msg.as_deref().unwrap_or("Unknown error");
            error!("❌ Order rejected by API: {}", error_msg);
            anyhow::bail!(
                "Order was rejected: {}\n\
                Order details: Token ID={}, Side={}, Size={}, Price={}",
                error_msg,
                prepared.token_id,
                prepared.side,
                prepared.size,
                prepared.price
            );
        }

        let upstream_order_id = Self::normalize_post_order_id(response.order_id.as_str());
        let normalized_order_id = upstream_order_id.clone().or_else(|| {
            if Self::posted_order_requires_order_id(prepared.effective_order_type.as_str()) {
                None
            } else {
                prepared.fallback_order_id.clone()
            }
        });
        if upstream_order_id.is_some() {
            if Self::order_submit_verbose_logs() {
                eprintln!(
                    "✅ Order placed successfully! Order ID: {}",
                    response.order_id
                );
            }
        } else if Self::posted_order_requires_order_id(prepared.effective_order_type.as_str()) {
            let response_status = response.status.to_string();
            return Err(Self::missing_post_order_id_error(
                "Order post",
                prepared.effective_order_type.as_str(),
                response_status.as_str(),
                prepared.token_id.as_str(),
                prepared.side.as_str(),
                prepared.size.as_str(),
            ));
        } else if let Some(order_id) = normalized_order_id.as_deref() {
            warn!(
                "Order post succeeded without upstream orderID; using local V2 order hash {}",
                order_id
            );
        } else {
            warn!("Order post succeeded but returned empty orderID from upstream");
        }
        let (order_attribution_mode, builder_code_configured) = self.local_order_attribution()?;
        Ok((
            OrderResponse {
                order_id: normalized_order_id.clone(),
                status: response.status.to_string(),
                message: Some(
                    normalized_order_id
                        .as_deref()
                        .map(|order_id| {
                            format!("Order placed successfully. Order ID: {}", order_id)
                        })
                        .unwrap_or_else(|| {
                            "Order placed successfully. Order ID unavailable".to_string()
                        }),
                ),
                making_amount: Some(response.making_amount.to_string()),
                taking_amount: Some(response.taking_amount.to_string()),
                trade_ids: response.trade_ids.clone(),
            },
            PlaceOrderHandleTiming {
                post_order_ms,
                local_order_post_ms: post_stats.post_ms,
                local_order_post_attempts: post_stats.attempts,
                order_attribution_mode,
                builder_code_configured,
                signed_size: Some(prepared.size.clone()),
                ..prepared.timing
            },
        ))
    }

    async fn build_signed_orders_with_meta(
        &self,
        handle: &ClobClientHandle,
        orders: &[OrderRequest],
    ) -> Result<(
        Vec<(
            PlaceOrderHandleTiming,
            String,
            String,
            String,
            String,
            Option<String>,
        )>,
        Vec<ClobSignedOrder>,
    )> {
        let mut prepared_orders_meta: Vec<(
            PlaceOrderHandleTiming,
            String,
            String,
            String,
            String,
            Option<String>,
        )> = Vec::with_capacity(orders.len());
        let mut signed_orders: Vec<ClobSignedOrder> = Vec::with_capacity(orders.len());
        for order in orders {
            let prepared = self
                .build_and_sign_order_with_handle(
                    handle,
                    order,
                    PlaceOrderMetadataPolicy::default(),
                    OrderSubmitLane::Default,
                )
                .await?;
            prepared_orders_meta.push((
                prepared.timing,
                prepared.effective_order_type,
                prepared.token_id,
                prepared.side,
                prepared.size,
                prepared.fallback_order_id.clone(),
            ));
            signed_orders.push(prepared.signed_order);
        }
        Ok((prepared_orders_meta, signed_orders))
    }

    async fn place_orders_with_handle(
        &self,
        handle: &ClobClientHandle,
        orders: &[OrderRequest],
    ) -> Result<Vec<BatchPlaceOrderResult>> {
        if orders.is_empty() {
            return Ok(Vec::new());
        }
        let started = Instant::now();
        let (mut prepared_orders_meta, mut signed_orders) =
            self.build_signed_orders_with_meta(handle, orders).await?;
        let post_started = Instant::now();
        let mut post_stats = LocalOrderPostStats::default();
        let rate_limit_retry_attempts = Self::local_order_post_rate_limit_retry_attempts();
        let rate_limit_retry_base_ms = Self::local_order_post_rate_limit_retry_base_ms();
        let mut responses: Option<
            Vec<polymarket_client_sdk_v2::clob::types::response::PostOrderResponse>,
        > = None;
        let mut last_error: Option<anyhow::Error> = None;

        for retry_idx in 0..=rate_limit_retry_attempts {
            match self
                .post_signed_orders_local(handle, signed_orders, &mut post_stats)
                .await
            {
                Ok(resp) => {
                    responses = Some(resp);
                    last_error = None;
                    break;
                }
                Err(err) => {
                    if Self::is_rate_limit_error(&err) && retry_idx < rate_limit_retry_attempts {
                        let delay_ms = Self::local_order_post_rate_limit_backoff_ms(
                            retry_idx,
                            rate_limit_retry_base_ms,
                        );
                        warn!(
                            "Local CLOB batch order post rate-limited; retrying in {}ms (retry {}/{})",
                            delay_ms,
                            retry_idx + 1,
                            rate_limit_retry_attempts
                        );
                        let (rebuilt_meta, rebuilt_orders) = self
                            .build_signed_orders_with_meta(handle, orders)
                            .await
                            .context(
                                "Failed to rebuild batch orders for local order post rate-limit retry",
                            )?;
                        prepared_orders_meta = rebuilt_meta;
                        signed_orders = rebuilt_orders;
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        continue;
                    }
                    last_error = Some(err);
                    break;
                }
            }
        }

        let responses = responses.ok_or_else(|| {
            last_error.unwrap_or_else(|| {
                anyhow::anyhow!("Local CLOB batch order post failed with unknown error")
            })
        })?;
        let post_order_ms = post_started.elapsed().as_millis() as i64;
        for (_, _, token_id, _, _, _) in prepared_orders_meta.iter() {
            self.clear_tick_metadata_backoff(token_id.as_str()).await;
        }
        if responses.len() != prepared_orders_meta.len() {
            anyhow::bail!(
                "Batch post response length mismatch: expected {} got {}",
                prepared_orders_meta.len(),
                responses.len()
            );
        }
        let total_api_ms = started.elapsed().as_millis() as i64;
        let (order_attribution_mode, builder_code_configured) = self.local_order_attribution()?;
        let mut results: Vec<BatchPlaceOrderResult> = Vec::with_capacity(responses.len());
        for (
            (timing_base, effective_order_type, token_id, side, size, fallback_order_id),
            response,
        ) in prepared_orders_meta.into_iter().zip(responses.into_iter())
        {
            let timing = PlaceOrderTiming {
                total_api_ms,
                attempts_used: 1,
                retry_count: 0,
                retry_policy: "batch_single_attempt".to_string(),
                order_type_effective: effective_order_type.clone(),
                get_client_ms: 0,
                prewarm_ms: timing_base.prewarm_ms,
                prewarm_cache_hit: timing_base.prewarm_cache_hit,
                build_order_ms: timing_base.build_order_ms,
                sign_ms: timing_base.sign_ms,
                build_sign_ms: timing_base.build_sign_ms,
                post_order_ms,
                backoff_sleep_ms: 0,
                local_order_post_ms: post_stats.post_ms,
                local_order_post_attempts: post_stats.attempts,
                order_attribution_mode: order_attribution_mode.clone(),
                builder_code_configured,
                signed_size: Some(size.clone()),
            };
            if response.success {
                let upstream_order_id = Self::normalize_post_order_id(response.order_id.as_str());
                let normalized_order_id = upstream_order_id.clone().or_else(|| {
                    if Self::posted_order_requires_order_id(effective_order_type.as_str()) {
                        None
                    } else {
                        fallback_order_id
                    }
                });
                if normalized_order_id.is_none()
                    && Self::posted_order_requires_order_id(effective_order_type.as_str())
                {
                    let response_status = response.status.to_string();
                    let error_msg = Self::missing_post_order_id_error(
                        "Batch order post",
                        effective_order_type.as_str(),
                        response_status.as_str(),
                        token_id.as_str(),
                        side.as_str(),
                        size.as_str(),
                    )
                    .to_string();
                    results.push(BatchPlaceOrderResult {
                        response: None,
                        timing,
                        error: Some(error_msg),
                    });
                    continue;
                }
                if response.order_id.trim().is_empty() && normalized_order_id.is_some() {
                    warn!(
                        "Batch order post succeeded without upstream orderID; using local V2 order hash (token={}, side={}, size={})",
                        token_id,
                        side,
                        size
                    );
                } else if normalized_order_id.is_none() {
                    warn!(
                        "Batch order post succeeded but returned empty orderID from upstream (token={}, side={}, size={})",
                        token_id,
                        side,
                        size
                    );
                }
                results.push(BatchPlaceOrderResult {
                    response: Some(OrderResponse {
                        order_id: normalized_order_id.clone(),
                        status: response.status.to_string(),
                        message: Some(
                            normalized_order_id
                                .as_deref()
                                .map(|order_id| {
                                    format!("Order placed successfully. Order ID: {}", order_id)
                                })
                                .unwrap_or_else(|| {
                                    "Order placed successfully. Order ID unavailable".to_string()
                                }),
                        ),
                        making_amount: Some(response.making_amount.to_string()),
                        taking_amount: Some(response.taking_amount.to_string()),
                        trade_ids: response.trade_ids.clone(),
                    }),
                    timing,
                    error: None,
                });
            } else {
                let error_msg = response
                    .error_msg
                    .clone()
                    .unwrap_or_else(|| "Unknown batch order error".to_string());
                results.push(BatchPlaceOrderResult {
                    response: None,
                    timing,
                    error: Some(format!(
                        "{} (token={}, side={}, size={})",
                        error_msg, token_id, side, size
                    )),
                });
            }
        }
        Ok(results)
    }

    async fn post_signed_order_local(
        &self,
        handle: &ClobClientHandle,
        signed_order: ClobSignedOrder,
        post_stats: &mut LocalOrderPostStats,
        submit_lane: OrderSubmitLane,
    ) -> Result<polymarket_client_sdk_v2::clob::types::response::PostOrderResponse> {
        let semaphore = if submit_lane == OrderSubmitLane::Endgame
            && Self::env_bool("EVPOLY_ENDGAME_SUBMIT_LANE_ENABLE", true)
        {
            self.endgame_order_submit_semaphore.clone()
        } else {
            self.order_submit_semaphore.clone()
        };
        let _order_permit = semaphore.acquire_owned().await.map_err(|_| {
            anyhow::anyhow!(
                "{} order submit concurrency limiter closed",
                match submit_lane {
                    OrderSubmitLane::Default => "default",
                    OrderSubmitLane::Endgame => "endgame",
                }
            )
        })?;
        let post_started = Instant::now();
        let result = handle.client.post_order(signed_order).await;
        let post_ms = post_started.elapsed().as_millis() as i64;
        post_stats.attempts = post_stats.attempts.saturating_add(1);
        post_stats.post_ms = post_stats.post_ms.saturating_add(post_ms.max(0));
        match result {
            Ok(resp) => Ok(resp),
            Err(e) => Err(anyhow::anyhow!("Failed to post V2 order: {}", e)),
        }
    }

    async fn post_signed_orders_local(
        &self,
        handle: &ClobClientHandle,
        signed_orders: Vec<ClobSignedOrder>,
        post_stats: &mut LocalOrderPostStats,
    ) -> Result<Vec<polymarket_client_sdk_v2::clob::types::response::PostOrderResponse>> {
        let _order_permit = self
            .order_submit_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("order submit concurrency limiter closed"))?;
        let post_started = Instant::now();
        let result = handle.client.post_orders(signed_orders).await;
        let post_ms = post_started.elapsed().as_millis() as i64;
        post_stats.attempts = post_stats.attempts.saturating_add(1);
        post_stats.post_ms = post_stats.post_ms.saturating_add(post_ms.max(0));
        match result {
            Ok(resp) => Ok(resp),
            Err(e) => Err(anyhow::anyhow!("Failed to post V2 batch orders: {}", e)),
        }
    }

    async fn build_and_sign_order_with_handle(
        &self,
        handle: &ClobClientHandle,
        order: &OrderRequest,
        metadata_policy: PlaceOrderMetadataPolicy,
        submit_lane: OrderSubmitLane,
    ) -> Result<PreparedSignedOrder> {
        let side = match order.side.as_str() {
            "BUY" => Side::Buy,
            "SELL" => Side::Sell,
            _ => anyhow::bail!(
                "Invalid order side: {}. Must be 'BUY' or 'SELL'",
                order.side
            ),
        };

        let price = rust_decimal::Decimal::from_str(&order.price)
            .context(format!("Failed to parse price: {}", order.price))?;
        let mut size = rust_decimal::Decimal::from_str(&order.size)
            .context(format!("Failed to parse size: {}", order.size))?;

        if Self::order_submit_verbose_logs() {
            eprintln!(
                "📤 Creating and posting order: {} {} {} @ {}",
                order.side, order.size, order.token_id, order.price
            );
        }

        // Enforce explicit order semantics for limit builder path.
        // Legacy: order_type="LIMIT" => GTD when expiration exists (or auto-injected for BUY),
        // otherwise GTC.
        // Explicit TIF: GTC/GTD/FOK/FAK are honored directly.
        // IOC alias maps to FAK.
        let requested_order_type = order.order_type.trim().to_ascii_uppercase();
        let explicit_tif = match requested_order_type.as_str() {
            "" | "LIMIT" => None,
            "GTC" => Some(OrderType::GTC),
            "GTD" => Some(OrderType::GTD),
            "FOK" => Some(OrderType::FOK),
            "FAK" | "IOC" => Some(OrderType::FAK),
            "MARKET" => {
                anyhow::bail!(
                    "order_type=MARKET is not supported in place_order(). Use place_market_order()"
                );
            }
            other => {
                anyhow::bail!(
                    "Unsupported order_type '{}'. Use LIMIT, GTC, GTD, FOK, FAK, or IOC",
                    other
                );
            }
        };

        const GTD_MIN_EXPIRATION_SECONDS: i64 = 185;

        let default_ttl_secs = std::env::var("EVPOLY_LIMIT_ORDER_TTL_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(1200)
            .max(GTD_MIN_EXPIRATION_SECONDS as u64);
        let mut expiration_dt = order
            .expiration_ts
            .and_then(|ts| Utc.timestamp_opt(ts, 0).single());

        let effective_order_type = if let Some(explicit_tif) = explicit_tif {
            match explicit_tif {
                OrderType::GTC => {
                    if expiration_dt.is_some() {
                        anyhow::bail!(
                            "order_type=GTC cannot be used with expiration_ts; use order_type=GTD"
                        );
                    }
                    OrderType::GTC
                }
                OrderType::GTD => {
                    if expiration_dt.is_none() {
                        expiration_dt =
                            Some(Utc::now() + chrono::Duration::seconds(default_ttl_secs as i64));
                    }
                    let min_exp =
                        Utc::now() + chrono::Duration::seconds(GTD_MIN_EXPIRATION_SECONDS);
                    if let Some(exp) = expiration_dt {
                        expiration_dt = Some(if exp < min_exp { min_exp } else { exp });
                    }
                    OrderType::GTD
                }
                OrderType::FOK | OrderType::FAK => {
                    if expiration_dt.is_some() {
                        anyhow::bail!(
                            "order_type={} cannot be used with expiration_ts",
                            explicit_tif
                        );
                    }
                    if order.post_only.unwrap_or(false) {
                        anyhow::bail!(
                            "order_type={} cannot be used with postOnly=true",
                            explicit_tif
                        );
                    }
                    explicit_tif
                }
                _ => {
                    anyhow::bail!("Unsupported explicit order type: {}", explicit_tif);
                }
            }
        } else {
            // Legacy limit semantics.
            if expiration_dt.is_none() && order.side.eq_ignore_ascii_case("BUY") {
                expiration_dt =
                    Some(Utc::now() + chrono::Duration::seconds(default_ttl_secs as i64));
            }
            if let Some(exp) = expiration_dt {
                let min_exp = Utc::now() + chrono::Duration::seconds(GTD_MIN_EXPIRATION_SECONDS);
                expiration_dt = Some(if exp < min_exp { min_exp } else { exp });
            }
            if expiration_dt.is_some() {
                OrderType::GTD
            } else {
                OrderType::GTC
            }
        };

        let token_id = Self::parse_u256_id(order.token_id.as_str(), "order.token_id")?;
        let token_key = token_id.to_string();
        let requested_size = size;
        let use_endgame_share_market_builder = Self::should_use_endgame_share_market_builder(
            submit_lane,
            &effective_order_type,
            &side,
        );
        if use_endgame_share_market_builder
            && Self::should_quantize_buy_size_for_order(
                &side,
                &effective_order_type,
                order.post_only.unwrap_or(false),
            )
        {
            let adjusted_size = Self::quantize_buy_size_for_immediate_tif(size, price);
            if adjusted_size <= Decimal::ZERO {
                anyhow::bail!(
                    "Invalid Endgame BUY share size after precision quantization: size={} price={}",
                    size,
                    price
                );
            }
            if adjusted_size < size {
                warn!(
                    "Quantized Endgame marketable BUY share size for token {} from {} to {} at price {} (tif={}, price_scale={})",
                    order.token_id,
                    size,
                    adjusted_size,
                    price,
                    effective_order_type,
                    price.scale()
                );
                size = adjusted_size;
            }
            Self::validate_immediate_buy_amounts_precision(size, price).with_context(|| {
                format!(
                    "Endgame marketable BUY precision check failed token={} side={} tif={} size={} price={}",
                    order.token_id, order.side, effective_order_type, size, price
                )
            })?;
        }
        let prewarm_started = Instant::now();
        let prewarm_cache_hit = if metadata_policy.require_cached_order_metadata {
            if !self
                .has_prewarmed_token_metadata(order.token_id.as_str())
                .await
            {
                anyhow::bail!(
                    "order metadata cache required but missing token={} side={} price={} size={}",
                    order.token_id,
                    order.side,
                    order.price,
                    order.size
                );
            }
            true
        } else if metadata_policy.allow_hot_metadata_prewarm {
            match self.prewarm_order_metadata(&handle.client, token_id).await {
                Ok(hit) => hit,
                Err(e) => {
                    let err_text = e.to_string();
                    let normalized = err_text.to_ascii_lowercase();
                    let prewarm_blocked = normalized.contains("tick metadata backoff active")
                        || normalized.contains("tick metadata prewarm rate-limited");
                    if prewarm_blocked {
                        anyhow::bail!(
                            "order metadata prewarm blocked token={} side={} price={} size={} err={}",
                            order.token_id,
                            order.side,
                            order.price,
                            order.size,
                            err_text
                        );
                    }
                    warn!(
                        "Order metadata prewarm failed token={} side={} price={} size={} err={}. Continuing with on-demand metadata fetch.",
                        order.token_id,
                        order.side,
                        order.price,
                        order.size,
                        err_text
                    );
                    false
                }
            }
        } else {
            false
        };
        let prewarm_ms = prewarm_started.elapsed().as_millis() as i64;
        // One neg-risk read feeds both the signature domain and the retained fallback order id,
        // so they cannot disagree. A Protocol V2 position ID signs for Exchange V3 either way.
        let neg_risk = handle
            .client
            .neg_risk(token_id)
            .await
            .context("Failed to resolve neg-risk order domain")?
            .neg_risk;
        let mut build_order_ms = 0_i64;
        let mut sign_ms = 0_i64;
        let signed_order = if use_endgame_share_market_builder {
            if matches!(side, Side::Buy) && !metadata_policy.skip_buy_collateral_preflight {
                let required_usdc = (size * price)
                    .round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
                let approval_context = format!(
                    "{} Endgame BUY order token={} price={} shares={}",
                    effective_order_type, order.token_id, price, size
                );
                if self.is_deposit_wallet_mode() {
                    self.ensure_buy_collateral_ready(
                        required_usdc,
                        approval_context.as_str(),
                        token_id,
                    )
                    .await?;
                } else {
                    self.ensure_limit_buy_balance_covers_fee(
                        handle,
                        token_id,
                        price,
                        required_usdc,
                    )
                    .await?;
                }
            }
            let share_amount = Amount::shares(size).context(format!(
                "Failed to build Endgame BUY share amount (shares={}): token={}",
                size, order.token_id
            ))?;
            let order_builder = handle
                .client
                .market_order()
                .token_id(token_id)
                .amount(share_amount)
                .side(side)
                .order_type(effective_order_type.clone());

            let build_started = Instant::now();
            let signable = match order_builder.build().await {
                Ok(signable) => signable,
                Err(first_err) => {
                    let first_anyhow = anyhow::anyhow!(first_err.to_string());
                    if Self::is_rate_limit_error(&first_anyhow) {
                        let retry_after_ms =
                            self.set_tick_metadata_backoff(token_key.as_str()).await;
                        let now_ms = chrono::Utc::now().timestamp_millis();
                        let remaining_ms = retry_after_ms.saturating_sub(now_ms);
                        anyhow::bail!(
                            "tick metadata build rate-limited token={} remaining_ms={} err={}",
                            order.token_id,
                            remaining_ms.max(0),
                            first_anyhow
                        );
                    }
                    anyhow::bail!(
                        "Failed to build Endgame share-unit market FAK/FOK order with cached metadata only: {}",
                        first_err
                    );
                }
            };
            build_order_ms += build_started.elapsed().as_millis() as i64;
            let sign_started = Instant::now();
            let signed = handle
                .client
                .sign_with_neg_risk(&handle.signer, signable, neg_risk)
                .await
                .context("Failed to sign Endgame share-unit market FAK/FOK order")?;
            sign_ms += sign_started.elapsed().as_millis() as i64;
            signed
        } else if matches!(effective_order_type, OrderType::FOK | OrderType::FAK) {
            // FAK/FOK use market-order builder with explicit price cap.
            // This aligns maker/taker precision with exchange rules for immediate orders.
            let amount = match side {
                Side::Buy => {
                    let requested_usdc_notional = (size * price)
                        .round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
                    let tick_size_scale: Option<u32> = match handle.client.tick_size(token_id).await
                    {
                        Ok(tick_size) => Some(tick_size.minimum_tick_size.as_decimal().scale()),
                        Err(e) => {
                            warn!(
                                "Failed to fetch token tick_size for FAK/FOK BUY precision alignment token={} side={} err={}; falling back to price-scale probe",
                                order.token_id,
                                order.side,
                                e
                            );
                            None
                        }
                    };
                    let taker_probe_scale = tick_size_scale
                        .map(|scale| scale.saturating_add(2))
                        .unwrap_or_else(|| price.scale().saturating_add(2))
                        .clamp(4, 8);
                    let usdc_notional = Self::align_fak_buy_usdc_notional_for_precision_caps(
                        requested_usdc_notional,
                        price,
                        Some(taker_probe_scale),
                    );
                    if usdc_notional <= rust_decimal::Decimal::ZERO {
                        anyhow::bail!(
                            "Invalid FAK/FOK BUY notional (size*price <= 0): size={} price={}",
                            size,
                            price
                        );
                    }
                    if usdc_notional < requested_usdc_notional {
                        warn!(
                            "Adjusted FAK/FOK BUY notional for precision caps: requested={} adjusted={} price={} price_scale={} tick_size_scale={:?} taker_probe_scale={}",
                            requested_usdc_notional,
                            usdc_notional,
                            price,
                            price.scale(),
                            tick_size_scale,
                            taker_probe_scale
                        );
                    }
                    let approval_context = format!(
                        "{} BUY order token={} price={} size={}",
                        effective_order_type, order.token_id, price, size
                    );
                    if self.is_deposit_wallet_mode()
                        && !metadata_policy.skip_buy_collateral_preflight
                    {
                        self.ensure_buy_collateral_ready(
                            usdc_notional,
                            approval_context.as_str(),
                            token_id,
                        )
                        .await?;
                    }
                    Amount::usdc(usdc_notional).context(format!(
                        "Failed to build FAK/FOK BUY amount (usdc={}): token={}",
                        usdc_notional, order.token_id
                    ))?
                }
                Side::Sell => {
                    let share_amount =
                        size.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
                    if share_amount <= rust_decimal::Decimal::ZERO {
                        anyhow::bail!(
                            "Invalid FAK/FOK SELL share amount (size <= 0): size={}",
                            size
                        );
                    }
                    Amount::shares(share_amount).context(format!(
                        "Failed to build FAK/FOK SELL amount (shares={}): token={}",
                        share_amount, order.token_id
                    ))?
                }
                Side::Unknown => anyhow::bail!("Invalid order side: UNKNOWN"),
                _ => anyhow::bail!("Invalid non-exhaustive order side"),
            };

            let order_builder = handle
                .client
                .market_order()
                .token_id(token_id)
                .side(side)
                .amount(amount)
                .price(price)
                .order_type(effective_order_type.clone());

            let build_started = Instant::now();
            let signable = match order_builder.build().await {
                Ok(signable) => signable,
                Err(first_err) => {
                    let first_anyhow = anyhow::anyhow!(first_err.to_string());
                    if Self::is_rate_limit_error(&first_anyhow) {
                        let retry_after_ms =
                            self.set_tick_metadata_backoff(token_key.as_str()).await;
                        let now_ms = chrono::Utc::now().timestamp_millis();
                        let remaining_ms = retry_after_ms.saturating_sub(now_ms);
                        anyhow::bail!(
                            "tick metadata build rate-limited token={} remaining_ms={} err={}",
                            order.token_id,
                            remaining_ms.max(0),
                            first_anyhow
                        );
                    }
                    if metadata_policy.require_cached_order_metadata
                        && !metadata_policy.allow_hot_metadata_prewarm
                    {
                        anyhow::bail!(
                            "Failed to build FAK/FOK order with cached metadata only: {}",
                            first_err
                        );
                    }
                    self.invalidate_prewarmed_order_metadata(token_id).await;
                    let retry_builder = handle
                        .client
                        .market_order()
                        .token_id(token_id)
                        .side(side)
                        .amount(amount)
                        .price(price)
                        .order_type(effective_order_type.clone());
                    retry_builder.build().await.map_err(|retry_err| {
                        anyhow::anyhow!(
                            "Failed to build FAK/FOK order: first={} retry={}",
                            first_err,
                            retry_err
                        )
                    })?
                }
            };
            build_order_ms += build_started.elapsed().as_millis() as i64;
            let sign_started = Instant::now();
            let signed = handle
                .client
                .sign_with_neg_risk(&handle.signer, signable, neg_risk)
                .await
                .context("Failed to sign FAK/FOK order")?;
            sign_ms += sign_started.elapsed().as_millis() as i64;
            signed
        } else {
            if matches!(side, Side::Buy) {
                let required_usdc = (size * price)
                    .round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
                let approval_context = format!(
                    "{} BUY order token={} price={} size={}",
                    effective_order_type, order.token_id, price, size
                );
                if self.is_deposit_wallet_mode() {
                    self.ensure_buy_collateral_ready(
                        required_usdc,
                        approval_context.as_str(),
                        token_id,
                    )
                    .await?;
                } else {
                    self.ensure_limit_buy_balance_covers_fee(
                        handle,
                        token_id,
                        price,
                        required_usdc,
                    )
                    .await?;
                }
            }
            let mut order_builder = handle
                .client
                .limit_order()
                .token_id(token_id)
                .size(size)
                .price(price)
                .side(side)
                .order_type(effective_order_type.clone());
            if matches!(effective_order_type, OrderType::GTD) {
                let exp = expiration_dt.ok_or_else(|| {
                    anyhow::anyhow!("order_type=GTD requires expiration_ts or default TTL")
                })?;
                order_builder = order_builder.expiration(exp);
            }
            if let Some(post_only) = order.post_only {
                order_builder = order_builder.post_only(post_only);
            }

            let build_started = Instant::now();
            let signable = match order_builder.build().await {
                Ok(signable) => signable,
                Err(first_err) => {
                    let first_anyhow = anyhow::anyhow!(first_err.to_string());
                    if Self::is_rate_limit_error(&first_anyhow) {
                        let retry_after_ms =
                            self.set_tick_metadata_backoff(token_key.as_str()).await;
                        let now_ms = chrono::Utc::now().timestamp_millis();
                        let remaining_ms = retry_after_ms.saturating_sub(now_ms);
                        anyhow::bail!(
                            "tick metadata build rate-limited token={} remaining_ms={} err={}",
                            order.token_id,
                            remaining_ms.max(0),
                            first_anyhow
                        );
                    }
                    if metadata_policy.require_cached_order_metadata
                        && !metadata_policy.allow_hot_metadata_prewarm
                    {
                        anyhow::bail!(
                            "Failed to build order with cached metadata only: {}",
                            first_err
                        );
                    }
                    self.invalidate_prewarmed_order_metadata(token_id).await;
                    let mut retry_builder = handle
                        .client
                        .limit_order()
                        .token_id(token_id)
                        .size(size)
                        .price(price)
                        .side(side)
                        .order_type(effective_order_type.clone());
                    if matches!(effective_order_type, OrderType::GTD) {
                        let exp = expiration_dt.ok_or_else(|| {
                            anyhow::anyhow!("order_type=GTD requires expiration_ts or default TTL")
                        })?;
                        retry_builder = retry_builder.expiration(exp);
                    }
                    if let Some(post_only) = order.post_only {
                        retry_builder = retry_builder.post_only(post_only);
                    }
                    retry_builder.build().await.map_err(|retry_err| {
                        anyhow::anyhow!(
                            "Failed to build order: first={} retry={}",
                            first_err,
                            retry_err
                        )
                    })?
                }
            };
            build_order_ms += build_started.elapsed().as_millis() as i64;
            let sign_started = Instant::now();
            let signed = handle
                .client
                .sign_with_neg_risk(&handle.signer, signable, neg_risk)
                .await
                .context("Failed to sign order")?;
            sign_ms += sign_started.elapsed().as_millis() as i64;
            signed
        };
        let build_sign_ms = build_order_ms.saturating_add(sign_ms);
        let fallback_order_id = Self::fallback_order_id_from_signed_order(&signed_order, neg_risk);

        Ok(PreparedSignedOrder {
            signed_order,
            fallback_order_id,
            timing: PlaceOrderHandleTiming {
                prewarm_ms,
                prewarm_cache_hit,
                build_order_ms,
                sign_ms,
                build_sign_ms,
                post_order_ms: 0,
                local_order_post_ms: 0,
                local_order_post_attempts: 0,
                order_attribution_mode: String::new(),
                builder_code_configured: false,
                signed_size: None,
            },
            effective_order_type: effective_order_type.to_string(),
            token_id: order.token_id.clone(),
            side: order.side.clone(),
            size: if size != requested_size {
                size.normalize().to_string()
            } else {
                order.size.clone()
            },
            price: order.price.clone(),
        })
    }

    pub async fn cancel_order(&self, order_id: &str) -> Result<CancelOrdersResponse> {
        let attempts = Self::order_retry_attempts();
        let base_delay_ms = Self::order_retry_base_delay_ms();
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 1..=attempts {
            let handle = self.get_or_create_clob_client().await?;
            // Use batch cancel endpoint even for single-order requests.
            // CLOB single-order delete can return ambiguous "not found" responses for valid IDs.
            match handle.client.cancel_orders(&[order_id]).await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let err = anyhow::anyhow!(e.to_string());
                    let is_auth = Self::is_auth_error(&err);
                    let is_transient = Self::is_transient_order_error(&err);
                    if Self::should_invalidate_auth_cache(&err) {
                        self.invalidate_clob_client_cache().await;
                    }
                    if (is_auth || is_transient) && attempt < attempts {
                        let shift = attempt.saturating_sub(1).min(6);
                        let delay_ms = base_delay_ms.saturating_mul(1u64 << shift);
                        warn!(
                            "Transient cancel_order failure (attempt {}/{}): {}. Retrying in {}ms",
                            attempt, attempts, err, delay_ms
                        );
                        last_err = Some(err);
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        continue;
                    }
                    return Err(err).context("Failed to cancel order");
                }
            }
        }

        let err = last_err.unwrap_or_else(|| anyhow::anyhow!("cancel_order failed after retries"));
        Err(err).context("Failed to cancel order")
    }

    pub async fn get_order(&self, order_id: &str) -> Result<OpenOrderResponse> {
        if self.ws_enabled {
            if let Some(ws_state) = self.ws_state_snapshot().await {
                if let Some(snapshot) = ws_state
                    .get_order_status(order_id, self.ws_order_stale_ms)
                    .await
                {
                    return Ok(Self::open_order_from_ws_snapshot(snapshot));
                }
            }
        }

        let first_handle = self.get_or_create_clob_client().await?;
        match first_handle.client.order(order_id).await {
            Ok(v) => Ok(v),
            Err(e) => {
                let err = anyhow::anyhow!(e.to_string());
                if Self::should_invalidate_auth_cache(&err) {
                    self.invalidate_clob_client_cache().await;
                    let second_handle = self.get_or_create_clob_client().await?;
                    Ok(second_handle.client.order(order_id).await?)
                } else {
                    Err(err).context("Failed to fetch order")
                }
            }
        }
    }

    pub async fn get_last_trade_snapshot(&self, token_id: &str) -> Option<WsTradeSnapshot> {
        if !self.ws_enabled {
            return None;
        }
        let ws_state = self.ws_state_snapshot().await?;
        ws_state
            .get_last_trade(token_id, self.ws_market_stale_ms)
            .await
    }

    fn open_order_from_ws_snapshot(snapshot: WsOrderStatusSnapshot) -> OpenOrderResponse {
        let now = Utc::now();
        OpenOrderResponse::builder()
            .id(snapshot.order_id)
            .status(snapshot.status)
            .owner(polymarket_client_sdk_v2::auth::ApiKey::default())
            .maker_address(polymarket_client_sdk_v2::types::Address::ZERO)
            .market(snapshot.market)
            .asset_id(snapshot.asset_id)
            .side(snapshot.side)
            .original_size(snapshot.original_size.max(Decimal::ZERO))
            .size_matched(snapshot.size_matched.max(Decimal::ZERO))
            .price(snapshot.price.max(Decimal::ZERO))
            .associate_trades(Vec::new())
            .outcome(snapshot.outcome)
            .created_at(now)
            .expiration(now + chrono::Duration::minutes(5))
            .order_type(OrderType::GTC)
            .build()
    }

    pub async fn cancel_orders(&self, order_ids: &[&str]) -> Result<CancelOrdersResponse> {
        let attempts = Self::order_retry_attempts();
        let base_delay_ms = Self::order_retry_base_delay_ms();
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 1..=attempts {
            let handle = self.get_or_create_clob_client().await?;
            match handle.client.cancel_orders(order_ids).await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let err = anyhow::anyhow!(e.to_string());
                    let is_auth = Self::is_auth_error(&err);
                    let is_transient = Self::is_transient_order_error(&err);
                    if Self::should_invalidate_auth_cache(&err) {
                        self.invalidate_clob_client_cache().await;
                    }
                    if (is_auth || is_transient) && attempt < attempts {
                        let shift = attempt.saturating_sub(1).min(6);
                        let delay_ms = base_delay_ms.saturating_mul(1u64 << shift);
                        warn!(
                            "Transient cancel_orders failure (attempt {}/{}): {}. Retrying in {}ms",
                            attempt, attempts, err, delay_ms
                        );
                        last_err = Some(err);
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        continue;
                    }
                    return Err(err).context("Failed to cancel orders");
                }
            }
        }

        let err = last_err.unwrap_or_else(|| anyhow::anyhow!("cancel_orders failed after retries"));
        Err(err).context("Failed to cancel orders")
    }

    pub async fn cancel_all_orders(&self) -> Result<CancelOrdersResponse> {
        let attempts = Self::order_retry_attempts();
        let base_delay_ms = Self::order_retry_base_delay_ms();
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 1..=attempts {
            let handle = self.get_or_create_clob_client().await?;
            match handle.client.cancel_all_orders().await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let err = anyhow::anyhow!(e.to_string());
                    let is_auth = Self::is_auth_error(&err);
                    let is_transient = Self::is_transient_order_error(&err);
                    if Self::should_invalidate_auth_cache(&err) {
                        self.invalidate_clob_client_cache().await;
                    }
                    if (is_auth || is_transient) && attempt < attempts {
                        let shift = attempt.saturating_sub(1).min(6);
                        let delay_ms = base_delay_ms.saturating_mul(1u64 << shift);
                        warn!(
                            "Transient cancel_all_orders failure (attempt {}/{}): {}. Retrying in {}ms",
                            attempt, attempts, err, delay_ms
                        );
                        last_err = Some(err);
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        continue;
                    }
                    return Err(err).context("Failed to cancel all orders");
                }
            }
        }

        let err =
            last_err.unwrap_or_else(|| anyhow::anyhow!("cancel_all_orders failed after retries"));
        Err(err).context("Failed to cancel all orders")
    }

    pub async fn cancel_market_orders(&self, asset_id: &str) -> Result<CancelOrdersResponse> {
        let asset_u256 = Self::parse_u256_id(asset_id, "asset_id")?;
        let req = CancelMarketOrderRequest::builder()
            .asset_id(asset_u256)
            .build();
        let first_handle = self.get_or_create_clob_client().await?;
        match first_handle.client.cancel_market_orders(&req).await {
            Ok(v) => Ok(v),
            Err(e) => {
                let err = anyhow::anyhow!(e.to_string());
                if Self::should_invalidate_auth_cache(&err) {
                    self.invalidate_clob_client_cache().await;
                    let second_handle = self.get_or_create_clob_client().await?;
                    Ok(second_handle.client.cancel_market_orders(&req).await?)
                } else {
                    Err(err).context("Failed to cancel market orders")
                }
            }
        }
    }

    /// Discover current BTC or ETH 15-minute market
    /// Similar to main bot's discover_market function
    pub async fn discover_current_market(&self, asset: &str) -> Result<Option<String>> {
        let current_time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Calculate current 15-minute period
        let current_period = (current_time / 900) * 900;

        // Try to find market for current period and a few previous periods (in case market is slightly delayed)
        for offset in 0..=2 {
            let period_to_check = current_period - (offset * 900);
            let slug = format!("{}-updown-15m-{}", asset.to_lowercase(), period_to_check);

            // Try to get market by slug
            if let Ok(market) = self.get_market_by_slug(&slug).await {
                return Ok(Some(market.condition_id));
            }
        }

        // If slug-based discovery fails, try searching active markets
        if let Ok(markets) = self.get_all_active_markets(50).await {
            let asset_upper = asset.to_uppercase();
            for market in markets {
                // Check if this is a BTC/ETH 15-minute market
                if market
                    .slug
                    .contains(&format!("{}-updown-15m", asset.to_lowercase()))
                    || market
                        .question
                        .to_uppercase()
                        .contains(&format!("{} 15", asset_upper))
                {
                    return Ok(Some(market.condition_id));
                }
            }
        }

        Ok(None)
    }

    /// Get all tokens in portfolio with balance > 0
    /// Get all tokens in portfolio with balance > 0, checking recent markets (not just current)
    /// Checks current market and recent past markets (up to 10 periods = 2.5 hours) to find tokens from resolved markets
    pub async fn get_portfolio_tokens_all(
        &self,
        _btc_condition_id: Option<&str>,
        _eth_condition_id: Option<&str>,
    ) -> Result<Vec<(String, f64, String, String)>> {
        let mut tokens_with_balance = Vec::new();

        // Check BTC markets (current + recent past)
        println!("🔍 Scanning BTC markets (current + recent past)...");
        for offset in 0..=10 {
            // Check last 10 periods (2.5 hours)
            let current_time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let period_to_check = (current_time / 900) * 900 - (offset * 900);
            let slug = format!("btc-updown-15m-{}", period_to_check);

            if let Ok(market) = self.get_market_by_slug(&slug).await {
                let condition_id = market.condition_id.clone();
                println!(
                    "   📊 Checking BTC market: {} (period: {})",
                    &condition_id[..16],
                    period_to_check
                );

                if let Ok(market_details) = self.get_market(&condition_id).await {
                    for token in &market_details.tokens {
                        match self.check_balance_only(&token.token_id).await {
                            Ok(balance) => {
                                let balance_decimal =
                                    balance / rust_decimal::Decimal::from(1_000_000u64);
                                let balance_f64 = f64::try_from(balance_decimal).unwrap_or(0.0);
                                if balance_f64 > 0.0 {
                                    let description = format!(
                                        "BTC {} (period: {})",
                                        token.outcome, period_to_check
                                    );
                                    tokens_with_balance.push((
                                        token.token_id.clone(),
                                        balance_f64,
                                        description,
                                        condition_id.clone(),
                                    ));
                                    println!(
                                        "      ✅ Found token with balance: {} shares",
                                        balance_f64
                                    );
                                }
                            }
                            Err(_) => continue,
                        }
                    }
                }
            }
        }

        // Check ETH markets (current + recent past)
        println!("🔍 Scanning ETH markets (current + recent past)...");
        for offset in 0..=10 {
            // Check last 10 periods (2.5 hours)
            let current_time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let period_to_check = (current_time / 900) * 900 - (offset * 900);
            let slug = format!("eth-updown-15m-{}", period_to_check);

            if let Ok(market) = self.get_market_by_slug(&slug).await {
                let condition_id = market.condition_id.clone();
                println!(
                    "   📊 Checking ETH market: {} (period: {})",
                    &condition_id[..16],
                    period_to_check
                );

                if let Ok(market_details) = self.get_market(&condition_id).await {
                    for token in &market_details.tokens {
                        match self.check_balance_only(&token.token_id).await {
                            Ok(balance) => {
                                let balance_decimal =
                                    balance / rust_decimal::Decimal::from(1_000_000u64);
                                let balance_f64 = f64::try_from(balance_decimal).unwrap_or(0.0);
                                if balance_f64 > 0.0 {
                                    let description = format!(
                                        "ETH {} (period: {})",
                                        token.outcome, period_to_check
                                    );
                                    tokens_with_balance.push((
                                        token.token_id.clone(),
                                        balance_f64,
                                        description,
                                        condition_id.clone(),
                                    ));
                                    println!(
                                        "      ✅ Found token with balance: {} shares",
                                        balance_f64
                                    );
                                }
                            }
                            Err(_) => continue,
                        }
                    }
                }
            }
        }

        // Check Solana markets (current + recent past)
        println!("🔍 Scanning Solana markets (current + recent past)...");
        for offset in 0..=10 {
            // Check last 10 periods (2.5 hours)
            let current_time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let period_to_check = (current_time / 900) * 900 - (offset * 900);

            // Try both slug formats
            let slugs = vec![
                format!("solana-updown-15m-{}", period_to_check),
                format!("sol-updown-15m-{}", period_to_check),
            ];

            for slug in slugs {
                if let Ok(market) = self.get_market_by_slug(&slug).await {
                    let condition_id = market.condition_id.clone();
                    println!(
                        "   📊 Checking Solana market: {} (period: {})",
                        &condition_id[..16],
                        period_to_check
                    );

                    if let Ok(market_details) = self.get_market(&condition_id).await {
                        for token in &market_details.tokens {
                            match self.check_balance_only(&token.token_id).await {
                                Ok(balance) => {
                                    let balance_decimal =
                                        balance / rust_decimal::Decimal::from(1_000_000u64);
                                    let balance_f64 = f64::try_from(balance_decimal).unwrap_or(0.0);
                                    if balance_f64 > 0.0 {
                                        let description = format!(
                                            "Solana {} (period: {})",
                                            token.outcome, period_to_check
                                        );
                                        tokens_with_balance.push((
                                            token.token_id.clone(),
                                            balance_f64,
                                            description,
                                            condition_id.clone(),
                                        ));
                                        println!(
                                            "      ✅ Found token with balance: {} shares",
                                            balance_f64
                                        );
                                    }
                                }
                                Err(_) => continue,
                            }
                        }
                    }
                    break; // Found a valid market, no need to try other slug format
                }
            }
        }

        Ok(tokens_with_balance)
    }

    /// Fetch live wallet positions from Polymarket Data API and return only
    /// redeemable token balances (`redeemable=true`, `size>0`).
    fn resolve_data_api_wallet_address(&self, wallet_address: Option<&str>) -> Result<String> {
        if let Some(explicit_wallet) = wallet_address
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Ok(explicit_wallet.to_ascii_lowercase());
        }

        self.trading_account_address()
            .map(|value| value.to_ascii_lowercase())
            .context("wallet address is required for data-api query")
    }

    /// Fetch live wallet positions from Polymarket Data API.
    pub async fn get_wallet_positions_live(
        &self,
        wallet_address: Option<&str>,
    ) -> Result<Vec<Value>> {
        let wallet = self.resolve_data_api_wallet_address(wallet_address)?;
        let attempts = Self::wallet_positions_retry_attempts();
        let retry_base_ms = Self::wallet_positions_retry_base_ms();
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 1..=attempts {
            match self.get_wallet_positions_live_once(wallet.as_str()).await {
                Ok(rows) => return Ok(rows),
                Err(err) => {
                    let with_attempt = err.context(format!(
                        "wallet positions scan failed for wallet {} (attempt {}/{})",
                        wallet, attempt, attempts
                    ));
                    last_err = Some(with_attempt);
                    if attempt < attempts {
                        let shift = attempt.saturating_sub(1).min(6);
                        let delay_ms = retry_base_ms.saturating_mul(1u64 << shift);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            anyhow::anyhow!(
                "wallet positions scan failed after {} attempts for wallet {}",
                attempts,
                wallet
            )
        }))
    }

    /// Data API v2 rows are snake_case. Existing consumers read the retired v1 camelCase names,
    /// so each row also gets those names. The v2 value always wins; a missing v2 field adds
    /// nothing.
    fn add_data_api_v1_aliases(row: &mut Value, aliases: &[(&str, &str)]) {
        let Some(object) = row.as_object_mut() else {
            return;
        };
        for (v2_key, v1_key) in aliases {
            if let Some(value) = object.get(*v2_key).cloned() {
                object.insert((*v1_key).to_string(), value);
            }
        }
    }

    /// Next cursor of a Data API v2 page, or None on the last page.
    fn data_api_v2_next_cursor(payload: &Value, label: &str) -> Result<Option<String>> {
        let pagination = payload
            .get("pagination")
            .with_context(|| format!("Missing {} pagination", label))?;
        let next = pagination
            .get("next_cursor")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        match pagination.get("has_more").and_then(Value::as_bool) {
            Some(false) => Ok(None),
            Some(true) => next
                .map(Some)
                .with_context(|| format!("{} has_more without next_cursor", label)),
            None => Ok(next),
        }
    }

    /// One wallet position scan on Data API v2 (`/v2/positions`, cursor paging). Keeps v1's
    /// one-token threshold, including archived winners. Default status OPEN also lists
    /// REDEEMABLE rows (checked live 1 Dec 2026).
    async fn get_wallet_positions_live_once(&self, wallet: &str) -> Result<Vec<Value>> {
        self.get_wallet_positions_v2_at(Self::data_api_base_url().as_str(), wallet)
            .await
    }

    async fn get_wallet_positions_v2_at(
        &self,
        data_api_base_url: &str,
        wallet: &str,
    ) -> Result<Vec<Value>> {
        let url = format!("{}/v2/positions", data_api_base_url.trim_end_matches('/'));
        let mut rows = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        for _ in 0..100 {
            let response = self
                .send_readonly_get_with_proxy_fallback(|client| {
                    let request = client
                        .get(url.as_str())
                        .header(reqwest::header::USER_AGENT, DATA_API_USER_AGENT)
                        .query(&[
                            ("user", wallet),
                            ("filter_type", "TOKENS"),
                            ("filter_amount", "1"),
                            ("include_archived", "true"),
                        ]);
                    match cursor.as_deref() {
                        Some(cursor) => request.query(&[("cursor", cursor)]),
                        None => request,
                    }
                })
                .await
                .context("Failed to fetch wallet positions")?;
            let status = response.status();
            let body = response
                .bytes()
                .await
                .context("Failed to read wallet positions response body")?;
            let body_preview = String::from_utf8_lossy(body.as_ref())
                .chars()
                .take(320)
                .collect::<String>();
            if !status.is_success() {
                anyhow::bail!(
                    "Failed to fetch wallet positions (status {}): {}",
                    status,
                    body_preview
                );
            }
            let payload: Value = serde_json::from_slice(body.as_ref()).with_context(|| {
                format!(
                    "Failed to parse wallet positions body ({} bytes): {}",
                    body.len(),
                    body_preview
                )
            })?;
            let page = payload
                .get("data")
                .and_then(Value::as_array)
                .with_context(|| {
                    format!(
                        "Unexpected wallet positions response: data must be an array: {}",
                        body_preview
                    )
                })?;
            // Missing v2 quantities/flags must fail the scan, not erase redeem candidates.
            for row in page {
                let has_text = |key: &str| {
                    row.get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .is_some_and(|v| !v.is_empty())
                };
                if !has_text("condition_id")
                    || !has_text("token_id")
                    || row
                        .get("current_size")
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite())
                        .is_none()
                    || row.get("redeemable").and_then(Value::as_bool).is_none()
                {
                    anyhow::bail!("Malformed v2 wallet position: {}", row);
                }
                let mut row = row.clone();
                Self::add_data_api_v1_aliases(&mut row, DATA_API_V2_POSITION_V1_ALIASES);
                rows.push(row);
            }
            let Some(next) = Self::data_api_v2_next_cursor(&payload, "wallet positions")? else {
                return Ok(rows);
            };
            if !seen_cursors.insert(next.clone()) {
                anyhow::bail!("Repeated wallet positions cursor");
            }
            cursor = Some(next);
        }
        anyhow::bail!("Wallet positions exceeded 100 pages");
    }

    /// Fetch live wallet positions from Polymarket Data API and return only
    /// redeemable token balances (`redeemable=true`, `size>0`).
    pub async fn get_wallet_redeemable_positions(
        &self,
        wallet_address: Option<&str>,
    ) -> Result<Vec<WalletRedeemablePosition>> {
        let rows = self.get_wallet_positions_live(wallet_address).await?;

        let mut out: Vec<WalletRedeemablePosition> = Vec::new();
        for row in &rows {
            let redeemable = row
                .get("redeemable")
                .and_then(|value| {
                    if let Some(v) = value.as_bool() {
                        Some(v)
                    } else if let Some(v) = value.as_i64() {
                        Some(v != 0)
                    } else if let Some(v) = value.as_u64() {
                        Some(v != 0)
                    } else {
                        value.as_str().and_then(|raw| {
                            let normalized = raw.trim().to_ascii_lowercase();
                            match normalized.as_str() {
                                "1" | "true" | "yes" | "on" => Some(true),
                                "0" | "false" | "no" | "off" => Some(false),
                                _ => None,
                            }
                        })
                    }
                })
                .unwrap_or(false);
            if !redeemable {
                continue;
            }
            let condition_id = value_string(row, &["condition_id", "conditionId"]);
            let token_id = value_string(row, &["token_id", "asset"]);
            let shares = value_f64(row, &["current_size", "size"]).unwrap_or(0.0);
            if condition_id.is_empty()
                || token_id.is_empty()
                || !shares.is_finite()
                || shares <= 0.0
            {
                continue;
            }
            out.push(WalletRedeemablePosition {
                condition_id,
                token_id,
                shares,
            });
        }
        Ok(out)
    }

    /// Automatically discovers current BTC and ETH markets if condition IDs are not provided
    pub async fn get_portfolio_tokens(
        &self,
        btc_condition_id: Option<&str>,
        eth_condition_id: Option<&str>,
    ) -> Result<Vec<(String, f64, String)>> {
        let mut tokens_with_balance = Vec::new();

        // Discover BTC market if not provided
        let btc_condition_id_owned: Option<String> = if let Some(id) = btc_condition_id {
            Some(id.to_string())
        } else {
            println!("🔍 Discovering current BTC 15-minute market...");
            match self.discover_current_market("BTC").await {
                Ok(Some(id)) => {
                    println!("   ✅ Found BTC market: {}", id);
                    Some(id)
                }
                Ok(None) => {
                    println!("   ⚠️  Could not find current BTC market");
                    None
                }
                Err(e) => {
                    eprintln!("   ❌ Error discovering BTC market: {}", e);
                    None
                }
            }
        };

        // Discover ETH market if not provided
        let eth_condition_id_owned: Option<String> = if let Some(id) = eth_condition_id {
            Some(id.to_string())
        } else {
            println!("🔍 Discovering current ETH 15-minute market...");
            match self.discover_current_market("ETH").await {
                Ok(Some(id)) => {
                    println!("   ✅ Found ETH market: {}", id);
                    Some(id)
                }
                Ok(None) => {
                    println!("   ⚠️  Could not find current ETH market");
                    None
                }
                Err(e) => {
                    eprintln!("   ❌ Error discovering ETH market: {}", e);
                    None
                }
            }
        };

        // Check BTC market tokens
        if let Some(ref btc_condition_id) = btc_condition_id_owned {
            println!(
                "📊 Checking BTC market tokens for condition: {}",
                btc_condition_id
            );
            if let Ok(btc_market) = self.get_market(btc_condition_id).await {
                println!(
                    "   ✅ Found {} tokens in BTC market",
                    btc_market.tokens.len()
                );
                for token in &btc_market.tokens {
                    println!(
                        "   🔍 Checking balance for token: {} ({})",
                        token.outcome,
                        &token.token_id[..16]
                    );
                    match self.check_balance_only(&token.token_id).await {
                        Ok(balance) => {
                            let balance_decimal =
                                balance / rust_decimal::Decimal::from(1_000_000u64);
                            let balance_f64 = f64::try_from(balance_decimal).unwrap_or(0.0);
                            println!("      Balance: {:.6} shares", balance_f64);
                            if balance_f64 > 0.0 {
                                tokens_with_balance.push((
                                    token.token_id.clone(),
                                    balance_f64,
                                    format!("BTC {}", token.outcome),
                                ));
                                println!("      ✅ Found token with balance!");
                            }
                        }
                        Err(e) => {
                            println!("      ⚠️  Failed to check balance: {}", e);
                            // Skip tokens that fail balance check (might not exist or network error)
                            continue;
                        }
                    }
                }
            } else {
                eprintln!("   ❌ Failed to fetch BTC market details");
            }
        }

        // Check ETH market tokens
        if let Some(ref eth_condition_id) = eth_condition_id_owned {
            println!(
                "📊 Checking ETH market tokens for condition: {}",
                eth_condition_id
            );
            if let Ok(eth_market) = self.get_market(eth_condition_id).await {
                println!(
                    "   ✅ Found {} tokens in ETH market",
                    eth_market.tokens.len()
                );
                for token in &eth_market.tokens {
                    println!(
                        "   🔍 Checking balance for token: {} ({})",
                        token.outcome,
                        &token.token_id[..16]
                    );
                    match self.check_balance_only(&token.token_id).await {
                        Ok(balance) => {
                            let balance_decimal =
                                balance / rust_decimal::Decimal::from(1_000_000u64);
                            let balance_f64 = f64::try_from(balance_decimal).unwrap_or(0.0);
                            println!("      Balance: {:.6} shares", balance_f64);
                            if balance_f64 > 0.0 {
                                tokens_with_balance.push((
                                    token.token_id.clone(),
                                    balance_f64,
                                    format!("ETH {}", token.outcome),
                                ));
                                println!("      ✅ Found token with balance!");
                            }
                        }
                        Err(e) => {
                            println!("      ⚠️  Failed to check balance: {}", e);
                            // Skip tokens that fail balance check
                            continue;
                        }
                    }
                }
            } else {
                eprintln!("   ❌ Failed to fetch ETH market details");
            }
        }

        Ok(tokens_with_balance)
    }

    /// Check pUSD collateral balance and allowance for buying tokens.
    /// Returns (collateral_balance, collateral_allowance) as Decimal values.
    /// For BUY orders, you need pUSD balance and allowance to the Exchange contract.
    async fn check_usdc_balance_allowance_inner(
        &self,
        sync_deposit_wallet: bool,
    ) -> Result<(rust_decimal::Decimal, rust_decimal::Decimal)> {
        // Use shared authenticated client and retry once to tolerate transient CLOB errors.
        // This avoids per-request re-auth churn on manual/open checks.
        use polymarket_client_sdk_v2::clob::types::request::BalanceAllowanceRequest;
        use polymarket_client_sdk_v2::clob::types::AssetType;
        let build_request = || {
            // For collateral (USDC), the API expects *no token_id/assetId*.
            // Setting token_id to the USDC ERC20 address triggers a 400 (assetId must be empty).
            BalanceAllowanceRequest::builder()
                .asset_type(AssetType::Collateral)
                .build()
        };

        let now_ms = Utc::now().timestamp_millis();
        let cached_snapshot = self.cached_usdc_balance_allowance.lock().await.clone();
        if let Some((cached_balance, cached_allowance, cached_ts_ms)) = cached_snapshot.as_ref() {
            if now_ms.saturating_sub(*cached_ts_ms) <= USDC_BALANCE_CACHE_HIT_TTL_MS {
                return Ok((cached_balance.clone(), cached_allowance.clone()));
            }
        }
        let retry_after_ms = *self.usdc_balance_allowance_retry_after_ms.lock().await;
        if retry_after_ms > now_ms {
            let remaining_ms = retry_after_ms.saturating_sub(now_ms);
            if let Some((cached_balance, cached_allowance, cached_ts_ms)) = cached_snapshot {
                let age_ms = now_ms.saturating_sub(cached_ts_ms);
                if age_ms <= USDC_BALANCE_CACHE_FALLBACK_TTL_MS {
                    log::debug!(
                        "pUSD balance check skipped during balance-allowance rate-limit backoff; using cached balance snapshot age_ms={} remaining_ms={}",
                        age_ms,
                        remaining_ms
                    );
                    return Ok((cached_balance, cached_allowance));
                }
            }
            anyhow::bail!(
                "pUSD balance-allowance rate-limit backoff active remaining_ms={}",
                remaining_ms
            );
        }

        // Singleflight gate: only one in-flight collateral balance+allowance call.
        let _singleflight_guard = self.usdc_balance_allowance_fetch_lock.lock().await;
        let now_ms = Utc::now().timestamp_millis();
        let cached_snapshot = self.cached_usdc_balance_allowance.lock().await.clone();
        if let Some((cached_balance, cached_allowance, cached_ts_ms)) = cached_snapshot.as_ref() {
            if now_ms.saturating_sub(*cached_ts_ms) <= USDC_BALANCE_CACHE_HIT_TTL_MS {
                return Ok((cached_balance.clone(), cached_allowance.clone()));
            }
        }
        let retry_after_ms = *self.usdc_balance_allowance_retry_after_ms.lock().await;
        if retry_after_ms > now_ms {
            let remaining_ms = retry_after_ms.saturating_sub(now_ms);
            if let Some((cached_balance, cached_allowance, cached_ts_ms)) = cached_snapshot.clone()
            {
                let age_ms = now_ms.saturating_sub(cached_ts_ms);
                if age_ms <= USDC_BALANCE_CACHE_FALLBACK_TTL_MS {
                    log::debug!(
                        "pUSD balance check skipped during balance-allowance rate-limit backoff after singleflight wait; using cached balance snapshot age_ms={} remaining_ms={}",
                        age_ms,
                        remaining_ms
                    );
                    return Ok((cached_balance, cached_allowance));
                }
            }
            anyhow::bail!(
                "pUSD balance-allowance rate-limit backoff active remaining_ms={}",
                remaining_ms
            );
        }

        if self.is_deposit_wallet_mode() && sync_deposit_wallet {
            if let Err(err) = self.update_balance_allowance_for_collateral(false).await {
                warn!(
                    "Failed to sync deposit-wallet pUSD balance/allowance cache before balance check: {}",
                    err
                );
            }
        }

        let handle = self
            .get_or_create_clob_client()
            .await
            .context("Failed to initialize CLOB client for pUSD balance check")?;

        let balance_allowance_result = match self
            .get_collateral_balance_allowance_response(&handle, build_request())
            .await
        {
            Ok(resp) => Ok(resp),
            Err(first_err) => {
                let first_is_rate_limited = Self::is_rate_limit_error(&first_err);
                let first_msg = first_err.to_string();
                let first_anyhow = anyhow::anyhow!(first_msg.clone());
                if first_is_rate_limited {
                    let retry_after_ms = self.set_usdc_balance_allowance_rate_limit_backoff().await;
                    let remaining_ms = retry_after_ms
                        .saturating_sub(Utc::now().timestamp_millis())
                        .max(0);
                    Err(anyhow::anyhow!(
                        "Failed to fetch pUSD balance and allowance (rate-limited; skipped immediate retry, backoff_ms={}, first_error='{}')",
                        remaining_ms,
                        first_msg
                    ))
                } else if Self::should_invalidate_auth_cache(&first_anyhow) {
                    warn!(
                        "pUSD balance check auth failure: {}. Re-authenticating once.",
                        first_msg
                    );
                    self.invalidate_clob_client_cache().await;
                    let fresh_handle = self
                        .get_or_create_clob_client()
                        .await
                        .context("Failed to re-authenticate CLOB client for pUSD balance check")?;
                    match self
                        .get_collateral_balance_allowance_response(&fresh_handle, build_request())
                        .await
                    {
                        Ok(resp) => Ok(resp),
                        Err(second_err) => {
                            let second_is_rate_limited = Self::is_rate_limit_error(&second_err);
                            let second_msg = second_err.to_string();
                            if second_is_rate_limited {
                                let retry_after_ms =
                                    self.set_usdc_balance_allowance_rate_limit_backoff().await;
                                let remaining_ms = retry_after_ms
                                    .saturating_sub(Utc::now().timestamp_millis())
                                    .max(0);
                                Err(anyhow::anyhow!(
                                    "Failed to fetch pUSD balance and allowance after auth refresh (rate-limited; backoff_ms={}, first_error='{}', second_error='{}')",
                                    remaining_ms,
                                    first_msg,
                                    second_msg
                                ))
                            } else {
                                Err(anyhow::anyhow!(
                                "Failed to fetch pUSD balance and allowance after auth refresh (first_error='{}', second_error='{}')",
                                first_msg,
                                    second_msg
                                ))
                            }
                        }
                    }
                } else {
                    match self
                        .get_collateral_balance_allowance_response(&handle, build_request())
                        .await
                    {
                        Ok(resp) => Ok(resp),
                        Err(second_err) => {
                            let second_is_rate_limited = Self::is_rate_limit_error(&second_err);
                            let second_msg = second_err.to_string();
                            if second_is_rate_limited {
                                let retry_after_ms =
                                    self.set_usdc_balance_allowance_rate_limit_backoff().await;
                                let remaining_ms = retry_after_ms
                                    .saturating_sub(Utc::now().timestamp_millis())
                                    .max(0);
                                Err(anyhow::anyhow!(
                                    "Failed to fetch pUSD balance and allowance after transient retry (rate-limited; backoff_ms={}, first_error='{}', second_error='{}')",
                                    remaining_ms,
                                    first_msg,
                                    second_msg
                                ))
                            } else {
                                Err(anyhow::anyhow!(
                                "Failed to fetch pUSD balance and allowance after transient retry (first_error='{}', second_error='{}')",
                                first_msg,
                                    second_msg
                                ))
                            }
                        }
                    }
                }
            }
        };

        let balance_allowance = match balance_allowance_result {
            Ok(resp) => resp,
            Err(err) => {
                if let Some((cached_balance, cached_allowance, cached_ts_ms)) = cached_snapshot {
                    let age_ms = now_ms.saturating_sub(cached_ts_ms);
                    if age_ms <= USDC_BALANCE_CACHE_FALLBACK_TTL_MS {
                        warn!(
                            "pUSD balance check failed; using cached balance snapshot age_ms={} error={}",
                            age_ms, err
                        );
                        *self.cached_usdc_balance_allowance.lock().await = Some((
                            cached_balance.clone(),
                            cached_allowance.clone(),
                            cached_ts_ms,
                        ));
                        return Ok((cached_balance, cached_allowance));
                    }
                }
                return Err(err);
            }
        };
        self.clear_usdc_balance_allowance_rate_limit_backoff().await;

        let balance = balance_allowance.balance;
        // Get allowance for the Exchange contract
        let config = contract_config(POLYGON, false)
            .ok_or_else(|| anyhow::anyhow!("Failed to get contract config"))?;
        let exchange_address = config.exchange_v2.unwrap_or(config.exchange);

        let allowance = balance_allowance.effective_allowance_for_exchange(exchange_address);
        if balance_allowance.allowance.is_none()
            && balance_allowance
                .allowances
                .get(&exchange_address)
                .and_then(|s| ClobBalanceAllowanceCompatResponse::parse_allowance_str(s))
                .unwrap_or(rust_decimal::Decimal::ZERO)
                <= rust_decimal::Decimal::ZERO
            && allowance > rust_decimal::Decimal::ZERO
        {
            warn!(
                "pUSD allowance for configured exchange {} missing/zero; using reported allowance fallback",
                exchange_address
            );
        }

        let exchange_v3_allowance = balance_allowance
            .allowances
            .get(&EXCHANGE_V3)
            .and_then(|raw| ClobBalanceAllowanceCompatResponse::parse_allowance_str(raw));
        *self.cached_usdc_exchange_v3_allowance.lock().await = exchange_v3_allowance;
        *self.cached_usdc_balance_allowance.lock().await = Some((
            balance.clone(),
            allowance.clone(),
            Utc::now().timestamp_millis(),
        ));

        Ok((balance, allowance))
    }

    pub async fn check_usdc_balance_allowance(
        &self,
    ) -> Result<(rust_decimal::Decimal, rust_decimal::Decimal)> {
        self.check_usdc_balance_allowance_inner(true).await
    }

    /// Check token balance only (for redemption/portfolio scanning)
    /// Returns balance as Decimal value
    /// This is faster than check_balance_allowance since it doesn't check allowances
    pub async fn check_balance_only(&self, token_id: &str) -> Result<rust_decimal::Decimal> {
        // Get balance using SDK (only balance, not allowance), using cached authenticated client.
        use polymarket_client_sdk_v2::clob::types::request::BalanceAllowanceRequest;
        let token_u256 = Self::parse_u256_id(token_id, "token_id")?;
        let build_request = || {
            BalanceAllowanceRequest::builder()
                .token_id(token_u256)
                .asset_type(Self::conditional_asset_type(token_u256))
                .build()
        };

        let handle = self
            .get_or_create_clob_client()
            .await
            .context("Failed to initialize CLOB client for balance check")?;

        let balance_allowance = match handle.client.balance_allowance(build_request()).await {
            Ok(resp) => resp,
            Err(first_err) => {
                let first_msg = first_err.to_string();
                let first_anyhow = anyhow::anyhow!(first_msg.clone());
                if Self::should_invalidate_auth_cache(&first_anyhow) {
                    warn!(
                        "balance check auth failure for token {}: {}. Re-authenticating once.",
                        token_id, first_msg
                    );
                    self.invalidate_clob_client_cache().await;
                    let fresh_handle = self
                        .get_or_create_clob_client()
                        .await
                        .context("Failed to re-authenticate CLOB client for balance check")?;
                    fresh_handle
                        .client
                        .balance_allowance(build_request())
                        .await
                        .context("Failed to fetch balance after client auth refresh")?
                } else {
                    // Non-auth errors are usually transient transport/rate-limit issues.
                    // Retry once with the same authenticated client to avoid auth-cache churn.
                    handle
                        .client
                        .balance_allowance(build_request())
                        .await
                        .context("Failed to fetch balance after transient retry")?
                }
            }
        };

        Ok(balance_allowance.balance)
    }

    /// Check token balance and allowance before selling
    /// Returns (balance, allowance) as Decimal values
    pub async fn check_balance_allowance(
        &self,
        token_id: &str,
    ) -> Result<(rust_decimal::Decimal, rust_decimal::Decimal)> {
        // Get balance and allowance using SDK, using cached authenticated client.
        use polymarket_client_sdk_v2::clob::types::request::BalanceAllowanceRequest;
        let token_u256 = Self::parse_u256_id(token_id, "token_id")?;
        let build_request = || {
            BalanceAllowanceRequest::builder()
                .token_id(token_u256)
                .asset_type(Self::conditional_asset_type(token_u256))
                .build()
        };

        let handle = self
            .get_or_create_clob_client()
            .await
            .context("Failed to initialize CLOB client for balance+allowance check")?;

        let balance_allowance = match handle.client.balance_allowance(build_request()).await {
            Ok(resp) => resp,
            Err(first_err) => {
                let first_msg = first_err.to_string();
                let first_anyhow = anyhow::anyhow!(first_msg.clone());
                if Self::should_invalidate_auth_cache(&first_anyhow) {
                    warn!(
                        "balance+allowance auth failure for token {}: {}. Re-authenticating once.",
                        token_id, first_msg
                    );
                    self.invalidate_clob_client_cache().await;
                    let fresh_handle = self.get_or_create_clob_client().await.context(
                        "Failed to re-authenticate CLOB client for balance+allowance check",
                    )?;
                    fresh_handle
                        .client
                        .balance_allowance(build_request())
                        .await
                        .context("Failed to fetch balance+allowance after client auth refresh")?
                } else {
                    // Non-auth errors should not tear down the shared auth client.
                    handle
                        .client
                        .balance_allowance(build_request())
                        .await
                        .context("Failed to fetch balance+allowance after transient retry")?
                }
            }
        };

        let balance = balance_allowance.balance;

        // Get contract config to check which contract address we should be checking allowance for
        let config = contract_config(POLYGON, false)
            .ok_or_else(|| anyhow::anyhow!("Failed to get contract config"))?;
        // Protocol V2 positions trade on Exchange V3 for both neg-risk and standard markets.
        let is_neg_risk = !is_v2_position_id(token_u256)
            && handle
                .client
                .neg_risk(token_u256)
                .await
                .context("Failed to resolve neg-risk status for token allowance check")?
                .neg_risk;
        let exchange_address = if is_v2_position_id(token_u256) {
            EXCHANGE_V3
        } else if is_neg_risk {
            let neg_risk_config = contract_config(POLYGON, true)
                .ok_or_else(|| anyhow::anyhow!("Failed to get neg risk contract config"))?;
            neg_risk_config
                .exchange_v2
                .unwrap_or(neg_risk_config.exchange)
        } else {
            config.exchange_v2.unwrap_or(config.exchange)
        };

        // Get allowance for the Exchange contract specifically
        let allowance = balance_allowance
            .allowances
            .get(&exchange_address)
            .and_then(|v| rust_decimal::Decimal::from_str(v).ok())
            .unwrap_or(rust_decimal::Decimal::ZERO);

        let allowance_diagnostics = std::env::var("EVPOLY_ALLOWANCE_DIAGNOSTICS")
            .ok()
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);

        if allowance_diagnostics {
            eprintln!(
                "   🔍 Checking allowances for {} contracts:",
                balance_allowance.allowances.len()
            );
            for (addr, allowance_str) in &balance_allowance.allowances {
                let allowance_val = rust_decimal::Decimal::from_str(allowance_str)
                    .unwrap_or(rust_decimal::Decimal::ZERO);
                let allowance_f64 =
                    f64::try_from(allowance_val / rust_decimal::Decimal::from(1_000_000u64))
                        .unwrap_or(0.0);
                let is_exchange = *addr == exchange_address;
                eprintln!(
                    "      {}: {:.6} shares {}",
                    if is_exchange {
                        "✅ Exchange"
                    } else {
                        "   Other"
                    },
                    allowance_f64,
                    if is_exchange {
                        format!("(matches Exchange: {:#x})", exchange_address)
                    } else {
                        format!("({:#x})", addr)
                    }
                );
            }

            // Optional on-chain approval diagnostics (disabled by default in hot paths).
            let is_approved_for_all = match self.check_is_approved_for_all().await {
                Ok(true) => {
                    eprintln!("   ✅ setApprovalForAll: SET (Exchange can spend all tokens)");
                    true
                }
                Ok(false) => {
                    eprintln!("   ❌ setApprovalForAll: NOT SET (Exchange cannot spend tokens)");
                    false
                }
                Err(e) => {
                    eprintln!("   ⚠️  Could not check setApprovalForAll: {}", e);
                    false
                }
            };

            if is_approved_for_all {
                eprintln!(
                    "   💡 Note: setApprovalForAll is SET - individual token allowance ({:.6}) doesn't matter for selling",
                    f64::try_from(allowance / rust_decimal::Decimal::from(1_000_000u64))
                        .unwrap_or(0.0)
                );
            }
        }

        Ok((balance, allowance))
    }

    async fn update_balance_allowance_cache(
        &self,
        token_id: Option<U256>,
        asset_type: AssetType,
        label: &str,
    ) -> Result<()> {
        use polymarket_client_sdk_v2::clob::types::request::UpdateBalanceAllowanceRequest;

        let request = if let Some(token_id) = token_id {
            UpdateBalanceAllowanceRequest::builder()
                .token_id(token_id)
                .asset_type(asset_type)
                .build()
        } else {
            UpdateBalanceAllowanceRequest::builder()
                .asset_type(asset_type)
                .build()
        };
        let handle = self
            .get_or_create_clob_client()
            .await
            .context("Failed to authenticate for update_balance_allowance")?;

        handle
            .client
            .update_balance_allowance(request)
            .await
            .with_context(|| format!("Failed to update balance/allowance cache for {}", label))?;

        Ok(())
    }

    /// Refresh cached allowance data for a specific outcome token before selling.
    ///
    /// Per Polymarket: setApprovalForAll() is general approval, but for selling you need
    /// CTF (outcome tokens) approval for CTF Exchange tracked **per token**. The system
    /// caches allowances per token. Calling update_balance_allowance refreshes the backend's
    /// cached allowance for this specific token, reducing "insufficient allowance" errors
    /// when placing the sell order immediately after.
    ///
    /// Call this right before place_market_order(..., "SELL", ...) for the token you're selling.
    pub async fn update_balance_allowance_for_sell(&self, token_id: &str) -> Result<()> {
        let token_u256 = Self::parse_u256_id(token_id, "token_id")?;
        self.update_balance_allowance_cache(
            Some(token_u256),
            Self::conditional_asset_type(token_u256),
            token_id,
        )
        .await
    }

    /// Get the CLOB contract address for Polygon using SDK's contract_config
    /// This is the Exchange contract address that needs to be approved via setApprovalForAll
    #[allow(dead_code)]
    fn get_clob_contract_address(&self) -> Result<String> {
        // Use SDK's contract_config to get the correct Exchange contract address
        let config = contract_config(POLYGON, false)
            .ok_or_else(|| anyhow::anyhow!("Failed to get contract config from SDK"))?;
        Ok(format!("{:#x}", config.exchange))
    }

    fn resolve_trading_account_address(&self) -> Result<AlloyAddress> {
        if let Some(funder_address) = self.resolve_clob_auth_config()?.0 {
            return Ok(funder_address);
        }
        let private_key = self
            .private_key
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Private key required to resolve account address"))?;
        let signer = LocalSigner::from_str(private_key)
            .context("Failed to create signer from private key")?
            .with_chain_id(Some(POLYGON));
        Ok(signer.address())
    }

    pub fn trading_account_address(&self) -> Result<String> {
        Ok(format!("{:#x}", self.resolve_trading_account_address()?))
    }

    fn auto_redeem_operator_address() -> Result<AlloyAddress> {
        Self::parse_hex_address(AUTO_REDEEM_OPERATOR_ADDRESS)
            .context("Failed to parse Polymarket auto-redeem operator address")
    }

    fn auto_redeem_status_value(
        account: AlloyAddress,
        ctf_contract: AlloyAddress,
        operator: AlloyAddress,
        enabled: bool,
    ) -> AutoRedeemApprovalStatus {
        AutoRedeemApprovalStatus {
            account: format!("{:#x}", account),
            ctf_contract: format!("{:#x}", ctf_contract),
            operator: format!("{:#x}", operator),
            enabled,
        }
    }

    pub async fn check_auto_redeem_approval(&self) -> Result<AutoRedeemApprovalStatus> {
        let account = self.resolve_trading_account_address()?;
        let ctf_contract = Self::current_ctf_contract_address()?;
        let operator = Self::auto_redeem_operator_address()?;

        let mut last_error: Option<anyhow::Error> = None;
        for rpc_url in Self::polygon_rpc_http_urls() {
            let provider = match ProviderBuilder::new().connect(rpc_url.as_str()).await {
                Ok(provider) => provider,
                Err(e) => {
                    last_error = Some(
                        anyhow::Error::new(e)
                            .context(format!("Failed to connect to Polygon RPC {}", rpc_url)),
                    );
                    continue;
                }
            };

            let ctf = IERC1155::new(ctf_contract, provider);
            match ctf.isApprovedForAll(account, operator).call().await {
                Ok(enabled) => {
                    return Ok(Self::auto_redeem_status_value(
                        account,
                        ctf_contract,
                        operator,
                        enabled,
                    ));
                }
                Err(e) => {
                    last_error = Some(anyhow::Error::new(e).context(format!(
                        "Failed to check auto-redeem approval via {}",
                        rpc_url
                    )));
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!("Failed to check auto-redeem approval: no usable Polygon RPC endpoint")
        }))
    }

    pub async fn ensure_auto_redeem_approval(
        &self,
        enabled: bool,
    ) -> Result<AutoRedeemApprovalStatus> {
        let current = self.check_auto_redeem_approval().await?;
        if current.enabled == enabled {
            return Ok(current);
        }
        self.set_auto_redeem_approval(enabled).await
    }

    pub async fn set_auto_redeem_approval(
        &self,
        enabled: bool,
    ) -> Result<AutoRedeemApprovalStatus> {
        let ctf_contract = Self::current_ctf_contract_address()?;
        let operator = Self::auto_redeem_operator_address()?;

        if self.sends_wallet_actions_via_relayer() {
            let call_data = Self::encode_set_approval_for_all_call_data(operator, enabled);
            let metadata = format!(
                "{} Polymarket auto-redeem approval for operator {:#x}",
                if enabled { "Enable" } else { "Disable" },
                operator
            );
            let relayer_request = self
                .build_relayer_request_for_calls(vec![(ctf_contract, call_data)], metadata.as_str())
                .await?;
            let _ = self
                .submit_relayer_redeem_request(relayer_request, "Auto-redeem approval", true)
                .await?;
            return self.check_auto_redeem_approval().await;
        }

        let private_key = self.private_key.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Private key required for direct auto-redeem approval")
        })?;
        let signer = LocalSigner::from_str(private_key)
            .context("Failed to create signer from private key")?
            .with_chain_id(Some(POLYGON));

        let mut provider_opt = None;
        let mut last_connect_error: Option<anyhow::Error> = None;
        for rpc_url in Self::polygon_rpc_http_urls() {
            match ProviderBuilder::new()
                .wallet(signer.clone())
                .connect(rpc_url.as_str())
                .await
            {
                Ok(provider) => {
                    provider_opt = Some(provider);
                    break;
                }
                Err(e) => {
                    last_connect_error = Some(
                        anyhow::Error::new(e)
                            .context(format!("Failed to connect to Polygon RPC {}", rpc_url)),
                    );
                }
            }
        }
        let provider = provider_opt.ok_or_else(|| {
            last_connect_error.unwrap_or_else(|| {
                anyhow::anyhow!("Failed to connect to Polygon RPC: no endpoint configured")
            })
        })?;

        let ctf = IERC1155::new(ctf_contract, provider);
        let tx = ctf
            .setApprovalForAll(operator, enabled)
            .send()
            .await
            .context("Auto-redeem setApprovalForAll send failed")?
            .watch()
            .await
            .context("Auto-redeem setApprovalForAll confirm failed")?;
        eprintln!("   Auto-redeem approval tx confirmed: {:#x}", tx);

        self.check_auto_redeem_approval().await
    }

    pub async fn get_user_activity(&self, user: &str, limit: usize) -> Result<Vec<Value>> {
        self.get_user_activity_v2_at(Self::data_api_base_url().as_str(), user, limit)
            .await
    }

    async fn get_user_activity_v2_at(
        &self,
        data_api_base_url: &str,
        user: &str,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let normalized_user = user.trim();
        if normalized_user.is_empty() {
            anyhow::bail!("activity user is empty");
        }
        let limit_clamped = limit.clamp(1, 1_000);
        let limit_str = limit_clamped.to_string();
        // Data API v2 `/v2/activity`: newest first, cursor paging, read until `limit` rows.
        let url = format!("{}/v2/activity", data_api_base_url.trim_end_matches('/'));
        let mut rows = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        for _ in 0..100 {
            let mut params = vec![("user", normalized_user)];
            match cursor.as_deref() {
                Some(cursor) => params.push(("cursor", cursor)),
                None => params.push(("limit", limit_str.as_str())),
            }
            let response = self
                .client
                .get(url.as_str())
                .header(reqwest::header::USER_AGENT, DATA_API_USER_AGENT)
                .query(&params)
                .send()
                .await
                .context("Failed to fetch user activity")?;
            let status = response.status();
            let body = response
                .text()
                .await
                .context("Failed to read user activity body")?;
            if !status.is_success() {
                anyhow::bail!(
                    "Failed to fetch user activity (status {}): {}",
                    status,
                    body.chars().take(320).collect::<String>()
                );
            }
            let parsed: Value = serde_json::from_str(&body).with_context(|| {
                format!(
                    "Failed to parse user activity response: {}",
                    body.chars().take(320).collect::<String>()
                )
            })?;
            let page = parsed
                .get("data")
                .and_then(Value::as_array)
                .context("Unexpected user activity response: data must be an array")?;
            if page.iter().any(|row| !row.is_object()) {
                anyhow::bail!("Malformed v2 user activity row");
            }
            let next = Self::data_api_v2_next_cursor(&parsed, "user activity")?;
            // Identical rows can be separate fills; keep them within the requested cap.
            for row in page.iter().take(limit_clamped - rows.len()) {
                let mut row = row.clone();
                Self::add_data_api_v1_aliases(&mut row, DATA_API_V2_ACTIVITY_V1_ALIASES);
                rows.push(row);
            }
            let Some(next) = next else {
                return Ok(rows);
            };
            if rows.len() >= limit_clamped {
                return Ok(rows);
            }
            if !seen_cursors.insert(next.clone()) {
                anyhow::bail!("Repeated user activity cursor");
            }
            cursor = Some(next);
        }
        anyhow::bail!("User activity exceeded 100 pages");
    }

    /// Get the CTF contract address for Polygon using SDK's contract_config
    /// This is where we call setApprovalForAll()
    #[allow(dead_code)]
    fn get_ctf_contract_address(&self) -> Result<String> {
        // Use SDK's contract_config to get the correct CTF contract address
        let config = contract_config(POLYGON, false)
            .ok_or_else(|| anyhow::anyhow!("Failed to get contract config from SDK"))?;
        Ok(format!("{:#x}", config.conditional_tokens))
    }

    /// Check if setApprovalForAll was already set for the Exchange contract
    /// Returns true if the Exchange is already approved to manage all tokens
    pub async fn check_is_approved_for_all(&self) -> Result<bool> {
        let config = contract_config(POLYGON, false)
            .ok_or_else(|| anyhow::anyhow!("Failed to get contract config from SDK"))?;
        let neg_risk_config = contract_config(POLYGON, true)
            .ok_or_else(|| anyhow::anyhow!("Failed to get neg risk contract config from SDK"))?;

        let ctf_contract_address = config.conditional_tokens;
        let (_collateral_targets, operator_targets) = Self::trading_approval_targets(
            ctf_contract_address,
            config.exchange_v2.unwrap_or(config.exchange),
            neg_risk_config
                .exchange_v2
                .unwrap_or(neg_risk_config.exchange),
            neg_risk_config.neg_risk_adapter,
        );

        let account_to_check = self.resolve_trading_account_address()?;

        let mut last_error: Option<anyhow::Error> = None;
        for rpc_url in Self::polygon_rpc_http_urls() {
            let provider = match ProviderBuilder::new().connect(rpc_url.as_str()).await {
                Ok(provider) => provider,
                Err(e) => {
                    last_error = Some(
                        anyhow::Error::new(e)
                            .context(format!("Failed to connect to Polygon RPC {}", rpc_url)),
                    );
                    continue;
                }
            };

            let ctf = IERC1155::new(ctf_contract_address, provider);
            let mut rpc_failed = false;
            for (label, operator) in operator_targets.iter() {
                match ctf
                    .isApprovedForAll(account_to_check, *operator)
                    .call()
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => return Ok(false),
                    Err(e) => {
                        last_error = Some(anyhow::Error::new(e).context(format!(
                            "Failed to check isApprovedForAll for {} via {}",
                            label, rpc_url
                        )));
                        rpc_failed = true;
                        break;
                    }
                }
            }
            if !rpc_failed {
                return Ok(true);
            }
        }

        Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!(
                "Failed to check isApprovedForAll: no usable Polygon RPC endpoint available"
            )
        }))
    }

    /// Check all approvals for all contracts (like SDK's check_approvals example)
    /// Returns a vector of (contract_name, collateral_approved, ctf_approved) tuples
    pub async fn check_all_approvals(&self) -> Result<Vec<(String, bool, bool)>> {
        use polymarket_client_sdk_v2::types::address;

        const PUSD_ADDRESS: Address = address!("0xC011a7E12a19f7B1f670d46F03B03f3342E82DFB");

        let config = contract_config(POLYGON, false)
            .ok_or_else(|| anyhow::anyhow!("Failed to get contract config from SDK"))?;
        let neg_risk_config = contract_config(POLYGON, true)
            .ok_or_else(|| anyhow::anyhow!("Failed to get neg risk contract config from SDK"))?;

        let account_to_check = self.resolve_trading_account_address()?;

        let mut provider_opt = None;
        let mut last_connect_error: Option<anyhow::Error> = None;
        for rpc_url in Self::polygon_rpc_http_urls() {
            match ProviderBuilder::new().connect(rpc_url.as_str()).await {
                Ok(provider) => {
                    provider_opt = Some(provider);
                    break;
                }
                Err(e) => {
                    last_connect_error = Some(
                        anyhow::Error::new(e)
                            .context(format!("Failed to connect to Polygon RPC {}", rpc_url)),
                    );
                }
            }
        }
        let provider = provider_opt.ok_or_else(|| {
            last_connect_error.unwrap_or_else(|| {
                anyhow::anyhow!("Failed to connect to Polygon RPC: no endpoint configured")
            })
        })?;

        let usdc = IERC20::new(PUSD_ADDRESS, provider.clone());
        let ctf = IERC1155::new(config.conditional_tokens, provider.clone());
        let (_collateral_targets, operator_targets) = Self::trading_approval_targets(
            config.conditional_tokens,
            config.exchange_v2.unwrap_or(config.exchange),
            neg_risk_config
                .exchange_v2
                .unwrap_or(neg_risk_config.exchange),
            neg_risk_config.neg_risk_adapter,
        );

        let mut results = Vec::new();

        for (name, target) in &operator_targets {
            let usdc_approved = usdc
                .allowance(account_to_check, *target)
                .call()
                .await
                .map(|allowance| allowance > U256::ZERO)
                .unwrap_or(false);

            let ctf_approved = ctf
                .isApprovedForAll(account_to_check, *target)
                .call()
                .await
                .unwrap_or(false);

            results.push((name.to_string(), usdc_approved, ctf_approved));
        }

        Ok(results)
    }

    /// Approvals a trading wallet needs for CTF and Protocol V2 markets, per
    /// docs.polymarket.com/trading/wallets-auth.md: pUSD allowances for the V2 (Exchange V3),
    /// standard and neg-risk exchanges and the neg-risk adapters; outcome-token approvals on the
    /// Conditional Tokens contract and on the PositionManager (Exchange V3). The adapter rows
    /// need both 0xd91E... (docs approvals list) and 0xadA2... (neg-risk merge/redeem target);
    /// wallets set up on polymarket.com hold both. The set is the same for every wallet type.
    pub fn wallet_setup_approval_requirements() -> Result<Vec<WalletApprovalRequirement>> {
        let config = contract_config(POLYGON, false)
            .ok_or_else(|| anyhow::anyhow!("Failed to get contract config from SDK"))?;
        let neg_risk_config = contract_config(POLYGON, true)
            .ok_or_else(|| anyhow::anyhow!("Failed to get neg risk contract config from SDK"))?;
        let exchange = config
            .exchange_v2
            .ok_or_else(|| anyhow::anyhow!("SDK contract config has no CTF Exchange V2"))?;
        let neg_risk_exchange = neg_risk_config.exchange_v2.ok_or_else(|| {
            anyhow::anyhow!("SDK contract config has no Neg Risk CTF Exchange V2")
        })?;
        let mut adapters = Vec::new();
        if let Some(adapter) = neg_risk_config.neg_risk_adapter {
            adapters.push(("Neg Risk Adapter", adapter));
        }
        adapters.push((
            "NegRiskCtfCollateralAdapter",
            Self::parse_hex_address(POLYMARKET_NEG_RISK_CTF_COLLATERAL_ADAPTER_ADDRESS)?,
        ));
        let pusd = config.collateral;
        let conditional_tokens = config.conditional_tokens;
        let position_manager = Self::parse_hex_address(POLYMARKET_POSITION_MANAGER_ADDRESS)?;
        let v3 = ("Polymarket V2 Exchange", EXCHANGE_V3);
        let exchange = ("CTF Exchange", exchange);
        let neg_risk_exchange = ("Neg Risk CTF Exchange", neg_risk_exchange);
        let requirement =
            |name: &'static str,
             token_name: &'static str,
             token: AlloyAddress,
             operator_approval: bool,
             spenders: Vec<(&'static str, AlloyAddress)>| WalletApprovalRequirement {
                name,
                token_name,
                token,
                operator_approval,
                spenders,
            };
        Ok(vec![
            requirement(
                "pUSD allowance: Polymarket V2 Exchange",
                "pUSD",
                pusd,
                false,
                vec![v3],
            ),
            requirement(
                "pUSD allowance: CTF Exchange",
                "pUSD",
                pusd,
                false,
                vec![exchange],
            ),
            requirement(
                "pUSD allowance: Neg Risk CTF Exchange",
                "pUSD",
                pusd,
                false,
                vec![neg_risk_exchange],
            ),
            requirement(
                "pUSD allowance: Neg Risk Adapter",
                "pUSD",
                pusd,
                false,
                adapters.clone(),
            ),
            requirement(
                "PositionManager approval: Polymarket V2 Exchange",
                "PositionManager",
                position_manager,
                true,
                vec![v3],
            ),
            requirement(
                "Conditional Tokens approval: CTF Exchange",
                "Conditional Tokens",
                conditional_tokens,
                true,
                vec![exchange],
            ),
            requirement(
                "Conditional Tokens approval: Neg Risk CTF Exchange",
                "Conditional Tokens",
                conditional_tokens,
                true,
                vec![neg_risk_exchange],
            ),
            requirement(
                "Conditional Tokens approval: Neg Risk Adapter",
                "Conditional Tokens",
                conditional_tokens,
                true,
                adapters,
            ),
        ])
    }

    /// Folds per-spender approval reads into a status: a requirement is missing when any of its
    /// spenders lacks the approval, and each such spender becomes one call to send.
    fn wallet_approval_status_from_reads(
        account: String,
        requirements: &[WalletApprovalRequirement],
        approved: &[Vec<bool>],
    ) -> WalletApprovalStatus {
        let mut missing = Vec::new();
        let mut missing_calls = Vec::new();
        for (requirement, reads) in requirements.iter().zip(approved) {
            let mut requirement_missing = false;
            for ((spender_name, spender), approved) in requirement.spenders.iter().zip(reads) {
                if !approved {
                    requirement_missing = true;
                    missing_calls.push(WalletApprovalCall {
                        requirement: requirement.name,
                        token_name: requirement.token_name,
                        token: requirement.token,
                        spender_name,
                        spender: *spender,
                        operator_approval: requirement.operator_approval,
                    });
                }
            }
            if requirement_missing {
                missing.push(requirement.name.to_string());
            }
        }
        WalletApprovalStatus {
            account,
            missing,
            missing_calls,
        }
    }

    /// Read-only check (eth_call over the public Polygon RPC pool) of every approval in
    /// `wallet_setup_approval_requirements` for the trading wallet. Sends no transaction.
    pub async fn check_wallet_setup_approvals(&self) -> Result<WalletApprovalStatus> {
        let account = self.resolve_trading_account_address()?;
        let requirements = Self::wallet_setup_approval_requirements()?;
        let mut last_error: Option<anyhow::Error> = None;
        'rpc: for rpc_url in Self::polygon_rpc_http_urls() {
            let provider = match ProviderBuilder::new().connect(rpc_url.as_str()).await {
                Ok(provider) => provider,
                Err(e) => {
                    last_error = Some(
                        anyhow::Error::new(e)
                            .context(format!("Failed to connect to Polygon RPC {}", rpc_url)),
                    );
                    continue;
                }
            };
            let mut approved_reads: Vec<Vec<bool>> = Vec::with_capacity(requirements.len());
            for requirement in &requirements {
                let mut reads = Vec::with_capacity(requirement.spenders.len());
                for (_, spender) in &requirement.spenders {
                    let read: Result<bool> = if requirement.operator_approval {
                        let token = IERC1155::new(requirement.token, provider.clone());
                        match tokio::time::timeout(
                            WALLET_APPROVAL_RPC_CALL_TIMEOUT,
                            token.isApprovedForAll(account, *spender).call(),
                        )
                        .await
                        {
                            Ok(Ok(approved)) => Ok(approved),
                            Ok(Err(e)) => Err(anyhow::Error::new(e)),
                            Err(_) => Err(anyhow::anyhow!("RPC call timed out")),
                        }
                    } else {
                        let token = IERC20::new(requirement.token, provider.clone());
                        match tokio::time::timeout(
                            WALLET_APPROVAL_RPC_CALL_TIMEOUT,
                            token.allowance(account, *spender).call(),
                        )
                        .await
                        {
                            Ok(Ok(allowance)) => Ok(allowance > U256::ZERO),
                            Ok(Err(e)) => Err(anyhow::Error::new(e)),
                            Err(_) => Err(anyhow::anyhow!("RPC call timed out")),
                        }
                    };
                    match read {
                        Ok(approved) => reads.push(approved),
                        Err(e) => {
                            last_error = Some(e.context(format!(
                                "Failed to read {} via {}",
                                requirement.name, rpc_url
                            )));
                            continue 'rpc;
                        }
                    }
                }
                approved_reads.push(reads);
            }
            return Ok(Self::wallet_approval_status_from_reads(
                account.to_checksum(None),
                &requirements,
                &approved_reads,
            ));
        }
        Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!("Failed to check wallet approvals: no usable Polygon RPC endpoint")
        }))
    }

    /// Wallet type of the configured signature type, as the runtime resolves it:
    /// "eoa" | "proxy" | "safe" | "deposit" ("unknown" for an invalid POLY_SIGNATURE_TYPE).
    /// An unset type keeps the 2.6.3 default: Proxy when POLY_PROXY_WALLET_ADDRESS is set, else EOA.
    pub fn wallet_type_label(&self) -> &'static str {
        match self.signature_type {
            Some(0) => "eoa",
            Some(1) => "proxy",
            Some(2) => "safe",
            Some(3) => "deposit",
            Some(_) => "unknown",
            None if self.proxy_wallet_address.is_some() => "proxy",
            None => "eoa",
        }
    }

    /// Proxy, Safe and Deposit wallets send on-chain wallet actions through the relayer; an EOA
    /// sends them directly. Keyed on the wallet type, not on POLY_PROXY_WALLET_ADDRESS.
    fn sends_wallet_actions_via_relayer(&self) -> bool {
        WalletApprovalRoute::for_wallet_type(self.wallet_type_label())
            .is_some_and(WalletApprovalRoute::needs_relayer_key)
    }

    /// The signer (owner key) address and the trading wallet (funder) address, both EIP-55.
    /// Fails on a missing or invalid key and on an invalid wallet configuration.
    pub fn trading_wallet_addresses(&self) -> Result<(String, String)> {
        let signer = self.signer_address()?;
        let funder = self.resolve_trading_account_address()?;
        Ok((signer, funder.to_checksum(None)))
    }

    /// The signer (owner key) address, EIP-55. The error never echoes the key.
    pub fn signer_address(&self) -> Result<String> {
        let private_key = self.private_key.as_deref().ok_or_else(|| {
            anyhow::anyhow!("POLY_PRIVATE_KEY is not set (the wallet's signer/owner key)")
        })?;
        let signer = LocalSigner::from_str(private_key)
            .map_err(|_| anyhow::anyhow!("POLY_PRIVATE_KEY is not a valid private key"))?
            .address();
        Ok(signer.to_checksum(None))
    }

    /// "present" when RELAYER_API_KEY and RELAYER_API_KEY_ADDRESS are both set, "missing" when
    /// neither is; half a pair or an unparsable address is an error.
    pub fn relayer_key_status(&self) -> Result<&'static str> {
        Ok(if self.relayer_api_key_primary_credentials()?.is_some() {
            "present"
        } else {
            "missing"
        })
    }

    /// RELAYER_API_KEY_ADDRESS (EIP-55) when the relayer key pair is set; it must be the signer.
    pub fn relayer_api_key_address(&self) -> Result<Option<String>> {
        self.relayer_api_key_primary_credentials()?
            .map(|(_, address)| Ok(Self::parse_hex_address(address.as_str())?.to_checksum(None)))
            .transpose()
    }

    /// EVPOLY_AUTO_APPROVE (default true): send missing trading approvals at startup.
    /// false keeps the check-only warning.
    pub fn auto_approve_enabled() -> bool {
        Self::env_bool("EVPOLY_AUTO_APPROVE", true)
    }

    /// Decides what the startup wallet setup does with an approval check. Pure: no network.
    pub fn plan_wallet_setup(
        status: &WalletApprovalStatus,
        wallet_type: &str,
        relayer_key_present: bool,
        auto_approve: bool,
    ) -> WalletSetupPlan {
        if status.complete() {
            return WalletSetupPlan::Complete;
        }
        if !auto_approve {
            return WalletSetupPlan::CheckOnly;
        }
        let Some(route) = WalletApprovalRoute::for_wallet_type(wallet_type) else {
            return WalletSetupPlan::Unsupported;
        };
        if route.needs_relayer_key() && !relayer_key_present {
            return WalletSetupPlan::MissingRelayerKey;
        }
        WalletSetupPlan::Send {
            route,
            calls: status.missing_calls.clone(),
        }
    }

    /// POL still needed when `balance_wei` cannot pay `gas_units` at `max_fee_per_gas_wei`.
    fn eoa_approval_gas_shortfall(
        balance_wei: U256,
        gas_units: u64,
        max_fee_per_gas_wei: u128,
    ) -> Option<U256> {
        let needed = U256::from(gas_units).saturating_mul(U256::from(max_fee_per_gas_wei));
        (balance_wei < needed).then_some(needed)
    }

    fn format_pol_wei(wei: U256) -> String {
        let pol = Decimal::from_str(wei.to_string().as_str()).unwrap_or(Decimal::MAX)
            / Decimal::from(1_000_000_000_000_000_000u64);
        pol.round_dp(6).to_string()
    }

    /// Startup wallet setup, run once after authentication. Reads every trading approval; when
    /// some are missing and EVPOLY_AUTO_APPROVE is on (default), sends exactly the missing ones
    /// (Deposit Wallet: one relayer WALLET batch; Proxy/Safe: one relayer request; EOA: direct
    /// transactions after a POL gas check), then reads them again. Never fails the bot: a missing
    /// relayer key, no gas or a failed send logs one warning and a `wallet_setup_incomplete` event.
    pub async fn ensure_wallet_setup_at_startup(&self) {
        let auto_approve = Self::auto_approve_enabled();
        let wallet_type = self.wallet_type_label();
        let relayer_key = match self.relayer_key_status() {
            Ok(status) => status,
            Err(e) => {
                warn!("Relayer key configuration is invalid: {:#}", e);
                "missing"
            }
        };
        let relayer_key_needed = wallet_type != "eoa";
        let relayer_key_missing = relayer_key_needed && relayer_key != "present";
        let status = match self.check_wallet_setup_approvals().await {
            Ok(status) => status,
            Err(e) => {
                warn!(
                    "Could not read wallet approvals: {:#}. Orders may be rejected until the approvals are in place.",
                    e
                );
                return;
            }
        };
        let report = |status: &WalletApprovalStatus, reason: &str, hint: &str| {
            warn!(
                "Wallet setup incomplete for {} wallet {}: missing approvals [{}]{}. {}",
                wallet_type,
                status.account,
                status.missing.join(", "),
                if relayer_key_missing {
                    "; RELAYER_API_KEY/RELAYER_API_KEY_ADDRESS missing (needed for gasless approvals, redeem, merge and wrap)"
                } else {
                    ""
                },
                hint
            );
            log_event(
                "wallet_setup_incomplete",
                serde_json::json!({
                    "wallet_type": wallet_type,
                    "funder": status.account,
                    "missing_approvals": status.missing,
                    "relayer_key": relayer_key,
                    "relayer_key_needed": relayer_key_needed,
                    "auto_approve": auto_approve,
                    "reason": reason,
                    "hint": hint,
                }),
            );
        };
        let (route, calls) = match Self::plan_wallet_setup(
            &status,
            wallet_type,
            relayer_key == "present",
            auto_approve,
        ) {
            WalletSetupPlan::Complete => {
                if relayer_key_missing {
                    report(
                        &status,
                        "relayer_key_missing",
                        "Set RELAYER_API_KEY and RELAYER_API_KEY_ADDRESS (polymarket.com > Settings > API Keys) for gasless redeem, merge and wrap.",
                    );
                } else {
                    info!(
                        "Wallet setup check: {} wallet {} has all trading approvals",
                        wallet_type, status.account
                    );
                }
                return;
            }
            WalletSetupPlan::CheckOnly => {
                report(
                    &status,
                    "auto_approve_off",
                    "EVPOLY_AUTO_APPROVE=false: approvals are not sent; set it to true or finish the approval prompts on polymarket.com.",
                );
                return;
            }
            WalletSetupPlan::MissingRelayerKey => {
                report(
                    &status,
                    "relayer_key_missing",
                    "The bot sends missing approvals through the Polymarket relayer: set RELAYER_API_KEY and RELAYER_API_KEY_ADDRESS (polymarket.com > Settings > API Keys) and restart.",
                );
                return;
            }
            WalletSetupPlan::Unsupported => {
                report(
                    &status,
                    "unsupported_wallet_type",
                    "POLY_SIGNATURE_TYPE must be 0, 1, 2 or 3.",
                );
                return;
            }
            WalletSetupPlan::Send { route, calls } => (route, calls),
        };
        info!(
            "Wallet setup: sending {} missing approval(s) for {} wallet {} via {}",
            calls.len(),
            wallet_type,
            status.account,
            route.as_str()
        );
        match self
            .send_wallet_approval_calls(route, calls.as_slice(), wallet_type)
            .await
        {
            Ok(WalletApprovalSendOutcome::Sent) => {}
            Ok(WalletApprovalSendOutcome::InsufficientGas {
                balance_wei,
                needed_wei,
            }) => {
                report(
                    &status,
                    "insufficient_pol_for_gas",
                    format!(
                        "The EOA holds {} POL but the approval transactions need about {} POL for gas; send a little POL to {} and restart.",
                        Self::format_pol_wei(balance_wei),
                        Self::format_pol_wei(needed_wei),
                        status.account
                    )
                    .as_str(),
                );
                return;
            }
            Err(e) => {
                report(
                    &status,
                    "approval_send_failed",
                    format!("Sending approvals failed: {:#}", e).as_str(),
                );
                return;
            }
        }
        if let Err(e) = self.update_balance_allowance_for_collateral(true).await {
            warn!(
                "CLOB collateral allowance refresh after approvals failed: {:#}",
                e
            );
        }
        match self.check_wallet_setup_approvals().await {
            Ok(after) if after.complete() => info!(
                "Wallet setup: {} wallet {} now has all trading approvals",
                wallet_type, after.account
            ),
            Ok(after) => report(
                &after,
                "approvals_still_missing_after_send",
                "Approvals were sent but are not all visible yet; the next start checks again.",
            ),
            Err(e) => warn!("Could not re-read wallet approvals after sending: {:#}", e),
        }
    }

    /// Sends `calls` for the trading wallet over `route` and logs one `wallet_approval_sent`
    /// event per approval. Callers pass only missing approvals.
    async fn send_wallet_approval_calls(
        &self,
        route: WalletApprovalRoute,
        calls: &[WalletApprovalCall],
        wallet_type: &str,
    ) -> Result<WalletApprovalSendOutcome> {
        if calls.is_empty() {
            return Ok(WalletApprovalSendOutcome::Sent);
        }
        let log_sent = |call: &WalletApprovalCall,
                        relayer_transaction_id: Option<&str>,
                        transaction_hash: Option<&str>,
                        confirmed: bool| {
            info!(
                "Wallet approval sent: {} ({}) relayer_id={} tx={} confirmed={}",
                call.contract_label(),
                call.requirement,
                relayer_transaction_id.unwrap_or("-"),
                transaction_hash.unwrap_or("-"),
                confirmed
            );
            log_event(
                "wallet_approval_sent",
                serde_json::json!({
                    "wallet_type": wallet_type,
                    "route": route.as_str(),
                    "approval": call.requirement,
                    "contract": call.contract_label(),
                    "token": call.token.to_checksum(None),
                    "spender": call.spender.to_checksum(None),
                    "call": if call.operator_approval { "setApprovalForAll" } else { "approve" },
                    "relayer_transaction_id": relayer_transaction_id,
                    "transaction_hash": transaction_hash,
                    "confirmed": confirmed,
                }),
            );
        };
        if route != WalletApprovalRoute::DirectEoa {
            let batch: Vec<(AlloyAddress, String)> = calls
                .iter()
                .map(|call| (call.token, call.call_data()))
                .collect();
            let metadata = format!("Set {} missing trading approval(s)", calls.len());
            let relayer_request = self
                .build_relayer_request_for_calls(batch, metadata.as_str())
                .await?;
            let (relayer_transaction_id, response) = self
                .submit_relayer_request_tracked(relayer_request, "Relayer approvals batch")
                .await?;
            let transaction_hash = response
                .success
                .then_some(response.transaction_hash.as_deref())
                .flatten();
            for call in calls {
                log_sent(
                    call,
                    Some(relayer_transaction_id.as_str()),
                    transaction_hash,
                    response.success,
                );
            }
            return Ok(WalletApprovalSendOutcome::Sent);
        }

        use alloy::providers::Provider as _;
        let private_key = self
            .private_key
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Private key required for direct approval txs"))?;
        let signer = LocalSigner::from_str(private_key)
            .map_err(|_| anyhow::anyhow!("POLY_PRIVATE_KEY is not a valid private key"))?
            .with_chain_id(Some(POLYGON));
        let from = signer.address();
        let mut provider_opt = None;
        let mut last_connect_error: Option<anyhow::Error> = None;
        for rpc_url in Self::polygon_rpc_http_urls() {
            match ProviderBuilder::new()
                .wallet(signer.clone())
                .connect(rpc_url.as_str())
                .await
            {
                Ok(provider) => {
                    provider_opt = Some(provider);
                    break;
                }
                Err(e) => {
                    last_connect_error = Some(
                        anyhow::Error::new(e)
                            .context(format!("Failed to connect to Polygon RPC {}", rpc_url)),
                    );
                }
            }
        }
        let provider = provider_opt.ok_or_else(|| {
            last_connect_error.unwrap_or_else(|| {
                anyhow::anyhow!("Failed to connect to Polygon RPC: no endpoint configured")
            })
        })?;

        // Gas check first: nothing is sent unless the EOA can pay for every approval.
        let mut gas_units = 0u64;
        for call in calls {
            let estimate = if call.operator_approval {
                IERC1155::new(call.token, provider.clone())
                    .setApprovalForAll(call.spender, true)
                    .from(from)
                    .estimate_gas()
                    .await
            } else {
                IERC20::new(call.token, provider.clone())
                    .approve(call.spender, U256::MAX)
                    .from(from)
                    .estimate_gas()
                    .await
            }
            .with_context(|| format!("gas estimate failed for {}", call.contract_label()))?;
            gas_units = gas_units.saturating_add(estimate);
        }
        let fees = provider
            .estimate_eip1559_fees()
            .await
            .context("Failed to read Polygon gas fees")?;
        let balance_wei = provider
            .get_balance(from)
            .await
            .context("Failed to read the EOA POL balance")?;
        if let Some(needed_wei) =
            Self::eoa_approval_gas_shortfall(balance_wei, gas_units, fees.max_fee_per_gas)
        {
            return Ok(WalletApprovalSendOutcome::InsufficientGas {
                balance_wei,
                needed_wei,
            });
        }

        for call in calls {
            let pending = if call.operator_approval {
                IERC1155::new(call.token, provider.clone())
                    .setApprovalForAll(call.spender, true)
                    .send()
                    .await
            } else {
                IERC20::new(call.token, provider.clone())
                    .approve(call.spender, U256::MAX)
                    .send()
                    .await
            }
            .with_context(|| format!("approval send failed for {}", call.contract_label()))?;
            let transaction_hash = format!("{:#x}", pending.tx_hash());
            let receipt =
                tokio::time::timeout(WALLET_APPROVAL_EOA_RECEIPT_TIMEOUT, pending.get_receipt())
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "approval tx {} for {} not mined within {}s",
                            transaction_hash,
                            call.contract_label(),
                            WALLET_APPROVAL_EOA_RECEIPT_TIMEOUT.as_secs()
                        )
                    })?
                    .with_context(|| {
                        format!("approval receipt failed for {}", call.contract_label())
                    })?;
            if !receipt.status() {
                anyhow::bail!(
                    "approval tx {} for {} reverted",
                    transaction_hash,
                    call.contract_label()
                );
            }
            log_sent(call, None, Some(transaction_hash.as_str()), true);
        }
        Ok(WalletApprovalSendOutcome::Sent)
    }

    fn trading_approval_targets(
        ctf_contract_address: Address,
        exchange_address: Address,
        neg_risk_exchange_address: Address,
        neg_risk_adapter: Option<Address>,
    ) -> (Vec<(&'static str, Address)>, Vec<(&'static str, Address)>) {
        let mut collateral_targets: Vec<(&'static str, Address)> = vec![
            ("Conditional Tokens", ctf_contract_address),
            ("CTF Exchange", exchange_address),
            ("Neg Risk CTF Exchange", neg_risk_exchange_address),
        ];
        let mut operator_targets: Vec<(&'static str, Address)> = vec![
            ("CTF Exchange", exchange_address),
            ("Neg Risk CTF Exchange", neg_risk_exchange_address),
        ];

        if let Some(adapter) = neg_risk_adapter {
            collateral_targets.push(("Neg Risk Adapter", adapter));
            operator_targets.push(("Neg Risk Adapter", adapter));
        }

        (collateral_targets, operator_targets)
    }

    /// Sends every missing trading approval (`wallet_setup_approval_requirements`, the
    /// documented set) for the configured wallet: one relayer request for a Proxy, Safe or
    /// Deposit Wallet (needs the Relayer API key), direct transactions for an EOA (needs POL for
    /// gas). Nothing is sent when every approval is already in place.
    pub async fn set_all_trading_approvals(&self) -> Result<()> {
        let status = self.check_wallet_setup_approvals().await?;
        let wallet_type = self.wallet_type_label();
        if status.complete() {
            eprintln!(
                "All trading approvals are already set for {} wallet {}",
                wallet_type, status.account
            );
            return Ok(());
        }
        let route = WalletApprovalRoute::for_wallet_type(wallet_type).ok_or_else(|| {
            anyhow::anyhow!("Unsupported wallet type for approvals: {}", wallet_type)
        })?;
        eprintln!(
            "Setting {} missing approval(s) for {} wallet {} via {}",
            status.missing_calls.len(),
            wallet_type,
            status.account,
            route.as_str()
        );
        for call in &status.missing_calls {
            eprintln!("   - {} ({:#x})", call.contract_label(), call.spender);
        }
        match self
            .send_wallet_approval_calls(route, status.missing_calls.as_slice(), wallet_type)
            .await?
        {
            WalletApprovalSendOutcome::Sent => {}
            WalletApprovalSendOutcome::InsufficientGas {
                balance_wei,
                needed_wei,
            } => anyhow::bail!(
                "EOA {} holds {} POL; the approval transactions need about {} POL for gas",
                status.account,
                Self::format_pol_wei(balance_wei),
                Self::format_pol_wei(needed_wei)
            ),
        }
        if let Err(e) = self.update_balance_allowance_for_collateral(true).await {
            warn!(
                "CLOB collateral allowance refresh after approvals failed: {:#}",
                e
            );
        }
        eprintln!("Approvals sent");
        Ok(())
    }

    fn encode_set_approval_for_all_call_data(operator: AlloyAddress, approved: bool) -> String {
        let function_selector = Self::function_selector("setApprovalForAll(address,bool)");
        let mut encoded_params = Vec::with_capacity(64);

        let mut operator_bytes = [0u8; 32];
        operator_bytes[12..].copy_from_slice(operator.as_slice());
        encoded_params.extend_from_slice(&operator_bytes);

        let approved_num: u64 = if approved { 1 } else { 0 };
        encoded_params.extend_from_slice(&U256::from(approved_num).to_be_bytes::<32>());

        let mut call_data = function_selector.to_vec();
        call_data.extend_from_slice(&encoded_params);
        format!("0x{}", hex::encode(call_data))
    }

    fn encode_erc20_approve_call_data(spender: AlloyAddress, amount: U256) -> String {
        let function_selector = Self::function_selector("approve(address,uint256)");
        let mut encoded_params = Vec::with_capacity(64);

        let mut spender_bytes = [0u8; 32];
        spender_bytes[12..].copy_from_slice(spender.as_slice());
        encoded_params.extend_from_slice(&spender_bytes);
        encoded_params.extend_from_slice(&amount.to_be_bytes::<32>());

        let mut call_data = function_selector.to_vec();
        call_data.extend_from_slice(&encoded_params);
        format!("0x{}", hex::encode(call_data))
    }

    /// Token boundary guard: the CollateralOnramp only accepts USDC.e. Any other asset (in
    /// particular native USDC) must never be submitted.
    fn assert_onramp_wrap_asset_is_usdce(asset: AlloyAddress) -> Result<()> {
        let usdce = Self::current_usdce_collateral_address()?;
        if asset != usdce {
            anyhow::bail!(
                "refusing CollateralOnramp wrap for asset {:#x}: only USDC.e {:#x} is accepted",
                asset,
                usdce
            );
        }
        Ok(())
    }

    fn encode_collateral_onramp_wrap_call_data(
        asset: AlloyAddress,
        to: AlloyAddress,
        amount: U256,
    ) -> Result<String> {
        Self::assert_onramp_wrap_asset_is_usdce(asset)?;
        let function_selector = Self::function_selector("wrap(address,address,uint256)");
        let mut encoded_params = Vec::with_capacity(96);

        encoded_params.extend_from_slice(&Self::pad_address_32(asset));
        encoded_params.extend_from_slice(&Self::pad_address_32(to));
        encoded_params.extend_from_slice(&amount.to_be_bytes::<32>());

        let mut call_data = function_selector.to_vec();
        call_data.extend_from_slice(&encoded_params);
        Ok(format!("0x{}", hex::encode(call_data)))
    }

    /// Wrap USDC.e held by the configured proxy, safe or deposit wallet into pUSD through the
    /// V2 Collateral Onramp. Amount is in 6-decimal base units.
    pub async fn wrap_usdce_to_pusd_base_units(
        &self,
        amount_base_units: u128,
    ) -> Result<RedeemResponse> {
        use polymarket_client_sdk_v2::types::address;

        const COLLATERAL_ONRAMP: Address = address!("0x93070a847efEf7F70739046A929D47a521F5B8ee");

        if amount_base_units == 0 {
            anyhow::bail!("wrap amount must be greater than zero");
        }

        // The wallet that holds the USDC.e and receives the pUSD.
        let wallet = if self.signature_type == Some(3) {
            self.resolve_deposit_wallet_address()?
        } else {
            self.configured_proxy_wallet_address()?.ok_or_else(|| {
                anyhow::anyhow!("pUSD wrap currently requires POLY_PROXY_WALLET_ADDRESS")
            })?
        };
        let usdce = Self::current_usdce_collateral_address()?;
        let amount = U256::from(amount_base_units);

        let calls = vec![
            (
                usdce,
                Self::encode_erc20_approve_call_data(COLLATERAL_ONRAMP, amount),
            ),
            (
                COLLATERAL_ONRAMP,
                Self::encode_collateral_onramp_wrap_call_data(usdce, wallet, amount)?,
            ),
        ];
        let human_amount = Decimal::from(amount_base_units) / Decimal::from(1_000_000u64);
        let metadata = format!("Wrap {} USDC.e to pUSD", human_amount);
        let relayer_request = self
            .build_relayer_request_for_calls(calls, metadata.as_str())
            .await?;

        self.submit_relayer_redeem_request(relayer_request, "Relayer pUSD wrap", true)
            .await
    }

    /// Approve the CLOB contract for ALL conditional tokens using CTF contract's setApprovalForAll()
    /// This is the recommended way to avoid allowance errors for all tokens at once
    /// Based on SDK example: https://github.com/Polymarket/rs-clob-client/blob/main/examples/approvals.rs
    ///
    /// For proxy wallets: Uses Polymarket's relayer to execute the transaction (gasless)
    /// For EOA wallets: Uses direct RPC call
    ///
    /// IMPORTANT: The wallet that needs MATIC for gas:
    /// - If using proxy_wallet_address: Uses relayer (gasless, no MATIC needed)
    /// - If NOT using proxy_wallet_address: The wallet derived from private_key needs MATIC
    pub async fn set_approval_for_all_clob(&self) -> Result<()> {
        // Get addresses from SDK's contract_config
        // Based on SDK example: https://github.com/Polymarket/rs-clob-client/blob/main/examples/approvals.rs
        // - config.conditional_tokens = CTF contract (where we call setApprovalForAll)
        // - config.exchange_v2 = CTF Exchange V2 (the operator we approve)
        let config = contract_config(POLYGON, false)
            .ok_or_else(|| anyhow::anyhow!("Failed to get contract config from SDK"))?;

        let ctf_contract_address = config.conditional_tokens;
        let exchange_address = config.exchange_v2.unwrap_or(config.exchange);

        eprintln!("🔐 Setting approval for all tokens using CTF contract's setApprovalForAll()");
        eprintln!(
            "   CTF Contract (conditional_tokens): {:#x}",
            ctf_contract_address
        );
        eprintln!(
            "   CTF Exchange (exchange/operator): {:#x}",
            exchange_address
        );
        eprintln!(
            "   This will approve the Exchange contract to manage ALL your conditional tokens"
        );

        // Proxy, Safe and Deposit wallets use the relayer (gasless); an EOA uses a direct RPC call.
        if self.sends_wallet_actions_via_relayer() {
            eprintln!("   🔄 Using Polymarket relayer for the smart wallet (gasless transaction)");
            eprintln!("   Trading wallet: {}", self.trading_account_address()?);

            // Use relayer to execute setApprovalForAll from proxy wallet
            // Based on: https://docs.polymarket.com/developers/builders/relayer-client
            self.set_approval_for_all_via_relayer(ctf_contract_address, exchange_address)
                .await
        } else {
            eprintln!("   🔄 Using direct RPC call for EOA wallet");

            // Check if we have a private key (required for signing)
            let private_key = self.private_key.as_ref()
                .ok_or_else(|| anyhow::anyhow!("Private key is required for token approval. Set POLY_PRIVATE_KEY in .env or process env"))?;

            // Create signer from private key
            let signer = LocalSigner::from_str(private_key)
                .context("Failed to create signer from private key. Ensure private_key is a valid hex string.")?
                .with_chain_id(Some(POLYGON));

            let signer_address = signer.address();
            eprintln!(
                "   💰 Wallet that needs MATIC for gas: {:#x}",
                signer_address
            );

            // Use direct RPC call like SDK example (instead of relayer)
            // Based on: https://github.com/Polymarket/rs-clob-client/blob/main/examples/approvals.rs
            let mut provider_opt = None;
            let mut last_connect_error: Option<anyhow::Error> = None;
            for rpc_url in Self::polygon_rpc_http_urls() {
                match ProviderBuilder::new()
                    .wallet(signer.clone())
                    .connect(rpc_url.as_str())
                    .await
                {
                    Ok(provider) => {
                        provider_opt = Some(provider);
                        break;
                    }
                    Err(e) => {
                        last_connect_error = Some(
                            anyhow::Error::new(e)
                                .context(format!("Failed to connect to Polygon RPC {}", rpc_url)),
                        );
                    }
                }
            }
            let provider = provider_opt.ok_or_else(|| {
                last_connect_error.unwrap_or_else(|| {
                    anyhow::anyhow!("Failed to connect to Polygon RPC: no endpoint configured")
                })
            })?;

            // Create IERC1155 contract instance
            let ctf = IERC1155::new(ctf_contract_address, provider.clone());

            eprintln!("   📤 Sending setApprovalForAll transaction via direct RPC call...");

            // Call setApprovalForAll directly (like SDK example)
            let tx_hash = ctf
                .setApprovalForAll(exchange_address, true)
                .send()
                .await
                .context("Failed to send setApprovalForAll transaction")?
                .watch()
                .await
                .context("Failed to watch setApprovalForAll transaction")?;

            eprintln!("   ✅ Successfully sent setApprovalForAll transaction!");
            eprintln!("   Transaction Hash: {:#x}", tx_hash);

            Ok(())
        }
    }

    /// Set approval for all tokens via Polymarket relayer (for proxy wallets)
    /// Based on: https://docs.polymarket.com/developers/builders/relayer-client
    ///
    /// NOTE: For signature_type 2 (GNOSIS_SAFE), the relayer expects a complex Safe transaction format
    /// with nonce, Safe address derivation, struct hash signing, etc. This implementation uses a
    /// simpler format that may work for signature_type 1 (POLY_PROXY). If you get 400/401 errors
    /// with signature_type 2, the full Safe transaction flow needs to be implemented.
    async fn set_approval_for_all_via_relayer(
        &self,
        ctf_contract_address: Address,
        exchange_address: Address,
    ) -> Result<()> {
        // Check signature_type - warn if using GNOSIS_SAFE (type 2) as it may need different format
        if let Some(2) = self.signature_type {
            eprintln!("   ⚠️  Using signature_type 2 (GNOSIS_SAFE) - relayer may require Safe transaction format");
            eprintln!("   💡 If this fails, the full Safe transaction flow (nonce, Safe address, struct hash) may be needed");
        }

        // Function signature: setApprovalForAll(address operator, bool approved)
        // Function selector: keccak256("setApprovalForAll(address,bool)")[0:4] = 0xa22cb465
        let function_selector =
            hex::decode("a22cb465").context("Failed to decode function selector")?;

        // Encode parameters: (address operator, bool approved)
        let mut encoded_params = Vec::new();

        // Encode operator address (20 bytes, left-padded to 32 bytes)
        let mut operator_bytes = [0u8; 32];
        operator_bytes[12..].copy_from_slice(exchange_address.as_slice());
        encoded_params.extend_from_slice(&operator_bytes);

        // Encode approved (bool) - true = 1, padded to 32 bytes
        let approved_bytes = U256::from(1u64).to_be_bytes::<32>();
        encoded_params.extend_from_slice(&approved_bytes);

        // Combine function selector with encoded parameters
        let mut call_data = function_selector;
        call_data.extend_from_slice(&encoded_params);

        let call_data_hex = format!("0x{}", hex::encode(&call_data));

        eprintln!("   📝 Encoded call data: {}", call_data_hex);

        // Use relayer for gasless transaction. The /execute path returns 404; the
        // builder-relayer-client uses POST /submit. See: Polymarket/builder-relayer-client
        const RELAYER_SUBMIT: &str = "https://relayer-v2.polymarket.com/submit";

        eprintln!("   📤 Sending setApprovalForAll transaction via relayer (POST /submit)...");

        // Build PROXY relayer request (official format).
        let metadata = format!(
            "Set approval for all tokens - approve Exchange contract {:#x}",
            exchange_address
        );
        let relayer_request = self
            .build_proxy_relayer_request(
                ctf_contract_address,
                call_data_hex.as_str(),
                metadata.as_str(),
            )
            .await?;

        let body_string = serde_json::to_string(&relayer_request)
            .context("Failed to serialize relayer request")?;
        let (key, address) = self.relayer_api_key_primary_credentials()?.ok_or_else(|| {
            anyhow::anyhow!("Polymarket relayer API credentials are required for approvals")
        })?;
        let response_text = self
            .submit_relayer_redeem_request_with_api_key(
                RELAYER_SUBMIT,
                &body_string,
                "Trading approval",
                &key,
                &address,
            )
            .await?;
        // Parse relayer response
        let relayer_response: serde_json::Value =
            serde_json::from_str(&response_text).context("Failed to parse relayer response")?;

        let transaction_id = relayer_response["transactionID"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Missing transactionID in relayer response"))?;

        eprintln!("   ✅ Successfully sent setApprovalForAll transaction via relayer!");
        eprintln!("   Transaction ID: {}", transaction_id);
        eprintln!(
            "   💡 The relayer will execute this transaction from your proxy wallet (gasless)"
        );

        // Wait for transaction confirmation (like TypeScript SDK's response.wait())
        eprintln!("   ⏳ Waiting for transaction confirmation...");
        self.wait_for_relayer_transaction(transaction_id).await?;

        Ok(())
    }

    /// Wait for relayer transaction to be confirmed (like TypeScript SDK's response.wait())
    /// Polls the relayer status endpoint until transaction reaches STATE_CONFIRMED or STATE_FAILED
    async fn wait_for_relayer_transaction(&self, transaction_id: &str) -> Result<String> {
        // Based on TypeScript SDK pattern: response.wait() returns transactionHash
        // Relayer states: STATE_NEW, STATE_EXECUTED, STATE_MINED, STATE_CONFIRMED, STATE_FAILED, STATE_INVALID
        // Official endpoint expects query param: /transaction?id=<id>
        let status_url = "https://relayer-v2.polymarket.com/transaction";

        // Poll for transaction confirmation (with timeout)
        let max_wait_seconds = 120;
        let check_interval_seconds = 2;
        let start_time = std::time::Instant::now();

        loop {
            let elapsed = start_time.elapsed().as_secs();
            if elapsed >= max_wait_seconds {
                eprintln!(
                    "   ⏱️  Timeout waiting for relayer confirmation ({}s)",
                    max_wait_seconds
                );
                eprintln!("   💡 Transaction was submitted but confirmation timed out");
                eprintln!("   💡 Check status at: {}", status_url);
                anyhow::bail!(
                    "Relayer transaction confirmation timeout after {} seconds",
                    max_wait_seconds
                );
            }

            // Check transaction status
            match self
                .client
                .get(status_url)
                .query(&[("id", transaction_id)])
                .header("User-Agent", "polymarket-trading-bot/1.0")
                .send()
                .await
            {
                Ok(response) => {
                    if response.status().is_success() {
                        let status_text = response
                            .text()
                            .await
                            .context("Failed to read relayer status response")?;

                        let status_payload: serde_json::Value = serde_json::from_str(&status_text)
                            .context("Failed to parse relayer status response")?;
                        let status_data = status_payload
                            .as_array()
                            .and_then(|arr| arr.first())
                            .cloned()
                            .unwrap_or(status_payload);

                        let state = status_data["state"].as_str().unwrap_or("UNKNOWN");

                        match state {
                            "STATE_CONFIRMED" => {
                                let tx_hash =
                                    status_data["transactionHash"].as_str().unwrap_or("N/A");
                                eprintln!("   ✅ Transaction confirmed! Hash: {}", tx_hash);
                                return Ok(tx_hash.to_string());
                            }
                            "STATE_FAILED" | "STATE_INVALID" => {
                                let error_msg = status_data
                                    .get("errorMsg")
                                    .and_then(|v| v.as_str())
                                    .filter(|v| !v.trim().is_empty())
                                    .or_else(|| {
                                        status_data
                                            .get("metadata")
                                            .and_then(|v| v.as_str())
                                            .filter(|v| !v.trim().is_empty())
                                    })
                                    .unwrap_or("Transaction failed");
                                anyhow::bail!("Relayer transaction failed: {}", error_msg);
                            }
                            "STATE_NEW" | "STATE_EXECUTED" | "STATE_MINED" => {
                                eprintln!(
                                    "   ⏳ Transaction state: {} (elapsed: {}s)",
                                    state, elapsed
                                );
                                tokio::time::sleep(tokio::time::Duration::from_secs(
                                    check_interval_seconds,
                                ))
                                .await;
                                continue;
                            }
                            _ => {
                                eprintln!(
                                    "   ⏳ Transaction state: {} (elapsed: {}s)",
                                    state, elapsed
                                );
                                tokio::time::sleep(tokio::time::Duration::from_secs(
                                    check_interval_seconds,
                                ))
                                .await;
                                continue;
                            }
                        }
                    } else {
                        warn!(
                            "Failed to check relayer status (status: {}): will retry",
                            response.status()
                        );
                        tokio::time::sleep(tokio::time::Duration::from_secs(
                            check_interval_seconds,
                        ))
                        .await;
                        continue;
                    }
                }
                Err(e) => {
                    warn!("Failed to check relayer status: {} - will retry", e);
                    tokio::time::sleep(tokio::time::Duration::from_secs(check_interval_seconds))
                        .await;
                    continue;
                }
            }
        }
    }

    pub async fn check_relayer_transaction(&self, transaction_id: &str) -> Result<RedeemResponse> {
        match self.wait_for_relayer_transaction(transaction_id).await {
            Ok(tx_hash) => Ok(RedeemResponse {
                success: true,
                message: Some(format!(
                    "Relayer transaction confirmed. Transaction ID: {}",
                    transaction_id
                )),
                transaction_hash: Some(tx_hash),
                amount_redeemed: None,
            }),
            Err(e) => {
                let err_text = e.to_string().to_ascii_lowercase();
                if err_text.contains("timeout") {
                    Ok(RedeemResponse {
                        success: false,
                        message: Some(format!(
                            "Relayer transaction {} still pending confirmation",
                            transaction_id
                        )),
                        transaction_hash: Some(transaction_id.to_string()),
                        amount_redeemed: None,
                    })
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Fallback: Approve individual tokens (ETH Up/Down, BTC Up/Down) with large allowance
    /// This is used when setApprovalForAll fails via relayer
    /// Triggers SDK auto-approval by placing tiny test sell orders for each token
    pub async fn approve_individual_tokens(
        &self,
        eth_market_data: &crate::models::Market,
        btc_market_data: &crate::models::Market,
    ) -> Result<()> {
        eprintln!("🔄 Fallback: Approving individual tokens with large allowance...");

        // Get token IDs from current markets
        let eth_condition_id = &eth_market_data.condition_id;
        let btc_condition_id = &btc_market_data.condition_id;

        let mut token_ids = Vec::new();

        // Get ETH market tokens
        if let Ok(eth_details) = self.get_market(eth_condition_id).await {
            for token in &eth_details.tokens {
                token_ids.push((token.token_id.clone(), format!("ETH {}", token.outcome)));
            }
        }

        // Get BTC market tokens
        if let Ok(btc_details) = self.get_market(btc_condition_id).await {
            for token in &btc_details.tokens {
                token_ids.push((token.token_id.clone(), format!("BTC {}", token.outcome)));
            }
        }

        if token_ids.is_empty() {
            anyhow::bail!("Could not find any token IDs from current markets");
        }

        eprintln!("   Found {} tokens to approve", token_ids.len());

        // For each token, trigger SDK auto-approval by placing a tiny test sell order
        // The SDK will automatically approve with a large amount (typically max uint256)
        let mut success_count = 0;
        let mut fail_count = 0;

        for (token_id, description) in &token_ids {
            eprintln!("   🔐 Checking {} token balance...", description);

            // Check if user has balance for this token before attempting approval
            match self.check_balance_only(token_id).await {
                Ok(balance) => {
                    let balance_decimal = balance / rust_decimal::Decimal::from(1_000_000u64);
                    let balance_f64 = f64::try_from(balance_decimal).unwrap_or(0.0);

                    if balance_f64 == 0.0 {
                        eprintln!(
                            "   ⏭️  Skipping {} token - no balance (balance: 0)",
                            description
                        );
                        continue; // Skip tokens user doesn't own
                    }

                    eprintln!(
                        "   ✅ {} token has balance: {:.6} - triggering approval...",
                        description, balance_f64
                    );
                }
                Err(e) => {
                    eprintln!(
                        "   ⚠️  Could not check balance for {} token: {} - skipping",
                        description, e
                    );
                    continue; // Skip if we can't check balance
                }
            }

            // Place a tiny sell order (0.01 shares) to trigger SDK's auto-approval
            // This order will likely fail due to size, but it will trigger the approval process
            // Using 0.01 (minimum non-zero with 2 decimal places) instead of 0.000001 which rounds to 0.00
            match self
                .place_market_order(token_id, 0.01, "SELL", Some("FAK"))
                .await
            {
                Ok(_) => {
                    eprintln!("   ✅ {} token approved successfully", description);
                    success_count += 1;
                }
                Err(e) => {
                    // Check if it's an allowance error (which means approval was triggered)
                    let error_str = format!("{}", e);
                    if error_str.contains("balance") || error_str.contains("allowance") {
                        eprintln!("   ✅ {} token approval triggered (order failed but approval succeeded)", description);
                        success_count += 1;
                    } else {
                        eprintln!(
                            "   ⚠️  {} token approval failed: {}",
                            description, error_str
                        );
                        fail_count += 1;
                    }
                }
            }

            // Small delay between approvals
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
        }

        if success_count > 0 {
            eprintln!(
                "✅ Successfully approved {}/{} tokens with large allowance",
                success_count,
                token_ids.len()
            );
            if fail_count > 0 {
                eprintln!(
                    "   ⚠️  {} tokens failed to approve (will retry on sell if needed)",
                    fail_count
                );
            }
            Ok(())
        } else {
            anyhow::bail!(
                "Failed to approve any tokens. All {} attempts failed.",
                token_ids.len()
            )
        }
    }

    /// Place a market order (FOK/FAK) for immediate execution
    ///
    /// This is used for emergency selling or when you want immediate execution at market price.
    /// Equivalent to JavaScript: client.createAndPostMarketOrder(userMarketOrder)
    ///
    /// Market orders execute immediately at the best available price:
    /// - FOK (Fill-or-Kill): Order must fill completely or be cancelled
    /// - FAK (Fill-and-Kill): Order fills as much as possible, remainder is cancelled
    pub async fn place_market_order(
        &self,
        token_id: &str,
        amount: f64,
        side: &str,
        order_type: Option<&str>, // "FOK" or "FAK", defaults to FOK
    ) -> Result<OrderResponse> {
        // Check if we have a private key (required for signing)
        let private_key = self.private_key.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "Private key is required for order signing. Set POLY_PRIVATE_KEY in .env or process env"
            )
        })?;

        // Create signer from private key
        let signer = LocalSigner::from_str(private_key)
            .context("Failed to create signer from private key. Ensure private_key is a valid hex string.")?
            .with_chain_id(Some(POLYGON));

        let client = self
            .authenticate_clob_client(&signer)
            .await
            .context("Failed to authenticate with CLOB API. Check your API credentials.")?;

        // Convert order side string to SDK Side enum
        let side_enum = match side {
            "BUY" => Side::Buy,
            "SELL" => Side::Sell,
            _ => anyhow::bail!("Invalid order side: {}. Must be 'BUY' or 'SELL'", side),
        };

        // Convert order type (defaults to FOK for immediate execution)
        let order_type_enum = match order_type.unwrap_or("FOK") {
            "FOK" => OrderType::FOK,
            "FAK" => OrderType::FAK,
            _ => OrderType::FOK, // Default to FOK
        };

        use rust_decimal::prelude::*;
        use rust_decimal::{Decimal, RoundingStrategy};

        // Convert amount to Decimal
        // For BUY orders: round to 2 decimal places (USD requirement)
        // For SELL orders: round to 6 decimal places (reasonable precision for shares)
        let amount_decimal = if matches!(side_enum, Side::Buy) {
            // BUY: USD value - round to 2 decimal places (Polymarket requirement for USD)
            Decimal::from_f64_retain(amount)
                .ok_or_else(|| anyhow::anyhow!("Failed to convert amount to Decimal"))?
                .round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
        } else {
            // SELL: Shares - round to 2 decimal places (Amount::shares requires <= 2 decimal places)
            // Format to 2 decimal places and parse as Decimal
            let shares_str = format!("{:.2}", amount);
            Decimal::from_str(&shares_str).context(format!(
                "Failed to parse shares '{}' as Decimal",
                shares_str
            ))?
        };

        // For BUY orders, check pUSD collateral balance and allowance before placing order.
        if matches!(side_enum, Side::Buy) {
            if self.is_deposit_wallet_mode() {
                self.ensure_buy_collateral_ready(
                    amount_decimal,
                    "market BUY order",
                    Self::parse_u256_id(token_id, "token_id")?,
                )
                .await?;
            } else {
                self.check_legacy_market_buy_collateral(amount_decimal)
                    .await?;
            }
        }

        eprintln!(
            "📤 Creating and posting MARKET order: {} {:.2} {} (type: {:?})",
            side, amount_decimal, token_id, order_type_enum
        );

        // Use actual market order (not limit order)
        // Market orders don't require a price - they execute at the best available market price
        // The SDK handles the price automatically based on current market conditions
        //
        // IMPORTANT: For market orders:
        // - BUY: Use USD value (Amount::usdc) - amount is USD to spend
        // - SELL: Use shares (Amount::shares) - amount is number of shares to sell
        let amount = if matches!(side_enum, Side::Buy) {
            // BUY: amount is USD value to spend
            Amount::usdc(amount_decimal).context("Failed to create Amount from USD value")?
        } else {
            // SELL: amount is number of shares to sell (actual shares, not base units)
            // Ensure the Decimal is positive and non-zero
            if amount_decimal <= Decimal::ZERO {
                anyhow::bail!(
                    "Invalid shares amount: {}. Must be greater than 0.",
                    amount_decimal
                );
            }

            // Debug: Log the exact Decimal value being passed
            eprintln!(
                "   🔍 Creating Amount::shares with Decimal: {} (from f64: {})",
                amount_decimal, amount
            );
            eprintln!(
                "   🔍 Decimal scale: {} (Amount::shares requires <= 2)",
                amount_decimal.scale()
            );

            // Amount::shares() requires Decimal with <= 2 decimal places
            // Round to 2 decimal places if needed
            let rounded_shares = if amount_decimal.scale() > 2 {
                let rounded = amount_decimal.round_dp_with_strategy(
                    2,
                    rust_decimal::RoundingStrategy::MidpointAwayFromZero,
                );
                eprintln!(
                    "   🔄 Rounded from {} to {} (scale: {})",
                    amount_decimal,
                    rounded,
                    rounded.scale()
                );
                rounded
            } else {
                amount_decimal
            };

            // Ensure the Decimal is positive and non-zero
            if rounded_shares <= Decimal::ZERO {
                anyhow::bail!(
                    "Invalid shares amount: {}. Must be greater than 0.",
                    rounded_shares
                );
            }

            Amount::shares(rounded_shares)
                .context(format!("Failed to create Amount from shares: {}. Ensure the value is valid and has <= 2 decimal places.", rounded_shares))?
        };

        // Post order and capture detailed error information
        // For SELL orders, the SDK should handle token approval automatically on the first attempt
        // However, if it fails with allowance error, retry with increasing delays to allow SDK to approve
        // Each conditional token (BTC/ETH) is a separate ERC-20 contract and needs its own approval
        // For SELL orders, try posting with retries for allowance errors
        let mut retry_count = 0;
        let max_retries = if matches!(side_enum, Side::Sell) {
            3
        } else {
            1
        }; // Increased to 3 retries for SELL orders
        let token_id_u256 = Self::parse_u256_id(token_id, "token_id")?;

        let response = loop {
            // Rebuild order builder for each retry (since it's moved when building)
            let order_builder_retry = client
                .market_order()
                .token_id(token_id_u256)
                .amount(amount.clone())
                .side(side_enum)
                .order_type(order_type_enum.clone());

            // Build and sign the order (rebuild for each retry since SignedOrder doesn't implement Clone)
            let order_to_sign = order_builder_retry.build().await?;
            let signed_order = client
                .sign(&signer, order_to_sign)
                .await
                .context("Failed to sign market order")?;

            let result = client.post_order(signed_order).await;

            match result {
                Ok(resp) => {
                    // Success - break out of retry loop
                    break resp;
                }
                Err(e) => {
                    let primary_err = anyhow::anyhow!("{:?}", e);
                    if Self::is_no_match_fak_fok_error(&primary_err) {
                        info!(
                            "V2 market-order post rejected FAK/FOK without a match: {}",
                            e
                        );
                    }
                    let error_str = format!("{:?}", e);
                    // Separate balance errors from allowance errors
                    // Balance error: You don't own enough tokens (shouldn't retry)
                    // Allowance error: You own tokens but haven't approved contract (should retry - SDK may auto-approve)
                    let is_allowance_error = error_str.contains("allowance")
                        || (error_str.contains("not enough") && error_str.contains("allowance"));
                    let is_balance_error =
                        error_str.contains("balance") && !error_str.contains("allowance");

                    retry_count += 1;

                    // Log the error details
                    eprintln!(
                        "❌ Failed to post market order (attempt {}/{}). Error details: {:?}",
                        retry_count, max_retries, e
                    );
                    eprintln!("   Order details:");
                    eprintln!("      Token ID: {}", token_id);
                    eprintln!("      Side: {}", side);
                    eprintln!("      Amount: ${}", amount_decimal);
                    eprintln!(
                        "      Type: {:?} (Market order - price determined by market)",
                        order_type_enum
                    );

                    // Only retry for allowance errors on SELL orders (not balance errors)
                    // Balance errors mean you don't have the tokens - retrying won't help
                    // Allowance errors mean SDK may need time to auto-approve - retrying can help
                    // CRITICAL: Refresh backend's cached allowance before retrying
                    // The backend checks cached allowance, not on-chain approval directly
                    if is_allowance_error
                        && matches!(side_enum, Side::Sell)
                        && retry_count < max_retries
                    {
                        eprintln!("   ⚠️  Allowance error detected - refreshing backend cache before retry...");
                        eprintln!(
                            "   💡 Backend checks cached allowance, not on-chain approval directly"
                        );
                        if let Err(refresh_err) =
                            self.update_balance_allowance_for_sell(token_id).await
                        {
                            eprintln!(
                                "   ⚠️  Failed to refresh allowance cache: {} (retrying anyway)",
                                refresh_err
                            );
                        } else {
                            eprintln!("   ✅ Allowance cache refreshed - waiting 500ms for backend to process...");
                            // Give backend a moment to process the cache update
                            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                        }
                        // All retries wait 0.5s for selling
                        let wait_millis = 500;
                        eprintln!(
                            "   🔄 Waiting {}ms before retry (attempt {}/{})...",
                            wait_millis, retry_count, max_retries
                        );
                        tokio::time::sleep(tokio::time::Duration::from_millis(wait_millis)).await;
                        continue; // Retry the order
                    }

                    // For balance errors, don't retry - return error immediately
                    if is_balance_error {
                        anyhow::bail!(
                            "Insufficient token balance: {}\n\
                            Order details: Side={}, Amount={}, Token ID={}\n\
                            \n\
                            This is a portfolio balance issue - you don't own enough tokens.\n\
                            Retrying won't help. Please check your Polymarket portfolio.",
                            error_str,
                            side,
                            amount_decimal,
                            token_id
                        );
                    }

                    // DISABLED: If we've exhausted retries, try setApprovalForAll before giving up
                    // Temporarily disabled - approval functions are disabled throughout the codebase
                    // if is_allowance_error && matches!(side_enum, Side::Sell) && retry_count >= max_retries {
                    //     eprintln!("\n⚠️  Token allowance issue detected after {} attempts", retry_count);
                    //     eprintln!("   Attempting to approve all tokens using setApprovalForAll()...");
                    //
                    //     // Try to approve all tokens at once using setApprovalForAll
                    //     if let Err(approval_err) = self.set_approval_for_all_clob().await {
                    //         eprintln!("   ⚠️  Failed to set approval for all tokens: {}", approval_err);
                    //         eprintln!("   💡 Each conditional token (BTC/ETH) needs separate approval - SDK may have approved ETH but not BTC");
                    //         eprintln!("   This order will be retried on the next check cycle.");
                    //         eprintln!("   If it continues to fail, you may need to manually approve this token on Polymarket UI.");
                    //     } else {
                    //         eprintln!("   ✅ Successfully approved all tokens via setApprovalForAll()");
                    //         eprintln!("   💡 Retrying sell order after approval...");
                    //         // Wait a moment for approval to propagate
                    //         tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                    //         // Retry the order one more time after approval
                    //         continue;
                    //     }
                    // }

                    // Return the error - the bot will retry on the next check cycle
                    if is_allowance_error {
                        if matches!(side_enum, Side::Buy) {
                            // For BUY orders, this is a pUSD allowance issue.
                            anyhow::bail!(
                                "Insufficient pUSD allowance for BUY order: {}\n\
                                Order details: Side=BUY, Amount=${}, Token ID={}\n\
                                \n\
                                pUSD allowance issue - SDK may need more time to auto-approve pUSD.\n\
                                \n\
                                To fix:\n\
                                1. Check pUSD approval: cargo run --bin test_allowance -- --check\n\
                                2. Approve pUSD manually via Polymarket UI if needed\n\
                                3. Or wait for SDK to auto-approve (will retry on next cycle)\n\
                                \n\
                                This order will be retried on the next check cycle.",
                                error_str, amount_decimal, token_id
                            );
                        } else {
                            // For SELL orders, this is conditional token allowance issue
                            anyhow::bail!(
                                "Insufficient allowance: {}\n\
                                Order details: Side=SELL, Amount={}, Token ID={}\n\
                                \n\
                                Token allowance issue - SDK may need more time to auto-approve.\n\
                                This order will be retried on the next check cycle.",
                                error_str,
                                amount_decimal,
                                token_id
                            );
                        }
                    }

                    anyhow::bail!(
                        "Failed to post market order: {}\n\
                        Order details: Side={}, Amount={}, Token ID={}",
                        e,
                        side,
                        amount_decimal,
                        token_id
                    );
                }
            }
        };

        // Check if the response indicates failure even if the request succeeded
        if !response.success {
            let error_msg = response.error_msg.as_deref().unwrap_or("Unknown error");
            eprintln!("❌ Order rejected by API: {}", error_msg);
            eprintln!("   Order details:");
            eprintln!("      Token ID: {}", token_id);
            eprintln!("      Side: {}", side);
            eprintln!("      Amount: ${}", amount_decimal);
            eprintln!("      Type: Market order (price determined by market)");
            anyhow::bail!(
                "Order was rejected: {}\n\
                    Order details: Token ID={}, Side={}, Amount=${}",
                error_msg,
                token_id,
                side,
                amount_decimal
            );
        }

        // Convert SDK response to our OrderResponse format
        let normalized_order_id = Self::normalize_post_order_id(response.order_id.as_str());
        let order_response = OrderResponse {
            order_id: normalized_order_id.clone(),
            status: response.status.to_string(),
            message: if response.success {
                Some(
                    normalized_order_id
                        .as_deref()
                        .map(|order_id| {
                            format!("Market order executed successfully. Order ID: {}", order_id)
                        })
                        .unwrap_or_else(|| {
                            "Market order executed successfully. Order ID unavailable".to_string()
                        }),
                )
            } else {
                response.error_msg.clone()
            },
            making_amount: Some(response.making_amount.to_string()),
            taking_amount: Some(response.taking_amount.to_string()),
            trade_ids: response.trade_ids.clone(),
        };

        if normalized_order_id.is_some() {
            eprintln!(
                "✅ Market order executed successfully! Order ID: {}",
                response.order_id
            );
        } else {
            warn!("Market order succeeded but returned empty orderID from upstream");
        }

        Ok(order_response)
    }

    fn current_ctf_contract_address() -> Result<AlloyAddress> {
        let config = contract_config(POLYGON, false)
            .ok_or_else(|| anyhow::anyhow!("Failed to get contract config from SDK"))?;
        Ok(config.conditional_tokens)
    }

    fn current_usdce_collateral_address() -> Result<AlloyAddress> {
        AlloyAddress::parse_checksummed(POLYMARKET_USDCE_COLLATERAL_ADDRESS, None)
            .context("Failed to parse USDC.e collateral address")
    }

    fn current_neg_risk_ctf_collateral_adapter_address() -> Result<AlloyAddress> {
        AlloyAddress::parse_checksummed(POLYMARKET_NEG_RISK_CTF_COLLATERAL_ADAPTER_ADDRESS, None)
            .context("Failed to parse neg-risk CTF collateral adapter address")
    }

    /// Full Polymarket Protocol V2 id shape (docs.polymarket.com/resources/onchain-position-data):
    /// the reserved bits 40..=103 clear (the SDK `is_v2_position_id` test) and a current module
    /// id 1..=3 in the top byte. A keccak CTF condition or token id has this shape with odds of
    /// about 2^-70, and small test ids such as 1234 do not match.
    fn is_v2_shaped_id(id: U256) -> bool {
        let reserved_bits: U256 = U256::from(u64::MAX) << 40usize;
        (id & reserved_bits).is_zero() && (1..=3).contains(&id.to_be_bytes::<32>()[0])
    }

    /// True when `token_id` is a Polymarket Protocol V2 position id. Polymarket's AutoRedeemer
    /// collects V2 winnings, so the bot never redeems or merges these positions itself.
    pub fn is_v2_position_token_id(token_id: &str) -> bool {
        Self::parse_u256_id(token_id, "token_id")
            .map(Self::is_v2_shaped_id)
            .unwrap_or(false)
    }

    /// True for a redeem or merge target the bot leaves to Polymarket's AutoRedeemer: any V2
    /// token id given, or a V2 condition id. Callers skip it before any read, signing or relayer
    /// request. Logged once per condition.
    pub fn skip_v2_redeem_target(condition_id: &str, token_ids: &[&str]) -> bool {
        let clean = condition_id.trim();
        let condition = B256::from_str(clean.strip_prefix("0x").unwrap_or(clean))
            .ok()
            .map(|id| U256::from_be_slice(id.as_slice()));
        let v2 = token_ids
            .iter()
            .filter_map(|id| Self::parse_u256_id(id, "token_id").ok())
            .chain(condition)
            .any(Self::is_v2_shaped_id);
        if v2 {
            // Canonical key (lowercase, 0x-prefixed); the set is cleared at 10,000 entries.
            let key = format!(
                "0x{}",
                clean.trim_start_matches("0x").trim_start_matches("0X")
            )
            .to_ascii_lowercase();
            static LOGGED: OnceLock<std::sync::Mutex<HashSet<String>>> = OnceLock::new();
            let mut logged = LOGGED
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if logged.len() >= 10_000 {
                logged.clear();
            }
            if logged.insert(key.clone()) {
                info!("V2 position left to Polymarket auto-redemption: condition {key}");
            }
        }
        v2
    }

    /// `skip_v2_redeem_target` over every outcome token of a market already read.
    pub fn skip_v2_market(condition_id: &str, market: &MarketDetails) -> bool {
        let tokens: Vec<&str> = market
            .tokens
            .iter()
            .map(|token| token.token_id.as_str())
            .collect();
        Self::skip_v2_redeem_target(condition_id, &tokens)
    }

    /// Conditions of a wallet scan left to Polymarket auto-redemption: a V2 condition id, or a
    /// V2 token in ANY of that condition's rows. Every row of such a condition is skipped.
    pub fn v2_redeem_conditions(rows: &[WalletRedeemablePosition]) -> HashSet<String> {
        let mut tokens: HashMap<&str, Vec<&str>> = HashMap::new();
        for row in rows {
            tokens
                .entry(row.condition_id.as_str())
                .or_default()
                .push(row.token_id.as_str());
        }
        tokens
            .into_iter()
            .filter(|(condition_id, token_ids)| {
                Self::skip_v2_redeem_target(condition_id, token_ids)
            })
            .map(|(condition_id, _)| condition_id.to_string())
            .collect()
    }

    /// CTF (V1) calldata never carries a V2 condition id.
    fn ensure_ctf_condition_id(condition_id: B256) -> Result<()> {
        anyhow::ensure!(
            !Self::is_v2_shaped_id(U256::from_be_slice(condition_id.as_slice())),
            "refusing to encode Polymarket V2 condition {} as a CTF call",
            condition_id
        );
        Ok(())
    }

    fn function_selector(signature: &str) -> [u8; 4] {
        let hash = keccak256(signature.as_bytes());
        [hash[0], hash[1], hash[2], hash[3]]
    }

    fn current_collateral_token_address() -> Result<AlloyAddress> {
        AlloyAddress::parse_checksummed(POLYMARKET_PUSD_COLLATERAL_ADDRESS, None)
            .context("Failed to parse pUSD address")
    }

    fn encode_redeem_positions_call_data(
        condition_id: &str,
        collateral_token: AlloyAddress,
    ) -> Result<String> {
        let condition_id_clean = condition_id.strip_prefix("0x").unwrap_or(condition_id);
        let condition_id_b256 = B256::from_str(condition_id_clean).context(format!(
            "Failed to parse condition_id to B256: {}",
            condition_id
        ))?;
        Self::ensure_ctf_condition_id(condition_id_b256)?;
        let parent_collection_id = B256::ZERO;
        let index_sets = [U256::from(1), U256::from(2)];

        // redeemPositions(address,bytes32,bytes32,uint256[]) selector.
        let function_selector =
            Self::function_selector("redeemPositions(address,bytes32,bytes32,uint256[])");
        let mut encoded_params = Vec::new();

        let mut addr_bytes = [0u8; 32];
        addr_bytes[12..].copy_from_slice(collateral_token.as_slice());
        encoded_params.extend_from_slice(&addr_bytes);
        encoded_params.extend_from_slice(parent_collection_id.as_slice());
        encoded_params.extend_from_slice(condition_id_b256.as_slice());

        let array_offset = 32 * 4;
        encoded_params.extend_from_slice(&U256::from(array_offset).to_be_bytes::<32>());
        encoded_params.extend_from_slice(&U256::from(index_sets.len()).to_be_bytes::<32>());
        for idx in index_sets {
            encoded_params.extend_from_slice(&idx.to_be_bytes::<32>());
        }

        let mut call_data = function_selector.to_vec();
        call_data.extend_from_slice(&encoded_params);
        Ok(format!("0x{}", hex::encode(&call_data)))
    }

    /// V1 (CTF) redeem routing: a standard market redeems on Conditional Tokens with USDC.e
    /// collateral (its positions are USDC.e-backed); a neg-risk market goes through the
    /// NegRiskCtfCollateralAdapter with pUSD collateral. The retired Neg Risk Adapter is refused
    /// by the relayer.
    fn redeem_call(condition_id: &str, neg_risk: bool) -> Result<(AlloyAddress, String)> {
        if neg_risk {
            Ok((
                Self::current_neg_risk_ctf_collateral_adapter_address()?,
                Self::encode_redeem_positions_call_data(
                    condition_id,
                    Self::current_collateral_token_address()?,
                )?,
            ))
        } else {
            Ok((
                Self::current_ctf_contract_address()?,
                Self::encode_redeem_positions_call_data(
                    condition_id,
                    Self::current_usdce_collateral_address()?,
                )?,
            ))
        }
    }

    fn encode_merge_positions_call_data(
        condition_id: &str,
        pair_amount_shares: f64,
        collateral_token: AlloyAddress,
    ) -> Result<String> {
        let condition_id_clean = condition_id.strip_prefix("0x").unwrap_or(condition_id);
        let condition_id_b256 = B256::from_str(condition_id_clean).context(format!(
            "Failed to parse condition_id to B256: {}",
            condition_id
        ))?;
        Self::ensure_ctf_condition_id(condition_id_b256)?;
        let parent_collection_id = B256::ZERO;
        let partition = [U256::from(1), U256::from(2)];
        let amount_raw = (pair_amount_shares.max(0.0) * 1_000_000.0).floor();
        if !amount_raw.is_finite() || amount_raw < 1.0 {
            anyhow::bail!(
                "merge pair amount too small or invalid: pair_shares={}",
                pair_amount_shares
            );
        }
        let amount_raw_u128 = amount_raw as u128;

        // mergePositions(address,bytes32,bytes32,uint256[],uint256) selector.
        let function_selector =
            Self::function_selector("mergePositions(address,bytes32,bytes32,uint256[],uint256)");
        let mut encoded_params = Vec::new();

        let mut addr_bytes = [0u8; 32];
        addr_bytes[12..].copy_from_slice(collateral_token.as_slice());
        encoded_params.extend_from_slice(&addr_bytes);
        encoded_params.extend_from_slice(parent_collection_id.as_slice());
        encoded_params.extend_from_slice(condition_id_b256.as_slice());

        // Partition dynamic array offset (5 args in static head).
        let array_offset = 32 * 5;
        encoded_params.extend_from_slice(&U256::from(array_offset).to_be_bytes::<32>());
        encoded_params.extend_from_slice(&U256::from(amount_raw_u128).to_be_bytes::<32>());
        encoded_params.extend_from_slice(&U256::from(partition.len()).to_be_bytes::<32>());
        for idx in partition {
            encoded_params.extend_from_slice(&idx.to_be_bytes::<32>());
        }

        let mut call_data = function_selector.to_vec();
        call_data.extend_from_slice(&encoded_params);
        Ok(format!("0x{}", hex::encode(&call_data)))
    }

    /// V1 (CTF) merge routing, matching `redeem_call`.
    fn merge_call(
        condition_id: &str,
        pair_amount_shares: f64,
        neg_risk: bool,
    ) -> Result<(AlloyAddress, String)> {
        if neg_risk {
            Ok((
                Self::current_neg_risk_ctf_collateral_adapter_address()?,
                Self::encode_merge_positions_call_data(
                    condition_id,
                    pair_amount_shares,
                    Self::current_collateral_token_address()?,
                )?,
            ))
        } else {
            Ok((
                Self::current_ctf_contract_address()?,
                Self::encode_merge_positions_call_data(
                    condition_id,
                    pair_amount_shares,
                    Self::current_usdce_collateral_address()?,
                )?,
            ))
        }
    }

    async fn submit_relayer_redeem_request_with_api_key(
        &self,
        relayer_submit_url: &str,
        body_string: &str,
        context_label: &str,
        relayer_api_key: &str,
        relayer_api_key_address: &str,
    ) -> Result<String> {
        let response = self
            .client
            .post(relayer_submit_url)
            .header("User-Agent", "polymarket-trading-bot/1.0")
            .header("RELAYER_API_KEY", relayer_api_key)
            .header("RELAYER_API_KEY_ADDRESS", relayer_api_key_address)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .body(body_string.to_string())
            .send()
            .await
            .context(format!(
                "Failed to send {} request to relayer with user RELAYER_API_KEY",
                context_label
            ))?;
        let status = response.status();
        let response_text = response
            .text()
            .await
            .context("Failed to read relayer response")?;
        if !status.is_success() {
            anyhow::bail!(
                "{} failed (status {}): {}",
                context_label,
                status,
                &response_text[..200.min(response_text.len())]
            );
        }
        Ok(response_text)
    }

    async fn submit_relayer_redeem_request(
        &self,
        relayer_request: serde_json::Value,
        context_label: &str,
        _allow_relayer_api_key_fallback: bool,
    ) -> Result<RedeemResponse> {
        self.submit_relayer_request_tracked(relayer_request, context_label)
            .await
            .map(|(_, response)| response)
    }

    /// Submits a signed relayer request and waits for it; returns the relayer transaction id
    /// with the confirmation result.
    async fn submit_relayer_request_tracked(
        &self,
        relayer_request: serde_json::Value,
        context_label: &str,
    ) -> Result<(String, RedeemResponse)> {
        let (key, address) = self.relayer_api_key_primary_credentials()?.ok_or_else(|| {
            anyhow::anyhow!("This wallet operation requires your Polymarket RELAYER_API_KEY and RELAYER_API_KEY_ADDRESS. Configure them in wallet settings; EVPOLY onboarding is no longer used.")
        })?;
        let body = serde_json::to_string(&relayer_request)
            .context("Failed to serialize relayer request")?;
        let response_text = self
            .submit_relayer_redeem_request_with_api_key(
                "https://relayer-v2.polymarket.com/submit",
                &body,
                context_label,
                &key,
                &address,
            )
            .await?;
        let relayer_response: serde_json::Value =
            serde_json::from_str(&response_text).context("Failed to parse relayer response")?;
        let transaction_id = relayer_response["transactionID"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Missing transactionID in relayer response"))?;
        let response = self.check_relayer_transaction(transaction_id).await?;
        Ok((transaction_id.to_string(), response))
    }

    /// Redeem winning conditional tokens after market resolution.
    /// V2 positions are refused: Polymarket's AutoRedeemer collects them.
    pub async fn redeem_tokens(
        &self,
        condition_id: &str,
        token_id: &str,
        outcome: &str,
    ) -> Result<RedeemResponse> {
        if Self::skip_v2_redeem_target(condition_id, &[token_id]) {
            anyhow::bail!("V2 position left to Polymarket auto-redemption");
        }
        eprintln!(
            "🔄 Redeeming tokens for condition {} (outcome: {})",
            condition_id, outcome
        );
        let mut is_neg_risk = false;
        if let Ok(market) = self.get_market(condition_id).await {
            if Self::skip_v2_market(condition_id, &market) {
                anyhow::bail!("V2 position left to Polymarket auto-redemption");
            }
            is_neg_risk = market.neg_risk;
        }
        let (target, call_data_hex) = Self::redeem_call(condition_id, is_neg_risk)?;
        let context_label = if is_neg_risk {
            "Relayer neg-risk redemption"
        } else {
            "Relayer redemption"
        };
        let metadata = format!(
            "Redeem {} token for condition {} via {:#x}",
            outcome, condition_id, target
        );
        let relayer_request = self
            .build_relayer_request_for_calls(vec![(target, call_data_hex)], metadata.as_str())
            .await?;
        self.submit_relayer_redeem_request(relayer_request, context_label, true)
            .await
    }

    /// Batch redeem multiple resolved conditions in one relayer submit request.
    /// V2 conditions are skipped: Polymarket's AutoRedeemer collects them.
    pub async fn redeem_tokens_batch(
        &self,
        conditions: &[RedeemConditionRequest],
    ) -> Result<RedeemResponse> {
        if conditions.is_empty() {
            anyhow::bail!("redeem_tokens_batch called with empty conditions");
        }
        if conditions
            .iter()
            .all(|item| Self::skip_v2_redeem_target(item.condition_id.as_str(), &[]))
        {
            anyhow::bail!("V2 position left to Polymarket auto-redemption");
        }

        let mut seen: HashSet<String> = HashSet::new();
        let mut calls: Vec<(AlloyAddress, String)> = Vec::with_capacity(conditions.len());
        let mut label_preview: Vec<String> = Vec::new();
        for item in conditions {
            let normalized = item.condition_id.trim().to_string();
            if normalized.is_empty()
                || Self::skip_v2_redeem_target(normalized.as_str(), &[])
                || !seen.insert(normalized.clone())
            {
                continue;
            }
            let mut is_neg_risk = false;
            if let Ok(market) = self.get_market(normalized.as_str()).await {
                if Self::skip_v2_market(normalized.as_str(), &market) {
                    continue;
                }
                is_neg_risk = market.neg_risk;
            }
            calls.push(Self::redeem_call(normalized.as_str(), is_neg_risk)?);
            if label_preview.len() < 4 {
                label_preview.push(format!(
                    "{}:{}",
                    item.outcome_label,
                    &normalized[..normalized.len().min(10)]
                ));
            }
        }
        if calls.is_empty() {
            anyhow::bail!("redeem_tokens_batch has no unique V1 condition ids to submit");
        }

        let metadata = format!(
            "Batch redeem {} conditions [{}{}]",
            calls.len(),
            label_preview.join(","),
            if calls.len() > label_preview.len() {
                format!(",+{}", calls.len() - label_preview.len())
            } else {
                String::new()
            }
        );
        eprintln!(
            "🔄 Batch redeem submit: {} unique conditions in one relayer request",
            calls.len()
        );
        let relayer_request = self
            .build_relayer_request_for_calls(calls, metadata.as_str())
            .await?;
        self.submit_relayer_redeem_request(relayer_request, "Relayer batch redemption", true)
            .await
    }

    /// Merge complete sets of Up and Down tokens for a condition back into collateral.
    /// Burns `pair_amount_shares` of complete sets via mergePositions. V2 conditions are refused.
    pub async fn merge_complete_sets(
        &self,
        condition_id: &str,
        pair_amount_shares: f64,
    ) -> Result<RedeemResponse> {
        if Self::skip_v2_redeem_target(condition_id, &[]) {
            anyhow::bail!("V2 position left to Polymarket auto-redemption");
        }
        eprintln!(
            "🔄 Merging complete sets for condition {} (pair_shares: {:.6})",
            condition_id, pair_amount_shares
        );
        let mut is_neg_risk = false;
        if let Ok(market) = self.get_market(condition_id).await {
            if Self::skip_v2_market(condition_id, &market) {
                anyhow::bail!("V2 position left to Polymarket auto-redemption");
            }
            is_neg_risk = market.neg_risk;
        }
        let (target, call_data_hex) =
            Self::merge_call(condition_id, pair_amount_shares, is_neg_risk)?;
        let context_label = if is_neg_risk {
            "Relayer neg-risk merge"
        } else {
            "Relayer merge"
        };
        let metadata = format!(
            "Merge {:.6} complete sets for condition {} via {:#x}",
            pair_amount_shares, condition_id, target
        );
        let relayer_request = self
            .build_relayer_request_for_calls(vec![(target, call_data_hex)], metadata.as_str())
            .await?;
        self.submit_relayer_redeem_request(relayer_request, context_label, true)
            .await
    }

    pub async fn merge_complete_sets_batch(
        &self,
        conditions: &[MergeConditionRequest],
    ) -> Result<RedeemResponse> {
        if conditions.is_empty() {
            anyhow::bail!("merge_complete_sets_batch called with empty conditions");
        }
        if conditions
            .iter()
            .all(|item| Self::skip_v2_redeem_target(item.condition_id.as_str(), &[]))
        {
            anyhow::bail!("V2 position left to Polymarket auto-redemption");
        }
        let mut seen: HashSet<String> = HashSet::new();
        let mut calls: Vec<(AlloyAddress, String)> = Vec::with_capacity(conditions.len());
        let mut label_preview: Vec<String> = Vec::new();

        for item in conditions {
            let normalized = item.condition_id.trim().to_string();
            if normalized.is_empty()
                || !item.pair_shares.is_finite()
                || item.pair_shares <= 0.0
                || Self::skip_v2_redeem_target(normalized.as_str(), &[])
                || !seen.insert(normalized.clone())
            {
                continue;
            }

            let mut is_neg_risk = false;
            if let Ok(market) = self.get_market(normalized.as_str()).await {
                if Self::skip_v2_market(normalized.as_str(), &market) {
                    continue;
                }
                is_neg_risk = market.neg_risk;
            }
            calls.push(Self::merge_call(
                normalized.as_str(),
                item.pair_shares,
                is_neg_risk,
            )?);
            if label_preview.len() < 4 {
                label_preview.push(format!(
                    "{}:{:.3}",
                    &normalized[..normalized.len().min(10)],
                    item.pair_shares
                ));
            }
        }

        if calls.is_empty() {
            anyhow::bail!("merge_complete_sets_batch has no valid unique conditions to submit");
        }

        let metadata = format!(
            "Batch merge {} conditions [{}{}]",
            calls.len(),
            label_preview.join(","),
            if calls.len() > label_preview.len() {
                format!(",+{}", calls.len() - label_preview.len())
            } else {
                String::new()
            }
        );
        let relayer_request = self
            .build_relayer_request_for_calls(calls, metadata.as_str())
            .await?;
        self.submit_relayer_redeem_request(relayer_request, "Relayer batch merge", true)
            .await
    }
}

fn value_string(row: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| row.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .unwrap_or_default()
}

fn value_string_opt(row: &Value, keys: &[&str]) -> Option<String> {
    let value = value_string(row, keys);
    (!value.is_empty()).then_some(value)
}

fn value_f64(row: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| {
        let value = row.get(*key)?;
        if let Some(v) = value.as_f64() {
            return Some(v);
        }
        if let Some(v) = value.as_i64() {
            return Some(v as f64);
        }
        if let Some(v) = value.as_u64() {
            return Some(v as f64);
        }
        value
            .as_str()
            .and_then(|raw| raw.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
    })
}

fn rewards_market_entry_from_value(row: &Value) -> Option<RewardsMarketEntry> {
    let condition_id = value_string(
        row,
        &["condition_id", "conditionId", "condition", "conditionID"],
    );
    let market_slug = value_string(row, &["market_slug", "marketSlug", "slug"]);
    if condition_id.is_empty() && market_slug.is_empty() {
        return None;
    }

    let total_daily_rate = value_f64(row, &["total_daily_rate", "totalDailyRate"]);
    let native_daily_rate = value_f64(
        row,
        &[
            "native_daily_rate",
            "nativeDailyRate",
            "daily_rate",
            "dailyRate",
        ],
    );
    let sponsored_daily_rate = value_f64(row, &["sponsored_daily_rate", "sponsoredDailyRate"]);
    let rewards_rate = total_daily_rate
        .or(native_daily_rate)
        .or(sponsored_daily_rate);

    Some(RewardsMarketEntry {
        condition_id,
        market_slug,
        question: value_string_opt(row, &["question", "title"]),
        market_competitiveness: value_f64(
            row,
            &["market_competitiveness", "marketCompetitiveness"],
        ),
        rewards_max_spread: value_f64(row, &["rewards_max_spread", "rewardsMaxSpread"]),
        rewards_min_size: value_f64(row, &["rewards_min_size", "rewardsMinSize"]),
        rewards_config: rewards_rate
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|rate| {
                vec![RewardsConfigEntry {
                    rate_per_day: Some(rate),
                    start_date: None,
                    end_date: None,
                }]
            })
            .unwrap_or_default(),
        sponsored_daily_rate,
        native_daily_rate,
        total_daily_rate,
        sponsors_count: value_f64(row, &["sponsors_count", "sponsorsCount"]),
    })
}

fn reward_rate_from_gamma_row(row: &Value) -> f64 {
    let mut max_rate = 0.0_f64;

    if let Some(rewards_config) = row.get("rewards_config").and_then(Value::as_array) {
        for entry in rewards_config {
            if let Some(rate) = entry
                .get("rate_per_day")
                .and_then(Value::as_f64)
                .or_else(|| {
                    entry
                        .get("rate_per_day")
                        .and_then(Value::as_i64)
                        .map(|v| v as f64)
                })
            {
                if rate.is_finite() && rate > max_rate {
                    max_rate = rate;
                }
            }
        }
    }

    if let Some(clob_rewards) = row.get("clobRewards").and_then(Value::as_array) {
        for entry in clob_rewards {
            let rate = entry
                .get("rewardsDailyRate")
                .and_then(Value::as_f64)
                .or_else(|| {
                    entry
                        .get("rewardsDailyRate")
                        .and_then(Value::as_i64)
                        .map(|v| v as f64)
                })
                .or_else(|| value_f64(entry, &["rewards_daily_rate"]));
            if let Some(rate) = rate.filter(|v| v.is_finite() && *v > max_rate) {
                max_rate = rate;
            }
        }
    }

    max_rate
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn relayer_submit_keeps_local_payload_and_uses_only_user_api_credentials() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/submit", listener.local_addr().unwrap());
        let body = r#"{"type":"SAFE","signature":"local-signature","nonce":"7"}"#;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                request.extend_from_slice(&buf[..n]);
                if request.ends_with(body.as_bytes()) {
                    break;
                }
            }
            let request = String::from_utf8(request).unwrap();
            let headers = request
                .split("\r\n\r\n")
                .next()
                .unwrap()
                .to_ascii_lowercase();
            assert!(headers.starts_with("post /submit "));
            assert!(headers.contains("relayer_api_key: user-key"));
            assert!(headers
                .contains("relayer_api_key_address: 0x1111111111111111111111111111111111111111"));
            assert!(!headers.contains("poly_builder_"));
            assert_eq!(request.split("\r\n\r\n").nth(1), Some(body));
            socket.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndenied").await.unwrap();
        });
        let api = deposit_wallet_test_api();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            api.submit_relayer_redeem_request_with_api_key(
                &url,
                body,
                "test",
                "user-key",
                "0x1111111111111111111111111111111111111111",
            ),
        )
        .await
        .unwrap();
        assert!(result.unwrap_err().to_string().contains("403"));
        server.await.unwrap();
    }
    use alloy::dyn_abi::Eip712Domain;
    use alloy::primitives::Signature;
    use polymarket_client_sdk_v2::auth::Uuid;
    use polymarket_client_sdk_v2::clob::types::Order as ClobOrder;
    use std::borrow::Cow;

    fn start_clob_endgame_share_market_test_server(
        token_id: U256,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind endgame share server");
        let addr = listener.local_addr().expect("endgame share server addr");
        listener
            .set_nonblocking(true)
            .expect("endgame share server nonblocking");
        let token_id_text = token_id.to_string();
        let handle = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(10_000);
            let mut saw_version = false;
            let mut saw_neg_risk = false;
            let mut saw_book = false;
            loop {
                match listener.accept() {
                    Ok((mut stream, _addr)) => {
                        // Accepted sockets inherit the listener's non-blocking mode on Windows;
                        // read the request in blocking mode so it cannot race the client write.
                        stream
                            .set_nonblocking(false)
                            .expect("endgame share stream blocking");
                        let mut buf = [0_u8; 2048];
                        let n = std::io::Read::read(&mut stream, &mut buf)
                            .expect("read endgame share request");
                        let request = String::from_utf8_lossy(&buf[..n]);
                        let body = if request.starts_with("GET /version ") {
                            saw_version = true;
                            r#"{"version":2}"#.to_string()
                        } else if request.starts_with("GET /neg-risk?") {
                            saw_neg_risk = true;
                            r#"{"neg_risk":false}"#.to_string()
                        } else if request.starts_with("GET /book?") {
                            assert!(
                                request.contains(format!("token_id={token_id_text}").as_str()),
                                "unexpected book request: {request}"
                            );
                            saw_book = true;
                            format!(
                                r#"{{"market":"0xbd31dc8a20211944f6b70f31557f1001557b59905b7738480ca09bd4532f84af","asset_id":"{token_id_text}","timestamp":"1000","bids":[],"asks":[{{"price":"0.89","size":"100"}}],"min_order_size":"5","neg_risk":false,"tick_size":"0.01"}}"#
                            )
                        } else {
                            panic!("unexpected request: {request}");
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        std::io::Write::write_all(&mut stream, response.as_bytes())
                            .expect("write endgame share response");
                        if saw_version && saw_neg_risk && saw_book {
                            return;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            panic!("endgame share server did not receive expected requests");
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(err) => panic!("endgame share server accept failed: {err}"),
                }
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn best_bid_ask_from_orderbook_handles_worst_first_arrays() {
        let orderbook = OrderBook {
            bids: vec![
                OrderBookEntry {
                    price: rust_decimal::Decimal::new(1, 2), // 0.01
                    size: rust_decimal::Decimal::new(100, 0),
                },
                OrderBookEntry {
                    price: rust_decimal::Decimal::new(40, 2), // 0.40
                    size: rust_decimal::Decimal::new(100, 0),
                },
                OrderBookEntry {
                    price: rust_decimal::Decimal::new(25, 2), // 0.25
                    size: rust_decimal::Decimal::new(100, 0),
                },
            ],
            asks: vec![
                OrderBookEntry {
                    price: rust_decimal::Decimal::new(99, 2), // 0.99
                    size: rust_decimal::Decimal::new(100, 0),
                },
                OrderBookEntry {
                    price: rust_decimal::Decimal::new(62, 2), // 0.62
                    size: rust_decimal::Decimal::new(100, 0),
                },
                OrderBookEntry {
                    price: rust_decimal::Decimal::new(55, 2), // 0.55
                    size: rust_decimal::Decimal::new(100, 0),
                },
            ],
        };

        let (best_bid, best_ask) = PolymarketApi::best_bid_ask_from_orderbook(&orderbook);
        assert_eq!(best_bid, Some(rust_decimal::Decimal::new(40, 2)));
        assert_eq!(best_ask, Some(rust_decimal::Decimal::new(55, 2)));
    }

    #[test]
    fn binance_proxy_resolution_uses_short_interval_for_endgame_windows() {
        assert_eq!(
            PolymarketApi::binance_interval_for_proxy_resolution("ETH", "5m"),
            Some(("1s", 1))
        );
        assert_eq!(
            PolymarketApi::binance_interval_for_proxy_resolution("ETH", "15m"),
            Some(("1s", 1))
        );
        assert_eq!(
            PolymarketApi::binance_interval_for_proxy_resolution("ETH", "1h"),
            Some(("1m", 60))
        );
        assert_eq!(
            PolymarketApi::binance_interval_for_proxy_resolution("ETH", "4h"),
            Some(("1m", 60))
        );
        assert_eq!(
            PolymarketApi::binance_interval_for_proxy_resolution("ETH", "1d"),
            Some(("1h", 3_600))
        );
    }

    #[test]
    fn coinbase_proxy_resolution_uses_live_minute_buckets_for_endgame_windows() {
        assert_eq!(
            PolymarketApi::coinbase_granularity_for_proxy_resolution("5m"),
            Some(60)
        );
        assert_eq!(
            PolymarketApi::coinbase_granularity_for_proxy_resolution("15m"),
            Some(60)
        );
        assert_eq!(
            PolymarketApi::coinbase_granularity_for_proxy_resolution("1h"),
            Some(60)
        );
        assert_eq!(
            PolymarketApi::coinbase_granularity_for_proxy_resolution("4h"),
            Some(60)
        );
        assert_eq!(
            PolymarketApi::coinbase_granularity_for_proxy_resolution("1d"),
            Some(3_600)
        );
    }

    #[test]
    fn coinbase_query_timestamp_uses_utc_z_suffix() {
        assert_eq!(
            PolymarketApi::coinbase_query_timestamp(1_781_882_400).unwrap(),
            "2026-06-19T15:20:00Z"
        );
    }

    #[test]
    fn hype_binance_proxy_resolution_uses_futures_supported_minute_buckets() {
        assert_eq!(
            PolymarketApi::binance_interval_for_proxy_resolution("HYPE", "5m"),
            Some(("1m", 60))
        );
        assert_eq!(
            PolymarketApi::binance_interval_for_proxy_resolution("HYPE", "15m"),
            Some(("1m", 60))
        );
        assert_eq!(
            PolymarketApi::binance_interval_for_proxy_resolution("HYPE", "1d"),
            Some(("1h", 3_600))
        );
    }

    #[test]
    fn binance_open_close_excludes_next_period_boundary_candle() {
        let rows = vec![
            vec![
                serde_json::json!(1_000_i64),
                serde_json::json!("100.0"),
                Value::Null,
                Value::Null,
                serde_json::json!("101.0"),
            ],
            vec![
                serde_json::json!(2_000_i64),
                serde_json::json!("101.0"),
                Value::Null,
                Value::Null,
                serde_json::json!("102.0"),
            ],
            vec![
                serde_json::json!(3_000_i64),
                serde_json::json!("999.0"),
                Value::Null,
                Value::Null,
                serde_json::json!("999.0"),
            ],
        ];

        let open_close = PolymarketApi::binance_open_close_from_kline_rows(rows, 1_000, 3_000);

        assert_eq!(open_close, Some((100.0, 102.0)));
    }

    #[test]
    fn binance_open_close_requires_exact_open_candle() {
        let rows = vec![vec![
            serde_json::json!(2_000_i64),
            serde_json::json!("101.0"),
            Value::Null,
            Value::Null,
            serde_json::json!("102.0"),
        ]];

        let open_close = PolymarketApi::binance_open_close_from_kline_rows(rows, 1_000, 3_000);

        assert_eq!(open_close, None);
    }

    #[test]
    fn coinbase_open_close_requires_exact_open_candle() {
        let rows = vec![vec![
            serde_json::json!(2_000_i64),
            Value::Null,
            Value::Null,
            serde_json::json!(101.0),
            serde_json::json!(102.0),
        ]];

        let open_close = PolymarketApi::coinbase_open_close_from_candle_rows(rows, 1_000, 3_000);

        assert_eq!(open_close, None);
    }

    #[test]
    fn detects_fak_no_match_rejection() {
        let error = anyhow::anyhow!(
            "Failed to post V2 order: Status: error(400 Bad Request) making POST call to /order with {{\"error\":\"no orders found to match with FAK order. FAK orders are partially filled or killed if no match is found.\"}}"
        );
        assert!(PolymarketApi::is_no_match_fak_fok_error(&error));
    }

    #[test]
    fn deposit_wallet_auth_uses_poly1271_and_funder_precedence() {
        // POLY_DEPOSIT_WALLET_ADDRESS is the funder; POLY_FUNDER_WALLET_ADDRESS is an alias that
        // may repeat it in any hex case. Two different wallets are refused.
        let conflicting = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            Some("0x1111111111111111111111111111111111111111".to_string()),
            Some("0x2222222222222222222222222222222222222222".to_string()),
            Some("0x3333333333333333333333333333333333333333".to_string()),
            Some(3),
        );
        let error = conflicting
            .resolve_clob_auth_config()
            .expect_err("deposit wallet and alias disagree");
        assert!(error.to_string().contains("name different wallets"));

        let api = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            Some("0x1111111111111111111111111111111111111111".to_string()),
            Some("0x52908400098527886e0f7030069857d2e4169ee7".to_string()),
            Some("0x52908400098527886E0F7030069857D2E4169EE7".to_string()),
            Some(3),
        );

        let (funder, sig_type) = api.resolve_clob_auth_config().expect("auth config");
        assert_eq!(
            funder.expect("funder").to_checksum(None),
            "0x52908400098527886E0F7030069857D2E4169EE7"
        );
        assert_eq!(
            sig_type.expect("signature type") as u8,
            SignatureType::Poly1271 as u8
        );
        assert_eq!(
            api.resolve_relayer_wallet_mode()
                .expect("deposit wallet relayer mode"),
            "WALLET"
        );
    }

    #[test]
    fn deposit_wallet_signature_requires_funder() {
        let api = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            None,
            None,
            None,
            Some(3),
        );

        assert!(api.resolve_clob_auth_config().is_err());
    }

    #[test]
    fn deposit_wallet_fields_require_poly1271_when_signature_unset() {
        let api = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            Some("0x1111111111111111111111111111111111111111".to_string()),
            Some("0x2222222222222222222222222222222222222222".to_string()),
            None,
            None,
        );

        assert!(api.resolve_clob_auth_config().is_err());
        assert!(api.resolve_relayer_wallet_mode().is_err());
    }

    #[test]
    fn wallet_addresses_accept_any_hex_case_and_normalize_to_eip55() {
        // EIP-55 test vectors: all-lowercase and all-uppercase inputs normalize to the checksum.
        for (raw, checksummed) in [
            (
                "0xde709f2102306220921060314715629080e2fb77",
                "0xde709f2102306220921060314715629080e2fb77",
            ),
            (
                "0x5aaeb6053f3e94c9b9a09f33669435e7ef1beaed",
                "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed",
            ),
            (
                "0xFB6916095CA1DF60BB79CE92CE3EA74C37C5D359",
                "0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359",
            ),
        ] {
            let api = PolymarketApi::new(
                "https://gamma-api.polymarket.com".to_string(),
                "https://clob.polymarket.com".to_string(),
                None,
                None,
                Some(raw.to_string()),
                None,
                Some(3),
            );
            let (funder, _) = api.resolve_clob_auth_config().expect("any hex case");
            assert_eq!(funder.expect("funder").to_checksum(None), checksummed);
        }

        // Proxy/Safe addresses take any case as well.
        let proxy = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            Some("0x5aaeb6053f3e94c9b9a09f33669435e7ef1beaed".to_string()),
            None,
            None,
            Some(2),
        );
        let (funder, sig_type) = proxy.resolve_clob_auth_config().expect("safe config");
        assert_eq!(
            funder.expect("safe funder").to_checksum(None),
            "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed"
        );
        assert_eq!(
            sig_type.expect("sig") as u8,
            SignatureType::GnosisSafe as u8
        );
    }

    #[test]
    fn wallet_type_labels_cover_all_signature_types() {
        let api = |proxy: Option<&str>, sig: Option<u8>| {
            PolymarketApi::new(
                "https://gamma-api.polymarket.com".to_string(),
                "https://clob.polymarket.com".to_string(),
                None,
                proxy.map(str::to_string),
                None,
                None,
                sig,
            )
        };
        let proxy = Some("0x1111111111111111111111111111111111111111");
        assert_eq!(api(None, Some(0)).wallet_type_label(), "eoa");
        assert_eq!(api(proxy, Some(1)).wallet_type_label(), "proxy");
        assert_eq!(api(proxy, Some(2)).wallet_type_label(), "safe");
        assert_eq!(api(None, Some(3)).wallet_type_label(), "deposit");
        assert_eq!(api(None, Some(9)).wallet_type_label(), "unknown");
        // Unset keeps the 2.6.3 default.
        assert_eq!(api(proxy, None).wallet_type_label(), "proxy");
        assert_eq!(api(None, None).wallet_type_label(), "eoa");
    }

    #[test]
    fn wallet_identity_never_echoes_the_private_key() {
        let bad_key = "0xnot-a-valid-private-key-value-0123456789";
        let api = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            Some(bad_key.to_string()),
            None,
            None,
            None,
            Some(0),
        );
        let error = api.trading_wallet_addresses().expect_err("invalid key");
        assert!(!format!("{error:#}").contains("not-a-valid"));

        // Public synthetic test key (anvil account 0), never a credential.
        let api = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            Some("0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80".to_string()),
            None,
            Some("0x52908400098527886e0f7030069857d2e4169ee7".to_string()),
            None,
            Some(3),
        );
        let (signer, funder) = api.trading_wallet_addresses().expect("identity");
        assert_eq!(signer, "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
        assert_eq!(funder, "0x52908400098527886E0F7030069857D2E4169EE7");
    }

    fn documented_approval_calls() -> Vec<(AlloyAddress, AlloyAddress, bool)> {
        let address = |raw: &str| AlloyAddress::from_str(raw).expect("address");
        let pusd = address("0xC011a7E12a19f7B1f670d46F03B03f3342E82DFB");
        let ctf = address("0x4D97DCd97eC945f40cF65F87097ACe5EA0476045");
        let position_manager = address("0x006F54F7f9A22e0000CC2AB60031000000ae9fEF");
        let v3 = address("0xe3333700cA9d93003F00f0F71f8515005F6c00Aa");
        let exchange = address("0xE111180000d2663C0091e4f400237545B87B996B");
        let neg_exchange = address("0xe2222d279d744050d28e00520010520000310F59");
        let adapter = address("0xd91E80cF2E7be2e162c6513ceD06f1dD0dA35296");
        let collateral_adapter = address("0xadA2005600Dec949baf300f4C6120000bDB6eAab");
        vec![
            (pusd, v3, false),
            (pusd, exchange, false),
            (pusd, neg_exchange, false),
            (pusd, adapter, false),
            (pusd, collateral_adapter, false),
            (position_manager, v3, true),
            (ctf, exchange, true),
            (ctf, neg_exchange, true),
            (ctf, adapter, true),
            (ctf, collateral_adapter, true),
        ]
    }

    fn approval_status_with(approved: bool) -> WalletApprovalStatus {
        let requirements =
            PolymarketApi::wallet_setup_approval_requirements().expect("requirements");
        let reads: Vec<Vec<bool>> = requirements
            .iter()
            .map(|r| vec![approved; r.spenders.len()])
            .collect();
        PolymarketApi::wallet_approval_status_from_reads(
            "0x1111111111111111111111111111111111111111".to_string(),
            &requirements,
            &reads,
        )
    }

    #[test]
    fn wallet_setup_approvals_cover_v2_exchange_position_manager_and_both_adapters() {
        let requirements =
            PolymarketApi::wallet_setup_approval_requirements().expect("requirements");
        let names: Vec<&str> = requirements.iter().map(|r| r.name).collect();
        assert_eq!(
            names,
            vec![
                "pUSD allowance: Polymarket V2 Exchange",
                "pUSD allowance: CTF Exchange",
                "pUSD allowance: Neg Risk CTF Exchange",
                "pUSD allowance: Neg Risk Adapter",
                "PositionManager approval: Polymarket V2 Exchange",
                "Conditional Tokens approval: CTF Exchange",
                "Conditional Tokens approval: Neg Risk CTF Exchange",
                "Conditional Tokens approval: Neg Risk Adapter",
            ]
        );
        // Both adapters are required (wallets set up on polymarket.com hold both).
        let adapter_spenders: Vec<&str> = requirements[3].spenders.iter().map(|s| s.0).collect();
        assert_eq!(
            adapter_spenders,
            vec!["Neg Risk Adapter", "NegRiskCtfCollateralAdapter"]
        );
        assert_eq!(requirements[7].spenders, requirements[3].spenders);

        // Everything missing: exactly the documented calls, in order, and nothing else.
        let status = approval_status_with(false);
        assert_eq!(status.missing, names);
        let calls: Vec<(AlloyAddress, AlloyAddress, bool)> = status
            .missing_calls
            .iter()
            .map(|c| (c.token, c.spender, c.operator_approval))
            .collect();
        assert_eq!(calls, documented_approval_calls());
        assert_eq!(
            status.missing_calls[4].contract_label(),
            "pUSD -> NegRiskCtfCollateralAdapter"
        );
        assert_eq!(
            status.missing_calls[5].contract_label(),
            "PositionManager -> Polymarket V2 Exchange"
        );
        assert!(!status.complete());
        assert!(approval_status_with(true).complete());
    }

    #[test]
    fn wallet_approval_route_and_set_per_wallet_type() {
        let proxy = Some("0x1111111111111111111111111111111111111111".to_string());
        let deposit = Some("0x2222222222222222222222222222222222222222".to_string());
        let cases = [
            (Some(0), None, None, "eoa", WalletApprovalRoute::DirectEoa),
            (
                Some(1),
                proxy.clone(),
                None,
                "proxy",
                WalletApprovalRoute::RelayerProxy,
            ),
            (
                Some(2),
                proxy.clone(),
                None,
                "safe",
                WalletApprovalRoute::RelayerSafe,
            ),
            // The desktop also mirrors the deposit wallet into POLY_PROXY_WALLET_ADDRESS.
            (
                Some(3),
                deposit.clone(),
                deposit.clone(),
                "deposit",
                WalletApprovalRoute::RelayerWalletBatch,
            ),
            (
                Some(3),
                None,
                deposit.clone(),
                "deposit",
                WalletApprovalRoute::RelayerWalletBatch,
            ),
            (
                None,
                proxy.clone(),
                None,
                "proxy",
                WalletApprovalRoute::RelayerProxy,
            ),
            (None, None, None, "eoa", WalletApprovalRoute::DirectEoa),
        ];
        let missing = approval_status_with(false);
        for (sig, proxy_wallet, deposit_wallet, label, route) in cases {
            let api = PolymarketApi::new(
                "https://gamma-api.polymarket.com".to_string(),
                "https://clob.polymarket.com".to_string(),
                None,
                proxy_wallet,
                deposit_wallet,
                None,
                sig,
            );
            assert_eq!(api.wallet_type_label(), label, "{sig:?}");
            assert_eq!(WalletApprovalRoute::for_wallet_type(label), Some(route));
            assert_eq!(
                api.sends_wallet_actions_via_relayer(),
                route != WalletApprovalRoute::DirectEoa,
                "{sig:?}"
            );
            // Same documented set for every wallet type.
            match PolymarketApi::plan_wallet_setup(&missing, label, true, true) {
                WalletSetupPlan::Send {
                    route: planned,
                    calls,
                } => {
                    assert_eq!(planned, route);
                    assert_eq!(calls, missing.missing_calls);
                }
                other => panic!("{label}: expected Send, got {other:?}"),
            }
            // Without a relayer key only the EOA can still send.
            let no_key = PolymarketApi::plan_wallet_setup(&missing, label, false, true);
            if route.needs_relayer_key() {
                assert_eq!(no_key, WalletSetupPlan::MissingRelayerKey, "{label}");
            } else {
                assert!(matches!(no_key, WalletSetupPlan::Send { .. }), "{label}");
            }
        }
        assert_eq!(
            PolymarketApi::plan_wallet_setup(&missing, "unknown", true, true),
            WalletSetupPlan::Unsupported
        );
    }

    #[test]
    fn wallet_approval_calldata_matches_abi_encoding_for_every_documented_call() {
        let status = approval_status_with(false);
        assert_eq!(status.missing_calls.len(), 10);
        for call in &status.missing_calls {
            let expected = if call.operator_approval {
                IERC1155::setApprovalForAllCall {
                    operator: call.spender,
                    approved: true,
                }
                .abi_encode()
            } else {
                IERC20::approveCall {
                    spender: call.spender,
                    value: U256::MAX,
                }
                .abi_encode()
            };
            let data = call.call_data();
            assert_eq!(
                data,
                format!("0x{}", hex::encode(&expected)),
                "{}",
                call.contract_label()
            );
            let selector = if call.operator_approval {
                "0xa22cb465"
            } else {
                "0x095ea7b3"
            };
            assert!(data.starts_with(selector), "{}", call.contract_label());
            assert_eq!(data.len(), 2 + 8 + 128);
        }
        // Fixed vectors: pUSD approve(Exchange V3, max) and PositionManager
        // setApprovalForAll(Exchange V3, true).
        assert_eq!(
            status.missing_calls[0].call_data(),
            "0x095ea7b3000000000000000000000000e3333700ca9d93003f00f0f71f8515005f6c00aaffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
        );
        assert_eq!(
            status.missing_calls[5].call_data(),
            "0xa22cb465000000000000000000000000e3333700ca9d93003f00f0f71f8515005f6c00aa0000000000000000000000000000000000000000000000000000000000000001"
        );
    }

    #[test]
    fn wallet_setup_sends_nothing_when_every_approval_is_present() {
        let complete = approval_status_with(true);
        assert!(complete.missing.is_empty());
        assert!(complete.missing_calls.is_empty());
        for label in ["eoa", "proxy", "safe", "deposit", "unknown"] {
            for relayer_key in [true, false] {
                for auto_approve in [true, false] {
                    assert_eq!(
                        PolymarketApi::plan_wallet_setup(
                            &complete,
                            label,
                            relayer_key,
                            auto_approve
                        ),
                        WalletSetupPlan::Complete
                    );
                }
            }
        }

        // Only what is missing is sent: here the collateral adapter outcome-token approval.
        let requirements =
            PolymarketApi::wallet_setup_approval_requirements().expect("requirements");
        let mut reads: Vec<Vec<bool>> = requirements
            .iter()
            .map(|r| vec![true; r.spenders.len()])
            .collect();
        reads[7][1] = false;
        let partial = PolymarketApi::wallet_approval_status_from_reads(
            "0x1111111111111111111111111111111111111111".to_string(),
            &requirements,
            &reads,
        );
        assert_eq!(
            partial.missing,
            vec!["Conditional Tokens approval: Neg Risk Adapter".to_string()]
        );
        assert_eq!(partial.missing_calls.len(), 1);
        assert_eq!(
            partial.missing_calls[0].contract_label(),
            "Conditional Tokens -> NegRiskCtfCollateralAdapter"
        );
        match PolymarketApi::plan_wallet_setup(&partial, "deposit", true, true) {
            WalletSetupPlan::Send { calls, .. } => assert_eq!(calls, partial.missing_calls),
            other => panic!("expected Send, got {other:?}"),
        }
    }

    #[test]
    fn wallet_setup_auto_approve_off_only_reports() {
        let missing = approval_status_with(false);
        for label in ["eoa", "proxy", "safe", "deposit"] {
            assert_eq!(
                PolymarketApi::plan_wallet_setup(&missing, label, true, false),
                WalletSetupPlan::CheckOnly
            );
        }
        // EVPOLY_AUTO_APPROVE defaults to on; "false" turns it off. No other test reads it.
        let previous = std::env::var("EVPOLY_AUTO_APPROVE").ok();
        std::env::remove_var("EVPOLY_AUTO_APPROVE");
        assert!(PolymarketApi::auto_approve_enabled());
        std::env::set_var("EVPOLY_AUTO_APPROVE", "false");
        assert!(!PolymarketApi::auto_approve_enabled());
        std::env::set_var("EVPOLY_AUTO_APPROVE", "true");
        assert!(PolymarketApi::auto_approve_enabled());
        match previous {
            Some(value) => std::env::set_var("EVPOLY_AUTO_APPROVE", value),
            None => std::env::remove_var("EVPOLY_AUTO_APPROVE"),
        }
    }

    #[test]
    fn deposit_wallet_approvals_go_in_one_wallet_batch() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            // Public Hardhat test key #0, never a funded wallet.
            let signer = PrivateKeySigner::from_str(
                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            )
            .expect("signer");
            let wallet =
                PolymarketApi::parse_hex_address("0x2222222222222222222222222222222222222222")
                    .expect("wallet");
            let missing = approval_status_with(false);
            let batch: Vec<(AlloyAddress, String)> = missing
                .missing_calls
                .iter()
                .map(|call| (call.token, call.call_data()))
                .collect();
            let body = PolymarketApi::deposit_wallet_relayer_request_body(
                &signer,
                wallet,
                "7",
                1_800_000_000,
                batch,
                "Set 10 missing trading approval(s)",
            )
            .await
            .expect("batch");
            assert_eq!(body["type"], "WALLET");
            let calls = body["depositWalletParams"]["calls"]
                .as_array()
                .expect("calls");
            assert_eq!(calls.len(), 10);
            for (sent, call) in calls.iter().zip(&missing.missing_calls) {
                assert_eq!(sent["target"], format!("{:#x}", call.token));
                assert_eq!(sent["value"], "0");
                assert_eq!(sent["data"], call.call_data());
            }
        });
    }

    #[test]
    fn eoa_approval_gas_check_needs_the_full_max_fee() {
        let gwei = 1_000_000_000u128;
        // 535,137 gas: eth_estimateGas sum of the ten approvals on Polygon, 1 Dec 2026.
        let needed = U256::from(535_137u64) * U256::from(300 * gwei);
        assert_eq!(
            PolymarketApi::eoa_approval_gas_shortfall(
                needed - U256::from(1u8),
                535_137,
                300 * gwei
            ),
            Some(needed)
        );
        assert_eq!(
            PolymarketApi::eoa_approval_gas_shortfall(needed, 535_137, 300 * gwei),
            None
        );
        assert_eq!(
            PolymarketApi::eoa_approval_gas_shortfall(U256::ZERO, 535_137, 300 * gwei),
            Some(needed)
        );
        assert_eq!(
            PolymarketApi::format_pol_wei(U256::from(160_541_100_000_000_000u128)),
            "0.160541"
        );
    }

    #[test]
    fn proxy_signature_ignores_deposit_wallet_fields() {
        let api = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            Some("0x1111111111111111111111111111111111111111".to_string()),
            Some("0x2222222222222222222222222222222222222222".to_string()),
            Some("0x3333333333333333333333333333333333333333".to_string()),
            Some(1),
        );

        let (funder, sig_type) = api.resolve_clob_auth_config().expect("auth config");
        assert_eq!(
            funder.expect("funder"),
            AlloyAddress::from_str("0x1111111111111111111111111111111111111111").expect("address")
        );
        assert_eq!(
            sig_type.expect("signature type") as u8,
            SignatureType::Proxy as u8
        );
    }

    #[test]
    fn resting_order_posts_require_upstream_order_id() {
        assert!(PolymarketApi::posted_order_requires_order_id("GTC"));
        assert!(PolymarketApi::posted_order_requires_order_id("GTD"));
        assert!(PolymarketApi::posted_order_requires_order_id("LIMIT"));
        assert!(!PolymarketApi::posted_order_requires_order_id("FAK"));
        assert!(!PolymarketApi::posted_order_requires_order_id("FOK"));
        assert!(!PolymarketApi::posted_order_requires_order_id(" ioc "));
    }

    #[test]
    fn limit_buy_fee_estimate_requires_balance_above_order_amount() {
        let decimal = |raw: &str| Decimal::from_str(raw).expect("decimal");

        let required_total = PolymarketApi::estimate_limit_buy_total_cost_with_fees(
            decimal("5.00"),
            decimal("0.49"),
            decimal("0.50"),
            decimal("2"),
            decimal("0.002"),
        )
        .expect("fee estimate");

        assert!(required_total > decimal("5.135148"));
        assert!(required_total < decimal("5.50"));
    }

    #[test]
    fn limit_buy_fee_sizing_cache_helper_uses_only_fresh_snapshot() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let api = PolymarketApi::new(
                "https://gamma-api.polymarket.com".to_string(),
                "https://clob.polymarket.com".to_string(),
                None,
                None,
                None,
                None,
                Some(0),
            );

            assert!(api
                .fresh_cached_buy_collateral_balance_for_fee_sizing()
                .await
                .is_none());

            *api.cached_usdc_balance_allowance.lock().await = Some((
                Decimal::from(1_234_567u64),
                Decimal::ZERO,
                Utc::now().timestamp_millis(),
            ));
            assert_eq!(
                api.fresh_cached_buy_collateral_balance_for_fee_sizing()
                    .await,
                Some(Decimal::new(1_234_567, 6))
            );

            *api.cached_usdc_balance_allowance.lock().await = Some((
                Decimal::from(1_234_567u64),
                Decimal::ZERO,
                Utc::now()
                    .timestamp_millis()
                    .saturating_sub(USDC_BALANCE_CACHE_HIT_TTL_MS + 1),
            ));
            assert!(api
                .fresh_cached_buy_collateral_balance_for_fee_sizing()
                .await
                .is_none());
        });
    }

    #[test]
    fn balance_allowance_rate_limit_detection_inspects_error_chain() {
        let source = anyhow::anyhow!(
            "Status: error(429 Too Many Requests) making GET call to /balance-allowance with error code: 1015"
        );
        let wrapped = source.context("Failed to fetch pUSD balance and allowance");

        assert!(PolymarketApi::is_rate_limit_error(&wrapped));
    }

    #[test]
    fn collateral_update_error_cache_invalidation_policy_is_force_only() {
        assert!(!PolymarketApi::should_invalidate_collateral_cache_after_update_error(false));
        assert!(PolymarketApi::should_invalidate_collateral_cache_after_update_error(true));
    }

    fn deposit_wallet_test_api() -> PolymarketApi {
        PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            Some("0x1111111111111111111111111111111111111111".to_string()),
            Some("0x1111111111111111111111111111111111111111".to_string()),
            Some("0x1111111111111111111111111111111111111111".to_string()),
            Some(3),
        )
    }

    #[test]
    fn non_forced_collateral_update_ttl_preserves_cached_snapshot() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let api = deposit_wallet_test_api();
            let now_ms = Utc::now().timestamp_millis();
            let cached_snapshot = (
                Decimal::from(100_000_000u64),
                Decimal::from(100_000_000u64),
                now_ms.saturating_sub(USDC_BALANCE_CACHE_HIT_TTL_MS + 1),
            );
            *api.cached_usdc_balance_allowance.lock().await = Some(cached_snapshot.clone());
            *api.last_usdc_balance_allowance_update_ms.lock().await = Some(now_ms);

            api.update_balance_allowance_for_collateral(false)
                .await
                .expect("ttl no-op update");

            assert_eq!(
                *api.cached_usdc_balance_allowance.lock().await,
                Some(cached_snapshot)
            );
        });
    }

    #[test]
    fn balance_allowance_backoff_returns_fallback_cached_snapshot() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let api = deposit_wallet_test_api();
            let now_ms = Utc::now().timestamp_millis();
            *api.cached_usdc_balance_allowance.lock().await = Some((
                Decimal::from(123_000_000u64),
                Decimal::from(456_000_000u64),
                now_ms.saturating_sub(USDC_BALANCE_CACHE_HIT_TTL_MS + 1),
            ));
            *api.usdc_balance_allowance_retry_after_ms.lock().await = now_ms.saturating_add(30_000);

            let (balance, allowance) = api
                .check_usdc_balance_allowance()
                .await
                .expect("fallback cache during backoff");

            assert_eq!(balance, Decimal::from(123_000_000u64));
            assert_eq!(allowance, Decimal::from(456_000_000u64));
        });
    }

    #[test]
    fn buy_collateral_ready_uses_sufficient_fallback_cache_during_backoff() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let api = deposit_wallet_test_api();
            let now_ms = Utc::now().timestamp_millis();
            *api.cached_usdc_balance_allowance.lock().await = Some((
                Decimal::from(100_000_000u64),
                Decimal::from(100_000_000u64),
                now_ms.saturating_sub(USDC_BALANCE_CACHE_HIT_TTL_MS + 1),
            ));
            *api.usdc_balance_allowance_retry_after_ms.lock().await = now_ms.saturating_add(30_000);

            api.ensure_buy_collateral_ready(Decimal::from(50u64), "GTD BUY order", ctf_token())
                .await
                .expect("sufficient fallback collateral");
        });
    }

    #[test]
    fn buy_collateral_ready_rejects_insufficient_fallback_balance() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let api = deposit_wallet_test_api();
            let now_ms = Utc::now().timestamp_millis();
            *api.cached_usdc_balance_allowance.lock().await = Some((
                Decimal::from(5_000_000u64),
                Decimal::from(100_000_000u64),
                now_ms.saturating_sub(USDC_BALANCE_CACHE_HIT_TTL_MS + 1),
            ));
            *api.usdc_balance_allowance_retry_after_ms.lock().await = now_ms.saturating_add(30_000);

            let err = api
                .ensure_buy_collateral_ready(Decimal::from(10u64), "GTD BUY order", ctf_token())
                .await
                .expect_err("insufficient fallback balance");

            assert!(err.to_string().contains("Insufficient pUSD balance"));
        });
    }

    #[test]
    fn buy_collateral_ready_rejects_insufficient_fallback_allowance() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let api = deposit_wallet_test_api();
            let now_ms = Utc::now().timestamp_millis();
            *api.cached_usdc_balance_allowance.lock().await = Some((
                Decimal::from(100_000_000u64),
                Decimal::from(5_000_000u64),
                now_ms.saturating_sub(USDC_BALANCE_CACHE_HIT_TTL_MS + 1),
            ));
            *api.usdc_balance_allowance_retry_after_ms.lock().await = now_ms.saturating_add(30_000);

            let err = api
                .ensure_buy_collateral_ready(Decimal::from(10u64), "GTD BUY order", ctf_token())
                .await
                .expect_err("insufficient fallback allowance");

            assert!(err
                .to_string()
                .contains("Failed to sync pUSD collateral allowance before retry"));
        });
    }

    /// A CTF token ID (bit 40 set): not a Protocol V2 position ID.
    fn ctf_token() -> U256 {
        U256::from(1_099_511_628_775_u64)
    }

    #[test]
    fn v2_buy_collateral_uses_the_exchange_v3_allowance() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let v2_position = U256::from(999_u64);
            let api = deposit_wallet_test_api();
            let now_ms = Utc::now().timestamp_millis();
            let seed = |v3: Option<u64>| {
                let api = &api;
                async move {
                    *api.cached_usdc_balance_allowance.lock().await = Some((
                        Decimal::from(100_000_000u64),
                        Decimal::from(100_000_000u64),
                        now_ms.saturating_sub(USDC_BALANCE_CACHE_HIT_TTL_MS + 1),
                    ));
                    *api.cached_usdc_exchange_v3_allowance.lock().await = v3.map(Decimal::from);
                    *api.usdc_balance_allowance_retry_after_ms.lock().await =
                        now_ms.saturating_add(30_000);
                }
            };

            // Exchange V3 allowance reported as zero: a V2 BUY is not ready, a CTF BUY is.
            seed(Some(0)).await;
            let err = api
                .ensure_buy_collateral_ready(Decimal::from(10u64), "GTD BUY order", v2_position)
                .await
                .expect_err("missing Exchange V3 allowance");
            assert!(err
                .to_string()
                .contains("Failed to sync pUSD collateral allowance before retry"));
            seed(Some(0)).await;
            api.ensure_buy_collateral_ready(Decimal::from(10u64), "GTD BUY order", ctf_token())
                .await
                .expect("CTF BUY uses the CTF exchange allowance");

            // Exchange V3 allowance present.
            seed(Some(100_000_000)).await;
            api.ensure_buy_collateral_ready(Decimal::from(10u64), "GTD BUY order", v2_position)
                .await
                .expect("Exchange V3 allowance covers the V2 BUY");

            // No Exchange V3 entry in the CLOB response: the reported allowance applies.
            seed(None).await;
            api.ensure_buy_collateral_ready(Decimal::from(10u64), "GTD BUY order", v2_position)
                .await
                .expect("fallback to the reported allowance");
        });
    }

    #[test]
    fn buy_collateral_preflight_policy_is_opt_in() {
        assert!(!PlaceOrderMetadataPolicy::default().skip_buy_collateral_preflight);
        assert!(!PlaceOrderMetadataPolicy::cached_only().skip_buy_collateral_preflight);
        assert!(
            PlaceOrderMetadataPolicy::default()
                .skip_buy_collateral_preflight()
                .skip_buy_collateral_preflight
        );
        assert!(
            PlaceOrderMetadataPolicy::cached_only()
                .skip_buy_collateral_preflight()
                .skip_buy_collateral_preflight
        );
    }

    #[test]
    fn clob_balance_allowance_compat_reads_singular_allowance() {
        let exchange =
            Address::from_str("0xE111180000d2663C0091e4f400237545B87B996B").expect("address");
        let payload = r#"{
            "balance": "5135148",
            "allowance": "115792089237316195423570985008687907853269984665640564039457584007913129639935"
        }"#;

        let parsed: ClobBalanceAllowanceCompatResponse =
            serde_json::from_str(payload).expect("response");

        assert_eq!(parsed.balance, Decimal::from(5_135_148u64));
        assert!(parsed.effective_allowance_for_exchange(exchange) > Decimal::from(5_135_148u64));
    }

    #[test]
    fn clob_balance_allowance_compat_falls_back_to_allowance_map() {
        let exchange =
            Address::from_str("0xE111180000d2663C0091e4f400237545B87B996B").expect("address");
        let payload = r#"{
            "balance": "1000000",
            "allowances": {
                "0xE111180000d2663C0091e4f400237545B87B996B": "2000000"
            }
        }"#;

        let parsed: ClobBalanceAllowanceCompatResponse =
            serde_json::from_str(payload).expect("response");

        assert_eq!(
            parsed.effective_allowance_for_exchange(exchange),
            Decimal::from(2_000_000u64)
        );
    }

    #[test]
    fn deposit_wallet_keeps_batch_order_posts_disabled() {
        let wallet = Some("0x0000000000000000000000000000000000000001".to_string());
        let safe_api = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            wallet.clone(),
            None,
            None,
            Some(2),
        );
        let deposit_api = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            None,
            Some("0x0000000000000000000000000000000000000002".to_string()),
            wallet.clone(),
            Some(3),
        );
        let proxy_api = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            wallet.clone(),
            None,
            None,
            Some(1),
        );
        let eoa_api = PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            None,
            None,
            None,
            Some(0),
        );

        assert!(safe_api.supports_batch_order_posts());
        assert!(!deposit_api.supports_batch_order_posts());
        assert!(proxy_api.supports_batch_order_posts());
        assert!(eoa_api.supports_batch_order_posts());
    }

    #[test]
    fn endgame_fak_uses_share_market_builder_only_for_endgame_buy_lane() {
        assert!(PolymarketApi::should_use_endgame_share_market_builder(
            OrderSubmitLane::Endgame,
            &OrderType::FAK,
            &Side::Buy,
        ));
        assert!(PolymarketApi::should_use_endgame_share_market_builder(
            OrderSubmitLane::Endgame,
            &OrderType::FOK,
            &Side::Buy,
        ));
        assert!(!PolymarketApi::should_use_endgame_share_market_builder(
            OrderSubmitLane::Default,
            &OrderType::FAK,
            &Side::Buy,
        ));
        assert!(!PolymarketApi::should_use_endgame_share_market_builder(
            OrderSubmitLane::Endgame,
            &OrderType::GTC,
            &Side::Buy,
        ));
        assert!(!PolymarketApi::should_use_endgame_share_market_builder(
            OrderSubmitLane::Endgame,
            &OrderType::FAK,
            &Side::Sell,
        ));
    }

    #[test]
    fn endgame_share_market_buy_size_does_not_expand_at_low_price() {
        let size = Decimal::from_str("50").expect("size");
        let high_price = Decimal::from_str("0.99").expect("high price");
        let low_price = Decimal::from_str("0.01").expect("low price");

        let high_price_size = PolymarketApi::quantize_buy_size_for_immediate_tif(size, high_price);
        let low_price_size = PolymarketApi::quantize_buy_size_for_immediate_tif(size, low_price);

        assert_eq!(high_price_size, size);
        assert_eq!(low_price_size, size);
        assert_eq!(
            (high_price_size * high_price)
                .round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero),
            Decimal::from_str("49.50").expect("maker high")
        );
        assert_eq!(
            (low_price_size * low_price)
                .round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero),
            Decimal::from_str("0.50").expect("maker low")
        );
    }

    #[test]
    fn endgame_share_market_formula_keeps_taker_as_requested_shares() {
        let size = Decimal::from_str("50").expect("size");
        let low_price = Decimal::from_str("0.01").expect("price");
        let maker_usdc = (size * low_price).trunc_with_scale(4);
        let taker_shares = size;

        assert_eq!(taker_shares, Decimal::from_str("50").expect("taker shares"));
        assert_eq!(maker_usdc, Decimal::from_str("0.50").expect("maker usdc"));
        assert!(PolymarketApi::should_use_endgame_share_market_builder(
            OrderSubmitLane::Endgame,
            &OrderType::FAK,
            &Side::Buy,
        ));
    }

    #[test]
    fn default_fak_buy_keeps_market_order_semantics() {
        let requested_shares = Decimal::from_str("50").expect("size");
        let limit_price = Decimal::from_str("0.99").expect("price");
        let requested_usdc_notional = (requested_shares * limit_price)
            .round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);

        assert_eq!(
            requested_usdc_notional,
            Decimal::from_str("49.50").expect("usdc")
        );
        assert!(!PolymarketApi::should_use_endgame_share_market_builder(
            OrderSubmitLane::Default,
            &OrderType::FAK,
            &Side::Buy,
        ));
    }

    #[test]
    fn endgame_share_market_buy_quantizes_without_usdc_reinterpreting_size() {
        let price = Decimal::from_str("0.99").expect("price");
        let size = Decimal::from_str("73.88").expect("size");
        let adjusted = PolymarketApi::quantize_buy_size_for_immediate_tif(size, price);

        assert_eq!(adjusted, Decimal::from_str("73").expect("adjusted"));
        assert!(PolymarketApi::immediate_buy_amounts_within_precision(
            adjusted, price
        ));
        assert!(!PolymarketApi::immediate_buy_amounts_within_precision(
            size, price
        ));
    }

    #[test]
    fn endgame_lane_signs_fak_buy_as_share_sized_market_order() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let token_id = U256::from(123_456_u64);
            let (clob_host, endgame_share_server) =
                start_clob_endgame_share_market_test_server(token_id);
            let signer = PrivateKeySigner::from_str(
                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            )
            .expect("test signer")
            .with_chain_id(Some(POLYGON));
            let client = ClobClient::new(clob_host.as_str(), ClobConfig::default())
                .expect("client")
                .authentication_builder(&signer)
                .credentials(Credentials::new(Uuid::nil(), String::new(), String::new()))
                .authenticate()
                .await
                .expect("authenticate");
            client.set_tick_size(
                token_id,
                polymarket_client_sdk_v2::clob::types::TickSize::Hundredth,
            );
            let handle = ClobClientHandle { client, signer };
            let api = PolymarketApi::new(
                "https://gamma-api.polymarket.com".to_string(),
                clob_host,
                None,
                None,
                None,
                None,
                Some(0),
            );
            api.prewarmed_order_metadata
                .lock()
                .await
                .insert(token_id.to_string());
            let order = OrderRequest {
                token_id: token_id.to_string(),
                side: "BUY".to_string(),
                size: "68".to_string(),
                price: "0.99".to_string(),
                order_type: "FAK".to_string(),
                expiration_ts: None,
                post_only: None,
            };

            let prepared = api
                .build_and_sign_order_with_handle(
                    &handle,
                    &order,
                    PlaceOrderMetadataPolicy::cached_only().skip_buy_collateral_preflight(),
                    OrderSubmitLane::Endgame,
                )
                .await
                .expect("build signed order");
            endgame_share_server.join().expect("endgame share server");

            let signed = prepared.signed_order.v2();
            assert_eq!(prepared.size, "68");
            assert_eq!(prepared.effective_order_type, "FAK");
            assert_eq!(prepared.signed_order.order_type, OrderType::FAK);
            assert_eq!(signed.order.side, Side::Buy as u8);
            assert_eq!(signed.order.makerAmount, U256::from(60_520_000_u64));
            assert_eq!(signed.order.takerAmount, U256::from(68_000_000_u64));
        });
    }

    #[test]
    fn proxy_signature_matches_builder_relayer_reference_vector() {
        // Reference vector from polymarket/builder-relayer-client tests/signatures/index.test.ts.
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let signer = PrivateKeySigner::from_str(
                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            )
            .expect("signer");
            let from = signer.address();
            let to =
                PolymarketApi::parse_hex_address("0xaB45c5A4B0c941a2F231C04C3f49182e1A254052")
                    .expect("proxy factory");
            let relay_hub =
                PolymarketApi::parse_hex_address("0xD216153c06E857cD7f72665E0aF1d7D82172F494")
                    .expect("relay hub");
            let relay =
                PolymarketApi::parse_hex_address("0xae700edfd9ab986395f3999fe11177b9903a52f1")
                    .expect("relay");

            let proxy_data_hex = "0x34ee979100000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000010000000000000000000000002791bca1f2de4661ed88a30c99a7a9449aa84174000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000800000000000000000000000000000000000000000000000000000000000000044095ea7b30000000000000000000000004d97dcd97ec945f40cf65f87097ace5ea0476045ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff00000000000000000000000000000000000000000000000000000000";

            let struct_hash = PolymarketApi::build_proxy_struct_hash(
                from,
                to,
                proxy_data_hex,
                85_338,
                0,
                relay_hub,
                relay,
            )
            .expect("struct hash");

            let signature = signer
                .sign_message(struct_hash.as_slice())
                .await
                .expect("signature");

            assert_eq!(
                signature.to_string(),
                "0x4c18e2d2294a00d686714aff8e7936ab657cb4655dfccb2b556efadcb7e835f800dc2fecec69c501e29bb36ecb54b4da6b7c410c4dc740a33af2afde2b77297e1b"
            );
        });
    }

    #[test]
    fn ctf_function_selectors_are_stable() {
        assert_eq!(
            PolymarketApi::function_selector("redeemPositions(address,bytes32,bytes32,uint256[])"),
            [0x01, 0xb7, 0x03, 0x7c]
        );
        assert_eq!(
            PolymarketApi::function_selector(
                "mergePositions(address,bytes32,bytes32,uint256[],uint256)"
            ),
            [0x9e, 0x72, 0x12, 0xad]
        );
    }

    fn first_call_address_arg(call_data: &str) -> AlloyAddress {
        let clean = call_data.strip_prefix("0x").unwrap_or(call_data);
        let bytes = hex::decode(clean).expect("valid calldata hex");
        assert!(bytes.len() >= 36);
        AlloyAddress::from_slice(&bytes[16..36])
    }

    const TEST_V1_CONDITION: &str =
        "0x1111111111111111111111111111111111111111111111111111111111111111";
    // Public Polymarket market ids (Gamma, 1 Dec 2026): sol-updown-5m-1796102100 is a
    // Protocol V2 market, btc-updown-5m-1796102100 a CTF (V1) market.
    const TEST_V2_CONDITION: &str =
        "0x01e0a55a7e41ee62dd03d5eb525fb7510c000000000000000000000000000000";
    const TEST_V2_TOKEN: &str =
        "849227818932516235906941496908350301489109505080876335412512962145935163392";
    const TEST_V1_TOKEN: &str =
        "96682013746943543963735332907329120752604500149967914698602461306063266243755";

    #[test]
    fn v1_redeem_routes_standard_to_ctf_with_usdce_and_neg_risk_to_collateral_adapter() {
        let (target, call_data) =
            PolymarketApi::redeem_call(TEST_V1_CONDITION, false).expect("standard redeem");
        assert_eq!(
            target,
            PolymarketApi::current_ctf_contract_address().expect("ctf")
        );
        assert!(call_data.starts_with("0x01b7037c"));
        assert_eq!(
            first_call_address_arg(call_data.as_str()),
            PolymarketApi::current_usdce_collateral_address().expect("USDC.e")
        );

        let (target, call_data) =
            PolymarketApi::redeem_call(TEST_V1_CONDITION, true).expect("neg-risk redeem");
        assert_eq!(
            format!("{:#x}", target),
            "0xada2005600dec949baf300f4c6120000bdb6eaab"
        );
        assert!(call_data.starts_with("0x01b7037c"));
        assert_eq!(
            first_call_address_arg(call_data.as_str()),
            PolymarketApi::current_collateral_token_address().expect("pUSD")
        );
    }

    #[test]
    fn v1_merge_routes_standard_to_ctf_with_usdce_and_neg_risk_to_collateral_adapter() {
        let (target, call_data) =
            PolymarketApi::merge_call(TEST_V1_CONDITION, 1.0, false).expect("standard merge");
        assert_eq!(
            target,
            PolymarketApi::current_ctf_contract_address().expect("ctf")
        );
        assert!(call_data.starts_with("0x9e7212ad"));
        assert_eq!(
            first_call_address_arg(call_data.as_str()),
            PolymarketApi::current_usdce_collateral_address().expect("USDC.e")
        );

        let (target, call_data) =
            PolymarketApi::merge_call(TEST_V1_CONDITION, 1.0, true).expect("neg-risk merge");
        assert_eq!(
            format!("{:#x}", target),
            "0xada2005600dec949baf300f4c6120000bdb6eaab"
        );
        assert!(call_data.starts_with("0x9e7212ad"));
        assert_eq!(
            first_call_address_arg(call_data.as_str()),
            PolymarketApi::current_collateral_token_address().expect("pUSD")
        );
    }

    #[test]
    fn ctf_calls_refuse_v2_condition_ids() {
        for neg_risk in [false, true] {
            let err = PolymarketApi::redeem_call(TEST_V2_CONDITION, neg_risk)
                .expect_err("V2 redeem must be refused");
            assert!(err.to_string().contains("refusing to encode Polymarket V2"));
            let err = PolymarketApi::merge_call(TEST_V2_CONDITION, 1.0, neg_risk)
                .expect_err("V2 merge must be refused");
            assert!(err.to_string().contains("refusing to encode Polymarket V2"));
        }
    }

    #[test]
    fn v2_position_ids_are_left_to_polymarket_auto_redemption() {
        assert!(PolymarketApi::is_v2_position_token_id(TEST_V2_TOKEN));
        assert!(PolymarketApi::is_v2_position_token_id(
            "849227818932516235906941496908350301489109505080876335412512962145935163393"
        ));
        assert!(!PolymarketApi::is_v2_position_token_id(TEST_V1_TOKEN));
        // Small fixture ids have the reserved bits clear but no module byte.
        assert!(!PolymarketApi::is_v2_position_token_id("1234"));
        assert!(!PolymarketApi::is_v2_position_token_id("0"));
        assert!(!PolymarketApi::is_v2_position_token_id(""));
        assert!(!PolymarketApi::is_v2_position_token_id("not-a-number"));

        assert!(PolymarketApi::skip_v2_redeem_target(TEST_V2_CONDITION, &[]));
        assert!(PolymarketApi::skip_v2_redeem_target(
            TEST_V1_CONDITION,
            &[TEST_V1_TOKEN, TEST_V2_TOKEN]
        ));
        assert!(!PolymarketApi::skip_v2_redeem_target(
            TEST_V1_CONDITION,
            &[TEST_V1_TOKEN]
        ));
        assert!(!PolymarketApi::skip_v2_redeem_target("", &[]));

        let rows = vec![
            WalletRedeemablePosition {
                condition_id: TEST_V1_CONDITION.to_string(),
                token_id: TEST_V1_TOKEN.to_string(),
                shares: 5.0,
            },
            WalletRedeemablePosition {
                condition_id: TEST_V2_CONDITION.to_string(),
                token_id: TEST_V2_TOKEN.to_string(),
                shares: 5.0,
            },
        ];
        let skipped = PolymarketApi::v2_redeem_conditions(&rows);
        assert_eq!(skipped.len(), 1);
        assert!(skipped.contains(TEST_V2_CONDITION));
    }

    #[test]
    fn onramp_wrap_accepts_only_usdce() {
        let wallet = PolymarketApi::parse_hex_address("0x2222222222222222222222222222222222222222")
            .expect("wallet");
        let native_usdc =
            PolymarketApi::parse_hex_address("0x3c499c542cEF5E3811e1192ce70d8cC03d5c3359")
                .expect("native USDC");
        let err = PolymarketApi::encode_collateral_onramp_wrap_call_data(
            native_usdc,
            wallet,
            U256::from(1_000_000u64),
        )
        .expect_err("native USDC must be refused");
        assert!(err.to_string().contains("only USDC.e"));
    }

    #[test]
    fn deposit_wallet_batch_matches_viem_typed_data_vector() {
        // Expected values from viem 2.54.2 hashTypedData/signTypedData (the library the official
        // TS relayer client signs WALLET batches with) for the same domain, types and message.
        // Key: the public Hardhat test key #0, never a funded wallet.
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let signer = PrivateKeySigner::from_str(
                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            )
            .expect("signer");
            let wallet =
                PolymarketApi::parse_hex_address("0x2222222222222222222222222222222222222222")
                    .expect("wallet");
            let (ctf, redeem) =
                PolymarketApi::redeem_call(TEST_V1_CONDITION, false).expect("redeem call");
            assert_eq!(
                redeem,
                "0x01b7037c0000000000000000000000002791bca1f2de4661ed88a30c99a7a9449aa84174000000000000000000000000000000000000000000000000000000000000000011111111111111111111111111111111111111111111111111111111111111110000000000000000000000000000000000000000000000000000000000000080000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000002"
            );
            let onramp =
                PolymarketApi::parse_hex_address("0x93070a847efEf7F70739046A929D47a521F5B8ee")
                    .expect("onramp");
            let wrap = PolymarketApi::encode_collateral_onramp_wrap_call_data(
                PolymarketApi::current_usdce_collateral_address().expect("USDC.e"),
                wallet,
                U256::from(1_000_000u64),
            )
            .expect("wrap call");
            assert_eq!(
                wrap,
                "0x623556380000000000000000000000002791bca1f2de4661ed88a30c99a7a9449aa84174000000000000000000000000222222222222222222222222222222222222222200000000000000000000000000000000000000000000000000000000000f4240"
            );

            assert_eq!(
                format!(
                    "{:#x}",
                    PolymarketApi::deposit_wallet_domain_separator(POLYGON, wallet)
                ),
                "0xf65e014f4d34237479a2e46373752b9534cc805e87d2f468a1a51c1d5174c174"
            );
            let calls = vec![(ctf, redeem.clone()), (onramp, wrap.clone())];
            let struct_hash = PolymarketApi::deposit_wallet_batch_struct_hash(
                wallet,
                U256::from(7u64),
                U256::from(1_796_102_400u64),
                &calls,
            )
            .expect("batch struct hash");
            assert_eq!(
                format!(
                    "{:#x}",
                    PolymarketApi::deposit_wallet_batch_eip712_hash(POLYGON, wallet, struct_hash)
                ),
                "0x88ac127396c55d9c189b06500b29f26bc52d496cddd7c8fb572301ef0fa99671"
            );
            let single = PolymarketApi::deposit_wallet_batch_struct_hash(
                wallet,
                U256::ZERO,
                U256::from(1_796_102_400u64),
                &calls[..1],
            )
            .expect("single-call struct hash");
            assert_eq!(
                format!(
                    "{:#x}",
                    PolymarketApi::deposit_wallet_batch_eip712_hash(POLYGON, wallet, single)
                ),
                "0xc05b971358151aca8ccd5fc1e27c8781f27ca655b0c709b8e4963a2986c48a20"
            );

            let body = PolymarketApi::deposit_wallet_relayer_request_body(
                &signer,
                wallet,
                "7",
                1_796_102_400,
                calls,
                "test batch",
            )
            .await
            .expect("relayer body");
            assert_eq!(
                body["signature"].as_str(),
                Some("0xb7e10e9ec1abd30c445d03aadda909ceefb7be064a7396283291f8d97a0b33aa5cad09439937f8218241c85b5f144e5c0defd29f7982d9841fd668627c87f8db1b")
            );
            assert_eq!(body["type"].as_str(), Some("WALLET"));
            assert_eq!(
                body["from"].as_str(),
                Some("0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266")
            );
            assert_eq!(
                body["to"].as_str(),
                Some("0x00000000000fb5c9adea0298d729a0cb3823cc07")
            );
            assert_eq!(body["nonce"].as_str(), Some("7"));
            assert_eq!(
                body["depositWalletParams"]["depositWallet"].as_str(),
                Some("0x2222222222222222222222222222222222222222")
            );
            assert_eq!(
                body["depositWalletParams"]["deadline"].as_str(),
                Some("1796102400")
            );
            let wallet_calls = body["depositWalletParams"]["calls"]
                .as_array()
                .expect("calls");
            assert_eq!(wallet_calls.len(), 2);
            assert_eq!(
                wallet_calls[0]["target"].as_str(),
                Some("0x4d97dcd97ec945f40cf65f87097ace5ea0476045")
            );
            assert_eq!(wallet_calls[0]["value"].as_str(), Some("0"));
            assert_eq!(wallet_calls[1]["data"].as_str(), Some(wrap.as_str()));
            assert_eq!(body["metadata"].as_str(), Some("test batch"));
        });
    }

    #[test]
    fn relayer_wallet_mode_covers_every_signature_type() {
        let api_with = |signature_type: Option<u8>| {
            PolymarketApi::new(
                "https://gamma-api.polymarket.com".to_string(),
                "https://clob.polymarket.com".to_string(),
                None,
                Some("0x1111111111111111111111111111111111111111".to_string()),
                None,
                None,
                signature_type,
            )
        };
        assert_eq!(
            deposit_wallet_test_api()
                .resolve_relayer_wallet_mode()
                .expect("deposit"),
            "WALLET"
        );
        assert_eq!(
            api_with(Some(2))
                .resolve_relayer_wallet_mode()
                .expect("safe"),
            "SAFE"
        );
        assert_eq!(
            api_with(Some(1))
                .resolve_relayer_wallet_mode()
                .expect("proxy"),
            "PROXY"
        );
        assert_eq!(
            api_with(None)
                .resolve_relayer_wallet_mode()
                .expect("legacy"),
            "PROXY"
        );
        assert!(api_with(Some(0)).resolve_relayer_wallet_mode().is_err());
        // Deposit field and funder alias that disagree are refused, as for CLOB auth.
        assert!(PolymarketApi::new(
            "https://gamma-api.polymarket.com".to_string(),
            "https://clob.polymarket.com".to_string(),
            None,
            None,
            Some("0x2222222222222222222222222222222222222222".to_string()),
            Some("0x3333333333333333333333333333333333333333".to_string()),
            Some(3),
        )
        .resolve_deposit_wallet_address()
        .is_err());
        // The alias alone is accepted.
        assert_eq!(
            format!(
                "{:#x}",
                PolymarketApi::new(
                    "https://gamma-api.polymarket.com".to_string(),
                    "https://clob.polymarket.com".to_string(),
                    None,
                    None,
                    None,
                    Some("0x3333333333333333333333333333333333333333".to_string()),
                    Some(3),
                )
                .resolve_deposit_wallet_address()
                .expect("deposit wallet")
            ),
            "0x3333333333333333333333333333333333333333"
        );
    }

    #[test]
    fn deposit_wallet_relayer_request_needs_relayer_key_before_any_signing() {
        if std::env::var("RELAYER_API_KEY").is_ok()
            || std::env::var("RELAYER_API_KEY_ADDRESS").is_ok()
        {
            return; // A developer environment with a real key: nothing to assert.
        }
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let api = deposit_wallet_test_api();
            let (target, call) =
                PolymarketApi::redeem_call(TEST_V1_CONDITION, false).expect("redeem call");
            let err = api
                .build_relayer_request_for_calls(vec![(target, call)], "test")
                .await
                .expect_err("missing relayer key must fail");
            assert!(err.to_string().contains("RELAYER_API_KEY"), "{err}");
        });
    }

    /// Serves canned HTTP responses in arrival order; each request line must start with the
    /// given prefix. Returns the raw requests it saw.
    fn spawn_canned_http_server(
        routes: Vec<(&'static str, u16, String)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind canned server");
        let addr = listener.local_addr().expect("canned server addr");
        listener
            .set_nonblocking(true)
            .expect("canned server nonblocking");
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut seen = Vec::new();
            let mut remaining = routes;
            while !remaining.is_empty() {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).expect("blocking stream");
                        let mut request = Vec::new();
                        let mut buf = [0u8; 4096];
                        loop {
                            let n = std::io::Read::read(&mut stream, &mut buf)
                                .expect("read canned request");
                            if n == 0 {
                                break;
                            }
                            request.extend_from_slice(&buf[..n]);
                            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        let text = String::from_utf8_lossy(&request).to_string();
                        let (prefix, status, body) = remaining.remove(0);
                        assert!(text.starts_with(prefix), "expected {prefix}, got {text}");
                        let response = format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        std::io::Write::write_all(&mut stream, response.as_bytes())
                            .expect("write canned response");
                        seen.push(text);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            panic!(
                                "canned server timed out with {} routes left",
                                remaining.len()
                            );
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("canned server accept failed: {err}"),
                }
            }
            seen
        });
        (format!("http://{}", addr), handle)
    }

    #[test]
    fn clob_current_rewards_walks_every_page_until_the_end_cursor() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let row = |cid: &str, rate: f64| {
                format!(
                    r#"{{"condition_id":"{cid}","rewards_config":[{{"asset_address":"0xC011a7E12a19f7B1f670d46F03B03f3342E82DFB","rate_per_day":{rate}}}],"rewards_max_spread":4.5,"rewards_min_size":50,"native_daily_rate":{rate},"total_daily_rate":{rate}}}"#
                )
            };
            // Live shape (1 Dec 2026): {data, next_cursor, limit, count}; last page "LTE=".
            let (base, server) = spawn_canned_http_server(vec![
                (
                    "GET /rewards/markets/current?sponsored=false ",
                    200,
                    format!(
                        r#"{{"data":[{},{}],"next_cursor":"NTAw","limit":2,"count":2}}"#,
                        row("0x01", 15.0),
                        row("0x02", 5.0)
                    ),
                ),
                (
                    "GET /rewards/markets/current?sponsored=false&next_cursor=NTAw ",
                    200,
                    format!(
                        r#"{{"data":[{},{}],"next_cursor":"MTAwMA==","limit":2,"count":2}}"#,
                        row("0x03", 90.0),
                        row("0x01", 15.0)
                    ),
                ),
                (
                    "GET /rewards/markets/current?sponsored=false&next_cursor=MTAwMA",
                    200,
                    format!(
                        r#"{{"data":[{}],"next_cursor":"LTE=","limit":2,"count":1}}"#,
                        row("0x04", 7.0)
                    ),
                ),
            ]);
            let api = deposit_wallet_test_api();
            let rows = api
                .get_current_rewards_markets_api_at(
                    format!("{base}/rewards/markets/current").as_str(),
                    false,
                )
                .await
                .expect("all pages");
            let ids: Vec<&str> = rows.iter().map(|r| r.condition_id.as_str()).collect();
            assert_eq!(ids, vec!["0x01", "0x02", "0x03", "0x04"]);
            assert_eq!(rows[2].total_daily_rate, Some(90.0));
            assert_eq!(server.join().expect("server").len(), 3);
        });
    }

    #[test]
    fn clob_current_rewards_fails_when_a_later_page_fails() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let (base, server) = spawn_canned_http_server(vec![
                (
                    "GET /rewards/markets/current?sponsored=true ",
                    200,
                    r#"{"data":[{"condition_id":"0x01","total_daily_rate":5}],"next_cursor":"NTAw"}"#
                        .to_string(),
                ),
                (
                    "GET /rewards/markets/current?sponsored=true&next_cursor=NTAw ",
                    500,
                    r#"{"error":"boom"}"#.to_string(),
                ),
            ]);
            let api = deposit_wallet_test_api();
            let err = api
                .get_current_rewards_markets_api_at(
                    format!("{base}/rewards/markets/current").as_str(),
                    true,
                )
                .await
                .expect_err("a failed page must not return a partial list");
            assert!(err.to_string().contains("500"), "{err:#}");
            server.join().expect("server");
        });
    }

    #[test]
    fn gamma_reward_discovery_requests_v1_and_v2_markets() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let (base, server) = spawn_canned_http_server(vec![(
                "GET /markets/keyset?",
                200,
                r#"{"markets":[{"conditionId":"0x023fac02","slug":"highest-temperature-in-munich-on-december-3-2026-0c","version":"v2","rewardsMinSize":50,"rewardsMaxSpread":4.5,"clobRewards":[{"rewardsDailyRate":90}]}]}"#
                    .to_string(),
            )]);
            let api = PolymarketApi::new(
                base.clone(),
                "https://clob.polymarket.com".to_string(),
                None,
                None,
                None,
                None,
                Some(0),
            );
            let _ = api.get_rewards_markets_gamma(100, 1).await;
            let seen = server.join().expect("server");
            let request_line = seen[0].lines().next().unwrap_or_default().to_string();
            assert!(request_line.contains("version=v1"), "{request_line}");
            assert!(request_line.contains("version=v2"), "{request_line}");
        });
    }

    #[test]
    fn relayer_wallet_nonce_prefers_documented_endpoint_then_falls_back() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let api = deposit_wallet_test_api();
            let signer = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266";
            let (base, server) = spawn_canned_http_server(vec![(
                "GET /v1/account/transactions/params?",
                200,
                format!(r#"{{"address":"{signer}","nonce":"42"}}"#),
            )]);
            let nonce = api
                .fetch_relayer_wallet_nonce_at(base.as_str(), signer, "user-key", signer)
                .await
                .expect("documented nonce");
            assert_eq!(nonce, "42");
            let seen = server.join().expect("server");
            let request = seen[0].to_ascii_lowercase();
            assert!(request.contains("type=wallet"), "{request}");
            assert!(request.contains(&format!("address={signer}")), "{request}");
            assert!(request.contains("relayer_api_key: user-key"), "{request}");
            assert!(
                request.contains(&format!("relayer_api_key_address: {signer}")),
                "{request}"
            );

            let (base, server) = spawn_canned_http_server(vec![
                (
                    "GET /v1/account/transactions/params?",
                    404,
                    r#"{"error":"not found"}"#.to_string(),
                ),
                ("GET /nonce?", 200, r#"{"nonce":9}"#.to_string()),
            ]);
            let nonce = api
                .fetch_relayer_wallet_nonce_at(base.as_str(), signer, "user-key", signer)
                .await
                .expect("fallback nonce");
            assert_eq!(nonce, "9");
            let seen = server.join().expect("server");
            assert!(seen[1].to_ascii_lowercase().contains("type=wallet"));
        });
    }

    #[test]
    fn data_api_v2_positions_follow_cursor_and_keep_v1_field_names() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let api = deposit_wallet_test_api();
            let wallet = "0x1111111111111111111111111111111111111111";
            let row = |token: &str, size: f64, redeemable: bool| {
                serde_json::json!({
                    "proxy_wallet": wallet,
                    "token_id": token,
                    "condition_id": TEST_V1_CONDITION,
                    "current_size": size,
                    "avg_price": 0.5,
                    "current_price": 1.0,
                    "entry_cost_usdc": size * 0.5,
                    "current_value": size,
                    "unrealized_pnl": size * 0.5,
                    "realized_pnl": 0.0,
                    "redeemable": redeemable,
                    "mergeable": false,
                    "negative_risk": false,
                    "outcome": "Up",
                    "outcome_index": 0,
                    "status": if redeemable { "REDEEMABLE" } else { "OPEN" }
                })
            };
            let page1 = serde_json::json!({
                "data": [row(TEST_V1_TOKEN, 12.5, true)],
                "pagination": {"limit": 100, "offset": 0, "has_more": true, "next_cursor": "c2"}
            });
            let page2 = serde_json::json!({
                "data": [row(TEST_V2_TOKEN, 3.0, false)],
                "pagination": {"limit": 100, "offset": 0, "has_more": false, "next_cursor": null}
            });
            let (base, server) = spawn_canned_http_server(vec![
                ("GET /v2/positions?", 200, page1.to_string()),
                ("GET /v2/positions?", 200, page2.to_string()),
            ]);
            let rows = api
                .get_wallet_positions_v2_at(base.as_str(), wallet)
                .await
                .expect("positions");
            let seen = server.join().expect("server");
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["asset"].as_str(), Some(TEST_V1_TOKEN));
            assert_eq!(rows[0]["conditionId"].as_str(), Some(TEST_V1_CONDITION));
            assert_eq!(rows[0]["size"].as_f64(), Some(12.5));
            assert_eq!(rows[0]["avgPrice"].as_f64(), Some(0.5));
            assert_eq!(rows[0]["curPrice"].as_f64(), Some(1.0));
            assert_eq!(rows[0]["initialValue"].as_f64(), Some(6.25));
            assert_eq!(rows[0]["cashPnl"].as_f64(), Some(6.25));
            assert_eq!(rows[0]["current_size"].as_f64(), Some(12.5));
            assert_eq!(rows[1]["asset"].as_str(), Some(TEST_V2_TOKEN));
            let first = seen[0].to_ascii_lowercase();
            assert!(first.contains(&format!("user={wallet}")), "{first}");
            assert!(first.contains("filter_type=tokens"), "{first}");
            assert!(first.contains("include_archived=true"), "{first}");
            assert!(first.contains("user-agent: api-client/1.0"), "{first}");
            assert!(!first.contains("cursor="), "{first}");
            assert!(seen[1].contains("cursor=c2"), "{}", seen[1]);

            // A v2 row without current_size must fail the scan, not read as zero shares.
            let mut broken = row(TEST_V1_TOKEN, 1.0, true);
            broken.as_object_mut().unwrap().remove("current_size");
            broken["size"] = serde_json::json!(10.0);
            let (base, server) = spawn_canned_http_server(vec![(
                "GET /v2/positions?",
                200,
                serde_json::json!({"data": [broken], "pagination": {"has_more": false, "next_cursor": null}})
                    .to_string(),
            )]);
            let err = api
                .get_wallet_positions_v2_at(base.as_str(), wallet)
                .await
                .expect_err("malformed row");
            assert!(err.to_string().contains("Malformed v2 wallet position"));
            server.join().expect("server");

            // Retired v1 shape (bare array) is not accepted silently.
            let (base, server) =
                spawn_canned_http_server(vec![("GET /v2/positions?", 200, "[]".to_string())]);
            assert!(api
                .get_wallet_positions_v2_at(base.as_str(), wallet)
                .await
                .is_err());
            server.join().expect("server");
        });
    }

    #[test]
    fn data_api_v2_activity_pages_until_limit_and_keeps_v1_field_names() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let api = deposit_wallet_test_api();
            let user = "0x1111111111111111111111111111111111111111";
            let row = |ts: i64| {
                serde_json::json!({
                    "proxy_wallet": user,
                    "timestamp": ts,
                    "condition_id": TEST_V1_CONDITION,
                    "type": "TRADE",
                    "size": 5.0,
                    "usdc_size": 2.5,
                    "transaction_hash": "0xabc",
                    "price": 0.5,
                    "token_id": TEST_V1_TOKEN,
                    "side": "BUY",
                    "outcome_index": 0
                })
            };
            let page1 = serde_json::json!({
                "data": [row(3), row(2)],
                "pagination": {"has_more": true, "next_cursor": "n2"}
            });
            let page2 = serde_json::json!({
                "data": [row(1), row(0)],
                "pagination": {"has_more": true, "next_cursor": "n3"}
            });
            let (base, server) = spawn_canned_http_server(vec![
                ("GET /v2/activity?", 200, page1.to_string()),
                ("GET /v2/activity?", 200, page2.to_string()),
            ]);
            let rows = api
                .get_user_activity_v2_at(base.as_str(), user, 3)
                .await
                .expect("activity");
            let seen = server.join().expect("server");
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0]["usdcSize"].as_f64(), Some(2.5));
            assert_eq!(rows[0]["transactionHash"].as_str(), Some("0xabc"));
            assert_eq!(rows[0]["asset"].as_str(), Some(TEST_V1_TOKEN));
            assert_eq!(rows[0]["conditionId"].as_str(), Some(TEST_V1_CONDITION));
            assert_eq!(rows[2]["timestamp"].as_i64(), Some(1));
            assert!(seen[0].contains("limit=3"), "{}", seen[0]);
            assert!(seen[0]
                .to_ascii_lowercase()
                .contains("user-agent: api-client/1.0"));
            assert!(seen[1].contains("cursor=n2"), "{}", seen[1]);
        });
    }

    fn test_order_domain() -> Eip712Domain {
        let config = contract_config(POLYGON, false).expect("contract config for polygon");
        let exchange = config.exchange_v2.unwrap_or(config.exchange);
        Eip712Domain {
            name: Some(Cow::Borrowed("Polymarket CTF Exchange")),
            version: Some(Cow::Borrowed("2")),
            chain_id: Some(U256::from(POLYGON)),
            verifying_contract: Some(exchange),
            ..Eip712Domain::default()
        }
    }

    fn fallback_test_order_with_salt(salt: u64) -> ClobOrder {
        let maker = AlloyAddress::from_str("0x1111111111111111111111111111111111111111")
            .expect("maker address");

        let mut order = ClobOrder::default();
        order.salt = U256::from(salt);
        order.maker = maker;
        order.signer = maker;
        // A CTF token ID (bit 40 set); small IDs such as 1 are Protocol V2 position IDs.
        order.tokenId = U256::from(1_099_511_627_777_u64);
        order.makerAmount = U256::from(10_000_000_u64);
        order.takerAmount = U256::from(5_000_000_u64);
        order.timestamp = U256::from(1_700_000_000_000_u64);
        order.metadata = B256::ZERO;
        order.builder = B256::ZERO;
        order.side = Side::Buy as u8;
        order.signatureType = SignatureType::Proxy as u8;
        order
    }

    #[test]
    fn same_signed_payload_keeps_same_hash_and_body() {
        let domain = test_order_domain();
        let order_a = fallback_test_order_with_salt(123_456);
        let order_b = fallback_test_order_with_salt(123_456);

        let hash_a = order_a.eip712_signing_hash(&domain);
        let hash_b = order_b.eip712_signing_hash(&domain);
        assert_eq!(
            hash_a, hash_b,
            "same order fields/salt must produce the same EIP-712 hash"
        );

        let signature = Signature::new(U256::from(1_u64), U256::from(2_u64), false);
        let signed_a = ClobSignedOrder::builder()
            .payload(polymarket_client_sdk_v2::clob::types::OrderPayload::new(
                order_a,
                U256::ZERO,
            ))
            .signature(signature)
            .order_type(OrderType::GTC)
            .owner(Uuid::nil())
            .build();
        let signed_b = ClobSignedOrder::builder()
            .payload(polymarket_client_sdk_v2::clob::types::OrderPayload::new(
                order_b,
                U256::ZERO,
            ))
            .signature(signature)
            .order_type(OrderType::GTC)
            .owner(Uuid::nil())
            .build();

        let body_a = serde_json::to_string(&signed_a).expect("serialize signed order a");
        let body_b = serde_json::to_string(&signed_b).expect("serialize signed order b");
        assert_eq!(
            body_a, body_b,
            "same signed order payload must serialize identically"
        );
        assert_eq!(
            PolymarketApi::fallback_order_id_from_signed_order(&signed_a, false),
            Some(format!("{:#x}", hash_a))
        );
    }

    #[test]
    fn fallback_order_domain_tracks_negative_risk_contract() {
        // A CTF token ID (bits 40..=103 set); a V2 position ID would use Exchange V3 for both.
        let ctf_token = U256::from(1_099_511_628_775_u64);
        let standard = PolymarketApi::order_v2_domain(false, ctf_token).expect("standard domain");
        let negative = PolymarketApi::order_v2_domain(true, ctf_token).expect("neg-risk domain");
        let standard_exchange = contract_config(POLYGON, false)
            .and_then(|config| config.exchange_v2)
            .expect("standard V2 exchange");
        let negative_exchange = contract_config(POLYGON, true)
            .and_then(|config| config.exchange_v2)
            .expect("neg-risk V2 exchange");

        assert_eq!(standard.verifying_contract, Some(standard_exchange));
        assert_eq!(negative.verifying_contract, Some(negative_exchange));
        assert_ne!(standard.verifying_contract, negative.verifying_contract);
    }

    // Fixed fields reproduced offline with @polymarket/client 0.11.0 (owner/deposit-wallet mode).
    fn ts_sdk_vector_order(token_id: u64) -> ClobSignedOrder {
        use polymarket_client_sdk_v2::clob::types::{OrderPayload, OrderSignature, OrderV2};

        let mut order = OrderV2::default();
        order.salt = U256::from(12_345_u64);
        order.maker = AlloyAddress::from_str("0x1111111111111111111111111111111111111111")
            .expect("maker address");
        order.signer = order.maker;
        order.tokenId = U256::from(token_id);
        order.makerAmount = U256::from(50_000_000_u64);
        order.takerAmount = U256::from(100_000_000_u64);
        order.side = Side::Buy as u8;
        order.signatureType = SignatureType::Poly1271 as u8;
        order.timestamp = U256::from(1_700_000_000_000_u64);
        ClobSignedOrder::builder()
            .payload(OrderPayload::new(order, U256::from(1_700_001_000_u64)))
            .signature(OrderSignature::Wrapped("0x".to_owned()))
            .order_type(OrderType::GTD)
            .owner(Uuid::nil())
            .build()
    }

    #[test]
    fn fallback_order_id_vectors_match_ts_sdk() {
        for (token_id, neg_risk, expected) in [
            (
                1_099_511_628_775_u64,
                false,
                "0xef2dc34b06eb483a3917460e0255b71110b322c81596bda7df925fea10dcdbf7",
            ),
            (
                1_099_511_628_775,
                true,
                "0xd531de0702495e144aafca8bd795047ba23723100fec2630dcde23856593f95a",
            ),
            // V2 position ID: Exchange V3 regardless of the neg-risk flag.
            (
                999,
                false,
                "0xdc459bfa9b25bca7d1715a8f5f989b77947f1b50736573ff150aeaeb2b83f948",
            ),
            (
                999,
                true,
                "0xdc459bfa9b25bca7d1715a8f5f989b77947f1b50736573ff150aeaeb2b83f948",
            ),
        ] {
            assert_eq!(
                PolymarketApi::fallback_order_id_from_signed_order(
                    &ts_sdk_vector_order(token_id),
                    neg_risk,
                ),
                Some(expected.to_owned()),
                "token={token_id} neg_risk={neg_risk}"
            );
        }
    }

    #[test]
    fn protocol_v2_position_ids_choose_exchange_v3_and_conditional_v2() {
        let exchange_v3 = AlloyAddress::from_str("0xe3333700cA9d93003F00f0F71f8515005F6c00Aa")
            .expect("Exchange V3");
        // Live Gamma ids (1 Dec 2026): sol-updown-5m-1796102700 (v2) and eth-updown-5m (v1).
        let v2_position = U256::from_str(
            "514553003494873710844736705620616575910892155390266456003324522716706373632",
        )
        .unwrap();
        let ctf_token = U256::from_str(
            "88408878096515639470608267112099737184515011808070046323568271127856853087264",
        )
        .unwrap();
        assert!(is_v2_position_id(v2_position));
        assert!(is_v2_position_id(U256::from(999_u64)));
        assert!(is_v2_position_id(U256::from(1_u64) << 39));
        assert!(is_v2_position_id(U256::from(1_u64) << 104));
        assert!(!is_v2_position_id(U256::from(1_u64) << 40));
        assert!(!is_v2_position_id(U256::from(1_u64) << 103));
        assert!(!is_v2_position_id(ctf_token));

        for neg_risk in [false, true] {
            let domain = PolymarketApi::order_v2_domain(neg_risk, v2_position).expect("V3");
            assert_eq!(domain.version.as_deref(), Some("3"));
            assert_eq!(domain.verifying_contract, Some(exchange_v3));
            let domain = PolymarketApi::order_v2_domain(neg_risk, ctf_token).expect("V2");
            assert_eq!(domain.version.as_deref(), Some("2"));
            assert_eq!(
                domain.verifying_contract,
                contract_config(POLYGON, neg_risk).and_then(|config| config.exchange_v2)
            );
        }

        assert_eq!(
            PolymarketApi::conditional_asset_type(v2_position),
            AssetType::ConditionalV2
        );
        assert_eq!(
            PolymarketApi::conditional_asset_type(ctf_token),
            AssetType::Conditional
        );
        let request =
            polymarket_client_sdk_v2::clob::types::request::BalanceAllowanceRequest::builder()
                .asset_type(PolymarketApi::conditional_asset_type(v2_position))
                .token_id(U256::from(1_u64))
                .signature_type(SignatureType::Poly1271)
                .build();
        assert_eq!(
            request.query_params(None),
            "?asset_type=CONDITIONAL-V2&token_id=1&signature_type=3"
        );
    }

    async fn vector_client(
        signer: &PrivateKeySigner,
        signature_type: SignatureType,
    ) -> ClobClient<Authenticated<Normal>> {
        let mut builder = ClobClient::new("http://127.0.0.1:1", ClobConfig::default())
            .unwrap()
            .authentication_builder(signer)
            .credentials(Credentials::default())
            .signature_type(signature_type);
        if signature_type != SignatureType::Eoa {
            builder = builder.funder(
                AlloyAddress::from_str("0x1111111111111111111111111111111111111111").unwrap(),
            );
        }
        builder.authenticate().await.unwrap()
    }

    fn vector_signer() -> PrivateKeySigner {
        // Public synthetic test scalar, never a credential.
        let mut scalar = [0_u8; 32];
        scalar[31] = 1;
        PrivateKeySigner::from_bytes(&B256::from(scalar))
            .unwrap()
            .with_chain_id(Some(POLYGON))
    }

    #[tokio::test]
    async fn deposit_wallet_signing_follows_the_callers_neg_risk_flag_and_exchange_v3() {
        use polymarket_client_sdk_v2::clob::types::SignableOrder;

        let signer = vector_signer();
        let client = vector_client(&signer, SignatureType::Poly1271).await;
        let signable = |token_id: u64| {
            let signed = ts_sdk_vector_order(token_id);
            SignableOrder::builder()
                .payload(signed.payload)
                .order_type(OrderType::GTD)
                .build()
        };
        // The neg-risk cache says "standard"; the caller's flag wins for signature and id.
        let token = U256::from(1_099_511_628_775_u64);
        client.set_neg_risk(token, false);
        let signed = client
            .sign_with_neg_risk(&signer, signable(1_099_511_628_775), true)
            .await
            .unwrap();
        // @polymarket/client 0.11.0 owner-mode neg-risk vector (prefix).
        assert!(signed
            .signature
            .to_string()
            .starts_with("0xe2a3528c00b39ad6c35f08faefa616d604bffd39dd10a2b21e1fac6e93eca3"));
        assert_eq!(
            PolymarketApi::fallback_order_id_from_signed_order(&signed, true).as_deref(),
            Some("0xd531de0702495e144aafca8bd795047ba23723100fec2630dcde23856593f95a")
        );

        // A V2 position ID signs for Exchange V3 whatever the flag.
        for neg_risk in [false, true] {
            let signed = client
                .sign_with_neg_risk(&signer, signable(999), neg_risk)
                .await
                .unwrap();
            assert!(signed
                .signature
                .to_string()
                .starts_with("0x494bf974c1a5895cb53ca44c05aa133b6f02d64e109b3fef5add9a6c904a3c"));
        }
    }

    #[tokio::test]
    async fn ecdsa_wallet_types_sign_v2_position_ids_for_exchange_v3() {
        use polymarket_client_sdk_v2::clob::types::{OrderPayload, OrderV2, SignableOrder};

        let signer = vector_signer();
        for signature_type in [
            SignatureType::Eoa,
            SignatureType::Proxy,
            SignatureType::GnosisSafe,
        ] {
            let client = vector_client(&signer, signature_type).await;
            for (token_id, neg_risk) in [
                (999_u64, false),
                (999, true),
                (1_099_511_628_775, false),
                (1_099_511_628_775, true),
            ] {
                let mut order = OrderV2::default();
                order.salt = U256::from(7_u64);
                order.maker = if signature_type == SignatureType::Eoa {
                    signer.address()
                } else {
                    AlloyAddress::from_str("0x1111111111111111111111111111111111111111").unwrap()
                };
                order.signer = signer.address();
                order.tokenId = U256::from(token_id);
                order.makerAmount = U256::from(5_000_000_u64);
                order.takerAmount = U256::from(10_000_000_u64);
                order.side = Side::Buy as u8;
                order.signatureType = signature_type as u8;
                let signable = SignableOrder::builder()
                    .payload(OrderPayload::new(order.clone(), U256::ZERO))
                    .order_type(OrderType::GTC)
                    .build();
                let signed = client
                    .sign_with_neg_risk(&signer, signable, neg_risk)
                    .await
                    .unwrap();
                let domain = PolymarketApi::order_v2_domain(neg_risk, order.tokenId).unwrap();
                let expected = signer
                    .sign_hash(&order.eip712_signing_hash(&domain))
                    .await
                    .unwrap();
                assert_eq!(signed.signature, expected, "{signature_type:?} {token_id}");
                assert_eq!(
                    domain.version.as_deref(),
                    Some(if token_id == 999 { "3" } else { "2" })
                );
            }
        }
    }

    fn gamma_row(version: Option<&str>, clob: Option<&str>, positions: Option<Value>) -> Value {
        let mut row = serde_json::json!({
            "conditionId": "0x01233a07a77841a7915cf82821432cdfeb000000000000000000000000000000",
            "id": "1",
            "question": "Solana Up or Down",
            "slug": "sol-updown-5m-1796102700",
            "outcomes": "[\"Up\", \"Down\"]",
            "active": true,
            "closed": false
        });
        let obj = row.as_object_mut().unwrap();
        if let Some(version) = version {
            obj.insert("version".to_string(), Value::String(version.to_string()));
        }
        if let Some(clob) = clob {
            obj.insert("clobTokenIds".to_string(), Value::String(clob.to_string()));
        }
        if let Some(positions) = positions {
            obj.insert("positionIds".to_string(), positions);
        }
        row
    }

    // Live Gamma row shape (1 Dec 2026, sol-updown-5m-1796102700): positionIds is an array,
    // clobTokenIds a JSON string listing the same ids.
    const SOL_V2_UP: &str =
        "514553003494873710844736705620616575910892155390266456003324522716706373632";
    const SOL_V2_DOWN: &str =
        "514553003494873710844736705620616575910892155390266456003324522716706373633";

    #[test]
    fn gamma_v2_rows_use_position_ids_and_fail_closed_on_mismatch() {
        let clob = format!("[\"{SOL_V2_UP}\", \"{SOL_V2_DOWN}\"]");
        let positions = serde_json::json!([SOL_V2_UP, SOL_V2_DOWN]);

        let market = PolymarketApi::parse_market_from_gamma_value(gamma_row(
            Some("v2"),
            Some(clob.as_str()),
            Some(positions.clone()),
        ))
        .expect("live v2 row");
        let ids: Vec<String> =
            serde_json::from_str(market.clob_token_ids.as_deref().unwrap()).unwrap();
        assert_eq!(ids, vec![SOL_V2_UP.to_string(), SOL_V2_DOWN.to_string()]);

        // V2 row without clobTokenIds: positionIds supply the ids.
        let market = PolymarketApi::parse_market_from_gamma_value(gamma_row(
            Some("v2"),
            None,
            Some(positions.clone()),
        ))
        .expect("v2 row without clobTokenIds");
        assert!(market.clob_token_ids.unwrap().contains(SOL_V2_DOWN));

        // V2 row whose clobTokenIds disagree with positionIds, reversed ids, an unknown version,
        // version null, and a v1 row carrying a V2-shaped id are all refused.
        let reversed = format!("[\"{SOL_V2_DOWN}\", \"{SOL_V2_UP}\"]");
        let rejected = [
            gamma_row(Some("v2"), Some(reversed.as_str()), Some(positions.clone())),
            gamma_row(
                Some("v2"),
                None,
                Some(serde_json::json!([SOL_V2_DOWN, SOL_V2_UP])),
            ),
            gamma_row(Some("v3"), Some(clob.as_str()), Some(positions.clone())),
            gamma_row(Some("v1"), Some(clob.as_str()), None),
            {
                let mut row = gamma_row(None, Some(clob.as_str()), None);
                row["version"] = Value::Null;
                row
            },
        ];
        for row in rejected {
            let error = PolymarketApi::parse_market_from_gamma_value(row.clone())
                .expect_err("must fail closed");
            assert!(PolymarketApi::is_gamma_ids_rejected(&error), "{row}");
        }

        // A v1 row keeps its CTF clobTokenIds; its own positionIds are never used.
        let ctf = "[\"88408878096515639470608267112099737184515011808070046323568271127856853087264\", \"85104401155050059066073139267820171601783337187439382788883311901037491240121\"]";
        for version in [Some("v1"), None] {
            let market = PolymarketApi::parse_market_from_gamma_value(gamma_row(
                version,
                Some(ctf),
                Some(positions.clone()),
            ))
            .expect("v1 row");
            assert!(market.clob_token_ids.unwrap().contains(
                "88408878096515639470608267112099737184515011808070046323568271127856853087264"
            ));
        }
    }

    #[test]
    fn active_markets_list_keeps_valid_v1_and_v2_rows_and_skips_rejected_ones() {
        let clob = format!("[\"{SOL_V2_UP}\", \"{SOL_V2_DOWN}\"]");
        let positions = serde_json::json!([SOL_V2_UP, SOL_V2_DOWN]);
        let mut bad = gamma_row(Some("v2"), Some(clob.as_str()), Some(positions.clone()));
        bad["slug"] = Value::String("bad-row".to_string());
        bad["positionIds"] = serde_json::json!([SOL_V2_DOWN, SOL_V2_UP]);
        let payload = serde_json::json!({
            "events": [
                {"markets": [
                    gamma_row(Some("v2"), Some(clob.as_str()), Some(positions)),
                    bad
                ]},
                {"markets": [gamma_row(
                    Some("v1"),
                    Some("[\"88408878096515639470608267112099737184515011808070046323568271127856853087264\", \"85104401155050059066073139267820171601783337187439382788883311901037491240121\"]"),
                    None
                )]}
            ],
            "next_cursor": null
        });
        let markets = active_markets_from_value(&payload).expect("page");
        assert_eq!(markets.len(), 2);
        assert!(markets.iter().all(|market| market.slug != "bad-row"));
    }

    #[test]
    fn rebuilding_with_new_salt_changes_order_hash() {
        let domain = test_order_domain();
        let hash_a = fallback_test_order_with_salt(111_111).eip712_signing_hash(&domain);
        let hash_b = fallback_test_order_with_salt(222_222).eip712_signing_hash(&domain);
        assert_ne!(
            hash_a, hash_b,
            "different salts must produce different EIP-712 hashes"
        );
    }

    #[test]
    fn active_markets_payload_parser_accepts_supported_envelopes() {
        let array_payload = br#"[{"markets": []}]"#;
        let parsed_array = parse_active_markets_payload(array_payload).expect("array parse");
        assert!(parsed_array.is_empty());

        let data_payload = br#"{"data":[{"markets": []}]}"#;
        let parsed_data = parse_active_markets_payload(data_payload).expect("data parse");
        assert!(parsed_data.is_empty());
    }

    #[test]
    fn active_markets_payload_parser_rejects_malformed_json() {
        let malformed = br#"{"data":[{"markets":"bad-shape"}]}"#;
        let err = parse_active_markets_payload(malformed).expect_err("must fail");
        let text = err.to_string();
        assert!(text.contains("Failed to parse active markets event row"));
    }

    // Shapes copied from Gamma /events/slug/<slug> on 1 Dec 2026 (btc-updown-1h-1796097600,
    // btc-updown-4h-1796086800 and the still-open btc-updown-1h-1796104800).
    fn gamma_updown_event(
        slug: &str,
        closed: bool,
        uma: Option<&str>,
        outcome_prices: &str,
        metadata: Option<serde_json::Value>,
    ) -> serde_json::Value {
        let mut market = serde_json::json!({
            "slug": slug,
            "outcomes": "[\"Up\", \"Down\"]",
            "outcomePrices": outcome_prices,
            "closed": closed,
            "endDate": "2026-12-01T05:00:00Z"
        });
        if let Some(status) = uma {
            market["umaResolutionStatus"] = serde_json::json!(status);
        }
        let mut event = serde_json::json!({
            "slug": slug,
            "closed": closed,
            "endDate": "2026-12-01T05:00:00Z",
            "markets": [market]
        });
        if let Some(metadata) = metadata {
            event["eventMetadata"] = metadata;
        }
        event
    }

    const AFTER_END: i64 = 1_796_097_600 + 3_600 + 300;

    #[test]
    fn gamma_updown_outcome_reads_resolved_outcome_prices() {
        let slug = "btc-updown-4h-1796086800";
        let up = gamma_updown_event(slug, true, Some("resolved"), "[\"1\", \"0\"]", None);
        assert_eq!(
            PolymarketApi::gamma_updown_outcome_from_event(&up, slug, AFTER_END),
            Some(true)
        );
        let down = gamma_updown_event(
            slug,
            true,
            Some("resolved"),
            "[\"0\", \"1\"]",
            Some(serde_json::json!({"priceToBeat": 1.0, "finalPrice": 2.0})),
        );
        // Resolved outcome prices win over the published prices.
        assert_eq!(
            PolymarketApi::gamma_updown_outcome_from_event(&down, slug, AFTER_END),
            Some(false)
        );
    }

    #[test]
    fn gamma_updown_outcome_uses_published_chainlink_prices_with_tie_up() {
        let slug = "btc-updown-1h-1796097600";
        let down = gamma_updown_event(
            slug,
            false,
            None,
            "[\"0.02\", \"0.98\"]",
            Some(serde_json::json!({
                "finalPrice": 60480.286202596624,
                "priceToBeat": 60494.57810346816
            })),
        );
        assert_eq!(
            PolymarketApi::gamma_updown_outcome_from_event(&down, slug, AFTER_END),
            Some(false)
        );
        let tie = gamma_updown_event(
            slug,
            false,
            None,
            "[\"0.5\", \"0.5\"]",
            Some(serde_json::json!({"finalPrice": 60480.5, "priceToBeat": 60480.5})),
        );
        assert_eq!(
            PolymarketApi::gamma_updown_outcome_from_event(&tie, slug, AFTER_END),
            Some(true)
        );
        // Before the window ends there is no answer, even if prices are present.
        assert_eq!(
            PolymarketApi::gamma_updown_outcome_from_event(&tie, slug, 1_796_097_600 + 60),
            None
        );
    }

    #[test]
    fn gamma_updown_outcome_never_guesses() {
        let slug = "btc-updown-1h-1796104800";
        // Open market: live mid prices and only priceToBeat.
        let open = gamma_updown_event(
            slug,
            false,
            None,
            "[\"0.53\", \"0.47\"]",
            Some(serde_json::json!({"priceToBeat": 60370.88092021908})),
        );
        assert_eq!(
            PolymarketApi::gamma_updown_outcome_from_event(&open, slug, AFTER_END),
            None
        );
        // Closed but not resolved: outcome prices are not final.
        let pending = gamma_updown_event(slug, true, Some("proposed"), "[\"1\", \"0\"]", None);
        assert_eq!(
            PolymarketApi::gamma_updown_outcome_from_event(&pending, slug, AFTER_END),
            None
        );
        // Hit-price style Yes/No market is not an Up/Down market.
        let mut yes_no = gamma_updown_event(slug, true, Some("resolved"), "[\"1\", \"0\"]", None);
        yes_no["markets"][0]["outcomes"] = serde_json::json!("[\"Yes\", \"No\"]");
        assert_eq!(
            PolymarketApi::gamma_updown_outcome_from_event(&yes_no, slug, AFTER_END),
            None
        );
        // Wrong market slug inside a multi-market event.
        let mut multi = gamma_updown_event(slug, true, Some("resolved"), "[\"1\", \"0\"]", None);
        let other = multi["markets"][0].clone();
        multi["markets"].as_array_mut().unwrap().push(other);
        assert_eq!(
            PolymarketApi::gamma_updown_outcome_from_event(&multi, "eth-updown-1h-1", AFTER_END),
            None
        );
    }
}
