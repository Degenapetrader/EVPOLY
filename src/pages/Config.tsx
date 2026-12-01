import { useCallback, useEffect, useMemo, useState } from "react";
import { useNavigate } from "react-router-dom";
import { open } from "@tauri-apps/plugin-shell";
import { AppShell } from "../components/AppShell";
import { InfoPill } from "../components/InfoPill";
import { LogsDrawer } from "../components/LogsDrawer";
import { OfficialLinks } from "../components/OfficialLinks";
import { ProfileSwitcher } from "../components/ProfileSwitcher";
import { SectionPanel } from "../components/SectionPanel";
import { StatusBadge } from "../components/StatusBadge";
import { useAppContext } from "../App";
import { useBotStatus } from "../hooks/useBotStatus";
import { useHomeOverview } from "../hooks/useHomeOverview";
import { useWalletSyncStatus } from "../hooks/useWalletSyncStatus";
import {
  DEFAULT_CONFIG,
  formatMaybeTime,
  formatUsd,
  mergeConfig,
} from "../lib/desktop-config";
import { OFFICIAL_LINKS } from "../lib/official-links";
import {
  createProfile,
  deleteProfile,
  derivePolymarketFunderAddresses,
  exportConfig,
  getActiveProfileId,
  getDataDirPath,
  getPolymarketDepositAddresses,
  getSavedConfig,
  importConfig,
  listProfiles,
  lockSession,
  openLogsFolder,
  runWalletSyncNow,
  saveConfig,
  setActiveProfile,
  type BotConfig,
  type Profile,
} from "../lib/tauri-commands";
import {
  DEFAULT_SIGNATURE_TYPE,
  RELAYER_API_KEYS_URL,
  RELAYER_GUIDANCE,
  WALLET_TYPE_OPTIONS,
  approvalsGuidance,
  checkWalletAddressInput,
  isSmartWallet,
  walletAddressLabel,
  walletTypeGuide,
  walletTypeLabel,
} from "../lib/wallet-setup";

type SettingsTab = "setup" | "profiles" | "security" | "diagnostics";
const TAB_LABELS: Record<SettingsTab, string> = {
  setup: "Setup",
  profiles: "Profiles",
  security: "Security",
  diagnostics: "Diagnostics",
};

function Field({
  label,
  value,
  onChange,
  type = "text",
  placeholder,
}: {
  label: string;
  value: string | number;
  onChange: (value: string) => void;
  type?: string;
  placeholder?: string;
}) {
  return (
    <div>
      <label className="field-label">{label}</label>
      <input
        type={type}
        value={value}
        onChange={(event) => onChange(event.target.value)}
        placeholder={placeholder}
        className="field-input"
      />
    </div>
  );
}

function getErrorText(err: unknown, fallback: string): string {
  if (typeof err === "string" && err.trim()) return err;
  if (err instanceof Error && err.message.trim()) return err.message;
  return fallback;
}

function WalletTypeGuidance({ sigType }: { sigType: number }) {
  const guide = walletTypeGuide(sigType);
  return (
    <div className="metric-detail space-y-1">
      <div>{guide.summary}</div>
      <div>
        <span className="text-[var(--text-primary)]">Address: </span>
        {guide.address}
      </div>
      <div>
        <span className="text-[var(--text-primary)]">Private key: </span>
        {guide.key}
      </div>
    </div>
  );
}

function WalletAddressHint({ value }: { value: string }) {
  const check = checkWalletAddressInput(value);
  if (check.state !== "invalid") return null;
  return <div className="mt-1 text-xs text-[var(--red)]">{check.message}</div>;
}

function activeFunderAddress(config: BotConfig): string {
  if (config.sig_type === 3) return config.deposit_wallet.trim();
  return config.proxy_wallet.trim();
}

function matchesProxyOrSafe(sigType: number): boolean {
  return sigType === 1 || sigType === 2;
}

function WalletModeSelector({
  value,
  onChange,
}: {
  value: number;
  onChange: (value: number) => void;
}) {
  return (
    <div className="segmented-control" role="radiogroup" aria-label="Wallet Mode">
      {WALLET_TYPE_OPTIONS.map((option) => {
        const active = option.value === value;
        return (
          <button
            key={option.value}
            type="button"
            role="radio"
            aria-checked={active}
            onClick={() => onChange(option.value)}
            className={`segmented-control__option ${
              active ? "segmented-control__option--active" : ""
            }`.trim()}
          >
            {option.label}
          </button>
        );
      })}
    </div>
  );
}

function toStatusLabel(value: string | null | undefined): string {
  if (!value) return "Unknown";
  return value
    .split(/[_\\-\\s]+/)
    .filter(Boolean)
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1).toLowerCase())
    .join(" ");
}

