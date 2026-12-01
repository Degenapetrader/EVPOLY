# Setup Doctor

EVPOLY Setup Doctor checks the wallet fields a healthy profile should have in its env file and tells the operator exactly what still needs manual input. It does not contact Polymarket. For a live check of CLOB auth, collateral, approvals and the relayer key, run the runtime self-check `./target/release/polymarket-arbitrage-bot --wallet-check` (see README "Wallet Setup").

## What it checks

- `POLY_PRIVATE_KEY`
- `POLY_SIGNATURE_TYPE` (3 = Deposit Wallet, 1 = Proxy, 2 = Safe, 0 = EOA)
- `POLY_PROXY_WALLET_ADDRESS` for Proxy/Safe modes
- `POLY_DEPOSIT_WALLET_ADDRESS` for Deposit Wallet mode
- `RELAYER_API_KEY`
- `RELAYER_API_KEY_ADDRESS`

## What it can auto-fix

Setup Doctor creates the target env file from the repo template if it is missing.

## What it cannot auto-fix

Setup Doctor does not generate:

- `RELAYER_API_KEY`
- `RELAYER_API_KEY_ADDRESS`

Get those from polymarket.com -> Settings -> API Keys -> Relayer API Keys:

`https://polymarket.com/settings?tab=api-keys`

`RELAYER_API_KEY_ADDRESS` is the signer (owner) address shown with the key. The key enables gasless on-chain actions for Proxy, Safe and Deposit wallets; placing orders does not need it.

Doctor reports them as `needs_you`, but it does not block the bot from running.

## For AI helpers

Use Setup Doctor as the first missing-setup step before telling a user to re-enter remote credentials manually.

Doctor result meanings:
- `ready`: baseline setup is present
- `fixed`: doctor regenerated missing remote setup
- `needs_you`: manual or external-only fields are still missing
- `failed`: doctor itself hit an execution error

Important:
- order posting is local through the CLOB V2 SDK with built-in official builder attribution
- builder fees apply to all trades: 0.1% on both taker and maker fills
- builder fee rates are server-side Polymarket Builder Profile settings; Setup Doctor does not create or validate local maker/taker fee bps
- the bot never creates wallets; at startup it sends any missing trading approval itself (`EVPOLY_AUTO_APPROVE`, default on): Proxy, Safe and Deposit wallets through the relayer (needs `RELAYER_API_KEY` and `RELAYER_API_KEY_ADDRESS`), an EOA directly with a little POL for gas
- no Chainlink key is needed and Polymarket RTDS is no longer used
- relayer credentials are reported, not generated
- doctor is advisory only and should not be treated as a runtime gate

## Usage

```bash
python3 scripts/setup_doctor.py --env-file .env
```

JSON output:

```bash
python3 scripts/setup_doctor.py --env-file .env --json
```
