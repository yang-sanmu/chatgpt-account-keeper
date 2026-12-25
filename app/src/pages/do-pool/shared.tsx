import { useState, type ReactNode } from "react";
import { Copy } from "lucide-react";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { Input } from "@/components/ui/input";
import type { DoAccountBalance, DoAccountSave } from "@/ipc/coreBindings";
import { notify } from "@/lib/notify";
import {
  type ResolvedCatalog,
  formatRegionOptionLabel,
  formatSizeLabel,
  getAvailableSizesForRegion,
} from "./catalog";

export const panel = "rounded-panel border border-subtle bg-panel p-4";
export const selectClass =
  "h-9 w-full rounded-control border border-line bg-sunken px-2.5 text-sm text-primary focus-visible:border-accent focus-visible:outline-none";

const CUSTOM_OPTION = "__custom_slug__";

export function DoRegionSelect({
  value,
  onChange,
  catalog,
  emptyLabel,
  availabilityMap,
  ariaLabel,
}: {
  value: string;
  onChange: (slug: string) => void;
  catalog: ResolvedCatalog;
  emptyLabel?: string;
  availabilityMap?: Map<string, { ok: number; total: number }>;
  ariaLabel?: string;
}) {
  const [customMode, setCustomMode] = useState(false);
  const normalized = value.trim().toLowerCase();

  const availableRegions = catalog.regions.filter(
    (r) => !catalog.hasLiveRegions || (r.available && r.sizes.length > 0),
  );
  const unavailableRegions = catalog.hasLiveRegions
    ? catalog.regions.filter((r) => !r.available || r.sizes.length === 0)
    : [];
  const inCatalog =
    !normalized || catalog.regions.some((r) => r.slug === normalized);

  if (customMode) {
    return (
      <div className="flex items-center gap-1.5">
        <Input
          autoFocus
          aria-label={ariaLabel}
          className="font-mono"
          value={value}
          placeholder="输入区域代码，例如 sfo2 / sgp1"
          onChange={(e) => onChange(e.target.value.trim().toLowerCase())}
        />
        <Button
          type="button"
          size="sm"
          variant="outline"
          className="shrink-0"
          onClick={() => setCustomMode(false)}
        >
          列表
        </Button>
      </div>
    );
  }

  return (
    <select
      aria-label={ariaLabel}
      className={selectClass}
      value={normalized}
      onChange={(e) => {
        if (e.target.value === CUSTOM_OPTION) {
          setCustomMode(true);
          return;
        }
        onChange(e.target.value);
      }}
    >
      {emptyLabel !== undefined ? (
        <option value="">{emptyLabel}</option>
      ) : (
        !normalized && (
          <option value="" disabled>
            请选择区域…
          </option>
        )
      )}
      {normalized && !inCatalog && (
        <option value={normalized}>{normalized}（自定义区域）</option>
      )}
      {availableRegions.map((r) => (
        <option key={r.slug} value={r.slug}>
          {formatRegionOptionLabel(r, catalog, availabilityMap?.get(r.slug))}
        </option>
      ))}
      {unavailableRegions.length > 0 && (
        <optgroup label="当前账号不可用地区">
          {unavailableRegions.map((r) => (
            <option
              key={r.slug}
              value={r.slug}
              disabled={r.slug !== normalized}
            >
              {formatRegionOptionLabel(r, catalog)}
            </option>
          ))}
        </optgroup>
      )}
      <option value={CUSTOM_OPTION}>手动输入自定义区域代码…</option>
    </select>
  );
}

export function DoSizeSelect({
  value,
  onChange,
  catalog,
  regionSlug,
  emptyLabel,
  ariaLabel,
}: {
  value: string;
  onChange: (slug: string) => void;
  catalog: ResolvedCatalog;
  regionSlug?: string;
  emptyLabel?: string;
  ariaLabel?: string;
}) {
  const [customMode, setCustomMode] = useState(false);
  const normalized = value.trim().toLowerCase();
  const { basic, other, all, isRegionFiltered } = getAvailableSizesForRegion(
    catalog,
    regionSlug ?? "",
  );
  const inAvailable = !normalized || all.some((s) => s.slug === normalized);

  if (customMode) {
    return (
      <div className="flex items-center gap-1.5">
        <Input
          autoFocus
          aria-label={ariaLabel}
          className="font-mono"
          value={value}
          placeholder="输入规格代码，例如 s-1vcpu-1gb"
          onChange={(e) => onChange(e.target.value.trim().toLowerCase())}
        />
        <Button
          type="button"
          size="sm"
          variant="outline"
          className="shrink-0"
          onClick={() => setCustomMode(false)}
        >
          列表
        </Button>
      </div>
    );
  }

  const missingMeta = normalized ? catalog.sizeMap.get(normalized) : undefined;
  const missingLabel = missingMeta ? formatSizeLabel(missingMeta) : normalized;

  return (
    <select
      aria-label={ariaLabel}
      className={selectClass}
      value={normalized}
      onChange={(e) => {
        if (e.target.value === CUSTOM_OPTION) {
          setCustomMode(true);
          return;
        }
        onChange(e.target.value);
      }}
    >
      {emptyLabel !== undefined ? (
        <option value="">{emptyLabel}</option>
      ) : (
        !normalized && (
          <option value="" disabled>
            请选择规格…
          </option>
        )
      )}
      {normalized && !inAvailable && (
        <option value={normalized}>
          {missingLabel}（{isRegionFiltered ? "当前区域不可用" : "自定义规格"}）
        </option>
      )}
      {basic.length > 0 && (
        <optgroup
          label={
            isRegionFiltered && regionSlug
              ? `基础型 / 常用（${regionSlug} 可用）`
              : "基础型 / 常用"
          }
        >
          {basic.map((s) => (
            <option key={s.slug} value={s.slug}>
              {formatSizeLabel(s)}
            </option>
          ))}
        </optgroup>
      )}
      {other.length > 0 && (
        <optgroup
          label={
            isRegionFiltered && regionSlug
              ? `其他可用规格（${other.length}）`
              : `其他规格（${other.length}）`
          }
        >
          {other.map((s) => (
            <option key={s.slug} value={s.slug}>
              {formatSizeLabel(s)}
            </option>
          ))}
        </optgroup>
      )}
      <option value={CUSTOM_OPTION}>手动输入自定义规格代码…</option>
    </select>
  );
}

