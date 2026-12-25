import { useEffect, useMemo, useRef, useState } from "react";
import { AlertTriangle, RefreshCw } from "lucide-react";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { agentCall } from "@/ipc/bridge";
import type {
  DoAccountCatalog,
  DoAccountSave,
  DoAccountView,
  DoPoolSettings,
  DoSnapshotView,
} from "@/ipc/coreBindings";
import { useKeeperStore } from "@/store/keeperStore";
import { notify } from "@/lib/notify";
import {
  checkRegionSizeCompatibility,
  formatMonthlyPrice,
  formatSizeShortPrice,
  isRegionDeployable,
  resolveCatalogForAccount,
  resolveEffectiveRegion,
} from "./catalog";
import {
  Check,
  DoRegionSelect,
  DoSizeSelect,
  Field,
  accountDefaults,
  selectClass,
} from "./shared";

function toSaveForm(acc?: DoAccountView): DoAccountSave {
  if (!acc) return { ...accountDefaults };
  return {
    id: acc.id,
    name: acc.name,
    apiToken: null,
    clearApiToken: false,
    enabled: acc.enabled,
    lifecycleStatus: acc.lifecycleStatus,
    region: acc.region,
    size: acc.size,
    snapshotMode: acc.snapshotMode,
    pinnedSnapshotId: acc.pinnedSnapshotId,
    defaultCount: acc.defaultCount,
    browserEngine: acc.browserEngine,
    proxyId: acc.proxyId,
    timezoneMode: acc.timezoneMode,
    localeMode: acc.localeMode,
    timezone: acc.timezone,
    locale: acc.locale,
    note: acc.note,
  };
}

