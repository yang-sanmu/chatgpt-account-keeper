import { useEffect, useMemo, useRef, useState } from "react";
import {
  Activity,
  AlertTriangle,
  CheckCircle2,
  Clock,
  Copy,
  ExternalLink,
  Filter,
  Layers,
  Loader2,
  Pencil,
  Play,
  Plus,
  RefreshCw,
  RotateCcw,
  Search,
  Settings2,
  ShieldCheck,
  SlidersHorizontal,
  Square,
  Tag,
  Trash2,
  X,
} from "lucide-react";
import { Page, PageHeader, PageBody } from "@/components/layout/page";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { SearchableSelect } from "@/components/ui/searchable-select";
import { Textarea } from "@/components/ui/textarea";
import { Checkbox } from "@/components/ui/checkbox";
import { Switch } from "@/components/ui/switch";
import { Badge } from "@/components/ui/badge";
import { Progress } from "@/components/ui/progress";
import { StatusDot } from "@/components/ui/status-dot";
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
import type {
  IcloudAccountState,
  IcloudApplyMode,
  IcloudConfig,
  IcloudConfigSavePayload,
  IcloudDeletePlan,
  IcloudDeletePlanGroup,
  IcloudEmail,
  IcloudGlobalConfig,
  IcloudHistoryEntry,
  IcloudSite,
  IcloudState,
  Operation,
} from "@/ipc/types";
import { useKeeperStore } from "@/store/keeperStore";
import { notify } from "@/lib/notify";
import { proxyNodeLabels, proxyNodeOptions } from "@/lib/proxy-node-labels";
import { cn } from "@/lib/utils";

const USAGE = { unknown: "待确认", unused: "未使用", used: "已使用" } as const;
const REMOTE = { active: "活跃", inactive: "已停用", missing: "云端未找到" } as const;
const STATUS = {
  not_logged_in: "尚未登录",
  idle: "就绪",
  running: "正在申请",
  deleting: "正在删除",
  cooldown: "冷却中",
  cap_reached: "已达上限",
  needs_login: "需要登录",
  paused: "已暂停",
  uncertain: "结果待核对",
} as const;
const MODE_LABEL: Record<IcloudApplyMode, string> = {
  single: "每次 1 个",
  batch: "每轮固定数量",
  until_limit: "申请到 iCloud 提示上限",
};
const DEFAULT_GLOBAL_CONFIG: IcloudGlobalConfig = {
  mode: "until_limit",
  batchSize: 5,
  intervalMinutes: 61,
  maxEmailCount: null,
};
const MAX_ICLOUD_EMAIL_CAP = 100_000;
const NETWORK = { direct: "直连", inherit: "跟随网络配置", system: "系统代理" } as const;
const MISSING_NODE = "原节点已丢失（不可用）";

function IcloudProxySelect({
  id,
  proxyId,
  networkMode,
  disabled,
  onChange,
}: {
  id: string;
  proxyId?: string | null;
  networkMode?: IcloudConfig["networkMode"];
  disabled: boolean;
  onChange: (proxyId: string | null, mode: IcloudConfig["networkMode"]) => void;
}) {
  const proxies = useKeeperStore(s => s.proxies);
  const value = proxyId != null ? `node:${proxyId}` : networkMode ?? "direct";
  const options = useMemo(() => {
    const nodes = proxyNodeOptions(proxies, proxyId ?? undefined);
    return [
      { value: "direct", label: "直连(不走代理)" },
      ...(networkMode ? [
        { value: "inherit", label: NETWORK.inherit },
        { value: "system", label: NETWORK.system },
      ] : []),
      ...nodes.map(node => ({ ...node, value: `node:${node.value}` })),
      ...(proxyId != null && !nodes.some(node => node.value === proxyId)
        ? [{ value: `node:${proxyId}`, label: MISSING_NODE, disabled: true }]
        : []),
    ];
  }, [proxies, proxyId, networkMode]);
  const unavailable = options.find(option => option.value === value)?.disabled;
  return (
    <div className="min-w-0 space-y-1.5">
      <Label htmlFor={id}>出口节点</Label>
      <SearchableSelect
        id={id}
        label="选择出口节点"
        disabled={disabled}
        value={value}
        onValueChange={next => {
          if (next === "direct" || next === "inherit" || next === "system") {
            onChange(null, next);
          } else {
            onChange(next.slice("node:".length), "direct");
          }
        }}
        options={options}
      />
      {unavailable ? (
        <p className="text-xs text-danger">原节点不可用，请重新选择。不会自动改为直连。</p>
      ) : (
        <p className="text-2xs text-muted">
          {proxyId != null
            ? "登录、同步、自动申请和删除均使用此节点。"
            : value === "direct"
              ? "直连跟随系统网络配置。"
              : "登录、同步、申请和删除均使用此网络模式。"}
        </p>
      )}
    </div>
  );
}

const SITE_DOMAIN: Record<IcloudSite, string> = {
  cn: "icloud.com.cn",
  global: "icloud.com",
};
const resolveSite = (site?: IcloudSite): IcloudSite => (site === "global" ? "global" : "cn");
const ACTION = {
  open: "打开 iCloud",
  close: "关闭浏览器",
  sync: "同步列表",
  create: "申请 1 个",
  runNow: "立即执行一轮",
} as const;
const ACTION_RUNNING_TEXT: Record<keyof typeof ACTION, string> = {
  open: "正在打开专用 iCloud 浏览器…",
  close: "正在关闭并回收 iCloud 浏览器…",
  sync: "正在同步云端隐藏邮件地址列表…",
  create: "正在向 iCloud 申请 1 个新的隐藏邮件地址…",
  runNow: "正在立即执行本轮申请任务…",
};
const HISTORY_ACTION_LABELS: Record<string, string> = {
  open: "打开浏览器",
  sync: "同步列表",
  create: "申请邮箱",
  delete: "删除邮箱",
  round: "申请轮次",
  settings: "策略设置",
  reconcile: "结果核对",
};

const controlSelectClass =
  "h-9 rounded-control border border-subtle bg-sunken px-3 text-xs text-primary focus-visible:border-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent disabled:cursor-not-allowed disabled:opacity-50";
const filterSelectClass =
  "h-8 rounded-control border border-subtle bg-sunken px-2.5 text-xs text-primary focus-visible:border-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent";
const time = (value: string | null) => (value ? new Date(value).toLocaleString() : "—");
const searchText = (value: string) => value.normalize("NFKC").toLocaleLowerCase();

export interface IcloudEmailRow extends IcloudEmail {
  rowKey: string;
  accountId: string;
  accountDisplayName: string;
}

export function emailRowKey(accountId: string, id: string): string {
  return `${accountId}:${id}`;
}

export function selectedEmailText(
  rows: readonly (IcloudEmail & { rowKey?: string })[],
  keys: Set<string>
): string {
  return [
    ...new Set(
      rows.filter(row => keys.has(row.rowKey ?? row.id)).map(row => row.email)
    ),
  ].join("\n");
}

const MAX_DELETE_BATCH = 5000;

export function parseDeleteInput(text: string) {
  const lines = text
    .split(/\r?\n/)
    .map(line => line.trim())
    .filter(Boolean);
  const invalid = lines.filter(
    line => line.length > 320 || !/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(line)
  );
  const emails = [...new Set(lines.map(line => line.toLowerCase()))];
  return {
    emails,
    error: invalid.length
      ? `邮箱格式有误：${invalid[0]}。请每行填写一个邮箱。`
      : emails.length > MAX_DELETE_BATCH
      ? `单次最多删除 ${MAX_DELETE_BATCH} 个邮箱`
      : "",
  };
}

export function buildLocalDeletePlan(
  accounts: readonly IcloudAccountState[],
  emails: readonly string[]
): IcloudDeletePlan {
  const liveOwner = new Map<string, number>();
  const missingOwner = new Map<string, number>();

  accounts.forEach((acc, index) => {
    for (const row of acc.emails) {
      const normalized = row.email.trim().toLowerCase();
      if (!normalized) continue;
      if (row.remoteState !== "missing") {
        if (!liveOwner.has(normalized)) liveOwner.set(normalized, index);
      } else {
        if (!missingOwner.has(normalized)) missingOwner.set(normalized, index);
      }
    }
  });

  const normalizedEmails: string[] = [];
  const seen = new Set<string>();
  for (const raw of emails) {
    const email = raw.trim().toLowerCase();
    if (!email || seen.has(email)) continue;
    seen.add(email);
    normalizedEmails.push(email);
  }

  const buckets: string[][] = accounts.map(() => []);
  const unmatched: string[] = [];
  for (const email of normalizedEmails) {
    const ownerIndex = liveOwner.get(email) ?? missingOwner.get(email);
    if (ownerIndex !== undefined) {
      buckets[ownerIndex]!.push(email);
    } else {
      unmatched.push(email);
    }
  }

  const groups: IcloudDeletePlanGroup[] = [];
  accounts.forEach((acc, index) => {
    const matched = buckets[index]!;
    if (matched.length > 0) {
      groups.push({
        accountId: acc.accountId,
        displayName: acc.displayName,
        emails: matched,
      });
    }
  });

  return {
    total: normalizedEmails.length,
    groups,
    unmatched,
  };
}

function countCloudEmails(emails: readonly IcloudEmail[]): number {
  return emails.filter(row => row.remoteState !== "missing").length;
}

function isAccountCapReached(acc: IcloudAccountState): boolean {
  if (isAccountNeedsLogin(acc)) return false;
  if (acc.status === "cap_reached") return true;
  const cap = acc.config.maxEmailCount;
  return typeof cap === "number" && cap > 0 && countCloudEmails(acc.emails) >= cap;
}

function hasAccountStrategyOverrides(config: IcloudConfig): boolean {
  const ov = config.overrides;
  if (!ov) return false;
  return (
    ov.mode != null ||
    ov.batchSize != null ||
    ov.intervalMinutes != null ||
    ov.maxEmailCount != null
  );
}

function strategySummary(config: IcloudConfig) {
  const mode = config.mode ?? "single";
  const base =
    mode === "batch"
      ? `每轮 ${config.batchSize ?? 5} 个 · 间隔 ${config.intervalMinutes} 分钟`
      : mode === "until_limit"
      ? `申请至限额 · 冷却 ${config.intervalMinutes} 分钟`
      : `每次 1 个 · 间隔 ${config.intervalMinutes} 分钟`;
  return typeof config.maxEmailCount === "number" && config.maxEmailCount > 0
    ? `${base} · 上限 ${config.maxEmailCount} 个`
    : base;
}

function globalStrategySummary(global: IcloudGlobalConfig) {
  const base =
    global.mode === "batch"
      ? `每轮 ${global.batchSize} 个 · 间隔 ${global.intervalMinutes} 分钟`
      : global.mode === "until_limit"
      ? `申请至限额 · 冷却 ${global.intervalMinutes} 分钟`
      : `每次 1 个 · 间隔 ${global.intervalMinutes} 分钟`;
  return global.maxEmailCount != null
    ? `${base} · 上限 ${global.maxEmailCount} 个`
    : `${base} · 上限不限`;
}

function statusIndicator(
  status: IcloudState["status"],
  busy: boolean
): { dot: "ok" | "busy" | "needs_login" | "unknown"; badge: "ok" | "info" | "warn" | "neutral" } {
  if (busy || status === "running" || status === "deleting") return { dot: "busy", badge: "info" };
  if (status === "idle" || status === "cap_reached") return { dot: "ok", badge: "ok" };
  if (status === "paused") return { dot: "unknown", badge: "neutral" };
  return { dot: "needs_login", badge: "warn" };
}

function isAccountNeedsLogin(acc: IcloudAccountState): boolean {
  return !acc.bound || ["not_logged_in", "needs_login"].includes(acc.status);
}

function scheduleSummaryText(acc: IcloudAccountState): string {
  const needsLogin = isAccountNeedsLogin(acc);
  if (acc.config.enabled && acc.status === "uncertain" && acc.nextRunAt) {
    return `下次自动核对：${time(acc.nextRunAt)}`;
  }
  if (acc.config.enabled && needsLogin) {
    return "下次自动申请：等待登录";
  }
  if (acc.config.enabled && acc.status === "uncertain") {
    return "下次自动申请：等待核对结果";
  }
  if (acc.config.enabled && acc.status === "paused") {
    return "下次自动申请：已暂停，待核对";
  }
  if (isAccountCapReached(acc)) {
    return acc.config.enabled
      ? "下次自动申请：已达上限（暂不排期）"
      : "下次自动申请：未开启（已达上限）";
  }
  return `下次自动申请：${time(acc.nextRunAt)}`;
}

function accountTabTag(
  acc: IcloudAccountState,
  effectiveStatus: IcloudAccountState["status"],
  accRunning: boolean,
  deletingThisAccount: boolean,
  coolingThisAccount: boolean
): { label: string; variant: "ok" | "info" | "warn" | "neutral" | "accent" } | null {
  if (deletingThisAccount) return { label: "删除中", variant: "info" };
  if (coolingThisAccount) return { label: "冷却中", variant: "warn" };
  if (accRunning || effectiveStatus === "running") return { label: "运行中", variant: "info" };
  if (effectiveStatus === "cooldown" || acc.cooldownUntil) return { label: "冷却中", variant: "warn" };
  if (acc.pendingEmail || effectiveStatus === "uncertain") return { label: "待核对", variant: "warn" };
  if (effectiveStatus === "needs_login") return { label: "需登录", variant: "warn" };
  if (!acc.bound || effectiveStatus === "not_logged_in") return { label: "未登录", variant: "warn" };
  if (effectiveStatus === "paused") return { label: "已暂停", variant: "neutral" };
  if (effectiveStatus === "cap_reached" || isAccountCapReached(acc)) {
    return { label: "已达上限", variant: "ok" };
  }
  if (acc.config.enabled) return { label: "自动", variant: "accent" };
  return null;
}

interface IcloudActiveDeleteAccount {
  accountId: string;
  displayName: string;
  stage: string;
  total: number;
  processed: number;
  count: number;
  skipped: number;
  failed: number;
  currentEmail: string | null;
  retryAt: string | null;
}

interface IcloudDeleteProgress {
  total: number;
  processed: number;
  count: number;
  skipped: number;
  failed: number;
  remainingCount: number | null;
  currentAccountId: string | null;
  currentAccountName: string | null;
  currentEmail: string | null;
  retryAt: string | null;
  activeAccounts: IcloudActiveDeleteAccount[];
  remainingEmails: string[];
  failedEmails: string[];
}

function parseDeleteProgress(result: unknown): IcloudDeleteProgress | null {
  if (!result || typeof result !== "object") return null;
  const raw = result as Record<string, unknown>;
  const total = typeof raw.total === "number" && Number.isFinite(raw.total) ? raw.total : null;
  const processed =
    typeof raw.processed === "number" && Number.isFinite(raw.processed) ? raw.processed : null;
  const count = typeof raw.count === "number" && Number.isFinite(raw.count) ? raw.count : 0;
  const skipped = typeof raw.skipped === "number" && Number.isFinite(raw.skipped) ? raw.skipped : 0;
  const failed = typeof raw.failed === "number" && Number.isFinite(raw.failed) ? raw.failed : 0;
  const remainingCount =
    typeof raw.remainingCount === "number" && Number.isFinite(raw.remainingCount)
      ? raw.remainingCount
      : null;
  if (total === null || processed === null) return null;
  const currentAccountId =
    typeof raw.currentAccountId === "string" && raw.currentAccountId ? raw.currentAccountId : null;
  const currentAccountName =
    typeof raw.currentAccountName === "string" && raw.currentAccountName
      ? raw.currentAccountName
      : null;
  const currentEmail =
    typeof raw.currentEmail === "string" && raw.currentEmail ? raw.currentEmail : null;
  const retryAt = typeof raw.retryAt === "string" && raw.retryAt ? raw.retryAt : null;
  const activeAccounts: IcloudActiveDeleteAccount[] = Array.isArray(raw.activeAccounts)
    ? raw.activeAccounts
        .filter((item): item is Record<string, unknown> => Boolean(item && typeof item === "object"))
        .map(item => ({
          accountId: typeof item.accountId === "string" ? item.accountId : "",
          displayName: typeof item.displayName === "string" ? item.displayName : "",
          stage: typeof item.stage === "string" ? item.stage : "deleting",
          total: typeof item.total === "number" && Number.isFinite(item.total) ? item.total : 0,
          processed:
            typeof item.processed === "number" && Number.isFinite(item.processed)
              ? item.processed
              : 0,
          count: typeof item.count === "number" && Number.isFinite(item.count) ? item.count : 0,
          skipped:
            typeof item.skipped === "number" && Number.isFinite(item.skipped) ? item.skipped : 0,
          failed:
            typeof item.failed === "number" && Number.isFinite(item.failed) ? item.failed : 0,
          currentEmail:
            typeof item.currentEmail === "string" && item.currentEmail ? item.currentEmail : null,
          retryAt: typeof item.retryAt === "string" && item.retryAt ? item.retryAt : null,
        }))
        .filter(item => item.accountId.length > 0)
    : [];
  const remainingEmails = Array.isArray(raw.remainingEmails)
    ? raw.remainingEmails.filter((item): item is string => typeof item === "string")
    : [];
  const failedEmails = Array.isArray(raw.failedEmails)
    ? raw.failedEmails.filter((item): item is string => typeof item === "string")
    : [];
  return {
    total,
    processed,
    count,
    skipped,
    failed,
    remainingCount,
    currentAccountId,
    currentAccountName,
    currentEmail,
    retryAt,
    activeAccounts,
    remainingEmails,
    failedEmails,
  };
}

function parseBatchProgress(
  message: string | undefined,
  config: IcloudConfig
): { current: number; total: number; percent: number } | null {
  if (!message) return null;
  const match = message.match(/已申请\s*(\d+)\s*\/\s*(\d+)/);
  if (match) {
    const current = Number(match[1]);
    const total = Number(match[2]);
    if (total > 0) {
      return { current, total, percent: Math.min(100, Math.round((current / total) * 100)) };
    }
  }
  if ((config.mode ?? "single") === "batch" && /开始/.test(message)) {
    const total = config.batchSize ?? 5;
    return { current: 0, total, percent: 8 };
  }
  return null;
}

interface AccountConfigDraft {
  enabled: boolean;
  /** null 表示沿用全局 */
  mode: IcloudApplyMode | null;
  /** 空字符串表示沿用全局 */
  batchSizeText: string;
  /** 空字符串表示沿用全局 */
  intervalText: string;
  /** 空字符串表示沿用全局；"0" 表示单账号显式不限制；正整数表示单账号上限 */
  maxEmailCountText: string;
  label: string;
  note: string;
  networkMode: IcloudConfig["networkMode"];
  proxyId: string | null;
  site?: IcloudSite;
}

interface GlobalConfigDraft {
  mode: IcloudApplyMode;
  batchSizeText: string;
  intervalText: string;
  maxEmailCountText: string;
}

