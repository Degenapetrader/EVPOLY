# Setup Doctor

Use the Doctor button on Home to check your imported private key, wallet type and matching wallet address. Wallet identity is derived locally; Doctor does not contact EVPOLY onboarding or generate Alpha/signer tokens. EVPoly never creates wallets.

Wallet types:

- **Deposit Wallet** (signature type 3, default for new profiles): needs the deposit wallet address from the profile menu on polymarket.com. Doctor checks that it is present, is a valid address and is not the private key's own (signer) address, and saves it in EIP-55 checksum form. The runtime receives it as `POLY_DEPOSIT_WALLET_ADDRESS` with `POLY_SIGNATURE_TYPE=3`.
- **Proxy Wallet** (1) and **Safe Wallet** (2): need the proxy/safe wallet address, which is filled in from the private key on import.
- **EOA** (0): trades from the key's own address; no extra address.

Approvals: the bot sets any missing trading approvals itself when it starts, because it holds the wallet's key. There is no app setting for this (the runtime's `EVPOLY_AUTO_APPROVE` stays at its default, on).

- Smart wallets (Deposit, Proxy, Safe) send them gasless through the user-owned `RELAYER_API_KEY` and `RELAYER_API_KEY_ADDRESS` from [Polymarket API Keys](https://polymarket.com/settings?tab=api-keys), which also run redeem, merge and wrap. Without the key the bot keeps trading only where approvals already exist. Doctor reports missing relayer credentials as manual items; it does not block CLOB trading on them.
- An EOA sends them as normal transactions from its own address and needs a little POL for gas.

Wallet check: only while the bot is stopped, and after the local checks pass, Doctor runs the bundled runtime once as `evpoly-bot --wallet-check` with the profile's saved settings. The check places no orders and sends no transactions or approvals. Doctor shows:

- `ready`: Polymarket login works and approvals are complete,
- `setup incomplete`: for example missing approvals (the bot sets them at its next start; a smart wallet needs the Relayer API key for that, an EOA a little POL), a smart wallet without a Relayer API key, or a Relayer API key address that is not the signer,
- `error`: for example a failed Polymarket login (check the key, wallet type and address),
- `check not available`: the bundled runtime is older than 2.7.0 and does not support the check,
- `not run while bot runs`: the bot is starting, running or stopping (for any profile); the running bot already set (or tried to set) missing approvals at its start. Stop the bot and run Doctor again to check the wallet.

Doctor is advisory. It reports `ready`, `fixed` (local wallet fields repaired), `needs_you` (manual fields missing or the wallet check needs you), or `failed` (execution error). Existing profiles do not need an EVPOLY service account or remote credentials.
