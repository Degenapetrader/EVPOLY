# Setup Doctor

Use the Doctor button on Home to check your imported private key, wallet type and matching wallet address. Wallet identity is derived locally; Doctor does not contact EVPOLY onboarding or generate Alpha/signer tokens. EVPoly never creates wallets.

Wallet types:

- **Deposit Wallet** (signature type 3, default for new profiles): needs the deposit wallet address from the profile menu on polymarket.com. Doctor checks that it is present, is a valid address and is not the private key's own (signer) address, and saves it in EIP-55 checksum form. The runtime receives it as `POLY_DEPOSIT_WALLET_ADDRESS` with `POLY_SIGNATURE_TYPE=3`.
- **Proxy Wallet** (1) and **Safe Wallet** (2): need the proxy/safe wallet address, which is filled in from the private key on import.
- **EOA** (0): trades from the key's own address; no extra address.

Smart wallets (Deposit, Proxy, Safe) use user-owned `RELAYER_API_KEY` and `RELAYER_API_KEY_ADDRESS` from [Polymarket API Keys](https://polymarket.com/settings?tab=api-keys) for automatic on-chain actions (redeem, merge, wrap). Doctor reports missing relayer credentials as manual items; it does not block CLOB trading on them.

Approvals are done on polymarket.com. EVPoly checks them but never sends approval transactions.

Wallet check: after the local checks pass, Doctor runs the bundled runtime once as `evpoly-bot --wallet-check` with the profile's saved settings. The check places no orders and sends no transactions. Doctor shows:

- `ready`: Polymarket login works and approvals are complete,
- `setup incomplete`: for example missing approvals (finish the approval prompts on polymarket.com) or a smart wallet without a Relayer API key,
- `error`: for example a failed Polymarket login (check the key, wallet type and address),
- `check not available`: the bundled runtime is older than 2.7.0 and does not support the check.

Doctor is advisory. It reports `ready`, `fixed` (local wallet fields repaired), `needs_you` (manual fields missing or the wallet check needs you), or `failed` (execution error). Existing profiles do not need an EVPOLY service account or remote credentials.