export const accountDefaults: DoAccountSave = {
  id: null,
  name: "",
  apiToken: null,
  clearApiToken: false,
  enabled: true,
  lifecycleStatus: "active",
  region: "",
  size: "",
  snapshotMode: "cloud_init",
  pinnedSnapshotId: "",
  defaultCount: null,
  browserEngine: "chrome",
  proxyId: null,
  timezoneMode: "auto",
  localeMode: "auto",
  timezone: null,
  locale: null,
  note: "",
};

export function attempt(fn: () => Promise<unknown>) {
  void fn().catch((error) => notify.error("操作未完成", error));
}

export function CopyButton({
  text,
  label = "复制",
  size = "sm",
}: {
  text: string;
  label?: string;
  size?: "sm" | "icon-sm";
}) {
  return (
    <Button
      variant="outline"
      size={size}
      disabled={!text}
      title={label}
      onClick={() =>
        attempt(async () => {
          await navigator.clipboard.writeText(text);
          notify.success("已复制到剪贴板");
        })
      }
    >
      <Copy className="size-3.5" />
      {size !== "icon-sm" && label}
    </Button>
  );
}

export function Field({
  label,
  hint,
  children,
}: {
  label: string;
  hint?: string;
  children: ReactNode;
}) {
  return (
    <label className="flex min-w-0 flex-col gap-1.5 text-xs text-secondary">
      <span className="flex items-center justify-between gap-2">
        <span>{label}</span>
        {hint && <span className="text-[11px] text-muted">{hint}</span>}
      </span>
      {children}
    </label>
  );
}

export function Check({
  label,
  checked,
  set,
  disabled,
}: {
  label: string;
  checked: boolean;
  set: (b: boolean) => void;
  disabled?: boolean;
}) {
  return (
    <label className="flex items-center gap-2 text-xs text-secondary select-none">
      <input
        type="checkbox"
        className="size-4 accent-accent"
        checked={checked}
        disabled={disabled}
        onChange={(e) => set(e.target.checked)}
      />
      <span>{label}</span>
    </label>
  );
}

export function Confirm({
  title,
  children,
  onCancel,
  onConfirm,
  label = "确认",
  danger = false,
}: {
  title: string;
  children: ReactNode;
  onCancel: () => void;
  onConfirm: () => Promise<unknown>;
  label?: string;
  danger?: boolean;
}) {
  return (
    <AlertDialog
      open
      onOpenChange={(open) => {
        if (!open) onCancel();
      }}
    >
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>{title}</AlertDialogTitle>
          <AlertDialogDescription asChild>
            <div className="space-y-2 break-words text-sm text-secondary">{children}</div>
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>取消</AlertDialogCancel>
          <AlertDialogAction
            className={danger ? "bg-danger text-white hover:bg-danger/90" : undefined}
            onClick={() => attempt(onConfirm)}
          >
            {label}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

export function formatBalanceText(balance: DoAccountBalance | null): string {
  if (!balance) return "未同步";
  const parts: string[] = [];
  if (balance.monthToDateUsage) {
    parts.push(`本月已用 $${balance.monthToDateUsage}`);
  }
  if (balance.accountBalance) {
    parts.push(`账单余额 $${balance.accountBalance}`);
  }
  return parts.length ? parts.join(" · ") : "已同步";
}

export function LifecycleBadge({
  lifecycle,
  doStatus,
}: {
  lifecycle: string;
  doStatus: string | null;
}) {
  if (lifecycle === "closed") {
    return <Badge variant="neutral">已注销归档</Badge>;
  }
  if (lifecycle === "disabled") {
    return <Badge variant="warn">已暂停</Badge>;
  }
  if (doStatus && doStatus !== "active") {
    if (doStatus === "warning") {
      return (
        <Badge
          variant="warn"
          title="DigitalOcean 官方返回账号 warning 提醒（未锁号，通常不影响正常建机/停费）；点击「同步云端状态」可在任务日志查看官方原因，或打开控制台查看账单/通知"
        >
          DO warning
        </Badge>
      );
    }
    return <Badge variant="danger">DO {doStatus}</Badge>;
  }
  return <Badge variant="ok">启用中</Badge>;
}