export function DoAccountDialog({
  account,
  allAccounts,
  settings,
  snapshots,
  onClose,
  onSaved,
}: {
  account?: DoAccountView;
  allAccounts: DoAccountView[];
  settings: DoPoolSettings;
  snapshots: DoSnapshotView[];
  onClose: () => void;
  onSaved: () => void;
}) {
  const [form, setForm] = useState<DoAccountSave>(() => toSaveForm(account));
  const [tokenInput, setTokenInput] = useState("");
  const [saving, setSaving] = useState(false);
  const [fetchedCatalog, setFetchedCatalog] = useState<DoAccountCatalog | null>(
    null,
  );
  const [fetchingCatalog, setFetchingCatalog] = useState(false);
  const fetchSeqRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      fetchSeqRef.current += 1;
    };
  }, []);

  const invalidateFetchedCatalog = () => {
    fetchSeqRef.current += 1;
    setFetchedCatalog(null);
    setFetchingCatalog(false);
  };

  const proxyNodes = useKeeperStore((s) => s.proxies.nodes);
  const usableProxies = proxyNodes.filter((n) => n.enabled && !n.missing);
  const accountSnapshots = useMemo(
    () => (account ? snapshots.filter((s) => s.accountId === account.id) : []),
    [account, snapshots],
  );

  // 若用户在表单中输入了新 Token、勾选清除 Token 或设为归档，则不再将旧账号缓存目录展示为“已按该账号实时同步”
  const tokenChangedOrCleared =
    Boolean(tokenInput.trim()) ||
    form.clearApiToken ||
    form.lifecycleStatus === "closed";
  const catalog = useMemo(
    () =>
      resolveCatalogForAccount(
        fetchedCatalog,
        tokenChangedOrCleared ? undefined : account,
        allAccounts,
      ),
    [fetchedCatalog, tokenChangedOrCleared, account, allAccounts],
  );
  const availableRegionCount = useMemo(
    () =>
      catalog.regions.filter((r) =>
        isRegionDeployable(r, catalog.hasLiveRegions),
      ).length,
    [catalog],
  );

  const effectiveRegion = useMemo(
    () =>
      resolveEffectiveRegion({
        accountRegion: form.region,
        snapshotMode: form.snapshotMode,
        pinnedSnapshotId: form.pinnedSnapshotId,
        accountSnapshots,
      }),
    [form.region, form.snapshotMode, form.pinnedSnapshotId, accountSnapshots],
  );
  const effectiveSize = form.size.trim() || settings.defaultSize;
  const compatibilityIssue = useMemo(
    () =>
      effectiveRegion
        ? checkRegionSizeCompatibility(catalog, effectiveRegion, effectiveSize)
        : null,
    [catalog, effectiveRegion, effectiveSize],
  );
  const defaultSizePrice = formatSizeShortPrice(
    settings.defaultSize,
    catalog.sizeMap,
  );
  const defaultSizeEmptyLabel = defaultSizePrice
    ? `继承全局默认（${settings.defaultSize} · ${defaultSizePrice}）`
    : `继承全局默认（${settings.defaultSize}）`;

  const canFetchCatalog =
    form.lifecycleStatus !== "closed" &&
    !form.clearApiToken &&
    Boolean(tokenInput.trim() || account?.hasApiToken);

  const handleRefreshCatalog = async () => {
    if (!canFetchCatalog) {
      notify.warning("请先填写或保存有效的 DigitalOcean API Token");
      return;
    }
    const seq = ++fetchSeqRef.current;
    setFetchingCatalog(true);
    try {
      const cat = await agentCall("doPool.fetchCatalog", {
        input: {
          accountId: account?.id ?? null,
          apiToken: tokenInput.trim() || null,
          // 显式传 "" 表示直连，确保在表单切换为直连后刷新不会继续走旧代理
          proxyId: form.proxyId ?? "",
        },
      });
      if (!mountedRef.current || seq !== fetchSeqRef.current) return;
      setFetchedCatalog(cat);
      const avail = (cat.regions ?? []).filter((r) =>
        isRegionDeployable(r, true),
      ).length;
      notify.success(
        `已刷新可用目录：${avail} 个可用地区，${cat.sizes?.length ?? 0} 种机型`,
      );
    } catch (e) {
      if (!mountedRef.current || seq !== fetchSeqRef.current) return;
      notify.error("刷新 DO 地区与机型目录失败", e);
    } finally {
      if (mountedRef.current && seq === fetchSeqRef.current) {
        setFetchingCatalog(false);
      }
    }
  };

  const patch = (p: Partial<DoAccountSave>) =>
    setForm((prev) => ({ ...prev, ...p }));

  const handleSubmit = async () => {
    if (!form.name.trim()) {
      notify.warning("请填写账号名称");
      return;
    }
    setSaving(true);
    try {
      await agentCall("doPool.saveAccount", {
        input: {
          ...form,
          name: form.name.trim(),
          apiToken: tokenInput.trim() ? tokenInput.trim() : null,
        },
      });
      notify.success(account ? "已更新 DO 账号" : "已添加 DO 账号");
      onSaved();
      onClose();
    } catch (e) {
      notify.error("保存 DO 账号失败", e);
    } finally {
      setSaving(false);
    }
  };

  const browserLocked = Boolean(account && account.browserState !== "closed");

  return (
    <Dialog open onOpenChange={(o) => !o && !saving && onClose()}>
      <DialogContent className="max-w-2xl max-h-[88vh] flex flex-col">
        <DialogHeader>
          <DialogTitle>{account ? `编辑 DO 账号 · ${account.name}` : "新增 DigitalOcean 账号"}</DialogTitle>
          <DialogDescription>
            每个账号拥有独立隔离的浏览器 Profile 与加密存储的 API Token；关闭或暂停后不再参与全局批量拉起。
          </DialogDescription>
        </DialogHeader>

        <div className="scroll-slim flex-1 overflow-y-auto space-y-4 py-1 pr-1">
          <div className="grid grid-cols-2 gap-3">
            <Field label="账号名称">
              <Input
                value={form.name}
                placeholder="例如 do-1 / sg-student"
                onChange={(e) => patch({ name: e.target.value })}
              />
            </Field>
            <Field label="生命周期状态">
              <select
                className={selectClass}
                value={form.lifecycleStatus}
                onChange={(e) => {
                  const next = e.target.value;
                  if (next === "closed") {
                    patch({
                      lifecycleStatus: next,
                      enabled: false,
                      clearApiToken: true,
                    });
                    setTokenInput("");
                    invalidateFetchedCatalog();
                  } else {
                    patch({
                      lifecycleStatus: next,
                      enabled: next === "active" ? form.enabled : false,
                      clearApiToken:
                        form.lifecycleStatus === "closed"
                          ? false
                          : form.clearApiToken,
                    });
                  }
                }}
              >
                <option value="active">正常启用</option>
                <option value="disabled">暂停使用（不参与批量拉起）</option>
                <option value="closed">已注销归档（保存时清除 Token）</option>
              </select>
            </Field>
          </div>

          <div className="space-y-2 rounded-control border border-subtle bg-sunken/50 p-3">
            <Field
              label="DigitalOcean API Token"
              hint={
                form.lifecycleStatus === "closed"
                  ? "已注销归档状态将自动清除本地 API Token"
                  : account?.hasApiToken
                    ? `已加密保存（${account.tokenHint ?? "****"}），留空保持不变`
                    : "个人访问令牌 dop_v1_..."
              }
            >
              <Input
                type="password"
                autoComplete="off"
                value={tokenInput}
                disabled={form.clearApiToken || form.lifecycleStatus === "closed"}
                placeholder={
                  form.lifecycleStatus === "closed"
                    ? "已注销归档状态不保存 API Token"
                    : account?.hasApiToken
                      ? "输入新 Token 以替换，或留空保持原 Token"
                      : "粘贴 dop_v1_...（也可先保存后打开 Profile 控制台去申请）"
                }
                onChange={(e) => {
                  setTokenInput(e.target.value);
                  invalidateFetchedCatalog();
                }}
              />
            </Field>
            {form.lifecycleStatus === "closed" ? (
              <p className="text-xs text-warn">
                保存为已注销归档后将自动清除本地已保存的 API Token，且该账号不再参与云端同步或一键销毁。
              </p>
            ) : (
              account?.hasApiToken && (
                <Check
                  label="清除已保存的 API Token"
                  checked={form.clearApiToken}
                  set={(clearApiToken) => {
                    patch({ clearApiToken });
                    if (clearApiToken) {
                      setTokenInput("");
                      invalidateFetchedCatalog();
                    }
                  }}
                />
              )
            )}
          </div>

          <div className="space-y-2.5">
            <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
              <span className="text-muted">
                {catalog.source === "account"
                  ? `已按该账号实时同步（${availableRegionCount} 个可用区）`
                  : catalog.source === "pool_fallback"
                    ? "当前参考其他已同步账号目录，可刷新获取此号实时可用区"
                    : "尚未同步云端目录（当前为默认列表），刷新可实时获取各区可用机型"}
              </span>
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={!canFetchCatalog || fetchingCatalog || saving}
                onClick={() => void handleRefreshCatalog()}
              >
                <RefreshCw
                  className={
                    fetchingCatalog ? "size-3.5 animate-spin" : "size-3.5"
                  }
                />
                {fetchingCatalog ? "刷新中…" : "刷新地区/机型"}
              </Button>
            </div>

            <div className="grid grid-cols-3 gap-3">
              <Field label="目标区域">
                <DoRegionSelect
                  ariaLabel="目标区域"
                  value={form.region}
                  onChange={(region) => patch({ region })}
                  catalog={catalog}
                  emptyLabel="留空（默认 sgp1 / 自动选区）"
                />
              </Field>
              <Field label="规格机型">
                <DoSizeSelect
                  ariaLabel="规格机型"
                  value={form.size}
                  onChange={(size) => patch({ size })}
                  catalog={catalog}
                  regionSlug={effectiveRegion}
                  emptyLabel={defaultSizeEmptyLabel}
                />
              </Field>
              <Field label="单号拉起数量" hint="留空继承全局">
                <Input
                  type="number"
                  className="tabular"
                  min={1}
                  max={500}
                  value={form.defaultCount ?? ""}
                  placeholder="继承全局"
                  onChange={(e) =>
                    patch({
                      defaultCount: e.target.value
                        ? Number(e.target.value)
                        : null,
                    })
                  }
                />
              </Field>
            </div>

            {compatibilityIssue && (
              <div
                role="alert"
                className="flex flex-wrap items-center justify-between gap-2 rounded-control bg-warn-soft px-3 py-2 text-xs text-warn"
              >
                <span className="flex items-start gap-2 min-w-0">
                  <AlertTriangle className="size-4 shrink-0 mt-0.5" />
                  <span>{compatibilityIssue.message}</span>
                </span>
                {compatibilityIssue.kind === "size_unavailable" &&
                  compatibilityIssue.cheapest && (
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      className="shrink-0"
                      onClick={() =>
                        patch({ size: compatibilityIssue.cheapest!.slug })
                      }
                    >
                      改用 {compatibilityIssue.cheapest.slug}
                      {compatibilityIssue.cheapest.priceMonthly > 0
                        ? `（${formatMonthlyPrice(compatibilityIssue.cheapest.priceMonthly)}）`
                        : ""}
                    </Button>
                  )}
              </div>
            )}
          </div>

          <div className="grid grid-cols-2 gap-3">
            <Field label="实例镜像模式">
              <select
                className={selectClass}
                value={form.snapshotMode}
                onChange={(e) => patch({ snapshotMode: e.target.value })}
              >
                <option value="cloud_init">免快照 cloud-init 自动装 sing-box（推荐）</option>
                <option value="auto">自动匹配母机快照</option>
                <option value="pinned">严格指定快照 ID</option>
              </select>
            </Field>
            {form.snapshotMode === "pinned" && (
              <Field label="指定 Snapshot ID">
                {accountSnapshots.length > 0 ? (
                  <select
                    className={selectClass}
                    value={form.pinnedSnapshotId}
                    onChange={(e) => patch({ pinnedSnapshotId: e.target.value })}
                  >
                    <option value="">选择快照…</option>
                    {accountSnapshots.map((s) => (
                      <option key={s.snapshotId} value={s.snapshotId}>
                        {s.name} ({s.snapshotId}) · {s.regions.join(",")}
                      </option>
                    ))}
                  </select>
                ) : (
                  <Input
                    value={form.pinnedSnapshotId}
                    placeholder="输入数字快照 ID"
                    onChange={(e) => patch({ pinnedSnapshotId: e.target.value })}
                  />
                )}
              </Field>
            )}
          </div>

          <div className="space-y-3 rounded-control border border-subtle bg-sunken/50 p-3">
            <div className="text-xs font-medium text-primary">
              独立控制台浏览器 Profile（防关联管理与注销）
            </div>
            {browserLocked && (
              <p className="text-xs text-warn">
                当前账号浏览器窗口正在运行，如需更改内核或出口代理请先关闭窗口。
              </p>
            )}
            <div className="grid grid-cols-2 gap-3">
              <Field label="浏览器内核">
                <select
                  className={selectClass}
                  disabled={browserLocked}
                  value={form.browserEngine}
                  onChange={(e) => patch({ browserEngine: e.target.value })}
                >
                  <option value="chrome">Google Chrome</option>
                  <option value="edge">Microsoft Edge</option>
                </select>
              </Field>
              <Field label="绑定出口代理（防多号同 IP 关联）">
                <select
                  className={selectClass}
                  disabled={browserLocked}
                  value={form.proxyId ?? ""}
                  onChange={(e) =>
                    patch({ proxyId: e.target.value ? e.target.value : null })
                  }
                >
                  <option value="">直连（不走代理）</option>
                  {usableProxies.map((n) => (
                    <option key={n.id} value={n.id}>
                      {n.name}
                    </option>
                  ))}
                  {form.proxyId &&
                    !usableProxies.some((n) => n.id === form.proxyId) && (
                      <option value={form.proxyId}>
                        [不可用] {account?.proxyName ?? form.proxyId}
                      </option>
                    )}
                </select>
              </Field>
            </div>
            <div className="grid grid-cols-2 gap-3">
              <Field label="时区策略">
                <select
                  className={selectClass}
                  value={form.timezoneMode}
                  onChange={(e) => patch({ timezoneMode: e.target.value })}
                >
                  <option value="auto">跟随出口 IP 自动探测</option>
                  <option value="fixed">固定时区</option>
                </select>
              </Field>
              <Field label="语言策略">
                <select
                  className={selectClass}
                  value={form.localeMode}
                  onChange={(e) => patch({ localeMode: e.target.value })}
                >
                  <option value="auto">跟随出口 IP 自动探测</option>
                  <option value="fixed">固定语言</option>
                </select>
              </Field>
            </div>
            {(form.timezoneMode === "fixed" || form.localeMode === "fixed") && (
              <div className="grid grid-cols-2 gap-3">
                {form.timezoneMode === "fixed" && (
                  <Field label="固定时区">
                    <Input
                      value={form.timezone ?? ""}
                      placeholder="例如 America/Los_Angeles"
                      onChange={(e) => patch({ timezone: e.target.value })}
                    />
                  </Field>
                )}
                {form.localeMode === "fixed" && (
                  <Field label="固定语言">
                    <Input
                      value={form.locale ?? ""}
                      placeholder="例如 en-US"
                      onChange={(e) => patch({ locale: e.target.value })}
                    />
                  </Field>
                )}
              </div>
            )}
          </div>

          <Field label="备注">
            <Textarea
              rows={2}
              value={form.note}
              placeholder="例如：学生包 $200 赠金 2027-06 到期 / 已提额 25 台"
              onChange={(e) => patch({ note: e.target.value })}
            />
          </Field>

          {form.lifecycleStatus === "active" && (
            <Check
              label="参与全局「批量拉起」与「构建母机快照」"
              checked={form.enabled}
              set={(enabled) => patch({ enabled })}
            />
          )}
        </div>

        <DialogFooter>
          <Button variant="outline" onClick={onClose} disabled={saving}>
            取消
          </Button>
          <Button onClick={() => void handleSubmit()} disabled={saving}>
            {saving ? "保存中…" : "保存账号"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
