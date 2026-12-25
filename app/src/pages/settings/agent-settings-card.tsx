import { useEffect, useRef, useState } from "react";
import { useAgentSettings } from "@/store/selectors";
import { Card, CardContent, CardDescription, CardFooter, CardHeader, CardTitle } from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import { Button } from "@/components/ui/button";
import { AgentSettings } from "@/ipc/types";
import { Loader2 } from "lucide-react";

type GptAgentDraft = Pick<
  AgentSettings,
  | "intervalMinutes"
  | "jitterMinutes"
  | "statusCheckMinutes"
  | "openPageTimeoutMinutes"
  | "statusCheckEnabled"
  | "promoCheckEnabled"
  | "scheduledPromoCheckEnabled"
  | "headless"
  | "statusCheckOnStartup"
>;

function pickGptSettings(settings: AgentSettings): GptAgentDraft {
  return {
    intervalMinutes: settings.intervalMinutes,
    jitterMinutes: settings.jitterMinutes,
    statusCheckMinutes: settings.statusCheckMinutes,
    openPageTimeoutMinutes: settings.openPageTimeoutMinutes,
    statusCheckEnabled: settings.statusCheckEnabled,
    promoCheckEnabled: settings.promoCheckEnabled,
    scheduledPromoCheckEnabled: settings.scheduledPromoCheckEnabled,
    headless: settings.headless,
    statusCheckOnStartup: settings.statusCheckOnStartup,
  };
}