function summarizeWalletSyncResult(result: string | null) {
  if (!result) return [];
  const matches = Array.from(result.matchAll(/([a-z_]+)=([^\\s]+)/g));
  const values = new Map(matches.map((match) => [match[1], match[2]]));

  return [
    values.get("wallet") ? { label: "Wallet", value: values.get("wallet") as string } : null,
    values.get("positions")
      ? { label: "Positions", value: values.get("positions") as string }
      : null,
    values.get("activity") ? { label: "Activity", value: values.get("activity") as string } : null,
    values.get("portfolio_value")
      ? {
          label: "Portfolio",
          value: formatUsd(Number(values.get("portfolio_value"))),
        }
      : null,
    values.get("source") ? { label: "Source", value: values.get("source") as string } : null,
  ].filter((item): item is { label: string; value: string } => Boolean(item));
}

function uniqueProfileName(baseName: string, profiles: Profile[]): string {
  const base = baseName.slice(0, 40) || "Wallet Profile";
  const existingNames = new Set(profiles.map((profile) => profile.name.toLowerCase()));
  if (!existingNames.has(base.toLowerCase())) {
    return base;
  }
  for (let index = 2; index < 100; index += 1) {
    const candidate = `${base} ${index}`;
    if (!existingNames.has(candidate.toLowerCase())) {
      return candidate;
    }
  }
  return `${base} ${Date.now()}`;
}

function importedProfileName(address: string, profiles: Profile[]): string {
  const trimmed = address.trim();
  const suffix =
    trimmed.length > 12 ? `${trimmed.slice(0, 6)}...${trimmed.slice(-4)}` : trimmed || "Wallet";
  return uniqueProfileName(`Imported ${suffix}`, profiles);
}


