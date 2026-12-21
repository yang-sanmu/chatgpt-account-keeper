import type { ReactNode } from "react";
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
import type { DoAccountBalance, DoAccountSave } from "@/ipc/coreBindings";
import { notify } from "@/lib/notify";

export const panel = "rounded-panel border border-subtle bg-panel p-4";
export const selectClass =
  "h-9 w-full rounded-control border border-line bg-sunken px-2.5 text-sm text-primary focus-visible:border-accent focus-visible:outline-none";

export const DO_REGIONS = [
  { value: "", label: "留空（默认 sgp1 / 自动选区）" },
  { value: "sgp1", label: "sgp1 · 新加坡" },
  { value: "blr1", label: "blr1 · 班加罗尔（印度）" },
  { value: "sfo3", label: "sfo3 · 旧金山 3" },
  { value: "nyc3", label: "nyc3 · 纽约 3" },
  { value: "nyc1", label: "nyc1 · 纽约 1" },
  { value: "fra1", label: "fra1 · 法兰克福" },
  { value: "lon1", label: "lon1 · 伦敦" },
  { value: "ams3", label: "ams3 · 阿姆斯特丹" },
  { value: "tor1", label: "tor1 · 多伦多" },
  { value: "syd1", label: "syd1 · 悉尼" },
] as const;

export const DO_SIZES = [
  { value: "", label: "继承全局默认规格" },
  { value: "s-1vcpu-512mb-10gb", label: "s-1vcpu-512mb-10gb（$4/月）" },
  { value: "s-1vcpu-1gb", label: "s-1vcpu-1gb（$6/月）" },
  { value: "s-1vcpu-2gb", label: "s-1vcpu-2gb（$12/月）" },
] as const;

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

export function formatCost(dropletCount: number) {
  const perHour = dropletCount * 0.00595;
  const perDay = perHour * 24;
  return {
    perHour: perHour.toFixed(3),
    perDay: perDay.toFixed(2),
  };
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
