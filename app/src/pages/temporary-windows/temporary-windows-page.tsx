import { useEffect, useMemo, useState } from "react";
import {
  ChevronDown,
  ChevronUp,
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
  Search,
  SearchX,
  Square,
  Trash2,
  Users,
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
import type { TemporaryWindowResult, TemporaryWindowSaveParams } from "@/ipc/generated";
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
  isAccountHighlighted,
  isSiteHighlighted,
  matchesLinkedAccountFilters,
  toLinkedAccountDrafts,
  windowLinkedAccounts,
  type LinkedAccountDraftGroup,
} from "./linked-accounts";
import { LinkedAccountsEditor } from "./linked-accounts-editor";
import { ChromeImportDialog } from "./chrome-import-dialog";

type WindowAction = "open" | "close" | "detectRegion" | "clearData" | "remove";
type StatusFilter = "all" | "open" | "closed" | "issue";
type RegionMode = "auto" | "fixed";

interface TemporaryWindowDraft {
  id?: string;
  name: string;
  note: string;
  homepage: string;
  proxyId: string;
  timezoneMode: RegionMode;
  localeMode: RegionMode;
  timezone: string;
  locale: string;
  linkedAccounts: LinkedAccountDraftGroup[];
  hadLinkedAccounts: boolean;
  liveEditOnly: boolean;
}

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

