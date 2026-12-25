import { PageBody } from "@/components/layout/page";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { useDesktopSettings } from "@/store/selectors";
import { AgentSettingsCard } from "@/pages/settings/agent-settings-card";
import { MailSettingsCard } from "@/pages/settings/mail-settings-card";

function GptSchedulerStartupCard() {
  const { settings, update } = useDesktopSettings();

  return (
    <Card>
      <CardHeader>
        <CardTitle>调度自启偏好</CardTitle>
        <CardDescription>控制应用启动时是否自动开启 ChatGPT 后台调度器，修改后立即生效。</CardDescription>
      </CardHeader>
      <CardContent>
        <div className="flex items-center justify-between gap-4">
          <div className="space-y-0.5">
            <Label htmlFor="gpt-auto-start-scheduler">启动后自动开始调度</Label>
            <p className="text-xs text-secondary">应用启动并完成核心初始化后，自动启动 ChatGPT 任务调度器。</p>
          </div>
          <Switch
            id="gpt-auto-start-scheduler"
            checked={settings.autoStartScheduler}
            onCheckedChange={(checked) => {
              void update({ autoStartScheduler: checked }).catch(() => {});
            }}
          />
        </div>
      </CardContent>
    </Card>
  );
}

export function GptSettingsContent() {
  return (
    <PageBody className="flex flex-col gap-6 pb-20">
      <GptSchedulerStartupCard />
      <AgentSettingsCard />
      <MailSettingsCard />
    </PageBody>
  );
}
