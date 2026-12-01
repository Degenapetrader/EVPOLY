# Setup Doctor

Use the Doctor button on Home to check your imported private key, wallet type and matching wallet address. Wallet identity is derived locally; Doctor does not contact EVPOLY onboarding or generate Alpha/signer tokens. EVPoly never creates wallets.

Wallet types:

- **Deposit Wallet** (signature type 3, default for new profiles): needs the deposit wallet address from the profile menu on polymarket.com. Doctor checks that it is present, is a valid address and is not the private key's own (signer) address, and saves it in EIP-55 checksum form. The runtime receives it as `POLY_DEPOSIT_WALLET_ADDRESS` with `POLY_SIGNATURE_TYPE=3`.
- **Proxy Wallet** (1) and **Safe Wallet** (2): need the proxy/safe wallet address, which is filled in from the private key on import.
- **EOA** (0): trades from the key's own address; no extra address.

Approvals: the bot sets any missing trading approval itself when it starts (runtime `EVPOLY_AUTO_APPROVE`, default on; the app has no switch for it). Smart wallets (Deposit, Proxy, Safe) send them through the gasless relayer and need user-owned `RELAYER_API_KEY` and `RELAYER_API_KEY_ADDRESS` from [Polymarket API Keys](https://polymarket.com/settings?tab=api-keys); the same key covers automatic redeem, merge and wrap. An EOA sends them from its own address and needs a little POL for gas. Doctor reports missing relayer credentials as manual items; it does not block CLOB trading on them.

Wallet check: after the local checks pass, and only while the bot is stopped, Doctor runs the bundled runtime once as `evpoly-bot --wallet-check` with the profile's saved settings. The check places no orders and sends no transactions or approvals. Doctor shows:

- `ready`: Polymarket login works and approvals are complete,
- `setup incomplete`: for example missing approvals (the bot sets them when it starts; a smart wallet needs the Relayer API key for this, an EOA a little POL) or a smart wallet without a Relayer API key,
- `error`: for example a failed Polymarket login (check the key, wallet type and address),
- `check not available`: the bundled runtime is older than 2.7.0 and does not support the check,
- `skipped: bot running`: a bot is running, so Doctor does not start a second runtime; stop the bot and run Doctor again to check the wallet.

Doctor is advisory. It reports `ready`, `fixed` (local wallet fields repaired), `needs_you` (manual fields missing or the wallet check needs you), or `failed` (execution error). Existing profiles do not need an EVPOLY service account or remote credentials.
