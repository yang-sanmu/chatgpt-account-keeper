import { useEffect, useMemo, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import {
  Sheet,
  SheetContent,
  SheetHeader,
  SheetTitle,
  SheetDescription,
} from "@/components/ui/sheet";
import { Tabs, TabsList, TabsTrigger, TabsContent } from "@/components/ui/tabs";
import { Input } from "@/components/ui/input";
import { Button } from "@/components/ui/button";
import { agentCall } from "@/ipc/bridge";
import type { VpsNode, VpsArtifacts, VpsPoolPreview } from "@/ipc/coreBindings";
import { notify } from "@/lib/notify";
import {
  Check,
  Field,
  Confirm,
  CopyButton,
  attempt,
  useDebounced,
} from "./shared";

const split = (s: string) => s.split(/[,，\s]+/).filter(Boolean);
export function VpsArtifactsDrawer({
  node,
  close,
}: {
  node: VpsNode;
  close: () => void;
}) {
  const [merge, setMerge] = useState(false);
  const [domains, setDomains] = useState("");
  const [nets, setNets] = useState("");
  const [folder, setFolder] = useState<string | null>(null);
  const [preview, setPreview] = useState<VpsPoolPreview | null>(null);
  const [data, setData] = useState<VpsArtifacts | null>(null);
  const [error, setError] = useState("");
  const [sensitive, setSensitive] = useState(false);
  const [saved, setSaved] = useState("");
  const [file, setFile] = useState(4);
  const req = useMemo(
    () => ({
      id: node.id,
      merge,
      domains: split(domains),
      networks: split(nets),
    }),
    [node.id, merge, domains, nets],
  );
  const input = useDebounced(req);
  useEffect(() => {
    let alive = true;
    setData(null);
    setError("");
    void agentCall("vps.renderArtifacts", { input })
      .then((d) => {
        if (alive) setData(d);
      })
      .catch(() => {
        if (alive) setError("生成失败，请检查分流域名、网段和本机密钥");
      });
    return () => {
      alive = false;
    };
  }, [input]);
  const current = input === req ? data : null;
  function display(index: number) {
    const f = current?.files[index];
    return (
      f && (
        <div className="space-y-2">
          <div className="flex items-center justify-between gap-2 text-xs text-secondary">
            <span>{f.name}</span>
            <CopyButton text={f.content} />
          </div>
          <pre className="scroll-slim max-h-80 overflow-auto rounded-control bg-sunken p-3 text-xs">
            {f.content}
          </pre>
        </div>
      )
    );
  }
  return (
    <Sheet
      open
      onOpenChange={(o) => {
        if (!o) close();
      }}
    >
      <SheetContent className="max-w-2xl gap-4 p-5">
        <SheetHeader>
          <SheetTitle>{node.config.tag} · 交付配置</SheetTitle>
          <SheetDescription>
            链接、二维码和导出文件含客户端凭据，请妥善保管。
          </SheetDescription>
        </SheetHeader>
        <Tabs defaultValue="qr" className="flex min-h-0 flex-1 flex-col gap-2">
          <TabsList className="shrink-0 self-start">
            <TabsTrigger value="qr">小火箭</TabsTrigger>
            <TabsTrigger value="pool">Clash Verge</TabsTrigger>
            <TabsTrigger value="yaml">独立 YAML</TabsTrigger>
            <TabsTrigger value="summary">摘要与克隆</TabsTrigger>
          </TabsList>
          <Check
            label="合并所有已部署 VPS 的 Clash 节点"
            checked={merge}
            set={setMerge}
          />
          {error && (
            <p role="alert" className="text-danger">
              {error}
            </p>
          )}
          <div className="scroll-slim min-h-0 flex-1 overflow-y-auto">
            <TabsContent value="qr" className="space-y-4">
              <div className="grid grid-cols-2 gap-3">
                {current?.qrCodes.map((src, i) => (
                  <div key={i} className="space-y-2 text-center">
                    <img
                      src={src}
                      className="w-full rounded-control bg-white p-3"
                      alt={i ? "Hy2 二维码" : "VLESS 二维码"}
                    />
                    <CopyButton
                      text={current.links[i] ?? ""}
                      label={i ? "复制 Hy2" : "复制 VLESS"}
                    />
                  </div>
                ))}
              </div>
              <p className="text-xs leading-6 text-secondary">
                使用 Shadowrocket 扫码后，请开启 UDP 转发，确认 DNS
                走预期通道，检查 IPv6 出口和 Wi-Fi 代理例外。
              </p>
              {display(6)}
            </TabsContent>
            <TabsContent value="pool" className="space-y-3">
              <div className="flex flex-wrap gap-1">
                {[4, 3, 1, 2].map((i, j) => (
                  <Button
                    key={i}
                    variant={file === i ? "secondary" : "ghost"}
                    size="sm"
                    onClick={() => setFile(i)}
                  >
                    {["节点池脚本", "YAML 片段", "订阅覆写", "JS 片段"][j]}
                  </Button>
                ))}
              </div>
              {display(file)}
              <p className="break-all text-xs text-secondary">
                {folder ?? "默认使用 Clash Verge Rev 的 providers 目录"} /
                my-vps.yaml
              </p>
              <div className="flex gap-2">
                <Button
                  variant="outline"
                  onClick={() =>
                    attempt(async () => {
                      const dir = await open({ directory: true });
                      if (dir) setFolder(dir);
                    })
                  }
                >
                  选择目录
                </Button>
                <Button
                  disabled={!current}
                  onClick={() =>
                    attempt(async () =>
                      setPreview(
                        await agentCall("vps.clashPoolPreview", {
                          input,
                          folder,
                        }),
                      ),
                    )
                  }
                >
                  预览节点池变更
                </Button>
              </div>
            </TabsContent>
            <TabsContent value="yaml" className="space-y-3">
              <Field label="内网直连域名（逗号分隔）">
                <Input
                  value={domains}
                  onChange={(e) => setDomains(e.target.value)}
                  placeholder="corp.example.com, intranet.local"
                />
              </Field>
              <Field label="额外排除网段（IPv4 CIDR）">
                <Input
                  value={nets}
                  onChange={(e) => setNets(e.target.value)}
                  placeholder="203.0.113.0/24"
                />
              </Field>
              <p className="text-xs text-warn">
                独立配置启用 TUN 和自动路由，在外部客户端载入后生效。
              </p>
              {display(5)}
            </TabsContent>
            <TabsContent value="summary" className="space-y-4">
              {display(0)}
              <Button variant="danger" onClick={() => setSensitive(true)}>
                复制敏感克隆命令
              </Button>
            </TabsContent>
          </div>
        </Tabs>
        <div className="flex gap-2 border-t border-subtle pt-3">
          <Button
            disabled={!current}
            onClick={() =>
              attempt(async () => {
                const dir = await open({ directory: true });
                if (!dir) return;
                const path = await agentCall("vps.exportArtifacts", {
                  input,
                  folder: dir,
                });
                setSaved(path);
                notify.success("已导出 7 份文件", path);
              })
            }
          >
            导出全部 7 份文件
          </Button>
          {saved && (
            <Button
              variant="outline"
              onClick={() => attempt(() => revealItemInDir(saved + "/summary.txt"))}
            >
              打开文件夹
            </Button>
          )}
        </div>
        {preview && (
          <Confirm
            title="确认写入 Clash 节点池？"
            label="备份并写入"
            onCancel={() => setPreview(null)}
            onConfirm={async () => {
              await agentCall("vps.clashPoolApply", { input, folder, preview });
              notify.success("节点池已更新");
            }}
          >
            <p className="break-all">{preview.path}</p>
            <p>
              新增 {preview.added} · 同名替换 {preview.updated} · 保留{" "}
              {preview.kept}
            </p>
            <p>
              将重新序列化 YAML，原注释和排版可能改变。已有文件会备份为 .bak。
            </p>
          </Confirm>
        )}
        {sensitive && (
          <Confirm
            title="确认复制服务端私钥？"
            label="我了解风险，复制"
            onCancel={() => setSensitive(false)}
            onConfirm={async () => {
              await navigator.clipboard.writeText(
                await agentCall("vps.readCloneCommand", {
                  id: node.id,
                  confirmed: true,
                }),
              );
              notify.success("已复制，请在使用后清空剪贴板");
            }}
          >
            克隆命令包含 Reality
            私钥、证书私钥及节点密码，可能被剪贴板同步和终端历史记录保存。仅在你控制的设备上使用。
          </Confirm>
        )}
      </SheetContent>
    </Sheet>
  );
}
