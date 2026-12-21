import { memo, useCallback, useEffect, useRef, useState } from "react";
import {
  Plus,
  RefreshCw,
  Server,
  Settings2,
  CopyPlus,
  Trash2,
  Activity,
  ScanQrCode,
} from "lucide-react";
import { Page, PageBody, PageHeader } from "@/components/layout/page";
import { Button } from "@/components/ui/button";
import { Tabs, TabsTrigger, TabsList } from "@/components/ui/tabs";
import { useNav } from "@/store/selectors";
import { agentCall, subscribeTauriEvents } from "@/ipc/bridge";
import type { VpsList, VpsConfig, VpsNode } from "@/ipc/coreBindings";
import { notify } from "@/lib/notify";
import { VpsWizardDialog } from "./vps-wizard-dialog";
import { VpsManualGuidePanel } from "./vps-manual-guide-panel";
import { VpsArtifactsDrawer } from "./vps-artifacts-drawer";
import {
  Check,
  Confirm,
  Results,
  attempt,
  defaults,
  panel,
  cloneConfig,
} from "./shared";

const statuses: Record<string, string> = {
  untested: "未测试",
  draft: "草稿",
  deploying: "部署中",
  deployed: "已部署",
  interrupted: "已中断",
  failed: "失败",
  clean: "通过",
  warning: "警告",
  passed: "通过",
  partial: "部分通过",
  not_imported: "未导入",
  imported: "已导入",
  outdated: "待更新",
};
type Task = "edit" | "clone" | "diagnose" | "remove" | "artifacts" | "import";
const VpsCard = memo(function VpsCard({
  node: n,
  busy,
  act,
}: {
  node: VpsNode;
  busy: boolean;
  act: (task: Task) => void;
}) {
  const { setNav } = useNav();
  const c = n.config;
  const labels = [
    ["部署", n.deployStatus],
    ["验机", n.probeStatus],
    ["复验", n.verifyStatus],
    ["代理", n.proxyImportStatus],
  ] as const;
  return (
    <article className={panel + " flex flex-col gap-3"}>
      <div className="flex items-center justify-between gap-3">
        <div className="min-w-0">
          <h2 className="truncate text-base font-semibold">{c.tag}</h2>
          <p className="truncate font-mono text-xs text-secondary">
            {c.host}:{c.sshPort}{" "}
            {n.singBoxVersion && " · sing-box " + n.singBoxVersion}
          </p>
        </div>
        <div className="flex gap-1">
          <Button
            aria-label="编辑和查看日志"
            title="编辑和查看日志"
            variant="ghost"
            size="icon-sm"
            onClick={() => act("edit")}
          >
            <Settings2 />
          </Button>
          <Button
            aria-label="删除 VPS"
            variant="ghost"
            disabled={busy}
            size="icon-sm"
            onClick={() => act("remove")}
          >
            <Trash2 />
          </Button>
        </div>
      </div>
      <div className="grid grid-cols-4 gap-1 rounded-control bg-sunken px-3 py-2 text-xs">
        {labels.map(([label, s]) => (
          <div key={label} className="space-y-1">
            <p className="text-muted">{label}</p>
            <p
              className={
                ["passed", "clean", "deployed", "imported"].includes(s)
                  ? "text-ok"
                  : s === "failed"
                    ? "text-danger"
                    : [
                          "partial",
                          "interrupted",
                          "warning",
                          "outdated",
                        ].includes(s)
                      ? "text-warn"
                      : "text-secondary"
              }
            >
              {statuses[s] ?? s}
            </p>
          </div>
        ))}
      </div>
      <div className="space-y-1 text-xs text-secondary tabular">
        <p>
          VLESS · TCP {c.vlessPort}　Hy2 · UDP {c.hy2Port}
        </p>
        <p className="break-all">SNI · {c.sniDomain}</p>
        {n.lastVerifyAt && (
          <p>最近复验 · {new Date(n.lastVerifyAt).toLocaleString()}</p>
        )}
      </div>
      <Results node={n} />
      <div className="mt-auto flex flex-wrap gap-1 border-t border-subtle pt-3">
        <Button
          size="sm"
          variant={n.hasCredentials ? "outline" : "default"}
          onClick={() => act("edit")}
        >
          {busy ? "查看进度" : n.hasCredentials ? "管理与日志" : "继续部署"}
        </Button>
        {n.hasCredentials && (
          <>
            <Button size="sm" disabled={busy} onClick={() => act("import")}>
              {n.proxyImportStatus === "imported" ? "更新代理" : "导入代理"}
            </Button>
            <Button
              size="sm"
              variant="outline"
              onClick={() => act("artifacts")}
            >
              <ScanQrCode />
              交付配置
            </Button>
            <Button
              variant="ghost"
              size="sm"
              disabled={busy}
              onClick={() =>
                attempt(() =>
                  agentCall("vps.verify", {
                    input: {
                      id: n.id,
                      testTls: false,
                      systemSsh: false,
                      allowWarning: false,
                      cleanupRemote: false,
                      ephemeralSshSecret: null,
                    },
                  }),
                )
              }
            >
              重新复验
            </Button>
            <Button
              size="sm"
              variant="ghost"
              disabled={busy}
              onClick={() => act("clone")}
            >
              <CopyPlus />
              换机克隆
            </Button>
          </>
        )}
        <Button
          size="sm"
          variant="ghost"
          disabled={busy}
          onClick={() => act("diagnose")}
        >
          <Activity />
          远程体检
        </Button>
        {(n.vlessId || n.hy2Id) && (
          <Button variant="ghost" size="sm" onClick={() => setNav("proxies")}>
            分组与代理
          </Button>
        )}
      </div>
    </article>
  );
});

