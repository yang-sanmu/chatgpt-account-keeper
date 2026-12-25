import { useEffect, useMemo, useRef, useState } from "react";
import {
  Check as CheckIcon,
  KeyRound,
  RefreshCw,
  Sparkles,
  Trash2,
} from "lucide-react";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { Badge } from "@/components/ui/badge";
import { agentCall } from "@/ipc/bridge";
import type {
  DoAccountCatalog,
  DoAccountView,
  DoPoolPreset,
  DoPoolSettings,
  VpsNode,
} from "@/ipc/coreBindings";
import { notify } from "@/lib/notify";
import {
  countRegionsSupportingSize,
  isRegionDeployable,
  resolvePoolCatalog,
} from "./catalog";
import { Check, DoSizeSelect, Field, attempt, selectClass } from "./shared";

const DEFAULT_BASE_IMAGE = "debian-13-x64";

export function DoPresetAndSettingsDialog({
  settings,
  presets,
  accounts,
  defaultClashPath,
  onClose,
  onChanged,
}: {
  settings: DoPoolSettings;
  presets: DoPoolPreset[];
  accounts: DoAccountView[];
  defaultClashPath: string | null;
  onClose: () => void;
  onChanged: () => void;
}) {
  const [tab, setTab] = useState("presets");
  const [createMode, setCreateMode] = useState("local");
  const [vpsNodes, setVpsNodes] = useState<VpsNode[]>([]);
  const [busy, setBusy] = useState(false);
  const [refreshingCatalog, setRefreshingCatalog] = useState(false);
  const [refreshedCatalog, setRefreshedCatalog] =
    useState<DoAccountCatalog | null>(null);
  const catalogFetchSeqRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      catalogFetchSeqRef.current += 1;
    };
  }, []);

  // 本地一键生成表单
  const [localName, setLocalName] = useState("默认 DO 预设");
  const [localImage, setLocalImage] = useState(DEFAULT_BASE_IMAGE);
  const [localVless, setLocalVless] = useState(56702);
  const [localHy2, setLocalHy2] = useState(443);
  const [localSni, setLocalSni] = useState("aws.amazon.com");

  // 克隆 VPS 表单
  const [cloneVpsId, setCloneVpsId] = useState("");
  const [cloneName, setCloneName] = useState("");

  // 手动导入表单
  const [manual, setManual] = useState({
    name: "手动导入预设",
    baseImage: DEFAULT_BASE_IMAGE,
    vlessPort: 56702,
    hy2Port: 443,
    sniDomain: "aws.amazon.com",
    uuid: "",
    privateKey: "",
    publicKey: "",
    shortId: "",
    hy2Pass: "",
    certB64: "",
    keyB64: "",
  });

  // 全局设置表单
  const [cfg, setCfg] = useState<DoPoolSettings>(settings);

  const poolCatalog = useMemo(
    () => resolvePoolCatalog(accounts, refreshedCatalog),
    [refreshedCatalog, accounts],
  );
  const defaultSizeSupport = useMemo(
    () => countRegionsSupportingSize(poolCatalog, cfg.defaultSize),
    [poolCatalog, cfg.defaultSize],
  );
  const hasAnyTokenAccount = useMemo(
    () =>
      accounts.some((a) => a.hasApiToken && a.lifecycleStatus !== "closed"),
    [accounts],
  );

  const handleRefreshPoolCatalog = async () => {
    const seq = ++catalogFetchSeqRef.current;
    setRefreshingCatalog(true);
    try {
      const cat = await agentCall("doPool.fetchCatalog", {
        input: { accountId: null, apiToken: null, proxyId: null },
      });
      if (!mountedRef.current || seq !== catalogFetchSeqRef.current) return;
      setRefreshedCatalog(cat);
      const avail = (cat.regions ?? []).filter((r) =>
        isRegionDeployable(r, true),
      ).length;
      notify.success(
        `已刷新云端目录：${avail} 个可用区，${cat.sizes?.length ?? 0} 种机型`,
      );
      onChanged();
    } catch (e) {
      if (!mountedRef.current || seq !== catalogFetchSeqRef.current) return;
      notify.error("刷新云端目录失败", e);
    } finally {
      if (mountedRef.current && seq === catalogFetchSeqRef.current) {
        setRefreshingCatalog(false);
      }
    }
  };

  useEffect(() => {
    void agentCall("vps.list", {})
      .then((res) => {
        const deployed = res.nodes.filter((n) => n.hasCredentials);
        setVpsNodes(deployed);
        if (deployed.length > 0 && !cloneVpsId) {
          setCloneVpsId(deployed[0]!.id);
        }
      })
      .catch(() => {});
  }, []);

  const handleGenerateLocal = async () => {
    setBusy(true);
    try {
      await agentCall("doPool.createPresetLocal", {
        input: {
          name: localName.trim() || "默认 DO 预设",
          baseImage: localImage.trim() || DEFAULT_BASE_IMAGE,
          vlessPort: localVless,
          hy2Port: localHy2,
          sniDomain: localSni.trim() || "aws.amazon.com",
          activate: true,
        },
      });
      notify.success("已本地生成并激活预设密钥");
      onChanged();
    } catch (e) {
      notify.error("生成预设密钥失败", e);
    } finally {
      setBusy(false);
    }
  };

  const handleCloneVps = async () => {
    if (!cloneVpsId) {
      notify.warning("请先选择一台已部署的 VPS 节点");
      return;
    }
    setBusy(true);
    try {
      await agentCall("doPool.clonePresetFromVps", {
        input: {
          vpsId: cloneVpsId,
          name: cloneName.trim() || null,
          baseImage: DEFAULT_BASE_IMAGE,
          activate: true,
        },
      });
      notify.success("已克隆 VPS 密钥并激活为当前预设");
      onChanged();
    } catch (e) {
      notify.error("从 VPS 克隆预设失败", e);
    } finally {
      setBusy(false);
    }
  };

  const handleManualImport = async () => {
    setBusy(true);
    try {
      await agentCall("doPool.importPresetManual", {
        input: {
          ...manual,
          publicKey: manual.publicKey.trim() || null,
          activate: true,
        },
      });
      notify.success("已导入并激活手动预设密钥");
      onChanged();
    } catch (e) {
      notify.error("导入预设密钥失败", e);
    } finally {
      setBusy(false);
    }
  };

  const handleSaveSettings = async () => {
    setBusy(true);
    try {
      await agentCall("doPool.saveSettings", { settings: cfg });
      notify.success("已保存 DO 节点池全局设置");
      onChanged();
    } catch (e) {
      notify.error("保存全局设置失败", e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog open onOpenChange={(o) => !o && !busy && onClose()}>
      <DialogContent className="max-w-3xl max-h-[88vh] flex flex-col">
        <DialogHeader>
          <DialogTitle>预设密钥与全局配置</DialogTitle>
          <DialogDescription>
            所有 DO 实例共享同一套激活预设的 VLESS-Reality + Hysteria2 密钥；服务端私钥经主密钥 AES-256-GCM 加密落盘，交付脚本仅含客户端凭据。
          </DialogDescription>
        </DialogHeader>

        <Tabs value={tab} onValueChange={setTab} className="flex min-h-0 flex-1 flex-col gap-3">
          <TabsList className="self-start">
            <TabsTrigger value="presets">预设密钥模板 ({presets.length})</TabsTrigger>
            <TabsTrigger value="settings">节点池全局配置</TabsTrigger>
          </TabsList>

          <div className="scroll-slim min-h-0 flex-1 overflow-y-auto pr-1">
            <TabsContent value="presets" className="space-y-4">
              {presets.length > 0 && (
                <div className="space-y-2">
                  <div className="text-xs font-medium text-secondary">已有预设模板</div>
                  <div className="space-y-2">
                    {presets.map((p) => (
                      <div
                        key={p.id}
                        className="flex flex-wrap items-center justify-between gap-2 rounded-control border border-subtle bg-sunken/50 px-3 py-2.5 text-xs"
                      >
                        <div className="min-w-0 space-y-0.5">
                          <div className="flex items-center gap-2">
                            <span className="font-medium text-primary">{p.name}</span>
                            {p.isActive && <Badge variant="ok">当前激活</Badge>}
                            {!p.hasSecrets && <Badge variant="danger">密钥缺失</Badge>}
                            {p.sourceVpsId && <Badge variant="neutral">来自 VPS 克隆</Badge>}
                          </div>
                          <div className="font-mono text-[11px] text-secondary tabular">
                            VLESS TCP {p.vlessPort} · Hy2 UDP {p.hy2Port} · SNI {p.sniDomain} · {p.baseImage}
                          </div>
                          <div className="font-mono text-[11px] text-muted truncate">
                            pbk {p.realityPublicKey.slice(0, 16)}… · sid {p.realityShortId} · fp {p.certFingerprint.slice(0, 12)}…
                          </div>
                        </div>
                        <div className="flex items-center gap-1.5">
                          {!p.isActive && (
                            <Button
                              size="sm"
                              variant="outline"
                              disabled={busy}
                              onClick={() =>
                                attempt(async () => {
                                  await agentCall("doPool.activatePreset", { id: p.id });
                                  notify.success(`已激活预设「${p.name}」`);
                                  onChanged();
                                })
                              }
                            >
                              <CheckIcon className="size-3.5" />
                              设为激活
                            </Button>
                          )}
                          <Button
                            size="icon-sm"
                            variant="ghost"
                            disabled={busy}
                            title="删除预设"
                            onClick={() =>
                              attempt(async () => {
                                await agentCall("doPool.removePreset", { id: p.id });
                                notify.success(`已删除预设「${p.name}」`);
                                onChanged();
                              })
                            }
                          >
                            <Trash2 className="size-3.5" />
                          </Button>
                        </div>
                      </div>
                    ))}
                  </div>
                </div>
              )}

              <div className="space-y-3 rounded-control border border-subtle bg-panel p-3.5">
                <div className="flex items-center justify-between gap-2">
                  <span className="text-xs font-medium text-primary flex items-center gap-1.5">
                    <KeyRound className="size-3.5" />
                    新增预设密钥模板
                  </span>
                  <div className="flex gap-1">
                    {(
                      [
                        ["local", "本地一键生成"],
                        ["vps", "从 VPS 克隆"],
                        ["manual", "手动填写"],
                      ] as const
                    ).map(([k, label]) => (
                      <Button
                        key={k}
                        size="sm"
                        variant={createMode === k ? "secondary" : "ghost"}
                        onClick={() => setCreateMode(k)}
                      >
                        {label}
                      </Button>
                    ))}
                  </div>
                </div>

                {createMode === "local" && (
                  <div className="space-y-3">
                    <p className="text-xs text-secondary">
                      无需先开母机，本机直接生成 RFC 7748 X25519 Reality 密钥对、UUID、ShortID、Hy2 密码及 10 年期 ECDSA P-256 自签证书。
                    </p>
                    <div className="grid grid-cols-2 gap-3">
                      <Field label="预设名称">
                        <Input value={localName} onChange={(e) => setLocalName(e.target.value)} />
                      </Field>
                      <Field label="基础镜像">
                        <Input value={localImage} onChange={(e) => setLocalImage(e.target.value)} />
                      </Field>
                    </div>
                    <div className="grid grid-cols-3 gap-3">
                      <Field label="VLESS · TCP">
                        <Input
                          type="number"
                          className="tabular"
                          value={localVless}
                          onChange={(e) => setLocalVless(Number(e.target.value))}
                        />
                      </Field>
                      <Field label="Hysteria2 · UDP">
                        <Input
                          type="number"
                          className="tabular"
                          value={localHy2}
                          onChange={(e) => setLocalHy2(Number(e.target.value))}
                        />
                      </Field>
                      <Field label="SNI 伪装域名">
                        <Input value={localSni} onChange={(e) => setLocalSni(e.target.value)} />
                      </Field>
                    </div>
                    <Button disabled={busy} onClick={() => void handleGenerateLocal()}>
                      <Sparkles className="size-4" />
                      本地一键生成并激活
                    </Button>
                  </div>
                )}

                {createMode === "vps" && (
                  <div className="space-y-3">
                    {vpsNodes.length === 0 ? (
                      <p className="text-xs text-muted">
                        「VPS 自建节点」中暂无已部署且含凭据的节点，请先使用「本地一键生成」或前往 VPS 页完成部署。
                      </p>
                    ) : (
                      <>
                        <div className="grid grid-cols-2 gap-3">
                          <Field label="选择来源 VPS 节点">
                            <select
                              className={selectClass}
                              value={cloneVpsId}
                              onChange={(e) => setCloneVpsId(e.target.value)}
                            >
                              {vpsNodes.map((n) => (
                                <option key={n.id} value={n.id}>
                                  {n.config.tag} ({n.config.host} · {n.config.sniDomain})
                                </option>
                              ))}
                            </select>
                          </Field>
                          <Field label="预设名称（可选）">
                            <Input
                              value={cloneName}
                              placeholder="留空默认使用 VPS-标签"
                              onChange={(e) => setCloneName(e.target.value)}
                            />
                          </Field>
                        </div>
                        <Button disabled={busy} onClick={() => void handleCloneVps()}>
                          克隆密钥并激活
                        </Button>
                      </>
                    )}
                  </div>
                )}

                {createMode === "manual" && (
                  <div className="space-y-3">
                    <div className="grid grid-cols-2 gap-3">
                      <Field label="预设名称">
                        <Input
                          value={manual.name}
                          onChange={(e) => setManual({ ...manual, name: e.target.value })}
                        />
                      </Field>
                      <Field label="SNI 域名">
                        <Input
                          value={manual.sniDomain}
                          onChange={(e) => setManual({ ...manual, sniDomain: e.target.value })}
                        />
                      </Field>
                    </div>
                    <div className="grid grid-cols-3 gap-3">
                      <Field label="VLESS 端口">
                        <Input
                          type="number"
                          className="tabular"
                          value={manual.vlessPort}
                          onChange={(e) => setManual({ ...manual, vlessPort: Number(e.target.value) })}
                        />
                      </Field>
                      <Field label="Hy2 端口">
                        <Input
                          type="number"
                          className="tabular"
                          value={manual.hy2Port}
                          onChange={(e) => setManual({ ...manual, hy2Port: Number(e.target.value) })}
                        />
                      </Field>
                      <Field label="Short ID">
                        <Input
                          value={manual.shortId}
                          onChange={(e) => setManual({ ...manual, shortId: e.target.value })}
                        />
                      </Field>
                    </div>
                    <div className="grid grid-cols-2 gap-3">
                      <Field label="UUID">
                        <Input
                          value={manual.uuid}
                          onChange={(e) => setManual({ ...manual, uuid: e.target.value })}
                        />
                      </Field>
                      <Field label="Hy2 密码">
                        <Input
                          value={manual.hy2Pass}
                          onChange={(e) => setManual({ ...manual, hy2Pass: e.target.value })}
                        />
                      </Field>
                    </div>
                    <div className="grid grid-cols-2 gap-3">
                      <Field label="Reality Private Key">
                        <Input
                          value={manual.privateKey}
                          onChange={(e) => setManual({ ...manual, privateKey: e.target.value })}
                        />
                      </Field>
                      <Field label="Reality Public Key" hint="可留空自动从私钥推算">
                        <Input
                          value={manual.publicKey}
                          placeholder="留空自动推算"
                          onChange={(e) => setManual({ ...manual, publicKey: e.target.value })}
                        />
                      </Field>
                    </div>
                    <Field label="certB64（PEM 证书 Base64）">
                      <Textarea
                        rows={2}
                        className="font-mono text-xs"
                        value={manual.certB64}
                        onChange={(e) => setManual({ ...manual, certB64: e.target.value })}
                      />
                    </Field>
                    <Field label="keyB64（PEM 私钥 Base64）">
                      <Textarea
                        rows={2}
                        className="font-mono text-xs"
                        value={manual.keyB64}
                        onChange={(e) => setManual({ ...manual, keyB64: e.target.value })}
                      />
                    </Field>
                    <Button disabled={busy} onClick={() => void handleManualImport()}>
                      校验并导入激活
                    </Button>
                  </div>
                )}
              </div>
            </TabsContent>

            <TabsContent value="settings" className="space-y-4">
              <div className="grid grid-cols-3 gap-3">
                <Field label="默认池标签 (Tag)">
                  <Input
                    value={cfg.defaultTag}
                    onChange={(e) => setCfg({ ...cfg, defaultTag: e.target.value })}
                  />
                </Field>
                <Field label="默认机型规格">
                  <DoSizeSelect
                    ariaLabel="默认机型规格"
                    value={cfg.defaultSize}
                    onChange={(defaultSize) => setCfg({ ...cfg, defaultSize })}
                    catalog={poolCatalog}
                  />
                </Field>
                <Field label="每号默认拉起数量">
                  <Input
                    type="number"
                    className="tabular"
                    min={1}
                    max={500}
                    value={cfg.defaultCount}
                    onChange={(e) => setCfg({ ...cfg, defaultCount: Number(e.target.value) })}
                  />
                </Field>
              </div>

              <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
                <span
                  className={
                    defaultSizeSupport && defaultSizeSupport.supported === 0
                      ? "text-warn"
                      : "text-muted"
                  }
                >
                  {defaultSizeSupport
                    ? defaultSizeSupport.supported === 0
                      ? `⚠ 当前已同步目录中暂无地区支持 ${cfg.defaultSize}，建议切换其他默认机型。`
                      : defaultSizeSupport.supported <
                          defaultSizeSupport.totalAvailable
                        ? `当前已同步目录中 ${defaultSizeSupport.supported}/${defaultSizeSupport.totalAvailable} 个可用区支持 ${cfg.defaultSize}（${defaultSizeSupport.sampleSlugs.join(", ")}）；其他区域请在账号配置或拉起时单独选择机型。`
                        : `当前已同步的全部 ${defaultSizeSupport.totalAvailable} 个可用区均支持 ${cfg.defaultSize}。`
                    : "尚未同步云端机型目录；可先刷新目录查看各地区对默认机型的支持情况。"}
                </span>
                {hasAnyTokenAccount && (
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    disabled={refreshingCatalog || busy}
                    onClick={() => void handleRefreshPoolCatalog()}
                  >
                    <RefreshCw
                      className={
                        refreshingCatalog
                          ? "size-3.5 animate-spin"
                          : "size-3.5"
                      }
                    />
                    {refreshingCatalog ? "刷新中…" : "刷新云端目录"}
                  </Button>
                )}
              </div>

              <Field label="DO API 网络路由策略">
                <select
                  className={selectClass}
                  value={cfg.apiNetworkMode}
                  onChange={(e) => setCfg({ ...cfg, apiNetworkMode: e.target.value })}
                >
                  <option value="account_proxy">按各账号绑定代理路由（未绑定则直连，防多号同 IP 调 API）</option>
                  <option value="inherit">跟随本程序「网络配置」全局模式</option>
                  <option value="direct">始终直连 api.digitalocean.com</option>
                </select>
              </Field>

              <Field
                label="Clash Verge Rev Script.js 默认路径"
                hint={defaultClashPath ? `留空默认：${defaultClashPath}` : "可留空自动探测"}
              >
                <Input
                  value={cfg.clashScriptPath}
                  placeholder={defaultClashPath ?? "留空自动定位"}
                  onChange={(e) => setCfg({ ...cfg, clashScriptPath: e.target.value })}
                />
              </Field>

              <div className="grid grid-cols-2 gap-3">
                <Field label="默认节点命名前缀">
                  <Input
                    value={cfg.scriptNamePrefix}
                    onChange={(e) => setCfg({ ...cfg, scriptNamePrefix: e.target.value })}
                  />
                </Field>
                <Field label="独立策略组名称">
                  <Input
                    value={cfg.dedicatedGroupName}
                    onChange={(e) => setCfg({ ...cfg, dedicatedGroupName: e.target.value })}
                  />
                </Field>
              </div>

              <div className="space-y-2">
                <Check
                  label="交付脚本默认包含 Hysteria2 节点（双协议）"
                  checked={cfg.includeHy2InScript}
                  set={(includeHy2InScript) => setCfg({ ...cfg, includeHy2InScript })}
                />
                <Check
                  label="交付脚本默认创建独立策略组"
                  checked={cfg.createDedicatedGroup}
                  set={(createDedicatedGroup) => setCfg({ ...cfg, createDedicatedGroup })}
                />
              </div>

              <div className="flex justify-end pt-2">
                <Button disabled={busy} onClick={() => void handleSaveSettings()}>
                  保存全局配置
                </Button>
              </div>
            </TabsContent>
          </div>
        </Tabs>
      </DialogContent>
    </Dialog>
  );
}
