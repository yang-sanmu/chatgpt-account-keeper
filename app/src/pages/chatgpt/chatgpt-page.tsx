import { Page, PageBody, PageHeader } from "@/components/layout/page";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { StatusDot } from "@/components/ui/status-dot";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { useKeeperStore, type GptSubTab } from "@/store/keeperStore";
import { useNav, useSchedulerControls } from "@/store/selectors";
import { AccountsContent } from "@/pages/accounts/accounts-page";
import { GroupsSection } from "@/pages/proxies/groups-section";
import { ConversationsContent } from "@/pages/conversations/conversations-page";
import { HistoryContent } from "@/pages/history/history-page";
import { GptSettingsContent } from "./gpt-settings-content";
import {
  FolderGit2,
  History,
  MessageSquare,
  Play,
  SlidersHorizontal,
  Users,
} from "lucide-react";

const GPT_TABS: readonly GptSubTab[] = [
  "accounts",
  "groups",
  "conversations",
  "history",
  "settings",
];

function isGptSubTab(value: string): value is GptSubTab {
  return (GPT_TABS as readonly string[]).includes(value);
}

export function ChatGptPage() {
  const { gptTab, setGptTab } = useNav();
  const { scheduler, running, starting, start, stop } = useSchedulerControls();
  const accountCount = useKeeperStore((s) => s.accountIds.length);
  const groupCount = useKeeperStore((s) => s.groups.length);
  const conversationCount = useKeeperStore((s) => Object.keys(s.conversations).length);
  const managedAccountCount = Object.keys(scheduler.accounts).length;

  return (
    <Page>
      <PageHeader
        title="ChatGPT"
        description="集中管理 ChatGPT 账号、账号分组、会话策略、运行历史与后台调度配置"
      >
        <div className="flex items-center gap-2 rounded-control border border-subtle bg-panel px-2.5 py-1.5 text-xs">
          <StatusDot
            status={running ? "ok" : "disabled"}
            label={running ? "调度运行中" : "调度已停止"}
          />
          {managedAccountCount > 0 && (
            <span className="text-muted tabular">({managedAccountCount} 托管)</span>
          )}
        </div>
        <Button
          variant={running ? "outline" : "default"}
          size="sm"
          disabled={starting}
          className="gap-1.5"
          onClick={() => (running ? stop() : start())}
          aria-label={running ? "停止调度" : "启动调度"}
        >
          {running ? (
            <>
              <span className="size-2 rounded-full bg-ok animate-pulse shrink-0" />
              <span>停止调度</span>
            </>
          ) : (
            <>
              <Play className="size-3.5 shrink-0" />
              <span>启动调度</span>
            </>
          )}
        </Button>
      </PageHeader>

      <Tabs
        value={gptTab}
        onValueChange={(value) => {
          if (isGptSubTab(value)) setGptTab(value);
        }}
        className="flex min-h-0 flex-1 flex-col overflow-hidden"
      >
        <TabsList className="mb-4 max-w-full shrink-0 self-start overflow-x-auto">
          <TabsTrigger value="accounts" className="gap-1.5">
            <Users className="size-3.5" />
            <span>账号</span>
            {accountCount > 0 && (
              <Badge variant="neutral" className="ml-0.5 h-4 px-1.5 text-2xs tabular-nums leading-none">
                {accountCount}
              </Badge>
            )}
          </TabsTrigger>
          <TabsTrigger value="groups" className="gap-1.5">
            <FolderGit2 className="size-3.5" />
            <span>账号分组</span>
            {groupCount > 0 && (
              <Badge variant="neutral" className="ml-0.5 h-4 px-1.5 text-2xs tabular-nums leading-none">
                {groupCount}
              </Badge>
            )}
          </TabsTrigger>
          <TabsTrigger value="conversations" className="gap-1.5">
            <MessageSquare className="size-3.5" />
            <span>会话策略</span>
            {conversationCount > 0 && (
              <Badge variant="neutral" className="ml-0.5 h-4 px-1.5 text-2xs tabular-nums leading-none">
                {conversationCount}
              </Badge>
            )}
          </TabsTrigger>
          <TabsTrigger value="history" className="gap-1.5">
            <History className="size-3.5" />
            <span>运行历史</span>
          </TabsTrigger>
          <TabsTrigger value="settings" className="gap-1.5">
            <SlidersHorizontal className="size-3.5" />
            <span>配置</span>
          </TabsTrigger>
        </TabsList>

        <TabsContent
          value="accounts"
          className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden data-[state=inactive]:hidden"
        >
          <AccountsContent />
        </TabsContent>

        <TabsContent
          value="groups"
          className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden data-[state=inactive]:hidden"
        >
          <PageBody className="pb-20">
            <GroupsSection />
          </PageBody>
        </TabsContent>

        <TabsContent
          value="conversations"
          className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden data-[state=inactive]:hidden"
        >
          <ConversationsContent />
        </TabsContent>

        <TabsContent
          value="history"
          className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden data-[state=inactive]:hidden"
        >
          <HistoryContent />
        </TabsContent>

        <TabsContent
          value="settings"
          className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden data-[state=inactive]:hidden"
        >
          <GptSettingsContent />
        </TabsContent>
      </Tabs>
    </Page>
  );
}
