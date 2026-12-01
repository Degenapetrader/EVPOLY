# EVPoly Changelog

## 2.7.0 — 2026-12-01

- Polymarket Protocol V2 order signing (ExchangeV3, EIP-712 domain version "3", V2 position ids, CONDITIONAL-V2 balances, Gamma version filter) for every wallet type: EOA (0), Magic/Proxy (1), Safe (2) and Deposit Wallet (3).
- Full Deposit Wallet support (`POLY_SIGNATURE_TYPE=3`, `POLY_DEPOSIT_WALLET_ADDRESS`), including the relayer WALLET batch for gasless on-chain actions. Wallets are imported from the user's own private key only; the app and runtime never create a wallet.
- At startup the bot sets missing trading approvals and checks them again. A Deposit Wallet uses one gasless WALLET batch, a Proxy or Safe uses one gasless relayer request, and an EOA sends direct transactions. Without a relayer key or enough POL, the bot warns and trades wherever approvals exist. `EVPOLY_AUTO_APPROVE=false` runs the check only. Each sent approval is logged as `wallet_approval_sent`.
- Startup now approves the standard CtfCollateralAdapter on Conditional Tokens and Polymarket's AutoRedeemer on both Conditional Tokens and PositionManager.
- `/manual/auto-redeem` checks and toggles the AutoRedeemer on both contracts. It reports enabled only when both approvals are set.
- Standard V1 merges and redemptions now pay pUSD through CtfCollateralAdapter. A failed market lookup stops a single submission and refuses a batch merge. The sweep then merges per condition.
- The approval check counts a pUSD allowance only when it is effectively unlimited. Before sending approvals, an EOA tries another RPC if a gas estimate, fee estimate or balance read fails or times out. All sends and receipts use the RPC that passed those checks.
- Relayer requests from the same bot share a nonce lock through confirmation. Mixed-case wallet addresses require a valid checksum, and `--wallet-check` rejects a deposit wallet address that matches its signer.
- Portfolio sync and the sell monitor keep held positions on ended markets for settlement when their balance reads zero. Settlement books the market result for only the units still open.
- Only executed sells change a position's open units; force-close and distribution-exit signal events no longer count the same fill again.
- Polymarket's AutoRedeemer collects V2 winnings. A V2 winner stays pending when its wallet lacks AutoRedeemer approval. V2 token IDs are matched numerically against the CLOB market, and an unlisted token stays unresolved.
- Wallet position scans request 1,000 rows per page from Polymarket Data API v2. Premarket take-profit requests positions for the one condition it needs.
- WebSocket subscriptions use Eastern Time for the previous, current and next four-hour Up/Down windows. MM Sport holder analysis skips exit timing when the market end date has no time of day.
- New `--wallet-check` self-check: reads the same config as a normal start, places no orders, sends no transactions or approvals and prints one JSON line (wallet type, signer, funder, CLOB auth, collateral, approvals, relayer key). Exit code 0 = ready, 2 = setup incomplete (including a `RELAYER_API_KEY_ADDRESS` that is not the signer), 1 = error. It works from env alone when there is no `config.json` (it never creates one), writes no files and takes no locks, so it can run beside a running bot.
- MM 2.0 (`mm_sport_v1`, off by default): the CLOB current-rewards fallback reads every page (it read 1 of 18) and Gamma reward discovery includes Protocol V2 markets; docs corrected (collateral cap fixed at 0.45, top-bid floor 0.05, quote expiry 185-300 s).
- 1h, 4h and daily Up/Down markets are found under Polymarket's current slugs (`<sym>-updown-1h-<hour start>`, `<sym>-updown-4h-<start>`, `<sym>-updown-1d-<12:00 ET start>`) for BTC, ETH, SOL, XRP, DOGE, BNB and HYPE; the old `<asset>-up-or-down-...` slugs remain a fallback. 4h windows follow the ET clock and daily windows are now DST-correct, so Premarket 1h/4h find their markets again.
- Settlement fallback for crypto Up/Down markets uses Polymarket's own result (Gamma outcome prices, else the published Chainlink start/final prices; Up when final >= start) instead of Binance/Coinbase candles. Without an answer the bot waits for the CLOB winner; EVSnipe hit-price markets are excluded.
- Polymarket RTDS is removed (the Endgame oracle guard was its only user). No Chainlink key or relay is needed.
- Removed the retired strategies Endgame (`endgame_sweep_v1`), EVCurve (`evcurve_v1`) and SessionBand (`sessionband_v1`) and their dead code: the strategy modules and plan tables, the Binance/Coinbase/Hyperliquid signal feeds and feature engine that only they started, the `alpha_service` server, the legacy 15-minute bins (`polymarket-arbitrage-bot-limit`, `main_dual_limit_045`, `price_monitor`), the unrelated `test_predict_fun` bin and the unused Kelly module. Their env keys, admin settings and guides are gone and old saved toggles are ignored. The strategy ids stay as labels for old history rows, any unfilled BUY they left is still cancelled, and their positions still close and redeem normally.
- Admin API: `/bot/schema`, `/bot/strategy` and `/ui/strategies` list only Premarket, EVSnipe and MM 2.0, and `/bot/reset` no longer writes Endgame/EVCurve toggles. The health status drops the signal and Coinbase feed fields (`signal_stale`, `coinbase_stale` and related keys).
- Security: compatible dependency updates (rustls, rustls-webpki, webpki roots, url, tokio, rustix, quinn) and renewed cargo-audit exceptions; see `docs/security-release-2.7.0.md`.

