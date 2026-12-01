# EVPOLY Agent Notes

## Mandatory Update Rule

- If any strategy logic, checkpoint schedule, entry/exit behavior, risk gate, sizing, or strategy env defaults are changed, update `strategy-changelog.md` in the same task.
- Add a dated entry under `## Change Log` describing:
  - what changed,
  - which strategy/timeframe/symbol it affects,
  - key env or code path touched.

## Scope

Strategies include (minimum):
- `premarket_v1`
- `evsnipe_v1`
- `mm_sport_v1`

Endgame (`endgame_sweep_v1`), EVCurve (`evcurve_v1`) and SessionBand (`sessionband_v1`) were removed in 2.7.0. Their strategy ids stay in `src/strategy.rs` only so old `tracking.db` rows and reports keep their labels, and `ensure_strategy_entry_enabled` refuses new entries for them.

## Details: Low-Level AI Operating Guide

### 1) Mission
- Ship safe, minimal diffs.
- Preserve runtime behavior unless explicitly requested to change.
- Keep docs and env examples aligned with runtime.

### 2) Repo Map
- Main runtime: `src/main.rs`
- Premarket scheduler: `src/strategy_decider.rs`
- Strategy configs:
  - `src/config.rs` (global)
  - `src/evsnipe.rs`
  - `src/mm/mod.rs`
- Shared sizing policy: `src/size_policy.rs`
- Manual HTTP API: `src/bin/manual_bot.rs`
- Env templates: `.env.example`, `.env.full.example`
- Strategy behavior history: `strategy-changelog.md`

### 3) Current Runtime Defaults
- Strategy toggles:
  - ON: premarket, evsnipe
  - OFF: mm_sport
- Default symbols:
  - premarket: `BTC, ETH, SOL, XRP`
  - evsnipe: `BTC, ETH, SOL, XRP, DOGE, BNB, HYPE`

### 4) Known Combo Constraints
- `mm_sport_v1` should not be combined with heavy directional profiles until risk sizing is reviewed.
- See `docs/strategy_combos.md`.

### Runtime Control Rule
- Use `./ev` for runtime lifecycle (`start/restart/stop/status/logs/autorestart`) and do not run the live main bot using direct `cargo run`.

### 5) Remote Dependency Facts
- There is no remote alpha service: the `alpha_service` binary and every `EVPOLY_ALPHA_*` / remote alpha token were removed.
- Shared timeframe discovery: local, straight from Polymarket Gamma.
- EVSnipe discovery: local Gamma `hit-price` discovery; triggers come from its own Binance feed.
- Premarket: local deterministic ladder at the scheduled pre-open intent time.
- MM Sport:
  - the remote low-depth skip alpha is hard-disabled,
  - local runtime owns quote placement and inventory handling.
- Setup Doctor:
  - command: `python3 scripts/setup_doctor.py --env-file .env`
  - checks wallet fields and relayer manual fields
  - reports relayer fields as manual `needs_you` items and does not fake-generate them
  - is advisory only and should not be treated as a runtime gate

### 6) Required Work Sequence for Any Task
1. Run `git status --short`.
2. Inspect target code paths with `rg` and focused reads.
3. Implement only requested changes.
4. If strategy behavior/defaults changed, update `strategy-changelog.md`.
5. Run local CI-equivalent checks before push, in this order:
   - `cargo fmt --all -- --check`
   - `cargo check --all-targets`
   - `cargo test --all-targets --quiet`
   - `./scripts/security_audit.sh`
6. Re-check `git status --short` and diff.
7. Commit with clear scope message.

### 7) Editing Rules
- Do not revert unrelated user changes.
- Do not use destructive git commands.
- Keep comments concise and useful.
- Prefer consistency with existing architecture.

### 8) Manual Endpoint Facts
- Binary: `manual_bot`
- Auth headers:
  - `x-evpoly-manual-token`
  - `x-evpoly-admin-token`
- Open/close semantics:
  - `/manual/open` is BUY path
  - `/manual/close` is reduce-only SELL path
  - `tp_price` allowed for open only
- Full route guide: `docs/manual_endpoint_guide.md`

### 9) Definition of Done
- Requested changes implemented.
- Full local CI-equivalent suite passes.
- Docs updated when behavior/surface changed.
- Commit and push completed.
