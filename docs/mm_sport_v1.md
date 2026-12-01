# MM 2.0 Guide

`mm_sport_v1` is exposed publicly as MM 2.0. It quotes top-of-book two-outcome BUY orders on selected reward markets.

## Runtime Surface

- Strategy toggle default: `EVPOLY_STRATEGY_MM_SPORT_ENABLE=false`
- Hard-disable gate: `EVPOLY_MM_SPORT_HARD_DISABLE=false`
- Local runtime owns discovery route selection, local filters, quote placement, cancel/reprice, inventory handling, pUSD collateral caps, and local safety gates.
- Fresh BUY eligibility relies only on local reward, order-book, ratio, FIFO, live-game, and inventory controls; no remote service decides entries.

## Data Sources

- Reward markets: the polymarket.com rewards list first; if it fails before any discovery succeeded, the CLOB current-rewards list (`/rewards/markets/current`, every page) and then Gamma `/markets/keyset` with `version=v1&version=v2`, so Protocol V2 reward markets are included.
- Market details and token ids: CLOB `/markets/<condition id>` (Gamma slug lookup as fallback). For Protocol V2 markets CLOB lists the V2 position ids, the same ids Gamma returns as `positionIds`, so quotes and inventory use V2 ids and sign for the V2 exchange like every other strategy.
- Wallet positions and holder intel: Polymarket Data API v2 (`/v2/positions`, `/v2/trades`); Data API v1 is retired.

## Discovery Routes

`EVPOLY_MM_SPORT_DISCOVERY_ROUTE` controls candidate classes:

- `sports`: sports reward markets only. This is the default.
- `nonsports`: non-sports reward markets only.
- `dual`: sports and non-sports reward markets with condition-id dedupe.

Sports route applies match-only, pregame-only, league filters, and live-game guard checks. Non-sports route remains reward-eligible but does not require match or pregame sports metadata. Non-sports discovery requires an end date when `EVPOLY_MM_SPORT_NONSPORT_END_EXIT_START_SEC` is enabled.

## Safety Controls

- Fresh-entry reward gates:
  - `EVPOLY_MM_SPORT_REWARDS_PAGE_BUDGET=20`
  - full rewards discovery inspects up to the first 20 Polymarket rewards pages by default; the 10-minute delta refresh stays on the fixed 8-page budget to limit API load
  - `EVPOLY_MM_SPORT_MIN_REWARD_RATE_PER_DAY=5`
  - `EVPOLY_MM_SPORT_REQUIRE_REWARD_ELIGIBLE=true`
  - discovery and the live quote loop both block fresh BUY quotes below the reward floor
  - when reward eligibility is required, fresh BUY quotes require real reward metadata (`reward_min_size_shares > 0` and `reward_max_spread > 0`)
- Match-market filter:
  - `EVPOLY_MM_SPORT_MATCH_ONLY=true`
  - default ON; sports futures/outrights are skipped for fresh entries unless this is explicitly disabled
- pUSD collateral quote cap:
  - `EVPOLY_MM_SPORT_QUOTE_SIZE_MODE=depth_ratio`
  - the collateral cap multiplier is fixed at 0.45 for both `multiple` and `depth_ratio` sizing (Sport and Non-S); it is not an env setting
- Inventory exit loss guard:
  - `EVPOLY_MM_SPORT_INVENTORY_EXIT_MAX_LOSS_CENTS=10`
  - exit SELL quotes are lifted to the configured floor below tracked average entry price
- Non-sports end-date fresh-entry halt:
  - `EVPOLY_MM_SPORT_NONSPORT_END_EXIT_START_SEC=172800`
  - non-sports markets missing an end date are skipped
  - inside the configured end window, fresh BUY entries are canceled/skipped while existing inventory cleanup remains active
- Minimum top-bid fresh-entry guard:
  - `EVPOLY_MM_SPORT_MIN_ENTRY_TOP_BID_PRICE=0.05`
  - paired BUY entry is skipped when either binary outcome top bid is below the configured price
- Sponsored reward filter:
  - `EVPOLY_MM_SPORT_ALLOW_SPONSORED_REWARDS=true`
  - sponsored rewards are allowed by default
  - when set to `false`, markets are excluded only if sponsored rewards are at least `EVPOLY_MM_SPORT_SPONSORED_REWARD_MIN_SHARE=0.50` of total daily rewards
- Route-specific BUY sizing:
  - existing `EVPOLY_MM_SPORT_*` sizing keys remain the Sport/default profile
  - optional `EVPOLY_MM_SPORT_NONSPORT_*` overrides apply to Non-S markets in Non-S or Dual route
  - missing Non-S overrides fall back to Sport/default values
  - overrides affect fresh BUY entry sizing and BUY-side depth/ratio hygiene only; SELL exits and inventory cleanup keep existing logic
- Live-game guard:
  - `EVPOLY_MM_SPORT_POLYMARKET_LIVE_GUARD_ENABLE=true`
  - `EVPOLY_MM_SPORT_POLYMARKET_LIVE_GUARD_WS_ENABLE=true`
  - `EVPOLY_MM_SPORT_POLYMARKET_LIVE_GUARD_WS_STALE_MS=600000`
- Optional filters:
  - `EVPOLY_MM_SPORT_ALLOWED_SPORT_LEAGUE_CODES`
  - `EVPOLY_MM_SPORT_BLOCKED_SPORT_LEAGUE_CODES`
  - `EVPOLY_MM_SPORT_BLOCKED_COMPETITION_LEVELS`
  - `EVPOLY_MM_SPORT_MARKET_ALLOWLIST_KEYWORDS`
  - `EVPOLY_MM_SPORT_MARKET_BLACKLIST_KEYWORDS`
  - `EVPOLY_MM_SPORT_REWARD_MIN_SHARES_CAP`