## 2.6.3 — 2026-09-18

- Remove Alpha and EVPOLY hosted onboarding/signing dependencies. Use direct Polymarket discovery and local private-key signing.
- Retire Endgame and EVCurve for new and existing profiles. Preserve Hit-only EVSnipe, builder attribution and license.
- Desktop/Linux use private-key import only, remove Magic creation and the fee banner, and retain the release update banner.
- Gasless approvals, merge and redeem now require user-owned Polymarket relayer API credentials.

## v2.6.2 - 2026-07-22
- Accepted Polymarket market payloads with null or missing `tags`, preventing market deserialization failures.
- Refreshed the runtime's patch-level Rust dependencies.

## v2.6.1 - 2026-07-07
- Bumped runtime version for the desktop/Linux updater release that fixes imported deposit-wallet start/restart handling.

## v2.5.7 - 2026-07-03
- Fixed Endgame BUY submission sizing so share-mode orders keep the configured share quantity through the API submit path.

## v2.5.6 - 2026-07-03
- Restored the Endgame direct FAK submit path by removing the extra final Polymarket quote guard.
- Changed Endgame overlap handling so 5m is skipped only at the first checkpoint when a longer enabled timeframe closes in the same window.
- Added default MM Sport market keyword blocks for `announcers`, `Taylor Swift`, and `Contest`.

## v2.5.5 - 2026-07-02
- Added Polymarket quarter-cent tick-size support so markets with `0.0025` ticks can build and sign valid CLOB orders.

## v2.5.4 - 2026-07-02
- Restored Endgame V1 local anchor sampling before due-tick processing so restarts do not seed period opens from near-close samples.
- Hard-locked Endgame runtime scope to `5m,15m` and ignored saved/env timeframe overrides.
- Tightened the Endgame first checkpoint Polymarket price band for the local V1 path.

## v2.5.2 - 2026-07-01
- Added a final Endgame Polymarket price-band guard before fast FAK submit, reducing size on stale/unavailable final quotes and skipping fresh out-of-band markets.
- Changed Endgame overlap handling so only the longest enabled timeframe trades when multiple enabled timeframes for the same symbol close together.

## v2.5.1 - 2026-06-30
- Enforced Endgame share-unit sizing so FAK/FOK BUY submissions use configured shares directly without falling back through USD notional conversion.
- Restored Endgame V1 to the three legacy submit ticks while keeping symbol-specific near-base thresholds.

## v2.5.0 - 2026-06-29
- Hardened local Endgame fill readiness by allowing valid single-venue proxy direction when the peer venue sample is missing, retrying hot metadata prewarm, and lengthening fast submit outcome waits without retrying ambiguous FAK posts.
- Fixed MM Sport stale websocket book snapshots so stale books fall back to the FIFO websocket-gap path instead of feeding FIFO/front-ratio decisions.

## v2.4.8 - 2026-06-27
- Widened MM Sport full Polymarket rewards discovery to 20 pages and 2000 detail rows while keeping delta discovery bounded and cache-protected.
- Removed the stale MM Sport discovery detail-cap env surface from runtime docs/examples.

