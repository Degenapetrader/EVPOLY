# EVPoly

EVPoly is a Rust trading engine for Polymarket with multiple strategy loops, shared arbiter/risk enforcement, persistent tracking (`tracking.db`), remote alpha integrations, and a standalone manual execution API.

**Hosted option:** [EVPLUS](https://www.evplus.ai/) runs a Polymarket trading bot for you 24/7, no server needed, from your own wallet with a trade-only key that cannot withdraw. Its last 30 days, after fees and losses included, are public on the [Track Record](https://www.evplus.ai/track-record).

Work best on VULTR VPS, Recommended 2 vCPU and 4GB RAM, server Amsterdam

$300 free credit: https://www.vultr.com/?ref=9750476

## Polymarket Referral

New to Polymarket? Create your account with EVPoly to support the project:

`https://polymarket.com/?r=EVPOLY`

Use the referral link before creating a new Polymarket account. Existing users likely cannot retroactively apply it through the bot or by importing a private key.

## License
This repository is source-available, non-commercial.

- You can use, modify, and share it for non-commercial use.
- You cannot sell it, offer it as paid SaaS/service, or use it for commercial profit without a separate commercial license.

Licensed under [PolyForm Noncommercial 1.0.0](LICENSE).

## Strategy Set
- `premarket_v1`
- `endgame_sweep_v1` (retired)
- `evcurve_v1` (retired)
- `sessionband_v1` (disabled)
- `evsnipe_v1`
- `mm_sport_v1` (MM 2.0)

## Current Default Runtime Profile
- Strategy toggles default ON: `premarket`, `evsnipe`
- Strategy toggles default OFF: `mm_sport`; Endgame, EVCurve and SessionBand cannot be enabled
- Default symbols (`premarket`): `BTC,ETH,SOL,XRP`
- Default symbols (`evcurve`, `sessionband`): `BTC,ETH,SOL,XRP`
- Default symbols (`endgame`, `evsnipe`): `BTC,ETH,SOL,XRP,DOGE,BNB,HYPE`

Defaults are defined by runtime config loaders and reflected in `.env.example` / `.env.full.example`.

## Docs
### Per-strategy guides
- [Premarket v1](docs/premarket_v1.md)
- [Endgame Sweep v1](docs/endgame_sweep_v1.md)
- [EVcurve v1](docs/evcurve_v1.md)
- [S-Band v1](docs/sessionband_v1.md)
- [EVSnipe v1](docs/evsnipe_v1.md)
- [MM 2.0](docs/mm_sport_v1.md)

### Ops guides
- [Manual endpoint guide](docs/manual_endpoint_guide.md)
- [Setup Doctor](docs/setup_doctor.md)
- [Strategy combo guide](docs/strategy_combos.md)
- [Public V2 migration guide](docs/public_v2_migration.md)

## Quick Start
1. Install dependencies:
   `git tmux sqlite3 python3 python3-pip python3-venv build-essential pkg-config libssl-dev curl`
2. Install Rust:
   `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y`
3. Build:
   `cargo build --release --bin polymarket-arbitrage-bot`
4. Create env file:
   `cp .env.example .env`
5. Fill wallet fields (see [Wallet Setup](#wallet-setup)) and strategy base sizes in `.env`.
6. Check the wallet setup (no orders, no transactions):
   `./target/release/polymarket-arbitrage-bot --wallet-check`
7. Start:
   `./ev start live`

## Wallet Setup
EVPoly imports the wallet of your existing Polymarket account. It never creates a wallet. Create and fund the account, deposit and withdraw on polymarket.com. The bot sets the trading approvals itself (see step 4).

| Wallet type | `POLY_SIGNATURE_TYPE` | Who has it | Address field |
| --- | --- | --- | --- |
| Deposit Wallet | `3` | Default for Polymarket account wallets deployed on or after 4 May 2026 | `POLY_DEPOSIT_WALLET_ADDRESS` (`POLY_FUNDER_WALLET_ADDRESS` is an accepted alias) |
| Proxy (Magic) | `1` | Legacy email/Google sign-ups | `POLY_PROXY_WALLET_ADDRESS` |
| Safe | `2` | Legacy MetaMask/Rabby sign-ups | `POLY_PROXY_WALLET_ADDRESS` |
| EOA | `0` | EOAs that Polymarket allowlisted for trading | none |

All four types sign Polymarket Protocol V2 orders. `.env.example` starts new profiles on type `3`; an existing `.env` keeps the type it already sets.

1. **Wallet address.** On polymarket.com, open the profile menu and copy your account wallet address. That is the Deposit, Proxy or Safe wallet that holds your pUSD. Any hex case is accepted.
2. **Private key.** `POLY_PRIVATE_KEY` is the key of the signer (owner) of that wallet:
   - Email (Magic) accounts: while signed in to polymarket.com, open `https://reveal.magic.link/polymarket` and reveal the key (Polymarket Help Center: "How do I export my key?").
   - MetaMask, Rabby or another external wallet: the signer is that wallet; export its private key from the wallet app.
   - The key controls all funds in the account. It stays on this machine. Polymarket never asks for it; never share it.
3. **Relayer API key** (needed for types 1, 2 and 3). On polymarket.com go to Settings -> API Keys -> Relayer API Keys (`https://polymarket.com/settings?tab=api-keys`) and create a key. Set `RELAYER_API_KEY` to the key and `RELAYER_API_KEY_ADDRESS` to the signer address shown with it (a different address is reported as a setup error). It pays for gasless on-chain actions: missing approvals, V1 redeem, merge and pUSD wrap, including the Deposit Wallet relayer batch. Placing orders does not need it.
4. **Approvals are automatic.** At startup the bot reads every trading approval and sends only the missing ones itself, because it holds the wallet's key: pUSD for the Polymarket V2 Exchange, CTF Exchange, Neg Risk CTF Exchange and both neg-risk adapters (`0xd91E...` and `0xadA2...`), Conditional Tokens for both exchanges and both adapters, and the PositionManager for the V2 Exchange. A Deposit Wallet sends them in one gasless relayer batch and a Proxy or Safe wallet in one gasless relayer request (both need the relayer key from step 3). An EOA sends them as normal transactions from its own address and needs a little POL for gas (the ten approvals estimated about 535k gas, roughly 0.15-0.3 POL at 1 Dec 2026 Polygon gas prices); without enough POL it skips them and logs a warning. Without the relayer key or POL the bot keeps running and trades wherever the approvals already exist. `EVPOLY_AUTO_APPROVE=false` turns this off (check and warn only).
5. **Winnings.** Winning Protocol V2 positions are collected by Polymarket's AutoRedeemer (`0xa1200000d0002264C9a1698e001292D00E1b00af`). The bot does not count them as lost or redeemed at 0 while they wait.
6. **Check the setup:**

```bash
./target/release/polymarket-arbitrage-bot --wallet-check
```

It reads the same env as a normal start (`.env` and process env; `config.json` only when it exists, and it never creates it), places no orders, sends no transactions or approvals, writes no files, takes no locks (it can run while the bot runs), never prints secrets, and prints one JSON line:

```json
{"ok":true,"version":"2.7.0","wallet_type":"deposit","signer":"0x...","funder":"0x...","clob_auth":"ok","collateral_usd":100.0,"approvals":{"complete":true,"missing":[]},"relayer_key":"present","errors":[]}
```

Exit code `0` = ready, `2` = runs but setup is incomplete (missing approvals, a Deposit/Proxy/Safe wallet without a relayer key, or a `RELAYER_API_KEY_ADDRESS` that is not the signer address, listed in `errors`), `1` = error (bad config or CLOB auth failed). Missing approvals are sent by the bot at its next start. The desktop apps run the same check through their bundled bot (`evpoly-bot --wallet-check`).

## Market Data and Settlement
- No Chainlink key, Chainlink client or relay is needed. Polymarket publishes the Chainlink start and final prices of each crypto Up/Down market itself.
- Polymarket RTDS is no longer used (removed in 2.7.0). Its only user was the Endgame oracle guard, and Endgame stays retired. The `EVPOLY_ENDGAME_RTDS_*` env keys are gone.
- Crypto Up/Down markets (5m, 15m, 1h, 4h, daily) resolve on the Chainlink 60-second TWAP stream: Up when the final value is greater than or equal to the start value (a tie is Up).
- Discovery uses Polymarket's current slugs for BTC, ETH, SOL, XRP, DOGE, BNB and HYPE: `<sym>-updown-1h-<hour start>`, `<sym>-updown-4h-<start>` (4h windows start at 00/04/08/12/16/20 ET) and `<sym>-updown-1d-<12:00 ET start>` (daily windows run 12:00 ET to 12:00 ET, 23 or 25 hours on DST weekends). The older `<asset>-up-or-down-...` slugs are tried as a fallback.
- Settlement: the CLOB winner flags decide first. If they are late, the bot uses Polymarket's own result from Gamma (final `outcomePrices` once resolved, else the published `finalPrice` vs `priceToBeat`). Exchange candles (Binance/Coinbase) are never used for Up/Down settlement; without an answer the bot keeps waiting. EVSnipe hit-price markets are not part of this fallback.

## Runtime Control (Required)
Use `./ev` for bot lifecycle control. Do not run live bot with direct `cargo run` for the main runtime.

`./ev` handles release build checks, tmux session management, `.env` loading, disk-guard pruning, wallet-sync worker management, and managed auto-restart.

## Useful Commands
- `./ev start live`
- `./ev start dry`
- `./ev restart live`
- `./ev status`
- `./ev logs 200`
- `./ev stop`
- `./ev autorestart status`
- `./ev autorestart on 6h`
- `./ev autorestart off`
- `./ev autorestart run-now`
- `./scripts/doctor.sh`
- `./scripts/bootstrap_oss.sh`

## Environment Files
- `.env.example`: minimal runtime template.
- `.env.full.example`: full env surface reference.
- `.env`: local runtime secrets/overrides (not committed).

Validate env coverage:
```bash
bash scripts/verify_env_coverage.sh --env-file .env
```

## Signer and Discovery Defaults
- Order posting uses local CLOB V2 SDK signing with the official EVPOLY builder code built in.
- Builder fees apply to all trades: 0.1% on both taker and maker fills.
- Leave `POLY_BUILDER_CODE` blank unless you are intentionally testing an advanced override.
- Builder fee rates are not configured locally. The CLOB validates the builder code and applies the active server-side rates at match time.
- Orders use Polymarket Protocol V2 signing for all four wallet types (see [Wallet Setup](#wallet-setup)).
- Gasless Proxy/Safe/Deposit wallet actions (missing approvals, V1 redeem, merge, pUSD wrap) require the user's own `RELAYER_API_KEY` and `RELAYER_API_KEY_ADDRESS` from [Polymarket](https://polymarket.com/settings?tab=api-keys). These are separate from locally derived CLOB trading credentials. The bot sends missing approvals itself at startup (`EVPOLY_AUTO_APPROVE`, default on); an EOA pays their gas in POL.
- Discovery queries Polymarket directly. Premarket uses its existing local ladder policy; EVSnipe retains its existing Hit-market strategy.
- Alpha hosts, EVPOLY AWS onboarding/signing and api-web/Magic wallet creation are no longer used. Import your existing signer private key; keep its matching wallet mode and funder address.
- Endgame and EVCurve are retired, including for saved profiles. SessionBand remains disabled. Existing positions retain the existing close/redeem paths.

## Setup Doctor
Run `python3 scripts/setup_doctor.py --env-file .env` to check local wallet fields and optional gasless relayer credentials. It is advisory, reads only the env file and does not gate trading on EVPOLY service credentials. For a live check of CLOB auth, collateral and approvals use `--wallet-check` (see [Wallet Setup](#wallet-setup)).

## Manual Endpoint Service
Standalone HTTP API binary:
```bash
cargo run --release --bin manual_bot -- --bind 127.0.0.1 --port 8791 --token "$EVPOLY_MANUAL_BOT_TOKEN"
```

`manual_bot` requires `--token`, `EVPOLY_MANUAL_BOT_TOKEN`, or `EVPOLY_ADMIN_API_TOKEN`. Tokenless loopback access is disabled unless `EVPOLY_MANUAL_BOT_ALLOW_UNAUTH_LOCAL=true` is explicitly set for disposable local development.

Route details and payload examples:
- [docs/manual_endpoint_guide.md](docs/manual_endpoint_guide.md)

## Retention Cleanup
Install/update retention cron:
```bash
./scripts/install_evpoly_retention_cron.sh
```

Run cleanup now:
```bash
./scripts/evpoly_retention_cleanup.sh
```

## Development Checks
Run the same checks as CI before pushing:

```bash
cargo fmt --all -- --check
cargo check --all-targets
cargo test --all-targets --quiet
./scripts/security_audit.sh
```

## Runtime Data (Not Committed)
- `tracking.db`
- `events.jsonl`
- `history.toml`

## Contribution and Security
- [CONTRIBUTING.md](CONTRIBUTING.md)
- [SECURITY.md](SECURITY.md)
- [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)

## Strategy Change Rule
If strategy logic/risk/sizing/defaults change, update `strategy-changelog.md` in the same task/PR.

## Polymarket CLOB V2 migration notes

This local branch has been migrated for Polymarket CLOB V2 while preserving the six public EVPOLY strategy decision paths.

Runtime-level changes in this branch:

- Uses `polymarket_client_sdk_v2` with CLOB, CTF, WebSocket, Gamma, and Bridge features.
- Pins the Rust toolchain to `1.91.0` for the current Alloy/Rust SDK dependency floor.
- Defaults `POLY_CLOB_API_URL` to `https://clob.polymarket.com`; main2 is CLOB V2 only.
- Uses CLOB V2 order signing through the SDK; V2 signed orders carry `timestamp`, `metadata`, and `builder` through the SDK instead of legacy `nonce`, `feeRateBps`, and `taker` fields.
- Uses the built-in official builder code for V2 builder attribution. EVPOLY does not send local maker/taker fee bps on orders; Polymarket applies the active builder fee rates attached to that code at match time.
- Non-order relayer flows use locally signed payloads and user-owned Polymarket relayer API keys.
- Moves direct collateral contract checks to the pUSD collateral token address and uses the SDK V2 exchange addresses through `exchange_v2` where present.
- Replaces Gamma offset discovery with `/events/keyset` and `/markets/keyset`, using `after_cursor` / `next_cursor` and local skipping only for callers that still pass a legacy `offset` argument.

Operational cutover guidance:

1. Run read-only and dry-run tests against `https://clob.polymarket.com`.
2. Confirm pUSD balance and allowances before enabling live BUY orders.
3. Confirm order timing reports `builder_code_configured=true`; leave `POLY_BUILDER_CODE` blank unless overriding the built-in official code.
4. Confirm active builder fee rates from Polymarket, for example `/fees/builder-fees/<builderCode>`; scheduled fee changes may not be active immediately.
5. Stop live trading and cancel resting orders before the Polymarket V2 cutover window.
6. Keep main2 on the CLOB V2 API surface; the alpha service separately preserves SDK v1 compatibility for old clients.
