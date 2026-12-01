# EVPoly Desktop Changelog

## 2.7.0 — 2026-12-01

- Wallet setup supports every Polymarket wallet type: Deposit Wallet (signature type 3), Proxy (1), Safe (2) and EOA (0). New profiles default to Deposit Wallet, Polymarket's default since May 2026; existing profiles keep their saved type. EVPoly still only imports an existing account's private key and never creates wallets.
- Deposit Wallet profiles take the wallet address from polymarket.com in any letter case; the app saves it in EIP-55 checksum form and passes it to the runtime as `POLY_DEPOSIT_WALLET_ADDRESS` with `POLY_SIGNATURE_TYPE=3`. A mixed-case address with a wrong checksum is rejected as a likely typo.
- Setup and import screens give short per-type guidance: where to copy the address and export the key, and that the bot sets any missing trading approvals itself when it starts (runtime `EVPOLY_AUTO_APPROVE`, default on; no app switch). Smart wallets (Deposit, Proxy, Safe) need the Relayer API key (polymarket.com -> Settings -> API Keys) for this and for automatic redeem, merge and wrap; an EOA needs a little POL for gas.
- Setup Doctor checks that the deposit wallet address is present, valid and not the signer address, normalizes address case, warns when a smart wallet has no Relayer API key, and runs the bundled runtime's `--wallet-check` (no orders, no transactions) to show ready, setup incomplete (missing approvals, which the bot sets at its next start) or error. The check only runs while the bot is stopped; while a bot runs, Doctor shows a short "skipped: bot running" note instead of starting a second runtime. Runtime errors (for example a Relayer API key address that is not the signer) are shown next to missing approvals. An older runtime without the check is shown as "check not available".
- Retired strategy surfaces are removed: the hidden Endgame, EVCurve, S-Band and MM Rewards entries, their settings, editor panels and env writers, and the unused Dashboard page. Saved profiles keep them off (the env guard that forces the old toggles false and strips alpha/remote keys stays), and the active strategy count no longer counts an old EVCurve toggle. The symbol list loads from the EVSnipe list (old profiles fall back to the Endgame list).
- EVSnipe: the "Strike Window (%)" input is removed because the runtime ignores it (the strike range is fixed at 20%); Max Days To Expiry stays.
- Premarket and MM 2.0 descriptions match the 2.7.0 runtime: Premarket places a fixed Up/Down ladder about 4 minutes before 5m, 15m, 1h and 4h markets open; MM 2.0 no longer mentions Alpha risk gating. The weekend toggle tooltip names Premarket only.
- Portfolio value, positions, activity and wallet sync move from the retired Data API v1 (HTTP 410 since 2 Nov 2026) to the Data API v2 routes.
- Official deposit (bridge) addresses are only requested for the wallet the bot trades from, never the signer address of a smart wallet.
- Removed dead Magic-era leftovers (the unused `magic_managed_profile` flag and the old Magic wallet plan document).
- Bumped the desktop app/updater version to 2.7.0.

## 2.6.3 — 2026-09-18

- Remove Alpha and EVPOLY hosted onboarding/signing dependencies. Use direct Polymarket discovery and local private-key signing.
- Retire Endgame and EVCurve for new and existing profiles. Preserve Hit-only EVSnipe, builder attribution and license.
- Desktop/Linux use private-key import only, remove Magic creation and the fee banner, and retain the release update banner.
- Gasless approvals, merge and redeem now require user-owned Polymarket relayer API credentials.

## UI-v2.6.2 - 2026-07-22
- Bumped desktop app/updater version to 2.6.2.
- Repinned the bundled runtime sidecar to runtime `v2.6.2` (`10eb5b5`) with nullable/missing Polymarket market-tag handling and refreshed patch dependencies.

## UI-v2.6.1 - 2026-07-07
- Bumped desktop app/updater version to 2.6.1.
- Fixed imported sigType 3 deposit-wallet start/restart so Magic reconcile remains enabled only for Magic-created profiles.
- Repinned the bundled runtime sidecar to runtime `v2.6.1` (`1f58638`).