## v2.4.7 - 2026-06-26
- Restored local Premarket ladder controls and retained the local ladder bias percentages for Safe/Aggressive modes.
- Restored legacy Endgame V1 timing while keeping the RTDS, FAK, and Book99 CEX-depth sizing safeguards.
- Added MM Sport snapshot fallback handling so degraded discovery can recover from the local snapshot before falling back to CLOB rewards.

## v2.4.6 - 2026-06-17
- Hardened local secret handling so generated config/env files are written owner-only on Unix and existing `config.json` files are hardened on load.
- Stopped serializing env-loaded private keys back into generated `config.json` while preserving compatibility with existing configs.
- Made `manual_bot` fail closed by default unless a manual/admin token is configured or loopback unauthenticated mode is explicitly enabled.
- Enforced HTTPS for configured remote alpha/relayer URLs by default and added remote EVcurve payload bounds validation.

## v2.4.5 - 2026-06-16
- Added a cheap `/bot/liveness` admin endpoint for external supervisors.
- Changed fatal runtime panics to exit the bot process instead of leaving a half-alive async runtime.

## v2.4.3 - 2026-06-15
- Disabled EVSnipe pre-hit entries during the final 4 hours before market cutoff while keeping confirm-hit entries active.

## v2.4.2 - 2026-06-13
- Hard-disabled the retired MM Sport remote depth-skip Alpha gate so saved/generated env values cannot shrink the quote universe.
- Removed the retired MM Sport depth-skip Alpha env surface from runtime examples and docs.

## v2.4.1 - 2026-06-12
- Fixed MM Sport rewards discovery so skipped Polymarket reward cursor pages do not shrink the discovered market universe.
- Added stable last-good market cache handling for degraded MM Sport discovery responses.
- Changed MM Sport live-guard prune recovery to use debounced delta discovery repairs instead of repeated full discovery sweeps.

## v2.4.0 - 2026-06-12
- Added the local vendor Polymarket SDK websocket lifecycle fix.
- Updated MM Sport runtime defaults for higher sports market throughput, restored quote expiry override defaults to 65/185 seconds, and removed the stale desktop sport market cap surface.
- Upgraded the direct `reqwest` dependency to remove the expired `rustls-pemfile` audit exception.

## v2.3.6 - 2026-05-14
- Changed EVSnipe local market discovery to use the dedicated Polymarket Hit Price tag so daily, weekly, and monthly 7-symbol hit-price ladders are found without broad crypto paging.

## v2.3.4 - 2026-05-14
- Added the builder fee disclosure to runtime docs and env templates.
- Includes MM Sport live-guard market pruning from `strategy-changelog.md` so stale live sports markets can recover without restarting the bot.

## v2.3.0 - 2026-05-11
- Added MM 2.0 max quote share caps for Sport and Non-S routes.
- Added MM 2.0 entry price mode so BUY entries can use passive one-tick-behind pricing or current best-bid pricing.

## v2.2.9 - 2026-05-08
- Restored fast EOA/Proxy/Safe limit BUY submission by avoiding cold CLOB `/balance-allowance` fee-sizing probes on the hot path.
- Kept Deposit Wallet BUY collateral readiness on the explicit pUSD balance/allowance path while avoiding duplicate fee preflight checks.
- Hardened `/balance-allowance` 429 cooldown and batch fallback detection so rate-limited balance checks do not fan out into noisy single-order retries.

## v2.2.6 - 2026-05-07
- Added shared `/balance-allowance` 429 backoff so concurrent BUY sizing checks reuse a fresh cached pUSD snapshot instead of spamming CLOB.
- Skipped per-order single fallback after batch placement fails on `/balance-allowance` rate limits.

## v2.2.5 - 2026-05-06
- Fixed Deposit Wallet CLOB balance/allowance parsing so runtime readiness uses the normalized CLOB collateral payload correctly.
- Prepared the runtime branch for the v2.2.5 desktop and Linux UI release.

## v1.1.2 - 2026-04-13
- Added share-sized execution mode for `endgame_sweep_v1` and `sessionband_v1`.
- Refresh live wallet snapshots before merge sweeps and persist wallet snapshot/activity tables in `tracking.db`.
- Added MM Sport wallet snapshot fallback for exit inventory when local tracked inventory lags live balances.
- Tightened settlement auto-trigger defaults:
  - redeemable condition threshold `5`
  - mergeable pair-condition threshold `5`
  - available-ratio trigger `0.50`
  - cooldown unchanged at `900s`
