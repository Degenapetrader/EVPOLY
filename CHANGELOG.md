# EVPoly Linux Changelog

## 2.7.0 — 2026-12-01

- Wallet setup supports every Polymarket wallet type: Deposit Wallet (signature type 3), Proxy (1), Safe (2) and EOA (0). New profiles default to Deposit Wallet, Polymarket's default since May 2026; existing profiles keep their saved type. EVPoly still only imports an existing account's private key and never creates wallets.
- Deposit Wallet profiles take the wallet address from polymarket.com in any letter case; the app saves it in EIP-55 checksum form and passes it to the runtime as `POLY_DEPOSIT_WALLET_ADDRESS` with `POLY_SIGNATURE_TYPE=3`. A mixed-case address with a wrong checksum is rejected as a likely typo.
- Setup and import screens give short per-type guidance: where to copy the address and export the key, and the Relayer API key (polymarket.com -> Settings -> API Keys) that smart wallets need.
- Approvals: the bot sets any missing trading approvals itself when it starts, because it holds the wallet's key (runtime `EVPOLY_AUTO_APPROVE`, default on; the app has no toggle and does not write it). Setup, import, Doctor and wallet-check texts now say so: Deposit, Proxy and Safe wallets need the Relayer API key for the gasless approvals (and for redeem, merge, wrap), and an EOA needs a little POL for gas. The old "finish approvals on polymarket.com; EVPoly never sends approvals" copy is gone.
- Setup Doctor now checks Deposit Wallet profiles on Linux too: the deposit wallet address must be present, valid and not the signer address; address case is normalized; a missing Relayer API key is reported for Deposit, Proxy and Safe wallets. Doctor also runs the bundled runtime's `--wallet-check` (no orders, no transactions) to show ready, setup incomplete (missing approvals, plus any setup errors the runtime lists, such as a relayer key address that is not the signer) or error. An older runtime without the check is shown as "check not available".
- Setup Doctor runs `--wallet-check` only while the bot is stopped. While a bot is starting, running or stopping it shows a short "not run while bot runs" note instead (the running bot already set missing approvals at its start).
- Removed the retired strategy leftovers from the app: the hidden MM Rewards entry and its settings, the Endgame, EVCurve and S-Band settings, editor panels and the env keys the app still wrote for them (sizes, caps, timeframes, symbols, alpha tokens), and the unused Dashboard page and UI adapter module. The backend still forces the three retired runtime toggles off for old saved profiles. Saved symbol choices now come from EVSnipe's list, so an old Endgame list can no longer re-add a symbol.
- EVSnipe: removed the Strike Window (%) input, which the runtime ignored (it watches strikes within 20% of spot). Premarket and MM 2.0 summaries describe what they do (Premarket: two-sided fixed price ladder before a crypto Up/Down market opens; MM 2.0 no longer mentions the retired Alpha risk gating), and the weekend toggle tooltip names Premarket only.
- Portfolio value, positions, activity and wallet sync move from the retired Data API v1 (HTTP 410 since 2 Nov 2026) to the Data API v2 routes.
- Maker rewards on Home work for Deposit Wallet profiles (signature type 3), and the CLOB L2 request signature now covers the path only, as Polymarket documents.
- Official deposit (bridge) addresses are only requested for the wallet the bot trades from, never the signer address of a smart wallet.
- Removed dead Magic-era leftovers (the unused `magic_managed_profile` flag and the old Magic wallet plan document).
- Bumped the Linux app/updater version to 2.7.0 and refreshed the install guide's package file names.

## 2.6.3 — 2026-09-18

- Remove Alpha and EVPOLY hosted onboarding/signing dependencies. Use direct Polymarket discovery and local private-key signing.
- Retire Endgame and EVCurve for new and existing profiles. Preserve Hit-only EVSnipe, builder attribution and license.
- Desktop/Linux use private-key import only, remove Magic creation and the fee banner, and retain the release update banner.
- Gasless approvals, merge and redeem now require user-owned Polymarket relayer API credentials.