## UI-v2.5.6 - 2026-07-03
- Bumped desktop app/updater version to 2.5.6.
- Repinned the bundled runtime sidecar to runtime `v2.5.6` (`0e8f926`) with restored Endgame direct submit behavior, t0-only 5m overlap skip, and default MM Sport market blocklist keywords.

## UI-v2.5.5 - 2026-07-02
- Bumped desktop app/updater version to 2.5.5.
- Repinned the bundled runtime sidecar to runtime `v2.5.5` (`dfebd4f`) with quarter-cent Polymarket tick-size support.

## UI-v2.5.2 - 2026-07-01
- Bumped desktop app/updater version to 2.5.2.
- Repinned the bundled runtime sidecar to runtime `v2.5.2` (`cdcd646`) with the final Endgame Polymarket price-band guard and longest-enabled-timeframe overlap handling.

## UI-v2.5.1 - 2026-06-30
- Bumped desktop app/updater version to 2.5.1.
- Repinned the bundled runtime sidecar to runtime `v2.5.1` (`3eb4fac`) with enforced Endgame share-unit sizing and the legacy t0/t1/t2 Endgame schedule.

## UI-v2.5.0 - 2026-06-29
- Bumped desktop app/updater version to 2.5.0.
- Repinned the bundled runtime sidecar to runtime `v2.5.0` (`8f98513`) with hardened local Endgame fill readiness, the MM Sport stale-book FIFO fallback, and the current Endgame t0/t1/t2 timing.

## UI-v2.4.8 - 2026-06-27
- Bumped desktop app/updater version to 2.4.8.
- Repinned the bundled runtime sidecar to runtime `v2.4.8` (`85c48f4`) with wider MM Sport full rewards discovery, bounded delta discovery, and cache-protected rewards API fallback.
- Removed stale ignored MM Sport discovery env keys from the generated desktop env template.

## UI-v2.4.7 - 2026-06-26
- Bumped desktop app/updater version to 2.4.7.
- Repinned the bundled runtime sidecar to runtime `v2.4.7` (`ba7a56a`) with restored Premarket ladder controls, legacy Endgame timing with RTDS/FAK/CEX-depth safeguards, and MM Sport discovery snapshot fallback.
- Added portfolio/performance share-card updates and restored editable Premarket Safe/Aggressive ladder bias controls.

## Local - 2026-06-25
- Repinned the local desktop sidecar build to runtime `31f7115`, preserving the pUSD balance/allowance fallback cache during MM Sport and Endgame collateral backoff.
- Repinned the local desktop sidecar build to runtime `a8b94da`, bypassing synchronous pUSD collateral preflight for Endgame and EVSnipe fast FAK BUY submits while preserving it for resting BUY flows.
- Repinned the local desktop sidecar build to the local runtime commit `eaa14ae`, restoring legacy Endgame V1 timing with RTDS, FAK, and Book99 CEX-depth sizing for local testing.

## UI-v2.4.6 - 2026-06-17
- Bumped desktop app/updater version to 2.4.6.
- Repinned the bundled runtime sidecar to runtime `v2.4.6` (`e02c283`) with local secret hardening, fail-closed manual API auth, HTTPS-only remote URL defaults, and remote EVcurve payload validation.

## UI-v2.4.5 - 2026-06-16
- Bumped desktop app/updater version to 2.4.5.
- Repinned the bundled runtime sidecar to runtime `v2.4.5` (`4921f7d`) with fatal-panic exit and the cheap `/bot/liveness` admin endpoint.
- Added desktop bot watchdog recovery for wedged sidecars, using `/bot/liveness` every 30 seconds with restart-loop protection.

