import { useEffect, useMemo, useState } from "react";
import {
  AlertTriangle,
  Clock,
  Loader2,
  Plus,
  Terminal,
  Timer,
  X,
} from "lucide-react";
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
import { Badge } from "@/components/ui/badge";
import { Switch } from "@/components/ui/switch";
import { agentCall } from "@/ipc/bridge";
import type { DoPoolAutoDownState } from "@/ipc/coreBindings";
import { notify } from "@/lib/notify";
import { useTick } from "@/lib/useTick";
import { Check, Field } from "./shared";

const MAX_FIXED_TIMES = 48;
const MAX_COUNTDOWN_MINUTES = 10_080; // 7 天

const QUICK_DURATIONS: { label: string; minutes: number }[] = [
  { label: "15 分钟", minutes: 15 },
  { label: "30 分钟", minutes: 30 },
  { label: "1 小时", minutes: 60 },
  { label: "2 小时", minutes: 120 },
  { label: "4 小时", minutes: 240 },
  { label: "8 小时", minutes: 480 },
  { label: "12 小时", minutes: 720 },
];

const QUICK_FIXED_TIMES = ["00:00", "02:00", "06:00", "12:00", "23:00"];

function pad2(n: number): string {
  return String(n).padStart(2, "0");
}

export function normalizeFixedTimeSlot(raw: string): string | null {
  const trimmed = raw.trim();
  const match = /^(\d{1,2}):(\d{2})$/.exec(trimmed);
  if (!match) return null;
  const h = Number(match[1]);
  const m = Number(match[2]);
  if (!Number.isInteger(h) || !Number.isInteger(m) || h < 0 || h > 23 || m < 0 || m > 59) {
    return null;
  }
  return `${pad2(h)}:${pad2(m)}`;
}

export function formatDurationMinutesCn(minutes: number): string {
  if (minutes < 60) return `${minutes} 分钟`;
  const days = Math.floor(minutes / (24 * 60));
  const rem = minutes % (24 * 60);
  const hours = Math.floor(rem / 60);
  const mins = rem % 60;
  const parts: string[] = [];
  if (days > 0) parts.push(`${days} 天`);
  if (hours > 0) parts.push(`${hours} 小时`);
  if (mins > 0) parts.push(`${mins} 分钟`);
  return parts.join(" ");
}

export function formatRemainingCountdown(targetIso: string, nowMs: number): string {
  const targetMs = Date.parse(targetIso);
  if (!Number.isFinite(targetMs)) return "—";
  const diffSec = Math.ceil((targetMs - nowMs) / 1000);
  if (diffSec <= 0) return "即将执行";
  const days = Math.floor(diffSec / 86400);
  const rem = diffSec % 86400;
  const hours = Math.floor(rem / 3600);
  const mins = Math.floor((rem % 3600) / 60);
  const secs = rem % 60;
  const hms = `${pad2(hours)}:${pad2(mins)}:${pad2(secs)}`;
  return days > 0 ? `${days} 天 ${hms}` : hms;
}

export function formatLocalTargetTime(
  iso: string,
  nowMs = Date.now(),
  showSeconds = true,
): string {
  const target = new Date(iso);
  if (Number.isNaN(target.getTime())) return iso;
  const now = new Date(nowMs);
  const todayStart = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  const targetDayStart = new Date(
    target.getFullYear(),
    target.getMonth(),
    target.getDate(),
  ).getTime();
  const dayDiff = Math.round((targetDayStart - todayStart) / 86_400_000);
  const hm = `${pad2(target.getHours())}:${pad2(target.getMinutes())}`;
  const sec = target.getSeconds();
  const timeText = showSeconds && sec > 0 ? `${hm}:${pad2(sec)}` : hm;
  if (dayDiff === 0) return `今日 ${timeText}`;
  if (dayDiff === 1) return `明日 ${timeText}`;
  if (target.getFullYear() === now.getFullYear()) {
    return `${pad2(target.getMonth() + 1)}-${pad2(target.getDate())} ${timeText}`;
  }
  return `${target.getFullYear()}-${pad2(target.getMonth() + 1)}-${pad2(target.getDate())} ${timeText}`;
}

/** 独立目标时间文本叶子组件：借助共享 30s 心跳在跨午夜后自动把「明日」刷新为「今日」。 */
export function LocalTargetTimeText({
  iso,
  showSeconds = true,
}: {
  iso: string;
  showSeconds?: boolean;
}) {
  useTick(true);
  return <>{formatLocalTargetTime(iso, Date.now(), showSeconds)}</>;
}

