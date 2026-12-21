import type { ReactNode } from "react";
import { useEffect, useState } from "react";
import {
  AlertDialog,
  AlertDialogContent,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogCancel,
  AlertDialogAction,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import type { VpsConfig, VpsNode } from "@/ipc/coreBindings";
import { notify } from "@/lib/notify";
import { Copy } from "lucide-react";

export const defaults: VpsConfig = {
  id: null,
  tag: "",
  host: "",
  sshPort: 22,
  sshUser: "root",
  sshAuthType: "key_file",
  sshKeyPath: null,
  saveSshSecret: false,
  vlessPort: 56702,
  hy2Port: 443,
  sniDomain: "aws.amazon.com",
  optimizeSystem: true,
  cloneSourceId: null,
  note: "",
};
export function cloneConfig(source: VpsNode): VpsConfig {
  const { vlessPort, hy2Port, sniDomain } = source.config;
  return {
    ...defaults,
    cloneSourceId: source.id,
    vlessPort,
    hy2Port,
    sniDomain,
  };
}
export const panel = "rounded-panel border border-subtle bg-panel p-4";
export const selectClass =
  "h-9 w-full rounded-control border border-line bg-sunken px-2 text-sm text-primary";
export function attempt(fn: () => Promise<unknown>) {
  void fn().catch((error) => notify.error("操作未完成", error));
}
export function CopyButton({
  text,
  label = "复制",
}: {
  text: string;
  label?: string;
}) {
  return (
    <Button
      variant="outline"
      size="sm"
      disabled={!text}
      onClick={() =>
        attempt(async () => {
          await navigator.clipboard.writeText(text);
          notify.success("已复制");
        })
      }
    >
      <Copy />
      {label}
    </Button>
  );
}
export function Confirm({
  title,
  children,
  onCancel,
  onConfirm,
  label = "确认",
}: {
  title: string;
  children: ReactNode;
  onCancel: () => void;
  onConfirm: () => Promise<unknown>;
  label?: string;
}) {
  return (
    <AlertDialog
      open
      onOpenChange={(o) => {
        if (!o) onCancel();
      }}
    >
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>{title}</AlertDialogTitle>
          <AlertDialogDescription asChild>
            <div className="space-y-2 break-words text-sm text-secondary">
              {children}
            </div>
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>取消</AlertDialogCancel>
          <AlertDialogAction onClick={() => attempt(onConfirm)}>
            {label}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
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
    <label className="flex items-center gap-2 text-xs text-secondary">
      <input
        type="checkbox"
        className="size-4 accent-accent"
        checked={checked}
        disabled={disabled}
        onChange={(e) => set(e.target.checked)}
      />
      {label}
    </label>
  );
}
export function Field({
  label,
  children,
}: {
  label: string;
  children: ReactNode;
}) {
  return (
    <label className="flex min-w-0 flex-col gap-1.5 text-xs text-secondary">
      {label}
      {children}
    </label>
  );
}
export function ServerFields({
  config: c,
  set,
  locked = false,
  localSsh = false,
  sshPortLocked = false,
}: {
  config: VpsConfig;
  set: (c: VpsConfig) => void;
  locked?: boolean;
  localSsh?: boolean;
  sshPortLocked?: boolean;
}) {
  const patch = (p: Partial<VpsConfig>) => set({ ...c, ...p });
  return (
    <div className="space-y-3">
      <div className="grid grid-cols-2 gap-3">
        <Field label="服务器地址">
          <Input
            disabled={locked}
            value={c.host}
            placeholder={
              localSsh ? "SSH 别名、IP 或域名" : "203.0.113.10 或域名"
            }
            onChange={(e) => patch({ host: e.target.value })}
          />
        </Field>
        <Field label="节点标签">
          <Input
            value={c.tag}
            maxLength={32}
            placeholder="留空自动生成"
            onChange={(e) => patch({ tag: e.target.value })}
          />
        </Field>
      </div>
      <div className="grid grid-cols-3 gap-3">
        {(
          [
            ["sshPort", "SSH · TCP"],
            ["vlessPort", "VLESS · TCP"],
            ["hy2Port", "Hysteria2 · UDP"],
          ] as const
        ).map(([key, label]) => (
          <Field key={key} label={label}>
            <Input
              className="tabular"
              disabled={key === "sshPort" ? sshPortLocked : locked}
              type="number"
              min={1}
              max={65535}
              value={c[key] || ""}
              onChange={(e) => patch({ [key]: Number(e.target.value) })}
            />
          </Field>
        ))}
      </div>
      <Field label="SNI 域名 · 上游握手端口固定为 443">
        <Input
          disabled={locked}
          value={c.sniDomain}
          onChange={(e) => patch({ sniDomain: e.target.value })}
        />
      </Field>
      <div className="rounded-control bg-sunken px-3 py-2 text-xs text-secondary tabular">
        云安全组需放行 TCP {c.sshPort}、TCP {c.vlessPort} 和 UDP {c.hy2Port}
      </div>
      {c.sshPort === c.vlessPort && (
        <p role="alert" className="text-xs text-danger">
          两个 TCP 端口不能相同
        </p>
      )}
      <Check
        label="优化系统设置（1 GB Swap、BBR、日志上限 50 MB）"
        checked={c.optimizeSystem}
        set={(optimizeSystem) => patch({ optimizeSystem })}
      />
    </div>
  );
}
export function valid(c: VpsConfig) {
  return (
    Boolean(c.host.trim() && c.sniDomain.trim() && c.sshUser.trim()) &&
    c.sshPort !== c.vlessPort &&
    [c.sshPort, c.vlessPort, c.hy2Port].every(
      (p) => Number.isInteger(p) && p > 0 && p <= 65535,
    )
  );
}
export function Results({ node: n }: { node: VpsNode }) {
  const { lastProbe: p, lastVerify: v } = n;
  return (
    <div className="space-y-2 text-xs text-secondary tabular">
      {p && (
        <div>
          SSH {p.success}/5 · 平均 {p.avgMs ?? "—"} ms（{p.minMs ?? "—"}–
          {p.maxMs ?? "—"}） · {p.interface ?? "系统直连"}
          {p.tls.includes("VPS_TCP_TLS_RST") && (
            <p role="alert" className="text-danger">
              TLS 握手被重置或提前关闭，请检查监听端口和链路后重试。
            </p>
          )}
          <p className={n.probeStatus === "clean" ? "text-ok" : "text-warn"}>
            {p.sshError} TLS {p.tls}
            {p.httpStatus ? " · HTTP " + p.httpStatus : ""}
          </p>
        </div>
      )}
      {v && (
        <div className="space-y-1">
          <p>外网 TLS · {v.tlsError ?? "HTTP " + v.httpStatus}</p>
          {(
            [
              ["VLESS", v.vless],
              ["Hy2", v.hy2],
            ] as const
          ).map(([label, t]) => (
            <div key={label} className="flex flex-wrap gap-x-2">
              <span className="w-12">{label}</span>
              <span>{t.delayMs ?? "—"} ms</span>
              <span>{t.exitIp ?? "未获取出口"}</span>
              {t.warning && <span className="text-warn">{t.warning}</span>}
            </div>
          ))}
        </div>
      )}
      {n.lastError && <p className="break-words text-danger">{n.lastError}</p>}
    </div>
  );
}

export function useDebounced<T>(value: T) {
  const [held, set] = useState(value);
  useEffect(() => {
    const id = setTimeout(() => set(value), 300);
    return () => clearTimeout(id);
  }, [value]);
  return held;
}
