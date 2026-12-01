import { useEffect, useMemo, useState } from "react";
import {
  AlertTriangle,
  Copy,
  Download,
  Eraser,
  ExternalLink,
  Globe,
  Loader2,
  PanelsTopLeft,
  Pencil,
  Plus,
  RefreshCw,
  RotateCcw,
  Search,
  SearchX,
  Square,
  Trash2,
  X,
} from "lucide-react";
import { Page, PageHeader, PageBody } from "@/components/layout/page";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { Badge, type BadgeProps } from "@/components/ui/badge";
import { EmptyState } from "@/components/ui/empty-state";
import { RelativeTime } from "@/components/ui/relative-time";
import { SearchableSelect } from "@/components/ui/searchable-select";
import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "@/components/ui/tooltip";
import { proxyNodeLabels, proxyNodeOptions } from "@/lib/proxy-node-labels";
import { StatusDot, type StatusDotProps } from "@/components/ui/status-dot";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
  DialogFooter,
} from "@/components/ui/dialog";
import {
  AlertDialog,
  AlertDialogContent,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogCancel,
} from "@/components/ui/alert-dialog";
import { agentCall, newCommandId } from "@/ipc/bridge";
import type {
  TemporaryWindowResult,
  TemporaryWindowSaveParams,
  TemporaryWindowTrashItem,
} from "@/ipc/generated";
import { formatDateTime } from "@/lib/format";
import { notify } from "@/lib/notify";
import { cn } from "@/lib/utils";
import { useKeeperStore } from "@/store/keeperStore";
import {
  ACCOUNT_FILTER_ALL,
  SITE_FILTER_ALL,
  SITE_FILTER_UNLINKED,
  buildLinkedAccountsPayload,
  collectAccountFilterOptions,
  collectKnownSiteNames,
  collectSiteFilterOptions,
  decodeSiteAccountFilter,
  matchesLinkedAccountFilters,
  toLinkedAccountDrafts,
  windowLinkedAccounts,
  type LinkedAccountDraftGroup,
} from "./linked-accounts";
import { LinkedAccountsEditor } from "./linked-accounts-editor";
import { LinkedAccountsSlot } from "./linked-accounts-slot";
import { HomepagePresetPicker, isValidOptionalHomepage } from "./homepage-preset-picker";
import { ChromeImportDialog } from "./chrome-import-dialog";

type WindowAction =
  | "open"
  | "close"
  | "detectRegion"
  | "clearData"
  | "remove"
  | "restore"
  | "purgeTrash";
type StatusFilter = "all" | "open" | "closed" | "issue" | "trash";
type RegionMode = "auto" | "fixed";
type BrowserEngine = "chrome" | "edge";

type ConfirmationState =
  | { action: "remove"; window: TemporaryWindowResult }
  | { action: "clearData"; window: TemporaryWindowResult }
  | { action: "purgeTrash"; trashItem: TemporaryWindowTrashItem }
  | { action: "emptyTrash" };

interface TemporaryWindowDraft {
  sessionKey: number;
  id?: string;
  name: string;
  note: string;
  homepage: string;
  browserEngine: BrowserEngine;
  proxyId: string;
  timezoneMode: RegionMode;
  localeMode: RegionMode;
  timezone: string;
  locale: string;
  linkedAccounts: LinkedAccountDraftGroup[];
  hadLinkedAccounts: boolean;
  liveEditOnly: boolean;
}

let draftSessionSeq = 0;

const REGION_PRESETS: readonly { label: string; timezone: string; locale: string }[] = [
  { label: "美西 · en-US", timezone: "America/Los_Angeles", locale: "en-US" },
  { label: "美东 · en-US", timezone: "America/New_York", locale: "en-US" },
  { label: "日本 · ja-JP", timezone: "Asia/Tokyo", locale: "ja-JP" },
  { label: "新加坡 · en-SG", timezone: "Asia/Singapore", locale: "en-SG" },
  { label: "英国 · en-GB", timezone: "Europe/London", locale: "en-GB" },
  { label: "德国 · de-DE", timezone: "Europe/Berlin", locale: "de-DE" },
  { label: "香港 · zh-HK", timezone: "Asia/Hong_Kong", locale: "zh-HK" },
  { label: "台湾 · zh-TW", timezone: "Asia/Taipei", locale: "zh-TW" },
  { label: "中国 · zh-CN", timezone: "Asia/Shanghai", locale: "zh-CN" },
];

const LOCALE_PRESETS: readonly string[] = [
  "en-US",
  "zh-CN",
  "ja-JP",
  "en-GB",
  "de-DE",
  "ko-KR",
  "zh-HK",
  "zh-TW",
];

function isValidTimezoneInput(value: string): boolean {
  const trimmed = value.trim();
  if (!trimmed || trimmed.length > 80 || /^[+-]/u.test(trimmed)) return false;
  try {
    return Boolean(new Intl.DateTimeFormat("en", { timeZone: trimmed }).resolvedOptions().timeZone);
  } catch {
    return false;
  }
}

function isValidLocaleInput(value: string): boolean {
  const trimmed = value.trim();
  if (!trimmed || trimmed.length > 80) return false;
  try {
    const canonical = Intl.getCanonicalLocales(trimmed)[0];
    return Boolean(canonical && canonical !== "und");
  } catch {
    return false;
  }
}

function windowBrowserEngine(window?: { browserEngine?: BrowserEngine } | null): BrowserEngine {
  return window?.browserEngine === "edge" ? "edge" : "chrome";
}

function browserEngineLabel(engine: BrowserEngine): string {
  return engine === "edge" ? "Microsoft Edge" : "Google Chrome";
}

function browserEngineShortLabel(engine: BrowserEngine): string {
  return engine === "edge" ? "Edge" : "Chrome";
}

function createDraft(window?: TemporaryWindowResult): TemporaryWindowDraft {
  const sessionKey = ++draftSessionSeq;
  if (!window) {
    return {
      sessionKey,
      name: "",
      note: "",
      homepage: "",
      browserEngine: "chrome",
      proxyId: "",
      timezoneMode: "auto",
      localeMode: "auto",
      timezone: "",
      locale: "",
      linkedAccounts: [],
      hadLinkedAccounts: false,
      liveEditOnly: false,
    };
  }
  const linked = windowLinkedAccounts(window);
  return {
    sessionKey,
    id: window.id,
    name: window.name,
    note: window.note,
    homepage: window.homepage,
    browserEngine: windowBrowserEngine(window),
    proxyId: window.proxyId,
    timezoneMode: window.timezoneMode ?? "auto",
    localeMode: window.localeMode ?? "auto",
    timezone: window.timezone ?? "",
    locale: window.locale ?? "",
    linkedAccounts: toLinkedAccountDrafts(linked),
    hadLinkedAccounts: linked.length > 0,
    liveEditOnly: window.state === "open",
  };
}

function windowRegionMeta(window: { timezoneMode?: RegionMode; localeMode?: RegionMode }) {
  const timezoneMode: RegionMode = window.timezoneMode ?? "auto";
  const localeMode: RegionMode = window.localeMode ?? "auto";
  const fullyFixed = timezoneMode === "fixed" && localeMode === "fixed";
  const fullyAuto = timezoneMode === "auto" && localeMode === "auto";
  const modeLabel = fullyFixed
    ? "固定"
    : fullyAuto
      ? "自动"
      : timezoneMode === "fixed"
        ? "时区固定 · 语言自动"
        : "时区自动 · 语言固定";
  return { timezoneMode, localeMode, fullyFixed, fullyAuto, modeLabel };
}

const ACTION_LABELS: Record<WindowAction, string> = {
  open: "打开窗口",
  close: "关闭窗口",
  detectRegion: "探测时区",
  clearData: "清理浏览数据",
  remove: "移入回收站",
  restore: "恢复窗口",
  purgeTrash: "彻底删除",
};

const STATE_LABELS: Record<TemporaryWindowResult["state"], string> = {
  closed: "已关闭",
  busy: "处理中",
  open: "已打开",
  close_failed: "关闭失败",
};

function getWindowStatusMeta(
  window: TemporaryWindowResult,
  isBusy: boolean
): {
  label: string;
  dot: NonNullable<StatusDotProps["status"]>;
  badgeVariant: NonNullable<BadgeProps["variant"]>;
  cardBorderClass: string;
} {
  if (isBusy) {
    return {
      label: "处理中",
      dot: "busy",
      badgeVariant: "info",
      cardBorderClass: "border-accent/60 ring-1 ring-accent/25",
    };
  }
  if (window.state === "close_failed") {
    return {
      label: STATE_LABELS.close_failed,
      dot: "failed",
      badgeVariant: "danger",
      cardBorderClass: "border-danger/60 ring-1 ring-danger/25",
    };
  }
  if (window.state === "open") {
    return {
      label: STATE_LABELS.open,
      dot: "ok",
      badgeVariant: "ok",
      cardBorderClass: "border-ok/50 ring-1 ring-ok/20",
    };
  }
  return {
    label: STATE_LABELS.closed,
    dot: "unknown",
    badgeVariant: "neutral",
    cardBorderClass: "border-subtle hover:border-line",
  };
}