function computeNextLocalFixedTarget(fixedTimes: string[], nowMs: number): Date | null {
  if (fixedTimes.length === 0) return null;
  const now = new Date(nowMs);
  let best: Date | null = null;
  for (let dayOffset = 0; dayOffset <= 2; dayOffset++) {
    for (const slot of fixedTimes) {
      const norm = normalizeFixedTimeSlot(slot);
      if (!norm) continue;
      const [h, m] = norm.split(":").map(Number);
      const cand = new Date(
        now.getFullYear(),
        now.getMonth(),
        now.getDate() + dayOffset,
        h,
        m,
        0,
        0,
      );
      if (cand.getTime() > nowMs && (!best || cand.getTime() < best.getTime())) {
        best = cand;
      }
    }
  }
  return best;
}

function describeAutoDownStatus(status: string | null): {
  label: string;
  variant: "ok" | "accent" | "warn" | "danger" | "neutral";
} {
  switch (status) {
    case "succeeded":
      return { label: "执行成功", variant: "ok" };
    case "running":
      return { label: "执行中", variant: "accent" };
    case "failed":
      return { label: "执行失败", variant: "danger" };
    case "missed":
      return { label: "已错过", variant: "warn" };
    case "cancelled":
      return { label: "已取消", variant: "warn" };
    case "skipped":
      return { label: "已跳过", variant: "neutral" };
    default:
      return { label: status ?? "未知", variant: "neutral" };
  }
}

