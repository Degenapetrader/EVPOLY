import { describe, expect, it } from "vitest";
import type { WalletCheckSummary } from "./tauri-commands";
import { walletCheckView } from "./wallet-check";

function summary(overrides: Partial<WalletCheckSummary>): WalletCheckSummary {
  return {
    state: "ready",
    message: "",
    exit_code: 0,
    version: null,
    wallet_type: null,
    signer: null,
    funder: null,
    clob_auth: null,
    collateral_usd: null,
    approvals_complete: null,
    missing_approvals: [],
    relayer_key: null,
    errors: [],
    ...overrides,
  };
}

describe("wallet check view", () => {
  it("shows a ready deposit wallet with its facts", () => {
    const view = walletCheckView(
      summary({
        state: "ready",
        version: "2.7.0",
        wallet_type: "deposit",
        funder: "0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359",
        clob_auth: "ok",
        collateral_usd: 12.345,
        approvals_complete: true,
        relayer_key: "present",
      })
    );
    expect(view.tone).toBe("success");
    expect(view.badge).toBe("Wallet ready");
    expect(view.facts).toEqual([
      { label: "Wallet type", value: "Deposit Wallet" },
      { label: "Wallet", value: "0xfB69...d359" },
      { label: "Polymarket login", value: "OK" },
      { label: "Collateral", value: "$12.35" },
      { label: "Approvals", value: "Complete" },
      { label: "Relayer key", value: "Saved" },
      { label: "Runtime", value: "2.7.0" },
    ]);
  });

  it("lists missing approvals when setup is incomplete", () => {
    const view = walletCheckView(
      summary({
        state: "incomplete",
        exit_code: 2,
        approvals_complete: false,
        missing_approvals: ["ExchangeV3", "PositionManager"],
        relayer_key: "missing",
      })
    );
    expect(view.tone).toBe("warning");
    expect(view.badge).toBe("Setup incomplete");
    expect(view.facts).toContainEqual({
      label: "Approvals",
      value: "Missing: ExchangeV3, PositionManager",
    });
    expect(view.facts).toContainEqual({ label: "Relayer key", value: "Missing" });
  });

  it("shows an old runtime without the check as unavailable, not failed", () => {
    const view = walletCheckView(summary({ state: "unsupported", exit_code: 2 }));
    expect(view.tone).toBe("accent");
    expect(view.badge).toBe("Check not available");
    expect(view.facts).toEqual([]);
  });

  it("shows a check skipped while the bot runs as a note, not a failure", () => {
    const view = walletCheckView(summary({ state: "skipped", exit_code: null }));
    expect(view.tone).toBe("accent");
    expect(view.badge).toBe("Not run while bot runs");
    expect(view.facts).toEqual([]);
  });

  it("shows errors as failed", () => {
    const view = walletCheckView(summary({ state: "error", exit_code: 1, clob_auth: "failed" }));
    expect(view.tone).toBe("danger");
    expect(view.badge).toBe("Wallet check failed");
    expect(view.facts).toContainEqual({ label: "Polymarket login", value: "Failed" });
  });
});
