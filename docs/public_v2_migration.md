# Public V2 Migration Guide

This branch is the public EVPOLY CLOB V2 surface.

## Public Strategy Set

- `premarket_v1`
- `evsnipe_v1`
- `mm_sport_v1` (MM 2.0)

The legacy generic rewards-MM strategy is retired from the public runtime. Endgame (`endgame_sweep_v1`), EVCurve (`evcurve_v1`) and SessionBand (`sessionband_v1`) were removed in 2.7.0. Historical changelog entries may still mention them.

## User Setup Changes

- CLOB V2 order posting is local through the Rust SDK.
- Main2 is CLOB V2 only. Do not point the public runtime back at CLOB V1.
- The official EVPOLY builder code is built in; normal users should leave `POLY_BUILDER_CODE` blank.
- Builder fees apply to all trades: 0.1% on both taker and maker fills.
- Builder fee rates are managed by Polymarket, not by EVPOLY env settings. The CLOB applies the active server-side rates when attributed orders match.
- EVPOLY does not set `feeRateBps` or local builder maker/taker bps on orders. It only attaches the builder code.
- The runtime has no remote alpha service: discovery and strategy decisions are local, and no `EVPOLY_ALPHA_*` key is read.
- Relayer API keys are still manual for redeem, merge, approval, and Auto-Redeem approval submits.

## Env Template Expectations

- Starter profile enables `premarket` and `evsnipe`.
- `POLY_CLOB_API_URL` should stay on `https://clob.polymarket.com` for the public V2 runtime.
- Starter profile leaves `mm_sport` off until the operator explicitly enables it.
- `EVPOLY_MM_SPORT_*` keys are the only public MM 2.0 strategy controls.
- Old generic rewards-MM controls are not part of the public template.

## Cutover Checklist

1. Copy `.env.example` to `.env`.
2. Fill `POLY_PRIVATE_KEY`, `POLY_SIGNATURE_TYPE`, and `POLY_PROXY_WALLET_ADDRESS` when using proxy/safe mode.
3. Set strategy base sizes explicitly.
4. Confirm the builder fee disclosure is visible before public release; profile changes may be delayed by Polymarket policy.
5. Start with `./ev start dry`, then move to `./ev start live` after local checks pass.
