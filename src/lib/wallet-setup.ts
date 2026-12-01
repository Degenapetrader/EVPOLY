// Wallet types the desktop supports. EVPoly never creates wallets: users import
// the private key of an existing Polymarket account and paste its wallet address.

/** Polymarket's default account wallet since May 2026; used for new profiles. */
export const DEFAULT_SIGNATURE_TYPE = 3;

export const WALLET_TYPE_OPTIONS = [
  { value: 3, label: "Deposit Wallet" },
  { value: 1, label: "Proxy Wallet" },
  { value: 2, label: "Safe Wallet" },
  { value: 0, label: "EOA" },
] as const;

export const RELAYER_API_KEYS_URL = "https://polymarket.com/settings?tab=api-keys";

export interface WalletTypeGuide {
  label: string;
  summary: string;
  address: string;
  key: string;
}

const WALLET_TYPE_GUIDES: Record<number, WalletTypeGuide> = {
  3: {
    label: "Deposit Wallet",
    summary: "Polymarket's default wallet for accounts made since May 2026.",
    address:
      "On polymarket.com, open the profile menu and copy your wallet address. Paste it here in any letter case.",
    key: "Use the private key of the account that signs in to Polymarket. Email sign-up: export it at reveal.magic.link/polymarket. Wallet sign-up: export it from your wallet app.",
  },
  1: {
    label: "Proxy Wallet",
    summary: "Older accounts made with email or Google sign-in.",
    address:
      "Your Polymarket wallet address. On import it is filled in for you from the private key.",
    key: "Export the private key at reveal.magic.link/polymarket while signed in.",
  },
  2: {
    label: "Safe Wallet",
    summary: "Older accounts that sign in with a browser wallet such as MetaMask or Rabby.",
    address:
      "Your Polymarket wallet address. On import it is filled in for you from the private key.",
    key: "Export the private key of the wallet you connect to Polymarket from your wallet app.",
  },
  0: {
    label: "EOA",
    summary:
      "Trades straight from the private key's own address. Only for addresses Polymarket allows to trade directly; you pay gas yourself in POL.",
    address: "No separate wallet address is needed.",
    key: "Use the private key of the address that holds your funds.",
  },
};

export function walletTypeGuide(sigType: number): WalletTypeGuide {
  return WALLET_TYPE_GUIDES[sigType] ?? WALLET_TYPE_GUIDES[0];
}

export function walletTypeLabel(sigType: number): string {
  return walletTypeGuide(sigType).label;
}

/** Proxy, Safe and Deposit wallets are smart wallets that need a relayer for on-chain actions. */
export function isSmartWallet(sigType: number): boolean {
  return sigType === 1 || sigType === 2 || sigType === 3;
}

export function walletAddressLabel(sigType: number): string {
  if (sigType === 3) return "Deposit Wallet Address";
  if (sigType === 2) return "Safe Wallet Address";
  return "Proxy Wallet Address";
}

export const RELAYER_GUIDANCE =
  "Relayer API key: create it at polymarket.com -> Settings -> API Keys (Relayer API Keys) and paste the key and its Signer Address. Smart wallets need it: the bot uses it to set missing approvals at start (gasless) and for redeem, merge and wrap. Without it the bot trades only where approvals already exist.";

/**
 * The runtime sends any missing trading approval itself at start (it holds the
 * key; EVPOLY_AUTO_APPROVE defaults to on and the app has no toggle for it).
 */
export function approvalsGuidance(sigType: number): string {
  const base =
    "Approvals: the bot sets any missing trading approvals itself when it starts, because it holds the wallet's key.";
  if (isSmartWallet(sigType)) {
    return `${base} For this wallet it sends them gasless through the Relayer API key, so add the key above.`;
  }
  return `${base} An EOA pays the gas itself, so keep a little POL on this address.`;
}

export type WalletAddressCheck =
  | { state: "empty"; value: "" }
  | { state: "invalid"; value: string; message: string }
  | { state: "ok"; value: string };

/**
 * Format check for a pasted wallet address. Any letter case is accepted; the
 * desktop backend stores the EIP-55 checksum form on save and rejects a
 * mixed-case address whose checksum does not match.
 */
export function checkWalletAddressInput(raw: string): WalletAddressCheck {
  const value = raw.trim();
  if (!value) return { state: "empty", value: "" };
  if (!/^0x[0-9a-fA-F]{40}$/i.test(value)) {
    return {
      state: "invalid",
      value,
      message: "Paste the full address: 0x followed by 40 letters and digits (0-9, a-f).",
    };
  }
  return { state: "ok", value: `0x${value.slice(2)}` };
}
