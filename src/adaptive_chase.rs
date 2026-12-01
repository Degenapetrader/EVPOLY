/// Replace policy for resting chase orders (used by the manual chase API in `manual_bot`).
/// The live fair-value model that only EVCurve used was removed in 2.7.0.
#[derive(Debug, Clone, Copy)]
pub struct AdaptiveChaseConfig {
    pub min_replace_interval_ms: i64,
    pub min_price_improve_ticks: u32,
    pub fallback_tick_ms: i64,
    pub max_replaces_per_sec: u32,
}

impl AdaptiveChaseConfig {
    pub fn from_env() -> Self {
        Self {
            min_replace_interval_ms: env_i64("EVPOLY_CHASE_MIN_REPLACE_MS", 120).clamp(10, 5_000),
            min_price_improve_ticks: env_u32("EVPOLY_CHASE_MIN_PRICE_IMPROVE_TICKS", 1).max(1),
            fallback_tick_ms: env_i64("EVPOLY_CHASE_FALLBACK_TICK_MS", 200).clamp(20, 5_000),
            max_replaces_per_sec: env_u32("EVPOLY_CHASE_MAX_REPLACES_PER_SEC", 6).max(1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceAction {
    Noop,
    Place,
    Replace,
}

#[derive(Debug, Clone, Copy)]
pub struct ReplacePolicyInput {
    pub working_price: Option<f64>,
    pub target_bid: f64,
    pub max_buy_live: f64,
    pub now_ms: i64,
    pub last_replace_ms: i64,
    pub min_replace_interval_ms: i64,
    pub min_price_improve_ticks: u32,
    pub tick_size: f64,
    pub replaces_this_sec: u32,
    pub max_replaces_per_sec: u32,
}

pub fn decide_replace_action(input: ReplacePolicyInput) -> ReplaceAction {
    if input.replaces_this_sec >= input.max_replaces_per_sec {
        return ReplaceAction::Noop;
    }
    if input.now_ms.saturating_sub(input.last_replace_ms) < input.min_replace_interval_ms {
        return ReplaceAction::Noop;
    }
    let min_delta = f64::from(input.min_price_improve_ticks.max(1)) * input.tick_size.max(0.0);
    match input.working_price {
        None => ReplaceAction::Place,
        Some(working) => {
            if working > input.max_buy_live + 1e-9 {
                return ReplaceAction::Replace;
            }
            if (input.target_bid - working).abs() >= min_delta {
                return ReplaceAction::Replace;
            }
            ReplaceAction::Noop
        }
    }
}

fn env_i64(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(default)
}

fn env_u32(name: &str, default: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::{decide_replace_action, ReplaceAction, ReplacePolicyInput};

    #[test]
    fn replace_when_working_above_max_buy_live() {
        let action = decide_replace_action(ReplacePolicyInput {
            working_price: Some(0.75),
            target_bid: 0.70,
            max_buy_live: 0.72,
            now_ms: 1_000,
            last_replace_ms: 700,
            min_replace_interval_ms: 100,
            min_price_improve_ticks: 1,
            tick_size: 0.01,
            replaces_this_sec: 0,
            max_replaces_per_sec: 5,
        });
        assert_eq!(action, ReplaceAction::Replace);
    }

    #[test]
    fn no_replace_when_price_shift_under_min_tick_delta() {
        let action = decide_replace_action(ReplacePolicyInput {
            working_price: Some(0.70),
            target_bid: 0.705,
            max_buy_live: 0.80,
            now_ms: 1_000,
            last_replace_ms: 700,
            min_replace_interval_ms: 100,
            min_price_improve_ticks: 1,
            tick_size: 0.01,
            replaces_this_sec: 0,
            max_replaces_per_sec: 5,
        });
        assert_eq!(action, ReplaceAction::Noop);
    }

    #[test]
    fn replace_blocked_by_min_interval() {
        let action = decide_replace_action(ReplacePolicyInput {
            working_price: Some(0.75),
            target_bid: 0.70,
            max_buy_live: 0.72,
            now_ms: 1_000,
            last_replace_ms: 950,
            min_replace_interval_ms: 100,
            min_price_improve_ticks: 1,
            tick_size: 0.01,
            replaces_this_sec: 0,
            max_replaces_per_sec: 5,
        });
        assert_eq!(action, ReplaceAction::Noop);
    }

    #[test]
    fn replace_blocked_by_circuit_breaker() {
        let action = decide_replace_action(ReplacePolicyInput {
            working_price: Some(0.75),
            target_bid: 0.70,
            max_buy_live: 0.72,
            now_ms: 1_000,
            last_replace_ms: 700,
            min_replace_interval_ms: 100,
            min_price_improve_ticks: 1,
            tick_size: 0.01,
            replaces_this_sec: 5,
            max_replaces_per_sec: 5,
        });
        assert_eq!(action, ReplaceAction::Noop);
    }
}
