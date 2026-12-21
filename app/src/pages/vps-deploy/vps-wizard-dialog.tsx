import { useEffect, useRef, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import {
  Dialog,
  DialogContent,
  DialogTitle,
  DialogDescription,
} from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { agentCall } from "@/ipc/bridge";
import type {
  VpsList,
  VpsConfig,
  VpsSecret,
  VpsRun,
  VpsStart,
} from "@/ipc/coreBindings";
import { notify } from "@/lib/notify";
import {
  attempt,
  Check,
  Field,
  ServerFields,
  valid,
  selectClass,
  Confirm,
  CopyButton,
  Results,
} from "./shared";

type Action = "probe" | "deploy" | "diagnose";
type Props = {
  initial: VpsConfig;
  list: VpsList;
  purpose: "deploy" | "diagnose";
  close: () => void;
  refresh: () => Promise<void>;
  logs: Record<string, string[]>;
};
const empty: VpsSecret = {
  password: null,
  privateKeyPem: null,
  passphrase: null,
  sudoPassword: null,
};
const steps = ["配置", "直连验机", "部署", "复验"];
export function VpsWizardDialog({
  initial,
  list,
  purpose,
  close,
  refresh,
  logs,
}: Props) {
  const hosts = list.sshHosts ?? [];
  const [form, set] = useState(() =>
    initial.sshAuthType === "key_file" &&
    !initial.sshKeyPath &&
    hosts.some((h) => !initial.host || h.host === initial.host)
      ? { ...initial, sshAuthType: "ssh_config" }
      : initial,
  );
  const local = form.sshAuthType === "ssh_config";
  const address = form.host.trim().toLowerCase();
  const profile = local
    ? (hosts.find(
        (h) =>
          h.host === address &&
          h.user === form.sshUser &&
          h.port === form.sshPort,
      ) ??
      hosts.find((h) =>
        h.aliases.some((alias) => alias.toLowerCase() === address),
      ) ??
      hosts.find((h) => h.host === address))
    : undefined;
  // Keep the alias editable, but always confirm, save and probe the actual host.
  const c = profile
    ? {
        ...form,
        host: profile.host,
        sshUser: profile.user,
        sshPort: profile.port,
      }
    : form;
  const [secret, setSecret] = useState(empty);
  const [tls, setTls] = useState(true);
  const [system, setSystem] = useState(false);
  const [cleanup, setCleanup] = useState(false);
  const [confirm, setConfirm] = useState(false);
  const [pending, setPending] = useState(false);
  const [paused, setPaused] = useState(false);
  const [runs, setRuns] = useState<VpsRun[]>([]);
  const [history, setHistory] = useState("");
  const [retry, setRetry] = useState<{
    action: Action;
    input: VpsStart;
  } | null>(null);
  const [ignored, ignore] = useState("");
  const pre = useRef<HTMLPreElement>(null);
  const node = list.nodes.find((n) => n.id === c.id);
  const needsWarning =
    node?.probeStatus !== "clean" ||
    node.config.host !== c.host ||
    node.config.sshPort !== c.sshPort ||
    node.config.vlessPort !== c.vlessPort ||
    node.config.hy2Port !== c.hy2Port ||
    node.config.sniDomain !== c.sniDomain ||
    node.config.cloneSourceId !== c.cloneSourceId;
  const busy = Boolean(c.id && list.active.includes(c.id));
  const challenge = list.challenges.find(
    (t) => t.id === c.id && t.nonce !== ignored,
  );
  const current = logs[c.id ?? ""] ?? [];
  const text =
    (history
      ? runs.find((r) => r.id === history)?.log
      : busy
        ? current.join("\n")
        : runs[0]?.log || current.join("\n")) ?? "";
  const stage = busy
    ? node?.deployStatus === "deploying"
      ? 2
      : node?.hasCredentials
        ? 3
        : 1
    : node?.lastVerify
      ? 3
      : node?.lastProbe
        ? 2
        : c.id
          ? 1
          : 0;
  useEffect(() => {
    if (!paused && pre.current)
      pre.current.scrollTop = pre.current.scrollHeight;
  }, [paused, text]);
  useEffect(() => {
    if (!c.id || busy) return;
    let alive = true;
    void agentCall("vps.listRuns", { id: c.id })
      .then((rs) => {
        if (alive) setRuns(rs);
      })
      .catch((e) => notify.error("无法读取运行记录", e));
    return () => {
      alive = false;
    };
  }, [c.id, busy, list]);
  const patch = (data: Partial<VpsConfig>) => set({ ...form, ...data });
  const update = (k: keyof VpsSecret, value: string) =>
    setSecret({ ...secret, [k]: value || null });
  const ephemeral = Object.values(secret).some(Boolean) ? secret : null;
  async function start(action: Action, input: VpsStart) {
    setRetry({ action, input });
    setHistory("");
    await agentCall(
      action === "probe"
        ? "vps.probe"
        : action === "deploy"
          ? "vps.deploy"
          : "vps.diagnose",
      { input },
    );
    await refresh();
  }
  async function submit(action?: Action) {
    setPending(true);
    try {
      const saved = await agentCall("vps.save", {
        input: { config: c, secret: c.saveSshSecret ? ephemeral : null },
      });
      set(saved.config);
      if (action) {
        await start(action, {
          id: saved.id,
          ephemeralSshSecret: ephemeral,
          testTls: tls,
          systemSsh: system,
          cleanupRemote: cleanup,
          allowWarning: action === "deploy" && needsWarning,
        });
      } else {
        await refresh();
        close();
      }
    } finally {
      setPending(false);
    }
  }
  return (
    <Dialog
      open
      onOpenChange={(o) => {
        if (!o) close();
      }}
    >
      <DialogContent className="flex max-h-[94vh] max-w-3xl flex-col gap-3">
        <DialogTitle>
          {purpose === "diagnose"
            ? "远程体检"
            : c.id
              ? "管理 VPS"
              : c.cloneSourceId
                ? "换机克隆"
                : "新增 VPS"}
        </DialogTitle>
        <DialogDescription>
          {purpose === "deploy"
            ? "仅支持使用 systemd 的 Debian 11/12/13 和 Ubuntu 20.04/22.04/24.04。部署将覆盖 /etc/sing-box/config.json 并重启 sing-box。"
            : "仅在你有权管理的主机上读取服务状态和日志。"}
          关闭后清除本次输入，运行中的任务仍会继续。
        </DialogDescription>
        {purpose === "deploy" && (
          <div className="grid grid-cols-4 gap-2">
            {steps.map((s, i) => (
              <div
                key={s}
                className={
                  "border-b-2 py-1.5 text-xs " +
                  (stage === i
                    ? "border-accent text-accent"
                    : "border-line text-muted")
                }
              >
                {i + 1} · {s}
              </div>
            ))}
          </div>
        )}
        <div className="scroll-slim min-h-0 space-y-4 overflow-y-auto pr-1">
          {!busy && (
            <fieldset disabled={pending} className="space-y-3">
              {purpose === "deploy" && (
                <>
                  <Field label="部署密钥">
                    <select
                      className={selectClass}
                      disabled={node?.hasCredentials}
                      value={c.cloneSourceId ?? ""}
                      onChange={(e) => {
                        const source = list.nodes.find(
                          (n) => n.id === e.target.value,
                        );
                        patch(
                          source
                            ? {
                                cloneSourceId: source.id,
                                vlessPort: source.config.vlessPort,
                                hy2Port: source.config.hy2Port,
                                sniDomain: source.config.sniDomain,
                              }
                            : { cloneSourceId: null },
                        );
                      }}
                    >
                      <option value="">
                        {node?.hasCredentials
                          ? "沿用当前节点密钥"
                          : "随机生成新密钥"}
                      </option>
                      {list.nodes
                        .filter((n) => n.hasCredentials && n.id !== c.id)
                        .map((n) => (
                          <option key={n.id} value={n.id}>
                            复用母机 · {n.config.tag}
                          </option>
                        ))}
                    </select>
                  </Field>
                  {c.cloneSourceId && (
                    <p className="text-xs text-warn">
                      两台主机将共享登录节点的凭据。复验通过后，可在导入时选择新增副本或接管原分组。
                    </p>
                  )}
                  {local && hosts.length > 0 && !node?.hasCredentials && (
                    <Field label="本机 SSH 主机">
                      <select
                        className={selectClass}
                        value={profile?.aliases[0] ?? ""}
                        onChange={(e) => {
                          patch({ host: e.target.value });
                          setSecret(empty);
                          setRetry(null);
                        }}
                      >
                        <option value="">
                          从 ~/.ssh/config 选择，或在下方输入地址
                        </option>
                        {hosts.map((h) => (
                          <option key={h.aliases[0]} value={h.aliases[0]}>
                            {h.aliases[0]} · {h.user}@{h.host}:{h.port}
                          </option>
                        ))}
                      </select>
                    </Field>
                  )}
                  <ServerFields
                    config={{ ...form, sshPort: c.sshPort }}
                    set={(next) => {
                      if (next.host !== form.host && form.host && local) {
                        setSecret(empty);
                        setRetry(null);
                      }
                      // Only display the matched port while the profile applies.
                      set(profile ? { ...next, sshPort: form.sshPort } : next);
                    }}
                    locked={node?.hasCredentials}
                    localSsh={local}
                    sshPortLocked={Boolean(profile)}
                  />
                </>
              )}
              <div className="grid grid-cols-2 gap-3">
                <Field label="SSH 用户">
                  <Input
                    value={c.sshUser}
                    disabled={Boolean(profile)}
                    onChange={(e) => patch({ sshUser: e.target.value })}
                  />
                </Field>
                <Field label="认证方式">
                  <select
                    className={selectClass}
                    value={c.sshAuthType}
                    onChange={(e) => {
                      set({
                        ...c,
                        sshAuthType: e.target.value,
                        sshKeyPath: null,
                      });
                      setSecret(empty);
                      setRetry(null);
                    }}
                  >
                    <option value="ssh_config">本机 SSH 配置</option>
                    <option value="key_file">私钥文件（含 .pem）</option>
                    <option value="key_text">粘贴私钥</option>
                    <option value="password">密码登录</option>
                  </select>
                </Field>
              </div>
              {local && (
                <p className="text-xs text-secondary">
                  {profile
                    ? `已匹配 ~/.ssh/config，将连接 ${c.sshUser}@${c.host}:${c.sshPort}，无需另选私钥。`
                    : "未匹配主机时使用 ~/.ssh 下的默认私钥，也可切换为私钥文件。"}
                </p>
              )}
              {!profile && (
                <div className="flex flex-wrap gap-1">
                  {["root", "admin", "ubuntu"].map((u) => (
                    <Button
                      key={u}
                      size="sm"
                      variant={u === c.sshUser ? "secondary" : "ghost"}
                      onClick={() => patch({ sshUser: u })}
                    >
                      {u}
                    </Button>
                  ))}
                </div>
              )}
              {c.sshAuthType === "key_file" && (
                <div className="flex gap-2">
                  <Input
                    readOnly
                    placeholder="选择 .pem 或 OpenSSH 私钥文件"
                    value={c.sshKeyPath ?? ""}
                  />
                  <Button
                    variant="outline"
                    onClick={() =>
                      attempt(async () => {
                        const path = await open({
                          title: "选择 SSH 私钥（支持 .pem 和无扩展名的私钥）",
                          multiple: false,
                        });
                        if (path && path !== c.sshKeyPath) {
                          if (c.sshKeyPath) update("passphrase", "");
                          patch({ sshKeyPath: path });
                        }
                      })
                    }
                  >
                    选择文件
                  </Button>
                </div>
              )}
              {c.sshAuthType === "key_text" && (
                <Field label="SSH 私钥">
                  <Textarea
                    autoComplete="off"
                    spellCheck={false}
                    value={secret.privateKeyPem ?? ""}
                    onChange={(e) => update("privateKeyPem", e.target.value)}
                  />
                </Field>
              )}
              <div className="grid grid-cols-2 gap-3">
                {c.sshAuthType === "password" ? (
                  <Field label="SSH 密码">
                    <Input
                      type="password"
                      autoComplete="new-password"
                      value={secret.password ?? ""}
                      onChange={(e) => update("password", e.target.value)}
                    />
                  </Field>
                ) : (
                  <Field label="私钥口令（可选）">
                    <Input
                      type="password"
                      autoComplete="new-password"
                      value={secret.passphrase ?? ""}
                      onChange={(e) => update("passphrase", e.target.value)}
                    />
                  </Field>
                )}
                {c.sshUser !== "root" && (
                  <Field label="sudo 密码（可选，留空尝试登录密码）">
                    <Input
                      type="password"
                      autoComplete="new-password"
                      value={secret.sudoPassword ?? ""}
                      onChange={(e) => update("sudoPassword", e.target.value)}
                    />
                  </Field>
                )}
              </div>
              <Check
                label="加密保存 SSH 凭据到本地数据库（默认仅本次使用）"
                checked={c.saveSshSecret}
                set={(saveSshSecret) => patch({ saveSshSecret })}
              />
              <Check
                label="仅 SSH 使用系统 HTTP 代理，验机和复验仍走直连"
                checked={system}
                set={setSystem}
              />
              {purpose === "deploy" && (
                <>
                  <Check
                    label="验机时临时启动 TLS 测试服务（最多 25 秒，需 SSH 登录）"
                    checked={tls}
                    set={setTls}
                  />
                  <Check
                    label="本次不在服务器写入客户端链接文件"
                    checked={cleanup}
                    set={setCleanup}
                  />
                  <Input
                    aria-label="备注"
                    placeholder="备注（不要填写密码）"
                    value={c.note}
                    onChange={(e) => patch({ note: e.target.value })}
                  />
                </>
              )}
            </fieldset>
          )}
          {node && <Results node={node} />}
          {(busy || runs.length > 0 || text) && (
            <div className="space-y-2">
              <div className="flex items-center gap-2">
                <select
                  aria-label="运行历史"
                  className={selectClass}
                  value={history}
                  onChange={(e) => setHistory(e.target.value)}
                >
                  <option value="">当前日志</option>
                  {runs.map((r) => (
                    <option value={r.id} key={r.id}>
                      {r.startedAt} · {r.action} · {r.status}
                    </option>
                  ))}
                </select>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => setPaused(!paused)}
                >
                  {paused ? "跟随" : "暂停滚动"}
                </Button>
                <CopyButton text={text} label="复制日志" />
              </div>
              {busy && (
                <div className="grid grid-cols-6 gap-1 text-xs">
                  {["系统", "安装", "密钥", "启动", "回环", "复验"].map(
                    (s, i) => (
                      <span
                        key={s}
                        className={
                          "rounded-chip px-1 py-1.5 text-center " +
                          (current.some((l) =>
                            l.includes(
                              [
                                "系统设置",
                                "安装 sing-box",
                                "准备凭据",
                                "启动服务",
                                "本机回环",
                                "双协议复验",
                              ][i] ?? "",
                            ),
                          )
                            ? "bg-accent-soft text-accent"
                            : "bg-sunken text-muted")
                        }
                      >
                        {s}
                      </span>
                    ),
                  )}
                </div>
              )}
              <pre
                ref={pre}
                className="scroll-slim max-h-72 min-h-24 overflow-auto whitespace-pre-wrap break-all rounded-control bg-sunken p-3 font-mono text-xs text-primary"
              >
                {text || "正在等待远端响应…"}
              </pre>
            </div>
          )}
        </div>
        <div className="flex flex-wrap justify-end gap-2 border-t border-subtle pt-3">
          {busy ? (
            <Button
              variant="danger"
              onClick={() =>
                attempt(() => agentCall("vps.cancelRun", { id: c.id! }))
              }
            >
              取消任务
            </Button>
          ) : purpose === "diagnose" ? (
            <Button
              disabled={pending}
              onClick={() => attempt(() => submit("diagnose"))}
            >
              开始只读体检
            </Button>
          ) : (
            <>
              <Button
                variant="ghost"
                disabled={!valid(c) || pending}
                onClick={() => attempt(() => submit())}
              >
                保存并关闭
              </Button>
              <Button
                variant="outline"
                disabled={!valid(c) || pending}
                onClick={() => attempt(() => submit("probe"))}
              >
                直连验机
              </Button>
              <Button
                disabled={!valid(c) || pending}
                onClick={() => setConfirm(true)}
              >
                部署并复验
              </Button>
            </>
          )}
        </div>
        {confirm && (
          <Confirm
            title={"确认部署到 " + c.host + "？"}
            label="确认部署"
            onCancel={() => setConfirm(false)}
            onConfirm={() => submit("deploy")}
          >
            <p>
              将使用管理员权限安装 sing-box、替换配置并重启服务。如 UFW
              已启用，将放行相应端口。
              {c.optimizeSystem && "同时会调整 Swap、内核参数及系统日志上限。"}
            </p>
            <p>
              服务端自检失败会尝试恢复原服务配置，系统设置和软件安装不会撤销。外网复验失败会保留服务。
            </p>
            {needsWarning && (
              <p className="text-danger">
                当前配置尚未通过验机。继续将跳过此警告。
              </p>
            )}
          </Confirm>
        )}
        {challenge && !busy && (
          <Confirm
            title={
              challenge.previous
                ? "SSH 主机指纹已变化"
                : "首次连接，请核对主机指纹"
            }
            label={challenge.previous ? "已核实重装，替换指纹" : "信任并继续"}
            onCancel={() => ignore(challenge.nonce)}
            onConfirm={async () => {
              await agentCall("vps.trustHostKey", {
                id: challenge.id,
                nonce: challenge.nonce,
                replace: Boolean(challenge.previous),
              });
              if (retry) await start(retry.action, retry.input);
              else await refresh();
            }}
          >
            <p>
              {challenge.host}:{challenge.port} · {challenge.keyType}
            </p>
            {challenge.previous && (
              <p className="break-all text-danger">
                原指纹 {challenge.previous}
              </p>
            )}
            <p className="break-all font-mono">
              新指纹 {challenge.fingerprint}
            </p>
            <p>请通过云控制台独立核对。若未经重装或无法确认，取消连接。</p>
          </Confirm>
        )}
      </DialogContent>
    </Dialog>
  );
}