function formatLatencyBadge(ms: number | null, ok: boolean | null) {
  if (ok === false) {
    return <span className="text-2xs text-danger tabular">测速失败</span>;
  }
  if (ok !== true || ms === null) return null;
  const colorClass = ms < 200 ? "text-ok" : ms < 500 ? "text-warn" : "text-danger";
  return <span className={cn("font-mono text-2xs tabular", colorClass)}>{ms}ms</span>;
}

export function TemporaryWindowsPage() {
  const windows = useKeeperStore((state) => state.temporaryWindows);
  const trashItems = useKeeperStore((state) => state.temporaryWindowsTrash);
  const homepagePresets = useKeeperStore((state) => state.temporaryWindowHomepagePresets);
  const proxies = useKeeperStore((state) => state.proxies);
  const connection = useKeeperStore((state) => state.connection);
  const draining = useKeeperStore((state) => state.draining);
  const operations = useKeeperStore((state) => state.operations);
  const runOperation = useKeeperStore((state) => state.runOperation);

  const [query, setQuery] = useState("");
  const [statusFilter, setStatusFilter] = useState<StatusFilter>("all");
  const [siteFilter, setSiteFilter] = useState<string>(SITE_FILTER_ALL);
  const [accountFilter, setAccountFilter] = useState<string>(ACCOUNT_FILTER_ALL);
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState(false);
  const [draft, setDraft] = useState<TemporaryWindowDraft | null>(null);
  const [saving, setSaving] = useState(false);
  const [pending, setPending] = useState<Map<string, WindowAction>>(new Map());
  const [emptyingTrash, setEmptyingTrash] = useState(false);
  const [confirmation, setConfirmation] = useState<ConfirmationState | null>(null);
  const [clearLinkedAccounts, setClearLinkedAccounts] = useState(false);
  const [dangerConfirmed, setDangerConfirmed] = useState(false);
  const [restoreTarget, setRestoreTarget] = useState<{
    item: TemporaryWindowTrashItem;
    proxyId: string;
  } | null>(null);
  const [chromeImportOpen, setChromeImportOpen] = useState(false);

  const disabled = !connection.connected || draining;
  const isTrashView = statusFilter === "trash";
  const usableNodes = proxies.nodes.filter((node) => node.enabled && !node.missing);
  const nodeLabels = proxyNodeLabels(proxies);

  const filterSource = isTrashView ? trashItems : windows;
  const knownSites = useMemo(
    () => collectKnownSiteNames([...windows, ...trashItems]),
    [windows, trashItems]
  );
  const siteFilterOptions = useMemo(() => collectSiteFilterOptions(filterSource), [filterSource]);
  const accountFilterOptions = useMemo(
    () => collectAccountFilterOptions(filterSource, siteFilter),
    [filterSource, siteFilter]
  );
  const hasAnyLinkedAccounts = useMemo(
    () => filterSource.some((win) => windowLinkedAccounts(win).length > 0),
    [filterSource]
  );

  useEffect(() => {
    if (siteFilter !== SITE_FILTER_ALL && !siteFilterOptions.some((o) => o.value === siteFilter)) {
      setSiteFilter(SITE_FILTER_ALL);
      setAccountFilter(ACCOUNT_FILTER_ALL);
      return;
    }
    if (
      accountFilter !== ACCOUNT_FILTER_ALL &&
      !accountFilterOptions.some((o) => o.value === accountFilter)
    ) {
      setAccountFilter(ACCOUNT_FILTER_ALL);
    }
  }, [siteFilter, accountFilter, siteFilterOptions, accountFilterOptions]);

  const activeOp = (windowId: string) =>
    operations.find(
      (op) => op.resourceId === windowId && ["queued", "running"].includes(op.state)
    );

  const busy = (window: TemporaryWindowResult) =>
    pending.has(window.id) || window.state === "busy" || Boolean(activeOp(window.id));

  const trashBusy = (id: string) =>
    emptyingTrash || pending.has(id) || Boolean(activeOp(id));

  const isProbing = (window: TemporaryWindowResult) =>
    pending.get(window.id) === "detectRegion" ||
    activeOp(window.id)?.kind === "temporary-window-detectRegion";

  const isNodeUnavailable = (proxyId: string) => {
    const node = proxies.nodes.find((item) => item.id === proxyId);
    return !node || node.missing || !node.enabled;
  };

  const isWindowOpen = (window: TemporaryWindowResult) =>
    window.state === "open" ||
    window.state === "close_failed" ||
    (window.state === "busy" && window.openedAt !== null);

  const refresh = async () => {
    setLoading(true);
    try {
      const [listResult, trashResult, presetsResult] = await Promise.all([
        agentCall("temporaryWindows.list", {}),
        agentCall("temporaryWindows.listTrash", {}).catch(() => null),
        agentCall("temporaryWindows.listHomepagePresets", {}).catch(() => null),
      ]);
      useKeeperStore.setState((state) => ({
        temporaryWindows: Array.isArray(listResult) ? listResult : state.temporaryWindows,
        ...(Array.isArray(trashResult) ? { temporaryWindowsTrash: trashResult } : {}),
        ...(Array.isArray(presetsResult) ? { temporaryWindowHomepagePresets: presetsResult } : {}),
      }));
      setLoadError(false);
    } catch (error) {
      setLoadError(true);
      notify.error("读取临时窗口失败", error);
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    if (connection.connected) void refresh();
  }, [connection.connected]);

  const closeConfirmation = () => {
    setConfirmation(null);
    setClearLinkedAccounts(false);
    setDangerConfirmed(false);
  };

  const perform = async (
    action: "open" | "close" | "detectRegion" | "clearData" | "remove",
    window: TemporaryWindowResult,
    options?: { clearLinkedAccounts?: boolean }
  ) => {
    setPending((current) => new Map(current).set(window.id, action));
    try {
      if (action === "clearData") {
        await runOperation(
          "temporaryWindows.clearData",
          options?.clearLinkedAccounts
            ? { id: window.id, clearLinkedAccounts: true }
            : { id: window.id }
        );
      } else {
        await runOperation(`temporaryWindows.${action}`, { id: window.id });
      }
      if (action === "remove") {
        notify.success("已移入回收站", "配置与浏览器数据已保留，可在「回收站」标签页恢复");
      } else {
        notify.success(`${ACTION_LABELS[action]}成功`);
      }
      setConfirmation((current) => {
        if (
          current &&
          (current.action === "remove" || current.action === "clearData") &&
          current.window.id === window.id &&
          current.action === action
        ) {
          setClearLinkedAccounts(false);
          setDangerConfirmed(false);
          return null;
        }
        return current;
      });
    } catch (error) {
      notify.error(`${ACTION_LABELS[action]}失败`, error);
    } finally {
      setPending((current) => {
        const next = new Map(current);
        next.delete(window.id);
        return next;
      });
    }
  };

  const performRestore = async (item: TemporaryWindowTrashItem, proxyId?: string) => {
    setPending((current) => new Map(current).set(item.id, "restore"));
    try {
      await runOperation(
        "temporaryWindows.restore",
        proxyId ? { id: item.id, proxyId } : { id: item.id }
      );
      notify.success("临时窗口已恢复", `「${item.name}」已回到窗口列表`);
      setRestoreTarget((current) => (current?.item.id === item.id ? null : current));
    } catch (error) {
      notify.error("恢复窗口失败", error);
    } finally {
      setPending((current) => {
        const next = new Map(current);
        next.delete(item.id);
        return next;
      });
    }
  };

  const handleRestoreClick = (item: TemporaryWindowTrashItem) => {
    const nodeExists = proxies.nodes.some((node) => node.id === item.proxyId && !node.missing);
    if (nodeExists) {
      void performRestore(item);
    } else {
      setRestoreTarget({
        item,
        proxyId: usableNodes[0]?.id ?? "",
      });
    }
  };

  const performPurgeTrash = async (item: TemporaryWindowTrashItem) => {
    setPending((current) => new Map(current).set(item.id, "purgeTrash"));
    try {
      await runOperation("temporaryWindows.purgeTrash", { id: item.id });
      notify.success("已彻底删除临时窗口", `「${item.name}」及其浏览器数据已永久清除`);
      setConfirmation((current) => {
        if (current?.action === "purgeTrash" && current.trashItem.id === item.id) {
          setDangerConfirmed(false);
          return null;
        }
        return current;
      });
    } catch (error) {
      notify.error("彻底删除失败", error);
    } finally {
      setPending((current) => {
        const next = new Map(current);
        next.delete(item.id);
        return next;
      });
    }
  };

  const performEmptyTrash = async () => {
    setEmptyingTrash(true);
    try {
      await runOperation("temporaryWindows.emptyTrash", {});
      notify.success("已清空回收站");
      closeConfirmation();
    } catch (error) {
      notify.error("清空回收站失败", error);
    } finally {
      setEmptyingTrash(false);
    }
  };

  const handleAddHomepagePreset = async (input: { label?: string; url: string }) => {
    try {
      const updated = await agentCall(
        "temporaryWindows.addHomepagePreset",
        input,
        await newCommandId()
      );
      if (Array.isArray(updated)) {
        useKeeperStore.setState({ temporaryWindowHomepagePresets: updated });
      }
      notify.success("已添加主页预设");
    } catch (error) {
      notify.error("添加主页预设失败", error);
      throw error;
    }
  };

  const handleRemoveHomepagePreset = async (id: string) => {
    try {
      const updated = await agentCall(
        "temporaryWindows.removeHomepagePreset",
        { id },
        await newCommandId()
      );
      if (Array.isArray(updated)) {
        useKeeperStore.setState({ temporaryWindowHomepagePresets: updated });
      }
      notify.success("已删除主页预设");
    } catch (error) {
      notify.error("删除主页预设失败", error);
    }
  };

  const linkedAccountsResult = useMemo(
    () =>
      draft
        ? buildLinkedAccountsPayload(draft.linkedAccounts)
        : { value: [], error: null },
    [draft]
  );

  const homepageValid = draft === null || isValidOptionalHomepage(draft.homepage);

  const save = async (event: React.FormEvent) => {
    event.preventDefault();
    if (!draft || saving || linkedAccountsResult.error || !homepageValid) return;
    setSaving(true);
    try {
      const includeLinkedAccounts =
        linkedAccountsResult.value.length > 0 || draft.hadLinkedAccounts;
      const payload: TemporaryWindowSaveParams = {
        ...(draft.id
          ? { id: draft.id }
          : draft.browserEngine === "edge"
            ? { browserEngine: "edge" }
            : {}),
        name: draft.name,
        note: draft.note,
        homepage: draft.homepage.trim(),
        proxyId: draft.proxyId,
        timezoneMode: draft.timezoneMode,
        localeMode: draft.localeMode,
        ...(draft.timezoneMode === "fixed" ? { timezone: draft.timezone.trim() } : {}),
        ...(draft.localeMode === "fixed" ? { locale: draft.locale.trim() } : {}),
        ...(includeLinkedAccounts ? { linkedAccounts: linkedAccountsResult.value } : {}),
      };
      const saved = await agentCall("temporaryWindows.save", payload, await newCommandId());
      useKeeperStore.setState((state) => ({
        temporaryWindows: state.temporaryWindows.some((item) => item.id === saved.id)
          ? state.temporaryWindows.map((item) => (item.id === saved.id ? saved : item))
          : [...state.temporaryWindows, saved],
      }));
      setDraft(null);
      notify.success("临时窗口已保存");
      const savedTimezoneMode = saved.timezoneMode ?? "auto";
      const savedLocaleMode = saved.localeMode ?? "auto";
      const needsDetect =
        !draft.liveEditOnly &&
        saved.state === "closed" &&
        ((savedTimezoneMode === "auto" && !saved.timezone) ||
          (savedLocaleMode === "auto" && !saved.locale));
      if (needsDetect) void perform("detectRegion", saved);
    } catch (error) {
      notify.error("保存临时窗口失败", error);
    } finally {
      setSaving(false);
    }
  };

  const handleCopyText = async (label: string, text: string) => {
    if (!navigator.clipboard?.writeText) {
      notify.error(`复制${label}失败`, "当前环境不支持剪贴板写入");
      return;
    }
    try {
      await navigator.clipboard.writeText(text);
      notify.success(`已复制${label}`, text);
    } catch (error) {
      notify.error(`复制${label}失败`, error);
    }
  };

  const handleSiteFilterChange = (nextSite: string) => {
    setSiteFilter(nextSite);
    if (nextSite === SITE_FILTER_UNLINKED) {
      setAccountFilter(ACCOUNT_FILTER_ALL);
      return;
    }
    if (nextSite !== SITE_FILTER_ALL && accountFilter !== ACCOUNT_FILTER_ALL) {
      const decoded = decodeSiteAccountFilter(accountFilter);
      if (!decoded || decoded.siteKey !== nextSite) {
        setAccountFilter(ACCOUNT_FILTER_ALL);
      }
    }
  };

  const resetAllFilters = () => {
    setQuery("");
    if (!isTrashView) setStatusFilter("all");
    setSiteFilter(SITE_FILTER_ALL);
    setAccountFilter(ACCOUNT_FILTER_ALL);
  };

  const openCount = windows.filter(isWindowOpen).length;
  const closedCount = windows.length - openCount;
  const issueCount = windows.filter(
    (w) => w.state === "close_failed" || isNodeUnavailable(w.proxyId)
  ).length;

  const normalizedQuery = query.trim().toLocaleLowerCase();
  const hasActiveFilter = isTrashView
    ? normalizedQuery.length > 0 ||
      siteFilter !== SITE_FILTER_ALL ||
      accountFilter !== ACCOUNT_FILTER_ALL
    : normalizedQuery.length > 0 ||
      statusFilter !== "all" ||
      siteFilter !== SITE_FILTER_ALL ||
      accountFilter !== ACCOUNT_FILTER_ALL;

  const matchesSearchQuery = (item: {
    name: string;
    note: string;
    homepage: string;
    browserEngine?: BrowserEngine;
    proxyId: string;
    proxyName: string | null;
    timezone: string | null;
    locale: string | null;
    exitIp: string | null;
    linkedAccounts?: TemporaryWindowResult["linkedAccounts"];
  }) => {
    if (!normalizedQuery) return true;
    const nodeName = nodeLabels.get(item.proxyId) ?? item.proxyName ?? "";
    const engine = windowBrowserEngine(item);
    const linkedSearchText = windowLinkedAccounts(item)
      .flatMap((entry) => [entry.site, ...entry.accounts])
      .join(" ");
    return [
      item.name,
      item.note,
      item.homepage,
      browserEngineLabel(engine),
      item.timezone ?? "",
      item.locale ?? "",
      item.exitIp ?? "",
      nodeName,
      linkedSearchText,
    ]
      .join(" ")
      .toLocaleLowerCase()
      .includes(normalizedQuery);
  };

  const filtered = windows.filter((window) => {
    if (statusFilter === "open" && !isWindowOpen(window)) return false;
    if (statusFilter === "closed" && isWindowOpen(window)) return false;
    if (
      statusFilter === "issue" &&
      window.state !== "close_failed" &&
      !isNodeUnavailable(window.proxyId)
    ) {
      return false;
    }
    if (!matchesLinkedAccountFilters(window, siteFilter, accountFilter)) return false;
    return matchesSearchQuery(window);
  });

  const filteredTrash = trashItems.filter((item) => {
    if (!matchesLinkedAccountFilters(item, siteFilter, accountFilter)) return false;
    return matchesSearchQuery(item);
  });

  const timezoneInvalid =
    draft !== null &&
    draft.timezoneMode === "fixed" &&
    draft.timezone.trim().length > 0 &&
    !isValidTimezoneInput(draft.timezone);
  const localeInvalid =
    draft !== null &&
    draft.localeMode === "fixed" &&
    draft.locale.trim().length > 0 &&
    !isValidLocaleInput(draft.locale);
  const timezoneMissing =
    draft !== null &&
    draft.timezoneMode === "fixed" &&
    draft.timezone.trim().length === 0;
  const localeMissing =
    draft !== null &&
    draft.localeMode === "fixed" &&
    draft.locale.trim().length === 0;

  const filterTabs: {
    id: StatusFilter;
    label: string;
    count: number;
    dot?: StatusDotProps["status"];
  }[] = [
    { id: "all", label: "全部", count: windows.length },
    { id: "open", label: "运行中", count: openCount, dot: openCount > 0 ? "ok" : undefined },
    { id: "closed", label: "已关闭", count: closedCount },
    ...(issueCount > 0 || statusFilter === "issue"
      ? [{ id: "issue" as const, label: "异常", count: issueCount, dot: "failed" as const }]
      : []),
    { id: "trash", label: "回收站", count: trashItems.length },
  ];

  const confirmationBusy = (() => {
    if (!confirmation) return false;
    if (confirmation.action === "emptyTrash") return emptyingTrash;
    if (confirmation.action === "purgeTrash") return pending.has(confirmation.trashItem.id);
    return pending.has(confirmation.window.id);
  })();

  const requiresCheckboxConfirm =
    confirmation?.action === "clearData" ||
    confirmation?.action === "purgeTrash" ||
    confirmation?.action === "emptyTrash";

  return (
    <Page>
      <PageHeader
        title="临时窗口"
        description="独立选择出口节点，支持多网站关联账号筛选与回收站恢复，按出口 IP 自动推测或固定设置时区与语言。"
        actions={
          <>
            <Button
              size="sm"
              variant="outline"
              className="h-8 text-xs gap-1.5"
              onClick={() => void refresh()}
              disabled={disabled || loading}
            >
              <RefreshCw className={cn("size-3.5", loading && "animate-spin")} />
              刷新
            </Button>
            <Button
              size="sm"
              variant="outline"
              className="h-8 text-xs gap-1.5"
              disabled={disabled}
              onClick={() => setChromeImportOpen(true)}
            >
              <Download className="size-3.5" />
              从 Chrome 导入
            </Button>
            <Button
              size="sm"
              className="h-8 text-xs gap-1.5"
              disabled={disabled}
              onClick={() => setDraft(createDraft())}
            >
              <Plus className="size-3.5" />
              新增窗口
            </Button>
          </>
        }
      />

      {/* 顶部筛选与状态统计栏 */}
      <div className="mb-4 flex flex-wrap items-center gap-2.5">
        <div className="relative w-64 sm:w-72">
          <Search
            aria-hidden="true"
            className="pointer-events-none absolute left-2.5 top-2 size-3.5 text-muted"
          />
          <Input
            aria-label="搜索临时窗口"
            placeholder="搜索名称、备注、网站、账号、节点或 IP…"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            className="h-8 pl-8 pr-7 text-xs"
          />
          {query && (
            <button
              type="button"
              aria-label="清空搜索"
              onClick={() => setQuery("")}
              className="absolute right-2 top-2 text-muted hover:text-primary"
            >
              <X className="size-3.5" />
            </button>
          )}
        </div>

        <div
          role="group"
          aria-label="窗口状态筛选"
          className="inline-flex h-8 items-center gap-0.5 rounded-control border border-subtle bg-sunken p-0.5"
        >
          {filterTabs.map((tab) => {
            const active = statusFilter === tab.id;
            return (
              <button
                key={tab.id}
                type="button"
                onClick={() => setStatusFilter(tab.id)}
                className={cn(
                  "inline-flex h-full items-center gap-1.5 rounded-chip px-2.5 text-xs transition-colors",
                  active
                    ? "bg-panel font-medium text-primary shadow-panel"
                    : "text-secondary hover:text-primary"
                )}
              >
                {tab.dot && <StatusDot status={tab.dot} className="size-1.5" />}
                <span>{tab.label}</span>
                <span
                  className={cn(
                    "text-2xs tabular",
                    active ? "text-secondary" : "text-muted"
                  )}
                >
                  {tab.count}
                </span>
              </button>
            );
          })}
        </div>

        <SearchableSelect
          id="temporary-site-filter"
          label="按网站筛选"
          value={siteFilter}
          onValueChange={handleSiteFilterChange}
          options={siteFilterOptions}
          disabled={filterSource.length === 0}
          className="h-8 w-40 justify-between px-2.5 text-xs font-normal"
        />

        <SearchableSelect
          id="temporary-account-filter"
          label="按网站账号筛选"
          value={accountFilter}
          onValueChange={setAccountFilter}
          options={accountFilterOptions}
          disabled={!hasAnyLinkedAccounts || siteFilter === SITE_FILTER_UNLINKED}
          className="h-8 w-52 justify-between px-2.5 text-xs font-normal"
        />

        {hasActiveFilter && (
          <Button
            variant="ghost"
            size="sm"
            onClick={resetAllFilters}
            className="h-8 px-2.5 text-xs text-muted hover:text-primary"
          >
            <X className="size-3.5" />
            清除筛选
          </Button>
        )}

        <div className="ml-auto flex items-center gap-3 text-xs text-muted tabular">
          <span>可用节点 {usableNodes.length}</span>
          <span className="text-subtle">·</span>
          <span>
            {isTrashView
              ? hasActiveFilter
                ? `${filteredTrash.length} / ${trashItems.length} 个已删除`
                : `${trashItems.length} 个已删除`
              : hasActiveFilter
                ? `${filtered.length} / ${windows.length} 个窗口`
                : `${windows.length} 个窗口`}
          </span>
        </div>
      </div>

      <PageBody className="pb-12">
        {loadError && (
          <div
            role="alert"
            className="mb-4 rounded-panel border border-danger bg-danger-soft px-3.5 py-2 text-xs text-danger"
          >
            临时窗口读取失败，请点击刷新重试。
          </div>
        )}

        {isTrashView ? (
          <>
            <div className="mb-4 flex flex-wrap items-center justify-between gap-2 rounded-panel border border-subtle bg-panel px-3.5 py-2.5 text-xs">
              <p className="text-secondary">
                回收站中的临时窗口完整保留配置、关联账号与全部浏览器数据，不会自动清理；可随时恢复，或手动彻底删除释放磁盘空间。
              </p>
              <Button
                size="sm"
                variant="outline"
                disabled={disabled || trashItems.length === 0 || emptyingTrash}
                onClick={() => {
                  setDangerConfirmed(false);
                  setConfirmation({ action: "emptyTrash" });
                }}
                className="h-7 shrink-0 px-2.5 text-xs gap-1.5 text-danger hover:bg-danger hover:text-danger-content"
              >
                {emptyingTrash ? (
                  <Loader2 className="size-3.5 animate-spin" />
                ) : (
                  <Trash2 className="size-3.5" />
                )}
                清空回收站
              </Button>
            </div>

            {!loading && filteredTrash.length === 0 && (
              <EmptyState
                icon={hasActiveFilter ? <SearchX /> : <Trash2 />}
                title={hasActiveFilter ? "回收站中没有匹配的临时窗口" : "回收站为空"}
                description={
                  hasActiveFilter
                    ? "当前搜索或关联账号筛选下没有匹配的回收站记录。"
                    : "删除的临时窗口会先移入回收站，完整保留配置与浏览器数据，可随时在此恢复。"
                }
                action={
                  hasActiveFilter ? (
                    <Button size="sm" variant="outline" onClick={resetAllFilters}>
                      清除筛选
                    </Button>
                  ) : (
                    <Button
                      size="sm"
                      variant="outline"
                      onClick={() => setStatusFilter("all")}
                    >
                      返回全部窗口
                    </Button>
                  )
                }
              />
            )}

            {filteredTrash.length > 0 && (
              <div className="grid grid-cols-[repeat(auto-fill,minmax(min(300px,100%),350px))] items-stretch justify-start gap-3.5">
                {filteredTrash.map((item) => {
                  const node = proxies.nodes.find((candidate) => candidate.id === item.proxyId);
                  const nodeExists = Boolean(node && !node.missing);
                  const nodeUnavailable = !node || node.missing || !node.enabled;
                  const nodeDisplayName = nodeExists && node
                    ? nodeLabels.get(item.proxyId) ?? node.name
                    : `${item.proxyName || node?.name || "原节点"}（已失效）`;
                  const isItemBusy = trashBusy(item.id);
                  const engine = windowBrowserEngine(item);
                  const region = windowRegionMeta(item);
                  const linkedAccounts = windowLinkedAccounts(item);

                  return (
                    <article
                      key={item.id}
                      aria-label={`回收站临时窗口 ${item.name}`}
                      className="flex flex-col rounded-panel border border-subtle bg-panel shadow-panel transition-colors hover:border-line"
                    >
                      <div className="flex items-start justify-between gap-2.5 px-3.5 pt-3 pb-2">
                        <div className="min-w-0 flex-1">
                          <h2
                            className="truncate text-base font-semibold leading-snug text-primary"
                            title={item.name}
                          >
                            {item.name}
                          </h2>
                          <p
                            className="mt-0.5 truncate text-xs text-muted"
                            title={item.note || undefined}
                          >
                            {item.note || "未填写备注"}
                          </p>
                        </div>
                        <div className="flex shrink-0 items-center gap-1">
                          <Badge
                            variant={engine === "edge" ? "info" : "neutral"}
                            title={`浏览器内核：${browserEngineLabel(engine)}`}
                            className="shrink-0 px-1.5 py-0.5 text-2xs font-medium leading-none"
                          >
                            {browserEngineShortLabel(engine)}
                          </Badge>
                          <Badge
                            variant="neutral"
                            className="shrink-0 gap-1 px-1.5 py-0.5 text-2xs font-medium leading-none"
                          >
                            已删除
                          </Badge>
                        </div>
                      </div>

                      <div className="flex flex-1 flex-col gap-2 px-3.5 pb-2.5 text-xs">
                        <div className="space-y-1.5">
                          <div className="flex items-center justify-between gap-2">
                            <span className="shrink-0 text-muted">原出口节点</span>
                            <span
                              className={cn(
                                "truncate font-medium",
                                !nodeExists
                                  ? "text-warn"
                                  : nodeUnavailable
                                    ? "text-danger"
                                    : "text-primary"
                              )}
                              title={nodeDisplayName}
                            >
                              {nodeDisplayName}
                            </span>
                          </div>

                          <div className="flex items-center justify-between gap-3">
                            <span className="shrink-0 text-muted">默认主页</span>
                            {item.homepage ? (
                              <span
                                className="truncate font-mono text-2xs text-secondary"
                                title={item.homepage}
                              >
                                {item.homepage}
                              </span>
                            ) : (
                              <span className="truncate text-2xs text-muted">新标签页（留空）</span>
                            )}
                          </div>
                        </div>

                        <LinkedAccountsSlot
                          windowName={item.name}
                          linkedAccounts={linkedAccounts}
                          siteFilter={siteFilter}
                          accountFilter={accountFilter}
                          normalizedQuery={normalizedQuery}
                          canEdit={false}
                          onCopyAccount={(account) => void handleCopyText("关联账号", account)}
                          onCopyAllAccounts={(text) => void handleCopyText("全部关联账号", text)}
                        />

                        <div className="rounded-control border border-subtle/70 bg-sunken/70 px-2.5 py-2 space-y-1">
                          <div className="flex items-center justify-between gap-2">
                            <div className="flex shrink-0 items-center gap-1.5">
                              <span className="text-2xs text-muted">时区环境</span>
                              <span
                                className={cn(
                                  "rounded-sm border px-1 py-px text-2xs leading-none",
                                  region.fullyAuto
                                    ? "border-subtle bg-panel text-muted"
                                    : "border-accent/30 bg-accent-soft text-accent"
                                )}
                              >
                                {region.modeLabel}
                              </span>
                            </div>
                            <div className="flex min-w-0 items-center gap-1.5">
                              <span className="truncate font-mono text-2xs text-primary">
                                {item.timezone || (region.timezoneMode === "auto" ? "待探测" : "未设置")}
                              </span>
                              {item.locale && (
                                <span className="shrink-0 rounded-sm bg-panel px-1 py-px font-mono text-2xs text-muted border border-subtle">
                                  {item.locale}
                                </span>
                              )}
                            </div>
                          </div>

                          <div className="flex items-center justify-between gap-2 border-t border-subtle/60 pt-1 text-2xs text-muted">
                            <span
                              className="truncate"
                              title={`移入回收站时间：${formatDateTime(item.deletedAt, { seconds: true })}`}
                            >
                              删除于 <RelativeTime value={item.deletedAt} />
                            </span>
                            {!nodeExists && (
                              <span className="shrink-0 text-warn">恢复时需重选节点</span>
                            )}
                          </div>
                        </div>
                      </div>

                      <div className="mt-auto flex items-center justify-between gap-1.5 border-t border-subtle bg-sunken/40 px-2.5 py-1.5">
                        <Button
                          size="sm"
                          className="h-7 px-2.5 text-xs gap-1.5"
                          disabled={disabled || isItemBusy}
                          onClick={() => handleRestoreClick(item)}
                        >
                          {pending.get(item.id) === "restore" ? (
                            <Loader2 className="size-3.5 animate-spin" />
                          ) : (
                            <RotateCcw className="size-3.5" />
                          )}
                          恢复
                        </Button>

                        <Button
                          size="sm"
                          variant="ghost"
                          className="h-7 px-2 text-xs gap-1 text-danger hover:bg-danger hover:text-danger-content"
                          disabled={disabled || isItemBusy}
                          onClick={() => {
                            setDangerConfirmed(false);
                            setConfirmation({ action: "purgeTrash", trashItem: item });
                          }}
                        >
                          {pending.get(item.id) === "purgeTrash" ? (
                            <Loader2 className="size-3.5 animate-spin" />
                          ) : (
                            <Trash2 className="size-3.5" />
                          )}
                          彻底删除
                        </Button>
                      </div>
                    </article>
                  );
                })}
              </div>
            )}
          </>
        ) : (
          <>
            {!loading && filtered.length === 0 && (
              <EmptyState
                icon={hasActiveFilter ? <SearchX /> : <PanelsTopLeft />}
                title={hasActiveFilter ? "没有匹配的临时窗口" : "还没有临时窗口"}
                description={
                  hasActiveFilter
                    ? "当前搜索、状态或关联账号筛选下没有匹配的窗口，请尝试放宽条件。"
                    : "每个临时窗口拥有独立的浏览器 Profile 与出口节点，可关联多个网站的多个账号，也支持从本机 Chrome 直接迁移。"
                }
                action={
                  hasActiveFilter ? (
                    <Button size="sm" variant="outline" onClick={resetAllFilters}>
                      清除筛选
                    </Button>
                  ) : (
                    <div className="flex items-center gap-2">
                      <Button
                        size="sm"
                        variant="outline"
                        disabled={disabled}
                        onClick={() => setChromeImportOpen(true)}
                      >
                        <Download className="size-3.5" />
                        从 Chrome 导入
                      </Button>
                      <Button
                        size="sm"
                        disabled={disabled}
                        onClick={() => setDraft(createDraft())}
                      >
                        <Plus className="size-3.5" />
                        创建第一个窗口
                      </Button>
                    </div>
                  )
                }
              />
            )}

            {filtered.length > 0 && (
              // 等高卡片网格（items-stretch）：配合固定单行关联账号槽位，保证全页所有卡片高度一致。
              <div className="grid grid-cols-[repeat(auto-fill,minmax(min(300px,100%),350px))] items-stretch justify-start gap-3.5">
                {filtered.map((window) => {
                  const node = proxies.nodes.find((item) => item.id === window.proxyId);
                  const nodeDisplayName =
                    nodeLabels.get(window.proxyId) ??
                    `${window.proxyName || "节点已丢失"}（不可用）`;
                  const unavailable = !node || node.missing || !node.enabled;
                  const isBusy = busy(window);
                  const probing = isProbing(window);
                  const isClosed = window.state === "closed";
                  const canLiveEdit = window.state === "open";
                  const canEdit = !disabled && !isBusy && (isClosed || canLiveEdit);
                  const engine = windowBrowserEngine(window);
                  const statusMeta = getWindowStatusMeta(window, isBusy);
                  const region = windowRegionMeta(window);
                  const linkedAccounts = windowLinkedAccounts(window);

                  return (
                    <article
                      key={window.id}
                      aria-label={`临时窗口 ${window.name}`}
                      className={cn(
                        "flex flex-col rounded-panel border bg-panel shadow-panel transition-colors",
                        statusMeta.cardBorderClass
                      )}
                    >
                      {/* 卡头：紧凑名称 + 代理扩展提醒图标 + 内核与状态微标签 */}
                      <div className="flex items-start justify-between gap-2 px-3.5 pt-3 pb-2">
                        <div className="min-w-0 flex-1">
                          <h2
                            className="truncate text-base font-semibold leading-snug text-primary"
                            title={window.name}
                          >
                            {window.name}
                          </h2>
                          <p
                            className="mt-0.5 truncate text-xs text-muted"
                            title={window.note || undefined}
                          >
                            {window.note || "未填写备注"}
                          </p>
                        </div>
                        <div className="flex shrink-0 items-center gap-1">
                          {window.pendingProxyExtensionCheck && (
                            <TooltipProvider>
                              <Tooltip>
                                <TooltipTrigger asChild>
                                  <span
                                    role="img"
                                    aria-label="检测到代理扩展，首次打开将仅进入 chrome://extensions"
                                    title="检测到代理扩展：停用代理扩展前打开将仅进入 chrome://extensions，停用并关闭窗口后再访问主页。"
                                    className="inline-flex size-5 items-center justify-center rounded-chip border border-warn/50 bg-warn-soft/60 text-warn"
                                  >
                                    <AlertTriangle className="size-3" />
                                  </span>
                                </TooltipTrigger>
                                <TooltipContent className="max-w-xs text-xs leading-relaxed">
                                  检测到代理扩展：停用代理扩展前打开将仅进入 chrome://extensions，停用并关闭窗口后再访问主页。
                                </TooltipContent>
                              </Tooltip>
                            </TooltipProvider>
                          )}
                          <Badge
                            variant={engine === "edge" ? "info" : "neutral"}
                            title={`浏览器内核：${browserEngineLabel(engine)}`}
                            className="shrink-0 px-1.5 py-0.5 text-2xs font-medium leading-none"
                          >
                            {browserEngineShortLabel(engine)}
                          </Badge>
                          <Badge
                            variant={statusMeta.badgeVariant}
                            className="shrink-0 gap-1.5 px-1.5 py-0.5 text-2xs font-medium leading-none"
                          >
                            <StatusDot status={statusMeta.dot} className="size-1.5" />
                            {statusMeta.label}
                          </Badge>
                        </div>
                      </div>

                      {/* 卡身：节点、主页、定高关联账号槽与环境快照面板 */}
                      <div className="flex flex-1 flex-col gap-2 px-3.5 pb-2.5 text-xs">
                        <div className="space-y-1.5">
                          <div className="flex items-center justify-between gap-2">
                            <span className="shrink-0 text-muted">出口节点</span>
                            <div className="flex min-w-0 items-center gap-1.5">
                              {!unavailable &&
                                node &&
                                formatLatencyBadge(node.latencyMs, node.latencyOk)}
                              <span
                                className={cn(
                                  "truncate font-medium",
                                  unavailable ? "text-danger" : "text-primary"
                                )}
                                title={nodeDisplayName}
                              >
                                {nodeDisplayName}
                              </span>
                            </div>
                          </div>

                          <div className="flex items-center justify-between gap-3">
                            <span className="shrink-0 text-muted">默认主页</span>
                            {window.homepage ? (
                              <span
                                className="truncate font-mono text-2xs text-secondary"
                                title={window.homepage}
                              >
                                {window.homepage}
                              </span>
                            ) : (
                              <span className="truncate text-2xs text-muted">
                                新标签页（留空）
                              </span>
                            )}
                          </div>
                        </div>

                        <LinkedAccountsSlot
                          windowName={window.name}
                          linkedAccounts={linkedAccounts}
                          siteFilter={siteFilter}
                          accountFilter={accountFilter}
                          normalizedQuery={normalizedQuery}
                          canEdit={canEdit}
                          onEdit={() => setDraft(createDraft(window))}
                          onCopyAccount={(account) => void handleCopyText("关联账号", account)}
                          onCopyAllAccounts={(text) => void handleCopyText("全部关联账号", text)}
                        />

                        {/* 凹陷环境快照区 */}
                        <div className="rounded-control border border-subtle/70 bg-sunken/70 px-2.5 py-2 space-y-1">
                          <div className="flex items-center justify-between gap-2">
                            <div className="flex shrink-0 items-center gap-1.5">
                              <span className="text-2xs text-muted">时区环境</span>
                              <span
                                className={cn(
                                  "rounded-sm border px-1 py-px text-2xs leading-none",
                                  region.fullyAuto
                                    ? "border-subtle bg-panel text-muted"
                                    : "border-accent/30 bg-accent-soft text-accent"
                                )}
                              >
                                {region.modeLabel}
                              </span>
                            </div>
                            <div className="flex min-w-0 items-center gap-1.5">
                              <span className="truncate font-mono text-2xs text-primary">
                                {window.timezone ||
                                  (region.timezoneMode === "auto" ? "待探测" : "未设置")}
                              </span>
                              {window.locale && (
                                <span className="shrink-0 rounded-sm bg-panel px-1 py-px font-mono text-2xs text-muted border border-subtle">
                                  {window.locale}
                                </span>
                              )}
                            </div>
                          </div>

                          <div className="flex items-center justify-between gap-2">
                            <span className="shrink-0 text-2xs text-muted">出口 IP</span>
                            {window.exitIp ? (
                              <button
                                type="button"
                                onClick={() => void handleCopyText("出口 IP", window.exitIp!)}
                                title={`${window.exitIp} (点击复制)`}
                                className="group inline-flex items-center gap-1 font-mono text-2xs tabular text-secondary hover:text-accent transition-colors"
                              >
                                <span>{window.exitIp}</span>
                                <Copy className="size-2.5 opacity-0 transition-opacity group-hover:opacity-70" />
                              </button>
                            ) : (
                              <span className="font-mono text-2xs text-muted">—</span>
                            )}
                          </div>

                          <div className="flex items-center justify-between gap-2 border-t border-subtle/60 pt-1 text-2xs text-muted">
                            <span
                              className="truncate"
                              title={
                                !region.fullyFixed && window.detectedAt
                                  ? `上次探测：${formatDateTime(window.detectedAt, { seconds: true })}`
                                  : undefined
                              }
                            >
                              {region.fullyFixed ? (
                                "固定时区与语言，打开时不探测"
                              ) : window.detectedAt ? (
                                <>
                                  探测于 <RelativeTime value={window.detectedAt} />
                                </>
                              ) : region.fullyAuto ? (
                                "保存及打开时自动探测"
                              ) : region.timezoneMode === "auto" ? (
                                "保存及打开时探测时区"
                              ) : (
                                "保存及打开时探测语言"
                              )}
                            </span>
                            {!isClosed && (
                              <span
                                className="shrink-0 text-warn"
                                title={
                                  canLiveEdit
                                    ? "运行中可编辑名称、备注与关联账号；修改节点、环境、清理或删除需先关闭窗口"
                                    : "关闭窗口后可编辑、清理浏览数据或删除"
                                }
                              >
                                {canLiveEdit ? "可改关联账号" : "关闭后可改配"}
                              </span>
                            )}
                          </div>
                        </div>
                      </div>

                      {/* 卡底操作栏：左侧主操作，右侧紧凑图标工具条 */}
                      <div className="mt-auto flex items-center justify-between gap-1.5 border-t border-subtle bg-sunken/40 px-2.5 py-1.5">
                        {isClosed ? (
                          <Button
                            size="sm"
                            className="h-7 px-2.5 text-xs gap-1.5"
                            disabled={disabled || isBusy || unavailable}
                            onClick={() => void perform("open", window)}
                          >
                            {isBusy && !probing ? (
                              <Loader2 className="size-3.5 animate-spin" />
                            ) : (
                              <ExternalLink className="size-3.5" />
                            )}
                            打开
                          </Button>
                        ) : (
                          <Button
                            size="sm"
                            variant={window.state === "close_failed" ? "danger" : "outline"}
                            className="h-7 px-2.5 text-xs gap-1.5"
                            disabled={!connection.connected || isBusy}
                            onClick={() => void perform("close", window)}
                          >
                            {isBusy ? (
                              <Loader2 className="size-3.5 animate-spin" />
                            ) : (
                              <Square className="size-3" />
                            )}
                            {window.state === "close_failed" ? "重试关闭" : "关闭"}
                          </Button>
                        )}

                        <div className="flex items-center gap-0.5">
                          <Button
                            size="icon-sm"
                            variant="ghost"
                            className="size-7"
                            aria-label="探测时区"
                            title={
                              region.fullyFixed
                                ? "当前已固定时区与语言，无需探测"
                                : "探测时区与语言"
                            }
                            disabled={
                              disabled || isBusy || !isClosed || unavailable || region.fullyFixed
                            }
                            onClick={() => void perform("detectRegion", window)}
                          >
                            <Globe
                              className={cn("size-3.5", probing && "animate-spin text-accent")}
                            />
                          </Button>

                          <Button
                            size="icon-sm"
                            variant="ghost"
                            className="size-7"
                            aria-label="编辑"
                            title={
                              canLiveEdit ? "编辑名称、备注与关联账号（运行中）" : "编辑配置"
                            }
                            disabled={!canEdit}
                            onClick={() => setDraft(createDraft(window))}
                          >
                            <Pencil className="size-3.5" />
                          </Button>

                          <Button
                            size="icon-sm"
                            variant="ghost"
                            className="size-7"
                            aria-label="清理浏览数据"
                            title="清理浏览数据"
                            disabled={disabled || isBusy || !isClosed}
                            onClick={() => {
                              setClearLinkedAccounts(false);
                              setDangerConfirmed(false);
                              setConfirmation({ window, action: "clearData" });
                            }}
                          >
                            <Eraser className="size-3.5" />
                          </Button>

                          <Button
                            size="icon-sm"
                            variant="ghost"
                            className="size-7 text-danger hover:bg-danger hover:text-danger-content"
                            aria-label="删除"
                            title="移入回收站"
                            disabled={disabled || isBusy || !isClosed}
                            onClick={() => {
                              setDangerConfirmed(false);
                              setConfirmation({ window, action: "remove" });
                            }}
                          >
                            <Trash2 className="size-3.5" />
                          </Button>
                        </div>
                      </div>
                    </article>
                  );
                })}
              </div>
            )}
          </>
        )}
      </PageBody>

      {/* 新增/编辑窗口弹窗 */}
      <Dialog
        open={draft !== null}
        onOpenChange={(open) => {
          if (!open && !saving) setDraft(null);
        }}
      >
        <DialogContent className="max-w-xl max-h-[90vh] overflow-y-auto scroll-slim">
          <DialogHeader>
            <DialogTitle>{draft?.id ? "编辑临时窗口" : "新增临时窗口"}</DialogTitle>
            <DialogDescription>
              窗口单独保存登录态，可配置多个网站的关联账号，出口节点直接从节点列表选择。
            </DialogDescription>
          </DialogHeader>
          {draft && (
            <form
              id="temporary-window-form"
              onSubmit={(event) => void save(event)}
              className="space-y-4"
            >
              <fieldset disabled={saving} className="space-y-3.5">
                {draft.liveEditOnly && (
                  <p
                    role="status"
                    className="rounded-control border border-accent/40 bg-accent-soft/40 px-3 py-2 text-xs text-primary"
                  >
                    窗口正在运行：可直接修改名称、备注与关联账号；出口节点、时区语言和默认主页需先关闭窗口后修改。
                  </p>
                )}

                <div className="space-y-1.5">
                  <Label htmlFor="temporary-name">名称</Label>
                  <Input
                    id="temporary-name"
                    required
                    maxLength={100}
                    value={draft.name}
                    onChange={(event) => setDraft({ ...draft, name: event.target.value })}
                    placeholder="例如：日本临时窗口"
                  />
                </div>

                <div
                  className={cn(
                    "space-y-1.5 rounded-control border border-subtle bg-sunken/50 p-3",
                    Boolean(draft.id) && "opacity-75"
                  )}
                >
                  <div className="flex items-center justify-between gap-2">
                    <Label>浏览器内核</Label>
                    <div
                      role="group"
                      aria-label="浏览器内核选择"
                      className="inline-flex h-7 items-center gap-0.5 rounded-control border border-subtle bg-sunken p-0.5"
                    >
                      {(["chrome", "edge"] as const).map((engineOption) => {
                        const active = draft.browserEngine === engineOption;
                        return (
                          <button
                            key={engineOption}
                            type="button"
                            disabled={Boolean(draft.id)}
                            aria-pressed={active}
                            onClick={() => setDraft({ ...draft, browserEngine: engineOption })}
                            className={cn(
                              "inline-flex h-full items-center rounded-chip px-2.5 text-xs transition-colors disabled:cursor-not-allowed disabled:opacity-60",
                              active
                                ? "bg-panel font-medium text-primary shadow-panel"
                                : "text-secondary hover:text-primary"
                            )}
                          >
                            {browserEngineLabel(engineOption)}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                  <p className="text-xs leading-relaxed text-muted">
                    {draft.id
                      ? `当前窗口已锁定为 ${browserEngineLabel(draft.browserEngine)}，创建后不可修改；如需使用其他浏览器请新建窗口。`
                      : "创建后不可更改浏览器内核（Chrome 与 Edge 的加密数据与登录态不互通；如需切换请新建窗口）。"}
                  </p>
                </div>

                <div className="space-y-1.5">
                  <Label htmlFor="temporary-proxy">出口节点</Label>
                  <SearchableSelect
                    id="temporary-proxy"
                    label="选择出口节点"
                    disabled={draft.liveEditOnly}
                    value={draft.proxyId}
                    onValueChange={(proxyId) => setDraft({ ...draft, proxyId })}
                    options={proxyNodeOptions(proxies, draft.proxyId)}
                  />
                  {usableNodes.length === 0 && (
                    <p className="text-xs text-warn">
                      暂无可用节点，请先在“分组与代理”页面导入并启用节点。
                    </p>
                  )}
                  {!draft.liveEditOnly &&
                    draft.proxyId &&
                    !usableNodes.some((node) => node.id === draft.proxyId) && (
                      <p className="text-xs text-danger">原节点不可用，请重新选择。</p>
                    )}
                </div>

                <div
                  className={cn(
                    "space-y-3 rounded-control border border-subtle bg-sunken/50 p-3",
                    draft.liveEditOnly && "opacity-70"
                  )}
                >
                  <div className="flex items-center justify-between gap-2">
                    <Label>时区与语言</Label>
                    <div
                      role="group"
                      aria-label="时区与语言配置模式"
                      className="inline-flex h-7 items-center gap-0.5 rounded-control border border-subtle bg-sunken p-0.5"
                    >
                      <button
                        type="button"
                        disabled={draft.liveEditOnly}
                        aria-pressed={draft.timezoneMode === "auto" && draft.localeMode === "auto"}
                        onClick={() =>
                          setDraft({
                            ...draft,
                            timezoneMode: "auto",
                            localeMode: "auto",
                          })
                        }
                        className={cn(
                          "inline-flex h-full items-center rounded-chip px-2.5 text-xs transition-colors disabled:opacity-50",
                          draft.timezoneMode === "auto" && draft.localeMode === "auto"
                            ? "bg-panel font-medium text-primary shadow-panel"
                            : "text-secondary hover:text-primary"
                        )}
                      >
                        自动推测
                      </button>
                      <button
                        type="button"
                        disabled={draft.liveEditOnly}
                        aria-pressed={
                          draft.timezoneMode === "fixed" || draft.localeMode === "fixed"
                        }
                        onClick={() =>
                          setDraft({
                            ...draft,
                            timezoneMode:
                              draft.timezoneMode === "auto" && draft.localeMode === "auto"
                                ? "fixed"
                                : draft.timezoneMode,
                            localeMode:
                              draft.timezoneMode === "auto" && draft.localeMode === "auto"
                                ? "fixed"
                                : draft.localeMode,
                          })
                        }
                        className={cn(
                          "inline-flex h-full items-center rounded-chip px-2.5 text-xs transition-colors disabled:opacity-50",
                          draft.timezoneMode === "fixed" || draft.localeMode === "fixed"
                            ? "bg-panel font-medium text-primary shadow-panel"
                            : "text-secondary hover:text-primary"
                        )}
                      >
                        固定配置
                      </button>
                    </div>
                  </div>

                  {draft.timezoneMode === "auto" && draft.localeMode === "auto" ? (
                    <p className="text-xs leading-relaxed text-muted">
                      由节点实际出口 IP 自动推测时区和语言，每次打开前重新探测。
                    </p>
                  ) : (
                    <div className="space-y-3">
                      <div className="space-y-1.5">
                        <div className="flex items-center justify-between gap-2">
                          <Label htmlFor="temporary-timezone">时区 (IANA)</Label>
                          <div className="flex items-center gap-1.5">
                            <Checkbox
                              id="temporary-timezone-auto"
                              disabled={draft.liveEditOnly}
                              checked={draft.timezoneMode === "auto"}
                              onCheckedChange={(checked) =>
                                setDraft({
                                  ...draft,
                                  timezoneMode: checked === true ? "auto" : "fixed",
                                })
                              }
                            />
                            <Label
                              htmlFor="temporary-timezone-auto"
                              className="cursor-pointer text-2xs font-normal text-muted"
                            >
                              时区自动推测
                            </Label>
                          </div>
                        </div>
                        <Input
                          id="temporary-timezone"
                          disabled={draft.liveEditOnly || draft.timezoneMode === "auto"}
                          maxLength={80}
                          value={draft.timezoneMode === "auto" ? "" : draft.timezone}
                          onChange={(event) =>
                            setDraft({ ...draft, timezone: event.target.value })
                          }
                          placeholder={
                            draft.timezoneMode === "auto"
                              ? "打开时按出口 IP 自动推测"
                              : "例如：America/Los_Angeles"
                          }
                          className="h-8 font-mono text-xs"
                        />
                        {timezoneInvalid && (
                          <p role="alert" className="text-2xs text-danger">
                            请输入有效的 IANA 时区，例如 Asia/Shanghai 或 America/Los_Angeles
                          </p>
                        )}
                      </div>

                      <div className="space-y-1.5">
                        <div className="flex items-center justify-between gap-2">
                          <Label htmlFor="temporary-locale">语言 (BCP 47)</Label>
                          <div className="flex items-center gap-1.5">
                            <Checkbox
                              id="temporary-locale-auto"
                              disabled={draft.liveEditOnly}
                              checked={draft.localeMode === "auto"}
                              onCheckedChange={(checked) =>
                                setDraft({
                                  ...draft,
                                  localeMode: checked === true ? "auto" : "fixed",
                                })
                              }
                            />
                            <Label
                              htmlFor="temporary-locale-auto"
                              className="cursor-pointer text-2xs font-normal text-muted"
                            >
                              语言自动推测
                            </Label>
                          </div>
                        </div>
                        <Input
                          id="temporary-locale"
                          disabled={draft.liveEditOnly || draft.localeMode === "auto"}
                          maxLength={80}
                          value={draft.localeMode === "auto" ? "" : draft.locale}
                          onChange={(event) =>
                            setDraft({ ...draft, locale: event.target.value })
                          }
                          placeholder={
                            draft.localeMode === "auto"
                              ? "打开时按出口 IP 自动匹配"
                              : "例如：en-US"
                          }
                          className="h-8 font-mono text-xs"
                        />
                        {localeInvalid && (
                          <p role="alert" className="text-2xs text-danger">
                            请输入有效的语言标签（连字符格式），例如 zh-CN 或 en-US
                          </p>
                        )}
                      </div>

                      {draft.timezoneMode === "fixed" ? (
                        <div className="space-y-1.5">
                          <span className="block text-2xs text-muted">常用区域快填</span>
                          <div className="flex flex-wrap gap-1.5">
                            {REGION_PRESETS.map((preset) => {
                              const active =
                                draft.timezone.trim() === preset.timezone &&
                                (draft.localeMode === "auto" ||
                                  draft.locale.trim() === preset.locale);
                              return (
                                <button
                                  key={preset.label}
                                  type="button"
                                  disabled={draft.liveEditOnly}
                                  onClick={() =>
                                    setDraft({
                                      ...draft,
                                      timezone: preset.timezone,
                                      locale:
                                        draft.localeMode === "fixed"
                                          ? preset.locale
                                          : draft.locale,
                                    })
                                  }
                                  className={cn(
                                    "rounded-chip border px-2 py-0.5 text-2xs transition-colors disabled:opacity-50",
                                    active
                                      ? "border-accent bg-accent-soft text-accent"
                                      : "border-subtle bg-panel text-secondary hover:bg-hover hover:text-primary"
                                  )}
                                >
                                  {preset.label}
                                </button>
                              );
                            })}
                          </div>
                        </div>
                      ) : (
                        <div className="space-y-1.5">
                          <span className="block text-2xs text-muted">常用语言快填</span>
                          <div className="flex flex-wrap gap-1.5">
                            {LOCALE_PRESETS.map((presetLocale) => {
                              const active = draft.locale.trim() === presetLocale;
                              return (
                                <button
                                  key={presetLocale}
                                  type="button"
                                  disabled={draft.liveEditOnly}
                                  onClick={() => setDraft({ ...draft, locale: presetLocale })}
                                  className={cn(
                                    "rounded-chip border px-2 py-0.5 font-mono text-2xs transition-colors disabled:opacity-50",
                                    active
                                      ? "border-accent bg-accent-soft text-accent"
                                      : "border-subtle bg-panel text-secondary hover:bg-hover hover:text-primary"
                                  )}
                                >
                                  {presetLocale}
                                </button>
                              );
                            })}
                          </div>
                        </div>
                      )}
                    </div>
                  )}
                </div>

                <HomepagePresetPicker
                  key={draft.sessionKey}
                  id="temporary-homepage"
                  label="默认主页"
                  value={draft.homepage}
                  onChange={(homepage) => {
                    const sessionKey = draft.sessionKey;
                    setDraft((current) =>
                      current && current.sessionKey === sessionKey
                        ? { ...current, homepage }
                        : current
                    );
                  }}
                  customPresets={homepagePresets}
                  onAddPreset={handleAddHomepagePreset}
                  onRemovePreset={handleRemoveHomepagePreset}
                  disabled={draft.liveEditOnly || saving}
                />

                <LinkedAccountsEditor
                  value={draft.linkedAccounts}
                  onChange={(linkedAccounts) => setDraft({ ...draft, linkedAccounts })}
                  knownSites={knownSites}
                  validationError={linkedAccountsResult.error}
                  disabled={saving}
                />

                <div className="space-y-1.5">
                  <Label htmlFor="temporary-note">备注</Label>
                  <Textarea
                    id="temporary-note"
                    rows={2}
                    maxLength={2000}
                    value={draft.note || ""}
                    onChange={(event) => setDraft({ ...draft, note: event.target.value })}
                    placeholder="用途或说明（可选）"
                  />
                </div>

                <p className="rounded-control bg-sunken px-3 py-2 text-xs text-muted">
                  前置网络连接沿用“网络配置”。
                </p>
              </fieldset>
            </form>
          )}
          <DialogFooter>
            <Button variant="ghost" disabled={saving} onClick={() => setDraft(null)}>
              取消
            </Button>
            <Button
              type="submit"
              form="temporary-window-form"
              disabled={
                disabled ||
                saving ||
                !draft?.name.trim() ||
                (!draft?.liveEditOnly &&
                  !usableNodes.some((node) => node.id === draft?.proxyId)) ||
                !homepageValid ||
                timezoneMissing ||
                timezoneInvalid ||
                localeMissing ||
                localeInvalid ||
                Boolean(linkedAccountsResult.error)
              }
            >
              {saving && <Loader2 className="size-4 animate-spin" />}
              保存
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* 恢复时原节点已删除：引导选择新节点 */}
      <Dialog
        open={restoreTarget !== null}
        onOpenChange={(open) => {
          if (!open && (!restoreTarget || !pending.has(restoreTarget.item.id))) {
            setRestoreTarget(null);
          }
        }}
      >
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>选择出口节点以恢复窗口</DialogTitle>
            <DialogDescription>
              “{restoreTarget?.item.name}”原绑定的出口节点（
              {restoreTarget?.item.proxyName || restoreTarget?.item.proxyId}
              ）已删除或失效，请重新选择一个可用出口节点以恢复窗口及全部浏览器数据。
            </DialogDescription>
          </DialogHeader>
          {restoreTarget && (
            <div className="space-y-2 py-1">
              <Label htmlFor="restore-window-proxy">出口节点</Label>
              <SearchableSelect
                id="restore-window-proxy"
                label="选择恢复后的出口节点"
                value={restoreTarget.proxyId}
                onValueChange={(proxyId) =>
                  setRestoreTarget({ ...restoreTarget, proxyId })
                }
                options={proxyNodeOptions(proxies, restoreTarget.proxyId)}
              />
              {usableNodes.length === 0 && (
                <p className="text-xs text-warn">
                  暂无可用节点，请先在“分组与代理”页面导入并启用节点。
                </p>
              )}
            </div>
          )}
          <DialogFooter>
            <Button
              variant="ghost"
              disabled={Boolean(restoreTarget && pending.has(restoreTarget.item.id))}
              onClick={() => setRestoreTarget(null)}
            >
              取消
            </Button>
            <Button
              disabled={
                disabled ||
                !restoreTarget ||
                pending.has(restoreTarget.item.id) ||
                !usableNodes.some((node) => node.id === restoreTarget.proxyId)
              }
              onClick={() => {
                if (restoreTarget) {
                  void performRestore(restoreTarget.item, restoreTarget.proxyId);
                }
              }}
            >
              {restoreTarget && pending.has(restoreTarget.item.id) && (
                <Loader2 className="size-4 animate-spin" />
              )}
              确认恢复
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <ChromeImportDialog
        open={chromeImportOpen}
        onOpenChange={setChromeImportOpen}
        proxies={proxies}
        homepagePresets={homepagePresets}
        onAddHomepagePreset={handleAddHomepagePreset}
        onRemoveHomepagePreset={handleRemoveHomepagePreset}
        disabled={disabled}
        onImported={refresh}
      />

      {/* 删除（移入回收站）/ 清理浏览数据 / 彻底删除 / 清空回收站 确认框 */}
      <AlertDialog
        open={confirmation !== null}
        onOpenChange={(open) => {
          if (!open && !confirmationBusy) closeConfirmation();
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>
              {confirmation?.action === "remove"
                ? "移入回收站"
                : confirmation?.action === "clearData"
                  ? "清理浏览数据"
                  : confirmation?.action === "purgeTrash"
                    ? "彻底删除临时窗口"
                    : "清空回收站"}
            </AlertDialogTitle>
            <AlertDialogDescription>
              {confirmation?.action === "remove" && (
                <>
                  确认将临时窗口“{confirmation.window.name}”移入回收站吗？窗口配置、关联账号与全部{" "}
                  {browserEngineLabel(windowBrowserEngine(confirmation.window))} 浏览器数据（Cookie、登录态、书签、扩展）将完整保留，可随时在“回收站”标签页恢复。
                </>
              )}
              {confirmation?.action === "clearData" && (
                <>
                  将永久清除“{confirmation.window.name}
                  ”的全部浏览器数据，包括 Cookie、登录态、缓存、历史记录、书签及扩展设置，此操作无法撤销。名称、备注、默认主页和出口节点配置将保留。
                </>
              )}
              {confirmation?.action === "purgeTrash" && (
                <>
                  将永久删除“{confirmation.trashItem.name}
                  ”的窗口配置、关联账号以及全部 {browserEngineLabel(windowBrowserEngine(confirmation.trashItem))} Profile 磁盘数据，此操作无法撤销。
                </>
              )}
              {confirmation?.action === "emptyTrash" && (
                <>
                  将永久删除回收站中的全部 {trashItems.length} 个临时窗口及其所有浏览器数据，此操作无法撤销。
                </>
              )}
            </AlertDialogDescription>
          </AlertDialogHeader>

          {confirmation?.action === "remove" && (() => {
            const linked = windowLinkedAccounts(confirmation.window);
            const totalAcc = linked.reduce((sum, g) => sum + g.accounts.length, 0);
            const nodeName =
              nodeLabels.get(confirmation.window.proxyId) ??
              confirmation.window.proxyName ??
              "未知节点";
            return (
              <div className="rounded-control border border-subtle bg-sunken/50 px-3 py-2 text-xs text-secondary space-y-1">
                <div>出口节点：{nodeName}</div>
                {linked.length > 0 && (
                  <div>
                    关联账号：{linked.length} 个网站 · {totalAcc} 个账号（移入回收站后会一并保留）
                  </div>
                )}
              </div>
            );
          })()}

          {confirmation?.action === "clearData" &&
            windowLinkedAccounts(confirmation.window).length > 0 && (
              <label className="flex cursor-pointer items-center gap-2 rounded-control border border-subtle bg-sunken/50 px-3 py-2 text-xs text-primary">
                <Checkbox
                  checked={clearLinkedAccounts}
                  onCheckedChange={(checked) => setClearLinkedAccounts(checked === true)}
                />
                <span>同时清空关联账号记录（默认保留）</span>
              </label>
            )}

          {requiresCheckboxConfirm && (
            <label className="flex cursor-pointer items-start gap-2 rounded-control border border-danger/40 bg-danger-soft/40 px-3 py-2 text-xs text-danger">
              <Checkbox
                checked={dangerConfirmed}
                onCheckedChange={(checked) => setDangerConfirmed(checked === true)}
                className="mt-0.5"
              />
              <span>
                {confirmation?.action === "clearData"
                  ? `我确认永久清理「${confirmation.window.name}」的全部浏览器数据，此操作无法恢复`
                  : confirmation?.action === "purgeTrash"
                    ? `我确认永久删除「${confirmation.trashItem.name}」及其全部浏览器数据，此操作无法恢复`
                    : `我确认永久删除全部 ${trashItems.length} 个临时窗口，此操作无法恢复`}
              </span>
            </label>
          )}

          <AlertDialogFooter>
            <AlertDialogCancel disabled={confirmationBusy}>取消</AlertDialogCancel>
            <Button
              variant="danger"
              disabled={
                disabled ||
                !confirmation ||
                confirmationBusy ||
                (requiresCheckboxConfirm && !dangerConfirmed)
              }
              onClick={() => {
                if (!confirmation) return;
                if (confirmation.action === "remove") {
                  void perform("remove", confirmation.window);
                } else if (confirmation.action === "clearData") {
                  void perform("clearData", confirmation.window, { clearLinkedAccounts });
                } else if (confirmation.action === "purgeTrash") {
                  void performPurgeTrash(confirmation.trashItem);
                } else {
                  void performEmptyTrash();
                }
              }}
            >
              {confirmationBusy && <Loader2 className="size-4 animate-spin" />}
              {confirmation?.action === "remove"
                ? "确认移入回收站"
                : confirmation?.action === "clearData"
                  ? "确认清理"
                  : confirmation?.action === "purgeTrash"
                    ? "永久删除"
                    : "确认清空"}
            </Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </Page>
  );
}
