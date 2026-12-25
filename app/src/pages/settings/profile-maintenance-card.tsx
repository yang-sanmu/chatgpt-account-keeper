import { useState } from "react";
import { useAgentSettings, useConnectionStatus } from "@/store/selectors";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { Loader2 } from "lucide-react";

export function ProfileMaintenanceCard() {
  const { settings, update } = useAgentSettings();
  const { connection } = useConnectionStatus();
  const [saving, setSaving] = useState(false);

  const handleToggle = async (checked: boolean) => {
    setSaving(true);
    try {
      await update({ profileAutoCleanEnabled: checked });
    } catch {
      // 失败提示已由 store 统一发出。
    } finally {
      setSaving(false);
    }
  };

  return (
    <Card>
      <CardHeader>
        <CardTitle>浏览器维护</CardTitle>
        <CardDescription>控制本地浏览器 Profile 缓存的后台自动维护行为，修改后立即生效。</CardDescription>
      </CardHeader>
      <CardContent>
        {!settings ? (
          <div className="flex items-center justify-center py-4 text-muted">
            <Loader2 className="size-5 animate-spin" />
          </div>
        ) : (
          <div className="flex items-center justify-between gap-4">
            <div className="space-y-0.5">
              <Label htmlFor="settings-auto-clean-profile">自动清理 Profile 缓存</Label>
              <p className="text-xs text-secondary">
                后台自动检查并清理超出预算的浏览器缓存，默认关闭。
              </p>
            </div>
            <Switch
              id="settings-auto-clean-profile"
              checked={settings.profileAutoCleanEnabled}
              disabled={!connection.connected || saving}
              onCheckedChange={(checked) => void handleToggle(checked)}
            />
          </div>
        )}
      </CardContent>
    </Card>
  );
}