## Linux-v2.6.2 - 2026-07-22
- Bumped Linux app/updater version to 2.6.2.
- Repinned the bundled runtime sidecar to runtime `v2.6.2` (`10eb5b5`) with nullable/missing Polymarket market-tag handling and refreshed patch dependencies.

## Linux-v2.6.1 - 2026-07-07
- Bumped Linux app/updater version to 2.6.1.
- Fixed imported sigType 3 deposit-wallet start/restart so Magic reconcile remains enabled only for Magic-created profiles.
- Repinned the bundled runtime sidecar to runtime `v2.6.1` (`1f58638`).

## Linux-v2.5.6 - 2026-07-03
- Bumped Linux app/updater version to 2.5.6.
- Repinned the bundled runtime sidecar to runtime `v2.5.6` (`0e8f926`) with restored Endgame direct submit behavior, t0-only 5m overlap skip, and default MM Sport market blocklist keywords.

## Linux-v2.5.5 - 2026-07-02
- Bumped Linux app/updater version to 2.5.5.
- Repinned the bundled runtime sidecar to runtime `v2.5.5` (`dfebd4f`) with quarter-cent Polymarket tick-size support.

## Linux-v2.5.2 - 2026-07-01
- Bumped Linux app/updater version to 2.5.2.
- Repinned the bundled runtime sidecar to runtime `v2.5.2` (`cdcd646`) with the final Endgame Polymarket price-band guard and longest-enabled-timeframe overlap handling.

## Linux-v2.5.1 - 2026-06-30
- Bumped Linux app/updater version to 2.5.1.
- Repinned the bundled runtime sidecar to runtime `v2.5.1` (`3eb4fac`) with enforced Endgame share-unit sizing and the legacy t0/t1/t2 Endgame schedule.

## Linux-v2.5.0 - 2026-06-29
- Bumped Linux app/updater version to 2.5.0.
- Repinned the bundled runtime sidecar to runtime `v2.5.0` (`8f98513`) with hardened local Endgame fill readiness, the MM Sport stale-book FIFO fallback, and the current Endgame t0/t1/t2 timing.

## Linux-v2.4.8 - 2026-06-27
- Bumped Linux app/updater version to 2.4.8.
- Repinned the bundled runtime sidecar to runtime `v2.4.8` (`85c48f4`) with wider MM Sport full rewards discovery, bounded delta discovery, and cache-protected rewards API fallback.
- Removed stale ignored MM Sport discovery env keys from the generated Linux env template.

## Linux-v2.4.7 - 2026-06-26
- Bumped Linux app/updater version to 2.4.7.
- Repinned the bundled runtime sidecar to runtime `v2.4.7` (`ba7a56a`) with restored Premarket ladder controls, legacy Endgame timing with RTDS/FAK/CEX-depth safeguards, and MM Sport discovery snapshot fallback.
- Ported the portfolio/performance share-card updates and restored editable Premarket Safe/Aggressive ladder bias controls.

## Linux-v2.4.6 - 2026-06-17
- Bumped Linux app/updater version to 2.4.6.
- Repinned the bundled runtime sidecar to runtime `v2.4.6` (`e02c283`) with local secret hardening, fail-closed manual API auth, HTTPS-only remote URL defaults, and remote EVcurve payload validation.

## Linux-v2.4.5 - 2026-06-16
- Bumped Linux app/updater version to 2.4.5.
- Repinned the bundled runtime sidecar to runtime `v2.4.5` (`4921f7d`) with fatal-panic exit and the cheap `/bot/liveness` admin endpoint.
- Added Linux bot watchdog recovery for wedged sidecars, using `/bot/liveness` every 30 seconds with restart-loop protection.
- Fixed active-profile bot state reporting so unattributed running processes are not shown as the active profile's bot.

## Linux-v2.4.3 - 2026-06-15
- Bumped Linux app/updater version to 2.4.3.
- Repinned the bundled runtime sidecar to runtime `v2.4.3` (`7086e95`) with the EVSNIPE pre-hit cutoff guard.
- Fixed the Linux Magic finish bridge payload so SaaS no longer rejects it for unexpected request fields.
- Fixed Linux Magic wallet profile saves so the provisioned signer credentials are not overwritten.

