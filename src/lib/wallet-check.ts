import type { WalletCheckSummary } from "./tauri-commands";

export type WalletCheckTone = "success" | "warning" | "danger" | "accent";

export interface WalletCheckView {
  tone: WalletCheckTone;
  badge: string;
  facts: { label: string; value: string }[];
}

function walletTypeName(walletType: string | null | undefined): string | null {
  switch ((walletType ?? "").trim().toLowerCase()) {
    case "deposit":
      return "Deposit Wallet";
    case "proxy":
      return "Proxy Wallet";
    case "safe":
      return "Safe Wallet";
    case "eoa":
      return "EOA";
    default:
      return null;
  }
}

function shortAddress(value: string | null | undefined): string | null {
  const trimmed = value?.trim();
  if (!trimmed) return null;
  return trimmed.length > 14 ? `${trimmed.slice(0, 6)}...${trimmed.slice(-4)}` : trimmed;
}

/** Display model for the runtime `--wallet-check` result shown by Setup Doctor. */
export function walletCheckView(summary: WalletCheckSummary): WalletCheckView {
  const facts: { label: string; value: string }[] = [];
  const walletType = walletTypeName(summary.wallet_type);
  if (walletType) facts.push({ label: "Wallet type", value: walletType });
  const funder = shortAddress(summary.funder);
  if (funder) facts.push({ label: "Wallet", value: funder });
  const signer = shortAddress(summary.signer);
  if (signer) facts.push({ label: "Signer", value: signer });
  if (summary.clob_auth) {
    facts.push({
      label: "Polymarket login",
      value: summary.clob_auth === "ok" ? "OK" : "Failed",
    });
  }
  if (typeof summary.collateral_usd === "number" && Number.isFinite(summary.collateral_usd)) {
    facts.push({ label: "Collateral", value: `$${summary.collateral_usd.toFixed(2)}` });
  }
  if (summary.approvals_complete !== null && summary.approvals_complete !== undefined) {
    facts.push({
      label: "Approvals",
      value: summary.approvals_complete
        ? "Complete"
        : summary.missing_approvals.length
          ? `Missing: ${summary.missing_approvals.join(", ")}`
          : "Missing",
    });
  }
  if (summary.relayer_key) {
    facts.push({
      label: "Relayer key",
      value: summary.relayer_key === "present" ? "Saved" : "Missing",
    });
  }
  if (summary.version) facts.push({ label: "Runtime", value: summary.version });

  switch (summary.state) {
    case "ready":
      return { tone: "success", badge: "Wallet ready", facts };
    case "incomplete":
      return { tone: "warning", badge: "Setup incomplete", facts };
    case "unsupported":
      return { tone: "accent", badge: "Check not available", facts };
    case "skipped":
      return { tone: "accent", badge: "Not run while bot runs", facts };
    default:
      return { tone: "danger", badge: "Wallet check failed", facts };
  }
}
