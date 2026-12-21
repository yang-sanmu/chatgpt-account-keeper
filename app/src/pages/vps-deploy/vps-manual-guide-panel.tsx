import { useState } from "react";
import { agentCall } from "@/ipc/bridge";
import { Input } from "@/components/ui/input";
import { Button } from "@/components/ui/button";
import {
  defaults,
  valid,
  ServerFields,
  attempt,
  Field,
  CopyButton,
  panel,
} from "./shared";

const issues = [
  [
    "SSH 连接超时",
    "主机未启动或安全组未开放 SSH",
    "核对公网地址、登录端口与来源 IP 限制。",
  ],
  [
    "SSH 主机指纹改变",
    "主机重装、IP 重新分配或连接遭拦截",
    "停止登录，通过云控制台核对主机公钥。",
  ],
  [
    "TLS 重置或超时",
    "安全组、端口冲突或链路异常",
    "检查监听进程和 TCP 放行规则，换网络交叉验证。",
  ],
  [
    "Reality 握手失败",
    "时钟、SNI 或密钥不一致",
    "检查 timedatectl、目标站 TLS 1.3、服务器握手端口 443 和客户端公钥。",
  ],
  [
    "Hy2 连不上",
    "UDP 端口受限或自签名证书指纹改变",
    "放行 UDP，核对客户端指纹与证书。不要关闭证书检查。",
  ],
  [
    "分组无法连接或 DNS 异常",
    "TUN、Fake-IP 或中转配置冲突",
    "检查物理网卡，比较系统 DNS 与预期地址，检查代理组出站。",
  ],
  [
    "出口 IP 与主机地址不同",
    "多出口或 NAT",
    "分别验证两种协议，核对云厂商的出站配置。",
  ],
  [
    "sing-box 启动失败",
    "版本不兼容、权限或端口冲突",
    "运行配置检查，查看服务日志和占用端口的进程。",
  ],
];
export function VpsManualGuidePanel() {
  const [c, set] = useState(defaults);
  const [script, setScript] = useState("");
  const [search, setSearch] = useState("");
  const host = c.host.trim();
  const checked =
    valid(c) &&
    /^[A-Za-z0-9][A-Za-z0-9.-]*$/.test(host) &&
    /^[a-z_][a-z0-9_-]*$/.test(c.sshUser) &&
    /^[a-z0-9.-]+$/i.test(c.sniDomain);
  const commands = [
    [
      "1 · 验机和登录",
      "核对 SSH 指纹和系统版本，仅支持使用 systemd 的 Debian 11/12/13 和 Ubuntu 20.04/22.04/24.04。",
      "ssh -p " + c.sshPort + " " + c.sshUser + "@" + host,
    ],
    [
      "2 · 在服务器执行",
      "在云控制台或 SSH 终端运行。脚本会替换 sing-box 配置并重启服务，请先确认目标主机。",
      script,
    ],
    [
      "3 · 复验",
      "在服务器核对服务和监听状态，随后在客户端分别实测 TCP 与 UDP。",
      "sudo systemctl is-active sing-box\nsudo sing-box check -c /etc/sing-box/config.json\nsudo ss -tulnp | grep sing-box\nsudo journalctl -u sing-box -n 30 --no-pager",
    ],
    [
      "4 · 提取节点链接",
      "在服务器读取链接，复制到「分组与代理」导入。请勿公开输出。",
      "sudo cat /root/vpn-client-configs/shadowrocket-links.txt",
    ],
  ];
  return (
    <div className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,420px),1fr))] items-start gap-4">
      <div className={panel + " space-y-3"}>
        <h2 className="font-semibold">手动部署</h2>
        <p className="text-xs text-secondary">
          无需向 Keeper 提供 SSH 凭据。在自己的终端中逐步执行。
        </p>
        <ServerFields
          config={c}
          set={(value) => {
            set(value);
            setScript("");
          }}
        />
        <Field label="SSH 用户">
          <Input
            value={c.sshUser}
            onChange={(e) => set({ ...c, sshUser: e.target.value })}
          />
        </Field>
        {commands.map(([title, detail, cmd], i) => (
          <section
            className="space-y-2 border-t border-subtle pt-3"
            key={title}
          >
            <div className="flex items-center justify-between gap-2">
              <h3 className="font-medium">{title}</h3>
              {i === 1 && !script ? (
                <Button
                  disabled={!checked}
                  size="sm"
                  onClick={() =>
                    attempt(async () =>
                      setScript(await agentCall("vps.manual", { config: c })),
                    )
                  }
                >
                  生成脚本
                </Button>
              ) : (
                <CopyButton text={checked ? (cmd ?? "") : ""} />
              )}
            </div>
            <p className="text-xs text-secondary">{detail}</p>
            {checked && cmd && (
              <pre className="scroll-slim max-h-48 overflow-auto rounded-control bg-sunken p-2 text-xs">
                {cmd}
              </pre>
            )}
          </section>
        ))}
        <details className="text-xs text-secondary">
          <summary>Windows 高级验机</summary>
          <p className="my-2">
            仅限已自行审查并保存 test-vps.ps1
            的用户。需管理员权限，可能临时修改路由。
          </p>
          <CopyButton
            text={
              checked && /^[0-9.]+$/.test(host)
                ? ".\\test-vps.ps1 -IP " + host + " -SshPort " + c.sshPort
                : ""
            }
            label="复制 PowerShell 命令"
          />
        </details>
      </div>
      <section className={panel + " space-y-3"}>
        <h2 className="font-semibold">排错速查</h2>
        <Input
          placeholder="搜索症状或协议"
          aria-label="搜索排错"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
        />
        {issues
          .filter((row) =>
            row.join(" ").toLowerCase().includes(search.toLowerCase()),
          )
          .map(([title, cause, fix]) => (
            <div
              className="space-y-1 border-t border-subtle pt-3 text-xs leading-5"
              key={title}
            >
              <h3 className="text-sm font-medium">{title}</h3>
              <p className="text-muted">{cause}</p>
              <p>{fix}</p>
            </div>
          ))}
      </section>
    </div>
  );
}
