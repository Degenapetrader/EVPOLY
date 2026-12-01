# v2.7.0 dependency review — 2026-12-01

Advisory database: RustSec advisory-db at commit `8cfccd2c` (2026-11-30), checked with
cargo-audit 0.22.1 against the committed `Cargo.lock`.

Compatible lockfile updates (no `Cargo.toml` dependency change) fix these findings:

| Package | Update | Advisories fixed |
| --- | --- | --- |
| rustls | 0.23.45 -> 0.23.46 | RUSTSEC-2026-0346, -0347, -0348, -0349 |
| rustls-webpki | 0.103.15 -> 0.103.16 | RUSTSEC-2026-0382 |
| webpki-roots | 1.0.7 -> 1.0.10 | RUSTSEC-2026-0381 |
| webpki-root-certs | 1.0.7 -> 1.0.10 | RUSTSEC-2026-0383 |
| url (+ form_urlencoded 1.2.3) | 2.5.8 -> 2.5.9 | RUSTSEC-2026-0592 |
| tokio | 1.52.3 -> 1.53.3 | RUSTSEC-2026-0386 (unsound) |
| rustix | 1.1.4 -> 1.1.6 | RUSTSEC-2026-0486 (unsound) |
| quinn-proto (lockfile only) | 0.11.15 -> 0.11.19 | RUSTSEC-2026-0338, -0339, -0340, -0341, -0342, -0523, -0524 |
| quinn-udp (lockfile only) | 0.5.14 -> 0.5.16 | RUSTSEC-2026-0538 |

The SDK `rtds` feature is no longer enabled (RTDS was removed in 2.7.0). `backoff` stays
because the SDK `ws` feature (CLOB websocket) also uses it.

The audit remains strict and rejects unreviewed warnings. The exceptions below expire
2027-03-31 and require another review; they are not permanent suppressions.

| Advisory | Evidence and disposition |
| --- | --- |
| RUSTSEC-2025-0012 | `cargo tree -i backoff`: SDK websocket retry dependency, unmaintained. Replacing it changes retry behavior and is deferred to a dedicated SDK update. |
| RUSTSEC-2024-0384 | `instant` comes through that backoff dependency; maintenance warning, not a reported vulnerability. |
| RUSTSEC-2024-0436 | `paste` is a compile-time Alloy macro dependency; maintenance warning. |
| RUSTSEC-2026-0173 | `proc-macro-error2` is compile-time macro error handling; maintenance warning. |
| RUSTSEC-2024-0388 | `cargo tree -i derivative --target all` has no active path; optional lockfile-only macro. |
| RUSTSEC-2026-0253 | `lru 0.16.4` is used only by `alloy-provider 1.8.3` with `u64` and `B256` keys, which have no Drop implementation. The advisory needs a panicking key destructor during `pop()`, unwinding recovery and reuse of the damaged cache. The fix (0.18.2) is not semver-compatible with Alloy's requirement. |
| RUSTSEC-2026-0543 | `chrono` unmaintained notice (no vulnerability). Used throughout the runtime for timestamps; a time-library migration is a separate project. |
| RUSTSEC-2026-0555 | `chrono-tz` unmaintained notice (no vulnerability). Needed for the America/New_York 4h and daily market windows. |
| RUSTSEC-2026-0441 | `pin-utils` unmaintained notice. Only path: `wasmtimer` under Alloy, which is a wasm-only dependency; `cargo tree -i wasmtimer` prints nothing for the native target. |
| RUSTSEC-2026-0387 | `crypto-bigint 0.5.5` through `elliptic-curve 0.13.8` / `k256 0.13.4` (Alloy signer, local order signing). Timing variability in operations meant to be constant-time; the fix exists only in 0.7.6, which k256 0.13 cannot use. Exploitation needs an attacker who can measure signing timing on the user's own machine; the runtime does not expose signing as a network service. Re-review when Alloy moves to k256 0.14. |
| RUSTSEC-2026-0459 | `libsqlite3-sys 0.28.0` (bundled SQLite via `rusqlite 0.31`). CVE-2026-119375 needs a crafted database file plus `-wal` file written by a less trusted party (CVSS AV:L, UI:P). The runtime opens only its own `tracking.db` in its working folder. The fix needs `rusqlite >= 0.41` (a `Cargo.toml` change), deferred to a dedicated upgrade. |

Validation uses `scripts/security_audit.sh` and `cargo tree` against the committed lockfile.
