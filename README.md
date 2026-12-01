# EVPoly Desktop

Cross-platform desktop app for the EVPoly trading bot. Built with Tauri v2 + React.

## Official Links

- Website: [https://www.evplus.ai/](https://www.evplus.ai/)
- X: [https://x.com/EVplusAI](https://x.com/EVplusAI)
- GitHub: [https://github.com/Degenapetrader/EVPOLY](https://github.com/Degenapetrader/EVPOLY)

## Local wallet setup

EVPoly never creates wallets. Import the private key of an existing Polymarket account and pick its wallet type:

- **Deposit Wallet** (default for new profiles; Polymarket's default since May 2026): paste the wallet address from the profile menu on polymarket.com. Any letter case works; it is saved in checksum form and passed to the runtime as `POLY_DEPOSIT_WALLET_ADDRESS` with `POLY_SIGNATURE_TYPE=3`.
- **Proxy Wallet** (older email/Google accounts) and **Safe Wallet** (older browser-wallet accounts): the wallet address is filled in from the private key on import.
- **EOA**: trades from the key's own address.

Existing profiles keep their saved wallet type. The bot sets any missing trading approvals itself when it starts, because it holds the wallet's key (there is no app setting for this). Smart wallets (Deposit, Proxy, Safe) need your own Polymarket `RELAYER_API_KEY` and `RELAYER_API_KEY_ADDRESS` (polymarket.com -> Settings -> API Keys): the bot sends their approvals gasless through the relayer and also uses it for redeem, merge and wrap; without it the bot trades only where approvals already exist. An EOA sends its approvals as normal transactions and needs a little POL for gas. CLOB trading credentials are derived locally. Alpha services, EVPOLY AWS onboarding/signing and the Magic/api-web wallet bridge are no longer used.

The retired Endgame, EVCurve, SessionBand and MM Rewards strategies are removed from the app; saved profiles keep them off. Premarket, Hit-only EVSnipe and MM 2.0 remain available. Builder attribution and license are unchanged.

## Setup Doctor

Use the `Doctor` button on Home when a profile looks incomplete or wallet details have changed.

Setup Doctor:
- checks the baseline setup fields a healthy EVPoly profile should have,
- validates the imported private key and derives wallet identity locally,
- checks the wallet address for the selected wallet type (present, valid, checksum form),
- reports manual-only items like relayer credentials as `needs_you`,
- while the bot is stopped, runs the bundled runtime's `--wallet-check` (no orders, no transactions) and shows ready, setup incomplete (for example missing approvals, which the bot sets at its next start) or error; while the bot runs it shows a short note instead,
- never blocks the bot from running.

See [docs/setup_doctor.md](./docs/setup_doctor.md) for user guidance and AI-helper notes.

## Ubuntu XFCE Install

For the noob-friendly Linux path, use the packaged Ubuntu installer instead of building from source.

- User install guide: [docs/linux-install.md](./docs/linux-install.md)
- Supported desktop target: `Ubuntu 24.04 XFCE x86_64`

## Restricted Jurisdictions

EVPoly is unavailable in certain restricted jurisdictions due to regulatory, sanctions, or platform restrictions. Use from restricted jurisdictions, or use of VPNs and proxies to bypass geographic restrictions, is prohibited.

- Terms: [TERMS_OF_SERVICE.md](./TERMS_OF_SERVICE.md)
- Policy: [RESTRICTED_JURISDICTIONS.md](./RESTRICTED_JURISDICTIONS.md)

## Prerequisites

- [Rust](https://rustup.rs/) (stable)
- [Node.js](https://nodejs.org/) >= 18
- Linux dev/build deps: `bash scripts/install-linux-system-deps.sh`

## Development

```bash
npm install
npm run tauri:dev
```

## Production Build

```bash
npm run tauri:build
```

Installers are output to `src-tauri/target/release/bundle/`.

## Sidecar Binary

The app bundles the EVPoly bot binary as a sidecar. Place the compiled bot binary at:

```
src-tauri/binaries/evpoly-bot-x86_64-unknown-linux-gnu    # Linux
src-tauri/binaries/evpoly-bot-x86_64-pc-windows-msvc.exe  # Windows
src-tauri/binaries/evpoly-bot-aarch64-apple-darwin         # macOS ARM
src-tauri/binaries/evpoly-bot-x86_64-apple-darwin          # macOS Intel
```

Build it from the repo root:

```bash
cargo build --release --bin polymarket-arbitrage-bot
cp target/release/polymarket-arbitrage-bot src-tauri/binaries/evpoly-bot-$(rustc -vV | grep host | cut -d' ' -f2)
```

## Release

Push to the desktop branch for Windows desktop releases, then create a UI tag:

```bash
git push origin desktop
git tag UI-v1.0.0
git push origin UI-v1.0.0
```

The GitHub workflow builds and publishes a **Windows NSIS installer (.exe)** on tag push.

### Fast Release Lane (Recommended for Hotfixes)

Before push/tag, run the fast gate locally:

```bash
INSTALL_DEPS=1 RUN_FRONTEND_BUILD=1 RUN_CARGO_CHECK=1 RUN_SMOKE=1 bash scripts/desktop-gate-fast.sh
```

You can also use hotfix tags:

```bash
git tag UI-hotfix-v1.0.13
git push origin UI-hotfix-v1.0.13
```

Both `UI-v*` and `UI-hotfix-v*` trigger the release workflow. The fast lane now builds EVPOLY sidecars once (in the installer job), instead of rebuilding in every preflight job.

### One-Click Windows Installer

- The installer target is NSIS (`.exe`) and includes WebView2 via `offlineInstaller` mode.
- The app bundles the EVPOLY bot as a Windows sidecar:
  - `src-tauri/binaries/evpoly-bot-x86_64-pc-windows-msvc.exe`
- Release pipeline auto-builds this sidecar from `Degenapetrader/EVPOLY` main during CI.

### One-Click Ubuntu Installer

- The Linux installer target is Debian (`.deb`) for `Ubuntu 24.04 XFCE x86_64`.
- The app bundles the EVPOLY bot as a Linux sidecar:
  - `src-tauri/binaries/evpoly-bot-x86_64-unknown-linux-gnu`
- The package also installs and configures `xrdp` + `xorgxrdp` so Windows Remote Desktop can connect to the VPS after install.
- If a local host firewall is active, the package opens `3389/tcp` for Remote Desktop and keeps `OpenSSH` allowed.
- This package is meant for a dedicated EVPoly VPS. Keep that machine focused on EVPoly instead of loading it up with unrelated software.
- Release pipeline on the `Linux` branch auto-builds this sidecar and packages it into the `.deb` artifact during CI.

### Linux Release Tags

Linux desktop releases use their own tag lane from the `Linux` branch:

```bash
git push origin Linux
git tag Linux-v1.0.27
git push origin Linux-v1.0.27
```

Both `Linux-v*` and `Linux-hotfix-v*` trigger the Linux-only release workflow.

### Required GitHub Secrets (for updater signing)

- `TAURI_SIGNING_PRIVATE_KEY`
- `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`

If signing secrets are missing, release build can fail when generating updater artifacts.