## Key Env

- `EVPOLY_STRATEGY_MM_SPORT_ENABLE`
- `EVPOLY_MM_SPORT_HARD_DISABLE`
- `EVPOLY_MM_SPORT_DISCOVERY_ROUTE`
- `EVPOLY_MM_SPORT_REWARDS_PAGE_BUDGET`
- `EVPOLY_MM_SPORT_MATCH_ONLY`
- `EVPOLY_MM_SPORT_MIN_REWARD_RATE_PER_DAY`
- `EVPOLY_MM_SPORT_REQUIRE_REWARD_ELIGIBLE`
- `EVPOLY_MM_SPORT_QUOTE_SIZE_MODE`
- `EVPOLY_MM_SPORT_QUOTE_SIZE_MULT`
- `EVPOLY_MM_SPORT_MIN_TOP_DEPTH_USD`
- `EVPOLY_MM_SPORT_NONSPORT_QUOTE_SIZE_MODE`
- `EVPOLY_MM_SPORT_NONSPORT_QUOTE_SIZE_MULT`
- `EVPOLY_MM_SPORT_NONSPORT_MIN_TOP_DEPTH_USD`
- `EVPOLY_MM_SPORT_NONSPORT_MAX_SHARE_RATIO`
- `EVPOLY_MM_SPORT_MIN_ENTRY_TOP_BID_PRICE`
- `EVPOLY_MM_SPORT_NONSPORT_END_EXIT_START_SEC`
- `EVPOLY_MM_SPORT_ALLOW_SPONSORED_REWARDS`
- `EVPOLY_MM_SPORT_SPONSORED_REWARD_MIN_SHARE`
- `EVPOLY_MM_SPORT_POST_ONLY`
- `EVPOLY_MM_SPORT_ORDER_SUBMIT_TIMEOUT_MS`
- `EVPOLY_MM_SPORT_MAX_SHARE_RATIO`
- `EVPOLY_MM_SPORT_FIFO_MAX_SHARE_RATIO`
- `EVPOLY_MM_SPORT_FIFO_WS_GAP_CANCEL_MS`
- `EVPOLY_MM_SPORT_ACTIVE_NONSPORT_MARKET_CAP`
- `EVPOLY_MM_SPORT_MAX_MARKETS`
- `EVPOLY_MM_SPORT_PAUSE_AFTER_FILL_SEC`
- `EVPOLY_MM_SPORT_INVENTORY_EXIT_MAX_LOSS_CENTS`
- `EVPOLY_MM_SPORT_QUOTE_EXPIRY_MIN_SEC`
- `EVPOLY_MM_SPORT_QUOTE_EXPIRY_MAX_SEC`
- `EVPOLY_MM_SPORT_QUOTE_COOLDOWN_MIN_SEC`
- `EVPOLY_MM_SPORT_QUOTE_COOLDOWN_MAX_SEC`
- `EVPOLY_MM_SPORT_QUOTE_HOLD_MIN_SEC`
- `EVPOLY_MM_SPORT_QUOTE_HOLD_MAX_SEC`
- `EVPOLY_MM_SPORT_EVENT_MIN_SCAN_MS`
- `EVPOLY_MM_SPORT_SIZE_REQUOTE_DELTA_PCT`
- `EVPOLY_MM_SPORT_VERBOSE_BUDGET_EVENTS`

## Notes

- The legacy generic rewards-MM strategy is not part of the public V2 runtime.
- Existing inventory and open orders can still be canceled or unwound even when a market no longer qualifies for fresh entry.
- Fresh-entry sport scope is fixed at 600 candidates. Non-sports scope remains route/default or `EVPOLY_MM_SPORT_ACTIVE_NONSPORT_MARKET_CAP`. Markets with inventory/open orders remain in scope for exit and cancel work.
- FIFO cancellation uses `EVPOLY_MM_SPORT_FIFO_MAX_SHARE_RATIO`, clamped to at least 110% of the larger Sport/Non-S fresh-entry max share ratio. FIFO cancels and natural quote expiry start a randomized fresh-BUY cooldown from `EVPOLY_MM_SPORT_QUOTE_COOLDOWN_MIN_SEC` to `EVPOLY_MM_SPORT_QUOTE_COOLDOWN_MAX_SEC`.
- Event-driven MM 2.0 scans are coalesced by `EVPOLY_MM_SPORT_EVENT_MIN_SCAN_MS`; hot markets with inventory/open orders stay scanned every pass, while fresh candidates are rotated through a fixed 200 markets per tick and order submits are capped at fixed concurrency 4.
- Fresh BUY quote expirations default to the 185-300 second window (185 seconds is Polymarket's GTD minimum; shorter values are raised to it) and can be overridden by `EVPOLY_MM_SPORT_QUOTE_EXPIRY_MIN_SEC` / `EVPOLY_MM_SPORT_QUOTE_EXPIRY_MAX_SEC`. Ratio pause cooldown is fixed to 180 seconds.
- Successful BUY quotes are held briefly by `EVPOLY_MM_SPORT_QUOTE_HOLD_MIN_SEC` / `EVPOLY_MM_SPORT_QUOTE_HOLD_MAX_SEC` so small depth-ratio size drift does not churn quotes. Per-market collateral-budget scaling events are quiet by default; set `EVPOLY_MM_SPORT_VERBOSE_BUDGET_EVENTS=true` only for short debugging windows.
- Prime Line Coverage is platform-only and is not part of MM 2.0 in main2.
- Review sizing and inventory risk before combining MM 2.0 with heavy directional profiles.