function createDraft(window?: TemporaryWindowResult): TemporaryWindowDraft {
  if (!window) {
    return {
      name: "",
      note: "",
      homepage: "https://chatgpt.com/",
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
    id: window.id,
    name: window.name,
    note: window.note,
    homepage: window.homepage,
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

function windowRegionMeta(window: TemporaryWindowResult) {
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
  remove: "删除窗口",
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
  const proxies = useKeeperStore((state) => state.proxies);
  const connection = useKeeperStore((state) => state.connection);
  const draining = useKeeperStore((state) => state.draining);
  const operations = useKeeperStore((state) => state.operations);
  const runOperation = useKeeperStore((state) => state.runOperation);

  const [query, setQuery] = useState("");
  const [statusFilter, setStatusFilter] = useState<StatusFilter>("all");
  const [siteFilter, setSiteFilter] = useState<string>(SITE_FILTER_ALL);
  const [accountFilter, setAccountFilter] = useState<string>(ACCOUNT_FILTER_ALL);
  const [expandedCards, setExpandedCards] = useState<Set<string>>(new Set());
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState(false);
  const [draft, setDraft] = useState<TemporaryWindowDraft | null>(null);
  const [saving, setSaving] = useState(false);
  const [pending, setPending] = useState<Map<string, WindowAction>>(new Map());
  const [confirmation, setConfirmation] = useState<{
    window: TemporaryWindowResult;
    action: "remove" | "clearData";
  } | null>(null);
  const [clearLinkedAccounts, setClearLinkedAccounts] = useState(false);
  const [chromeImportOpen, setChromeImportOpen] = useState(false);

  const disabled = !connection.connected || draining;
  const usableNodes = proxies.nodes.filter((node) => node.enabled && !node.missing);
  const nodeLabels = proxyNodeLabels(proxies);
  const knownSites = useMemo(() => collectKnownSiteNames(windows), [windows]);
  const siteFilterOptions = useMemo(() => collectSiteFilterOptions(windows), [windows]);
  const accountFilterOptions = useMemo(
    () => collectAccountFilterOptions(windows, siteFilter),
    [windows, siteFilter]
  );
  const hasAnyLinkedAccounts = useMemo(
    () => windows.some((win) => windowLinkedAccounts(win).length > 0),
    [windows]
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
      const result = await agentCall("temporaryWindows.list", {});
      useKeeperStore.setState({ temporaryWindows: result });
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

  const perform = async (
    action: WindowAction,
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
      notify.success(`${ACTION_LABELS[action]}成功`);
      setConfirmation((current) => {
        if (current?.window.id === window.id && current.action === action) {
          setClearLinkedAccounts(false);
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

  const linkedAccountsResult = useMemo(
    () =>
      draft
        ? buildLinkedAccountsPayload(draft.linkedAccounts)
        : { value: [], error: null },
    [draft]
  );

  const save = async (event: React.FormEvent) => {
    event.preventDefault();
    if (!draft || saving || linkedAccountsResult.error) return;
    setSaving(true);
    try {
      const includeLinkedAccounts =
        linkedAccountsResult.value.length > 0 || draft.hadLinkedAccounts;
      const payload: TemporaryWindowSaveParams = {
        ...(draft.id ? { id: draft.id } : {}),
        name: draft.name,
        note: draft.note,
        homepage: draft.homepage,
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
    setStatusFilter("all");
    setSiteFilter(SITE_FILTER_ALL);
    setAccountFilter(ACCOUNT_FILTER_ALL);
  };

  const toggleCardExpanded = (windowId: string) => {
    setExpandedCards((current) => {
      const next = new Set(current);
      if (next.has(windowId)) next.delete(windowId);
      else next.add(windowId);
      return next;
    });
  };

  const openCount = windows.filter(isWindowOpen).length;
  const closedCount = windows.length - openCount;
  const issueCount = windows.filter(
    (w) => w.state === "close_failed" || isNodeUnavailable(w.proxyId)
  ).length;

  const normalizedQuery = query.trim().toLocaleLowerCase();
  const hasActiveFilter =
    normalizedQuery.length > 0 ||
    statusFilter !== "all" ||
    siteFilter !== SITE_FILTER_ALL ||
    accountFilter !== ACCOUNT_FILTER_ALL;

  const filtered = windows.filter((window) => {
    if (statusFilter === "open" && !isWindowOpen(window)) {
      return false;
    }
    if (statusFilter === "closed" && isWindowOpen(window)) {
      return false;
    }
    if (
      statusFilter === "issue" &&
      window.state !== "close_failed" &&
      !isNodeUnavailable(window.proxyId)
    ) {
      return false;
    }
    if (!matchesLinkedAccountFilters(window, siteFilter, accountFilter)) {
      return false;
    }
    if (!normalizedQuery) return true;
    const nodeName =
      nodeLabels.get(window.proxyId) ??
      window.proxyName ??
      "";
    const linkedSearchText = windowLinkedAccounts(window)
      .flatMap((entry) => [entry.site, ...entry.accounts])
      .join(" ");
    return [
      window.name,
      window.note,
      window.homepage,
      window.timezone ?? "",
      window.locale ?? "",
      window.exitIp ?? "",
      nodeName,
      linkedSearchText,
    ]
      .join(" ")
      .toLocaleLowerCase()
      .includes(normalizedQuery);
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

  const filterTabs: { id: StatusFilter; label: string; count: number; dot?: StatusDotProps["status"] }[] = [
    { id: "all", label: "全部", count: windows.length },
    { id: "open", label: "运行中", count: openCount, dot: openCount > 0 ? "ok" : undefined },
    { id: "closed", label: "已关闭", count: closedCount },
    ...(issueCount > 0 || statusFilter === "issue"
      ? [{ id: "issue" as const, label: "异常", count: issueCount, dot: "failed" as const }]
      : []),
  ];

  return (
    <Page>
      <PageHeader
        title="临时窗口"
        description="独立选择出口节点，支持多网站关联账号筛选，按出口 IP 自动推测或固定设置时区与语言。关闭后保留浏览数据。"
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
          disabled={windows.length === 0}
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
            {hasActiveFilter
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
                <Button
                  size="sm"
                  variant="outline"
                  onClick={resetAllFilters}
                >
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
          // 紧凑标签式卡片网格：限制单卡最大宽度 350px，避免在常规窗口下被拉成宽幅横条。
          <div className="grid grid-cols-[repeat(auto-fill,minmax(min(300px,100%),350px))] items-start justify-start gap-3.5">
            {filtered.map((window) => {
              const node = proxies.nodes.find((item) => item.id === window.proxyId);
              const nodeDisplayName = nodeLabels.get(window.proxyId) ?? `${window.proxyName || "节点已丢失"}（不可用）`;
              const unavailable = !node || node.missing || !node.enabled;
              const isBusy = busy(window);
              const probing = isProbing(window);
              const isClosed = window.state === "closed";
              const canLiveEdit = window.state === "open";
              const statusMeta = getWindowStatusMeta(window, isBusy);
              const region = windowRegionMeta(window);
              const linkedAccounts = windowLinkedAccounts(window);
              const expanded = expandedCards.has(window.id);
              const totalLinkedAccounts = linkedAccounts.reduce(
                (sum, group) => sum + group.accounts.length,
                0
              );
              const hasAccountFilterOrQuery =
                siteFilter !== SITE_FILTER_ALL ||
                accountFilter !== ACCOUNT_FILTER_ALL ||
                normalizedQuery.length > 0;
              const visibleGroups =
                expanded || hasAccountFilterOrQuery
                  ? linkedAccounts
                  : linkedAccounts.slice(0, 2);
              const hiddenGroupCount = linkedAccounts.length - visibleGroups.length;
              const hasOverflowAccounts =
                hiddenGroupCount > 0 ||
                (!expanded &&
                  !hasAccountFilterOrQuery &&
                  linkedAccounts.some((group) => group.accounts.length > 2));

              return (
                <article
                  key={window.id}
                  aria-label={`临时窗口 ${window.name}`}
                  className={cn(
                    "flex flex-col rounded-panel border bg-panel shadow-panel transition-colors",
                    statusMeta.cardBorderClass
                  )}
                >
                  {/* 卡头：紧凑名称 + 精致微标签 */}
                  <div className="flex items-start justify-between gap-2.5 px-3.5 pt-3 pb-2">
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
                    <Badge
                      variant={statusMeta.badgeVariant}
                      className="shrink-0 gap-1.5 px-1.5 py-0.5 text-2xs font-medium leading-none"
                    >
                      <StatusDot status={statusMeta.dot} className="size-1.5" />
                      {statusMeta.label}
                    </Badge>
                  </div>

                  {/* 卡身：节点、主页、关联账号与环境探测面板 */}
                  <div className="flex flex-col gap-2 px-3.5 pb-2.5 text-xs">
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
                        <span
                          className="truncate font-mono text-2xs text-secondary"
                          title={window.homepage}
                        >
                          {window.homepage}
                        </span>
                      </div>
                    </div>

                    {linkedAccounts.length > 0 && (
                      <div className="rounded-control border border-subtle/70 bg-sunken/40 px-2.5 py-1.5 space-y-1.5">
                        <div className="flex items-center justify-between gap-2">
                          <span className="inline-flex items-center gap-1 text-2xs text-muted">
                            <Users className="size-3" />
                            关联账号
                            <span className="tabular">
                              {linkedAccounts.length} 站 · {totalLinkedAccounts} 号
                            </span>
                          </span>
                          {(hasOverflowAccounts || expanded) && (
                            <button
                              type="button"
                              onClick={() => toggleCardExpanded(window.id)}
                              className="inline-flex items-center gap-0.5 text-2xs text-accent hover:underline"
                            >
                              {expanded ? (
                                <>
                                  收起
                                  <ChevronUp className="size-3" />
                                </>
                              ) : (
                                <>
                                  展开全部
                                  <ChevronDown className="size-3" />
                                </>
                              )}
                            </button>
                          )}
                        </div>
                        <div className="space-y-1">
                          {visibleGroups.map((group) => {
                            const siteMatched = isSiteHighlighted(
                              group.site,
                              siteFilter,
                              accountFilter,
                              normalizedQuery
                            );
                            const visibleAccounts =
                              expanded || hasAccountFilterOrQuery
                                ? group.accounts
                                : group.accounts.slice(0, 2);
                            const hiddenAccountCount =
                              group.accounts.length - visibleAccounts.length;
                            return (
                              <div key={group.site} className="flex flex-wrap items-center gap-1">
                                <span
                                  className={cn(
                                    "shrink-0 rounded-sm border px-1.5 py-px text-2xs font-medium leading-tight",
                                    siteMatched
                                      ? "border-accent/50 bg-accent-soft text-accent"
                                      : "border-subtle bg-panel text-secondary"
                                  )}
                                >
                                  {group.site}
                                </span>
                                {visibleAccounts.map((account) => {
                                  const accountMatched = isAccountHighlighted(
                                    group.site,
                                    account,
                                    accountFilter,
                                    normalizedQuery
                                  );
                                  return (
                                    <button
                                      key={account}
                                      type="button"
                                      onClick={() => void handleCopyText("关联账号", account)}
                                      title={`${group.site}: ${account} (点击复制)`}
                                      className={cn(
                                        "max-w-[190px] truncate rounded-chip border px-1.5 py-px font-mono text-2xs transition-colors",
                                        accountMatched
                                          ? "border-accent bg-accent-soft text-accent font-medium"
                                          : "border-subtle/80 bg-panel/80 text-primary hover:border-accent/40 hover:text-accent"
                                      )}
                                    >
                                      {account}
                                    </button>
                                  );
                                })}
                                {hiddenAccountCount > 0 && (
                                  <button
                                    type="button"
                                    onClick={() => toggleCardExpanded(window.id)}
                                    className="rounded-chip border border-subtle bg-panel px-1.5 py-px text-2xs text-muted hover:text-primary"
                                  >
                                    +{hiddenAccountCount}
                                  </button>
                                )}
                              </div>
                            );
                          })}
                          {hiddenGroupCount > 0 && (
                            <button
                              type="button"
                              onClick={() => toggleCardExpanded(window.id)}
                              className="text-2xs text-muted hover:text-accent"
                            >
                              还有 {hiddenGroupCount} 个网站…
                            </button>
                          )}
                        </div>
                      </div>
                    )}

                    {window.pendingProxyExtensionCheck && (
                      <div className="rounded-control border border-warn/50 bg-warn-soft/40 px-2.5 py-1.5 text-2xs text-warn">
                        检测到代理扩展：停用代理扩展前打开将仅进入 chrome://extensions，停用并关闭窗口后再访问主页。
                      </div>
                    )}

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
                            {window.timezone || (region.timezoneMode === "auto" ? "待探测" : "未设置")}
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
                        title={region.fullyFixed ? "当前已固定时区与语言，无需探测" : "探测时区与语言"}
                        disabled={disabled || isBusy || !isClosed || unavailable || region.fullyFixed}
                        onClick={() => void perform("detectRegion", window)}
                      >
                        <Globe className={cn("size-3.5", probing && "animate-spin text-accent")} />
                      </Button>

                      <Button
                        size="icon-sm"
                        variant="ghost"
                        className="size-7"
                        aria-label="编辑"
                        title={canLiveEdit ? "编辑名称、备注与关联账号（运行中）" : "编辑配置"}
                        disabled={disabled || isBusy || (!isClosed && !canLiveEdit)}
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
                        title="删除窗口"
                        disabled={disabled || isBusy || !isClosed}
                        onClick={() => setConfirmation({ window, action: "remove" })}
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
      </PageBody>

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
                        aria-pressed={draft.timezoneMode === "fixed" || draft.localeMode === "fixed"}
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
                                  onClick={() =>
                                    setDraft({ ...draft, locale: presetLocale })
                                  }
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

                <div className="space-y-1.5">
                  <Label htmlFor="temporary-homepage">默认主页</Label>
                  <Input
                    id="temporary-homepage"
                    type="url"
                    disabled={draft.liveEditOnly}
                    maxLength={4096}
                    value={draft.homepage || ""}
                    onChange={(event) =>
                      setDraft({ ...draft, homepage: event.target.value })
                    }
                    placeholder="https://chatgpt.com/"
                  />
                </div>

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

      <ChromeImportDialog
        open={chromeImportOpen}
        onOpenChange={setChromeImportOpen}
        proxies={proxies}
        disabled={disabled}
        onImported={refresh}
      />

      <AlertDialog
        open={confirmation !== null}
        onOpenChange={(open) => {
          if (!open && confirmation && !pending.has(confirmation.window.id)) {
            setConfirmation(null);
            setClearLinkedAccounts(false);
          }
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>
              {confirmation?.action === "remove" ? "删除临时窗口" : "清理浏览数据"}
            </AlertDialogTitle>
            <AlertDialogDescription>
              将重置“{confirmation?.window.name}
              ”的全部浏览器数据，包括 Cookie、登录态、缓存、历史记录、书签及扩展设置，此操作无法撤销。
              {confirmation?.action === "remove"
                ? "窗口配置也会删除。"
                : "名称、备注、默认主页和出口节点配置将保留。"}
            </AlertDialogDescription>
          </AlertDialogHeader>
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
          <AlertDialogFooter>
            <AlertDialogCancel
              disabled={!!confirmation && pending.has(confirmation.window.id)}
            >
              取消
            </AlertDialogCancel>
            <Button
              variant="danger"
              disabled={
                disabled || !confirmation || pending.has(confirmation.window.id)
              }
              onClick={() => {
                if (confirmation) {
                  void perform(
                    confirmation.action,
                    confirmation.window,
                    confirmation.action === "clearData"
                      ? { clearLinkedAccounts }
                      : undefined
                  );
                }
              }}
            >
              {confirmation && pending.has(confirmation.window.id) && (
                <Loader2 className="size-4 animate-spin" />
              )}
              确认{confirmation?.action === "remove" ? "删除" : "清理"}
            </Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </Page>
  );
}

