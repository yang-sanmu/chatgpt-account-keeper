import { Page, PageBody, PageHeader } from "@/components/layout/page";
import { DesktopSettingsCard } from "./desktop-settings-card";
import { ProfileMaintenanceCard } from "./profile-maintenance-card";
import { AboutCard } from "./about-card";

export function SettingsPage() {
  return (
    <Page>
      <PageHeader
        title="设置"
        description="管理客户端桌面偏好、维护策略与版本信息。ChatGPT 专属调度与接码配置已收拢至「ChatGPT → 配置」。"
      />
      <PageBody className="flex flex-col gap-6 pb-20">
        <DesktopSettingsCard />
        <ProfileMaintenanceCard />
        <AboutCard />
      </PageBody>
    </Page>
  );
}