function ImportDialog({ node, close }: { node: VpsNode; close: () => void }) {
  const [replaceSource, setReplace] = useState(false);
  const [vless, setVless] = useState(true);
  const [hy2, setHy2] = useState(true);
  return (
    <Confirm
      title={"导入 " + node.config.tag + " 到分组与代理"}
      label={replaceSource ? "确认接管原分组" : "确认导入"}
      onCancel={close}
      onConfirm={async () => {
        await agentCall("vps.importToProxies", {
          input: { id: node.id, replaceSource, vless, hy2 },
        });
      }}
    >
      <p>
        客户端 UUID 和 Hy2 密码会随普通代理配置明文保存在本机。服务端私钥和 SSH
        凭据不会导入。
      </p>
      <Check
        label="VLESS · Reality"
        checked={vless}
        set={setVless}
        disabled={replaceSource || !hy2}
      />
      <Check
        label="Hysteria2"
        checked={hy2}
        set={setHy2}
        disabled={replaceSource || !vless}
      />
      {node.config.cloneSourceId && !node.vlessId && !node.hy2Id && (
        <>
          <Check
            label="替换旧机，接管原代理 ID 与分组绑定"
            checked={replaceSource}
            set={(b) => {
              setReplace(b);
              setVless(true);
              setHy2(true);
            }}
            disabled={node.verifyStatus !== "passed"}
          />
          <p className="text-warn">
            {node.verifyStatus === "passed"
              ? "不勾选将新增副本。接管后旧机仍在运行，请自行安排下线。"
              : "仅在复验通过后可接管原分组。当前只能新增副本。"}
          </p>
        </>
      )}
    </Confirm>
  );
}

