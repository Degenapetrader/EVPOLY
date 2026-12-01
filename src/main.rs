// Modules are in lib.rs for reuse
use polymarket_arbitrage_bot::*;

mod mm_sport_holder_intel;

use anyhow::{Context, Result};
use chrono::{Datelike, Timelike, Utc};
use chrono_tz::America::New_York;
use clap::Parser;
use log::{debug, warn};
use polymarket_arbitrage_bot::bot_admin::{self, BotAdminContext};
use polymarket_arbitrage_bot::config::{Args, Config};
use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::{timeout, Duration, Instant};

use polymarket_arbitrage_bot::api::{PolymarketApi, RedeemConditionRequest, RewardsMarketEntry};
use polymarket_arbitrage_bot::arbiter::{
    Arbiter, ArbiterConfig, ArbiterDecisionStatus, StrategyIntent,
};
use polymarket_arbitrage_bot::entry_idempotency::{
    classify_entry_error, EnqueueDedupe, EntryIdempotencyConfig, EntryLogicalKey, EntryScopeKey,
    ExecutionErrorClass, WorkerDropReason, WorkerIdempotency,
};
use polymarket_arbitrage_bot::event_log::{init_event_log, log_event};
use polymarket_arbitrage_bot::evsnipe;
use polymarket_arbitrage_bot::market_discovery::{
    btc_disabled_fallback_market, discover_market, discover_solana_market, discover_xrp_market,
    eth_disabled_fallback_market, get_or_discover_markets, solana_disabled_fallback_market,
    xrp_disabled_fallback_market,
};
use polymarket_arbitrage_bot::mm::{
    self,
    sports_live_guard::{
        self, snapshot_from_gamma_market, sports_live_guard_decision, SportsLiveSnapshot,
    },
};
use polymarket_arbitrage_bot::models::Market;
use polymarket_arbitrage_bot::monitor::MarketMonitor;
use polymarket_arbitrage_bot::polymarket_ws::{
    self, new_shared_polymarket_ws_state, PolymarketWsConfig,
};
use polymarket_arbitrage_bot::security::constant_time_eq;
use polymarket_arbitrage_bot::size_policy;
use polymarket_arbitrage_bot::strategy::{
    new_shared_strategy_book, Direction, StrategyDecision, Timeframe, STRATEGY_ID_EVSNIPE_V1,
    STRATEGY_ID_MM_SPORT_V1, STRATEGY_ID_PREMARKET_V1,
};
use polymarket_arbitrage_bot::strategy_decider::{self, PremarketIntent, StrategyDeciderConfig};
use polymarket_arbitrage_bot::symbol_ownership;
use polymarket_arbitrage_bot::tracking_db::{
    db_contention_premarket_throttle_factor, db_lock_contention_snapshot,
    MmSportHolderSnapshotRecord, MmSportMarketRiskRecord, MmSportWalletProfileRecord,
    PendingOrderRecord, StrategyFeatureSnapshotIntentRecord, TrackingDb, TradeEventRecord,
};
use polymarket_arbitrage_bot::trader::{
    EntryExecutionMode, EvsnipeOrderIntent, LimitBuyExecutionOptions, Trader,
};
use polymarket_arbitrage_bot::weekend_policy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

static FATAL_PANIC_EXITING: AtomicBool = AtomicBool::new(false);
const MM_SPORT_DISCOVERY_SNAPSHOT_PATH: &str = "mm_sport_discovery_snapshot.json";
const MM_SPORT_DISCOVERY_SNAPSHOT_VERSION: u32 = 1;
const MM_SPORT_DISCOVERY_SNAPSHOT_MIN_SPORTS: usize = 100;
const MM_SPORT_DISCOVERY_SNAPSHOT_MAX_AGE_MS: i64 = 2 * 60 * 60 * 1_000;

fn install_fatal_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        if FATAL_PANIC_EXITING.swap(true, AtomicOrdering::SeqCst) {
            std::process::abort();
        }

        let ts = Utc::now().to_rfc3339();
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("unnamed");
        let panic_message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic payload unavailable".to_string());
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let line = format!(
            "fatal runtime panic ts={ts} thread={thread_name} location={location} message={panic_message}"
        );

        let _ = writeln!(io::stderr(), "{line}");
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open("evpoly-fatal-panic.log")
        {
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        }
        log_event(
            "runtime_fatal_panic",
            json!({
                "thread": thread_name,
                "location": location,
                "message": panic_message,
            }),
        );

        std::process::exit(101);
    }));
}

static DB_BACKGROUND_JITTER_NONCE: AtomicU64 = AtomicU64::new(1);
static MM_SPORT_ORDER_SUBMIT_THROTTLE_LOG_MS: AtomicU64 = AtomicU64::new(0);
const MM_SPORT_EXPIRED_ORDER_RECONCILE_GRACE_MS: i64 = 15_000;
const MM_SPORT_EXPIRED_ORDER_RECONCILE_RETRY_MS: i64 = 30_000;
const MM_SPORT_EXTREME_SIZE_REQUOTE_DELTA_PCT: f64 = 0.75;
const MM_SPORT_ORDER_SUBMIT_THROTTLE_LOG_COOLDOWN_MS: u64 = 30_000;
const MM_SPORT_MIN_ENTRY_TOP_BID_SKIP_LOG_COOLDOWN_MS: i64 = 30_000;
const MM_SPORT_INVENTORY_EXIT_MODE_LOG_COOLDOWN_MS: i64 = 30_000;

fn should_log_atomic_ms(last: &AtomicU64, now_ms: i64, cooldown_ms: u64) -> bool {
    let Ok(now_ms_u64) = u64::try_from(now_ms.max(0)) else {
        return false;
    };
    let mut observed = last.load(AtomicOrdering::Relaxed);
    loop {
        if now_ms_u64.saturating_sub(observed) < cooldown_ms {
            return false;
        }
        match last.compare_exchange(
            observed,
            now_ms_u64,
            AtomicOrdering::Relaxed,
            AtomicOrdering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(next) => observed = next,
        }
    }
}

/// A writer that writes to both stderr (terminal) and shared history sink.
struct DualWriter {
    stderr: io::Stderr,
}

impl Write for DualWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Write to stderr (terminal) - stderr is already thread-safe
        let _ = self.stderr.write_all(buf);
        polymarket_arbitrage_bot::append_history_bytes(buf);

        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stderr.flush()?;
        polymarket_arbitrage_bot::flush_history_file();
        Ok(())
    }
}

// Make DualWriter Send + Sync for use with env_logger
unsafe impl Send for DualWriter {}
unsafe impl Sync for DualWriter {}

/// Macro to log to both stderr and history.toml (like eprintln! but also saves to file)
#[macro_export]
macro_rules! log_println {
    ($($arg:tt)*) => {
        {
            let message = format!($($arg)*);
            polymarket_arbitrage_bot::log_to_history(&format!("{}\n", message));
        }
    };
}

#[derive(Debug, Clone)]
struct ArbiterExecutionTiming {
    decision_ts_ms: i64,
    enqueue_ts_ms: Option<i64>,
    dequeue_ts_ms: Option<i64>,
    worker_start_ts_ms: Option<i64>,
    submit_start_ts_ms: Option<i64>,
    worker_done_ts_ms: Option<i64>,
    proxy_update_ts_ms: Option<i64>,
    proxy_age_at_decision_ms: Option<i64>,
}

impl ArbiterExecutionTiming {
    fn new_decision(now_ms: i64) -> Self {
        Self {
            decision_ts_ms: now_ms,
            enqueue_ts_ms: None,
            dequeue_ts_ms: None,
            worker_start_ts_ms: None,
            submit_start_ts_ms: None,
            worker_done_ts_ms: None,
            proxy_update_ts_ms: None,
            proxy_age_at_decision_ms: None,
        }
    }

    fn with_proxy_snapshot(
        mut self,
        proxy_update_ts_ms: Option<i64>,
        proxy_age_ms: Option<i64>,
    ) -> Self {
        self.proxy_update_ts_ms = proxy_update_ts_ms.filter(|v| *v > 0);
        self.proxy_age_at_decision_ms = proxy_age_ms.filter(|v| *v >= 0);
        self
    }
}

#[derive(Debug, Clone)]
struct ArbiterExecutionRequest {
    request_id: String,
    intent: StrategyIntent,
    opportunity: polymarket_arbitrage_bot::detector::BuyOpportunity,
    entry_mode: EntryExecutionMode,
    limit_buy_options: LimitBuyExecutionOptions,
    rung_id: Option<String>,
    place_sell_orders: bool,
    source_timeframe: Option<String>,
    evsnipe_intent: Option<EvsnipeOrderIntent>,
    evsnipe_submit_outcome: Option<EvsnipeSubmitOutcomeSender>,
    timing: ArbiterExecutionTiming,
}

type EvsnipeSubmitOutcomeSender =
    Arc<StdMutex<Option<tokio::sync::oneshot::Sender<EvsnipeSubmitOutcome>>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvsnipeSubmitOutcome {
    Submitted,
    NoFill,
    Failed,
}

struct SubmitOutcomeGuard<T: Copy> {
    sender: Option<Arc<StdMutex<Option<tokio::sync::oneshot::Sender<T>>>>>,
    sent: bool,
    default_outcome: T,
}

impl<T: Copy> SubmitOutcomeGuard<T> {
    fn new(
        sender: Option<Arc<StdMutex<Option<tokio::sync::oneshot::Sender<T>>>>>,
        default_outcome: T,
    ) -> Self {
        Self {
            sender,
            sent: false,
            default_outcome,
        }
    }

    fn send(&mut self, outcome: T) {
        if self.sent {
            return;
        }
        self.sent = true;
        let Some(sender) = self.sender.as_ref() else {
            return;
        };
        let Ok(mut guard) = sender.lock() else {
            return;
        };
        if let Some(tx) = guard.take() {
            let _ = tx.send(outcome);
        }
    }
}

impl<T: Copy> Drop for SubmitOutcomeGuard<T> {
    fn drop(&mut self) {
        self.send(self.default_outcome);
    }
}

type EvsnipeSubmitOutcomeGuard = SubmitOutcomeGuard<EvsnipeSubmitOutcome>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArbiterEnqueueResult {
    Sent,
    Deduped,
    SkippedWeekendPause,
}

#[derive(Debug, Clone)]
struct MmSportMarket {
    condition_id: String,
    market_slug: String,
    is_sports_market: bool,
    polymarket_sports_game_id: Option<i64>,
    polymarket_sports_event_slug: Option<String>,
    polymarket_sports_event_state: Option<SportsLiveSnapshot>,
    reward_rate_per_day: f64,
    reward_min_size_shares: f64,
    reward_max_spread: f64,
    minimum_tick_size: f64,
    minimum_order_size_usd: f64,
    game_start_ts_ms: i64,
    market_end_ts_ms: i64,
    period_timestamp: u64,
    up_token_id: String,
    down_token_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MmSportMarketSnapshot {
    condition_id: String,
    market_slug: String,
    is_sports_market: bool,
    polymarket_sports_game_id: Option<i64>,
    polymarket_sports_event_slug: Option<String>,
    reward_rate_per_day: f64,
    reward_min_size_shares: f64,
    reward_max_spread: f64,
    minimum_tick_size: f64,
    minimum_order_size_usd: f64,
    game_start_ts_ms: i64,
    market_end_ts_ms: i64,
    period_timestamp: u64,
    up_token_id: String,
    down_token_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MmSportDiscoverySnapshot {
    version: u32,
    created_at_ms: i64,
    config_fingerprint: String,
    selected_sports: usize,
    rewards_rows: usize,
    market_count: usize,
    markets: Vec<MmSportMarketSnapshot>,
}

#[derive(Debug, Clone)]
struct MmSportDiscoveredCandidate {
    market: MmSportMarket,
    is_sports_market: bool,
    selected_via_gamma_fallback: bool,
}

#[derive(Debug, Clone, Default)]
struct MmSportDiscoveryReport {
    discovery_mode: String,
    rewards_source: String,
    rewards_fallback_used: bool,
    rewards_page_budget: u32,
    rewards_api_skipped_pages: u32,
    rewards_api_partial_due_to_error: bool,
    rewards_api_attempts_exhausted: bool,
    rewards_rows: usize,
    detail_candidate_rows: usize,
    skipped_detail_cap: usize,
    skipped_low_reward_rate: usize,
    skipped_inactive_or_closed: usize,
    skipped_sports: usize,
    skipped_non_sports: usize,
    skipped_non_match: usize,
    skipped_not_pregame: usize,
    skipped_missing_start_time: usize,
    skipped_missing_end_time: usize,
    skipped_sponsored_reward: usize,
    sponsored_reward_filter_failed: bool,
    sponsored_reward_condition_ids: Vec<String>,
    skipped_not_reward_eligible: usize,
    skipped_reward_min_shares_cap: usize,
    skipped_blocked_sport_league: usize,
    skipped_blocked_competition_level: usize,
    skipped_not_allowed_sport_league: usize,
    skipped_not_allowlisted_market: usize,
    skipped_missing_tokens: usize,
    clob_detail_ok: usize,
    clob_detail_error: usize,
    clob_detail_rate_limited: usize,
    gamma_fallback_ok: usize,
    gamma_fallback_error: usize,
    selected_markets: usize,
    selected_sports: usize,
    selected_nonsports: usize,
    selected_via_gamma_fallback: usize,
    deduped_conditions: usize,
    rate_limited_condition_ids: Vec<String>,
}

// Deprecated: the legacy queue guard is disabled and kept only as a marker while
// the strict slot FIFO guard replaces it. Do not use it for cancellation
// decisions; it is a snapshot heuristic and can treat added behind-us depth as
// useful queue-ahead protection.
#[derive(Debug, Clone)]
struct MmSportQueueGuard {
    condition_id: String,
    token_id: String,
    price: f64,
    live_shares: f64,
    ahead_shares: f64,
    last_book_ms: i64,
}

#[derive(Debug, Clone)]
struct MmSportFifoGuard {
    condition_id: String,
    token_id: String,
    side: String,
    price: f64,
    live_shares: f64,
    same_price_ahead_worst: f64,
    better_price_ahead: f64,
    last_book_ms: i64,
    first_seen_ms: i64,
}

fn mm_sport_update_fifo_guard(
    guard: &mut MmSportFifoGuard,
    condition_id: &str,
    token_id: &str,
    side: &str,
    price: f64,
    live_shares: f64,
    same_price_ahead: f64,
    better_price_ahead: f64,
    book_ms: i64,
    tick_size: f64,
) {
    let same_slot = mm_sport_price_close(guard.price, price, tick_size)
        && guard.condition_id.eq_ignore_ascii_case(condition_id)
        && guard.token_id.eq_ignore_ascii_case(token_id)
        && guard.side.eq_ignore_ascii_case(side);
    guard.condition_id = condition_id.to_string();
    guard.token_id = token_id.to_string();
    guard.side = side.to_string();
    guard.price = price;
    guard.same_price_ahead_worst = if same_slot {
        let previous_same_ahead = guard.same_price_ahead_worst.max(0.0);
        if previous_same_ahead.is_finite() && same_price_ahead.is_finite() {
            previous_same_ahead.min(same_price_ahead)
        } else {
            same_price_ahead
        }
    } else {
        same_price_ahead
    };
    guard.live_shares = live_shares;
    guard.better_price_ahead = better_price_ahead;
    guard.last_book_ms = book_ms;
}

#[derive(Default, Debug, Clone, Copy)]
struct ArbiterBatchEnqueueStats {
    sent: usize,
    deduped: usize,
    failed: usize,
}

#[derive(Debug, Clone)]
struct ArbiterBudgetReservation {
    strategy_id: String,
    timeframe: Timeframe,
    allocated_size_usd: f64,
}

#[derive(Debug, Default)]
struct ArbiterBudgetLedger {
    reserved_global_usd: f64,
    reserved_by_strategy: std::collections::HashMap<String, f64>,
    reserved_by_timeframe: std::collections::HashMap<Timeframe, f64>,
    reservations: std::collections::HashMap<String, ArbiterBudgetReservation>,
}

impl ArbiterBudgetLedger {
    fn reserve(
        &mut self,
        cfg: &ArbiterConfig,
        request_id: &str,
        intent: &StrategyIntent,
        requested_alloc_usd: f64,
    ) -> Option<f64> {
        let requested_alloc_usd = requested_alloc_usd.max(0.0);
        if requested_alloc_usd <= 0.0 {
            return None;
        }
        if let Some(existing) = self.reservations.get(request_id).cloned() {
            self.release(request_id);
            log_event(
                "arbiter_budget_request_id_collision_replaced",
                json!({
                    "request_id": request_id,
                    "existing_strategy_id": existing.strategy_id,
                    "existing_timeframe": existing.timeframe.as_str(),
                    "existing_allocated_size_usd": existing.allocated_size_usd,
                    "new_strategy_id": intent.strategy_id,
                    "new_timeframe": intent.timeframe.as_str(),
                    "new_requested_size_usd": requested_alloc_usd
                }),
            );
        }
        if !cfg.enabled {
            self.reservations.insert(
                request_id.to_string(),
                ArbiterBudgetReservation {
                    strategy_id: intent.strategy_id.clone(),
                    timeframe: intent.timeframe,
                    allocated_size_usd: requested_alloc_usd,
                },
            );
            return Some(requested_alloc_usd);
        }

        let strategy_cap = cfg
            .per_strategy_max_usd
            .get(&intent.strategy_id)
            .copied()
            .unwrap_or(cfg.global_max_usd)
            .max(0.0);
        let timeframe_cap = cfg
            .per_timeframe_max_usd
            .get(&intent.timeframe)
            .copied()
            .unwrap_or(f64::INFINITY)
            .max(0.0);
        let global_remaining = (cfg.global_max_usd - self.reserved_global_usd).max(0.0);
        let strategy_remaining = (strategy_cap
            - self
                .reserved_by_strategy
                .get(&intent.strategy_id)
                .copied()
                .unwrap_or(0.0))
        .max(0.0);
        let timeframe_remaining = (timeframe_cap
            - self
                .reserved_by_timeframe
                .get(&intent.timeframe)
                .copied()
                .unwrap_or(0.0))
        .max(0.0);
        let alloc = requested_alloc_usd
            .min(global_remaining)
            .min(strategy_remaining)
            .min(timeframe_remaining)
            .max(0.0);
        if alloc <= 0.0 {
            return None;
        }
        self.reserved_global_usd += alloc;
        *self
            .reserved_by_strategy
            .entry(intent.strategy_id.clone())
            .or_insert(0.0) += alloc;
        *self
            .reserved_by_timeframe
            .entry(intent.timeframe)
            .or_insert(0.0) += alloc;
        self.reservations.insert(
            request_id.to_string(),
            ArbiterBudgetReservation {
                strategy_id: intent.strategy_id.clone(),
                timeframe: intent.timeframe,
                allocated_size_usd: alloc,
            },
        );
        Some(alloc)
    }

    fn release(&mut self, request_id: &str) {
        let Some(reservation) = self.reservations.remove(request_id) else {
            return;
        };
        self.reserved_global_usd =
            (self.reserved_global_usd - reservation.allocated_size_usd).max(0.0);
        if let Some(value) = self
            .reserved_by_strategy
            .get_mut(reservation.strategy_id.as_str())
        {
            *value = (*value - reservation.allocated_size_usd).max(0.0);
            if *value <= 1e-9 {
                self.reserved_by_strategy
                    .remove(reservation.strategy_id.as_str());
            }
        }
        if let Some(value) = self.reserved_by_timeframe.get_mut(&reservation.timeframe) {
            *value = (*value - reservation.allocated_size_usd).max(0.0);
            if *value <= 1e-9 {
                self.reserved_by_timeframe.remove(&reservation.timeframe);
            }
        }
    }
}

#[derive(Debug)]
struct ArbiterBudgetGuard {
    ledger: Arc<StdMutex<ArbiterBudgetLedger>>,
    request_id: Option<String>,
}

impl ArbiterBudgetGuard {
    fn new(ledger: Arc<StdMutex<ArbiterBudgetLedger>>, request_id: String) -> Self {
        Self {
            ledger,
            request_id: Some(request_id),
        }
    }
}

impl Drop for ArbiterBudgetGuard {
    fn drop(&mut self) {
        if let Some(request_id) = self.request_id.take() {
            if let Ok(mut guard) = self.ledger.lock() {
                guard.release(request_id.as_str());
            }
        }
    }
}

#[derive(Debug, Default)]
struct EvsnipeRuntimeState {
    fired_conditions: std::collections::HashSet<String>,
    inflight_conditions: std::collections::HashSet<String>,
    fired_hit_legs: std::collections::HashSet<String>,
    inflight_hit_legs: std::collections::HashSet<String>,
    reserved_usd_by_condition: std::collections::HashMap<String, f64>,
    condition_expiry_ts: std::collections::HashMap<String, i64>,
    used_strategy_usd: f64,
    cap_log_last_ms: i64,
    busy_log_last_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvsnipeHitLeg {
    Pre,
    Confirm,
}

impl EvsnipeHitLeg {
    fn as_str(self) -> &'static str {
        match self {
            EvsnipeHitLeg::Pre => "pre",
            EvsnipeHitLeg::Confirm => "confirm",
        }
    }
}

fn evsnipe_hit_leg_key(condition_id: &str, leg: EvsnipeHitLeg) -> String {
    format!("{}:{}", condition_id, leg.as_str())
}

fn evsnipe_hit_leg_condition_id(leg_key: &str) -> &str {
    leg_key.split(':').next().unwrap_or(leg_key)
}

fn evsnipe_hit_leg_blocked(
    state: &EvsnipeRuntimeState,
    condition_id: &str,
    leg: EvsnipeHitLeg,
) -> bool {
    if state.fired_conditions.contains(condition_id) {
        return true;
    }

    let leg_key = evsnipe_hit_leg_key(condition_id, leg);
    if state.fired_hit_legs.contains(leg_key.as_str())
        || state.inflight_hit_legs.contains(leg_key.as_str())
    {
        return true;
    }

    if leg == EvsnipeHitLeg::Pre {
        let confirm_key = evsnipe_hit_leg_key(condition_id, EvsnipeHitLeg::Confirm);
        if state.fired_hit_legs.contains(confirm_key.as_str())
            || state.inflight_hit_legs.contains(confirm_key.as_str())
        {
            return true;
        }
    }

    false
}

fn evsnipe_release_reserved_leg(
    state: &mut EvsnipeRuntimeState,
    condition_id: &str,
    leg_size_usd: f64,
) {
    if let Some(total) = state.reserved_usd_by_condition.get_mut(condition_id) {
        *total = (*total - leg_size_usd).max(0.0);
        if *total < 1e-9 {
            state.reserved_usd_by_condition.remove(condition_id);
        }
    }
    state.used_strategy_usd = (state.used_strategy_usd - leg_size_usd).max(0.0);
}

fn evsnipe_condition_expiry_ts(end_ts: Option<i64>, now_sec: i64, max_days_to_expiry: u64) -> i64 {
    if let Some(end_ts) = end_ts {
        if end_ts > 0 {
            return end_ts;
        }
    }
    now_sec.saturating_add(
        i64::try_from(max_days_to_expiry)
            .ok()
            .unwrap_or(30)
            .saturating_mul(86_400),
    )
}

fn evsnipe_record_condition_expiry(
    state: &mut EvsnipeRuntimeState,
    condition_id: &str,
    end_ts: Option<i64>,
    now_sec: i64,
    max_days_to_expiry: u64,
) {
    if condition_id.trim().is_empty() {
        return;
    }
    let expiry_ts = evsnipe_condition_expiry_ts(end_ts, now_sec, max_days_to_expiry);
    match state.condition_expiry_ts.get_mut(condition_id) {
        Some(existing) => {
            *existing = (*existing).max(expiry_ts);
        }
        None => {
            state
                .condition_expiry_ts
                .insert(condition_id.to_string(), expiry_ts);
        }
    }
}

fn evsnipe_prune_runtime_state(
    state: &mut EvsnipeRuntimeState,
    now_sec: i64,
    grace_sec: i64,
    max_fired_conditions: usize,
    max_fired_hit_legs: usize,
) -> (usize, usize, usize, usize) {
    let cutoff = now_sec.saturating_sub(grace_sec.max(60));
    let mut removed_conditions = 0usize;
    let mut removed_hit_legs = 0usize;
    let mut removed_reserved = 0usize;
    let mut removed_expiry = 0usize;

    let inflight_condition_ids = state
        .inflight_hit_legs
        .iter()
        .map(|key| evsnipe_hit_leg_condition_id(key).to_string())
        .collect::<std::collections::HashSet<_>>();

    state.fired_conditions.retain(|condition_id| {
        if state.inflight_conditions.contains(condition_id) {
            return true;
        }
        let expiry = state
            .condition_expiry_ts
            .get(condition_id)
            .copied()
            .unwrap_or(i64::MAX);
        let keep = expiry >= cutoff;
        if !keep {
            removed_conditions = removed_conditions.saturating_add(1);
        }
        keep
    });

    state.fired_hit_legs.retain(|leg_key| {
        if state.inflight_hit_legs.contains(leg_key) {
            return true;
        }
        let condition_id = evsnipe_hit_leg_condition_id(leg_key);
        let expiry = state
            .condition_expiry_ts
            .get(condition_id)
            .copied()
            .unwrap_or(i64::MAX);
        let keep = expiry >= cutoff;
        if !keep {
            removed_hit_legs = removed_hit_legs.saturating_add(1);
        }
        keep
    });

    state
        .reserved_usd_by_condition
        .retain(|condition_id, reserved| {
            if state.inflight_conditions.contains(condition_id)
                || inflight_condition_ids.contains(condition_id)
            {
                return true;
            }
            if *reserved > 1e-9 {
                let expiry = state
                    .condition_expiry_ts
                    .get(condition_id)
                    .copied()
                    .unwrap_or(i64::MAX);
                let keep = expiry >= cutoff;
                if !keep {
                    removed_reserved = removed_reserved.saturating_add(1);
                }
                return keep;
            }
            removed_reserved = removed_reserved.saturating_add(1);
            false
        });

    let active_conditions = state
        .fired_conditions
        .iter()
        .cloned()
        .chain(state.inflight_conditions.iter().cloned())
        .chain(state.reserved_usd_by_condition.keys().cloned())
        .chain(
            state
                .fired_hit_legs
                .iter()
                .map(|key| evsnipe_hit_leg_condition_id(key).to_string()),
        )
        .chain(inflight_condition_ids)
        .collect::<std::collections::HashSet<_>>();
    state.condition_expiry_ts.retain(|condition_id, expiry_ts| {
        if active_conditions.contains(condition_id) {
            return true;
        }
        let keep = *expiry_ts >= cutoff;
        if !keep {
            removed_expiry = removed_expiry.saturating_add(1);
        }
        keep
    });

    if state.fired_conditions.len() > max_fired_conditions {
        let mut ranked = state
            .fired_conditions
            .iter()
            .map(|condition_id| {
                (
                    condition_id.clone(),
                    state
                        .condition_expiry_ts
                        .get(condition_id)
                        .copied()
                        .unwrap_or(i64::MIN),
                )
            })
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| b.1.cmp(&a.1));
        let keep = ranked
            .iter()
            .take(max_fired_conditions)
            .map(|(condition_id, _)| condition_id.clone())
            .collect::<std::collections::HashSet<_>>();
        state
            .fired_conditions
            .retain(|condition_id| keep.contains(condition_id));
    }

    if state.fired_hit_legs.len() > max_fired_hit_legs {
        let mut ranked = state
            .fired_hit_legs
            .iter()
            .map(|leg_key| {
                (
                    leg_key.clone(),
                    state
                        .condition_expiry_ts
                        .get(evsnipe_hit_leg_condition_id(leg_key))
                        .copied()
                        .unwrap_or(i64::MIN),
                )
            })
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| b.1.cmp(&a.1));
        let keep = ranked
            .iter()
            .take(max_fired_hit_legs)
            .map(|(leg_key, _)| leg_key.clone())
            .collect::<std::collections::HashSet<_>>();
        state
            .fired_hit_legs
            .retain(|leg_key| keep.contains(leg_key));
    }

    (
        removed_conditions,
        removed_hit_legs,
        removed_reserved,
        removed_expiry,
    )
}

type EvsnipeStickyWatchlist = std::collections::HashMap<
    String,
    std::collections::HashMap<String, evsnipe::EvsnipeMarketSpec>,
>;

fn evsnipe_watchlist_total_specs(sticky: &EvsnipeStickyWatchlist) -> usize {
    sticky.values().map(std::collections::HashMap::len).sum()
}

fn evsnipe_watchlist_remove_expired(sticky: &mut EvsnipeStickyWatchlist, now_sec: i64) -> usize {
    let mut removed = 0usize;
    sticky.retain(|_, by_condition| {
        by_condition.retain(|_, spec| {
            let keep = spec
                .end_ts
                .map(|end_ts| end_ts <= 0 || end_ts > now_sec)
                .unwrap_or(true);
            if !keep {
                removed = removed.saturating_add(1);
            }
            keep
        });
        !by_condition.is_empty()
    });
    removed
}

fn evsnipe_watchlist_merge_add_only(
    sticky: &mut EvsnipeStickyWatchlist,
    specs: &[evsnipe::EvsnipeMarketSpec],
) -> (usize, usize) {
    let mut added = 0usize;
    let mut updated = 0usize;
    for spec in specs {
        let condition_id = spec.condition_id.trim();
        if condition_id.is_empty() {
            continue;
        }
        let by_condition = sticky.entry(spec.symbol.clone()).or_default();
        if by_condition
            .insert(condition_id.to_string(), spec.clone())
            .is_some()
        {
            updated = updated.saturating_add(1);
        } else {
            added = added.saturating_add(1);
        }
    }
    (added, updated)
}

fn evsnipe_watchlist_snapshot(
    sticky: &EvsnipeStickyWatchlist,
) -> std::collections::HashMap<String, Vec<evsnipe::EvsnipeMarketSpec>> {
    let mut out: std::collections::HashMap<String, Vec<evsnipe::EvsnipeMarketSpec>> =
        std::collections::HashMap::new();
    for (symbol, by_condition) in sticky {
        let mut items = by_condition.values().cloned().collect::<Vec<_>>();
        items.sort_by(|a, b| a.strike_price.total_cmp(&b.strike_price));
        out.insert(symbol.clone(), items);
    }
    out
}

fn evsnipe_watchlist_hit_count(
    by_symbol: &std::collections::HashMap<String, Vec<evsnipe::EvsnipeMarketSpec>>,
) -> usize {
    by_symbol
        .values()
        .flat_map(|items| items.iter())
        .filter(|spec| spec.is_hit_rule())
        .count()
}

fn evsnipe_watchlist_symbol_breakdown(
    by_symbol: &std::collections::HashMap<String, Vec<evsnipe::EvsnipeMarketSpec>>,
) -> String {
    let mut parts = by_symbol
        .iter()
        .map(|(symbol, items)| format!("{}={}", symbol, items.len()))
        .collect::<Vec<_>>();
    parts.sort();
    parts.join(",")
}

fn env_bool_named(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .and_then(|v| {
            let normalized = v.trim().to_ascii_lowercase();
            match normalized.as_str() {
                "1" | "true" | "yes" | "on" => Some(true),
                "0" | "false" | "no" | "off" => Some(false),
                _ => None,
            }
        })
        .unwrap_or(default)
}

fn env_nonempty_named(name: &str) -> Option<String> {
    std::env::var(name).ok().and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn env_f64_named(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(default)
}

fn env_i64_named(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(default)
}

fn env_u64_named(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn env_usize_named(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

fn contention_warn_ms() -> i64 {
    static CONTENTION_WARN_MS: OnceLock<i64> = OnceLock::new();
    *CONTENTION_WARN_MS.get_or_init(|| {
        std::env::var("EVPOLY_RUNTIME_CONTENTION_WARN_MS")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(250)
            .max(1)
    })
}

fn log_runtime_contention(kind: &'static str, waited_ms: i64, payload: Value) {
    if waited_ms < contention_warn_ms() {
        return;
    }
    log_event(
        "runtime_contention",
        json!({
            "kind": kind,
            "waited_ms": waited_ms,
            "warn_threshold_ms": contention_warn_ms(),
            "payload": payload
        }),
    );
}

fn parse_rfc3339_to_ts_ms(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp_millis());
    }

    // Gamma/CLOB timestamps sometimes use a space separator instead of `T`.
    for fmt in [
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%z",
        "%Y-%m-%d %H:%M:%S%.f%z",
    ] {
        if let Ok(dt) = chrono::DateTime::parse_from_str(trimmed, fmt) {
            return Some(dt.timestamp_millis());
        }
    }

    // Fallback for UTC timestamps without explicit timezone.
    for fmt in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(naive.and_utc().timestamp_millis());
        }
    }

    if let Ok(date_only) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return date_only
            .and_hms_opt(0, 0, 0)
            .map(|dt| dt.and_utc().timestamp_millis());
    }

    None
}

fn parse_remaining_ms_from_error(err_text: &str) -> Option<i64> {
    let marker = "remaining_ms=";
    let start_idx = err_text.find(marker)?.saturating_add(marker.len());
    let mut raw_value = String::new();
    for ch in err_text[start_idx..].chars() {
        if ch.is_ascii_digit() || (raw_value.is_empty() && ch == '-') {
            raw_value.push(ch);
        } else {
            break;
        }
    }
    if raw_value.is_empty() || raw_value == "-" {
        return None;
    }
    raw_value.parse::<i64>().ok().map(|value| value.max(0))
}

fn tick_metadata_backoff_error(err_text: &str) -> bool {
    let lower = err_text.to_ascii_lowercase();
    lower.contains("tick metadata backoff active")
        || lower.contains("tick metadata prewarm rate-limited")
        || lower.contains("tick metadata build rate-limited")
        || (lower.contains("order metadata prewarm blocked") && lower.contains("tick metadata"))
}

fn mm_sport_prestart_exit_mode(
    now_ms: i64,
    game_start_ts_ms: i64,
    inventory_exit_start_sec: u64,
) -> bool {
    let inventory_exit_start_window_ms = inventory_exit_start_sec
        .saturating_mul(1_000)
        .min(i64::MAX as u64) as i64;
    game_start_ts_ms > 0
        && now_ms >= game_start_ts_ms.saturating_sub(inventory_exit_start_window_ms)
        && now_ms < game_start_ts_ms
}

fn mm_sport_force_exit_mode(now_ms: i64, game_start_ts_ms: i64) -> bool {
    game_start_ts_ms > 0
        && now_ms >= game_start_ts_ms.saturating_sub(MM_SPORT_FORCE_EXIT_WINDOW_MS)
        && now_ms < game_start_ts_ms
}

fn mm_sport_game_start_ts_ms_from_clob(
    details: &polymarket_arbitrage_bot::models::MarketDetails,
) -> Option<i64> {
    details
        .game_start_time
        .as_deref()
        .and_then(parse_rfc3339_to_ts_ms)
}

fn mm_sport_game_start_ts_ms_from_gamma(market: &Market) -> Option<i64> {
    market
        .game_start_time
        .as_deref()
        .and_then(parse_rfc3339_to_ts_ms)
        .or_else(|| {
            market
                .start_date
                .as_deref()
                .and_then(parse_rfc3339_to_ts_ms)
        })
}

fn mm_sport_market_end_ts_ms_from_clob(
    details: &polymarket_arbitrage_bot::models::MarketDetails,
) -> Option<i64> {
    parse_rfc3339_to_ts_ms(details.end_date_iso.as_str())
}

fn mm_sport_market_end_ts_ms_from_gamma(market: &Market) -> Option<i64> {
    market
        .end_date_iso
        .as_deref()
        .and_then(parse_rfc3339_to_ts_ms)
        .or_else(|| {
            market
                .end_date_iso_alt
                .as_deref()
                .and_then(parse_rfc3339_to_ts_ms)
        })
        .or_else(|| market.end_date.as_deref().and_then(parse_rfc3339_to_ts_ms))
}

fn mm_sport_nonsport_end_entry_halt(
    now_ms: i64,
    market_end_ts_ms: i64,
    end_exit_start_sec: u64,
) -> bool {
    if market_end_ts_ms <= 0 || end_exit_start_sec == 0 {
        return false;
    }
    let window_ms = end_exit_start_sec
        .saturating_mul(1_000)
        .min(i64::MAX as u64) as i64;
    now_ms >= market_end_ts_ms.saturating_sub(window_ms)
}

fn mm_sport_entry_schedule_allows_now(
    now_ms: i64,
    enabled: bool,
    days: &[u8],
    start_minute_utc: u16,
    end_minute_utc: u16,
) -> bool {
    if !enabled {
        return true;
    }
    let Some(now) = chrono::DateTime::<Utc>::from_timestamp_millis(now_ms) else {
        return false;
    };
    if days.is_empty() {
        return false;
    }

    let minute_of_day = now.hour().saturating_mul(60).saturating_add(now.minute());
    let today = now.weekday().number_from_monday() as u8;
    let start = u32::from(start_minute_utc).min(1_439);
    let end = u32::from(end_minute_utc).min(1_439);
    if start == end {
        return days.contains(&today);
    }
    if start < end {
        return days.contains(&today) && minute_of_day >= start && minute_of_day < end;
    }
    if minute_of_day >= start {
        return days.contains(&today);
    }
    if minute_of_day < end {
        let previous_day = if today == 1 { 7 } else { today - 1 };
        return days.contains(&previous_day);
    }
    false
}

fn mm_sport_sport_entry_schedule_allows_now(now_ms: i64, cfg: &mm::MmSportConfig) -> bool {
    mm_sport_entry_schedule_allows_now(
        now_ms,
        cfg.sport_entry_schedule_enabled,
        cfg.sport_entry_schedule_days_utc.as_slice(),
        cfg.sport_entry_schedule_start_minute_utc,
        cfg.sport_entry_schedule_end_minute_utc,
    )
}

fn mm_sport_nonsport_entry_schedule_allows_now(now_ms: i64, cfg: &mm::MmSportConfig) -> bool {
    mm_sport_entry_schedule_allows_now(
        now_ms,
        cfg.nonsport_entry_schedule_enabled,
        cfg.nonsport_entry_schedule_days_utc.as_slice(),
        cfg.nonsport_entry_schedule_start_minute_utc,
        cfg.nonsport_entry_schedule_end_minute_utc,
    )
}

fn mm_sport_reward_min_shares_cap_blocks_market(
    reward_min_size_shares: f64,
    shares_cap: f64,
) -> bool {
    shares_cap > 0.0 && reward_min_size_shares.is_finite() && reward_min_size_shares > shares_cap
}

fn mm_sport_reward_floor_shares_with_cap(
    reward_min_size_shares: f64,
    multiplier: f64,
    shares_cap: f64,
) -> f64 {
    let floor_shares = (reward_min_size_shares * multiplier).max(1.0);
    if shares_cap > 0.0 {
        floor_shares.min(shares_cap)
    } else {
        floor_shares
    }
}

fn mm_sport_add_filter_code(codes: &mut Vec<&'static str>, code: &'static str) {
    if !codes.contains(&code) {
        codes.push(code);
    }
}

fn mm_sport_is_sports_market(
    tags: &[String],
    primary_slug: &str,
    fallback_slug: &str,
    sports_market_type: Option<&str>,
) -> bool {
    if sports_market_type
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }

    let tags_match = tags.iter().any(|tag| {
        let normalized = tag.trim().to_ascii_lowercase();
        normalized == "sports"
            || normalized.starts_with("sport")
            || normalized.contains("sports")
            || normalized.contains("basketball")
            || normalized.contains("baseball")
            || normalized.contains("football")
            || normalized.contains("soccer")
            || normalized.contains("hockey")
            || normalized.contains("tennis")
            || normalized.contains("mma")
            || normalized.contains("golf")
    });
    if tags_match {
        return true;
    }

    if !mm_sport_filter_codes_for_market(tags, primary_slug, fallback_slug, "", sports_market_type)
        .is_empty()
    {
        return true;
    }

    for slug in [primary_slug, fallback_slug] {
        let normalized = slug.trim().to_ascii_lowercase();
        if normalized.starts_with("sports/")
            || normalized.starts_with("sports-")
            || normalized.contains("/sports/")
            || normalized.contains("/sports-")
        {
            return true;
        }
    }
    false
}

fn mm_sport_filter_codes_for_market(
    tags: &[String],
    primary_slug: &str,
    fallback_slug: &str,
    question: &str,
    sports_market_type: Option<&str>,
) -> Vec<&'static str> {
    let slug_values = vec![
        primary_slug.trim().to_ascii_lowercase(),
        fallback_slug.trim().to_ascii_lowercase(),
    ];
    let mut text_values = slug_values.clone();
    let question_lc = question.trim().to_ascii_lowercase();
    if !question_lc.is_empty() {
        text_values.push(question_lc);
    }
    if let Some(value) = sports_market_type
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        text_values.push(value.to_ascii_lowercase());
    }
    for tag in tags {
        let normalized = tag.trim().to_ascii_lowercase();
        if !normalized.is_empty() {
            text_values.push(normalized);
        }
    }

    let has_slug_prefix = |prefix: &str| slug_values.iter().any(|value| value.starts_with(prefix));
    let has_exact = |needle: &str| text_values.iter().any(|value| value == needle);
    let has_fragment = |needle: &str| text_values.iter().any(|value| value.contains(needle));

    let is_nfl =
        has_slug_prefix("nfl-") || has_exact("nfl") || has_fragment("national football league");
    let is_ncaafb = has_slug_prefix("ncaaf-")
        || has_slug_prefix("ncaafb-")
        || has_exact("ncaaf")
        || has_exact("ncaafb")
        || has_fragment("college football");
    let is_nba = has_slug_prefix("nba-")
        || has_exact("nba")
        || has_fragment("national basketball association");
    let is_wnba = has_slug_prefix("wnba-")
        || has_exact("wnba")
        || has_fragment("women's national basketball association");
    let is_ncaawb = has_slug_prefix("ncaaw-")
        || has_slug_prefix("ncaawb-")
        || has_exact("ncaaw")
        || has_exact("ncaawb")
        || has_fragment("women's college basketball");
    let is_ncaamb = has_slug_prefix("cbb-")
        || has_slug_prefix("ncaab-")
        || has_slug_prefix("ncaamb-")
        || has_exact("cbb")
        || has_exact("ncaab")
        || has_exact("ncaamb")
        || has_fragment("college basketball");
    let is_mlb =
        has_slug_prefix("mlb-") || has_exact("mlb") || has_fragment("major league baseball");
    let is_nhl =
        has_slug_prefix("nhl-") || has_exact("nhl") || has_fragment("national hockey league");
    let is_epl = has_slug_prefix("epl-")
        || has_exact("epl")
        || has_fragment("premier league")
        || has_fragment("english premier league");
    let is_uefa_champions_league = has_slug_prefix("uefa-champions-league-")
        || has_exact("uefa champions league")
        || has_fragment("champions league");
    let is_mls = has_slug_prefix("mls-") || has_exact("mls") || has_fragment("major league soccer");
    let is_atp = has_slug_prefix("atp-")
        || has_exact("atp")
        || has_fragment("association of tennis professionals");
    let is_wta =
        has_slug_prefix("wta-") || has_exact("wta") || has_fragment("women's tennis association");
    let is_pga_tour = has_slug_prefix("pga-")
        || has_slug_prefix("pgatour-")
        || has_exact("pga")
        || has_exact("pga tour")
        || has_fragment("pga tour");
    let is_ufc = has_slug_prefix("ufc-")
        || has_exact("ufc")
        || has_fragment("ultimate fighting championship");
    let is_f1 = has_slug_prefix("f1-")
        || has_exact("f1")
        || has_exact("formula 1")
        || has_fragment("formula 1")
        || has_fragment("formula one");

    let mut codes = Vec::new();
    if is_nfl {
        mm_sport_add_filter_code(&mut codes, "nfl");
        mm_sport_add_filter_code(&mut codes, "american_football");
    }
    if is_ncaafb {
        mm_sport_add_filter_code(&mut codes, "ncaafb");
        mm_sport_add_filter_code(&mut codes, "american_football");
    }
    if is_nba {
        mm_sport_add_filter_code(&mut codes, "nba");
        mm_sport_add_filter_code(&mut codes, "basketball");
    }
    if is_wnba {
        mm_sport_add_filter_code(&mut codes, "wnba");
        mm_sport_add_filter_code(&mut codes, "basketball");
    }
    if is_ncaamb {
        mm_sport_add_filter_code(&mut codes, "ncaamb");
        mm_sport_add_filter_code(&mut codes, "basketball");
    }
    if is_ncaawb {
        mm_sport_add_filter_code(&mut codes, "ncaawb");
        mm_sport_add_filter_code(&mut codes, "basketball");
    }
    if is_mlb {
        mm_sport_add_filter_code(&mut codes, "mlb");
        mm_sport_add_filter_code(&mut codes, "baseball");
    }
    if is_nhl {
        mm_sport_add_filter_code(&mut codes, "nhl");
        mm_sport_add_filter_code(&mut codes, "hockey");
    }
    if is_epl {
        mm_sport_add_filter_code(&mut codes, "epl");
        mm_sport_add_filter_code(&mut codes, "soccer");
    }
    if is_uefa_champions_league {
        mm_sport_add_filter_code(&mut codes, "uefa_champions_league");
        mm_sport_add_filter_code(&mut codes, "soccer");
    }
    if is_mls {
        mm_sport_add_filter_code(&mut codes, "mls");
        mm_sport_add_filter_code(&mut codes, "soccer");
    }
    if is_atp {
        mm_sport_add_filter_code(&mut codes, "atp");
        mm_sport_add_filter_code(&mut codes, "tennis");
    }
    if is_wta {
        mm_sport_add_filter_code(&mut codes, "wta");
        mm_sport_add_filter_code(&mut codes, "tennis");
    }
    if is_pga_tour {
        mm_sport_add_filter_code(&mut codes, "pga_tour");
        mm_sport_add_filter_code(&mut codes, "golf");
    }
    if is_ufc {
        mm_sport_add_filter_code(&mut codes, "ufc");
        mm_sport_add_filter_code(&mut codes, "mma");
    }
    if is_f1 {
        mm_sport_add_filter_code(&mut codes, "f1");
        mm_sport_add_filter_code(&mut codes, "motorsport");
    }

    let looks_like_soccer = is_epl
        || is_uefa_champions_league
        || is_mls
        || has_fragment("soccer")
        || has_fragment("major league soccer");

    if has_fragment("american football") || (has_fragment("football") && !looks_like_soccer) {
        mm_sport_add_filter_code(&mut codes, "american_football");
    }
    if has_fragment("basketball") {
        mm_sport_add_filter_code(&mut codes, "basketball");
    }
    if has_fragment("baseball") {
        mm_sport_add_filter_code(&mut codes, "baseball");
    }
    if has_fragment("hockey") {
        mm_sport_add_filter_code(&mut codes, "hockey");
    }
    if has_fragment("soccer") {
        mm_sport_add_filter_code(&mut codes, "soccer");
    }
    if has_fragment("tennis") {
        mm_sport_add_filter_code(&mut codes, "tennis");
    }
    if has_fragment("golf") {
        mm_sport_add_filter_code(&mut codes, "golf");
    }
    if has_fragment("mma") {
        mm_sport_add_filter_code(&mut codes, "mma");
    }
    if has_fragment("motorsport") || has_fragment("nascar") || has_fragment("indycar") {
        mm_sport_add_filter_code(&mut codes, "motorsport");
    }

    codes
}

fn mm_sport_first_blocked_filter_code<'a>(
    market_codes: &[&str],
    blocked_codes: &'a [String],
) -> Option<&'a str> {
    blocked_codes.iter().find_map(|blocked| {
        market_codes
            .iter()
            .any(|code| blocked.eq_ignore_ascii_case(code))
            .then_some(blocked.as_str())
    })
}

fn mm_sport_first_allowed_filter_code<'a>(
    market_codes: &[&str],
    allowed_codes: &'a [String],
) -> Option<&'a str> {
    allowed_codes.iter().find_map(|allowed| {
        market_codes
            .iter()
            .any(|code| allowed.eq_ignore_ascii_case(code))
            .then_some(allowed.as_str())
    })
}

fn mm_sport_effective_competition_raw(
    rewards_row_competitiveness: Option<f64>,
    gamma_market_competitive: Option<f64>,
) -> Option<f64> {
    rewards_row_competitiveness
        .filter(|value| value.is_finite() && *value >= 0.0)
        .or_else(|| gamma_market_competitive.filter(|value| value.is_finite() && *value >= 0.0))
}

fn mm_sport_competition_level_from_raw(raw: Option<f64>) -> &'static str {
    let Some(raw) = raw.filter(|value| value.is_finite() && *value >= 0.0) else {
        return "unknown";
    };
    if raw <= 0.30 {
        "low"
    } else if raw <= 0.75 {
        "medium"
    } else {
        "high"
    }
}

fn mm_sport_fresh_entry_reward_rate_allowed(
    reward_rate_per_day: f64,
    min_reward_rate_per_day: f64,
) -> bool {
    reward_rate_per_day.is_finite() && reward_rate_per_day >= min_reward_rate_per_day.max(0.0)
}

fn mm_sport_fresh_entry_reward_metadata_allowed(
    require_reward_eligible: bool,
    is_sports_market: bool,
    reward_min_size_shares: f64,
    reward_max_spread: f64,
) -> bool {
    if !(require_reward_eligible || !is_sports_market) {
        return true;
    }
    reward_min_size_shares.is_finite()
        && reward_min_size_shares > 0.0
        && reward_max_spread.is_finite()
        && reward_max_spread > 0.0
}

fn mm_sport_fresh_entry_reward_block_reason(
    market: &MmSportMarket,
    cfg: &mm::MmSportConfig,
) -> Option<&'static str> {
    if !mm_sport_fresh_entry_reward_rate_allowed(
        market.reward_rate_per_day,
        cfg.min_reward_rate_per_day,
    ) {
        return Some("low_reward_rate");
    }
    if !mm_sport_fresh_entry_reward_metadata_allowed(
        cfg.require_reward_eligible,
        market.is_sports_market,
        market.reward_min_size_shares,
        market.reward_max_spread,
    ) {
        return Some("not_reward_eligible");
    }
    None
}

#[cfg(test)]
fn mm_sport_route_allows_market(
    discovery_route: mm::MmSportDiscoveryRoute,
    is_sports_market: bool,
) -> bool {
    match discovery_route {
        mm::MmSportDiscoveryRoute::Sports => is_sports_market,
        mm::MmSportDiscoveryRoute::NonSports => !is_sports_market,
        mm::MmSportDiscoveryRoute::Dual => true,
    }
}

fn mm_sport_effective_game_start_ts_ms_for_route(
    cfg: &mm::MmSportConfig,
    report: &mut MmSportDiscoveryReport,
    is_sports_market: bool,
    market_slug: &str,
    question: &str,
    game_start_ts_ms: i64,
    now_ms: i64,
) -> Option<i64> {
    match cfg.discovery_route {
        mm::MmSportDiscoveryRoute::Sports => {
            if !is_sports_market {
                report.skipped_non_sports = report.skipped_non_sports.saturating_add(1);
                return None;
            }
        }
        mm::MmSportDiscoveryRoute::NonSports => {
            if is_sports_market {
                report.skipped_sports = report.skipped_sports.saturating_add(1);
                return None;
            }
            return Some(0);
        }
        mm::MmSportDiscoveryRoute::Dual => {
            if !is_sports_market {
                return Some(0);
            }
        }
    }

    if cfg.match_only && !mm_sport_is_match_market(market_slug, question) {
        report.skipped_non_match = report.skipped_non_match.saturating_add(1);
        return None;
    }
    if cfg.pregame_only && game_start_ts_ms > 0 && game_start_ts_ms <= now_ms {
        report.skipped_not_pregame = report.skipped_not_pregame.saturating_add(1);
        return None;
    }
    Some(game_start_ts_ms)
}

fn mm_sport_merge_discovered_candidate(
    markets_by_condition: &mut std::collections::HashMap<String, MmSportDiscoveredCandidate>,
    report: &mut MmSportDiscoveryReport,
    candidate: MmSportDiscoveredCandidate,
) {
    let condition_key = candidate.market.condition_id.trim().to_ascii_lowercase();
    if condition_key.is_empty() {
        return;
    }

    match markets_by_condition.get_mut(condition_key.as_str()) {
        Some(existing) => {
            report.deduped_conditions = report.deduped_conditions.saturating_add(1);
            let candidate_route_priority = if candidate.is_sports_market { 1 } else { 0 };
            let existing_route_priority = if existing.is_sports_market { 1 } else { 0 };
            let reward_better =
                candidate.market.reward_rate_per_day > existing.market.reward_rate_per_day;
            let reward_tied =
                (candidate.market.reward_rate_per_day - existing.market.reward_rate_per_day).abs()
                    <= f64::EPSILON;
            let prefer_clob =
                existing.selected_via_gamma_fallback && !candidate.selected_via_gamma_fallback;
            if candidate_route_priority > existing_route_priority
                || (candidate_route_priority == existing_route_priority
                    && (reward_better || (reward_tied && prefer_clob)))
            {
                *existing = candidate;
            }
        }
        None => {
            markets_by_condition.insert(condition_key, candidate);
        }
    }
}

fn mm_sport_market_keyword_hit(
    slug: &str,
    fallback_slug: &str,
    question: &str,
    fallback_question: &str,
    sports_market_type: Option<&str>,
    keywords: &[String],
) -> Option<String> {
    if keywords.is_empty() {
        return None;
    }
    let searchable = [
        slug,
        fallback_slug,
        question,
        fallback_question,
        sports_market_type.unwrap_or_default(),
    ]
    .join(" ")
    .to_ascii_lowercase();
    keywords.iter().find_map(|keyword| {
        let normalized = keyword.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return None;
        }
        searchable
            .contains(normalized.as_str())
            .then_some(normalized)
    })
}

fn mm_sport_market_blacklist_keyword_hit(
    slug: &str,
    fallback_slug: &str,
    question: &str,
    fallback_question: &str,
    sports_market_type: Option<&str>,
    keywords: &[String],
) -> Option<String> {
    mm_sport_market_keyword_hit(
        slug,
        fallback_slug,
        question,
        fallback_question,
        sports_market_type,
        keywords,
    )
}

fn mm_sport_market_allowlist_keyword_hit(
    slug: &str,
    fallback_slug: &str,
    question: &str,
    fallback_question: &str,
    sports_market_type: Option<&str>,
    keywords: &[String],
) -> Option<String> {
    mm_sport_market_keyword_hit(
        slug,
        fallback_slug,
        question,
        fallback_question,
        sports_market_type,
        keywords,
    )
}

fn mm_sport_is_match_market(slug: &str, question: &str) -> bool {
    let slug_lc = slug.trim().to_ascii_lowercase();
    let question_lc = question.trim().to_ascii_lowercase();
    let slug_vs = slug_lc.contains("-vs-")
        || slug_lc.contains("/vs-")
        || slug_lc.contains("-v-")
        || slug_lc.contains("/v-");
    let question_vs = question_lc.contains(" vs. ")
        || question_lc.contains(" vs ")
        || question_lc.contains(" v. ")
        || question_lc.contains(" v ");
    slug_vs || question_vs || mm_sport_is_dated_winner_market(question_lc.as_str())
}

fn mm_sport_is_dated_winner_market(question_lc: &str) -> bool {
    if !question_lc.starts_with("will ") {
        return false;
    }
    let Some((_, raw_suffix)) = question_lc.rsplit_once(" win on ") else {
        return false;
    };
    let suffix = raw_suffix.trim_end_matches('?');
    let bytes = suffix.as_bytes();
    if bytes.len() != 10 {
        return false;
    }
    bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
        && bytes[3].is_ascii_digit()
        && bytes[4] == b'-'
        && bytes[5].is_ascii_digit()
        && bytes[6].is_ascii_digit()
        && bytes[7] == b'-'
        && bytes[8].is_ascii_digit()
        && bytes[9].is_ascii_digit()
}

fn mm_sport_error_looks_rate_limited(message: &str) -> bool {
    let normalized = message.trim().to_ascii_lowercase();
    normalized.contains("429")
        || normalized.contains("1015")
        || normalized.contains("too many requests")
        || normalized.contains("rate limit")
}

fn mm_sport_extract_binary_token_ids(
    tokens: &[polymarket_arbitrage_bot::models::MarketToken],
) -> Option<(String, String)> {
    let mut ids = Vec::new();
    for token in tokens {
        let token_id = token.token_id.trim();
        if token_id.is_empty() {
            continue;
        }
        if ids.iter().any(|existing: &String| existing == token_id) {
            continue;
        }
        ids.push(token_id.to_string());
    }
    if ids.len() < 2 {
        return None;
    }
    Some((ids[0].clone(), ids[1].clone()))
}

fn mm_sport_extract_binary_token_ids_from_gamma(market: &Market) -> Option<(String, String)> {
    let mut ids = Vec::new();
    if let Some(tokens) = market.tokens.as_ref() {
        for token in tokens {
            let token_id = token.token_id.trim();
            if token_id.is_empty() {
                continue;
            }
            if ids.iter().any(|existing: &String| existing == token_id) {
                continue;
            }
            ids.push(token_id.to_string());
        }
    }
    if ids.len() < 2 {
        if let Some(raw_clob_token_ids) = market.clob_token_ids.as_ref() {
            if let Ok(parsed) = serde_json::from_str::<Vec<String>>(raw_clob_token_ids) {
                for token_id in parsed {
                    let normalized = token_id.trim();
                    if normalized.is_empty() {
                        continue;
                    }
                    if ids.iter().any(|existing: &String| existing == normalized) {
                        continue;
                    }
                    ids.push(normalized.to_string());
                }
            }
        }
    }
    if ids.len() < 2 {
        return None;
    }
    Some((ids[0].clone(), ids[1].clone()))
}

fn mm_sport_tick_price_precision(tick_size: f64) -> usize {
    let tick = tick_size.max(0.000001);
    for dp in 0..=6 {
        let scale = 10_f64.powi(dp as i32);
        let scaled = tick * scale;
        if (scaled - scaled.round()).abs() <= 1e-9 {
            return dp;
        }
    }
    6
}

fn mm_sport_one_tick(tick_size: f64) -> f64 {
    tick_size.max(0.000_001)
}

fn mm_sport_passive_entry_price(best_bid: f64, tick_size: f64) -> f64 {
    let tick = mm_sport_one_tick(tick_size);
    (best_bid - tick).clamp(tick, 1.0 - tick)
}

fn mm_sport_entry_bid_price(best_bid: f64, tick_size: f64, mode: mm::MmSportEntryPriceMode) -> f64 {
    let tick = mm_sport_one_tick(tick_size);
    match mode {
        mm::MmSportEntryPriceMode::BestBid => best_bid.clamp(tick, 1.0 - tick),
        mm::MmSportEntryPriceMode::Passive => mm_sport_passive_entry_price(best_bid, tick_size),
    }
}

fn mm_sport_entry_price_mode_for_market(
    is_sports_market: bool,
    sport_mode: mm::MmSportEntryPriceMode,
) -> mm::MmSportEntryPriceMode {
    if is_sports_market {
        sport_mode
    } else {
        mm::MmSportEntryPriceMode::Passive
    }
}

fn mm_sport_entry_bid_price_with_extra_ticks(
    best_bid: f64,
    tick_size: f64,
    mode: mm::MmSportEntryPriceMode,
    extra_ticks: u32,
) -> f64 {
    let tick = mm_sport_one_tick(tick_size);
    let base_price = mm_sport_entry_bid_price(best_bid, tick_size, mode);
    (base_price - (tick * extra_ticks as f64)).clamp(tick, 1.0 - tick)
}

fn mm_sport_passive_exit_price(best_ask: f64, tick_size: f64) -> f64 {
    let tick = mm_sport_one_tick(tick_size);
    best_ask.clamp(tick, 1.0 - tick)
}

fn mm_sport_inventory_exit_price_floor(
    avg_entry_price: Option<f64>,
    max_loss_cents: f64,
    tick_size: f64,
) -> Option<f64> {
    let entry = avg_entry_price.filter(|price| price.is_finite() && *price > 0.0)?;
    let tick = mm_sport_one_tick(tick_size);
    let raw_floor = entry - (max_loss_cents.max(0.0) / 100.0);
    let rounded_floor = ((raw_floor.max(tick) / tick) - 1e-9).ceil() * tick;
    Some(rounded_floor.clamp(tick, 1.0 - tick))
}

fn mm_sport_apply_inventory_exit_price_floor(
    plan: &mut MmSportExitOrderPlan,
    avg_entry_price: Option<f64>,
    max_loss_cents: f64,
    tick_size: f64,
) -> Option<(f64, f64)> {
    let floor = mm_sport_inventory_exit_price_floor(avg_entry_price, max_loss_cents, tick_size)?;
    if plan.submit_exit_price.is_finite() && plan.submit_exit_price + 1e-9 < floor {
        let previous = plan.submit_exit_price;
        plan.submit_exit_price = floor;
        Some((previous, floor))
    } else {
        None
    }
}

fn mm_sport_price_close(a: f64, b: f64, tick_size: f64) -> bool {
    let eps = (tick_size.max(0.000001) * 0.25).max(1e-9);
    (a - b).abs() <= eps
}

fn mm_sport_size_shares_from_pending(row: &PendingOrderRecord) -> Option<f64> {
    if !(row.price.is_finite() && row.price > 0.0 && row.size_usd.is_finite() && row.size_usd > 0.0)
    {
        return None;
    }
    let shares = row.size_usd / row.price;
    (shares.is_finite() && shares > 0.0).then_some(shares)
}

const MM_SPORT_LOW_DEPTH_FLOOR_USD: f64 = 200.0;
const GTD_MIN_EXPIRATION_SECONDS: u64 = 185;
const MM_SPORT_PAIR_BASELINE_REWARD_MULT: f64 = 0.5;
const MM_SPORT_FIFO_MIN_CANCEL_AGE_MS: i64 = 10_000;
const MM_SPORT_LOW_DEPTH_QUOTE_SIZE_MULT: f64 = 1.2;
const MM_SPORT_FORCE_EXIT_WINDOW_MS: i64 = 30 * 60 * 1_000;
const MM_SPORT_EXIT_FALLBACK_REFRESH_MS: i64 = 60_000;
const MM_SPORT_EXIT_FALLBACK_IMMEDIATE_RETRY_MS: i64 = 15_000;
const MM_SPORT_EXIT_FALLBACK_IMMEDIATE_RATE_LIMIT_RETRY_MS: i64 = 60_000;
const MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MIN_MS: i64 = 5_000;
const MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MAX_MS: i64 = 5 * 60 * 1_000;
const MM_SPORT_LIVE_GUARD_PRUNE_TTL_MS: i64 = 6 * 60 * 60 * 1_000;
const MM_SPORT_LIVE_GUARD_PRUNE_DISCOVERY_DELAY_MS: i64 = 5_000;
const MM_SPORT_LIVE_GUARD_PRUNE_DISCOVERY_DEBOUNCE_MS: i64 = 5 * 60 * 1_000;
const MM_SPORT_RATIO_RESUME_MULTIPLIER: f64 = 0.9;
const MM_SPORT_RATIO_RESUME_CONSECUTIVE_CHECKS: u8 = 2;
const MM_SPORT_LEGACY_QUEUE_GUARD_ENABLE: bool = false;
const MM_SPORT_COLLATERAL_BALANCE_REFRESH_MS: i64 = 5_000;
const MM_SPORT_COLLATERAL_BALANCE_ERROR_LOG_COOLDOWN_MS: i64 = 30_000;
const MM_SPORT_COLLATERAL_ALLOWANCE_ZERO_FALLBACK_LOG_COOLDOWN_MS: i64 = 30_000;
const MM_SPORT_CANCEL_UNRESOLVED_WARN_COOLDOWN_MS: i64 = 30_000;
const MM_SPORT_FIFO_GUARD_REPORT_INTERVAL_MS: i64 = 30_000;
const MM_SPORT_NO_EXIT_SIDE_PAUSE_STATE_KEY: &str = "mm_sport_no_exit_side_pauses";
const MM_SPORT_RUNTIME_STATE_UPDATED_BY: &str = "mm_sport";
const MM_SPORT_NO_EXIT_HOLD_LOG_COOLDOWN_MS: i64 = 300_000;
const MM_SPORT_NONSPORT_END_ENTRY_HALT_LOG_COOLDOWN_MS: i64 = 60_000;

fn mm_sport_pair_baseline_required_ext_top_shares(baseline_shares: f64, ratio: f64) -> f64 {
    let ratio = ratio.clamp(0.01, 0.99);
    (baseline_shares.max(1.0) * (1.0 - ratio) / ratio).max(0.0)
}

fn mm_sport_fifo_order_age_ms(now_ms: i64, first_seen_ms: i64) -> i64 {
    now_ms.saturating_sub(first_seen_ms).max(0)
}

fn mm_sport_fifo_can_cancel_for_age(now_ms: i64, first_seen_ms: i64) -> bool {
    mm_sport_fifo_order_age_ms(now_ms, first_seen_ms) >= MM_SPORT_FIFO_MIN_CANCEL_AGE_MS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MmSportNoExitSidePauseState {
    token_id: String,
    condition_id: String,
    pause_until_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MmSportMarketModeFlags {
    prestart_quote_halt: bool,
    inventory_exit_mode: bool,
    hold_mode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MmSportExitOrderPlan {
    submit_exit_price: f64,
    submit_post_only: bool,
    force_exit_mode: bool,
    aggressive_mode: bool,
    target_level: u8,
}

fn mm_sport_market_mode_flags(
    exit_mode: mm::MmSportExitMode,
    now_ms: i64,
    game_start_ts_ms: i64,
    inventory_exit_start_sec: u64,
    condition_has_inventory: bool,
    fill_pause_active: bool,
) -> MmSportMarketModeFlags {
    let prestart_quote_halt =
        mm_sport_prestart_exit_mode(now_ms, game_start_ts_ms, inventory_exit_start_sec);
    let inventory_exit_mode = match exit_mode {
        mm::MmSportExitMode::Normal => {
            prestart_quote_halt || (condition_has_inventory && !fill_pause_active)
        }
        mm::MmSportExitMode::Aggressive => prestart_quote_halt || condition_has_inventory,
        mm::MmSportExitMode::NoExit => false,
    };
    MmSportMarketModeFlags {
        prestart_quote_halt,
        inventory_exit_mode,
        hold_mode: exit_mode == mm::MmSportExitMode::NoExit && prestart_quote_halt,
    }
}

fn mm_wallet_snapshot_address_from_env() -> Option<String> {
    for key in [
        "EVPOLY_WALLET_SYNC_ADDRESS",
        "POLY_FUNDER_WALLET_ADDRESS",
        "POLY_DEPOSIT_WALLET_ADDRESS",
        "POLY_PROXY_WALLET_ADDRESS",
    ] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn mm_wallet_positions_snapshot_refresh_interval_ms() -> i64 {
    std::env::var("EVPOLY_WALLET_POSITIONS_SNAPSHOT_REFRESH_INTERVAL_MS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(60_000)
        .clamp(5_000, 30 * 60 * 1_000)
}

fn mm_wallet_positions_snapshot_timeout_ms() -> u64 {
    std::env::var("EVPOLY_WALLET_POSITIONS_SNAPSHOT_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(8_000)
        .clamp(1_000, 120_000)
}

async fn mm_sport_refresh_wallet_positions_snapshot(
    api: &PolymarketApi,
    db: &TrackingDb,
    reason: &str,
) -> Result<Option<usize>> {
    let Some(wallet_address) = mm_wallet_snapshot_address_from_env() else {
        return Ok(None);
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let rows = timeout(
        Duration::from_millis(mm_wallet_positions_snapshot_timeout_ms()),
        api.get_wallet_positions_live(Some(wallet_address.as_str())),
    )
    .await
    .map_err(|_| anyhow::anyhow!("wallet positions snapshot refresh timed out"))??;
    let positions_inserted = db.replace_wallet_positions_live_snapshot(
        wallet_address.as_str(),
        rows.as_slice(),
        now_ms,
    )?;
    log_event(
        "wallet_positions_snapshot_refreshed",
        json!({
            "reason": reason,
            "force": false,
            "status": "ok",
            "wallet_address": wallet_address,
            "rows_fetched": rows.len(),
            "rows_persisted": positions_inserted,
            "activity_rows_fetched": 0,
            "activity_rows_persisted": 0,
            "activity_error": Value::Null,
            "snapshot_ts_ms": now_ms
        }),
    );
    Ok(Some(positions_inserted))
}

fn mm_sport_collect_pair_buy_rows(
    rows: &[PendingOrderRecord],
    up_token_id: &str,
    down_token_id: &str,
) -> (Vec<PendingOrderRecord>, Vec<PendingOrderRecord>) {
    let mut up_rows = Vec::new();
    let mut down_rows = Vec::new();
    for row in rows {
        if !row.side.eq_ignore_ascii_case("BUY") {
            continue;
        }
        if row.token_id.eq_ignore_ascii_case(up_token_id) {
            up_rows.push(row.clone());
        } else if row.token_id.eq_ignore_ascii_case(down_token_id) {
            down_rows.push(row.clone());
        }
    }
    (up_rows, down_rows)
}

fn mm_sport_should_log_order_expiration_update(
    last_logged_by_key: &mut std::collections::HashMap<String, (i64, u64)>,
    condition_id: &str,
    token_id: &str,
    side: &str,
    expiration_ms: i64,
    expiration_ttl_sec: u64,
) -> bool {
    let key = format!(
        "{}:{}:{}",
        condition_id.trim().to_ascii_lowercase(),
        token_id.trim().to_ascii_lowercase(),
        side.trim().to_ascii_uppercase()
    );
    match last_logged_by_key.get(key.as_str()).copied() {
        Some((last_expiration_ms, last_ttl_sec))
            if last_expiration_ms == expiration_ms && last_ttl_sec == expiration_ttl_sec =>
        {
            false
        }
        _ => {
            last_logged_by_key.insert(key, (expiration_ms, expiration_ttl_sec));
            true
        }
    }
}

fn mm_sport_should_log_cancel_unresolved_warn(order_id: &str) -> bool {
    static LAST_WARN_MS_BY_ORDER_ID: OnceLock<StdMutex<std::collections::HashMap<String, i64>>> =
        OnceLock::new();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let cache =
        LAST_WARN_MS_BY_ORDER_ID.get_or_init(|| StdMutex::new(std::collections::HashMap::new()));
    let mut state = match cache.lock() {
        Ok(guard) => guard,
        Err(_) => return true,
    };
    state.retain(|_, last_ms| {
        now_ms.saturating_sub(*last_ms) <= MM_SPORT_CANCEL_UNRESOLVED_WARN_COOLDOWN_MS * 4
    });
    let last_ms = state.get(order_id).copied().unwrap_or(0);
    if last_ms > 0 && now_ms.saturating_sub(last_ms) < MM_SPORT_CANCEL_UNRESOLVED_WARN_COOLDOWN_MS {
        return false;
    }
    state.insert(order_id.to_string(), now_ms);
    true
}

fn mm_sport_condition_key_matches(key: &str, condition_id: &str) -> bool {
    let condition_id = condition_id.trim();
    !condition_id.is_empty() && key.trim().eq_ignore_ascii_case(condition_id)
}

fn mm_sport_token_side_key_matches_condition(key: &str, condition_id: &str) -> bool {
    let condition_id = condition_id.trim();
    !condition_id.is_empty()
        && key
            .split(':')
            .next()
            .map(|value| value.trim().eq_ignore_ascii_case(condition_id))
            .unwrap_or(false)
}

fn mm_sport_remove_condition_from_markets(
    markets: &mut Vec<MmSportMarket>,
    condition_id: &str,
) -> usize {
    let before = markets.len();
    markets.retain(|market| !mm_sport_condition_key_matches(&market.condition_id, condition_id));
    before.saturating_sub(markets.len())
}

fn mm_sport_remove_condition_map<T>(
    map: &mut std::collections::HashMap<String, T>,
    condition_id: &str,
) -> usize {
    let before = map.len();
    map.retain(|key, _| !mm_sport_condition_key_matches(key, condition_id));
    before.saturating_sub(map.len())
}

fn mm_sport_remove_condition_set(
    set: &mut std::collections::HashSet<String>,
    condition_id: &str,
) -> usize {
    let before = set.len();
    set.retain(|key| !mm_sport_condition_key_matches(key, condition_id));
    before.saturating_sub(set.len())
}

fn mm_sport_remove_token_side_map<T>(
    map: &mut std::collections::HashMap<String, T>,
    condition_id: &str,
) -> usize {
    let before = map.len();
    map.retain(|key, _| !mm_sport_token_side_key_matches_condition(key, condition_id));
    before.saturating_sub(map.len())
}

fn mm_sport_filter_recently_pruned_markets(
    markets: Vec<MmSportMarket>,
    pruned_until_by_condition: &mut std::collections::HashMap<String, i64>,
    now_ms: i64,
) -> (Vec<MmSportMarket>, usize) {
    pruned_until_by_condition.retain(|_, until_ms| *until_ms > now_ms);
    let before = markets.len();
    let filtered = markets
        .into_iter()
        .filter(|market| {
            let condition_key = market.condition_id.trim().to_ascii_lowercase();
            condition_key.is_empty()
                || !pruned_until_by_condition.contains_key(condition_key.as_str())
        })
        .collect::<Vec<_>>();
    let removed = before.saturating_sub(filtered.len());
    (filtered, removed)
}

fn mm_sport_merge_market_cache(
    existing_markets: &[MmSportMarket],
    updated_markets: Vec<MmSportMarket>,
    max_markets: usize,
    pruned_condition_ids: &std::collections::HashSet<String>,
) -> Vec<MmSportMarket> {
    let mut markets_by_condition: std::collections::HashMap<String, MmSportMarket> =
        std::collections::HashMap::new();
    for market in existing_markets {
        let condition_key = market.condition_id.trim().to_ascii_lowercase();
        if condition_key.is_empty() || pruned_condition_ids.contains(condition_key.as_str()) {
            continue;
        }
        markets_by_condition.insert(condition_key, market.clone());
    }
    for market in updated_markets {
        let condition_key = market.condition_id.trim().to_ascii_lowercase();
        if condition_key.is_empty() || pruned_condition_ids.contains(condition_key.as_str()) {
            continue;
        }
        markets_by_condition.insert(condition_key, market);
    }
    let mut merged = markets_by_condition.into_values().collect::<Vec<_>>();
    merged.sort_by(|a, b| {
        b.reward_rate_per_day
            .total_cmp(&a.reward_rate_per_day)
            .then_with(|| a.market_slug.cmp(&b.market_slug))
    });
    if max_markets > 0 && merged.len() > max_markets {
        merged.truncate(max_markets);
    }
    merged
}

fn mm_sport_market_snapshot_from_market(market: &MmSportMarket) -> MmSportMarketSnapshot {
    MmSportMarketSnapshot {
        condition_id: market.condition_id.clone(),
        market_slug: market.market_slug.clone(),
        is_sports_market: market.is_sports_market,
        polymarket_sports_game_id: market.polymarket_sports_game_id,
        polymarket_sports_event_slug: market.polymarket_sports_event_slug.clone(),
        reward_rate_per_day: market.reward_rate_per_day,
        reward_min_size_shares: market.reward_min_size_shares,
        reward_max_spread: market.reward_max_spread,
        minimum_tick_size: market.minimum_tick_size,
        minimum_order_size_usd: market.minimum_order_size_usd,
        game_start_ts_ms: market.game_start_ts_ms,
        market_end_ts_ms: market.market_end_ts_ms,
        period_timestamp: market.period_timestamp,
        up_token_id: market.up_token_id.clone(),
        down_token_id: market.down_token_id.clone(),
    }
}

fn mm_sport_market_from_snapshot(snapshot: MmSportMarketSnapshot) -> MmSportMarket {
    MmSportMarket {
        condition_id: snapshot.condition_id,
        market_slug: snapshot.market_slug,
        is_sports_market: snapshot.is_sports_market,
        polymarket_sports_game_id: snapshot.polymarket_sports_game_id,
        polymarket_sports_event_slug: snapshot.polymarket_sports_event_slug,
        polymarket_sports_event_state: None,
        reward_rate_per_day: snapshot.reward_rate_per_day,
        reward_min_size_shares: snapshot.reward_min_size_shares,
        reward_max_spread: snapshot.reward_max_spread,
        minimum_tick_size: snapshot.minimum_tick_size,
        minimum_order_size_usd: snapshot.minimum_order_size_usd,
        game_start_ts_ms: snapshot.game_start_ts_ms,
        market_end_ts_ms: snapshot.market_end_ts_ms,
        period_timestamp: snapshot.period_timestamp,
        up_token_id: snapshot.up_token_id,
        down_token_id: snapshot.down_token_id,
    }
}

fn mm_sport_discovery_snapshot_write_allowed(
    report: &MmSportDiscoveryReport,
    markets: &[MmSportMarket],
) -> bool {
    !report.rewards_fallback_used
        && report.rewards_source == "polymarket_api"
        && report.rewards_api_skipped_pages == 0
        && !report.rewards_api_partial_due_to_error
        && !report.rewards_api_attempts_exhausted
        && markets
            .iter()
            .filter(|market| market.is_sports_market)
            .count()
            >= MM_SPORT_DISCOVERY_SNAPSHOT_MIN_SPORTS
}

fn mm_sport_discovery_snapshot_config_fingerprint(cfg: &mm::MmSportConfig) -> String {
    serde_json::to_string(&json!({
        "min_reward_rate_per_day": cfg.min_reward_rate_per_day,
        "discovery_route": cfg.discovery_route.as_str(),
        "market_allowlist_keywords": &cfg.market_allowlist_keywords,
        "market_blacklist_keywords": &cfg.market_blacklist_keywords,
        "allowed_sport_league_codes": &cfg.allowed_sport_league_codes,
        "blocked_sport_league_codes": &cfg.blocked_sport_league_codes,
        "blocked_competition_levels": &cfg.blocked_competition_levels,
        "reward_min_shares_cap": cfg.reward_min_shares_cap,
        "allow_sponsored_rewards": cfg.allow_sponsored_rewards,
        "sponsored_reward_min_share": cfg.sponsored_reward_min_share,
        "require_reward_eligible": cfg.require_reward_eligible,
        "pregame_only": cfg.pregame_only,
        "match_only": cfg.match_only,
        "max_markets": cfg.max_markets
    }))
    .unwrap_or_else(|_| "invalid".to_string())
}

fn mm_sport_discovery_report_needs_retry(report: &MmSportDiscoveryReport) -> bool {
    report.rewards_fallback_used
        || report.rewards_api_skipped_pages > 0
        || report.rewards_api_partial_due_to_error
        || report.rewards_api_attempts_exhausted
        || report.sponsored_reward_filter_failed
}

fn mm_sport_write_discovery_snapshot(
    path: &Path,
    cfg: &mm::MmSportConfig,
    markets: &[MmSportMarket],
    report: &MmSportDiscoveryReport,
    now_ms: i64,
) -> Result<()> {
    if !mm_sport_discovery_snapshot_write_allowed(report, markets) {
        return Ok(());
    }
    let snapshot = MmSportDiscoverySnapshot {
        version: MM_SPORT_DISCOVERY_SNAPSHOT_VERSION,
        created_at_ms: now_ms,
        config_fingerprint: mm_sport_discovery_snapshot_config_fingerprint(cfg),
        selected_sports: markets
            .iter()
            .filter(|market| market.is_sports_market)
            .count(),
        rewards_rows: report.rewards_rows,
        market_count: markets.len(),
        markets: markets
            .iter()
            .map(mm_sport_market_snapshot_from_market)
            .collect(),
    };
    let encoded = serde_json::to_vec_pretty(&snapshot)?;
    std::fs::write(path, encoded)?;
    Ok(())
}

fn mm_sport_load_discovery_snapshot(
    path: &Path,
    cfg: &mm::MmSportConfig,
    now_ms: i64,
) -> Result<Vec<MmSportMarket>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let snapshot: MmSportDiscoverySnapshot = serde_json::from_str(raw.as_str())
        .with_context(|| format!("failed to parse {}", path.display()))?;
    if snapshot.version != MM_SPORT_DISCOVERY_SNAPSHOT_VERSION {
        anyhow::bail!("unsupported snapshot version {}", snapshot.version);
    }
    let expected_fingerprint = mm_sport_discovery_snapshot_config_fingerprint(cfg);
    if snapshot.config_fingerprint != expected_fingerprint {
        anyhow::bail!("snapshot config mismatch");
    }
    let age_ms = now_ms.saturating_sub(snapshot.created_at_ms);
    if snapshot.created_at_ms <= 0 || age_ms > MM_SPORT_DISCOVERY_SNAPSHOT_MAX_AGE_MS {
        anyhow::bail!("snapshot stale age_ms={}", age_ms);
    }
    let markets = snapshot
        .markets
        .into_iter()
        .map(mm_sport_market_from_snapshot)
        .filter(|market| {
            !market.condition_id.trim().is_empty()
                && !market.up_token_id.trim().is_empty()
                && !market.down_token_id.trim().is_empty()
                && (market.market_end_ts_ms <= 0 || market.market_end_ts_ms > now_ms)
                && (!cfg.pregame_only
                    || !market.is_sports_market
                    || market.game_start_ts_ms <= 0
                    || market.game_start_ts_ms > now_ms)
        })
        .collect::<Vec<_>>();
    let selected_sports = markets
        .iter()
        .filter(|market| market.is_sports_market)
        .count();
    if selected_sports < MM_SPORT_DISCOVERY_SNAPSHOT_MIN_SPORTS {
        anyhow::bail!("snapshot has too few sports markets: {}", selected_sports);
    }
    Ok(markets)
}

fn mm_sport_discovery_result_looks_degraded(
    report: &MmSportDiscoveryReport,
    selected_market_count: usize,
    cached_market_count: usize,
) -> bool {
    if selected_market_count == 0 || cached_market_count == 0 {
        return false;
    }
    selected_market_count < cached_market_count
        && (report.rewards_fallback_used
            || report.rewards_api_skipped_pages > 0
            || report.rewards_api_partial_due_to_error
            || report.rewards_api_attempts_exhausted
            || report.clob_detail_error > 0
            || report.clob_detail_rate_limited > 0
            || report.gamma_fallback_error > 0
            || report.sponsored_reward_filter_failed)
}

fn mm_sport_next_discovery_attempt_after_success(
    now_ms: i64,
    last_full_discovery_ms: i64,
    full_refresh_interval_ms: i64,
    delta_refresh_interval_ms: i64,
) -> i64 {
    let next_delta_ms = now_ms.saturating_add(delta_refresh_interval_ms);
    if last_full_discovery_ms <= 0 {
        return next_delta_ms;
    }
    let next_full_ms = last_full_discovery_ms.saturating_add(full_refresh_interval_ms);
    next_delta_ms.min(next_full_ms)
}

fn mm_sport_schedule_discovery_after_live_guard_prune(
    now_ms: i64,
    last_forced_discovery_ms: &mut i64,
    last_delta_discovery_ms: &mut i64,
    next_discovery_attempt_ms: &mut i64,
) -> bool {
    if *last_forced_discovery_ms > 0
        && now_ms.saturating_sub(*last_forced_discovery_ms)
            < MM_SPORT_LIVE_GUARD_PRUNE_DISCOVERY_DEBOUNCE_MS
    {
        return false;
    }
    *last_forced_discovery_ms = now_ms;
    *last_delta_discovery_ms = 0;
    *next_discovery_attempt_ms =
        now_ms.saturating_add(MM_SPORT_LIVE_GUARD_PRUNE_DISCOVERY_DELAY_MS);
    true
}

fn mm_sport_live_guard_should_prune_market(
    condition_has_inventory: bool,
    condition_has_sell_exposure: bool,
) -> bool {
    !condition_has_inventory && !condition_has_sell_exposure
}

fn mm_sport_build_active_markets(
    discovered_markets: &[MmSportMarket],
    fallback_exit_markets_by_condition: &std::collections::HashMap<String, MmSportMarket>,
    open_orders_by_condition: &std::collections::HashMap<String, Vec<PendingOrderRecord>>,
    inventory_condition_ids: &std::collections::HashSet<String>,
    entry_pause_until_by_condition: &std::collections::HashMap<String, i64>,
    bust_pause_until_by_condition: &std::collections::HashMap<String, i64>,
    ratio_pause_until_by_condition: &std::collections::HashMap<String, i64>,
    quote_expiry_by_condition: &std::collections::HashMap<String, (i64, u64)>,
    no_exit_side_pause_by_token: &std::collections::HashMap<String, MmSportNoExitSidePauseState>,
    now_ms: i64,
    inventory_exit_start_sec: u64,
    active_sport_market_cap: usize,
    active_nonsport_market_cap: usize,
) -> Vec<MmSportMarket> {
    let mut hot_condition_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    hot_condition_ids.extend(
        open_orders_by_condition
            .keys()
            .filter(|value| !value.trim().is_empty())
            .cloned(),
    );
    hot_condition_ids.extend(
        inventory_condition_ids
            .iter()
            .filter(|value| !value.trim().is_empty())
            .cloned(),
    );
    hot_condition_ids.extend(
        entry_pause_until_by_condition
            .keys()
            .filter(|value| !value.trim().is_empty())
            .cloned(),
    );
    hot_condition_ids.extend(
        bust_pause_until_by_condition
            .keys()
            .filter(|value| !value.trim().is_empty())
            .cloned(),
    );
    hot_condition_ids.extend(
        ratio_pause_until_by_condition
            .keys()
            .filter(|value| !value.trim().is_empty())
            .cloned(),
    );
    hot_condition_ids.extend(
        quote_expiry_by_condition
            .keys()
            .filter(|value| !value.trim().is_empty())
            .cloned(),
    );
    hot_condition_ids.extend(
        fallback_exit_markets_by_condition
            .keys()
            .filter(|value| !value.trim().is_empty())
            .cloned(),
    );
    hot_condition_ids.extend(
        no_exit_side_pause_by_token
            .values()
            .map(|state| state.condition_id.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    );

    let mut active_markets = Vec::new();
    let mut seen_conditions: std::collections::HashSet<String> = std::collections::HashSet::new();
    for market in discovered_markets {
        let condition_key = market.condition_id.trim().to_ascii_lowercase();
        if condition_key.is_empty()
            || !hot_condition_ids.contains(market.condition_id.as_str())
            || !seen_conditions.insert(condition_key)
        {
            continue;
        }
        active_markets.push(market.clone());
    }

    let mut fresh_candidates = discovered_markets
        .iter()
        .filter(|market| {
            !mm_sport_prestart_exit_mode(now_ms, market.game_start_ts_ms, inventory_exit_start_sec)
        })
        .filter(|market| {
            let condition_key = market.condition_id.trim().to_ascii_lowercase();
            !condition_key.is_empty()
                && !hot_condition_ids.contains(market.condition_id.as_str())
                && !seen_conditions.contains(condition_key.as_str())
        })
        .collect::<Vec<_>>();
    fresh_candidates.sort_by(|a, b| {
        b.reward_rate_per_day
            .partial_cmp(&a.reward_rate_per_day)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.market_slug.cmp(&b.market_slug))
    });
    let mut fresh_sport_count = 0usize;
    let mut fresh_nonsport_count = 0usize;
    for market in fresh_candidates {
        if market.is_sports_market {
            if active_sport_market_cap == 0 || fresh_sport_count >= active_sport_market_cap {
                continue;
            }
            fresh_sport_count = fresh_sport_count.saturating_add(1);
        } else {
            if active_nonsport_market_cap == 0 || fresh_nonsport_count >= active_nonsport_market_cap
            {
                continue;
            }
            fresh_nonsport_count = fresh_nonsport_count.saturating_add(1);
        }
        let condition_key = market.condition_id.trim().to_ascii_lowercase();
        if seen_conditions.insert(condition_key) {
            active_markets.push(market.clone());
        }
    }

    for market in fallback_exit_markets_by_condition.values() {
        let condition_key = market.condition_id.trim().to_ascii_lowercase();
        let has_existing_exposure = inventory_condition_ids
            .iter()
            .any(|condition_id| condition_id.eq_ignore_ascii_case(condition_key.as_str()))
            || open_orders_by_condition
                .keys()
                .any(|condition_id| condition_id.eq_ignore_ascii_case(condition_key.as_str()));
        if condition_key.is_empty()
            || !has_existing_exposure
            || !seen_conditions.insert(condition_key)
        {
            continue;
        }
        active_markets.push(market.clone());
    }
    active_markets
}

fn mm_sport_hot_condition_ids_for_scan(
    fallback_exit_markets_by_condition: &std::collections::HashMap<String, MmSportMarket>,
    open_orders_by_condition: &std::collections::HashMap<String, Vec<PendingOrderRecord>>,
    inventory_condition_ids: &std::collections::HashSet<String>,
    entry_pause_until_by_condition: &std::collections::HashMap<String, i64>,
    bust_pause_until_by_condition: &std::collections::HashMap<String, i64>,
    ratio_pause_until_by_condition: &std::collections::HashMap<String, i64>,
    quote_expiry_by_condition: &std::collections::HashMap<String, (i64, u64)>,
    no_exit_side_pause_by_token: &std::collections::HashMap<String, MmSportNoExitSidePauseState>,
) -> std::collections::HashSet<String> {
    let mut hot_condition_ids = std::collections::HashSet::new();
    hot_condition_ids.extend(
        fallback_exit_markets_by_condition
            .keys()
            .chain(open_orders_by_condition.keys())
            .chain(inventory_condition_ids.iter())
            .chain(entry_pause_until_by_condition.keys())
            .chain(bust_pause_until_by_condition.keys())
            .chain(ratio_pause_until_by_condition.keys())
            .chain(quote_expiry_by_condition.keys())
            .map(|condition_id| condition_id.trim().to_ascii_lowercase())
            .filter(|condition_id| !condition_id.is_empty()),
    );
    hot_condition_ids.extend(
        no_exit_side_pause_by_token
            .values()
            .map(|state| state.condition_id.trim().to_ascii_lowercase())
            .filter(|condition_id| !condition_id.is_empty()),
    );
    hot_condition_ids
}

fn mm_sport_select_markets_for_scan(
    active_markets: &[MmSportMarket],
    hot_condition_ids_lc: &std::collections::HashSet<String>,
    fresh_scan_markets_per_tick: usize,
    fresh_scan_cursor: &mut usize,
) -> Vec<MmSportMarket> {
    let mut selected = Vec::new();
    let mut fresh = Vec::new();
    for market in active_markets {
        let condition_key = market.condition_id.trim().to_ascii_lowercase();
        if condition_key.is_empty() {
            continue;
        }
        if hot_condition_ids_lc.contains(condition_key.as_str()) {
            selected.push(market.clone());
        } else {
            fresh.push(market);
        }
    }
    if fresh_scan_markets_per_tick == 0 || fresh.len() <= fresh_scan_markets_per_tick {
        selected.extend(fresh.into_iter().cloned());
        *fresh_scan_cursor = 0;
        return selected;
    }

    let start = *fresh_scan_cursor % fresh.len();
    for offset in 0..fresh_scan_markets_per_tick {
        let index = (start + offset) % fresh.len();
        selected.push(fresh[index].clone());
    }
    *fresh_scan_cursor = (start + fresh_scan_markets_per_tick) % fresh.len();
    selected
}

fn mm_sport_exit_order_plan(
    exit_mode: mm::MmSportExitMode,
    now_ms: i64,
    game_start_ts_ms: i64,
    best_bid: f64,
    best_ask: f64,
    tick_size: f64,
    second_best_bid: Option<f64>,
) -> MmSportExitOrderPlan {
    if exit_mode == mm::MmSportExitMode::Aggressive {
        return MmSportExitOrderPlan {
            submit_exit_price: best_bid.max(0.000_001),
            submit_post_only: false,
            force_exit_mode: false,
            aggressive_mode: true,
            target_level: 1,
        };
    }
    let force_exit_mode = mm_sport_force_exit_mode(now_ms, game_start_ts_ms);
    let force_exit_price = if force_exit_mode {
        second_best_bid.or(Some(best_bid))
    } else {
        None
    };
    MmSportExitOrderPlan {
        submit_exit_price: force_exit_price
            .unwrap_or_else(|| mm_sport_passive_exit_price(best_ask, tick_size))
            .max(0.000_001),
        submit_post_only: !force_exit_mode,
        force_exit_mode,
        aggressive_mode: false,
        target_level: if force_exit_mode && second_best_bid.is_some() {
            2
        } else {
            1
        },
    }
}

fn mm_sport_no_exit_side_pause_active(
    pause_by_token: &std::collections::HashMap<String, MmSportNoExitSidePauseState>,
    token_id: &str,
    now_ms: i64,
) -> bool {
    pause_by_token
        .get(token_id)
        .map(|state| state.pause_until_ms > now_ms)
        .unwrap_or(false)
}

fn mm_sport_serialize_no_exit_side_pauses(
    pause_by_token: &std::collections::HashMap<String, MmSportNoExitSidePauseState>,
) -> String {
    let mut entries = pause_by_token.values().cloned().collect::<Vec<_>>();
    entries.sort_by(|a, b| {
        a.token_id
            .cmp(&b.token_id)
            .then_with(|| a.condition_id.cmp(&b.condition_id))
            .then_with(|| a.pause_until_ms.cmp(&b.pause_until_ms))
    });
    serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string())
}

fn mm_sport_persist_no_exit_side_pauses(
    tracking_db: &TrackingDb,
    pause_by_token: &std::collections::HashMap<String, MmSportNoExitSidePauseState>,
) {
    let value_json = mm_sport_serialize_no_exit_side_pauses(pause_by_token);
    if let Err(err) = tracking_db.upsert_runtime_parameter_state_for_strategy(
        STRATEGY_ID_MM_SPORT_V1,
        MM_SPORT_NO_EXIT_SIDE_PAUSE_STATE_KEY,
        value_json.as_str(),
        MM_SPORT_RUNTIME_STATE_UPDATED_BY,
    ) {
        log_event(
            "mm_sport_no_exit_side_pause_persist_failed",
            json!({
                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                "error": err.to_string()
            }),
        );
    }
}

fn mm_sport_random_range_u64(now_ms: i64, seed_key: &str, min_value: u64, max_value: u64) -> u64 {
    let min_bound = min_value.min(max_value);
    let max_bound = max_value.max(min_value);
    if max_bound <= min_bound {
        return min_bound;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    now_ms.hash(&mut hasher);
    seed_key.hash(&mut hasher);
    let span = max_bound.saturating_sub(min_bound).saturating_add(1);
    min_bound.saturating_add(hasher.finish() % span)
}

fn mm_sport_random_pause_until_ms(
    now_ms: i64,
    condition_id: &str,
    min_sec: u64,
    max_sec: u64,
) -> (i64, u64) {
    let seed_key = format!(
        "mm_sport:bust_pause:{}",
        condition_id.trim().to_ascii_lowercase()
    );
    let pause_sec = mm_sport_random_range_u64(now_ms, seed_key.as_str(), min_sec, max_sec);
    let pause_ms = i64::try_from(pause_sec.saturating_mul(1_000))
        .ok()
        .unwrap_or(60_000)
        .max(1_000);
    (now_ms.saturating_add(pause_ms), pause_sec)
}

fn mm_sport_random_quote_expiration(
    now_ms: i64,
    condition_id: &str,
    min_sec: u64,
    max_sec: u64,
) -> (i64, i64, u64) {
    let effective_min_sec = min_sec.max(GTD_MIN_EXPIRATION_SECONDS);
    let effective_max_sec = max_sec.max(effective_min_sec);
    let seed_key = format!(
        "mm_sport:quote_expiry:{}",
        condition_id.trim().to_ascii_lowercase(),
    );
    let ttl_sec = mm_sport_random_range_u64(
        now_ms,
        seed_key.as_str(),
        effective_min_sec,
        effective_max_sec,
    );
    let min_ttl_ms = i64::try_from(effective_min_sec.saturating_mul(1_000))
        .ok()
        .unwrap_or(185_000)
        .max(1_000);
    let ttl_ms = i64::try_from(ttl_sec.saturating_mul(1_000))
        .ok()
        .unwrap_or(min_ttl_ms)
        .max(min_ttl_ms);
    let expiration_ms = now_ms.saturating_add(ttl_ms);
    let expiration_ts = expiration_ms.saturating_div(1_000).max(1);
    (expiration_ts, expiration_ms, ttl_sec)
}

fn mm_sport_condition_quote_expiration(
    quote_expiry_by_condition: &mut std::collections::HashMap<String, (i64, u64)>,
    now_ms: i64,
    condition_id: &str,
    min_sec: u64,
    max_sec: u64,
) -> (i64, i64, u64) {
    let condition_key = condition_id.trim().to_ascii_lowercase();
    let effective_min_sec = min_sec.max(GTD_MIN_EXPIRATION_SECONDS);
    let effective_max_sec = max_sec.max(effective_min_sec);
    let min_ttl_ms = i64::try_from(effective_min_sec.saturating_mul(1_000))
        .ok()
        .unwrap_or(185_000)
        .max(1_000);
    if let Some((expiration_ms, ttl_sec)) = quote_expiry_by_condition.get(&condition_key).copied() {
        if expiration_ms > now_ms && expiration_ms.saturating_sub(now_ms) >= min_ttl_ms {
            let expiration_ts = expiration_ms.saturating_div(1_000).max(1);
            return (expiration_ts, expiration_ms, ttl_sec);
        }
    }
    let (expiration_ts, expiration_ms, ttl_sec) = mm_sport_random_quote_expiration(
        now_ms,
        condition_id,
        effective_min_sec,
        effective_max_sec,
    );
    quote_expiry_by_condition.insert(condition_key, (expiration_ms, ttl_sec));
    (expiration_ts, expiration_ms, ttl_sec)
}

fn mm_sport_start_quote_cooldown(
    quote_cooldown_until_by_token_side: &mut std::collections::HashMap<String, i64>,
    now_ms: i64,
    action_key: &str,
    min_sec: u64,
    max_sec: u64,
) -> (i64, u64) {
    let cooldown_sec =
        mm_sport_random_range_u64(now_ms, action_key, min_sec, max_sec).clamp(min_sec, max_sec);
    let cooldown_ms = i64::try_from(cooldown_sec.saturating_mul(1_000))
        .ok()
        .unwrap_or(0)
        .max(0);
    let cooldown_until_ms = now_ms.saturating_add(cooldown_ms);
    let entry = quote_cooldown_until_by_token_side
        .entry(action_key.to_string())
        .or_insert(0);
    if cooldown_until_ms > *entry {
        *entry = cooldown_until_ms;
    }
    (*entry, cooldown_sec)
}

fn mm_sport_floor_order_shares(units: f64) -> f64 {
    ((units.max(0.0) * 100.0) + 1e-9).floor() / 100.0
}

fn mm_sport_effective_exit_shares(
    desired_exit_shares: f64,
    live_balance_shares: Option<f64>,
) -> (f64, f64) {
    let desired = desired_exit_shares.max(0.0);
    let effective = live_balance_shares
        .map(|live| mm_sport_floor_order_shares(live).min(desired))
        .unwrap_or(desired)
        .max(0.0);
    let reconciled = (desired - effective).max(0.0);
    (effective, reconciled)
}

fn mm_sport_bid_depth_at_or_above(
    orderbook: &polymarket_arbitrage_bot::models::OrderBook,
    target_price: f64,
    tick_size: f64,
) -> (f64, f64) {
    let tolerance = if tick_size.is_finite() && tick_size > 0.0 {
        tick_size * 0.5
    } else {
        1e-9
    };
    orderbook
        .bids
        .iter()
        .filter_map(|entry| {
            let price = f64::try_from(entry.price).ok()?;
            let size = f64::try_from(entry.size).ok()?;
            if !price.is_finite()
                || !size.is_finite()
                || price <= 0.0
                || size <= 0.0
                || price + tolerance < target_price
            {
                return None;
            }
            Some((size, price * size))
        })
        .fold((0.0, 0.0), |(shares_acc, usd_acc), (shares, usd)| {
            (shares_acc + shares, usd_acc + usd)
        })
}

fn mm_sport_ask_depth_at_or_below(
    orderbook: &polymarket_arbitrage_bot::models::OrderBook,
    target_price: f64,
    tick_size: f64,
) -> (f64, f64) {
    let tolerance = if tick_size.is_finite() && tick_size > 0.0 {
        tick_size * 0.5
    } else {
        1e-9
    };
    orderbook
        .asks
        .iter()
        .filter_map(|entry| {
            let price = f64::try_from(entry.price).ok()?;
            let size = f64::try_from(entry.size).ok()?;
            if !price.is_finite()
                || !size.is_finite()
                || price <= 0.0
                || size <= 0.0
                || price - tolerance > target_price
            {
                return None;
            }
            Some((size, price * size))
        })
        .fold((0.0, 0.0), |(shares_acc, usd_acc), (shares, usd)| {
            (shares_acc + shares, usd_acc + usd)
        })
}

fn mm_sport_own_bid_depth_at_or_above(
    buy_rows: &[PendingOrderRecord],
    live_shares_by_order_id: Option<&std::collections::HashMap<String, f64>>,
    target_price: f64,
    tick_size: f64,
) -> (f64, f64) {
    let tolerance = if tick_size.is_finite() && tick_size > 0.0 {
        tick_size * 0.5
    } else {
        1e-9
    };
    buy_rows
        .iter()
        .filter(|row| {
            row.price.is_finite() && row.price > 0.0 && row.price + tolerance >= target_price
        })
        .filter_map(|row| {
            let shares = live_shares_by_order_id
                .and_then(|live| live.get(row.order_id.trim()).copied())
                .or_else(|| mm_sport_size_shares_from_pending(row))?;
            (shares.is_finite() && shares > 0.0).then_some((shares, shares * row.price))
        })
        .fold((0.0, 0.0), |(shares_acc, usd_acc), (shares, usd)| {
            (shares_acc + shares, usd_acc + usd)
        })
}

fn mm_sport_bid_depth_above(
    orderbook: &polymarket_arbitrage_bot::models::OrderBook,
    target_price: f64,
    tick_size: f64,
) -> (f64, f64) {
    orderbook
        .bids
        .iter()
        .filter_map(|entry| {
            let price = f64::try_from(entry.price).ok()?;
            let size = f64::try_from(entry.size).ok()?;
            if !price.is_finite()
                || !size.is_finite()
                || price <= 0.0
                || size <= 0.0
                || price < target_price
                || mm_sport_price_close(price, target_price, tick_size)
            {
                return None;
            }
            Some((size, price * size))
        })
        .fold((0.0, 0.0), |(shares_acc, usd_acc), (shares, usd)| {
            (shares_acc + shares, usd_acc + usd)
        })
}

fn mm_sport_bid_depth_at_price(
    orderbook: &polymarket_arbitrage_bot::models::OrderBook,
    target_price: f64,
    tick_size: f64,
) -> (f64, f64) {
    orderbook
        .bids
        .iter()
        .filter_map(|entry| {
            let price = f64::try_from(entry.price).ok()?;
            let size = f64::try_from(entry.size).ok()?;
            if !price.is_finite()
                || !size.is_finite()
                || price <= 0.0
                || size <= 0.0
                || !mm_sport_price_close(price, target_price, tick_size)
            {
                return None;
            }
            Some((size, price * size))
        })
        .fold((0.0, 0.0), |(shares_acc, usd_acc), (shares, usd)| {
            (shares_acc + shares, usd_acc + usd)
        })
}

fn mm_sport_own_bid_depth_above(
    buy_rows: &[PendingOrderRecord],
    live_shares_by_order_id: Option<&std::collections::HashMap<String, f64>>,
    target_price: f64,
    tick_size: f64,
) -> (f64, f64) {
    buy_rows
        .iter()
        .filter(|row| {
            row.price.is_finite()
                && row.price > 0.0
                && row.price >= target_price
                && !mm_sport_price_close(row.price, target_price, tick_size)
        })
        .filter_map(|row| {
            let shares = live_shares_by_order_id
                .and_then(|live| live.get(row.order_id.trim()).copied())
                .or_else(|| mm_sport_size_shares_from_pending(row))?;
            (shares.is_finite() && shares > 0.0).then_some((shares, shares * row.price))
        })
        .fold((0.0, 0.0), |(shares_acc, usd_acc), (shares, usd)| {
            (shares_acc + shares, usd_acc + usd)
        })
}

fn mm_sport_own_bid_depth_at_price(
    buy_rows: &[PendingOrderRecord],
    live_shares_by_order_id: Option<&std::collections::HashMap<String, f64>>,
    target_price: f64,
    tick_size: f64,
) -> (f64, f64) {
    buy_rows
        .iter()
        .filter(|row| {
            row.price.is_finite()
                && row.price > 0.0
                && mm_sport_price_close(row.price, target_price, tick_size)
        })
        .filter_map(|row| {
            let shares = live_shares_by_order_id
                .and_then(|live| live.get(row.order_id.trim()).copied())
                .or_else(|| mm_sport_size_shares_from_pending(row))?;
            (shares.is_finite() && shares > 0.0).then_some((shares, shares * row.price))
        })
        .fold((0.0, 0.0), |(shares_acc, usd_acc), (shares, usd)| {
            (shares_acc + shares, usd_acc + usd)
        })
}

fn mm_sport_external_bid_queue_components(
    orderbook: &polymarket_arbitrage_bot::models::OrderBook,
    buy_rows: &[PendingOrderRecord],
    live_shares_by_order_id: Option<&std::collections::HashMap<String, f64>>,
    target_price: f64,
    tick_size: f64,
) -> (f64, f64) {
    let (visible_same_shares, _) = mm_sport_bid_depth_at_price(orderbook, target_price, tick_size);
    let (own_same_shares, _) =
        mm_sport_own_bid_depth_at_price(buy_rows, live_shares_by_order_id, target_price, tick_size);
    let (visible_better_shares, _) = mm_sport_bid_depth_above(orderbook, target_price, tick_size);
    let (own_better_shares, _) =
        mm_sport_own_bid_depth_above(buy_rows, live_shares_by_order_id, target_price, tick_size);
    let same_external = if visible_same_shares + 1e-9 >= own_same_shares {
        (visible_same_shares - own_same_shares).max(0.0)
    } else {
        visible_same_shares.max(0.0)
    };
    let better_external = if visible_better_shares + 1e-9 >= own_better_shares {
        (visible_better_shares - own_better_shares).max(0.0)
    } else {
        visible_better_shares.max(0.0)
    };
    (same_external, better_external)
}

fn mm_sport_external_best_bid_price(
    orderbook: &polymarket_arbitrage_bot::models::OrderBook,
    buy_rows: &[PendingOrderRecord],
    live_shares_by_order_id: Option<&std::collections::HashMap<String, f64>>,
    tick_size: f64,
) -> Option<f64> {
    let mut prices = orderbook
        .bids
        .iter()
        .filter_map(|entry| {
            let price = f64::try_from(entry.price).ok()?;
            let size = f64::try_from(entry.size).ok()?;
            (price.is_finite() && price > 0.0 && size.is_finite() && size > 0.0).then_some(price)
        })
        .collect::<Vec<_>>();
    prices.sort_by(|a, b| b.total_cmp(a));

    let mut last_price: Option<f64> = None;
    for price in prices {
        if last_price
            .map(|prev| mm_sport_price_close(prev, price, tick_size))
            .unwrap_or(false)
        {
            continue;
        }
        last_price = Some(price);
        let (visible_shares, _) = mm_sport_bid_depth_at_price(orderbook, price, tick_size);
        let (own_shares, _) =
            mm_sport_own_bid_depth_at_price(buy_rows, live_shares_by_order_id, price, tick_size);
        if visible_shares > own_shares + 1e-9 {
            return Some(price);
        }
    }
    None
}

fn mm_sport_own_ask_depth_at_or_below(
    sell_rows: &[PendingOrderRecord],
    live_shares_by_order_id: Option<&std::collections::HashMap<String, f64>>,
    target_price: f64,
    tick_size: f64,
) -> (f64, f64) {
    let tolerance = if tick_size.is_finite() && tick_size > 0.0 {
        tick_size * 0.5
    } else {
        1e-9
    };
    sell_rows
        .iter()
        .filter(|row| {
            row.price.is_finite() && row.price > 0.0 && row.price - tolerance <= target_price
        })
        .filter_map(|row| {
            let shares = live_shares_by_order_id
                .and_then(|live| live.get(row.order_id.trim()).copied())
                .or_else(|| mm_sport_size_shares_from_pending(row))?;
            (shares.is_finite() && shares > 0.0).then_some((shares, shares * row.price))
        })
        .fold((0.0, 0.0), |(shares_acc, usd_acc), (shares, usd)| {
            (shares_acc + shares, usd_acc + usd)
        })
}

fn mm_sport_external_bid_depth_at_or_above(
    orderbook: &polymarket_arbitrage_bot::models::OrderBook,
    buy_rows: &[PendingOrderRecord],
    live_shares_by_order_id: Option<&std::collections::HashMap<String, f64>>,
    target_price: f64,
    tick_size: f64,
) -> (f64, f64, f64) {
    let (visible_shares, visible_usd) =
        mm_sport_bid_depth_at_or_above(orderbook, target_price, tick_size);
    let (own_shares, own_usd) = mm_sport_own_bid_depth_at_or_above(
        buy_rows,
        live_shares_by_order_id,
        target_price,
        tick_size,
    );
    let external_shares = (visible_shares - own_shares).max(0.0);
    let external_usd = (visible_usd - own_usd).max(0.0);
    (own_shares, external_shares, external_usd)
}

fn mm_sport_external_ask_depth_at_or_below(
    orderbook: &polymarket_arbitrage_bot::models::OrderBook,
    sell_rows: &[PendingOrderRecord],
    live_shares_by_order_id: Option<&std::collections::HashMap<String, f64>>,
    target_price: f64,
    tick_size: f64,
) -> (f64, f64, f64) {
    let (visible_shares, visible_usd) =
        mm_sport_ask_depth_at_or_below(orderbook, target_price, tick_size);
    let (own_shares, own_usd) = mm_sport_own_ask_depth_at_or_below(
        sell_rows,
        live_shares_by_order_id,
        target_price,
        tick_size,
    );
    let external_shares = (visible_shares - own_shares).max(0.0);
    let external_usd = (visible_usd - own_usd).max(0.0);
    (own_shares, external_shares, external_usd)
}

fn mm_sport_target_share_ratio(target_shares: f64, external_top_shares: f64) -> Option<f64> {
    if !target_shares.is_finite()
        || target_shares <= 0.0
        || !external_top_shares.is_finite()
        || external_top_shares <= 0.0
    {
        return None;
    }
    let total = external_top_shares + target_shares;
    if !total.is_finite() || total <= 0.0 {
        return None;
    }
    let ratio = target_shares / total;
    (ratio.is_finite() && ratio >= 0.0).then_some(ratio)
}

fn mm_sport_quote_ratio_for_depth(max_share_ratio: f64, external_top_shares: f64) -> Option<f64> {
    if !external_top_shares.is_finite() || external_top_shares <= 0.0 {
        return None;
    }
    let ratio_limit = max_share_ratio.clamp(0.01, 0.99);
    let base_ratio = (ratio_limit * 0.5).clamp(0.000_001, 0.99);
    let cap_ratio = (ratio_limit * 0.75).clamp(base_ratio, 0.99);
    let base_depth_shares = 100_000.0;
    if external_top_shares <= base_depth_shares {
        return Some(base_ratio);
    }
    // For depth above 100k, increase ratio on a capped log curve up to 75% of max ratio.
    let curve = (external_top_shares / base_depth_shares)
        .log10()
        .clamp(0.0, 1.0);
    let ratio = base_ratio + ((cap_ratio - base_ratio) * curve);
    Some(ratio.clamp(base_ratio, cap_ratio))
}

fn mm_sport_target_shares_for_ratio(external_top_shares: f64, target_ratio: f64) -> Option<f64> {
    if !external_top_shares.is_finite()
        || external_top_shares <= 0.0
        || !target_ratio.is_finite()
        || target_ratio <= 0.0
        || target_ratio >= 1.0
    {
        return None;
    }
    let shares = external_top_shares * target_ratio / (1.0 - target_ratio);
    (shares.is_finite() && shares > 0.0).then_some(shares)
}

fn mm_sport_depth_ratio_clamp_pair_minimums(
    up_quote_shares: f64,
    up_min_quote_shares: f64,
    up_best_bid: f64,
    down_quote_shares: f64,
    down_min_quote_shares: f64,
    down_best_bid: f64,
    available_collateral: Option<f64>,
) -> Option<(f64, f64, f64)> {
    let available_collateral = available_collateral
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0);
    if available_collateral <= 0.0
        || !up_quote_shares.is_finite()
        || !down_quote_shares.is_finite()
        || !up_min_quote_shares.is_finite()
        || !down_min_quote_shares.is_finite()
        || !up_best_bid.is_finite()
        || !down_best_bid.is_finite()
        || up_best_bid <= 0.0
        || down_best_bid <= 0.0
    {
        return None;
    }
    let adjusted_up_quote_shares = up_quote_shares.max(up_min_quote_shares.max(1.0));
    let adjusted_down_quote_shares = down_quote_shares.max(down_min_quote_shares.max(1.0));
    let adjusted_pair_notional_usd =
        adjusted_up_quote_shares * up_best_bid + adjusted_down_quote_shares * down_best_bid;
    if !adjusted_pair_notional_usd.is_finite()
        || adjusted_pair_notional_usd <= 0.0
        || adjusted_pair_notional_usd > available_collateral + 1e-9
    {
        return None;
    }
    Some((
        adjusted_up_quote_shares,
        adjusted_down_quote_shares,
        adjusted_pair_notional_usd,
    ))
}

async fn mm_sport_refresh_available_collateral_cap_usd(
    api: &Arc<PolymarketApi>,
    now_ms: i64,
    cached_available_collateral: &mut Option<f64>,
    cached_at_ms: &mut i64,
    balance_error_log_ms: &mut i64,
    allowance_zero_fallback_log_ms: &mut i64,
    cap_reason: &str,
    cap_mult: f64,
) -> Option<f64> {
    let refresh_due = *cached_at_ms <= 0
        || now_ms.saturating_sub(*cached_at_ms) >= MM_SPORT_COLLATERAL_BALANCE_REFRESH_MS;
    if refresh_due {
        *cached_at_ms = now_ms;
        match timeout(Duration::from_secs(3), api.check_usdc_balance_allowance()).await {
            Ok(Ok((collateral_balance, collateral_allowance))) => {
                let balance_usd = shares_from_balance_decimal(collateral_balance);
                let allowance_usd = shares_from_balance_decimal(collateral_allowance);
                let effective_available_collateral = if allowance_usd <= 0.0 && balance_usd > 0.0 {
                    if now_ms.saturating_sub(*allowance_zero_fallback_log_ms)
                        >= MM_SPORT_COLLATERAL_ALLOWANCE_ZERO_FALLBACK_LOG_COOLDOWN_MS
                    {
                        *allowance_zero_fallback_log_ms = now_ms;
                        let event_name =
                            format!("mm_sport_{}_collateral_allowance_zero_fallback", cap_reason);
                        log_event(
                            &event_name,
                            json!({
                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                "balance_usd": balance_usd,
                                "allowance_usd": allowance_usd,
                                "chosen_available_collateral_usd": balance_usd
                            }),
                        );
                    }
                    balance_usd
                } else {
                    balance_usd.min(allowance_usd)
                };
                *cached_available_collateral = Some(effective_available_collateral.max(0.0));
            }
            Ok(Err(err)) => {
                if cached_available_collateral.is_none() {
                    *cached_available_collateral = Some(0.0);
                }
                if now_ms.saturating_sub(*balance_error_log_ms)
                    >= MM_SPORT_COLLATERAL_BALANCE_ERROR_LOG_COOLDOWN_MS
                {
                    *balance_error_log_ms = now_ms;
                    let event_name =
                        format!("mm_sport_{}_collateral_balance_check_failed", cap_reason);
                    log_event(
                        &event_name,
                        json!({
                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                            "error": err.to_string(),
                            "cached_available_collateral_usd": *cached_available_collateral
                        }),
                    );
                }
            }
            Err(_) => {
                if cached_available_collateral.is_none() {
                    *cached_available_collateral = Some(0.0);
                }
                if now_ms.saturating_sub(*balance_error_log_ms)
                    >= MM_SPORT_COLLATERAL_BALANCE_ERROR_LOG_COOLDOWN_MS
                {
                    *balance_error_log_ms = now_ms;
                    let event_name =
                        format!("mm_sport_{}_collateral_balance_check_failed", cap_reason);
                    log_event(
                        &event_name,
                        json!({
                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                            "error": "timeout",
                            "cached_available_collateral_usd": *cached_available_collateral
                        }),
                    );
                }
            }
        }
    }
    cached_available_collateral
        .map(|available_collateral| (available_collateral * cap_mult).max(0.0))
        .or(Some(0.0))
}

fn mm_sport_cap_target_bid_shares_by_quote_notional(
    target_bid_shares: f64,
    quote_price: f64,
    quote_notional_cap_usd: Option<f64>,
) -> f64 {
    let Some(cap_usd) = quote_notional_cap_usd.filter(|value| value.is_finite() && *value >= 0.0)
    else {
        return target_bid_shares;
    };
    if !target_bid_shares.is_finite() || target_bid_shares <= 0.0 {
        return 0.0;
    }
    if !quote_price.is_finite() || quote_price <= 0.0 {
        return 0.0;
    }
    let raw_notional_usd = target_bid_shares.max(0.0) * quote_price.max(0.0);
    if !raw_notional_usd.is_finite() || raw_notional_usd <= cap_usd + 1e-9 {
        return target_bid_shares;
    }
    (cap_usd / quote_price).max(0.0)
}

fn mm_sport_cap_quote_shares(target_shares: f64, max_quote_shares: f64) -> f64 {
    if !target_shares.is_finite() || target_shares <= 0.0 {
        return 0.0;
    }
    if !max_quote_shares.is_finite() || max_quote_shares <= 0.0 {
        return target_shares;
    }
    target_shares.min(max_quote_shares.max(1.0))
}

fn mm_sport_order_matches_target(
    row: &PendingOrderRecord,
    target_price: f64,
    target_size_usd: f64,
    tick_size: f64,
    size_delta_pct: f64,
) -> bool {
    if !mm_sport_price_close(row.price, target_price, tick_size) {
        return false;
    }
    if !row.size_usd.is_finite() || row.size_usd <= 0.0 {
        return false;
    }
    let denom = target_size_usd.max(row.size_usd).max(1e-9);
    ((row.size_usd - target_size_usd).abs() / denom) <= size_delta_pct
}

fn mm_sport_size_delta_pct(row_size_usd: f64, target_size_usd: f64) -> f64 {
    if !row_size_usd.is_finite() || !target_size_usd.is_finite() {
        return f64::INFINITY;
    }
    let denom = target_size_usd.max(row_size_usd).max(1e-9);
    ((row_size_usd - target_size_usd).abs() / denom).max(0.0)
}

fn mm_sport_is_exchange_order_id(order_id: &str) -> bool {
    let trimmed = order_id.trim();
    if trimmed.starts_with("local:") || trimmed.starts_with("restored:") {
        return false;
    }
    let Some(body) = trimmed.strip_prefix("0x") else {
        return false;
    };
    !body.is_empty() && body.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn mm_pending_order_status_is_active(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_uppercase().as_str(),
        "OPEN" | "PENDING" | "PLACED" | "LIVE"
    )
}

fn mm_sport_order_still_active(tracking_db: &TrackingDb, order_id: &str) -> bool {
    tracking_db
        .get_pending_order_by_id(order_id)
        .ok()
        .flatten()
        .map(|row| mm_pending_order_status_is_active(row.status.as_str()))
        .unwrap_or(false)
}

fn mm_sport_record_fill_from_pending(
    tracking_db: &TrackingDb,
    row: &PendingOrderRecord,
    matched_units: f64,
    price_hint: Option<f64>,
    reason: &'static str,
) -> bool {
    let normalized_side = if row.side.eq_ignore_ascii_case("BUY") {
        "BUY"
    } else if row.side.eq_ignore_ascii_case("SELL") {
        "SELL"
    } else {
        return false;
    };
    let order_id = row.order_id.trim();
    if order_id.is_empty() || !matched_units.is_finite() || matched_units <= 0.0 {
        return false;
    }
    let is_buy_fill = normalized_side.eq_ignore_ascii_case("BUY");
    let event_type = if is_buy_fill { "ENTRY_FILL" } else { "EXIT" };
    let event_key = if is_buy_fill {
        format!("entry_fill_order:{}", order_id)
    } else {
        format!("exit_fill_order:{}", order_id)
    };
    let fill_price = price_hint
        .filter(|value| value.is_finite() && *value > 0.0)
        .or_else(|| (row.price.is_finite() && row.price > 0.0).then_some(row.price))
        .or_else(|| {
            (row.size_usd.is_finite() && row.size_usd > 0.0)
                .then_some(row.size_usd / matched_units.max(1e-9))
                .filter(|value| value.is_finite() && *value > 0.0)
        });
    let notional_usd = fill_price
        .map(|price| price * matched_units)
        .filter(|value| value.is_finite() && *value > 0.0)
        .or_else(|| (row.size_usd.is_finite() && row.size_usd > 0.0).then_some(row.size_usd));
    let reason_json = json!({
        "mode": "runtime_fill",
        "fill_source": "mm_sport_terminal_reconcile",
        "reason": reason,
        "event_type": event_type,
        "side": normalized_side,
        "order_id": order_id,
        "trade_key": row.trade_key,
        "matched_units": matched_units,
    })
    .to_string();
    let mut realized_pnl_usd = None;
    if !is_buy_fill {
        if let (Some(condition_id), Some(fill_price)) = (
            row.condition_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty()),
            fill_price.filter(|value| value.is_finite() && *value > 0.0),
        ) {
            if let Ok(Some((avg_entry_price, _))) = tracking_db
                .get_entry_fill_avg_price_for_strategy_condition_token(
                    row.strategy_id.as_str(),
                    condition_id,
                    row.token_id.as_str(),
                )
            {
                realized_pnl_usd = Some((fill_price - avg_entry_price) * matched_units);
            }
        }
    }
    let fill_event = TradeEventRecord {
        event_key: Some(event_key),
        ts_ms: chrono::Utc::now().timestamp_millis(),
        period_timestamp: row.period_timestamp,
        timeframe: row.timeframe.clone(),
        strategy_id: row.strategy_id.clone(),
        asset_symbol: row.asset_symbol.clone(),
        condition_id: row.condition_id.clone(),
        token_id: Some(row.token_id.clone()),
        token_type: None,
        side: Some(normalized_side.to_string()),
        event_type: event_type.to_string(),
        price: fill_price,
        units: Some(matched_units),
        notional_usd,
        pnl_usd: realized_pnl_usd,
        reason: Some(reason_json),
    };
    match tracking_db.mark_pending_order_filled_with_event(order_id, &fill_event) {
        Ok(_) => true,
        Err(e) => {
            warn!(
                "MM sport fill transition persist failed order_id={} condition_id={:?} token_id={} err={}",
                order_id, row.condition_id, row.token_id, e
            );
            false
        }
    }
}

async fn mm_sport_cancel_pending_rows(
    api: &PolymarketApi,
    tracking_db: &TrackingDb,
    rows: &[PendingOrderRecord],
) -> usize {
    if rows.is_empty() {
        return 0;
    }
    let mut canceled = 0usize;
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let order_id = row.order_id.trim();
        if order_id.is_empty() || !seen.insert(order_id.to_string()) {
            continue;
        }
        let mut terminal_status: Option<&'static str> = None;
        let mut matched_fill_units: Option<f64> = None;
        let mut matched_fill_price: Option<f64> = None;
        if mm_sport_is_exchange_order_id(order_id) {
            let mut cancel_context: Option<String> = None;
            match api.cancel_order(order_id).await {
                Ok(cancel_response) => {
                    let cancel_confirmed = cancel_response
                        .canceled
                        .iter()
                        .any(|id| id.eq_ignore_ascii_case(order_id));
                    if cancel_confirmed {
                        terminal_status = Some("CANCELED");
                    } else {
                        let not_canceled_reason = cancel_response
                            .not_canceled
                            .iter()
                            .find(|(id, _)| id.eq_ignore_ascii_case(order_id))
                            .map(|(_, reason)| reason.trim())
                            .filter(|reason| !reason.is_empty())
                            .unwrap_or("unknown");
                        cancel_context = Some(format!(
                            "cancel_unconfirmed not_canceled_reason={}",
                            not_canceled_reason
                        ));
                    }
                }
                Err(cancel_err) => {
                    cancel_context = Some(format!("cancel_err={}", cancel_err));
                }
            }
            if terminal_status.is_none() {
                match api.get_order(order_id).await {
                    Ok(order_status) => {
                        let matched = f64::try_from(order_status.size_matched)
                            .ok()
                            .unwrap_or(0.0)
                            .max(0.0);
                        if matched > 0.0 {
                            matched_fill_units = Some(matched);
                            matched_fill_price = f64::try_from(order_status.price)
                                .ok()
                                .filter(|value| value.is_finite() && *value > 0.0);
                        }
                        terminal_status = mm_pending_terminal_status(&order_status.status);
                    }
                    Err(lookup_err) => {
                        let lookup_error_text = lookup_err.to_string();
                        if mm_order_lookup_error_is_terminal(lookup_error_text.as_str()) {
                            terminal_status = Some("STALE");
                        } else if mm_sport_should_log_cancel_unresolved_warn(order_id) {
                            warn!(
                                "MM sport cancel unresolved order_id={} cancel_context={} lookup_err={}",
                                order_id,
                                cancel_context.unwrap_or_else(|| "none".to_string()),
                                lookup_error_text
                            );
                        }
                    }
                }
            }
        } else {
            terminal_status = Some("CANCELED");
        }
        if let Some(status) = terminal_status {
            let fill_recorded = matches!(status, "FILLED" | "CANCELED")
                && matched_fill_units
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .map(|units| {
                        mm_sport_record_fill_from_pending(
                            tracking_db,
                            row,
                            units,
                            matched_fill_price,
                            "mm_sport_cancel_terminal_reconcile",
                        )
                    })
                    .unwrap_or(false);
            if !fill_recorded {
                let _ = tracking_db.update_pending_order_status(order_id, status);
            }
            canceled = canceled.saturating_add(1);
        }
    }
    canceled
}

#[derive(Debug, Default)]
struct MmSportExpiredReconcileResult {
    terminal: usize,
    stale: usize,
    unresolved: usize,
    active_order_ids: Vec<String>,
}

async fn mm_sport_reconcile_expired_pending_rows(
    api: &PolymarketApi,
    tracking_db: &TrackingDb,
    rows: &[PendingOrderRecord],
) -> MmSportExpiredReconcileResult {
    let mut result = MmSportExpiredReconcileResult::default();
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let order_id = row.order_id.trim();
        if order_id.is_empty() || !seen.insert(order_id.to_string()) {
            continue;
        }
        if !mm_sport_is_exchange_order_id(order_id) {
            if tracking_db
                .update_pending_order_status(order_id, "CANCELED")
                .is_ok()
            {
                result.terminal = result.terminal.saturating_add(1);
            }
            continue;
        }
        match api.get_order(order_id).await {
            Ok(order_status) => {
                let matched = f64::try_from(order_status.size_matched)
                    .ok()
                    .unwrap_or(0.0)
                    .max(0.0);
                let matched_price = f64::try_from(order_status.price)
                    .ok()
                    .filter(|value| value.is_finite() && *value > 0.0);
                if let Some(terminal_status) = mm_pending_terminal_status(&order_status.status) {
                    let fill_persisted = matches!(terminal_status, "FILLED" | "CANCELED")
                        && matched > 0.0
                        && mm_sport_record_fill_from_pending(
                            tracking_db,
                            row,
                            matched,
                            matched_price,
                            "mm_sport_expired_terminal_reconcile",
                        );
                    if !fill_persisted {
                        let _ = tracking_db.update_pending_order_status(order_id, terminal_status);
                    }
                    if terminal_status.eq_ignore_ascii_case("STALE") {
                        result.stale = result.stale.saturating_add(1);
                    } else {
                        result.terminal = result.terminal.saturating_add(1);
                    }
                } else {
                    result.active_order_ids.push(order_id.to_string());
                }
            }
            Err(err) => {
                let err_text = err.to_string();
                if mm_order_lookup_error_is_terminal(err_text.as_str()) {
                    if tracking_db
                        .update_pending_order_status(order_id, "STALE")
                        .is_ok()
                    {
                        result.stale = result.stale.saturating_add(1);
                    }
                } else {
                    result.unresolved = result.unresolved.saturating_add(1);
                    result.active_order_ids.push(order_id.to_string());
                }
            }
        }
    }
    result
}

fn mm_sport_order_submit_semaphore(limit: usize) -> Arc<tokio::sync::Semaphore> {
    static SEMAPHORE: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    SEMAPHORE
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(limit.clamp(1, 16))))
        .clone()
}

async fn mm_sport_place_order(
    api: &Arc<PolymarketApi>,
    tracking_db: &TrackingDb,
    market: &MmSportMarket,
    token_id: &str,
    side: &str,
    price: f64,
    size_shares: f64,
    expiration_ts: i64,
    now_ms: i64,
    post_only: bool,
    order_submit_concurrency: usize,
) -> Result<Option<String>> {
    let price_precision = mm_sport_tick_price_precision(market.minimum_tick_size);
    let submit_shares = mm_sport_floor_order_shares(size_shares);
    if submit_shares <= 0.0 {
        return Ok(None);
    }
    let min_expiration_ts = now_ms
        .saturating_div(1_000)
        .saturating_add(i64::try_from(GTD_MIN_EXPIRATION_SECONDS).unwrap_or(185));
    let order = polymarket_arbitrage_bot::models::OrderRequest {
        token_id: token_id.to_string(),
        side: side.to_ascii_uppercase(),
        size: format!("{:.2}", submit_shares),
        price: format!("{:.*}", price_precision, price),
        order_type: "GTD".to_string(),
        expiration_ts: Some(expiration_ts.max(min_expiration_ts).max(1)),
        post_only: Some(post_only),
    };
    let submit_timeout_ms =
        env_u64_named("EVPOLY_MM_SPORT_ORDER_SUBMIT_TIMEOUT_MS", 10_000).clamp(1_000, 60_000);
    let submit_permit =
        match mm_sport_order_submit_semaphore(order_submit_concurrency).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                if should_log_atomic_ms(
                    &MM_SPORT_ORDER_SUBMIT_THROTTLE_LOG_MS,
                    now_ms,
                    MM_SPORT_ORDER_SUBMIT_THROTTLE_LOG_COOLDOWN_MS,
                ) {
                    log_event(
                        "mm_sport_order_submit_throttled",
                        json!({
                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                            "condition_id": market.condition_id,
                            "token_id": token_id,
                            "side": side,
                            "max_concurrency": order_submit_concurrency.clamp(1, 16)
                        }),
                    );
                }
                return Ok(None);
            }
        };
    let response = match timeout(
        Duration::from_millis(submit_timeout_ms),
        api.place_order(&order),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            anyhow::bail!(
                "MM Sport order submit timed out after {}ms token={} side={} price={} size={}",
                submit_timeout_ms,
                token_id,
                side,
                order.price,
                order.size
            );
        }
    };
    drop(submit_permit);
    let Some(order_id) = response.order_id else {
        return Ok(None);
    };
    let size_usd = (price * submit_shares).max(0.0);
    let pending = polymarket_arbitrage_bot::tracking_db::PendingOrderRecord {
        order_id: order_id.clone(),
        trade_key: format!(
            "mm_sport:{}:{}:{}:{}",
            market.condition_id,
            token_id,
            side.to_ascii_lowercase(),
            now_ms
        ),
        token_id: token_id.to_string(),
        condition_id: Some(market.condition_id.clone()),
        timeframe: "1d".to_string(),
        strategy_id: STRATEGY_ID_MM_SPORT_V1.to_string(),
        asset_symbol: Some("SPORT".to_string()),
        entry_mode: "mm_sport".to_string(),
        period_timestamp: market.period_timestamp,
        price,
        size_usd,
        side: side.to_ascii_uppercase(),
        status: "OPEN".to_string(),
    };
    if let Err(db_err) = tracking_db.upsert_pending_order(&pending) {
        warn!(
            "MM sport pending upsert failed for order_id={} condition_id={} token_id={} side={} err={}",
            order_id,
            market.condition_id,
            token_id,
            side,
            db_err
        );
        let _ = api.cancel_order(order_id.as_str()).await;
        return Err(anyhow::anyhow!(
            "mm_sport_pending_upsert_failed order_id={} err={}",
            order_id,
            db_err
        ));
    }
    Ok(Some(order_id))
}

async fn mm_sport_discover_markets(
    api: &PolymarketApi,
    cfg: &mm::MmSportConfig,
    discovery_mode: &str,
    rewards_page_budget: u32,
    discovery_detail_cap: usize,
    allow_clob_fallback: bool,
) -> Result<(Vec<MmSportMarket>, MmSportDiscoveryReport)> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut report = MmSportDiscoveryReport::default();
    let rewards_page_budget = rewards_page_budget.clamp(1, 200);
    let discovery_detail_cap = discovery_detail_cap.max(1);
    report.discovery_mode = discovery_mode.to_string();
    report.rewards_source = "polymarket_api".to_string();
    report.rewards_page_budget = rewards_page_budget;
    let sponsored_reward_rows_by_condition: std::collections::HashMap<String, RewardsMarketEntry> =
        if cfg.allow_sponsored_rewards {
            std::collections::HashMap::new()
        } else {
            match api.get_current_rewards_markets_api(true).await {
                Ok(rows) => rows
                    .into_iter()
                    .filter(|row| {
                        row.sponsored_reward_share_at_least(cfg.sponsored_reward_min_share)
                    })
                    .filter_map(|row| {
                        let key = row.condition_id.trim().to_ascii_lowercase();
                        (!key.is_empty()).then_some((key, row))
                    })
                    .collect(),
                Err(err) => {
                    report.sponsored_reward_filter_failed = true;
                    log_event(
                        "mm_sport_sponsored_reward_filter_refresh_failed",
                        json!({
                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                            "allow_sponsored_rewards": cfg.allow_sponsored_rewards,
                            "sponsored_reward_min_share": cfg.sponsored_reward_min_share,
                            "error": err.to_string()
                        }),
                    );
                    return Ok((Vec::new(), report));
                }
            }
        };
    report.sponsored_reward_condition_ids =
        sponsored_reward_rows_by_condition.keys().cloned().collect();
    let rewards_rows = match api
        .get_rewards_markets_api_with_report(rewards_page_budget, None, None, true)
        .await
    {
        Ok((rows, fetch_report)) => {
            report.rewards_api_skipped_pages = fetch_report.skipped_page_count;
            report.rewards_api_partial_due_to_error = fetch_report.partial_due_to_error;
            report.rewards_api_attempts_exhausted = fetch_report.attempts_exhausted;
            rows
        }
        Err(primary_err) => {
            report.rewards_fallback_used = true;
            report.rewards_source = "polymarket_api_error".to_string();
            log_event(
                "mm_sport_rewards_api_fallback",
                json!({
                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                    "primary_error": primary_err.to_string(),
                    "fallback": if allow_clob_fallback { "clob_current_rewards" } else { "last_good_cache" }
                }),
            );
            if !allow_clob_fallback {
                return Ok((Vec::new(), report));
            }
            let mut rows_by_condition: std::collections::HashMap<String, RewardsMarketEntry> =
                std::collections::HashMap::new();
            for sponsored in [false, true] {
                match api.get_current_rewards_markets_api(sponsored).await {
                    Ok(rows) => {
                        for row in rows {
                            let key = row.condition_id.trim().to_ascii_lowercase();
                            if key.is_empty() {
                                continue;
                            }
                            let replace = rows_by_condition
                                .get(key.as_str())
                                .map(|existing| {
                                    row.total_daily_rate_hint() > existing.total_daily_rate_hint()
                                })
                                .unwrap_or(true);
                            if replace {
                                rows_by_condition.insert(key, row);
                            }
                        }
                    }
                    Err(err) => {
                        log_event(
                            "mm_sport_rewards_api_fallback_error",
                            json!({
                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                "fallback": "clob_current_rewards",
                                "sponsored": sponsored,
                                "error": err.to_string()
                            }),
                        );
                    }
                }
            }
            let mut rows = rows_by_condition.into_values().collect::<Vec<_>>();
            rows.sort_by(|a, b| {
                b.total_daily_rate_hint()
                    .total_cmp(&a.total_daily_rate_hint())
            });
            if rows.is_empty() {
                rows = api
                    .get_rewards_markets_gamma(500, rewards_page_budget)
                    .await?;
                report.rewards_source = "gamma_rewards".to_string();
                log_event(
                    "mm_sport_rewards_api_fallback",
                    json!({
                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                        "fallback": "gamma_rewards",
                        "rows": rows.len()
                    }),
                );
            } else {
                report.rewards_source = "clob_current_rewards".to_string();
                log_event(
                    "mm_sport_rewards_api_fallback",
                    json!({
                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                        "fallback": "clob_current_rewards",
                        "rows": rows.len()
                    }),
                );
            }
            rows
        }
    };
    report.rewards_rows = rewards_rows.len();
    report.detail_candidate_rows = rewards_rows.len().min(discovery_detail_cap);
    report.skipped_detail_cap = rewards_rows
        .len()
        .saturating_sub(report.detail_candidate_rows);
    let mut markets_by_condition: std::collections::HashMap<String, MmSportDiscoveredCandidate> =
        std::collections::HashMap::new();
    for row in rewards_rows.into_iter().take(discovery_detail_cap) {
        let reward_rate = row.reward_rate_hint();
        if !mm_sport_fresh_entry_reward_rate_allowed(reward_rate, cfg.min_reward_rate_per_day) {
            report.skipped_low_reward_rate = report.skipped_low_reward_rate.saturating_add(1);
            continue;
        }
        let condition_id = row.condition_id.trim();
        if condition_id.is_empty() {
            report.skipped_missing_tokens = report.skipped_missing_tokens.saturating_add(1);
            continue;
        }
        let condition_key = condition_id.to_ascii_lowercase();
        if let Some(sponsored_row) = sponsored_reward_rows_by_condition.get(condition_key.as_str())
        {
            report.skipped_sponsored_reward = report.skipped_sponsored_reward.saturating_add(1);
            log_event(
                "mm_sport_skip_sponsored_reward",
                json!({
                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                    "condition_id": condition_id,
                    "market_slug": row.market_slug,
                    "sponsored_daily_rate": sponsored_row.sponsored_daily_rate_hint(),
                    "total_daily_rate": sponsored_row.total_daily_rate_hint(),
                    "sponsored_reward_share": sponsored_row.sponsored_reward_share(),
                    "sponsored_reward_min_share": cfg.sponsored_reward_min_share
                }),
            );
            continue;
        }
        let mut reward_min_size_shares = row
            .rewards_min_size
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0);
        let mut reward_max_spread = row
            .rewards_max_spread
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0);
        let mut competition_raw =
            mm_sport_effective_competition_raw(row.market_competitiveness, None);

        let mut market_slug = row.market_slug.clone();
        let mut question = row.question.clone().unwrap_or_default();
        let mut tags: Vec<String> = Vec::new();
        let mut minimum_tick_size = 0.01_f64;
        let mut minimum_order_size_usd = 1.0_f64;
        let mut selected_via_gamma_fallback = false;
        let mut gamma_sports_market_type: Option<String> = None;
        let mut polymarket_sports_event_state: Option<SportsLiveSnapshot> = None;

        let (
            game_start_ts_ms,
            market_end_ts_ms,
            up_token_id,
            down_token_id,
            active,
            closed,
            accepting_orders,
        ) = match api.get_market_via_proxy_pool(condition_id).await {
            Ok(details) => {
                report.clob_detail_ok = report.clob_detail_ok.saturating_add(1);
                market_slug = details.market_slug.clone();
                question = details.question.clone();
                tags = details.tags.clone();
                let (up, down) = match mm_sport_extract_binary_token_ids(&details.tokens) {
                    Some(value) => value,
                    None => {
                        report.skipped_missing_tokens =
                            report.skipped_missing_tokens.saturating_add(1);
                        continue;
                    }
                };
                if let Some(value) = f64::try_from(details.rewards.min_size)
                    .ok()
                    .filter(|v| v.is_finite() && *v > 0.0)
                {
                    reward_min_size_shares = value;
                }
                if let Some(value) = f64::try_from(details.rewards.max_spread)
                    .ok()
                    .filter(|v| v.is_finite() && *v > 0.0)
                {
                    reward_max_spread = value;
                }
                minimum_tick_size = f64::try_from(details.minimum_tick_size)
                    .ok()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(0.01);
                minimum_order_size_usd = f64::try_from(details.minimum_order_size)
                    .ok()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(1.0);
                (
                    mm_sport_game_start_ts_ms_from_clob(&details).unwrap_or(0),
                    mm_sport_market_end_ts_ms_from_clob(&details).unwrap_or(0),
                    up,
                    down,
                    details.active,
                    details.closed,
                    details.accepting_orders,
                )
            }
            Err(e) => {
                report.clob_detail_error = report.clob_detail_error.saturating_add(1);
                let error_text = e.to_string();
                if mm_sport_error_looks_rate_limited(error_text.as_str()) {
                    report.clob_detail_rate_limited =
                        report.clob_detail_rate_limited.saturating_add(1);
                    if report.rate_limited_condition_ids.len() < 10
                        && !report
                            .rate_limited_condition_ids
                            .iter()
                            .any(|existing| existing.eq_ignore_ascii_case(condition_id))
                    {
                        report
                            .rate_limited_condition_ids
                            .push(condition_id.to_string());
                    }
                }

                match api.get_market_by_slug(row.market_slug.as_str()).await {
                    Ok(gamma_market) => {
                        report.gamma_fallback_ok = report.gamma_fallback_ok.saturating_add(1);
                        selected_via_gamma_fallback = true;
                        gamma_sports_market_type = gamma_market.sports_market_type.clone();
                        if cfg.polymarket_live_guard_enable {
                            polymarket_sports_event_state =
                                snapshot_from_gamma_market(&gamma_market, now_ms);
                        }
                        competition_raw = mm_sport_effective_competition_raw(
                            competition_raw,
                            gamma_market.competitive,
                        );
                        if !gamma_market.slug.trim().is_empty() {
                            market_slug = gamma_market.slug.trim().to_string();
                        }
                        if !gamma_market.question.trim().is_empty() {
                            question = gamma_market.question.trim().to_string();
                        }
                        let (up, down) =
                            match mm_sport_extract_binary_token_ids_from_gamma(&gamma_market) {
                                Some(value) => value,
                                None => {
                                    report.skipped_missing_tokens =
                                        report.skipped_missing_tokens.saturating_add(1);
                                    continue;
                                }
                            };
                        (
                            mm_sport_game_start_ts_ms_from_gamma(&gamma_market).unwrap_or(0),
                            mm_sport_market_end_ts_ms_from_gamma(&gamma_market).unwrap_or(0),
                            up,
                            down,
                            gamma_market.active,
                            gamma_market.closed,
                            gamma_market.active && !gamma_market.closed,
                        )
                    }
                    Err(_) => {
                        report.gamma_fallback_error = report.gamma_fallback_error.saturating_add(1);
                        continue;
                    }
                }
            }
        };

        if !active || closed || !accepting_orders {
            report.skipped_inactive_or_closed = report.skipped_inactive_or_closed.saturating_add(1);
            continue;
        }
        let is_sports_market = mm_sport_is_sports_market(
            tags.as_slice(),
            market_slug.as_str(),
            row.market_slug.as_str(),
            gamma_sports_market_type.as_deref(),
        );
        let effective_game_start_ts_ms = match mm_sport_effective_game_start_ts_ms_for_route(
            cfg,
            &mut report,
            is_sports_market,
            market_slug.as_str(),
            question.as_str(),
            game_start_ts_ms,
            now_ms,
        ) {
            Some(value) => value,
            None => continue,
        };
        if !is_sports_market && cfg.nonsport_end_exit_start_sec > 0 && market_end_ts_ms <= 0 {
            report.skipped_missing_end_time = report.skipped_missing_end_time.saturating_add(1);
            log_event(
                "mm_sport_skip_nonsport_missing_end_time",
                json!({
                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                    "condition_id": condition_id,
                    "market_slug": market_slug,
                    "nonsport_end_exit_start_sec": cfg.nonsport_end_exit_start_sec
                }),
            );
            continue;
        }
        if cfg.polymarket_live_guard_enable
            && is_sports_market
            && polymarket_sports_event_state.is_none()
        {
            let live_guard_lookup_slug = if market_slug.trim().is_empty() {
                row.market_slug.as_str()
            } else {
                market_slug.as_str()
            };
            if !live_guard_lookup_slug.trim().is_empty() {
                if let Ok(gamma_market) = api.get_market_by_slug(live_guard_lookup_slug).await {
                    if gamma_sports_market_type.is_none() {
                        gamma_sports_market_type = gamma_market.sports_market_type.clone();
                    }
                    competition_raw = mm_sport_effective_competition_raw(
                        competition_raw,
                        gamma_market.competitive,
                    );
                    polymarket_sports_event_state =
                        snapshot_from_gamma_market(&gamma_market, now_ms);
                }
            }
        }
        let mapped_filter_codes = mm_sport_filter_codes_for_market(
            tags.as_slice(),
            market_slug.as_str(),
            row.market_slug.as_str(),
            question.as_str(),
            gamma_sports_market_type.as_deref(),
        );
        if let Some(blocked_code) = mm_sport_first_blocked_filter_code(
            mapped_filter_codes.as_slice(),
            cfg.blocked_sport_league_codes.as_slice(),
        ) {
            report.skipped_blocked_sport_league =
                report.skipped_blocked_sport_league.saturating_add(1);
            log_event(
                "mm_sport_skip_blocked_sport_league",
                json!({
                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                    "condition_id": condition_id,
                    "market_slug": market_slug,
                    "blocked_code": blocked_code,
                    "mapped_codes": mapped_filter_codes,
                }),
            );
            continue;
        }
        if competition_raw.is_none() && !cfg.blocked_competition_levels.is_empty() {
            let competition_lookup_slug = if market_slug.trim().is_empty() {
                row.market_slug.as_str()
            } else {
                market_slug.as_str()
            };
            if !competition_lookup_slug.trim().is_empty() {
                if let Ok(gamma_market) = api.get_market_by_slug(competition_lookup_slug).await {
                    competition_raw = mm_sport_effective_competition_raw(
                        competition_raw,
                        gamma_market.competitive,
                    );
                }
            }
        }
        let competition_level = mm_sport_competition_level_from_raw(competition_raw);
        if cfg
            .blocked_competition_levels
            .iter()
            .any(|blocked| blocked.eq_ignore_ascii_case(competition_level))
        {
            report.skipped_blocked_competition_level =
                report.skipped_blocked_competition_level.saturating_add(1);
            log_event(
                "mm_sport_skip_blocked_competition_level",
                json!({
                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                    "condition_id": condition_id,
                    "market_slug": market_slug,
                    "competition_level": competition_level,
                    "competition_raw": competition_raw,
                }),
            );
            continue;
        }
        if let Some(keyword) = mm_sport_market_blacklist_keyword_hit(
            row.market_slug.as_str(),
            market_slug.as_str(),
            row.question.as_deref().unwrap_or_default(),
            question.as_str(),
            gamma_sports_market_type.as_deref(),
            cfg.market_blacklist_keywords.as_slice(),
        ) {
            log_event(
                "mm_sport_skip_blacklisted_market",
                json!({
                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                    "condition_id": condition_id,
                    "market_slug": market_slug,
                    "keyword": keyword,
                    "blacklist_size": cfg.market_blacklist_keywords.len()
                }),
            );
            continue;
        }
        if is_sports_market
            && !cfg.allowed_sport_league_codes.is_empty()
            && mm_sport_first_allowed_filter_code(
                mapped_filter_codes.as_slice(),
                cfg.allowed_sport_league_codes.as_slice(),
            )
            .is_none()
        {
            report.skipped_not_allowed_sport_league =
                report.skipped_not_allowed_sport_league.saturating_add(1);
            log_event(
                "mm_sport_skip_not_allowed_sport_league",
                json!({
                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                    "condition_id": condition_id,
                    "market_slug": market_slug,
                    "allowed_codes": cfg.allowed_sport_league_codes.as_slice(),
                    "mapped_codes": mapped_filter_codes,
                }),
            );
            continue;
        }
        if !cfg.market_allowlist_keywords.is_empty()
            && mm_sport_market_allowlist_keyword_hit(
                row.market_slug.as_str(),
                market_slug.as_str(),
                row.question.as_deref().unwrap_or_default(),
                question.as_str(),
                gamma_sports_market_type.as_deref(),
                cfg.market_allowlist_keywords.as_slice(),
            )
            .is_none()
        {
            report.skipped_not_allowlisted_market =
                report.skipped_not_allowlisted_market.saturating_add(1);
            log_event(
                "mm_sport_skip_not_allowlisted_market",
                json!({
                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                    "condition_id": condition_id,
                    "market_slug": market_slug,
                    "allowlist_size": cfg.market_allowlist_keywords.len()
                }),
            );
            continue;
        }
        if !mm_sport_fresh_entry_reward_metadata_allowed(
            cfg.require_reward_eligible,
            is_sports_market,
            reward_min_size_shares,
            reward_max_spread,
        ) {
            report.skipped_not_reward_eligible =
                report.skipped_not_reward_eligible.saturating_add(1);
            continue;
        }
        if mm_sport_reward_min_shares_cap_blocks_market(
            reward_min_size_shares,
            cfg.reward_min_shares_cap,
        ) {
            report.skipped_reward_min_shares_cap =
                report.skipped_reward_min_shares_cap.saturating_add(1);
            log_event(
                "mm_sport_skip_reward_min_shares_cap",
                json!({
                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                    "condition_id": condition_id,
                    "market_slug": market_slug,
                    "reward_min_size_shares": reward_min_size_shares,
                    "reward_min_shares_cap": cfg.reward_min_shares_cap,
                }),
            );
            continue;
        }
        let period_timestamp = u64::try_from((effective_game_start_ts_ms / 1_000).max(0))
            .ok()
            .unwrap_or(0);
        let candidate = MmSportDiscoveredCandidate {
            market: MmSportMarket {
                condition_id: condition_key,
                market_slug,
                is_sports_market,
                polymarket_sports_game_id: polymarket_sports_event_state
                    .as_ref()
                    .and_then(|snapshot| snapshot.game_id),
                polymarket_sports_event_slug: polymarket_sports_event_state
                    .as_ref()
                    .and_then(|snapshot| snapshot.event_slug.clone()),
                polymarket_sports_event_state,
                reward_rate_per_day: reward_rate,
                reward_min_size_shares,
                reward_max_spread,
                minimum_tick_size,
                minimum_order_size_usd,
                game_start_ts_ms: effective_game_start_ts_ms,
                market_end_ts_ms,
                period_timestamp,
                up_token_id,
                down_token_id,
            },
            is_sports_market,
            selected_via_gamma_fallback,
        };
        mm_sport_merge_discovered_candidate(&mut markets_by_condition, &mut report, candidate);
    }
    let mut discovered_candidates = markets_by_condition.into_values().collect::<Vec<_>>();
    discovered_candidates.sort_by(|a, b| {
        b.market
            .reward_rate_per_day
            .total_cmp(&a.market.reward_rate_per_day)
            .then_with(|| a.market.market_slug.cmp(&b.market.market_slug))
    });
    if cfg.max_markets > 0 && discovered_candidates.len() > cfg.max_markets {
        discovered_candidates.truncate(cfg.max_markets);
    }
    report.selected_markets = discovered_candidates.len();
    report.selected_sports = discovered_candidates
        .iter()
        .filter(|candidate| candidate.is_sports_market)
        .count();
    report.selected_nonsports = discovered_candidates
        .iter()
        .filter(|candidate| !candidate.is_sports_market)
        .count();
    report.selected_via_gamma_fallback = discovered_candidates
        .iter()
        .filter(|candidate| candidate.selected_via_gamma_fallback)
        .count();
    let markets = discovered_candidates
        .into_iter()
        .map(|candidate| candidate.market)
        .collect::<Vec<_>>();
    Ok((markets, report))
}

async fn mm_sport_refresh_holder_intel_for_market(
    market: &MmSportMarket,
    now_ms: i64,
    tracking_db: &TrackingDb,
    holder_snapshot_cache_by_condition: &mut std::collections::HashMap<
        String,
        mm_sport_holder_intel::MarketHolderSnapshot,
    >,
    holder_snapshot_retry_after_ms_by_condition: &mut std::collections::HashMap<String, i64>,
    wallet_profile_cache_by_key: &mut std::collections::HashMap<
        String,
        mm_sport_holder_intel::WalletSportProfile,
    >,
    wallet_profile_retry_after_ms_by_key: &mut std::collections::HashMap<String, i64>,
    holder_snapshot_refresh_budget: &mut usize,
    wallet_profile_refresh_budget: &mut usize,
) -> Option<mm_sport_holder_intel::MarketHolderSnapshot> {
    let condition_key = market.condition_id.trim().to_ascii_lowercase();
    if condition_key.is_empty() {
        return None;
    }
    let retry_after_ms = holder_snapshot_retry_after_ms_by_condition
        .get(condition_key.as_str())
        .copied()
        .unwrap_or(0);
    let snapshot_due = holder_snapshot_cache_by_condition
        .get(condition_key.as_str())
        .map(|snapshot| {
            now_ms.saturating_sub(snapshot.fetched_at_ms)
                >= mm_sport_holder_intel::HOLDER_SNAPSHOT_REFRESH_MS
        })
        .unwrap_or(true);
    if snapshot_due && now_ms >= retry_after_ms && *holder_snapshot_refresh_budget > 0 {
        *holder_snapshot_refresh_budget = holder_snapshot_refresh_budget.saturating_sub(1);
        match mm_sport_holder_intel::fetch_holder_snapshot_for_market(market, now_ms).await {
            Ok(Some(snapshot)) => {
                let up_coverage_pct = if snapshot.up_total_shares > 0.0 {
                    snapshot.up_selected_shares / snapshot.up_total_shares
                } else {
                    0.0
                };
                let down_coverage_pct = if snapshot.down_total_shares > 0.0 {
                    snapshot.down_selected_shares / snapshot.down_total_shares
                } else {
                    0.0
                };
                let snapshot_rows = snapshot
                    .entries
                    .iter()
                    .map(|entry| MmSportHolderSnapshotRecord {
                        condition_id: snapshot.condition_id.clone(),
                        market_slug: snapshot.market_slug.clone(),
                        sport_key: snapshot.sport_key.clone(),
                        token_id: entry.token_id.clone(),
                        wallet_address: entry.wallet_address.clone(),
                        display_name: entry.display_name.clone(),
                        outcome: Some(entry.outcome.clone()),
                        outcome_index: entry.outcome_index,
                        shares: entry.shares,
                        side_total_shares: if entry
                            .token_id
                            .eq_ignore_ascii_case(market.up_token_id.as_str())
                        {
                            snapshot.up_total_shares
                        } else {
                            snapshot.down_total_shares
                        },
                        side_selected_coverage_pct: if entry
                            .token_id
                            .eq_ignore_ascii_case(market.up_token_id.as_str())
                        {
                            up_coverage_pct
                        } else {
                            down_coverage_pct
                        },
                        holds_both_sides: entry.holds_both_sides,
                        snapshot_ts_ms: snapshot.fetched_at_ms,
                    })
                    .collect::<Vec<_>>();
                if let Err(err) = tracking_db.replace_mm_sport_holder_snapshot(
                    snapshot.condition_id.as_str(),
                    snapshot_rows.as_slice(),
                ) {
                    warn!(
                        "mm sport failed to persist holder snapshot condition_id={} err={}",
                        snapshot.condition_id, err
                    );
                }
                holder_snapshot_retry_after_ms_by_condition.remove(condition_key.as_str());
                holder_snapshot_cache_by_condition.insert(condition_key.clone(), snapshot.clone());
                log_event(
                    "mm_sport_holder_snapshot_refreshed",
                    json!({
                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                        "condition_id": snapshot.condition_id,
                        "market_slug": snapshot.market_slug,
                        "sport_key": snapshot.sport_key,
                        "selected_wallet_count": snapshot.entries.len(),
                        "up_total_shares": snapshot.up_total_shares,
                        "down_total_shares": snapshot.down_total_shares,
                        "up_selected_shares": snapshot.up_selected_shares,
                        "down_selected_shares": snapshot.down_selected_shares,
                        "up_selected_coverage_pct": up_coverage_pct,
                        "down_selected_coverage_pct": down_coverage_pct
                    }),
                );
            }
            Ok(None) => {
                holder_snapshot_retry_after_ms_by_condition.insert(
                    condition_key.clone(),
                    now_ms.saturating_add(mm_sport_holder_intel::HOLDER_SNAPSHOT_RETRY_MS),
                );
            }
            Err(err) => {
                holder_snapshot_retry_after_ms_by_condition.insert(
                    condition_key.clone(),
                    now_ms.saturating_add(mm_sport_holder_intel::HOLDER_SNAPSHOT_RETRY_MS),
                );
                log_event(
                    "mm_sport_holder_snapshot_refresh_failed",
                    json!({
                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                        "condition_id": market.condition_id,
                        "market_slug": market.market_slug,
                        "error": err.to_string()
                    }),
                );
            }
        }
    }

    let snapshot = holder_snapshot_cache_by_condition
        .get(condition_key.as_str())
        .cloned()?;
    if *wallet_profile_refresh_budget == 0 {
        return Some(snapshot);
    }

    let mut wallets_to_refresh = snapshot
        .entries
        .iter()
        .map(|entry| (entry.wallet_address.clone(), entry.shares))
        .collect::<Vec<_>>();
    wallets_to_refresh.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    wallets_to_refresh.dedup_by(|a, b| a.0.eq_ignore_ascii_case(b.0.as_str()));

    for (wallet_address, _) in wallets_to_refresh {
        if *wallet_profile_refresh_budget == 0 {
            break;
        }
        let profile_key = mm_sport_holder_intel::wallet_profile_cache_key(
            wallet_address.as_str(),
            snapshot.sport_key.as_str(),
        );
        let retry_after_ms = wallet_profile_retry_after_ms_by_key
            .get(profile_key.as_str())
            .copied()
            .unwrap_or(0);
        let profile_due = wallet_profile_cache_by_key
            .get(profile_key.as_str())
            .map(|profile| {
                now_ms.saturating_sub(profile.last_profiled_at_ms)
                    >= mm_sport_holder_intel::WALLET_PROFILE_REFRESH_MS
            })
            .unwrap_or(true);
        if !profile_due || now_ms < retry_after_ms {
            continue;
        }
        *wallet_profile_refresh_budget = wallet_profile_refresh_budget.saturating_sub(1);
        match mm_sport_holder_intel::fetch_wallet_profile(
            wallet_address.as_str(),
            snapshot.sport_key.as_str(),
            now_ms,
        )
        .await
        {
            Ok(Some(profile)) => {
                let detail_json = serde_json::to_string(&json!({
                    "label": profile.label,
                    "sample_count_7d": profile.sample_count_7d,
                    "sample_count_30d": profile.sample_count_30d,
                    "sports_market_count_7d": profile.sports_market_count_7d,
                    "sports_market_count_30d": profile.sports_market_count_30d
                }))
                .ok();
                if let Err(err) =
                    tracking_db.upsert_mm_sport_wallet_profile(&MmSportWalletProfileRecord {
                        wallet_address: profile.wallet_address.clone(),
                        sport_key: profile.sport_key.clone(),
                        label: profile.label.clone(),
                        sample_count_7d: profile.sample_count_7d as i64,
                        sample_count_30d: profile.sample_count_30d as i64,
                        sports_market_count_7d: profile.sports_market_count_7d as i64,
                        sports_market_count_30d: profile.sports_market_count_30d as i64,
                        buy_count_7d: profile.buy_count_7d as i64,
                        sell_count_7d: profile.sell_count_7d as i64,
                        buy_count_30d: profile.buy_count_30d as i64,
                        sell_count_30d: profile.sell_count_30d as i64,
                        hold_to_settle_rate: profile.hold_to_settle_rate,
                        pre_halt_sell_rate: profile.pre_halt_sell_rate,
                        exit_window_sell_rate: profile.exit_window_sell_rate,
                        same_event_both_sides_rate: profile.same_event_both_sides_rate,
                        confidence: profile.confidence,
                        last_profiled_at_ms: profile.last_profiled_at_ms,
                        detail_json,
                    })
                {
                    warn!(
                        "mm sport failed to persist wallet profile wallet={} sport={} err={}",
                        profile.wallet_address, profile.sport_key, err
                    );
                }
                wallet_profile_retry_after_ms_by_key.remove(profile_key.as_str());
                wallet_profile_cache_by_key.insert(profile_key.clone(), profile.clone());
                log_event(
                    "mm_sport_wallet_profile_refreshed",
                    json!({
                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                        "wallet_address": profile.wallet_address,
                        "sport_key": profile.sport_key,
                        "label": profile.label,
                        "sample_count_7d": profile.sample_count_7d,
                        "sample_count_30d": profile.sample_count_30d,
                        "hold_to_settle_rate": profile.hold_to_settle_rate,
                        "pre_halt_sell_rate": profile.pre_halt_sell_rate,
                        "exit_window_sell_rate": profile.exit_window_sell_rate,
                        "same_event_both_sides_rate": profile.same_event_both_sides_rate,
                        "confidence": profile.confidence
                    }),
                );
            }
            Ok(None) => {
                wallet_profile_retry_after_ms_by_key.insert(
                    profile_key.clone(),
                    now_ms.saturating_add(mm_sport_holder_intel::WALLET_PROFILE_RETRY_MS),
                );
            }
            Err(err) => {
                wallet_profile_retry_after_ms_by_key.insert(
                    profile_key.clone(),
                    now_ms.saturating_add(mm_sport_holder_intel::WALLET_PROFILE_RETRY_MS),
                );
                log_event(
                    "mm_sport_wallet_profile_refresh_failed",
                    json!({
                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                        "wallet_address": wallet_address,
                        "sport_key": snapshot.sport_key,
                        "error": err.to_string()
                    }),
                );
            }
        }
    }

    Some(snapshot)
}

fn mm_sport_record_holder_market_risk(
    tracking_db: &TrackingDb,
    market_risk: &mm_sport_holder_intel::MarketRiskSnapshot,
    last_holder_risk_persist_ms_by_condition: &mut std::collections::HashMap<String, i64>,
    last_holder_risk_log_ms_by_condition: &mut std::collections::HashMap<String, i64>,
) {
    let condition_key = market_risk.condition_id.trim().to_ascii_lowercase();
    if condition_key.is_empty() {
        return;
    }
    let detail_json = serde_json::to_string(market_risk).ok();
    let should_persist = last_holder_risk_persist_ms_by_condition
        .get(condition_key.as_str())
        .map(|last| market_risk.computed_at_ms.saturating_sub(*last) >= 60_000)
        .unwrap_or(true);
    if should_persist {
        if let Err(err) = tracking_db.upsert_mm_sport_market_risk(&MmSportMarketRiskRecord {
            condition_id: market_risk.condition_id.clone(),
            market_slug: market_risk.market_slug.clone(),
            sport_key: market_risk.sport_key.clone(),
            computed_at_ms: market_risk.computed_at_ms,
            up_entry_band_depth_shares: market_risk.up.entry_band_depth_shares,
            down_entry_band_depth_shares: market_risk.down.entry_band_depth_shares,
            up_expected_pre_halt_shares: market_risk.up.expected_pre_halt_shares,
            down_expected_pre_halt_shares: market_risk.down.expected_pre_halt_shares,
            up_expected_exit_window_shares: market_risk.up.expected_exit_window_shares,
            down_expected_exit_window_shares: market_risk.down.expected_exit_window_shares,
            up_pre_halt_pressure: market_risk.up.pre_halt_pressure,
            down_pre_halt_pressure: market_risk.down.pre_halt_pressure,
            up_exit_window_crowding: market_risk.up.exit_window_crowding,
            down_exit_window_crowding: market_risk.down.exit_window_crowding,
            up_top3_share_pct: market_risk.up.top3_share_pct,
            down_top3_share_pct: market_risk.down.top3_share_pct,
            up_two_sided_share_pct: market_risk.up.two_sided_share_pct,
            down_two_sided_share_pct: market_risk.down.two_sided_share_pct,
            up_profiled_share_pct: market_risk.up.profiled_share_pct,
            down_profiled_share_pct: market_risk.down.profiled_share_pct,
            up_extra_entry_ticks: market_risk.up.extra_entry_ticks as i64,
            down_extra_entry_ticks: market_risk.down.extra_entry_ticks as i64,
            up_size_multiplier: market_risk.up.size_multiplier,
            down_size_multiplier: market_risk.down.size_multiplier,
            detail_json: detail_json.clone(),
        }) {
            warn!(
                "mm sport failed to persist holder market risk condition_id={} err={}",
                market_risk.condition_id, err
            );
        } else {
            last_holder_risk_persist_ms_by_condition
                .insert(condition_key.clone(), market_risk.computed_at_ms);
        }
    }

    let adjustment_active = market_risk.up.extra_entry_ticks > 0
        || market_risk.down.extra_entry_ticks > 0
        || market_risk.up.size_multiplier < 0.999
        || market_risk.down.size_multiplier < 0.999
        || market_risk.up.exit_window_crowding >= 0.5
        || market_risk.down.exit_window_crowding >= 0.5;
    let should_log = adjustment_active
        && last_holder_risk_log_ms_by_condition
            .get(condition_key.as_str())
            .map(|last| market_risk.computed_at_ms.saturating_sub(*last) >= 60_000)
            .unwrap_or(true);
    if should_log {
        last_holder_risk_log_ms_by_condition
            .insert(condition_key.clone(), market_risk.computed_at_ms);
        log_event(
            "mm_sport_market_risk_scored",
            json!({
                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                "condition_id": market_risk.condition_id,
                "market_slug": market_risk.market_slug,
                "sport_key": market_risk.sport_key,
                "up_pre_halt_pressure": market_risk.up.pre_halt_pressure,
                "down_pre_halt_pressure": market_risk.down.pre_halt_pressure,
                "up_exit_window_crowding": market_risk.up.exit_window_crowding,
                "down_exit_window_crowding": market_risk.down.exit_window_crowding,
                "up_extra_entry_ticks": market_risk.up.extra_entry_ticks,
                "down_extra_entry_ticks": market_risk.down.extra_entry_ticks,
                "up_size_multiplier": market_risk.up.size_multiplier,
                "down_size_multiplier": market_risk.down.size_multiplier,
                "up_top3_share_pct": market_risk.up.top3_share_pct,
                "down_top3_share_pct": market_risk.down.top3_share_pct,
                "up_two_sided_share_pct": market_risk.up.two_sided_share_pct,
                "down_two_sided_share_pct": market_risk.down.two_sided_share_pct,
                "up_profiled_share_pct": market_risk.up.profiled_share_pct,
                "down_profiled_share_pct": market_risk.down.profiled_share_pct
            }),
        );
    }
}

fn admin_api_enabled() -> bool {
    env_bool_named("EVPOLY_ADMIN_API_ENABLE", false)
}

fn admin_api_bind() -> String {
    env_nonempty_named("EVPOLY_ADMIN_API_BIND")
        .or_else(|| env_nonempty_named("EVPOLY_ADMIN_BIND"))
        .unwrap_or_else(|| "127.0.0.1:8787".to_string())
}

fn admin_api_token() -> Option<String> {
    std::env::var("EVPOLY_ADMIN_API_TOKEN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn warn_deprecated_admin_env() {
    let modern_bind = env_nonempty_named("EVPOLY_ADMIN_API_BIND");
    let legacy_bind = env_nonempty_named("EVPOLY_ADMIN_BIND");
    if let Some(legacy) = legacy_bind {
        if let Some(modern) = modern_bind {
            if modern != legacy {
                warn!(
                    "Both EVPOLY_ADMIN_API_BIND and deprecated EVPOLY_ADMIN_BIND are set ({} vs {}); using EVPOLY_ADMIN_API_BIND",
                    modern,
                    legacy
                );
            }
        } else {
            warn!("EVPOLY_ADMIN_BIND is deprecated; use EVPOLY_ADMIN_API_BIND instead");
        }
    }
    if admin_api_enabled() && admin_api_token().is_none() {
        warn!(
            "EVPOLY_ADMIN_API_ENABLE=true but EVPOLY_ADMIN_API_TOKEN is empty; admin API will not start"
        );
    }
}

fn startup_catchup_timeout_seconds() -> u64 {
    std::env::var("EVPOLY_STARTUP_CATCHUP_TIMEOUT_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(120)
        .clamp(10, 3_600)
}

#[derive(Debug, Clone, Deserialize, Default)]
struct AdminMergeSweepRequest {
    condition_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct AdminRedeemSweepRequest {
    condition_id: Option<String>,
    outcome_label: Option<String>,
}

fn nonempty_owned(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_admin_json_body<T>(raw_body: &str) -> Result<Option<T>>
where
    T: for<'de> serde::Deserialize<'de>,
{
    if raw_body.trim().is_empty() {
        return Ok(None);
    }
    let parsed = serde_json::from_str::<T>(raw_body)
        .with_context(|| "failed to parse JSON body for admin endpoint".to_string())?;
    Ok(Some(parsed))
}

async fn write_http_json_response(
    stream: &mut tokio::net::TcpStream,
    status_code: u16,
    status_text: &str,
    body: &Value,
) -> io::Result<()> {
    let payload = body.to_string();
    let response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status_code,
        status_text,
        payload.len(),
        payload
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

#[derive(Debug)]
struct ParsedAdminRequest {
    method: String,
    path: String,
    headers: std::collections::HashMap<String, String>,
    body: String,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|idx| idx + 4)
}

fn parse_content_length(headers_text: &str) -> usize {
    headers_text
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

async fn read_admin_http_request(
    stream: &mut tokio::net::TcpStream,
) -> io::Result<Option<ParsedAdminRequest>> {
    const MAX_REQUEST_BYTES: usize = 256 * 1024;
    const READ_TIMEOUT_SECS: u64 = 3;

    let mut raw = Vec::<u8>::with_capacity(8192);
    let mut chunk = vec![0_u8; 4096];
    let mut header_end = None::<usize>;
    let mut expected_body_len = 0usize;

    loop {
        let read = match timeout(
            Duration::from_secs(READ_TIMEOUT_SECS),
            stream.read(&mut chunk),
        )
        .await
        {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, "request_timeout")),
        };
        if read == 0 {
            if raw.is_empty() {
                return Ok(None);
            }
            break;
        }
        raw.extend_from_slice(&chunk[..read]);
        if raw.len() > MAX_REQUEST_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request_too_large",
            ));
        }

        if header_end.is_none() {
            if let Some(parsed_header_end) = find_header_end(raw.as_slice()) {
                header_end = Some(parsed_header_end);
                let headers_text = String::from_utf8_lossy(&raw[..parsed_header_end]);
                expected_body_len = parse_content_length(headers_text.as_ref());
                if expected_body_len > MAX_REQUEST_BYTES.saturating_sub(parsed_header_end) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "request_body_too_large",
                    ));
                }
            }
        }

        if let Some(parsed_header_end) = header_end {
            let current_body_len = raw.len().saturating_sub(parsed_header_end);
            if current_body_len >= expected_body_len {
                break;
            }
        }
    }

    let req_text = String::from_utf8_lossy(raw.as_slice());
    let (request_head, request_body) = req_text
        .split_once("\r\n\r\n")
        .map(|(head, body)| (head, body))
        .unwrap_or((req_text.as_ref(), ""));
    let mut lines = request_head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut req_parts = request_line.split_whitespace();
    let method = req_parts.next().unwrap_or_default().to_string();
    let path = req_parts.next().unwrap_or_default().to_string();
    let headers = lines
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            let (k, v) = line.split_once(':')?;
            Some((k.trim().to_ascii_lowercase(), v.trim().to_string()))
        })
        .collect::<std::collections::HashMap<_, _>>();

    Ok(Some(ParsedAdminRequest {
        method,
        path,
        headers,
        body: request_body.to_string(),
    }))
}

async fn handle_admin_api_connection(
    mut stream: tokio::net::TcpStream,
    bot_ctx: Arc<BotAdminContext>,
    api: Arc<PolymarketApi>,
    token: Option<String>,
) -> io::Result<()> {
    let parsed_req = match read_admin_http_request(&mut stream).await {
        Ok(Some(parsed)) => parsed,
        Ok(None) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
            return write_http_json_response(
                &mut stream,
                408,
                "Request Timeout",
                &json!({"ok": false, "error": "request_timeout"}),
            )
            .await
        }
        Err(e)
            if e.kind() == io::ErrorKind::InvalidData
                && matches!(
                    e.to_string().as_str(),
                    "request_too_large" | "request_body_too_large"
                ) =>
        {
            return write_http_json_response(
                &mut stream,
                413,
                "Payload Too Large",
                &json!({"ok": false, "error": e.to_string()}),
            )
            .await
        }
        Err(e) => return Err(e),
    };
    let method = parsed_req.method.as_str();
    let path = parsed_req.path.as_str();
    let headers = parsed_req.headers;
    let request_body = parsed_req.body.trim();

    if let Some(expected_token) = token {
        let provided = headers
            .get("x-evpoly-admin-token")
            .map(|v| v.trim())
            .unwrap_or_default();
        if !constant_time_eq(provided.as_bytes(), expected_token.as_bytes()) {
            return write_http_json_response(
                &mut stream,
                401,
                "Unauthorized",
                &json!({"ok": false, "error": "unauthorized"}),
            )
            .await;
        }
    }

    let (path_only, query_params) = if let Some((base, query)) = path.split_once('?') {
        let mut params = std::collections::HashMap::<String, String>::new();
        for part in query.split('&') {
            if let Some((k, v)) = part.split_once('=') {
                params.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
        (base, params)
    } else {
        (path, std::collections::HashMap::new())
    };
    let request_body = request_body.trim();

    if let Some(response) =
        bot_admin::try_handle_bot_request(method, path_only, &query_params, request_body, &bot_ctx)
            .await
    {
        return write_http_json_response(
            &mut stream,
            response.status_code,
            response.status_text,
            &response.body,
        )
        .await;
    }

    let trader = bot_ctx.trader.clone();

    match (method, path_only) {
        ("POST", "/admin/redemption/sweep") => {
            let parsed = parse_admin_json_body::<AdminRedeemSweepRequest>(request_body);
            let payload = match parsed {
                Ok(payload) => payload,
                Err(e) => {
                    return write_http_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": e.to_string()}),
                    )
                    .await;
                }
            };
            let condition_id = query_params
                .get("condition_id")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    payload
                        .as_ref()
                        .and_then(|req| nonempty_owned(req.condition_id.clone()))
                });
            if let Some(condition_id) = condition_id {
                let outcome_label = payload
                    .as_ref()
                    .and_then(|req| nonempty_owned(req.outcome_label.clone()))
                    .unwrap_or_else(|| "manual_condition_redeem".to_string());
                match api
                    .redeem_tokens_batch(&[RedeemConditionRequest {
                        condition_id: condition_id.clone(),
                        outcome_label: outcome_label.clone(),
                    }])
                    .await
                {
                    Ok(result) => {
                        let sync_error = trader
                            .sync_trades_with_portfolio()
                            .await
                            .err()
                            .map(|e| e.to_string());
                        log_event(
                            "admin_redeem_condition_submitted",
                            json!({
                                "condition_id": condition_id,
                                "outcome_label": outcome_label,
                                "success": result.success,
                                "tx_hash": result.transaction_hash,
                                "sync_error": sync_error
                            }),
                        );
                        write_http_json_response(
                            &mut stream,
                            200,
                            "OK",
                            &json!({
                                "ok": result.success,
                                "mode": "condition",
                                "condition_id": condition_id,
                                "outcome_label": outcome_label,
                                "result": result,
                                "sync_error": sync_error
                            }),
                        )
                        .await
                    }
                    Err(e) => {
                        log_event(
                            "admin_redeem_condition_failed",
                            json!({
                                "condition_id": condition_id,
                                "outcome_label": outcome_label,
                                "error": e.to_string()
                            }),
                        );
                        write_http_json_response(
                            &mut stream,
                            500,
                            "Internal Server Error",
                            &json!({"ok": false, "mode": "condition", "error": e.to_string()}),
                        )
                        .await
                    }
                }
            } else {
                let queued = trader.request_manual_redemption_sweep();
                let accepted = queued
                    .get("accepted")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if accepted {
                    let trader_for_manual = trader.clone();
                    tokio::spawn(async move {
                        if let Err(e) = trader_for_manual.run_manual_redemption_sweep_now().await {
                            log_event(
                                "admin_redemption_sweep_failed",
                                json!({
                                    "error": e.to_string()
                                }),
                            );
                            crate::log_println!("❌ Manual redemption sweep failed: {}", e);
                        }
                    });
                }
                log_event(
                    "admin_redemption_sweep_requested",
                    json!({
                        "queued": queued["queued"],
                        "accepted": queued["accepted"],
                        "instant_triggered": accepted
                    }),
                );
                write_http_json_response(
                    &mut stream,
                    202,
                    "Accepted",
                    &json!({
                        "ok": true,
                        "mode": "sweep",
                        "message": if accepted {
                            "manual redemption sweep queued and triggered immediately"
                        } else {
                            "manual redemption sweep already queued"
                        },
                        "result": queued
                    }),
                )
                .await
            }
        }
        ("GET", "/admin/redemption/status") => {
            let status = trader.redemption_sweep_status();
            write_http_json_response(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "status": status}),
            )
            .await
        }
        ("POST", "/admin/merge/sweep") => {
            let parsed = parse_admin_json_body::<AdminMergeSweepRequest>(request_body);
            let payload = match parsed {
                Ok(payload) => payload,
                Err(e) => {
                    return write_http_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": e.to_string()}),
                    )
                    .await;
                }
            };
            let condition_id = query_params
                .get("condition_id")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    payload
                        .as_ref()
                        .and_then(|req| nonempty_owned(req.condition_id.clone()))
                });
            if let Some(condition_id) = condition_id {
                match trader
                    .run_manual_merge_condition_now(condition_id.as_str())
                    .await
                {
                    Ok(result) => {
                        log_event(
                            "admin_merge_condition_requested",
                            json!({
                                "condition_id": condition_id
                            }),
                        );
                        write_http_json_response(
                            &mut stream,
                            200,
                            "OK",
                            &json!({"ok": true, "mode": "condition", "result": result}),
                        )
                        .await
                    }
                    Err(e) => {
                        log_event(
                            "admin_merge_condition_failed",
                            json!({
                                "condition_id": condition_id,
                                "error": e.to_string()
                            }),
                        );
                        write_http_json_response(
                            &mut stream,
                            500,
                            "Internal Server Error",
                            &json!({"ok": false, "mode": "condition", "error": e.to_string()}),
                        )
                        .await
                    }
                }
            } else {
                let queued = trader.request_manual_merge_sweep();
                let accepted = queued
                    .get("accepted")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if accepted {
                    let trader_for_manual = trader.clone();
                    tokio::spawn(async move {
                        if let Err(e) = trader_for_manual.run_manual_merge_sweep_now().await {
                            log_event(
                                "admin_merge_sweep_failed",
                                json!({
                                    "error": e.to_string()
                                }),
                            );
                            crate::log_println!("❌ Manual merge sweep failed: {}", e);
                        }
                    });
                }
                log_event(
                    "admin_merge_sweep_requested",
                    json!({
                        "queued": queued["queued"],
                        "accepted": queued["accepted"],
                        "instant_triggered": accepted
                    }),
                );
                write_http_json_response(
                    &mut stream,
                    202,
                    "Accepted",
                    &json!({
                        "ok": true,
                        "mode": "sweep",
                        "message": if accepted {
                            "manual merge sweep queued and triggered immediately"
                        } else {
                            "manual merge sweep already queued"
                        },
                        "result": queued
                    }),
                )
                .await
            }
        }
        ("GET", "/admin/merge/status") => {
            let status = trader.merge_sweep_status();
            write_http_json_response(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "status": status}),
            )
            .await
        }
        ("GET", "/admin/mm/status") => {
            let status = trader.mm_status(STRATEGY_ID_MM_SPORT_V1);
            write_http_json_response(&mut stream, 200, "OK", &status).await
        }
        ("GET", "/admin/mm/status/global") => {
            let status = trader.mm_status_global(STRATEGY_ID_MM_SPORT_V1);
            write_http_json_response(&mut stream, 200, "OK", &status).await
        }
        ("GET", "/admin/mm/attribution") => {
            let window = query_params
                .get("window")
                .map(|v| v.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "24h".to_string());
            let status = trader.mm_status(STRATEGY_ID_MM_SPORT_V1);
            let (rows_key, totals_key) = if window == "all" {
                ("attribution_all", "attribution_totals_all")
            } else {
                ("attribution_24h", "attribution_totals_24h")
            };
            write_http_json_response(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "window": if window == "all" { "all" } else { "24h" },
                    "rows": status.get(rows_key).cloned().unwrap_or_else(|| json!([])),
                    "totals": status.get(totals_key).cloned().unwrap_or_else(|| json!({})),
                    "cashflow_unattributed": if window == "all" {
                        status.get("cashflow_unattributed_all").cloned().unwrap_or_else(|| json!([]))
                    } else {
                        status.get("cashflow_unattributed_24h").cloned().unwrap_or_else(|| json!([]))
                    }
                }),
            )
            .await
        }
        ("POST", "/admin/mm/reconcile/inventory") => {
            let strategy_id = query_params
                .get("strategy_id")
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .unwrap_or(STRATEGY_ID_MM_SPORT_V1);
            let min_drift_shares = query_params
                .get("min_drift_shares")
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0);
            let limit = query_params
                .get("limit")
                .and_then(|v| v.trim().parse::<usize>().ok())
                .filter(|v| *v > 0);
            match trader.reconcile_strategy_inventory_from_wallet_tables(
                strategy_id,
                min_drift_shares,
                limit,
            ) {
                Ok(result) => write_http_json_response(&mut stream, 200, "OK", &result).await,
                Err(e) => {
                    log_event(
                        "admin_mm_inventory_reconcile_failed",
                        json!({
                            "strategy_id": strategy_id,
                            "error": e.to_string(),
                            "min_drift_shares": min_drift_shares,
                            "limit": limit
                        }),
                    );
                    write_http_json_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        &json!({"ok": false, "error": e.to_string()}),
                    )
                    .await
                }
            }
        }
        ("POST", "/admin/mm/dust-sell") => {
            let max_notional_usd = query_params
                .get("max_notional_usd")
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0);
            let max_shares = query_params
                .get("max_shares")
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0);
            let scan_limit = query_params
                .get("scan_limit")
                .and_then(|v| v.trim().parse::<usize>().ok())
                .filter(|v| *v > 0);
            let max_orders = query_params
                .get("max_orders")
                .and_then(|v| v.trim().parse::<usize>().ok())
                .filter(|v| *v > 0);
            match trader
                .dust_sell_mm_inventory(max_notional_usd, max_shares, scan_limit, max_orders)
                .await
            {
                Ok(result) => write_http_json_response(&mut stream, 200, "OK", &result).await,
                Err(e) => {
                    log_event(
                        "admin_mm_dust_sell_failed",
                        json!({
                            "error": e.to_string(),
                            "max_notional_usd": max_notional_usd,
                            "max_shares": max_shares,
                            "scan_limit": scan_limit,
                            "max_orders": max_orders
                        }),
                    );
                    write_http_json_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        &json!({"ok": false, "error": e.to_string()}),
                    )
                    .await
                }
            }
        }
        ("POST", "/admin/orders/cancel-all") => match api.cancel_all_orders().await {
            Ok(resp) => {
                let canceled = resp.canceled.len();
                let not_canceled = resp.not_canceled.len();
                log_event(
                    "admin_orders_cancel_all",
                    json!({
                        "canceled_orders": canceled,
                        "not_canceled_orders": not_canceled,
                    }),
                );
                write_http_json_response(
                    &mut stream,
                    200,
                    "OK",
                    &json!({
                        "ok": true,
                        "canceled": resp.canceled,
                        "not_canceled": resp.not_canceled,
                        "canceled_orders": canceled,
                        "not_canceled_orders": not_canceled,
                    }),
                )
                .await
            }
            Err(e) => {
                log_event(
                    "admin_orders_cancel_all_failed",
                    json!({
                        "error": e.to_string()
                    }),
                );
                write_http_json_response(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    &json!({"ok": false, "error": e.to_string()}),
                )
                .await
            }
        },
        ("POST", "/admin/merge/condition") => {
            let condition_id = query_params
                .get("condition_id")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());
            let Some(condition_id) = condition_id else {
                return write_http_json_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": "missing_condition_id"}),
                )
                .await;
            };
            match trader
                .run_manual_merge_condition_now(condition_id.as_str())
                .await
            {
                Ok(result) => {
                    write_http_json_response(
                        &mut stream,
                        200,
                        "OK",
                        &json!({"ok": true, "result": result}),
                    )
                    .await
                }
                Err(e) => {
                    log_event(
                        "admin_merge_condition_failed",
                        json!({
                            "condition_id": condition_id,
                            "error": e.to_string()
                        }),
                    );
                    write_http_json_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        &json!({"ok": false, "error": e.to_string()}),
                    )
                    .await
                }
            }
        }
        _ => {
            write_http_json_response(
                &mut stream,
                404,
                "Not Found",
                &json!({"ok": false, "error": "not_found"}),
            )
            .await
        }
    }
}

async fn run_admin_api_server(
    bot_ctx: Arc<BotAdminContext>,
    api: Arc<PolymarketApi>,
) -> Result<()> {
    if !admin_api_enabled() {
        return Ok(());
    }
    let bind_addr = admin_api_bind();
    let socket_addr = bind_addr.parse::<SocketAddr>().with_context(|| {
        format!(
            "invalid EVPOLY_ADMIN_API_BIND value '{}' (expected host:port)",
            bind_addr
        )
    })?;
    let token = admin_api_token()
        .context("EVPOLY_ADMIN_API_ENABLE=true requires EVPOLY_ADMIN_API_TOKEN to be set")?;
    let listener = TcpListener::bind(socket_addr)
        .await
        .with_context(|| format!("failed to bind admin api on {}", bind_addr))?;
    crate::log_println!(
        "🛠️  Admin API listening on {} (token_required={})",
        bind_addr,
        true
    );
    loop {
        let (stream, peer) = listener.accept().await?;
        let bot_ctx_clone = bot_ctx.clone();
        let api_clone = api.clone();
        let token_clone = Some(token.clone());
        tokio::spawn(async move {
            if let Err(e) =
                handle_admin_api_connection(stream, bot_ctx_clone, api_clone, token_clone).await
            {
                warn!("Admin API connection error from {}: {}", peer, e);
            }
        });
    }
}

async fn build_equity_report(api: &PolymarketApi, config: &Config) -> Result<Value> {
    use futures_util::stream::{self, StreamExt};
    use tokio::time::{timeout, Duration};

    fn sanitize_quote_price(raw: Option<f64>) -> (Option<f64>, bool) {
        match raw {
            Some(v) if v.is_finite() && (0.0..=1.0).contains(&v) => (Some(v), false),
            Some(_) => (None, true),
            None => (None, false),
        }
    }

    // Collateral equity (best-effort; time-bound)
    let (usdc_bal, usdc_allow) =
        timeout(Duration::from_secs(15), api.check_usdc_balance_allowance())
            .await
            .context("usdc_balance_timeout")??;
    let usdc_bal_f =
        f64::try_from(usdc_bal / rust_decimal::Decimal::from(1_000_000u64)).unwrap_or(0.0);

    // Portfolio tokens: to avoid slow Gamma scans, derive token_ids from tracking.db
    // (pending orders + recent trade events), then query balances directly.
    let mut token_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut tracking_db_error: Option<String> = None;
    if let Ok(conn) = rusqlite::Connection::open("tracking.db") {
        let stmt = conn
            .prepare(
                "SELECT DISTINCT token_id FROM pending_orders \
                 WHERE token_id IS NOT NULL AND token_id != '' \
                   AND UPPER(status) IN ('OPEN','PENDING','PLACED')",
            )
            .ok();
        if let Some(mut stmt) = stmt {
            if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
                for r in rows.flatten() {
                    token_ids.insert(r);
                }
            }
        }

        let since_ms = chrono::Utc::now()
            .timestamp_millis()
            .saturating_sub(24 * 3600 * 1000);
        let stmt = conn
            .prepare("SELECT DISTINCT token_id FROM trade_events WHERE ts_ms >= ? AND token_id IS NOT NULL AND token_id != ''")
            .ok();
        if let Some(mut stmt) = stmt {
            if let Ok(rows) = stmt.query_map([since_ms], |row| row.get::<_, String>(0)) {
                for r in rows.flatten() {
                    token_ids.insert(r);
                }
            }
        }
    } else {
        tracking_db_error =
            Some("failed to open tracking.db for token universe derivation".to_string());
    }

    let mut positions = Vec::new();
    let mut mtm_bid_total = 0.0_f64;
    let mut mtm_ask_total = 0.0_f64;
    let equity_parallelism = std::env::var("EVPOLY_EQUITY_PARALLELISM")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(8)
        .clamp(1, 32);
    let mut invalid_bid_count = 0usize;
    let mut invalid_ask_count = 0usize;
    let mut crossed_book_count = 0usize;

    let mut valuation_stream = stream::iter(token_ids.into_iter().map(|token_id| async move {
        let bal = match timeout(Duration::from_secs(8), api.check_balance_only(&token_id)).await {
            Ok(Ok(v)) => v,
            _ => rust_decimal::Decimal::ZERO,
        };
        let shares = f64::try_from(bal / rust_decimal::Decimal::from(1_000_000u64)).unwrap_or(0.0);
        if shares <= 0.0 {
            return None;
        }

        let best = match timeout(Duration::from_secs(8), api.get_best_price(&token_id)).await {
            Ok(Ok(v)) => v,
            _ => None,
        };
        let raw_bid = best
            .as_ref()
            .and_then(|p| p.bid)
            .and_then(|d| f64::try_from(d).ok());
        let raw_ask = best
            .as_ref()
            .and_then(|p| p.ask)
            .and_then(|d| f64::try_from(d).ok());
        let (mut bid, invalid_bid) = sanitize_quote_price(raw_bid);
        let (mut ask, invalid_ask) = sanitize_quote_price(raw_ask);
        let mut crossed_book = false;
        if let (Some(b), Some(a)) = (bid, ask) {
            if b > a {
                // Resolve crossed book conservatively by re-ordering into [min, max].
                bid = Some(a.min(b));
                ask = Some(a.max(b));
                crossed_book = true;
            }
        }

        let mut anomalies = Vec::new();
        if invalid_bid {
            anomalies.push("invalid_bid");
        }
        if invalid_ask {
            anomalies.push("invalid_ask");
        }
        if crossed_book {
            anomalies.push("crossed_book");
        }

        let v_bid = bid.unwrap_or(0.0) * shares;
        let v_ask = ask.unwrap_or(0.0) * shares;
        Some((
            json!({
                "token_id": token_id,
                "shares": shares,
                "raw_bid": raw_bid,
                "raw_ask": raw_ask,
                "bid": bid,
                "ask": ask,
                "mtm_bid_usd": v_bid,
                "mtm_ask_usd": v_ask,
                "quote_anomalies": anomalies,
            }),
            v_bid,
            v_ask,
            invalid_bid,
            invalid_ask,
            crossed_book,
        ))
    }))
    .buffer_unordered(equity_parallelism);

    while let Some(result) = valuation_stream.next().await {
        let Some((position, v_bid, v_ask, invalid_bid, invalid_ask, crossed_book)) = result else {
            continue;
        };
        mtm_bid_total += v_bid;
        mtm_ask_total += v_ask;
        if invalid_bid {
            invalid_bid_count += 1;
        }
        if invalid_ask {
            invalid_ask_count += 1;
        }
        if crossed_book {
            crossed_book_count += 1;
        }
        positions.push(position);
    }

    Ok(json!({
        "equity": {
            "usdc_balance": usdc_bal_f,
            "usdc_allowance_raw": usdc_allow.to_string(),
            "mtm_bid_total": mtm_bid_total,
            "mtm_ask_total": mtm_ask_total,
            "total_bid": usdc_bal_f + mtm_bid_total,
            "total_ask": usdc_bal_f + mtm_ask_total,
            "note": "MTM uses orderbook best bid/ask for tokens with balance; totals are indicative.",
            "tracking_db_error": tracking_db_error,
            "quote_sanity": {
                "price_bounds": "[0.0, 1.0]",
                "invalid_bid_count": invalid_bid_count,
                "invalid_ask_count": invalid_ask_count,
                "crossed_book_count": crossed_book_count,
                "parallelism": equity_parallelism
            }
        },
        "positions": positions,
        "config": {
            "gamma_api_url": config.polymarket.gamma_api_url,
            "clob_api_url": config.polymarket.clob_api_url,
            "signature_type": config.polymarket.signature_type,
            "proxy_wallet_address": config.polymarket.proxy_wallet_address,
        }
    }))
}

#[tokio::main]
async fn main() -> Result<()> {
    // `--wallet-check`: read-only wallet readiness report (one JSON line on stdout, exit 0/2/1).
    // Runs before logging, history files or any trading init; places no orders, sends no tx.
    if wallet_check::requested(std::env::args()) {
        let (line, code) = wallet_check::run(std::env::args().collect()).await;
        println!("{}", line);
        let _ = io::stdout().flush();
        std::process::exit(code);
    }

    install_fatal_panic_hook();

    // Open log file in append mode
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open("history.toml")
        .context("Failed to open history.toml for logging")?;

    // Initialize shared history writer (single writer path across binary + library).
    polymarket_arbitrage_bot::init_history_file_with_path(log_file, "history.toml");

    // Create dual writer
    let dual_writer = DualWriter {
        stderr: io::stderr(),
    };

    // Initialize logger with dual writer
    env_logger::Builder::from_default_env()
        .filter_level(log::LevelFilter::Info)
        .target(env_logger::Target::Pipe(Box::new(dual_writer)))
        .init();
    warn_deprecated_admin_env();

    let args = Args::parse();
    let config = Config::load(&args.config)?;
    if let Err(e) = init_event_log("events.jsonl") {
        warn!("Failed to initialize events.jsonl stream: {}", e);
    }

    let is_simulation = args.is_simulation();
    eprintln!("🚀 Starting Polymarket Trend Trading Bot");
    eprintln!("📝 Logs are being saved to: history.toml");
    eprintln!(
        "Mode: {}",
        if is_simulation {
            "SIMULATION"
        } else {
            "PRODUCTION"
        }
    );
    if config.trading.enable_eth_trading {
        eprintln!("✅ Trading enabled for both BTC and ETH 15-minute markets");
    } else {
        eprintln!("✅ Trading enabled for BTC 15-minute markets only (ETH trading disabled)");
    }

    // Initialize API client
    let api = Arc::new(PolymarketApi::new(
        config.polymarket.gamma_api_url.clone(),
        config.polymarket.clob_api_url.clone(),
        config.polymarket.private_key.clone(),
        config.polymarket.proxy_wallet_address.clone(),
        config.polymarket.deposit_wallet_address.clone(),
        config.polymarket.funder_wallet_address.clone(),
        config.polymarket.signature_type,
    ));

    if args.equity {
        api.authenticate()
            .await
            .context("equity: authenticate failed")?;
        let report = build_equity_report(&api, &config).await?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }

    let startup_cancel_all_enabled = env_bool_named("EVPOLY_STARTUP_CANCEL_ALL_ORDERS", true);

    if !is_simulation {
        eprintln!("");
        eprintln!("═══════════════════════════════════════════════════════════");
        eprintln!("🔐 Authenticating with Polymarket CLOB API...");
        eprintln!("═══════════════════════════════════════════════════════════");

        api.authenticate()
            .await
            .context("production: authenticate failed, refusing to continue")?;
        eprintln!("✅ Authentication successful!");
        eprintln!("   Using private key and API credentials for signing");
        eprintln!("═══════════════════════════════════════════════════════════");
        // Wallet setup: sends missing trading approvals once (EVPOLY_AUTO_APPROVE, default on),
        // else warns (wallet_setup_incomplete). Never stops the bot.
        let api_for_wallet_setup_check = api.clone();
        tokio::spawn(async move {
            api_for_wallet_setup_check
                .ensure_wallet_setup_at_startup()
                .await;
        });
        if startup_cancel_all_enabled {
            eprintln!("🧹 Clearing orphaned open orders from previous sessions...");
            match api.cancel_all_orders().await {
                Ok(resp) => {
                    eprintln!(
                        "✅ Startup cleanup complete: canceled {} open order(s)",
                        resp.canceled.len()
                    );
                }
                Err(e) => {
                    warn!("Failed to run startup cancel_all_orders: {}", e);
                }
            }
        } else {
            eprintln!(
                "Startup cancel_all_orders skipped (enabled={})",
                startup_cancel_all_enabled
            );
        }
    } else {
        eprintln!("💡 Simulation mode: Skipping authentication");
        eprintln!("");
    }

    let polymarket_ws_state = new_shared_polymarket_ws_state();
    let polymarket_ws_cfg = PolymarketWsConfig::default();
    if api.ws_enabled() && !is_simulation {
        api.attach_ws_state(polymarket_ws_state.clone()).await;
        let _polymarket_ws_task = polymarket_ws::spawn_polymarket_ws_bridge(
            api.clone(),
            polymarket_ws_cfg.clone(),
            polymarket_ws_state.clone(),
        );
        eprintln!(
            "📡 Polymarket WSS bridge started (stale: market={}ms order={}ms, refresh={}s)",
            api.ws_market_stale_ms(),
            api.ws_order_stale_ms(),
            polymarket_ws_cfg.refresh_sec
        );
    } else if api.ws_enabled() {
        eprintln!("💡 Polymarket WSS bridge disabled in simulation mode");
    } else {
        eprintln!("💡 Polymarket WSS bridge disabled by EVPOLY_PM_WS_ENABLE=false");
    }

    if !is_simulation {
        let heartbeat_enabled = env_bool_named("EVPOLY_PM_HEARTBEAT_ENABLE", true);
        if heartbeat_enabled {
            let heartbeat_sec = std::env::var("EVPOLY_PM_HEARTBEAT_SEC")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(15)
                .clamp(5, 120);
            let api_for_heartbeat = api.clone();
            tokio::spawn(async move {
                let mut interval =
                    tokio::time::interval(tokio::time::Duration::from_secs(heartbeat_sec));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    if let Err(e) = api_for_heartbeat.heartbeat_closed_only_mode().await {
                        warn!("Polymarket heartbeat failed: {}", e);
                        log_event(
                            "pm_heartbeat_failed",
                            json!({
                                "error": e.to_string()
                            }),
                        );
                    }
                }
            });
            eprintln!("💓 Polymarket CLOB heartbeat enabled ({}s)", heartbeat_sec);
        } else {
            eprintln!("💓 Polymarket CLOB heartbeat disabled (EVPOLY_PM_HEARTBEAT_ENABLE=false)");
        }
    }

    let premarket_strategy_enabled = env_bool_named("EVPOLY_STRATEGY_PREMARKET_ENABLE", true);
    let evsnipe_strategy_enabled = env_bool_named("EVPOLY_STRATEGY_EVSNIPE_ENABLE", true);
    let mm_sport_strategy_enabled = env_bool_named("EVPOLY_STRATEGY_MM_SPORT_ENABLE", false);
    let core_strategy_enabled = premarket_strategy_enabled || evsnipe_strategy_enabled;
    let mm_strategy_enabled = mm_sport_strategy_enabled;
    let mm_only_mode = !core_strategy_enabled && mm_strategy_enabled;
    let core_monitor_runtime_enabled = premarket_strategy_enabled;

    if !is_simulation
        && core_monitor_runtime_enabled
        && env_bool_named("EVPOLY_MARKET_PREWARM_ENABLE", true)
    {
        let mut prewarm_symbols = vec!["BTC".to_string()];
        if config.trading.enable_eth_trading {
            prewarm_symbols.push("ETH".to_string());
        }
        if config.trading.enable_solana_trading {
            prewarm_symbols.push("SOL".to_string());
        }
        if config.trading.enable_xrp_trading {
            prewarm_symbols.push("XRP".to_string());
        }
        let prewarm_poll_sec = std::env::var("EVPOLY_MARKET_PREWARM_POLL_SEC")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(30)
            .clamp(5, 120);
        let prewarm_backoff_ms = std::env::var("EVPOLY_MARKET_PREWARM_BACKOFF_MS")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(10_000)
            .clamp(1_000, 120_000);
        let prewarm_symbols_log = prewarm_symbols.join(",");
        let api_for_prewarm = api.clone();
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(tokio::time::Duration::from_secs(prewarm_poll_sec));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut warmed_scopes: std::collections::HashSet<(String, Timeframe, u64)> =
                std::collections::HashSet::new();
            let mut discover_backoff_until_ms: std::collections::HashMap<
                (String, Timeframe, u64),
                i64,
            > = std::collections::HashMap::new();
            loop {
                interval.tick().await;
                let now_ms = chrono::Utc::now().timestamp_millis();
                let now_ts = now_ms.saturating_div(1_000).max(0) as u64;
                warmed_scopes.retain(|(_, timeframe, open_ts)| {
                    ((*open_ts as i64)
                        .saturating_add(timeframe.duration_seconds().saturating_mul(2)))
                        >= now_ts as i64
                });
                discover_backoff_until_ms.retain(|(_, timeframe, open_ts), until_ms| {
                    *until_ms > now_ms
                        && ((*open_ts as i64)
                            .saturating_add(timeframe.duration_seconds().saturating_mul(2)))
                            >= now_ts as i64
                });

                for symbol in prewarm_symbols.iter() {
                    for timeframe in Timeframe::all_with_h4() {
                        let horizon = market_prewarm_horizon_periods(timeframe);
                        for ahead in 0..=horizon {
                            let open_ts = timeframe_open_ts_for_ahead(now_ts, timeframe, ahead);
                            let scope_key = (symbol.clone(), timeframe, open_ts);
                            if warmed_scopes.contains(&scope_key) {
                                continue;
                            }
                            if discover_backoff_until_ms
                                .get(&scope_key)
                                .map(|until| *until > now_ms)
                                .unwrap_or(false)
                            {
                                continue;
                            }

                            let Some(discovered) = discover_market_for_timeframe_once(
                                api_for_prewarm.as_ref(),
                                timeframe,
                                open_ts,
                                symbol.as_str(),
                            )
                            .await
                            else {
                                discover_backoff_until_ms
                                    .insert(scope_key, now_ms.saturating_add(prewarm_backoff_ms));
                                continue;
                            };
                            if h1_market_period_mismatch_for_trade(
                                timeframe,
                                open_ts,
                                discovered.matched_open_ts,
                                discovered.market.slug.as_str(),
                            ) {
                                discover_backoff_until_ms
                                    .insert(scope_key, now_ms.saturating_add(prewarm_backoff_ms));
                                continue;
                            }
                            let Some(up_token_id) =
                                select_token_id_for_direction(&discovered.market, Direction::Up)
                            else {
                                discover_backoff_until_ms
                                    .insert(scope_key, now_ms.saturating_add(prewarm_backoff_ms));
                                continue;
                            };
                            let Some(down_token_id) =
                                select_token_id_for_direction(&discovered.market, Direction::Down)
                            else {
                                discover_backoff_until_ms
                                    .insert(scope_key, now_ms.saturating_add(prewarm_backoff_ms));
                                continue;
                            };

                            let up_result = api_for_prewarm
                                .prewarm_token_metadata(up_token_id.as_str())
                                .await;
                            let down_result = api_for_prewarm
                                .prewarm_token_metadata(down_token_id.as_str())
                                .await;
                            match (up_result, down_result) {
                                (Ok(up_cache_hit), Ok(down_cache_hit)) => {
                                    warmed_scopes.insert(scope_key.clone());
                                    log_event(
                                        "market_prewarm_scope_ready",
                                        json!({
                                            "symbol": symbol,
                                            "timeframe": timeframe.as_str(),
                                            "open_ts": open_ts,
                                            "matched_open_ts": discovered.matched_open_ts,
                                            "slug": discovered.matched_slug,
                                            "source": discovered.source,
                                            "up_token_id": up_token_id,
                                            "down_token_id": down_token_id,
                                            "up_cache_hit": up_cache_hit,
                                            "down_cache_hit": down_cache_hit
                                        }),
                                    );
                                }
                                (up_err, down_err) => {
                                    discover_backoff_until_ms.insert(
                                        scope_key,
                                        now_ms.saturating_add(prewarm_backoff_ms),
                                    );
                                    log_event(
                                        "market_prewarm_failed",
                                        json!({
                                            "symbol": symbol,
                                            "timeframe": timeframe.as_str(),
                                            "open_ts": open_ts,
                                            "up_token_id": up_token_id,
                                            "down_token_id": down_token_id,
                                            "up_error": up_err.err().map(|e| e.to_string()),
                                            "down_error": down_err.err().map(|e| e.to_string())
                                        }),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        });
        eprintln!(
            "🔥 Market prewarm enabled (symbols=[{}], poll={}s, horizons=5m+{} 15m+{} 1h+{} 4h+{})",
            prewarm_symbols_log,
            prewarm_poll_sec,
            market_prewarm_horizon_periods(Timeframe::M5),
            market_prewarm_horizon_periods(Timeframe::M15),
            market_prewarm_horizon_periods(Timeframe::H1),
            market_prewarm_horizon_periods(Timeframe::H4)
        );
    }

    let tracking_db =
        Arc::new(TrackingDb::new("tracking.db").context("failed to initialize tracking database")?);
    eprintln!("🗄️ Tracking DB initialized: tracking.db");
    let db_background_job_gate = Arc::new(tokio::sync::Mutex::new(()));
    let feature_snapshot_write_tx =
        spawn_strategy_feature_snapshot_writer(tracking_db.clone(), db_background_job_gate.clone());

    let trader = Trader::new(
        api.clone(),
        config.trading.clone(),
        is_simulation,
        Some(tracking_db.clone()),
    )?;
    let trader_arc = Arc::new(trader);
    // Start admin API immediately after DB/trader init so local workers can
    // reach the bot during startup bootstrap and reconciliation.
    let _bot_admin_ctx = Arc::new(BotAdminContext::new(
        Arc::new(config.clone()),
        api.clone(),
        trader_arc.clone(),
        is_simulation,
    ));
    let bot_admin_ctx_for_server = _bot_admin_ctx.clone();
    let api_admin_api = api.clone();
    tokio::spawn(async move {
        if let Err(e) = run_admin_api_server(bot_admin_ctx_for_server, api_admin_api).await {
            warn!("Admin API server stopped: {}", e);
        }
    });
    let startup_pending_reconcile_enable =
        env_bool_named("EVPOLY_STARTUP_PENDING_RECONCILE_ENABLE", true);
    if !is_simulation && startup_pending_reconcile_enable {
        let trader_for_startup_reconcile = trader_arc.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(
                tokio::time::Duration::from_secs(180),
                trader_for_startup_reconcile.reconcile_tracked_pending_orders_on_startup(),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!("Startup pending-order reconcile failed: {}", e);
                }
                Err(_) => {
                    warn!(
                        "Startup pending-order reconcile timed out after 180s; continuing runtime startup."
                    );
                }
            }
        });
    } else if !is_simulation {
        eprintln!(
            "⏭️ Startup pending-order reconcile skipped (EVPOLY_STARTUP_PENDING_RECONCILE_ENABLE=false)"
        );
    }
    let trader_clone = trader_arc.clone();
    // Startup runtime sequence:
    // 1) Start strategy infra.
    // 2) Discover markets and construct monitor/trader.
    // 3) Reconcile + restore position state.
    // 4) Launch recurring loops (closure checks, rollover, entry callback).
    let strategy_book = new_shared_strategy_book();
    let (premarket_tx, mut premarket_rx) = tokio::sync::mpsc::channel::<PremarketIntent>(128);
    let decider_cfg = StrategyDeciderConfig::default();
    let premarket_enabled = decider_cfg.enable_premarket;
    let premarket_timeframes = strategy_decider::premarket_enabled_timeframes();
    let premarket_assets = premarket_enabled_assets(
        config.trading.enable_eth_trading,
        config.trading.enable_solana_trading,
        config.trading.enable_xrp_trading,
    );
    let _strategy_scheduler = if premarket_enabled {
        Some(strategy_decider::spawn_pre_market_scheduler(
            decider_cfg,
            strategy_book.clone(),
            premarket_tx,
        ))
    } else {
        None
    };
    eprintln!(
        "🧭 Strategy scheduler started (premarket_enabled={})",
        premarket_enabled
    );
    if !premarket_enabled {
        eprintln!("🏁 Premarket strategy disabled (set EVPOLY_STRATEGY_PREMARKET_ENABLE=true)");
    } else {
        let asset_list = premarket_assets
            .iter()
            .map(|asset| asset.asset_symbol)
            .collect::<Vec<_>>()
            .join(",");
        eprintln!("🏁 Premarket assets: [{}]", asset_list);
    }
    let snapshot_backfill_hours = std::env::var("EVPOLY_SNAPSHOT_BACKFILL_HOURS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(48)
        .max(1);
    let snapshot_backfill_rows = std::env::var("EVPOLY_SNAPSHOT_BACKFILL_MAX_ROWS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(250_000)
        .max(1_000);
    let reporting_scope = TrackingDb::reporting_scope_from_env();
    eprintln!(
        "📐 Tracking reporting policy: fill_metric=ENTRY_FILL scope=cutover include_legacy_default={} cutover_ts_ms={}",
        reporting_scope.include_legacy_default,
        reporting_scope
            .from_ts_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".to_string())
    );
    log_event(
        "bot_start",
        json!({
            "simulation_mode": is_simulation,
            "tracking_db": "tracking.db",
            "event_stream": "events.jsonl"
        }),
    );

    // Get core crypto market data when core strategies are enabled.
    // MM-only mode skips this startup discovery by design.
    let (eth_market_data, btc_market_data, solana_market_data, xrp_market_data) = if mm_only_mode {
        eprintln!("⏭️ Skipping core market discovery (MM-only mode: no premarket/evsnipe)");
        log_event(
            "core_discovery_skipped_mm_only",
            json!({
                "simulation_mode": is_simulation,
                "premarket_enabled": env_bool_named("EVPOLY_STRATEGY_PREMARKET_ENABLE", true),
                "evsnipe_enabled": env_bool_named("EVPOLY_STRATEGY_EVSNIPE_ENABLE", true),
                "mm_sport_enabled": env_bool_named("EVPOLY_STRATEGY_MM_SPORT_ENABLE", false)
            }),
        );
        (
            eth_disabled_fallback_market(),
            btc_disabled_fallback_market(),
            solana_disabled_fallback_market(),
            xrp_disabled_fallback_market(),
        )
    } else {
        eprintln!("🔍 Discovering markets (BTC required; ETH/SOL/XRP optional by config)...");
        get_or_discover_markets(&api, &config).await?
    };

    let tracking_db_for_startup_maintenance = tracking_db.clone();
    tokio::spawn(async move {
        match tracking_db_for_startup_maintenance
            .backfill_strategy_feature_snapshots_from_trade_events(
                snapshot_backfill_hours,
                snapshot_backfill_rows,
            ) {
            Ok(rows) => {
                if rows > 0 {
                    eprintln!(
                        "🧱 Snapshot backfill applied: {} trade-event rows ({}h)",
                        rows, snapshot_backfill_hours
                    );
                }
            }
            Err(e) => warn!("Strategy snapshot backfill failed: {}", e),
        }
        match tracking_db_for_startup_maintenance.prune_stale_replay_transition_rejections() {
            Ok(rows) => {
                if rows > 0 {
                    eprintln!(
                        "🧽 Pruned stale snapshot transition rejections: {} rows",
                        rows
                    );
                }
            }
            Err(e) => warn!("Transition rejection prune failed: {}", e),
        }
        match tracking_db_for_startup_maintenance
            .backfill_missing_entry_fill_events(snapshot_backfill_hours, snapshot_backfill_rows)
        {
            Ok(rows) => {
                if rows > 0 {
                    eprintln!(
                        "🩹 Missing ENTRY_FILL backfill applied: {} rows ({}h)",
                        rows, snapshot_backfill_hours
                    );
                }
            }
            Err(e) => warn!("ENTRY_FILL backfill failed: {}", e),
        }
        match tracking_db_for_startup_maintenance
            .reconcile_market_close_exit_pnl_from_settlements(snapshot_backfill_hours)
        {
            Ok(rows) => {
                if rows > 0 {
                    eprintln!(
                        "📊 Market-close EXIT PnL reconciled from settlements: {} rows ({}h)",
                        rows, snapshot_backfill_hours
                    );
                }
            }
            Err(e) => warn!("Market-close EXIT settlement reconciliation failed: {}", e),
        }
    });

    let db_maintenance_cfg = TrackingDb::maintenance_config_from_env();
    if db_maintenance_cfg.enable {
        let tracking_db_for_maintenance = tracking_db.clone();
        let db_background_job_gate_for_maintenance = db_background_job_gate.clone();
        tokio::spawn(async move {
            let runtime_started = Instant::now();
            loop {
                sleep_db_background_interval(db_maintenance_cfg.interval_sec).await;
                if let Some(skip_reason) = db_background_work_skip_reason(
                    tracking_db_for_maintenance.as_ref(),
                    db_maintenance_cfg.idle_p95_wait_ms,
                    db_maintenance_cfg.idle_min_samples,
                    db_maintenance_cfg.startup_grace_sec,
                    runtime_started,
                ) {
                    let sizes = tracking_db_for_maintenance.database_file_sizes();
                    let snapshot = db_lock_contention_snapshot();
                    log_event(
                        "db_maintenance_skipped",
                        json!({
                            "skip_reason": skip_reason,
                            "sample_count": snapshot.sample_count,
                            "p95_wait_ms": snapshot.p95_wait_ms,
                            "db_bytes": sizes.db_bytes,
                            "wal_bytes": sizes.wal_bytes,
                            "shm_bytes": sizes.shm_bytes
                        }),
                    );
                    continue;
                }
                let Ok(_background_job_guard) = db_background_job_gate_for_maintenance
                    .clone()
                    .try_lock_owned()
                else {
                    log_event(
                        "db_maintenance_skipped",
                        json!({
                            "skip_reason": "background_db_job_busy"
                        }),
                    );
                    continue;
                };
                if let Some(skip_reason) = db_background_work_skip_reason(
                    tracking_db_for_maintenance.as_ref(),
                    db_maintenance_cfg.idle_p95_wait_ms,
                    db_maintenance_cfg.idle_min_samples,
                    db_maintenance_cfg.startup_grace_sec,
                    runtime_started,
                ) {
                    log_event(
                        "db_maintenance_skipped",
                        json!({
                            "skip_reason": skip_reason,
                            "source": "post_gate"
                        }),
                    );
                    continue;
                }

                let cfg = db_maintenance_cfg.clone();
                let max_runtime_ms = cfg.max_runtime_ms;
                let db = tracking_db_for_maintenance.clone();
                log_event(
                    "db_maintenance_started",
                    json!({
                        "interval_sec": cfg.interval_sec,
                        "optimize_enable": cfg.optimize_enable,
                        "checkpoint_enable": cfg.checkpoint_enable,
                        "checkpoint_truncate_enable": cfg.checkpoint_truncate_enable
                    }),
                );
                match timeout(
                    Duration::from_millis(max_runtime_ms),
                    tokio::task::spawn_blocking(move || db.run_light_maintenance(&cfg)),
                )
                .await
                {
                    Ok(Ok(Ok(report))) => {
                        log_event("db_maintenance_completed", json!(report));
                    }
                    Ok(Ok(Err(e))) => {
                        warn!("DB maintenance failed: {}", e);
                        log_event(
                            "db_maintenance_failed",
                            json!({
                                "error": e.to_string()
                            }),
                        );
                    }
                    Ok(Err(e)) => {
                        warn!("DB maintenance task failed: {}", e);
                        log_event(
                            "db_maintenance_failed",
                            json!({
                                "error": e.to_string(),
                                "source": "join"
                            }),
                        );
                    }
                    Err(_) => {
                        warn!("DB maintenance timed out after {}ms", max_runtime_ms);
                        log_event(
                            "db_maintenance_failed",
                            json!({
                                "error": "timeout",
                                "max_runtime_ms": max_runtime_ms
                            }),
                        );
                    }
                }
            }
        });
    }

    if env_bool_named("EVPOLY_PENDING_ORDER_PRUNE_ENABLE", true) {
        let pending_orders_prune_interval_sec =
            env_u64_named("EVPOLY_PENDING_ORDER_PRUNE_INTERVAL_SEC", 300).clamp(30, 86_400);
        let pending_orders_prune_ttl_minutes =
            env_i64_named("EVPOLY_PENDING_ORDER_PRUNE_TTL_MINUTES", 60).clamp(1, 10_080);
        let pending_orders_prune_batch_size =
            env_usize_named("EVPOLY_PENDING_ORDER_PRUNE_BATCH_SIZE", 50_000).clamp(100, 250_000);
        let pending_orders_prune_startup_max_rows =
            env_usize_named("EVPOLY_PENDING_ORDER_PRUNE_STARTUP_MAX_ROWS", 500_000)
                .clamp(pending_orders_prune_batch_size, 5_000_000);
        let pending_orders_prune_runtime_max_rows = env_usize_named(
            "EVPOLY_PENDING_ORDER_PRUNE_RUNTIME_MAX_ROWS",
            pending_orders_prune_batch_size,
        )
        .clamp(pending_orders_prune_batch_size, 1_000_000);
        let pending_orders_prune_guard_enable =
            env_bool_named("EVPOLY_PENDING_ORDER_PRUNE_GUARD_ENABLE", true);
        let pending_orders_prune_guard_cfg = TrackingDb::maintenance_config_from_env();

        let tracking_db_for_pending_prune = tracking_db.clone();
        let db_background_job_gate_for_pending_prune = db_background_job_gate.clone();
        tokio::spawn(async move {
            let runtime_started = Instant::now();
            let mut is_startup_prune = true;
            loop {
                sleep_db_background_interval(pending_orders_prune_interval_sec).await;
                if pending_orders_prune_guard_enable {
                    if let Some(skip_reason) = db_background_work_skip_reason(
                        tracking_db_for_pending_prune.as_ref(),
                        pending_orders_prune_guard_cfg.idle_p95_wait_ms,
                        pending_orders_prune_guard_cfg.idle_min_samples,
                        pending_orders_prune_guard_cfg.startup_grace_sec,
                        runtime_started,
                    ) {
                        let snapshot = db_lock_contention_snapshot();
                        log_event(
                            "pending_orders_prune_skipped",
                            json!({
                                "skip_reason": skip_reason,
                                "startup": is_startup_prune,
                                "sample_count": snapshot.sample_count,
                                "p95_wait_ms": snapshot.p95_wait_ms
                            }),
                        );
                        continue;
                    }
                }
                let Ok(_background_job_guard) = db_background_job_gate_for_pending_prune
                    .clone()
                    .try_lock_owned()
                else {
                    log_event(
                        "pending_orders_prune_skipped",
                        json!({
                            "skip_reason": "background_db_job_busy",
                            "startup": is_startup_prune
                        }),
                    );
                    continue;
                };
                let cutoff_ms = chrono::Utc::now()
                    .timestamp_millis()
                    .saturating_sub(pending_orders_prune_ttl_minutes.saturating_mul(60_000));
                let max_rows = if is_startup_prune {
                    pending_orders_prune_startup_max_rows
                } else {
                    pending_orders_prune_runtime_max_rows
                };
                let mut removed = 0_u64;
                let mut prune_error = None;
                while removed < max_rows as u64 {
                    if pending_orders_prune_guard_enable {
                        if let Some(skip_reason) = db_background_work_skip_reason(
                            tracking_db_for_pending_prune.as_ref(),
                            pending_orders_prune_guard_cfg.idle_p95_wait_ms,
                            pending_orders_prune_guard_cfg.idle_min_samples,
                            pending_orders_prune_guard_cfg.startup_grace_sec,
                            runtime_started,
                        ) {
                            log_event(
                                "pending_orders_prune_skipped",
                                json!({
                                    "skip_reason": skip_reason,
                                    "startup": is_startup_prune,
                                    "removed_rows_before_skip": removed,
                                    "source": "between_batches"
                                }),
                            );
                            break;
                        }
                    }
                    let remaining = max_rows.saturating_sub(removed as usize);
                    if remaining == 0 {
                        break;
                    }
                    let limit = pending_orders_prune_batch_size.min(remaining);
                    match tracking_db_for_pending_prune
                        .archive_and_prune_pending_orders(cutoff_ms, limit)
                    {
                        Ok(batch_removed) => {
                            removed = removed.saturating_add(batch_removed);
                            if batch_removed == 0 || batch_removed < limit as u64 {
                                break;
                            }
                        }
                        Err(e) => {
                            prune_error = Some(e);
                            break;
                        }
                    }
                }
                match prune_error {
                    None => {
                        if removed > 0 {
                            log_event(
                                "pending_orders_pruned",
                                json!({
                                    "removed_rows": removed,
                                    "cutoff_ms": cutoff_ms,
                                    "ttl_minutes": pending_orders_prune_ttl_minutes,
                                    "batch_size": pending_orders_prune_batch_size,
                                    "max_rows": max_rows,
                                    "interval_sec": pending_orders_prune_interval_sec,
                                    "startup": is_startup_prune
                                }),
                            );
                        }
                    }
                    Some(e) => warn!("pending_orders prune failed: {}", e),
                }
                is_startup_prune = false;
            }
        });
    }

    if !is_simulation
        && core_monitor_runtime_enabled
        && env_bool_named("EVPOLY_MARKET_PREWARM_ENABLE", true)
    {
        let mut current_tokens: Vec<(String, String)> = Vec::new();
        for (symbol, market) in [
            ("BTC", &btc_market_data),
            ("ETH", &eth_market_data),
            ("SOL", &solana_market_data),
            ("XRP", &xrp_market_data),
        ] {
            if let Some(token_id) = select_token_id_for_direction(market, Direction::Up)
                .filter(|v| !v.trim().is_empty())
            {
                current_tokens.push((symbol.to_string(), token_id));
            }
            if let Some(token_id) = select_token_id_for_direction(market, Direction::Down)
                .filter(|v| !v.trim().is_empty())
            {
                current_tokens.push((symbol.to_string(), token_id));
            }
        }
        for (symbol, token_id) in current_tokens {
            match api.prewarm_token_metadata(token_id.as_str()).await {
                Ok(cache_hit) => {
                    log_event(
                        "market_prewarm_current_ready",
                        json!({
                            "symbol": symbol,
                            "token_id": token_id,
                            "cache_hit": cache_hit
                        }),
                    );
                }
                Err(e) => {
                    warn!(
                        "Current-market metadata prewarm failed symbol={} token={} err={}",
                        symbol, token_id, e
                    );
                }
            }
        }
    }

    // DISABLED: Pre-approve all conditional tokens at startup using setApprovalForAll
    // Temporarily disabled - approval functions are disabled throughout the codebase
    // if !is_simulation {
    //     eprintln!("");
    //     eprintln!("═══════════════════════════════════════════════════════════");
    //     eprintln!("🔐 Pre-approving all conditional tokens for trading...");
    //     eprintln!("═══════════════════════════════════════════════════════════");
    //     match api.set_approval_for_all_clob().await {
    //         Ok(_) => {
    //             eprintln!("✅ Successfully approved all tokens via setApprovalForAll()");
    //             eprintln!("   Transaction confirmed - this will prevent allowance errors when selling tokens");
    //         }
    //         Err(e) => {
    //             warn!("⚠️  Failed to pre-approve tokens via setApprovalForAll: {}", e);
    //             warn!("   Attempting fallback: approving individual tokens...");
    //
    //             // Fallback: Approve individual tokens (ETH Up/Down, BTC Up/Down) with large allowance
    //             // This triggers SDK auto-approval by placing tiny test sell orders
    //             match api.approve_individual_tokens(&eth_market_data, &btc_market_data).await {
    //                 Ok(_) => {
    //                     eprintln!("✅ Successfully approved individual tokens with large allowance");
    //                     eprintln!("   This will prevent allowance errors when selling tokens");
    //                 }
    //                 Err(fallback_err) => {
    //                     warn!("⚠️  Failed to approve individual tokens: {}", fallback_err);
    //                     warn!("   The bot will continue, but you may encounter allowance errors when selling");
    //                     warn!("   The bot will attempt to approve tokens automatically when needed");
    //                 }
    //             }
    //         }
    //     }
    //     eprintln!("═══════════════════════════════════════════════════════════");
    //     eprintln!("");
    // }

    // Initialize components
    let monitor_arc = if core_monitor_runtime_enabled {
        Some(Arc::new(MarketMonitor::new(
            api.clone(),
            eth_market_data,
            btc_market_data,
            solana_market_data,
            xrp_market_data,
            config.trading.check_interval_ms,
            is_simulation,
        )?))
    } else {
        eprintln!("⏭️ Core market monitor skipped (no dependent strategies enabled)");
        log_event(
            "core_market_monitor_skipped",
            json!({
                "premarket_enabled": premarket_strategy_enabled,
                "evsnipe_enabled": evsnipe_strategy_enabled,
                "mm_sport_enabled": mm_sport_strategy_enabled
            }),
        );
        None
    };
    let tracking_db_for_premarket = tracking_db.clone();
    let feature_snapshot_tx_for_premarket = feature_snapshot_write_tx.clone();
    let tracking_db_for_entries = tracking_db.clone();
    let trader_for_premarket = trader_clone.clone();
    let api_for_premarket = api.clone();
    let arbiter = Arc::new(Arbiter::new(ArbiterConfig::from_env()));
    let arbiter_budget_ledger = Arc::new(StdMutex::new(ArbiterBudgetLedger::default()));
    let entry_submit_scope_count_cache: Arc<
        tokio::sync::Mutex<std::collections::HashMap<SubmitScopeCountKey, SubmitScopeCountEntry>>,
    > = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let idempotency_cfg = EntryIdempotencyConfig::from_env();
    let max_entries_per_tf_period = std::env::var("EVPOLY_MAX_ENTRIES_PER_TIMEFRAME_PERIOD")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(2)
        .max(1);
    let max_ladder_entries_per_period = std::env::var("EVPOLY_MAX_LADDER_ENTRIES_PER_PERIOD")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(max_entries_per_tf_period)
        .max(1);
    let env_usize_or = |key: &str, fallback: usize| {
        std::env::var(key)
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(fallback)
            .max(1)
    };
    let max_ladder_entries_per_period_btc = env_usize_or(
        "EVPOLY_MAX_LADDER_ENTRIES_PER_PERIOD_BTC",
        max_ladder_entries_per_period,
    );
    let max_ladder_entries_per_period_eth = env_usize_or(
        "EVPOLY_MAX_LADDER_ENTRIES_PER_PERIOD_ETH",
        max_ladder_entries_per_period,
    );
    let max_ladder_entries_per_period_sol = env_usize_or(
        "EVPOLY_MAX_LADDER_ENTRIES_PER_PERIOD_SOL",
        max_ladder_entries_per_period,
    );
    let max_ladder_entries_per_period_xrp = env_usize_or(
        "EVPOLY_MAX_LADDER_ENTRIES_PER_PERIOD_XRP",
        max_ladder_entries_per_period,
    );
    let premarket_active_cap_per_asset = env_usize_or(
        "EVPOLY_PREMARKET_ACTIVE_CAP_PER_ASSET",
        premarket_fixed_ladder_max_rungs().saturating_mul(2),
    );
    let premarket_submit_cap_per_token = premarket_submit_cap_per_token();
    let max_submits_per_token_period = std::env::var("EVPOLY_MAX_SUBMITS_PER_TOKEN_PERIOD")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(5)
        .max(1);
    let max_ladder_submits_per_token_period =
        std::env::var("EVPOLY_MAX_LADDER_SUBMITS_PER_TOKEN_PERIOD")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(max_submits_per_token_period)
            .max(1);
    let max_evsnipe_entries_per_tf_period =
        std::env::var("EVPOLY_MAX_EVSNIPE_ENTRIES_PER_TIMEFRAME_PERIOD")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(max_entries_per_tf_period.max(4))
            .max(1);
    let max_evsnipe_submits_per_token_period =
        std::env::var("EVPOLY_MAX_EVSNIPE_SUBMITS_PER_TOKEN_PERIOD")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(max_evsnipe_entries_per_tf_period)
            .max(1);
    let enqueue_dedupe_shards = std::env::var("EVPOLY_ENQUEUE_DEDUPE_SHARDS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(64)
        .max(1);
    let enqueue_dedupe = Arc::new(
        (0..enqueue_dedupe_shards)
            .map(|_| {
                tokio::sync::Mutex::new(EnqueueDedupe::new(
                    idempotency_cfg.enqueue_dedupe_cooldown_ms,
                ))
            })
            .collect::<Vec<_>>(),
    );
    let worker_idempotency_critical = Arc::new(tokio::sync::Mutex::new(WorkerIdempotency::new(
        idempotency_cfg.clone(),
    )));
    let worker_idempotency_normal = Arc::new(tokio::sync::Mutex::new(WorkerIdempotency::new(
        idempotency_cfg.clone(),
    )));
    let worker_idempotency_premarket = Arc::new(tokio::sync::Mutex::new(WorkerIdempotency::new(
        idempotency_cfg.clone(),
    )));
    let worker_idempotency_evsnipe = Arc::new(tokio::sync::Mutex::new(WorkerIdempotency::new(
        idempotency_cfg.clone(),
    )));
    let (_arbiter_exec_tx_normal, arbiter_exec_rx_normal) =
        tokio::sync::mpsc::channel::<ArbiterExecutionRequest>(256);
    let (_arbiter_exec_tx_critical, arbiter_exec_rx_critical) =
        tokio::sync::mpsc::channel::<ArbiterExecutionRequest>(256);
    let (arbiter_exec_tx_premarket, arbiter_exec_rx_premarket) =
        tokio::sync::mpsc::channel::<ArbiterExecutionRequest>(512);
    let (arbiter_exec_tx_evsnipe, arbiter_exec_rx_evsnipe) =
        tokio::sync::mpsc::channel::<ArbiterExecutionRequest>(256);
    let worker_count_normal = std::env::var("EVPOLY_ENTRY_WORKER_COUNT_NORMAL")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .or_else(|| {
            std::env::var("EVPOLY_ENTRY_WORKER_COUNT")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
        })
        .unwrap_or(4)
        .max(1);
    let worker_count_critical = std::env::var("EVPOLY_ENTRY_WORKER_COUNT_CRITICAL")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(2)
        .max(1);
    let worker_count_premarket = 4_usize;
    let worker_count_evsnipe = std::env::var("EVPOLY_ENTRY_WORKER_COUNT_EVSNIPE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(4)
        .max(1);
    let spawn_arbiter_workers = |pool_label: &'static str,
                                 mut arbiter_exec_rx: tokio::sync::mpsc::Receiver<
        ArbiterExecutionRequest,
    >,
                                 worker_count: usize,
                                 worker_idempotency_for_pool: Arc<
        tokio::sync::Mutex<WorkerIdempotency>,
    >| {
        let submit_scope_count_cache_for_pool = entry_submit_scope_count_cache.clone();
        let default_worker_queue_cap = std::env::var("EVPOLY_ENTRY_WORKER_QUEUE_CAP")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1024)
            .max(64);
        let worker_queue_cap = if pool_label == "premarket" {
            std::env::var("EVPOLY_ENTRY_WORKER_QUEUE_CAP_PREMARKET")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(default_worker_queue_cap.min(256))
                .max(16)
        } else {
            default_worker_queue_cap
        };
        let premarket_drop_if_full = if pool_label == "premarket" {
            std::env::var("EVPOLY_PREMARKET_DISPATCH_DROP_IF_FULL")
                .ok()
                .map(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
                .unwrap_or(false)
        } else {
            false
        };
        let premarket_scope_lane_enabled = if pool_label == "premarket" {
            std::env::var("EVPOLY_PREMARKET_SCOPE_LANE_ENABLE")
                .ok()
                .map(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
                .unwrap_or(true)
        } else {
            false
        };
        let default_submit_concurrency = std::env::var("EVPOLY_ENTRY_SUBMIT_CONCURRENCY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(worker_count.max(2))
            .max(1);
        let per_pool_submit_concurrency_env = format!(
            "EVPOLY_ENTRY_SUBMIT_CONCURRENCY_{}",
            pool_label.to_ascii_uppercase()
        );
        let submit_concurrency = std::env::var(per_pool_submit_concurrency_env.as_str())
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(default_submit_concurrency)
            .max(1);
        let submit_semaphore = Arc::new(tokio::sync::Semaphore::new(submit_concurrency));
        let mut worker_txs: Vec<tokio::sync::mpsc::Sender<ArbiterExecutionRequest>> =
            Vec::with_capacity(worker_count);
        for worker_index in 0..worker_count {
            let pool_label = pool_label;
            let (worker_tx, mut worker_rx) =
                tokio::sync::mpsc::channel::<ArbiterExecutionRequest>(worker_queue_cap);
            worker_txs.push(worker_tx);
            let trader_for_arbiter_exec = trader_clone.clone();
            let tracking_db_for_worker = tracking_db_for_entries.clone();
            let arbiter_budget_ledger_for_exec = arbiter_budget_ledger.clone();
            let worker_idempotency_for_exec = worker_idempotency_for_pool.clone();
            let submit_semaphore_for_worker = submit_semaphore.clone();
            let submit_scope_count_cache_for_worker = submit_scope_count_cache_for_pool.clone();
            tokio::spawn(async move {
                let local_submit_scope_count_cache: Arc<
                    StdMutex<std::collections::HashMap<SubmitScopeCountKey, SubmitScopeCountEntry>>,
                > = Arc::new(StdMutex::new(std::collections::HashMap::new()));
                while let Some(mut request) = worker_rx.recv().await {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    request.timing.worker_start_ts_ms = Some(now_ms);
                    let mut evsnipe_submit_outcome_guard = EvsnipeSubmitOutcomeGuard::new(
                        request.evsnipe_submit_outcome.clone(),
                        EvsnipeSubmitOutcome::Failed,
                    );
                    let mut arbiter_budget_guard = Some(ArbiterBudgetGuard::new(
                        arbiter_budget_ledger_for_exec.clone(),
                        request.request_id.clone(),
                    ));
                    if request.intent.strategy_id == STRATEGY_ID_PREMARKET_V1
                        && matches!(request.entry_mode, EntryExecutionMode::Ladder)
                    {
                        let open_ms = i64::try_from(request.opportunity.period_timestamp)
                            .unwrap_or(i64::MAX)
                            .saturating_mul(1000);
                        if now_ms >= open_ms {
                            log_event(
                                "premarket_late_guard_blocked",
                                json!({
                                    "request_id": request.request_id,
                                    "strategy_id": request.intent.strategy_id,
                                    "timeframe": request_timeframe_label(&request),
                                    "period_timestamp": request.opportunity.period_timestamp,
                                    "token_id": request.opportunity.token_id,
                                    "entry_mode": request.entry_mode.as_str(),
                                    "source": "arbiter_worker",
                                    "queue_lag_ms": now_ms.saturating_sub(open_ms),
                                    "worker_pool": pool_label
                                }),
                            );
                            continue;
                        }
                    }
                    let logical_key = logical_entry_key_from_request(&request);
                    let scope_key = logical_entry_scope_from_request(&request);
                    let rung_id = request_rung_id(&request);
                    let evsnipe_fast_submit_enabled = request.intent.strategy_id
                        == STRATEGY_ID_EVSNIPE_V1
                        && matches!(request.entry_mode, EntryExecutionMode::Evsnipe)
                        && request.evsnipe_intent.is_some();
                    let evsnipe_bypass_worker_caps = evsnipe_fast_submit_enabled
                        && env_bool_named("EVPOLY_EVSNIPE_BYPASS_GENERIC_WORKER_CAPS", true);
                    let evsnipe_bypass_submit_semaphore = evsnipe_fast_submit_enabled
                        && env_bool_named("EVPOLY_EVSNIPE_BYPASS_SUBMIT_SEMAPHORE", true);
                    let fastlane_strategy = evsnipe_bypass_worker_caps;
                    let fastlane_nonblocking_submit = evsnipe_fast_submit_enabled;
                    let bypass_submit_semaphore = evsnipe_bypass_submit_semaphore;
                    let begin = {
                        let gate_wait_started = Instant::now();
                        let mut gate = worker_idempotency_for_exec.lock().await;
                        let gate_wait_ms = i64::try_from(gate_wait_started.elapsed().as_millis())
                            .ok()
                            .unwrap_or(i64::MAX);
                        log_runtime_contention(
                            "worker_idempotency_lock",
                            gate_wait_ms,
                            json!({
                                "pool": pool_label,
                                "worker_index": worker_index,
                                "request_id": request.request_id,
                                "strategy_id": request.intent.strategy_id,
                                "timeframe": scope_key.timeframe.as_str()
                            }),
                        );
                        gate.begin(&logical_key, &scope_key, now_ms)
                    };
                    if !begin.execute {
                        let should_emit = if matches!(begin.reason, Some(WorkerDropReason::Backoff))
                        {
                            let mut gate = worker_idempotency_for_exec.lock().await;
                            gate.should_emit_warning(
                                &logical_key,
                                "allowance_backoff_active",
                                now_ms,
                            )
                        } else {
                            true
                        };
                        if should_emit {
                            log_event(
                                "entry_worker_drop_duplicate",
                                json!({
                                    "request_id": request.request_id,
                                    "logical_key": logical_key.as_compact_string(),
                                    "strategy_id": request.intent.strategy_id,
                                    "timeframe": scope_key.timeframe,
                                    "entry_mode": request.entry_mode.as_str(),
                                    "rung_id": rung_id,
                                    "period_timestamp": request.opportunity.period_timestamp,
                                    "token_id": request.opportunity.token_id,
                                    "reason": format!("{:?}", begin.reason),
                                    "retry_at_ms": begin.retry_at_ms,
                                    "worker_pool": pool_label
                                }),
                            );
                            debug!(
                                "Arbiter worker dropped duplicate request_id={} logical_key={} reason={:?}",
                                request.request_id,
                                logical_key.as_compact_string(),
                                begin.reason
                            );
                        }
                        continue;
                    }

                    let inflight_for_scope = {
                        let gate = worker_idempotency_for_exec.lock().await;
                        gate.in_flight_count_for_scope(&scope_key)
                    };
                    let inflight_others = inflight_for_scope.saturating_sub(1);
                    let request_asset_symbol =
                        token_family_for_token_type(&request.opportunity.token_type);
                    let active_count = if fastlane_strategy {
                        0
                    } else {
                        trader_for_arbiter_exec
                            .active_trade_count_for_timeframe(
                                request.opportunity.period_timestamp,
                                scope_key.timeframe.as_str(),
                                Some(request.entry_mode),
                                Some(request.intent.strategy_id.as_str()),
                                Some(request_asset_symbol),
                            )
                            .await
                    };
                    let effective_count = active_count.saturating_add(inflight_others);
                    let ladder_cap_for_asset = match request_asset_symbol {
                        "ETH" => max_ladder_entries_per_period_eth,
                        "SOL" => max_ladder_entries_per_period_sol,
                        "XRP" => max_ladder_entries_per_period_xrp,
                        _ => max_ladder_entries_per_period_btc,
                    };
                    let is_premarket_ladder = request.intent.strategy_id
                        == STRATEGY_ID_PREMARKET_V1
                        && matches!(request.entry_mode, EntryExecutionMode::Ladder);
                    let premarket_active_cap_base =
                        ladder_cap_for_asset.max(premarket_active_cap_per_asset);
                    let premarket_submit_cap_base =
                        max_ladder_submits_per_token_period.max(premarket_submit_cap_per_token);
                    let premarket_db_factor = if is_premarket_ladder && !fastlane_strategy {
                        db_contention_premarket_throttle_factor()
                    } else {
                        1.0
                    };
                    let premarket_active_cap_scaled = scale_cap_with_factor(
                        premarket_active_cap_base,
                        premarket_db_factor,
                        premarket_db_throttle_min_active_cap(),
                    );
                    let premarket_submit_cap_scaled = scale_cap_with_factor(
                        premarket_submit_cap_base,
                        premarket_db_factor,
                        premarket_db_throttle_min_submit_cap(),
                    );
                    if is_premarket_ladder && !fastlane_strategy {
                        maybe_log_premarket_db_throttle_event(
                            premarket_db_factor,
                            premarket_active_cap_base,
                            premarket_active_cap_scaled,
                            premarket_submit_cap_base,
                            premarket_submit_cap_scaled,
                        );
                    }
                    let cap_for_request = if request.intent.strategy_id == STRATEGY_ID_EVSNIPE_V1 {
                        max_evsnipe_entries_per_tf_period
                    } else if is_premarket_ladder {
                        premarket_active_cap_scaled
                    } else if matches!(request.entry_mode, EntryExecutionMode::Ladder) {
                        ladder_cap_for_asset
                    } else {
                        max_entries_per_tf_period
                    };
                    if !fastlane_strategy && effective_count >= cap_for_request {
                        {
                            let mut gate = worker_idempotency_for_exec.lock().await;
                            gate.finish_failure(
                                &logical_key,
                                &scope_key,
                                chrono::Utc::now().timestamp_millis(),
                                ExecutionErrorClass::Permanent,
                            );
                        }
                        warn!(
                            "Entry invariant blocked request_id={} tf={} period={} active={} inflight={} cap={}",
                            request.request_id,
                            scope_key.timeframe,
                            request.opportunity.period_timestamp,
                            active_count,
                            inflight_others,
                            cap_for_request
                        );
                        log_event(
                            "entry_invariant_blocked",
                            json!({
                                "request_id": request.request_id,
                                "logical_key": logical_key.as_compact_string(),
                                "strategy_id": request.intent.strategy_id,
                                "timeframe": scope_key.timeframe,
                                "asset_symbol": request_asset_symbol,
                                "entry_mode": request.entry_mode.as_str(),
                                "rung_id": rung_id,
                                "period_timestamp": request.opportunity.period_timestamp,
                                "token_id": request.opportunity.token_id,
                                "active_count": active_count,
                                "inflight_count": inflight_others,
                                "effective_count": effective_count,
                                "cap": cap_for_request,
                                "worker_pool": pool_label
                            }),
                        );
                        continue;
                    }

                    let submit_cap_for_request =
                        if request.intent.strategy_id == STRATEGY_ID_EVSNIPE_V1 {
                            max_evsnipe_submits_per_token_period
                        } else if is_premarket_ladder {
                            premarket_submit_cap_scaled
                        } else if matches!(request.entry_mode, EntryExecutionMode::Ladder) {
                            max_ladder_submits_per_token_period
                        } else {
                            max_submits_per_token_period
                        };
                    let submit_scope_key = submit_scope_key_from_request(&request);
                    let submit_scope_cache_ttl_ms = entry_submit_scope_cache_ttl_ms();
                    let submit_scope_count_enforced =
                        !fastlane_strategy && submit_cap_for_request != usize::MAX;
                    let historical_submit_count = if !submit_scope_count_enforced {
                        0
                    } else {
                        let cached_submit_count = {
                            if let Ok(cache) = local_submit_scope_count_cache.lock() {
                                cache.get(&submit_scope_key).and_then(|entry| {
                                    if now_ms.saturating_sub(entry.updated_ms)
                                        <= submit_scope_cache_ttl_ms
                                    {
                                        Some(entry.count)
                                    } else {
                                        None
                                    }
                                })
                            } else {
                                None
                            }
                        };
                        let cached_submit_count = if cached_submit_count.is_some() {
                            cached_submit_count
                        } else {
                            let global_cached = {
                                let cache = submit_scope_count_cache_for_worker.lock().await;
                                cache.get(&submit_scope_key).and_then(|entry| {
                                    if now_ms.saturating_sub(entry.updated_ms)
                                        <= submit_scope_cache_ttl_ms
                                    {
                                        Some(entry.count)
                                    } else {
                                        None
                                    }
                                })
                            };
                            global_cached
                        };
                        if let Some(cached_count) = cached_submit_count {
                            cached_count
                        } else {
                            let db_count = tracking_db_for_worker
                                .count_entry_submits_for_scope(
                                    request.intent.strategy_id.as_str(),
                                    scope_key.timeframe.as_str(),
                                    request.opportunity.period_timestamp,
                                    request.opportunity.token_id.as_str(),
                                    "BUY",
                                )
                                .unwrap_or(0) as usize;
                            let mut cache = submit_scope_count_cache_for_worker.lock().await;
                            let merged_count = cache
                                .get(&submit_scope_key)
                                .map(|entry| entry.count.max(db_count))
                                .unwrap_or(db_count);
                            cache.insert(
                                submit_scope_key.clone(),
                                SubmitScopeCountEntry {
                                    count: merged_count,
                                    updated_ms: now_ms,
                                },
                            );
                            if let Ok(mut local_cache) = local_submit_scope_count_cache.lock() {
                                local_cache.insert(
                                    submit_scope_key.clone(),
                                    SubmitScopeCountEntry {
                                        count: merged_count,
                                        updated_ms: now_ms,
                                    },
                                );
                                if local_cache.len() > 8_192 {
                                    let keep_after_ms = now_ms.saturating_sub(
                                        submit_scope_cache_ttl_ms.saturating_mul(4),
                                    );
                                    local_cache
                                        .retain(|_, entry| entry.updated_ms >= keep_after_ms);
                                }
                            }
                            merged_count
                        }
                    };
                    let effective_submit_count =
                        historical_submit_count.saturating_add(inflight_others);
                    if submit_scope_count_enforced
                        && effective_submit_count >= submit_cap_for_request
                    {
                        {
                            let mut gate = worker_idempotency_for_exec.lock().await;
                            gate.finish_failure(
                                &logical_key,
                                &scope_key,
                                chrono::Utc::now().timestamp_millis(),
                                ExecutionErrorClass::Permanent,
                            );
                        }
                        log_event(
                            "entry_submit_scope_cap_blocked",
                            json!({
                                "request_id": request.request_id,
                                "logical_key": logical_key.as_compact_string(),
                                "strategy_id": request.intent.strategy_id,
                                "timeframe": scope_key.timeframe,
                                "entry_mode": request.entry_mode.as_str(),
                                "rung_id": rung_id,
                                "period_timestamp": request.opportunity.period_timestamp,
                                "token_id": request.opportunity.token_id,
                                "historical_submit_count": historical_submit_count,
                                "inflight_count": inflight_others,
                                "effective_submit_count": effective_submit_count,
                                "submit_cap": submit_cap_for_request,
                                "worker_pool": pool_label
                            }),
                        );
                        continue;
                    }

                    let bid_price = request.opportunity.bid_price;
                    if bid_price <= 0.0 {
                        {
                            let mut gate = worker_idempotency_for_exec.lock().await;
                            gate.finish_failure(
                                &logical_key,
                                &scope_key,
                                chrono::Utc::now().timestamp_millis(),
                                ExecutionErrorClass::Permanent,
                            );
                        }
                        warn!(
                            "Arbiter approved invalid request_id={} with non-positive bid_price={}",
                            request.request_id, bid_price
                        );
                        continue;
                    }

                    let allocated_size_usd = request.intent.target_size_usd.max(0.0);
                    if allocated_size_usd <= 0.0 {
                        {
                            let mut gate = worker_idempotency_for_exec.lock().await;
                            gate.finish_failure(
                                &logical_key,
                                &scope_key,
                                chrono::Utc::now().timestamp_millis(),
                                ExecutionErrorClass::Permanent,
                            );
                        }
                        warn!(
                            "Arbiter-dispatched request has non-positive allocation request_id={} strategy_id={} allocated_usd={:.4}",
                            request.request_id,
                            request.intent.strategy_id,
                            allocated_size_usd
                        );
                        continue;
                    }

                    let units = allocated_size_usd / bid_price;
                    if units <= 0.0 {
                        {
                            let mut gate = worker_idempotency_for_exec.lock().await;
                            gate.finish_failure(
                                &logical_key,
                                &scope_key,
                                chrono::Utc::now().timestamp_millis(),
                                ExecutionErrorClass::Permanent,
                            );
                        }
                        warn!(
                            "Arbiter allocated non-positive size request_id={} allocated_usd={:.4} bid_price={:.4}",
                            request.request_id, allocated_size_usd, bid_price
                        );
                        continue;
                    }

                    let submit_semaphore_for_exec = submit_semaphore_for_worker.clone();
                    let trader_for_submit = trader_for_arbiter_exec.clone();
                    let worker_idempotency_for_submit = worker_idempotency_for_exec.clone();
                    let submit_scope_count_cache_for_submit =
                        submit_scope_count_cache_for_worker.clone();
                    let local_submit_scope_count_cache_for_submit =
                        local_submit_scope_count_cache.clone();
                    let submit_scope_key_for_submit = submit_scope_key.clone();
                    let logical_key_for_submit = logical_key.clone();
                    let scope_key_for_submit = scope_key.clone();
                    let rung_id_for_submit = rung_id.clone();
                    let pool_label_for_submit = pool_label;
                    let budget_guard_for_submit = arbiter_budget_guard
                        .take()
                        .expect("arbiter budget guard missing before submit spawn");
                    let submit_task = async move {
                        let _budget_guard = budget_guard_for_submit;
                        let _submit_permit = if bypass_submit_semaphore {
                            None
                        } else {
                            match submit_semaphore_for_exec.acquire_owned().await {
                                Ok(permit) => Some(permit),
                                Err(_) => {
                                    let mut gate = worker_idempotency_for_submit.lock().await;
                                    gate.finish_failure(
                                        &logical_key_for_submit,
                                        &scope_key_for_submit,
                                        chrono::Utc::now().timestamp_millis(),
                                        ExecutionErrorClass::Retryable,
                                    );
                                    drop(gate);
                                    let mut request = request;
                                    request.timing.worker_done_ts_ms =
                                        Some(chrono::Utc::now().timestamp_millis());
                                    log_arbiter_request_timing(
                                        &request,
                                        pool_label_for_submit,
                                        worker_index,
                                        "submit_semaphore_closed",
                                        Some("submit semaphore closed"),
                                    );
                                    return;
                                }
                            }
                        };

                        let now_submit = chrono::Utc::now();
                        let now_submit_ms = now_submit.timestamp_millis();
                        request.timing.submit_start_ts_ms = Some(now_submit_ms);
                        if weekend_policy::should_pause_new_entries_at(
                            request.intent.strategy_id.as_str(),
                            now_submit,
                        ) {
                            log_event(
                                "strategy_skip_weekend_pause",
                                json!({
                                    "request_id": request.request_id,
                                    "strategy_id": request.intent.strategy_id,
                                    "timeframe": request_timeframe_label(&request),
                                    "entry_mode": request.entry_mode.as_str(),
                                    "period_timestamp": request.opportunity.period_timestamp,
                                    "token_id": request.opportunity.token_id,
                                    "source": "submit_guard",
                                    "worker_pool": pool_label_for_submit,
                                    "policy": weekend_policy::weekend_policy_from_env().as_str()
                                }),
                            );
                            let mut gate = worker_idempotency_for_submit.lock().await;
                            gate.finish_failure(
                                &logical_key_for_submit,
                                &scope_key_for_submit,
                                chrono::Utc::now().timestamp_millis(),
                                ExecutionErrorClass::Permanent,
                            );
                            drop(gate);
                            request.timing.worker_done_ts_ms =
                                Some(chrono::Utc::now().timestamp_millis());
                            log_arbiter_request_timing(
                                &request,
                                pool_label_for_submit,
                                worker_index,
                                "weekend_pause_drop",
                                Some("weekend_pause_active"),
                            );
                            return;
                        }
                        let late_guard_ms = entry_submit_late_guard_ms();
                        let effective_late_guard_ms = late_guard_ms;
                        let premarket_late_block = request.intent.strategy_id
                            == STRATEGY_ID_PREMARKET_V1
                            && matches!(request.entry_mode, EntryExecutionMode::Ladder)
                            && now_submit_ms
                                >= i64::try_from(request.opportunity.period_timestamp)
                                    .unwrap_or(i64::MAX)
                                    .saturating_mul(1000);
                        let generic_late_block =
                            if let Some(close_ms) = request_period_close_ms(&request) {
                                now_submit_ms >= close_ms.saturating_sub(effective_late_guard_ms)
                            } else {
                                false
                            };
                        if premarket_late_block || generic_late_block {
                            let reason = if premarket_late_block {
                                "premarket_after_open"
                            } else {
                                "close_late_guard"
                            };
                            let close_ms = request_period_close_ms(&request).unwrap_or(0);
                            log_event(
                                "entry_submit_late_guard_blocked",
                                json!({
                                    "request_id": request.request_id,
                                    "strategy_id": request.intent.strategy_id,
                                    "timeframe": request_timeframe_label(&request),
                                    "entry_mode": request.entry_mode.as_str(),
                                    "period_timestamp": request.opportunity.period_timestamp,
                                    "token_id": request.opportunity.token_id,
                                    "reason": reason,
                                    "late_guard_ms": effective_late_guard_ms,
                                    "configured_late_guard_ms": late_guard_ms,
                                    "submit_ts_ms": now_submit_ms,
                                    "period_close_ts_ms": close_ms,
                                    "worker_pool": pool_label_for_submit
                                }),
                            );
                            let mut gate = worker_idempotency_for_submit.lock().await;
                            gate.finish_failure(
                                &logical_key_for_submit,
                                &scope_key_for_submit,
                                chrono::Utc::now().timestamp_millis(),
                                ExecutionErrorClass::Permanent,
                            );
                            drop(gate);
                            request.timing.worker_done_ts_ms =
                                Some(chrono::Utc::now().timestamp_millis());
                            log_arbiter_request_timing(
                                &request,
                                pool_label_for_submit,
                                worker_index,
                                "late_guard_drop",
                                Some(reason),
                            );
                            return;
                        }

                        let submit_result = if request.intent.strategy_id == STRATEGY_ID_EVSNIPE_V1
                            && matches!(request.entry_mode, EntryExecutionMode::Evsnipe)
                            && request.evsnipe_intent.is_some()
                        {
                            trader_for_submit
                                .execute_evsnipe_buy_fast(
                                    &request.opportunity,
                                    request.evsnipe_intent.as_ref().expect("checked is_some"),
                                    request.source_timeframe.as_deref(),
                                    Some(request.request_id.as_str()),
                                )
                                .await
                        } else {
                            trader_for_submit
                                .execute_limit_buy_with_options(
                                    &request.opportunity,
                                    request.entry_mode,
                                    request.place_sell_orders,
                                    Some(units),
                                    request.source_timeframe.as_deref(),
                                    Some(request.intent.strategy_id.as_str()),
                                    Some(request.request_id.as_str()),
                                    request.limit_buy_options,
                                )
                                .await
                        };
                        if let Err(e) = submit_result {
                            let err_text = e.to_string();
                            let err_kind = classify_submit_error_kind(err_text.as_str());
                            let class = classify_entry_error(err_text.as_str());
                            let evsnipe_no_fill = request.intent.strategy_id
                                == STRATEGY_ID_EVSNIPE_V1
                                && matches!(request.entry_mode, EntryExecutionMode::Evsnipe)
                                && (err_kind == "no_match_fak_fok"
                                    || err_text
                                        .to_ascii_lowercase()
                                        .contains("evsnipe_fak_no_fill"));
                            if evsnipe_no_fill {
                                let mut gate = worker_idempotency_for_submit.lock().await;
                                gate.finish_without_cooldown(
                                    &logical_key_for_submit,
                                    &scope_key_for_submit,
                                );
                                drop(gate);
                                evsnipe_submit_outcome_guard.send(EvsnipeSubmitOutcome::NoFill);
                                log_event(
                                    "evsnipe_submit_no_fill",
                                    json!({
                                        "request_id": request.request_id,
                                        "logical_key": logical_key_for_submit.as_compact_string(),
                                        "strategy_id": request.intent.strategy_id,
                                        "timeframe": scope_key_for_submit.timeframe,
                                        "entry_mode": request.entry_mode.as_str(),
                                        "rung_id": rung_id_for_submit,
                                        "period_timestamp": request.opportunity.period_timestamp,
                                        "token_id": request.opportunity.token_id,
                                        "error": err_text,
                                        "worker_pool": pool_label_for_submit
                                    }),
                                );
                                request.timing.worker_done_ts_ms =
                                    Some(chrono::Utc::now().timestamp_millis());
                                log_arbiter_request_timing(
                                    &request,
                                    pool_label_for_submit,
                                    worker_index,
                                    "reject_no_match_fak_fok",
                                    Some("evsnipe_no_fill"),
                                );
                                return;
                            }
                            let cooldown_until_ms = {
                                let mut gate = worker_idempotency_for_submit.lock().await;
                                gate.finish_failure(
                                    &logical_key_for_submit,
                                    &scope_key_for_submit,
                                    chrono::Utc::now().timestamp_millis(),
                                    class,
                                )
                            };
                            if matches!(class, ExecutionErrorClass::BalanceAllowance) {
                                let should_emit = {
                                    let mut gate = worker_idempotency_for_submit.lock().await;
                                    gate.should_emit_warning(
                                        &logical_key_for_submit,
                                        "allowance_balance_submit_backoff",
                                        chrono::Utc::now().timestamp_millis(),
                                    )
                                };
                                if should_emit {
                                    log_event(
                                        "entry_allowance_backoff",
                                        json!({
                                            "request_id": request.request_id,
                                            "logical_key": logical_key_for_submit.as_compact_string(),
                                            "strategy_id": request.intent.strategy_id,
                                            "timeframe": scope_key_for_submit.timeframe,
                                            "entry_mode": request.entry_mode.as_str(),
                                            "rung_id": rung_id_for_submit,
                                            "period_timestamp": request.opportunity.period_timestamp,
                                            "token_id": request.opportunity.token_id,
                                            "cooldown_until_ms": cooldown_until_ms,
                                            "worker_pool": pool_label_for_submit
                                        }),
                                    );
                                }
                            } else if matches!(class, ExecutionErrorClass::ParameterInvalid) {
                                let should_emit = {
                                    let mut gate = worker_idempotency_for_submit.lock().await;
                                    gate.should_emit_warning(
                                        &logical_key_for_submit,
                                        "entry_parameter_invalid_backoff",
                                        chrono::Utc::now().timestamp_millis(),
                                    )
                                };
                                if should_emit {
                                    log_event(
                                        "entry_parameter_invalid_backoff",
                                        json!({
                                            "request_id": request.request_id,
                                            "logical_key": logical_key_for_submit.as_compact_string(),
                                            "strategy_id": request.intent.strategy_id,
                                            "timeframe": scope_key_for_submit.timeframe,
                                            "entry_mode": request.entry_mode.as_str(),
                                            "rung_id": rung_id_for_submit,
                                            "period_timestamp": request.opportunity.period_timestamp,
                                            "token_id": request.opportunity.token_id,
                                            "cooldown_until_ms": cooldown_until_ms,
                                            "error": err_text.clone(),
                                            "worker_pool": pool_label_for_submit
                                        }),
                                    );
                                }
                            } else if matches!(class, ExecutionErrorClass::MarketNotReady) {
                                let should_emit = {
                                    let mut gate = worker_idempotency_for_submit.lock().await;
                                    gate.should_emit_warning(
                                        &logical_key_for_submit,
                                        "entry_market_not_ready_backoff",
                                        chrono::Utc::now().timestamp_millis(),
                                    )
                                };
                                if should_emit {
                                    log_event(
                                        "entry_market_not_ready_backoff",
                                        json!({
                                            "request_id": request.request_id,
                                            "logical_key": logical_key_for_submit.as_compact_string(),
                                            "strategy_id": request.intent.strategy_id,
                                            "timeframe": scope_key_for_submit.timeframe,
                                            "entry_mode": request.entry_mode.as_str(),
                                            "rung_id": rung_id_for_submit,
                                            "period_timestamp": request.opportunity.period_timestamp,
                                            "token_id": request.opportunity.token_id,
                                            "cooldown_until_ms": cooldown_until_ms,
                                            "worker_pool": pool_label_for_submit
                                        }),
                                    );
                                }
                            }
                            if !matches!(class, ExecutionErrorClass::ParameterInvalid) {
                                warn!(
                                    "Arbiter execution failed request_id={} strategy_id={} period={} token={} err_kind={} err={}",
                                    request.request_id,
                                    request.intent.strategy_id,
                                    request.opportunity.period_timestamp,
                                    request.opportunity.token_id,
                                    err_kind,
                                    err_text
                                );
                            }
                            request.timing.worker_done_ts_ms =
                                Some(chrono::Utc::now().timestamp_millis());
                            log_arbiter_request_timing(
                                &request,
                                pool_label_for_submit,
                                worker_index,
                                submit_timing_status_for_error_kind(err_kind),
                                Some(err_text.as_str()),
                            );
                            return;
                        }
                        evsnipe_submit_outcome_guard.send(EvsnipeSubmitOutcome::Submitted);

                        let mut gate = worker_idempotency_for_submit.lock().await;
                        gate.finish_success(
                            &logical_key_for_submit,
                            &scope_key_for_submit,
                            chrono::Utc::now().timestamp_millis(),
                        );
                        drop(gate);
                        if submit_scope_count_enforced {
                            let now_ms = chrono::Utc::now().timestamp_millis();
                            let mut cache = submit_scope_count_cache_for_submit.lock().await;
                            let updated_count = cache
                                .get(&submit_scope_key_for_submit)
                                .map(|entry| entry.count.saturating_add(1))
                                .unwrap_or(1);
                            cache.insert(
                                submit_scope_key_for_submit.clone(),
                                SubmitScopeCountEntry {
                                    count: updated_count,
                                    updated_ms: now_ms,
                                },
                            );
                            if let Ok(mut local_cache) =
                                local_submit_scope_count_cache_for_submit.lock()
                            {
                                local_cache.insert(
                                    submit_scope_key_for_submit.clone(),
                                    SubmitScopeCountEntry {
                                        count: updated_count,
                                        updated_ms: now_ms,
                                    },
                                );
                            }
                        }
                        request.timing.worker_done_ts_ms =
                            Some(chrono::Utc::now().timestamp_millis());
                        log_arbiter_request_timing(
                            &request,
                            pool_label_for_submit,
                            worker_index,
                            "submit_ok",
                            None,
                        );
                    };
                    if fastlane_strategy && !fastlane_nonblocking_submit {
                        submit_task.await;
                    } else {
                        tokio::spawn(submit_task);
                    }
                }
                debug!(
                    "Arbiter worker exited cleanly pool={} worker_index={} (channel closed)",
                    pool_label, worker_index
                );
            });
        }
        let arbiter_for_dispatch = arbiter.clone();
        let arbiter_cfg_for_dispatch = arbiter.config().clone();
        let arbiter_budget_ledger_for_dispatch = arbiter_budget_ledger.clone();
        let arbiter_dispatch_batch_cap = std::env::var("EVPOLY_ARBITER_DISPATCH_BATCH_CAP")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(64)
            .clamp(1, 256);
        let premarket_scope_lane_queue_cap = if pool_label == "premarket" { 32 } else { 0 };
        let premarket_scope_lane_max = if pool_label == "premarket" { 48 } else { 0 };
        let premarket_scope_lane_idle_ms = if pool_label == "premarket" {
            std::env::var("EVPOLY_PREMARKET_SCOPE_LANE_IDLE_TTL_SEC")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(180)
                .saturating_mul(1_000)
                .max(1_000)
        } else {
            0
        };
        tokio::spawn(async move {
            if worker_txs.is_empty() {
                return;
            }
            let mut rr = 0_usize;
            let mut premarket_scope_lanes: std::collections::HashMap<
                String,
                (tokio::sync::mpsc::Sender<ArbiterExecutionRequest>, i64),
            > = std::collections::HashMap::new();
            let mut premarket_scope_lane_gc_next_ms = 0_i64;
            let mut dedupe_reject_summary: std::collections::HashMap<
                (String, String, String, String),
                (
                    i64,
                    u64,
                    std::collections::HashSet<String>,
                    std::collections::HashMap<String, u64>,
                ),
            > = std::collections::HashMap::new();
            while let Some(mut first_request) = arbiter_exec_rx.recv().await {
                let dequeue_now_ms = chrono::Utc::now().timestamp_millis();
                if first_request.timing.dequeue_ts_ms.is_none() {
                    first_request.timing.dequeue_ts_ms = Some(dequeue_now_ms);
                }
                let mut batch = vec![first_request];
                while batch.len() < arbiter_dispatch_batch_cap {
                    match arbiter_exec_rx.try_recv() {
                        Ok(mut next_request) => {
                            if next_request.timing.dequeue_ts_ms.is_none() {
                                next_request.timing.dequeue_ts_ms =
                                    Some(chrono::Utc::now().timestamp_millis());
                            }
                            batch.push(next_request);
                        }
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
                    }
                }

                let arbiter_results = arbiter_for_dispatch
                    .submit_intents(batch.iter().map(|request| request.intent.clone()).collect());
                if arbiter_results.len() != batch.len() {
                    log_event(
                        "arbiter_dispatch_result_mismatch",
                        json!({
                            "pool": pool_label,
                            "request_count": batch.len(),
                            "result_count": arbiter_results.len()
                        }),
                    );
                    break;
                }

                for (mut request, result) in batch.into_iter().zip(arbiter_results.into_iter()) {
                    if result.status != ArbiterDecisionStatus::Approved {
                        let reject_reason =
                            result.reason.unwrap_or_else(|| "unspecified".to_string());
                        if reject_reason == "dedupe_exact_key_lost" {
                            let timeframe = request_timeframe_label(&request);
                            let summary_key = (
                                pool_label.to_string(),
                                request.intent.strategy_id.clone(),
                                timeframe.clone(),
                                reject_reason.clone(),
                            );
                            let now_ms = chrono::Utc::now().timestamp_millis();
                            let symbol = asset_symbol_from_request_id(request.request_id.as_str())
                                .unwrap_or_else(|| {
                                    token_family_for_token_type(&request.opportunity.token_type)
                                        .to_string()
                                });
                            let entry =
                                dedupe_reject_summary.entry(summary_key).or_insert_with(|| {
                                    (
                                        now_ms,
                                        0_u64,
                                        std::collections::HashSet::new(),
                                        std::collections::HashMap::new(),
                                    )
                                });
                            entry.1 = entry.1.saturating_add(1);
                            entry.2.insert(request.opportunity.token_id.clone());
                            *entry.3.entry(symbol).or_insert(0) += 1;
                            if now_ms.saturating_sub(entry.0) >= 30_000 {
                                let mut top_symbols = entry
                                    .3
                                    .iter()
                                    .map(|(symbol, count)| (symbol.clone(), *count))
                                    .collect::<Vec<_>>();
                                top_symbols
                                    .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                                top_symbols.truncate(3);
                                log_event(
                                    "arbiter_dispatch_rejected_dedupe_summary",
                                    json!({
                                        "pool": pool_label,
                                        "strategy_id": request.intent.strategy_id,
                                        "timeframe": timeframe,
                                        "reason": reject_reason,
                                        "count": entry.1,
                                        "token_count": entry.2.len(),
                                        "top_symbols": top_symbols
                                            .into_iter()
                                            .map(|(symbol, count)| json!({"symbol": symbol, "count": count}))
                                            .collect::<Vec<_>>()
                                    }),
                                );
                                entry.0 = now_ms;
                                entry.1 = 0;
                                entry.2.clear();
                                entry.3.clear();
                            }
                            continue;
                        }
                        log_event(
                            "arbiter_dispatch_rejected",
                            json!({
                                "pool": pool_label,
                                "request_id": request.request_id,
                                "strategy_id": request.intent.strategy_id,
                                "timeframe": request_timeframe_label(&request),
                                "period_timestamp": request.opportunity.period_timestamp,
                                "token_id": request.opportunity.token_id,
                                "entry_mode": request.entry_mode.as_str(),
                                "reason": reject_reason
                            }),
                        );
                        continue;
                    }

                    let mm_min_reservation_usd = 0.0;
                    let reservation_request_usd =
                        result.allocated_size_usd.max(mm_min_reservation_usd);

                    let reserved_alloc = {
                        let mut ledger = arbiter_budget_ledger_for_dispatch
                            .lock()
                            .expect("arbiter budget ledger mutex poisoned");
                        ledger.reserve(
                            &arbiter_cfg_for_dispatch,
                            request.request_id.as_str(),
                            &request.intent,
                            reservation_request_usd,
                        )
                    };
                    let Some(reserved_alloc) = reserved_alloc else {
                        log_event(
                            "arbiter_dispatch_budget_exhausted",
                            json!({
                                "pool": pool_label,
                                "request_id": request.request_id,
                                "strategy_id": request.intent.strategy_id,
                                "timeframe": request_timeframe_label(&request),
                                "period_timestamp": request.opportunity.period_timestamp,
                                "token_id": request.opportunity.token_id,
                                "entry_mode": request.entry_mode.as_str(),
                                "requested_size_usd": reservation_request_usd,
                                "required_min_size_usd": mm_min_reservation_usd
                            }),
                        );
                        continue;
                    };
                    if mm_min_reservation_usd > 0.0
                        && reserved_alloc + 1e-9 < mm_min_reservation_usd
                    {
                        if let Ok(mut ledger) = arbiter_budget_ledger_for_dispatch.lock() {
                            ledger.release(request.request_id.as_str());
                        }
                        log_event(
                            "arbiter_dispatch_budget_exhausted",
                            json!({
                                "pool": pool_label,
                                "request_id": request.request_id,
                                "strategy_id": request.intent.strategy_id,
                                "timeframe": request_timeframe_label(&request),
                                "period_timestamp": request.opportunity.period_timestamp,
                                "token_id": request.opportunity.token_id,
                                "entry_mode": request.entry_mode.as_str(),
                                "requested_size_usd": reservation_request_usd,
                                "required_min_size_usd": mm_min_reservation_usd,
                                "reserved_size_usd": reserved_alloc,
                                "reason": "mm_floor_min_not_met"
                            }),
                        );
                        continue;
                    }
                    request.intent.target_size_usd = reserved_alloc;

                    if request.intent.strategy_id == STRATEGY_ID_PREMARKET_V1
                        && matches!(request.entry_mode, EntryExecutionMode::Ladder)
                    {
                        let now_ms = chrono::Utc::now().timestamp_millis();
                        let open_ms = i64::try_from(request.opportunity.period_timestamp)
                            .unwrap_or(i64::MAX)
                            .saturating_mul(1_000);
                        if now_ms >= open_ms {
                            if let Ok(mut ledger) = arbiter_budget_ledger_for_dispatch.lock() {
                                ledger.release(request.request_id.as_str());
                            }
                            log_event(
                                "premarket_enqueue_guard_blocked",
                                json!({
                                    "request_id": request.request_id,
                                    "strategy_id": request.intent.strategy_id,
                                    "timeframe": request_timeframe_label(&request),
                                    "period_timestamp": request.opportunity.period_timestamp,
                                    "token_id": request.opportunity.token_id,
                                    "entry_mode": request.entry_mode.as_str(),
                                    "source": "arbiter_dispatcher",
                                    "queue_lag_ms": now_ms.saturating_sub(open_ms)
                                }),
                            );
                            continue;
                        }
                    }

                    if premarket_scope_lane_enabled
                        && request.intent.strategy_id == STRATEGY_ID_PREMARKET_V1
                        && matches!(request.entry_mode, EntryExecutionMode::Ladder)
                    {
                        let now_ms = chrono::Utc::now().timestamp_millis();
                        if now_ms >= premarket_scope_lane_gc_next_ms {
                            premarket_scope_lane_gc_next_ms = now_ms.saturating_add(5_000);
                            premarket_scope_lanes.retain(|lane_key, (tx, last_active_ms)| {
                                let alive = !tx.is_closed()
                                    && now_ms.saturating_sub(*last_active_ms)
                                        <= i64::try_from(premarket_scope_lane_idle_ms)
                                            .ok()
                                            .unwrap_or(i64::MAX);
                                if !alive {
                                    log_event(
                                        "premarket_scope_lane_closed",
                                        json!({
                                            "pool": pool_label,
                                            "lane_key": lane_key,
                                            "reason": if tx.is_closed() { "channel_closed" } else { "idle_ttl" },
                                            "idle_ms": now_ms.saturating_sub(*last_active_ms)
                                        }),
                                    );
                                }
                                alive
                            });
                        }

                        let lane_key = premarket_scope_lane_key(&request).unwrap_or_else(|| {
                            format!(
                                "{}:{}:{}",
                                request_timeframe_label(&request),
                                request.opportunity.period_timestamp,
                                request.opportunity.token_id.to_ascii_lowercase()
                            )
                        });

                        if !premarket_scope_lanes.contains_key(&lane_key) {
                            if premarket_scope_lanes.len() < premarket_scope_lane_max {
                                let (lane_tx, mut lane_rx) =
                                    tokio::sync::mpsc::channel::<ArbiterExecutionRequest>(
                                        premarket_scope_lane_queue_cap,
                                    );
                                let lane_key_for_task = lane_key.clone();
                                let worker_txs_for_lane = worker_txs.clone();
                                let arbiter_budget_ledger_for_lane =
                                    arbiter_budget_ledger_for_dispatch.clone();
                                tokio::spawn(async move {
                                    let mut rr_lane = 0usize;
                                    while let Some(req) = lane_rx.recv().await {
                                        let worker_count = worker_txs_for_lane.len();
                                        if worker_count == 0 {
                                            if let Ok(mut ledger) =
                                                arbiter_budget_ledger_for_lane.lock()
                                            {
                                                ledger.release(req.request_id.as_str());
                                            }
                                            continue;
                                        }
                                        let idx = premarket_scope_worker_index(&req, worker_count)
                                            .unwrap_or_else(|| {
                                                let i = rr_lane % worker_count;
                                                rr_lane = rr_lane.wrapping_add(1);
                                                i
                                            });
                                        if worker_txs_for_lane[idx].send(req.clone()).await.is_err()
                                        {
                                            if let Ok(mut ledger) =
                                                arbiter_budget_ledger_for_lane.lock()
                                            {
                                                ledger.release(req.request_id.as_str());
                                            }
                                            log_event(
                                                "premarket_scope_lane_worker_send_failed",
                                                json!({
                                                    "lane_key": lane_key_for_task,
                                                    "worker_index": idx
                                                }),
                                            );
                                            break;
                                        }
                                    }
                                });
                                premarket_scope_lanes.insert(lane_key.clone(), (lane_tx, now_ms));
                                log_event(
                                    "premarket_scope_lane_spawned",
                                    json!({
                                        "pool": pool_label,
                                        "lane_key": lane_key,
                                        "active_lanes": premarket_scope_lanes.len(),
                                        "max_lanes": premarket_scope_lane_max,
                                        "queue_cap": premarket_scope_lane_queue_cap
                                    }),
                                );
                            } else {
                                log_event(
                                    "premarket_scope_lane_cap_reached",
                                    json!({
                                        "pool": pool_label,
                                        "request_id": request.request_id,
                                        "lane_key": lane_key,
                                        "max_lanes": premarket_scope_lane_max
                                    }),
                                );
                            }
                        }

                        if let Some((lane_tx, last_active_ms)) =
                            premarket_scope_lanes.get_mut(&lane_key)
                        {
                            *last_active_ms = now_ms;
                            let send_started = Instant::now();
                            match lane_tx.try_send(request) {
                                Ok(()) => {
                                    let send_wait_ms =
                                        i64::try_from(send_started.elapsed().as_millis())
                                            .ok()
                                            .unwrap_or(i64::MAX);
                                    log_runtime_contention(
                                        "premarket_scope_lane_send",
                                        send_wait_ms,
                                        json!({
                                            "pool": pool_label,
                                            "lane_key": lane_key
                                        }),
                                    );
                                    continue;
                                }
                                Err(tokio::sync::mpsc::error::TrySendError::Full(req_back)) => {
                                    if premarket_drop_if_full {
                                        if let Ok(mut ledger) =
                                            arbiter_budget_ledger_for_dispatch.lock()
                                        {
                                            ledger.release(req_back.request_id.as_str());
                                        }
                                        log_event(
                                            "premarket_scope_lane_drop_full",
                                            json!({
                                                "pool": pool_label,
                                                "request_id": req_back.request_id,
                                                "lane_key": lane_key,
                                                "entry_mode": req_back.entry_mode.as_str()
                                            }),
                                        );
                                        continue;
                                    }
                                    match lane_tx.send(req_back).await {
                                        Ok(()) => continue,
                                        Err(tokio::sync::mpsc::error::SendError(req_retry)) => {
                                            request = req_retry;
                                            premarket_scope_lanes.remove(&lane_key);
                                        }
                                    }
                                }
                                Err(tokio::sync::mpsc::error::TrySendError::Closed(req_back)) => {
                                    request = req_back;
                                    premarket_scope_lanes.remove(&lane_key);
                                }
                            }
                        }
                    }

                    let send_started = Instant::now();
                    let mut selected_idx = None::<usize>;
                    let worker_count = worker_txs.len();
                    let pinned_worker_idx = if premarket_scope_lane_enabled {
                        premarket_scope_worker_index(&request, worker_count)
                    } else {
                        None
                    };
                    let mut pending_request = Some(request);
                    let mut closed_workers = 0usize;

                    if let Some(idx) = pinned_worker_idx {
                        let Some(req) = pending_request.take() else {
                            continue;
                        };
                        match worker_txs[idx].try_send(req) {
                            Ok(()) => {
                                selected_idx = Some(idx);
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Full(req_back)) => {
                                pending_request = Some(req_back);
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(req_back)) => {
                                pending_request = Some(req_back);
                                closed_workers = closed_workers.saturating_add(1);
                            }
                        }
                    } else {
                        for probe in 0..worker_count {
                            let idx = (rr.wrapping_add(probe)) % worker_count;
                            let Some(req) = pending_request.take() else {
                                break;
                            };
                            match worker_txs[idx].try_send(req) {
                                Ok(()) => {
                                    selected_idx = Some(idx);
                                    rr = idx.wrapping_add(1);
                                    break;
                                }
                                Err(tokio::sync::mpsc::error::TrySendError::Full(req_back)) => {
                                    pending_request = Some(req_back);
                                }
                                Err(tokio::sync::mpsc::error::TrySendError::Closed(req_back)) => {
                                    pending_request = Some(req_back);
                                    closed_workers = closed_workers.saturating_add(1);
                                }
                            }
                        }
                    }

                    if selected_idx.is_none() {
                        if closed_workers >= worker_count {
                            if let Some(req) = pending_request.take() {
                                if let Ok(mut ledger) = arbiter_budget_ledger_for_dispatch.lock() {
                                    ledger.release(req.request_id.as_str());
                                }
                            }
                            break;
                        }
                        if premarket_drop_if_full {
                            if let Some(dropped_req) = pending_request.take() {
                                if let Ok(mut ledger) = arbiter_budget_ledger_for_dispatch.lock() {
                                    ledger.release(dropped_req.request_id.as_str());
                                }
                                log_event(
                                    "premarket_dispatch_drop_full",
                                    json!({
                                        "pool": pool_label,
                                        "request_id": dropped_req.request_id,
                                        "strategy_id": dropped_req.intent.strategy_id,
                                        "timeframe": request_timeframe_label(&dropped_req),
                                        "period_timestamp": dropped_req.opportunity.period_timestamp,
                                        "token_id": dropped_req.opportunity.token_id,
                                        "entry_mode": dropped_req.entry_mode.as_str()
                                    }),
                                );
                                continue;
                            }
                        }
                        let idx = if let Some(pinned_idx) = pinned_worker_idx {
                            pinned_idx
                        } else {
                            let idx = rr % worker_count;
                            rr = rr.wrapping_add(1);
                            idx
                        };
                        let Some(req) = pending_request.take() else {
                            continue;
                        };
                        if worker_txs[idx].send(req.clone()).await.is_err() {
                            if let Ok(mut ledger) = arbiter_budget_ledger_for_dispatch.lock() {
                                ledger.release(req.request_id.as_str());
                            }
                            break;
                        }
                        selected_idx = Some(idx);
                    }
                    let send_wait_ms = i64::try_from(send_started.elapsed().as_millis())
                        .ok()
                        .unwrap_or(i64::MAX);
                    log_runtime_contention(
                        "arbiter_dispatcher_worker_send",
                        send_wait_ms,
                        json!({
                            "pool": pool_label,
                            "worker_index": selected_idx.unwrap_or(usize::MAX)
                        }),
                    );
                }
            }
            debug!("Arbiter dispatcher exited pool={}", pool_label);
        });
        eprintln!(
            "⚙️ Arbiter execution worker pool enabled (pool={}, workers={}, submit_concurrency={})",
            pool_label, worker_count, submit_concurrency
        );
    };
    spawn_arbiter_workers(
        "critical",
        arbiter_exec_rx_critical,
        worker_count_critical,
        worker_idempotency_critical,
    );
    spawn_arbiter_workers(
        "normal",
        arbiter_exec_rx_normal,
        worker_count_normal,
        worker_idempotency_normal,
    );
    spawn_arbiter_workers(
        "premarket",
        arbiter_exec_rx_premarket,
        worker_count_premarket,
        worker_idempotency_premarket,
    );
    spawn_arbiter_workers(
        "evsnipe",
        arbiter_exec_rx_evsnipe,
        worker_count_evsnipe,
        worker_idempotency_evsnipe,
    );
    let timeframe_market_cache: Arc<
        tokio::sync::RwLock<
            std::collections::HashMap<Timeframe, (u64, polymarket_arbitrage_bot::models::Market)>,
        >,
    > = Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));
    let timeframe_market_cache_for_premarket = timeframe_market_cache.clone();
    let premarket_cancel_schedules: Arc<
        tokio::sync::Mutex<std::collections::HashSet<(Timeframe, u64, String, i64)>>,
    > = Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new()));
    let arbiter_exec_tx_for_evsnipe = arbiter_exec_tx_evsnipe.clone();
    let arbiter_exec_tx_for_premarket = arbiter_exec_tx_premarket.clone();
    let enqueue_dedupe_for_evsnipe = enqueue_dedupe.clone();
    let enqueue_dedupe_for_premarket = enqueue_dedupe.clone();

    let evsnipe_cfg = Arc::new(evsnipe::EvsnipeConfig::from_env());
    if evsnipe_cfg.enable {
        let evsnipe_fast_cfg = Arc::new(evsnipe::EvsnipeFastRuntimeConfig::from_env());
        let symbols = symbol_ownership::filter_symbols_for_strategy(
            STRATEGY_ID_EVSNIPE_V1,
            &evsnipe_cfg.symbols,
        );
        let symbols_csv = symbols.join(",");
        eprintln!(
            "⚡ EVSnipe enabled (symbols=[{}], refresh={}s, max_days={}, size=${:.2}, pre_bps={:.2}, pre_ratio={:.2}, max_buy={:.4}, cross_levels={}, stale={}ms, max_inflight={})",
            symbols_csv,
            evsnipe_cfg.discovery_refresh_sec,
            evsnipe_cfg.max_days_to_expiry,
            evsnipe_cfg.size_usd,
            evsnipe_cfg.pre_trigger_bps,
            evsnipe_cfg.pre_leg_ratio,
            evsnipe_cfg.max_buy_price,
            evsnipe_cfg.cross_ask_levels,
            evsnipe_cfg.binance_stale_ms,
            evsnipe_cfg.max_inflight_tasks
        );
        let evsnipe_tick_channel_cap = std::env::var("EVPOLY_EVSNIPE_TICK_CHANNEL_CAP")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(65_536)
            .clamp(4_096, 262_144);
        let (evsnipe_tick_tx, mut evsnipe_tick_rx) =
            tokio::sync::mpsc::channel::<evsnipe::BinanceTradeTick>(evsnipe_tick_channel_cap);
        let evsnipe_state_prune_interval_ms =
            std::env::var("EVPOLY_EVSNIPE_STATE_PRUNE_INTERVAL_MS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(60_000)
                .clamp(5_000, 900_000);
        let evsnipe_state_prune_grace_sec = std::env::var("EVPOLY_EVSNIPE_STATE_PRUNE_GRACE_SEC")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(86_400)
            .clamp(600, 7 * 86_400);
        let evsnipe_state_max_fired_conditions =
            std::env::var("EVPOLY_EVSNIPE_STATE_MAX_FIRED_CONDITIONS")
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(20_000)
                .max(1_000);
        let evsnipe_state_max_fired_legs = std::env::var("EVPOLY_EVSNIPE_STATE_MAX_FIRED_LEGS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(40_000)
            .max(2_000);
        let evsnipe_tick_drop_if_full = env_bool_named("EVPOLY_EVSNIPE_TICK_DROP_IF_FULL", true);
        let evsnipe_price_cache_requested = evsnipe_fast_cfg.price_cache_enabled;
        let evsnipe_price_cache = if evsnipe_price_cache_requested && evsnipe_tick_drop_if_full {
            Some(evsnipe::EvsnipePriceCache::new(evsnipe_tick_channel_cap))
        } else {
            None
        };
        let _evsnipe_binance_handles = evsnipe::spawn_binance_trade_streams_with_price_cache(
            symbols.as_slice(),
            evsnipe_tick_tx.clone(),
            evsnipe_price_cache.clone(),
        );
        log_event(
            "evsnipe_tick_channel_config",
            json!({
                "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                "tick_channel_cap": evsnipe_tick_channel_cap,
                "price_cache_requested": evsnipe_price_cache_requested,
                "price_cache_enabled": evsnipe_price_cache.is_some(),
                "tick_drop_if_full": evsnipe_tick_drop_if_full
            }),
        );

        let watchlist_by_symbol: Arc<
            tokio::sync::RwLock<std::collections::HashMap<String, Vec<evsnipe::EvsnipeMarketSpec>>>,
        > = Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));
        let evsnipe_spec_index = evsnipe::EvsnipeSpecIndexStore::new();
        let evsnipe_spec_index_for_refresh = evsnipe_spec_index.clone();
        let watchlist_for_refresh = watchlist_by_symbol.clone();
        let evsnipe_cfg_for_refresh = evsnipe_cfg.clone();
        let api_for_evsnipe_refresh = api.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(
                evsnipe_cfg_for_refresh.discovery_refresh_sec,
            ));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut spot_anchor_by_symbol: std::collections::HashMap<
                String,
                evsnipe::EvsnipeSpotAnchor,
            > = std::collections::HashMap::new();
            let mut evsnipe_selected_token_prewarm_retry_after_ms: std::collections::HashMap<
                String,
                i64,
            > = std::collections::HashMap::new();
            let evsnipe_selected_token_prewarm_cooldown_ms =
                std::env::var("EVPOLY_EVSNIPE_SELECTED_TOKEN_PREWARM_COOLDOWN_MS")
                    .ok()
                    .and_then(|v| v.trim().parse::<i64>().ok())
                    .unwrap_or(180_000)
                    .clamp(1_000, 3_600_000);
            let evsnipe_selected_token_prewarm_max_tokens_per_refresh =
                std::env::var("EVPOLY_EVSNIPE_SELECTED_TOKEN_PREWARM_MAX_TOKENS_PER_REFRESH")
                    .ok()
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(64)
                    .max(1);
            let evsnipe_watchlist_max_specs = std::env::var("EVPOLY_EVSNIPE_WATCHLIST_MAX_SPECS")
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(800)
                .max(100);
            let evsnipe_degraded_hit_specs_min =
                std::env::var("EVPOLY_EVSNIPE_DEGRADED_HIT_SPECS_MIN")
                    .ok()
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(10)
                    .max(1);
            let mut sticky_watchlist = EvsnipeStickyWatchlist::new();
            let mut watchlist_cap_hold_active = false;
            loop {
                interval.tick().await;
                match evsnipe::refresh_hit_market_specs(
                    api_for_evsnipe_refresh.as_ref(),
                    evsnipe_cfg_for_refresh.as_ref(),
                )
                .await
                {
                    Ok(specs) => {
                        let now_ms = chrono::Utc::now().timestamp_millis();
                        let spot_prices = match evsnipe::fetch_binance_spot_prices(
                            evsnipe_cfg_for_refresh.symbols.as_slice(),
                        )
                        .await
                        {
                            Ok(prices) => prices,
                            Err(e) => {
                                warn!("EVSnipe spot anchor refresh failed: {}", e);
                                log_event(
                                    "evsnipe_spot_anchor_refresh_failed",
                                    json!({
                                        "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                                        "error": e.to_string()
                                    }),
                                );
                                std::collections::HashMap::new()
                            }
                        };
                        let mut anchor_updates = Vec::new();
                        for symbol in evsnipe_cfg_for_refresh.symbols.iter() {
                            let symbol = evsnipe::normalize_symbol(symbol);
                            let Some(current_spot) = spot_prices.get(symbol.as_str()).copied()
                            else {
                                continue;
                            };
                            let existing = spot_anchor_by_symbol.get(symbol.as_str()).copied();
                            let Some((next_anchor, reason)) = evsnipe::next_spot_anchor(
                                existing,
                                current_spot,
                                now_ms,
                                evsnipe_cfg_for_refresh.anchor_refresh_sec,
                                evsnipe_cfg_for_refresh.anchor_drift_refresh_pct,
                            ) else {
                                continue;
                            };
                            if let Some(reason) = reason {
                                anchor_updates.push(json!({
                                    "symbol": symbol,
                                    "anchor_price": next_anchor.price,
                                    "reason": match reason {
                                        evsnipe::EvsnipeAnchorRefreshReason::Bootstrap => "bootstrap",
                                        evsnipe::EvsnipeAnchorRefreshReason::Periodic => "periodic",
                                        evsnipe::EvsnipeAnchorRefreshReason::Drift => "drift",
                                    },
                                    "current_spot": current_spot
                                }));
                            }
                            spot_anchor_by_symbol.insert(symbol, next_anchor);
                        }
                        let filtered_specs = evsnipe::filter_specs_by_spot_anchor(
                            specs.as_slice(),
                            &spot_anchor_by_symbol,
                            evsnipe_cfg_for_refresh.strike_window_pct,
                        );
                        evsnipe_selected_token_prewarm_retry_after_ms
                            .retain(|_, retry_after_ms| *retry_after_ms > now_ms);
                        let mut prewarm_candidates: std::collections::HashSet<String> =
                            std::collections::HashSet::new();
                        for spec in filtered_specs.iter() {
                            if !spec.yes_token_id.trim().is_empty() {
                                prewarm_candidates.insert(spec.yes_token_id.clone());
                            }
                            if let Some(no_token_id) = spec
                                .no_token_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|token_id| !token_id.is_empty())
                            {
                                prewarm_candidates.insert(no_token_id.to_string());
                            }
                            if prewarm_candidates.len()
                                >= evsnipe_selected_token_prewarm_max_tokens_per_refresh
                            {
                                break;
                            }
                        }
                        let mut evsnipe_prewarm_attempted = 0_usize;
                        let mut evsnipe_prewarm_misses = 0_usize;
                        let mut evsnipe_prewarm_failures = 0_usize;
                        for token_id in prewarm_candidates.into_iter() {
                            if evsnipe_prewarm_attempted
                                >= evsnipe_selected_token_prewarm_max_tokens_per_refresh
                            {
                                break;
                            }
                            if evsnipe_selected_token_prewarm_retry_after_ms
                                .get(token_id.as_str())
                                .map(|retry_after_ms| *retry_after_ms > now_ms)
                                .unwrap_or(false)
                            {
                                continue;
                            }
                            evsnipe_prewarm_attempted = evsnipe_prewarm_attempted.saturating_add(1);
                            match api_for_evsnipe_refresh
                                .prewarm_token_metadata(token_id.as_str())
                                .await
                            {
                                Ok(cache_hit) => {
                                    evsnipe_selected_token_prewarm_retry_after_ms.insert(
                                        token_id.clone(),
                                        now_ms.saturating_add(
                                            evsnipe_selected_token_prewarm_cooldown_ms,
                                        ),
                                    );
                                    if !cache_hit {
                                        evsnipe_prewarm_misses =
                                            evsnipe_prewarm_misses.saturating_add(1);
                                    }
                                }
                                Err(e) => {
                                    let err_text = e.to_string();
                                    let lower = err_text.to_ascii_lowercase();
                                    let metadata_backoff = lower.contains("backoff active")
                                        || lower.contains("rate-limited");
                                    let retry_ms = if metadata_backoff {
                                        parse_remaining_ms_from_error(err_text.as_str())
                                            .unwrap_or(evsnipe_selected_token_prewarm_cooldown_ms)
                                            .clamp(5_000, 300_000)
                                    } else {
                                        evsnipe_selected_token_prewarm_cooldown_ms
                                    };
                                    evsnipe_selected_token_prewarm_retry_after_ms
                                        .insert(token_id.clone(), now_ms.saturating_add(retry_ms));
                                    evsnipe_prewarm_failures =
                                        evsnipe_prewarm_failures.saturating_add(1);
                                    warn!(
                                        "EVSnipe token prewarm failed token={} retry_ms={} err={}",
                                        token_id, retry_ms, err_text
                                    );
                                }
                            }
                        }
                        let hit_specs = filtered_specs
                            .iter()
                            .filter(|spec| spec.is_hit_rule())
                            .count();
                        let by_symbol = evsnipe::by_symbol(filtered_specs.as_slice());
                        let total_specs = filtered_specs.len();
                        let raw_total_specs = specs.len();
                        let symbol_breakdown = evsnipe_watchlist_symbol_breakdown(&by_symbol);
                        let degraded_watchlist = hit_specs < evsnipe_degraded_hit_specs_min;
                        let watchlist_refresh_mode;
                        let mut watchlist_added_specs = 0usize;
                        let mut watchlist_updated_specs = 0usize;
                        let mut watchlist_removed_specs = 0usize;

                        if degraded_watchlist {
                            watchlist_refresh_mode = if watchlist_cap_hold_active {
                                "degraded_hold_cap"
                            } else {
                                "degraded_hold"
                            };
                        } else if watchlist_cap_hold_active {
                            if total_specs <= evsnipe_watchlist_max_specs {
                                sticky_watchlist.clear();
                                let (added, updated) = evsnipe_watchlist_merge_add_only(
                                    &mut sticky_watchlist,
                                    filtered_specs.as_slice(),
                                );
                                watchlist_added_specs = added;
                                watchlist_updated_specs = updated;
                                watchlist_cap_hold_active = false;
                                watchlist_refresh_mode = "replace_after_cap_hold";
                            } else {
                                watchlist_refresh_mode = "cap_hold_waiting_healthy_snapshot";
                            }
                        } else {
                            let mut next_sticky_watchlist = sticky_watchlist.clone();
                            watchlist_removed_specs = evsnipe_watchlist_remove_expired(
                                &mut next_sticky_watchlist,
                                now_ms.saturating_div(1_000),
                            );
                            let (added, updated) = evsnipe_watchlist_merge_add_only(
                                &mut next_sticky_watchlist,
                                filtered_specs.as_slice(),
                            );
                            if evsnipe_watchlist_total_specs(&next_sticky_watchlist)
                                > evsnipe_watchlist_max_specs
                            {
                                watchlist_cap_hold_active = true;
                                watchlist_removed_specs = 0;
                                watchlist_refresh_mode = "cap_hold_entered";
                            } else {
                                sticky_watchlist = next_sticky_watchlist;
                                watchlist_added_specs = added;
                                watchlist_updated_specs = updated;
                                watchlist_refresh_mode = if watchlist_removed_specs > 0 {
                                    "merged_add_only_pruned"
                                } else {
                                    "merged_add_only"
                                };
                            }
                        }

                        let active_by_symbol = evsnipe_watchlist_snapshot(&sticky_watchlist);
                        let active_total_specs = evsnipe_watchlist_total_specs(&sticky_watchlist);
                        let active_hit_specs = evsnipe_watchlist_hit_count(&active_by_symbol);
                        let active_symbol_breakdown =
                            evsnipe_watchlist_symbol_breakdown(&active_by_symbol);
                        evsnipe_spec_index_for_refresh.replace(
                            evsnipe::EvsnipeSpecIndex::from_by_symbol(
                                &active_by_symbol,
                                u64::try_from(now_ms.max(0)).ok().unwrap_or(0),
                                now_ms,
                            ),
                        );
                        {
                            let mut guard = watchlist_for_refresh.write().await;
                            *guard = active_by_symbol;
                        }
                        if degraded_watchlist {
                            log_event(
                                "evsnipe_discovery_degraded_hold",
                                json!({
                                    "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                                    "candidate_hit_specs": hit_specs,
                                    "candidate_total_specs": total_specs,
                                    "active_total_specs": active_total_specs,
                                    "active_hit_specs": active_hit_specs,
                                    "degraded_hit_specs_min": evsnipe_degraded_hit_specs_min,
                                    "watchlist_cap_hold_active": watchlist_cap_hold_active
                                }),
                            );
                        }
                        if watchlist_refresh_mode == "cap_hold_entered" {
                            log_event(
                                "evsnipe_watchlist_cap_hold_entered",
                                json!({
                                    "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                                    "candidate_total_specs": total_specs,
                                    "active_total_specs": active_total_specs,
                                    "watchlist_max_specs": evsnipe_watchlist_max_specs
                                }),
                            );
                        }
                        log_event(
                            "evsnipe_discovery_refreshed",
                            json!({
                                "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                                "raw_total_specs": raw_total_specs,
                                "total_specs": total_specs,
                                "symbols": symbol_breakdown,
                                "strike_window_pct": evsnipe_cfg_for_refresh.strike_window_pct,
                                "anchor_refresh_sec": evsnipe_cfg_for_refresh.anchor_refresh_sec,
                                "anchor_drift_refresh_pct": evsnipe_cfg_for_refresh.anchor_drift_refresh_pct,
                                "anchor_symbols": spot_anchor_by_symbol.len(),
                                "hit_specs": hit_specs,
                                "watchlist_refresh_mode": watchlist_refresh_mode,
                                "watchlist_degraded": degraded_watchlist,
                                "watchlist_degraded_hit_specs_min": evsnipe_degraded_hit_specs_min,
                                "watchlist_max_specs": evsnipe_watchlist_max_specs,
                                "watchlist_cap_hold_active": watchlist_cap_hold_active,
                                "watchlist_added_specs": watchlist_added_specs,
                                "watchlist_updated_specs": watchlist_updated_specs,
                                "watchlist_removed_specs": watchlist_removed_specs,
                                "active_total_specs": active_total_specs,
                                "active_hit_specs": active_hit_specs,
                                "active_symbols": active_symbol_breakdown,
                                "anchor_updates": anchor_updates,
                                "prewarm_attempted": evsnipe_prewarm_attempted,
                                "prewarm_misses": evsnipe_prewarm_misses,
                                "prewarm_failures": evsnipe_prewarm_failures
                            }),
                        );
                    }
                    Err(e) => {
                        warn!("EVSnipe discovery refresh failed: {}", e);
                        log_event(
                            "evsnipe_discovery_refresh_failed",
                            json!({
                                "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                                "error": e.to_string()
                            }),
                        );
                    }
                }
            }
        });

        let evsnipe_cfg_for_trade = evsnipe_cfg.clone();
        let evsnipe_fast_cfg_for_trade = evsnipe_fast_cfg.clone();
        let evsnipe_spec_index_for_trade = evsnipe_spec_index.clone();
        let evsnipe_price_cache_for_trade = evsnipe_price_cache.clone();
        let watchlist_for_trade = watchlist_by_symbol.clone();
        let arbiter_exec_tx_for_evsnipe_trade = arbiter_exec_tx_for_evsnipe.clone();
        let enqueue_dedupe_for_evsnipe_trade = enqueue_dedupe_for_evsnipe.clone();
        let evsnipe_task_semaphore =
            Arc::new(tokio::sync::Semaphore::new(evsnipe_cfg.max_inflight_tasks));
        let evsnipe_state_for_loop =
            Arc::new(tokio::sync::Mutex::new(EvsnipeRuntimeState::default()));
        let evsnipe_task_semaphore_for_trade = evsnipe_task_semaphore.clone();
        let evsnipe_state_for_trade = evsnipe_state_for_loop.clone();
        let evsnipe_state_for_prune = evsnipe_state_for_loop.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_millis(
                evsnipe_state_prune_interval_ms,
            ));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_size_log_ms = 0_i64;
            loop {
                interval.tick().await;
                let now_ms = chrono::Utc::now().timestamp_millis();
                let now_sec = now_ms.saturating_div(1_000);
                let mut state = evsnipe_state_for_prune.lock().await;
                let (removed_conditions, removed_hit_legs, removed_reserved, removed_expiry) =
                    evsnipe_prune_runtime_state(
                        &mut state,
                        now_sec,
                        evsnipe_state_prune_grace_sec,
                        evsnipe_state_max_fired_conditions,
                        evsnipe_state_max_fired_legs,
                    );
                if removed_conditions > 0
                    || removed_hit_legs > 0
                    || removed_reserved > 0
                    || removed_expiry > 0
                {
                    log_event(
                        "evsnipe_state_pruned",
                        json!({
                            "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                            "removed_conditions": removed_conditions,
                            "removed_hit_legs": removed_hit_legs,
                            "removed_reserved": removed_reserved,
                            "removed_expiry": removed_expiry,
                            "fired_conditions": state.fired_conditions.len(),
                            "fired_hit_legs": state.fired_hit_legs.len(),
                            "reserved_conditions": state.reserved_usd_by_condition.len(),
                            "inflight_conditions": state.inflight_conditions.len(),
                            "inflight_hit_legs": state.inflight_hit_legs.len()
                        }),
                    );
                } else if now_ms.saturating_sub(last_size_log_ms) >= 60_000 {
                    last_size_log_ms = now_ms;
                    log_event(
                        "evsnipe_state_sizes",
                        json!({
                            "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                            "fired_conditions": state.fired_conditions.len(),
                            "fired_hit_legs": state.fired_hit_legs.len(),
                            "reserved_conditions": state.reserved_usd_by_condition.len(),
                            "expiry_rows": state.condition_expiry_ts.len(),
                            "inflight_conditions": state.inflight_conditions.len(),
                            "inflight_hit_legs": state.inflight_hit_legs.len()
                        }),
                    );
                }
            }
        });
        tokio::spawn(async move {
            let mut last_price_by_symbol: std::collections::HashMap<String, f64> =
                std::collections::HashMap::new();
            let mut price_update_rx = evsnipe_price_cache_for_trade
                .as_ref()
                .map(|cache| cache.subscribe());

            loop {
                let (tick, tick_prev_price) = if let Some(rx) = price_update_rx.as_mut() {
                    match rx.recv().await {
                        Ok(update) => (
                            evsnipe::BinanceTradeTick {
                                symbol: update.symbol,
                                price: update.price,
                                trade_ts_ms: update.trade_ts_ms,
                                recv_ts_ms: update.recv_ts_ms,
                            },
                            update.prev_price,
                        ),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            log_event(
                                "evsnipe_price_cache_lagged",
                                json!({
                                    "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                                    "skipped_updates": skipped
                                }),
                            );
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                } else {
                    let Some(tick) = evsnipe_tick_rx.recv().await else {
                        break;
                    };
                    (tick, None)
                };
                let now_ms = chrono::Utc::now().timestamp_millis();
                if tick.recv_ts_ms <= 0
                    || now_ms.saturating_sub(tick.recv_ts_ms)
                        > evsnipe_cfg_for_trade.binance_stale_ms
                {
                    continue;
                }
                let symbol = evsnipe::normalize_symbol(tick.symbol.as_str());
                let local_prev_price = last_price_by_symbol.insert(symbol.clone(), tick.price);
                let prev_price = tick_prev_price.or(local_prev_price).or_else(|| {
                    evsnipe_price_cache_for_trade
                        .as_ref()
                        .and_then(|cache| cache.latest(symbol.as_str()))
                        .and_then(|snapshot| snapshot.prev_price)
                });
                let Some(prev_price) = prev_price else {
                    continue;
                };
                let candidates = if evsnipe_fast_cfg_for_trade.indexed_trigger_enabled {
                    evsnipe_spec_index_for_trade.latest().candidates_for_tick(
                        symbol.as_str(),
                        prev_price,
                        tick.price,
                        evsnipe_cfg_for_trade.pre_trigger_bps,
                    )
                } else {
                    let guard = watchlist_for_trade.read().await;
                    guard.get(symbol.as_str()).cloned().unwrap_or_default()
                };
                if candidates.is_empty() {
                    continue;
                }

                for spec in candidates {
                    if !spec.is_hit_rule() {
                        continue;
                    }
                    let now_sec = now_ms.saturating_div(1_000);
                    let effective_end_ts = spec.effective_end_ts();
                    if let Some(end_ts) = effective_end_ts {
                        if end_ts > 0 && now_sec >= end_ts {
                            continue;
                        }
                    }

                    let pre_leg_triggered = evsnipe_cfg_for_trade.pre_leg_ratio > 0.0
                        && evsnipe_cfg_for_trade.pre_trigger_bps > 0.0
                        && evsnipe::evsnipe_pre_hit_allowed(effective_end_ts, now_sec)
                        && spec.entered_pre_hit_window(
                            prev_price,
                            tick.price,
                            evsnipe_cfg_for_trade.pre_trigger_bps,
                        );
                    let confirm_leg_triggered = spec.crossed_on_trade(prev_price, tick.price);
                    if !pre_leg_triggered && !confirm_leg_triggered {
                        continue;
                    }

                    let mut triggered_legs = Vec::with_capacity(1);
                    if confirm_leg_triggered {
                        triggered_legs.push(EvsnipeHitLeg::Confirm);
                    } else if pre_leg_triggered {
                        triggered_legs.push(EvsnipeHitLeg::Pre);
                    }

                    for hit_leg in triggered_legs {
                        let leg_key = evsnipe_hit_leg_key(spec.condition_id.as_str(), hit_leg);
                        let leg_size_usd;
                        {
                            let mut state = evsnipe_state_for_trade.lock().await;
                            evsnipe_record_condition_expiry(
                                &mut state,
                                spec.condition_id.as_str(),
                                effective_end_ts,
                                now_sec,
                                evsnipe_cfg_for_trade.max_days_to_expiry,
                            );
                            if evsnipe_hit_leg_blocked(&state, spec.condition_id.as_str(), hit_leg)
                            {
                                continue;
                            }
                            let already_reserved = state
                                .reserved_usd_by_condition
                                .get(spec.condition_id.as_str())
                                .copied()
                                .unwrap_or(0.0)
                                .max(0.0);
                            let pre_leg_size = (evsnipe_cfg_for_trade.size_usd
                                * evsnipe_cfg_for_trade.pre_leg_ratio)
                                .max(0.0);
                            let pre_leg_key =
                                evsnipe_hit_leg_key(spec.condition_id.as_str(), EvsnipeHitLeg::Pre);
                            let pre_leg_fired = state.fired_hit_legs.contains(pre_leg_key.as_str());
                            let pre_leg_inflight =
                                state.inflight_hit_legs.contains(pre_leg_key.as_str());
                            leg_size_usd = match hit_leg {
                                EvsnipeHitLeg::Pre => pre_leg_size,
                                EvsnipeHitLeg::Confirm => {
                                    if pre_leg_fired || pre_leg_inflight {
                                        (evsnipe_cfg_for_trade.size_usd - already_reserved).max(0.0)
                                    } else {
                                        evsnipe_cfg_for_trade.size_usd
                                    }
                                }
                            };
                            if leg_size_usd < 1.0 {
                                log_event(
                                    "evsnipe_skip_leg_size_below_min",
                                    json!({
                                        "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                                        "condition_id": spec.condition_id,
                                        "symbol": spec.symbol,
                                        "hit_leg": hit_leg.as_str(),
                                        "leg_size_usd": leg_size_usd,
                                        "min_leg_size_usd": 1.0
                                    }),
                                );
                                continue;
                            }
                            if state.used_strategy_usd + leg_size_usd
                                > evsnipe_cfg_for_trade.strategy_cap_usd
                            {
                                if now_ms.saturating_sub(state.cap_log_last_ms) >= 5_000 {
                                    state.cap_log_last_ms = now_ms;
                                    log_event(
                                        "evsnipe_skip_strategy_cap",
                                        json!({
                                            "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                                            "condition_id": spec.condition_id,
                                            "symbol": spec.symbol,
                                            "hit_leg": hit_leg.as_str(),
                                            "used_strategy_usd": state.used_strategy_usd,
                                            "size_usd": leg_size_usd
                                        }),
                                    );
                                }
                                continue;
                            }
                            state.inflight_hit_legs.insert(leg_key.clone());
                            *state
                                .reserved_usd_by_condition
                                .entry(spec.condition_id.clone())
                                .or_insert(0.0) += leg_size_usd;
                            state.used_strategy_usd += leg_size_usd;
                        }

                        let state_for_task = evsnipe_state_for_trade.clone();
                        let arbiter_exec_tx_for_task = arbiter_exec_tx_for_evsnipe_trade.clone();
                        let enqueue_dedupe_for_task = enqueue_dedupe_for_evsnipe_trade.clone();
                        let evsnipe_cfg_for_task = evsnipe_cfg_for_trade.clone();
                        let evsnipe_fast_cfg_for_task = evsnipe_fast_cfg_for_trade.clone();
                        let symbol_for_task = symbol.clone();
                        let spec_for_task = spec.clone();
                        let tick_for_task = tick.clone();
                        let prev_price_for_task = prev_price;
                        let leg_key_for_task = leg_key.clone();
                        let hit_leg_for_task = hit_leg;
                        let leg_size_for_task = leg_size_usd;
                        let permit = match evsnipe_task_semaphore_for_trade
                            .clone()
                            .try_acquire_owned()
                        {
                            Ok(permit) => permit,
                            Err(_) => {
                                let mut state = evsnipe_state_for_trade.lock().await;
                                state.inflight_hit_legs.remove(leg_key.as_str());
                                evsnipe_release_reserved_leg(
                                    &mut state,
                                    spec.condition_id.as_str(),
                                    leg_size_usd,
                                );
                                if now_ms.saturating_sub(state.busy_log_last_ms) >= 5_000 {
                                    state.busy_log_last_ms = now_ms;
                                    log_event(
                                        "evsnipe_skip_worker_busy",
                                        json!({
                                            "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                                            "condition_id": spec.condition_id,
                                            "symbol": spec.symbol,
                                            "hit_leg": hit_leg.as_str(),
                                            "max_inflight_tasks": evsnipe_cfg_for_trade.max_inflight_tasks,
                                            "inflight_hit_legs": state.inflight_hit_legs.len()
                                        }),
                                    );
                                }
                                continue;
                            }
                        };

                        tokio::spawn(async move {
                            let _permit = permit;
                            // Hit-market EVSnipe should fire directly from the Binance trigger.
                            // Do not block on a PM orderbook fetch/shape check before enqueue.
                            let submit_limit_price = 0.99_f64;
                            let best_ask_hint: Option<f64> = None;
                            let selected_ask_hint: Option<f64> = None;
                            let selected_level_hint: usize = 0;

                            let direction = match spec_for_task.rule {
                                evsnipe::EvsnipeRule::HitUpHighGte => Direction::Up,
                                evsnipe::EvsnipeRule::HitDownLowLte => Direction::Down,
                                _ => Direction::Up,
                            };
                            let now_ts = now_ms.saturating_div(1_000);
                            let period_ts_i64 =
                                spec_for_task.effective_end_ts().unwrap_or(now_ts).max(1);
                            let period_timestamp = u64::try_from(period_ts_i64).ok().unwrap_or(1);
                            let time_remaining_seconds = spec_for_task
                                .effective_end_ts()
                                .map(|end_ts| end_ts.saturating_sub(now_ts).max(0) as u64)
                                .unwrap_or(3_600);
                            let request_id = format!(
                                "evsnipe:{}:{}:{}:{}:l{}:fak",
                                symbol_for_task.to_ascii_lowercase(),
                                spec_for_task.condition_id,
                                tick_for_task.trade_ts_ms.div_euclid(60_000),
                                hit_leg_for_task.as_str(),
                                selected_level_hint
                            );

                            let strategy_intent = StrategyIntent {
                                strategy_id: STRATEGY_ID_EVSNIPE_V1.to_string(),
                                timeframe: Timeframe::D1,
                                market_open_ts: period_ts_i64,
                                token_id: spec_for_task.yes_token_id.clone(),
                                direction,
                                max_price: submit_limit_price,
                                target_size_usd: leg_size_for_task,
                                score: 0.0,
                            };
                            let token_type =
                                token_type_for_market_symbol(symbol_for_task.as_str(), direction);
                            let opportunity = polymarket_arbitrage_bot::detector::BuyOpportunity {
                                condition_id: spec_for_task.condition_id.clone(),
                                token_id: spec_for_task.yes_token_id.clone(),
                                token_type: token_type.clone(),
                                bid_price: submit_limit_price,
                                expected_edge_bps: 0.0,
                                expected_fill_prob: 0.98,
                                period_timestamp,
                                time_remaining_seconds,
                                time_elapsed_seconds: 0,
                                use_market_order: false,
                            };
                            let decision_ts_ms = chrono::Utc::now().timestamp_millis();
                            let trigger_age_ms = decision_ts_ms
                                .saturating_sub(tick_for_task.recv_ts_ms)
                                .max(0);
                            let evsnipe_order_intent = EvsnipeOrderIntent {
                                request_id: request_id.clone(),
                                symbol: symbol_for_task.clone(),
                                condition_id: spec_for_task.condition_id.clone(),
                                market_slug: spec_for_task.slug.clone(),
                                token_id: spec_for_task.yes_token_id.clone(),
                                token_type: token_type.display_name().to_string(),
                                rule: spec_for_task.rule_label().to_string(),
                                hit_leg: hit_leg_for_task.as_str().to_string(),
                                strike_price: spec_for_task.strike_price,
                                strike_price_upper: spec_for_task.strike_price_upper,
                                end_ts: spec_for_task.effective_end_ts(),
                                trigger_price: tick_for_task.price,
                                prev_price: prev_price_for_task,
                                binance_trade_ts_ms: tick_for_task.trade_ts_ms,
                                binance_recv_ts_ms: tick_for_task.recv_ts_ms,
                                decision_ts_ms,
                                limit_price: submit_limit_price,
                                size_usd: leg_size_for_task,
                            };
                            let (submit_outcome_tx, submit_outcome_rx) =
                                tokio::sync::oneshot::channel::<EvsnipeSubmitOutcome>();
                            let submit_outcome_sender =
                                Arc::new(StdMutex::new(Some(submit_outcome_tx)));

                            let request = ArbiterExecutionRequest {
                                request_id: request_id.clone(),
                                intent: strategy_intent,
                                opportunity,
                                entry_mode: EntryExecutionMode::Evsnipe,
                                limit_buy_options: LimitBuyExecutionOptions::default(),
                                rung_id: Some(format!(
                                    "hit_{}_l{}",
                                    hit_leg_for_task.as_str(),
                                    selected_level_hint
                                )),
                                place_sell_orders: false,
                                source_timeframe: Some(Timeframe::D1.as_str().to_string()),
                                evsnipe_intent: Some(evsnipe_order_intent),
                                evsnipe_submit_outcome: Some(submit_outcome_sender),
                                timing: ArbiterExecutionTiming::new_decision(decision_ts_ms)
                                    .with_proxy_snapshot(
                                        Some(tick_for_task.trade_ts_ms),
                                        Some(trigger_age_ms),
                                    ),
                            };

                            let mut enqueue_sent = false;
                            let enqueue_result =
                                if evsnipe_fast_cfg_for_task.nonblocking_enqueue_enabled {
                                    enqueue_arbiter_request_fast(
                                        &arbiter_exec_tx_for_task,
                                        &enqueue_dedupe_for_task,
                                        request,
                                        "evsnipe",
                                    )
                                    .await
                                } else {
                                    enqueue_arbiter_request(
                                        &arbiter_exec_tx_for_task,
                                        &enqueue_dedupe_for_task,
                                        request,
                                        "evsnipe",
                                    )
                                    .await
                                };
                            match enqueue_result {
                                Ok(ArbiterEnqueueResult::Sent) => {
                                    enqueue_sent = true;
                                }
                                Ok(ArbiterEnqueueResult::Deduped) => {}
                                Ok(ArbiterEnqueueResult::SkippedWeekendPause) => {}
                                Err(e) => {
                                    warn!(
                                        "EVSnipe enqueue failed symbol={} leg={} err={}",
                                        spec_for_task.symbol,
                                        hit_leg_for_task.as_str(),
                                        e
                                    );
                                }
                            }

                            let submit_outcome = if enqueue_sent {
                                match submit_outcome_rx.await {
                                    Ok(outcome) => outcome,
                                    Err(_) => EvsnipeSubmitOutcome::Failed,
                                }
                            } else {
                                EvsnipeSubmitOutcome::Failed
                            };
                            let sent = submit_outcome == EvsnipeSubmitOutcome::Submitted;

                            let mut state = state_for_task.lock().await;
                            state.inflight_hit_legs.remove(leg_key_for_task.as_str());
                            if sent {
                                state.fired_hit_legs.insert(leg_key_for_task.clone());
                                if hit_leg_for_task == EvsnipeHitLeg::Confirm {
                                    state
                                        .fired_conditions
                                        .insert(spec_for_task.condition_id.clone());
                                    state
                                        .reserved_usd_by_condition
                                        .remove(spec_for_task.condition_id.as_str());
                                }
                                log_event(
                                    "evsnipe_trigger_submitted",
                                    json!({
                                        "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                                        "symbol": spec_for_task.symbol,
                                        "condition_id": spec_for_task.condition_id,
                                        "token_id": spec_for_task.yes_token_id,
                                        "hit_leg": hit_leg_for_task.as_str(),
                                        "selected_level": selected_level_hint,
                                        "selected_ask": selected_ask_hint,
                                        "best_ask": best_ask_hint,
                                        "book_precheck_bypassed": true,
                                        "size_usd": leg_size_for_task,
                                        "used_strategy_usd": state.used_strategy_usd,
                                        "strategy_cap_usd": evsnipe_cfg_for_task.strategy_cap_usd
                                    }),
                                );
                            } else {
                                evsnipe_release_reserved_leg(
                                    &mut state,
                                    spec_for_task.condition_id.as_str(),
                                    leg_size_for_task,
                                );
                                log_event(
                                    "evsnipe_trigger_not_submitted",
                                    json!({
                                        "strategy_id": STRATEGY_ID_EVSNIPE_V1,
                                        "symbol": spec_for_task.symbol,
                                        "condition_id": spec_for_task.condition_id,
                                        "token_id": spec_for_task.yes_token_id,
                                        "hit_leg": hit_leg_for_task.as_str(),
                                        "enqueue_sent": enqueue_sent,
                                        "submit_outcome": match submit_outcome {
                                            EvsnipeSubmitOutcome::Submitted => "submitted",
                                            EvsnipeSubmitOutcome::NoFill => "no_fill",
                                            EvsnipeSubmitOutcome::Failed => "failed",
                                        },
                                        "size_usd": leg_size_for_task
                                    }),
                                );
                            }
                        });
                    }
                }
            }
        });
    } else {
        eprintln!("⚡ EVSnipe disabled (set EVPOLY_STRATEGY_EVSNIPE_ENABLE=true)");
    }

    let mm_sport_cfg = Arc::new(mm::MmSportConfig::from_env());
    if mm_sport_cfg.enable {
        if mm_sport_cfg.hard_disable {
            eprintln!(
                "🏀 MM Sport strategy hard-disabled (set EVPOLY_MM_SPORT_HARD_DISABLE=false to allow runtime)"
            );
        } else {
            eprintln!(
                "🏀 MM Sport enabled (poll_ms={}, event_driven={}, event_fallback_poll_ms={}, ws_stale_ms={}, fifo_ws_gap_cancel_ms={}, discovery_refresh_sec={}, discovery_delta_refresh_sec={}, discovery_delta_page_budget={}, discovery_full_detail_cap={}, discovery_delta_detail_cap={}, rewards_page_budget={}, min_reward_rate_per_day={:.2}, quote_size_mode={}, exit_mode={}, quote_size_mult={:.3}, pair_baseline_reward_mult={:.3}, max_share_ratio={:.3}, min_top_depth_usd={:.2}, pause_after_fill_sec={}, no_exit_side_pause_sec={}, bust_window_ms={}, bust_shares_1s={:.2}, bust_pause_sec=[{},{}], ratio_breach_cancel_cooldown_ms={}, ratio_pause_sec={}, post_only={}, quote_expiry_sec=[{},{}], require_reward_eligible={}, pregame_only={}, match_only={}, max_markets={})",
                mm_sport_cfg.poll_ms,
                mm_sport_cfg.event_driven_enable,
                mm_sport_cfg.event_fallback_poll_ms,
                mm_sport_cfg.ws_stale_ms,
                mm_sport_cfg.fifo_ws_gap_cancel_ms,
                mm_sport_cfg.discovery_refresh_sec,
                mm_sport_cfg.discovery_delta_refresh_sec,
                mm_sport_cfg.discovery_delta_page_budget,
                mm_sport_cfg.discovery_full_detail_cap,
                mm_sport_cfg.discovery_delta_detail_cap,
                mm_sport_cfg.rewards_page_budget,
                mm_sport_cfg.min_reward_rate_per_day,
                mm_sport_cfg.quote_size_mode.as_str(),
                mm_sport_cfg.exit_mode.as_str(),
                mm_sport_cfg.quote_size_mult,
                MM_SPORT_PAIR_BASELINE_REWARD_MULT,
                mm_sport_cfg.max_share_ratio,
                mm_sport_cfg.min_top_depth_usd,
                mm_sport_cfg.pause_after_fill_sec,
                mm_sport_cfg.no_exit_side_pause_sec,
                mm_sport_cfg.bust_window_ms,
                mm_sport_cfg.bust_shares_1s,
                mm_sport_cfg.bust_pause_min_sec,
                mm_sport_cfg.bust_pause_max_sec,
                mm_sport_cfg.ratio_breach_cancel_cooldown_ms,
                mm_sport_cfg.ratio_pause_sec,
                mm_sport_cfg.post_only,
                mm_sport_cfg.quote_expiry_min_sec,
                mm_sport_cfg.quote_expiry_max_sec,
                mm_sport_cfg.require_reward_eligible,
                mm_sport_cfg.pregame_only,
                mm_sport_cfg.match_only,
                mm_sport_cfg.max_markets
            );
            eprintln!(
                "MM Sport entry controls (sport_entry_price_mode={}, nonsport_entry_price_mode=passive, max_quote_shares={:.2}, nonsport_max_quote_shares={:.2})",
                mm_sport_cfg.entry_price_mode.as_str(),
                mm_sport_cfg.max_quote_shares,
                mm_sport_cfg.nonsport_max_quote_shares
            );
            eprintln!(
                "MM Sport non-sport guards (nonsport_end_exit_start_sec={}, min_entry_top_bid_price={:.3}, allow_sponsored_rewards={}, sponsored_reward_min_share={:.2})",
                mm_sport_cfg.nonsport_end_exit_start_sec,
                mm_sport_cfg.min_entry_top_bid_price,
                mm_sport_cfg.allow_sponsored_rewards,
                mm_sport_cfg.sponsored_reward_min_share
            );
            eprintln!(
                "MM Sport pressure controls (event_min_scan_ms={}, fresh_scan_markets_per_tick={}, order_submit_concurrency={}, size_requote_delta_pct={:.2}, quote_hold_sec=[{},{}], verbose_budget_events={})",
                mm_sport_cfg.event_min_scan_ms,
                mm_sport_cfg.fresh_scan_markets_per_tick,
                mm_sport_cfg.order_submit_concurrency,
                mm_sport_cfg.size_requote_delta_pct,
                mm_sport_cfg.quote_hold_min_sec,
                mm_sport_cfg.quote_hold_max_sec,
                mm_sport_cfg.verbose_budget_events
            );

            let api_for_mm_sport = api.clone();
            let tracking_db_for_mm_sport = tracking_db.clone();
            let polymarket_ws_for_mm_sport = polymarket_ws_state.clone();
            let mm_sport_cfg_for_loop = mm_sport_cfg.clone();
            tokio::spawn(async move {
                let mut discovered_markets: Vec<MmSportMarket> = Vec::new();
                let mut last_good_discovered_markets: Vec<MmSportMarket> = Vec::new();
                let mm_sport_discovery_snapshot_path =
                    PathBuf::from(MM_SPORT_DISCOVERY_SNAPSHOT_PATH);
                let mut discovery_snapshot_loaded = false;
                let mut last_full_discovery_ms = 0_i64;
                let mut last_delta_discovery_ms = 0_i64;
                let mut next_discovery_attempt_ms = 0_i64;
                let mut last_live_guard_prune_forced_discovery_ms = 0_i64;
                let mut discovery_backoff_ms = MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MIN_MS;
                let mut last_market_event_ms = polymarket_ws_for_mm_sport.last_market_msg_ms();
                let mut last_user_event_ms = polymarket_ws_for_mm_sport.last_user_msg_ms();
                let mut last_event_wait_timeout_log_ms = 0_i64;
                let mut wait_scope_token_ids: Vec<String> = Vec::new();
                let mut wait_scope_condition_ids: Vec<String> = Vec::new();
                let mut fill_cursor_ts_ms = chrono::Utc::now()
                    .timestamp_millis()
                    .saturating_sub(120_000);
                let mut seen_fill_event_keys: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                let mut ws_matched_by_order_id: std::collections::HashMap<String, f64> =
                    std::collections::HashMap::new();
                let mut entry_pause_until_by_condition: std::collections::HashMap<String, i64> =
                    std::collections::HashMap::new();
                let mut bust_pause_until_by_condition: std::collections::HashMap<String, i64> =
                    std::collections::HashMap::new();
                let mut ratio_pause_until_by_condition: std::collections::HashMap<String, i64> =
                    std::collections::HashMap::new();
                let mut ratio_blocked_conditions: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                let mut ratio_recovery_streak_by_condition: std::collections::HashMap<String, u8> =
                    std::collections::HashMap::new();
                let mut last_ratio_cancel_ms_by_condition: std::collections::HashMap<String, i64> =
                    std::collections::HashMap::new();
                let mut queue_guard_by_order_id: std::collections::HashMap<
                    String,
                    MmSportQueueGuard,
                > = std::collections::HashMap::new();
                let mut fifo_guard_by_order_id: std::collections::HashMap<
                    String,
                    MmSportFifoGuard,
                > = std::collections::HashMap::new();
                let mut last_fifo_guard_report_ms = 0_i64;
                let mut last_fifo_guard_report: Value = Value::Null;
                let mut no_exit_side_pause_by_token: std::collections::HashMap<
                    String,
                    MmSportNoExitSidePauseState,
                > = std::collections::HashMap::new();
                let mut last_allowance_refresh_ms_by_token: std::collections::HashMap<String, i64> =
                    std::collections::HashMap::new();
                let mut last_action_ms_by_token_side: std::collections::HashMap<String, i64> =
                    std::collections::HashMap::new();
                let mut quote_cooldown_until_by_token_side: std::collections::HashMap<String, i64> =
                    std::collections::HashMap::new();
                let mut last_quote_cooldown_skip_log_ms_by_token_side: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut quote_hold_until_by_token_side: std::collections::HashMap<String, i64> =
                    std::collections::HashMap::new();
                let mut last_quote_hold_skip_log_ms_by_token_side: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut last_no_exit_hold_log_ms_by_condition: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut last_nonsport_end_entry_halt_log_ms_by_condition:
                    std::collections::HashMap<String, i64> = std::collections::HashMap::new();
                let mut last_min_entry_top_bid_skip_log_ms_by_condition: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut last_inventory_exit_mode_log_ms_by_condition: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut order_expiry_ms_by_order_id: std::collections::HashMap<String, i64> =
                    std::collections::HashMap::new();
                let mut quote_expiry_by_condition: std::collections::HashMap<String, (i64, u64)> =
                    std::collections::HashMap::new();
                let mut expired_order_reconcile_after_ms_by_order_id: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut last_heartbeat_ms = 0_i64;
                let mut last_mm_sport_scan_ms = 0_i64;
                let mut fresh_scan_cursor = 0_usize;
                let mut fallback_exit_markets_by_condition: std::collections::HashMap<
                    String,
                    MmSportMarket,
                > = std::collections::HashMap::new();
                let mut fallback_exit_retry_after_ms_by_condition: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut last_exit_fallback_refresh_ms = 0_i64;
                let mut last_wallet_positions_snapshot_refresh_attempt_ms = 0_i64;
                let mut last_inventory_reconcile_attempt_ms = 0_i64;
                let mut orphan_cancel_retry_after_ms_by_condition: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut last_reconcile_failed_rearm_ms = 0_i64;
                let mut mm_sport_available_collateral_cached: Option<f64> = None;
                let mut mm_sport_available_collateral_cached_at_ms = 0_i64;
                let mut mm_sport_balance_error_log_ms = 0_i64;
                let mut mm_sport_allowance_zero_fallback_log_ms = 0_i64;
                let polymarket_sports_live_state_shared =
                    sports_live_guard::new_shared_sports_live_state();
                let mut last_polymarket_live_guard_log_ms_by_condition: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut live_guard_pruned_conditions_until_ms: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut holder_snapshot_cache_by_condition: std::collections::HashMap<
                    String,
                    mm_sport_holder_intel::MarketHolderSnapshot,
                > = std::collections::HashMap::new();
                let mut holder_snapshot_retry_after_ms_by_condition: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut wallet_profile_cache_by_key: std::collections::HashMap<
                    String,
                    mm_sport_holder_intel::WalletSportProfile,
                > = std::collections::HashMap::new();
                let mut wallet_profile_retry_after_ms_by_key: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut last_holder_risk_log_ms_by_condition: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut last_holder_risk_persist_ms_by_condition: std::collections::HashMap<
                    String,
                    i64,
                > = std::collections::HashMap::new();
                let mut last_watchdog_pause_reason_by_condition: std::collections::HashMap<
                    String,
                    String,
                > = std::collections::HashMap::new();
                let mut alpha_depth_skip_conditions: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                let mut depth_skip_active_conditions: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                let mut ratio_infeasible_active_conditions: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                let mut last_quote_expiration_log_by_token_side: std::collections::HashMap<
                    String,
                    (i64, u64),
                > = std::collections::HashMap::new();
                if mm_sport_cfg_for_loop.polymarket_live_guard_enable
                    && mm_sport_cfg_for_loop.polymarket_live_guard_ws_enable
                {
                    let sports_ws_state = polymarket_sports_live_state_shared.clone();
                    let sports_ws_url =
                        env_nonempty_named("EVPOLY_MM_SPORT_POLYMARKET_SPORTS_WS_URL")
                            .unwrap_or_else(|| "wss://sports-api.polymarket.com/ws".to_string());
                    tokio::spawn(sports_live_guard::run_polymarket_sports_live_ws_loop(
                        sports_ws_state,
                        sports_ws_url,
                    ));
                }

                if mm_sport_cfg_for_loop.exit_mode == mm::MmSportExitMode::NoExit {
                    match tracking_db_for_mm_sport.get_runtime_parameter_state_for_strategy(
                        STRATEGY_ID_MM_SPORT_V1,
                        MM_SPORT_NO_EXIT_SIDE_PAUSE_STATE_KEY,
                    ) {
                        Ok(Some(state)) => {
                            match serde_json::from_str::<Vec<MmSportNoExitSidePauseState>>(
                                state.value_json.as_str(),
                            ) {
                                Ok(entries) => {
                                    let now_ms = chrono::Utc::now().timestamp_millis();
                                    for entry in entries {
                                        let token_id = entry.token_id.trim();
                                        let condition_id = entry.condition_id.trim();
                                        if token_id.is_empty()
                                            || condition_id.is_empty()
                                            || entry.pause_until_ms <= now_ms
                                        {
                                            continue;
                                        }
                                        no_exit_side_pause_by_token.insert(
                                            token_id.to_string(),
                                            MmSportNoExitSidePauseState {
                                                token_id: token_id.to_string(),
                                                condition_id: condition_id.to_string(),
                                                pause_until_ms: entry.pause_until_ms,
                                            },
                                        );
                                    }
                                    log_event(
                                        "mm_sport_no_exit_side_pause_restore",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "exit_mode": mm_sport_cfg_for_loop.exit_mode.as_str(),
                                            "restored_count": no_exit_side_pause_by_token.len(),
                                            "token_ids": no_exit_side_pause_by_token
                                                .keys()
                                                .take(10)
                                                .cloned()
                                                .collect::<Vec<_>>()
                                        }),
                                    );
                                    mm_sport_persist_no_exit_side_pauses(
                                        &tracking_db_for_mm_sport,
                                        &no_exit_side_pause_by_token,
                                    );
                                }
                                Err(err) => {
                                    log_event(
                                        "mm_sport_no_exit_side_pause_restore_failed",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "error": err.to_string()
                                        }),
                                    );
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            log_event(
                                "mm_sport_no_exit_side_pause_restore_failed",
                                json!({
                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                    "error": err.to_string()
                                }),
                            );
                        }
                    }
                }
                log_event(
                    "mm_sport_exit_mode_boot",
                    json!({
                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                        "exit_mode": mm_sport_cfg_for_loop.exit_mode.as_str(),
                        "no_exit_side_pause_sec": mm_sport_cfg_for_loop.no_exit_side_pause_sec,
                        "restored_no_exit_side_pauses": no_exit_side_pause_by_token.len()
                    }),
                );

                loop {
                    let loop_now_ms = chrono::Utc::now().timestamp_millis();
                    if mm_sport_cfg_for_loop.event_driven_enable && api_for_mm_sport.ws_enabled() {
                        let scoped_wait_enabled = !wait_scope_token_ids.is_empty();
                        let wait_result = tokio::time::timeout(
                            tokio::time::Duration::from_millis(
                                mm_sport_cfg_for_loop.event_fallback_poll_ms,
                            ),
                            async {
                                tokio::select! {
                                    market_updated_ms = async {
                                        if scoped_wait_enabled {
                                            polymarket_ws_for_mm_sport
                                                .wait_for_market_update_after_for_tokens(
                                                    last_market_event_ms,
                                                    wait_scope_token_ids.as_slice(),
                                                )
                                                .await
                                        } else {
                                            polymarket_ws_for_mm_sport
                                                .wait_for_market_update_after(last_market_event_ms)
                                                .await
                                        }
                                    } => (true, market_updated_ms),
                                    user_updated_ms = polymarket_ws_for_mm_sport
                                        .wait_for_user_update_after(last_user_event_ms) => (false, user_updated_ms),
                                }
                            },
                        )
                        .await;
                        match wait_result {
                            Ok((is_market_event, updated_ms)) => {
                                if is_market_event {
                                    last_market_event_ms = updated_ms;
                                } else {
                                    last_user_event_ms = updated_ms;
                                }
                            }
                            Err(_) => {
                                if loop_now_ms.saturating_sub(last_event_wait_timeout_log_ms)
                                    >= 30_000
                                {
                                    last_event_wait_timeout_log_ms = loop_now_ms;
                                    log_event(
                                        "mm_sport_event_wait_timeout_poll_fallback",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "fallback_poll_ms": mm_sport_cfg_for_loop.event_fallback_poll_ms,
                                            "last_market_event_ms": last_market_event_ms,
                                            "last_user_event_ms": last_user_event_ms,
                                            "scoped_wait_enabled": scoped_wait_enabled,
                                            "scope_token_count": wait_scope_token_ids.len(),
                                            "scope_market_count": wait_scope_condition_ids.len()
                                        }),
                                    );
                                }
                            }
                        }
                    } else {
                        tokio::time::sleep(tokio::time::Duration::from_millis(
                            mm_sport_cfg_for_loop.poll_ms,
                        ))
                        .await;
                    }

                    if mm_sport_cfg_for_loop.event_driven_enable && api_for_mm_sport.ws_enabled() {
                        let min_scan_ms = i64::try_from(mm_sport_cfg_for_loop.event_min_scan_ms)
                            .ok()
                            .unwrap_or(1_000)
                            .max(0);
                        let gate_now_ms = chrono::Utc::now().timestamp_millis();
                        let elapsed_ms = gate_now_ms.saturating_sub(last_mm_sport_scan_ms);
                        let wait_ms = min_scan_ms.saturating_sub(elapsed_ms);
                        if wait_ms > 0 {
                            tokio::time::sleep(tokio::time::Duration::from_millis(wait_ms as u64))
                                .await;
                        }
                    }

                    let now_ms = chrono::Utc::now().timestamp_millis();
                    last_mm_sport_scan_ms = now_ms;
                    let mut holder_snapshot_refresh_budget =
                        mm_sport_holder_intel::HOLDER_REFRESH_BUDGET_PER_LOOP;
                    let mut wallet_profile_refresh_budget =
                        mm_sport_holder_intel::WALLET_PROFILE_REFRESH_BUDGET_PER_LOOP;
                    quote_expiry_by_condition
                        .retain(|_, (expiration_ms, _)| *expiration_ms > now_ms);
                    last_quote_expiration_log_by_token_side
                        .retain(|_, (expiration_ms, _)| *expiration_ms > now_ms);
                    quote_cooldown_until_by_token_side.retain(|_, until_ms| *until_ms > now_ms);
                    last_quote_cooldown_skip_log_ms_by_token_side.retain(|key, _| {
                        quote_cooldown_until_by_token_side.contains_key(key.as_str())
                    });
                    quote_hold_until_by_token_side.retain(|_, until_ms| *until_ms > now_ms);
                    last_quote_hold_skip_log_ms_by_token_side
                        .retain(|key, _| quote_hold_until_by_token_side.contains_key(key.as_str()));
                    if now_ms.saturating_sub(last_reconcile_failed_rearm_ms) >= 60_000 {
                        last_reconcile_failed_rearm_ms = now_ms;
                        if let Ok(rows) = tracking_db_for_mm_sport
                            .list_reconcile_pending_orders_retry(128, 300_000, 172_800)
                        {
                            let mut restored_open = 0_u64;
                            let mut terminal = 0_u64;
                            let mut stale = 0_u64;
                            let mut unresolved = 0_u64;
                            for row in rows {
                                if !row
                                    .strategy_id
                                    .eq_ignore_ascii_case(STRATEGY_ID_MM_SPORT_V1)
                                    || !row.status.eq_ignore_ascii_case("RECONCILE_FAILED")
                                {
                                    continue;
                                }
                                let order_id = row.order_id.trim();
                                if order_id.is_empty() {
                                    continue;
                                }
                                if !mm_sport_is_exchange_order_id(order_id) {
                                    if tracking_db_for_mm_sport
                                        .update_pending_order_status(order_id, "CANCELED")
                                        .is_ok()
                                    {
                                        terminal = terminal.saturating_add(1);
                                    }
                                    continue;
                                }
                                match api_for_mm_sport.get_order(order_id).await {
                                    Ok(order_status) => {
                                        let matched = f64::try_from(order_status.size_matched)
                                            .ok()
                                            .unwrap_or(0.0)
                                            .max(0.0);
                                        let matched_price = f64::try_from(order_status.price)
                                            .ok()
                                            .filter(|value| value.is_finite() && *value > 0.0);
                                        if let Some(terminal_status) =
                                            mm_pending_terminal_status(&order_status.status)
                                        {
                                            let fill_persisted =
                                                matches!(terminal_status, "FILLED" | "CANCELED")
                                                    && matched > 0.0
                                                    && mm_sport_record_fill_from_pending(
                                                        &tracking_db_for_mm_sport,
                                                        &row,
                                                        matched,
                                                        matched_price,
                                                        "mm_sport_reconcile_terminal_lookup",
                                                    );
                                            if !fill_persisted {
                                                let _ = tracking_db_for_mm_sport
                                                    .update_pending_order_status(
                                                        order_id,
                                                        terminal_status,
                                                    );
                                            }
                                            if terminal_status.eq_ignore_ascii_case("STALE") {
                                                stale = stale.saturating_add(1);
                                            } else {
                                                terminal = terminal.saturating_add(1);
                                            }
                                        } else if tracking_db_for_mm_sport
                                            .update_pending_order_status(order_id, "OPEN")
                                            .is_ok()
                                        {
                                            restored_open = restored_open.saturating_add(1);
                                        }
                                    }
                                    Err(err) => {
                                        let err_text = err.to_string();
                                        if mm_order_lookup_error_is_terminal(err_text.as_str()) {
                                            if tracking_db_for_mm_sport
                                                .update_pending_order_status(order_id, "STALE")
                                                .is_ok()
                                            {
                                                stale = stale.saturating_add(1);
                                            }
                                        } else {
                                            unresolved = unresolved.saturating_add(1);
                                        }
                                    }
                                }
                            }
                            if restored_open > 0 || terminal > 0 || stale > 0 || unresolved > 0 {
                                log_event(
                                    "mm_sport_reconcile_uncertain_orders_resolved",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "restored_open_count": restored_open,
                                        "terminal_count": terminal,
                                        "stale_count": stale,
                                        "unresolved_count": unresolved
                                    }),
                                );
                            }
                        }
                    }
                    let full_refresh_interval_ms = i64::try_from(
                        mm_sport_cfg_for_loop
                            .discovery_refresh_sec
                            .saturating_mul(1_000),
                    )
                    .ok()
                    .unwrap_or(3_600_000);
                    let delta_refresh_interval_ms = i64::try_from(
                        mm_sport_cfg_for_loop
                            .discovery_delta_refresh_sec
                            .saturating_mul(1_000),
                    )
                    .ok()
                    .unwrap_or(600_000);
                    if !discovery_snapshot_loaded && last_good_discovered_markets.is_empty() {
                        discovery_snapshot_loaded = true;
                        match mm_sport_load_discovery_snapshot(
                            mm_sport_discovery_snapshot_path.as_path(),
                            mm_sport_cfg_for_loop.as_ref(),
                            now_ms,
                        ) {
                            Ok(snapshot_markets) => {
                                let snapshot_market_count = snapshot_markets.len();
                                let snapshot_sports = snapshot_markets
                                    .iter()
                                    .filter(|market| market.is_sports_market)
                                    .count();
                                discovered_markets = snapshot_markets.clone();
                                last_good_discovered_markets = snapshot_markets;
                                log_event(
                                    "mm_sport_discovery_snapshot_loaded",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "path": MM_SPORT_DISCOVERY_SNAPSHOT_PATH,
                                        "market_count": snapshot_market_count,
                                        "selected_sports": snapshot_sports
                                    }),
                                );
                            }
                            Err(err) => {
                                log_event(
                                    "mm_sport_discovery_snapshot_load_skipped",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "path": MM_SPORT_DISCOVERY_SNAPSHOT_PATH,
                                        "reason": err.to_string()
                                    }),
                                );
                            }
                        }
                    }
                    let should_full_discovery = discovered_markets.is_empty()
                        || last_full_discovery_ms <= 0
                        || now_ms.saturating_sub(last_full_discovery_ms)
                            >= full_refresh_interval_ms;
                    let should_delta_discovery = !should_full_discovery
                        && (last_delta_discovery_ms <= 0
                            || now_ms.saturating_sub(last_delta_discovery_ms)
                                >= delta_refresh_interval_ms);
                    let should_refresh_discovery = now_ms >= next_discovery_attempt_ms
                        && (should_full_discovery || should_delta_discovery);
                    if should_refresh_discovery {
                        let discovery_mode = if should_full_discovery {
                            "full"
                        } else {
                            "delta"
                        };
                        let rewards_page_budget = if should_full_discovery {
                            mm_sport_cfg_for_loop.rewards_page_budget
                        } else {
                            mm_sport_cfg_for_loop.discovery_delta_page_budget
                        };
                        let discovery_detail_cap = if should_full_discovery {
                            mm_sport_cfg_for_loop.discovery_full_detail_cap
                        } else {
                            mm_sport_cfg_for_loop.discovery_delta_detail_cap
                        };
                        match mm_sport_discover_markets(
                            &api_for_mm_sport,
                            mm_sport_cfg_for_loop.as_ref(),
                            discovery_mode,
                            rewards_page_budget,
                            discovery_detail_cap,
                            last_good_discovered_markets.is_empty(),
                        )
                        .await
                        {
                            Ok((markets, discovery_report)) => {
                                let (markets, live_guard_pruned_market_count) =
                                    mm_sport_filter_recently_pruned_markets(
                                        markets,
                                        &mut live_guard_pruned_conditions_until_ms,
                                        now_ms,
                                    );
                                let selected_market_count = markets.len();
                                let mut using_cached_markets = false;
                                let mut degraded_discovery = false;
                                let next_discovered_markets = if selected_market_count > 0 {
                                    degraded_discovery = mm_sport_discovery_result_looks_degraded(
                                        &discovery_report,
                                        selected_market_count,
                                        last_good_discovered_markets.len(),
                                    );
                                    if degraded_discovery
                                        && !last_good_discovered_markets.is_empty()
                                    {
                                        using_cached_markets = true;
                                        discovery_backoff_ms =
                                            (discovery_backoff_ms.saturating_mul(2)).clamp(
                                                MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MIN_MS,
                                                MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MAX_MS,
                                            );
                                        next_discovery_attempt_ms =
                                            now_ms.saturating_add(discovery_backoff_ms);
                                        last_good_discovered_markets.clone()
                                    } else if mm_sport_discovery_report_needs_retry(
                                        &discovery_report,
                                    ) && last_good_discovered_markets.is_empty()
                                    {
                                        degraded_discovery = true;
                                        discovery_backoff_ms =
                                            (discovery_backoff_ms.saturating_mul(2)).clamp(
                                                MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MIN_MS,
                                                MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MAX_MS,
                                            );
                                        next_discovery_attempt_ms =
                                            now_ms.saturating_add(discovery_backoff_ms);
                                        log_event(
                                            "mm_sport_degraded_fallback_discovery_used",
                                            json!({
                                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                "market_count": selected_market_count,
                                                "rewards_source": discovery_report.rewards_source.as_str(),
                                                "rewards_fallback_used": discovery_report.rewards_fallback_used,
                                                "next_discovery_attempt_ms": next_discovery_attempt_ms,
                                                "discovery_backoff_ms": discovery_backoff_ms
                                            }),
                                        );
                                        markets
                                    } else {
                                        let merged_markets = if should_delta_discovery
                                            && !last_good_discovered_markets.is_empty()
                                        {
                                            let pruned_condition_ids =
                                                live_guard_pruned_conditions_until_ms
                                                    .keys()
                                                    .cloned()
                                                    .collect::<std::collections::HashSet<_>>();
                                            mm_sport_merge_market_cache(
                                                last_good_discovered_markets.as_slice(),
                                                markets,
                                                mm_sport_cfg_for_loop.max_markets,
                                                &pruned_condition_ids,
                                            )
                                        } else {
                                            markets
                                        };
                                        if should_full_discovery {
                                            last_full_discovery_ms = now_ms;
                                        }
                                        last_delta_discovery_ms = now_ms;
                                        last_good_discovered_markets = merged_markets.clone();
                                        if let Err(err) = mm_sport_write_discovery_snapshot(
                                            mm_sport_discovery_snapshot_path.as_path(),
                                            mm_sport_cfg_for_loop.as_ref(),
                                            merged_markets.as_slice(),
                                            &discovery_report,
                                            now_ms,
                                        ) {
                                            log_event(
                                                "mm_sport_discovery_snapshot_write_failed",
                                                json!({
                                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                    "path": MM_SPORT_DISCOVERY_SNAPSHOT_PATH,
                                                    "error": err.to_string()
                                                }),
                                            );
                                        } else if mm_sport_discovery_snapshot_write_allowed(
                                            &discovery_report,
                                            merged_markets.as_slice(),
                                        ) {
                                            log_event(
                                                "mm_sport_discovery_snapshot_written",
                                                json!({
                                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                    "path": MM_SPORT_DISCOVERY_SNAPSHOT_PATH,
                                                    "market_count": merged_markets.len(),
                                                    "selected_sports": discovery_report.selected_sports,
                                                    "rewards_rows": discovery_report.rewards_rows
                                                }),
                                            );
                                        }
                                        discovery_backoff_ms =
                                            MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MIN_MS;
                                        next_discovery_attempt_ms =
                                            mm_sport_next_discovery_attempt_after_success(
                                                now_ms,
                                                last_full_discovery_ms,
                                                full_refresh_interval_ms,
                                                delta_refresh_interval_ms,
                                            );
                                        merged_markets
                                    }
                                } else {
                                    let fallback_markets =
                                        if discovery_report.sponsored_reward_filter_failed {
                                            Vec::new()
                                        } else if !last_good_discovered_markets.is_empty() {
                                            using_cached_markets = true;
                                            last_good_discovered_markets.clone()
                                        } else {
                                            Vec::new()
                                        };
                                    let had_detail_failure = discovery_report.clob_detail_error > 0
                                        || discovery_report.gamma_fallback_error > 0
                                        || discovery_report.rewards_fallback_used;
                                    let had_rate_limit =
                                        discovery_report.clob_detail_rate_limited > 0;
                                    let had_sponsored_filter_failure =
                                        discovery_report.sponsored_reward_filter_failed;
                                    if had_detail_failure
                                        || had_rate_limit
                                        || had_sponsored_filter_failure
                                    {
                                        discovery_backoff_ms =
                                            (discovery_backoff_ms.saturating_mul(2)).clamp(
                                                MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MIN_MS,
                                                MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MAX_MS,
                                            );
                                        next_discovery_attempt_ms =
                                            now_ms.saturating_add(discovery_backoff_ms);
                                    } else {
                                        if should_full_discovery {
                                            last_full_discovery_ms = now_ms;
                                        }
                                        last_delta_discovery_ms = now_ms;
                                        discovery_backoff_ms =
                                            MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MIN_MS;
                                        next_discovery_attempt_ms =
                                            mm_sport_next_discovery_attempt_after_success(
                                                now_ms,
                                                last_full_discovery_ms,
                                                full_refresh_interval_ms,
                                                delta_refresh_interval_ms,
                                            );
                                    }
                                    fallback_markets
                                };
                                let alpha_request_market_count = next_discovered_markets.len();
                                if alpha_request_market_count > 0 {
                                    alpha_depth_skip_conditions.clear();
                                    log_event(
                                        "mm_sport_alpha_depth_skip_refresh",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "enabled": mm_sport_depth_skip_alpha_enabled(),
                                            "ok": true,
                                            "request_market_count": alpha_request_market_count,
                                            "skipped_market_count": 0,
                                            "depth_floor_usd": MM_SPORT_LOW_DEPTH_FLOOR_USD,
                                            "discovery_mode": discovery_mode,
                                            "using_cached_markets": using_cached_markets,
                                            "degraded_discovery": degraded_discovery,
                                            "next_discovery_attempt_ms": next_discovery_attempt_ms
                                        }),
                                    );
                                } else {
                                    alpha_depth_skip_conditions.clear();
                                }
                                discovered_markets = next_discovered_markets;
                                let mut scope_token_ids: std::collections::HashSet<String> =
                                    std::collections::HashSet::new();
                                let mut scope_condition_ids: std::collections::HashSet<String> =
                                    std::collections::HashSet::new();
                                for market in &discovered_markets {
                                    if !market.up_token_id.trim().is_empty() {
                                        scope_token_ids
                                            .insert(market.up_token_id.trim().to_string());
                                    }
                                    if !market.down_token_id.trim().is_empty() {
                                        scope_token_ids
                                            .insert(market.down_token_id.trim().to_string());
                                    }
                                    if !market.condition_id.trim().is_empty() {
                                        scope_condition_ids
                                            .insert(market.condition_id.trim().to_string());
                                    }
                                }
                                wait_scope_token_ids =
                                    scope_token_ids.into_iter().collect::<Vec<_>>();
                                wait_scope_token_ids.sort();
                                wait_scope_condition_ids =
                                    scope_condition_ids.into_iter().collect::<Vec<_>>();
                                wait_scope_condition_ids.sort();
                                polymarket_ws_for_mm_sport.set_subscription_scope_targets(
                                    STRATEGY_ID_MM_SPORT_V1,
                                    wait_scope_token_ids.as_slice(),
                                    wait_scope_condition_ids.as_slice(),
                                );
                                log_event(
                                    "mm_sport_discovery_refresh",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "discovery_route": mm_sport_cfg_for_loop.discovery_route.as_str(),
                                        "market_count": discovered_markets.len(),
                                        "selected_market_count": selected_market_count,
                                        "using_cached_markets": using_cached_markets,
                                        "scope_token_count": wait_scope_token_ids.len(),
                                        "scope_market_count": wait_scope_condition_ids.len(),
                                        "min_reward_rate_per_day": mm_sport_cfg_for_loop.min_reward_rate_per_day,
                                        "refresh_interval_ms": if should_full_discovery { full_refresh_interval_ms } else { delta_refresh_interval_ms },
                                        "next_discovery_attempt_ms": next_discovery_attempt_ms,
                                        "discovery_backoff_ms": discovery_backoff_ms,
                                        "rewards_rows": discovery_report.rewards_rows,
                                        "skipped_low_reward_rate": discovery_report.skipped_low_reward_rate,
                                        "skipped_inactive_or_closed": discovery_report.skipped_inactive_or_closed,
                                        "skipped_sports": discovery_report.skipped_sports,
                                        "skipped_non_sports": discovery_report.skipped_non_sports,
                                        "skipped_non_match": discovery_report.skipped_non_match,
                                        "skipped_not_pregame": discovery_report.skipped_not_pregame,
                                        "skipped_missing_start_time": discovery_report.skipped_missing_start_time,
                                        "skipped_missing_end_time": discovery_report.skipped_missing_end_time,
                                        "skipped_sponsored_reward": discovery_report.skipped_sponsored_reward,
                                        "sponsored_reward_filter_failed": discovery_report.sponsored_reward_filter_failed,
                                        "sponsored_reward_blocked_conditions": discovery_report.sponsored_reward_condition_ids.len(),
                                        "skipped_not_reward_eligible": discovery_report.skipped_not_reward_eligible,
                                        "skipped_reward_min_shares_cap": discovery_report.skipped_reward_min_shares_cap,
                                        "skipped_recent_live_guard_pruned": live_guard_pruned_market_count,
                                        "skipped_blocked_sport_league": discovery_report.skipped_blocked_sport_league,
                                        "skipped_blocked_competition_level": discovery_report.skipped_blocked_competition_level,
                                        "skipped_not_allowed_sport_league": discovery_report.skipped_not_allowed_sport_league,
                                        "skipped_not_allowlisted_market": discovery_report.skipped_not_allowlisted_market,
                                        "skipped_missing_tokens": discovery_report.skipped_missing_tokens,
                                        "clob_detail_ok": discovery_report.clob_detail_ok,
                                        "clob_detail_error": discovery_report.clob_detail_error,
                                        "clob_detail_rate_limited": discovery_report.clob_detail_rate_limited,
                                        "gamma_fallback_ok": discovery_report.gamma_fallback_ok,
                                        "gamma_fallback_error": discovery_report.gamma_fallback_error,
                                        "selected_sports": discovery_report.selected_sports,
                                        "selected_nonsports": discovery_report.selected_nonsports,
                                        "deduped_conditions": discovery_report.deduped_conditions,
                                        "selected_via_gamma_fallback": discovery_report.selected_via_gamma_fallback
                                    }),
                                );
                                log_event(
                                    "mm_sport_discovery_refresh_metadata",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "discovery_mode": discovery_report.discovery_mode.as_str(),
                                        "rewards_source": discovery_report.rewards_source.as_str(),
                                        "rewards_fallback_used": discovery_report.rewards_fallback_used,
                                        "rewards_page_budget": discovery_report.rewards_page_budget,
                                        "rewards_api_skipped_pages": discovery_report.rewards_api_skipped_pages,
                                        "rewards_api_partial_due_to_error": discovery_report.rewards_api_partial_due_to_error,
                                        "rewards_api_attempts_exhausted": discovery_report.rewards_api_attempts_exhausted,
                                        "detail_candidate_rows": discovery_report.detail_candidate_rows,
                                        "discovery_detail_cap": discovery_detail_cap,
                                        "skipped_detail_cap": discovery_report.skipped_detail_cap,
                                        "degraded_discovery": degraded_discovery,
                                        "full_refresh_interval_ms": full_refresh_interval_ms,
                                        "delta_refresh_interval_ms": delta_refresh_interval_ms,
                                        "next_discovery_attempt_ms": next_discovery_attempt_ms
                                    }),
                                );
                                if discovery_report.clob_detail_rate_limited > 0 {
                                    log_event(
                                        "mm_sport_discovery_rate_limited",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "clob_detail_rate_limited": discovery_report.clob_detail_rate_limited,
                                            "clob_detail_error": discovery_report.clob_detail_error,
                                            "gamma_fallback_ok": discovery_report.gamma_fallback_ok,
                                            "rate_limited_condition_ids": discovery_report.rate_limited_condition_ids,
                                            "next_discovery_attempt_ms": next_discovery_attempt_ms,
                                            "discovery_backoff_ms": discovery_backoff_ms,
                                        }),
                                    );
                                }
                            }
                            Err(e) => {
                                let rate_limited =
                                    mm_sport_error_looks_rate_limited(e.to_string().as_str());
                                discovery_backoff_ms = (discovery_backoff_ms.saturating_mul(2))
                                    .clamp(
                                        MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MIN_MS,
                                        MM_SPORT_DISCOVERY_EMPTY_BACKOFF_MAX_MS,
                                    );
                                next_discovery_attempt_ms =
                                    now_ms.saturating_add(discovery_backoff_ms);
                                if !last_good_discovered_markets.is_empty() {
                                    discovered_markets = last_good_discovered_markets.clone();
                                }
                                log_event(
                                    "mm_sport_discovery_error",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "discovery_mode": discovery_mode,
                                        "rewards_page_budget": rewards_page_budget,
                                        "error": e.to_string(),
                                        "rate_limited": rate_limited,
                                        "next_discovery_attempt_ms": next_discovery_attempt_ms,
                                        "discovery_backoff_ms": discovery_backoff_ms,
                                        "cached_market_count": last_good_discovered_markets.len(),
                                    }),
                                );
                            }
                        }
                    }

                    let mut no_exit_side_pause_state_dirty = false;
                    if let Ok(fill_events) = tracking_db_for_mm_sport
                        .list_strategy_fill_events_since(
                            STRATEGY_ID_MM_SPORT_V1,
                            fill_cursor_ts_ms.saturating_sub(1_000),
                            10_000,
                        )
                    {
                        let mut paused_conditions = std::collections::HashSet::new();
                        let mut paused_tokens_by_condition: std::collections::HashMap<
                            String,
                            std::collections::HashSet<String>,
                        > = std::collections::HashMap::new();
                        for event in fill_events {
                            fill_cursor_ts_ms = fill_cursor_ts_ms.max(event.ts_ms);
                            if !seen_fill_event_keys.insert(event.event_key.clone()) {
                                continue;
                            }
                            let inventory_increasing_fill = event.side.eq_ignore_ascii_case("BUY")
                                && event.event_type.eq_ignore_ascii_case("ENTRY_FILL");
                            if !inventory_increasing_fill {
                                continue;
                            }
                            let condition_id = event.condition_id.trim();
                            if condition_id.is_empty() {
                                continue;
                            }
                            let token_id = event.token_id.trim();
                            if mm_sport_cfg_for_loop.exit_mode == mm::MmSportExitMode::NoExit {
                                if token_id.is_empty() {
                                    continue;
                                }
                                let pause_until = event.ts_ms.saturating_add(
                                    i64::try_from(
                                        mm_sport_cfg_for_loop
                                            .no_exit_side_pause_sec
                                            .saturating_mul(1_000),
                                    )
                                    .ok()
                                    .unwrap_or(3_600_000),
                                );
                                let previous_pause_until = no_exit_side_pause_by_token
                                    .get(token_id)
                                    .map(|state| state.pause_until_ms)
                                    .unwrap_or(0);
                                if pause_until > previous_pause_until {
                                    no_exit_side_pause_by_token.insert(
                                        token_id.to_string(),
                                        MmSportNoExitSidePauseState {
                                            token_id: token_id.to_string(),
                                            condition_id: condition_id.to_string(),
                                            pause_until_ms: pause_until,
                                        },
                                    );
                                    no_exit_side_pause_state_dirty = true;
                                }
                                paused_tokens_by_condition
                                    .entry(condition_id.to_string())
                                    .or_default()
                                    .insert(token_id.to_string());
                                log_event(
                                    "mm_sport_no_exit_side_pause_set",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": condition_id,
                                        "token_id": token_id,
                                        "fill_source": "trade_events",
                                        "fill_ts_ms": event.ts_ms,
                                        "pause_until_ms": pause_until,
                                        "pause_sec": mm_sport_cfg_for_loop.no_exit_side_pause_sec,
                                        "extended": previous_pause_until > 0
                                    }),
                                );
                            } else {
                                let pause_until = event.ts_ms.saturating_add(
                                    i64::try_from(
                                        mm_sport_cfg_for_loop
                                            .pause_after_fill_sec
                                            .saturating_mul(1_000),
                                    )
                                    .ok()
                                    .unwrap_or(900_000),
                                );
                                let entry = entry_pause_until_by_condition
                                    .entry(condition_id.to_string())
                                    .or_insert(0);
                                if pause_until > *entry {
                                    *entry = pause_until;
                                }
                                paused_conditions.insert(condition_id.to_string());
                                log_event(
                                    "mm_sport_market_paused_on_fill",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": condition_id,
                                        "token_id": event.token_id,
                                        "side": event.side,
                                        "event_type": event.event_type,
                                        "fill_ts_ms": event.ts_ms,
                                        "pause_until_ms": pause_until
                                    }),
                                );
                            }
                        }
                        for condition_id in paused_conditions {
                            if let Ok(rows) = tracking_db_for_mm_sport
                                .list_open_pending_orders_for_strategy_condition(
                                    STRATEGY_ID_MM_SPORT_V1,
                                    condition_id.as_str(),
                                )
                            {
                                let buy_rows = rows
                                    .into_iter()
                                    .filter(|row| row.side.eq_ignore_ascii_case("BUY"))
                                    .collect::<Vec<_>>();
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    buy_rows.as_slice(),
                                )
                                .await;
                            }
                        }
                        for (condition_id, paused_tokens) in paused_tokens_by_condition {
                            if let Ok(rows) = tracking_db_for_mm_sport
                                .list_open_pending_orders_for_strategy_condition(
                                    STRATEGY_ID_MM_SPORT_V1,
                                    condition_id.as_str(),
                                )
                            {
                                let buy_rows = rows
                                    .into_iter()
                                    .filter(|row| {
                                        row.side.eq_ignore_ascii_case("BUY")
                                            && paused_tokens.contains(row.token_id.as_str())
                                    })
                                    .collect::<Vec<_>>();
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    buy_rows.as_slice(),
                                )
                                .await;
                            }
                        }
                    }
                    if seen_fill_event_keys.len() > 250_000 {
                        seen_fill_event_keys.clear();
                    }

                    entry_pause_until_by_condition.retain(|_, until| *until > now_ms);
                    bust_pause_until_by_condition.retain(|_, until| *until > now_ms);
                    ratio_pause_until_by_condition.retain(|_, until| *until > now_ms);
                    live_guard_pruned_conditions_until_ms.retain(|_, until| *until > now_ms);
                    let expired_no_exit_side_pauses = no_exit_side_pause_by_token
                        .iter()
                        .filter(|(_, state)| state.pause_until_ms <= now_ms)
                        .map(|(token_id, state)| (token_id.clone(), state.clone()))
                        .collect::<Vec<_>>();
                    if !expired_no_exit_side_pauses.is_empty() {
                        for (token_id, state) in &expired_no_exit_side_pauses {
                            no_exit_side_pause_by_token.remove(token_id.as_str());
                            log_event(
                                "mm_sport_no_exit_side_pause_expired",
                                json!({
                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                    "condition_id": state.condition_id,
                                    "token_id": token_id,
                                    "pause_until_ms": state.pause_until_ms
                                }),
                            );
                        }
                        no_exit_side_pause_state_dirty = true;
                    }
                    last_ratio_cancel_ms_by_condition.retain(|_, last_cancel_ms| {
                        now_ms.saturating_sub(*last_cancel_ms) <= 86_400_000
                    });
                    ratio_recovery_streak_by_condition
                        .retain(|condition_id, _| ratio_blocked_conditions.contains(condition_id));

                    let snapshot_refresh_interval_ms =
                        mm_wallet_positions_snapshot_refresh_interval_ms();
                    if now_ms.saturating_sub(last_wallet_positions_snapshot_refresh_attempt_ms)
                        >= snapshot_refresh_interval_ms
                    {
                        last_wallet_positions_snapshot_refresh_attempt_ms = now_ms;
                        if let Err(e) = mm_sport_refresh_wallet_positions_snapshot(
                            &api_for_mm_sport,
                            tracking_db_for_mm_sport.as_ref(),
                            "mm_sport_inventory_exit",
                        )
                        .await
                        {
                            log_event(
                                "wallet_positions_snapshot_refresh_failed",
                                json!({
                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                    "reason": "mm_sport_inventory_exit",
                                    "error": e.to_string()
                                }),
                            );
                        }
                    }

                    let mut inventory_by_token: std::collections::HashMap<String, f64> =
                        std::collections::HashMap::new();
                    let mut inventory_condition_ids: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    if let Ok(rows) = tracking_db_for_mm_sport
                        .list_open_position_inventory_by_strategy(STRATEGY_ID_MM_SPORT_V1, 20_000)
                    {
                        for row in rows {
                            let condition_id = row.condition_id.trim();
                            let token_id = row.token_id.trim();
                            if condition_id.is_empty()
                                || token_id.is_empty()
                                || !row.net_units.is_finite()
                            {
                                continue;
                            }
                            let net_units = row.net_units.max(0.0);
                            if net_units <= 0.0 {
                                continue;
                            }
                            inventory_condition_ids.insert(condition_id.to_string());
                            let entry = inventory_by_token
                                .entry(token_id.to_string())
                                .or_insert(0.0);
                            *entry += net_units;
                        }
                    }
                    if let Ok(rows) = tracking_db_for_mm_sport
                        .list_mm_wallet_inventory_fallback_by_strategy(
                            STRATEGY_ID_MM_SPORT_V1,
                            20_000,
                        )
                    {
                        let mut fallback_condition_ids = std::collections::HashSet::new();
                        let mut fallback_token_count = 0_u64;
                        for row in rows {
                            let condition_id = row.condition_id.trim();
                            let token_id = row.token_id.trim();
                            if condition_id.is_empty()
                                || token_id.is_empty()
                                || !row.wallet_shares.is_finite()
                            {
                                continue;
                            }
                            let wallet_shares = row.wallet_shares.max(0.0);
                            if wallet_shares <= 0.0 {
                                continue;
                            }
                            inventory_condition_ids.insert(condition_id.to_ascii_lowercase());
                            let entry = inventory_by_token
                                .entry(token_id.to_string())
                                .or_insert(0.0);
                            if wallet_shares > *entry + 1e-9 {
                                *entry = wallet_shares;
                                fallback_condition_ids.insert(condition_id.to_ascii_lowercase());
                                fallback_token_count = fallback_token_count.saturating_add(1);
                            }
                        }
                        if fallback_token_count > 0 {
                            log_event(
                                "mm_sport_wallet_inventory_fallback_applied",
                                json!({
                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                    "condition_count": fallback_condition_ids.len(),
                                    "token_count": fallback_token_count,
                                    "condition_ids": fallback_condition_ids.into_iter().take(10).collect::<Vec<_>>()
                                }),
                            );
                        }
                    }
                    let discovered_condition_ids = discovered_markets
                        .iter()
                        .map(|market| market.condition_id.to_ascii_lowercase())
                        .collect::<std::collections::HashSet<_>>();
                    fallback_exit_retry_after_ms_by_condition
                        .retain(|condition_id, _| inventory_condition_ids.contains(condition_id));
                    for condition_id in &inventory_condition_ids {
                        if discovered_condition_ids.contains(&condition_id.to_ascii_lowercase()) {
                            fallback_exit_markets_by_condition.remove(condition_id);
                            fallback_exit_retry_after_ms_by_condition.remove(condition_id);
                            continue;
                        }
                        if fallback_exit_markets_by_condition.contains_key(condition_id) {
                            continue;
                        }
                        if fallback_exit_retry_after_ms_by_condition
                            .get(condition_id)
                            .map(|retry_after_ms| *retry_after_ms > now_ms)
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        let details = match api_for_mm_sport
                            .get_market_via_proxy_pool(condition_id.as_str())
                            .await
                        {
                            Ok(value) => value,
                            Err(e) => {
                                let err_text = e.to_string();
                                let retry_ms =
                                    if mm_sport_error_looks_rate_limited(err_text.as_str()) {
                                        MM_SPORT_EXIT_FALLBACK_IMMEDIATE_RATE_LIMIT_RETRY_MS
                                    } else {
                                        MM_SPORT_EXIT_FALLBACK_IMMEDIATE_RETRY_MS
                                    };
                                fallback_exit_retry_after_ms_by_condition.insert(
                                    condition_id.to_string(),
                                    now_ms.saturating_add(retry_ms),
                                );
                                log_event(
                                    "mm_sport_exit_fallback_market_hydrate_failed",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": condition_id,
                                        "retry_ms": retry_ms,
                                        "error": err_text
                                    }),
                                );
                                continue;
                            }
                        };
                        if !details.active || details.closed || !details.accepting_orders {
                            fallback_exit_retry_after_ms_by_condition.insert(
                                condition_id.to_string(),
                                now_ms.saturating_add(MM_SPORT_EXIT_FALLBACK_IMMEDIATE_RETRY_MS),
                            );
                            continue;
                        }
                        let is_sports_market = mm_sport_is_sports_market(
                            details.tags.as_slice(),
                            details.market_slug.as_str(),
                            details.market_slug.as_str(),
                            None,
                        );
                        let game_start_ts_ms =
                            mm_sport_game_start_ts_ms_from_clob(&details).unwrap_or(0);
                        let (up_token_id, down_token_id) =
                            match mm_sport_extract_binary_token_ids(&details.tokens) {
                                Some(value) => value,
                                None => {
                                    fallback_exit_retry_after_ms_by_condition.insert(
                                        condition_id.to_string(),
                                        now_ms.saturating_add(
                                            MM_SPORT_EXIT_FALLBACK_IMMEDIATE_RETRY_MS,
                                        ),
                                    );
                                    continue;
                                }
                            };
                        let reward_min_size_shares = f64::try_from(details.rewards.min_size)
                            .ok()
                            .filter(|v| v.is_finite() && *v > 0.0)
                            .unwrap_or(0.0);
                        let reward_max_spread = f64::try_from(details.rewards.max_spread)
                            .ok()
                            .filter(|v| v.is_finite() && *v > 0.0)
                            .unwrap_or(0.0);
                        let minimum_tick_size = f64::try_from(details.minimum_tick_size)
                            .ok()
                            .filter(|v| v.is_finite() && *v > 0.0)
                            .unwrap_or(0.01);
                        let minimum_order_size_usd = f64::try_from(details.minimum_order_size)
                            .ok()
                            .filter(|v| v.is_finite() && *v > 0.0)
                            .unwrap_or(1.0);
                        let period_timestamp = u64::try_from((game_start_ts_ms / 1_000).max(0))
                            .ok()
                            .unwrap_or(0);
                        fallback_exit_markets_by_condition.insert(
                            condition_id.to_string(),
                            MmSportMarket {
                                condition_id: condition_id.to_string(),
                                market_slug: details.market_slug.clone(),
                                is_sports_market,
                                polymarket_sports_game_id: None,
                                polymarket_sports_event_slug: None,
                                polymarket_sports_event_state: None,
                                reward_rate_per_day: 0.0,
                                reward_min_size_shares,
                                reward_max_spread,
                                minimum_tick_size,
                                minimum_order_size_usd,
                                game_start_ts_ms,
                                market_end_ts_ms: mm_sport_market_end_ts_ms_from_clob(&details)
                                    .unwrap_or(0),
                                period_timestamp,
                                up_token_id,
                                down_token_id,
                            },
                        );
                        fallback_exit_retry_after_ms_by_condition.remove(condition_id);
                        log_event(
                            "mm_sport_exit_fallback_market_hydrated_immediate",
                            json!({
                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                "condition_id": condition_id,
                                "game_start_ts_ms": game_start_ts_ms,
                                "market_slug": details.market_slug
                            }),
                        );
                    }

                    let mut open_orders_by_condition: std::collections::HashMap<
                        String,
                        Vec<PendingOrderRecord>,
                    > = std::collections::HashMap::new();
                    if let Ok(rows) = tracking_db_for_mm_sport.list_active_pending_orders() {
                        for row in rows {
                            if !row
                                .strategy_id
                                .eq_ignore_ascii_case(STRATEGY_ID_MM_SPORT_V1)
                            {
                                continue;
                            }
                            let Some(condition_id) = row.condition_id.clone() else {
                                continue;
                            };
                            if condition_id.trim().is_empty() {
                                continue;
                            }
                            open_orders_by_condition
                                .entry(condition_id)
                                .or_default()
                                .push(row);
                        }
                    }
                    let mut active_pending_order_ids: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    for rows in open_orders_by_condition.values() {
                        for row in rows {
                            let order_id = row.order_id.trim();
                            if order_id.is_empty() {
                                continue;
                            }
                            active_pending_order_ids.insert(order_id.to_string());
                        }
                    }
                    order_expiry_ms_by_order_id
                        .retain(|order_id, _| active_pending_order_ids.contains(order_id));
                    expired_order_reconcile_after_ms_by_order_id
                        .retain(|order_id, _| active_pending_order_ids.contains(order_id));
                    for rows in open_orders_by_condition.values() {
                        for row in rows {
                            let order_id = row.order_id.trim();
                            if order_id.is_empty() {
                                continue;
                            }
                            let condition_id = row.condition_id.as_deref().unwrap_or_default();
                            let (_, expiration_ms, _) = mm_sport_random_quote_expiration(
                                now_ms,
                                condition_id,
                                mm_sport_cfg_for_loop.quote_expiry_min_sec,
                                mm_sport_cfg_for_loop.quote_expiry_max_sec,
                            );
                            order_expiry_ms_by_order_id
                                .entry(order_id.to_string())
                                .or_insert(expiration_ms);
                        }
                    }
                    ws_matched_by_order_id
                        .retain(|order_id, _| active_pending_order_ids.contains(order_id));
                    queue_guard_by_order_id
                        .retain(|order_id, _| active_pending_order_ids.contains(order_id));
                    fifo_guard_by_order_id
                        .retain(|order_id, _| active_pending_order_ids.contains(order_id));

                    if mm_sport_cfg_for_loop.event_driven_enable && api_for_mm_sport.ws_enabled() {
                        let mut active_order_ids: std::collections::HashSet<String> =
                            std::collections::HashSet::new();
                        let mut paused_conditions = std::collections::HashSet::new();
                        let mut paused_tokens_by_condition: std::collections::HashMap<
                            String,
                            std::collections::HashSet<String>,
                        > = std::collections::HashMap::new();
                        for rows in open_orders_by_condition.values() {
                            for row in rows {
                                let order_id = row.order_id.trim();
                                if order_id.is_empty() {
                                    continue;
                                }
                                active_order_ids.insert(order_id.to_string());
                                if !mm_sport_is_exchange_order_id(order_id) {
                                    continue;
                                }
                                let Some(status) = polymarket_ws_for_mm_sport
                                    .get_order_status(order_id, mm_sport_cfg_for_loop.ws_stale_ms)
                                    .await
                                else {
                                    continue;
                                };
                                let matched = f64::try_from(status.size_matched)
                                    .ok()
                                    .unwrap_or(0.0)
                                    .max(0.0);
                                let prev = ws_matched_by_order_id
                                    .get(order_id)
                                    .copied()
                                    .unwrap_or(0.0)
                                    .max(0.0);
                                let has_new_match = matched > prev + 1e-9;
                                if has_new_match {
                                    ws_matched_by_order_id.insert(order_id.to_string(), matched);
                                }
                                if has_new_match {
                                    let inventory_increasing_fill =
                                        row.side.eq_ignore_ascii_case("BUY");
                                    if !inventory_increasing_fill {
                                        continue;
                                    }
                                    let Some(condition_id) = row.condition_id.as_deref() else {
                                        continue;
                                    };
                                    if condition_id.trim().is_empty() {
                                        continue;
                                    }
                                    if mm_sport_cfg_for_loop.exit_mode
                                        == mm::MmSportExitMode::NoExit
                                    {
                                        let token_id = row.token_id.trim();
                                        if token_id.is_empty() {
                                            continue;
                                        }
                                        let pause_until = status.updated_ms.saturating_add(
                                            i64::try_from(
                                                mm_sport_cfg_for_loop
                                                    .no_exit_side_pause_sec
                                                    .saturating_mul(1_000),
                                            )
                                            .ok()
                                            .unwrap_or(3_600_000),
                                        );
                                        let previous_pause_until = no_exit_side_pause_by_token
                                            .get(token_id)
                                            .map(|state| state.pause_until_ms)
                                            .unwrap_or(0);
                                        if pause_until > previous_pause_until {
                                            no_exit_side_pause_by_token.insert(
                                                token_id.to_string(),
                                                MmSportNoExitSidePauseState {
                                                    token_id: token_id.to_string(),
                                                    condition_id: condition_id.to_string(),
                                                    pause_until_ms: pause_until,
                                                },
                                            );
                                            no_exit_side_pause_state_dirty = true;
                                        }
                                        paused_tokens_by_condition
                                            .entry(condition_id.to_string())
                                            .or_default()
                                            .insert(token_id.to_string());
                                        log_event(
                                            "mm_sport_no_exit_side_pause_set",
                                            json!({
                                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                "condition_id": condition_id,
                                                "token_id": token_id,
                                                "order_id": order_id,
                                                "fill_source": "ws_pending",
                                                "ws_order_updated_ms": status.updated_ms,
                                                "ws_size_matched": matched,
                                                "ws_size_matched_prev": prev,
                                                "pause_until_ms": pause_until,
                                                "pause_sec": mm_sport_cfg_for_loop.no_exit_side_pause_sec,
                                                "extended": previous_pause_until > 0
                                            }),
                                        );
                                    } else {
                                        let pause_until = status.updated_ms.saturating_add(
                                            i64::try_from(
                                                mm_sport_cfg_for_loop
                                                    .pause_after_fill_sec
                                                    .saturating_mul(1_000),
                                            )
                                            .ok()
                                            .unwrap_or(900_000),
                                        );
                                        let entry = entry_pause_until_by_condition
                                            .entry(condition_id.to_string())
                                            .or_insert(0);
                                        if pause_until > *entry {
                                            *entry = pause_until;
                                        }
                                        paused_conditions.insert(condition_id.to_string());
                                        log_event(
                                            "mm_sport_market_paused_on_fill_ws",
                                            json!({
                                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                "condition_id": condition_id,
                                                "token_id": row.token_id,
                                                "order_id": order_id,
                                                "ws_order_updated_ms": status.updated_ms,
                                                "ws_size_matched": matched,
                                                "ws_size_matched_prev": prev,
                                                "pause_until_ms": pause_until
                                            }),
                                        );
                                    }
                                }
                                if let Some(terminal_status) =
                                    mm_pending_terminal_status(&status.status)
                                {
                                    let fill_persisted =
                                        matches!(terminal_status, "FILLED" | "CANCELED")
                                            && matched > 0.0
                                            && mm_sport_record_fill_from_pending(
                                                &tracking_db_for_mm_sport,
                                                row,
                                                matched,
                                                Some(row.price),
                                                "mm_sport_ws_terminal_reconcile",
                                            );
                                    if !fill_persisted {
                                        let _ = tracking_db_for_mm_sport
                                            .update_pending_order_status(order_id, terminal_status);
                                    }
                                    log_event(
                                        "mm_sport_ws_order_terminal_reconcile",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": row.condition_id,
                                            "token_id": row.token_id,
                                            "order_id": order_id,
                                            "ws_status": format!("{:?}", status.status),
                                            "terminal_status": terminal_status,
                                            "matched_shares": matched,
                                            "fill_persisted": fill_persisted,
                                        }),
                                    );
                                }
                            }
                        }
                        ws_matched_by_order_id
                            .retain(|order_id, _| active_order_ids.contains(order_id));
                        for condition_id in paused_conditions {
                            if let Ok(rows) = tracking_db_for_mm_sport
                                .list_open_pending_orders_for_strategy_condition(
                                    STRATEGY_ID_MM_SPORT_V1,
                                    condition_id.as_str(),
                                )
                            {
                                let buy_rows = rows
                                    .into_iter()
                                    .filter(|row| row.side.eq_ignore_ascii_case("BUY"))
                                    .collect::<Vec<_>>();
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    buy_rows.as_slice(),
                                )
                                .await;
                            }
                        }
                        for (condition_id, paused_tokens) in paused_tokens_by_condition {
                            if let Ok(rows) = tracking_db_for_mm_sport
                                .list_open_pending_orders_for_strategy_condition(
                                    STRATEGY_ID_MM_SPORT_V1,
                                    condition_id.as_str(),
                                )
                            {
                                let buy_rows = rows
                                    .into_iter()
                                    .filter(|row| {
                                        row.side.eq_ignore_ascii_case("BUY")
                                            && paused_tokens.contains(row.token_id.as_str())
                                    })
                                    .collect::<Vec<_>>();
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    buy_rows.as_slice(),
                                )
                                .await;
                            }
                        }
                    }
                    if no_exit_side_pause_state_dirty {
                        mm_sport_persist_no_exit_side_pauses(
                            &tracking_db_for_mm_sport,
                            &no_exit_side_pause_by_token,
                        );
                    }

                    if now_ms.saturating_sub(last_exit_fallback_refresh_ms)
                        >= MM_SPORT_EXIT_FALLBACK_REFRESH_MS
                    {
                        last_exit_fallback_refresh_ms = now_ms;
                        fallback_exit_markets_by_condition.retain(|condition_id, _| {
                            inventory_condition_ids.contains(condition_id)
                        });
                        let discovered_condition_ids = discovered_markets
                            .iter()
                            .map(|market| market.condition_id.to_ascii_lowercase())
                            .collect::<std::collections::HashSet<_>>();
                        let mut refreshed_count = 0usize;
                        let mut included_count = 0usize;
                        for condition_id in &inventory_condition_ids {
                            if discovered_condition_ids.contains(&condition_id.to_ascii_lowercase())
                            {
                                fallback_exit_markets_by_condition.remove(condition_id);
                                continue;
                            }
                            refreshed_count = refreshed_count.saturating_add(1);
                            let details = match api_for_mm_sport
                                .get_market_via_proxy_pool(condition_id.as_str())
                                .await
                            {
                                Ok(value) => value,
                                Err(_) => continue,
                            };
                            if !details.active || details.closed || !details.accepting_orders {
                                continue;
                            }
                            let is_sports_market = mm_sport_is_sports_market(
                                details.tags.as_slice(),
                                details.market_slug.as_str(),
                                details.market_slug.as_str(),
                                None,
                            );
                            let game_start_ts_ms =
                                mm_sport_game_start_ts_ms_from_clob(&details).unwrap_or(0);
                            let (up_token_id, down_token_id) =
                                match mm_sport_extract_binary_token_ids(&details.tokens) {
                                    Some(value) => value,
                                    None => continue,
                                };
                            let reward_min_size_shares = f64::try_from(details.rewards.min_size)
                                .ok()
                                .filter(|v| v.is_finite() && *v > 0.0)
                                .unwrap_or(0.0);
                            let reward_max_spread = f64::try_from(details.rewards.max_spread)
                                .ok()
                                .filter(|v| v.is_finite() && *v > 0.0)
                                .unwrap_or(0.0);
                            let minimum_tick_size = f64::try_from(details.minimum_tick_size)
                                .ok()
                                .filter(|v| v.is_finite() && *v > 0.0)
                                .unwrap_or(0.01);
                            let minimum_order_size_usd = f64::try_from(details.minimum_order_size)
                                .ok()
                                .filter(|v| v.is_finite() && *v > 0.0)
                                .unwrap_or(1.0);
                            let period_timestamp = u64::try_from((game_start_ts_ms / 1_000).max(0))
                                .ok()
                                .unwrap_or(0);
                            fallback_exit_markets_by_condition.insert(
                                condition_id.to_string(),
                                MmSportMarket {
                                    condition_id: condition_id.to_string(),
                                    market_slug: details.market_slug.clone(),
                                    is_sports_market,
                                    polymarket_sports_game_id: None,
                                    polymarket_sports_event_slug: None,
                                    polymarket_sports_event_state: None,
                                    reward_rate_per_day: 0.0,
                                    reward_min_size_shares,
                                    reward_max_spread,
                                    minimum_tick_size,
                                    minimum_order_size_usd,
                                    game_start_ts_ms,
                                    market_end_ts_ms: mm_sport_market_end_ts_ms_from_clob(&details)
                                        .unwrap_or(0),
                                    period_timestamp,
                                    up_token_id,
                                    down_token_id,
                                },
                            );
                            included_count = included_count.saturating_add(1);
                        }
                        log_event(
                            "mm_sport_exit_fallback_market_refresh",
                            json!({
                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                "inventory_condition_count": inventory_condition_ids.len(),
                                "refreshed_count": refreshed_count,
                                "included_count": included_count
                            }),
                        );
                    }

                    let mut known_tick_size_by_condition: std::collections::HashMap<String, f64> =
                        std::collections::HashMap::new();
                    for market in &discovered_markets {
                        known_tick_size_by_condition
                            .insert(market.condition_id.clone(), market.minimum_tick_size);
                    }
                    for (condition_id, market) in &fallback_exit_markets_by_condition {
                        known_tick_size_by_condition
                            .entry(condition_id.clone())
                            .or_insert(market.minimum_tick_size);
                    }
                    let mut market_by_condition: std::collections::HashMap<String, MmSportMarket> =
                        std::collections::HashMap::new();
                    for market in &discovered_markets {
                        market_by_condition
                            .entry(market.condition_id.clone())
                            .or_insert_with(|| market.clone());
                    }
                    for (condition_id, market) in &fallback_exit_markets_by_condition {
                        market_by_condition
                            .entry(condition_id.clone())
                            .or_insert_with(|| market.clone());
                    }

                    // Event-driven share-ratio watchdog for currently quoted markets.
                    // This runs before quote planning so we can immediately cancel/pause
                    // conditions that drift above share cap (or go one-sided/shallow).
                    let mut watchdog_pause_state_this_pass: std::collections::HashMap<
                        String,
                        String,
                    > = std::collections::HashMap::new();
                    for (condition_id, rows) in &open_orders_by_condition {
                        let mut buy_rows_by_token: std::collections::HashMap<
                            String,
                            Vec<PendingOrderRecord>,
                        > = std::collections::HashMap::new();
                        for row in rows {
                            if row.side.eq_ignore_ascii_case("BUY") {
                                buy_rows_by_token
                                    .entry(row.token_id.clone())
                                    .or_default()
                                    .push(row.clone());
                            }
                        }
                        if buy_rows_by_token.is_empty() {
                            continue;
                        }
                        if buy_rows_by_token.len() != 2 {
                            let intentional_no_exit_one_sided = if mm_sport_cfg_for_loop.exit_mode
                                == mm::MmSportExitMode::NoExit
                            {
                                market_by_condition
                                    .get(condition_id)
                                    .map(|market| {
                                        !mm_sport_prestart_exit_mode(
                                            now_ms,
                                            market.game_start_ts_ms,
                                            mm_sport_cfg_for_loop.inventory_exit_start_sec,
                                        ) && buy_rows_by_token.len() == 1
                                            && {
                                                let up_paused = mm_sport_no_exit_side_pause_active(
                                                    &no_exit_side_pause_by_token,
                                                    market.up_token_id.as_str(),
                                                    now_ms,
                                                );
                                                let down_paused =
                                                    mm_sport_no_exit_side_pause_active(
                                                        &no_exit_side_pause_by_token,
                                                        market.down_token_id.as_str(),
                                                        now_ms,
                                                    );
                                                (up_paused
                                                    && !down_paused
                                                    && buy_rows_by_token.contains_key(
                                                        market.down_token_id.as_str(),
                                                    ))
                                                    || (down_paused
                                                        && !up_paused
                                                        && buy_rows_by_token.contains_key(
                                                            market.up_token_id.as_str(),
                                                        ))
                                            }
                                    })
                                    .unwrap_or(false)
                            } else {
                                false
                            };
                            if intentional_no_exit_one_sided {
                                continue;
                            }
                            ratio_blocked_conditions.insert(condition_id.clone());
                            ratio_recovery_streak_by_condition.insert(condition_id.clone(), 0);
                            let can_cancel_on_ratio = last_ratio_cancel_ms_by_condition
                                .get(condition_id)
                                .map(|last| {
                                    now_ms.saturating_sub(*last)
                                        >= mm_sport_cfg_for_loop.ratio_breach_cancel_cooldown_ms
                                })
                                .unwrap_or(true);
                            if can_cancel_on_ratio && !rows.is_empty() {
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    rows.as_slice(),
                                )
                                .await;
                                last_ratio_cancel_ms_by_condition
                                    .insert(condition_id.clone(), now_ms);
                            }
                            watchdog_pause_state_this_pass
                                .insert(condition_id.clone(), "one_sided".to_string());
                            let should_log_pause = last_watchdog_pause_reason_by_condition
                                .get(condition_id.as_str())
                                .map(|reason| reason != "one_sided")
                                .unwrap_or(true);
                            if should_log_pause {
                                log_event(
                                    "mm_sport_watchdog_pair_paused",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": condition_id,
                                        "reason": "one_sided",
                                        "buy_side_count": buy_rows_by_token.len(),
                                        "ratio_blocked": true,
                                        "ratio_cancel_cooldown_ms": mm_sport_cfg_for_loop.ratio_breach_cancel_cooldown_ms,
                                        "ratio_cancel_executed": can_cancel_on_ratio
                                    }),
                                );
                            }
                            continue;
                        }

                        let tick_size = known_tick_size_by_condition
                            .get(condition_id)
                            .copied()
                            .filter(|value| value.is_finite() && *value > 0.0)
                            .unwrap_or(0.01);
                        let condition_is_sports_market = market_by_condition
                            .get(condition_id)
                            .map(|market| market.is_sports_market)
                            .unwrap_or(true);
                        let ratio_limit = mm_sport_cfg_for_loop
                            .sizing_for_market(condition_is_sports_market)
                            .max_share_ratio
                            .clamp(0.01, 0.99);
                        let mut pair_min_top_depth_usd = f64::INFINITY;
                        let mut visible_ratio_breached = false;
                        let mut front_ratio_breached = false;
                        let mut token_details = Vec::new();
                        let mut queue_details = Vec::new();
                        let mut incomplete_books = false;
                        for (token_id, token_buy_rows) in &buy_rows_by_token {
                            let ws_book = if mm_sport_cfg_for_loop.event_driven_enable
                                && api_for_mm_sport.ws_enabled()
                            {
                                polymarket_ws_for_mm_sport
                                    .get_orderbook(
                                        token_id.as_str(),
                                        mm_sport_cfg_for_loop.ws_stale_ms,
                                    )
                                    .await
                            } else {
                                None
                            };
                            let book = if let Some(book) = ws_book {
                                Some(book)
                            } else {
                                api_for_mm_sport.get_orderbook(token_id.as_str()).await.ok()
                            };
                            let Some(book) = book else {
                                incomplete_books = true;
                                break;
                            };
                            let (best_bid, best_ask, _best_bid_size, _best_ask_size) =
                                best_bid_ask_sizes_from_orderbook(&book);
                            let (Some(best_bid), Some(best_ask)) = (best_bid, best_ask) else {
                                incomplete_books = true;
                                break;
                            };
                            if !best_bid.is_finite()
                                || !best_ask.is_finite()
                                || best_bid <= 0.0
                                || best_ask <= best_bid
                            {
                                incomplete_books = true;
                                break;
                            }

                            let mut live_shares_by_order_id: std::collections::HashMap<
                                String,
                                f64,
                            > = std::collections::HashMap::new();
                            for row in token_buy_rows {
                                let order_id = row.order_id.trim();
                                if order_id.is_empty() {
                                    continue;
                                }
                                let mut live_shares = mm_sport_size_shares_from_pending(row)
                                    .unwrap_or(0.0)
                                    .max(0.0);
                                if mm_sport_cfg_for_loop.event_driven_enable
                                    && api_for_mm_sport.ws_enabled()
                                    && mm_sport_is_exchange_order_id(order_id)
                                {
                                    if let Some(status) = polymarket_ws_for_mm_sport
                                        .get_order_status(
                                            order_id,
                                            mm_sport_cfg_for_loop.ws_stale_ms,
                                        )
                                        .await
                                    {
                                        let original = f64::try_from(status.original_size)
                                            .ok()
                                            .unwrap_or(0.0)
                                            .max(0.0);
                                        let matched = f64::try_from(status.size_matched)
                                            .ok()
                                            .unwrap_or(0.0)
                                            .max(0.0);
                                        let ws_live = (original - matched).max(0.0);
                                        if ws_live.is_finite() {
                                            live_shares = ws_live;
                                        }
                                    }
                                }
                                if live_shares.is_finite() && live_shares > 0.0 {
                                    live_shares_by_order_id
                                        .insert(order_id.to_string(), live_shares);
                                }
                            }
                            let submit_bid_price = mm_sport_entry_bid_price(
                                best_bid,
                                tick_size,
                                mm_sport_entry_price_mode_for_market(
                                    condition_is_sports_market,
                                    mm_sport_cfg_for_loop.entry_price_mode,
                                ),
                            );
                            let (
                                own_visible_bid_shares,
                                ext_visible_bid_shares,
                                ext_visible_bid_usd,
                            ) = mm_sport_external_bid_depth_at_or_above(
                                &book,
                                token_buy_rows.as_slice(),
                                Some(&live_shares_by_order_id),
                                submit_bid_price,
                                tick_size,
                            );
                            pair_min_top_depth_usd =
                                pair_min_top_depth_usd.min(ext_visible_bid_usd);
                            let observed_ratio = mm_sport_target_share_ratio(
                                own_visible_bid_shares,
                                ext_visible_bid_shares,
                            );
                            if observed_ratio
                                .map(|ratio| ratio > ratio_limit + 1e-9)
                                .unwrap_or(true)
                            {
                                visible_ratio_breached = true;
                            }

                            if MM_SPORT_LEGACY_QUEUE_GUARD_ENABLE {
                                for row in token_buy_rows {
                                    let order_id = row.order_id.trim();
                                    if order_id.is_empty() {
                                        continue;
                                    }
                                    let live_shares = live_shares_by_order_id
                                        .get(order_id)
                                        .copied()
                                        .or_else(|| mm_sport_size_shares_from_pending(row))
                                        .unwrap_or(0.0)
                                        .max(0.0);
                                    if !live_shares.is_finite() || live_shares <= 0.0 {
                                        queue_guard_by_order_id.remove(order_id);
                                        continue;
                                    }
                                    if row.price + (tick_size * 0.5) < submit_bid_price {
                                        continue;
                                    }
                                    let (own_visible_for_row, external_visible_for_row, _) =
                                        mm_sport_external_bid_depth_at_or_above(
                                            &book,
                                            token_buy_rows.as_slice(),
                                            Some(&live_shares_by_order_id),
                                            row.price,
                                            tick_size,
                                        );
                                    let guard = queue_guard_by_order_id
                                        .entry(order_id.to_string())
                                        .or_insert(MmSportQueueGuard {
                                            condition_id: condition_id.clone(),
                                            token_id: token_id.clone(),
                                            price: row.price,
                                            live_shares,
                                            ahead_shares: external_visible_for_row,
                                            last_book_ms: now_ms,
                                        });
                                    if !mm_sport_price_close(guard.price, row.price, tick_size)
                                        || !guard
                                            .condition_id
                                            .eq_ignore_ascii_case(condition_id.as_str())
                                        || !guard.token_id.eq_ignore_ascii_case(token_id.as_str())
                                    {
                                        guard.condition_id = condition_id.clone();
                                        guard.token_id = token_id.clone();
                                        guard.price = row.price;
                                        guard.ahead_shares = external_visible_for_row;
                                    } else {
                                        let current_ahead = guard.ahead_shares.max(0.0);
                                        if !current_ahead.is_finite() {
                                            guard.ahead_shares = external_visible_for_row;
                                        } else {
                                            guard.ahead_shares =
                                                current_ahead.min(external_visible_for_row);
                                        }
                                    }
                                    guard.live_shares = live_shares;
                                    guard.last_book_ms = now_ms;

                                    let front_ratio = mm_sport_target_share_ratio(
                                        own_visible_for_row,
                                        guard.ahead_shares,
                                    );
                                    if front_ratio
                                        .map(|ratio| ratio > ratio_limit + 1e-9)
                                        .unwrap_or(true)
                                    {
                                        front_ratio_breached = true;
                                    }
                                    queue_details.push(json!({
                                        "order_id": order_id,
                                        "token_id": token_id,
                                        "price": row.price,
                                        "best_bid": best_bid,
                                        "submit_bid_price": submit_bid_price,
                                        "live_shares": live_shares,
                                        "visible_own_shares": own_visible_for_row,
                                        "ahead_shares": guard.ahead_shares,
                                        "front_ratio": front_ratio
                                    }));
                                }
                            }
                            token_details.push(json!({
                                "token_id": token_id,
                                "best_bid": best_bid,
                                "submit_bid_price": submit_bid_price,
                                "ext_top_bid_shares": ext_visible_bid_shares,
                                "ext_top_bid_usd": ext_visible_bid_usd,
                                "own_top_bid_shares": own_visible_bid_shares,
                                "observed_ratio": observed_ratio
                            }));
                        }
                        if incomplete_books {
                            continue;
                        }
                        let alpha_depth_skipped = alpha_depth_skip_conditions
                            .contains(&condition_id.trim().to_ascii_lowercase());
                        let depth_breached = alpha_depth_skipped;
                        let ratio_breached = visible_ratio_breached || front_ratio_breached;
                        if !depth_breached && !ratio_breached {
                            if ratio_blocked_conditions.contains(condition_id) {
                                let resume_limit =
                                    (ratio_limit * MM_SPORT_RATIO_RESUME_MULTIPLIER).max(0.000_001);
                                let resume_ok = !visible_ratio_breached
                                    && !front_ratio_breached
                                    && token_details.iter().all(|detail| {
                                        detail
                                            .get("observed_ratio")
                                            .and_then(|v| v.as_f64())
                                            .map(|ratio| ratio <= resume_limit + 1e-9)
                                            .unwrap_or(true)
                                    })
                                    && queue_details.iter().all(|detail| {
                                        detail
                                            .get("front_ratio")
                                            .and_then(|v| v.as_f64())
                                            .map(|ratio| ratio <= resume_limit + 1e-9)
                                            .unwrap_or(true)
                                    });
                                if resume_ok {
                                    let streak = ratio_recovery_streak_by_condition
                                        .entry(condition_id.clone())
                                        .or_insert(0);
                                    *streak = streak.saturating_add(1);
                                    if *streak >= MM_SPORT_RATIO_RESUME_CONSECUTIVE_CHECKS {
                                        ratio_blocked_conditions.remove(condition_id);
                                        ratio_recovery_streak_by_condition.remove(condition_id);
                                        log_event(
                                            "mm_sport_ratio_block_cleared",
                                            json!({
                                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                "condition_id": condition_id,
                                                "resume_ratio_limit": resume_limit,
                                                "required_consecutive_checks": MM_SPORT_RATIO_RESUME_CONSECUTIVE_CHECKS
                                            }),
                                        );
                                    } else {
                                        log_event(
                                            "mm_sport_ratio_block_recovery_pending",
                                            json!({
                                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                "condition_id": condition_id,
                                                "resume_ratio_limit": resume_limit,
                                                "streak": *streak,
                                                "required_consecutive_checks": MM_SPORT_RATIO_RESUME_CONSECUTIVE_CHECKS
                                            }),
                                        );
                                    }
                                } else {
                                    ratio_recovery_streak_by_condition
                                        .insert(condition_id.clone(), 0);
                                }
                            }
                            continue;
                        }

                        ratio_blocked_conditions.insert(condition_id.clone());
                        ratio_recovery_streak_by_condition.insert(condition_id.clone(), 0);
                        if ratio_breached {
                            let pause_ms = i64::try_from(
                                mm_sport_cfg_for_loop.ratio_pause_sec.saturating_mul(1_000),
                            )
                            .ok()
                            .unwrap_or(i64::MAX);
                            let pause_until_ms = now_ms.saturating_add(pause_ms);
                            let entry = ratio_pause_until_by_condition
                                .entry(condition_id.clone())
                                .or_insert(0);
                            if *entry <= now_ms {
                                *entry = pause_until_ms;
                                log_event(
                                    "mm_sport_ratio_pause_started",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": condition_id,
                                        "source": "watchdog",
                                        "reason": if depth_breached { "depth_and_ratio" } else { "ratio" },
                                        "ratio_pause_sec": mm_sport_cfg_for_loop.ratio_pause_sec,
                                        "ratio_pause_until_ms": pause_until_ms
                                    }),
                                );
                            }
                        }
                        let can_cancel_on_ratio = last_ratio_cancel_ms_by_condition
                            .get(condition_id)
                            .map(|last| {
                                now_ms.saturating_sub(*last)
                                    >= mm_sport_cfg_for_loop.ratio_breach_cancel_cooldown_ms
                            })
                            .unwrap_or(true);
                        if can_cancel_on_ratio && !rows.is_empty() {
                            let _ = mm_sport_cancel_pending_rows(
                                &api_for_mm_sport,
                                &tracking_db_for_mm_sport,
                                rows.as_slice(),
                            )
                            .await;
                            last_ratio_cancel_ms_by_condition.insert(condition_id.clone(), now_ms);
                        }
                        let pause_reason = if depth_breached { "depth" } else { "ratio" };
                        watchdog_pause_state_this_pass
                            .insert(condition_id.clone(), pause_reason.to_string());
                        let should_log_pause = last_watchdog_pause_reason_by_condition
                            .get(condition_id.as_str())
                            .map(|reason| reason != pause_reason)
                            .unwrap_or(true);
                        if should_log_pause {
                            log_event(
                                "mm_sport_watchdog_pair_paused",
                                json!({
                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                    "condition_id": condition_id,
                                    "reason": pause_reason,
                                    "depth_source": "alpha_depth_skip",
                                    "pair_min_top_depth_usd": pair_min_top_depth_usd,
                                    "pair_depth_floor_usd": MM_SPORT_LOW_DEPTH_FLOOR_USD,
                                    "max_share_ratio": ratio_limit,
                                    "visible_ratio_breached": visible_ratio_breached,
                                    "front_ratio_breached": front_ratio_breached,
                                    "legacy_queue_guard_enabled": MM_SPORT_LEGACY_QUEUE_GUARD_ENABLE,
                                    "ratio_blocked": true,
                                    "ratio_cancel_cooldown_ms": mm_sport_cfg_for_loop.ratio_breach_cancel_cooldown_ms,
                                    "ratio_cancel_executed": can_cancel_on_ratio,
                                    "token_details": token_details,
                                    "queue_details": queue_details
                                }),
                            );
                        }
                    }
                    let watchdog_resumed_conditions = last_watchdog_pause_reason_by_condition
                        .iter()
                        .filter(|(condition_id, _)| {
                            !watchdog_pause_state_this_pass.contains_key(condition_id.as_str())
                        })
                        .map(|(condition_id, reason)| (condition_id.clone(), reason.clone()))
                        .collect::<Vec<_>>();
                    for (condition_id, previous_reason) in watchdog_resumed_conditions {
                        log_event(
                            "mm_sport_watchdog_pair_resumed",
                            json!({
                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                "condition_id": condition_id,
                                "previous_reason": previous_reason
                            }),
                        );
                    }
                    last_watchdog_pause_reason_by_condition = watchdog_pause_state_this_pass;

                    if mm_sport_cfg_for_loop.event_driven_enable && api_for_mm_sport.ws_enabled() {
                        let configured_fifo_ratio_limit =
                            mm_sport_cfg_for_loop.fifo_max_share_ratio.clamp(0.01, 0.99);
                        let fifo_ratio_floor = mm_sport_cfg_for_loop.fifo_ratio_floor();
                        let report_ratio_limit =
                            mm_sport_cfg_for_loop.effective_fifo_max_share_ratio();
                        let fifo_ws_gap_cancel_ms =
                            mm_sport_cfg_for_loop.fifo_ws_gap_cancel_ms.max(500);
                        let mut fifo_report_condition_count = 0usize;
                        let mut fifo_report_token_count = 0usize;
                        let mut fifo_report_scanned_orders = 0usize;
                        let mut fifo_report_safe_orders = 0usize;
                        let mut fifo_report_ws_gap_orders = 0usize;
                        let mut fifo_report_front_ratio_orders = 0usize;
                        let mut fifo_report_front_ratio_missing = 0usize;
                        let mut fifo_report_zero_live_orders = 0usize;
                        let mut fifo_report_inventory_exit_excluded = 0usize;
                        let mut fifo_report_non_entry_excluded = 0usize;
                        let mut fifo_report_cancel_attempted = 0usize;
                        let mut fifo_report_cancel_resolved = 0usize;
                        let mut fifo_report_cancel_unresolved = 0usize;
                        let mut fifo_report_cancel_blocked_cooldown = 0usize;
                        let mut fifo_report_cancel_blocked_min_age = 0usize;
                        let mut fifo_report_max_front_ratio: Option<f64> = None;
                        let mut fifo_report_min_ahead_worst: Option<f64> = None;
                        let mut fifo_report_max_ws_age_ms = 0_i64;
                        let mut fifo_report_riskiest_orders: Vec<Value> = Vec::new();
                        for (condition_id, rows) in &open_orders_by_condition {
                            if rows.is_empty() {
                                continue;
                            }
                            let condition_sizing = mm_sport_cfg_for_loop.sizing_for_market(
                                market_by_condition
                                    .get(condition_id)
                                    .map(|market| market.is_sports_market)
                                    .unwrap_or(true),
                            );
                            let quote_ratio_limit =
                                condition_sizing.max_share_ratio.clamp(0.01, 0.99);
                            let ratio_limit = report_ratio_limit;
                            let tick_size = market_by_condition
                                .get(condition_id)
                                .map(|market| market.minimum_tick_size)
                                .or_else(|| known_tick_size_by_condition.get(condition_id).copied())
                                .filter(|value| value.is_finite() && *value > 0.0)
                                .unwrap_or(0.01);
                            let mut buy_rows_by_token: std::collections::HashMap<
                                String,
                                Vec<PendingOrderRecord>,
                            > = std::collections::HashMap::new();
                            for row in rows {
                                if row.side.eq_ignore_ascii_case("SELL") {
                                    fifo_report_inventory_exit_excluded =
                                        fifo_report_inventory_exit_excluded.saturating_add(1);
                                    continue;
                                }
                                if !row.side.eq_ignore_ascii_case("BUY")
                                    || !row.entry_mode.eq_ignore_ascii_case("MM_SPORT")
                                    || row.order_id.trim().is_empty()
                                    || row.token_id.trim().is_empty()
                                    || !row.price.is_finite()
                                    || row.price <= 0.0
                                {
                                    fifo_report_non_entry_excluded =
                                        fifo_report_non_entry_excluded.saturating_add(1);
                                    continue;
                                }
                                buy_rows_by_token
                                    .entry(row.token_id.trim().to_string())
                                    .or_default()
                                    .push(row.clone());
                            }
                            if buy_rows_by_token.is_empty() {
                                continue;
                            }
                            fifo_report_condition_count =
                                fifo_report_condition_count.saturating_add(1);
                            fifo_report_token_count =
                                fifo_report_token_count.saturating_add(buy_rows_by_token.len());
                            let mut cancel_rows = Vec::new();
                            let mut cancel_order_ids = std::collections::HashSet::new();
                            let mut fifo_details = Vec::new();
                            for (token_id, buy_rows) in buy_rows_by_token {
                                let Some(snapshot) = polymarket_ws_for_mm_sport
                                    .get_orderbook_snapshot(
                                        token_id.as_str(),
                                        fifo_ws_gap_cancel_ms,
                                    )
                                    .await
                                else {
                                    let last_market_msg_ms =
                                        polymarket_ws_for_mm_sport.last_market_msg_ms();
                                    let ws_age_ms = if last_market_msg_ms > 0 {
                                        if now_ms >= last_market_msg_ms {
                                            now_ms - last_market_msg_ms
                                        } else {
                                            0
                                        }
                                    } else {
                                        i64::MAX
                                    };
                                    for row in &buy_rows {
                                        let order_id = row.order_id.trim();
                                        if order_id.is_empty() {
                                            continue;
                                        }
                                        fifo_report_scanned_orders =
                                            fifo_report_scanned_orders.saturating_add(1);
                                        fifo_report_ws_gap_orders =
                                            fifo_report_ws_gap_orders.saturating_add(1);
                                        fifo_report_max_ws_age_ms =
                                            fifo_report_max_ws_age_ms.max(ws_age_ms);
                                        fifo_guard_by_order_id.remove(order_id);
                                    }
                                    continue;
                                };
                                let ws_age_ms = if now_ms >= snapshot.updated_ms {
                                    now_ms - snapshot.updated_ms
                                } else {
                                    0
                                };
                                fifo_report_max_ws_age_ms =
                                    fifo_report_max_ws_age_ms.max(ws_age_ms);
                                let mut live_shares_by_order_id: std::collections::HashMap<
                                    String,
                                    f64,
                                > = std::collections::HashMap::new();
                                for row in &buy_rows {
                                    let order_id = row.order_id.trim();
                                    if order_id.is_empty() {
                                        continue;
                                    }
                                    let mut live_shares =
                                        mm_sport_size_shares_from_pending(row).unwrap_or(0.0);
                                    if mm_sport_is_exchange_order_id(order_id) {
                                        if let Some(status) = polymarket_ws_for_mm_sport
                                            .get_order_status(
                                                order_id,
                                                mm_sport_cfg_for_loop.ws_stale_ms,
                                            )
                                            .await
                                        {
                                            let original = f64::try_from(status.original_size)
                                                .ok()
                                                .unwrap_or(0.0)
                                                .max(0.0);
                                            let matched = f64::try_from(status.size_matched)
                                                .ok()
                                                .unwrap_or(0.0)
                                                .max(0.0);
                                            let ws_live = (original - matched).max(0.0);
                                            if ws_live.is_finite() {
                                                live_shares = ws_live;
                                            }
                                        }
                                    }
                                    if live_shares.is_finite() && live_shares > 0.0 {
                                        live_shares_by_order_id
                                            .insert(order_id.to_string(), live_shares);
                                    }
                                }
                                for row in &buy_rows {
                                    let order_id = row.order_id.trim();
                                    if order_id.is_empty() {
                                        continue;
                                    }
                                    fifo_report_scanned_orders =
                                        fifo_report_scanned_orders.saturating_add(1);
                                    let live_shares = live_shares_by_order_id
                                        .get(order_id)
                                        .copied()
                                        .or_else(|| mm_sport_size_shares_from_pending(row))
                                        .unwrap_or(0.0)
                                        .max(0.0);
                                    if !live_shares.is_finite() || live_shares <= 0.0 {
                                        fifo_report_zero_live_orders =
                                            fifo_report_zero_live_orders.saturating_add(1);
                                        fifo_guard_by_order_id.remove(order_id);
                                        continue;
                                    }
                                    let (same_external, better_external) =
                                        mm_sport_external_bid_queue_components(
                                            &snapshot.orderbook,
                                            buy_rows.as_slice(),
                                            Some(&live_shares_by_order_id),
                                            row.price,
                                            tick_size,
                                        );
                                    let guard = fifo_guard_by_order_id
                                        .entry(order_id.to_string())
                                        .or_insert(MmSportFifoGuard {
                                            condition_id: condition_id.clone(),
                                            token_id: token_id.clone(),
                                            side: "BUY".to_string(),
                                            price: row.price,
                                            live_shares,
                                            same_price_ahead_worst: same_external,
                                            better_price_ahead: better_external,
                                            last_book_ms: snapshot.updated_ms,
                                            first_seen_ms: now_ms,
                                        });
                                    mm_sport_update_fifo_guard(
                                        guard,
                                        condition_id.as_str(),
                                        token_id.as_str(),
                                        "BUY",
                                        row.price,
                                        live_shares,
                                        same_external,
                                        better_external,
                                        snapshot.updated_ms,
                                        tick_size,
                                    );

                                    let (own_same_shares, _) = mm_sport_own_bid_depth_at_price(
                                        buy_rows.as_slice(),
                                        Some(&live_shares_by_order_id),
                                        row.price,
                                        tick_size,
                                    );
                                    let front_shares = own_same_shares.max(live_shares);
                                    let ahead_worst = guard.same_price_ahead_worst.max(0.0)
                                        + guard.better_price_ahead.max(0.0);
                                    let front_ratio =
                                        mm_sport_target_share_ratio(front_shares, ahead_worst);
                                    let order_age_ms =
                                        mm_sport_fifo_order_age_ms(now_ms, guard.first_seen_ms);
                                    let fifo_min_cancel_age_met = mm_sport_fifo_can_cancel_for_age(
                                        now_ms,
                                        guard.first_seen_ms,
                                    );
                                    if let Some(ratio) = front_ratio {
                                        fifo_report_max_front_ratio = Some(
                                            fifo_report_max_front_ratio
                                                .map(|prev| prev.max(ratio))
                                                .unwrap_or(ratio),
                                        );
                                    } else {
                                        fifo_report_front_ratio_missing =
                                            fifo_report_front_ratio_missing.saturating_add(1);
                                    }
                                    if ahead_worst.is_finite() {
                                        fifo_report_min_ahead_worst = Some(
                                            fifo_report_min_ahead_worst
                                                .map(|prev| prev.min(ahead_worst))
                                                .unwrap_or(ahead_worst),
                                        );
                                    }
                                    fifo_report_riskiest_orders.push(json!({
                                        "condition_id": condition_id,
                                        "token_id": token_id.as_str(),
                                        "order_id": order_id,
                                        "price": row.price,
                                        "live_shares": live_shares,
                                        "front_shares": front_shares,
                                        "same_price_ahead_worst": guard.same_price_ahead_worst,
                                        "better_price_ahead": guard.better_price_ahead,
                                        "ahead_worst": ahead_worst,
                                        "front_ratio": front_ratio,
                                        "max_share_ratio": ratio_limit,
                                        "quote_max_share_ratio": quote_ratio_limit,
                                        "order_age_ms": order_age_ms,
                                        "fifo_min_cancel_age_ms": MM_SPORT_FIFO_MIN_CANCEL_AGE_MS,
                                        "ws_age_ms": ws_age_ms
                                    }));
                                    let front_ratio_breached = front_ratio
                                        .map(|ratio| ratio > ratio_limit + 1e-9)
                                        .unwrap_or(true);
                                    if front_ratio_breached {
                                        fifo_report_front_ratio_orders =
                                            fifo_report_front_ratio_orders.saturating_add(1);
                                        if !fifo_min_cancel_age_met {
                                            fifo_report_cancel_blocked_min_age =
                                                fifo_report_cancel_blocked_min_age
                                                    .saturating_add(1);
                                            continue;
                                        }
                                        if cancel_order_ids.insert(order_id.to_string()) {
                                            cancel_rows.push(row.clone());
                                        }
                                        fifo_details.push(json!({
                                            "reason": "front_ratio",
                                            "condition_id": condition_id,
                                            "token_id": token_id.as_str(),
                                            "order_id": order_id,
                                            "side": "BUY",
                                            "price": row.price,
                                            "live_shares": live_shares,
                                            "own_same_shares": own_same_shares,
                                            "front_shares": front_shares,
                                            "same_price_ahead_worst": guard.same_price_ahead_worst,
                                            "better_price_ahead": guard.better_price_ahead,
                                            "ahead_worst": ahead_worst,
                                            "front_ratio": front_ratio,
                                            "max_share_ratio": ratio_limit,
                                            "quote_max_share_ratio": quote_ratio_limit,
                                            "order_age_ms": order_age_ms,
                                            "fifo_min_cancel_age_ms": MM_SPORT_FIFO_MIN_CANCEL_AGE_MS,
                                            "ws_age_ms": ws_age_ms,
                                            "fifo_ws_gap_cancel_ms": fifo_ws_gap_cancel_ms
                                        }));
                                    } else {
                                        fifo_report_safe_orders =
                                            fifo_report_safe_orders.saturating_add(1);
                                    }
                                }
                            }
                            if cancel_rows.is_empty() {
                                continue;
                            }
                            ratio_blocked_conditions.insert(condition_id.clone());
                            ratio_recovery_streak_by_condition.insert(condition_id.clone(), 0);
                            let pause_ms = i64::try_from(
                                mm_sport_cfg_for_loop.ratio_pause_sec.saturating_mul(1_000),
                            )
                            .ok()
                            .unwrap_or(i64::MAX);
                            let pause_until_ms = now_ms.saturating_add(pause_ms);
                            let entry = ratio_pause_until_by_condition
                                .entry(condition_id.clone())
                                .or_insert(0);
                            if pause_until_ms > *entry {
                                *entry = pause_until_ms;
                            }
                            let can_cancel_on_fifo = last_ratio_cancel_ms_by_condition
                                .get(condition_id)
                                .map(|last| {
                                    now_ms.saturating_sub(*last)
                                        >= mm_sport_cfg_for_loop.ratio_breach_cancel_cooldown_ms
                                })
                                .unwrap_or(true);
                            fifo_report_cancel_attempted =
                                fifo_report_cancel_attempted.saturating_add(cancel_rows.len());
                            let mut quote_cooldowns_started = Vec::new();
                            let canceled = if can_cancel_on_fifo {
                                let canceled = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    cancel_rows.as_slice(),
                                )
                                .await;
                                last_ratio_cancel_ms_by_condition
                                    .insert(condition_id.clone(), now_ms);
                                for row in &cancel_rows {
                                    fifo_guard_by_order_id.remove(row.order_id.trim());
                                    if row.side.eq_ignore_ascii_case("BUY") {
                                        let action_key = format!(
                                            "{}:{}:BUY",
                                            row.condition_id
                                                .as_deref()
                                                .unwrap_or(condition_id.as_str()),
                                            row.token_id
                                        );
                                        let (cooldown_until_ms, cooldown_sec) =
                                            mm_sport_start_quote_cooldown(
                                                &mut quote_cooldown_until_by_token_side,
                                                now_ms,
                                                action_key.as_str(),
                                                mm_sport_cfg_for_loop.quote_cooldown_min_sec,
                                                mm_sport_cfg_for_loop.quote_cooldown_max_sec,
                                            );
                                        quote_cooldowns_started.push(json!({
                                            "token_id": row.token_id,
                                            "order_id": row.order_id,
                                            "cooldown_sec": cooldown_sec,
                                            "cooldown_until_ms": cooldown_until_ms
                                        }));
                                    }
                                }
                                canceled
                            } else {
                                fifo_report_cancel_blocked_cooldown =
                                    fifo_report_cancel_blocked_cooldown
                                        .saturating_add(cancel_rows.len());
                                0
                            };
                            if can_cancel_on_fifo {
                                fifo_report_cancel_resolved =
                                    fifo_report_cancel_resolved.saturating_add(canceled);
                                fifo_report_cancel_unresolved = fifo_report_cancel_unresolved
                                    .saturating_add(cancel_rows.len().saturating_sub(canceled));
                            }
                            log_event(
                                "mm_sport_fifo_guard_cancel",
                                json!({
                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                    "condition_id": condition_id,
                                    "quote_size_mode": condition_sizing.quote_size_mode.as_str(),
                                    "max_share_ratio": ratio_limit,
                                    "configured_fifo_max_share_ratio": configured_fifo_ratio_limit,
                                    "fifo_ratio_floor": fifo_ratio_floor,
                                    "quote_max_share_ratio": quote_ratio_limit,
                                    "fifo_ws_gap_cancel_ms": fifo_ws_gap_cancel_ms,
                                    "ratio_pause_sec": mm_sport_cfg_for_loop.ratio_pause_sec,
                                    "ratio_pause_until_ms": pause_until_ms,
                                    "attempted_cancel_count": cancel_rows.len(),
                                    "resolved_cancel_count": canceled,
                                    "cancel_executed": can_cancel_on_fifo,
                                    "quote_cooldowns_started": quote_cooldowns_started,
                                    "details": fifo_details
                                }),
                            );
                        }
                        if last_fifo_guard_report_ms <= 0
                            || now_ms.saturating_sub(last_fifo_guard_report_ms)
                                >= MM_SPORT_FIFO_GUARD_REPORT_INTERVAL_MS
                        {
                            last_fifo_guard_report_ms = now_ms;
                            fifo_report_riskiest_orders.sort_by(|a, b| {
                                let a_ratio = a
                                    .get("front_ratio")
                                    .and_then(|value| value.as_f64())
                                    .unwrap_or(-1.0);
                                let b_ratio = b
                                    .get("front_ratio")
                                    .and_then(|value| value.as_f64())
                                    .unwrap_or(-1.0);
                                b_ratio.total_cmp(&a_ratio)
                            });
                            fifo_report_riskiest_orders.truncate(5);
                            let last_market_msg_ms =
                                polymarket_ws_for_mm_sport.last_market_msg_ms();
                            let market_ws_age_ms = if last_market_msg_ms > 0 {
                                if now_ms >= last_market_msg_ms {
                                    now_ms - last_market_msg_ms
                                } else {
                                    0
                                }
                            } else {
                                i64::MAX
                            };
                            let report_payload = json!({
                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                "enabled": true,
                                "event_driven": mm_sport_cfg_for_loop.event_driven_enable,
                                "ws_enabled": api_for_mm_sport.ws_enabled(),
                                "inventory_exit_guard_applied": false,
                                "inventory_exit_excluded_orders": fifo_report_inventory_exit_excluded,
                                "non_entry_excluded_orders": fifo_report_non_entry_excluded,
                                "open_order_conditions": open_orders_by_condition.len(),
                                "guard_tracked_orders": fifo_guard_by_order_id.len(),
                                "scanned_conditions": fifo_report_condition_count,
                                "scanned_tokens": fifo_report_token_count,
                                "scanned_orders": fifo_report_scanned_orders,
                                "safe_orders": fifo_report_safe_orders,
                                "zero_live_orders": fifo_report_zero_live_orders,
                                "ws_gap_orders": fifo_report_ws_gap_orders,
                                "front_ratio_breach_orders": fifo_report_front_ratio_orders,
                                "front_ratio_missing_orders": fifo_report_front_ratio_missing,
                                "max_front_ratio": fifo_report_max_front_ratio,
                                "min_ahead_worst": fifo_report_min_ahead_worst,
                                "max_share_ratio": report_ratio_limit,
                                "configured_fifo_max_share_ratio": configured_fifo_ratio_limit,
                                "fifo_ratio_floor": fifo_ratio_floor,
                                "fifo_ws_gap_cancel_ms": fifo_ws_gap_cancel_ms,
                                "market_ws_age_ms": market_ws_age_ms,
                                "max_orderbook_ws_age_ms": fifo_report_max_ws_age_ms,
                                "cancel_attempted_orders": fifo_report_cancel_attempted,
                                "cancel_resolved_orders": fifo_report_cancel_resolved,
                                "cancel_unresolved_orders": fifo_report_cancel_unresolved,
                                "cancel_blocked_cooldown_orders": fifo_report_cancel_blocked_cooldown,
                                "cancel_blocked_min_age_orders": fifo_report_cancel_blocked_min_age,
                                "fifo_min_cancel_age_ms": MM_SPORT_FIFO_MIN_CANCEL_AGE_MS,
                                "riskiest_orders": fifo_report_riskiest_orders
                            });
                            last_fifo_guard_report = report_payload.clone();
                            log_event("mm_sport_fifo_guard_report", report_payload);
                        }
                    }

                    let active_markets = mm_sport_build_active_markets(
                        discovered_markets.as_slice(),
                        &fallback_exit_markets_by_condition,
                        &open_orders_by_condition,
                        &inventory_condition_ids,
                        &entry_pause_until_by_condition,
                        &bust_pause_until_by_condition,
                        &ratio_pause_until_by_condition,
                        &quote_expiry_by_condition,
                        &no_exit_side_pause_by_token,
                        now_ms,
                        mm_sport_cfg_for_loop.inventory_exit_start_sec,
                        mm_sport_cfg_for_loop.active_sport_market_cap,
                        mm_sport_cfg_for_loop.active_nonsport_market_cap,
                    );
                    let discovered_condition_ids_lc = discovered_markets
                        .iter()
                        .map(|market| market.condition_id.to_ascii_lowercase())
                        .collect::<std::collections::HashSet<_>>();
                    let fallback_exit_only_condition_ids = fallback_exit_markets_by_condition
                        .keys()
                        .map(|condition_id| condition_id.to_ascii_lowercase())
                        .filter(|condition_id| !discovered_condition_ids_lc.contains(condition_id))
                        .collect::<std::collections::HashSet<_>>();
                    let active_condition_ids = active_markets
                        .iter()
                        .map(|market| market.condition_id.to_ascii_lowercase())
                        .collect::<std::collections::HashSet<_>>();
                    let hot_condition_ids_for_scan = mm_sport_hot_condition_ids_for_scan(
                        &fallback_exit_markets_by_condition,
                        &open_orders_by_condition,
                        &inventory_condition_ids,
                        &entry_pause_until_by_condition,
                        &bust_pause_until_by_condition,
                        &ratio_pause_until_by_condition,
                        &quote_expiry_by_condition,
                        &no_exit_side_pause_by_token,
                    );
                    let markets_for_scan = mm_sport_select_markets_for_scan(
                        active_markets.as_slice(),
                        &hot_condition_ids_for_scan,
                        mm_sport_cfg_for_loop.fresh_scan_markets_per_tick,
                        &mut fresh_scan_cursor,
                    );
                    let scanned_condition_ids_lc = markets_for_scan
                        .iter()
                        .map(|market| market.condition_id.trim().to_ascii_lowercase())
                        .filter(|condition_id| !condition_id.is_empty())
                        .collect::<std::collections::HashSet<_>>();
                    let orphan_cancel_candidates = open_orders_by_condition
                        .iter()
                        .filter(|(condition_id, rows)| {
                            !rows.is_empty()
                                && !active_condition_ids
                                    .contains(&condition_id.to_ascii_lowercase())
                        })
                        .map(|(condition_id, rows)| (condition_id.clone(), rows.clone()))
                        .collect::<Vec<_>>();
                    for (condition_id, rows) in orphan_cancel_candidates {
                        let retry_after_ms = orphan_cancel_retry_after_ms_by_condition
                            .get(condition_id.as_str())
                            .copied()
                            .unwrap_or(0);
                        if retry_after_ms > now_ms {
                            continue;
                        }
                        let canceled = mm_sport_cancel_pending_rows(
                            &api_for_mm_sport,
                            &tracking_db_for_mm_sport,
                            rows.as_slice(),
                        )
                        .await;
                        let unresolved_active = rows
                            .iter()
                            .filter(|row| {
                                mm_sport_order_still_active(
                                    &tracking_db_for_mm_sport,
                                    row.order_id.as_str(),
                                )
                            })
                            .count();
                        let retry_ms = if unresolved_active > 0 {
                            30_000_i64
                        } else {
                            5_000_i64
                        };
                        orphan_cancel_retry_after_ms_by_condition
                            .insert(condition_id.clone(), now_ms.saturating_add(retry_ms));
                        log_event(
                            "mm_sport_orphan_condition_cancel_sweep",
                            json!({
                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                "condition_id": condition_id,
                                "attempted_cancel_count": rows.len(),
                                "resolved_cancel_count": canceled,
                                "unresolved_active_count": unresolved_active,
                                "retry_ms": retry_ms
                            }),
                        );
                    }
                    let mut refreshed_scope_token_ids: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    let mut refreshed_scope_condition_ids: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    for market in &active_markets {
                        if !market.up_token_id.trim().is_empty() {
                            refreshed_scope_token_ids.insert(market.up_token_id.trim().to_string());
                        }
                        if !market.down_token_id.trim().is_empty() {
                            refreshed_scope_token_ids
                                .insert(market.down_token_id.trim().to_string());
                        }
                        if !market.condition_id.trim().is_empty() {
                            refreshed_scope_condition_ids
                                .insert(market.condition_id.trim().to_string());
                        }
                    }
                    for (condition_id, rows) in &open_orders_by_condition {
                        if !condition_id.trim().is_empty() {
                            refreshed_scope_condition_ids.insert(condition_id.trim().to_string());
                        }
                        for row in rows {
                            if !row.token_id.trim().is_empty() {
                                refreshed_scope_token_ids.insert(row.token_id.trim().to_string());
                            }
                        }
                    }
                    let mut refreshed_scope_tokens =
                        refreshed_scope_token_ids.into_iter().collect::<Vec<_>>();
                    refreshed_scope_tokens.sort();
                    let mut refreshed_scope_conditions = refreshed_scope_condition_ids
                        .into_iter()
                        .collect::<Vec<_>>();
                    refreshed_scope_conditions.sort();
                    if refreshed_scope_tokens != wait_scope_token_ids
                        || refreshed_scope_conditions != wait_scope_condition_ids
                    {
                        wait_scope_token_ids = refreshed_scope_tokens;
                        wait_scope_condition_ids = refreshed_scope_conditions;
                        polymarket_ws_for_mm_sport.set_subscription_scope_targets(
                            STRATEGY_ID_MM_SPORT_V1,
                            wait_scope_token_ids.as_slice(),
                            wait_scope_condition_ids.as_slice(),
                        );
                    }
                    let mut active_condition_scope_lc = active_markets
                        .iter()
                        .map(|market| market.condition_id.to_ascii_lowercase())
                        .collect::<std::collections::HashSet<_>>();
                    for condition_id in open_orders_by_condition.keys() {
                        active_condition_scope_lc.insert(condition_id.to_ascii_lowercase());
                    }
                    ratio_blocked_conditions.retain(|condition_id| {
                        active_condition_scope_lc.contains(&condition_id.to_ascii_lowercase())
                    });
                    ratio_recovery_streak_by_condition
                        .retain(|condition_id, _| ratio_blocked_conditions.contains(condition_id));
                    last_min_entry_top_bid_skip_log_ms_by_condition.retain(|condition_id, _| {
                        active_condition_scope_lc.contains(&condition_id.to_ascii_lowercase())
                    });
                    last_inventory_exit_mode_log_ms_by_condition.retain(|condition_id, _| {
                        active_condition_scope_lc.contains(&condition_id.to_ascii_lowercase())
                    });
                    let mut depth_skip_active_this_pass: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    let mut ratio_infeasible_active_this_pass: std::collections::HashSet<String> =
                        std::collections::HashSet::new();

                    for market in &markets_for_scan {
                        let market_sizing =
                            mm_sport_cfg_for_loop.sizing_for_market(market.is_sports_market);
                        let quote_notional_cap_usd = match market_sizing.quote_size_mode {
                            mm::MmSportQuoteSizeMode::DepthRatio => {
                                mm_sport_refresh_available_collateral_cap_usd(
                                    &api_for_mm_sport,
                                    now_ms,
                                    &mut mm_sport_available_collateral_cached,
                                    &mut mm_sport_available_collateral_cached_at_ms,
                                    &mut mm_sport_balance_error_log_ms,
                                    &mut mm_sport_allowance_zero_fallback_log_ms,
                                    "depth_ratio",
                                    market_sizing.depth_ratio_collateral_cap_mult,
                                )
                                .await
                            }
                            mm::MmSportQuoteSizeMode::Multiple => {
                                mm_sport_refresh_available_collateral_cap_usd(
                                    &api_for_mm_sport,
                                    now_ms,
                                    &mut mm_sport_available_collateral_cached,
                                    &mut mm_sport_available_collateral_cached_at_ms,
                                    &mut mm_sport_balance_error_log_ms,
                                    &mut mm_sport_allowance_zero_fallback_log_ms,
                                    "multiple",
                                    market_sizing.multiple_collateral_cap_mult,
                                )
                                .await
                            }
                        };
                        let condition_key_lc = market.condition_id.trim().to_ascii_lowercase();
                        let fallback_exit_only =
                            fallback_exit_only_condition_ids.contains(condition_key_lc.as_str());
                        let condition_has_inventory =
                            inventory_condition_ids.iter().any(|condition_id| {
                                condition_id.eq_ignore_ascii_case(&market.condition_id)
                            });
                        let entry_pause_until = entry_pause_until_by_condition
                            .get(&market.condition_id)
                            .copied()
                            .unwrap_or(0);
                        let fill_pause_active = entry_pause_until > now_ms;
                        let market_mode_flags = mm_sport_market_mode_flags(
                            mm_sport_cfg_for_loop.exit_mode,
                            now_ms,
                            market.game_start_ts_ms,
                            mm_sport_cfg_for_loop.inventory_exit_start_sec,
                            condition_has_inventory,
                            fill_pause_active,
                        );
                        let prestart_quote_halt = market_mode_flags.prestart_quote_halt;
                        let nonsport_end_entry_halt = !market.is_sports_market
                            && mm_sport_nonsport_end_entry_halt(
                                now_ms,
                                market.market_end_ts_ms,
                                mm_sport_cfg_for_loop.nonsport_end_exit_start_sec,
                            );
                        let nonsport_entry_schedule_halt = !market.is_sports_market
                            && !mm_sport_nonsport_entry_schedule_allows_now(
                                now_ms,
                                &mm_sport_cfg_for_loop,
                            );
                        let sport_entry_schedule_halt = market.is_sports_market
                            && !mm_sport_sport_entry_schedule_allows_now(
                                now_ms,
                                &mm_sport_cfg_for_loop,
                            );
                        let fresh_entry_schedule_halt =
                            sport_entry_schedule_halt || nonsport_entry_schedule_halt;
                        let fresh_entry_halt = nonsport_end_entry_halt || fresh_entry_schedule_halt;
                        let inventory_exit_mode = market_mode_flags.inventory_exit_mode
                            || (fresh_entry_halt
                                && condition_has_inventory
                                && mm_sport_cfg_for_loop.exit_mode != mm::MmSportExitMode::NoExit)
                            || (fallback_exit_only
                                && condition_has_inventory
                                && mm_sport_cfg_for_loop.exit_mode != mm::MmSportExitMode::NoExit);
                        let hold_mode = market_mode_flags.hold_mode;
                        let post_pause_inventory_exit_mode =
                            condition_has_inventory && !fill_pause_active;
                        let bust_pause_until = bust_pause_until_by_condition
                            .get(&market.condition_id)
                            .copied()
                            .unwrap_or(0);
                        let bust_pause_active = bust_pause_until > now_ms;
                        let ratio_pause_until = ratio_pause_until_by_condition
                            .get(&market.condition_id)
                            .copied()
                            .unwrap_or(0);
                        let ratio_pause_active = ratio_pause_until > now_ms;
                        let market_rows = open_orders_by_condition
                            .get(&market.condition_id)
                            .cloned()
                            .unwrap_or_default();
                        let condition_has_sell_exposure = market_rows
                            .iter()
                            .any(|row| row.side.eq_ignore_ascii_case("SELL"));
                        if market_rows.is_empty() {
                            quote_expiry_by_condition.remove(condition_key_lc.as_str());
                        }
                        if fallback_exit_only && !inventory_exit_mode {
                            let buy_rows = market_rows
                                .iter()
                                .filter(|row| row.side.eq_ignore_ascii_case("BUY"))
                                .cloned()
                                .collect::<Vec<_>>();
                            if !buy_rows.is_empty() {
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    buy_rows.as_slice(),
                                )
                                .await;
                            }
                            continue;
                        }
                        if fresh_entry_halt {
                            let buy_rows = market_rows
                                .iter()
                                .filter(|row| row.side.eq_ignore_ascii_case("BUY"))
                                .cloned()
                                .collect::<Vec<_>>();
                            if !buy_rows.is_empty() {
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    buy_rows.as_slice(),
                                )
                                .await;
                            }
                            let last_logged = last_nonsport_end_entry_halt_log_ms_by_condition
                                .get(&market.condition_id)
                                .copied()
                                .unwrap_or(0);
                            if !buy_rows.is_empty()
                                || now_ms.saturating_sub(last_logged)
                                    >= MM_SPORT_NONSPORT_END_ENTRY_HALT_LOG_COOLDOWN_MS
                            {
                                last_nonsport_end_entry_halt_log_ms_by_condition
                                    .insert(market.condition_id.clone(), now_ms);
                                let event_name = if sport_entry_schedule_halt {
                                    "mm_sport_sport_entry_schedule_halt"
                                } else if nonsport_entry_schedule_halt {
                                    "mm_sport_nonsport_entry_schedule_halt"
                                } else {
                                    "mm_sport_nonsport_end_entry_halt"
                                };
                                log_event(
                                    event_name,
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "market_slug": market.market_slug,
                                        "market_end_ts_ms": market.market_end_ts_ms,
                                        "seconds_to_end": (market.market_end_ts_ms.saturating_sub(now_ms) / 1_000).max(0),
                                        "nonsport_end_exit_start_sec": mm_sport_cfg_for_loop.nonsport_end_exit_start_sec,
                                        "nonsport_end_entry_halt": nonsport_end_entry_halt,
                                        "nonsport_entry_schedule_halt": nonsport_entry_schedule_halt,
                                        "sport_entry_schedule_halt": sport_entry_schedule_halt,
                                        "sport_entry_schedule_days_utc": mm_sport_cfg_for_loop.sport_entry_schedule_days_utc.as_slice(),
                                        "sport_entry_schedule_start_minute_utc": mm_sport_cfg_for_loop.sport_entry_schedule_start_minute_utc,
                                        "sport_entry_schedule_end_minute_utc": mm_sport_cfg_for_loop.sport_entry_schedule_end_minute_utc,
                                        "nonsport_entry_schedule_days_utc": mm_sport_cfg_for_loop.nonsport_entry_schedule_days_utc.as_slice(),
                                        "nonsport_entry_schedule_start_minute_utc": mm_sport_cfg_for_loop.nonsport_entry_schedule_start_minute_utc,
                                        "nonsport_entry_schedule_end_minute_utc": mm_sport_cfg_for_loop.nonsport_entry_schedule_end_minute_utc,
                                        "condition_has_inventory": condition_has_inventory,
                                        "inventory_exit_mode": inventory_exit_mode,
                                        "buy_cancel_count": buy_rows.len()
                                    }),
                                );
                            }
                            if !inventory_exit_mode {
                                continue;
                            }
                        }
                        if !inventory_exit_mode {
                            if let Some(reason) = mm_sport_fresh_entry_reward_block_reason(
                                market,
                                &mm_sport_cfg_for_loop,
                            ) {
                                let buy_rows = market_rows
                                    .iter()
                                    .filter(|row| row.side.eq_ignore_ascii_case("BUY"))
                                    .cloned()
                                    .collect::<Vec<_>>();
                                if !buy_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        buy_rows.as_slice(),
                                    )
                                    .await;
                                }
                                log_event(
                                    "mm_sport_skip_fresh_entry_reward_filter",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "market_slug": market.market_slug,
                                        "reason": reason,
                                        "reward_rate_per_day": market.reward_rate_per_day,
                                        "min_reward_rate_per_day": mm_sport_cfg_for_loop.min_reward_rate_per_day,
                                        "reward_min_size_shares": market.reward_min_size_shares,
                                        "reward_max_spread": market.reward_max_spread,
                                        "require_reward_eligible": mm_sport_cfg_for_loop.require_reward_eligible,
                                        "buy_cancel_count": buy_rows.len()
                                    }),
                                );
                                continue;
                            }
                        }
                        let up_no_exit_side_paused = mm_sport_no_exit_side_pause_active(
                            &no_exit_side_pause_by_token,
                            market.up_token_id.as_str(),
                            now_ms,
                        );
                        let down_no_exit_side_paused = mm_sport_no_exit_side_pause_active(
                            &no_exit_side_pause_by_token,
                            market.down_token_id.as_str(),
                            now_ms,
                        );
                        let one_sided_quote_token_id = if mm_sport_cfg_for_loop.exit_mode
                            == mm::MmSportExitMode::NoExit
                            && !hold_mode
                        {
                            match (up_no_exit_side_paused, down_no_exit_side_paused) {
                                (true, false) => Some(market.down_token_id.clone()),
                                (false, true) => Some(market.up_token_id.clone()),
                                _ => None,
                            }
                        } else {
                            None
                        };
                        let all_no_exit_buy_sides_paused = mm_sport_cfg_for_loop.exit_mode
                            == mm::MmSportExitMode::NoExit
                            && up_no_exit_side_paused
                            && down_no_exit_side_paused;
                        if hold_mode {
                            let cleared_tokens = no_exit_side_pause_by_token
                                .iter()
                                .filter(|(_, state)| {
                                    state
                                        .condition_id
                                        .eq_ignore_ascii_case(market.condition_id.as_str())
                                })
                                .map(|(token_id, _)| token_id.clone())
                                .collect::<Vec<_>>();
                            if !cleared_tokens.is_empty() {
                                for token_id in &cleared_tokens {
                                    no_exit_side_pause_by_token.remove(token_id.as_str());
                                }
                                mm_sport_persist_no_exit_side_pauses(
                                    &tracking_db_for_mm_sport,
                                    &no_exit_side_pause_by_token,
                                );
                            }
                            if !market_rows.is_empty() {
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    market_rows.as_slice(),
                                )
                                .await;
                            }
                            let last_logged = last_no_exit_hold_log_ms_by_condition
                                .get(&market.condition_id)
                                .copied()
                                .unwrap_or(0);
                            if !market_rows.is_empty()
                                || !cleared_tokens.is_empty()
                                || now_ms.saturating_sub(last_logged)
                                    >= MM_SPORT_NO_EXIT_HOLD_LOG_COOLDOWN_MS
                            {
                                last_no_exit_hold_log_ms_by_condition
                                    .insert(market.condition_id.clone(), now_ms);
                                log_event(
                                    "mm_sport_no_exit_hold_mode",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "game_start_ts_ms": market.game_start_ts_ms,
                                        "seconds_to_start": (market.game_start_ts_ms.saturating_sub(now_ms) / 1_000).max(0),
                                        "open_order_count": market_rows.len(),
                                        "cleared_paused_token_ids": cleared_tokens
                                    }),
                                );
                            }
                            continue;
                        }
                        if mm_sport_cfg_for_loop.polymarket_live_guard_enable
                            && market.is_sports_market
                        {
                            let polymarket_ws_snapshot =
                                if let Some(game_id) = market.polymarket_sports_game_id {
                                    let shared = polymarket_sports_live_state_shared.read().await;
                                    shared.get(&game_id).cloned()
                                } else {
                                    None
                                };
                            if let Some(decision) = sports_live_guard_decision(
                                market.polymarket_sports_event_state.as_ref(),
                                polymarket_ws_snapshot.as_ref(),
                                now_ms,
                                mm_sport_cfg_for_loop.polymarket_live_guard_ws_stale_ms,
                            ) {
                                let buy_rows = market_rows
                                    .iter()
                                    .filter(|row| row.side.eq_ignore_ascii_case("BUY"))
                                    .cloned()
                                    .collect::<Vec<_>>();
                                if !buy_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        buy_rows.as_slice(),
                                    )
                                    .await;
                                }
                                let last_logged = last_polymarket_live_guard_log_ms_by_condition
                                    .get(&market.condition_id)
                                    .copied()
                                    .unwrap_or(0);
                                if now_ms.saturating_sub(last_logged) >= 30_000 {
                                    last_polymarket_live_guard_log_ms_by_condition
                                        .insert(market.condition_id.clone(), now_ms);
                                    log_event(
                                        "mm_sport_polymarket_live_guard_quote_pause",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "market_slug": market.market_slug,
                                            "game_id": decision.snapshot.game_id,
                                            "event_slug": decision.snapshot.event_slug.clone().or_else(|| market.polymarket_sports_event_slug.clone()),
                                            "source": decision.snapshot.source,
                                            "reason": decision.reason,
                                            "observed_at_ms": decision.snapshot.observed_at_ms,
                                            "inventory_exit_mode": inventory_exit_mode,
                                            "buy_cancel_count": buy_rows.len()
                                        }),
                                    );
                                }
                                if mm_sport_live_guard_should_prune_market(
                                    condition_has_inventory,
                                    condition_has_sell_exposure,
                                ) {
                                    let condition_id = market.condition_id.clone();
                                    let condition_key_lc = condition_id.trim().to_ascii_lowercase();
                                    let discovered_removed = mm_sport_remove_condition_from_markets(
                                        &mut discovered_markets,
                                        condition_id.as_str(),
                                    );
                                    let last_good_removed = mm_sport_remove_condition_from_markets(
                                        &mut last_good_discovered_markets,
                                        condition_id.as_str(),
                                    );
                                    let fallback_removed = mm_sport_remove_condition_map(
                                        &mut fallback_exit_markets_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut fallback_exit_retry_after_ms_by_condition,
                                        condition_id.as_str(),
                                    );
                                    let pause_state_removed = mm_sport_remove_condition_map(
                                        &mut entry_pause_until_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut bust_pause_until_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut ratio_pause_until_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut ratio_recovery_streak_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut last_ratio_cancel_ms_by_condition,
                                        condition_id.as_str(),
                                    );
                                    let ratio_state_removed = mm_sport_remove_condition_set(
                                        &mut ratio_blocked_conditions,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_set(
                                        &mut alpha_depth_skip_conditions,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_set(
                                        &mut depth_skip_active_conditions,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_set(
                                        &mut ratio_infeasible_active_conditions,
                                        condition_id.as_str(),
                                    );
                                    let quote_state_removed = mm_sport_remove_condition_map(
                                        &mut quote_expiry_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_token_side_map(
                                        &mut last_action_ms_by_token_side,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_token_side_map(
                                        &mut quote_cooldown_until_by_token_side,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_token_side_map(
                                        &mut last_quote_cooldown_skip_log_ms_by_token_side,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_token_side_map(
                                        &mut quote_hold_until_by_token_side,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_token_side_map(
                                        &mut last_quote_hold_skip_log_ms_by_token_side,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_token_side_map(
                                        &mut last_quote_expiration_log_by_token_side,
                                        condition_id.as_str(),
                                    );
                                    let no_exit_state_before = no_exit_side_pause_by_token.len();
                                    no_exit_side_pause_by_token.retain(|_, state| {
                                        !mm_sport_condition_key_matches(
                                            state.condition_id.as_str(),
                                            condition_id.as_str(),
                                        )
                                    });
                                    let no_exit_state_removed = no_exit_state_before
                                        .saturating_sub(no_exit_side_pause_by_token.len());
                                    if no_exit_state_removed > 0 {
                                        mm_sport_persist_no_exit_side_pauses(
                                            &tracking_db_for_mm_sport,
                                            &no_exit_side_pause_by_token,
                                        );
                                    }
                                    let log_state_removed = mm_sport_remove_condition_map(
                                        &mut last_polymarket_live_guard_log_ms_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut last_min_entry_top_bid_skip_log_ms_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut last_inventory_exit_mode_log_ms_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut last_watchdog_pause_reason_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut holder_snapshot_cache_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut holder_snapshot_retry_after_ms_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut last_holder_risk_log_ms_by_condition,
                                        condition_id.as_str(),
                                    ) + mm_sport_remove_condition_map(
                                        &mut last_holder_risk_persist_ms_by_condition,
                                        condition_id.as_str(),
                                    );
                                    if !condition_key_lc.is_empty() {
                                        live_guard_pruned_conditions_until_ms.insert(
                                            condition_key_lc,
                                            now_ms.saturating_add(MM_SPORT_LIVE_GUARD_PRUNE_TTL_MS),
                                        );
                                    }
                                    let market_removed =
                                        discovered_removed.saturating_add(last_good_removed);
                                    let forced_discovery =
                                        if market_removed.saturating_add(fallback_removed) > 0 {
                                            mm_sport_schedule_discovery_after_live_guard_prune(
                                                chrono::Utc::now().timestamp_millis(),
                                                &mut last_live_guard_prune_forced_discovery_ms,
                                                &mut last_delta_discovery_ms,
                                                &mut next_discovery_attempt_ms,
                                            )
                                        } else {
                                            false
                                        };
                                    log_event(
                                        "mm_sport_live_guard_market_pruned",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": condition_id,
                                            "market_slug": market.market_slug,
                                            "reason": decision.reason,
                                            "discovered_removed": discovered_removed,
                                            "last_good_removed": last_good_removed,
                                            "fallback_removed": fallback_removed,
                                            "pause_state_removed": pause_state_removed,
                                            "ratio_state_removed": ratio_state_removed,
                                            "quote_state_removed": quote_state_removed,
                                            "no_exit_state_removed": no_exit_state_removed,
                                            "log_state_removed": log_state_removed,
                                            "condition_has_inventory": condition_has_inventory,
                                            "condition_has_sell_exposure": condition_has_sell_exposure,
                                            "inventory_exit_mode": inventory_exit_mode,
                                            "forced_discovery": forced_discovery,
                                            "next_discovery_attempt_ms": next_discovery_attempt_ms,
                                            "prune_ttl_ms": MM_SPORT_LIVE_GUARD_PRUNE_TTL_MS
                                        }),
                                    );
                                    continue;
                                }
                                if !inventory_exit_mode {
                                    continue;
                                }
                            }
                        }
                        if mm_sport_cfg_for_loop.pregame_only
                            && market.is_sports_market
                            && market.game_start_ts_ms > 0
                            && market.game_start_ts_ms <= now_ms
                            && !inventory_exit_mode
                        {
                            if !market_rows.is_empty() {
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    market_rows.as_slice(),
                                )
                                .await;
                            }
                            continue;
                        }

                        if fill_pause_active
                            && !prestart_quote_halt
                            && mm_sport_cfg_for_loop.exit_mode != mm::MmSportExitMode::NoExit
                            && !(mm_sport_cfg_for_loop.exit_mode == mm::MmSportExitMode::Aggressive
                                && condition_has_inventory)
                        {
                            if !market_rows.is_empty() {
                                let buy_rows = market_rows
                                    .iter()
                                    .filter(|row| row.side.eq_ignore_ascii_case("BUY"))
                                    .cloned()
                                    .collect::<Vec<_>>();
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    buy_rows.as_slice(),
                                )
                                .await;
                            }
                            continue;
                        }

                        if bust_pause_active && !inventory_exit_mode {
                            if !market_rows.is_empty() {
                                let buy_rows = market_rows
                                    .iter()
                                    .filter(|row| row.side.eq_ignore_ascii_case("BUY"))
                                    .cloned()
                                    .collect::<Vec<_>>();
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    buy_rows.as_slice(),
                                )
                                .await;
                            }
                            continue;
                        }
                        if ratio_pause_active
                            && !inventory_exit_mode
                            && !(mm_sport_cfg_for_loop.exit_mode == mm::MmSportExitMode::NoExit
                                && one_sided_quote_token_id.is_some())
                        {
                            if !market_rows.is_empty() {
                                let buy_rows = market_rows
                                    .iter()
                                    .filter(|row| row.side.eq_ignore_ascii_case("BUY"))
                                    .cloned()
                                    .collect::<Vec<_>>();
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    buy_rows.as_slice(),
                                )
                                .await;
                            }
                            continue;
                        }

                        if alpha_depth_skip_conditions.contains(condition_key_lc.as_str())
                            && !inventory_exit_mode
                        {
                            depth_skip_active_this_pass.insert(condition_key_lc.clone());
                            let buy_rows = market_rows
                                .iter()
                                .filter(|row| row.side.eq_ignore_ascii_case("BUY"))
                                .cloned()
                                .collect::<Vec<_>>();
                            if !buy_rows.is_empty() {
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    buy_rows.as_slice(),
                                )
                                .await;
                            }
                            if !depth_skip_active_conditions.contains(condition_key_lc.as_str()) {
                                log_event(
                                    "mm_sport_skip_pair_depth_too_shallow",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "depth_source": "alpha_depth_skip",
                                        "pair_depth_floor_usd": MM_SPORT_LOW_DEPTH_FLOOR_USD,
                                        "buy_cancel_count": buy_rows.len()
                                    }),
                                );
                            }
                            continue;
                        }

                        let mut abort_market_after_pair_cancel = false;
                        let mut books_by_token: std::collections::HashMap<
                            String,
                            polymarket_arbitrage_bot::models::OrderBook,
                        > = std::collections::HashMap::new();
                        let mut planned_buy_shares_by_token: std::collections::HashMap<
                            String,
                            f64,
                        > = std::collections::HashMap::new();
                        let mut holder_risk_by_token: std::collections::HashMap<
                            String,
                            mm_sport_holder_intel::SideRiskAdjustment,
                        > = std::collections::HashMap::new();
                        if inventory_exit_mode {
                            let (up_book_res, down_book_res) = tokio::join!(
                                api_for_mm_sport.get_orderbook(market.up_token_id.as_str()),
                                api_for_mm_sport.get_orderbook(market.down_token_id.as_str()),
                            );
                            let up_book = match up_book_res {
                                Ok(book) => book,
                                Err(_) => continue,
                            };
                            let down_book = match down_book_res {
                                Ok(book) => book,
                                Err(_) => continue,
                            };
                            books_by_token.insert(market.up_token_id.clone(), up_book);
                            books_by_token.insert(market.down_token_id.clone(), down_book);
                        } else if let Some(active_token_id) = one_sided_quote_token_id.as_ref() {
                            let active_book = match api_for_mm_sport
                                .get_orderbook(active_token_id.as_str())
                                .await
                            {
                                Ok(book) => book,
                                Err(_) => {
                                    let active_rows = market_rows
                                        .iter()
                                        .filter(|row| {
                                            row.token_id
                                                .eq_ignore_ascii_case(active_token_id.as_str())
                                        })
                                        .cloned()
                                        .collect::<Vec<_>>();
                                    if !active_rows.is_empty() {
                                        let _ = mm_sport_cancel_pending_rows(
                                            &api_for_mm_sport,
                                            &tracking_db_for_mm_sport,
                                            active_rows.as_slice(),
                                        )
                                        .await;
                                    }
                                    continue;
                                }
                            };
                            let active_buy_rows = market_rows
                                .iter()
                                .filter(|row| {
                                    row.token_id.eq_ignore_ascii_case(active_token_id.as_str())
                                        && row.side.eq_ignore_ascii_case("BUY")
                                })
                                .cloned()
                                .collect::<Vec<_>>();
                            let (best_bid, best_ask, _best_bid_size, _best_ask_size) =
                                best_bid_ask_sizes_from_orderbook(&active_book);
                            let (Some(best_bid), Some(best_ask)) = (best_bid, best_ask) else {
                                let active_rows = market_rows
                                    .iter()
                                    .filter(|row| {
                                        row.token_id.eq_ignore_ascii_case(active_token_id.as_str())
                                    })
                                    .cloned()
                                    .collect::<Vec<_>>();
                                if !active_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        active_rows.as_slice(),
                                    )
                                    .await;
                                }
                                log_event(
                                    "mm_sport_skip_no_exit_side_book_invalid",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "token_id": active_token_id,
                                        "best_bid": best_bid,
                                        "best_ask": best_ask
                                    }),
                                );
                                continue;
                            };
                            let external_best_bid = mm_sport_external_best_bid_price(
                                &active_book,
                                active_buy_rows.as_slice(),
                                None,
                                market.minimum_tick_size,
                            )
                            .unwrap_or(0.0);
                            let min_entry_top_bid_price =
                                mm_sport_cfg_for_loop.min_entry_top_bid_price;
                            if min_entry_top_bid_price > 0.0
                                && external_best_bid < min_entry_top_bid_price
                            {
                                let active_rows = market_rows
                                    .iter()
                                    .filter(|row| {
                                        row.token_id.eq_ignore_ascii_case(active_token_id.as_str())
                                    })
                                    .cloned()
                                    .collect::<Vec<_>>();
                                if !active_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        active_rows.as_slice(),
                                    )
                                    .await;
                                }
                                let last_logged = last_min_entry_top_bid_skip_log_ms_by_condition
                                    .get(condition_key_lc.as_str())
                                    .copied()
                                    .unwrap_or(0);
                                if !active_rows.is_empty()
                                    || now_ms.saturating_sub(last_logged)
                                        >= MM_SPORT_MIN_ENTRY_TOP_BID_SKIP_LOG_COOLDOWN_MS
                                {
                                    last_min_entry_top_bid_skip_log_ms_by_condition
                                        .insert(condition_key_lc.clone(), now_ms);
                                    log_event(
                                        "mm_sport_skip_no_exit_side_min_entry_top_bid_price",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "market_slug": market.market_slug,
                                            "token_id": active_token_id,
                                            "raw_best_bid": best_bid,
                                            "external_best_bid": external_best_bid,
                                            "min_entry_top_bid_price": min_entry_top_bid_price,
                                            "buy_cancel_count": active_rows.len()
                                        }),
                                    );
                                }
                                continue;
                            }
                            if !best_bid.is_finite()
                                || !best_ask.is_finite()
                                || best_bid <= 0.0
                                || best_ask <= best_bid
                            {
                                let active_rows = market_rows
                                    .iter()
                                    .filter(|row| {
                                        row.token_id.eq_ignore_ascii_case(active_token_id.as_str())
                                    })
                                    .cloned()
                                    .collect::<Vec<_>>();
                                if !active_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        active_rows.as_slice(),
                                    )
                                    .await;
                                }
                                log_event(
                                    "mm_sport_skip_no_exit_side_book_invalid",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "token_id": active_token_id,
                                        "best_bid": best_bid,
                                        "best_ask": best_ask
                                    }),
                                );
                                continue;
                            }
                            let submit_bid_price = mm_sport_entry_bid_price(
                                best_bid,
                                market.minimum_tick_size,
                                mm_sport_entry_price_mode_for_market(
                                    market.is_sports_market,
                                    mm_sport_cfg_for_loop.entry_price_mode,
                                ),
                            );
                            let (_own_bid_shares, ext_top_bid_shares, ext_top_bid_usd) =
                                mm_sport_external_bid_depth_at_or_above(
                                    &active_book,
                                    active_buy_rows.as_slice(),
                                    None,
                                    submit_bid_price,
                                    market.minimum_tick_size,
                                );
                            if !ext_top_bid_usd.is_finite() {
                                let active_rows = market_rows
                                    .iter()
                                    .filter(|row| {
                                        row.token_id.eq_ignore_ascii_case(active_token_id.as_str())
                                    })
                                    .cloned()
                                    .collect::<Vec<_>>();
                                if !active_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        active_rows.as_slice(),
                                    )
                                    .await;
                                }
                                log_event(
                                    "mm_sport_skip_no_exit_side_depth_invalid",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "token_id": active_token_id,
                                        "ext_top_bid_shares": ext_top_bid_shares,
                                        "ext_top_bid_usd": ext_top_bid_usd,
                                        "submit_bid_price": submit_bid_price
                                    }),
                                );
                                continue;
                            }
                            let market_quote_size_mult =
                                if ext_top_bid_usd < market_sizing.min_top_depth_usd {
                                    MM_SPORT_LOW_DEPTH_QUOTE_SIZE_MULT
                                } else {
                                    market_sizing.quote_size_mult
                                };
                            let ratio_limit = market_sizing.max_share_ratio.clamp(0.01, 0.99);
                            let mut target_bid_shares = match market_sizing.quote_size_mode {
                                mm::MmSportQuoteSizeMode::Multiple => {
                                    (market.reward_min_size_shares * market_quote_size_mult)
                                        .max(1.0)
                                }
                                mm::MmSportQuoteSizeMode::DepthRatio => {
                                    let floor_shares = (market.reward_min_size_shares
                                        * MM_SPORT_LOW_DEPTH_QUOTE_SIZE_MULT)
                                        .max(1.0);
                                    mm_sport_quote_ratio_for_depth(ratio_limit, ext_top_bid_shares)
                                        .and_then(|ratio| {
                                            mm_sport_target_shares_for_ratio(
                                                ext_top_bid_shares,
                                                ratio,
                                            )
                                        })
                                        .unwrap_or(0.0)
                                        .max(floor_shares)
                                }
                            };
                            let max_quote_shares = market_sizing.max_quote_shares;
                            if max_quote_shares.is_finite() && max_quote_shares > 0.0 {
                                let original_target_bid_shares = target_bid_shares;
                                target_bid_shares =
                                    mm_sport_cap_quote_shares(target_bid_shares, max_quote_shares);
                                if target_bid_shares + 1e-9 < original_target_bid_shares {
                                    log_event(
                                        "mm_sport_quote_share_cap_applied",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "token_id": active_token_id,
                                            "quote_size_mode": market_sizing.quote_size_mode.as_str(),
                                            "is_sports_market": market.is_sports_market,
                                            "max_quote_shares": max_quote_shares,
                                            "original_quote_shares": original_target_bid_shares,
                                            "quote_shares": target_bid_shares
                                        }),
                                    );
                                }
                            }
                            if let Some(snapshot) = mm_sport_refresh_holder_intel_for_market(
                                market,
                                now_ms,
                                &tracking_db_for_mm_sport,
                                &mut holder_snapshot_cache_by_condition,
                                &mut holder_snapshot_retry_after_ms_by_condition,
                                &mut wallet_profile_cache_by_key,
                                &mut wallet_profile_retry_after_ms_by_key,
                                &mut holder_snapshot_refresh_budget,
                                &mut wallet_profile_refresh_budget,
                            )
                            .await
                            {
                                let market_risk = if active_token_id
                                    .eq_ignore_ascii_case(market.up_token_id.as_str())
                                {
                                    mm_sport_holder_intel::compute_market_risk(
                                        market,
                                        &snapshot,
                                        &wallet_profile_cache_by_key,
                                        ext_top_bid_shares,
                                        0.0,
                                        now_ms,
                                    )
                                } else {
                                    mm_sport_holder_intel::compute_market_risk(
                                        market,
                                        &snapshot,
                                        &wallet_profile_cache_by_key,
                                        0.0,
                                        ext_top_bid_shares,
                                        now_ms,
                                    )
                                };
                                mm_sport_record_holder_market_risk(
                                    &tracking_db_for_mm_sport,
                                    &market_risk,
                                    &mut last_holder_risk_persist_ms_by_condition,
                                    &mut last_holder_risk_log_ms_by_condition,
                                );
                                let side_risk = if active_token_id
                                    .eq_ignore_ascii_case(market.up_token_id.as_str())
                                {
                                    market_risk.up
                                } else {
                                    market_risk.down
                                };
                                holder_risk_by_token.insert(active_token_id.clone(), side_risk);
                            }
                            planned_buy_shares_by_token
                                .insert(active_token_id.clone(), target_bid_shares);
                            books_by_token.insert(active_token_id.clone(), active_book);
                        } else if !all_no_exit_buy_sides_paused {
                            let (up_book_res, down_book_res) = tokio::join!(
                                api_for_mm_sport.get_orderbook(market.up_token_id.as_str()),
                                api_for_mm_sport.get_orderbook(market.down_token_id.as_str()),
                            );
                            let up_book = match up_book_res {
                                Ok(book) => book,
                                Err(_) => continue,
                            };
                            let down_book = match down_book_res {
                                Ok(book) => book,
                                Err(_) => continue,
                            };
                            let condition_ratio_blocked =
                                ratio_blocked_conditions.contains(&market.condition_id);
                            let mut market_quote_size_mult = market_sizing.quote_size_mult;
                            let (up_buy_rows, down_buy_rows) = mm_sport_collect_pair_buy_rows(
                                market_rows.as_slice(),
                                market.up_token_id.as_str(),
                                market.down_token_id.as_str(),
                            );
                            let (up_best_bid, up_best_ask, _up_best_bid_size, _up_best_ask_size) =
                                best_bid_ask_sizes_from_orderbook(&up_book);
                            let (
                                down_best_bid,
                                down_best_ask,
                                _down_best_bid_size,
                                _down_best_ask_size,
                            ) = best_bid_ask_sizes_from_orderbook(&down_book);
                            let valid_pair_books =
                                match (up_best_bid, up_best_ask, down_best_bid, down_best_ask) {
                                    (
                                        Some(up_bid),
                                        Some(up_ask),
                                        Some(down_bid),
                                        Some(down_ask),
                                    ) => {
                                        up_bid.is_finite()
                                            && up_ask.is_finite()
                                            && down_bid.is_finite()
                                            && down_ask.is_finite()
                                            && up_bid > 0.0
                                            && up_ask > 0.0
                                            && down_bid > 0.0
                                            && down_ask > 0.0
                                            && up_ask > up_bid
                                            && down_ask > down_bid
                                    }
                                    _ => false,
                                };
                            if !valid_pair_books {
                                if !market_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        market_rows.as_slice(),
                                    )
                                    .await;
                                }
                                log_event(
                                    "mm_sport_skip_pair_book_invalid",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "up_best_bid": up_best_bid,
                                        "up_best_ask": up_best_ask,
                                        "down_best_bid": down_best_bid,
                                        "down_best_ask": down_best_ask
                                    }),
                                );
                                continue;
                            }
                            let up_best_bid = up_best_bid.unwrap_or(0.0);
                            let down_best_bid = down_best_bid.unwrap_or(0.0);
                            let up_external_best_bid = mm_sport_external_best_bid_price(
                                &up_book,
                                up_buy_rows.as_slice(),
                                None,
                                market.minimum_tick_size,
                            )
                            .unwrap_or(0.0);
                            let down_external_best_bid = mm_sport_external_best_bid_price(
                                &down_book,
                                down_buy_rows.as_slice(),
                                None,
                                market.minimum_tick_size,
                            )
                            .unwrap_or(0.0);
                            let min_entry_top_bid_price =
                                mm_sport_cfg_for_loop.min_entry_top_bid_price;
                            if min_entry_top_bid_price > 0.0
                                && (up_external_best_bid < min_entry_top_bid_price
                                    || down_external_best_bid < min_entry_top_bid_price)
                            {
                                let mut buy_rows = up_buy_rows.clone();
                                buy_rows.extend(down_buy_rows.clone());
                                if !buy_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        buy_rows.as_slice(),
                                    )
                                    .await;
                                }
                                let last_logged = last_min_entry_top_bid_skip_log_ms_by_condition
                                    .get(condition_key_lc.as_str())
                                    .copied()
                                    .unwrap_or(0);
                                if !buy_rows.is_empty()
                                    || now_ms.saturating_sub(last_logged)
                                        >= MM_SPORT_MIN_ENTRY_TOP_BID_SKIP_LOG_COOLDOWN_MS
                                {
                                    last_min_entry_top_bid_skip_log_ms_by_condition
                                        .insert(condition_key_lc.clone(), now_ms);
                                    log_event(
                                        "mm_sport_skip_pair_min_entry_top_bid_price",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "market_slug": market.market_slug,
                                            "up_best_bid": up_best_bid,
                                            "down_best_bid": down_best_bid,
                                            "up_external_best_bid": up_external_best_bid,
                                            "down_external_best_bid": down_external_best_bid,
                                            "min_entry_top_bid_price": min_entry_top_bid_price,
                                            "buy_cancel_count": buy_rows.len()
                                        }),
                                    );
                                }
                                continue;
                            }
                            if api_for_mm_sport.ws_enabled() {
                                let bust_window_ms = mm_sport_cfg_for_loop.bust_window_ms.max(250);
                                let tick_guard = market.minimum_tick_size.max(0.000_001) * 0.25;
                                let up_bust_shares_1s = polymarket_ws_for_mm_sport
                                    .sum_recent_market_trade_size_at_or_below_price(
                                        market.up_token_id.as_str(),
                                        bust_window_ms,
                                        up_best_bid + tick_guard,
                                    )
                                    .await;
                                let down_bust_shares_1s = polymarket_ws_for_mm_sport
                                    .sum_recent_market_trade_size_at_or_below_price(
                                        market.down_token_id.as_str(),
                                        bust_window_ms,
                                        down_best_bid + tick_guard,
                                    )
                                    .await;
                                let bust_threshold = mm_sport_cfg_for_loop.bust_shares_1s.max(1.0);
                                let bust_triggered = up_bust_shares_1s >= bust_threshold
                                    || down_bust_shares_1s >= bust_threshold;
                                if bust_triggered {
                                    let (pause_until_ms, pause_sec) =
                                        mm_sport_random_pause_until_ms(
                                            now_ms,
                                            market.condition_id.as_str(),
                                            mm_sport_cfg_for_loop.bust_pause_min_sec,
                                            mm_sport_cfg_for_loop.bust_pause_max_sec,
                                        );
                                    let entry = bust_pause_until_by_condition
                                        .entry(market.condition_id.clone())
                                        .or_insert(0);
                                    if pause_until_ms > *entry {
                                        *entry = pause_until_ms;
                                    }
                                    if !market_rows.is_empty() {
                                        let _ = mm_sport_cancel_pending_rows(
                                            &api_for_mm_sport,
                                            &tracking_db_for_mm_sport,
                                            market_rows.as_slice(),
                                        )
                                        .await;
                                    }
                                    log_event(
                                        "mm_sport_bust_pause_triggered",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "up_token_id": market.up_token_id,
                                            "down_token_id": market.down_token_id,
                                            "window_ms": bust_window_ms,
                                            "bust_shares_threshold": bust_threshold,
                                            "up_bust_shares_1s": up_bust_shares_1s,
                                            "down_bust_shares_1s": down_bust_shares_1s,
                                            "pause_sec": pause_sec,
                                            "pause_until_ms": pause_until_ms,
                                            "up_best_bid": up_best_bid,
                                            "down_best_bid": down_best_bid
                                        }),
                                    );
                                    continue;
                                }
                            }
                            let up_submit_bid_price = mm_sport_entry_bid_price(
                                up_best_bid,
                                market.minimum_tick_size,
                                mm_sport_entry_price_mode_for_market(
                                    market.is_sports_market,
                                    mm_sport_cfg_for_loop.entry_price_mode,
                                ),
                            );
                            let down_submit_bid_price = mm_sport_entry_bid_price(
                                down_best_bid,
                                market.minimum_tick_size,
                                mm_sport_entry_price_mode_for_market(
                                    market.is_sports_market,
                                    mm_sport_cfg_for_loop.entry_price_mode,
                                ),
                            );
                            let (_up_own_bid_shares, up_ext_top_bid_shares, up_ext_top_bid_usd) =
                                mm_sport_external_bid_depth_at_or_above(
                                    &up_book,
                                    up_buy_rows.as_slice(),
                                    None,
                                    up_submit_bid_price,
                                    market.minimum_tick_size,
                                );
                            let (
                                _down_own_bid_shares,
                                down_ext_top_bid_shares,
                                down_ext_top_bid_usd,
                            ) = mm_sport_external_bid_depth_at_or_above(
                                &down_book,
                                down_buy_rows.as_slice(),
                                None,
                                down_submit_bid_price,
                                market.minimum_tick_size,
                            );
                            let pair_min_top_depth_usd =
                                up_ext_top_bid_usd.min(down_ext_top_bid_usd);
                            if !pair_min_top_depth_usd.is_finite() {
                                ratio_blocked_conditions.insert(market.condition_id.clone());
                                ratio_recovery_streak_by_condition
                                    .insert(market.condition_id.clone(), 0);
                                depth_skip_active_this_pass.insert(condition_key_lc.clone());
                                if !market_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        market_rows.as_slice(),
                                    )
                                    .await;
                                }
                                if !depth_skip_active_conditions.contains(condition_key_lc.as_str())
                                {
                                    log_event(
                                        "mm_sport_skip_pair_depth_invalid",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "up_ext_top_bid_usd": up_ext_top_bid_usd,
                                            "down_ext_top_bid_usd": down_ext_top_bid_usd,
                                            "up_submit_bid_price": up_submit_bid_price,
                                            "down_submit_bid_price": down_submit_bid_price,
                                            "pair_min_top_depth_usd": pair_min_top_depth_usd,
                                            "ratio_blocked": true
                                        }),
                                    );
                                }
                                continue;
                            }
                            if pair_min_top_depth_usd < market_sizing.min_top_depth_usd {
                                market_quote_size_mult = MM_SPORT_LOW_DEPTH_QUOTE_SIZE_MULT;
                            }

                            // Hard pair-level gate: only quote this market when both outcomes
                            // can support the configured baseline reward size under max_share_ratio.
                            // If either side cannot support baseline size at ratio cap, cancel
                            // both sides and stay out until depth recovers.
                            let baseline_shares = mm_sport_reward_floor_shares_with_cap(
                                market.reward_min_size_shares,
                                MM_SPORT_PAIR_BASELINE_REWARD_MULT,
                                mm_sport_cfg_for_loop.reward_min_shares_cap,
                            );
                            let ratio = market_sizing.max_share_ratio.clamp(0.01, 0.99);
                            let required_ext_top_shares =
                                mm_sport_pair_baseline_required_ext_top_shares(
                                    baseline_shares,
                                    ratio,
                                );
                            let pair_ratio_feasible = up_ext_top_bid_shares + 1e-9
                                >= required_ext_top_shares
                                && down_ext_top_bid_shares + 1e-9 >= required_ext_top_shares;
                            if !pair_ratio_feasible {
                                ratio_blocked_conditions.insert(market.condition_id.clone());
                                ratio_recovery_streak_by_condition
                                    .insert(market.condition_id.clone(), 0);
                                ratio_infeasible_active_this_pass
                                    .insert(market.condition_id.clone());
                                if !market_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        market_rows.as_slice(),
                                    )
                                    .await;
                                }
                                if !ratio_infeasible_active_conditions
                                    .contains(market.condition_id.as_str())
                                {
                                    log_event(
                                        "mm_sport_skip_pair_ratio_baseline_infeasible",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "reward_min_size_shares": market.reward_min_size_shares,
                                            "baseline_shares": baseline_shares,
                                            "pair_baseline_reward_mult": MM_SPORT_PAIR_BASELINE_REWARD_MULT,
                                            "max_share_ratio": ratio,
                                            "required_ext_top_shares": required_ext_top_shares,
                                            "up_ext_top_bid_shares": up_ext_top_bid_shares,
                                            "down_ext_top_bid_shares": down_ext_top_bid_shares,
                                            "up_submit_bid_price": up_submit_bid_price,
                                            "down_submit_bid_price": down_submit_bid_price,
                                            "ratio_blocked": true
                                        }),
                                    );
                                }
                                continue;
                            }

                            let ratio_limit = market_sizing.max_share_ratio.clamp(0.01, 0.99);
                            let mut up_target_ratio = None;
                            let mut down_target_ratio = None;
                            let mut up_raw_quote_shares = None;
                            let mut down_raw_quote_shares = None;
                            let (quote_floor_shares, mut up_quote_shares, mut down_quote_shares) =
                                match market_sizing.quote_size_mode {
                                    mm::MmSportQuoteSizeMode::Multiple => {
                                        let floor_shares = (market.reward_min_size_shares
                                            * market_quote_size_mult)
                                            .max(1.0);
                                        (floor_shares, floor_shares, floor_shares)
                                    }
                                    mm::MmSportQuoteSizeMode::DepthRatio => {
                                        let floor_shares = (market.reward_min_size_shares
                                            * MM_SPORT_LOW_DEPTH_QUOTE_SIZE_MULT)
                                            .max(1.0);
                                        up_target_ratio = mm_sport_quote_ratio_for_depth(
                                            ratio_limit,
                                            up_ext_top_bid_shares,
                                        );
                                        down_target_ratio = mm_sport_quote_ratio_for_depth(
                                            ratio_limit,
                                            down_ext_top_bid_shares,
                                        );
                                        up_raw_quote_shares = up_target_ratio.and_then(|ratio| {
                                            mm_sport_target_shares_for_ratio(
                                                up_ext_top_bid_shares,
                                                ratio,
                                            )
                                        });
                                        down_raw_quote_shares =
                                            down_target_ratio.and_then(|ratio| {
                                                mm_sport_target_shares_for_ratio(
                                                    down_ext_top_bid_shares,
                                                    ratio,
                                                )
                                            });
                                        (
                                            floor_shares,
                                            up_raw_quote_shares.unwrap_or(0.0).max(floor_shares),
                                            down_raw_quote_shares.unwrap_or(0.0).max(floor_shares),
                                        )
                                    }
                                };
                            let max_quote_shares = market_sizing.max_quote_shares;
                            let mut pair_quote_share_cap_reduced = false;
                            if max_quote_shares.is_finite() && max_quote_shares > 0.0 {
                                let original_up_quote_shares = up_quote_shares;
                                let original_down_quote_shares = down_quote_shares;
                                up_quote_shares =
                                    mm_sport_cap_quote_shares(up_quote_shares, max_quote_shares);
                                down_quote_shares =
                                    mm_sport_cap_quote_shares(down_quote_shares, max_quote_shares);
                                if up_quote_shares + 1e-9 < original_up_quote_shares
                                    || down_quote_shares + 1e-9 < original_down_quote_shares
                                {
                                    pair_quote_share_cap_reduced = true;
                                    log_event(
                                        "mm_sport_quote_share_cap_applied",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "quote_size_mode": market_sizing.quote_size_mode.as_str(),
                                            "is_sports_market": market.is_sports_market,
                                            "max_quote_shares": max_quote_shares,
                                            "original_up_quote_shares": original_up_quote_shares,
                                            "original_down_quote_shares": original_down_quote_shares,
                                            "up_quote_shares": up_quote_shares,
                                            "down_quote_shares": down_quote_shares
                                        }),
                                    );
                                }
                            }
                            let up_ratio =
                                mm_sport_target_share_ratio(up_quote_shares, up_ext_top_bid_shares);
                            let down_ratio = mm_sport_target_share_ratio(
                                down_quote_shares,
                                down_ext_top_bid_shares,
                            );
                            let pair_ratio_ok = up_ratio
                                .map(|ratio| ratio <= ratio_limit + 1e-9)
                                .unwrap_or(false)
                                && down_ratio
                                    .map(|ratio| ratio <= ratio_limit + 1e-9)
                                    .unwrap_or(false);
                            if !pair_ratio_ok {
                                ratio_blocked_conditions.insert(market.condition_id.clone());
                                ratio_recovery_streak_by_condition
                                    .insert(market.condition_id.clone(), 0);
                                let pause_ms = i64::try_from(
                                    mm_sport_cfg_for_loop.ratio_pause_sec.saturating_mul(1_000),
                                )
                                .ok()
                                .unwrap_or(i64::MAX);
                                let pause_until_ms = now_ms.saturating_add(pause_ms);
                                let entry = ratio_pause_until_by_condition
                                    .entry(market.condition_id.clone())
                                    .or_insert(0);
                                if *entry <= now_ms {
                                    *entry = pause_until_ms;
                                    log_event(
                                        "mm_sport_ratio_pause_started",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "source": "pair_plan",
                                            "ratio_pause_sec": mm_sport_cfg_for_loop.ratio_pause_sec,
                                            "ratio_pause_until_ms": pause_until_ms,
                                            "max_share_ratio": ratio_limit,
                                            "up_ratio": up_ratio,
                                            "down_ratio": down_ratio
                                        }),
                                    );
                                }
                                let can_cancel_on_ratio = last_ratio_cancel_ms_by_condition
                                    .get(&market.condition_id)
                                    .map(|last| {
                                        now_ms.saturating_sub(*last)
                                            >= mm_sport_cfg_for_loop.ratio_breach_cancel_cooldown_ms
                                    })
                                    .unwrap_or(true);
                                if can_cancel_on_ratio && !market_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        market_rows.as_slice(),
                                    )
                                    .await;
                                    last_ratio_cancel_ms_by_condition
                                        .insert(market.condition_id.clone(), now_ms);
                                }
                                log_event(
                                    "mm_sport_skip_pair_ratio_limit_exceeded",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "quote_size_mode": market_sizing.quote_size_mode.as_str(),
                                        "quote_floor_shares": quote_floor_shares,
                                        "up_quote_shares": up_quote_shares,
                                        "down_quote_shares": down_quote_shares,
                                        "up_target_ratio": up_target_ratio,
                                        "down_target_ratio": down_target_ratio,
                                        "up_raw_quote_shares": up_raw_quote_shares,
                                        "down_raw_quote_shares": down_raw_quote_shares,
                                        "max_share_ratio": ratio_limit,
                                        "up_ext_top_bid_shares": up_ext_top_bid_shares,
                                        "down_ext_top_bid_shares": down_ext_top_bid_shares,
                                        "up_submit_bid_price": up_submit_bid_price,
                                        "down_submit_bid_price": down_submit_bid_price,
                                        "up_ratio": up_ratio,
                                        "down_ratio": down_ratio,
                                        "ratio_blocked": true,
                                        "ratio_cancel_cooldown_ms": mm_sport_cfg_for_loop.ratio_breach_cancel_cooldown_ms,
                                        "ratio_cancel_executed": can_cancel_on_ratio
                                    }),
                                );
                                continue;
                            }
                            if condition_ratio_blocked {
                                let resume_limit =
                                    (ratio_limit * MM_SPORT_RATIO_RESUME_MULTIPLIER).max(0.000_001);
                                let pair_resume_ok = up_ratio
                                    .map(|ratio| ratio <= resume_limit + 1e-9)
                                    .unwrap_or(false)
                                    && down_ratio
                                        .map(|ratio| ratio <= resume_limit + 1e-9)
                                        .unwrap_or(false);
                                if !pair_resume_ok {
                                    ratio_recovery_streak_by_condition
                                        .insert(market.condition_id.clone(), 0);
                                    continue;
                                }
                                let streak = ratio_recovery_streak_by_condition
                                    .entry(market.condition_id.clone())
                                    .or_insert(0);
                                *streak = streak.saturating_add(1);
                                if *streak < MM_SPORT_RATIO_RESUME_CONSECUTIVE_CHECKS {
                                    log_event(
                                        "mm_sport_ratio_block_recovery_pending",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "streak": *streak,
                                            "required_consecutive_checks": MM_SPORT_RATIO_RESUME_CONSECUTIVE_CHECKS,
                                            "resume_ratio_limit": resume_limit,
                                            "up_ratio": up_ratio,
                                            "down_ratio": down_ratio
                                        }),
                                    );
                                    continue;
                                }
                                ratio_blocked_conditions.remove(&market.condition_id);
                                ratio_recovery_streak_by_condition.remove(&market.condition_id);
                                log_event(
                                    "mm_sport_ratio_block_cleared",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "required_consecutive_checks": MM_SPORT_RATIO_RESUME_CONSECUTIVE_CHECKS,
                                        "resume_ratio_limit": resume_limit,
                                        "up_ratio": up_ratio,
                                        "down_ratio": down_ratio
                                    }),
                                );
                            }
                            if let Some(pair_budget_usd) = quote_notional_cap_usd {
                                let pair_budget_usd = pair_budget_usd.max(0.0);
                                let raw_up_notional_usd =
                                    up_quote_shares.max(0.0) * up_best_bid.max(0.0);
                                let raw_down_notional_usd =
                                    down_quote_shares.max(0.0) * down_best_bid.max(0.0);
                                let raw_pair_notional_usd =
                                    raw_up_notional_usd + raw_down_notional_usd;
                                let mut scale = 1.0_f64;
                                if !raw_pair_notional_usd.is_finite()
                                    || raw_pair_notional_usd <= 0.0
                                    || !pair_budget_usd.is_finite()
                                    || pair_budget_usd <= 0.0
                                {
                                    scale = 0.0;
                                } else if raw_pair_notional_usd > pair_budget_usd + 1e-9 {
                                    scale =
                                        (pair_budget_usd / raw_pair_notional_usd).clamp(0.0, 1.0);
                                }
                                if scale < 1.0 - 1e-9 {
                                    up_quote_shares *= scale;
                                    down_quote_shares *= scale;
                                    if mm_sport_cfg_for_loop.verbose_budget_events {
                                        let scaled_up_notional_usd =
                                            up_quote_shares.max(0.0) * up_best_bid.max(0.0);
                                        let scaled_down_notional_usd =
                                            down_quote_shares.max(0.0) * down_best_bid.max(0.0);
                                        log_event(
                                            "mm_sport_collateral_pair_budget_scaled",
                                            json!({
                                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                "condition_id": market.condition_id,
                                                "quote_size_mode": market_sizing.quote_size_mode.as_str(),
                                                "pair_budget_usd": pair_budget_usd,
                                                "raw_pair_notional_usd": raw_pair_notional_usd,
                                                "raw_up_notional_usd": raw_up_notional_usd,
                                                "raw_down_notional_usd": raw_down_notional_usd,
                                                "scale": scale,
                                                "scaled_up_notional_usd": scaled_up_notional_usd,
                                                "scaled_down_notional_usd": scaled_down_notional_usd
                                            }),
                                        );
                                    }
                                }
                            }

                            let reward_min_shares = if mm_sport_cfg_for_loop.require_reward_eligible
                                || !market.is_sports_market
                            {
                                market.reward_min_size_shares.max(0.0)
                            } else {
                                0.0
                            };
                            let up_min_quote_shares = (market.minimum_order_size_usd.max(1.0)
                                / up_best_bid.max(0.000_001))
                            .max(1.0)
                            .max(reward_min_shares);
                            let down_min_quote_shares = (market.minimum_order_size_usd.max(1.0)
                                / down_best_bid.max(0.000_001))
                            .max(1.0)
                            .max(reward_min_shares);
                            if market_sizing.quote_size_mode == mm::MmSportQuoteSizeMode::DepthRatio
                                && !pair_quote_share_cap_reduced
                                && (up_quote_shares + 1e-9 < up_min_quote_shares
                                    || down_quote_shares + 1e-9 < down_min_quote_shares)
                            {
                                let original_up_quote_shares = up_quote_shares;
                                let original_down_quote_shares = down_quote_shares;
                                if let Some((
                                    adjusted_up_quote_shares,
                                    adjusted_down_quote_shares,
                                    adjusted_pair_notional_usd,
                                )) = mm_sport_depth_ratio_clamp_pair_minimums(
                                    up_quote_shares,
                                    up_min_quote_shares,
                                    up_best_bid,
                                    down_quote_shares,
                                    down_min_quote_shares,
                                    down_best_bid,
                                    mm_sport_available_collateral_cached,
                                ) {
                                    up_quote_shares = adjusted_up_quote_shares;
                                    down_quote_shares = adjusted_down_quote_shares;
                                    log_event(
                                        "mm_sport_depth_ratio_pair_min_size_clamped",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "original_up_quote_shares": original_up_quote_shares,
                                            "original_down_quote_shares": original_down_quote_shares,
                                            "up_quote_shares": up_quote_shares,
                                            "down_quote_shares": down_quote_shares,
                                            "up_min_quote_shares": up_min_quote_shares,
                                            "down_min_quote_shares": down_min_quote_shares,
                                            "adjusted_pair_notional_usd": adjusted_pair_notional_usd,
                                            "available_collateral_usd": mm_sport_available_collateral_cached
                                        }),
                                    );
                                }
                            }
                            if up_quote_shares + 1e-9 < up_min_quote_shares
                                || down_quote_shares + 1e-9 < down_min_quote_shares
                            {
                                if !market_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        market_rows.as_slice(),
                                    )
                                    .await;
                                }
                                log_event(
                                    "mm_sport_skip_pair_min_size",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "up_quote_shares": up_quote_shares,
                                        "down_quote_shares": down_quote_shares,
                                        "up_min_quote_shares": up_min_quote_shares,
                                        "down_min_quote_shares": down_min_quote_shares
                                    }),
                                );
                                continue;
                            }
                            if let Some(snapshot) = mm_sport_refresh_holder_intel_for_market(
                                market,
                                now_ms,
                                &tracking_db_for_mm_sport,
                                &mut holder_snapshot_cache_by_condition,
                                &mut holder_snapshot_retry_after_ms_by_condition,
                                &mut wallet_profile_cache_by_key,
                                &mut wallet_profile_retry_after_ms_by_key,
                                &mut holder_snapshot_refresh_budget,
                                &mut wallet_profile_refresh_budget,
                            )
                            .await
                            {
                                let market_risk = mm_sport_holder_intel::compute_market_risk(
                                    market,
                                    &snapshot,
                                    &wallet_profile_cache_by_key,
                                    up_ext_top_bid_shares,
                                    down_ext_top_bid_shares,
                                    now_ms,
                                );
                                mm_sport_record_holder_market_risk(
                                    &tracking_db_for_mm_sport,
                                    &market_risk,
                                    &mut last_holder_risk_persist_ms_by_condition,
                                    &mut last_holder_risk_log_ms_by_condition,
                                );
                                holder_risk_by_token
                                    .insert(market.up_token_id.clone(), market_risk.up);
                                holder_risk_by_token
                                    .insert(market.down_token_id.clone(), market_risk.down);
                            }
                            planned_buy_shares_by_token
                                .insert(market.up_token_id.clone(), up_quote_shares);
                            planned_buy_shares_by_token
                                .insert(market.down_token_id.clone(), down_quote_shares);
                            books_by_token.insert(market.up_token_id.clone(), up_book);
                            books_by_token.insert(market.down_token_id.clone(), down_book);
                        }

                        for token_id in [&market.up_token_id, &market.down_token_id] {
                            let token_rows = market_rows
                                .iter()
                                .filter(|row| row.token_id.eq_ignore_ascii_case(token_id))
                                .cloned()
                                .collect::<Vec<_>>();
                            let buy_rows = token_rows
                                .iter()
                                .filter(|row| row.side.eq_ignore_ascii_case("BUY"))
                                .cloned()
                                .collect::<Vec<_>>();
                            let sell_rows = token_rows
                                .iter()
                                .filter(|row| row.side.eq_ignore_ascii_case("SELL"))
                                .cloned()
                                .collect::<Vec<_>>();
                            let token_paused_in_no_exit = mm_sport_cfg_for_loop.exit_mode
                                == mm::MmSportExitMode::NoExit
                                && mm_sport_no_exit_side_pause_active(
                                    &no_exit_side_pause_by_token,
                                    token_id.as_str(),
                                    now_ms,
                                );
                            if !inventory_exit_mode
                                && (token_paused_in_no_exit
                                    || all_no_exit_buy_sides_paused
                                    || one_sided_quote_token_id
                                        .as_ref()
                                        .map(|active_token_id| {
                                            !token_id.eq_ignore_ascii_case(active_token_id.as_str())
                                        })
                                        .unwrap_or(false))
                            {
                                if !buy_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        buy_rows.as_slice(),
                                    )
                                    .await;
                                }
                                if !sell_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        sell_rows.as_slice(),
                                    )
                                    .await;
                                }
                                continue;
                            }
                            let Some(book) = books_by_token.get(token_id.as_str()) else {
                                if !token_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        token_rows.as_slice(),
                                    )
                                    .await;
                                }
                                continue;
                            };
                            let (best_bid, best_ask_opt, _best_bid_size, _best_ask_size) =
                                best_bid_ask_sizes_from_orderbook(book);
                            let Some(best_bid) = best_bid else {
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    token_rows.as_slice(),
                                )
                                .await;
                                continue;
                            };
                            if !best_bid.is_finite() || best_bid <= 0.0 {
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    token_rows.as_slice(),
                                )
                                .await;
                                continue;
                            }
                            let aggressive_inventory_exit = inventory_exit_mode
                                && mm_sport_cfg_for_loop.exit_mode
                                    == mm::MmSportExitMode::Aggressive;
                            let best_ask = if aggressive_inventory_exit {
                                best_ask_opt.unwrap_or(best_bid)
                            } else {
                                let Some(best_ask) = best_ask_opt else {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        token_rows.as_slice(),
                                    )
                                    .await;
                                    continue;
                                };
                                best_ask
                            };
                            if !best_ask.is_finite()
                                || best_ask <= 0.0
                                || (!aggressive_inventory_exit && best_ask <= best_bid)
                            {
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    token_rows.as_slice(),
                                )
                                .await;
                                continue;
                            }

                            let inventory_surplus = inventory_by_token
                                .get(token_id)
                                .copied()
                                .unwrap_or(0.0)
                                .max(0.0);
                            let buy_key = format!("{}:{}:BUY", market.condition_id, token_id);
                            let sell_key = format!("{}:{}:SELL", market.condition_id, token_id);
                            let now_ms_local = chrono::Utc::now().timestamp_millis();
                            let can_buy_action = last_action_ms_by_token_side
                                .get(buy_key.as_str())
                                .map(|last| {
                                    now_ms_local.saturating_sub(*last)
                                        >= mm_sport_cfg_for_loop.reprice_min_interval_ms
                                })
                                .unwrap_or(true);
                            let can_sell_action = last_action_ms_by_token_side
                                .get(sell_key.as_str())
                                .map(|last| {
                                    now_ms_local.saturating_sub(*last)
                                        >= mm_sport_cfg_for_loop.reprice_min_interval_ms
                                })
                                .unwrap_or(true);
                            let can_sell_cleanup_action =
                                if mm_sport_cfg_for_loop.exit_mode == mm::MmSportExitMode::NoExit {
                                    true
                                } else {
                                    can_sell_action
                                };

                            if inventory_exit_mode {
                                let aggressive_immediate_exit = mm_sport_cfg_for_loop.exit_mode
                                    == mm::MmSportExitMode::Aggressive
                                    && inventory_surplus > 0.0;
                                let can_buy_cancel_action = if aggressive_immediate_exit {
                                    true
                                } else {
                                    can_buy_action
                                };
                                let can_sell_action_now = if aggressive_immediate_exit {
                                    true
                                } else {
                                    can_sell_action
                                };
                                let last_inventory_exit_log =
                                    last_inventory_exit_mode_log_ms_by_condition
                                        .get(condition_key_lc.as_str())
                                        .copied()
                                        .unwrap_or(0);
                                if now_ms_local.saturating_sub(last_inventory_exit_log)
                                    >= MM_SPORT_INVENTORY_EXIT_MODE_LOG_COOLDOWN_MS
                                {
                                    last_inventory_exit_mode_log_ms_by_condition
                                        .insert(condition_key_lc.clone(), now_ms_local);
                                    log_event(
                                        "mm_sport_inventory_exit_mode",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "token_id": token_id,
                                            "game_start_ts_ms": market.game_start_ts_ms,
                                            "market_end_ts_ms": market.market_end_ts_ms,
                                            "prestart_quote_halt": prestart_quote_halt,
                                            "nonsport_end_entry_halt": nonsport_end_entry_halt,
                                            "nonsport_entry_schedule_halt": nonsport_entry_schedule_halt,
                                            "sport_entry_schedule_halt": sport_entry_schedule_halt,
                                            "inventory_triggered_exit_mode": post_pause_inventory_exit_mode,
                                            "condition_has_inventory": condition_has_inventory,
                                            "fill_pause_active": fill_pause_active,
                                            "entry_pause_until_ms": entry_pause_until,
                                            "exit_mode": mm_sport_cfg_for_loop.exit_mode.as_str(),
                                            "seconds_to_start": (market.game_start_ts_ms.saturating_sub(now_ms_local) / 1_000).max(0),
                                            "seconds_to_end": (market.market_end_ts_ms.saturating_sub(now_ms_local) / 1_000).max(0),
                                            "inventory_shares": inventory_surplus
                                        }),
                                    );
                                }
                                if !buy_rows.is_empty() && can_buy_cancel_action {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        buy_rows.as_slice(),
                                    )
                                    .await;
                                    last_action_ms_by_token_side
                                        .insert(buy_key.clone(), now_ms_local);
                                }

                                let mut desired_exit_shares = inventory_surplus.max(0.0);
                                if desired_exit_shares <= 0.0 {
                                    if !sell_rows.is_empty() && can_sell_action_now {
                                        let _ = mm_sport_cancel_pending_rows(
                                            &api_for_mm_sport,
                                            &tracking_db_for_mm_sport,
                                            sell_rows.as_slice(),
                                        )
                                        .await;
                                        last_action_ms_by_token_side
                                            .insert(sell_key.clone(), now_ms_local);
                                    }
                                    continue;
                                }

                                let second_best_bid = if mm_sport_cfg_for_loop.exit_mode
                                    == mm::MmSportExitMode::Normal
                                    && mm_sport_force_exit_mode(
                                        now_ms_local,
                                        market.game_start_ts_ms,
                                    ) {
                                    nth_best_bid_from_orderbook(book, 2)
                                } else {
                                    None
                                };
                                let inventory_exit_avg_entry_price = tracking_db_for_mm_sport
                                    .get_entry_fill_avg_price_for_strategy_condition_token(
                                        STRATEGY_ID_MM_SPORT_V1,
                                        market.condition_id.as_str(),
                                        token_id.as_str(),
                                    )
                                    .ok()
                                    .flatten()
                                    .map(|(price, _units)| price);
                                let mut exit_order_plan = mm_sport_exit_order_plan(
                                    mm_sport_cfg_for_loop.exit_mode,
                                    now_ms_local,
                                    market.game_start_ts_ms,
                                    best_bid,
                                    best_ask,
                                    market.minimum_tick_size,
                                    second_best_bid,
                                );
                                if let Some((original_exit_price, min_exit_price)) =
                                    mm_sport_apply_inventory_exit_price_floor(
                                        &mut exit_order_plan,
                                        inventory_exit_avg_entry_price,
                                        mm_sport_cfg_for_loop.inventory_exit_max_loss_cents,
                                        market.minimum_tick_size,
                                    )
                                {
                                    log_event(
                                        "mm_sport_inventory_exit_price_floor_applied",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "market_slug": market.market_slug,
                                            "token_id": token_id,
                                            "avg_entry_price": inventory_exit_avg_entry_price,
                                            "max_loss_cents": mm_sport_cfg_for_loop.inventory_exit_max_loss_cents,
                                            "min_exit_price": min_exit_price,
                                            "original_exit_price": original_exit_price,
                                            "submit_exit_price": exit_order_plan.submit_exit_price,
                                            "force_exit_mode": exit_order_plan.force_exit_mode,
                                            "aggressive_mode": exit_order_plan.aggressive_mode,
                                            "submit_post_only": exit_order_plan.submit_post_only
                                        }),
                                    );
                                }
                                if exit_order_plan.force_exit_mode {
                                    log_event(
                                        "mm_sport_inventory_exit_force_mode",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "token_id": token_id,
                                            "seconds_to_start": (market.game_start_ts_ms.saturating_sub(now_ms_local) / 1_000).max(0),
                                            "target_price": exit_order_plan.submit_exit_price,
                                            "target_level": exit_order_plan.target_level,
                                            "submit_post_only": false
                                        }),
                                    );
                                }
                                if exit_order_plan.aggressive_mode {
                                    log_event(
                                        "mm_sport_inventory_exit_aggressive_submit",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "token_id": token_id,
                                            "target_price": exit_order_plan.submit_exit_price,
                                            "size_shares": desired_exit_shares,
                                            "submit_post_only": exit_order_plan.submit_post_only
                                        }),
                                    );
                                }

                                let live_balance_shares = match timeout(
                                    Duration::from_millis(1_500),
                                    api_for_mm_sport.check_balance_only(token_id.as_str()),
                                )
                                .await
                                {
                                    Ok(Ok(balance)) => Some(shares_from_balance_decimal(balance)),
                                    Ok(Err(_)) | Err(_) => None,
                                };
                                let (effective_exit_shares, reconcile_shares) =
                                    mm_sport_effective_exit_shares(
                                        desired_exit_shares,
                                        live_balance_shares,
                                    );
                                if reconcile_shares > 1e-6 {
                                    let live_balance_after = effective_exit_shares.max(0.0);
                                    let consume_key = format!(
                                        "mm_sport_live_balance_clamp:{}:{}:{}:{}:{:.6}:{:.6}",
                                        STRATEGY_ID_MM_SPORT_V1,
                                        market.condition_id,
                                        token_id,
                                        now_ms_local,
                                        desired_exit_shares,
                                        live_balance_after
                                    );
                                    let reconcile_reason = json!({
                                        "mode": "mm_sport_inventory_exit_live_balance_clamp",
                                        "db_inventory_shares_before": desired_exit_shares,
                                        "wallet_inventory_shares_live": live_balance_shares,
                                        "submit_exit_shares": live_balance_after,
                                        "force_exit_mode": exit_order_plan.force_exit_mode,
                                        "aggressive_mode": exit_order_plan.aggressive_mode
                                    })
                                    .to_string();
                                    match tracking_db_for_mm_sport.consume_inventory_units(
                                        consume_key.as_str(),
                                        STRATEGY_ID_MM_SPORT_V1,
                                        "1d",
                                        market.period_timestamp,
                                        market.condition_id.as_str(),
                                        token_id.as_str(),
                                        reconcile_shares,
                                        Some(live_balance_after),
                                        "mm_inventory_exit_live_balance",
                                        Some(reconcile_reason.as_str()),
                                    ) {
                                        Ok(result) => {
                                            inventory_by_token
                                                .insert(token_id.to_string(), live_balance_after);
                                            desired_exit_shares = live_balance_after;
                                            log_event(
                                                "mm_sport_inventory_exit_live_balance_clamp",
                                                json!({
                                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                    "condition_id": market.condition_id,
                                                    "token_id": token_id,
                                                    "db_inventory_shares_before": inventory_surplus,
                                                    "wallet_inventory_shares_live": live_balance_shares,
                                                    "submit_exit_shares": live_balance_after,
                                                    "reconciled_shares": result.applied_units,
                                                    "db_inventory_shares_after": result.db_units_after,
                                                    "force_exit_mode": exit_order_plan.force_exit_mode,
                                                    "aggressive_mode": exit_order_plan.aggressive_mode
                                                }),
                                            );
                                        }
                                        Err(reconcile_err) => {
                                            desired_exit_shares = live_balance_after;
                                            log_event(
                                                "mm_sport_inventory_exit_live_balance_reconcile_failed",
                                                json!({
                                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                    "condition_id": market.condition_id,
                                                    "token_id": token_id,
                                                    "db_inventory_shares_before": inventory_surplus,
                                                    "wallet_inventory_shares_live": live_balance_shares,
                                                    "submit_exit_shares": live_balance_after,
                                                    "reconciled_shares": reconcile_shares,
                                                    "error": reconcile_err.to_string()
                                                }),
                                            );
                                        }
                                    }
                                } else {
                                    desired_exit_shares = effective_exit_shares;
                                }

                                // Inventory exit must clear exposure before start:
                                // enforce exchange floor only (reward min-size is bypassed).
                                let exchange_min_shares = (market.minimum_order_size_usd.max(1.0)
                                    / exit_order_plan.submit_exit_price)
                                    .max(1.0);
                                let min_exit_shares = exchange_min_shares;
                                if desired_exit_shares + 1e-9 < min_exit_shares {
                                    if !sell_rows.is_empty() && can_sell_action_now {
                                        let _ = mm_sport_cancel_pending_rows(
                                            &api_for_mm_sport,
                                            &tracking_db_for_mm_sport,
                                            sell_rows.as_slice(),
                                        )
                                        .await;
                                        last_action_ms_by_token_side
                                            .insert(sell_key.clone(), now_ms_local);
                                    }
                                    log_event(
                                        "mm_sport_inventory_exit_skip_min_size",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "token_id": token_id,
                                            "inventory_shares": desired_exit_shares,
                                            "min_exit_shares": min_exit_shares,
                                            "exchange_min_shares": exchange_min_shares,
                                            "reward_min_shares": 0.0,
                                            "submit_exit_price": exit_order_plan.submit_exit_price,
                                            "force_exit_mode": exit_order_plan.force_exit_mode,
                                            "aggressive_mode": exit_order_plan.aggressive_mode
                                        }),
                                    );
                                    continue;
                                }

                                let desired_exit_usd =
                                    desired_exit_shares * exit_order_plan.submit_exit_price;
                                let (_own_ask_shares, ext_top_ask_shares, ext_top_ask_usd) =
                                    if exit_order_plan.submit_post_only {
                                        mm_sport_external_ask_depth_at_or_below(
                                            &book,
                                            sell_rows.as_slice(),
                                            None,
                                            exit_order_plan.submit_exit_price,
                                            market.minimum_tick_size,
                                        )
                                    } else {
                                        (0.0, 0.0, 0.0)
                                    };
                                let mut keep_sell_id: Option<String> = None;
                                let mut sell_cancel_rows = Vec::new();
                                for row in &sell_rows {
                                    let order_id = row.order_id.trim();
                                    let row_expired = order_expiry_ms_by_order_id
                                        .get(order_id)
                                        .map(|expiry_ms| now_ms_local >= *expiry_ms)
                                        .unwrap_or(false);
                                    if !aggressive_immediate_exit
                                        && keep_sell_id.is_none()
                                        && !row_expired
                                        && mm_sport_order_matches_target(
                                            row,
                                            exit_order_plan.submit_exit_price,
                                            desired_exit_usd,
                                            market.minimum_tick_size,
                                            mm_sport_cfg_for_loop.size_requote_delta_pct,
                                        )
                                    {
                                        keep_sell_id = Some(row.order_id.clone());
                                    } else {
                                        sell_cancel_rows.push(row.clone());
                                    }
                                }
                                if !sell_cancel_rows.is_empty() && can_sell_action_now {
                                    let canceled = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        sell_cancel_rows.as_slice(),
                                    )
                                    .await;
                                    last_action_ms_by_token_side
                                        .insert(sell_key.clone(), now_ms_local);
                                    let unresolved_active = sell_cancel_rows
                                        .iter()
                                        .filter(|row| {
                                            mm_sport_order_still_active(
                                                &tracking_db_for_mm_sport,
                                                row.order_id.as_str(),
                                            )
                                        })
                                        .map(|row| row.order_id.clone())
                                        .collect::<Vec<_>>();
                                    if !unresolved_active.is_empty() {
                                        log_event(
                                            "mm_sport_requote_blocked_unresolved_cancel",
                                            json!({
                                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                "condition_id": market.condition_id,
                                                "token_id": token_id,
                                                "side": "SELL",
                                                "attempted_cancel_count": sell_cancel_rows.len(),
                                                "resolved_cancel_count": canceled,
                                                "unresolved_active_count": unresolved_active.len(),
                                                "unresolved_active_order_ids": unresolved_active.iter().take(10).cloned().collect::<Vec<_>>()
                                            }),
                                        );
                                        keep_sell_id = unresolved_active.first().cloned();
                                    } else {
                                        keep_sell_id = None;
                                    }
                                }

                                if keep_sell_id.is_none() && can_sell_action_now {
                                    let allowance_refresh_ms = i64::try_from(
                                        mm_sport_cfg_for_loop
                                            .allowance_refresh_sec
                                            .saturating_mul(1_000),
                                    )
                                    .ok()
                                    .unwrap_or(60_000);
                                    let allowance_due = last_allowance_refresh_ms_by_token
                                        .get(token_id)
                                        .map(|last| {
                                            now_ms_local.saturating_sub(*last)
                                                >= allowance_refresh_ms
                                        })
                                        .unwrap_or(true);
                                    if allowance_due {
                                        let _ = api_for_mm_sport
                                            .update_balance_allowance_for_sell(token_id)
                                            .await;
                                        last_allowance_refresh_ms_by_token
                                            .insert(token_id.to_string(), now_ms_local);
                                    }
                                    let (expiration_ts, expiration_ms, expiration_ttl_sec) =
                                        mm_sport_condition_quote_expiration(
                                            &mut quote_expiry_by_condition,
                                            now_ms_local,
                                            market.condition_id.as_str(),
                                            mm_sport_cfg_for_loop.quote_expiry_min_sec,
                                            mm_sport_cfg_for_loop.quote_expiry_max_sec,
                                        );
                                    match mm_sport_place_order(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        market,
                                        token_id,
                                        "SELL",
                                        exit_order_plan.submit_exit_price,
                                        desired_exit_shares,
                                        expiration_ts,
                                        now_ms_local,
                                        exit_order_plan.submit_post_only,
                                        mm_sport_cfg_for_loop.order_submit_concurrency,
                                    )
                                    .await
                                    {
                                        Ok(Some(order_id)) => {
                                            order_expiry_ms_by_order_id
                                                .insert(order_id, expiration_ms);
                                            last_action_ms_by_token_side
                                                .insert(sell_key.clone(), now_ms_local);
                                            if mm_sport_should_log_order_expiration_update(
                                                &mut last_quote_expiration_log_by_token_side,
                                                market.condition_id.as_str(),
                                                token_id,
                                                "SELL",
                                                expiration_ms,
                                                expiration_ttl_sec,
                                            ) {
                                                log_event(
                                                    "mm_sport_order_expiration_set",
                                                    json!({
                                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                        "condition_id": market.condition_id,
                                                        "token_id": token_id,
                                                        "side": "SELL",
                                                        "ext_top_ask_shares": ext_top_ask_shares,
                                                        "ext_top_ask_usd": ext_top_ask_usd,
                                                        "post_only": exit_order_plan.submit_post_only,
                                                        "expiration_ts": expiration_ts,
                                                        "expiration_ms": expiration_ms,
                                                        "expiration_ttl_sec": expiration_ttl_sec
                                                    }),
                                                );
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(e) => {
                                            let err_text = e.to_string();
                                            if tick_metadata_backoff_error(err_text.as_str()) {
                                                let retry_ms = parse_remaining_ms_from_error(
                                                    err_text.as_str(),
                                                )
                                                .unwrap_or(30_000)
                                                .clamp(5_000, 300_000);
                                                let defer_until =
                                                    now_ms_local.saturating_add(retry_ms);
                                                last_action_ms_by_token_side
                                                    .insert(sell_key.clone(), defer_until);
                                                log_event(
                                                    "mm_sport_inventory_exit_backoff_tick_metadata",
                                                    json!({
                                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                        "condition_id": market.condition_id,
                                                        "token_id": token_id,
                                                        "defer_until_ms": defer_until,
                                                        "retry_ms": retry_ms,
                                                        "error": err_text.clone()
                                                    }),
                                                );
                                            }
                                            let error_kind =
                                                classify_submit_error_kind(err_text.as_str());
                                            let insufficient_balance =
                                                error_kind == "balance_allowance";
                                            if insufficient_balance {
                                                let retry_ms = 30_000_i64;
                                                let defer_until =
                                                    now_ms_local.saturating_add(retry_ms);
                                                last_action_ms_by_token_side
                                                    .insert(sell_key.clone(), defer_until);
                                                log_event(
                                                    "mm_sport_inventory_exit_backoff_balance_allowance",
                                                    json!({
                                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                        "condition_id": market.condition_id,
                                                        "token_id": token_id,
                                                        "defer_until_ms": defer_until,
                                                        "retry_ms": retry_ms
                                                    }),
                                                );
                                                if now_ms_local.saturating_sub(
                                                    last_inventory_reconcile_attempt_ms,
                                                ) >= 30_000
                                                {
                                                    last_inventory_reconcile_attempt_ms =
                                                        now_ms_local;
                                                    match tracking_db_for_mm_sport
                                                        .reconcile_mm_inventory_drift_from_wallet_tables(
                                                            STRATEGY_ID_MM_SPORT_V1,
                                                            1.0,
                                                            64,
                                                        )
                                                    {
                                                        Ok(rows) => {
                                                            if !rows.is_empty() {
                                                                let touched_current = rows.iter().any(|row| {
                                                                    row.condition_id == market.condition_id
                                                                        && row.token_id
                                                                            .eq_ignore_ascii_case(
                                                                                token_id.as_str(),
                                                                            )
                                                                });
                                                                log_event(
                                                                    "mm_sport_inventory_reconcile_triggered",
                                                                    json!({
                                                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                                        "condition_id": market.condition_id,
                                                                        "token_id": token_id,
                                                                        "rows": rows.len(),
                                                                        "touched_current": touched_current
                                                                    }),
                                                                );
                                                            }
                                                        }
                                                        Err(reconcile_err) => {
                                                            log_event(
                                                                "mm_sport_inventory_reconcile_failed",
                                                                json!({
                                                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                                    "condition_id": market.condition_id,
                                                                    "token_id": token_id,
                                                                    "error": reconcile_err.to_string()
                                                                }),
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            log_event(
                                                "mm_sport_inventory_exit_place_sell_failed",
                                                json!({
                                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                    "condition_id": market.condition_id,
                                                    "token_id": token_id,
                                                    "price": exit_order_plan.submit_exit_price,
                                                    "size_shares": desired_exit_shares,
                                                    "ext_top_ask_shares": ext_top_ask_shares,
                                                    "ext_top_ask_usd": ext_top_ask_usd,
                                                    "force_exit_mode": exit_order_plan.force_exit_mode,
                                                    "aggressive_mode": exit_order_plan.aggressive_mode,
                                                    "error_kind": error_kind,
                                                    "error": err_text
                                                }),
                                            );
                                        }
                                    }
                                }
                                continue;
                            }

                            // Normal MM Sport behavior is strict two-outcome BUY quoting.
                            // If either side is infeasible, this market stays in watch mode.
                            let mut target_bid_shares = planned_buy_shares_by_token
                                .get(token_id)
                                .copied()
                                .unwrap_or(0.0);
                            let raw_planned_bid_shares = target_bid_shares;
                            let holder_risk = holder_risk_by_token
                                .get(token_id.as_str())
                                .copied()
                                .unwrap_or_default();
                            target_bid_shares = mm_sport_cap_target_bid_shares_by_quote_notional(
                                target_bid_shares,
                                best_bid,
                                quote_notional_cap_usd,
                            );
                            if holder_risk.size_multiplier.is_finite()
                                && holder_risk.size_multiplier >= 0.0
                                && holder_risk.size_multiplier < 0.999_999
                            {
                                let scaled_bid_shares =
                                    (target_bid_shares * holder_risk.size_multiplier).max(0.0);
                                if (scaled_bid_shares - target_bid_shares).abs() > 1e-9 {
                                    log_event(
                                        "mm_sport_quote_scaled_holder_risk",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "token_id": token_id,
                                            "raw_planned_bid_shares": raw_planned_bid_shares,
                                            "pre_risk_target_bid_shares": target_bid_shares,
                                            "size_multiplier": holder_risk.size_multiplier,
                                            "scaled_target_bid_shares": scaled_bid_shares,
                                            "pre_halt_pressure": holder_risk.pre_halt_pressure,
                                            "exit_window_crowding": holder_risk.exit_window_crowding,
                                            "top3_share_pct": holder_risk.top3_share_pct,
                                            "two_sided_share_pct": holder_risk.two_sided_share_pct,
                                            "profiled_share_pct": holder_risk.profiled_share_pct,
                                            "profiled_holder_count": holder_risk.profiled_holder_count,
                                            "selected_holder_count": holder_risk.selected_holder_count
                                        }),
                                    );
                                }
                                target_bid_shares = scaled_bid_shares;
                            }
                            if !target_bid_shares.is_finite() || target_bid_shares <= 0.0 {
                                let raw_planned_notional_usd = if best_bid.is_finite() {
                                    Some(raw_planned_bid_shares.max(0.0) * best_bid.max(0.0))
                                } else {
                                    None
                                };
                                log_event(
                                    "mm_sport_collateral_zero_bid_skip",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "token_id": token_id,
                                        "quote_size_mode": market_sizing.quote_size_mode.as_str(),
                                        "best_bid": best_bid,
                                        "raw_planned_bid_shares": raw_planned_bid_shares,
                                        "target_bid_shares": target_bid_shares,
                                        "raw_planned_notional_usd": raw_planned_notional_usd,
                                        "cap_usd": quote_notional_cap_usd,
                                        "available_collateral_usd": mm_sport_available_collateral_cached
                                    }),
                                );
                                if !buy_rows.is_empty() && can_buy_action {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        buy_rows.as_slice(),
                                    )
                                    .await;
                                    last_action_ms_by_token_side
                                        .insert(buy_key.clone(), now_ms_local);
                                }
                                continue;
                            }

                            if !sell_rows.is_empty() && can_sell_cleanup_action {
                                let _ = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    sell_rows.as_slice(),
                                )
                                .await;
                                last_action_ms_by_token_side.insert(sell_key.clone(), now_ms_local);
                            }

                            let submit_bid_price = mm_sport_entry_bid_price_with_extra_ticks(
                                best_bid,
                                market.minimum_tick_size,
                                mm_sport_entry_price_mode_for_market(
                                    market.is_sports_market,
                                    mm_sport_cfg_for_loop.entry_price_mode,
                                ),
                                holder_risk.extra_entry_ticks,
                            );
                            if holder_risk.extra_entry_ticks > 0 {
                                log_event(
                                    "mm_sport_quote_widened_holder_risk",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "token_id": token_id,
                                        "best_bid": best_bid,
                                        "submit_bid_price": submit_bid_price,
                                        "extra_entry_ticks": holder_risk.extra_entry_ticks,
                                        "pre_halt_pressure": holder_risk.pre_halt_pressure,
                                        "exit_window_crowding": holder_risk.exit_window_crowding,
                                        "top3_share_pct": holder_risk.top3_share_pct,
                                        "two_sided_share_pct": holder_risk.two_sided_share_pct,
                                        "profiled_share_pct": holder_risk.profiled_share_pct,
                                        "profiled_holder_count": holder_risk.profiled_holder_count,
                                        "selected_holder_count": holder_risk.selected_holder_count
                                    }),
                                );
                            }
                            let (_own_bid_shares, ext_top_bid_shares, ext_top_bid_usd) =
                                mm_sport_external_bid_depth_at_or_above(
                                    &book,
                                    buy_rows.as_slice(),
                                    None,
                                    submit_bid_price,
                                    market.minimum_tick_size,
                                );
                            if !ext_top_bid_usd.is_finite() || ext_top_bid_shares <= 0.0 {
                                if !buy_rows.is_empty() && can_buy_action {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        buy_rows.as_slice(),
                                    )
                                    .await;
                                    last_action_ms_by_token_side
                                        .insert(buy_key.clone(), now_ms_local);
                                }
                                log_event(
                                    "mm_sport_skip_top_depth_invalid",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "token_id": token_id,
                                        "best_bid": best_bid,
                                        "submit_bid_price": submit_bid_price,
                                        "ext_top_bid_shares": ext_top_bid_shares,
                                        "ext_top_bid_usd": ext_top_bid_usd
                                    }),
                                );
                                continue;
                            }

                            let ratio_limit = market_sizing.max_share_ratio.clamp(0.01, 0.99);
                            let Some(observed_ratio) =
                                mm_sport_target_share_ratio(target_bid_shares, ext_top_bid_shares)
                            else {
                                if !buy_rows.is_empty() && can_buy_action {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        buy_rows.as_slice(),
                                    )
                                    .await;
                                    last_action_ms_by_token_side
                                        .insert(buy_key.clone(), now_ms_local);
                                }
                                continue;
                            };
                            if observed_ratio > ratio_limit + 1e-9 {
                                ratio_blocked_conditions.insert(market.condition_id.clone());
                                ratio_recovery_streak_by_condition
                                    .insert(market.condition_id.clone(), 0);
                                let pause_ms = i64::try_from(
                                    mm_sport_cfg_for_loop.ratio_pause_sec.saturating_mul(1_000),
                                )
                                .ok()
                                .unwrap_or(i64::MAX);
                                let pause_until_ms = now_ms_local.saturating_add(pause_ms);
                                let entry = ratio_pause_until_by_condition
                                    .entry(market.condition_id.clone())
                                    .or_insert(0);
                                if *entry <= now_ms_local {
                                    *entry = pause_until_ms;
                                    log_event(
                                        "mm_sport_ratio_pause_started",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "source": "runtime_token",
                                            "token_id": token_id,
                                            "ratio_pause_sec": mm_sport_cfg_for_loop.ratio_pause_sec,
                                            "ratio_pause_until_ms": pause_until_ms,
                                            "max_share_ratio": ratio_limit,
                                            "observed_ratio": observed_ratio
                                        }),
                                    );
                                }
                                let can_cancel_on_ratio = last_ratio_cancel_ms_by_condition
                                    .get(&market.condition_id)
                                    .map(|last| {
                                        now_ms_local.saturating_sub(*last)
                                            >= mm_sport_cfg_for_loop.ratio_breach_cancel_cooldown_ms
                                    })
                                    .unwrap_or(true);
                                if can_cancel_on_ratio && !market_rows.is_empty() {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        market_rows.as_slice(),
                                    )
                                    .await;
                                    last_ratio_cancel_ms_by_condition
                                        .insert(market.condition_id.clone(), now_ms_local);
                                }
                                log_event(
                                    "mm_sport_skip_pair_ratio_limit_exceeded_runtime",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "token_id": token_id,
                                        "target_bid_shares": target_bid_shares,
                                        "ext_top_bid_shares": ext_top_bid_shares,
                                        "observed_ratio": observed_ratio,
                                        "max_share_ratio": ratio_limit,
                                        "ratio_blocked": true,
                                        "ratio_cancel_cooldown_ms": mm_sport_cfg_for_loop.ratio_breach_cancel_cooldown_ms,
                                        "ratio_cancel_executed": can_cancel_on_ratio
                                    }),
                                );
                                abort_market_after_pair_cancel = true;
                                break;
                            }
                            let desired_bid_shares = target_bid_shares.max(0.0);
                            let exchange_min_shares = (market.minimum_order_size_usd.max(1.0)
                                / submit_bid_price.max(0.000_001))
                            .max(1.0);
                            let reward_min_shares = if mm_sport_cfg_for_loop.require_reward_eligible
                            {
                                market.reward_min_size_shares.max(0.0)
                            } else {
                                0.0
                            };
                            let min_quote_shares = exchange_min_shares.max(reward_min_shares);
                            if desired_bid_shares + 1e-9 < min_quote_shares {
                                if !buy_rows.is_empty() && can_buy_action {
                                    let _ = mm_sport_cancel_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        buy_rows.as_slice(),
                                    )
                                    .await;
                                    last_action_ms_by_token_side
                                        .insert(buy_key.clone(), now_ms_local);
                                }
                                log_event(
                                    "mm_sport_skip_min_size",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "token_id": token_id,
                                        "target_bid_shares": target_bid_shares,
                                        "desired_bid_shares": desired_bid_shares,
                                        "min_quote_shares": min_quote_shares,
                                        "exchange_min_shares": exchange_min_shares,
                                        "reward_min_shares": reward_min_shares,
                                        "best_bid": best_bid,
                                        "submit_bid_price": submit_bid_price
                                    }),
                                );
                                continue;
                            }
                            let desired_bid_usd = desired_bid_shares * submit_bid_price;

                            let quote_hold_until_ms = quote_hold_until_by_token_side
                                .get(buy_key.as_str())
                                .copied()
                                .unwrap_or(0);
                            let quote_hold_active = quote_hold_until_ms > now_ms_local;
                            let mut quote_hold_kept_size_mismatch = false;
                            let mut keep_buy_id: Option<String> = None;
                            let mut buy_cancel_rows = Vec::new();
                            let mut buy_cancel_reason_counts: std::collections::BTreeMap<
                                &'static str,
                                usize,
                            > = std::collections::BTreeMap::new();
                            let mut expired_buy_reconcile_rows = Vec::new();
                            for row in &buy_rows {
                                let order_id = row.order_id.trim();
                                let expiry_ms_opt =
                                    order_expiry_ms_by_order_id.get(order_id).copied();
                                let row_expired = expiry_ms_opt
                                    .map(|expiry_ms| now_ms_local >= expiry_ms)
                                    .unwrap_or(false);
                                if row_expired {
                                    let reconcile_after_ms =
                                        expired_order_reconcile_after_ms_by_order_id
                                            .entry(order_id.to_string())
                                            .or_insert_with(|| {
                                                expiry_ms_opt
                                                    .unwrap_or(now_ms_local)
                                                    .saturating_add(
                                                        MM_SPORT_EXPIRED_ORDER_RECONCILE_GRACE_MS,
                                                    )
                                            });
                                    if now_ms_local >= *reconcile_after_ms {
                                        expired_buy_reconcile_rows.push(row.clone());
                                    } else if keep_buy_id.is_none() {
                                        keep_buy_id = Some(row.order_id.clone());
                                    }
                                    continue;
                                } else {
                                    expired_order_reconcile_after_ms_by_order_id.remove(order_id);
                                }
                                let target_matches = mm_sport_order_matches_target(
                                    row,
                                    submit_bid_price,
                                    desired_bid_usd,
                                    market.minimum_tick_size,
                                    mm_sport_cfg_for_loop.size_requote_delta_pct,
                                );
                                let price_matches = target_matches
                                    || mm_sport_price_close(
                                        row.price,
                                        submit_bid_price,
                                        market.minimum_tick_size,
                                    );
                                let size_delta_pct =
                                    mm_sport_size_delta_pct(row.size_usd, desired_bid_usd);
                                let extreme_size_drift = price_matches
                                    && !target_matches
                                    && size_delta_pct >= MM_SPORT_EXTREME_SIZE_REQUOTE_DELTA_PCT;
                                if keep_buy_id.is_none()
                                    && !row_expired
                                    && (target_matches
                                        || (quote_hold_active && price_matches)
                                        || (price_matches && !extreme_size_drift))
                                {
                                    if !target_matches {
                                        quote_hold_kept_size_mismatch = true;
                                    }
                                    keep_buy_id = Some(row.order_id.clone());
                                } else {
                                    let reason = if !price_matches {
                                        "price_moved"
                                    } else if extreme_size_drift {
                                        "size_extreme"
                                    } else {
                                        "duplicate_live_quote"
                                    };
                                    *buy_cancel_reason_counts.entry(reason).or_insert(0) += 1;
                                    buy_cancel_rows.push(row.clone());
                                }
                            }
                            if !expired_buy_reconcile_rows.is_empty() {
                                if can_buy_action {
                                    let reconcile_result = mm_sport_reconcile_expired_pending_rows(
                                        &api_for_mm_sport,
                                        &tracking_db_for_mm_sport,
                                        expired_buy_reconcile_rows.as_slice(),
                                    )
                                    .await;
                                    for order_id in &reconcile_result.active_order_ids {
                                        expired_order_reconcile_after_ms_by_order_id.insert(
                                            order_id.clone(),
                                            now_ms_local.saturating_add(
                                                MM_SPORT_EXPIRED_ORDER_RECONCILE_RETRY_MS,
                                            ),
                                        );
                                    }
                                    for row in &expired_buy_reconcile_rows {
                                        if !reconcile_result.active_order_ids.iter().any(|id| {
                                            id.eq_ignore_ascii_case(row.order_id.as_str())
                                        }) {
                                            expired_order_reconcile_after_ms_by_order_id
                                                .remove(row.order_id.as_str());
                                        }
                                    }
                                    if keep_buy_id.is_none() {
                                        keep_buy_id =
                                            reconcile_result.active_order_ids.first().cloned();
                                    }
                                    let terminal_or_stale = reconcile_result
                                        .terminal
                                        .saturating_add(reconcile_result.stale);
                                    if terminal_or_stale > 0 {
                                        let (cooldown_until_ms, cooldown_sec) =
                                            mm_sport_start_quote_cooldown(
                                                &mut quote_cooldown_until_by_token_side,
                                                now_ms_local,
                                                buy_key.as_str(),
                                                mm_sport_cfg_for_loop.quote_cooldown_min_sec,
                                                mm_sport_cfg_for_loop.quote_cooldown_max_sec,
                                            );
                                        log_event(
                                            "mm_sport_quote_cooldown_started",
                                            json!({
                                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                "condition_id": market.condition_id,
                                                "token_id": token_id,
                                                "side": "BUY",
                                                "reason": "quote_expired_reconciled",
                                                "terminal_count": reconcile_result.terminal,
                                                "stale_count": reconcile_result.stale,
                                                "active_count": reconcile_result.active_order_ids.len(),
                                                "unresolved_count": reconcile_result.unresolved,
                                                "cooldown_sec": cooldown_sec,
                                                "cooldown_until_ms": cooldown_until_ms
                                            }),
                                        );
                                    }
                                    log_event(
                                        "mm_sport_expired_order_reconcile",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "token_id": token_id,
                                            "side": "BUY",
                                            "checked_count": expired_buy_reconcile_rows.len(),
                                            "terminal_count": reconcile_result.terminal,
                                            "stale_count": reconcile_result.stale,
                                            "active_count": reconcile_result.active_order_ids.len(),
                                            "unresolved_count": reconcile_result.unresolved,
                                            "grace_ms": MM_SPORT_EXPIRED_ORDER_RECONCILE_GRACE_MS,
                                            "retry_ms": MM_SPORT_EXPIRED_ORDER_RECONCILE_RETRY_MS
                                        }),
                                    );
                                } else if keep_buy_id.is_none() {
                                    keep_buy_id = expired_buy_reconcile_rows
                                        .first()
                                        .map(|row| row.order_id.clone());
                                }
                            }
                            if quote_hold_kept_size_mismatch {
                                let should_log = last_quote_hold_skip_log_ms_by_token_side
                                    .get(buy_key.as_str())
                                    .map(|last| now_ms_local.saturating_sub(*last) >= 10_000)
                                    .unwrap_or(true);
                                if should_log {
                                    last_quote_hold_skip_log_ms_by_token_side
                                        .insert(buy_key.clone(), now_ms_local);
                                    log_event(
                                        "mm_sport_size_drift_keep",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "token_id": token_id,
                                            "side": "BUY",
                                            "quote_hold_active": quote_hold_active,
                                            "hold_until_ms": quote_hold_until_ms,
                                            "remaining_ms": quote_hold_until_ms.saturating_sub(now_ms_local),
                                            "desired_bid_usd": desired_bid_usd,
                                            "extreme_size_requote_delta_pct": MM_SPORT_EXTREME_SIZE_REQUOTE_DELTA_PCT
                                        }),
                                    );
                                }
                            }

                            if !buy_cancel_rows.is_empty() && can_buy_action {
                                log_event(
                                    "mm_sport_cancel_reason",
                                    json!({
                                        "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                        "condition_id": market.condition_id,
                                        "token_id": token_id,
                                        "side": "BUY",
                                        "reason_counts": buy_cancel_reason_counts,
                                        "attempted_cancel_count": buy_cancel_rows.len(),
                                        "price": submit_bid_price,
                                        "desired_bid_usd": desired_bid_usd,
                                        "size_requote_delta_pct": mm_sport_cfg_for_loop.size_requote_delta_pct,
                                        "extreme_size_requote_delta_pct": MM_SPORT_EXTREME_SIZE_REQUOTE_DELTA_PCT
                                    }),
                                );
                                let canceled = mm_sport_cancel_pending_rows(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    buy_cancel_rows.as_slice(),
                                )
                                .await;
                                last_action_ms_by_token_side.insert(buy_key.clone(), now_ms_local);
                                let unresolved_active = buy_cancel_rows
                                    .iter()
                                    .filter(|row| {
                                        mm_sport_order_still_active(
                                            &tracking_db_for_mm_sport,
                                            row.order_id.as_str(),
                                        )
                                    })
                                    .map(|row| row.order_id.clone())
                                    .collect::<Vec<_>>();
                                if !unresolved_active.is_empty() {
                                    log_event(
                                        "mm_sport_requote_blocked_unresolved_cancel",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "token_id": token_id,
                                            "side": "BUY",
                                            "attempted_cancel_count": buy_cancel_rows.len(),
                                            "resolved_cancel_count": canceled,
                                            "unresolved_active_count": unresolved_active.len(),
                                            "unresolved_active_order_ids": unresolved_active.iter().take(10).cloned().collect::<Vec<_>>()
                                        }),
                                    );
                                    keep_buy_id = unresolved_active.first().cloned();
                                } else {
                                    keep_buy_id = None;
                                }
                            }

                            let quote_cooldown_until_ms = quote_cooldown_until_by_token_side
                                .get(buy_key.as_str())
                                .copied()
                                .unwrap_or(0);
                            if keep_buy_id.is_none()
                                && can_buy_action
                                && quote_cooldown_until_ms > now_ms_local
                            {
                                let should_log = last_quote_cooldown_skip_log_ms_by_token_side
                                    .get(buy_key.as_str())
                                    .map(|last| now_ms_local.saturating_sub(*last) >= 10_000)
                                    .unwrap_or(true);
                                if should_log {
                                    last_quote_cooldown_skip_log_ms_by_token_side
                                        .insert(buy_key.clone(), now_ms_local);
                                    log_event(
                                        "mm_sport_quote_cooldown_skip",
                                        json!({
                                            "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                            "condition_id": market.condition_id,
                                            "token_id": token_id,
                                            "side": "BUY",
                                            "cooldown_until_ms": quote_cooldown_until_ms,
                                            "remaining_ms": quote_cooldown_until_ms.saturating_sub(now_ms_local)
                                        }),
                                    );
                                }
                                continue;
                            }

                            if keep_buy_id.is_none() && can_buy_action {
                                let (expiration_ts, expiration_ms, expiration_ttl_sec) =
                                    mm_sport_condition_quote_expiration(
                                        &mut quote_expiry_by_condition,
                                        now_ms_local,
                                        market.condition_id.as_str(),
                                        mm_sport_cfg_for_loop.quote_expiry_min_sec,
                                        mm_sport_cfg_for_loop.quote_expiry_max_sec,
                                    );
                                match mm_sport_place_order(
                                    &api_for_mm_sport,
                                    &tracking_db_for_mm_sport,
                                    market,
                                    token_id,
                                    "BUY",
                                    submit_bid_price,
                                    desired_bid_shares,
                                    expiration_ts,
                                    now_ms_local,
                                    mm_sport_cfg_for_loop.post_only,
                                    mm_sport_cfg_for_loop.order_submit_concurrency,
                                )
                                .await
                                {
                                    Ok(Some(order_id)) => {
                                        order_expiry_ms_by_order_id.insert(order_id, expiration_ms);
                                        last_action_ms_by_token_side
                                            .insert(buy_key.clone(), now_ms_local);
                                        if mm_sport_cfg_for_loop.quote_hold_max_sec > 0 {
                                            let (hold_until_ms, hold_sec) =
                                                mm_sport_start_quote_cooldown(
                                                    &mut quote_hold_until_by_token_side,
                                                    now_ms_local,
                                                    buy_key.as_str(),
                                                    mm_sport_cfg_for_loop.quote_hold_min_sec,
                                                    mm_sport_cfg_for_loop.quote_hold_max_sec,
                                                );
                                            log_event(
                                                "mm_sport_quote_hold_started",
                                                json!({
                                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                    "condition_id": market.condition_id,
                                                    "token_id": token_id,
                                                    "side": "BUY",
                                                    "hold_sec": hold_sec,
                                                    "hold_until_ms": hold_until_ms
                                                }),
                                            );
                                        }
                                        if mm_sport_should_log_order_expiration_update(
                                            &mut last_quote_expiration_log_by_token_side,
                                            market.condition_id.as_str(),
                                            token_id,
                                            "BUY",
                                            expiration_ms,
                                            expiration_ttl_sec,
                                        ) {
                                            log_event(
                                                "mm_sport_order_expiration_set",
                                                json!({
                                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                    "condition_id": market.condition_id,
                                                    "token_id": token_id,
                                                    "side": "BUY",
                                                    "post_only": mm_sport_cfg_for_loop.post_only,
                                                    "expiration_ts": expiration_ts,
                                                    "expiration_ms": expiration_ms,
                                                    "expiration_ttl_sec": expiration_ttl_sec
                                                }),
                                            );
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(e) => {
                                        let err_text = e.to_string();
                                        if tick_metadata_backoff_error(err_text.as_str()) {
                                            let retry_ms =
                                                parse_remaining_ms_from_error(err_text.as_str())
                                                    .unwrap_or(30_000)
                                                    .clamp(5_000, 300_000);
                                            let defer_until = now_ms_local.saturating_add(retry_ms);
                                            last_action_ms_by_token_side
                                                .insert(buy_key.clone(), defer_until);
                                            log_event(
                                                "mm_sport_buy_backoff_tick_metadata",
                                                json!({
                                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                    "condition_id": market.condition_id,
                                                    "token_id": token_id,
                                                    "defer_until_ms": defer_until,
                                                    "retry_ms": retry_ms,
                                                    "error": err_text.clone()
                                                }),
                                            );
                                        }
                                        let lower = err_text.to_ascii_lowercase();
                                        let insufficient_balance = lower
                                            .contains("not enough balance")
                                            || lower.contains("allowance")
                                            || lower.contains("insufficient");
                                        if insufficient_balance {
                                            log_event(
                                                "mm_sport_buy_balance_allowance_reject_no_capacity_backoff",
                                                json!({
                                                    "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                    "condition_id": market.condition_id,
                                                    "token_id": token_id,
                                                    "reason": "exchange_active_order_accounting_ignored"
                                                }),
                                            );
                                        }
                                        log_event(
                                            "mm_sport_place_buy_failed",
                                            json!({
                                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                                "condition_id": market.condition_id,
                                                "token_id": token_id,
                                                "best_bid": best_bid,
                                                "price": submit_bid_price,
                                                "size_shares": desired_bid_shares,
                                                "error": err_text
                                            }),
                                        );
                                        if abort_market_after_pair_cancel {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        if abort_market_after_pair_cancel {
                            continue;
                        }
                    }
                    let depth_skip_cleared = depth_skip_active_conditions
                        .iter()
                        .filter(|condition_id| {
                            scanned_condition_ids_lc
                                .contains(&condition_id.trim().to_ascii_lowercase())
                                && !depth_skip_active_this_pass.contains(condition_id.as_str())
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    let mut next_depth_skip_active_conditions = depth_skip_active_conditions;
                    for condition_id in depth_skip_cleared {
                        next_depth_skip_active_conditions.remove(condition_id.as_str());
                        log_event(
                            "mm_sport_skip_pair_depth_cleared",
                            json!({
                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                "condition_id": condition_id
                            }),
                        );
                    }
                    next_depth_skip_active_conditions.extend(depth_skip_active_this_pass);
                    depth_skip_active_conditions = next_depth_skip_active_conditions;
                    let ratio_infeasible_cleared = ratio_infeasible_active_conditions
                        .iter()
                        .filter(|condition_id| {
                            scanned_condition_ids_lc
                                .contains(&condition_id.trim().to_ascii_lowercase())
                                && !ratio_infeasible_active_this_pass
                                    .contains(condition_id.as_str())
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    let mut next_ratio_infeasible_active_conditions =
                        ratio_infeasible_active_conditions;
                    for condition_id in ratio_infeasible_cleared {
                        next_ratio_infeasible_active_conditions.remove(condition_id.as_str());
                        log_event(
                            "mm_sport_skip_pair_ratio_baseline_cleared",
                            json!({
                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                "condition_id": condition_id
                            }),
                        );
                    }
                    next_ratio_infeasible_active_conditions
                        .extend(ratio_infeasible_active_this_pass);
                    ratio_infeasible_active_conditions = next_ratio_infeasible_active_conditions;

                    if now_ms.saturating_sub(last_heartbeat_ms) >= 300_000 {
                        last_heartbeat_ms = now_ms;
                        log_event(
                            "mm_sport_heartbeat",
                            json!({
                                "strategy_id": STRATEGY_ID_MM_SPORT_V1,
                                "exit_mode": mm_sport_cfg_for_loop.exit_mode.as_str(),
                                "discovered_markets": discovered_markets.len(),
                                "active_markets": active_markets.len(),
                                "scanned_markets": markets_for_scan.len(),
                                "fresh_scan_markets_per_tick": mm_sport_cfg_for_loop.fresh_scan_markets_per_tick,
                                "active_sport_market_cap": mm_sport_cfg_for_loop.active_sport_market_cap,
                                "active_nonsport_market_cap": mm_sport_cfg_for_loop.active_nonsport_market_cap,
                                "open_order_conditions": open_orders_by_condition.len(),
                                "entry_paused_markets": entry_pause_until_by_condition.len(),
                                "bust_paused_markets": bust_pause_until_by_condition.len(),
                                "ratio_paused_markets": ratio_pause_until_by_condition.len(),
                                "no_exit_side_paused_tokens": no_exit_side_pause_by_token.len(),
                                "ratio_blocked_markets": ratio_blocked_conditions.len(),
                                "queue_guard_orders": queue_guard_by_order_id.len(),
                                "fifo_guard_orders": fifo_guard_by_order_id.len(),
                                "fifo_guard_last_report": last_fifo_guard_report.clone(),
                                "quote_cooldowns": quote_cooldown_until_by_token_side.len(),
                                "quote_holds": quote_hold_until_by_token_side.len(),
                                "tracked_order_expiries": order_expiry_ms_by_order_id.len(),
                                "inventory_tokens": inventory_by_token.len(),
                            }),
                        );
                    }
                }
            });
        }
    } else {
        eprintln!("🏀 MM Sport strategy disabled (set EVPOLY_STRATEGY_MM_SPORT_ENABLE=true)");
    }

    // Run ladder-entry cancel maintenance on its own high-frequency loop so
    // cancel timing stays deterministic even while startup recovery is running.
    let trader_ladder_cancel = trader_clone.clone();
    let ladder_cancel_check_ms = std::env::var("EVPOLY_LADDER_CANCEL_CHECK_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(200)
        .max(50);
    eprintln!(
        "⏱️ Ladder cancel loop started (interval={}ms)",
        ladder_cancel_check_ms
    );
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(tokio::time::Duration::from_millis(ladder_cancel_check_ms));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(e) = trader_ladder_cancel.run_ladder_cancel_maintenance().await {
                warn!("Error running ladder cancel maintenance: {}", e);
            }
        }
    });

    // Runtime alert loop for DB contention p95 so we can react before
    // entry submits degrade into late-guard drops.
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_millis(
            db_contention_alert_poll_ms(),
        ));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            maybe_emit_db_contention_alert();
        }
    });

    let premarket_cancel_schedules_for_premarket = premarket_cancel_schedules.clone();
    let premarket_assets_for_premarket = premarket_assets.clone();
    let premarket_enabled_timeframes_for_premarket = premarket_timeframes.clone();
    tokio::spawn(async move {
        let premarket_enqueue_mode_cfg = PremarketEnqueueMode::from_env();
        let premarket_enqueue_timeout_ms_cfg = premarket_enqueue_timeout_ms();
        let premarket_enqueue_guard_ms_cfg = premarket_enqueue_guard_ms();
        while let Some(intent) = premarket_rx.recv().await {
            if weekend_policy::should_pause_new_entries_now(STRATEGY_ID_PREMARKET_V1) {
                log_event(
                    "strategy_skip_weekend_pause",
                    json!({
                        "request_id": intent.decision_id,
                        "strategy_id": STRATEGY_ID_PREMARKET_V1,
                        "timeframe": intent.timeframe.as_str(),
                        "entry_mode": EntryExecutionMode::Ladder.as_str(),
                        "period_timestamp": intent.market_open_ts,
                        "source": "premarket_intent",
                        "policy": weekend_policy::weekend_policy_from_env().as_str()
                    }),
                );
                continue;
            }
            if !premarket_enabled_timeframes_for_premarket.contains(&intent.timeframe) {
                log_event(
                    "premarket_skip_timeframe_disabled",
                    json!({
                        "strategy_id": STRATEGY_ID_PREMARKET_V1,
                        "timeframe": intent.timeframe.as_str(),
                        "decision_id": intent.decision_id,
                        "enabled_timeframes": premarket_enabled_timeframes_for_premarket
                            .iter()
                            .map(|timeframe| timeframe.as_str())
                            .collect::<Vec<_>>()
                    }),
                );
                continue;
            }
            let market_open_ts = match u64::try_from(intent.market_open_ts) {
                Ok(v) if v > 0 => v,
                _ => {
                    warn!(
                        "Premarket intent has invalid market_open_ts={} decision_id={}",
                        intent.market_open_ts, intent.decision_id
                    );
                    continue;
                }
            };
            let canonical_period_ts =
                canonical_strategy_period_key(&intent.decision, market_open_ts);
            let market_open_ms = i64::try_from(market_open_ts)
                .unwrap_or(i64::MAX)
                .saturating_mul(1_000);

            for asset in premarket_assets_for_premarket.iter().copied() {
                let now_ms = chrono::Utc::now().timestamp_millis();
                if now_ms >= market_open_ms.saturating_sub(premarket_enqueue_guard_ms_cfg) {
                    log_event(
                        "premarket_enqueue_guard_blocked",
                        json!({
                            "strategy_id": STRATEGY_ID_PREMARKET_V1,
                            "timeframe": intent.timeframe.as_str(),
                            "asset_symbol": asset.asset_symbol,
                            "market_open_ts": market_open_ts,
                            "market_open_ms": market_open_ms,
                            "now_ms": now_ms,
                            "enqueue_guard_ms": premarket_enqueue_guard_ms_cfg,
                            "decision_id": intent.decision_id,
                            "stage": "asset_loop_start"
                        }),
                    );
                    continue;
                }
                let mut asset_decision = intent.decision.clone();
                asset_decision.market_key = asset.market_key.to_string();
                asset_decision.asset_symbol = asset.asset_symbol.to_string();

                if let Err(e) = tracking_db_for_premarket
                    .record_strategy_decision(canonical_period_ts, &asset_decision)
                {
                    warn!(
                        "Failed to persist premarket decision tf={} asset={} period={}: {}",
                        intent.timeframe.as_str(),
                        asset.asset_symbol,
                        canonical_period_ts,
                        e
                    );
                }
                if let Err(e) = tracking_db_for_premarket
                    .record_strategy_decision_context(canonical_period_ts, &asset_decision)
                {
                    warn!(
                        "Failed to persist premarket decision context tf={} asset={} period={}: {}",
                        intent.timeframe.as_str(),
                        asset.asset_symbol,
                        canonical_period_ts,
                        e
                    );
                }

                if chrono::Utc::now().timestamp() >= intent.market_open_ts {
                    if let Err(e) = tracking_db_for_premarket.record_skip_market(
                        canonical_period_ts,
                        intent.timeframe,
                        asset_decision.strategy_id.as_str(),
                        Some(asset_decision.market_key.as_str()),
                        Some(asset_decision.asset_symbol.as_str()),
                        "premarket_window_missed",
                        "runtime",
                        asset_decision.confidence,
                    ) {
                        warn!(
                            "Failed to persist premarket missed-window skip tf={} asset={} period={}: {}",
                            intent.timeframe.as_str(),
                            asset.asset_symbol,
                            canonical_period_ts,
                            e
                        );
                    }
                    continue;
                }

                let base_ladder_prices = premarket_default_ladder_prices(intent.timeframe).to_vec();
                let local_ladder = premarket_local_ladder_outcome(intent.timeframe);

                let discovered_market = match discover_market_for_timeframe(
                    &api_for_premarket,
                    intent.timeframe,
                    market_open_ts,
                    asset.asset_symbol,
                )
                .await
                {
                    Ok(v) => v,
                    Err(e) => {
                        warn!(
                            "Premarket market discovery failed tf={} asset={} open_ts={} decision_id={}: {}",
                            intent.timeframe.as_str(),
                            asset.asset_symbol,
                            market_open_ts,
                            intent.decision_id,
                            e
                        );
                        let reason = format!("premarket_market_discovery_failed: {}", e);
                        if let Err(skip_err) = tracking_db_for_premarket.record_skip_market(
                            canonical_period_ts,
                            intent.timeframe,
                            asset_decision.strategy_id.as_str(),
                            Some(asset_decision.market_key.as_str()),
                            Some(asset_decision.asset_symbol.as_str()),
                            reason.as_str(),
                            "runtime",
                            asset_decision.confidence,
                        ) {
                            warn!(
                                "Failed to persist premarket discovery-failed skip tf={} asset={} period={}: {}",
                                intent.timeframe.as_str(),
                                asset.asset_symbol,
                                canonical_period_ts,
                                skip_err
                            );
                        }
                        continue;
                    }
                };

                if asset.market_key == "btc"
                    && h1_market_period_mismatch_for_trade(
                        intent.timeframe,
                        market_open_ts,
                        discovered_market.matched_open_ts,
                        discovered_market.market.slug.as_str(),
                    )
                {
                    log_h1_market_period_mismatch_blocked(
                        asset_decision.strategy_id.as_str(),
                        intent.timeframe,
                        market_open_ts,
                        discovered_market.matched_open_ts,
                        &discovered_market.market,
                        discovered_market.source,
                        Some(discovered_market.matched_slug.as_str()),
                    );
                    continue;
                }

                let market = discovered_market.market;
                if asset.market_key == "btc"
                    && h1_market_period_mismatch_for_trade(
                        intent.timeframe,
                        market_open_ts,
                        market_open_ts,
                        market.slug.as_str(),
                    )
                {
                    log_h1_market_period_mismatch_blocked(
                        asset_decision.strategy_id.as_str(),
                        intent.timeframe,
                        market_open_ts,
                        market_open_ts,
                        &market,
                        "premarket_cache",
                        None,
                    );
                    continue;
                }

                if asset.market_key == "btc" {
                    let mut guard = timeframe_market_cache_for_premarket.write().await;
                    guard.insert(intent.timeframe, (market_open_ts, market.clone()));
                }

                let up_token_id = match select_token_id_for_direction(&market, Direction::Up) {
                    Some(v) => v,
                    None => {
                        warn!(
                            "Premarket token resolution failed tf={} asset={} open_ts={} direction=UP",
                            intent.timeframe.as_str(),
                            asset.asset_symbol,
                            market_open_ts
                        );
                        continue;
                    }
                };
                let down_token_id = match select_token_id_for_direction(&market, Direction::Down) {
                    Some(v) => v,
                    None => {
                        warn!(
                            "Premarket token resolution failed tf={} asset={} open_ts={} direction=DOWN",
                            intent.timeframe.as_str(),
                            asset.asset_symbol,
                            market_open_ts
                        );
                        continue;
                    }
                };

                match trader_for_premarket
                    .cancel_stale_ladder_orders(
                        market_open_ts,
                        intent.timeframe.as_str(),
                        asset.symbol_family,
                    )
                    .await
                {
                    Ok(canceled) if canceled > 0 => {
                        eprintln!(
                            "🧹 Premarket cleanup: canceled {} stale ladder order(s) tf={} asset={} period={}",
                            canceled,
                            intent.timeframe.as_str(),
                            asset.asset_symbol,
                            market_open_ts
                        );
                    }
                    Ok(_) => {}
                    Err(e) => {
                        warn!(
                            "Failed to cancel stale ladder orders tf={} asset={} period={}: {}",
                            intent.timeframe.as_str(),
                            asset.asset_symbol,
                            market_open_ts,
                            e
                        );
                    }
                }

                for stage in premarket_cancel_stages_for_timeframe(intent.timeframe) {
                    let schedule_key = (
                        intent.timeframe,
                        market_open_ts,
                        asset.market_key.to_string(),
                        stage.offset_seconds,
                    );
                    let should_schedule_stage_cancel = {
                        let mut guard = premarket_cancel_schedules_for_premarket.lock().await;
                        guard.insert(schedule_key)
                    };
                    if !should_schedule_stage_cancel {
                        continue;
                    }

                    let trader_for_stage_cancel = trader_for_premarket.clone();
                    let cancel_registry = premarket_cancel_schedules_for_premarket.clone();
                    let timeframe = intent.timeframe;
                    let symbol_family = asset.symbol_family;
                    let market_key = asset.market_key.to_string();
                    let asset_symbol = asset.asset_symbol.to_string();
                    tokio::spawn(async move {
                        let cancel_at_ts = i64::try_from(market_open_ts)
                            .unwrap_or(i64::MAX)
                            .saturating_add(stage.offset_seconds);
                        let now_ts = chrono::Utc::now().timestamp();
                        if cancel_at_ts > now_ts {
                            tokio::time::sleep(tokio::time::Duration::from_secs(
                                (cancel_at_ts - now_ts) as u64,
                            ))
                            .await;
                        }

                        let mut attempts_used = 0usize;
                        let mut last_error = None::<String>;
                        let mut canceled_orders = 0usize;
                        for attempt in 1..=2 {
                            attempts_used = attempt;
                            match trader_for_stage_cancel
                                .cancel_stale_ladder_orders_filtered(
                                    market_open_ts,
                                    timeframe.as_str(),
                                    symbol_family,
                                    stage.cancel_price_above,
                                )
                                .await
                            {
                                Ok(canceled) => {
                                    canceled_orders = canceled;
                                    last_error = None;
                                    break;
                                }
                                Err(e) => {
                                    last_error = Some(e.to_string());
                                    if attempt == 1 {
                                        tokio::time::sleep(tokio::time::Duration::from_millis(500))
                                            .await;
                                    }
                                }
                            }
                        }

                        if let Some(err) = last_error.as_ref() {
                            warn!(
                                "Premarket cancel stage failed tf={} asset={} period={} stage={} offset={}s attempts={}: {}",
                                timeframe.as_str(),
                                asset_symbol,
                                market_open_ts,
                                stage.label,
                                stage.offset_seconds,
                                attempts_used,
                                err
                            );
                        }
                        log_event(
                            "premarket_cancel_stage",
                            json!({
                                "timeframe": timeframe.as_str(),
                                "asset_symbol": asset_symbol.clone(),
                                "market_key": market_key.clone(),
                                "market_open_ts": market_open_ts,
                                "stage": stage.label,
                                "offset_seconds": stage.offset_seconds,
                                "cancel_price_above": stage.cancel_price_above,
                                "attempts_used": attempts_used,
                                "canceled_orders": canceled_orders,
                                "error": last_error
                            }),
                        );

                        let mut guard = cancel_registry.lock().await;
                        guard.remove(&(
                            timeframe,
                            market_open_ts,
                            market_key,
                            stage.offset_seconds,
                        ));
                    });
                }

                let target_size_usd =
                    premarket_side_budget_usd_for_asset(intent.timeframe, asset.asset_symbol);
                if target_size_usd <= 0.0 {
                    continue;
                }

                let order_floor = match api_for_premarket
                    .get_market_constraints(&market.condition_id)
                    .await
                {
                    Ok(_) => PremarketOrderFloor::premarket_flat_five(),
                    Err(e) => {
                        warn!(
                            "Premarket constraint lookup failed tf={} asset={} period={} condition={} fallback_min_notional=5.0 error={}",
                            intent.timeframe.as_str(),
                            asset.asset_symbol,
                            market_open_ts,
                            &market.condition_id[..market.condition_id.len().min(16)],
                            e
                        );
                        PremarketOrderFloor::fallback_default()
                    }
                };
                let sized_rungs = build_premarket_fixed_rungs_from_prices(
                    local_ladder.prices.as_slice(),
                    target_size_usd,
                    order_floor,
                );
                if sized_rungs.is_empty() {
                    continue;
                }
                let premarket_db_factor = db_contention_premarket_throttle_factor();
                let rung_limit = scale_cap_with_factor(
                    sized_rungs.len(),
                    premarket_db_factor,
                    premarket_db_throttle_min_rungs_per_side(),
                );
                let effective_rungs = &sized_rungs[..rung_limit];
                if premarket_db_factor < 0.999 {
                    let snapshot = db_lock_contention_snapshot();
                    log_event(
                        "premarket_ladder_rung_throttled",
                        json!({
                            "strategy_id": STRATEGY_ID_PREMARKET_V1,
                            "timeframe": intent.timeframe.as_str(),
                            "asset_symbol": asset.asset_symbol,
                            "market_key": asset.market_key,
                            "market_open_ts": market_open_ts,
                            "factor": premarket_db_factor,
                            "rungs_base_per_side": sized_rungs.len(),
                            "rungs_scaled_per_side": effective_rungs.len(),
                            "db_window_ms": snapshot.window_ms,
                            "db_samples": snapshot.sample_count,
                            "db_wait_p95_ms": snapshot.p95_wait_ms,
                            "db_wait_max_ms": snapshot.max_wait_ms,
                            "db_throttle_trigger_p95_ms": snapshot.throttle_trigger_p95_ms
                        }),
                    );
                }

                let mut batch_requests = Vec::new();
                let side_specs = vec![
                    (Direction::Up, up_token_id.as_str(), "up"),
                    (Direction::Down, down_token_id.as_str(), "down"),
                ];

                for (direction, token_id, side_label) in side_specs {
                    for (rung_index, rung) in effective_rungs.iter().enumerate() {
                        let rung_price = rung.price;
                        let rung_size_usd = rung.size_usd;
                        let opportunity = polymarket_arbitrage_bot::detector::BuyOpportunity {
                            condition_id: market.condition_id.clone(),
                            token_id: token_id.to_string(),
                            token_type: asset.token_type_for_direction(direction),
                            bid_price: rung_price,
                            expected_edge_bps: ((0.50 - rung_price) * 10_000.0).max(0.0),
                            expected_fill_prob: (0.20 + rung_price.clamp(0.0, 1.0) * 0.60)
                                .clamp(0.05, 0.95),
                            period_timestamp: market_open_ts,
                            time_remaining_seconds: intent.timeframe.duration_seconds() as u64,
                            time_elapsed_seconds: 0,
                            use_market_order: false,
                        };
                        let intent_market_open_ts =
                            i64::try_from(market_open_ts).unwrap_or(i64::MAX);
                        let strategy_intent = StrategyIntent {
                            strategy_id: asset_decision.strategy_id.clone(),
                            timeframe: intent.timeframe,
                            market_open_ts: intent_market_open_ts,
                            token_id: token_id.to_string(),
                            direction,
                            max_price: rung_price,
                            target_size_usd: rung_size_usd,
                            score: 0.50,
                        };
                        let rung_id = format!("{}_r{}", side_label, rung_index);
                        let request = ArbiterExecutionRequest {
                            request_id: format!(
                                "{}:{}:{}",
                                intent.decision_id, asset.market_key, rung_id
                            ),
                            intent: strategy_intent,
                            opportunity,
                            entry_mode: EntryExecutionMode::Ladder,
                            limit_buy_options: LimitBuyExecutionOptions::default(),
                            rung_id: Some(rung_id.clone()),
                            place_sell_orders: false,
                            source_timeframe: Some(intent.timeframe.as_str().to_string()),
                            evsnipe_intent: None,
                            evsnipe_submit_outcome: None,
                            timing: ArbiterExecutionTiming::new_decision(
                                chrono::Utc::now().timestamp_millis(),
                            ),
                        };
                        upsert_feature_snapshot(
                            tracking_db_for_premarket.as_ref(),
                            feature_snapshot_tx_for_premarket.as_ref(),
                            StrategyFeatureSnapshotIntentRecord {
                                strategy_id: asset_decision.strategy_id.clone(),
                                timeframe: intent.timeframe.as_str().to_string(),
                                period_timestamp: market_open_ts,
                                market_key: Some(asset.market_key.to_string()),
                                asset_symbol: Some(asset.asset_symbol.to_string()),
                                condition_id: Some(market.condition_id.clone()),
                                token_id: token_id.to_string(),
                                impulse_id: format!(
                                    "premarket_dual:{}:{}",
                                    asset.market_key, intent.decision_id
                                ),
                                decision_id: Some(intent.decision_id.clone()),
                                rung_id: Some(rung_id.clone()),
                                slice_id: None,
                                request_id: Some(request.request_id.clone()),
                                order_id: None,
                                trade_key: None,
                                position_key: None,
                                intent_status: Some("submitted".to_string()),
                                execution_status: Some("none".to_string()),
                                intent_ts_ms: chrono::Utc::now().timestamp_millis(),
                                submit_ts_ms: None,
                                ack_ts_ms: None,
                                fill_ts_ms: None,
                                exit_ts_ms: None,
                                settled_ts_ms: None,
                                entry_notional_usd: Some(rung_size_usd),
                                exit_notional_usd: None,
                                realized_pnl_usd: None,
                                settled_pnl_usd: None,
                                hold_ms: None,
                                feature_json: to_json_string(json!({
                                     "mode": "deterministic_dual_ladder_v1",
                                     "side": side_label,
                                    "rung_index": rung_index,
                                    "rung_price": rung_price,
                                    "rung_size_usd": rung_size_usd,
                                    "weight_pct": rung.size_pct,
                                    "ladder_source": local_ladder.source.as_str(),
                                    "ladder_reason": local_ladder.reason.as_str(),
                                    "ladder_bias_pct": local_ladder.bias_pct,
                                    "fixed_min_rung_usd": 5.0,
                                    "reward_min_size_bypassed": true,
                                    "min_notional_usd": order_floor.min_notional_usd,
                                    "min_size_shares": order_floor.min_size_shares
                                })),
                                decision_context_json: None,
                                execution_context_json: None,
                            },
                            "premarket_rung_submit",
                        );
                        batch_requests.push(request);
                    }
                }

                if batch_requests.is_empty() {
                    continue;
                }
                let effective_size_usd = effective_rungs.iter().map(|r| r.size_usd).sum::<f64>();
                log_event(
                    "premarket_ladder_batch_planned",
                    json!({
                        "timeframe": intent.timeframe.as_str(),
                        "market_open_ts": market_open_ts,
                        "strategy_id": asset_decision.strategy_id,
                        "market_key": asset.market_key,
                        "asset_symbol": asset.asset_symbol,
                        "mode": "deterministic_dual_ladder_v1",
                        "ladder_source": local_ladder.source.as_str(),
                        "ladder_reason": local_ladder.reason.as_str(),
                        "ladder_mode": local_ladder.mode.as_str(),
                        "ladder_bias_pct": local_ladder.bias_pct,
                        "base_ladder_prices": base_ladder_prices,
                        "effective_ladder_prices": local_ladder.prices,
                        "db_contention_factor": premarket_db_factor,
                        "target_size_per_side_usd": target_size_usd,
                        "target_size_multiplier": premarket_side_budget_multiplier(asset.asset_symbol),
                        "planned_rungs_per_side": effective_rungs.len(),
                        "base_rungs_per_side": sized_rungs.len(),
                        "rungs_total": batch_requests.len(),
                        "effective_size_per_side_usd": effective_size_usd,
                        "effective_size_total_usd": effective_size_usd * 2.0,
                        "fixed_min_rung_usd": 5.0,
                        "reward_min_size_bypassed": true,
                        "min_notional_usd": order_floor.min_notional_usd,
                        "min_size_shares": order_floor.min_size_shares,
                        "continue_on_error": premarket_batch_continue_on_error()
                    }),
                );

                let continue_on_error = premarket_batch_continue_on_error();
                let base_batch_chunk = std::env::var("EVPOLY_PREMARKET_BATCH_ENQUEUE_CHUNK")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(24)
                    .clamp(1, 256);
                let now_sec = chrono::Utc::now().timestamp();
                let seconds_to_open = market_open_ts as i64 - now_sec;
                let batch_chunk =
                    premarket_batch_chunk_for_seconds_to_open(base_batch_chunk, seconds_to_open);
                let enqueue_mode_effective = premarket_enqueue_mode_for_seconds_to_open(
                    premarket_enqueue_mode_cfg,
                    seconds_to_open,
                );
                let enqueue_timeout_effective_ms = premarket_enqueue_timeout_for_seconds_to_open(
                    premarket_enqueue_timeout_ms_cfg,
                    seconds_to_open,
                );
                let mut chunk: Vec<ArbiterExecutionRequest> = Vec::with_capacity(batch_chunk);
                let mut batch_stop = false;
                let mut total_sent = 0usize;
                let mut total_deduped = 0usize;
                let mut total_failed = 0usize;
                for request in batch_requests {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    if now_ms >= market_open_ms.saturating_sub(premarket_enqueue_guard_ms_cfg) {
                        batch_stop = true;
                        log_event(
                            "premarket_enqueue_guard_blocked",
                            json!({
                                "strategy_id": STRATEGY_ID_PREMARKET_V1,
                                "timeframe": intent.timeframe.as_str(),
                                "asset_symbol": asset.asset_symbol,
                                "market_open_ts": market_open_ts,
                                "market_open_ms": market_open_ms,
                                "now_ms": now_ms,
                                "enqueue_guard_ms": premarket_enqueue_guard_ms_cfg,
                                "decision_id": intent.decision_id,
                                "stage": "batch_build"
                            }),
                        );
                        break;
                    }
                    chunk.push(request);
                    if chunk.len() < batch_chunk {
                        continue;
                    }
                    let result = enqueue_arbiter_requests_batch(
                        &arbiter_exec_tx_for_premarket,
                        &enqueue_dedupe_for_premarket,
                        std::mem::take(&mut chunk),
                        "premarket",
                        continue_on_error,
                        enqueue_mode_effective,
                        enqueue_timeout_effective_ms,
                    )
                    .await;
                    match result {
                        Ok(stats) => {
                            total_sent = total_sent.saturating_add(stats.sent);
                            total_deduped = total_deduped.saturating_add(stats.deduped);
                            total_failed = total_failed.saturating_add(stats.failed);
                            if stats.failed > 0 && !continue_on_error {
                                batch_stop = true;
                                break;
                            }
                        }
                        Err(e) => {
                            warn!(
                                "Premarket batch enqueue failed tf={} asset={} period={} decision_id={}: {}",
                                intent.timeframe.as_str(),
                                asset.asset_symbol,
                                market_open_ts,
                                intent.decision_id,
                                e
                            );
                            if !continue_on_error {
                                batch_stop = true;
                                break;
                            }
                        }
                    }
                }
                if !chunk.is_empty() && !batch_stop {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    if now_ms >= market_open_ms.saturating_sub(premarket_enqueue_guard_ms_cfg) {
                        batch_stop = true;
                        log_event(
                            "premarket_enqueue_guard_blocked",
                            json!({
                                "strategy_id": STRATEGY_ID_PREMARKET_V1,
                                "timeframe": intent.timeframe.as_str(),
                                "asset_symbol": asset.asset_symbol,
                                "market_open_ts": market_open_ts,
                                "market_open_ms": market_open_ms,
                                "now_ms": now_ms,
                                "enqueue_guard_ms": premarket_enqueue_guard_ms_cfg,
                                "decision_id": intent.decision_id,
                                "stage": "batch_flush"
                            }),
                        );
                    }
                }
                if !chunk.is_empty() && !batch_stop {
                    let result = enqueue_arbiter_requests_batch(
                        &arbiter_exec_tx_for_premarket,
                        &enqueue_dedupe_for_premarket,
                        std::mem::take(&mut chunk),
                        "premarket",
                        continue_on_error,
                        enqueue_mode_effective,
                        enqueue_timeout_effective_ms,
                    )
                    .await;
                    match result {
                        Ok(stats) => {
                            total_sent = total_sent.saturating_add(stats.sent);
                            total_deduped = total_deduped.saturating_add(stats.deduped);
                            total_failed = total_failed.saturating_add(stats.failed);
                        }
                        Err(e) => {
                            warn!(
                                "Premarket batch enqueue failed tf={} asset={} period={} decision_id={}: {}",
                                intent.timeframe.as_str(),
                                asset.asset_symbol,
                                market_open_ts,
                                intent.decision_id,
                                e
                            );
                        }
                    }
                }
                log_event(
                    "premarket_ladder_batch_enqueued",
                    json!({
                        "timeframe": intent.timeframe.as_str(),
                        "market_open_ts": market_open_ts,
                        "strategy_id": asset_decision.strategy_id,
                        "market_key": asset.market_key,
                        "asset_symbol": asset.asset_symbol,
                        "decision_id": intent.decision_id,
                        "batch_chunk": batch_chunk,
                        "base_batch_chunk": base_batch_chunk,
                        "seconds_to_open": seconds_to_open,
                        "enqueue_mode": enqueue_mode_effective.as_str(),
                        "enqueue_timeout_ms": enqueue_timeout_effective_ms,
                        "enqueue_guard_ms": premarket_enqueue_guard_ms_cfg,
                        "sent": total_sent,
                        "deduped": total_deduped,
                        "failed": total_failed,
                        "continue_on_error": continue_on_error
                    }),
                );
            }
        }
    });

    // Restore in-memory pending trades from DB + wallet balances on startup.
    // This preserves claim/redeem continuity across restarts.
    crate::log_println!("🔄 Restoring pending trades from tracking DB...");
    if env_bool_named("EVPOLY_STARTUP_TRADE_RESTORE_ENABLE", true) {
        if let Err(e) = trader_clone.restore_pending_trades_from_tracking_db().await {
            warn!("Error restoring pending trades from tracking DB: {}", e);
        }
    } else {
        eprintln!("Startup trade restore skipped (EVPOLY_STARTUP_TRADE_RESTORE_ENABLE=false)");
    }

    // Sync pending trades with portfolio on startup (check if tokens were already redeemed)
    crate::log_println!("🔄 Syncing pending trades with portfolio balance...");
    if env_bool_named("EVPOLY_STARTUP_PORTFOLIO_SYNC_ENABLE", true) {
        if let Err(e) = trader_clone.sync_trades_with_portfolio().await {
            warn!("Error syncing trades with portfolio: {}", e);
        }
    } else {
        eprintln!("Startup portfolio sync skipped (EVPOLY_STARTUP_PORTFOLIO_SYNC_ENABLE=false)");
    }

    // Start a background task to check pending trades and sell points
    let trader_check = trader_clone.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(15)); // Check every 15s to avoid balance-allowance flood
        loop {
            interval.tick().await;
            if let Err(e) = trader_check.check_pending_trades().await {
                warn!("Error checking pending trades: {}", e);
            }
        }
    });

    // Start a separate background task for summary logging so it cannot block pending checks
    let trader_summary = trader_clone.clone();
    tokio::spawn(async move {
        let mut summary_interval = tokio::time::interval(tokio::time::Duration::from_secs(30)); // Print summary every 30 seconds
        loop {
            summary_interval.tick().await;
            trader_summary.print_trade_summary().await;
        }
    });

    // Start market-closure worker:
    // - one startup catch-up pass (time-bounded)
    // - regular periodic closure checks afterward
    let trader_closure = trader_clone.clone();
    let closure_interval_seconds = config.trading.market_closure_check_interval_seconds;
    tokio::spawn(async move {
        let startup_timeout_secs = startup_catchup_timeout_seconds();
        match timeout(
            Duration::from_secs(startup_timeout_secs),
            trader_closure.check_market_closure_startup_catchup(),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!("Error in startup market-closure check: {}", e),
            Err(_) => warn!(
                "Startup market-closure catch-up timed out after {}s; continuing with periodic checks",
                startup_timeout_secs
            ),
        }

        let mut interval =
            tokio::time::interval(tokio::time::Duration::from_secs(closure_interval_seconds));
        // Consume immediate first tick to avoid back-to-back sweep right after startup catch-up.
        interval.tick().await;
        loop {
            interval.tick().await;
            if let Err(e) = trader_closure.check_market_closure().await {
                warn!("Error checking market closure: {}", e);
            }
        }
    });

    // Start a background task to detect new 15-minute periods and discover new markets.
    if let Some(monitor_for_period_check) = monitor_arc.clone() {
        let api_for_period_check = api.clone();
        let trader_for_period_reset = trader_clone.clone();
        let enable_eth_trading = config.trading.enable_eth_trading;
        let enable_solana_trading = config.trading.enable_solana_trading;
        let enable_xrp_trading = config.trading.enable_xrp_trading;
        tokio::spawn(async move {
            loop {
                let current_time = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();

                let current_period = (current_time / 900) * 900;
                let current_market_timestamp = monitor_for_period_check
                    .get_current_market_timestamp()
                    .await;

                // Check if we need to discover a new market (current market is from a different period)
                if current_market_timestamp != current_period {
                    eprintln!(
                        "🔄 Market period mismatch detected! Current market: {}, Current period: {}",
                        current_market_timestamp, current_period
                    );
                    // Fall through to discover new market immediately
                } else {
                    // Calculate when next period starts
                    let next_period_timestamp = current_period + 900;
                    let sleep_duration = if next_period_timestamp > current_time {
                        next_period_timestamp - current_time
                    } else {
                        0 // Next period already started
                    };

                    eprintln!(
                        "⏰ Current market period: {}, next period starts in {} seconds",
                        current_market_timestamp, sleep_duration
                    );

                    // Only sleep if we have a reasonable duration (avoid infinite loops)
                    if sleep_duration > 0 && sleep_duration < 1800 {
                        tokio::time::sleep(tokio::time::Duration::from_secs(sleep_duration)).await;
                    } else if sleep_duration == 0 {
                        // Next period already started, discover new market immediately
                        eprintln!("🔄 Next period already started, discovering new market...");
                    } else {
                        // If calculation is wrong, wait a bit and recalculate
                        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                        continue;
                    }
                }

                // Recalculate current time and period after sleep
                let current_time = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                let current_period = (current_time / 900) * 900;

                eprintln!(
                    "🔄 New 15-minute period detected! (Period: {}) Discovering new markets...",
                    current_period
                );

                let mut seen_ids = std::collections::HashSet::new();
                let (eth_id, btc_id) = monitor_for_period_check.get_current_condition_ids().await;
                seen_ids.insert(eth_id);
                seen_ids.insert(btc_id);

                // Discover BTC (required) and optional markets for the new period.
                let btc_market = match discover_market(
                    &api_for_period_check,
                    "BTC",
                    &["btc"],
                    current_time,
                    &mut seen_ids,
                )
                .await
                {
                    Ok(market) => market,
                    Err(e) => {
                        warn!("Failed to discover new BTC market: {}", e);
                        tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
                        continue;
                    }
                };
                seen_ids.insert(btc_market.condition_id.clone());

                let eth_market = if enable_eth_trading {
                    match discover_market(
                        &api_for_period_check,
                        "ETH",
                        &["eth"],
                        current_time,
                        &mut seen_ids,
                    )
                    .await
                    {
                        Ok(market) => market,
                        Err(e) => {
                            warn!(
                                "Failed to discover new ETH market: {}. Using fallback for this period.",
                                e
                            );
                            eth_disabled_fallback_market()
                        }
                    }
                } else {
                    eth_disabled_fallback_market()
                };

                let solana_market = if enable_solana_trading {
                    discover_solana_market(&api_for_period_check, current_time, &mut seen_ids).await
                } else {
                    solana_disabled_fallback_market()
                };

                let xrp_market = if enable_xrp_trading {
                    discover_xrp_market(&api_for_period_check, current_time, &mut seen_ids).await
                } else {
                    xrp_disabled_fallback_market()
                };

                if let Err(e) = monitor_for_period_check
                    .update_markets(eth_market, btc_market, solana_market, xrp_market)
                    .await
                {
                    warn!("Failed to update markets: {}", e);
                } else {
                    trader_for_period_reset.reset_period(current_period).await;
                }
            }
        });
    }

    if let Some(monitor_arc) = monitor_arc {
        monitor_arc
            .start_monitoring(move |_snapshot| async move {})
            .await;
    } else {
        log_event(
            "runtime_parked_without_core_monitor",
            json!({
                "premarket_enabled": premarket_strategy_enabled,
                "evsnipe_enabled": evsnipe_strategy_enabled,
                "mm_sport_enabled": mm_sport_strategy_enabled
            }),
        );
        std::future::pending::<()>().await;
    }

    Ok(())
}

fn request_timeframe_label(request: &ArbiterExecutionRequest) -> String {
    request
        .source_timeframe
        .as_deref()
        .map(|tf| tf.trim().to_ascii_lowercase())
        .filter(|tf| !tf.is_empty())
        .unwrap_or_else(|| request.intent.timeframe.as_str().to_string())
}

fn premarket_scope_lane_key(request: &ArbiterExecutionRequest) -> Option<String> {
    if request.intent.strategy_id != STRATEGY_ID_PREMARKET_V1
        || !matches!(request.entry_mode, EntryExecutionMode::Ladder)
    {
        return None;
    }
    let timeframe = request_timeframe_label(request);
    let condition_id = request.opportunity.condition_id.trim();
    if !condition_id.is_empty() {
        Some(format!(
            "{}:{}:{}",
            timeframe,
            request.opportunity.period_timestamp,
            condition_id.to_ascii_lowercase()
        ))
    } else {
        Some(format!(
            "{}:{}:{}",
            timeframe,
            request.opportunity.period_timestamp,
            request.opportunity.token_id.to_ascii_lowercase()
        ))
    }
}

fn premarket_scope_worker_index(
    request: &ArbiterExecutionRequest,
    worker_count: usize,
) -> Option<usize> {
    if worker_count == 0 {
        return None;
    }
    let lane_key = premarket_scope_lane_key(request)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    lane_key.hash(&mut hasher);
    Some((hasher.finish() as usize) % worker_count)
}

fn request_rung_id(request: &ArbiterExecutionRequest) -> Option<String> {
    if !matches!(
        request.entry_mode,
        EntryExecutionMode::Ladder | EntryExecutionMode::Evsnipe
    ) {
        return None;
    }
    request
        .rung_id
        .as_deref()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            request
                .request_id
                .rsplit(':')
                .next()
                .map(|v| v.trim().to_ascii_lowercase())
                .filter(|v| !v.is_empty())
        })
}

fn logical_entry_key_from_request(request: &ArbiterExecutionRequest) -> EntryLogicalKey {
    let rung_id = request_rung_id(request);
    EntryLogicalKey::new(
        request.intent.strategy_id.as_str(),
        request_timeframe_label(request),
        request.opportunity.period_timestamp,
        request.opportunity.token_id.as_str(),
        "BUY",
        rung_id.as_deref(),
    )
}

fn premarket_asset_scope_from_request(request: &ArbiterExecutionRequest) -> Option<String> {
    if request.intent.strategy_id != STRATEGY_ID_PREMARKET_V1
        || !matches!(request.entry_mode, EntryExecutionMode::Ladder)
    {
        return None;
    }

    asset_symbol_from_request_id(request.request_id.as_str())
        .or_else(|| Some(token_family_for_token_type(&request.opportunity.token_type).to_string()))
}

fn logical_entry_scope_from_request(request: &ArbiterExecutionRequest) -> EntryScopeKey {
    let asset_scope = premarket_asset_scope_from_request(request);
    EntryScopeKey::new_with_asset_scope(
        request.intent.strategy_id.as_str(),
        request.opportunity.period_timestamp,
        request_timeframe_label(request),
        request.entry_mode.as_str(),
        asset_scope.as_deref(),
    )
}

fn enqueue_dedupe_shard_index(logical_key: &EntryLogicalKey, shard_count: usize) -> usize {
    if shard_count <= 1 {
        return 0;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(logical_key.as_compact_string().as_bytes());
    usize::try_from(hasher.finish() % shard_count as u64)
        .ok()
        .unwrap_or(0)
}

fn safe_ms_delta(start_ms: Option<i64>, end_ms: Option<i64>) -> Option<i64> {
    match (start_ms, end_ms) {
        (Some(start), Some(end)) if end >= start => Some(end.saturating_sub(start)),
        _ => None,
    }
}

fn timeframe_duration_seconds_from_label(label: &str) -> Option<i64> {
    match label.trim().to_ascii_lowercase().as_str() {
        "5m" => Some(Timeframe::M5.duration_seconds()),
        "15m" => Some(Timeframe::M15.duration_seconds()),
        "1h" => Some(Timeframe::H1.duration_seconds()),
        "4h" => Some(Timeframe::H4.duration_seconds()),
        "1d" => Some(Timeframe::D1.duration_seconds()),
        _ => None,
    }
}

fn request_period_close_ms(request: &ArbiterExecutionRequest) -> Option<i64> {
    let open_ms = i64::try_from(request.opportunity.period_timestamp)
        .ok()?
        .saturating_mul(1000);
    let duration_sec =
        timeframe_duration_seconds_from_label(request_timeframe_label(request).as_str())
            .or_else(|| Some(request.intent.timeframe.duration_seconds()))?;
    Some(open_ms.saturating_add(duration_sec.saturating_mul(1000)))
}

fn entry_submit_late_guard_ms() -> i64 {
    std::env::var("EVPOLY_ENTRY_SUBMIT_LATE_GUARD_MS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .clamp(0, 120_000)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SubmitScopeCountKey {
    strategy_id: String,
    timeframe: String,
    period_timestamp: u64,
    token_id: String,
    side: String,
}

#[derive(Debug, Clone, Copy)]
struct SubmitScopeCountEntry {
    count: usize,
    updated_ms: i64,
}

fn entry_submit_scope_cache_ttl_ms() -> i64 {
    std::env::var("EVPOLY_ENTRY_SUBMIT_SCOPE_CACHE_TTL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(2_500)
        .clamp(250, 120_000)
}

fn submit_scope_key_from_request(request: &ArbiterExecutionRequest) -> SubmitScopeCountKey {
    SubmitScopeCountKey {
        strategy_id: request.intent.strategy_id.clone(),
        timeframe: request_timeframe_label(request),
        period_timestamp: request.opportunity.period_timestamp,
        token_id: request.opportunity.token_id.clone(),
        side: "BUY".to_string(),
    }
}

fn db_latency_critical_strategy_ids() -> &'static Vec<String> {
    static IDS: OnceLock<Vec<String>> = OnceLock::new();
    IDS.get_or_init(|| {
        std::env::var("EVPOLY_DB_LATENCY_CRITICAL_STRATEGIES")
            .unwrap_or_else(|_| STRATEGY_ID_EVSNIPE_V1.to_string())
            .split(',')
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
            .collect()
    })
}

fn is_db_latency_critical_strategy(strategy_id: &str) -> bool {
    let normalized = strategy_id.trim().to_ascii_lowercase();
    db_latency_critical_strategy_ids()
        .iter()
        .any(|strategy| strategy == &normalized)
}

fn db_latency_critical_timeframe_durations_ms() -> &'static Vec<i64> {
    static DURATIONS: OnceLock<Vec<i64>> = OnceLock::new();
    DURATIONS.get_or_init(|| {
        let mut durations = std::env::var("EVPOLY_DB_LATENCY_CRITICAL_TIMEFRAMES")
            .unwrap_or_else(|_| "5m,15m,1h,4h,1d".to_string())
            .split(',')
            .filter_map(|label| timeframe_duration_seconds_from_label(label).map(|s| s * 1_000))
            .filter(|duration_ms| *duration_ms > 0)
            .collect::<Vec<_>>();
        durations.sort_unstable();
        durations.dedup();
        durations
    })
}

fn db_latency_critical_hot_window_active(now_ms: i64, guard_ms: i64) -> bool {
    if guard_ms <= 0 {
        return false;
    }
    for duration_ms in db_latency_critical_timeframe_durations_ms().iter().copied() {
        if duration_ms <= 0 {
            continue;
        }
        let phase_ms = now_ms.rem_euclid(duration_ms);
        if phase_ms <= guard_ms || duration_ms.saturating_sub(phase_ms) <= guard_ms {
            return true;
        }
    }
    false
}

fn db_maintenance_hot_window_guard_ms() -> i64 {
    env_i64_named("EVPOLY_DB_MAINTENANCE_HOT_WINDOW_GUARD_MS", 10_000).clamp(0, 300_000)
}

fn db_background_jitter_max_ms() -> u64 {
    env_u64_named("EVPOLY_DB_BACKGROUND_JITTER_MAX_MS", 30_000).clamp(0, 300_000)
}

fn db_background_jitter_ms(max_jitter_ms: u64) -> u64 {
    if max_jitter_ms == 0 {
        return 0;
    }
    let nonce = DB_BACKGROUND_JITTER_NONCE.fetch_add(1, AtomicOrdering::Relaxed);
    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    (now_ms ^ nonce.wrapping_mul(1_103_515_245)) % (max_jitter_ms.saturating_add(1))
}

async fn sleep_db_background_interval(interval_sec: u64) {
    let jitter_ms = db_background_jitter_ms(db_background_jitter_max_ms());
    tokio::time::sleep(
        Duration::from_secs(interval_sec).saturating_add(Duration::from_millis(jitter_ms)),
    )
    .await;
}

fn db_background_work_skip_reason(
    db: &TrackingDb,
    idle_p95_wait_ms: i64,
    idle_min_samples: usize,
    startup_grace_sec: u64,
    started: Instant,
) -> Option<String> {
    if started.elapsed().as_secs() < startup_grace_sec {
        return Some("startup_grace".to_string());
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    let hot_guard_ms = db_maintenance_hot_window_guard_ms();
    if db_latency_critical_hot_window_active(now_ms, hot_guard_ms) {
        return Some("latency_critical_hot_window".to_string());
    }
    let snapshot = db_lock_contention_snapshot();
    if snapshot.sample_count >= idle_min_samples && snapshot.p95_wait_ms > idle_p95_wait_ms {
        return Some(format!(
            "db_contention_p95_high:{}>{}",
            snapshot.p95_wait_ms, idle_p95_wait_ms
        ));
    }
    if !db.maintenance_mutexes_currently_idle() {
        return Some("db_mutex_busy".to_string());
    }
    None
}

fn premarket_db_throttle_min_active_cap() -> usize {
    std::env::var("EVPOLY_PREMARKET_DB_THROTTLE_MIN_ACTIVE_CAP")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(4)
        .max(1)
}

fn premarket_db_throttle_min_submit_cap() -> usize {
    std::env::var("EVPOLY_PREMARKET_DB_THROTTLE_MIN_SUBMIT_CAP")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(4)
        .max(1)
}

fn premarket_db_throttle_min_rungs_per_side() -> usize {
    std::env::var("EVPOLY_PREMARKET_DB_THROTTLE_MIN_RUNGS_PER_SIDE")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .max(1)
}

fn premarket_db_throttle_event_cooldown_ms() -> i64 {
    std::env::var("EVPOLY_PREMARKET_DB_THROTTLE_EVENT_COOLDOWN_MS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(30_000)
        .clamp(5_000, 10 * 60 * 1_000)
}

fn db_contention_alert_p95_ms() -> i64 {
    std::env::var("EVPOLY_DB_CONTENTION_ALERT_P95_MS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(8_000)
        .clamp(250, 120_000)
}

fn db_contention_alert_min_samples() -> usize {
    std::env::var("EVPOLY_DB_CONTENTION_ALERT_MIN_SAMPLES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(100)
        .max(1)
}

fn db_contention_alert_poll_ms() -> u64 {
    std::env::var("EVPOLY_DB_CONTENTION_ALERT_POLL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(20_000)
        .clamp(5_000, 120_000)
}

fn db_contention_alert_cooldown_ms() -> i64 {
    std::env::var("EVPOLY_DB_CONTENTION_ALERT_COOLDOWN_MS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(60_000)
        .clamp(5_000, 10 * 60 * 1_000)
}

fn late_guard_alert_window_ms() -> i64 {
    std::env::var("EVPOLY_LATE_GUARD_ALERT_WINDOW_MS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(60_000)
        .clamp(10_000, 10 * 60 * 1_000)
}

fn late_guard_alert_threshold() -> usize {
    std::env::var("EVPOLY_LATE_GUARD_ALERT_THRESHOLD")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(12)
        .max(1)
}

fn late_guard_alert_cooldown_ms() -> i64 {
    std::env::var("EVPOLY_LATE_GUARD_ALERT_COOLDOWN_MS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(60_000)
        .clamp(5_000, 10 * 60 * 1_000)
}

fn scale_cap_with_factor(base: usize, factor: f64, min_cap: usize) -> usize {
    if base == 0 {
        return min_cap.max(1);
    }
    let scaled = ((base as f64) * factor.clamp(0.05, 1.0)).floor() as usize;
    scaled.max(min_cap.max(1)).min(base.max(1))
}

fn premarket_db_throttle_last_emit_store() -> &'static StdMutex<i64> {
    static STORE: OnceLock<StdMutex<i64>> = OnceLock::new();
    STORE.get_or_init(|| StdMutex::new(0))
}

fn db_contention_alert_last_emit_store() -> &'static StdMutex<i64> {
    static STORE: OnceLock<StdMutex<i64>> = OnceLock::new();
    STORE.get_or_init(|| StdMutex::new(0))
}

fn late_guard_drop_timestamps_store() -> &'static StdMutex<VecDeque<i64>> {
    static STORE: OnceLock<StdMutex<VecDeque<i64>>> = OnceLock::new();
    STORE.get_or_init(|| StdMutex::new(VecDeque::new()))
}

fn late_guard_alert_last_emit_store() -> &'static StdMutex<i64> {
    static STORE: OnceLock<StdMutex<i64>> = OnceLock::new();
    STORE.get_or_init(|| StdMutex::new(0))
}

fn maybe_log_premarket_db_throttle_event(
    factor: f64,
    active_cap_base: usize,
    active_cap_scaled: usize,
    submit_cap_base: usize,
    submit_cap_scaled: usize,
) {
    if factor >= 0.999 {
        return;
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Ok(mut last_ms) = premarket_db_throttle_last_emit_store().lock() {
        if now_ms.saturating_sub(*last_ms) < premarket_db_throttle_event_cooldown_ms() {
            return;
        }
        *last_ms = now_ms;
    }
    let snapshot = db_lock_contention_snapshot();
    log_event(
        "premarket_db_contention_throttle",
        json!({
            "strategy_id": STRATEGY_ID_PREMARKET_V1,
            "factor": factor,
            "active_cap_base": active_cap_base,
            "active_cap_scaled": active_cap_scaled,
            "submit_cap_base": submit_cap_base,
            "submit_cap_scaled": submit_cap_scaled,
            "db_window_ms": snapshot.window_ms,
            "db_samples": snapshot.sample_count,
            "db_wait_p50_ms": snapshot.p50_wait_ms,
            "db_wait_p95_ms": snapshot.p95_wait_ms,
            "db_wait_max_ms": snapshot.max_wait_ms,
            "db_throttle_trigger_p95_ms": snapshot.throttle_trigger_p95_ms
        }),
    );
}

fn maybe_emit_db_contention_alert() {
    let snapshot = db_lock_contention_snapshot();
    if snapshot.sample_count < db_contention_alert_min_samples()
        || snapshot.p95_wait_ms < db_contention_alert_p95_ms()
    {
        return;
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Ok(mut last_ms) = db_contention_alert_last_emit_store().lock() {
        if now_ms.saturating_sub(*last_ms) < db_contention_alert_cooldown_ms() {
            return;
        }
        *last_ms = now_ms;
    }
    warn!(
        "db contention alert: p95_wait_ms={} samples={} window_ms={} max_wait_ms={} premarket_factor={:.3}",
        snapshot.p95_wait_ms,
        snapshot.sample_count,
        snapshot.window_ms,
        snapshot.max_wait_ms,
        snapshot.recommended_premarket_factor
    );
    log_event(
        "db_contention_alert",
        json!({
            "window_ms": snapshot.window_ms,
            "sample_count": snapshot.sample_count,
            "p50_wait_ms": snapshot.p50_wait_ms,
            "p95_wait_ms": snapshot.p95_wait_ms,
            "max_wait_ms": snapshot.max_wait_ms,
            "alert_p95_ms": db_contention_alert_p95_ms(),
            "recommended_premarket_factor": snapshot.recommended_premarket_factor
        }),
    );
}

fn maybe_emit_late_guard_drop_alert(request: &ArbiterExecutionRequest) {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let window_ms = late_guard_alert_window_ms();
    let threshold = late_guard_alert_threshold();
    let mut count_in_window = 0usize;
    if let Ok(mut guard) = late_guard_drop_timestamps_store().lock() {
        guard.push_back(now_ms);
        while let Some(ts_ms) = guard.front().copied() {
            if now_ms.saturating_sub(ts_ms) <= window_ms {
                break;
            }
            guard.pop_front();
        }
        count_in_window = guard.len();
    }
    if count_in_window < threshold {
        return;
    }
    if let Ok(mut last_ms) = late_guard_alert_last_emit_store().lock() {
        if now_ms.saturating_sub(*last_ms) < late_guard_alert_cooldown_ms() {
            return;
        }
        *last_ms = now_ms;
    }
    warn!(
        "late_guard_drop alert: count={} window_ms={} strategy={} timeframe={}",
        count_in_window,
        window_ms,
        request.intent.strategy_id,
        request_timeframe_label(request)
    );
    log_event(
        "late_guard_drop_alert",
        json!({
            "strategy_id": request.intent.strategy_id,
            "timeframe": request_timeframe_label(request),
            "window_ms": window_ms,
            "count_in_window": count_in_window,
            "threshold": threshold,
            "request_id": request.request_id,
            "token_id": request.opportunity.token_id
        }),
    );
}

fn classify_submit_error_kind(message: &str) -> &'static str {
    let msg = message.trim();
    if msg.is_empty() {
        return "none";
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("error_kind=no_match_fak_fok")
        || lower.contains("fak/fok found no matching resting orders")
        || lower.contains("rejected order without a match")
        || lower.contains("rejected fak/fok with no opposite resting liquidity")
        || lower.contains("no orders found to match with fak order")
        || lower.contains("no orders found to match with fok order")
    {
        return "no_match_fak_fok";
    }
    match classify_entry_error(msg) {
        ExecutionErrorClass::BalanceAllowance => "balance_allowance",
        ExecutionErrorClass::MarketNotReady => "market_not_ready",
        ExecutionErrorClass::Retryable => "retryable_infra",
        ExecutionErrorClass::ParameterInvalid => "parameter_invalid",
        ExecutionErrorClass::Permanent => "permanent_other",
    }
}

fn submit_timing_status_for_error_kind(kind: &str) -> &'static str {
    match kind {
        "no_match_fak_fok" => "reject_no_match_fak_fok",
        "balance_allowance" => "reject_balance_allowance",
        "market_not_ready" => "reject_market_not_ready",
        "parameter_invalid" => "reject_parameter_invalid",
        "retryable_infra" => "submit_retryable_error",
        _ => "submit_error",
    }
}

fn log_arbiter_request_timing(
    request: &ArbiterExecutionRequest,
    pool_label: &str,
    worker_index: usize,
    status: &str,
    error: Option<&str>,
) {
    if status == "late_guard_drop" {
        maybe_emit_late_guard_drop_alert(request);
    }
    let logical_key = logical_entry_key_from_request(request);
    let symbol = asset_symbol_from_request_id(request.request_id.as_str()).unwrap_or_else(|| {
        token_family_for_token_type(&request.opportunity.token_type).to_string()
    });
    let timing = &request.timing;
    let decision_ts_ms = Some(timing.decision_ts_ms).filter(|v| *v > 0);
    let enqueue_ts_ms = timing.enqueue_ts_ms;
    let dequeue_ts_ms = timing.dequeue_ts_ms;
    let worker_start_ts_ms = timing.worker_start_ts_ms;
    let submit_start_ts_ms = timing.submit_start_ts_ms;
    let worker_done_ts_ms = timing.worker_done_ts_ms;
    let proxy_update_ts_ms = timing.proxy_update_ts_ms;
    let proxy_age_at_decision_ms = timing.proxy_age_at_decision_ms;
    let error_text = error.unwrap_or("");
    let error_kind = classify_submit_error_kind(error_text);
    let queue_wait_ms = safe_ms_delta(enqueue_ts_ms, dequeue_ts_ms);
    let decision_to_worker_done_ms = safe_ms_delta(decision_ts_ms, worker_done_ts_ms);
    let trace_full = env_bool_named("EVPOLY_TRACE_ENTRY_EXECUTION_TIMING", false);
    let should_emit = if trace_full {
        true
    } else {
        status != "success"
            || queue_wait_ms.map(|value| value > 500).unwrap_or(false)
            || decision_to_worker_done_ms
                .map(|value| value > 1_500)
                .unwrap_or(false)
    };
    if !should_emit {
        return;
    }
    log_event(
        "entry_execution_timing",
        json!({
            "request_id": request.request_id,
            "strategy_id": request.intent.strategy_id,
            "timeframe": request_timeframe_label(request),
            "entry_mode": request.entry_mode.as_str(),
            "period_timestamp": request.opportunity.period_timestamp,
            "token_id": request.opportunity.token_id,
            "asset_symbol": symbol,
            "trade_key": logical_key.as_compact_string(),
            "pool": pool_label,
            "worker_index": worker_index,
            "status": status,
            "error": error_text,
            "error_kind": error_kind,
            "decision_ts_ms": decision_ts_ms,
            "enqueue_ts_ms": enqueue_ts_ms,
            "dequeue_ts_ms": dequeue_ts_ms,
            "worker_start_ts_ms": worker_start_ts_ms,
            "submit_start_ts_ms": submit_start_ts_ms,
            "worker_done_ts_ms": worker_done_ts_ms,
            "proxy_update_ts_ms": proxy_update_ts_ms,
            "proxy_age_at_decision_ms": proxy_age_at_decision_ms,
            "proxy_age_at_submit_ms": safe_ms_delta(proxy_update_ts_ms, submit_start_ts_ms),
            "decision_to_enqueue_ms": safe_ms_delta(decision_ts_ms, enqueue_ts_ms),
            "queue_wait_ms": queue_wait_ms,
            "dequeue_to_worker_start_ms": safe_ms_delta(dequeue_ts_ms, worker_start_ts_ms),
            "decision_to_submit_ms": safe_ms_delta(decision_ts_ms, submit_start_ts_ms),
            "submit_runtime_ms": safe_ms_delta(submit_start_ts_ms, worker_done_ts_ms),
            "decision_to_worker_done_ms": decision_to_worker_done_ms
        }),
    );
}

#[cfg(test)]
mod execution_timing_tests {
    use super::{
        classify_submit_error_kind, safe_ms_delta, submit_timing_status_for_error_kind,
        timeframe_duration_seconds_from_label,
    };

    #[test]
    fn safe_ms_delta_returns_positive_diff() {
        assert_eq!(safe_ms_delta(Some(100), Some(125)), Some(25));
    }

    #[test]
    fn safe_ms_delta_handles_invalid_ranges() {
        assert_eq!(safe_ms_delta(Some(200), Some(199)), None);
        assert_eq!(safe_ms_delta(None, Some(199)), None);
        assert_eq!(safe_ms_delta(Some(200), None), None);
    }

    #[test]
    fn timeframe_duration_parse_supported_labels() {
        assert_eq!(timeframe_duration_seconds_from_label("5m"), Some(300));
        assert_eq!(timeframe_duration_seconds_from_label("15m"), Some(900));
        assert_eq!(timeframe_duration_seconds_from_label("1h"), Some(3600));
        assert_eq!(timeframe_duration_seconds_from_label("4h"), Some(14400));
        assert_eq!(timeframe_duration_seconds_from_label("1d"), Some(86400));
        assert_eq!(timeframe_duration_seconds_from_label("unknown"), None);
    }

    #[test]
    fn classify_submit_error_kind_detects_no_match_fak() {
        let message = "Failed to post order: Status: error(400 Bad Request) making POST call to /order with {\"error\":\"no orders found to match with FAK order. FAK orders are partially filled or killed if no match is found.\"}";
        assert_eq!(classify_submit_error_kind(message), "no_match_fak_fok");
        assert_eq!(
            submit_timing_status_for_error_kind("no_match_fak_fok"),
            "reject_no_match_fak_fok"
        );
    }

    #[test]
    fn classify_submit_error_kind_detects_no_match_fak_normalized_message() {
        let message = "Failed to post V2 order: Status: error(400 Bad Request) making POST call to /order with {\"error\":\"no orders found to match with FAK order.\"}";
        assert_eq!(classify_submit_error_kind(message), "no_match_fak_fok");
    }

    #[test]
    fn classify_submit_error_kind_detects_balance_allowance() {
        assert_eq!(
            classify_submit_error_kind("not enough balance / allowance"),
            "balance_allowance"
        );
        assert_eq!(
            submit_timing_status_for_error_kind("balance_allowance"),
            "reject_balance_allowance"
        );
    }
}

async fn enqueue_arbiter_request(
    tx: &tokio::sync::mpsc::Sender<ArbiterExecutionRequest>,
    dedupe_shards: &Arc<Vec<tokio::sync::Mutex<EnqueueDedupe>>>,
    mut request: ArbiterExecutionRequest,
    source: &'static str,
) -> Result<ArbiterEnqueueResult> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    if weekend_policy::should_pause_new_entries_now(request.intent.strategy_id.as_str()) {
        log_event(
            "strategy_skip_weekend_pause",
            json!({
                "request_id": request.request_id,
                "strategy_id": request.intent.strategy_id,
                "timeframe": request_timeframe_label(&request),
                "entry_mode": request.entry_mode.as_str(),
                "period_timestamp": request.opportunity.period_timestamp,
                "token_id": request.opportunity.token_id,
                "source": source,
                "policy": weekend_policy::weekend_policy_from_env().as_str()
            }),
        );
        return Ok(ArbiterEnqueueResult::SkippedWeekendPause);
    }
    let logical_key = logical_entry_key_from_request(&request);
    let rung_id = request_rung_id(&request);
    let shard_idx = enqueue_dedupe_shard_index(&logical_key, dedupe_shards.len());
    let decision = {
        let dedupe_wait_started = Instant::now();
        let mut guard = dedupe_shards[shard_idx].lock().await;
        let dedupe_wait_ms = i64::try_from(dedupe_wait_started.elapsed().as_millis())
            .ok()
            .unwrap_or(i64::MAX);
        log_runtime_contention(
            "enqueue_dedupe_lock",
            dedupe_wait_ms,
            json!({
                "source": source,
                "shard_idx": shard_idx,
                "request_id": request.request_id,
                "strategy_id": request.intent.strategy_id,
                "timeframe": request_timeframe_label(&request),
                "entry_mode": request.entry_mode.as_str(),
                "rung_id": rung_id
            }),
        );
        guard.should_forward(&logical_key, now_ms)
    };
    if !decision.forwarded {
        log_event(
            "entry_enqueue_deduped",
            json!({
                "source": source,
                "request_id": request.request_id,
                "logical_key": logical_key.as_compact_string(),
                "strategy_id": request.intent.strategy_id,
                "timeframe": request_timeframe_label(&request),
                "entry_mode": request.entry_mode.as_str(),
                "rung_id": rung_id,
                "period_timestamp": request.opportunity.period_timestamp,
                "token_id": request.opportunity.token_id,
                "side": "BUY",
                "reason": format!("{:?}", decision.reason),
                "retry_at_ms": decision.retry_at_ms
            }),
        );
        return Ok(ArbiterEnqueueResult::Deduped);
    }

    if request.timing.enqueue_ts_ms.is_none() {
        request.timing.enqueue_ts_ms = Some(now_ms);
    }
    let send_wait_started = Instant::now();
    tx.send(request)
        .await
        .map_err(|e| anyhow::anyhow!("arbiter channel send failed: {}", e))?;
    let send_wait_ms = i64::try_from(send_wait_started.elapsed().as_millis())
        .ok()
        .unwrap_or(i64::MAX);
    log_runtime_contention(
        "arbiter_channel_send",
        send_wait_ms,
        json!({
            "source": source,
            "strategy_id": logical_key.strategy_id,
            "timeframe": logical_key.timeframe.as_str(),
            "period_timestamp": logical_key.period_timestamp,
            "token_id": logical_key.token_id,
            "rung_id": logical_key.rung_id
        }),
    );
    Ok(ArbiterEnqueueResult::Sent)
}

async fn enqueue_arbiter_request_fast(
    tx: &tokio::sync::mpsc::Sender<ArbiterExecutionRequest>,
    dedupe_shards: &Arc<Vec<tokio::sync::Mutex<EnqueueDedupe>>>,
    mut request: ArbiterExecutionRequest,
    source: &'static str,
) -> Result<ArbiterEnqueueResult> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    if weekend_policy::should_pause_new_entries_now(request.intent.strategy_id.as_str()) {
        log_event(
            "strategy_skip_weekend_pause",
            json!({
                "request_id": request.request_id,
                "strategy_id": request.intent.strategy_id,
                "timeframe": request_timeframe_label(&request),
                "entry_mode": request.entry_mode.as_str(),
                "period_timestamp": request.opportunity.period_timestamp,
                "token_id": request.opportunity.token_id,
                "source": source,
                "policy": weekend_policy::weekend_policy_from_env().as_str(),
                "fast_enqueue": true
            }),
        );
        return Ok(ArbiterEnqueueResult::SkippedWeekendPause);
    }

    let logical_key = logical_entry_key_from_request(&request);
    let rung_id = request_rung_id(&request);
    let shard_idx = enqueue_dedupe_shard_index(&logical_key, dedupe_shards.len());
    let request_id = request.request_id.clone();
    let strategy_id = request.intent.strategy_id.clone();
    let timeframe = request_timeframe_label(&request);
    let entry_mode = request.entry_mode.as_str().to_string();
    let period_timestamp = request.opportunity.period_timestamp;
    let token_id = request.opportunity.token_id.clone();
    let logical_key_string = logical_key.as_compact_string();

    let decision = {
        let dedupe_wait_started = Instant::now();
        let mut guard = dedupe_shards[shard_idx].lock().await;
        let dedupe_wait_ms = i64::try_from(dedupe_wait_started.elapsed().as_millis())
            .ok()
            .unwrap_or(i64::MAX);
        log_runtime_contention(
            "enqueue_dedupe_lock_fast",
            dedupe_wait_ms,
            json!({
                "source": source,
                "shard_idx": shard_idx,
                "request_id": request_id,
                "strategy_id": strategy_id,
                "timeframe": timeframe,
                "entry_mode": entry_mode,
                "rung_id": rung_id
            }),
        );
        guard.should_forward(&logical_key, now_ms)
    };
    if !decision.forwarded {
        log_event(
            "entry_enqueue_deduped",
            json!({
                "source": source,
                "request_id": request_id,
                "logical_key": logical_key_string,
                "strategy_id": strategy_id,
                "timeframe": timeframe,
                "entry_mode": entry_mode,
                "rung_id": rung_id,
                "period_timestamp": period_timestamp,
                "token_id": token_id,
                "side": "BUY",
                "reason": format!("{:?}", decision.reason),
                "retry_at_ms": decision.retry_at_ms,
                "fast_enqueue": true
            }),
        );
        return Ok(ArbiterEnqueueResult::Deduped);
    }

    if request.timing.enqueue_ts_ms.is_none() {
        request.timing.enqueue_ts_ms = Some(now_ms);
    }

    match tx.try_send(request) {
        Ok(()) => Ok(ArbiterEnqueueResult::Sent),
        Err(tokio::sync::mpsc::error::TrySendError::Full(_request)) => {
            let mut guard = dedupe_shards[shard_idx].lock().await;
            guard.forget(&logical_key);
            log_event(
                "entry_enqueue_fast_queue_full",
                json!({
                    "source": source,
                    "request_id": request_id,
                    "logical_key": logical_key_string,
                    "strategy_id": strategy_id,
                    "timeframe": timeframe,
                    "entry_mode": entry_mode,
                    "period_timestamp": period_timestamp,
                    "token_id": token_id,
                    "queue_capacity": tx.capacity(),
                    "queue_max_capacity": tx.max_capacity()
                }),
            );
            Err(anyhow::anyhow!("arbiter channel full for fast enqueue"))
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_request)) => {
            let mut guard = dedupe_shards[shard_idx].lock().await;
            guard.forget(&logical_key);
            Err(anyhow::anyhow!("arbiter channel closed for fast enqueue"))
        }
    }
}

async fn enqueue_arbiter_requests_batch(
    tx: &tokio::sync::mpsc::Sender<ArbiterExecutionRequest>,
    dedupe_shards: &Arc<Vec<tokio::sync::Mutex<EnqueueDedupe>>>,
    requests: Vec<ArbiterExecutionRequest>,
    source: &'static str,
    continue_on_error: bool,
    enqueue_mode: PremarketEnqueueMode,
    enqueue_timeout_ms: u64,
) -> Result<ArbiterBatchEnqueueStats> {
    let mut stats = ArbiterBatchEnqueueStats::default();
    if requests.is_empty() {
        return Ok(stats);
    }

    let shard_count = dedupe_shards.len().max(1);
    let mut buckets: Vec<Vec<(ArbiterExecutionRequest, EntryLogicalKey, Option<String>)>> =
        (0..shard_count).map(|_| Vec::new()).collect();
    for request in requests {
        let logical_key = logical_entry_key_from_request(&request);
        let rung_id = request_rung_id(&request);
        let shard_idx = enqueue_dedupe_shard_index(&logical_key, shard_count);
        if let Some(bucket) = buckets.get_mut(shard_idx) {
            bucket.push((request, logical_key, rung_id));
        }
    }

    let mut send_queue: Vec<(ArbiterExecutionRequest, EntryLogicalKey)> = Vec::new();
    for (shard_idx, bucket) in buckets.iter_mut().enumerate() {
        if bucket.is_empty() {
            continue;
        }
        let dedupe_wait_started = Instant::now();
        let mut guard = dedupe_shards[shard_idx].lock().await;
        let dedupe_wait_ms = i64::try_from(dedupe_wait_started.elapsed().as_millis())
            .ok()
            .unwrap_or(i64::MAX);
        log_runtime_contention(
            "enqueue_dedupe_lock_batch",
            dedupe_wait_ms,
            json!({
                "source": source,
                "shard_idx": shard_idx,
                "request_count": bucket.len()
            }),
        );

        for (request, logical_key, rung_id) in bucket.drain(..) {
            let now_ms = chrono::Utc::now().timestamp_millis();
            let decision = guard.should_forward(&logical_key, now_ms);
            if !decision.forwarded {
                stats.deduped = stats.deduped.saturating_add(1);
                log_event(
                    "entry_enqueue_deduped",
                    json!({
                        "source": source,
                        "request_id": request.request_id,
                        "logical_key": logical_key.as_compact_string(),
                        "strategy_id": request.intent.strategy_id,
                        "timeframe": request_timeframe_label(&request),
                        "entry_mode": request.entry_mode.as_str(),
                        "rung_id": rung_id,
                        "period_timestamp": request.opportunity.period_timestamp,
                        "token_id": request.opportunity.token_id,
                        "side": "BUY",
                        "reason": format!("{:?}", decision.reason),
                        "retry_at_ms": decision.retry_at_ms
                    }),
                );
                continue;
            }
            send_queue.push((request, logical_key));
        }
    }

    for (mut request, logical_key) in send_queue {
        if request.timing.enqueue_ts_ms.is_none() {
            request.timing.enqueue_ts_ms = Some(chrono::Utc::now().timestamp_millis());
        }
        let send_wait_started = Instant::now();
        let send_result: Result<bool, String> = match enqueue_mode {
            PremarketEnqueueMode::Await => tx
                .send(request)
                .await
                .map(|_| true)
                .map_err(|e| format!("arbiter channel send failed: {}", e)),
            PremarketEnqueueMode::Bounded => {
                let timeout_ms = enqueue_timeout_ms.max(1);
                match tokio::time::timeout(
                    tokio::time::Duration::from_millis(timeout_ms),
                    tx.send(request),
                )
                .await
                {
                    Ok(Ok(())) => Ok(true),
                    Ok(Err(e)) => Err(format!("arbiter channel send failed: {}", e)),
                    Err(_) => Ok(false),
                }
            }
            PremarketEnqueueMode::TrySend => match tx.try_send(request) {
                Ok(()) => Ok(true),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    Err("arbiter channel send failed: closed".to_string())
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Ok(false),
            },
        };
        let sent = match send_result {
            Ok(v) => v,
            Err(err_text) => {
                stats.failed = stats.failed.saturating_add(1);
                if continue_on_error {
                    log_event(
                        "entry_enqueue_batch_send_error",
                        json!({
                            "source": source,
                            "strategy_id": logical_key.strategy_id,
                            "timeframe": logical_key.timeframe.as_str(),
                            "period_timestamp": logical_key.period_timestamp,
                            "token_id": logical_key.token_id,
                            "rung_id": logical_key.rung_id,
                            "error": err_text,
                            "enqueue_mode": enqueue_mode.as_str(),
                            "enqueue_timeout_ms": enqueue_timeout_ms
                        }),
                    );
                    continue;
                }
                return Err(anyhow::anyhow!(err_text));
            }
        };
        if !sent {
            stats.failed = stats.failed.saturating_add(1);
            if continue_on_error {
                log_event(
                    "entry_enqueue_backpressure_skip",
                    json!({
                        "source": source,
                        "strategy_id": logical_key.strategy_id,
                        "timeframe": logical_key.timeframe.as_str(),
                        "period_timestamp": logical_key.period_timestamp,
                        "token_id": logical_key.token_id,
                        "rung_id": logical_key.rung_id,
                        "enqueue_mode": enqueue_mode.as_str(),
                        "enqueue_timeout_ms": enqueue_timeout_ms
                    }),
                );
                continue;
            }
            return Err(anyhow::anyhow!(
                "arbiter channel send skipped by backpressure source={} strategy={} tf={} token={}",
                source,
                logical_key.strategy_id,
                logical_key.timeframe.as_str(),
                logical_key.token_id
            ));
        }
        let send_wait_ms = i64::try_from(send_wait_started.elapsed().as_millis())
            .ok()
            .unwrap_or(i64::MAX);
        log_runtime_contention(
            "arbiter_channel_send_batch",
            send_wait_ms,
            json!({
                "source": source,
                "strategy_id": logical_key.strategy_id,
                "timeframe": logical_key.timeframe.as_str(),
                "period_timestamp": logical_key.period_timestamp,
                "token_id": logical_key.token_id,
                "rung_id": logical_key.rung_id,
                "enqueue_mode": enqueue_mode.as_str()
            }),
        );
        stats.sent = stats.sent.saturating_add(1);
    }

    Ok(stats)
}

fn to_json_string(value: Value) -> Option<String> {
    serde_json::to_string(&value).ok()
}

#[derive(Debug, Clone)]
struct StrategyFeatureSnapshotWrite {
    row: StrategyFeatureSnapshotIntentRecord,
    context: String,
}

type StrategyFeatureSnapshotWriteTx = tokio::sync::mpsc::Sender<StrategyFeatureSnapshotWrite>;

fn db_feature_snapshot_queue_enabled() -> bool {
    env_bool_named("EVPOLY_DB_FEATURE_SNAPSHOT_QUEUE_ENABLE", true)
}

fn db_feature_snapshot_queue_capacity() -> usize {
    env_usize_named("EVPOLY_DB_FEATURE_SNAPSHOT_QUEUE_CAPACITY", 10_000).clamp(128, 200_000)
}

fn spawn_strategy_feature_snapshot_writer(
    db: Arc<TrackingDb>,
    background_job_gate: Arc<tokio::sync::Mutex<()>>,
) -> Option<StrategyFeatureSnapshotWriteTx> {
    if !db_feature_snapshot_queue_enabled() {
        return None;
    }
    let capacity = db_feature_snapshot_queue_capacity();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<StrategyFeatureSnapshotWrite>(capacity);
    tokio::spawn(async move {
        let cfg = TrackingDb::maintenance_config_from_env();
        let runtime_started = Instant::now();
        let retry_ms =
            env_u64_named("EVPOLY_DB_FEATURE_SNAPSHOT_QUEUE_RETRY_MS", 500).clamp(50, 5_000);
        let mut last_defer_log_ms = 0_i64;
        while let Some(job) = rx.recv().await {
            let background_job_guard;
            loop {
                if let Some(skip_reason) = db_background_work_skip_reason(
                    db.as_ref(),
                    cfg.idle_p95_wait_ms,
                    cfg.idle_min_samples,
                    cfg.startup_grace_sec,
                    runtime_started,
                ) {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    if now_ms.saturating_sub(last_defer_log_ms) >= 30_000 {
                        last_defer_log_ms = now_ms;
                        log_event(
                            "db_feature_snapshot_queue_deferred",
                            json!({
                                "skip_reason": skip_reason,
                                "queue_capacity": capacity
                            }),
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(retry_ms)).await;
                    continue;
                }
                let Ok(guard) = background_job_gate.clone().try_lock_owned() else {
                    tokio::time::sleep(Duration::from_millis(retry_ms)).await;
                    continue;
                };
                if let Some(skip_reason) = db_background_work_skip_reason(
                    db.as_ref(),
                    cfg.idle_p95_wait_ms,
                    cfg.idle_min_samples,
                    cfg.startup_grace_sec,
                    runtime_started,
                ) {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    if now_ms.saturating_sub(last_defer_log_ms) >= 30_000 {
                        last_defer_log_ms = now_ms;
                        log_event(
                            "db_feature_snapshot_queue_deferred",
                            json!({
                                "skip_reason": skip_reason,
                                "queue_capacity": capacity,
                                "source": "post_gate"
                            }),
                        );
                    }
                    drop(guard);
                    tokio::time::sleep(Duration::from_millis(retry_ms)).await;
                    continue;
                }
                background_job_guard = guard;
                break;
            }
            let _background_job_guard = background_job_guard;
            let strategy_id = job.row.strategy_id.clone();
            let timeframe = job.row.timeframe.clone();
            let period_timestamp = job.row.period_timestamp;
            let token_id = job.row.token_id.clone();
            if let Err(e) = db.upsert_strategy_feature_snapshot_intent(&job.row) {
                warn!("{} queued snapshot upsert failed: {}", job.context, e);
                log_event(
                    "db_feature_snapshot_queue_write_failed",
                    json!({
                        "context": job.context,
                        "strategy_id": strategy_id,
                        "timeframe": timeframe,
                        "period_timestamp": period_timestamp,
                        "token_id": token_id,
                        "error": e.to_string()
                    }),
                );
            }
        }
    });
    Some(tx)
}

fn feature_snapshot_is_recovery_critical(row: &StrategyFeatureSnapshotIntentRecord) -> bool {
    row.order_id.is_some()
        || row.trade_key.is_some()
        || row.position_key.is_some()
        || row.submit_ts_ms.is_some()
        || row.ack_ts_ms.is_some()
        || row.fill_ts_ms.is_some()
        || row.exit_ts_ms.is_some()
        || row.settled_ts_ms.is_some()
        || row.realized_pnl_usd.is_some()
        || row.settled_pnl_usd.is_some()
}

fn upsert_feature_snapshot(
    db: &TrackingDb,
    queue_tx: Option<&StrategyFeatureSnapshotWriteTx>,
    row: StrategyFeatureSnapshotIntentRecord,
    context: &str,
) {
    if is_db_latency_critical_strategy(row.strategy_id.as_str())
        && !feature_snapshot_is_recovery_critical(&row)
    {
        if let Some(tx) = queue_tx {
            match tx.try_send(StrategyFeatureSnapshotWrite {
                row: row.clone(),
                context: context.to_string(),
            }) {
                Ok(()) => return,
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    log_event(
                        "db_feature_snapshot_queue_drop",
                        json!({
                            "context": context,
                            "strategy_id": row.strategy_id,
                            "timeframe": row.timeframe,
                            "period_timestamp": row.period_timestamp,
                            "token_id": row.token_id,
                            "reason": "queue_full"
                        }),
                    );
                    return;
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
    }
    if let Err(e) = db.upsert_strategy_feature_snapshot_intent(&row) {
        warn!("{} snapshot upsert failed: {}", context, e);
    }
}

fn premarket_batch_continue_on_error() -> bool {
    std::env::var("EVPOLY_PREMARKET_BATCH_CONTINUE_ON_ERROR")
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PremarketEnqueueMode {
    Await,
    Bounded,
    TrySend,
}

impl PremarketEnqueueMode {
    fn from_env() -> Self {
        match std::env::var("EVPOLY_PREMARKET_ENQUEUE_MODE")
            .ok()
            .unwrap_or_else(|| "bounded".to_string())
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "await" => Self::Await,
            "try_send" | "trysend" | "try" => Self::TrySend,
            _ => Self::Bounded,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Await => "await",
            Self::Bounded => "bounded",
            Self::TrySend => "try_send",
        }
    }
}

fn premarket_enqueue_timeout_ms() -> u64 {
    std::env::var("EVPOLY_PREMARKET_ENQUEUE_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(120)
        .clamp(10, 5_000)
}

fn premarket_enqueue_guard_ms() -> i64 {
    std::env::var("EVPOLY_PREMARKET_ENQUEUE_GUARD_MS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(15_000)
        .max(0)
}

fn premarket_batch_chunk_for_seconds_to_open(base_chunk: usize, seconds_to_open: i64) -> usize {
    if seconds_to_open <= 20 {
        base_chunk.min(4).max(1)
    } else if seconds_to_open <= 45 {
        base_chunk.min(8).max(1)
    } else {
        base_chunk.max(1)
    }
}

fn premarket_enqueue_mode_for_seconds_to_open(
    default_mode: PremarketEnqueueMode,
    seconds_to_open: i64,
) -> PremarketEnqueueMode {
    if seconds_to_open <= 20 {
        PremarketEnqueueMode::TrySend
    } else {
        default_mode
    }
}

fn premarket_enqueue_timeout_for_seconds_to_open(
    default_timeout_ms: u64,
    seconds_to_open: i64,
) -> u64 {
    if seconds_to_open <= 20 {
        default_timeout_ms.min(40).max(5)
    } else if seconds_to_open <= 45 {
        default_timeout_ms.min(80).max(10)
    } else {
        default_timeout_ms
    }
}

#[derive(Debug, Clone, Copy)]
struct PremarketOrderFloor {
    min_notional_usd: f64,
    min_size_shares: f64,
}

impl PremarketOrderFloor {
    fn fallback_default() -> Self {
        Self {
            min_notional_usd: 5.0,
            min_size_shares: 0.0,
        }
    }

    fn premarket_flat_five() -> Self {
        Self::fallback_default()
    }

    fn required_notional_usd(self, price: f64) -> f64 {
        let safe_price = price.max(0.000001);
        let share_floor = if self.min_size_shares > 0.0 {
            self.min_size_shares * safe_price
        } else {
            0.0
        };
        self.min_notional_usd.max(share_floor).max(0.0)
    }
}

#[derive(Debug, Clone)]
struct PremarketSizedRung {
    price: f64,
    size_usd: f64,
    size_pct: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PremarketAssetSpec {
    market_key: &'static str,
    asset_symbol: &'static str,
    symbol_family: &'static str,
}

impl PremarketAssetSpec {
    fn token_type_for_direction(self, direction: Direction) -> crate::detector::TokenType {
        token_type_for_asset_direction(self.asset_symbol, direction)
    }
}

const PREMARKET_ASSET_BTC: PremarketAssetSpec = PremarketAssetSpec {
    market_key: "btc",
    asset_symbol: "BTC",
    symbol_family: "BTC",
};

const PREMARKET_ASSET_ETH: PremarketAssetSpec = PremarketAssetSpec {
    market_key: "eth",
    asset_symbol: "ETH",
    symbol_family: "ETH",
};

const PREMARKET_ASSET_SOL: PremarketAssetSpec = PremarketAssetSpec {
    market_key: "sol",
    asset_symbol: "SOL",
    symbol_family: "SOL",
};

const PREMARKET_ASSET_XRP: PremarketAssetSpec = PremarketAssetSpec {
    market_key: "xrp",
    asset_symbol: "XRP",
    symbol_family: "XRP",
};

fn premarket_enabled_assets(
    enable_eth_trading: bool,
    enable_solana_trading: bool,
    enable_xrp_trading: bool,
) -> Vec<PremarketAssetSpec> {
    let mut assets = vec![PREMARKET_ASSET_BTC];
    if enable_eth_trading {
        assets.push(PREMARKET_ASSET_ETH);
    }
    if enable_solana_trading {
        assets.push(PREMARKET_ASSET_SOL);
    }
    if enable_xrp_trading {
        assets.push(PREMARKET_ASSET_XRP);
    }
    assets
}

#[derive(Debug, Clone, Copy)]
struct PremarketCancelStage {
    label: &'static str,
    offset_seconds: i64,
    cancel_price_above: Option<f64>,
}

fn premarket_cancel_stages_for_timeframe(timeframe: Timeframe) -> Vec<PremarketCancelStage> {
    let pre_trim_20 = std::env::var("EVPOLY_PREMARKET_CANCEL_PREOPEN_TRIM_20_OFFSET_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(-15)
        .clamp(-300, 0);
    let pre_trim_15 = std::env::var("EVPOLY_PREMARKET_CANCEL_PREOPEN_TRIM_15_OFFSET_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(-5)
        .clamp(-300, 0);
    let post_open = premarket_post_open_cancel_offset_seconds(timeframe);
    vec![
        PremarketCancelStage {
            label: "pre_open_trim_20",
            offset_seconds: pre_trim_20,
            cancel_price_above: Some(0.20),
        },
        PremarketCancelStage {
            label: "pre_open_trim_15",
            offset_seconds: pre_trim_15,
            cancel_price_above: Some(0.15),
        },
        PremarketCancelStage {
            label: "post_open_cancel_all",
            offset_seconds: post_open,
            cancel_price_above: None,
        },
    ]
}

fn premarket_post_open_cancel_offset_seconds(timeframe: Timeframe) -> i64 {
    let (key, default) = match timeframe {
        Timeframe::M5 => ("EVPOLY_PREMARKET_CANCEL_AFTER_OPEN_5M_SEC", 20_i64),
        Timeframe::M15 => ("EVPOLY_PREMARKET_CANCEL_AFTER_OPEN_15M_SEC", 40_i64),
        Timeframe::H1 => ("EVPOLY_PREMARKET_CANCEL_AFTER_OPEN_1H_SEC", 60_i64),
        Timeframe::H4 => ("EVPOLY_PREMARKET_CANCEL_AFTER_OPEN_4H_SEC", 180_i64),
        Timeframe::D1 => ("EVPOLY_PREMARKET_CANCEL_AFTER_OPEN_4H_SEC", 180_i64),
    };
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(default)
        .clamp(0, 900)
}

fn premarket_side_budget_usd(timeframe: Timeframe) -> f64 {
    let base_size_usd = size_policy::base_size_usd_from_env("EVPOLY_PREMARKET_BASE_SIZE_USD");
    let timeframe_multiplier = size_policy::premarket_timeframe_multiplier(timeframe);
    (base_size_usd * timeframe_multiplier).max(0.0)
}

fn premarket_side_budget_multiplier(asset_symbol: &str) -> f64 {
    size_policy::symbol_size_multiplier(asset_symbol)
}

fn premarket_side_budget_usd_for_asset(timeframe: Timeframe, asset_symbol: &str) -> f64 {
    premarket_side_budget_usd(timeframe) * premarket_side_budget_multiplier(asset_symbol)
}

fn premarket_submit_cap_per_token() -> usize {
    // Hardcoded premarket submit cap to prevent BTC/ETH inflight submit pressure
    // from blocking SOL/XRP requests in the same timeframe window.
    48
}

const PREMARKET_LADDER_MODE_ENV_KEY_SHARED: &str = "EVPOLY_PREMARKET_LADDER_MODE";
const PREMARKET_LADDER_MODE_ENV_KEY_5M: &str = "EVPOLY_PREMARKET_LADDER_MODE_5M";
const PREMARKET_LADDER_MODE_ENV_KEY_NON_M5: &str = "EVPOLY_PREMARKET_LADDER_MODE_NON_M5";
const PREMARKET_LADDER_MODE_ENV_KEY_NON_M5_LEGACY: &str = "EVPOLY_PREMARKET_LADDER_MODE_NON_5M";
const PREMARKET_LADDER_MODE_NORMAL: &str = "normal";
const PREMARKET_LADDER_MODE_SAFE: &str = "safe";
const PREMARKET_LADDER_MODE_AGGRESSIVE: &str = "aggressive";
const PREMARKET_SAFE_BIAS_PCT_ENV_KEY: &str = "EVPOLY_PREMARKET_SAFE_BIAS_PCT";
const PREMARKET_AGGRESSIVE_BIAS_PCT_ENV_KEY: &str = "EVPOLY_PREMARKET_AGGRESSIVE_BIAS_PCT";

#[derive(Debug, Clone)]
struct PremarketLadderOutcome {
    source: String,
    reason: String,
    mode: String,
    prices: Vec<f64>,
    bias_pct: f64,
}

fn normalize_premarket_ladder_mode(value: Option<String>, env_key: &str) -> &'static str {
    match value
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some(PREMARKET_LADDER_MODE_SAFE) => PREMARKET_LADDER_MODE_SAFE,
        Some(PREMARKET_LADDER_MODE_AGGRESSIVE) => PREMARKET_LADDER_MODE_AGGRESSIVE,
        Some(PREMARKET_LADDER_MODE_NORMAL) | None => PREMARKET_LADDER_MODE_NORMAL,
        Some(other) => {
            warn!(
                "{}='{}' is invalid; using '{}'",
                env_key, other, PREMARKET_LADDER_MODE_NORMAL
            );
            PREMARKET_LADDER_MODE_NORMAL
        }
    }
}

fn premarket_ladder_mode_for_timeframe(timeframe: Timeframe) -> &'static str {
    match timeframe {
        Timeframe::M5 => normalize_premarket_ladder_mode(
            env_nonempty_named(PREMARKET_LADDER_MODE_ENV_KEY_5M)
                .or_else(|| env_nonempty_named(PREMARKET_LADDER_MODE_ENV_KEY_SHARED)),
            PREMARKET_LADDER_MODE_ENV_KEY_5M,
        ),
        _ => normalize_premarket_ladder_mode(
            env_nonempty_named(PREMARKET_LADDER_MODE_ENV_KEY_NON_M5)
                .or_else(|| env_nonempty_named(PREMARKET_LADDER_MODE_ENV_KEY_NON_M5_LEGACY))
                .or_else(|| env_nonempty_named(PREMARKET_LADDER_MODE_ENV_KEY_SHARED)),
            PREMARKET_LADDER_MODE_ENV_KEY_NON_M5,
        ),
    }
}

fn premarket_ladder_bias_pct_for_mode(mode: &str) -> f64 {
    let (env_key, default) = match mode {
        PREMARKET_LADDER_MODE_SAFE => (PREMARKET_SAFE_BIAS_PCT_ENV_KEY, -10.0),
        PREMARKET_LADDER_MODE_AGGRESSIVE => (PREMARKET_AGGRESSIVE_BIAS_PCT_ENV_KEY, 10.0),
        _ => return 0.0,
    };
    env_f64_named(env_key, default).clamp(-90.0, 200.0)
}

fn premarket_default_ladder_prices(timeframe: Timeframe) -> &'static [f64] {
    const DEFAULT_M5: [f64; 6] = [0.31, 0.26, 0.22, 0.16, 0.09, 0.03];
    const DEFAULT_NON_M5: [f64; 6] = [0.40, 0.30, 0.24, 0.18, 0.12, 0.06];
    match timeframe {
        Timeframe::M5 => &DEFAULT_M5,
        _ => &DEFAULT_NON_M5,
    }
}

fn premarket_fixed_ladder_weights() -> &'static [f64] {
    const DEFAULT: [f64; 6] = [0.23, 0.23, 0.17, 0.14, 0.12, 0.11];
    &DEFAULT
}

fn premarket_fixed_ladder_max_rungs() -> usize {
    premarket_default_ladder_prices(Timeframe::M5)
        .len()
        .max(premarket_default_ladder_prices(Timeframe::M15).len())
        .max(premarket_default_ladder_prices(Timeframe::H1).len())
        .max(premarket_default_ladder_prices(Timeframe::H4).len())
}

fn round_up_price_to_cent(value: f64) -> f64 {
    (((value * 100.0) - 1e-9).ceil() / 100.0).clamp(0.01, 0.99)
}

fn premarket_fixed_ladder_prices_for_mode(timeframe: Timeframe, mode: &str) -> Vec<f64> {
    let factor = 1.0 + (premarket_ladder_bias_pct_for_mode(mode) / 100.0);
    premarket_default_ladder_prices(timeframe)
        .iter()
        .map(|price| round_up_price_to_cent(price * factor))
        .collect()
}

#[cfg(test)]
fn premarket_fixed_ladder_prices(timeframe: Timeframe) -> Vec<f64> {
    premarket_fixed_ladder_prices_for_mode(
        timeframe,
        premarket_ladder_mode_for_timeframe(timeframe),
    )
}

fn premarket_local_ladder_outcome(timeframe: Timeframe) -> PremarketLadderOutcome {
    let mode = premarket_ladder_mode_for_timeframe(timeframe);
    let bias_pct = premarket_ladder_bias_pct_for_mode(mode);
    PremarketLadderOutcome {
        source: "local".to_string(),
        reason: "local_ladder_mode".to_string(),
        mode: mode.to_string(),
        prices: premarket_fixed_ladder_prices_for_mode(timeframe, mode),
        bias_pct,
    }
}

#[cfg(test)]
fn build_premarket_fixed_rungs(
    timeframe: Timeframe,
    target_size_usd: f64,
    floor: PremarketOrderFloor,
) -> Vec<PremarketSizedRung> {
    let prices = premarket_fixed_ladder_prices(timeframe);
    build_premarket_fixed_rungs_from_prices(prices.as_slice(), target_size_usd, floor)
}

fn build_premarket_fixed_rungs_from_prices(
    prices: &[f64],
    target_size_usd: f64,
    floor: PremarketOrderFloor,
) -> Vec<PremarketSizedRung> {
    if target_size_usd <= 0.0 {
        return Vec::new();
    }

    let weights = premarket_fixed_ladder_weights();
    let rung_count = prices.len().min(weights.len());
    let mut rungs = Vec::with_capacity(rung_count);
    for idx in 0..rung_count {
        let price = prices[idx].clamp(0.01, 0.99);
        let size_pct = weights[idx].max(0.0);
        let mut size_usd = target_size_usd * size_pct;
        let min_required = floor.required_notional_usd(price);
        if size_usd + 1e-9 < min_required {
            size_usd = min_required;
        }
        if !size_usd.is_finite() || size_usd <= 0.0 {
            continue;
        }
        rungs.push(PremarketSizedRung {
            price,
            size_usd,
            size_pct,
        });
    }
    rungs
}

fn canonical_strategy_period_key(decision: &StrategyDecision, fallback_period_ts: u64) -> u64 {
    u64::try_from(decision.market_open_ts)
        .ok()
        .filter(|ts| *ts > 0)
        .unwrap_or(fallback_period_ts)
}

fn token_family_for_token_type(token_type: &crate::detector::TokenType) -> &'static str {
    use crate::detector::TokenType;
    match token_type {
        TokenType::BtcUp | TokenType::BtcDown => "BTC",
        TokenType::EthUp | TokenType::EthDown => "ETH",
        TokenType::SolanaUp | TokenType::SolanaDown => "SOL",
        TokenType::XrpUp | TokenType::XrpDown => "XRP",
    }
}

fn normalize_asset_symbol_segment(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "BTC" | "BITCOIN" => Some("BTC"),
        "ETH" | "ETHEREUM" => Some("ETH"),
        "SOL" | "SOLANA" => Some("SOL"),
        "XRP" => Some("XRP"),
        "DOGE" | "DOGECOIN" => Some("DOGE"),
        "BNB" => Some("BNB"),
        "HYPE" => Some("HYPE"),
        _ => None,
    }
}

fn asset_symbol_from_request_id(request_id: &str) -> Option<String> {
    request_id
        .split(':')
        .find_map(normalize_asset_symbol_segment)
        .map(str::to_string)
}

fn token_type_for_asset_direction(
    asset_symbol: &str,
    direction: Direction,
) -> crate::detector::TokenType {
    let normalized = asset_symbol.trim().to_ascii_uppercase();
    match (normalized.as_str(), direction) {
        ("ETH", Direction::Up) => crate::detector::TokenType::EthUp,
        ("ETH", Direction::Down) => crate::detector::TokenType::EthDown,
        ("SOL", Direction::Up) | ("SOLANA", Direction::Up) => crate::detector::TokenType::SolanaUp,
        ("SOL", Direction::Down) | ("SOLANA", Direction::Down) => {
            crate::detector::TokenType::SolanaDown
        }
        ("XRP", Direction::Up) => crate::detector::TokenType::XrpUp,
        ("XRP", Direction::Down) => crate::detector::TokenType::XrpDown,
        (_, Direction::Up) => crate::detector::TokenType::BtcUp,
        (_, Direction::Down) => crate::detector::TokenType::BtcDown,
    }
}

fn normalize_market_symbol(symbol: &str) -> String {
    match symbol.trim().to_ascii_uppercase().as_str() {
        "BTC" => "BTC".to_string(),
        "ETH" => "ETH".to_string(),
        "SOL" | "SOLANA" => "SOL".to_string(),
        "XRP" => "XRP".to_string(),
        "DOGE" | "DOGECOIN" => "DOGE".to_string(),
        "BNB" => "BNB".to_string(),
        "HYPE" => "HYPE".to_string(),
        other => other.to_string(),
    }
}

fn market_symbol_slug_prefixes(symbol: &str) -> &'static [&'static str] {
    match normalize_market_symbol(symbol).as_str() {
        "BTC" => &["btc"],
        "ETH" => &["eth"],
        "SOL" => &["sol", "solana"],
        "XRP" => &["xrp"],
        "DOGE" => &["doge", "dogecoin"],
        "BNB" => &["bnb"],
        "HYPE" => &["hype", "hyperliquid"],
        _ => &["btc"],
    }
}

fn token_type_for_market_symbol(symbol: &str, direction: Direction) -> crate::detector::TokenType {
    let normalized = normalize_market_symbol(symbol);
    match (normalized.as_str(), direction) {
        ("ETH", Direction::Up) => crate::detector::TokenType::EthUp,
        ("ETH", Direction::Down) => crate::detector::TokenType::EthDown,
        ("SOL", Direction::Up) => crate::detector::TokenType::SolanaUp,
        ("SOL", Direction::Down) => crate::detector::TokenType::SolanaDown,
        ("XRP", Direction::Up) => crate::detector::TokenType::XrpUp,
        ("XRP", Direction::Down) => crate::detector::TokenType::XrpDown,
        (_, Direction::Up) => crate::detector::TokenType::BtcUp,
        (_, Direction::Down) => crate::detector::TokenType::BtcDown,
    }
}

fn timeframe_slug_candidates(timeframe: Timeframe) -> &'static [&'static str] {
    match timeframe {
        Timeframe::M5 => &["5m"],
        Timeframe::M15 => &["15m"],
        Timeframe::H1 => &["1h", "60m", "hourly"],
        Timeframe::H4 => &["4h", "240m"],
        Timeframe::D1 => &["1d", "24h", "daily"],
    }
}

fn market_prewarm_horizon_periods(timeframe: Timeframe) -> u64 {
    match timeframe {
        Timeframe::M5 => std::env::var("EVPOLY_MARKET_PREWARM_HORIZON_5M")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(2),
        Timeframe::M15 => std::env::var("EVPOLY_MARKET_PREWARM_HORIZON_15M")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(2),
        Timeframe::H1 => std::env::var("EVPOLY_MARKET_PREWARM_HORIZON_1H")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(1),
        Timeframe::H4 => std::env::var("EVPOLY_MARKET_PREWARM_HORIZON_4H")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(1),
        Timeframe::D1 => std::env::var("EVPOLY_MARKET_PREWARM_HORIZON_1D")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(1),
    }
}

fn timeframe_open_ts_for_ahead(now_ts: u64, timeframe: Timeframe, periods_ahead: u64) -> u64 {
    if matches!(timeframe, Timeframe::H4 | Timeframe::D1) {
        // 4h and daily windows follow the ET wall clock, so step window by window
        // instead of adding a fixed number of seconds.
        if let Some((mut open_ts, mut close_ts)) =
            timeframe.period_bounds_for_timestamp(now_ts as i64)
        {
            for _ in 0..periods_ahead {
                match timeframe.period_bounds_for_timestamp(close_ts) {
                    Some((next_open, next_close)) if next_open > open_ts => {
                        open_ts = next_open;
                        close_ts = next_close;
                    }
                    _ => break,
                }
            }
            return open_ts.max(0) as u64;
        }
    }
    let period_secs = timeframe.duration_seconds().max(1) as u64;
    let current_open = (now_ts / period_secs) * period_secs;
    current_open.saturating_add(period_secs.saturating_mul(periods_ahead))
}

#[derive(Debug, Clone)]
struct DiscoveredBtcMarket {
    market: crate::models::Market,
    matched_open_ts: u64,
    matched_slug: String,
    source: &'static str,
}

fn mm_sport_depth_skip_alpha_enabled() -> bool {
    false
}

#[derive(Debug, Clone)]
struct H1DiscoveryCandidate {
    slug: String,
    open_ts: u64,
    source: &'static str, // "target" | "next_hour_fallback"
}

fn h1_discovery_strict_match_enabled() -> bool {
    env_bool_named("EVPOLY_H1_DISCOVERY_STRICT_MATCH", true)
}

fn h1_discovery_allow_next_hour_fallback_enabled() -> bool {
    env_bool_named("EVPOLY_H1_DISCOVERY_ALLOW_NEXT_HOUR_FALLBACK", false)
}

fn h1_discovery_candidate_allowed_for_target(
    candidate_open_ts: u64,
    target_open_ts: u64,
    strict_match: bool,
) -> bool {
    !strict_match || candidate_open_ts == target_open_ts
}

#[cfg(test)]
fn h1_target_slug_for_open_ts(target_open_ts: u64) -> Option<String> {
    h1_target_slug_for_open_ts_for_symbol("BTC", target_open_ts)
}

fn h1_symbol_from_market_slug(market_slug: &str) -> Option<&'static str> {
    let slug = market_slug.trim().to_ascii_lowercase();
    if slug.starts_with("bitcoin-up-or-down-") || slug.starts_with("btc-updown-1h-") {
        return Some("BTC");
    }
    if slug.starts_with("ethereum-up-or-down-") || slug.starts_with("eth-updown-1h-") {
        return Some("ETH");
    }
    if slug.starts_with("solana-up-or-down-") || slug.starts_with("sol-updown-1h-") {
        return Some("SOL");
    }
    if slug.starts_with("xrp-up-or-down-") || slug.starts_with("xrp-updown-1h-") {
        return Some("XRP");
    }
    if slug.starts_with("dogecoin-up-or-down-") || slug.starts_with("doge-updown-1h-") {
        return Some("DOGE");
    }
    if slug.starts_with("bnb-up-or-down-") || slug.starts_with("bnb-updown-1h-") {
        return Some("BNB");
    }
    if slug.starts_with("hype-up-or-down-")
        || slug.starts_with("hyperliquid-up-or-down-")
        || slug.starts_with("hype-updown-1h-")
    {
        return Some("HYPE");
    }
    None
}

fn h1_target_slug_for_open_ts_for_symbol(symbol: &str, target_open_ts: u64) -> Option<String> {
    let target_utc = chrono::DateTime::<Utc>::from_timestamp(target_open_ts as i64, 0)?;
    let target_et = target_utc.with_timezone(&New_York);
    h1_event_slug_from_et(symbol, target_et, true)
}

fn h1_target_slug_legacy_for_open_ts_for_symbol(
    symbol: &str,
    target_open_ts: u64,
) -> Option<String> {
    let target_utc = chrono::DateTime::<Utc>::from_timestamp(target_open_ts as i64, 0)?;
    let target_et = target_utc.with_timezone(&New_York);
    h1_event_slug_from_et(symbol, target_et, false)
}

fn h1_target_slug_candidates_for_open_ts_for_symbol(
    symbol: &str,
    target_open_ts: u64,
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    if let Some(slug) = h1_target_slug_for_open_ts_for_symbol(symbol, target_open_ts) {
        if seen.insert(slug.clone()) {
            out.push(slug);
        }
    }
    if let Some(slug) = h1_target_slug_legacy_for_open_ts_for_symbol(symbol, target_open_ts) {
        if seen.insert(slug.clone()) {
            out.push(slug);
        }
    }
    out
}

fn h1_market_slug_matches_target_open_ts(market_slug: &str, target_open_ts: u64) -> bool {
    let slug = market_slug.trim().to_ascii_lowercase();
    if slug.is_empty() {
        return false;
    }

    // Support timestamp-style slugs (e.g. *-updown-1h-<open_ts>) when present.
    if let Some(last) = slug.rsplit('-').next() {
        if let Ok(parsed_ts) = last.parse::<u64>() {
            if parsed_ts == target_open_ts {
                return true;
            }
        }
    }

    if let Some(symbol) = h1_symbol_from_market_slug(slug.as_str()) {
        if h1_target_slug_candidates_for_open_ts_for_symbol(symbol, target_open_ts)
            .iter()
            .any(|expected_slug| slug.eq(expected_slug.as_str()))
        {
            return true;
        }
    }

    // Fallback compatibility across known symbols.
    ["BTC", "ETH", "SOL", "XRP", "DOGE", "BNB", "HYPE"]
        .iter()
        .any(|symbol| {
            h1_target_slug_candidates_for_open_ts_for_symbol(symbol, target_open_ts)
                .iter()
                .any(|expected_slug| slug.eq(expected_slug.as_str()))
        })
}

fn h1_market_period_mismatch_for_trade(
    timeframe: Timeframe,
    target_open_ts: u64,
    matched_open_ts: u64,
    market_slug: &str,
) -> bool {
    if timeframe != Timeframe::H1 {
        return false;
    }
    if matched_open_ts != target_open_ts {
        return true;
    }
    !h1_market_slug_matches_target_open_ts(market_slug, target_open_ts)
}

fn log_h1_market_period_mismatch_blocked(
    strategy_id: &str,
    timeframe: Timeframe,
    target_open_ts: u64,
    matched_open_ts: u64,
    market: &crate::models::Market,
    source: &str,
    matched_slug: Option<&str>,
) {
    log_event(
        "h1_market_period_mismatch_blocked",
        json!({
            "strategy_id": strategy_id,
            "timeframe": timeframe.as_str(),
            "target_open_ts": target_open_ts,
            "matched_open_ts": matched_open_ts,
            "condition_id": market.condition_id,
            "market_slug": market.slug,
            "matched_slug": matched_slug.unwrap_or(market.slug.as_str()),
            "source": source
        }),
    );
}

async fn discover_first_active_slug(
    api: &PolymarketApi,
    slugs: Vec<String>,
    matched_open_ts: u64,
    source: &'static str,
) -> Option<DiscoveredBtcMarket> {
    use futures_util::future::BoxFuture;
    use futures_util::stream::{FuturesUnordered, StreamExt};

    if slugs.is_empty() {
        return None;
    }
    if !env_bool_named("EVPOLY_PARALLEL_DISCOVERY_ENABLE", true) {
        for slug in slugs {
            let Ok(market) = api.get_market_by_slug(slug.as_str()).await else {
                continue;
            };
            if market.active && !market.closed {
                return Some(DiscoveredBtcMarket {
                    market,
                    matched_open_ts,
                    matched_slug: slug,
                    source,
                });
            }
        }
        return None;
    }
    let concurrency = std::env::var("EVPOLY_DISCOVERY_PARALLELISM")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(8)
        .max(1);
    let mut inflight: FuturesUnordered<BoxFuture<'_, (String, Result<crate::models::Market>)>> =
        FuturesUnordered::new();
    let mut idx = 0_usize;
    while idx < slugs.len() && inflight.len() < concurrency {
        let slug = slugs[idx].clone();
        idx += 1;
        inflight.push(Box::pin(async move {
            (slug.clone(), api.get_market_by_slug(slug.as_str()).await)
        }));
    }
    while let Some((slug, result)) = inflight.next().await {
        if let Ok(market) = result {
            if market.active && !market.closed {
                return Some(DiscoveredBtcMarket {
                    market,
                    matched_open_ts,
                    matched_slug: slug,
                    source,
                });
            }
        }
        if idx < slugs.len() {
            let slug = slugs[idx].clone();
            idx += 1;
            inflight.push(Box::pin(async move {
                (slug.clone(), api.get_market_by_slug(slug.as_str()).await)
            }));
        }
    }
    None
}

async fn discover_market_for_timeframe_once(
    api: &PolymarketApi,
    timeframe: Timeframe,
    target_open_ts: u64,
    symbol: &str,
) -> Option<DiscoveredBtcMarket> {
    let symbol_norm = normalize_market_symbol(symbol);
    let symbol_label = symbol_norm.as_str();
    let target_open_ts = if matches!(timeframe, Timeframe::H4 | Timeframe::D1) {
        // 4h windows start on ET 00/04/08/12/16/20 o'clock, daily windows at 12:00 ET.
        timeframe
            .period_bounds_for_timestamp(target_open_ts as i64)
            .map(|(open, _)| open.max(0) as u64)?
    } else {
        let period_secs = timeframe.duration_seconds().max(1) as u64;
        (target_open_ts / period_secs) * period_secs
    };

    discover_market_for_timeframe_once_local(api, timeframe, target_open_ts, symbol_label).await
}

async fn discover_market_for_timeframe_once_local(
    api: &PolymarketApi,
    timeframe: Timeframe,
    target_open_ts: u64,
    symbol_label: &str,
) -> Option<DiscoveredBtcMarket> {
    if matches!(timeframe, Timeframe::H1 | Timeframe::D1) {
        // Exact-slug match only; unknown symbols get no candidates and find nothing.
        let strict_match = timeframe != Timeframe::H1 || h1_discovery_strict_match_enabled();
        let candidates = if timeframe == Timeframe::H1 {
            h1_discovery_candidates(symbol_label, target_open_ts)
        } else {
            d1_discovery_candidates(symbol_label, target_open_ts)
        };
        for candidate in candidates {
            if !h1_discovery_candidate_allowed_for_target(
                candidate.open_ts,
                target_open_ts,
                strict_match,
            ) {
                continue;
            }
            let Ok(market) = api.get_market_by_slug(candidate.slug.as_str()).await else {
                continue;
            };
            if market.active
                && !market.closed
                && market
                    .slug
                    .trim()
                    .eq_ignore_ascii_case(candidate.slug.as_str())
            {
                return Some(DiscoveredBtcMarket {
                    market,
                    matched_open_ts: candidate.open_ts,
                    matched_slug: candidate.slug,
                    source: candidate.source,
                });
            }
        }
        return None;
    }

    let mut slugs = Vec::new();
    for prefix in market_symbol_slug_prefixes(symbol_label) {
        for tf_slug in timeframe_slug_candidates(timeframe) {
            slugs.push(format!("{}-updown-{}-{}", prefix, tf_slug, target_open_ts));
        }
    }
    discover_first_active_slug(api, slugs, target_open_ts, "target").await
}

async fn discover_market_for_timeframe(
    api: &PolymarketApi,
    timeframe: Timeframe,
    target_open_ts: u64,
    symbol: &str,
) -> Result<DiscoveredBtcMarket> {
    discover_market_for_timeframe_once(api, timeframe, target_open_ts, symbol)
        .await
        .ok_or_else(|| {
            anyhow::anyhow!(
                "unable to discover {} {} market for {}",
                normalize_market_symbol(symbol),
                timeframe.as_str(),
                target_open_ts
            )
        })
}

fn h1_event_slug_asset_prefix(symbol: &str) -> Option<&'static str> {
    match normalize_market_symbol(symbol).as_str() {
        "BTC" => Some("bitcoin"),
        "ETH" => Some("ethereum"),
        "SOL" => Some("solana"),
        "XRP" => Some("xrp"),
        "DOGE" => Some("dogecoin"),
        "BNB" => Some("bnb"),
        "HYPE" => Some("hype"),
        _ => None,
    }
}

/// Short slug prefix of the current Up/Down series (`<prefix>-updown-<tf>-<open ts>`),
/// confirmed on Gamma for all seven symbols on 1 Dec 2026. None for unknown symbols, so
/// they never fall back to the BTC market.
fn updown_series_slug_prefix(symbol: &str) -> Option<&'static str> {
    match normalize_market_symbol(symbol).as_str() {
        "BTC" => Some("btc"),
        "ETH" => Some("eth"),
        "SOL" => Some("sol"),
        "XRP" => Some("xrp"),
        "DOGE" => Some("doge"),
        "BNB" => Some("bnb"),
        "HYPE" => Some("hype"),
        _ => None,
    }
}

fn updown_series_candidate(
    symbol: &str,
    tf_slug: &str,
    target_open_ts: u64,
) -> Option<H1DiscoveryCandidate> {
    let prefix = updown_series_slug_prefix(symbol)?;
    Some(H1DiscoveryCandidate {
        slug: format!("{}-updown-{}-{}", prefix, tf_slug, target_open_ts),
        open_ts: target_open_ts,
        source: "target",
    })
}

/// 1h discovery order: `<sym>-updown-1h-<hour start>` first, then the legacy
/// `<asset>-up-or-down-<month>-<day>[-<year>]-<h>am|pm-et` slugs.
fn h1_discovery_candidates(symbol: &str, target_open_ts: u64) -> Vec<H1DiscoveryCandidate> {
    let mut out = Vec::new();
    out.extend(updown_series_candidate(symbol, "1h", target_open_ts));
    out.extend(h1_event_slug_candidates(symbol, target_open_ts));
    out
}

/// Daily discovery order: `<sym>-updown-1d-<12:00 ET open>` first, then the legacy
/// `<asset>-up-or-down-on-<close month>-<close day>` slug.
fn d1_discovery_candidates(symbol: &str, target_open_ts: u64) -> Vec<H1DiscoveryCandidate> {
    let mut out = Vec::new();
    out.extend(updown_series_candidate(symbol, "1d", target_open_ts));
    out.extend(d1_event_slug_candidates(symbol, target_open_ts));
    out
}

fn d1_event_slug_candidates(symbol: &str, target_open_ts: u64) -> Vec<H1DiscoveryCandidate> {
    let mut out = Vec::new();
    if let Some(slug) = d1_target_slug_for_open_ts_for_symbol(symbol, target_open_ts) {
        out.push(H1DiscoveryCandidate {
            slug,
            open_ts: target_open_ts,
            source: "target",
        });
    }
    out
}

fn d1_target_slug_for_open_ts_for_symbol(symbol: &str, target_open_ts: u64) -> Option<String> {
    let asset_prefix = h1_event_slug_asset_prefix(symbol)?;
    let open_utc = chrono::DateTime::<Utc>::from_timestamp(target_open_ts as i64, 0)?;
    let close_et = (open_utc + chrono::Duration::days(1)).with_timezone(&New_York);
    let month = close_et.format("%B").to_string().to_ascii_lowercase();
    let day = close_et.day();
    Some(format!("{}-up-or-down-on-{}-{}", asset_prefix, month, day))
}

fn h1_event_slug_candidates(symbol: &str, target_open_ts: u64) -> Vec<H1DiscoveryCandidate> {
    h1_event_slug_candidates_with_now(symbol, Utc::now(), target_open_ts)
}

fn h1_event_slug_candidates_with_now(
    symbol: &str,
    now_utc: chrono::DateTime<Utc>,
    target_open_ts: u64,
) -> Vec<H1DiscoveryCandidate> {
    h1_event_slug_candidates_with_policy(
        symbol,
        now_utc,
        target_open_ts,
        h1_discovery_allow_next_hour_fallback_enabled(),
    )
}

fn h1_event_slug_candidates_with_policy(
    symbol: &str,
    now_utc: chrono::DateTime<Utc>,
    target_open_ts: u64,
    allow_next_hour_fallback: bool,
) -> Vec<H1DiscoveryCandidate> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for target_slug in h1_target_slug_candidates_for_open_ts_for_symbol(symbol, target_open_ts) {
        if seen.insert(target_slug.clone()) {
            out.push(H1DiscoveryCandidate {
                slug: target_slug,
                open_ts: target_open_ts,
                source: "target",
            });
        }
    }

    if allow_next_hour_fallback {
        let now_et = now_utc.with_timezone(&New_York);
        let rounded_now_et = now_et
            .with_minute(0)
            .and_then(|dt| dt.with_second(0))
            .and_then(|dt| dt.with_nanosecond(0))
            .unwrap_or(now_et);
        let next_et_hour = rounded_now_et + chrono::Duration::hours(1);
        let fallback_open_ts = u64::try_from(next_et_hour.with_timezone(&Utc).timestamp())
            .ok()
            .unwrap_or(target_open_ts);
        for fallback_slug in h1_event_slug_candidates_from_et(symbol, next_et_hour) {
            if seen.insert(fallback_slug.clone()) {
                out.push(H1DiscoveryCandidate {
                    slug: fallback_slug,
                    open_ts: fallback_open_ts,
                    source: "next_hour_fallback",
                });
            }
        }
    }

    out
}

#[cfg(test)]
fn h1_bitcoin_event_slug_candidates_with_policy(
    now_utc: chrono::DateTime<Utc>,
    target_open_ts: u64,
    allow_next_hour_fallback: bool,
) -> Vec<H1DiscoveryCandidate> {
    h1_event_slug_candidates_with_policy("BTC", now_utc, target_open_ts, allow_next_hour_fallback)
}

fn h1_event_slug_candidates_from_et(
    symbol: &str,
    dt_et: chrono::DateTime<chrono_tz::Tz>,
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for include_year in [true, false] {
        if let Some(slug) = h1_event_slug_from_et(symbol, dt_et, include_year) {
            if seen.insert(slug.clone()) {
                out.push(slug);
            }
        }
    }
    out
}

fn h1_event_slug_from_et(
    symbol: &str,
    dt_et: chrono::DateTime<chrono_tz::Tz>,
    include_year: bool,
) -> Option<String> {
    let asset_prefix = h1_event_slug_asset_prefix(symbol)?;
    let month = dt_et.format("%B").to_string().to_ascii_lowercase();
    let day = dt_et.day();
    let year = dt_et.year();
    let hour24 = dt_et.hour();
    let (hour12, suffix) = match hour24 {
        0 => (12, "am"),
        1..=11 => (hour24, "am"),
        12 => (12, "pm"),
        _ => (hour24 - 12, "pm"),
    };
    if include_year {
        Some(format!(
            "{}-up-or-down-{}-{}-{}-{}{}-et",
            asset_prefix, month, day, year, hour12, suffix
        ))
    } else {
        Some(format!(
            "{}-up-or-down-{}-{}-{}{}-et",
            asset_prefix, month, day, hour12, suffix
        ))
    }
}

fn select_token_id_for_direction(
    market: &crate::models::Market,
    direction: Direction,
) -> Option<String> {
    let matches_outcome = |outcome_raw: &str| {
        let outcome = outcome_raw.trim().to_ascii_uppercase();
        match direction {
            Direction::Up => {
                outcome.contains("UP") || outcome == "YES" || outcome == "1" || outcome == "TRUE"
            }
            Direction::Down => {
                outcome.contains("DOWN") || outcome == "NO" || outcome == "0" || outcome == "FALSE"
            }
        }
    };

    if let Some(token_id) = market.tokens.as_ref().and_then(|tokens| {
        tokens
            .iter()
            .find(|token| matches_outcome(token.outcome.as_str()))
            .map(|token| token.token_id.clone())
    }) {
        return Some(token_id);
    }

    let ids = market
        .clob_token_ids
        .as_ref()
        .and_then(|v| serde_json::from_str::<Vec<String>>(v).ok())?;
    let outcomes = market
        .outcomes
        .as_ref()
        .and_then(|v| serde_json::from_str::<Vec<String>>(v).ok());

    if let Some(outcomes) = outcomes {
        if let Some(token_id) = outcomes
            .iter()
            .zip(ids.iter())
            .find_map(|(outcome, token_id)| {
                matches_outcome(outcome.as_str()).then(|| token_id.clone())
            })
        {
            return Some(token_id);
        }
    }

    // Some gamma payloads omit/reshape outcomes; keep deterministic binary fallback.
    if ids.len() >= 2 {
        return match direction {
            Direction::Up => Some(ids[0].clone()),
            Direction::Down => Some(ids[1].clone()),
        };
    }
    None
}

fn nth_best_bid_from_orderbook(
    orderbook: &polymarket_arbitrage_bot::models::OrderBook,
    bid_level_1based: usize,
) -> Option<f64> {
    if bid_level_1based == 0 {
        return None;
    }
    let mut bids = orderbook
        .bids
        .iter()
        .filter_map(|level| f64::try_from(level.price).ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect::<Vec<_>>();
    bids.sort_by(|a, b| b.total_cmp(a));
    bids.get(bid_level_1based.saturating_sub(1)).copied()
}

fn best_bid_ask_sizes_from_orderbook(
    orderbook: &polymarket_arbitrage_bot::models::OrderBook,
) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    let mut bids = orderbook
        .bids
        .iter()
        .filter_map(|level| {
            let price = f64::try_from(level.price).ok()?;
            let size = f64::try_from(level.size).ok()?;
            (price.is_finite() && size.is_finite() && price > 0.0 && size > 0.0)
                .then_some((price, size))
        })
        .collect::<Vec<_>>();
    bids.sort_by(|a, b| b.0.total_cmp(&a.0));
    let best_bid = bids.first().map(|(price, _)| *price);
    let best_bid_size = best_bid.map(|price| {
        bids.iter()
            .filter(|(level_price, _)| (*level_price - price).abs() <= 1e-9)
            .map(|(_, size)| *size)
            .sum::<f64>()
    });

    let mut asks = orderbook
        .asks
        .iter()
        .filter_map(|level| {
            let price = f64::try_from(level.price).ok()?;
            let size = f64::try_from(level.size).ok()?;
            (price.is_finite() && size.is_finite() && price > 0.0 && size > 0.0)
                .then_some((price, size))
        })
        .collect::<Vec<_>>();
    asks.sort_by(|a, b| a.0.total_cmp(&b.0));
    let best_ask = asks.first().map(|(price, _)| *price);
    let best_ask_size = best_ask.map(|price| {
        asks.iter()
            .filter(|(level_price, _)| (*level_price - price).abs() <= 1e-9)
            .map(|(_, size)| *size)
            .sum::<f64>()
    });

    (best_bid, best_ask, best_bid_size, best_ask_size)
}

fn shares_from_balance_decimal(balance: rust_decimal::Decimal) -> f64 {
    f64::try_from(balance / rust_decimal::Decimal::from(1_000_000u64))
        .unwrap_or(0.0)
        .max(0.0)
}

fn mm_unknown_order_status_terminal_bucket(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("match") || lower.contains("filled") {
        return Some("FILLED");
    }
    if lower.contains("cancel")
        || lower.contains("unmatch")
        || lower.contains("expire")
        || lower.contains("reject")
    {
        return Some("CANCELED");
    }
    if lower.contains("invalid")
        || lower.contains("unknown order")
        || lower.contains("not found")
        || lower.contains("does not exist")
    {
        return Some("STALE");
    }
    None
}

#[cfg(test)]
fn mm_order_status_is_terminal(
    status: &polymarket_client_sdk_v2::clob::types::OrderStatusType,
) -> bool {
    matches!(
        status,
        polymarket_client_sdk_v2::clob::types::OrderStatusType::Matched
            | polymarket_client_sdk_v2::clob::types::OrderStatusType::Canceled
            | polymarket_client_sdk_v2::clob::types::OrderStatusType::Unmatched
    ) || matches!(
        status,
        polymarket_client_sdk_v2::clob::types::OrderStatusType::Unknown(raw)
            if mm_unknown_order_status_terminal_bucket(raw.as_str()).is_some()
    )
}

fn mm_order_lookup_error_is_terminal(error_text: &str) -> bool {
    let lower = error_text.to_ascii_lowercase();
    lower.contains("404")
        || lower.contains("not found")
        || lower.contains("unknown order")
        || lower.contains("does not exist")
}

fn mm_pending_terminal_status(
    status: &polymarket_client_sdk_v2::clob::types::OrderStatusType,
) -> Option<&'static str> {
    match status {
        polymarket_client_sdk_v2::clob::types::OrderStatusType::Matched => Some("FILLED"),
        polymarket_client_sdk_v2::clob::types::OrderStatusType::Canceled
        | polymarket_client_sdk_v2::clob::types::OrderStatusType::Unmatched => Some("CANCELED"),
        polymarket_client_sdk_v2::clob::types::OrderStatusType::Unknown(raw) => {
            mm_unknown_order_status_terminal_bucket(raw.as_str())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::{Mutex, OnceLock};

    fn admin_env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn with_admin_env<F: FnOnce()>(updates: &[(&str, Option<&str>)], f: F) {
        let _guard = admin_env_lock().lock().expect("admin env lock poisoned");
        let mut previous: Vec<(&str, Option<String>)> = Vec::with_capacity(updates.len());
        for (name, value) in updates {
            previous.push((*name, std::env::var(name).ok()));
            unsafe {
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
        f();
        for (name, value) in previous {
            unsafe {
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    #[test]
    fn admin_api_defaults_are_hardened() {
        with_admin_env(
            &[
                ("EVPOLY_ADMIN_API_ENABLE", None),
                ("EVPOLY_ADMIN_API_BIND", None),
                ("EVPOLY_ADMIN_BIND", None),
                ("EVPOLY_ADMIN_API_TOKEN", None),
            ],
            || {
                assert!(!admin_api_enabled());
                assert_eq!(admin_api_bind(), "127.0.0.1:8787");
                assert!(admin_api_token().is_none());
            },
        );
    }

    #[test]
    fn admin_api_bind_prefers_modern_env_name() {
        with_admin_env(
            &[
                ("EVPOLY_ADMIN_API_BIND", Some("127.0.0.1:9787")),
                ("EVPOLY_ADMIN_BIND", Some("127.0.0.1:8787")),
            ],
            || {
                assert_eq!(admin_api_bind(), "127.0.0.1:9787");
            },
        );
    }

    #[test]
    fn mm_sport_depth_skip_alpha_is_hard_disabled() {
        with_admin_env(
            &[
                ("EVPOLY_MM_SPORT_DEPTH_SKIP_ALPHA_ENABLE", Some("true")),
                (
                    "EVPOLY_REMOTE_MM_SPORT_DEPTH_SKIP_ALPHA_URL",
                    Some("https://alpha.example/depth-skip"),
                ),
                (
                    "EVPOLY_REMOTE_MM_SPORT_DEPTH_SKIP_ALPHA_TOKEN",
                    Some("token"),
                ),
            ],
            || {
                assert!(!mm_sport_depth_skip_alpha_enabled());
            },
        );
    }

    #[test]
    fn symbol_ownership_bootstrap_filters_specials_to_evsnipe() {
        let raw = vec![
            "BTC".to_string(),
            "ETH".to_string(),
            "SOL".to_string(),
            "XRP".to_string(),
            "DOGE".to_string(),
            "BNB".to_string(),
            "HYPE".to_string(),
        ];
        assert_eq!(
            symbol_ownership::filter_symbols_for_strategy(STRATEGY_ID_PREMARKET_V1, &raw),
            vec!["BTC", "ETH", "SOL", "XRP"]
        );
        assert_eq!(
            symbol_ownership::filter_symbols_for_strategy(STRATEGY_ID_EVSNIPE_V1, &raw),
            vec!["BTC", "ETH", "SOL", "XRP", "DOGE", "BNB", "HYPE"]
        );
    }

    #[test]
    fn premarket_batch_continue_on_error_flag_parses() {
        unsafe { std::env::set_var("EVPOLY_PREMARKET_BATCH_CONTINUE_ON_ERROR", "true") };
        assert!(premarket_batch_continue_on_error());
        unsafe { std::env::remove_var("EVPOLY_PREMARKET_BATCH_CONTINUE_ON_ERROR") };
    }

    #[test]
    fn premarket_batch_chunk_scales_down_near_open() {
        assert_eq!(premarket_batch_chunk_for_seconds_to_open(24, 120), 24);
        assert_eq!(premarket_batch_chunk_for_seconds_to_open(24, 40), 8);
        assert_eq!(premarket_batch_chunk_for_seconds_to_open(24, 10), 4);
    }

    #[test]
    fn premarket_enqueue_mode_switches_to_trysend_very_late() {
        assert_eq!(
            premarket_enqueue_mode_for_seconds_to_open(PremarketEnqueueMode::Bounded, 120).as_str(),
            "bounded"
        );
        assert_eq!(
            premarket_enqueue_mode_for_seconds_to_open(PremarketEnqueueMode::Bounded, 10).as_str(),
            "try_send"
        );
    }

    #[test]
    fn premarket_enqueue_timeout_scales_down_near_open() {
        assert_eq!(premarket_enqueue_timeout_for_seconds_to_open(120, 120), 120);
        assert_eq!(premarket_enqueue_timeout_for_seconds_to_open(120, 40), 80);
        assert_eq!(premarket_enqueue_timeout_for_seconds_to_open(120, 10), 40);
    }

    #[test]
    fn premarket_side_budget_uses_base_and_timeframe_policy() {
        with_admin_env(&[("EVPOLY_PREMARKET_BASE_SIZE_USD", Some("200"))], || {
            assert!((premarket_side_budget_usd(Timeframe::M5) - 150.0).abs() < 1e-9);
            assert!((premarket_side_budget_usd(Timeframe::M15) - 200.0).abs() < 1e-9);
            assert!((premarket_side_budget_usd(Timeframe::H1) - 250.0).abs() < 1e-9);
            assert!((premarket_side_budget_usd(Timeframe::H4) - 250.0).abs() < 1e-9);
        });
    }

    #[test]
    fn premarket_side_budget_multiplier_handles_aliases() {
        let btc = premarket_side_budget_multiplier("BTC");
        let sol = premarket_side_budget_multiplier("SOL");
        let solana = premarket_side_budget_multiplier("SOLANA");
        let unknown = premarket_side_budget_multiplier("UNKNOWN");
        assert!(btc.is_finite() && btc >= 0.0);
        assert!(sol.is_finite() && sol >= 0.0);
        assert!((sol - solana).abs() < 1e-9);
        assert!((unknown - btc).abs() < 1e-9);
    }

    #[test]
    fn premarket_side_budget_scales_by_asset_multiplier() {
        with_admin_env(&[("EVPOLY_PREMARKET_BASE_SIZE_USD", None)], || {
            let base = premarket_side_budget_usd(Timeframe::M5);
            let eth_multiplier = premarket_side_budget_multiplier("ETH");
            let eth_budget = premarket_side_budget_usd_for_asset(Timeframe::M5, "ETH");
            assert!((eth_multiplier - 0.8).abs() < 1e-9);
            assert!((eth_budget - (base * eth_multiplier)).abs() < 1e-9);
        });
    }

    #[test]
    fn premarket_submit_cap_is_hardcoded_to_48() {
        assert_eq!(premarket_submit_cap_per_token(), 48);
    }

    #[test]
    fn premarket_enabled_assets_respects_asset_flags() {
        let btc_only = premarket_enabled_assets(false, false, false);
        assert_eq!(btc_only.len(), 1);
        assert_eq!(btc_only[0].asset_symbol, "BTC");

        let all = premarket_enabled_assets(true, true, true);
        let symbols = all
            .iter()
            .map(|asset| asset.asset_symbol)
            .collect::<Vec<_>>();
        assert_eq!(symbols, vec!["BTC", "ETH", "SOL", "XRP"]);
    }

    #[test]
    fn premarket_fixed_ladder_shape_matches_plan() {
        with_admin_env(
            &[
                (PREMARKET_LADDER_MODE_ENV_KEY_SHARED, None),
                (PREMARKET_LADDER_MODE_ENV_KEY_5M, None),
                (PREMARKET_LADDER_MODE_ENV_KEY_NON_M5, None),
                (PREMARKET_LADDER_MODE_ENV_KEY_NON_M5_LEGACY, None),
                (PREMARKET_SAFE_BIAS_PCT_ENV_KEY, None),
                (PREMARKET_AGGRESSIVE_BIAS_PCT_ENV_KEY, None),
            ],
            || {
                let prices_m5 = premarket_fixed_ladder_prices(Timeframe::M5);
                let prices_non_m5 = premarket_fixed_ladder_prices(Timeframe::M15);
                let weights = premarket_fixed_ladder_weights();
                assert_eq!(prices_m5, vec![0.31, 0.26, 0.22, 0.16, 0.09, 0.03]);
                assert_eq!(prices_non_m5, vec![0.40, 0.30, 0.24, 0.18, 0.12, 0.06]);
                assert_eq!(weights.len(), 6);
                let sum_weights: f64 = weights.iter().sum();
                assert!((sum_weights - 1.0).abs() < 1e-9);
                assert!((weights[0] - 0.23).abs() < 1e-9);
                assert!((weights[5] - 0.11).abs() < 1e-9);
            },
        );
    }

    #[test]
    fn premarket_fixed_rungs_respect_order_floor() {
        let floor = PremarketOrderFloor {
            min_notional_usd: 12.0,
            min_size_shares: 0.0,
        };
        let sized = build_premarket_fixed_rungs(Timeframe::M15, 200.0, floor);
        assert_eq!(sized.len(), 6);
        for rung in sized {
            assert!(rung.size_usd >= floor.required_notional_usd(rung.price));
        }
    }

    #[test]
    fn premarket_fixed_rungs_use_flat_five_floor_even_when_first_rung_targets_two_dollars() {
        with_admin_env(
            &[
                (PREMARKET_LADDER_MODE_ENV_KEY_SHARED, None),
                (PREMARKET_LADDER_MODE_ENV_KEY_5M, None),
                (PREMARKET_LADDER_MODE_ENV_KEY_NON_M5, None),
                (PREMARKET_LADDER_MODE_ENV_KEY_NON_M5_LEGACY, None),
                (PREMARKET_SAFE_BIAS_PCT_ENV_KEY, None),
                (PREMARKET_AGGRESSIVE_BIAS_PCT_ENV_KEY, None),
                ("EVPOLY_PREMARKET_FIXED_LADDER_PRICES", None),
                ("EVPOLY_PREMARKET_FIXED_LADDER_WEIGHTS", None),
            ],
            || {
                let target_size_usd = 2.0 / 0.23;
                let sized = build_premarket_fixed_rungs(
                    Timeframe::M15,
                    target_size_usd,
                    PremarketOrderFloor::premarket_flat_five(),
                );
                assert_eq!(sized.len(), 6);
                assert!((sized[0].price - 0.40).abs() < 1e-9);
                assert!((sized[0].size_usd - 5.0).abs() < 1e-9);
                assert!(sized.iter().all(|rung| rung.size_usd >= 5.0));
            },
        );
    }

    #[test]
    fn premarket_ladder_modes_use_default_biases() {
        with_admin_env(
            &[
                (PREMARKET_LADDER_MODE_ENV_KEY_SHARED, None),
                (PREMARKET_LADDER_MODE_ENV_KEY_5M, Some("aggressive")),
                (PREMARKET_LADDER_MODE_ENV_KEY_NON_M5, Some("safe")),
                (PREMARKET_LADDER_MODE_ENV_KEY_NON_M5_LEGACY, None),
                (PREMARKET_SAFE_BIAS_PCT_ENV_KEY, None),
                (PREMARKET_AGGRESSIVE_BIAS_PCT_ENV_KEY, None),
                (
                    "EVPOLY_PREMARKET_FIXED_LADDER_PRICES",
                    Some("0.99,0.99,0.99,0.99,0.99,0.99"),
                ),
                ("EVPOLY_PREMARKET_FIXED_LADDER_WEIGHTS", Some("1,0,0,0,0,0")),
            ],
            || {
                assert_eq!(
                    premarket_fixed_ladder_prices(Timeframe::M5),
                    vec![0.35, 0.29, 0.25, 0.18, 0.10, 0.04]
                );
                assert_eq!(
                    premarket_fixed_ladder_prices(Timeframe::M15),
                    vec![0.36, 0.27, 0.22, 0.17, 0.11, 0.06]
                );
                assert_eq!(
                    premarket_fixed_ladder_weights(),
                    &[0.23, 0.23, 0.17, 0.14, 0.12, 0.11]
                );
            },
        );
    }

    #[test]
    fn premarket_ladder_modes_use_custom_biases() {
        with_admin_env(
            &[
                (PREMARKET_LADDER_MODE_ENV_KEY_SHARED, None),
                (PREMARKET_LADDER_MODE_ENV_KEY_5M, Some("aggressive")),
                (PREMARKET_LADDER_MODE_ENV_KEY_NON_M5, Some("safe")),
                (PREMARKET_LADDER_MODE_ENV_KEY_NON_M5_LEGACY, None),
                (PREMARKET_SAFE_BIAS_PCT_ENV_KEY, Some("-15")),
                (PREMARKET_AGGRESSIVE_BIAS_PCT_ENV_KEY, Some("30")),
            ],
            || {
                assert_eq!(
                    premarket_fixed_ladder_prices(Timeframe::M5),
                    vec![0.41, 0.34, 0.29, 0.21, 0.12, 0.04]
                );
                assert_eq!(
                    premarket_fixed_ladder_prices(Timeframe::M15),
                    vec![0.34, 0.26, 0.21, 0.16, 0.11, 0.06]
                );
            },
        );
    }

    #[test]
    fn premarket_ladder_modes_accept_legacy_non_m5_key() {
        with_admin_env(
            &[
                (PREMARKET_LADDER_MODE_ENV_KEY_SHARED, None),
                (PREMARKET_LADDER_MODE_ENV_KEY_5M, None),
                (PREMARKET_LADDER_MODE_ENV_KEY_NON_M5, None),
                (PREMARKET_LADDER_MODE_ENV_KEY_NON_M5_LEGACY, Some("safe")),
                (PREMARKET_SAFE_BIAS_PCT_ENV_KEY, None),
            ],
            || {
                assert_eq!(
                    premarket_fixed_ladder_prices(Timeframe::M15),
                    vec![0.36, 0.27, 0.22, 0.17, 0.11, 0.06]
                );
            },
        );
    }

    #[test]
    fn premarket_cancel_stages_match_timeframe_policy() {
        let m5 = premarket_cancel_stages_for_timeframe(Timeframe::M5);
        let m15 = premarket_cancel_stages_for_timeframe(Timeframe::M15);
        let h1 = premarket_cancel_stages_for_timeframe(Timeframe::H1);
        let h4 = premarket_cancel_stages_for_timeframe(Timeframe::H4);

        assert_eq!(m5[0].offset_seconds, -15);
        assert_eq!(m5[1].offset_seconds, -5);
        assert_eq!(m5[2].offset_seconds, 20);

        assert_eq!(m15[2].offset_seconds, 40);
        assert_eq!(h1[2].offset_seconds, 60);
        assert_eq!(h4[2].offset_seconds, 180);
    }

    #[test]
    fn mm_sport_prestart_window_is_exact_8_hours_before_start() {
        let game_start_ts_ms = 2_000_000_000_000_i64;
        let inventory_exit_start_sec = 8 * 60 * 60;
        assert!(!mm_sport_prestart_exit_mode(
            game_start_ts_ms - (inventory_exit_start_sec * 1_000) as i64 - 1,
            game_start_ts_ms,
            inventory_exit_start_sec
        ));
        assert!(mm_sport_prestart_exit_mode(
            game_start_ts_ms - (inventory_exit_start_sec * 1_000) as i64,
            game_start_ts_ms,
            inventory_exit_start_sec
        ));
        assert!(mm_sport_prestart_exit_mode(
            game_start_ts_ms - 1,
            game_start_ts_ms,
            inventory_exit_start_sec
        ));
        assert!(!mm_sport_prestart_exit_mode(
            game_start_ts_ms,
            game_start_ts_ms,
            inventory_exit_start_sec
        ));
    }

    #[test]
    fn mm_sport_force_exit_window_is_exact_30_minutes_before_start() {
        let game_start_ts_ms = 2_000_000_000_000_i64;
        assert!(!mm_sport_force_exit_mode(
            game_start_ts_ms - MM_SPORT_FORCE_EXIT_WINDOW_MS - 1,
            game_start_ts_ms
        ));
        assert!(mm_sport_force_exit_mode(
            game_start_ts_ms - MM_SPORT_FORCE_EXIT_WINDOW_MS,
            game_start_ts_ms
        ));
        assert!(mm_sport_force_exit_mode(
            game_start_ts_ms - 1,
            game_start_ts_ms
        ));
        assert!(!mm_sport_force_exit_mode(
            game_start_ts_ms,
            game_start_ts_ms
        ));
    }

    #[test]
    fn mm_sport_nonsport_end_entry_halt_uses_separate_end_window() {
        let end_ts_ms = 2_000_000_000_000_i64;
        let window_sec = 48 * 60 * 60;
        assert!(!mm_sport_nonsport_end_entry_halt(
            end_ts_ms - (window_sec * 1_000) as i64 - 1,
            end_ts_ms,
            window_sec
        ));
        assert!(mm_sport_nonsport_end_entry_halt(
            end_ts_ms - (window_sec * 1_000) as i64,
            end_ts_ms,
            window_sec
        ));
        assert!(mm_sport_nonsport_end_entry_halt(
            end_ts_ms, end_ts_ms, window_sec
        ));
        assert!(!mm_sport_nonsport_end_entry_halt(end_ts_ms, 0, window_sec));
        assert!(!mm_sport_nonsport_end_entry_halt(end_ts_ms, end_ts_ms, 0));
    }

    #[test]
    fn mm_sport_nonsport_entry_schedule_uses_utc_window() {
        with_admin_env(
            &[
                (
                    "EVPOLY_MM_SPORT_NONSPORT_ENTRY_SCHEDULE_ENABLE",
                    Some("true"),
                ),
                (
                    "EVPOLY_MM_SPORT_NONSPORT_ENTRY_SCHEDULE_DAYS_UTC",
                    Some("mon,tue,wed,thu,fri"),
                ),
                (
                    "EVPOLY_MM_SPORT_NONSPORT_ENTRY_SCHEDULE_START_MINUTE_UTC",
                    Some("780"),
                ),
                (
                    "EVPOLY_MM_SPORT_NONSPORT_ENTRY_SCHEDULE_END_MINUTE_UTC",
                    Some("240"),
                ),
            ],
            || {
                let cfg = mm::MmSportConfig::from_env();
                let utc_ms = |year, month, day, hour, minute| {
                    Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
                        .single()
                        .unwrap()
                        .timestamp_millis()
                };

                assert!(mm_sport_nonsport_entry_schedule_allows_now(
                    utc_ms(2026, 5, 11, 14, 0),
                    &cfg
                ));
                assert!(!mm_sport_nonsport_entry_schedule_allows_now(
                    utc_ms(2026, 5, 11, 12, 59),
                    &cfg
                ));
                assert!(mm_sport_nonsport_entry_schedule_allows_now(
                    utc_ms(2026, 5, 12, 3, 59),
                    &cfg
                ));
                assert!(mm_sport_nonsport_entry_schedule_allows_now(
                    utc_ms(2026, 5, 16, 3, 59),
                    &cfg
                ));
                assert!(!mm_sport_nonsport_entry_schedule_allows_now(
                    utc_ms(2026, 5, 16, 4, 0),
                    &cfg
                ));
                assert!(!mm_sport_nonsport_entry_schedule_allows_now(
                    utc_ms(2026, 5, 17, 14, 0),
                    &cfg
                ));
            },
        );
    }

    #[test]
    fn mm_sport_nonsport_entry_schedule_disabled_allows_any_time() {
        with_admin_env(
            &[(
                "EVPOLY_MM_SPORT_NONSPORT_ENTRY_SCHEDULE_ENABLE",
                Some("false"),
            )],
            || {
                let cfg = mm::MmSportConfig::from_env();
                let now_ms = Utc
                    .with_ymd_and_hms(2026, 5, 17, 14, 0, 0)
                    .single()
                    .unwrap()
                    .timestamp_millis();
                assert!(mm_sport_nonsport_entry_schedule_allows_now(now_ms, &cfg));
            },
        );
    }

    #[test]
    fn mm_sport_sport_entry_schedule_uses_utc_window() {
        with_admin_env(
            &[
                ("EVPOLY_MM_SPORT_SPORT_ENTRY_SCHEDULE_ENABLE", Some("true")),
                (
                    "EVPOLY_MM_SPORT_SPORT_ENTRY_SCHEDULE_DAYS_UTC",
                    Some("mon,tue,wed,thu,fri"),
                ),
                (
                    "EVPOLY_MM_SPORT_SPORT_ENTRY_SCHEDULE_START_MINUTE_UTC",
                    Some("780"),
                ),
                (
                    "EVPOLY_MM_SPORT_SPORT_ENTRY_SCHEDULE_END_MINUTE_UTC",
                    Some("240"),
                ),
            ],
            || {
                let cfg = mm::MmSportConfig::from_env();
                let utc_ms = |year, month, day, hour, minute| {
                    Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
                        .single()
                        .unwrap()
                        .timestamp_millis()
                };

                assert!(mm_sport_sport_entry_schedule_allows_now(
                    utc_ms(2026, 5, 11, 14, 0),
                    &cfg
                ));
                assert!(!mm_sport_sport_entry_schedule_allows_now(
                    utc_ms(2026, 5, 11, 12, 59),
                    &cfg
                ));
                assert!(mm_sport_sport_entry_schedule_allows_now(
                    utc_ms(2026, 5, 16, 3, 59),
                    &cfg
                ));
                assert!(!mm_sport_sport_entry_schedule_allows_now(
                    utc_ms(2026, 5, 17, 14, 0),
                    &cfg
                ));
            },
        );
    }

    #[test]
    fn mm_sport_inventory_exit_price_floor_raises_underwater_exit_plan() {
        let mut plan = MmSportExitOrderPlan {
            submit_exit_price: 0.38,
            submit_post_only: false,
            force_exit_mode: true,
            aggressive_mode: false,
            target_level: 2,
        };
        let adjustment =
            mm_sport_apply_inventory_exit_price_floor(&mut plan, Some(0.55), 10.0, 0.01);
        assert_eq!(adjustment, Some((0.38, 0.45)));
        assert!((plan.submit_exit_price - 0.45).abs() < 1e-9);
        assert!(!plan.submit_post_only);
    }

    #[test]
    fn mm_sport_effective_exit_shares_clamps_to_live_balance_and_floors() {
        let (effective, reconciled) = mm_sport_effective_exit_shares(1_192.74, Some(1_159.089_212));
        assert!((effective - 1_159.08).abs() < 1e-9);
        assert!((reconciled - 33.66).abs() < 1e-9);
    }

    #[test]
    fn mm_sport_effective_exit_shares_keeps_db_inventory_without_live_balance() {
        let (effective, reconciled) = mm_sport_effective_exit_shares(250.25, None);
        assert!((effective - 250.25).abs() < 1e-9);
        assert!(reconciled.abs() < 1e-9);
    }

    #[test]
    fn mm_sport_market_mode_flags_normal_matches_existing_behavior() {
        let game_start_ts_ms = 2_000_000_000_000_i64;
        let outside_prestart_ts_ms = game_start_ts_ms - ((8 * 60 * 60 * 1_000) + 1);

        let fill_paused_inventory = mm_sport_market_mode_flags(
            mm::MmSportExitMode::Normal,
            outside_prestart_ts_ms,
            game_start_ts_ms,
            8 * 60 * 60,
            true,
            true,
        );
        assert_eq!(
            fill_paused_inventory,
            MmSportMarketModeFlags {
                prestart_quote_halt: false,
                inventory_exit_mode: false,
                hold_mode: false,
            }
        );

        let inventory_ready = mm_sport_market_mode_flags(
            mm::MmSportExitMode::Normal,
            outside_prestart_ts_ms,
            game_start_ts_ms,
            8 * 60 * 60,
            true,
            false,
        );
        assert_eq!(
            inventory_ready,
            MmSportMarketModeFlags {
                prestart_quote_halt: false,
                inventory_exit_mode: true,
                hold_mode: false,
            }
        );

        let prestart = mm_sport_market_mode_flags(
            mm::MmSportExitMode::Normal,
            game_start_ts_ms - (8 * 60 * 60 * 1_000),
            game_start_ts_ms,
            8 * 60 * 60,
            false,
            true,
        );
        assert_eq!(
            prestart,
            MmSportMarketModeFlags {
                prestart_quote_halt: true,
                inventory_exit_mode: true,
                hold_mode: false,
            }
        );
    }

    #[test]
    fn mm_sport_market_mode_flags_aggressive_exits_with_inventory_during_fill_pause() {
        let game_start_ts_ms = 2_000_000_000_000_i64;
        let outside_prestart_ts_ms = game_start_ts_ms - ((8 * 60 * 60 * 1_000) + 1);
        let flags = mm_sport_market_mode_flags(
            mm::MmSportExitMode::Aggressive,
            outside_prestart_ts_ms,
            game_start_ts_ms,
            8 * 60 * 60,
            true,
            true,
        );
        assert_eq!(
            flags,
            MmSportMarketModeFlags {
                prestart_quote_halt: false,
                inventory_exit_mode: true,
                hold_mode: false,
            }
        );
    }

    #[test]
    fn mm_sport_market_mode_flags_no_exit_holds_at_t60() {
        let game_start_ts_ms = 2_000_000_000_000_i64;
        let outside_prestart_ts_ms = game_start_ts_ms - ((8 * 60 * 60 * 1_000) + 1);

        let before_hold = mm_sport_market_mode_flags(
            mm::MmSportExitMode::NoExit,
            outside_prestart_ts_ms,
            game_start_ts_ms,
            8 * 60 * 60,
            true,
            false,
        );
        assert_eq!(
            before_hold,
            MmSportMarketModeFlags {
                prestart_quote_halt: false,
                inventory_exit_mode: false,
                hold_mode: false,
            }
        );

        let hold = mm_sport_market_mode_flags(
            mm::MmSportExitMode::NoExit,
            game_start_ts_ms - (8 * 60 * 60 * 1_000),
            game_start_ts_ms,
            8 * 60 * 60,
            true,
            false,
        );
        assert_eq!(
            hold,
            MmSportMarketModeFlags {
                prestart_quote_halt: true,
                inventory_exit_mode: false,
                hold_mode: true,
            }
        );
    }

    fn mm_sport_test_market(
        condition: &str,
        reward_rate_per_day: f64,
        game_start_ts_ms: i64,
    ) -> MmSportMarket {
        MmSportMarket {
            condition_id: condition.to_string(),
            market_slug: format!("sports/test/{}", condition),
            is_sports_market: true,
            polymarket_sports_game_id: None,
            polymarket_sports_event_slug: None,
            polymarket_sports_event_state: None,
            reward_rate_per_day,
            reward_min_size_shares: 1.0,
            reward_max_spread: 0.03,
            minimum_tick_size: 0.01,
            minimum_order_size_usd: 1.0,
            game_start_ts_ms,
            market_end_ts_ms: 0,
            period_timestamp: u64::try_from((game_start_ts_ms / 1_000).max(0)).unwrap_or(0),
            up_token_id: format!("{}_up", condition),
            down_token_id: format!("{}_down", condition),
        }
    }

    fn mm_sport_test_pending_row(condition: &str, token: &str) -> PendingOrderRecord {
        PendingOrderRecord {
            order_id: format!("order-{}", condition),
            trade_key: format!("trade-{}", condition),
            token_id: token.to_string(),
            condition_id: Some(condition.to_string()),
            timeframe: "1h".to_string(),
            strategy_id: STRATEGY_ID_MM_SPORT_V1.to_string(),
            asset_symbol: Some("TEST".to_string()),
            entry_mode: "MmSport".to_string(),
            period_timestamp: 0,
            price: 0.55,
            size_usd: 100.0,
            side: "BUY".to_string(),
            status: "OPEN".to_string(),
        }
    }

    #[test]
    fn mm_sport_live_guard_prune_helpers_clear_market_and_hot_state() {
        let now_ms = 2_000_000_000_000_i64;
        let mut discovered_markets = vec![
            mm_sport_test_market("cond-live", 900.0, now_ms + 86_400_000),
            mm_sport_test_market("cond-fresh", 800.0, now_ms + 86_400_000),
        ];
        let mut ratio_pause =
            std::collections::HashMap::from([("COND-LIVE".to_string(), now_ms + 60_000)]);
        let mut ratio_blocked = std::collections::HashSet::from(["cond-live".to_string()]);
        let mut quote_holds =
            std::collections::HashMap::from([("cond-live:token:BUY".to_string(), now_ms + 60_000)]);

        assert_eq!(
            mm_sport_remove_condition_from_markets(&mut discovered_markets, "cond-live"),
            1
        );
        assert_eq!(
            discovered_markets
                .iter()
                .map(|market| market.condition_id.as_str())
                .collect::<Vec<_>>(),
            vec!["cond-fresh"]
        );
        assert_eq!(
            mm_sport_remove_condition_map(&mut ratio_pause, "cond-live"),
            1
        );
        assert_eq!(
            mm_sport_remove_condition_set(&mut ratio_blocked, "COND-LIVE"),
            1
        );
        assert_eq!(
            mm_sport_remove_token_side_map(&mut quote_holds, "cond-live"),
            1
        );
        assert!(ratio_pause.is_empty());
        assert!(ratio_blocked.is_empty());
        assert!(quote_holds.is_empty());
    }

    #[test]
    fn mm_sport_live_guard_pruned_conditions_filter_discovery_until_ttl() {
        let now_ms = 2_000_000_000_000_i64;
        let mut pruned_until = std::collections::HashMap::from([(
            "cond-live".to_string(),
            now_ms + MM_SPORT_LIVE_GUARD_PRUNE_TTL_MS,
        )]);
        let markets = vec![
            mm_sport_test_market("cond-live", 900.0, now_ms + 86_400_000),
            mm_sport_test_market("cond-fresh", 800.0, now_ms + 86_400_000),
        ];

        let (filtered, removed) =
            mm_sport_filter_recently_pruned_markets(markets, &mut pruned_until, now_ms);

        assert_eq!(removed, 1);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].condition_id, "cond-fresh");
    }

    #[test]
    fn mm_sport_live_guard_prune_forced_discovery_is_delta_debounced() {
        let now_ms = 2_000_000_000_000_i64;
        let mut last_forced = 0_i64;
        let last_full_discovery = now_ms - 1_000;
        let mut last_delta_discovery = now_ms - 1_000;
        let mut next_attempt = now_ms + 3_600_000;

        assert!(mm_sport_schedule_discovery_after_live_guard_prune(
            now_ms,
            &mut last_forced,
            &mut last_delta_discovery,
            &mut next_attempt
        ));
        assert_eq!(last_full_discovery, now_ms - 1_000);
        assert_eq!(last_delta_discovery, 0);
        assert_eq!(
            next_attempt,
            now_ms + MM_SPORT_LIVE_GUARD_PRUNE_DISCOVERY_DELAY_MS
        );

        assert!(!mm_sport_schedule_discovery_after_live_guard_prune(
            now_ms + 1_000,
            &mut last_forced,
            &mut last_delta_discovery,
            &mut next_attempt
        ));
    }

    #[test]
    fn mm_sport_delta_merge_keeps_cached_markets_and_updates_better_rewards() {
        let now_ms = 2_000_000_000_000_i64;
        let existing = vec![
            mm_sport_test_market("cond-a", 100.0, now_ms + 86_400_000),
            mm_sport_test_market("cond-b", 300.0, now_ms + 86_400_000),
        ];
        let updates = vec![
            mm_sport_test_market("cond-a", 200.0, now_ms + 86_400_000),
            mm_sport_test_market("cond-c", 150.0, now_ms + 86_400_000),
        ];
        let pruned = std::collections::HashSet::from(["cond-b".to_string()]);

        let merged = mm_sport_merge_market_cache(existing.as_slice(), updates, 2, &pruned);

        assert_eq!(
            merged
                .iter()
                .map(|market| (market.condition_id.as_str(), market.reward_rate_per_day))
                .collect::<Vec<_>>(),
            vec![("cond-a", 200.0), ("cond-c", 150.0)]
        );
    }

    #[test]
    fn mm_sport_delta_merge_prefers_current_snapshot_when_reward_falls() {
        let now_ms = 2_000_000_000_000_i64;
        let existing = vec![
            mm_sport_test_market("cond-a", 300.0, now_ms + 86_400_000),
            mm_sport_test_market("cond-b", 200.0, now_ms + 86_400_000),
        ];
        let updates = vec![mm_sport_test_market("cond-a", 100.0, now_ms + 43_200_000)];
        let pruned = std::collections::HashSet::new();

        let merged = mm_sport_merge_market_cache(existing.as_slice(), updates, 0, &pruned);
        let updated = merged
            .iter()
            .find(|market| market.condition_id == "cond-a")
            .unwrap();

        assert_eq!(updated.reward_rate_per_day, 100.0);
        assert_eq!(updated.game_start_ts_ms, now_ms + 43_200_000);
        assert!(merged.iter().any(|market| market.condition_id == "cond-b"));
    }

    #[test]
    fn mm_sport_degraded_discovery_requires_smaller_result_and_fetch_issue() {
        let mut report = MmSportDiscoveryReport {
            rewards_fallback_used: true,
            ..Default::default()
        };

        assert!(mm_sport_discovery_result_looks_degraded(&report, 100, 200));
        assert!(mm_sport_discovery_result_looks_degraded(&report, 160, 200));
        assert!(!mm_sport_discovery_result_looks_degraded(&report, 200, 200));

        report.rewards_fallback_used = false;
        assert!(!mm_sport_discovery_result_looks_degraded(&report, 100, 200));

        report.clob_detail_error = 1;
        assert!(mm_sport_discovery_result_looks_degraded(&report, 100, 200));

        report.clob_detail_error = 0;
        report.rewards_api_partial_due_to_error = true;
        assert!(mm_sport_discovery_result_looks_degraded(&report, 199, 200));
    }

    #[test]
    fn mm_sport_snapshot_write_allowed_only_for_healthy_primary_discovery() {
        let now_ms = 2_000_000_000_000_i64;
        let markets = (0..MM_SPORT_DISCOVERY_SNAPSHOT_MIN_SPORTS)
            .map(|idx| {
                mm_sport_test_market(format!("cond-{idx}").as_str(), 300.0, now_ms + 86_400_000)
            })
            .collect::<Vec<_>>();
        let mut report = MmSportDiscoveryReport {
            rewards_source: "polymarket_api".to_string(),
            rewards_rows: 800,
            selected_sports: markets.len(),
            ..Default::default()
        };

        assert!(mm_sport_discovery_snapshot_write_allowed(
            &report,
            markets.as_slice()
        ));

        report.rewards_fallback_used = true;
        assert!(!mm_sport_discovery_snapshot_write_allowed(
            &report,
            markets.as_slice()
        ));

        report.rewards_fallback_used = false;
        report.skipped_low_reward_rate = 1;
        assert!(mm_sport_discovery_snapshot_write_allowed(
            &report,
            markets.as_slice()
        ));
    }

    #[test]
    fn mm_sport_snapshot_round_trip_rejects_stale_or_too_small_snapshot() {
        let now_ms = 2_000_000_000_000_i64;
        let cfg = mm::MmSportConfig::default();
        let mut path = std::env::temp_dir();
        path.push(format!(
            "evpoly-mm-sport-snapshot-test-{}.json",
            std::process::id()
        ));
        let markets = (0..MM_SPORT_DISCOVERY_SNAPSHOT_MIN_SPORTS)
            .map(|idx| {
                mm_sport_test_market(format!("cond-{idx}").as_str(), 300.0, now_ms + 86_400_000)
            })
            .collect::<Vec<_>>();
        let report = MmSportDiscoveryReport {
            rewards_source: "polymarket_api".to_string(),
            rewards_rows: 800,
            selected_sports: markets.len(),
            ..Default::default()
        };

        mm_sport_write_discovery_snapshot(
            path.as_path(),
            &cfg,
            markets.as_slice(),
            &report,
            now_ms,
        )
        .expect("write snapshot");
        let loaded = mm_sport_load_discovery_snapshot(path.as_path(), &cfg, now_ms + 1_000)
            .expect("load snapshot");
        assert_eq!(loaded.len(), markets.len());

        let mut wrong_config_snapshot: MmSportDiscoverySnapshot =
            serde_json::from_str(std::fs::read_to_string(path.as_path()).unwrap().as_str())
                .expect("parse snapshot");
        wrong_config_snapshot.config_fingerprint = "other-config".to_string();
        std::fs::write(
            path.as_path(),
            serde_json::to_vec(&wrong_config_snapshot).expect("serialize snapshot"),
        )
        .expect("write wrong config snapshot");
        assert!(mm_sport_load_discovery_snapshot(path.as_path(), &cfg, now_ms + 1_000).is_err());

        mm_sport_write_discovery_snapshot(
            path.as_path(),
            &cfg,
            markets.as_slice(),
            &report,
            now_ms,
        )
        .expect("rewrite snapshot");
        assert!(mm_sport_load_discovery_snapshot(
            path.as_path(),
            &cfg,
            now_ms + MM_SPORT_DISCOVERY_SNAPSHOT_MAX_AGE_MS + 1
        )
        .is_err());

        let small_snapshot = MmSportDiscoverySnapshot {
            version: MM_SPORT_DISCOVERY_SNAPSHOT_VERSION,
            created_at_ms: now_ms,
            config_fingerprint: mm_sport_discovery_snapshot_config_fingerprint(&cfg),
            selected_sports: 1,
            rewards_rows: 800,
            market_count: 1,
            markets: vec![mm_sport_market_snapshot_from_market(&markets[0])],
        };
        std::fs::write(
            path.as_path(),
            serde_json::to_vec(&small_snapshot).expect("serialize snapshot"),
        )
        .expect("write small snapshot");
        assert!(mm_sport_load_discovery_snapshot(path.as_path(), &cfg, now_ms + 1_000).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn mm_sport_next_discovery_attempt_preserves_due_full_refresh() {
        let now_ms = 2_000_000_000_000_i64;
        let full_interval_ms = 3_600_000_i64;
        let delta_interval_ms = 600_000_i64;

        assert_eq!(
            mm_sport_next_discovery_attempt_after_success(
                now_ms,
                now_ms.saturating_sub(3_540_000),
                full_interval_ms,
                delta_interval_ms
            ),
            now_ms + 60_000
        );
        assert_eq!(
            mm_sport_next_discovery_attempt_after_success(
                now_ms,
                now_ms,
                full_interval_ms,
                delta_interval_ms
            ),
            now_ms + delta_interval_ms
        );
    }

    #[test]
    fn mm_sport_live_guard_prunes_only_without_inventory_or_sell_exposure() {
        assert!(mm_sport_live_guard_should_prune_market(false, false));
        assert!(!mm_sport_live_guard_should_prune_market(true, false));
        assert!(!mm_sport_live_guard_should_prune_market(false, true));
        assert!(!mm_sport_live_guard_should_prune_market(true, true));
    }

    #[test]
    fn mm_sport_active_scope_keeps_hot_state_and_caps_fresh_candidates() {
        let now_ms = 2_000_000_000_000_i64;
        let discovered_markets = vec![
            mm_sport_test_market("cond-a", 900.0, now_ms + 86_400_000),
            mm_sport_test_market("cond-b", 800.0, now_ms + 86_400_000),
            mm_sport_test_market("cond-c", 700.0, now_ms + 86_400_000),
            mm_sport_test_market("cond-d", 600.0, now_ms + 86_400_000),
            mm_sport_test_market("cond-e", 500.0, now_ms + 86_400_000),
            mm_sport_test_market("cond-f", 400.0, now_ms + 86_400_000),
        ];
        let mut fallback_exit = std::collections::HashMap::new();
        fallback_exit.insert(
            "cond-z".to_string(),
            mm_sport_test_market("cond-z", 1.0, now_ms + 3_600_000),
        );
        let mut open_orders = std::collections::HashMap::new();
        open_orders.insert(
            "cond-f".to_string(),
            vec![mm_sport_test_pending_row("cond-f", "cond-f_up")],
        );
        let inventory_conditions =
            std::collections::HashSet::from(["cond-e".to_string(), "cond-z".to_string()]);
        let entry_pause =
            std::collections::HashMap::from([("cond-d".to_string(), now_ms + 60_000)]);
        let bust_pause = std::collections::HashMap::new();
        let ratio_pause = std::collections::HashMap::new();
        let quote_expiry =
            std::collections::HashMap::from([("cond-c".to_string(), (now_ms + 60_000, 300))]);
        let no_exit_side_pause = std::collections::HashMap::new();

        let active = mm_sport_build_active_markets(
            discovered_markets.as_slice(),
            &fallback_exit,
            &open_orders,
            &inventory_conditions,
            &entry_pause,
            &bust_pause,
            &ratio_pause,
            &quote_expiry,
            &no_exit_side_pause,
            now_ms,
            28_800,
            2,
            0,
        );

        let conditions = active
            .iter()
            .map(|market| market.condition_id.as_str())
            .collect::<std::collections::HashSet<_>>();
        assert!(conditions.contains("cond-a"));
        assert!(conditions.contains("cond-b"));
        assert!(conditions.contains("cond-d"));
        assert!(conditions.contains("cond-e"));
        assert!(conditions.contains("cond-f"));
        assert!(conditions.contains("cond-z"));
        assert!(conditions.contains("cond-d") && conditions.contains("cond-e"));
        assert!(conditions.contains("cond-c"));
    }

    #[test]
    fn mm_sport_scan_selection_keeps_hot_and_rotates_fresh_candidates() {
        let active = vec![
            mm_sport_test_market("hot-open", 1000.0, 2_000_000_086_400_i64),
            mm_sport_test_market("fresh-a", 900.0, 2_000_000_086_400_i64),
            mm_sport_test_market("fresh-b", 800.0, 2_000_000_086_400_i64),
            mm_sport_test_market("fresh-c", 700.0, 2_000_000_086_400_i64),
        ];
        let hot = std::collections::HashSet::from(["hot-open".to_string()]);
        let mut cursor = 0usize;

        let first = mm_sport_select_markets_for_scan(active.as_slice(), &hot, 2, &mut cursor);
        let first_conditions = first
            .iter()
            .map(|market| market.condition_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(first_conditions, vec!["hot-open", "fresh-a", "fresh-b"]);

        let second = mm_sport_select_markets_for_scan(active.as_slice(), &hot, 2, &mut cursor);
        let second_conditions = second
            .iter()
            .map(|market| market.condition_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(second_conditions, vec!["hot-open", "fresh-c", "fresh-a"]);
    }

    #[test]
    fn mm_sport_active_scope_applies_separate_sport_and_nonsport_caps() {
        let now_ms = 2_000_000_000_000_i64;
        let mut nonsport_a = mm_sport_test_market("nonsport-a", 1100.0, now_ms + 86_400_000);
        nonsport_a.is_sports_market = false;
        let mut nonsport_b = mm_sport_test_market("nonsport-b", 700.0, now_ms + 86_400_000);
        nonsport_b.is_sports_market = false;
        let discovered_markets = vec![
            mm_sport_test_market("sport-a", 1000.0, now_ms + 86_400_000),
            mm_sport_test_market("sport-b", 900.0, now_ms + 86_400_000),
            mm_sport_test_market("sport-hot", 100.0, now_ms + 86_400_000),
            nonsport_a,
            nonsport_b,
        ];
        let open_orders = std::collections::HashMap::from([(
            "sport-hot".to_string(),
            vec![mm_sport_test_pending_row("sport-hot", "sport-hot_up")],
        )]);
        let active = mm_sport_build_active_markets(
            discovered_markets.as_slice(),
            &std::collections::HashMap::new(),
            &open_orders,
            &std::collections::HashSet::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            now_ms,
            28_800,
            1,
            1,
        );

        let conditions = active
            .iter()
            .map(|market| market.condition_id.as_str())
            .collect::<std::collections::HashSet<_>>();
        assert!(conditions.contains("sport-hot"));
        assert!(conditions.contains("sport-a"));
        assert!(conditions.contains("nonsport-a"));
        assert!(!conditions.contains("sport-b"));
        assert!(!conditions.contains("nonsport-b"));
    }

    #[test]
    fn mm_sport_active_scope_skips_exit_fallback_without_existing_exposure() {
        let now_ms = 2_000_000_000_000_i64;
        let discovered_markets = vec![mm_sport_test_market("cond-a", 900.0, now_ms + 86_400_000)];
        let mut fallback_exit = std::collections::HashMap::new();
        fallback_exit.insert(
            "cond-z".to_string(),
            mm_sport_test_market("cond-z", 1.0, now_ms + 3_600_000),
        );
        let open_orders = std::collections::HashMap::new();
        let inventory_conditions = std::collections::HashSet::new();
        let active = mm_sport_build_active_markets(
            discovered_markets.as_slice(),
            &fallback_exit,
            &open_orders,
            &inventory_conditions,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            now_ms,
            28_800,
            2,
            0,
        );

        let conditions = active
            .iter()
            .map(|market| market.condition_id.as_str())
            .collect::<std::collections::HashSet<_>>();
        assert!(conditions.contains("cond-a"));
        assert!(!conditions.contains("cond-z"));
    }

    #[test]
    fn mm_sport_active_scope_skips_prestart_scouts_without_state() {
        let now_ms = 2_000_000_000_000_i64;
        let discovered_markets = vec![
            mm_sport_test_market("cond-hot", 900.0, now_ms + 86_400_000),
            mm_sport_test_market("cond-prestart", 800.0, now_ms + 30 * 60 * 1_000),
        ];
        let fallback_exit = std::collections::HashMap::new();
        let open_orders = std::collections::HashMap::new();
        let inventory_conditions = std::collections::HashSet::new();
        let entry_pause = std::collections::HashMap::new();
        let bust_pause = std::collections::HashMap::new();
        let ratio_pause = std::collections::HashMap::new();
        let quote_expiry = std::collections::HashMap::new();
        let no_exit_side_pause = std::collections::HashMap::new();

        let active = mm_sport_build_active_markets(
            discovered_markets.as_slice(),
            &fallback_exit,
            &open_orders,
            &inventory_conditions,
            &entry_pause,
            &bust_pause,
            &ratio_pause,
            &quote_expiry,
            &no_exit_side_pause,
            now_ms,
            28_800,
            4,
            0,
        );

        let conditions = active
            .iter()
            .map(|market| market.condition_id.as_str())
            .collect::<std::collections::HashSet<_>>();
        assert!(conditions.contains("cond-hot"));
        assert!(!conditions.contains("cond-prestart"));
    }

    #[test]
    fn mm_sport_match_market_accepts_dated_winner_questions() {
        assert!(mm_sport_is_match_market(
            "champions-league-psg-liv-2026-04-08-psg",
            "Will Paris Saint-Germain FC win on 2026-04-08?"
        ));
        assert!(mm_sport_is_match_market(
            "champions-league-fcb-atm-2026-04-08-fcb",
            "Will FC Barcelona win on 2026-04-08?"
        ));
    }

    #[test]
    fn mm_sport_match_market_keeps_long_horizon_team_futures_excluded() {
        assert!(!mm_sport_is_match_market(
            "will-liverpool-win-the-202526-champions-league",
            "Will Liverpool win the 2025–26 Champions League?"
        ));
        assert!(!mm_sport_is_match_market(
            "will-barcelona-win-the-202526-la-liga",
            "Will Barcelona win the 2025–26 La Liga?"
        ));
    }

    fn mm_sport_route_test_cfg(match_only: bool, pregame_only: bool) -> mm::MmSportConfig {
        let mut cfg = mm::MmSportConfig::default();
        cfg.discovery_route = mm::MmSportDiscoveryRoute::Sports;
        cfg.match_only = match_only;
        cfg.pregame_only = pregame_only;
        cfg
    }

    #[test]
    fn mm_sport_fresh_entry_reward_floor_blocks_low_or_invalid_rates() {
        assert!(mm_sport_fresh_entry_reward_rate_allowed(300.0, 300.0));
        assert!(mm_sport_fresh_entry_reward_rate_allowed(301.0, 300.0));
        assert!(!mm_sport_fresh_entry_reward_rate_allowed(299.99, 300.0));
        assert!(!mm_sport_fresh_entry_reward_rate_allowed(f64::NAN, 300.0));
    }

    #[test]
    fn mm_sport_fresh_entry_reward_metadata_requires_real_values_when_enabled() {
        assert!(mm_sport_fresh_entry_reward_metadata_allowed(
            true, true, 10.0, 0.03
        ));
        assert!(!mm_sport_fresh_entry_reward_metadata_allowed(
            true, true, 0.0, 0.03
        ));
        assert!(!mm_sport_fresh_entry_reward_metadata_allowed(
            true, true, 10.0, 0.0
        ));
        assert!(mm_sport_fresh_entry_reward_metadata_allowed(
            false, true, 0.0, 0.0
        ));
        assert!(!mm_sport_fresh_entry_reward_metadata_allowed(
            false, false, 0.0, 0.0
        ));
    }

    #[test]
    fn mm_sport_fresh_entry_reward_block_reason_blocks_low_rate_and_missing_metadata() {
        let mut cfg = mm::MmSportConfig::default();
        cfg.min_reward_rate_per_day = 5.0;
        cfg.require_reward_eligible = true;

        let mut market = mm_sport_test_market("cond-low", 4.99, 2_000_000_000_000);
        assert_eq!(
            mm_sport_fresh_entry_reward_block_reason(&market, &cfg),
            Some("low_reward_rate")
        );

        market.reward_rate_per_day = 5.0;
        market.reward_max_spread = 0.0;
        assert_eq!(
            mm_sport_fresh_entry_reward_block_reason(&market, &cfg),
            Some("not_reward_eligible")
        );

        market.reward_max_spread = 0.03;
        assert_eq!(
            mm_sport_fresh_entry_reward_block_reason(&market, &cfg),
            None
        );
    }

    #[test]
    fn evsnipe_confirmed_condition_blocks_later_pre_leg() {
        let mut state = EvsnipeRuntimeState::default();
        state.fired_conditions.insert("cond-a".to_string());

        assert!(evsnipe_hit_leg_blocked(
            &state,
            "cond-a",
            EvsnipeHitLeg::Pre
        ));
    }

    #[test]
    fn evsnipe_confirm_inflight_blocks_later_pre_leg() {
        let mut state = EvsnipeRuntimeState::default();
        state
            .inflight_hit_legs
            .insert(evsnipe_hit_leg_key("cond-a", EvsnipeHitLeg::Confirm));

        assert!(evsnipe_hit_leg_blocked(
            &state,
            "cond-a",
            EvsnipeHitLeg::Pre
        ));
    }

    #[test]
    fn evsnipe_confirm_fired_blocks_later_pre_leg() {
        let mut state = EvsnipeRuntimeState::default();
        state
            .fired_hit_legs
            .insert(evsnipe_hit_leg_key("cond-a", EvsnipeHitLeg::Confirm));

        assert!(evsnipe_hit_leg_blocked(
            &state,
            "cond-a",
            EvsnipeHitLeg::Pre
        ));
    }

    #[test]
    fn evsnipe_pre_leg_does_not_block_confirm_leg() {
        let mut state = EvsnipeRuntimeState::default();
        state
            .fired_hit_legs
            .insert(evsnipe_hit_leg_key("cond-a", EvsnipeHitLeg::Pre));

        assert!(!evsnipe_hit_leg_blocked(
            &state,
            "cond-a",
            EvsnipeHitLeg::Confirm
        ));
    }

    #[test]
    fn mm_sport_route_allows_sports_future_without_game_start_when_match_filter_off() {
        let cfg = mm_sport_route_test_cfg(false, true);
        let mut report = MmSportDiscoveryReport::default();

        let effective_start = mm_sport_effective_game_start_ts_ms_for_route(
            &cfg,
            &mut report,
            true,
            "will-the-san-antonio-spurs-win-the-2026-nba-finals",
            "Will the San Antonio Spurs win the 2026 NBA Finals?",
            0,
            2_000_000_000_000,
        );

        assert_eq!(effective_start, Some(0));
        assert_eq!(report.skipped_non_match, 0);
        assert_eq!(report.skipped_missing_start_time, 0);
        assert_eq!(report.skipped_not_pregame, 0);
    }

    #[test]
    fn mm_sport_route_still_skips_non_match_when_match_filter_on() {
        let cfg = mm_sport_route_test_cfg(true, true);
        let mut report = MmSportDiscoveryReport::default();

        let effective_start = mm_sport_effective_game_start_ts_ms_for_route(
            &cfg,
            &mut report,
            true,
            "will-the-san-antonio-spurs-win-the-2026-nba-finals",
            "Will the San Antonio Spurs win the 2026 NBA Finals?",
            0,
            2_000_000_000_000,
        );

        assert_eq!(effective_start, None);
        assert_eq!(report.skipped_non_match, 1);
    }

    #[test]
    fn mm_sport_route_skips_explicit_started_match_when_pregame_only() {
        let cfg = mm_sport_route_test_cfg(false, true);
        let mut report = MmSportDiscoveryReport::default();
        let now_ms = 2_000_000_000_000;

        let effective_start = mm_sport_effective_game_start_ts_ms_for_route(
            &cfg,
            &mut report,
            true,
            "lakers-vs-spurs-2026-01-01",
            "Lakers vs Spurs",
            now_ms - 1,
            now_ms,
        );

        assert_eq!(effective_start, None);
        assert_eq!(report.skipped_not_pregame, 1);
    }

    #[test]
    fn mm_sport_exit_order_plan_aggressive_uses_best_bid_and_non_post_only() {
        let game_start_ts_ms = 2_000_000_000_000_i64;
        let plan = mm_sport_exit_order_plan(
            mm::MmSportExitMode::Aggressive,
            game_start_ts_ms - 3_600_001,
            game_start_ts_ms,
            0.47,
            0.52,
            0.01,
            Some(0.46),
        );
        assert_eq!(
            plan,
            MmSportExitOrderPlan {
                submit_exit_price: 0.47,
                submit_post_only: false,
                force_exit_mode: false,
                aggressive_mode: true,
                target_level: 1,
            }
        );
    }

    #[test]
    fn mm_sport_exit_order_plan_normal_force_window_uses_second_bid() {
        let game_start_ts_ms = 2_000_000_000_000_i64;
        let plan = mm_sport_exit_order_plan(
            mm::MmSportExitMode::Normal,
            game_start_ts_ms - MM_SPORT_FORCE_EXIT_WINDOW_MS,
            game_start_ts_ms,
            0.47,
            0.52,
            0.01,
            Some(0.46),
        );
        assert_eq!(
            plan,
            MmSportExitOrderPlan {
                submit_exit_price: 0.46,
                submit_post_only: false,
                force_exit_mode: true,
                aggressive_mode: false,
                target_level: 2,
            }
        );
    }

    #[test]
    fn mm_sport_passive_prices_move_one_market_tick() {
        assert!((mm_sport_passive_entry_price(0.60, 0.01) - 0.59).abs() < 1e-9);
        assert!((mm_sport_passive_exit_price(0.61, 0.01) - 0.61).abs() < 1e-9);
        assert!((mm_sport_passive_entry_price(0.5455, 0.0001) - 0.5454).abs() < 1e-9);
        assert!((mm_sport_passive_exit_price(0.5455, 0.0001) - 0.5455).abs() < 1e-9);
    }

    #[test]
    fn mm_sport_entry_bid_price_respects_mode() {
        assert!(
            (mm_sport_entry_bid_price(0.60, 0.01, mm::MmSportEntryPriceMode::Passive) - 0.59).abs()
                < 1e-9
        );
        assert!(
            (mm_sport_entry_bid_price(0.60, 0.01, mm::MmSportEntryPriceMode::BestBid) - 0.60).abs()
                < 1e-9
        );
        assert!(
            (mm_sport_entry_bid_price(0.9999, 0.01, mm::MmSportEntryPriceMode::BestBid) - 0.99)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn mm_sport_entry_price_mode_for_market_forces_nonsports_passive() {
        assert_eq!(
            mm_sport_entry_price_mode_for_market(true, mm::MmSportEntryPriceMode::BestBid),
            mm::MmSportEntryPriceMode::BestBid
        );
        assert_eq!(
            mm_sport_entry_price_mode_for_market(false, mm::MmSportEntryPriceMode::BestBid),
            mm::MmSportEntryPriceMode::Passive
        );
    }

    #[test]
    fn mm_sport_entry_bid_price_extra_ticks_preserves_risk_widening() {
        assert!(
            (mm_sport_entry_bid_price_with_extra_ticks(
                0.60,
                0.01,
                mm::MmSportEntryPriceMode::Passive,
                2,
            ) - 0.57)
                .abs()
                < 1e-9
        );
        assert!(
            (mm_sport_entry_bid_price_with_extra_ticks(
                0.60,
                0.01,
                mm::MmSportEntryPriceMode::BestBid,
                2,
            ) - 0.58)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn mm_sport_quote_share_cap_limits_oversized_quote() {
        let capped = mm_sport_cap_quote_shares(2_000.0, 1_000.0);
        assert!((capped - 1_000.0).abs() < 1e-9);
    }

    #[test]
    fn mm_sport_quote_share_cap_disabled_keeps_quote() {
        let uncapped = mm_sport_cap_quote_shares(2_000.0, 0.0);
        assert!((uncapped - 2_000.0).abs() < 1e-9);
    }

    #[test]
    fn mm_sport_external_bid_depth_at_or_above_combines_visible_levels_to_submit_price() {
        let orderbook = polymarket_arbitrage_bot::models::OrderBook {
            bids: vec![
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(60, 2),
                    size: rust_decimal::Decimal::new(10, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(59, 2),
                    size: rust_decimal::Decimal::new(20, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(58, 2),
                    size: rust_decimal::Decimal::new(30, 0),
                },
            ],
            asks: vec![],
        };
        let own_row = polymarket_arbitrage_bot::tracking_db::PendingOrderRecord {
            order_id: "own-59".to_string(),
            trade_key: "test".to_string(),
            token_id: "token".to_string(),
            condition_id: Some("condition".to_string()),
            timeframe: "1d".to_string(),
            strategy_id: STRATEGY_ID_MM_SPORT_V1.to_string(),
            asset_symbol: Some("SPORT".to_string()),
            entry_mode: "mm_sport".to_string(),
            period_timestamp: 0,
            price: 0.59,
            size_usd: 2.95,
            side: "BUY".to_string(),
            status: "OPEN".to_string(),
        };
        let (own_shares, external_shares, external_usd) =
            mm_sport_external_bid_depth_at_or_above(&orderbook, &[own_row], None, 0.59, 0.01);
        assert!((own_shares - 5.0).abs() < 1e-9);
        assert!((external_shares - 25.0).abs() < 1e-9);
        assert!((external_usd - 14.85).abs() < 1e-9);
    }

    #[test]
    fn mm_sport_external_bid_queue_components_splits_same_and_better_levels() {
        let orderbook = polymarket_arbitrage_bot::models::OrderBook {
            bids: vec![
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(60, 2),
                    size: rust_decimal::Decimal::new(10, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(59, 2),
                    size: rust_decimal::Decimal::new(20, 0),
                },
            ],
            asks: vec![],
        };
        let own_row = polymarket_arbitrage_bot::tracking_db::PendingOrderRecord {
            order_id: "own-59".to_string(),
            trade_key: "test".to_string(),
            token_id: "token".to_string(),
            condition_id: Some("condition".to_string()),
            timeframe: "1d".to_string(),
            strategy_id: STRATEGY_ID_MM_SPORT_V1.to_string(),
            asset_symbol: Some("SPORT".to_string()),
            entry_mode: "mm_sport".to_string(),
            period_timestamp: 0,
            price: 0.59,
            size_usd: 2.95,
            side: "BUY".to_string(),
            status: "OPEN".to_string(),
        };
        let (same_external, better_external) =
            mm_sport_external_bid_queue_components(&orderbook, &[own_row], None, 0.59, 0.01);
        assert!((same_external - 15.0).abs() < 1e-9);
        assert!((better_external - 10.0).abs() < 1e-9);
    }

    #[test]
    fn mm_sport_external_best_bid_price_ignores_own_top_bid() {
        let orderbook = polymarket_arbitrage_bot::models::OrderBook {
            bids: vec![
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(12, 2),
                    size: rust_decimal::Decimal::new(5, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(9, 2),
                    size: rust_decimal::Decimal::new(50, 0),
                },
            ],
            asks: vec![],
        };
        let own_row = polymarket_arbitrage_bot::tracking_db::PendingOrderRecord {
            order_id: "own-12".to_string(),
            trade_key: "test".to_string(),
            token_id: "token".to_string(),
            condition_id: Some("condition".to_string()),
            timeframe: "1d".to_string(),
            strategy_id: STRATEGY_ID_MM_SPORT_V1.to_string(),
            asset_symbol: Some("SPORT".to_string()),
            entry_mode: "mm_sport".to_string(),
            period_timestamp: 0,
            price: 0.12,
            size_usd: 0.60,
            side: "BUY".to_string(),
            status: "OPEN".to_string(),
        };

        assert_eq!(
            mm_sport_external_best_bid_price(&orderbook, &[own_row], None, 0.01),
            Some(0.09)
        );
    }

    #[test]
    fn mm_sport_update_fifo_guard_keeps_stable_slot_same_price_ahead_monotonic() {
        let mut guard = MmSportFifoGuard {
            condition_id: "condition".to_string(),
            token_id: "token".to_string(),
            side: "BUY".to_string(),
            price: 0.59,
            live_shares: 10.0,
            same_price_ahead_worst: 15.0,
            better_price_ahead: 2.0,
            last_book_ms: 100,
            first_seen_ms: 90,
        };

        mm_sport_update_fifo_guard(
            &mut guard,
            "condition",
            "token",
            "BUY",
            0.59,
            9.0,
            30.0,
            3.0,
            200,
            0.01,
        );
        assert!((guard.same_price_ahead_worst - 15.0).abs() < 1e-9);
        assert!((guard.better_price_ahead - 3.0).abs() < 1e-9);
        assert!((guard.live_shares - 9.0).abs() < 1e-9);
        assert_eq!(guard.last_book_ms, 200);

        mm_sport_update_fifo_guard(
            &mut guard,
            "condition",
            "token",
            "BUY",
            0.59,
            9.0,
            7.0,
            4.0,
            300,
            0.01,
        );
        assert!((guard.same_price_ahead_worst - 7.0).abs() < 1e-9);
        assert!((guard.better_price_ahead - 4.0).abs() < 1e-9);
        assert_eq!(guard.last_book_ms, 300);
    }

    #[test]
    fn mm_sport_update_fifo_guard_resets_same_price_ahead_on_slot_change() {
        let mut guard = MmSportFifoGuard {
            condition_id: "condition".to_string(),
            token_id: "token".to_string(),
            side: "BUY".to_string(),
            price: 0.59,
            live_shares: 10.0,
            same_price_ahead_worst: 7.0,
            better_price_ahead: 2.0,
            last_book_ms: 100,
            first_seen_ms: 90,
        };

        mm_sport_update_fifo_guard(
            &mut guard,
            "condition",
            "token",
            "BUY",
            0.58,
            8.0,
            30.0,
            1.0,
            200,
            0.01,
        );
        assert!((guard.price - 0.58).abs() < 1e-9);
        assert!((guard.same_price_ahead_worst - 30.0).abs() < 1e-9);

        mm_sport_update_fifo_guard(
            &mut guard,
            "other-condition",
            "token",
            "BUY",
            0.58,
            8.0,
            40.0,
            1.0,
            300,
            0.01,
        );
        assert_eq!(guard.condition_id, "other-condition");
        assert!((guard.same_price_ahead_worst - 40.0).abs() < 1e-9);
    }

    #[test]
    fn mm_sport_external_ask_depth_at_or_below_combines_visible_levels_to_submit_price() {
        let orderbook = polymarket_arbitrage_bot::models::OrderBook {
            bids: vec![],
            asks: vec![
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(61, 2),
                    size: rust_decimal::Decimal::new(10, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(62, 2),
                    size: rust_decimal::Decimal::new(20, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(63, 2),
                    size: rust_decimal::Decimal::new(30, 0),
                },
            ],
        };
        let own_row = polymarket_arbitrage_bot::tracking_db::PendingOrderRecord {
            order_id: "own-62".to_string(),
            trade_key: "test".to_string(),
            token_id: "token".to_string(),
            condition_id: Some("condition".to_string()),
            timeframe: "1d".to_string(),
            strategy_id: STRATEGY_ID_MM_SPORT_V1.to_string(),
            asset_symbol: Some("SPORT".to_string()),
            entry_mode: "mm_sport".to_string(),
            period_timestamp: 0,
            price: 0.62,
            size_usd: 6.2,
            side: "SELL".to_string(),
            status: "OPEN".to_string(),
        };
        let (own_shares, external_shares, external_usd) =
            mm_sport_external_ask_depth_at_or_below(&orderbook, &[own_row], None, 0.62, 0.01);
        assert!((own_shares - 10.0).abs() < 1e-9);
        assert!((external_shares - 20.0).abs() < 1e-9);
        assert!((external_usd - 12.3).abs() < 1e-9);
    }

    #[test]
    fn mm_sport_exit_order_plan_normal_uses_best_ask() {
        let game_start_ts_ms = 2_000_000_000_000_i64;
        let plan = mm_sport_exit_order_plan(
            mm::MmSportExitMode::Normal,
            game_start_ts_ms - 3_600_001,
            game_start_ts_ms,
            0.47,
            0.52,
            0.01,
            Some(0.46),
        );
        assert_eq!(
            plan,
            MmSportExitOrderPlan {
                submit_exit_price: 0.52,
                submit_post_only: true,
                force_exit_mode: false,
                aggressive_mode: false,
                target_level: 1,
            }
        );
    }

    #[test]
    fn mm_sport_serialize_no_exit_side_pauses_sorts_entries_stably() {
        let mut pauses = std::collections::HashMap::new();
        pauses.insert(
            "token-b".to_string(),
            MmSportNoExitSidePauseState {
                token_id: "token-b".to_string(),
                condition_id: "condition-z".to_string(),
                pause_until_ms: 2_000,
            },
        );
        pauses.insert(
            "token-a".to_string(),
            MmSportNoExitSidePauseState {
                token_id: "token-a".to_string(),
                condition_id: "condition-a".to_string(),
                pause_until_ms: 1_000,
            },
        );

        let serialized = mm_sport_serialize_no_exit_side_pauses(&pauses);
        let entries: Vec<MmSportNoExitSidePauseState> =
            serde_json::from_str(serialized.as_str()).expect("valid no-exit pause state json");
        assert_eq!(
            entries,
            vec![
                MmSportNoExitSidePauseState {
                    token_id: "token-a".to_string(),
                    condition_id: "condition-a".to_string(),
                    pause_until_ms: 1_000,
                },
                MmSportNoExitSidePauseState {
                    token_id: "token-b".to_string(),
                    condition_id: "condition-z".to_string(),
                    pause_until_ms: 2_000,
                },
            ]
        );
    }

    #[test]
    fn mm_sport_target_share_ratio_returns_expected_value() {
        let ratio = mm_sport_target_share_ratio(1_200.0, 58_800.0).expect("ratio");
        assert!((ratio - 0.02).abs() < 1e-9);
    }

    #[test]
    fn mm_sport_target_share_ratio_returns_none_for_invalid_inputs() {
        assert!(mm_sport_target_share_ratio(0.0, 1_000.0).is_none());
        assert!(mm_sport_target_share_ratio(1_000.0, 0.0).is_none());
        assert!(mm_sport_target_share_ratio(f64::NAN, 1_000.0).is_none());
        assert!(mm_sport_target_share_ratio(1_000.0, f64::NAN).is_none());
    }

    #[test]
    fn mm_sport_target_share_ratio_detects_limit_breach() {
        let ratio = mm_sport_target_share_ratio(3_000.0, 100_000.0).expect("ratio");
        assert!(ratio > 0.02);
    }

    #[test]
    fn mm_sport_depth_ratio_clamp_pair_minimums_restores_sub_min_side_when_affordable() {
        let adjusted = mm_sport_depth_ratio_clamp_pair_minimums(
            3_282.7210631728094,
            1_000.0,
            0.73,
            535.469862630188,
            1_000.0,
            0.26,
            Some(4_226.014234),
        )
        .expect("adjusted pair");
        assert!((adjusted.0 - 3_282.7210631728094).abs() < 1e-9);
        assert!((adjusted.1 - 1_000.0).abs() < 1e-9);
        assert!(adjusted.2 > 2_650.0);
        assert!(adjusted.2 < 2_660.0);
    }

    #[test]
    fn mm_sport_depth_ratio_clamp_pair_minimums_rejects_unaffordable_adjustment() {
        let adjusted = mm_sport_depth_ratio_clamp_pair_minimums(
            7_648.797222797511,
            1_000.0,
            0.33,
            17.432510419426222,
            1_000.0,
            0.66,
            Some(2_535.6085404),
        );
        assert!(adjusted.is_none());
    }

    #[test]
    fn mm_sport_quote_notional_cap_scales_multiple_mode_bid() {
        let adjusted = mm_sport_cap_target_bid_shares_by_quote_notional(100.0, 0.50, Some(20.0));
        assert!((adjusted - 40.0).abs() < 1e-9);
    }

    #[test]
    fn mm_sport_reward_min_shares_cap_blocks_large_rewards_floor() {
        assert!(!mm_sport_reward_min_shares_cap_blocks_market(0.0, 100.0));
        assert!(!mm_sport_reward_min_shares_cap_blocks_market(100.0, 100.0));
        assert!(mm_sport_reward_min_shares_cap_blocks_market(1000.0, 100.0));
    }

    #[test]
    fn mm_sport_pair_depth_floor_and_baseline_defaults_match_runtime_policy() {
        assert!((MM_SPORT_LOW_DEPTH_FLOOR_USD - 200.0).abs() < 1e-9);
        assert!((MM_SPORT_PAIR_BASELINE_REWARD_MULT - 0.5).abs() < 1e-9);
        let baseline =
            mm_sport_reward_floor_shares_with_cap(1_000.0, MM_SPORT_PAIR_BASELINE_REWARD_MULT, 0.0);
        assert!((baseline - 500.0).abs() < 1e-9);
        let required = mm_sport_pair_baseline_required_ext_top_shares(baseline, 0.20);
        assert!((required - 2_000.0).abs() < 1e-9);
    }

    #[test]
    fn mm_sport_fifo_requires_min_order_age_before_cancel() {
        assert!(!mm_sport_fifo_can_cancel_for_age(10_999, 1_000));
        assert!(mm_sport_fifo_can_cancel_for_age(11_000, 1_000));
        assert_eq!(mm_sport_fifo_order_age_ms(500, 1_000), 0);
    }

    #[test]
    fn mm_sport_route_allows_expected_market_classes() {
        assert!(mm_sport_route_allows_market(
            mm::MmSportDiscoveryRoute::Sports,
            true
        ));
        assert!(!mm_sport_route_allows_market(
            mm::MmSportDiscoveryRoute::Sports,
            false
        ));
        assert!(mm_sport_route_allows_market(
            mm::MmSportDiscoveryRoute::NonSports,
            false
        ));
        assert!(mm_sport_route_allows_market(
            mm::MmSportDiscoveryRoute::Dual,
            true
        ));
        assert!(mm_sport_route_allows_market(
            mm::MmSportDiscoveryRoute::Dual,
            false
        ));
    }

    #[test]
    fn mm_sport_condition_quote_expiration_reuses_only_when_min_window_remains() {
        let mut expiries = std::collections::HashMap::new();
        expiries.insert("cond-a".to_string(), (300_000, 200));

        let reused =
            mm_sport_condition_quote_expiration(&mut expiries, 100_000, "cond-a", 185, 300);
        assert_eq!(reused, (300, 300_000, 200));

        let refreshed =
            mm_sport_condition_quote_expiration(&mut expiries, 150_000, "cond-a", 185, 300);
        assert!(refreshed.1 >= 335_000);
        assert_ne!(refreshed.1, 300_000);
        assert!(refreshed.2 >= 185);
    }

    #[test]
    fn mm_sport_sports_classifier_uses_tags_with_slug_fallback() {
        let tags = vec!["College Basketball".to_string()];
        assert!(mm_sport_is_sports_market(
            tags.as_slice(),
            "random-slug",
            "fallback",
            None
        ));
        assert!(mm_sport_is_sports_market(
            &[],
            "nba-lakers-vs-celtics",
            "",
            None
        ));
        assert!(mm_sport_is_sports_market(
            &[],
            "random-slug",
            "sports/cbb/games",
            None
        ));
        assert!(!mm_sport_is_sports_market(
            &[],
            "will-fed-cut-rates-in-2026",
            "",
            None
        ));
        assert!(mm_sport_is_sports_market(&[], "random", "", Some("nba")));
    }

    #[test]
    fn best_bid_ask_sizes_aggregate_top_level_sizes() {
        let orderbook = polymarket_arbitrage_bot::models::OrderBook {
            bids: vec![
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(50, 2),
                    size: rust_decimal::Decimal::new(100, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(50, 2),
                    size: rust_decimal::Decimal::new(40, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(49, 2),
                    size: rust_decimal::Decimal::new(80, 0),
                },
            ],
            asks: vec![
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(51, 2),
                    size: rust_decimal::Decimal::new(30, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(51, 2),
                    size: rust_decimal::Decimal::new(20, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(52, 2),
                    size: rust_decimal::Decimal::new(10, 0),
                },
            ],
        };
        let (best_bid, best_ask, best_bid_size, best_ask_size) =
            best_bid_ask_sizes_from_orderbook(&orderbook);
        assert_eq!(best_bid, Some(0.50));
        assert_eq!(best_ask, Some(0.51));
        assert_eq!(best_bid_size, Some(140.0));
        assert_eq!(best_ask_size, Some(50.0));
    }

    #[test]
    fn nth_best_bid_from_orderbook_reads_sorted_levels() {
        let orderbook = polymarket_arbitrage_bot::models::OrderBook {
            bids: vec![
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(50, 2),
                    size: rust_decimal::Decimal::new(100, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(49, 2),
                    size: rust_decimal::Decimal::new(80, 0),
                },
                polymarket_arbitrage_bot::models::OrderBookEntry {
                    price: rust_decimal::Decimal::new(48, 2),
                    size: rust_decimal::Decimal::new(60, 0),
                },
            ],
            asks: vec![],
        };
        assert_eq!(nth_best_bid_from_orderbook(&orderbook, 1), Some(0.50));
        assert_eq!(nth_best_bid_from_orderbook(&orderbook, 2), Some(0.49));
        assert_eq!(nth_best_bid_from_orderbook(&orderbook, 3), Some(0.48));
        assert_eq!(nth_best_bid_from_orderbook(&orderbook, 4), None);
    }

    #[test]
    fn h1_candidates_target_first() {
        let target_open_ts = 1_771_574_400_u64; // 2026-02-20 08:00:00 UTC (3am ET)
        let now_utc = chrono::DateTime::<Utc>::from_timestamp(target_open_ts as i64, 0)
            .expect("valid target timestamp");
        let candidates =
            h1_bitcoin_event_slug_candidates_with_policy(now_utc, target_open_ts, true);

        assert!(!candidates.is_empty());
        assert_eq!(candidates[0].source, "target");
        assert_eq!(candidates[0].open_ts, target_open_ts);
        assert_eq!(
            candidates[0].slug,
            h1_target_slug_for_open_ts(target_open_ts).expect("target slug")
        );
        assert_eq!(
            candidates[1].slug,
            h1_target_slug_legacy_for_open_ts_for_symbol("BTC", target_open_ts)
                .expect("legacy target slug")
        );
    }

    #[test]
    fn h1_symbol_slug_generation_supports_eth_sol_xrp_doge_bnb_hype() {
        let target_open_ts = 1_771_574_400_u64; // 2026-02-20 08:00:00 UTC (3am ET)
        assert_eq!(
            h1_target_slug_for_open_ts_for_symbol("ETH", target_open_ts).as_deref(),
            Some("ethereum-up-or-down-february-20-2026-3am-et")
        );
        assert_eq!(
            h1_target_slug_for_open_ts_for_symbol("SOL", target_open_ts).as_deref(),
            Some("solana-up-or-down-february-20-2026-3am-et")
        );
        assert_eq!(
            h1_target_slug_for_open_ts_for_symbol("XRP", target_open_ts).as_deref(),
            Some("xrp-up-or-down-february-20-2026-3am-et")
        );
        assert_eq!(
            h1_target_slug_for_open_ts_for_symbol("DOGE", target_open_ts).as_deref(),
            Some("dogecoin-up-or-down-february-20-2026-3am-et")
        );
        assert_eq!(
            h1_target_slug_for_open_ts_for_symbol("BNB", target_open_ts).as_deref(),
            Some("bnb-up-or-down-february-20-2026-3am-et")
        );
        assert_eq!(
            h1_target_slug_for_open_ts_for_symbol("HYPE", target_open_ts).as_deref(),
            Some("hype-up-or-down-february-20-2026-3am-et")
        );
        assert_eq!(
            h1_target_slug_legacy_for_open_ts_for_symbol("ETH", target_open_ts).as_deref(),
            Some("ethereum-up-or-down-february-20-3am-et")
        );
    }

    #[test]
    fn d1_symbol_slug_generation_uses_close_day_noon() {
        // 2026-02-24 17:00:00 UTC => 2026-02-25 12:00 ET close slug
        let target_open_ts = 1_771_952_400_u64;
        assert_eq!(
            d1_target_slug_for_open_ts_for_symbol("BTC", target_open_ts).as_deref(),
            Some("bitcoin-up-or-down-on-february-25")
        );
        assert_eq!(
            d1_target_slug_for_open_ts_for_symbol("ETH", target_open_ts).as_deref(),
            Some("ethereum-up-or-down-on-february-25")
        );
        assert_eq!(
            d1_target_slug_for_open_ts_for_symbol("SOL", target_open_ts).as_deref(),
            Some("solana-up-or-down-on-february-25")
        );
        assert_eq!(
            d1_target_slug_for_open_ts_for_symbol("XRP", target_open_ts).as_deref(),
            Some("xrp-up-or-down-on-february-25")
        );
        assert_eq!(
            d1_target_slug_for_open_ts_for_symbol("DOGE", target_open_ts).as_deref(),
            Some("dogecoin-up-or-down-on-february-25")
        );
        assert_eq!(
            d1_target_slug_for_open_ts_for_symbol("BNB", target_open_ts).as_deref(),
            Some("bnb-up-or-down-on-february-25")
        );
        assert_eq!(
            d1_target_slug_for_open_ts_for_symbol("HYPE", target_open_ts).as_deref(),
            Some("hype-up-or-down-on-february-25")
        );
    }

    #[test]
    fn updown_series_slugs_come_first_with_legacy_fallback() {
        // Live on Gamma 1 Dec 2026 for all seven symbols.
        let h1_open = 1_796_104_800_u64; // 1 Dec 06:00Z = 01:00 EST
        let d1_open = 1_796_058_000_u64; // 30 Nov 17:00Z = 12:00 EST
        for (symbol, prefix) in [
            ("BTC", "btc"),
            ("ETH", "eth"),
            ("SOL", "sol"),
            ("XRP", "xrp"),
            ("DOGE", "doge"),
            ("BNB", "bnb"),
            ("HYPE", "hype"),
        ] {
            let h1 = h1_discovery_candidates(symbol, h1_open);
            assert_eq!(h1[0].slug, format!("{prefix}-updown-1h-{h1_open}"));
            assert_eq!(h1[0].open_ts, h1_open);
            assert_eq!(
                h1[1].slug,
                h1_target_slug_for_open_ts_for_symbol(symbol, h1_open).unwrap()
            );
            assert!(h1
                .iter()
                .all(|c| c.open_ts == h1_open || c.source != "target"));

            let d1 = d1_discovery_candidates(symbol, d1_open);
            assert_eq!(d1[0].slug, format!("{prefix}-updown-1d-{d1_open}"));
            assert_eq!(d1[0].open_ts, d1_open);
            assert_eq!(
                d1[1].slug,
                d1_target_slug_for_open_ts_for_symbol(symbol, d1_open).unwrap()
            );
            assert!(h1_market_slug_matches_target_open_ts(
                h1[0].slug.as_str(),
                h1_open
            ));
        }
        assert_eq!(
            d1_discovery_candidates("BTC", d1_open)[1].slug,
            "bitcoin-up-or-down-on-december-1"
        );
        // Unknown symbols never fall back to the BTC market.
        assert!(h1_discovery_candidates("ADA", h1_open).is_empty());
        assert!(d1_discovery_candidates("ADA", d1_open).is_empty());
    }

    #[test]
    fn h4_and_d1_open_timestamps_follow_the_et_wall_clock() {
        // 1 Dec 2026 06:05Z (01:05 EST): current 4h window opened 05:00Z, daily 30 Nov 17:00Z.
        let now_ts = 1_796_105_142_u64;
        assert_eq!(
            timeframe_open_ts_for_ahead(now_ts, Timeframe::H4, 0),
            1_796_101_200
        );
        assert_eq!(
            timeframe_open_ts_for_ahead(now_ts, Timeframe::H4, 1),
            1_796_115_600
        );
        assert_eq!(
            timeframe_open_ts_for_ahead(now_ts, Timeframe::D1, 0),
            1_796_058_000
        );
        assert_eq!(
            timeframe_open_ts_for_ahead(now_ts, Timeframe::D1, 1),
            1_796_144_400
        );
        // Daily window that opens Sat 31 Oct 2026 noon EDT closes Sun 1 Nov noon EST (25 h).
        assert_eq!(
            polymarket_arbitrage_bot::strategy::d1_period_bounds_for_timestamp(1_793_462_400 + 60),
            Some((1_793_462_400, 1_793_552_400))
        );
        assert_eq!(
            timeframe_open_ts_for_ahead(1_793_462_400 + 60, Timeframe::D1, 1),
            1_793_552_400
        );
        // Fixed windows are unchanged.
        assert_eq!(
            timeframe_open_ts_for_ahead(now_ts, Timeframe::H1, 1),
            1_796_108_400
        );
    }

    #[test]
    fn h1_discovery_rejects_future_when_strict() {
        let target_open_ts = 1_771_574_400_u64;
        let future_open_ts = target_open_ts + 3600;
        assert!(h1_discovery_candidate_allowed_for_target(
            target_open_ts,
            target_open_ts,
            true
        ));
        assert!(!h1_discovery_candidate_allowed_for_target(
            future_open_ts,
            target_open_ts,
            true
        ));
    }

    #[test]
    fn h1_discovery_allows_future_only_when_flag_enabled() {
        let target_open_ts = 1_771_574_400_u64; // 08:00 UTC
        let now_utc = chrono::DateTime::<Utc>::from_timestamp(target_open_ts as i64, 0)
            .expect("valid target timestamp");

        let strict_candidates =
            h1_bitcoin_event_slug_candidates_with_policy(now_utc, target_open_ts, false);
        assert!(strict_candidates
            .iter()
            .all(|candidate| candidate.source != "next_hour_fallback"));

        let fallback_candidates =
            h1_bitcoin_event_slug_candidates_with_policy(now_utc, target_open_ts, true);
        assert!(fallback_candidates
            .iter()
            .any(|candidate| candidate.source == "next_hour_fallback"));
    }

    #[test]
    fn h1_mismatch_blocks_submit_and_emits_event() {
        let target_open_ts = 1_771_574_400_u64;
        let target_slug = h1_target_slug_for_open_ts(target_open_ts).expect("target slug");
        let legacy_target_slug =
            h1_target_slug_legacy_for_open_ts_for_symbol("BTC", target_open_ts)
                .expect("legacy target slug");
        let eth_target_slug =
            h1_target_slug_for_open_ts_for_symbol("ETH", target_open_ts).expect("eth target slug");
        let eth_legacy_target_slug =
            h1_target_slug_legacy_for_open_ts_for_symbol("ETH", target_open_ts)
                .expect("eth legacy target slug");
        let future_slug =
            h1_target_slug_for_open_ts(target_open_ts + 3600).expect("future target slug");
        let eth_future_slug = h1_target_slug_for_open_ts_for_symbol("ETH", target_open_ts + 3600)
            .expect("eth future target slug");

        assert!(!h1_market_period_mismatch_for_trade(
            Timeframe::H1,
            target_open_ts,
            target_open_ts,
            target_slug.as_str()
        ));
        assert!(!h1_market_period_mismatch_for_trade(
            Timeframe::H1,
            target_open_ts,
            target_open_ts,
            legacy_target_slug.as_str()
        ));
        assert!(!h1_market_period_mismatch_for_trade(
            Timeframe::H1,
            target_open_ts,
            target_open_ts,
            eth_target_slug.as_str()
        ));
        assert!(!h1_market_period_mismatch_for_trade(
            Timeframe::H1,
            target_open_ts,
            target_open_ts,
            eth_legacy_target_slug.as_str()
        ));
        assert!(!h1_market_period_mismatch_for_trade(
            Timeframe::H1,
            target_open_ts,
            target_open_ts,
            format!("eth-updown-1h-{}", target_open_ts).as_str()
        ));
        assert!(h1_market_period_mismatch_for_trade(
            Timeframe::H1,
            target_open_ts,
            target_open_ts,
            future_slug.as_str()
        ));
        assert!(h1_market_period_mismatch_for_trade(
            Timeframe::H1,
            target_open_ts,
            target_open_ts,
            eth_future_slug.as_str()
        ));
        assert!(h1_market_period_mismatch_for_trade(
            Timeframe::H1,
            target_open_ts,
            target_open_ts + 3600,
            target_slug.as_str()
        ));
    }

    #[test]
    fn mm_status_helpers_treat_invalid_as_terminal_stale() {
        use polymarket_client_sdk_v2::clob::types::OrderStatusType;

        let status = OrderStatusType::Unknown("INVALID".to_string());
        assert!(mm_order_status_is_terminal(&status));
        assert_eq!(mm_pending_terminal_status(&status), Some("STALE"));
    }

    #[test]
    fn mm_status_helpers_keep_unknown_non_terminal_open() {
        use polymarket_client_sdk_v2::clob::types::OrderStatusType;

        let status = OrderStatusType::Unknown("LIVE_PENDING".to_string());
        assert!(!mm_order_status_is_terminal(&status));
        assert_eq!(mm_pending_terminal_status(&status), None);
    }
}