function parseOptionalIntInRange(
  raw: string,
  min: number,
  max: number
): { value: number | null; valid: boolean } {
  const trimmed = raw.trim();
  if (!trimmed) return { value: null, valid: true };
  if (!/^\d+$/.test(trimmed)) return { value: null, valid: false };
  const n = Number(trimmed);
  if (!Number.isSafeInteger(n) || n < min || n > max) {
    return { value: null, valid: false };
  }
  return { value: n, valid: true };
}

function accountConfigToDraft(config: IcloudConfig): AccountConfigDraft {
  if (config.overrides) {
    return {
      enabled: config.enabled,
      mode: config.overrides.mode ?? null,
      batchSizeText:
        config.overrides.batchSize != null ? String(config.overrides.batchSize) : "",
      intervalText:
        config.overrides.intervalMinutes != null ? String(config.overrides.intervalMinutes) : "",
      maxEmailCountText:
        config.overrides.maxEmailCount != null ? String(config.overrides.maxEmailCount) : "",
      label: config.label,
      note: config.note,
      networkMode: config.networkMode,
      proxyId: config.proxyId ?? null,
      site: config.site,
    };
  }
  return {
    enabled: config.enabled,
    mode: config.mode ?? null,
    batchSizeText: config.batchSize != null ? String(config.batchSize) : "",
    intervalText: String(config.intervalMinutes),
    maxEmailCountText: config.maxEmailCount != null ? String(config.maxEmailCount) : "",
    label: config.label,
    note: config.note,
    networkMode: config.networkMode,
    proxyId: config.proxyId ?? null,
    site: config.site,
  };
}

function globalConfigToDraft(global: IcloudGlobalConfig): GlobalConfigDraft {
  return {
    mode: global.mode,
    batchSizeText: String(global.batchSize),
    intervalText: String(global.intervalMinutes),
    maxEmailCountText: global.maxEmailCount != null ? String(global.maxEmailCount) : "",
  };
}

interface CombinedHistoryEntry extends IcloudHistoryEntry {
  accountId: string;
  accountDisplayName: string;
}

const EMPTY_ACCOUNTS: IcloudAccountState[] = [];

interface IcloudDeleteDialogProps {
  open: boolean;
  initialText: string;
  accounts: readonly IcloudAccountState[];
  accountById: ReadonlyMap<string, IcloudAccountState>;
  connected: boolean;
  disabled: boolean;
  isDeletingBackground: boolean;
  isAccountOwnBusy: (acc: IcloudAccountState) => boolean;
  planIcloudDelete: (emails: [string, ...string[]]) => Promise<IcloudDeletePlan>;
  startIcloudDelete: (
    emails: [string, ...string[]],
    options?: { syncUnmatched?: boolean }
  ) => Promise<Operation>;
  onOpenChange: (open: boolean) => void;
  onSubmitted: (submittedSet: ReadonlySet<string>) => void;
  onRefresh: () => Promise<void>;
}