export function VpsDeployPage() {
  const { setNav } = useNav();
  const [mode, setMode] = useState("auto");
  const [list, setList] = useState<VpsList | null>(null);
  const [error, setError] = useState(false);
  const [wizard, setWizard] = useState<{
    config: VpsConfig;
    purpose: "deploy" | "diagnose";
  } | null>(null);
  const [selected, select] = useState<{ task: Task; id: string } | null>(null);
  const [removeProxies, setRemove] = useState(false);
  const [logs, setLogs] = useState<Record<string, string[]>>({});
  const latest = useRef(0);
  const runIds = useRef<Record<string, string>>({});
  const refresh = useCallback(async () => {
    const seq = ++latest.current;
    try {
      const data = await agentCall("vps.list", {});
      if (seq === latest.current) {
        setList(data);
        setError(false);
      }
    } catch (e) {
      setError(true);
      notify.error("读取 VPS 列表失败", e);
    }
  }, []);
  useEffect(() => {
    let live = true;
    void refresh();
    const subscription = subscribeTauriEvents({
      onAgentEvent: (e) => {
        if (!live) return;
        if (e.name === "vps.changed") void refresh();
        if (e.name === "vps.log") {
          const { vpsId, runId, line } = e.payload;
          const same = runIds.current[vpsId] === runId;
          runIds.current[vpsId] = runId;
          setLogs((old) => ({
            ...old,
            [vpsId]: [...(same ? (old[vpsId] ?? []) : []), line].slice(-1000),
          }));
        }
      },
    }).catch(() => []);
    return () => {
      live = false;
      void subscription.then((fns) => fns.forEach((fn) => fn()));
    };
  }, [refresh]);
  const active = list?.active.length ?? 0;
  useEffect(() => {
    if (!active) return;
    const t = setInterval(() => void refresh(), 4000);
    return () => clearInterval(t);
  }, [active, refresh]);
  const env = list?.environment;
  const current = list?.nodes.find((n) => n.id === selected?.id);
  const close = () => select(null);
  const add = () => setWizard({ config: defaults, purpose: "deploy" });
  return (
    <Page>
      <PageHeader
        title="VPS 自建节点"
        description="部署双协议节点，检查连接并在换机时保留分组绑定。"
      >
        <Button
          size="icon"
          variant="outline"
          aria-label="刷新 VPS 列表"
          onClick={() => void refresh()}
        >
          <RefreshCw />
        </Button>
        {mode === "auto" && (
          <Button disabled={!list} onClick={add}>
            <Plus />
            新增 VPS
          </Button>
        )}
      </PageHeader>
      <div className="mb-4 flex flex-wrap items-center justify-between gap-2">
        <Tabs value={mode} onValueChange={setMode}>
          <TabsList>
            <TabsTrigger value="auto">SSH 自动部署</TabsTrigger>
            <TabsTrigger value="manual">手动命令与排错</TabsTrigger>
          </TabsList>
        </Tabs>
        {env && (
          <Button variant="ghost" size="sm" onClick={() => setNav("network")}>
            <span
              className={
                env.outboundInterfaceWarning ? "text-warn" : "text-secondary"
              }
            >
              {env.tunConflict.detected ? "检测到 TUN" : "未检测到 TUN"} ·{" "}
              {env.effectiveOutboundInterface ??
                (env.tunConflict.detected ? "未选择物理网卡" : "系统直连")}
            </span>
            <Settings2 />
          </Button>
        )}
      </div>
      <PageBody>
        {mode === "manual" ? (
          <VpsManualGuidePanel />
        ) : (
          <>
            {env?.outboundInterfaceWarning && (
              <button
                className="mb-3 w-full rounded-control bg-warn-soft p-3 text-left text-xs text-warn"
                onClick={() => setNav("network")}
              >
                {env.outboundInterfaceWarning} · 去网络配置
              </button>
            )}
            {!list ? (
              <p className="text-secondary">
                {error ? "读取失败，请点击刷新" : "读取本机网络环境…"}
              </p>
            ) : !list.nodes.length ? (
              <div className="flex min-h-72 flex-col items-center justify-center gap-3 rounded-panel border border-dashed border-line bg-panel px-6 text-center">
                <Server className="size-8 text-muted" />
                <h2 className="text-base font-medium">还没有自建节点</h2>
                <p className="max-w-md text-sm leading-6 text-secondary">
                  准备一台可通过 SSH 连接的 Debian 或 Ubuntu
                  主机。先检查网络，再决定是否安装 sing-box。
                </p>
                <Button variant="outline" onClick={add}>
                  配置第一台 VPS
                </Button>
              </div>
            ) : (
              <div className="grid grid-cols-[repeat(auto-fill,minmax(min(100%,360px),1fr))] gap-4">
                {list.nodes.map((n) => (
                  <VpsCard
                    key={n.id}
                    node={n}
                    busy={list.active.includes(n.id)}
                    act={(task) => {
                      if (
                        task === "edit" ||
                        task === "clone" ||
                        task === "diagnose"
                      )
                        setWizard({
                          config: task === "clone" ? cloneConfig(n) : n.config,
                          purpose: task === "diagnose" ? "diagnose" : "deploy",
                        });
                      else {
                        setRemove(false);
                        select({ task, id: n.id });
                      }
                    }}
                  />
                ))}
              </div>
            )}
          </>
        )}
      </PageBody>
      {wizard && list && (
        <VpsWizardDialog
          initial={wizard.config}
          purpose={wizard.purpose}
          list={list}
          close={() => setWizard(null)}
          refresh={refresh}
          logs={logs}
        />
      )}
      {current && selected?.task === "artifacts" && (
        <VpsArtifactsDrawer node={current} close={close} />
      )}
      {current && selected?.task === "import" && (
        <ImportDialog node={current} close={close} />
      )}
      {current && selected?.task === "remove" && (
        <Confirm
          title={"删除 " + current.config.tag + "？"}
          label="删除本机记录"
          onCancel={close}
          onConfirm={async () => {
            await agentCall("vps.remove", { id: current.id, removeProxies });
            await refresh();
          }}
        >
          <p>
            本地部署凭据和运行记录将被删除，不会销毁云主机或停止远端服务。已复制的文件与剪贴板内容仍会保留。
          </p>
          {(current.vlessId || current.hy2Id) && (
            <Check
              label="同时删除关联的自定义代理节点"
              checked={removeProxies}
              set={setRemove}
            />
          )}
        </Confirm>
      )}
    </Page>
  );
}