## UI-v2.4.3 - 2026-06-15
- Bumped desktop app/updater version to 2.4.3.
- Repinned the bundled runtime sidecar to runtime `v2.4.3` (`7086e95`) with the EVSNIPE pre-hit cutoff guard.
- Humanized Magic Core bridge provisioning failures during desktop Magic wallet creation.
- Fixed the desktop Magic finish bridge payload so SaaS no longer rejects it for unexpected request fields.

## UI-v2.4.2 - 2026-06-13
- Bumped desktop app/updater version to 2.4.2.
- Repinned the bundled runtime sidecar to runtime `v2.4.2` (`9f26297`) with the MM Sport retired depth-skip Alpha gate hard-disabled.

## UI-v2.4.1 - 2026-06-12
- Bumped desktop app/updater version to 2.4.1.
- Repinned the bundled runtime sidecar to runtime `v2.4.1` (`46a5afa`) with MM Sport rewards discovery, stable cache, and live-guard delta repair fixes.

## UI-v2.3.6 - 2026-05-14
- Bumped desktop app/updater version to 2.3.6.
- Repinned the bundled runtime sidecar to runtime `v2.3.6` (`822b03f`) with EVSnipe Hit Price discovery.

## UI-v2.3.4 - 2026-05-14
- Added the Home builder fee disclosure banner.
- Bumped desktop app/updater version to 2.3.4.
- Repinned the bundled runtime sidecar to runtime `v2.3.4` (`0eb6f36`).

## UI-v2.3.3 - 2026-05-13
- Bumped desktop app/updater version to 2.3.3.
- Repinned the bundled runtime sidecar to runtime `v2.3.3` (`99f7164`).

## UI-v2.3.1 - 2026-05-11
- Added an MM 2.0 Entry Price control for Passive vs Best Bid mode.
- Bumped desktop app/updater version to 2.3.1.

## UI-v2.2.9 - 2026-05-08
- Bumped desktop app/updater version to 2.2.9.
- Repinned the bundled runtime sidecar to runtime v2.2.9 with the BUY hot-path balance-allowance performance fix.

## UI-v2.2.6 - 2026-05-07
- Scoped overview PnL, latency, and liquidity rewards to the active desktop profile/wallet, and cleaned the rewards unavailable state for wallets without reward access.
- Fixed Deposit Wallet allowance parsing and gated Deposit Wallet starts until the API bridge reports approval readiness.
- Clarified the live-profile control label when another profile bot is already running.
- Fixed MM 2.0 route cap normalization so Dual route migrates stale Sport-only or Non-S-only caps back to `50/50`, and Home route buttons save the route-default caps.
- Added MM 2.0 Sport / Non-S sizing profiles in desktop config and settings UI.
- Added a desktop runtime patch for Non-S sizing overrides that fall back to Sport values and apply only to fresh BUY sizing plus BUY-side ratio hygiene.
- Added Endgame Tick Split controls to the desktop strategy editor.
- Added a desktop runtime patch that backs off `/balance-allowance` 429s and skips noisy single-order fallback after balance rate limits.

## UI-v2.2.5 - 2026-05-06
- Bumped desktop app/updater version to 2.2.5.

## UI-v2.1.0 - 2026-04-29
- Added MM 2.0 inventory-exit max-loss control and Tauri config mapping.
- Bumped desktop app/updater version to 2.1.0.

## UI-v2.0.1 - 2026-04-28
- Updated the Home strategy rail UI to match the hosted platform controls.
- Hid MM Rewards from the visible strategy list.
- Merged MM 2.0 filters and inventory exit controls into one compact panel.
- Displayed available balance in pUSD.

## UI-v1.1.2 - 2026-04-13
- Repinned the bundled EVPoly runtime sidecar to runtime `v1.1.2` (`feabdb0`).
- Inherits runtime `v1.1.2` behavior changes:
  - share-sized endgame and sessionband execution support
  - wallet snapshot refresh before merge sweeps
  - MM Sport exit inventory fallback to wallet snapshots
  - more aggressive redeem/merge auto-trigger defaults with unchanged `900s` cooldown