function IcloudDeleteDialog({
  open,
  initialText,
  accounts,
  accountById,
  connected,
  disabled,
  isDeletingBackground,
  isAccountOwnBusy,
  planIcloudDelete,
  startIcloudDelete,
  onOpenChange,
  onSubmitted,
  onRefresh,
}: IcloudDeleteDialogProps) {
  const [deleteText, setDeleteText] = useState(initialText);
  const [syncUnmatched, setSyncUnmatched] = useState(true);
  const [submittingDelete, setSubmittingDelete] = useState(false);
  const [deleteError, setDeleteError] = useState("");
  const [serverDeletePlan, setServerDeletePlan] = useState<{
    key: string;
    plan: IcloudDeletePlan;
  } | null>(null);
  const [planningDelete, setPlanningDelete] = useState(false);
  const prevOpenRef = useRef(false);
  const prevEmailsKeyRef = useRef("");

  const deletion = useMemo(
    () => (open ? parseDeleteInput(deleteText) : { emails: [], error: "" }),
    [open, deleteText]
  );
  const deleteEmailsKey = deletion.error ? "" : deletion.emails.join("\n");
  const accountsPlanSignature = useMemo(() => {
    if (!open) return "";
    return accounts
      .map(
        acc =>
          `${acc.accountId}:${acc.displayName}:${acc.emails
            .map(item => `${item.email.toLowerCase()}=${item.remoteState}`)
            .join(",")}`
      )
      .join("|");
  }, [open, accounts]);
  const deletePlanKey = deleteEmailsKey ? `${deleteEmailsKey}\0${accountsPlanSignature}` : "";

  useEffect(() => {
    const justOpened = open && !prevOpenRef.current;
    const emailsChanged = deleteEmailsKey !== prevEmailsKeyRef.current;
    prevOpenRef.current = open;
    prevEmailsKeyRef.current = deleteEmailsKey;

    if (!open || !connected || !deleteEmailsKey || !deletePlanKey) {
      setServerDeletePlan(null);
      setPlanningDelete(false);
      return;
    }

    let cancelled = false;
    const targetKey = deletePlanKey;
    const validEmails = deleteEmailsKey.split("\n") as [string, ...string[]];

    const runPlan = async () => {
      setPlanningDelete(true);
      try {
        const result = await planIcloudDelete(validEmails);
        if (
          !cancelled &&
          result &&
          typeof result === "object" &&
          Array.isArray(result.groups) &&
          Array.isArray(result.unmatched)
        ) {
          setServerDeletePlan({ key: targetKey, plan: result });
        }
      } catch {
        // 预分组失败时保留本地实时计算结果，不打断用户输入
      } finally {
        if (!cancelled) setPlanningDelete(false);
      }
    };

    if (justOpened || !emailsChanged) {
      void runPlan();
      return () => {
        cancelled = true;
      };
    }

    const debounceMs = validEmails.length > 500 ? 350 : 120;
    const timer = window.setTimeout(() => {
      void runPlan();
    }, debounceMs);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [open, connected, deleteEmailsKey, deletePlanKey, planIcloudDelete]);

  const localDeletePlan = useMemo(() => {
    if (deletion.error || !deletion.emails.length) return null;
    return buildLocalDeletePlan(accounts, deletion.emails);
  }, [accounts, deletion.error, deletion.emails]);

  const deletePlan =
    serverDeletePlan && serverDeletePlan.key === deletePlanKey
      ? serverDeletePlan.plan
      : localDeletePlan;

  const pendingPlanAccounts = useMemo(() => {
    if (!deletePlan) return [];
    const blocked: IcloudAccountState[] = [];
    for (const group of deletePlan.groups) {
      const acc = accountById.get(group.accountId);
      if (acc && (acc.pendingEmail || acc.status === "uncertain")) {
        blocked.push(acc);
      }
    }
    return blocked;
  }, [deletePlan, accountById]);

  const deleteEmails = async () => {
    if (
      isDeletingBackground ||
      disabled ||
      submittingDelete ||
      deletion.error ||
      !deletion.emails.length ||
      !accounts.length
    ) {
      return;
    }
    const submittedEmails = deletion.emails as [string, ...string[]];
    const submittedSet = new Set(submittedEmails);
    setSubmittingDelete(true);
    setDeleteError("");
    try {
      const result = await startIcloudDelete(
        submittedEmails,
        syncUnmatched ? undefined : { syncUnmatched: false }
      );
      if (result.state === "succeeded" || result.state === "queued" || result.state === "running") {
        onSubmitted(submittedSet);
      }
      if (result.state === "succeeded") {
        notify.success("删除操作完成，请查看处理记录");
        await onRefresh();
      } else if (result.state === "queued" || result.state === "running") {
        notify.info(
          "已转入后台批量删除",
          `共 ${submittedEmails.length} 个邮箱，可切换页面或随时停止`
        );
      } else {
        setDeleteError("删除结果尚未完全确认。请查看处理记录并同步列表，核对后再重试。");
        notify.error("删除邮箱失败", result.error ?? result.message ?? "删除未完成");
        await onRefresh();
      }
    } catch (error) {
      setDeleteError("删除结果尚未完全确认。请查看处理记录并同步列表，核对后再重试。");
      notify.error("删除邮箱失败", error);
      await onRefresh();
    } finally {
      setSubmittingDelete(false);
    }
  };

  return (
    <Dialog
      open={open}
      onOpenChange={nextOpen => {
        if (!nextOpen && submittingDelete) return;
        onOpenChange(nextOpen);
      }}
    >
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle>删除 iCloud 邮箱</DialogTitle>
          <DialogDescription>
            支持粘贴或勾选跨账号混合邮箱（单次最多 {MAX_DELETE_BATCH} 个），多账号将自动并行执行（最多 6 并发）；单条失败自动同步核对重试并跳过继续，触发 Apple 限流将自动冷却并在冷却后继续删除，删除后无法恢复。
          </DialogDescription>
        </DialogHeader>
        <div className="space-y-3">
          <Label htmlFor="icloud-delete-emails">待删除邮箱（每行一个）</Label>
          <Textarea
            id="icloud-delete-emails"
            className="min-h-44 font-mono text-xs"
            value={deleteText}
            onChange={event => {
              setDeleteText(event.target.value);
              setDeleteError("");
            }}
            disabled={submittingDelete}
            placeholder={"first@icloud.com\nsecond@icloud.com"}
          />
          <p className="text-xs text-muted">
            已去重 {deletion.emails.length} 个邮箱。同步确认云端不存在的邮箱会移除本地记录；本地和云端均未找到才跳过。
          </p>

          {deletePlan && !deletion.error && deletion.emails.length > 0 && (
            <div
              role="region"
              aria-label="删除归属预览"
              className="space-y-2 rounded-control border border-subtle bg-sunken/70 p-3 text-xs"
            >
              <div className="flex items-center justify-between gap-2">
                <span className="font-medium text-primary">
                  归属预览（共 {deletePlan.total} 个）
                </span>
                {planningDelete && (
                  <span className="inline-flex items-center gap-1 text-2xs text-muted">
                    <Loader2 className="size-3 animate-spin" />
                    校验归属中…
                  </span>
                )}
              </div>

              <div className="flex flex-wrap gap-2">
                {deletePlan.groups.map(group => {
                  const acc = accountById.get(group.accountId);
                  const liveDisplayName = acc?.displayName ?? group.displayName;
                  const accWarnReason = acc
                    ? acc.pendingEmail || acc.status === "uncertain"
                      ? "该账号有待核对记录，删除前将自动同步核对"
                      : isAccountNeedsLogin(acc)
                      ? "该账号尚未登录或登录已失效"
                      : isAccountOwnBusy(acc)
                      ? "该账号正在执行其他任务，批量删除可能会等待或被跳过"
                      : null
                    : null;
                  return (
                    <div
                      key={group.accountId}
                      className="inline-flex items-center gap-1.5 rounded-chip border border-subtle bg-panel px-2.5 py-1"
                    >
                      <span className="font-medium text-primary">{liveDisplayName}</span>
                      <Badge variant="info" className="px-1.5 py-0 text-2xs tabular">
                        {group.emails.length} 个
                      </Badge>
                      {accWarnReason && (
                        <span
                          className="inline-flex items-center text-warn"
                          title={accWarnReason}
                        >
                          <AlertTriangle className="size-3" />
                        </span>
                      )}
                    </div>
                  );
                })}

                {deletePlan.unmatched.length > 0 && (
                  <div className="inline-flex items-center gap-1.5 rounded-chip border border-warn/40 bg-warn-soft px-2.5 py-1 text-warn">
                    <span>未命中本地缓存</span>
                    <Badge variant="warn" className="px-1.5 py-0 text-2xs tabular">
                      {deletePlan.unmatched.length} 个
                    </Badge>
                  </div>
                )}
              </div>

              {pendingPlanAccounts.length > 0 && (
                <p role="status" className="text-xs text-secondary">
                  账号「{pendingPlanAccounts.map(acc => acc.displayName).join("、")}
                  」有待核对记录，开始删除时将自动先同步列表核对，无需手动同步。
                </p>
              )}

              {deletePlan.unmatched.length > 0 && (
                <label className="flex items-start gap-2 pt-1 text-2xs text-secondary cursor-pointer">
                  <Checkbox
                    id="icloud-delete-sync-unmatched"
                    checked={syncUnmatched}
                    disabled={submittingDelete}
                    onCheckedChange={checked => setSyncUnmatched(checked === true)}
                  />
                  <span>
                    对未命中本地缓存的 {deletePlan.unmatched.length}{" "}
                    个邮箱，先同步所有已绑定空闲账号再二次匹配（关闭后将直接跳过未命中邮箱）
                  </span>
                </label>
              )}

              {deletePlan.groups.length === 0 &&
                deletePlan.unmatched.length > 0 &&
                !syncUnmatched && (
                  <p className="text-2xs text-muted">
                    当前所有邮箱均未命中本地缓存且已关闭自动同步，提交后将全部跳过。
                  </p>
                )}
            </div>
          )}

          {(deletion.error || deleteError) && (
            <p role="alert" className="text-xs text-danger">
              {deletion.error || deleteError}
            </p>
          )}
          {submittingDelete && (
            <p role="status" className="text-sm text-secondary">
              正在提交后台删除任务…
            </p>
          )}
        </div>
        <DialogFooter>
          <Button
            variant="outline"
            disabled={submittingDelete}
            onClick={() => onOpenChange(false)}
          >
            取消
          </Button>
          <Button
            variant="danger"
            disabled={
              disabled ||
              isDeletingBackground ||
              submittingDelete ||
              !!deletion.error ||
              !deletion.emails.length ||
              !accounts.length
            }
            onClick={() => void deleteEmails()}
          >
            {submittingDelete ? (
              <Loader2 className="size-4 animate-spin" />
            ) : (
              <Trash2 className="size-4" />
            )}
            {submittingDelete ? "正在提交…" : `永久删除 ${deletion.emails.length} 个邮箱`}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function IcloudPage() {
  const overview = useKeeperStore(s => s.icloud);
  const proxies = useKeeperStore(s => s.proxies);
  const nodeLabels = useMemo(() => proxyNodeLabels(proxies), [proxies]);
  const networkLabel = (config: IcloudConfig) =>
    config.proxyId != null
      ? nodeLabels.get(config.proxyId) ?? MISSING_NODE
      : NETWORK[config.networkMode];
  const nodeUnavailable = (id?: string | null) =>
    id != null && !proxies.nodes.some(node => node.id === id && node.enabled && !node.missing);
  const connection = useKeeperStore(s => s.connection);
  const draining = useKeeperStore(s => s.draining);
  const operations = useKeeperStore(s => s.operations);
  const dismissedDeleteOpId = useKeeperStore(s => s.dismissedIcloudDeleteOpId);
  const runOperation = useKeeperStore(s => s.runOperation);
  const refreshIcloud = useKeeperStore(s => s.refreshIcloud);
  const addIcloudAccount = useKeeperStore(s => s.addIcloudAccount);
  const renameIcloudAccount = useKeeperStore(s => s.renameIcloudAccount);
  const removeIcloudAccount = useKeeperStore(s => s.removeIcloudAccount);
  const saveIcloudConfig = useKeeperStore(s => s.saveIcloudConfig);
  const saveIcloudGlobalConfig = useKeeperStore(s => s.saveIcloudGlobalConfig);
  const stopIcloudAccount = useKeeperStore(s => s.stopIcloudAccount);
  const acknowledgeIcloudAccount = useKeeperStore(s => s.acknowledgeIcloudAccount);
  const updateIcloudLocal = useKeeperStore(s => s.updateIcloudLocal);
  const planIcloudDelete = useKeeperStore(s => s.planIcloudDelete);
  const startIcloudDelete = useKeeperStore(s => s.startIcloudDelete);
  const cancelIcloudDelete = useKeeperStore(s => s.cancelIcloudDelete);
  const dismissIcloudDeleteNotice = useKeeperStore(s => s.dismissIcloudDeleteNotice);

  const accounts = overview?.accounts ?? EMPTY_ACCOUNTS;
  const globalConfig = overview?.globalConfig ?? DEFAULT_GLOBAL_CONFIG;
  const accountById = useMemo(
    () => new Map(accounts.map(acc => [acc.accountId, acc])),
    [accounts]
  );

  // 视图与筛选状态
  const [activeTab, setActiveTab] = useState<string>("all");
  const [accountFilter, setAccountFilter] = useState<string>("all");
  const [query, setQuery] = useState("");
  const [usage, setUsage] = useState("all");
  const [remote, setRemote] = useState("all");
  const [selected, setSelected] = useState(new Set<string>());
  const [page, setPage] = useState(0);

  // 账号级操作与全局状态
  const [accountActions, setAccountActions] = useState<Record<string, keyof typeof ACTION>>({});
  const inFlightAccountsRef = useRef(new Set<string>());
  const [mutating, setMutating] = useState(false);
  const [loadError, setLoadError] = useState(false);

  // 单账号策略配置弹窗状态
  const [configOpen, setConfigOpen] = useState(false);
  const [configAccountId, setConfigAccountId] = useState<string | null>(null);
  const [draft, setDraft] = useState<AccountConfigDraft | null>(null);
  const [dirty, setDirty] = useState(false);
  const [siteTouched, setSiteTouched] = useState(false);

  // 全局申请配置弹窗状态
  const [globalConfigOpen, setGlobalConfigOpen] = useState(false);
  const [globalDraft, setGlobalDraft] = useState<GlobalConfigDraft>(() =>
    globalConfigToDraft(DEFAULT_GLOBAL_CONFIG)
  );
  const [globalDirty, setGlobalDirty] = useState(false);
  const [applyAllConfirmOpen, setApplyAllConfirmOpen] = useState(false);

  // 账号增删改弹窗状态
  const [addOpen, setAddOpen] = useState(false);
  const [addName, setAddName] = useState("");
  const [addSite, setAddSite] = useState<IcloudSite>("cn");
  const [addProxyId, setAddProxyId] = useState<string | null>(null);
  const [renameTarget, setRenameTarget] = useState<{
    accountId: string;
    draftName: string;
  } | null>(null);
  const [removeTarget, setRemoveTarget] = useState<{
    accountId: string;
    purgeProfile: boolean;
  } | null>(null);

  // 本地备注编辑与待核对确认弹窗
  const [edit, setEdit] = useState<{
    accountId: string;
    accountDisplayName: string;
    id: string;
    email: string;
    note: string;
  } | null>(null);
  const [acknowledgeAccountId, setAcknowledgeAccountId] = useState<string | null>(null);

  // 跨账号批量删除弹窗状态（正文与预分组隔离在 IcloudDeleteDialog 内部，避免击键重渲染整页）
  const [deleteDialog, setDeleteDialog] = useState({
    open: false,
    initialText: "",
    nonce: 0,
  });
  const [stoppingDelete, setStoppingDelete] = useState(false);

  const selectedAccount =
    activeTab === "all" ? null : accountById.get(activeTab) ?? null;
  const isOverviewMode = activeTab === "all" || !selectedAccount;

  const configAccount = configAccountId ? accountById.get(configAccountId) ?? null : null;
  const proxyChanged = (draft?.proxyId ?? null) !== (configAccount?.config.proxyId ?? null);
  const invalidNewBinding = proxyChanged && nodeUnavailable(draft?.proxyId);
  const renameAccount = renameTarget ? accountById.get(renameTarget.accountId) ?? null : null;
  const removeAccount = removeTarget ? accountById.get(removeTarget.accountId) ?? null : null;
  const acknowledgeAccount = acknowledgeAccountId
    ? accountById.get(acknowledgeAccountId) ?? null
    : null;

  // 若当前查看或筛选的账号被移除，自动回退到「全部账号」
  useEffect(() => {
    if (activeTab !== "all" && overview && !accountById.has(activeTab)) {
      setActiveTab("all");
    }
  }, [activeTab, overview, accountById]);

  useEffect(() => {
    if (accountFilter !== "all" && overview && !accountById.has(accountFilter)) {
      setAccountFilter("all");
    }
  }, [accountFilter, overview, accountById]);

  useEffect(() => {
    if (configAccountId && overview && !accountById.has(configAccountId)) {
      setConfigOpen(false);
      setConfigAccountId(null);
      setDraft(null);
      setDirty(false);
      setSiteTouched(false);
    }
    if (renameTarget && overview && !accountById.has(renameTarget.accountId)) {
      setRenameTarget(null);
    }
    if (removeTarget && overview && !accountById.has(removeTarget.accountId)) {
      setRemoveTarget(null);
    }
    if (
      acknowledgeAccountId &&
      overview &&
      (!acknowledgeAccount || !acknowledgeAccount.pendingEmail)
    ) {
      setAcknowledgeAccountId(null);
    }
    if (
      edit &&
      overview &&
      !accountById.get(edit.accountId)?.emails.some(item => item.id === edit.id)
    ) {
      setEdit(null);
    }
  }, [
    configAccountId,
    renameTarget,
    removeTarget,
    acknowledgeAccountId,
    acknowledgeAccount,
    edit,
    overview,
    accountById,
  ]);

  useEffect(() => {
    if (!configAccount) return;
    if (!dirty) {
      setDraft(accountConfigToDraft(configAccount.config));
      return;
    }
    if (!siteTouched) {
      setDraft(current =>
        current && current.site !== configAccount.config.site
          ? { ...current, site: configAccount.config.site }
          : current
      );
    }
  }, [configAccount?.config, dirty, siteTouched]);

  useEffect(() => {
    if (globalConfigOpen && !globalDirty) {
      setGlobalDraft(globalConfigToDraft(globalConfig));
    }
  }, [globalConfig, globalConfigOpen, globalDirty]);

  useEffect(() => {
    setPage(0);
    setSelected(new Set());
  }, [query, usage, remote, accountFilter, activeTab]);

  // 后台批量删除状态追踪
  const activeDeleteOp = operations.find(
    op => op.kind === "icloud-delete" && (op.state === "queued" || op.state === "running")
  );
  const latestDeleteOp = operations.reduce<Operation | undefined>(
    (latest, op) =>
      op.kind === "icloud-delete" && (!latest || op.startedAt > latest.startedAt) ? op : latest,
    undefined
  );
  const latestDeleteTerminal =
    !!latestDeleteOp &&
    ["succeeded", "failed", "timed_out", "cancelled"].includes(latestDeleteOp.state);
  const anyAccountDeleting = accounts.some(acc => acc.status === "deleting");
  const isDeletingBackground = !!activeDeleteOp || (anyAccountDeleting && !latestDeleteTerminal);
  const disabled = !connection.connected || draining;

  const deleteProgress = activeDeleteOp ? parseDeleteProgress(activeDeleteOp.result) : null;
  const deleteAttempted = deleteProgress
    ? Math.min(deleteProgress.total, deleteProgress.processed + deleteProgress.failed)
    : 0;
  const deletePercent = activeDeleteOp
    ? typeof activeDeleteOp.progress === "number"
      ? Math.max(0, Math.min(100, Math.round(activeDeleteOp.progress * 100)))
      : deleteProgress && deleteProgress.total > 0
      ? Math.max(0, Math.min(100, Math.round((deleteAttempted / deleteProgress.total) * 100)))
      : 0
    : null;
  const cancellingDelete = activeDeleteOp?.stage === "cancelling";
  const coolingDelete = !cancellingDelete && activeDeleteOp?.stage === "cooldown";
  const coolingActiveAccounts =
    deleteProgress?.activeAccounts.filter(item => item.stage === "cooldown") ?? [];
  const runningActiveAccounts =
    deleteProgress?.activeAccounts.filter(item => item.stage !== "cooldown") ?? [];
  const earliestDeleteRetryAt = useMemo(() => {
    if (deleteProgress?.retryAt) return deleteProgress.retryAt;
    let best: { ms: number; iso: string } | null = null;
    for (const item of coolingActiveAccounts) {
      if (!item.retryAt) continue;
      const ms = Date.parse(item.retryAt);
      if (Number.isFinite(ms) && (!best || ms < best.ms)) {
        best = { ms, iso: item.retryAt };
      }
    }
    return best?.iso ?? null;
  }, [deleteProgress?.retryAt, coolingActiveAccounts]);
  const latestDeleteProgress =
    latestDeleteOp && !isDeletingBackground ? parseDeleteProgress(latestDeleteOp.result) : null;
  const isStaleDeletingState = (acc: IcloudAccountState) =>
    acc.status === "deleting" && latestDeleteTerminal;

  const effectiveAccountStatus = (acc: IcloudAccountState): IcloudAccountState["status"] =>
    isStaleDeletingState(acc) ? "idle" : acc.status;

  const pendingOrUncertainAccounts = useMemo(() => {
    if (!latestDeleteProgress?.remainingEmails.length) return [];
    const remainingPlan = buildLocalDeletePlan(accounts, latestDeleteProgress.remainingEmails);
    const involvedIds = new Set<string>(remainingPlan.groups.map(group => group.accountId));
    if (remainingPlan.unmatched.length > 0 && latestDeleteProgress.currentAccountId) {
      involvedIds.add(latestDeleteProgress.currentAccountId);
    }
    return accounts.filter(
      acc =>
        involvedIds.has(acc.accountId) &&
        (effectiveAccountStatus(acc) === "uncertain" || !!acc.pendingEmail)
    );
  }, [accounts, latestDeleteProgress, latestDeleteTerminal]);
  const showDeleteRecovery =
    !deleteDialog.open &&
    !isDeletingBackground &&
    !!latestDeleteOp &&
    latestDeleteOp.id !== dismissedDeleteOpId &&
    ["failed", "timed_out", "cancelled"].includes(latestDeleteOp.state) &&
    !!latestDeleteProgress &&
    latestDeleteProgress.remainingEmails.length > 0;

  const activeAccountOpAction = useMemo(() => {
    const map: Record<string, keyof typeof ACTION> = {};
    const kindToAction: Record<string, keyof typeof ACTION> = {
      "icloud-open": "open",
      "icloud-close": "close",
      "icloud-sync": "sync",
      "icloud-create": "create",
      "icloud-runNow": "runNow",
    };
    for (const op of operations) {
      if (op.state !== "queued" && op.state !== "running") continue;
      const action = kindToAction[op.kind];
      if (action && op.resourceId && !map[op.resourceId]) {
        map[op.resourceId] = action;
      }
    }
    return map;
  }, [operations]);

  const getAccountAction = (accountId: string): keyof typeof ACTION | null =>
    accountActions[accountId] ?? activeAccountOpAction[accountId] ?? null;

  const isAccountCoolingInDelete = (acc: IcloudAccountState) =>
    isDeletingBackground &&
    (Boolean(
      deleteProgress?.activeAccounts.some(
        item => item.accountId === acc.accountId && item.stage === "cooldown"
      )
    ) ||
      (coolingDelete &&
        (deleteProgress?.activeAccounts.length ?? 0) === 0 &&
        deleteProgress?.currentAccountId === acc.accountId) ||
      (acc.busy && effectiveAccountStatus(acc) === "cooldown"));

  const isAccountDeletingNow = (acc: IcloudAccountState) => {
    if (isAccountCoolingInDelete(acc)) return false;
    return (
      (acc.status === "deleting" && !latestDeleteTerminal) ||
      (isDeletingBackground &&
        ((deleteProgress?.activeAccounts.length ?? 0) > 0
          ? Boolean(
              deleteProgress?.activeAccounts.some(
                item => item.accountId === acc.accountId && item.stage !== "cooldown"
              )
            )
          : deleteProgress?.currentAccountId === acc.accountId))
    );
  };

  const isAccountOwnBusy = (acc: IcloudAccountState) =>
    Boolean(getAccountAction(acc.accountId)) || (acc.busy && !isStaleDeletingState(acc));

  const isAccountBusy = (acc: IcloudAccountState) =>
    isAccountOwnBusy(acc) || isDeletingBackground;

  const isAccountRunning = (acc: IcloudAccountState) => {
    if (isAccountCoolingInDelete(acc)) return false;
    return (
      isAccountOwnBusy(acc) ||
      effectiveAccountStatus(acc) === "running" ||
      isAccountDeletingNow(acc)
    );
  };

  const refresh = async () => {
    try {
      await refreshIcloud();
      setLoadError(false);
    } catch (error) {
      setLoadError(true);
      notify.error("读取 iCloud 状态失败", error);
    }
  };

  useEffect(() => {
    if (connection.connected) void refresh();
  }, [connection.connected]);

  // 组装表格行数据
  const allRows = useMemo<IcloudEmailRow[]>(() => {
    const merged: IcloudEmailRow[] = [];
    for (const acc of accounts) {
      for (const email of acc.emails) {
        merged.push({
          ...email,
          rowKey: emailRowKey(acc.accountId, email.id),
          accountId: acc.accountId,
          accountDisplayName: acc.displayName,
        });
      }
    }
    merged.sort((a, b) => {
      const ta = Date.parse(a.createdAt);
      const tb = Date.parse(b.createdAt);
      return (Number.isFinite(tb) ? tb : 0) - (Number.isFinite(ta) ? ta : 0);
    });
    return merged;
  }, [accounts]);

  const scopeRows = useMemo<IcloudEmailRow[]>(() => {
    if (!isOverviewMode && selectedAccount) {
      return selectedAccount.emails.map(email => ({
        ...email,
        rowKey: emailRowKey(selectedAccount.accountId, email.id),
        accountId: selectedAccount.accountId,
        accountDisplayName: selectedAccount.displayName,
      }));
    }
    return allRows;
  }, [isOverviewMode, selectedAccount, allRows]);

  const accountScopedRows = useMemo<IcloudEmailRow[]>(() => {
    if (!isOverviewMode || accountFilter === "all") return scopeRows;
    return scopeRows.filter(row => row.accountId === accountFilter);
  }, [isOverviewMode, accountFilter, scopeRows]);

  const unusedCount = accountScopedRows.filter(row => row.usage === "unused").length;
  const usedCount = accountScopedRows.filter(row => row.usage === "used").length;
  const unknownCount = accountScopedRows.filter(row => row.usage === "unknown").length;

  const hasFilters =
    query.length > 0 ||
    usage !== "all" ||
    remote !== "all" ||
    (isOverviewMode && accountFilter !== "all");

  const filtered = useMemo(() => {
    const keywords = searchText(query).trim().split(/\s+/).filter(Boolean);
    return accountScopedRows.filter(row => {
      if (usage !== "all" && row.usage !== usage) return false;
      if (remote !== "all" && row.remoteState !== remote) return false;
      if (!keywords.length) return true;
      const fields = isOverviewMode
        ? [row.email, row.accountDisplayName, row.label, row.cloudNote, row.localNote]
        : [row.email, row.label, row.cloudNote, row.localNote];
      const text = searchText(fields.join(" "));
      return keywords.every(keyword => text.includes(keyword));
    });
  }, [accountScopedRows, usage, remote, query, isOverviewMode]);

  const pageCount = Math.max(1, Math.ceil(filtered.length / 50));
  const currentPage = Math.min(page, pageCount - 1);
  const visible = filtered.slice(currentPage * 50, currentPage * 50 + 50);
  const selectedRows = filtered.filter(row => selected.has(row.rowKey));

  // 当数据缩减或条目因状态变更离开当前筛选集时，钳制页码并清理不可见选中键，避免幽灵选区与跳页
  useEffect(() => {
    if (page > pageCount - 1) {
      setPage(Math.max(0, pageCount - 1));
    }
  }, [page, pageCount]);

  useEffect(() => {
    setSelected(current => {
      if (current.size === 0) return current;
      const validKeys = new Set(filtered.map(row => row.rowKey));
      let changed = false;
      const next = new Set<string>();
      for (const key of current) {
        if (validKeys.has(key)) next.add(key);
        else changed = true;
      }
      return changed ? next : current;
    });
  }, [filtered]);

  const combinedHistory = useMemo<CombinedHistoryEntry[]>(() => {
    if (!isOverviewMode && selectedAccount) {
      return selectedAccount.history.map(entry => ({
        ...entry,
        accountId: selectedAccount.accountId,
        accountDisplayName: selectedAccount.displayName,
      }));
    }
    const entries: CombinedHistoryEntry[] = [];
    for (const acc of accounts) {
      for (const entry of acc.history) {
        entries.push({
          ...entry,
          accountId: acc.accountId,
          accountDisplayName: acc.displayName,
        });
      }
    }
    entries.sort((a, b) => {
      const ta = Date.parse(a.at);
      const tb = Date.parse(b.at);
      return (Number.isFinite(tb) ? tb : 0) - (Number.isFinite(ta) ? ta : 0);
    });
    return entries;
  }, [isOverviewMode, selectedAccount, accounts]);

  // 操作处理器
  const changeDraft = (patch: Partial<AccountConfigDraft>) => {
    if (draft) {
      setDraft({ ...draft, ...patch });
      setDirty(true);
    }
  };

  const openConfig = (acc: IcloudAccountState) => {
    if (configAccountId !== acc.accountId || !dirty || !draft) {
      setConfigAccountId(acc.accountId);
      setDraft(accountConfigToDraft(acc.config));
      setDirty(false);
      setSiteTouched(false);
    }
    setConfigOpen(true);
  };

  const closeConfig = () => {
    if (mutating) return;
    setConfigOpen(false);
    setDirty(false);
    setSiteTouched(false);
    setConfigAccountId(null);
    setDraft(null);
  };

  const openGlobalConfig = () => {
    if (!globalDirty) {
      setGlobalDraft(globalConfigToDraft(globalConfig));
    }
    setGlobalConfigOpen(true);
  };

  const closeGlobalConfig = () => {
    if (mutating) return;
    setGlobalConfigOpen(false);
    setGlobalDirty(false);
    setApplyAllConfirmOpen(false);
  };

  const changeGlobalDraft = (patch: Partial<GlobalConfigDraft>) => {
    setGlobalDraft(current => ({ ...current, ...patch }));
    setGlobalDirty(true);
  };

  const parsedGlobalBatch = parseOptionalIntInRange(globalDraft.batchSizeText, 1, 5);
  const parsedGlobalInterval = parseOptionalIntInRange(globalDraft.intervalText, 1, 1440);
  const parsedGlobalMaxEmails = parseOptionalIntInRange(
    globalDraft.maxEmailCountText,
    1,
    MAX_ICLOUD_EMAIL_CAP
  );
  const globalValidationError =
    globalDraft.mode === "batch" &&
    (!parsedGlobalBatch.valid || parsedGlobalBatch.value == null)
      ? "每轮申请数量需为 1 到 5 的整数"
      : !parsedGlobalInterval.valid || parsedGlobalInterval.value == null
      ? "申请间隔需为 1 到 1440 的整数（分钟）"
      : !parsedGlobalMaxEmails.valid
      ? `单账号邮箱上限需为 1 到 ${MAX_ICLOUD_EMAIL_CAP} 的整数，留空表示不限制`
      : "";

  const buildValidatedGlobalConfig = (): IcloudGlobalConfig | null => {
    if (globalValidationError || parsedGlobalInterval.value == null) return null;
    const batchSize =
      globalDraft.mode === "batch"
        ? parsedGlobalBatch.value ?? globalConfig.batchSize ?? 5
        : parsedGlobalBatch.valid && parsedGlobalBatch.value != null
        ? parsedGlobalBatch.value
        : globalConfig.batchSize || 5;
    return {
      mode: globalDraft.mode,
      batchSize,
      intervalMinutes: parsedGlobalInterval.value,
      maxEmailCount: parsedGlobalMaxEmails.value,
    };
  };

  const saveGlobalConfig = async (applyToAllAccounts: boolean) => {
    const validated = buildValidatedGlobalConfig();
    if (!validated || mutating || disabled) return;
    setMutating(true);
    try {
      await saveIcloudGlobalConfig(validated, { applyToAllAccounts });
      setGlobalDirty(false);
      setApplyAllConfirmOpen(false);
      setGlobalConfigOpen(false);
      notify.success(
        applyToAllAccounts ? "全局配置已保存并应用到全部账号" : "全局申请配置已保存"
      );
    } catch (error) {
      if (applyToAllAccounts) setApplyAllConfirmOpen(false);
      notify.error("保存全局配置失败", error);
    } finally {
      setMutating(false);
    }
  };

  const perform = async (accountId: string, action: keyof typeof ACTION) => {
    if (inFlightAccountsRef.current.has(accountId)) return;
    if (action === "runNow" && dirty && configAccountId === accountId) {
      notify.error("请先保存或取消申请设置，再立即执行一轮");
      return;
    }
    inFlightAccountsRef.current.add(accountId);
    setAccountActions(current => ({ ...current, [accountId]: action }));
    try {
      await runOperation(`icloud.${action}`, { accountId });
      const latestAccounts = useKeeperStore.getState().icloud?.accounts ?? [];
      const accountName = latestAccounts.find(acc => acc.accountId === accountId)?.displayName;
      notify.success(`${ACTION[action]}完成`, latestAccounts.length > 1 ? accountName : undefined);
    } catch (error) {
      notify.error(`${ACTION[action]}失败`, error);
    } finally {
      await refresh();
      inFlightAccountsRef.current.delete(accountId);
      setAccountActions(current => {
        const next = { ...current };
        delete next[accountId];
        return next;
      });
    }
  };

  const parsedDraftBatch = draft
    ? parseOptionalIntInRange(draft.batchSizeText, 1, 5)
    : { value: null, valid: true };
  const parsedDraftInterval = draft
    ? parseOptionalIntInRange(draft.intervalText, 1, 1440)
    : { value: null, valid: true };
  const parsedDraftMaxEmails = draft
    ? parseOptionalIntInRange(draft.maxEmailCountText, 0, MAX_ICLOUD_EMAIL_CAP)
    : { value: null, valid: true };
  const effectiveDraftMode: IcloudApplyMode = draft
    ? draft.mode ??
      (configAccount?.config.overrides
        ? globalConfig.mode
        : configAccount?.config.mode ?? "single")
    : globalConfig.mode;
  const effectiveDraftBatchSize = parsedDraftBatch.value ?? globalConfig.batchSize;
  const effectiveDraftInterval = parsedDraftInterval.value ?? globalConfig.intervalMinutes;
  const effectiveDraftMaxEmails =
    parsedDraftMaxEmails.value === null
      ? globalConfig.maxEmailCount
      : parsedDraftMaxEmails.value === 0
      ? null
      : parsedDraftMaxEmails.value;
  const draftHasAnyOverride = Boolean(
    draft &&
      (draft.mode !== null ||
        draft.batchSizeText.trim() !== "" ||
        draft.intervalText.trim() !== "" ||
        draft.maxEmailCountText.trim() !== "")
  );
  const draftValidationError = !draft
    ? ""
    : effectiveDraftMode === "batch" && !parsedDraftBatch.valid
    ? "每轮申请数量需为 1 到 5 的整数，或留空沿用全局"
    : !parsedDraftInterval.valid
    ? "申请间隔需为 1 到 1440 的整数（分钟），或留空沿用全局"
    : !parsedDraftMaxEmails.valid
    ? `单账号邮箱上限需为 0 到 ${MAX_ICLOUD_EMAIL_CAP} 的整数（0 表示单独不限制，留空沿用全局）`
    : "";

  const saveConfig = async (event: React.FormEvent) => {
    event.preventDefault();
    if (
      !draft ||
      !configAccount ||
      mutating ||
      disabled ||
      invalidNewBinding ||
      draftValidationError
    ) {
      return;
    }
    setMutating(true);
    try {
      const prevOverrides = configAccount.config.overrides;
      const hadModeOverride = prevOverrides
        ? prevOverrides.mode != null
        : configAccount.config.mode != null;
      const hadBatchOverride = prevOverrides
        ? prevOverrides.batchSize != null
        : configAccount.config.batchSize != null;
      const hadIntervalOverride = prevOverrides
        ? prevOverrides.intervalMinutes != null
        : true;
      const hadMaxOverride = prevOverrides
        ? prevOverrides.maxEmailCount != null
        : configAccount.config.maxEmailCount != null;

      const payload: IcloudConfigSavePayload = {
        enabled: draft.enabled,
        label: draft.label,
        note: draft.note,
        networkMode: draft.networkMode,
      };
      if (draft.mode !== null) payload.mode = draft.mode;
      else if (hadModeOverride) payload.mode = null;

      if (parsedDraftBatch.valid) {
        if (parsedDraftBatch.value !== null) payload.batchSize = parsedDraftBatch.value;
        else if (hadBatchOverride) payload.batchSize = null;
      }

      if (parsedDraftInterval.value !== null) payload.intervalMinutes = parsedDraftInterval.value;
      else if (hadIntervalOverride) payload.intervalMinutes = null;

      if (parsedDraftMaxEmails.value !== null) payload.maxEmailCount = parsedDraftMaxEmails.value;
      else if (hadMaxOverride) payload.maxEmailCount = null;

      if (siteTouched && draft.site) payload.site = draft.site;
      // 省略 proxyId 只保留原绑定，显式 null 才解绑。
      if (proxyChanged) payload.proxyId = draft.proxyId;

      await saveIcloudConfig(configAccount.accountId, payload);
      setDirty(false);
      setSiteTouched(false);
      setConfigOpen(false);
      setConfigAccountId(null);
      setDraft(null);
      notify.success("申请设置已保存");
    } catch (error) {
      notify.error("保存设置失败", error);
    } finally {
      setMutating(false);
    }
  };

  const stopAccount = async (accountId: string) => {
    try {
      const value = await stopIcloudAccount(accountId);
      if (configAccountId === accountId) {
        const nextAcc = value?.accounts?.find(acc => acc.accountId === accountId);
        if (nextAcc) setDraft(accountConfigToDraft(nextAcc.config));
        setDirty(false);
        setSiteTouched(false);
      }
    } catch (error) {
      notify.error("停止自动申请失败", error);
    }
  };

  const openAddAccount = () => {
    setAddName("");
    setAddSite("cn");
    setAddProxyId(null);
    setAddOpen(true);
  };

  const handleAddAccount = async (event: React.FormEvent) => {
    event.preventDefault();
    const trimmed = addName.trim();
    if (!trimmed || mutating || disabled || nodeUnavailable(addProxyId)) return;
    setMutating(true);
    try {
      const created = await addIcloudAccount(
        trimmed,
        addSite === "cn" ? undefined : addSite,
        addProxyId ?? undefined
      );
      setAddOpen(false);
      if (created?.accountId) {
        setActiveTab(created.accountId);
      }
      notify.success("已添加 iCloud 账号", created?.displayName ?? trimmed);
    } catch (error) {
      notify.error("添加 iCloud 账号失败", error);
    } finally {
      setMutating(false);
    }
  };

  const handleRenameAccount = async (event: React.FormEvent) => {
    event.preventDefault();
    if (!renameTarget || !renameAccount || mutating || disabled) return;
    const trimmed = renameTarget.draftName.trim();
    if (!trimmed || trimmed === renameAccount.displayName) return;
    setMutating(true);
    try {
      await renameIcloudAccount(renameTarget.accountId, trimmed);
      setRenameTarget(null);
      notify.success("已重命名 iCloud 账号", trimmed);
    } catch (error) {
      notify.error("重命名 iCloud 账号失败", error);
    } finally {
      setMutating(false);
    }
  };

  const removeAccountBlocked =
    !removeAccount ||
    isAccountBusy(removeAccount) ||
    removeAccount.browserOpen ||
    isDeletingBackground;

  const handleRemoveAccount = async () => {
    if (!removeTarget || !removeAccount || removeAccountBlocked || mutating || disabled) return;
    setMutating(true);
    try {
      const removedId = removeAccount.accountId;
      const removedName = removeAccount.displayName;
      await removeIcloudAccount(removedId, removeTarget.purgeProfile);
      if (activeTab === removedId) setActiveTab("all");
      if (accountFilter === removedId) setAccountFilter("all");
      if (edit?.accountId === removedId) setEdit(null);
      setRemoveTarget(null);
      notify.success("已移除 iCloud 账号", removedName);
    } catch (error) {
      notify.error("移除 iCloud 账号失败", error);
    } finally {
      setMutating(false);
    }
  };

  const updateLocalItems = async (
    targets: readonly { accountId: string; id: string }[],
    patch: { usage?: IcloudEmail["usage"]; localNote?: string }
  ) => {
    if (!targets.length) return;
    const seen = new Set<string>();
    const items: { accountId: string; id: string }[] = [];
    for (const target of targets) {
      const key = emailRowKey(target.accountId, target.id);
      if (!seen.has(key)) {
        seen.add(key);
        items.push({ accountId: target.accountId, id: target.id });
      }
    }
    if (!items.length) return;
    await updateIcloudLocal({
      items: items as [
        { accountId: string; id: string },
        ...{ accountId: string; id: string }[],
      ],
      ...patch,
    });
  };

  const copyRows = async (keys: Set<string>, markUsed = false) => {
    if (mutating) return;
    const matched = filtered.filter(row => keys.has(row.rowKey));
    const text = selectedEmailText(filtered, keys);
    if (!text) return;
    setMutating(true);
    let copied = false;
    try {
      await navigator.clipboard.writeText(text);
      copied = true;
      if (markUsed) {
        await updateLocalItems(
          matched.map(row => ({ accountId: row.accountId, id: row.id })),
          { usage: "used" }
        );
      }
      notify.success(markUsed ? "已复制并标记为已使用" : "已复制，每行一个邮箱");
    } catch (error) {
      notify.error(
        copied ? "邮箱已复制，但标记失败，请重试标记" : "复制失败，使用状态未改变",
        error
      );
    } finally {
      setMutating(false);
    }
  };

  const markSelected = async (value: IcloudEmail["usage"]) => {
    if (!selectedRows.length || mutating) return;
    setMutating(true);
    try {
      await updateLocalItems(
        selectedRows.map(row => ({ accountId: row.accountId, id: row.id })),
        { usage: value }
      );
      notify.success(`已标记为${USAGE[value]}`);
    } catch (error) {
      notify.error("更新使用状态失败", error);
    } finally {
      setMutating(false);
    }
  };

  const openDelete = (text: string) => {
    setDeleteDialog(current => ({
      open: true,
      initialText: text,
      nonce: current.nonce + 1,
    }));
  };

  const handleDeleteSubmitted = (submittedSet: ReadonlySet<string>) => {
    const latestAccounts = useKeeperStore.getState().icloud?.accounts ?? accounts;
    const emailByKey = new Map<string, string>();
    for (const acc of latestAccounts) {
      for (const item of acc.emails) {
        emailByKey.set(emailRowKey(acc.accountId, item.id), item.email.toLowerCase());
      }
    }
    setSelected(
      current =>
        new Set(
          [...current].filter(key => {
            const email = emailByKey.get(key);
            return email !== undefined && !submittedSet.has(email);
          })
        )
    );
    setDeleteDialog(current => ({ ...current, open: false }));
  };

  const handleCancelDelete = async () => {
    if (!connection.connected || stoppingDelete) return;
    setStoppingDelete(true);
    try {
      await cancelIcloudDelete();
      notify.info("已请求停止批量删除", "将在当前邮箱处理完成后停止");
    } catch (error) {
      notify.error("停止批量删除失败", error);
    } finally {
      setStoppingDelete(false);
    }
  };

  const toggleRow = (rowKey: string, checked: boolean) =>
    setSelected(current => {
      const next = new Set(current);
      if (checked) next.add(rowKey);
      else next.delete(rowKey);
      return next;
    });

  // 派生状态
  const selectedEffectiveStatus = selectedAccount
    ? effectiveAccountStatus(selectedAccount)
    : null;
  const selectedActiveAction = selectedAccount
    ? getAccountAction(selectedAccount.accountId)
    : null;
  const selectedBusy = selectedAccount ? isAccountBusy(selectedAccount) : false;
  const selectedRunning = selectedAccount ? isAccountRunning(selectedAccount) : false;
  const selectedNeedsLogin = selectedAccount ? isAccountNeedsLogin(selectedAccount) : false;
  const selectedIndicator =
    selectedAccount && selectedEffectiveStatus
      ? statusIndicator(selectedEffectiveStatus, selectedRunning)
      : null;
  const selectedRoundRunning =
    selectedActiveAction === "runNow" ||
    (!selectedActiveAction && selectedEffectiveStatus === "running");
  const selectedBatchProgress =
    selectedAccount && selectedRoundRunning
      ? parseBatchProgress(selectedAccount.lastMessage, selectedAccount.config)
      : null;
  const selectedCanRemove = Boolean(
    selectedAccount &&
      !disabled &&
      !selectedBusy &&
      !selectedAccount.browserOpen &&
      !isDeletingBackground &&
      !mutating
  );

  const tabOrder = useMemo(
    () => ["all", ...accounts.map(acc => acc.accountId)],
    [accounts]
  );

  const handleTabKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    const currentId = isOverviewMode ? "all" : selectedAccount?.accountId ?? "all";
    const currentIndex = tabOrder.indexOf(currentId);
    if (currentIndex < 0) return;
    let nextIndex: number | null = null;
    if (event.key === "ArrowRight") nextIndex = (currentIndex + 1) % tabOrder.length;
    else if (event.key === "ArrowLeft")
      nextIndex = (currentIndex - 1 + tabOrder.length) % tabOrder.length;
    else if (event.key === "Home") nextIndex = 0;
    else if (event.key === "End") nextIndex = tabOrder.length - 1;
    if (nextIndex !== null) {
      event.preventDefault();
      setActiveTab(tabOrder[nextIndex]!);
      const tabs = event.currentTarget.querySelectorAll<HTMLButtonElement>('[role="tab"]');
      tabs[nextIndex]?.focus();
    }
  };

  const canBatchDelete =
    !disabled &&
    !isDeletingBackground &&
    (isOverviewMode
      ? accounts.some(acc => acc.bound && !isAccountBusy(acc))
      : Boolean(selectedAccount && selectedAccount.bound && !selectedBusy));

  const anySelectedRowAccountBusy = selectedRows.some(row => {
    const owner = accountById.get(row.accountId);
    return owner ? isAccountBusy(owner) : false;
  });

  const deleteRunningHeadline = cancellingDelete
    ? "正在停止后台批量删除，等待当前邮箱处理完成…"
    : coolingDelete
    ? "已触发 Apple 频率限流，冷却结束后将自动继续删除剩余邮箱…"
    : activeDeleteOp?.stage === "syncing" || activeDeleteOp?.state === "queued"
    ? "正在同步云端列表并准备后台批量删除…"
    : "正在后台批量删除 iCloud 邮箱…";

  const selectedAccountCapReached = selectedAccount
    ? isAccountCapReached(selectedAccount)
    : false;
  const selectedCloudCount = selectedAccount ? countCloudEmails(selectedAccount.emails) : 0;
  const selectedMaxEmailCount = selectedAccount?.config.maxEmailCount ?? null;
  const selectedHasOverrides = selectedAccount
    ? hasAccountStrategyOverrides(selectedAccount.config)
    : false;
  const customOverrideAccountCount = useMemo(
    () => accounts.filter(acc => hasAccountStrategyOverrides(acc.config)).length,
    [accounts]
  );

  const selectedRunningHeadline = selectedActiveAction
    ? ACTION_RUNNING_TEXT[selectedActiveAction]
    : selectedAccount?.status === "running"
    ? `正在执行自动申请（${strategySummary(selectedAccount.config)}）…`
    : "正在后台处理 iCloud 任务…";

  const tableHeaders = isOverviewMode
    ? [
        "选择",
        "邮箱",
        "来源账户",
        "iCloud 标签",
        "iCloud 备注",
        "本地备注",
        "使用状态",
        "云端状态",
        "创建时间",
        "操作",
      ]
    : [
        "选择",
        "邮箱",
        "iCloud 标签",
        "iCloud 备注",
        "本地备注",
        "使用状态",
        "云端状态",
        "创建时间",
        "操作",
      ];

  return (
    <Page>
      <PageHeader
        title="iCloud 隐私邮箱"
        description={
          isOverviewMode
            ? "多账号独立 Chrome Profile 隔离登录与自动申请，支持全局策略配置、单账号邮箱上限与跨账号批量删除。"
            : `当前查看账号：${selectedAccount?.displayName ?? ""} · 独立 Chrome Profile 与自动申请策略。`
        }
        actions={
          <>
            <Button
              size="sm"
              variant="outline"
              disabled={!connection.connected}
              onClick={() => void refresh()}
            >
              <RefreshCw className="size-3.5" />
              刷新状态
            </Button>
            <Button
              size="sm"
              variant="outline"
              disabled={!connection.connected}
              onClick={openGlobalConfig}
            >
              <Settings2 className="size-3.5" />
              全局配置
            </Button>
            <Button
              size="sm"
              disabled={disabled || mutating}
              onClick={openAddAccount}
            >
              <Plus className="size-3.5" />
              添加账号
            </Button>
          </>
        }
      />

      <PageBody className="space-y-4 pb-10">
        {loadError && (
          <div
            role="alert"
            className="flex items-center justify-between rounded-panel border border-danger bg-danger-soft px-3.5 py-2 text-xs text-danger"
          >
            <span>状态读取失败，当前数据可能过期。</span>
            <Button
              size="sm"
              variant="ghost"
              className="h-7 px-2 text-xs"
              onClick={() => void refresh()}
            >
              重试读取
            </Button>
          </div>
        )}

        {!overview && !loadError && (
          <p className="flex items-center gap-2 text-xs text-muted">
            <Loader2 className="size-4 animate-spin" />
            正在读取 iCloud 配置…
          </p>
        )}

        {/* 多账号切换栏（专注视图切换，右侧附带全局策略只读摘要） */}
        {overview && (
          <div className="flex flex-wrap items-center justify-between gap-2 rounded-panel border border-subtle bg-panel px-2.5 py-2">
            <div
              role="tablist"
              aria-label="iCloud 账号切换栏"
              onKeyDown={handleTabKeyDown}
              className="flex flex-wrap items-center gap-1.5"
            >
              <button
                type="button"
                role="tab"
                tabIndex={isOverviewMode ? 0 : -1}
                aria-selected={isOverviewMode}
                onClick={() => setActiveTab("all")}
                className={cn(
                  "inline-flex items-center gap-1.5 rounded-control border px-3 py-1.5 text-xs transition-colors cursor-pointer",
                  isOverviewMode
                    ? "border-accent/40 bg-accent-soft/60 font-medium text-primary shadow-panel"
                    : "border-transparent bg-sunken/70 text-secondary hover:border-subtle hover:text-primary"
                )}
              >
                <Layers className="size-3.5 text-accent" />
                <span>全部账号 ({accounts.length})</span>
              </button>

              {accounts.map(acc => {
                const isSelected = !isOverviewMode && selectedAccount?.accountId === acc.accountId;
                const deletingAcc = isAccountDeletingNow(acc);
                const coolingAcc = isAccountCoolingInDelete(acc);
                const accRunning = isAccountRunning(acc);
                const accEffectiveStatus = effectiveAccountStatus(acc);
                const accIndicator = statusIndicator(accEffectiveStatus, accRunning);
                const tag = accountTabTag(
                  acc,
                  accEffectiveStatus,
                  accRunning,
                  deletingAcc,
                  coolingAcc
                );

                return (
                  <button
                    key={acc.accountId}
                    type="button"
                    role="tab"
                    tabIndex={isSelected ? 0 : -1}
                    aria-selected={isSelected}
                    onClick={() => setActiveTab(acc.accountId)}
                    className={cn(
                      "inline-flex items-center gap-1.5 rounded-control border px-3 py-1.5 text-xs transition-colors cursor-pointer",
                      isSelected
                        ? "border-accent/40 bg-accent-soft/60 font-medium text-primary shadow-panel"
                        : "border-transparent bg-sunken/70 text-secondary hover:border-subtle hover:text-primary"
                    )}
                  >
                    {accRunning ? (
                      <Loader2 className="size-3 animate-spin text-info" />
                    ) : (
                      <StatusDot status={accIndicator.dot} />
                    )}
                    <span className="max-w-36 truncate">{acc.displayName}</span>
                    {tag && (
                      <Badge
                        variant={tag.variant}
                        className="px-1.5 py-0 text-2xs font-normal leading-4"
                      >
                        {tag.label}
                      </Badge>
                    )}
                  </button>
                );
              })}
            </div>

            <button
              type="button"
              aria-label="查看或修改全局申请配置"
              disabled={!connection.connected}
              onClick={openGlobalConfig}
              className="inline-flex items-center gap-1.5 rounded-chip border border-subtle bg-sunken/80 px-2.5 py-1 text-2xs text-secondary transition-colors hover:border-line hover:text-primary disabled:cursor-not-allowed disabled:opacity-50 cursor-pointer tabular"
              title="点击修改全局申请配置（所有未单独设置的账号均沿用此策略）"
            >
              <Settings2 className="size-3 text-muted" />
              <span>全局默认：{globalStrategySummary(globalConfig)}</span>
            </button>
          </div>
        )}

        {/* 全局跨账号后台批量删除进度条（总览与分账号视图均可见） */}
        {isDeletingBackground && (
          <div
            className={cn(
              "overflow-hidden rounded-panel border shadow-panel",
              coolingDelete
                ? "border-warn bg-warn-soft"
                : "border-info bg-info-soft"
            )}
          >
            <div
              className={cn(
                "h-1 w-full overflow-hidden",
                coolingDelete ? "bg-warn-soft" : "bg-info-soft"
              )}
            >
              <div
                className={cn(
                  "h-full w-full",
                  coolingDelete ? "bg-warn/70" : "animate-pulse bg-info"
                )}
              />
            </div>
            <div className="space-y-2 px-4 py-3 text-xs">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div
                  className={cn(
                    "flex flex-wrap items-center gap-2 font-medium",
                    coolingDelete ? "text-warn" : "text-info"
                  )}
                >
                  <Badge
                    variant={coolingDelete ? "warn" : "info"}
                    className="gap-1.5 px-2.5 py-0.5 font-medium"
                  >
                    {coolingDelete ? (
                      <Clock className="size-3" />
                    ) : (
                      <Loader2 className="size-3 animate-spin" />
                    )}
                    {cancellingDelete
                      ? "正在停止删除"
                      : coolingDelete
                      ? "冷却等待续删"
                      : "正在后台删除"}
                  </Badge>
                  {coolingDelete ? (
                    <Clock className="size-4 shrink-0" />
                  ) : (
                    <Activity className="size-4 shrink-0 animate-pulse" />
                  )}
                  <span>{deleteRunningHeadline}</span>
                  {coolingDelete ? (
                    <>
                      {earliestDeleteRetryAt && (
                        <Badge variant="warn" className="font-normal tabular">
                          预计 {time(earliestDeleteRetryAt)} 自动继续
                        </Badge>
                      )}
                      {coolingActiveAccounts.length > 1 ? (
                        <>
                          <Badge variant="neutral" className="font-normal">
                            冷却等待 {coolingActiveAccounts.length} 个账号
                          </Badge>
                          <span className="font-normal text-secondary">
                            {coolingActiveAccounts.map(a => a.displayName).join("、")}
                          </span>
                        </>
                      ) : (
                        (coolingActiveAccounts[0]?.displayName ??
                          deleteProgress?.currentAccountName) && (
                          <Badge variant="neutral" className="font-normal">
                            账号：
                            {coolingActiveAccounts[0]?.displayName ??
                              deleteProgress?.currentAccountName}
                          </Badge>
                        )
                      )}
                    </>
                  ) : deleteProgress && coolingActiveAccounts.length > 0 && runningActiveAccounts.length > 0 ? (
                    <>
                      <Badge variant="accent" className="font-normal">
                        删除中 {runningActiveAccounts.length} 个
                      </Badge>
                      <Badge variant="warn" className="font-normal">
                        冷却等待 {coolingActiveAccounts.length} 个
                      </Badge>
                      {earliestDeleteRetryAt && (
                        <span className="font-normal text-secondary tabular">
                          最早 {time(earliestDeleteRetryAt)} 续删
                        </span>
                      )}
                    </>
                  ) : deleteProgress && deleteProgress.activeAccounts.length > 1 ? (
                    <>
                      <Badge variant="accent" className="font-normal">
                        并行 {deleteProgress.activeAccounts.length} 个账号
                      </Badge>
                      <span className="font-normal text-secondary">
                        {deleteProgress.activeAccounts.map(a => a.displayName).join("、")}
                      </span>
                    </>
                  ) : (
                    <>
                      {deleteProgress?.currentAccountName && (
                        <Badge variant="neutral" className="font-normal">
                          账号：{deleteProgress.currentAccountName}
                        </Badge>
                      )}
                      {deleteProgress?.currentEmail && (
                        <span className="font-mono font-normal text-secondary">
                          当前：{deleteProgress.currentEmail}
                        </span>
                      )}
                    </>
                  )}
                </div>
                <div className="flex flex-wrap items-center gap-2">
                  {deleteProgress && (
                    <>
                      <Badge variant={coolingDelete ? "warn" : "info"} className="tabular">
                        删除进度 {deleteAttempted} / {deleteProgress.total}（
                        {deletePercent ?? 0}%）
                      </Badge>
                      <Badge variant="neutral" className="tabular font-normal">
                        已删 {deleteProgress.count} · 跳过 {deleteProgress.skipped}
                        {deleteProgress.failed > 0 ? ` · 失败 ${deleteProgress.failed}` : ""}
                      </Badge>
                    </>
                  )}
                  <Button
                    type="button"
                    size="sm"
                    variant="danger"
                    className="h-7 px-2.5 text-xs"
                    disabled={!connection.connected || cancellingDelete || stoppingDelete}
                    onClick={() => void handleCancelDelete()}
                  >
                    {stoppingDelete || cancellingDelete ? (
                      <Loader2 className="size-3 animate-spin" />
                    ) : (
                      <Square className="size-3" />
                    )}
                    {cancellingDelete || stoppingDelete ? "正在停止…" : "停止批量删除"}
                  </Button>
                </div>
              </div>
              <Progress aria-label="批量删除进度" value={deletePercent ?? 0} className="h-1.5" />
              <div className="flex flex-wrap items-center justify-between gap-2 text-2xs text-secondary">
                <span>{activeDeleteOp?.message || "正在跨账号同步并删除目标邮箱…"}</span>
                <span className="text-muted">
                  {coolingDelete
                    ? "冷却期间已自动关闭无头浏览器释放资源，可自由切换页面或随时停止"
                    : "可自由切换页面或复制其他邮箱，完成后自动通知"}
                </span>
              </div>
            </div>
          </div>
        )}

        {/* 未完成批量删除恢复提示条 */}
        {showDeleteRecovery && latestDeleteOp && latestDeleteProgress && (
          <div
            role="region"
            aria-label="未完成的批量删除"
            className={cn(
              "flex flex-wrap items-center justify-between gap-3 rounded-panel border px-4 py-2.5 text-xs",
              latestDeleteOp.state === "cancelled"
                ? "border-warn bg-warn-soft text-warn"
                : "border-danger bg-danger-soft text-danger"
            )}
          >
            <div className="space-y-0.5">
              <p className="font-medium">
                {latestDeleteOp.state === "cancelled"
                  ? `批量删除已停止：已删除 ${latestDeleteProgress.count} 个，跳过 ${latestDeleteProgress.skipped} 个，剩余 ${latestDeleteProgress.remainingEmails.length} 个未处理。`
                  : `批量删除未全部完成：已删除 ${latestDeleteProgress.count} 个，跳过 ${latestDeleteProgress.skipped} 个，剩余 ${latestDeleteProgress.remainingEmails.length} 个未处理。`}
              </p>
              <p className="text-secondary">
                {pendingOrUncertainAccounts.length > 0
                  ? `${
                      latestDeleteOp.error?.message ? `${latestDeleteOp.error.message}；` : ""
                    }账号「${pendingOrUncertainAccounts.map(a => a.displayName).join("、")}」状态待核对，直接点击继续删除将自动先同步核对；也可单独手动同步。`
                  : latestDeleteOp.error?.message ||
                    latestDeleteOp.message ||
                    "请检查处理记录后再继续。"}
              </p>
            </div>
            <div className="flex flex-wrap items-center gap-2">
              {pendingOrUncertainAccounts.map(acc => (
                <Button
                  key={acc.accountId}
                  size="sm"
                  variant="outline"
                  className="h-7 text-xs"
                  disabled={disabled || isAccountBusy(acc)}
                  onClick={() => void perform(acc.accountId, "sync")}
                >
                  <RefreshCw
                    className={cn(
                      "size-3.5",
                      getAccountAction(acc.accountId) === "sync" && "animate-spin"
                    )}
                  />
                  同步 {acc.displayName}
                </Button>
              ))}
              <Button
                size="sm"
                variant="outline"
                className="h-7 text-xs"
                disabled={disabled || isDeletingBackground}
                onClick={() => openDelete(latestDeleteProgress.remainingEmails.join("\n"))}
              >
                继续删除剩余 {latestDeleteProgress.remainingEmails.length} 个
              </Button>
              <Button
                size="icon-sm"
                variant="ghost"
                className="h-7 w-7"
                aria-label="关闭未完成删除提示"
                onClick={() => dismissIcloudDeleteNotice(latestDeleteOp.id)}
              >
                <X className="size-3.5" />
              </Button>
            </div>
          </div>
        )}

        {/* 空状态：尚未添加任何 iCloud 账号 */}
        {overview && accounts.length === 0 && !loadError && (
          <div className="flex flex-col items-center justify-center gap-3 rounded-panel border border-dashed border-subtle bg-panel px-6 py-10 text-center">
            <p className="text-sm font-medium text-primary">尚未添加 iCloud 账号</p>
            <p className="max-w-md text-xs text-muted">
              添加账号后系统会为其创建独立的 Chrome Profile，可分别登录不同 Apple ID 并独立配置自动申请策略。
            </p>
            <Button
              size="sm"
              disabled={disabled || mutating}
              onClick={openAddAccount}
            >
              <Plus className="size-3.5" />
              添加第一个 iCloud 账号
            </Button>
          </div>
        )}

        {/* 全部账号视图：精简账号状态卡片条 */}
        {overview && accounts.length > 0 && isOverviewMode && (
          <div
            className={cn(
              "grid grid-cols-1 gap-3",
              accounts.length > 1 && "lg:grid-cols-2"
            )}
          >
            {accounts.map(acc => {
              const accAction = getAccountAction(acc.accountId);
              const accBusy = isAccountBusy(acc);
              const accRunning = isAccountRunning(acc);
              const accEffectiveStatus = effectiveAccountStatus(acc);
              const accNeedsLogin = isAccountNeedsLogin(acc);
              const accIndicator = statusIndicator(accEffectiveStatus, accRunning);
              const accRoundRunning =
                accAction === "runNow" || (!accAction && accEffectiveStatus === "running");
              const accBatchProgress = accRoundRunning
                ? parseBatchProgress(acc.lastMessage, acc.config)
                : null;
              const accUnused = acc.emails.filter(e => e.usage === "unused").length;
              const accUnknown = acc.emails.filter(e => e.usage === "unknown").length;
              const accUsed = acc.emails.filter(e => e.usage === "used").length;
              const accCloudCount = countCloudEmails(acc.emails);
              const accMaxCap = acc.config.maxEmailCount ?? null;
              const accCapReached = isAccountCapReached(acc);
              const accHasOverrides = hasAccountStrategyOverrides(acc.config);
              const canRemove =
                !disabled && !accBusy && !acc.browserOpen && !isDeletingBackground && !mutating;

              return (
                <section
                  key={acc.accountId}
                  aria-label={acc.displayName}
                  className={cn(
                    "relative overflow-hidden rounded-panel border bg-panel transition-colors",
                    accRunning ? "border-info shadow-panel" : "border-subtle"
                  )}
                >
                  {accRunning && (
                    <div className="h-0.5 w-full overflow-hidden bg-info-soft">
                      <div className="h-full w-full animate-pulse bg-info" />
                    </div>
                  )}

                  <div className="space-y-2.5 p-3.5">
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-2 min-w-0">
                        <button
                          type="button"
                          onClick={() => setActiveTab(acc.accountId)}
                          className="truncate text-sm font-medium text-primary hover:text-accent cursor-pointer"
                          title={`进入 ${acc.displayName} 详情`}
                        >
                          {acc.displayName}
                        </button>
                        <Badge variant={accIndicator.badge} className="gap-1.5 px-2 py-0.5 font-medium">
                          {accRunning ? (
                            <Loader2 className="size-3 animate-spin" />
                          ) : (
                            <StatusDot status={accIndicator.dot} />
                          )}
                          {accRunning
                            ? isAccountDeletingNow(acc)
                              ? "正在删除"
                              : "处理中"
                            : STATUS[accEffectiveStatus]}
                        </Badge>
                        <Badge
                          variant={acc.config.enabled ? "accent" : "neutral"}
                          className="px-2 py-0.5 font-normal"
                        >
                          {acc.config.enabled ? "持续申请已开启" : "自动申请已关闭"}
                        </Badge>
                        {acc.config.overrides !== undefined && (
                          <Badge variant="neutral" className="px-2 py-0.5 font-normal text-muted">
                            {accHasOverrides ? "单独策略" : "沿用全局"}
                          </Badge>
                        )}
                        {resolveSite(acc.config.site) === "global" && (
                          <Badge variant="info" className="px-2 py-0.5 font-normal">
                            icloud.com
                          </Badge>
                        )}
                        {acc.browserOpen && (
                          <Badge variant="warn" className="gap-1 px-2 py-0.5 font-normal">
                            <StatusDot status="needs_login" />
                            浏览器已打开
                          </Badge>
                        )}
                      </div>
                      <span
                        className={cn(
                          "text-2xs tabular",
                          accCapReached ? "font-medium text-ok" : "text-muted"
                        )}
                        title={
                          accMaxCap != null
                            ? `云端现存 ${accCloudCount} 个 / 上限 ${accMaxCap} 个（本地共 ${acc.emails.length} 条）`
                            : undefined
                        }
                      >
                        {accMaxCap != null
                          ? `云端 ${accCloudCount} / ${accMaxCap}`
                          : `邮箱 ${acc.emails.length} 个`}
                      </span>
                    </div>

                    <div className="flex flex-wrap items-center gap-x-4 gap-y-1 rounded-control border border-subtle bg-sunken/60 px-2.5 py-2 text-xs text-secondary tabular">
                      <span className="min-w-0 break-all">
                        {strategySummary(acc.config)} · {networkLabel(acc.config)} ·{" "}
                        {SITE_DOMAIN[resolveSite(acc.config.site)]}
                      </span>
                      <span>{scheduleSummaryText(acc)}</span>
                      {acc.cooldownUntil && (
                        <span className="text-warn">冷却至：{time(acc.cooldownUntil)}</span>
                      )}
                      <span>最近同步：{time(acc.lastSyncAt)}</span>
                      <span className="text-muted">
                        库存：<span className="font-medium text-ok">未使用 {accUnused}</span> · 待确认{" "}
                        {accUnknown} · 已使用 {accUsed}
                      </span>
                    </div>

                    {accBatchProgress && (
                      <div className="space-y-1">
                        <div className="flex items-center justify-between text-2xs text-info tabular">
                          <span>本轮申请进度</span>
                          <span>
                            {accBatchProgress.current} / {accBatchProgress.total}
                          </span>
                        </div>
                        <Progress value={accBatchProgress.percent} className="h-1.5" />
                      </div>
                    )}

                    <p
                      role="status"
                      className={cn(
                        "truncate text-xs",
                        accRunning ? "font-medium text-info" : "text-muted"
                      )}
                      title={acc.lastMessage}
                    >
                      {acc.lastMessage || "尚未同步，请点击「打开登录」完成 Apple ID 登录后同步列表。"}
                    </p>

                    {acc.config.enabled && accNeedsLogin && (
                      <div
                        role="alert"
                        className="rounded-control border border-warn bg-warn-soft px-2.5 py-1.5 text-xs text-warn"
                      >
                        自动申请已开启，但 iCloud 尚未登录或登录已失效。请点击“打开登录”完成登录并同步列表。
                      </div>
                    )}

                    {acc.pendingEmail && (
                      <div className="flex flex-wrap items-center justify-between gap-2 rounded-control border border-warn bg-warn-soft px-2.5 py-1.5 text-xs text-warn">
                        <span className="truncate">
                          待核对地址：<strong className="font-mono">{acc.pendingEmail}</strong>
                        </span>
                        <div className="flex items-center gap-1.5">
                          <Button
                            size="sm"
                            variant="outline"
                            className="h-6 px-2 text-2xs"
                            disabled={disabled || accBusy}
                            onClick={() => void perform(acc.accountId, "sync")}
                          >
                            同步列表核对
                          </Button>
                          <Button
                            size="sm"
                            variant="outline"
                            className="h-6 px-2 text-2xs"
                            disabled={disabled || accBusy}
                            onClick={() => setAcknowledgeAccountId(acc.accountId)}
                          >
                            我已在 iCloud 核对结果
                          </Button>
                        </div>
                      </div>
                    )}

                    {acc.config.enabled &&
                      acc.status === "paused" &&
                      !accNeedsLogin &&
                      !acc.pendingEmail && (
                        <div
                          role="alert"
                          className="flex flex-wrap items-center justify-between gap-2 rounded-control border border-warn bg-warn-soft px-2.5 py-1.5 text-xs text-warn"
                        >
                          <span>自动申请已因页面或列表格式异常暂停，请检查后同步恢复。</span>
                          <Button
                            size="sm"
                            variant="outline"
                            className="h-6 px-2 text-2xs"
                            disabled={disabled || accBusy}
                            onClick={() => void perform(acc.accountId, "sync")}
                          >
                            同步列表
                          </Button>
                        </div>
                      )}

                    <div className="flex flex-wrap items-center gap-1.5 border-t border-subtle pt-2">
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="h-7 px-2 text-xs"
                        disabled={disabled || accBusy}
                        onClick={() => void perform(acc.accountId, "open")}
                      >
                        {accAction === "open" ? (
                          <Loader2 className="size-3 animate-spin" />
                        ) : (
                          <ExternalLink className="size-3" />
                        )}
                        打开登录
                      </Button>
                      {acc.browserOpen && (
                        <Button
                          type="button"
                          size="sm"
                          variant="outline"
                          className="h-7 px-2 text-xs"
                          disabled={!connection.connected || accBusy}
                          onClick={() => void perform(acc.accountId, "close")}
                        >
                          {accAction === "close" ? (
                            <Loader2 className="size-3 animate-spin" />
                          ) : (
                            <Square className="size-3" />
                          )}
                          关闭浏览器
                        </Button>
                      )}
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="h-7 px-2 text-xs"
                        disabled={disabled || accBusy}
                        onClick={() => void perform(acc.accountId, "sync")}
                      >
                        <RefreshCw
                          className={cn("size-3", accAction === "sync" && "animate-spin")}
                        />
                        同步
                      </Button>
                      <Button
                        type="button"
                        size="sm"
                        className="h-7 px-2.5 text-xs"
                        title={
                          accCapReached && accMaxCap != null
                            ? `已达到单账号邮箱上限（${accCloudCount} / ${accMaxCap}），删除部分邮箱或调高上限后可继续`
                            : "跳过本地冷却立即执行；成功申请后重新计时，零成功保留原冷却和下次自动申请时间"
                        }
                        disabled={
                          disabled || Boolean(accAction) || isDeletingBackground || accCapReached
                        }
                        onClick={() => void perform(acc.accountId, "runNow")}
                      >
                        {accRoundRunning ? (
                          <Loader2 className="size-3 animate-spin" />
                        ) : (
                          <Play className="size-3" />
                        )}
                        立即执行
                      </Button>
                      {acc.config.enabled && (
                        <Button
                          type="button"
                          size="sm"
                          variant={accRunning ? "danger" : "outline"}
                          className="h-7 px-2 text-xs"
                          disabled={!connection.connected}
                          onClick={() => void stopAccount(acc.accountId)}
                        >
                          <Square className="size-3" />
                          停止自动申请
                        </Button>
                      )}
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="h-7 px-2 text-xs"
                        onClick={() => openConfig(acc)}
                      >
                        <SlidersHorizontal className="size-3" />
                        设置
                      </Button>
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        className="h-7 px-2 text-xs"
                        disabled={disabled || mutating}
                        onClick={() =>
                          setRenameTarget({
                            accountId: acc.accountId,
                            draftName: acc.displayName,
                          })
                        }
                      >
                        <Pencil className="size-3" />
                        重命名
                      </Button>
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        className="ml-auto h-7 px-2 text-xs text-danger"
                        title={
                          canRemove
                            ? "移除此 iCloud 账号"
                            : "账号正在执行任务或浏览器仍打开，请先关闭浏览器并等待任务结束"
                        }
                        disabled={!canRemove}
                        onClick={() =>
                          setRemoveTarget({
                            accountId: acc.accountId,
                            purgeProfile: false,
                          })
                        }
                      >
                        <Trash2 className="size-3" />
                        移除
                      </Button>
                    </div>
                  </div>
                </section>
              );
            })}
          </div>
        )}

        {/* 单账号视图：单账号全部操作与状态收拢在同一面板内 */}
        {!isOverviewMode && selectedAccount && selectedIndicator && (
          <>
            <section
              aria-label={`账号详情：${selectedAccount.displayName}`}
              className={cn(
                "relative overflow-hidden rounded-panel border bg-panel transition-colors",
                selectedRunning ? "border-info shadow-panel" : "border-subtle"
              )}
            >
              {selectedRunning && (
                <div className="h-1 w-full overflow-hidden bg-info-soft">
                  <div className="h-full w-full animate-pulse bg-info" />
                </div>
              )}

              <div className="space-y-3 p-4">
                {/* 账号身份与生命周期管理 */}
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-2 text-xs">
                    <span className="text-sm font-semibold text-primary">
                      {selectedAccount.displayName}
                    </span>
                    <Badge
                      variant={selectedIndicator.badge}
                      className="gap-1.5 px-2.5 py-0.5 font-medium"
                    >
                      {selectedRunning ? (
                        <Loader2 className="size-3 animate-spin" />
                      ) : (
                        <StatusDot status={selectedIndicator.dot} />
                      )}
                      {selectedRunning
                        ? isAccountDeletingNow(selectedAccount)
                          ? "正在删除"
                          : "处理中"
                        : STATUS[selectedEffectiveStatus ?? selectedAccount.status]}
                    </Badge>
                    <Badge
                      variant={selectedAccount.config.enabled ? "accent" : "neutral"}
                      className="px-2 py-0.5 font-normal"
                    >
                      {selectedAccount.config.enabled ? "持续申请已开启" : "自动申请已关闭"}
                    </Badge>
                    {selectedAccount.config.overrides !== undefined && (
                      <Badge variant="neutral" className="px-2 py-0.5 font-normal text-muted">
                        {selectedHasOverrides ? "单独策略" : "沿用全局"}
                      </Badge>
                    )}
                    {resolveSite(selectedAccount.config.site) === "global" && (
                      <Badge variant="info" className="px-2 py-0.5 font-normal">
                        icloud.com
                      </Badge>
                    )}
                    {selectedAccount.browserOpen && (
                      <Badge variant="warn" className="gap-1.5 px-2 py-0.5 font-normal">
                        <StatusDot status="needs_login" />
                        专用浏览器已打开
                      </Badge>
                    )}
                  </div>

                  <div className="flex flex-wrap items-center gap-1">
                    <Button
                      type="button"
                      size="sm"
                      variant="ghost"
                      className="h-7 px-2 text-xs"
                      disabled={disabled || mutating}
                      onClick={() =>
                        setRenameTarget({
                          accountId: selectedAccount.accountId,
                          draftName: selectedAccount.displayName,
                        })
                      }
                    >
                      <Pencil className="size-3" />
                      重命名
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="ghost"
                      className="h-7 px-2 text-xs text-danger"
                      title={
                        selectedCanRemove
                          ? "移除此 iCloud 账号"
                          : "账号正在执行任务或浏览器仍打开，请先关闭浏览器并等待任务结束"
                      }
                      disabled={!selectedCanRemove}
                      onClick={() =>
                        setRemoveTarget({
                          accountId: selectedAccount.accountId,
                          purgeProfile: false,
                        })
                      }
                    >
                      <Trash2 className="size-3" />
                      移除账号
                    </Button>
                  </div>
                </div>

                {/* 单账号专属操作条：左侧浏览器与同步，右侧申请与策略 */}
                <div
                  role="toolbar"
                  aria-label="单账号操作栏"
                  className="flex flex-wrap items-center justify-between gap-2 rounded-control border border-subtle bg-sunken/50 px-3 py-2"
                >
                  <div className="flex flex-wrap items-center gap-1.5">
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      className="h-8 text-xs"
                      disabled={disabled || selectedBusy}
                      onClick={() => void perform(selectedAccount.accountId, "open")}
                    >
                      {selectedActiveAction === "open" ? (
                        <Loader2 className="size-3.5 animate-spin" />
                      ) : (
                        <ExternalLink className="size-3.5" />
                      )}
                      打开 iCloud / 登录
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      className="h-8 text-xs"
                      disabled={
                        !connection.connected || selectedBusy || !selectedAccount.browserOpen
                      }
                      onClick={() => void perform(selectedAccount.accountId, "close")}
                    >
                      {selectedActiveAction === "close" ? (
                        <Loader2 className="size-3.5 animate-spin" />
                      ) : (
                        <Square className="size-3.5" />
                      )}
                      关闭浏览器
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      className="h-8 text-xs"
                      disabled={disabled || selectedBusy}
                      onClick={() => void perform(selectedAccount.accountId, "sync")}
                    >
                      <RefreshCw
                        className={cn(
                          "size-3.5",
                          selectedActiveAction === "sync" && "animate-spin"
                        )}
                      />
                      同步列表
                    </Button>
                  </div>

                  <div className="flex flex-wrap items-center gap-1.5">
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      className="h-8 text-xs"
                      onClick={() => openConfig(selectedAccount)}
                    >
                      <SlidersHorizontal className="size-3.5" />
                      申请设置
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      className="h-8 text-xs"
                      title={
                        selectedAccountCapReached && selectedMaxEmailCount != null
                          ? `已达到单账号邮箱上限（${selectedCloudCount} / ${selectedMaxEmailCount}），无法继续申请`
                          : undefined
                      }
                      disabled={
                        disabled ||
                        selectedBusy ||
                        !selectedAccount.bound ||
                        !!selectedAccount.pendingEmail ||
                        selectedAccountCapReached ||
                        (configAccountId === selectedAccount.accountId && dirty)
                      }
                      onClick={() => void perform(selectedAccount.accountId, "create")}
                    >
                      {selectedActiveAction === "create" ? (
                        <Loader2 className="size-3.5 animate-spin" />
                      ) : (
                        <Plus className="size-3.5" />
                      )}
                      申请 1 个
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      className="h-8 text-xs"
                      title={
                        selectedAccountCapReached && selectedMaxEmailCount != null
                          ? `已达到单账号邮箱上限（${selectedCloudCount} / ${selectedMaxEmailCount}），删除部分邮箱或调高上限后可继续`
                          : "跳过本地冷却立即执行；成功申请后重新计时，零成功保留原冷却和下次自动申请时间"
                      }
                      disabled={
                        disabled ||
                        Boolean(selectedActiveAction) ||
                        isDeletingBackground ||
                        selectedAccountCapReached
                      }
                      onClick={() => void perform(selectedAccount.accountId, "runNow")}
                    >
                      {selectedRoundRunning ? (
                        <Loader2 className="size-3.5 animate-spin" />
                      ) : (
                        <Play className="size-3.5" />
                      )}
                      立即执行一轮
                    </Button>
                    {selectedAccount.config.enabled && (
                      <Button
                        type="button"
                        size="sm"
                        variant={selectedRunning ? "danger" : "outline"}
                        className="h-8 text-xs"
                        disabled={!connection.connected}
                        onClick={() => void stopAccount(selectedAccount.accountId)}
                      >
                        <Square className="size-3" />
                        停止自动申请
                      </Button>
                    )}
                  </div>
                </div>

                {selectedRunning && !isDeletingBackground && (
                  <div className="rounded-control border border-info bg-info-soft px-3.5 py-2.5 text-xs">
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-2 font-medium text-info">
                        <Activity className="size-4 shrink-0 animate-pulse" />
                        <span>{selectedRunningHeadline}</span>
                      </div>
                      <div className="flex flex-wrap items-center gap-2">
                        {selectedBatchProgress && (
                          <Badge variant="info" className="tabular">
                            本轮进度 {selectedBatchProgress.current} / {selectedBatchProgress.total}
                          </Badge>
                        )}
                        {selectedAccount.pendingEmail && (
                          <Badge variant="warn" className="font-mono font-normal">
                            待确认：{selectedAccount.pendingEmail}
                          </Badge>
                        )}
                      </div>
                    </div>
                    {selectedBatchProgress && (
                      <div className="mt-2">
                        <Progress value={selectedBatchProgress.percent} className="h-1.5" />
                      </div>
                    )}
                  </div>
                )}

                <div className="grid grid-cols-1 gap-2.5 rounded-control border border-subtle bg-sunken/60 p-3 text-xs sm:grid-cols-2 xl:grid-cols-4">
                  <div className="space-y-1">
                    <div className="flex items-center gap-1.5 text-muted">
                      <SlidersHorizontal className="size-3" />
                      <span>申请策略与网络</span>
                    </div>
                    <p className="font-medium text-primary">
                      {strategySummary(selectedAccount.config)} ·{" "}
                      <span className="break-all font-normal text-secondary">
                        {networkLabel(selectedAccount.config)} ·{" "}
                        {SITE_DOMAIN[resolveSite(selectedAccount.config.site)]}
                      </span>
                    </p>
                  </div>

                  <div className="space-y-1">
                    <div className="flex items-center gap-1.5 text-muted">
                      <Tag className="size-3" />
                      <span>默认标签与云端备注</span>
                    </div>
                    <p
                      className="truncate text-secondary"
                      title={`${selectedAccount.config.label}${
                        selectedAccount.config.note ? ` · ${selectedAccount.config.note}` : ""
                      }`}
                    >
                      标签：
                      <strong className="font-medium text-primary">
                        {selectedAccount.config.label || "—"}
                      </strong>
                      {selectedAccount.config.note
                        ? ` · 备注：${selectedAccount.config.note}`
                        : " · 无固定备注"}
                    </p>
                  </div>

                  <div className="space-y-1 tabular">
                    <div className="flex items-center gap-1.5 text-muted">
                      <Clock className="size-3" />
                      <span>调度计划</span>
                    </div>
                    <div className="flex flex-col gap-0.5 text-secondary">
                      <span>{scheduleSummaryText(selectedAccount)}</span>
                      {selectedAccount.cooldownUntil && (
                        <span className="text-warn">
                          冷却至：{time(selectedAccount.cooldownUntil)}
                        </span>
                      )}
                    </div>
                  </div>

                  <div className="space-y-1 tabular">
                    <div className="flex items-center gap-1.5 text-muted">
                      <ShieldCheck className="size-3" />
                      <span>同步与库存统计</span>
                    </div>
                    <div className="flex flex-col gap-0.5 text-secondary">
                      <div className="flex items-center justify-between gap-2">
                        <span>最近同步：{time(selectedAccount.lastSyncAt)}</span>
                        {selectedMaxEmailCount != null && (
                          <span
                            className={cn(
                              "font-medium",
                              selectedAccountCapReached ? "text-ok" : "text-primary"
                            )}
                          >
                            上限 {selectedCloudCount} / {selectedMaxEmailCount}
                          </span>
                        )}
                      </div>
                      {selectedMaxEmailCount != null && (
                        <Progress
                          aria-label="单账号邮箱上限进度"
                          value={Math.min(
                            100,
                            Math.round((selectedCloudCount / selectedMaxEmailCount) * 100)
                          )}
                          className="my-0.5 h-1.5"
                        />
                      )}
                      <span className="text-muted">
                        库存：
                        <span className="font-medium text-ok">未使用 {unusedCount}</span> · 待确认{" "}
                        {unknownCount} · 已使用 {usedCount}
                      </span>
                    </div>
                  </div>
                </div>

                <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-muted">
                  <span
                    role="status"
                    className={cn(
                      "font-medium",
                      selectedRunning ? "text-info" : "text-secondary"
                    )}
                  >
                    {selectedAccount.lastMessage ||
                      "请在专用浏览器中手动登录，勾选“保持登录/信任此浏览器”后同步列表。"}
                  </span>
                  {["not_logged_in", "needs_login"].includes(selectedAccount.status) &&
                    selectedAccount.lastMessage && (
                      <span>
                        登录时请勾选“保持登录 / 信任此浏览器”，以便关闭窗口后继续申请。
                      </span>
                    )}
                  {selectedAccount.browserOpen &&
                    selectedAccount.config.enabled &&
                    !selectedAccount.busy && (
                      <span className="text-warn">
                        手动浏览器打开期间自动申请暂停，关闭浏览器后继续。
                      </span>
                    )}
                </div>
              </div>
            </section>

            {selectedAccountCapReached && selectedMaxEmailCount != null && !selectedNeedsLogin && (
              <div
                role="status"
                className="flex flex-wrap items-center justify-between gap-3 rounded-panel border border-ok/40 bg-ok-soft px-4 py-2.5 text-xs text-ok"
              >
                <div className="flex items-center gap-2">
                  <CheckCircle2 className="size-4 shrink-0" />
                  <span>
                    {selectedAccount.config.enabled
                      ? `当前云端已有 ${selectedCloudCount} 个邮箱，已达到单账号邮箱上限（${selectedMaxEmailCount} 个），自动申请已暂停。删除部分邮箱使其低于上限或调高上限后将自动恢复。`
                      : `当前云端已有 ${selectedCloudCount} 个邮箱，已达到单账号邮箱上限（${selectedMaxEmailCount} 个），已停止继续申请。删除部分邮箱使其低于上限或调高上限后可继续申请。`}
                  </span>
                </div>
                <Button
                  size="sm"
                  variant="outline"
                  className="h-7 text-xs"
                  onClick={() => openConfig(selectedAccount)}
                >
                  调整上限
                </Button>
              </div>
            )}

            {selectedAccount.config.enabled && selectedNeedsLogin && (
              <div
                role="alert"
                className="rounded-panel border border-warn bg-warn-soft px-4 py-2.5 text-xs leading-5 text-warn"
              >
                自动申请已开启，但 iCloud 尚未登录或登录已失效。请点击“打开 iCloud /
                登录”，登录并同步成功后等待 {selectedAccount.config.intervalMinutes}{" "}
                分钟开始申请；请关闭专用浏览器，以便后台自动运行。
              </div>
            )}

            {selectedAccount.pendingEmail && (
              <div className="flex flex-wrap items-center justify-between gap-3 rounded-panel border border-warn bg-warn-soft px-4 py-2.5 text-xs text-warn">
                <p>
                  待核对地址：
                  <strong className="font-mono">{selectedAccount.pendingEmail}</strong>。
                  {selectedAccount.busy
                    ? "正在处理，完成后自动同步确认结果…"
                    : selectedAccount.nextRunAt
                    ? `将于 ${time(selectedAccount.nextRunAt)} 自动同步核对，期间不会重复创建；也可立即点击“同步列表核对”。`
                    : "请点击“同步列表核对”与 iCloud 核对；若云端未找到该地址，同步后将自动清除待核对标记。"}
                </p>
                <div className="flex flex-wrap items-center gap-2">
                  <Button
                    size="sm"
                    variant="outline"
                    className="h-7 text-xs"
                    disabled={disabled || selectedBusy}
                    onClick={() => void perform(selectedAccount.accountId, "sync")}
                  >
                    <RefreshCw
                      className={cn(
                        "size-3.5",
                        selectedActiveAction === "sync" && "animate-spin"
                      )}
                    />
                    同步列表核对
                  </Button>
                  <Button
                    size="sm"
                    variant="outline"
                    className="h-7 text-xs"
                    disabled={disabled || selectedBusy}
                    onClick={() => setAcknowledgeAccountId(selectedAccount.accountId)}
                  >
                    我已在 iCloud 核对结果
                  </Button>
                </div>
              </div>
            )}

            {selectedAccount.config.enabled &&
              selectedAccount.status === "paused" &&
              !selectedNeedsLogin &&
              !selectedAccount.pendingEmail && (
                <div
                  role="alert"
                  className="flex flex-wrap items-center justify-between gap-3 rounded-panel border border-warn bg-warn-soft px-4 py-2.5 text-xs text-warn"
                >
                  <p>
                    自动申请已因页面或列表格式异常暂停，请打开 iCloud 检查页面后点击“同步列表”恢复。
                  </p>
                  <Button
                    size="sm"
                    variant="outline"
                    className="h-7 text-xs"
                    disabled={disabled || selectedBusy}
                    onClick={() => void perform(selectedAccount.accountId, "sync")}
                  >
                    <RefreshCw
                      className={cn(
                        "size-3.5",
                        selectedActiveAction === "sync" && "animate-spin"
                      )}
                    />
                    同步列表
                  </Button>
                </div>
              )}
          </>
        )}

        {/* 邮箱筛选与数据表（总览与单账号共用，总览模式包含来源账户筛选与列） */}
        <div className="space-y-2.5">
          <div className="flex flex-wrap items-center gap-2">
            <div className="relative w-64 sm:w-72">
              <Search
                aria-hidden="true"
                className="pointer-events-none absolute left-2.5 top-2 size-3.5 text-muted"
              />
              <Input
                id="icloud-search"
                className="h-8 pl-8 text-xs"
                aria-label="搜索邮箱"
                placeholder={
                  isOverviewMode
                    ? "搜索邮箱、账户、标签或备注（空格分隔多词）…"
                    : "搜索邮箱、标签或备注（空格分隔多词）…"
                }
                value={query}
                onChange={event => setQuery(event.target.value)}
              />
            </div>

            {isOverviewMode && (
              <select
                id="icloud-account-filter"
                aria-label="来源账户筛选"
                className={filterSelectClass}
                value={accountFilter}
                onChange={event => setAccountFilter(event.target.value)}
              >
                <option value="all">全部账户</option>
                {accounts.map(acc => (
                  <option key={acc.accountId} value={acc.accountId}>
                    {acc.displayName} ({acc.emails.length})
                  </option>
                ))}
              </select>
            )}

            <div className="flex items-center rounded-control border border-subtle bg-sunken p-0.5 text-xs tabular">
              {(
                [
                  { key: "all", label: "全部", count: accountScopedRows.length },
                  { key: "unused", label: "未使用", count: unusedCount },
                  { key: "unknown", label: "待确认", count: unknownCount },
                  { key: "used", label: "已使用", count: usedCount },
                ] as const
              ).map(tab => (
                <button
                  key={tab.key}
                  type="button"
                  onClick={() => setUsage(tab.key)}
                  className={cn(
                    "rounded-chip px-2 py-1 text-xs transition-colors cursor-pointer",
                    usage === tab.key
                      ? "bg-panel font-medium text-primary shadow-panel"
                      : "text-muted hover:text-secondary"
                  )}
                >
                  {tab.label} <span className="opacity-75">({tab.count})</span>
                </button>
              ))}
            </div>

            <select
              id="icloud-usage-filter"
              aria-label="使用状态筛选"
              className={`${filterSelectClass} sr-only`}
              value={usage}
              onChange={event => setUsage(event.target.value)}
            >
              <option value="all">全部使用状态</option>
              {Object.entries(USAGE).map(([key, label]) => (
                <option key={key} value={key}>
                  {label}
                </option>
              ))}
            </select>

            <select
              id="icloud-remote-filter"
              aria-label="云端状态筛选"
              className={filterSelectClass}
              value={remote}
              onChange={event => setRemote(event.target.value)}
            >
              <option value="all">全部云端状态</option>
              {Object.entries(REMOTE).map(([key, label]) => (
                <option key={key} value={key}>
                  {label}
                </option>
              ))}
            </select>

            {hasFilters && (
              <Button
                size="sm"
                variant="ghost"
                className="h-8 px-2.5 text-xs text-muted hover:text-primary"
                onClick={() => {
                  setQuery("");
                  setUsage("all");
                  setRemote("all");
                  setAccountFilter("all");
                }}
              >
                <X className="size-3.5" />
                清除筛选
              </Button>
            )}

            <span className="ml-auto flex items-center gap-1.5 text-xs text-muted tabular">
              <Filter className="size-3" />
              共 {scopeRows.length} 个 · 筛选 {filtered.length} 个 · 已选{" "}
              <strong
                className={cn(
                  "font-medium",
                  selectedRows.length > 0 ? "text-accent" : "text-secondary"
                )}
              >
                {selectedRows.length}
              </strong>{" "}
              个
            </span>
          </div>

          <div className="overflow-hidden rounded-panel border border-line bg-panel">
            <div className="flex flex-wrap items-center justify-between gap-2 border-b border-subtle bg-sunken px-3 py-1.5 text-xs">
              <div className="flex flex-wrap items-center gap-1">
                <Button
                  size="sm"
                  variant="ghost"
                  className="h-7 px-2 text-xs"
                  onClick={() =>
                    setSelected(new Set([...selected, ...visible.map(row => row.rowKey)]))
                  }
                >
                  选择当前页
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  className="h-7 px-2 text-xs"
                  onClick={() => setSelected(new Set(filtered.map(row => row.rowKey)))}
                >
                  选择全部筛选结果
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  className="h-7 px-2 text-xs"
                  disabled={!selectedRows.length}
                  onClick={() => setSelected(new Set())}
                >
                  清空选择
                </Button>
              </div>
              <div className="flex flex-wrap items-center gap-1.5">
                <Button
                  size="sm"
                  variant="outline"
                  className="h-7 px-2.5 text-xs text-danger"
                  disabled={!canBatchDelete}
                  onClick={() => openDelete(selectedEmailText(filtered, selected))}
                >
                  <Trash2 className="size-3.5" />
                  批量删除
                </Button>
                <Button
                  size="sm"
                  variant="outline"
                  className="h-7 px-2.5 text-xs"
                  disabled={!selectedRows.length || mutating}
                  onClick={() => void copyRows(selected)}
                >
                  <Copy className="size-3.5" />
                  复制选中
                </Button>
                <Button
                  size="sm"
                  variant={selectedRows.length ? "default" : "outline"}
                  className="h-7 px-2.5 text-xs"
                  disabled={
                    !selectedRows.length ||
                    disabled ||
                    mutating ||
                    anySelectedRowAccountBusy
                  }
                  onClick={() => void copyRows(selected, true)}
                >
                  复制并标记已使用
                </Button>
                <div className="mx-0.5 hidden h-3.5 w-px bg-subtle sm:block" />
                {(["unused", "used", "unknown"] as const).map(value => (
                  <Button
                    key={value}
                    size="sm"
                    variant="ghost"
                    className="h-7 px-2 text-xs"
                    disabled={
                      !selectedRows.length ||
                      disabled ||
                      mutating ||
                      anySelectedRowAccountBusy
                    }
                    onClick={() => void markSelected(value)}
                  >
                    标记{USAGE[value]}
                  </Button>
                ))}
              </div>
            </div>

            <div className="overflow-x-auto">
              <table className="w-full text-left text-sm">
                <thead className="border-b border-subtle bg-sunken/50 text-xs text-muted">
                  <tr>
                    {tableHeaders.map(label => (
                      <th key={label} className="whitespace-nowrap px-3 py-2 font-medium">
                        {label}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody className="divide-y divide-subtle bg-panel">
                  {visible.map(row => {
                    const isRowSelected = selected.has(row.rowKey);
                    const ownerAcc = accountById.get(row.accountId);
                    const rowBusy = ownerAcc ? isAccountBusy(ownerAcc) : false;
                    return (
                      <tr
                        key={row.rowKey}
                        className={cn(
                          "transition-colors hover:bg-hover",
                          isRowSelected && "bg-accent-soft/40"
                        )}
                      >
                        <td className="px-3 py-2">
                          <Checkbox
                            aria-label={`选择 ${row.email}`}
                            checked={isRowSelected}
                            onCheckedChange={checked => toggleRow(row.rowKey, checked === true)}
                          />
                        </td>
                        <td className="whitespace-nowrap px-3 py-2 font-mono text-xs text-primary">
                          {row.email}
                        </td>
                        {isOverviewMode && (
                          <td className="whitespace-nowrap px-3 py-2">
                            <Badge
                              variant="neutral"
                              className="max-w-36 truncate font-normal"
                              title={row.accountDisplayName}
                            >
                              {row.accountDisplayName}
                            </Badge>
                          </td>
                        )}
                        <td
                          className="max-w-40 truncate px-3 py-2 text-xs text-secondary"
                          title={row.label}
                        >
                          {row.label}
                        </td>
                        <td
                          className="max-w-48 truncate px-3 py-2 text-xs text-secondary"
                          title={row.cloudNote}
                        >
                          {row.cloudNote || "—"}
                        </td>
                        <td
                          className="max-w-48 truncate px-3 py-2 text-xs text-secondary"
                          title={row.localNote}
                        >
                          {row.localNote || "—"}
                        </td>
                        <td className="whitespace-nowrap px-3 py-2">
                          <Badge
                            variant={
                              row.usage === "unused"
                                ? "ok"
                                : row.usage === "used"
                                ? "neutral"
                                : "warn"
                            }
                            className="font-normal"
                          >
                            {USAGE[row.usage]}
                          </Badge>
                        </td>
                        <td className="whitespace-nowrap px-3 py-2">
                          <Badge
                            variant={
                              row.remoteState === "active"
                                ? "ok"
                                : row.remoteState === "missing"
                                ? "danger"
                                : "neutral"
                            }
                            className="font-normal"
                          >
                            {REMOTE[row.remoteState]}
                          </Badge>
                        </td>
                        <td className="whitespace-nowrap px-3 py-2 text-xs text-muted tabular">
                          {time(row.createdAt)}
                        </td>
                        <td className="px-3 py-2">
                          <div className="flex items-center">
                            <Button
                              size="icon-sm"
                              variant="ghost"
                              aria-label={`复制 ${row.email}`}
                              disabled={mutating}
                              onClick={() => void copyRows(new Set([row.rowKey]))}
                            >
                              <Copy className="size-3.5" />
                            </Button>
                            <Button
                              size="icon-sm"
                              variant="ghost"
                              aria-label={`编辑 ${row.email} 的本地备注`}
                              disabled={disabled || mutating || rowBusy}
                              onClick={() =>
                                setEdit({
                                  accountId: row.accountId,
                                  accountDisplayName: row.accountDisplayName,
                                  id: row.id,
                                  email: row.email,
                                  note: row.localNote,
                                })
                              }
                            >
                              <Pencil className="size-3.5" />
                            </Button>
                            <Button
                              size="icon-sm"
                              variant="ghost"
                              className="text-danger"
                              aria-label={`删除 ${row.email}`}
                              disabled={
                                disabled ||
                                rowBusy ||
                                isDeletingBackground ||
                                !!ownerAcc?.pendingEmail
                              }
                              onClick={() => openDelete(row.email)}
                            >
                              <Trash2 className="size-3.5" />
                            </Button>
                          </div>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
              {!visible.length && (
                <p className="p-8 text-center text-xs text-muted">
                  {scopeRows.length
                    ? "没有符合筛选条件的邮箱"
                    : "登录后同步列表，已有邮箱将标为待确认"}
                </p>
              )}
            </div>

            <div className="flex items-center justify-between border-t border-subtle bg-sunken/40 px-3 py-1.5 text-xs text-muted tabular">
              <span>每页 50 条</span>
              <div className="flex items-center gap-2">
                <Button
                  variant="ghost"
                  size="sm"
                  className="h-7 px-2 text-xs"
                  disabled={currentPage === 0}
                  onClick={() => setPage(currentPage - 1)}
                >
                  上一页
                </Button>
                <span>
                  {currentPage + 1} / {pageCount}
                </span>
                <Button
                  variant="ghost"
                  size="sm"
                  className="h-7 px-2 text-xs"
                  disabled={currentPage + 1 >= pageCount}
                  onClick={() => setPage(currentPage + 1)}
                >
                  下一页
                </Button>
              </div>
            </div>
          </div>
        </div>

        {/* 最近操作历史（单账号视图仅显示该账号，总览视图汇总全部账号并带账户标签） */}
        {!!combinedHistory.length && (
          <details className="rounded-panel border border-subtle bg-panel px-4 py-2.5">
            <summary className="cursor-pointer text-xs font-medium text-secondary">
              最近申请、同步与删除记录（{combinedHistory.length}）
            </summary>
            <div className="mt-2.5 divide-y divide-subtle border-t border-subtle pt-1">
              {combinedHistory.map((entry, index) => {
                const outcomeDot =
                  entry.outcome === "ok"
                    ? "ok"
                    : entry.outcome === "skipped"
                    ? "unknown"
                    : ["started", "retry", "cooldown", "uncertain", "unchanged", "cancelled"].includes(
                        entry.outcome
                      )
                    ? "needs_login"
                    : "failed";
                return (
                  <div
                    key={`${entry.accountId}-${entry.at}-${index}`}
                    className="flex flex-wrap items-center gap-2 py-1.5 text-xs"
                  >
                    <StatusDot status={outcomeDot} />
                    <span className="text-muted tabular">{time(entry.at)}</span>
                    {isOverviewMode && (
                      <Badge variant="neutral" className="px-1.5 py-0 text-2xs font-normal">
                        {entry.accountDisplayName}
                      </Badge>
                    )}
                    <Badge variant="neutral" className="px-1.5 py-0 text-2xs font-normal">
                      {HISTORY_ACTION_LABELS[entry.action] ?? entry.action}
                    </Badge>
                    <span className="text-secondary">{entry.message}</span>
                  </div>
                );
              })}
            </div>
          </details>
        )}
      </PageBody>

      {/* 跨账号批量删除弹窗（含归属预览） */}
      <IcloudDeleteDialog
        key={deleteDialog.nonce}
        open={deleteDialog.open}
        initialText={deleteDialog.initialText}
        accounts={accounts}
        accountById={accountById}
        connected={connection.connected}
        disabled={disabled}
        isDeletingBackground={isDeletingBackground}
        isAccountOwnBusy={isAccountOwnBusy}
        planIcloudDelete={planIcloudDelete}
        startIcloudDelete={startIcloudDelete}
        onOpenChange={nextOpen => setDeleteDialog(current => ({ ...current, open: nextOpen }))}
        onSubmitted={handleDeleteSubmitted}
        onRefresh={refresh}
      />

      {/* 单账号申请策略设置弹窗（策略项留空沿用全局，可单独覆盖） */}
      <Dialog
        open={configOpen}
        onOpenChange={open => {
          if (!open) closeConfig();
          else setConfigOpen(true);
        }}
      >
        <DialogContent className="max-h-[90vh] max-w-xl overflow-y-auto scroll-slim">
          <DialogHeader>
            <DialogTitle>申请设置</DialogTitle>
            <DialogDescription>
              {configAccount ? `账号：${configAccount.displayName} · ` : ""}
              配置账号出口节点、申请策略、单账号邮箱上限与固定标签；策略项留空或选择“沿用全局”将自动跟随全局配置。
            </DialogDescription>
          </DialogHeader>
          {draft && configAccount && (
            <form noValidate onSubmit={event => void saveConfig(event)} className="space-y-4">
              <div className="flex flex-wrap items-center justify-between gap-2 rounded-control border border-subtle bg-sunken/70 px-3 py-2 text-xs">
                <span className="text-secondary tabular">
                  当前全局：{globalStrategySummary(globalConfig)}
                </span>
                {draftHasAnyOverride && (
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    className="h-6 px-2 text-2xs text-accent"
                    disabled={disabled || isAccountBusy(configAccount) || loadError || mutating}
                    onClick={() =>
                      changeDraft({
                        mode: null,
                        batchSizeText: "",
                        intervalText: "",
                        maxEmailCountText: "",
                      })
                    }
                  >
                    <RotateCcw className="size-3" />
                    全部恢复沿用全局
                  </Button>
                )}
              </div>

              <fieldset
                disabled={disabled || isAccountBusy(configAccount) || loadError || mutating}
                className="grid gap-3.5 sm:grid-cols-2"
              >
                <div className="space-y-1.5">
                  <div className="flex items-center justify-between gap-2">
                    <Label htmlFor="icloud-mode">申请模式</Label>
                    {draft.mode === null ? (
                      <span className="text-2xs text-muted">沿用全局</span>
                    ) : (
                      <button
                        type="button"
                        className="text-2xs text-accent hover:underline cursor-pointer"
                        onClick={() => changeDraft({ mode: null })}
                      >
                        恢复沿用全局
                      </button>
                    )}
                  </div>
                  <select
                    id="icloud-mode"
                    className={`${controlSelectClass} w-full`}
                    value={draft.mode ?? "__global__"}
                    onChange={event => {
                      const raw = event.target.value;
                      const nextMode: IcloudApplyMode | null =
                        raw === "__global__" ? null : (raw as IcloudApplyMode);
                      const nextEffectiveMode: IcloudApplyMode =
                        nextMode ??
                        (configAccount.config.overrides
                          ? globalConfig.mode
                          : configAccount.config.mode ?? "single");
                      const nextPatch: Partial<AccountConfigDraft> = { mode: nextMode };
                      if (
                        nextMode === "batch" &&
                        draft.batchSizeText.trim() === "" &&
                        !configAccount.config.overrides
                      ) {
                        nextPatch.batchSizeText = String(configAccount.config.batchSize ?? 5);
                      } else if (nextEffectiveMode !== "batch" && !parsedDraftBatch.valid) {
                        const prevBatch = configAccount.config.overrides?.batchSize;
                        nextPatch.batchSizeText = prevBatch != null ? String(prevBatch) : "";
                      }
                      if (
                        effectiveDraftMode === "single" &&
                        nextMode !== null &&
                        nextMode !== "single" &&
                        draft.intervalText.trim() === "15"
                      ) {
                        nextPatch.intervalText = "60";
                      }
                      changeDraft(nextPatch);
                    }}
                  >
                    <option value="__global__">
                      沿用全局（{MODE_LABEL[globalConfig.mode]}）
                    </option>
                    <option value="single">每次 1 个</option>
                    <option value="batch">每轮固定数量</option>
                    <option value="until_limit">申请到 iCloud 提示上限</option>
                  </select>
                </div>

                {effectiveDraftMode === "batch" && (
                  <div className="space-y-1.5">
                    <div className="flex items-center justify-between gap-2">
                      <Label htmlFor="icloud-batch-size">每轮申请数量</Label>
                      {draft.batchSizeText.trim() === "" ? (
                        <span className="text-2xs text-muted">沿用全局</span>
                      ) : (
                        <button
                          type="button"
                          className="text-2xs text-accent hover:underline cursor-pointer"
                          onClick={() => changeDraft({ batchSizeText: "" })}
                        >
                          恢复沿用全局
                        </button>
                      )}
                    </div>
                    <Input
                      id="icloud-batch-size"
                      type="number"
                      min={1}
                      max={5}
                      placeholder={`沿用全局（当前：${globalConfig.batchSize} 个）`}
                      value={draft.batchSizeText}
                      onChange={event => changeDraft({ batchSizeText: event.target.value })}
                    />
                  </div>
                )}

                <div className="space-y-1.5">
                  <div className="flex items-center justify-between gap-2">
                    <Label htmlFor="icloud-interval">
                      {effectiveDraftMode === "single"
                        ? "单个申请间隔（分钟）"
                        : effectiveDraftMode === "batch"
                        ? "轮次间隔（分钟）"
                        : "限额后等待（分钟）"}
                    </Label>
                    {draft.intervalText.trim() === "" ? (
                      <span className="text-2xs text-muted">沿用全局</span>
                    ) : (
                      <button
                        type="button"
                        className="text-2xs text-accent hover:underline cursor-pointer"
                        onClick={() => changeDraft({ intervalText: "" })}
                      >
                        恢复沿用全局
                      </button>
                    )}
                  </div>
                  <Input
                    id="icloud-interval"
                    type="number"
                    min={1}
                    max={1440}
                    placeholder={`沿用全局（当前：${globalConfig.intervalMinutes} 分钟）`}
                    value={draft.intervalText}
                    onChange={event => changeDraft({ intervalText: event.target.value })}
                  />
                </div>

                <div className="space-y-1.5">
                  <div className="flex items-center justify-between gap-2">
                    <Label htmlFor="icloud-max-emails">单账号邮箱上限</Label>
                    {draft.maxEmailCountText.trim() === "" ? (
                      <div className="flex items-center gap-2">
                        <span className="text-2xs text-muted">沿用全局</span>
                        {globalConfig.maxEmailCount != null && (
                          <button
                            type="button"
                            className="text-2xs text-accent hover:underline cursor-pointer"
                            onClick={() => changeDraft({ maxEmailCountText: "0" })}
                          >
                            设为不限制
                          </button>
                        )}
                      </div>
                    ) : (
                      <button
                        type="button"
                        className="text-2xs text-accent hover:underline cursor-pointer"
                        onClick={() => changeDraft({ maxEmailCountText: "" })}
                      >
                        恢复沿用全局
                      </button>
                    )}
                  </div>
                  <Input
                    id="icloud-max-emails"
                    type="number"
                    min={0}
                    max={MAX_ICLOUD_EMAIL_CAP}
                    placeholder={
                      globalConfig.maxEmailCount != null
                        ? `沿用全局（当前：${globalConfig.maxEmailCount} 个）`
                        : "沿用全局（当前：不限制）"
                    }
                    value={draft.maxEmailCountText}
                    onChange={event => changeDraft({ maxEmailCountText: event.target.value })}
                  />
                  <p className="text-2xs text-muted">
                    {draft.maxEmailCountText.trim() === ""
                      ? `留空沿用全局（当前：${
                          globalConfig.maxEmailCount != null
                            ? `${globalConfig.maxEmailCount} 个`
                            : "不限制"
                        }）；填正整数单独设置上限${
                          globalConfig.maxEmailCount != null ? "，填 0 可单独设为不限制" : ""
                        }。`
                      : draft.maxEmailCountText.trim() === "0"
                      ? "已单独设为不限制（不沿用全局上限）；清空可恢复沿用全局。"
                      : `当前云端已有 ${countCloudEmails(configAccount.emails)} 个邮箱；达到设定数量后自动暂停申请。`}
                  </p>
                </div>

                <IcloudProxySelect
                  id="icloud-network"
                  proxyId={draft.proxyId}
                  networkMode={draft.networkMode}
                  disabled={
                    disabled ||
                    isAccountBusy(configAccount) ||
                    loadError ||
                    mutating ||
                    configAccount.browserOpen
                  }
                  onChange={(proxyId, networkMode) => changeDraft({ proxyId, networkMode })}
                />
                <div className="space-y-1.5">
                  <Label htmlFor="icloud-site">访问站点</Label>
                  <select
                    id="icloud-site"
                    className={`${controlSelectClass} w-full`}
                    value={resolveSite(draft.site)}
                    disabled={configAccount.browserOpen}
                    title={
                      configAccount.browserOpen
                        ? "请先关闭 iCloud 浏览器，再修改访问站点"
                        : undefined
                    }
                    onChange={event => {
                      setSiteTouched(true);
                      changeDraft({
                        site: event.target.value as IcloudSite,
                      });
                    }}
                  >
                    <option value="cn">中国大陆（icloud.com.cn/icloudplus，默认）</option>
                    <option value="global">国际版（icloud.com/icloudplus）</option>
                  </select>
                </div>
                {configAccount.browserOpen && (
                  <p className="rounded-control border border-warn/40 bg-warn-soft px-3 py-2 text-xs text-warn sm:col-span-2">
                    专用浏览器当前已打开，如需修改「出口节点」或「访问站点」，请先关闭浏览器。
                  </p>
                )}
                <div className="space-y-1.5">
                  <Label htmlFor="icloud-label">固定标签 *</Label>
                  <Input
                    id="icloud-label"
                    required
                    maxLength={100}
                    value={draft.label}
                    onChange={event => changeDraft({ label: event.target.value })}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="icloud-note">固定 iCloud 备注</Label>
                  <Input
                    id="icloud-note"
                    maxLength={1000}
                    value={draft.note}
                    onChange={event => changeDraft({ note: event.target.value })}
                    placeholder="可选，写入新邮箱的云端备注"
                  />
                </div>
                <div className="flex items-center justify-between gap-3 rounded-control border border-subtle bg-sunken px-3.5 py-2.5 sm:col-span-2">
                  <Label htmlFor="icloud-enabled" className="cursor-pointer">
                    自动申请 · 持续申请
                  </Label>
                  <Switch
                    id="icloud-enabled"
                    checked={draft.enabled}
                    onCheckedChange={enabled => changeDraft({ enabled })}
                  />
                </div>
              </fieldset>
              {draftValidationError && (
                <p role="alert" className="text-xs text-danger">
                  {draftValidationError}
                </p>
              )}
              <p className="rounded-control bg-sunken px-3.5 py-2.5 text-xs leading-5 text-muted">
                当前生效策略：
                {effectiveDraftMode === "single"
                  ? `每隔 ${effectiveDraftInterval} 分钟申请 1 个。`
                  : effectiveDraftMode === "batch"
                  ? `每轮连续申请 ${effectiveDraftBatchSize} 个，完成后等待 ${effectiveDraftInterval} 分钟开始下一轮。`
                  : `连续逐个申请，直到 iCloud 返回限额；达到限额即结束本轮并自动同步，持续申请保持开启，冷却后继续。至少等待 ${effectiveDraftInterval} 分钟，冷却要求更久时按冷却时间等待。`}
                {effectiveDraftMaxEmails != null
                  ? `单账号邮箱上限 ${effectiveDraftMaxEmails} 个（按云端活跃+已停用总数计，临近上限时自动截断本轮数量，达上限后暂停排期，删号回落后自动恢复）。`
                  : "单账号邮箱上限不限制。"}
                {effectiveDraftMode !== "until_limit" &&
                  "定时申请滚动一小时最多尝试 5 次，服务端限制优先。"}
              </p>
              <DialogFooter>
                <Button type="button" variant="ghost" disabled={mutating} onClick={closeConfig}>
                  取消
                </Button>
                <Button
                  type="submit"
                  disabled={
                    disabled ||
                    isAccountBusy(configAccount) ||
                    loadError ||
                    mutating ||
                    !dirty ||
                    invalidNewBinding ||
                    Boolean(draftValidationError) ||
                    !draft.label.trim()
                  }
                >
                  保存设置
                </Button>
              </DialogFooter>
            </form>
          )}
        </DialogContent>
      </Dialog>

      {/* 全局申请配置弹窗 */}
      <Dialog
        open={globalConfigOpen}
        onOpenChange={open => {
          if (!open) closeGlobalConfig();
          else openGlobalConfig();
        }}
      >
        <DialogContent className="max-h-[90vh] max-w-xl overflow-y-auto scroll-slim">
          <DialogHeader>
            <DialogTitle>全局申请配置</DialogTitle>
            <DialogDescription>
              统一配置默认申请模式、每轮申请数量、间隔与单账号邮箱上限。新增账号默认沿用此配置，各账号也可在「申请设置」中单独覆盖。
            </DialogDescription>
          </DialogHeader>
          <form
            noValidate
            onSubmit={event => {
              event.preventDefault();
              void saveGlobalConfig(false);
            }}
            className="space-y-4"
          >
            <fieldset disabled={disabled || loadError || mutating} className="grid gap-3.5 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label htmlFor="icloud-global-mode">默认申请模式</Label>
                <select
                  id="icloud-global-mode"
                  className={`${controlSelectClass} w-full`}
                  value={globalDraft.mode}
                  onChange={event => {
                    const nextMode = event.target.value as IcloudApplyMode;
                    changeGlobalDraft({
                      mode: nextMode,
                      ...(nextMode === "batch" && !globalDraft.batchSizeText.trim()
                        ? { batchSizeText: String(globalConfig.batchSize || 5) }
                        : nextMode !== "batch" &&
                          (!parsedGlobalBatch.valid || parsedGlobalBatch.value == null)
                        ? { batchSizeText: String(globalConfig.batchSize || 5) }
                        : {}),
                      ...(globalDraft.mode === "single" &&
                      nextMode !== "single" &&
                      globalDraft.intervalText.trim() === "15"
                        ? { intervalText: "60" }
                        : {}),
                    });
                  }}
                >
                  <option value="single">每次 1 个</option>
                  <option value="batch">每轮固定数量</option>
                  <option value="until_limit">申请到 iCloud 提示上限</option>
                </select>
              </div>

              {globalDraft.mode === "batch" && (
                <div className="space-y-1.5">
                  <Label htmlFor="icloud-global-batch-size">默认每轮申请数量</Label>
                  <Input
                    id="icloud-global-batch-size"
                    type="number"
                    min={1}
                    max={5}
                    required
                    value={globalDraft.batchSizeText}
                    onChange={event => changeGlobalDraft({ batchSizeText: event.target.value })}
                  />
                </div>
              )}

              <div className="space-y-1.5">
                <Label htmlFor="icloud-global-interval">
                  {globalDraft.mode === "single"
                    ? "默认单个申请间隔（分钟）"
                    : globalDraft.mode === "batch"
                    ? "默认轮次间隔（分钟）"
                    : "默认限额后等待（分钟）"}
                </Label>
                <Input
                  id="icloud-global-interval"
                  type="number"
                  min={1}
                  max={1440}
                  required
                  value={globalDraft.intervalText}
                  onChange={event => changeGlobalDraft({ intervalText: event.target.value })}
                />
              </div>

              <div className="space-y-1.5">
                <Label htmlFor="icloud-global-max-emails">默认单账号邮箱上限</Label>
                <Input
                  id="icloud-global-max-emails"
                  type="number"
                  min={1}
                  max={MAX_ICLOUD_EMAIL_CAP}
                  placeholder="留空表示不限制（例如 750）"
                  value={globalDraft.maxEmailCountText}
                  onChange={event => changeGlobalDraft({ maxEmailCountText: event.target.value })}
                />
                <p className="text-2xs text-muted">
                  按每个账号云端现存邮箱（活跃 + 已停用）计算；到达上限即停止本轮并暂停自动排期，删除邮箱回落后自动恢复。
                </p>
              </div>
            </fieldset>

            {globalValidationError && (
              <p role="alert" className="text-xs text-danger">
                {globalValidationError}
              </p>
            )}

            <div className="rounded-control border border-subtle bg-sunken px-3.5 py-2.5 text-xs leading-5 text-secondary">
              {accounts.length > 0 ? (
                <>
                  <p>
                    当前共{" "}
                    <strong className="font-medium text-primary tabular">{accounts.length}</strong>{" "}
                    个账号：
                    <span className="tabular">
                      {accounts.length - customOverrideAccountCount} 个完全沿用全局
                    </span>
                    ，
                    <span className="tabular">{customOverrideAccountCount} 个存在单独策略设置</span>
                    。
                  </p>
                  <p className="mt-1 text-2xs text-muted">
                    “保存全局配置”仅影响未单独设置的字段；如需让所有已有账号统一切换为沿用全局，请点击左下角“保存并应用到全部账号”。
                  </p>
                </>
              ) : (
                <p>尚未添加账号；保存后，后续新增的账号将默认沿用此全局配置。</p>
              )}
            </div>

            <DialogFooter className="flex-wrap gap-2 sm:justify-between">
              {accounts.length > 0 ? (
                <Button
                  type="button"
                  variant="outline"
                  disabled={disabled || loadError || mutating || Boolean(globalValidationError)}
                  onClick={() => setApplyAllConfirmOpen(true)}
                >
                  <RotateCcw className="size-3.5" />
                  保存并应用到全部账号
                </Button>
              ) : (
                <span />
              )}
              <div className="flex items-center gap-2">
                <Button
                  type="button"
                  variant="ghost"
                  disabled={mutating}
                  onClick={closeGlobalConfig}
                >
                  取消
                </Button>
                <Button
                  type="submit"
                  disabled={
                    disabled ||
                    loadError ||
                    mutating ||
                    !globalDirty ||
                    Boolean(globalValidationError)
                  }
                >
                  保存全局配置
                </Button>
              </div>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>

      {/* 一键将全部账号重置为沿用全局的二次确认弹窗 */}
      <AlertDialog
        open={applyAllConfirmOpen}
        onOpenChange={open => {
          if (!mutating) setApplyAllConfirmOpen(open);
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>保存并应用到全部账号</AlertDialogTitle>
            <AlertDialogDescription>
              确认保存当前全局配置，并将全部 {accounts.length}{" "}
              个账号的申请模式、每轮申请数量、间隔和单账号邮箱上限重置为「沿用全局」？各账号的持续申请开关、固定标签、备注、出口节点与访问站点将保持不变。
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={mutating}>取消</AlertDialogCancel>
            <Button
              disabled={disabled || mutating || Boolean(globalValidationError)}
              onClick={() => void saveGlobalConfig(true)}
            >
              {mutating && <Loader2 className="size-3.5 animate-spin" />}
              确认应用到全部账号
            </Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      {/* 添加账号弹窗 */}
      <Dialog
        open={addOpen}
        onOpenChange={open => {
          if (!open && !mutating) {
            setAddOpen(false);
          } else if (open) {
            openAddAccount();
          }
        }}
      >
        <DialogContent className="max-h-[90vh] max-w-md overflow-y-auto scroll-slim">
          <DialogHeader>
            <DialogTitle>添加 iCloud 账号</DialogTitle>
            <DialogDescription>
              系统将自动为该账号分配独立的 Chrome Profile 与自动申请策略，互不干扰。
            </DialogDescription>
          </DialogHeader>
          <form onSubmit={event => void handleAddAccount(event)} className="space-y-4">
            <div className="space-y-1.5">
              <Label htmlFor="icloud-add-account-name">账号名称 *</Label>
              <Input
                id="icloud-add-account-name"
                required
                maxLength={100}
                disabled={mutating || disabled}
                placeholder="例如：主号 / 美区备用 Apple ID"
                value={addName}
                onChange={event => setAddName(event.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="icloud-add-account-site">访问站点</Label>
              <select
                id="icloud-add-account-site"
                className={`${controlSelectClass} w-full`}
                disabled={mutating || disabled}
                value={addSite}
                onChange={event => setAddSite(event.target.value as IcloudSite)}
              >
                <option value="cn">中国大陆（icloud.com.cn/icloudplus，默认）</option>
                <option value="global">国际版（icloud.com/icloudplus）</option>
              </select>
              <p className="text-2xs text-muted">
                默认访问中国大陆站点 icloud.com.cn；非国区账号可选择 icloud.com，登录/同步时若域名重定向也会自动校准。
              </p>
            </div>
            <IcloudProxySelect
              id="icloud-add-account-proxy"
              proxyId={addProxyId}
              disabled={mutating || disabled}
              onChange={setAddProxyId}
            />
            <DialogFooter>
              <Button
                type="button"
                variant="outline"
                disabled={mutating}
                onClick={() => setAddOpen(false)}
              >
                取消
              </Button>
              <Button
                type="submit"
                disabled={mutating || disabled || !addName.trim() || nodeUnavailable(addProxyId)}
              >
                {mutating && <Loader2 className="size-3.5 animate-spin" />}
                确认添加
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>

      {/* 重命名账号弹窗 */}
      <Dialog
        open={renameTarget !== null && renameAccount !== null}
        onOpenChange={open => {
          if (!open && !mutating) setRenameTarget(null);
        }}
      >
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>重命名 iCloud 账号</DialogTitle>
            <DialogDescription>
              修改账号「{renameAccount?.displayName}」的显示名称，不影响其浏览器登录态与已同步邮箱。
            </DialogDescription>
          </DialogHeader>
          {renameTarget && renameAccount && (
            <form onSubmit={event => void handleRenameAccount(event)} className="space-y-4">
              <div className="space-y-1.5">
                <Label htmlFor="icloud-rename-account-name">新账号名称 *</Label>
                <Input
                  id="icloud-rename-account-name"
                  required
                  maxLength={100}
                  disabled={mutating || disabled}
                  value={renameTarget.draftName}
                  onChange={event =>
                    setRenameTarget({ ...renameTarget, draftName: event.target.value })
                  }
                />
              </div>
              <DialogFooter>
                <Button
                  type="button"
                  variant="outline"
                  disabled={mutating}
                  onClick={() => setRenameTarget(null)}
                >
                  取消
                </Button>
                <Button
                  type="submit"
                  disabled={
                    mutating ||
                    disabled ||
                    !renameTarget.draftName.trim() ||
                    renameTarget.draftName.trim() === renameAccount.displayName
                  }
                >
                  {mutating && <Loader2 className="size-3.5 animate-spin" />}
                  保存名称
                </Button>
              </DialogFooter>
            </form>
          )}
        </DialogContent>
      </Dialog>

      {/* 移除账号确认弹窗 */}
      <AlertDialog
        open={removeTarget !== null && removeAccount !== null}
        onOpenChange={open => {
          if (!open && !mutating) setRemoveTarget(null);
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>移除 iCloud 账号</AlertDialogTitle>
            <AlertDialogDescription>
              确认移除账号「{removeAccount?.displayName}」？将删除该账号在本软件中的本地缓存（含{" "}
              {removeAccount?.emails.length ?? 0} 条邮箱记录与策略配置），不会删除 iCloud
              云端已存在的隐藏邮件地址。
            </AlertDialogDescription>
          </AlertDialogHeader>
          {removeTarget && removeAccount && (
            <>
              {removeAccountBlocked && (
                <div
                  role="alert"
                  className="rounded-control border border-warn bg-warn-soft px-3 py-2 text-xs text-warn"
                >
                  该账号当前正在执行任务或浏览器处于打开状态，请等待任务结束并关闭浏览器后再移除。
                </div>
              )}
              <label className="flex items-start gap-2.5 rounded-control border border-subtle bg-sunken px-3 py-2.5 text-xs text-secondary cursor-pointer">
                <Checkbox
                  id="icloud-remove-purge-profile"
                  checked={removeTarget.purgeProfile}
                  disabled={mutating || removeAccountBlocked}
                  onCheckedChange={checked =>
                    setRemoveTarget({ ...removeTarget, purgeProfile: checked === true })
                  }
                />
                <span className="space-y-0.5 leading-5">
                  <span className="block font-medium text-primary">
                    同时清理磁盘 Chrome Profile 目录（{removeAccount.profileRel}）
                  </span>
                  <span className="block text-muted">
                    勾选后将删除浏览器登录态与本地缓存，后续如需使用需重新登录 Apple ID。
                  </span>
                </span>
              </label>
            </>
          )}
          <AlertDialogFooter>
            <AlertDialogCancel disabled={mutating}>取消</AlertDialogCancel>
            <Button
              variant="danger"
              disabled={mutating || disabled || removeAccountBlocked}
              onClick={() => void handleRemoveAccount()}
            >
              {mutating && <Loader2 className="size-3.5 animate-spin" />}
              确认移除
            </Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      {/* 编辑本地备注弹窗 */}
      <Dialog
        open={edit !== null}
        onOpenChange={open => {
          if (!open && !mutating) setEdit(null);
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>编辑本地备注</DialogTitle>
            <DialogDescription>
              {edit?.email}
              {edit
                ? ` · ${accountById.get(edit.accountId)?.displayName ?? edit.accountDisplayName}`
                : ""}{" "}
              · 仅保存在本软件中
            </DialogDescription>
          </DialogHeader>
          <Textarea
            aria-label="本地备注"
            value={edit?.note ?? ""}
            maxLength={2000}
            disabled={mutating}
            onChange={event => {
              if (edit) setEdit({ ...edit, note: event.target.value });
            }}
          />
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              disabled={mutating}
              onClick={() => setEdit(null)}
            >
              取消
            </Button>
            <Button
              disabled={mutating || disabled}
              onClick={async () => {
                if (!edit || mutating || disabled) return;
                setMutating(true);
                try {
                  await updateLocalItems([{ accountId: edit.accountId, id: edit.id }], {
                    localNote: edit.note,
                  });
                  setEdit(null);
                } catch (error) {
                  notify.error("保存本地备注失败", error);
                } finally {
                  setMutating(false);
                }
              }}
            >
              保存本地备注
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* 待核对地址确认弹窗 */}
      <AlertDialog
        open={acknowledgeAccount !== null}
        onOpenChange={open => {
          if (!open && !mutating) setAcknowledgeAccountId(null);
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>确认已核对创建结果</AlertDialogTitle>
            <AlertDialogDescription>
              {acknowledgeAccount ? `账号「${acknowledgeAccount.displayName}」：` : ""}
              请先在 iCloud 中查找待核对地址，或直接点击“同步列表核对”。继续会清除本地待核对标记，允许下一次申请；若此前已开启自动申请，将在设定间隔后恢复调度。
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={mutating}>返回</AlertDialogCancel>
            <Button
              disabled={mutating || disabled}
              onClick={async () => {
                if (!acknowledgeAccount || mutating || disabled) return;
                setMutating(true);
                try {
                  await acknowledgeIcloudAccount(acknowledgeAccount.accountId);
                  setAcknowledgeAccountId(null);
                } catch (error) {
                  notify.error("确认失败", error);
                } finally {
                  setMutating(false);
                }
              }}
            >
              已核对，允许继续
            </Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </Page>
  );
}
