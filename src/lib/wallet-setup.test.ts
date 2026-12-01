import { describe, expect, it } from "vitest";
import { DEFAULT_CONFIG, mergeConfig } from "./desktop-config";
import type { BotConfig } from "./tauri-commands";
import {
  DEFAULT_SIGNATURE_TYPE,
  RELAYER_GUIDANCE,
  WALLET_TYPE_OPTIONS,
  approvalsGuidance,
  checkWalletAddressInput,
  isSmartWallet,
  walletAddressLabel,
  walletTypeGuide,
  walletTypeLabel,
} from "./wallet-setup";

describe("wallet types", () => {
  it("defaults new profiles to the Deposit Wallet and lists it first", () => {
    expect(DEFAULT_SIGNATURE_TYPE).toBe(3);
    expect(DEFAULT_CONFIG.sig_type).toBe(3);
    expect(WALLET_TYPE_OPTIONS[0]).toEqual({ value: 3, label: "Deposit Wallet" });
    expect(WALLET_TYPE_OPTIONS.map((option) => option.value).sort()).toEqual([0, 1, 2, 3]);
  });

  it("keeps the saved wallet type of existing profiles", () => {
    for (const sigType of [0, 1, 2, 3]) {
      expect(mergeConfig({ sig_type: sigType } as Partial<BotConfig>).sig_type).toBe(sigType);
    }
  });

  it("labels every type and treats only Proxy, Safe and Deposit as smart wallets", () => {
    expect(walletTypeLabel(3)).toBe("Deposit Wallet");
    expect(walletTypeLabel(1)).toBe("Proxy Wallet");
    expect(walletTypeLabel(2)).toBe("Safe Wallet");
    expect(walletTypeLabel(0)).toBe("EOA");
    expect(walletAddressLabel(3)).toBe("Deposit Wallet Address");
    expect(walletAddressLabel(2)).toBe("Safe Wallet Address");
    expect(walletAddressLabel(1)).toBe("Proxy Wallet Address");
    expect([0, 1, 2, 3].map(isSmartWallet)).toEqual([false, true, true, true]);
  });

  it("tells deposit wallet users where to find the address and key", () => {
    const guide = walletTypeGuide(3);
    expect(guide.address).toContain("polymarket.com");
    expect(guide.key).toContain("reveal.magic.link/polymarket");
    expect(walletTypeGuide(99).label).toBe("EOA");
  });
});

describe("approvals copy", () => {
  it("says the bot sets missing approvals itself, never polymarket.com prompts", () => {
    for (const sigType of [0, 1, 2, 3]) {
      const text = approvalsGuidance(sigType);
      expect(text).toContain("the bot sets any missing trading approvals itself");
      expect(text).not.toContain("polymarket.com");
      expect(text).not.toContain("never sends");
    }
  });

  it("asks smart wallets for the relayer key and an EOA for a little POL", () => {
    for (const sigType of [1, 2, 3]) {
      expect(approvalsGuidance(sigType)).toContain("Relayer API key");
      expect(approvalsGuidance(sigType)).not.toContain("POL");
    }
    expect(approvalsGuidance(0)).toContain("a little POL");
    expect(approvalsGuidance(0)).not.toContain("Relayer");
    expect(RELAYER_GUIDANCE).toContain("set missing approvals");
    expect(RELAYER_GUIDANCE).not.toContain("Trading works without it");
  });
});

describe("wallet address input", () => {
  const checksummed = "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed";

  it("accepts any hex case and trims whitespace", () => {
    expect(checkWalletAddressInput(`  ${checksummed}\n`)).toEqual({
      state: "ok",
      value: checksummed,
    });
    expect(checkWalletAddressInput(checksummed.toLowerCase())).toEqual({
      state: "ok",
      value: checksummed.toLowerCase(),
    });
    expect(checkWalletAddressInput(`0X${checksummed.slice(2).toUpperCase()}`)).toEqual({
      state: "ok",
      value: `0x${checksummed.slice(2).toUpperCase()}`,
    });
  });

  it("treats blank input as empty, not invalid", () => {
    expect(checkWalletAddressInput("   ")).toEqual({ state: "empty", value: "" });
  });

  it("rejects wrong length, missing prefix and non-hex characters", () => {
    for (const raw of [
      checksummed.slice(0, -1),
      `${checksummed}0`,
      checksummed.slice(2),
      `${checksummed.slice(0, -1)}g`,
    ]) {
      const result = checkWalletAddressInput(raw);
      expect(result.state).toBe("invalid");
    }
  });
});