export function AgentSettingsCard() {
  const { settings, update } = useAgentSettings();
  const [draft, setDraft] = useState<GptAgentDraft | null>(null);
  const draftRef = useRef<GptAgentDraft | null>(null);
  const lastSyncedJsonRef = useRef<string | null>(null);
  const [saving, setSaving] = useState(false);

  // 必须声明在下面的同步 effect 之前：同一次提交里它先跑，同步 effect 读到的才是本次渲染的草稿。
  useEffect(() => {
    draftRef.current = draft;
  });

  // 只在还没有草稿，或草稿尚未被用户改动时，同步服务端最新值。
  //
  // 不能在用户已修改草稿时覆盖：settings.changed 事件会在别处改配置时到达，
  // 覆盖等于把刚输入的内容清掉；而在用户未改动时同步，可避免外部刷新制造假脏态。
  //
  // 判断放在 effect 里而不是 setDraft 的 updater 里：updater 必须是纯函数，StrictMode
  // 会调用两次，在里面改 ref 会让第二次调用误判为「已被用户修改」，吞掉这次同步。
  useEffect(() => {
    if (!settings) return;
    const incoming = pickGptSettings(settings);
    const incomingJson = JSON.stringify(incoming);
    const synced = lastSyncedJsonRef.current;
    if (incomingJson === synced) return;
    const current = draftRef.current;
    if (current === null || JSON.stringify(current) === synced) {
      lastSyncedJsonRef.current = incomingJson;
      draftRef.current = incoming;
      setDraft(incoming);
    }
  }, [settings]);

  if (!draft) {
    return (
      <Card>
        <CardHeader>
          <CardTitle>调度与巡检配置</CardTitle>
          <CardDescription>配置 ChatGPT 自动任务调度器、巡检优惠与浏览器运行时行为。</CardDescription>
        </CardHeader>
        <CardContent className="flex items-center justify-center py-8 text-muted">
          <Loader2 className="size-6 animate-spin" />
        </CardContent>
      </Card>
    );
  }

  const baseline = settings ? pickGptSettings(settings) : null;
  const isDirty = baseline !== null && JSON.stringify(draft) !== JSON.stringify(baseline);

  const errors = {
    intervalMinutes: draft.intervalMinutes < 1 ? "最小值为 1 分钟" : null,
    jitterMinutes: draft.jitterMinutes < 0 ? "不能为负数" : null,
    statusCheckMinutes: draft.statusCheckMinutes < 1 ? "最小值为 1 分钟" : null,
    openPageTimeoutMinutes: draft.openPageTimeoutMinutes < 0 ? "不能为负数" : null,
  };
  const hasErrors = Object.values(errors).some((e) => e !== null);

  /// 数字字段的受控更新。
  ///
  /// 空串必须原样保留而不是折成 0：Number("") === 0，而「调度间隔 0 分钟」是个会让调度器
  /// 不停拉起 Chrome 的值。这里在清空时不动草稿，等用户敲进数字再更新。
  const setNumber = (field: keyof GptAgentDraft, raw: string) => {
    if (raw.trim() === "") return;
    const value = Number(raw);
    if (!Number.isFinite(value)) return;
    setDraft({ ...draft, [field]: value });
  };

  const handleSave = async () => {
    if (hasErrors) return;
    setSaving(true);
    try {
      await update(draft);
      lastSyncedJsonRef.current = JSON.stringify(draft);
    } catch {
      // 失败提示已由 store 发出（带稳定错误码）。草稿保持不动，用户可以直接改一改重试。
    } finally {
      setSaving(false);
    }
  };

  const handleDiscard = () => {
    if (settings) {
      const reset = pickGptSettings(settings);
      lastSyncedJsonRef.current = JSON.stringify(reset);
      setDraft(reset);
    }
  };

  return (
    <Card>
      <CardHeader>
        <CardTitle>调度与巡检配置</CardTitle>
        <CardDescription>配置 ChatGPT 自动任务调度器、巡检优惠与浏览器运行时行为。修改后需保存。</CardDescription>
      </CardHeader>
      <CardContent className="space-y-6">
        <div className="grid grid-cols-1 md:grid-cols-2 gap-6">
          <div className="space-y-2">
            <Label htmlFor="agent-interval">调度间隔 (分钟)</Label>
            <Input
              id="agent-interval"
              type="number"
              min={1}
              value={draft.intervalMinutes}
              onChange={(e) => setNumber("intervalMinutes", e.target.value)}
            />
            {errors.intervalMinutes ? (
              <p className="text-xs text-danger">{errors.intervalMinutes}</p>
            ) : (
              <p className="text-xs text-secondary">调度器每隔多久运行一轮。建议 5-15 分钟。</p>
            )}
          </div>
          <div className="space-y-2">
            <Label htmlFor="agent-jitter">随机抖动 (分钟)</Label>
            <Input
              id="agent-jitter"
              type="number"
              min={0}
              value={draft.jitterMinutes}
              onChange={(e) => setNumber("jitterMinutes", e.target.value)}
            />
            {errors.jitterMinutes ? (
              <p className="text-xs text-danger">{errors.jitterMinutes}</p>
            ) : (
              <p className="text-xs text-secondary">为每次任务添加随机延迟，避免固定特征。建议 1-5 分钟。</p>
            )}
          </div>
          <div className="space-y-2">
            <Label htmlFor="agent-status-check">状态检查间隔 (分钟)</Label>
            <Input
              id="agent-status-check"
              type="number"
              min={1}
              value={draft.statusCheckMinutes}
              onChange={(e) => setNumber("statusCheckMinutes", e.target.value)}
            />
            {errors.statusCheckMinutes ? (
              <p className="text-xs text-danger">{errors.statusCheckMinutes}</p>
            ) : (
              <p className="text-xs text-secondary">自动检查账号状态（如封禁或掉线）的频率。建议 60-120 分钟。</p>
            )}
          </div>
          <div className="space-y-2">
            <Label htmlFor="agent-open-page-timeout">页面加载超时 (分钟)</Label>
            <Input
              id="agent-open-page-timeout"
              type="number"
              min={0}
              value={draft.openPageTimeoutMinutes}
              onChange={(e) => setNumber("openPageTimeoutMinutes", e.target.value)}
            />
            {errors.openPageTimeoutMinutes ? (
              <p className="text-xs text-danger">{errors.openPageTimeoutMinutes}</p>
            ) : (
              <p className="text-xs text-secondary">
                限制手动打开页面时的最大时长。设为 0 表示不限制，需手动关闭。
              </p>
            )}
          </div>
        </div>

        <div className="flex flex-col gap-4 pt-2">
          {([
            ["statusCheckEnabled", "自动巡检状态", "按状态检查间隔自动检查账号，默认关闭。"],
            ["promoCheckEnabled", "自动获取优惠资格", "检查账号状态时同步查询优惠资格，默认关闭。"],
            ["scheduledPromoCheckEnabled", "自动调度时获取优惠资格", "自动调度复用本次浏览器会话查询优惠资格，默认开启。"],
          ] as const).map(([key, title, description]) => (
            <div key={key} className="flex items-center justify-between">
              <div className="space-y-0.5"><Label htmlFor={key}>{title}</Label><p className="text-xs text-secondary">{description}</p></div>
              <Switch
                id={key}
                checked={draft[key] === true}
                onCheckedChange={(checked) => setDraft({ ...draft, [key]: checked })}
              />
            </div>
          ))}
          <div className="flex items-center justify-between">
            <div className="space-y-0.5">
              <Label htmlFor="agent-headless">无头模式 (Headless)</Label>
              <p className="text-xs text-secondary">后台自动任务时不显示浏览器窗口。</p>
            </div>
            <Switch
              id="agent-headless"
              checked={draft.headless}
              onCheckedChange={(checked) => setDraft({ ...draft, headless: checked })}
            />
          </div>
          <div className="flex items-center justify-between">
            <div className="space-y-0.5">
              <Label htmlFor="agent-status-on-startup">启动时检查所有账号状态</Label>
              <p className="text-xs text-secondary">在应用启动后，批量检测未确认状态的账号。</p>
            </div>
            <Switch
              id="agent-status-on-startup"
              checked={draft.statusCheckOnStartup}
              onCheckedChange={(checked) => setDraft({ ...draft, statusCheckOnStartup: checked })}
            />
          </div>
        </div>
      </CardContent>
      <CardFooter className="justify-end gap-2 border-t border-subtle pt-4">
        <Button variant="outline" onClick={handleDiscard} disabled={!isDirty || saving}>
          放弃修改
        </Button>
        <Button onClick={handleSave} disabled={!isDirty || hasErrors || saving}>
          {saving && <Loader2 className="mr-2 h-4 w-4 animate-spin" />}
          保存设置
        </Button>
      </CardFooter>
    </Card>
  );
}