## Linux-v2.4.2 - 2026-06-13
- Bumped Linux app/updater version to 2.4.2.
- Repinned the bundled runtime sidecar to runtime `v2.4.2` (`9f26297`) with the MM Sport retired depth-skip Alpha gate hard-disabled.

## Linux-v2.4.1 - 2026-06-12
- Bumped Linux app/updater version to 2.4.1.
- Repinned the bundled runtime sidecar to runtime `v2.4.1` (`46a5afa`) with MM Sport rewards discovery, stable cache, and live-guard delta repair fixes.

## Linux-v2.4.0 - 2026-06-12
- Bumped Linux app/updater version to 2.4.0.
- Repinned the bundled runtime sidecar to runtime `v2.4.0` (`defe47b`).
- Includes the MM Sport throughput/default tuning and desktop sport market cap cleanup from the v2.4.0 runtime.

## Linux-v2.3.6 - 2026-05-14
- Bumped Linux app/updater version to 2.3.6.
- Repinned the bundled runtime sidecar to runtime `v2.3.6` (`822b03f`) with EVSnipe Hit Price discovery.

## Linux-v2.3.5 - 2026-05-14
- Added the MM 2.0 Non-S Active Hours controls to the Linux Strategy Settings UI.
- Aligned Linux MM 2.0 defaults with the desktop app, including Best Bid entry, quote-share caps, FIFO, and hidden pUSD cap controls.
- Hid SessionBand in the Linux strategy list and kept it disabled by default.
- Bumped Linux app/updater version to 2.3.5.

## Linux-v2.3.4 - 2026-05-14
- Added the Home builder fee disclosure banner.
- Bumped Linux app/updater version to 2.3.4.
- Repinned the bundled runtime sidecar to runtime `v2.3.4` (`0eb6f36`).

## Linux-v2.3.3 - 2026-05-13
- Bumped Linux app/updater version to 2.3.3.
- Repinned the bundled runtime sidecar to runtime `v2.3.3` (`99f7164`).

## Linux-v2.3.1 - 2026-05-11
- Added an MM 2.0 Entry Price control for Passive vs Best Bid mode.
- Bumped Linux app/updater version to 2.3.1.

## Linux-v2.2.9 - 2026-05-08
- Bumped Linux app/updater version to 2.2.9.
- Repinned the bundled runtime sidecar to runtime v2.2.9 with the BUY hot-path balance-allowance performance fix.

## Linux-v2.2.6 - 2026-05-07
- Ported desktop Deposit Wallet allowance parsing, start approval gating, profile-scoped overview metrics, and live-profile label fixes.
- Added MM 2.0 Sport / Non-S sizing profiles in desktop config and settings UI.
- Added a desktop runtime patch for Non-S sizing overrides that fall back to Sport values and apply only to fresh BUY sizing plus BUY-side ratio hygiene.
- Added a runtime patch that backs off `/balance-allowance` 429s and skips noisy single-order fallback after balance rate limits.

## Linux-v2.2.5 - 2026-05-06
- Bumped Linux app/updater version to 2.2.5.

## Linux-v2.1.0 - 2026-04-29
- Added MM 2.0 inventory-exit max-loss control and Tauri config mapping.
- Bumped Linux app/updater version to 2.1.0.

## Linux-v2.0.1 - 2026-04-28
- Updated the Home strategy rail UI to match the hosted platform controls.
- Hid MM Rewards from the visible strategy list.
- Merged MM 2.0 filters and inventory exit controls into one compact panel.
- Displayed available balance in pUSD.

## Linux-v1.1.2 - 2026-04-13
- Repinned the bundled EVPoly runtime sidecar to runtime `v1.1.2` (`feabdb0`).
- Inherits runtime `v1.1.2` behavior changes:
  - share-sized endgame and sessionband execution support
  - wallet snapshot refresh before merge sweeps
  - MM Sport exit inventory fallback to wallet snapshots
  - more aggressive redeem/merge auto-trigger defaults with unchanged `900s` cooldown