/** 独立秒级倒计时叶子组件，仅在可见时以 1 秒粒度刷新，避免触发父页面重渲染。 */
export function AutoDownCountdownText({ targetAt }: { targetAt: string }) {
  const [nowMs, setNowMs] = useState(() => Date.now());

  useEffect(() => {
    let timer: ReturnType<typeof setInterval> | null = null;
    const sync = () => setNowMs(Date.now());
    const start = () => {
      if (timer !== null) return;
      timer = setInterval(sync, 1000);
    };
    const stop = () => {
      if (timer === null) return;
      clearInterval(timer);
      timer = null;
    };
    const onVisibility = () => {
      if (document.hidden) {
        stop();
      } else {
        sync();
        start();
      }
    };
    sync();
    if (!document.hidden) start();
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      stop();
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [targetAt]);

  return (
    <span className="font-mono font-semibold tabular">
      {formatRemainingCountdown(targetAt, nowMs)}
    </span>
  );
}

export function DoAutoDownDialog({
  autoDown,
  defaultTag,
  hasTokenAccounts,
  onClose,
  onChanged,
  onViewLogs,
}: {
  autoDown: DoPoolAutoDownState;
  defaultTag: string;
  hasTokenAccounts: boolean;
  onClose: () => void;
  onChanged: () => void;
  onViewLogs: () => void;
}) {
  const initialMins = autoDown.countdownDurationMinutes ?? 60;
  const [hoursText, setHoursText] = useState(() => String(Math.floor(initialMins / 60)));
  const [minutesText, setMinutesText] = useState(() => String(initialMins % 60));

  const [fixedTimesEnabled, setFixedTimesEnabled] = useState(autoDown.fixedTimesEnabled);
  const [fixedTimes, setFixedTimes] = useState<string[]>(() => [...autoDown.fixedTimes]);
  const [timeInput, setTimeInput] = useState("23:30");

  const [includeTempMothers, setIncludeTempMothers] = useState(autoDown.includeTempMothers);
  const [removeImportedProxies, setRemoveImportedProxies] = useState(
    autoDown.removeImportedProxies,
  );
  const [busy, setBusy] = useState(false);
  const tick = useTick(true);

  const parsedCountdown = useMemo(() => {
    const hRaw = hoursText.trim();
    const mRaw = minutesText.trim();
    if ((hRaw !== "" && !/^\d+$/.test(hRaw)) || (mRaw !== "" && !/^\d+$/.test(mRaw))) {
      return { total: null, error: "小时与分钟均须为非负整数" };
    }
    const h = hRaw === "" ? 0 : Number(hRaw);
    const m = mRaw === "" ? 0 : Number(mRaw);
    if (!Number.isSafeInteger(h) || !Number.isSafeInteger(m) || h > 168 || m > MAX_COUNTDOWN_MINUTES) {
      return { total: null, error: "倒计时时长不能超过 7 天（168 小时）" };
    }
    const total = h * 60 + m;
    if (total < 1 || total > MAX_COUNTDOWN_MINUTES) {
      return { total: null, error: "倒计时总时长须在 1 分钟至 7 天之间" };
    }
    return { total, error: "" };
  }, [hoursText, minutesText]);

  const countdownPreviewTarget = useMemo(() => {
    void tick;
    if (parsedCountdown.total === null) return null;
    const nowMs = Date.now();
    const targetIso = new Date(nowMs + parsedCountdown.total * 60_000).toISOString();
    return formatLocalTargetTime(targetIso, nowMs, false);
  }, [parsedCountdown.total, tick]);

  const fixedTimeError =
    fixedTimesEnabled && fixedTimes.length === 0
      ? "启用固定时间自动停费前，请至少添加一个执行时间"
      : "";

  const scheduleDirty = useMemo(() => {
    if (fixedTimesEnabled !== autoDown.fixedTimesEnabled) return true;
    if (includeTempMothers !== autoDown.includeTempMothers) return true;
    if (removeImportedProxies !== autoDown.removeImportedProxies) return true;
    if (fixedTimes.length !== autoDown.fixedTimes.length) return true;
    return fixedTimes.some((t, idx) => t !== autoDown.fixedTimes[idx]);
  }, [
    fixedTimesEnabled,
    fixedTimes,
    includeTempMothers,
    removeImportedProxies,
    autoDown.fixedTimesEnabled,
    autoDown.fixedTimes,
    autoDown.includeTempMothers,
    autoDown.removeImportedProxies,
  ]);

  const draftNextFixedLabel = useMemo(() => {
    void tick;
    if (!fixedTimesEnabled || fixedTimes.length === 0) return null;
    const nowMs = Date.now();
    const next = computeNextLocalFixedTarget(fixedTimes, nowMs);
    return next ? formatLocalTargetTime(next.toISOString(), nowMs, false) : null;
  }, [fixedTimesEnabled, fixedTimes, tick]);

  const applyPresetMinutes = (minutes: number) => {
    setHoursText(String(Math.floor(minutes / 60)));
    setMinutesText(String(minutes % 60));
  };

  const addFixedTime = (raw: string) => {
    const normalized = normalizeFixedTimeSlot(raw);
    if (!normalized) {
      notify.warning("请输入有效的 24 小时制时间（例如 02:00 或 23:30）");
      return;
    }
    if (fixedTimes.includes(normalized)) {
      notify.info(`时间点 ${normalized} 已在列表中`);
      return;
    }
    if (fixedTimes.length >= MAX_FIXED_TIMES) {
      notify.warning(`固定时间最多设置 ${MAX_FIXED_TIMES} 个`);
      return;
    }
    const next = [...fixedTimes, normalized].sort();
    setFixedTimes(next);
    if (fixedTimes.length === 0 && !fixedTimesEnabled) {
      setFixedTimesEnabled(true);
    }
  };

  const removeFixedTime = (slot: string) => {
    const next = fixedTimes.filter((t) => t !== slot);
    setFixedTimes(next);
    if (next.length === 0 && fixedTimesEnabled) {
      setFixedTimesEnabled(false);
    }
  };

  const handleStartCountdown = async () => {
    if (parsedCountdown.total === null) {
      notify.warning(parsedCountdown.error || "请填写有效的倒计时时长");
      return;
    }
    setBusy(true);
    try {
      const updated = await agentCall("doPool.startAutoDownCountdown", {
        input: {
          durationMinutes: parsedCountdown.total,
          includeTempMothers,
          removeImportedProxies,
        },
      });
      const when = updated.countdownTargetAt
        ? formatLocalTargetTime(updated.countdownTargetAt)
        : formatDurationMinutesCn(parsedCountdown.total);
      notify.success(
        `已开启倒计时一键全删停费（${formatDurationMinutesCn(parsedCountdown.total)}后）`,
        `预计将于 ${when} 自动销毁全部受管实例停费`,
      );
      onChanged();
    } catch (e) {
      notify.error("开启倒计时停费失败", e);
    } finally {
      setBusy(false);
    }
  };

  const handleCancelCountdown = async () => {
    setBusy(true);
    try {
      await agentCall("doPool.cancelAutoDownCountdown", {});
      notify.info("已取消倒计时停费");
      onChanged();
    } catch (e) {
      notify.error("取消倒计时失败", e);
    } finally {
      setBusy(false);
    }
  };

  const handleSaveSchedule = async () => {
    if (fixedTimeError) {
      notify.warning(fixedTimeError);
      return;
    }
    setBusy(true);
    try {
      const updated = await agentCall("doPool.saveAutoDownSchedule", {
        input: {
          fixedTimesEnabled,
          fixedTimes,
          includeTempMothers,
          removeImportedProxies,
        },
      });
      setFixedTimesEnabled(updated.fixedTimesEnabled);
      setFixedTimes(updated.fixedTimes);
      setIncludeTempMothers(updated.includeTempMothers);
      setRemoveImportedProxies(updated.removeImportedProxies);
      if (updated.fixedTimesEnabled && updated.nextFixedAt) {
        notify.success(
          `已保存 ${updated.fixedTimes.length} 个每日定时停费时间`,
          `下次将于 ${formatLocalTargetTime(updated.nextFixedAt, Date.now(), false)} 自动全删停费`,
        );
      } else {
        notify.success("已保存定时停费配置");
      }
      onChanged();
    } catch (e) {
      notify.error("保存定时停费配置失败", e);
    } finally {
      setBusy(false);
    }
  };

  const lastStatusMeta = autoDown.lastStatus
    ? describeAutoDownStatus(autoDown.lastStatus)
    : null;

  return (
    <Dialog open onOpenChange={(o) => !o && !busy && onClose()}>
      <DialogContent className="max-w-2xl max-h-[88vh] flex flex-col">
        <DialogHeader>
          <DialogTitle>定时一键全删停费</DialogTitle>
          <DialogDescription>
            支持配置多个每日本地固定时间，或开启一次性倒计时自动销毁全部受管池实例（标签「{defaultTag}」），绝不误删母机快照。应用保持运行或最小化到托盘时自动生效。
          </DialogDescription>
        </DialogHeader>

        <div className="scroll-slim flex-1 overflow-y-auto space-y-4 py-1 pr-1">
          {!hasTokenAccounts && (
            <div className="flex items-start gap-2 rounded-control bg-warn-soft px-3 py-2 text-xs text-warn">
              <AlertTriangle className="size-4 shrink-0 mt-0.5" />
              <span>当前没有已配置 API Token 的 DO 账号；提前设置好的计划会在添加账号后生效，到点若仍无账号将自动跳过。</span>
            </div>
          )}

          {autoDown.waitingBusyRetry && (
            <div className="flex items-center gap-2 rounded-control border border-warn/40 bg-warn-soft px-3 py-2 text-xs text-warn">
              <Loader2 className="size-4 animate-spin shrink-0" />
              <span>已到达定时停费时间，正在等待当前 DO 任务结束后立即执行全删停费…</span>
            </div>
          )}

          {/* 模式 1：一次性倒计时 */}
          <section className="space-y-3 rounded-control border border-subtle bg-sunken/50 p-3.5">
            <div className="flex items-center justify-between gap-2">
              <span className="flex items-center gap-1.5 text-sm font-medium text-primary">
                <Timer className="size-4 text-accent" />
                倒计时执行（多久后一键全删停费）
              </span>
              {autoDown.countdownActive ? (
                <Badge variant="warn">倒计时运行中</Badge>
              ) : (
                <Badge variant="neutral">未开启</Badge>
              )}
            </div>

            {autoDown.countdownActive && autoDown.countdownTargetAt && (
              <div className="flex flex-wrap items-center justify-between gap-2 rounded-control border border-warn/30 bg-warn-soft px-3 py-2.5 text-xs text-warn">
                <div className="space-y-0.5">
                  <div className="flex items-center gap-2">
                    <span>剩余时间：</span>
                    <AutoDownCountdownText targetAt={autoDown.countdownTargetAt} />
                    {autoDown.countdownDurationMinutes ? (
                      <span className="text-secondary">
                        （定时 {formatDurationMinutesCn(autoDown.countdownDurationMinutes)}）
                      </span>
                    ) : null}
                  </div>
                  <div className="text-secondary tabular">
                    预计执行：{formatLocalTargetTime(autoDown.countdownTargetAt)}（到点执行一次后自动清除）
                  </div>
                </div>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  disabled={busy}
                  onClick={() => void handleCancelCountdown()}
                >
                  取消倒计时
                </Button>
              </div>
            )}

            <div className="flex flex-wrap items-center gap-1.5">
              <span className="text-xs text-muted mr-1">快捷时长：</span>
              {QUICK_DURATIONS.map((preset) => {
                const active = parsedCountdown.total === preset.minutes;
                return (
                  <Button
                    key={preset.minutes}
                    type="button"
                    size="sm"
                    variant={active ? "secondary" : "outline"}
                    disabled={busy}
                    onClick={() => applyPresetMinutes(preset.minutes)}
                  >
                    {preset.label}
                  </Button>
                );
              })}
            </div>

            <div className="flex flex-wrap items-end gap-3">
              <div className="w-28">
                <Field label="小时" hint="0–168">
                  <Input
                    aria-label="倒计时小时"
                    type="number"
                    min={0}
                    max={168}
                    className="tabular"
                    value={hoursText}
                    onChange={(e) => setHoursText(e.target.value)}
                  />
                </Field>
              </div>
              <div className="w-28">
                <Field label="分钟" hint="0–10080">
                  <Input
                    aria-label="倒计时分钟"
                    type="number"
                    min={0}
                    max={MAX_COUNTDOWN_MINUTES}
                    className="tabular"
                    value={minutesText}
                    onChange={(e) => setMinutesText(e.target.value)}
                  />
                </Field>
              </div>
              <Button
                type="button"
                variant={autoDown.countdownActive ? "outline" : "default"}
                disabled={busy || parsedCountdown.total === null}
                onClick={() => void handleStartCountdown()}
              >
                <Timer className="size-4" />
                {autoDown.countdownActive ? "重置并开启倒计时" : "开启倒计时"}
              </Button>
            </div>

            {parsedCountdown.error ? (
              <p role="alert" className="text-xs text-danger">
                {parsedCountdown.error}
              </p>
            ) : (
              countdownPreviewTarget && (
                <p className="text-xs text-secondary tabular">
                  开启后将于 <span className="font-medium text-primary">{countdownPreviewTarget}</span>
                  （{formatDurationMinutesCn(parsedCountdown.total!)}后）自动执行一次全删停费。
                </p>
              )
            )}
          </section>

          {/* 模式 2：多个每日本地固定时间 */}
          <section className="space-y-3 rounded-control border border-subtle bg-sunken/50 p-3.5">
            <div className="flex items-center justify-between gap-2">
              <span className="flex items-center gap-1.5 text-sm font-medium text-primary">
                <Clock className="size-4 text-accent" />
                多个固定时间停费（每日本地时间重复）
              </span>
              <div className="flex items-center gap-2">
                <span className="text-xs text-secondary">
                  {fixedTimesEnabled ? "已启用" : "已关闭"}
                </span>
                <Switch
                  aria-label="启用固定时间自动停费"
                  checked={fixedTimesEnabled}
                  disabled={busy}
                  onCheckedChange={setFixedTimesEnabled}
                />
              </div>
            </div>

            <div className="flex flex-wrap items-center gap-2">
              <Input
                aria-label="固定停费时间"
                type="time"
                className="w-36 font-mono tabular"
                value={timeInput}
                onChange={(e) => setTimeInput(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") {
                    e.preventDefault();
                    addFixedTime(timeInput);
                  }
                }}
              />
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={busy}
                onClick={() => addFixedTime(timeInput)}
              >
                <Plus className="size-3.5" />
                添加时间
              </Button>
              <div className="flex flex-wrap items-center gap-1 ml-1">
                <span className="text-xs text-muted">常用：</span>
                {QUICK_FIXED_TIMES.map((slot) => {
                  const exists = fixedTimes.includes(slot);
                  return (
                    <Button
                      key={slot}
                      type="button"
                      size="sm"
                      variant={exists ? "secondary" : "ghost"}
                      className="h-7 px-2 font-mono text-xs tabular"
                      disabled={busy || exists}
                      onClick={() => addFixedTime(slot)}
                    >
                      {slot}
                    </Button>
                  );
                })}
              </div>
            </div>

            {fixedTimes.length === 0 ? (
              <p className="rounded-control border border-dashed border-line px-3 py-2.5 text-xs text-muted">
                尚未添加固定时间点。点击上方「添加时间」或常用时间可设置多个每日自动全删停费时刻（最多 {MAX_FIXED_TIMES} 个）。
              </p>
            ) : (
              <div className="space-y-2">
                <div className="flex items-center justify-between text-xs text-secondary">
                  <span>已设置 {fixedTimes.length} 个每日停费时间点（本机时区）：</span>
                  <button
                    type="button"
                    className="text-muted hover:text-danger hover:underline"
                    disabled={busy}
                    onClick={() => {
                      setFixedTimes([]);
                      setFixedTimesEnabled(false);
                    }}
                  >
                    清空全部
                  </button>
                </div>
                <div className="flex flex-wrap gap-2">
                  {fixedTimes.map((slot) => (
                    <span
                      key={slot}
                      className="inline-flex items-center gap-1.5 rounded-chip border border-line bg-panel px-2.5 py-1 font-mono text-xs text-primary tabular"
                    >
                      <span>{slot}</span>
                      <button
                        type="button"
                        aria-label={`删除固定时间 ${slot}`}
                        className="text-muted hover:text-danger"
                        disabled={busy}
                        onClick={() => removeFixedTime(slot)}
                      >
                        <X className="size-3.5" />
                      </button>
                    </span>
                  ))}
                </div>
              </div>
            )}

            {fixedTimeError ? (
              <p role="alert" className="text-xs text-danger">
                {fixedTimeError}
              </p>
            ) : draftNextFixedLabel ? (
              <p className="text-xs text-secondary tabular">
                下次固定时间执行：<span className="font-medium text-primary">{draftNextFixedLabel}</span>
                {scheduleDirty ? "（保存后生效）" : ""}
              </p>
            ) : (
              <p className="text-xs text-muted">
                固定时间与倒计时互不冲突，可单独使用或同时开启（例如每日凌晨兜底停费 + 临时倒计时）。
              </p>
            )}
          </section>

          {/* 定时停费执行选项 */}
          <section className="space-y-2 rounded-control border border-subtle bg-sunken/50 p-3">
            <div className="text-xs font-medium text-primary">到点执行选项</div>
            <Check
              label="同时清理残留临时母机（vpn-mother-tmp；若正在构建母机快照会自动等待结束后再执行）"
              checked={includeTempMothers}
              set={setIncludeTempMothers}
              disabled={busy}
            />
            <Check
              label="自动清理本程序「代理节点」中对应且未被引用的导入节点"
              checked={removeImportedProxies}
              set={setRemoveImportedProxies}
              disabled={busy}
            />
            <p className="text-[11px] text-muted">
              若到点时恰好正在同步、批量拉起或构建快照，将自动等待冲突任务释放后立即补执行（最长等待 15 分钟），并在销毁 5 秒后自动复核归零。
            </p>
          </section>

          {/* 最近一次定时执行记录 */}
          {autoDown.lastTriggeredAt && (
            <section className="space-y-1.5 rounded-control border border-subtle bg-panel px-3 py-2.5 text-xs">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="flex items-center gap-2 font-medium text-primary">
                  <span>最近一次定时触发</span>
                  {lastStatusMeta && (
                    <Badge variant={lastStatusMeta.variant}>{lastStatusMeta.label}</Badge>
                  )}
                  {autoDown.lastTriggerLabel && (
                    <span className="text-secondary font-normal">
                      {autoDown.lastTriggerLabel}
                    </span>
                  )}
                </span>
                <div className="flex items-center gap-2">
                  <span className="text-muted tabular">
                    {new Date(autoDown.lastTriggeredAt).toLocaleString()}
                  </span>
                  {autoDown.lastRunId && (
                    <Button
                      type="button"
                      size="sm"
                      variant="ghost"
                      className="h-6 px-2 text-xs"
                      onClick={onViewLogs}
                    >
                      <Terminal className="size-3" />
                      查看日志
                    </Button>
                  )}
                </div>
              </div>
              {autoDown.lastSummary && (
                <p className="break-words text-secondary">{autoDown.lastSummary}</p>
              )}
            </section>
          )}
        </div>

        <DialogFooter className="flex-wrap items-center justify-between gap-2 sm:justify-between">
          <span className="text-xs text-warn">
            {scheduleDirty ? "固定时间或执行选项有未保存修改" : ""}
          </span>
          <div className="flex items-center gap-2">
            <Button variant="outline" onClick={onClose} disabled={busy}>
              关闭
            </Button>
            <Button
              onClick={() => void handleSaveSchedule()}
              disabled={busy || Boolean(fixedTimeError)}
            >
              {busy ? "保存中…" : "保存固定时间与选项"}
            </Button>
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