export function Config() {
  const navigate = useNavigate();
  const { activeProfileId, setActiveProfileId, setAuthenticated } = useAppContext();
  const { status } = useBotStatus();
  const { overview } = useHomeOverview();
  const { status: walletSyncStatus, refresh: refreshWalletSync } = useWalletSyncStatus();
  const [tab, setTab] = useState<SettingsTab>("setup");
  const [profiles, setProfiles] = useState<Profile[]>([]);
  const [config, setConfig] = useState<BotConfig>(DEFAULT_CONFIG);
  const [configLoaded, setConfigLoaded] = useState(false);
  const [showPrivateKey, setShowPrivateKey] = useState(false);
  const [saveLoading, setSaveLoading] = useState(false);
  const [saveMessage, setSaveMessage] = useState<string | null>(null);
  const [walletProfileMessage, setWalletProfileMessage] = useState<string | null>(null);
  const [importPrivateKey, setImportPrivateKey] = useState("");
  const [importSigType, setImportSigType] = useState(String(DEFAULT_SIGNATURE_TYPE));
  const [importDepositWallet, setImportDepositWallet] = useState("");
  const [importLoading, setImportLoading] = useState(false);
  const [showImportPrivateKey, setShowImportPrivateKey] = useState(false);
  const [depositAddresses, setDepositAddresses] = useState<{
    evm: string | null;
    solana: string | null;
  }>({ evm: null, solana: null });
  const [depositAddressLoading, setDepositAddressLoading] = useState(false);
  const [depositAddressError, setDepositAddressError] = useState<string | null>(null);
  const [copiedDepositAddress, setCopiedDepositAddress] = useState<"evm" | "solana" | null>(
    null
  );
  const [logsOpen, setLogsOpen] = useState(false);
  const [exportPw, setExportPw] = useState("");
  const [importPw, setImportPw] = useState("");
  const [currentDesktopPassword, setCurrentDesktopPassword] = useState("");
  const [importData, setImportData] = useState("");
  const [createName, setCreateName] = useState("New Profile");
  const [createProxy, setCreateProxy] = useState("");
  const [createSigType, setCreateSigType] = useState(String(DEFAULT_SIGNATURE_TYPE));
  const [dataDir, setDataDir] = useState<string>("");
  const [savedSnapshot, setSavedSnapshot] = useState<string>(JSON.stringify(DEFAULT_CONFIG));

  const refreshProfiles = useCallback(async () => {
    const nextProfiles = await listProfiles();
    setProfiles(nextProfiles);
  }, []);

  const loadProfileConfig = useCallback(async (profileId: string) => {
    const saved = await getSavedConfig(profileId);
    const merged = mergeConfig(saved);
    setConfig(merged);
    const snapshot = JSON.stringify(merged);
    setSavedSnapshot(snapshot);
    setConfigLoaded(true);
  }, []);

  useEffect(() => {
    void (async () => {
      try {
        const [dir, listed] = await Promise.all([getDataDirPath(), listProfiles()]);
        setDataDir(dir);
        setProfiles(listed);
        const current = await getActiveProfileId();
        if (current) {
          setActiveProfileId(current);
          await loadProfileConfig(current);
        } else {
          setConfigLoaded(true);
        }
      } catch (err) {
        setSaveMessage(getErrorText(err, "failed to load settings"));
        setConfigLoaded(true);
      }
    })();
  }, [loadProfileConfig, setActiveProfileId]);


  const dirty = useMemo(() => JSON.stringify(config) !== savedSnapshot, [config, savedSnapshot]);
  const walletSyncDetails = useMemo(
    () => summarizeWalletSyncResult(walletSyncStatus?.last_result ?? null),
    [walletSyncStatus?.last_result]
  );
  const activeWalletAddress = activeFunderAddress(config);
  // Bridge deposits must credit the wallet the bot trades from. For smart wallets
  // that is the saved wallet address, never the signer (EOA) address.
  const depositAddressLookupWallet = (
    config.sig_type === 0 ? config.eoa_wallet : activeWalletAddress
  ).trim();
  const depositAddressLookupReady = /^0x[a-fA-F0-9]{40}$/.test(depositAddressLookupWallet);
  const depositWalletMode = config.sig_type === 3;

  const setupReady = Boolean(
    config.private_key.trim() && (config.sig_type === 0 || activeWalletAddress)
  );
  const credentialsReady = setupReady;
  const onboardingReady = credentialsReady;

  const railItems = [
    { label: "Home", to: "/home" },
    { label: "Settings", to: "/settings" },
    { label: "Open Logs", onClick: () => setLogsOpen(true) },
  ];

  useEffect(() => {
    let cancelled = false;
    setDepositAddresses({ evm: null, solana: null });
    setDepositAddressError(null);

    if (!depositAddressLookupReady) {
      setDepositAddressLoading(false);
      return () => {
        cancelled = true;
      };
    }

    setDepositAddressLoading(true);
    void getPolymarketDepositAddresses(depositAddressLookupWallet)
      .then((addresses) => {
        if (cancelled) return;
        setDepositAddresses({
          evm: addresses.evm?.trim() || null,
          solana: addresses.solana?.trim() || null,
        });
      })
      .catch((err) => {
        if (cancelled) return;
        setDepositAddressError(getErrorText(err, "failed to load deposit addresses"));
      })
      .finally(() => {
        if (!cancelled) {
          setDepositAddressLoading(false);
        }
      });

    return () => {
      cancelled = true;
    };
  }, [depositAddressLookupReady, depositAddressLookupWallet]);

  const handleProfileSwitch = async (profileId: string) => {
    setActiveProfileId(profileId);
    await loadProfileConfig(profileId);
    await refreshProfiles();
  };

  const handleSave = async () => {
    if (!activeProfileId) {
      setSaveMessage("Create a profile first in the Profiles tab.");
      return;
    }
    setSaveLoading(true);
    setSaveMessage(null);
    try {
      await saveConfig(activeProfileId, config);
      const saved = mergeConfig(await getSavedConfig(activeProfileId));
      setConfig(saved);
      setSavedSnapshot(JSON.stringify(saved));
      setSaveMessage(
        saved.private_key.trim()
          ? "Settings saved. Wallet saved locally."
          : "Settings saved."
      );
    } catch (err) {
      setSaveMessage(getErrorText(err, "failed to save settings"));
    } finally {
      setSaveLoading(false);
    }
  };

  const handleExport = async () => {
    if (!activeProfileId || !exportPw || !currentDesktopPassword) {
      setSaveMessage("Enter the current desktop password before exporting.");
      return;
    }
    try {
      const data = await exportConfig(activeProfileId, exportPw, currentDesktopPassword);
      await navigator.clipboard.writeText(data);
      setSaveMessage("Encrypted profile copied to clipboard.");
    } catch (err) {
      setSaveMessage(getErrorText(err, "failed to export profile"));
    }
  };

  const handleImport = async () => {
    if (!importData || !importPw || !currentDesktopPassword) {
      setSaveMessage("Enter the current desktop password before importing.");
      return;
    }
    try {
      const importedProfileId = await importConfig(importData, importPw, currentDesktopPassword);
      await setActiveProfile(importedProfileId);
      setActiveProfileId(importedProfileId);
      await loadProfileConfig(importedProfileId);
      await refreshProfiles();
      setSaveMessage("Imported profile activated.");
    } catch (err) {
      setSaveMessage(getErrorText(err, "failed to import profile"));
    }
  };

  const handleLock = async () => {
    try {
      await lockSession();
      setActiveProfileId(null);
      setAuthenticated(false);
      navigate("/");
    } catch (err) {
      setSaveMessage(getErrorText(err, "failed to lock the session"));
    }
  };

  const saveNewWalletProfile = async ({
    profileName,
    privateKey,
    eoaWallet,
    signatureType,
    proxyWallet,
    depositWallet,
    generateCredentials = true,
  }: {
    profileName: string;
    privateKey: string;
    eoaWallet: string;
    signatureType: number;
    proxyWallet: string;
    depositWallet: string;
    generateCredentials?: boolean;
  }) => {
    let createdProfileId: string | null = null;
    let activatedProfile = false;
    try {
      const created = await createProfile(profileName, proxyWallet, signatureType, depositWallet);
      createdProfileId = created.id;
      const saved = mergeConfig(await getSavedConfig(created.id));
      const nextConfig = {
        ...saved,
        private_key: privateKey,
        eoa_wallet: eoaWallet,
        sig_type: signatureType,
        proxy_wallet: proxyWallet,
        deposit_wallet: depositWallet,
        alpha_key: "",
        relayer_remote_signer_token: "",
        relayer_submit_signer_url: "",
        wallet_binding: "",
        onboarding_status: "wallet_saved",
        approval_status: "",
        remote_signer_token: "",
        order_signer_primary_token_internal: "",
      };

      await saveConfig(created.id, nextConfig, { generateCredentials });
      const persisted = mergeConfig(await getSavedConfig(created.id));
      await setActiveProfile(created.id);
      activatedProfile = true;
      setActiveProfileId(created.id);
      setConfig(persisted);
      setSavedSnapshot(JSON.stringify(persisted));
      await refreshProfiles();
      return persisted;
    } catch (err) {
      if (createdProfileId && !activatedProfile) {
        try {
          await deleteProfile(createdProfileId);
          await refreshProfiles();
        } catch {
          // Best effort cleanup for a profile created during a failed save.
        }
      }
      throw err;
    }
  };

  const handleCreateImportedWalletProfile = async () => {
    const privateKey = importPrivateKey.trim();
    const signatureType = Number(importSigType);
    if (!privateKey) {
      setWalletProfileMessage("Enter a private key.");
      return;
    }
    if (!Number.isFinite(signatureType) || signatureType < 0 || signatureType > 3) {
      setWalletProfileMessage("Choose a valid wallet mode.");
      return;
    }

    const depositCheck = checkWalletAddressInput(importDepositWallet);
    if (signatureType === 3 && depositCheck.state === "invalid") {
      setWalletProfileMessage(depositCheck.message);
      return;
    }

    setImportLoading(true);
    setWalletProfileMessage(null);
    setSaveMessage(null);
    try {
      const funders = await derivePolymarketFunderAddresses(privateKey);
      const depositWallet = signatureType === 3 ? depositCheck.value : "";
      const proxyWallet =
        signatureType === 0
          ? ""
          : signatureType === 1
            ? funders.proxy_wallet || ""
            : signatureType === 2
              ? funders.safe_wallet
              : "";
      if (matchesProxyOrSafe(signatureType) && !proxyWallet) {
        setWalletProfileMessage("Could not derive the proxy or safe wallet for this private key.");
        return;
      }
      if (signatureType === 3 && !depositWallet) {
        setWalletProfileMessage(
          "Enter your deposit wallet address (polymarket.com profile menu)."
        );
        return;
      }
      const profileName = importedProfileName(funders.eoa_wallet, profiles);
      await saveNewWalletProfile({
        profileName,
        privateKey,
        eoaWallet: funders.eoa_wallet,
        signatureType,
        proxyWallet,
        depositWallet,
      });
      setImportPrivateKey("");
      setImportDepositWallet("");
      setShowImportPrivateKey(false);
      const message = "Imported private key profile created and selected. Wallet saved locally.";
      setWalletProfileMessage(message);
      setSaveMessage(message);
    } catch (err) {
      setWalletProfileMessage(getErrorText(err, "failed to import private key profile"));
    } finally {
      setImportLoading(false);
    }
  };


  const handleCreateProfile = async () => {
    try {
      const signatureType = Number(createSigType);
      const address = createProxy.trim();
      const created = await createProfile(
        createName.trim() || "New Profile",
        matchesProxyOrSafe(signatureType) ? address : "",
        signatureType,
        signatureType === 3 ? address : ""
      );
      await setActiveProfile(created.id);
      setActiveProfileId(created.id);
      await loadProfileConfig(created.id);
      await refreshProfiles();
      setTab("setup");
      setSaveMessage("Profile created and activated.");
    } catch (err) {
      setSaveMessage(getErrorText(err, "failed to create profile"));
    }
  };

  const handleOpenCreateWallet = () => {
    setTab("setup");
    setWalletProfileMessage(null);
  };

  const handleRunWalletSyncNow = async () => {
    try {
      await runWalletSyncNow();
      await refreshWalletSync();
      setSaveMessage("Wallet sync completed.");
      setTab("diagnostics");
    } catch (err) {
      setSaveMessage(getErrorText(err, "wallet sync failed"));
    }
  };

  const handleCopyDepositAddress = async (kind: "evm" | "solana", value: string | null) => {
    const normalized = value?.trim();
    if (!normalized) return;
    await navigator.clipboard.writeText(normalized);
    setCopiedDepositAddress(kind);
    window.setTimeout(
      () => setCopiedDepositAddress((current) => (current === kind ? null : current)),
      1800
    );
  };

  const depositAddressFooter = !depositAddressLookupReady
    ? config.sig_type === 0
      ? "Save the private key to show official Polymarket deposit addresses."
      : `Enter your ${walletAddressLabel(config.sig_type).toLowerCase()} to show official Polymarket deposit addresses.`
    : depositAddressLoading
    ? "Loading official Polymarket deposit addresses."
    : depositAddressError
    ? depositAddressError
    : "Official wallet addresses for this bot. You can also log in to Polymarket and use the Relay deposit address; either option works.";

  return (
    <AppShell
      railSubtitle="BY EVPLUS"
      railLogoSrc="/logo.png"
      railLogoAlt="EVPlus"
      railItems={railItems}
      eyebrow="Settings"
      title="Settings"
      description="Manage wallet setup, profiles, security, logs, and diagnostics."
      meta={
        <div className="flex flex-wrap items-center justify-end gap-3">
          <ProfileSwitcher
            activeProfileId={activeProfileId}
            onSwitch={(id) => void handleProfileSwitch(id)}
            onCreateWallet={handleOpenCreateWallet}
          />
          <StatusBadge status={status} />
          <button type="button" onClick={() => void handleLock()} className="ui-button">
            Lock
          </button>
          <button
            type="button"
            onClick={handleSave}
            disabled={saveLoading || !configLoaded}
            className="ui-button ui-button--primary"
          >
            {saveLoading ? "Saving..." : dirty ? "Save Settings" : "Saved"}
          </button>
        </div>
      }
      banner={saveMessage ? <div className="inline-alert inline-alert--warning">{saveMessage}</div> : null}
      contentClassName="page-stack"
    >
      <div className="page-stack">
        <div className="flex flex-wrap gap-2">
          {(["setup", "profiles", "security", "diagnostics"] as SettingsTab[]).map((item) => (
            <button
              key={item}
              type="button"
              onClick={() => setTab(item)}
              className={`section-tab ${tab === item ? "section-tab--active" : ""}`.trim()}
            >
              {TAB_LABELS[item]}
            </button>
          ))}
        </div>

        {tab === "setup" ? (
          <div className="page-stack">
            <div
              className={`status-strip ${
                credentialsReady ? "status-strip--success" : "status-strip--warning"
              }`.trim()}
            >
              <div className="status-strip__title">
                {depositWalletMode && credentialsReady
                  ? "Deposit wallet profile saved"
                  : onboardingReady
                  ? "Onboarding complete"
                  : "Finish wallet setup"}
              </div>
              <div className="status-strip__copy">
                {depositWalletMode && credentialsReady
                  ? "Runtime verifies Deposit Wallet collateral balance and allowance before each BUY order."
                  : onboardingReady
                  ? "This profile is ready to trade. Save changes any time you update the private key, wallet address, or relayer fields. The bot sets missing approvals itself when it starts; run Doctor on Home while the bot is stopped to check them."
                  : "Pick your wallet type, then add the private key and wallet address. Save validates the wallet locally. EVPoly cannot create wallets; it imports an existing Polymarket account."}
              </div>
            </div>

            <div className="page-split xl:grid-cols-[minmax(0,1.2fr)_minmax(20rem,0.8fr)]">
              <SectionPanel
                title="Wallet Setup"
                subtitle="Your wallet type, wallet address, private key and relayer key. Everything stays encrypted on this device."
              >
                <div className="grid gap-4 xl:grid-cols-2">
                  <div className="xl:col-span-2">
                    <label className="field-label">Wallet Type</label>
                    <WalletModeSelector
                      value={config.sig_type}
                      onChange={(value) =>
                        setConfig((current) => ({
                          ...current,
                          sig_type: value,
                        }))
                      }
                    />
                    <WalletTypeGuidance sigType={config.sig_type} />
                  </div>

                  {config.sig_type !== 0 ? (
                    <div className="xl:col-span-2">
                      <Field
                        label={walletAddressLabel(config.sig_type)}
                        value={config.sig_type === 3 ? config.deposit_wallet : config.proxy_wallet}
                        placeholder="0x..."
                        onChange={(value) =>
                          setConfig((current) =>
                            current.sig_type === 3
                              ? { ...current, deposit_wallet: value }
                              : { ...current, proxy_wallet: value }
                          )
                        }
                      />
                      <WalletAddressHint
                        value={config.sig_type === 3 ? config.deposit_wallet : config.proxy_wallet}
                      />
                    </div>
                  ) : null}

                  <div className="xl:col-span-2">
                    <label className="field-label">Private Key</label>
                    <div className="flex gap-3">
                      <input
                        type={showPrivateKey ? "text" : "password"}
                        value={config.private_key}
                        onChange={(event) =>
                          setConfig((current) => ({
                            ...current,
                            private_key: event.target.value,
                          }))
                        }
                        className="field-input"
                      />
                      <button
                        type="button"
                        onClick={() => setShowPrivateKey((current) => !current)}
                        className="ui-button"
                      >
                        {showPrivateKey ? "Hide" : "Show"}
                      </button>
                    </div>
                  </div>

                  {isSmartWallet(config.sig_type) ? (
                    <>
                      <Field
                        label="Relayer API Key"
                        value={config.relayer_api_key}
                        onChange={(value) =>
                          setConfig((current) => ({ ...current, relayer_api_key: value }))
                        }
                      />

                      <Field
                        label="Relayer API Key Address (Signer Address)"
                        value={config.relayer_api_key_address}
                        placeholder="0x..."
                        onChange={(value) =>
                          setConfig((current) => ({
                            ...current,
                            relayer_api_key_address: value,
                          }))
                        }
                      />

                      <div className="metric-detail xl:col-span-2">
                        {RELAYER_GUIDANCE}{" "}
                        <button
                          type="button"
                          onClick={() => void open(RELAYER_API_KEYS_URL)}
                          className="underline"
                        >
                          Open API Keys
                        </button>
                      </div>
                    </>
                  ) : null}

                  <div className="metric-detail xl:col-span-2">
                    {approvalsGuidance(config.sig_type)}
                  </div>
                </div>

                <div className="mt-6 flex flex-wrap gap-3">
                  <div className="w-full rounded-[20px] border border-[var(--border)] bg-[rgba(16,22,31,0.72)] px-4 py-4 text-sm leading-6 text-[var(--text-secondary)]">
                    <div className="text-sm font-semibold text-[var(--text-primary)]">
                      Support EVPoly with our referral link
                    </div>
                    <div className="mt-2">
                      Use an existing Polymarket account and import its signer private key.
                    </div>
                    <div className="mt-1 text-[var(--text-muted)]">
                      Already have a Polymarket account? Skip this step.
                    </div>
                    <div className="mt-4 flex flex-wrap items-center gap-3">
                      <button
                        type="button"
                        onClick={() => void open(OFFICIAL_LINKS.referral)}
                        className="ui-button ui-button--accent"
                      >
                        Open Polymarket
                      </button>
                      <span className="text-xs uppercase tracking-[0.08em] text-[var(--text-muted)]">
                        Referral link
                      </span>
                    </div>
                  </div>

                  <button
                    type="button"
                    onClick={handleSave}
                    disabled={saveLoading || !configLoaded}
                    className="ui-button ui-button--primary"
                  >
                    {saveLoading ? "Saving..." : "Save Setup"}
                  </button>
                </div>
              </SectionPanel>

              <div className="page-stack page-aside">
                <SectionPanel
                  title="Deposit to Polymarket"
                  subtitle="Official deposit addresses for the active wallet profile."
                >
                  <div className="space-y-4">
                    <div className="deposit-addresses">
                      <div className="deposit-addresses__title">Deposit Addresses</div>
                      {[
                        { kind: "evm" as const, label: "EVM", value: depositAddresses.evm },
                        { kind: "solana" as const, label: "SOL", value: depositAddresses.solana },
                      ].map(({ kind, label, value }) => {
                        const address = typeof value === "string" ? value.trim() : "";
                        return (
                          <div key={kind} className="deposit-address-row">
                            <span className="deposit-address-row__label">{label}</span>
                            <span className="deposit-address-row__value">
                              {address ||
                                (depositAddressLoading
                                  ? "Loading..."
                                  : depositAddressError
                                  ? "Unavailable"
                                  : "Preparing...")}
                            </span>
                            <button
                              type="button"
                              className="deposit-address-row__copy"
                              disabled={!address}
                              onClick={() =>
                                void handleCopyDepositAddress(kind, address)
                              }
                            >
                              {copiedDepositAddress === kind ? "Copied" : "Copy"}
                            </button>
                          </div>
                        );
                      })}
                    </div>
                    <div
                      className={`deposit-addresses__note ${
                        depositAddressError ? "deposit-addresses__note--warning" : ""
                      }`.trim()}
                    >
                      {depositAddressFooter}
                    </div>
                  </div>
                </SectionPanel>

                <SectionPanel
                  title="Create New Wallet Profile"
                  subtitle="Import your existing private key into a separate encrypted local profile."
                >
                  <div className="space-y-4">
                    {walletProfileMessage ? (
                      <div className="inline-alert inline-alert--warning">{walletProfileMessage}</div>
                    ) : null}
                      <>
                        <div>
                          <label className="field-label">Private Key</label>
                          <div className="grid grid-cols-[minmax(0,1fr)_auto] gap-2">
                            <input
                              type={showImportPrivateKey ? "text" : "password"}
                              value={importPrivateKey}
                              onChange={(event) => setImportPrivateKey(event.target.value)}
                              className="field-input"
                              autoComplete="off"
                            />
                            <button
                              type="button"
                              onClick={() => setShowImportPrivateKey((value) => !value)}
                              className="ui-button"
                            >
                              {showImportPrivateKey ? "Hide" : "Show"}
                            </button>
                          </div>
                        </div>
                        <div>
                          <label className="field-label">Wallet Type</label>
                          <WalletModeSelector
                            value={Number(importSigType)}
                            onChange={(value) => setImportSigType(String(value))}
                          />
                          <WalletTypeGuidance sigType={Number(importSigType)} />
                        </div>
                        {Number(importSigType) === 3 ? (
                          <div>
                            <Field
                              label="Deposit Wallet Address"
                              value={importDepositWallet}
                              onChange={setImportDepositWallet}
                              placeholder="0x..."
                            />
                            <WalletAddressHint value={importDepositWallet} />
                          </div>
                        ) : null}
                        {Number(importSigType) !== 0 ? (
                          <div className="rounded-[20px] border border-[var(--border)] bg-[rgba(16,22,31,0.72)] px-4 py-3 text-sm leading-6 text-[var(--text-secondary)]">
                            {Number(importSigType) === 3
                              ? "Use the wallet you already trade with on polymarket.com. Funding is done there; the bot sets missing approvals itself when it starts."
                              : "The Proxy/Safe wallet address is filled in from the private key during import."}
                          </div>
                        ) : null}
                        <button
                          type="button"
                          onClick={() => void handleCreateImportedWalletProfile()}
                          disabled={importLoading}
                          className="ui-button ui-button--primary"
                        >
                          {importLoading ? "Importing..." : "Import Private Key Profile"}
                        </button>
                      </>
                    <div className="text-sm leading-6 text-[var(--text-secondary)]">
                      Creates a separate profile. Existing profiles are not changed.
                    </div>
                  </div>
                </SectionPanel>
              </div>
            </div>
          </div>
        ) : null}

        {tab === "profiles" ? (
          <div className="page-split xl:grid-cols-[minmax(0,1fr)_minmax(22rem,0.85fr)]">
            <SectionPanel
              title="Profiles"
              subtitle="Switch the active desktop profile or create a new one for another wallet."
            >
              <div className="space-y-3">
                {profiles.length === 0 ? (
                  <div className="empty-state">
                    No profiles yet. Create one on the right to start using EVPoly on this
                    machine.
                  </div>
                ) : (
                  profiles.map((profile) => {
                    const isActive = profile.id === activeProfileId;
                    return (
                      <div key={profile.id} className="strategy-row">
                        <div className="min-w-0">
                          <div className="text-lg font-semibold tracking-[-0.04em] text-[var(--text-primary)]">
                            {profile.name}
                          </div>
                          <div className="mt-1 text-sm text-[var(--text-secondary)]">
                            {profile.wallet_address || "Wallet not set yet"}
                          </div>
                          <div className="mt-2 flex flex-wrap gap-2">
                            <InfoPill tone={isActive ? "success" : "neutral"}>
                              {isActive ? "Active" : "Available"}
                            </InfoPill>
                            <InfoPill>{walletTypeLabel(profile.signature_type)}</InfoPill>
                          </div>
                        </div>

                        <button
                          type="button"
                          onClick={() => void handleProfileSwitch(profile.id)}
                          className={`ui-button ${isActive ? "ui-button--accent" : ""}`.trim()}
                          disabled={isActive}
                        >
                          {isActive ? "Selected" : "Open"}
                        </button>
                      </div>
                    );
                  })
                )}
              </div>
            </SectionPanel>

            <SectionPanel
              title="Create profile"
              subtitle="Start another local profile without disturbing the current one."
            >
              <div className="space-y-4">
                <Field label="Profile name" value={createName} onChange={setCreateName} />
                {Number(createSigType) !== 0 ? (
                  <div>
                    <Field
                      label={walletAddressLabel(Number(createSigType))}
                      value={createProxy}
                      onChange={setCreateProxy}
                      placeholder="0x..."
                    />
                    <WalletAddressHint value={createProxy} />
                  </div>
                ) : null}
                <div className="text-sm leading-6 text-[var(--text-secondary)]">
                  {Number(createSigType) === 0
                    ? "The EOA address is derived locally from the private key you add in Setup."
                    : "Add the private key in Setup after creating the profile."}
                </div>
                <div className="rounded-[20px] border border-[var(--border)] bg-[rgba(16,22,31,0.72)] px-4 py-4 text-sm leading-6 text-[var(--text-secondary)]">
                  <div className="text-sm font-semibold text-[var(--text-primary)]">
                    Support EVPoly with our referral link
                  </div>
                  <div className="mt-2">
                    Use an existing Polymarket account and import its signer private key.
                  </div>
                  <div className="mt-1 text-[var(--text-muted)]">
                    Already have a Polymarket account? Skip this step.
                  </div>
                  <div className="mt-4 flex flex-wrap items-center gap-3">
                    <button
                      type="button"
                      onClick={() => void open(OFFICIAL_LINKS.referral)}
                      className="ui-button"
                    >
                      Open Polymarket
                    </button>
                    <span className="text-xs uppercase tracking-[0.08em] text-[var(--text-muted)]">
                      Referral link
                    </span>
                  </div>
                </div>

                <div>
                  <label className="field-label">Wallet Type</label>
                  <WalletModeSelector
                    value={Number(createSigType)}
                    onChange={(value) => setCreateSigType(String(value))}
                  />
                </div>

                <button
                  type="button"
                  onClick={() => void handleCreateProfile()}
                  className="ui-button ui-button--primary"
                >
                  Create Profile
                </button>
              </div>
            </SectionPanel>
          </div>
        ) : null}

        {tab === "security" ? (
          <div className="page-stack">
            <SectionPanel
              title="Import and export"
              subtitle="Move encrypted profiles between desktops with the current desktop password."
            >
              <div className="space-y-4">
                <Field
                  label="Current desktop password"
                  value={currentDesktopPassword}
                  onChange={setCurrentDesktopPassword}
                  type="password"
                />
                <Field
                  label="Export password"
                  value={exportPw}
                  onChange={setExportPw}
                  type="password"
                />
                <button type="button" onClick={() => void handleExport()} className="ui-button">
                  Copy encrypted export
                </button>

                <Field
                  label="Import password"
                  value={importPw}
                  onChange={setImportPw}
                  type="password"
                />
                <div>
                  <label className="field-label">Encrypted import data</label>
                  <textarea
                    value={importData}
                    onChange={(event) => setImportData(event.target.value)}
                    className="field-textarea mono-data"
                  />
                </div>
                <button
                  type="button"
                  onClick={() => void handleImport()}
                  className="ui-button ui-button--primary"
                >
                  Import and activate
                </button>
              </div>
            </SectionPanel>
          </div>
        ) : null}

        {tab === "diagnostics" ? (
          <div className="page-stack">
            <div className="grid gap-4 xl:grid-cols-[minmax(0,1.1fr)_minmax(0,0.9fr)]">
              <SectionPanel
                title="Wallet Sync Diagnostics"
                subtitle="Background sync health, last run, and a manual trigger when you need it."
              >
                <div className="page-stack">
                  <div className="flex flex-wrap gap-2">
                    <InfoPill
                      tone={
                        walletSyncStatus?.error
                          ? "danger"
                          : walletSyncStatus?.state === "running"
                          ? "success"
                          : "accent"
                      }
                    >
                      {toStatusLabel(walletSyncStatus?.state)}
                    </InfoPill>
                    <InfoPill tone="accent">
                      {walletSyncStatus?.managed ? "Managed" : "Manual"}
                    </InfoPill>
                  </div>

                  <div className="diagnostics-summary">
                    <div className="diagnostics-summary__item">
                      <div className="diagnostics-summary__label">Last run</div>
                      <div className="diagnostics-summary__value">
                        {formatMaybeTime(walletSyncStatus?.last_run_at)}
                      </div>
                    </div>
                    <div className="diagnostics-summary__item">
                      <div className="diagnostics-summary__label">Wallet</div>
                      <div className="diagnostics-summary__value mono-data">
                        {walletSyncStatus?.wallet_address ?? "Not set"}
                      </div>
                    </div>
                    <div className="diagnostics-summary__item">
                      <div className="diagnostics-summary__label">Mode</div>
                      <div className="diagnostics-summary__value">
                        {status === "running" ? "Live managed" : "Idle"}
                      </div>
                    </div>
                  </div>

                  {walletSyncDetails.length ? (
                    <div className="diagnostics-summary">
                      {walletSyncDetails.map((item) => (
                        <div key={item.label} className="diagnostics-summary__item">
                          <div className="diagnostics-summary__label">{item.label}</div>
                          <div className="diagnostics-summary__value">{item.value}</div>
                        </div>
                      ))}
                    </div>
                  ) : null}

                  {walletSyncStatus?.error ? (
                    <div className="inline-alert">{walletSyncStatus.error}</div>
                  ) : null}

                  <div className="flex flex-wrap gap-3">
                    <button
                      type="button"
                      onClick={() => void handleRunWalletSyncNow()}
                      className="ui-button ui-button--accent"
                    >
                      Run Wallet Sync Now
                    </button>
                    <button
                      type="button"
                      onClick={() => setLogsOpen(true)}
                      className="ui-button"
                    >
                      Open Logs Drawer
                    </button>
                    <button
                      type="button"
                      onClick={() => void openLogsFolder()}
                      className="ui-button"
                    >
                      Open Logs Folder
                    </button>
                  </div>
                </div>
              </SectionPanel>

              <SectionPanel
                title="Runtime health"
                subtitle="Ack timing and the local desktop paths behind this profile."
              >
                <div className="page-stack">
                  <div className="diagnostics-summary">
                    <div className="diagnostics-summary__item">
                      <div className="diagnostics-summary__label">Ack latency</div>
                      <div className="diagnostics-summary__value">
                        {overview?.avg_ack_latency_ms !== null &&
                        overview?.avg_ack_latency_ms !== undefined
                          ? `${overview.avg_ack_latency_ms.toFixed(1)} ms`
                          : "--"}
                      </div>
                    </div>
                    <div className="diagnostics-summary__item">
                      <div className="diagnostics-summary__label">Ack samples</div>
                      <div className="diagnostics-summary__value">
                        {overview?.ack_sample_count ?? 0}
                      </div>
                    </div>
                    <div className="diagnostics-summary__item">
                      <div className="diagnostics-summary__label">Recent ack warnings</div>
                      <div className="diagnostics-summary__value">
                        {overview?.ack_warning_count_recent ?? 0}
                      </div>
                    </div>
                    <div className="diagnostics-summary__item">
                      <div className="diagnostics-summary__label">Bot status</div>
                      <div className="diagnostics-summary__value">
                        {toStatusLabel(status)}
                      </div>
                    </div>
                  </div>

                  <div className="surface-panel surface-panel--subtle">
                    <div className="surface-panel__body">
                      <div className="metric-label">Data directory</div>
                      <div className="metric-detail mono-data">{dataDir || "Loading..."}</div>
                    </div>
                  </div>
                </div>
              </SectionPanel>
            </div>
          </div>
        ) : null}

          <SectionPanel
            title="Official links"
            subtitle="Use these links for EVPlus updates, Polymarket signup, repository access, Terms, and the restricted-jurisdictions policy."
          >
            <div className="space-y-4">
              <OfficialLinks includeReferral />
              <div className="text-sm leading-6 text-[var(--text-secondary)]">
                EVPoly may be unavailable in certain restricted jurisdictions due to regulatory,
                sanctions, or platform restrictions.
            </div>
          </div>
        </SectionPanel>
      </div>

      <LogsDrawer open={logsOpen} onClose={() => setLogsOpen(false)} />
    </AppShell>
  );
}
