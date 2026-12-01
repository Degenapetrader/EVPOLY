# Strategy Combo Guide

The public runtime has three strategies: `premarket_v1`, `evsnipe_v1` and `mm_sport_v1` (MM 2.0).
Endgame (`endgame_sweep_v1`), EVCurve (`evcurve_v1`) and SessionBand (`sessionband_v1`) were removed in 2.7.0.

## Hard Rules
- `mm_sport_v1` (MM 2.0) should not be combined with high-frequency directional profiles until sizing and inventory risk are reviewed.

## Recommended Profiles

### Profile A: Premarket Only
- Enable: `premarket_v1`
- Disable: `evsnipe_v1`, `mm_sport_v1`

### Profile B: Directional Stack (default)
- Enable: `premarket_v1`, `evsnipe_v1`
- Disable: `mm_sport_v1`

### Profile C: MM 2.0
- Enable: `mm_sport_v1`
- Disable or review sizing for: `premarket_v1`, `evsnipe_v1`

## Example Toggle Set (Directional)
```bash
EVPOLY_STRATEGY_PREMARKET_ENABLE=true
EVPOLY_STRATEGY_EVSNIPE_ENABLE=true
EVPOLY_STRATEGY_MM_SPORT_ENABLE=false
```

## Example Toggle Set (MM 2.0)
```bash
EVPOLY_STRATEGY_PREMARKET_ENABLE=false
EVPOLY_STRATEGY_EVSNIPE_ENABLE=false
EVPOLY_STRATEGY_MM_SPORT_ENABLE=true
```
