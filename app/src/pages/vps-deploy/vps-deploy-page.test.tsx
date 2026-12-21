import { beforeEach, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { tauri } from "@/test/harness";
import { VpsDeployPage } from "./vps-deploy-page";
import { defaults } from "./shared";
import type { VpsNode } from "@/ipc/coreBindings";

const machine: VpsNode = {
  id: "vps_1",
  config: {
    ...defaults,
    id: "vps_1",
    host: "203.0.113.10",
    tag: "Tokyo",
    vlessPort: 23456,
    sshAuthType: "password",
    saveSshSecret: true,
  },
  hasCredentials: true,
  deployStatus: "deployed",
  probeStatus: "clean",
  verifyStatus: "passed",
  proxyImportStatus: "not_imported",
  detectedIp: null,
  singBoxVersion: "1.13",
  lastProbe: null,
  lastVerify: null,
  lastError: null,
  lastVerifyAt: null,
  vlessId: null,
  hy2Id: null,
};
const base = {
  nodes: [machine],
  sshHosts: [],
  challenges: [],
  active: [],
  environment: { tunConflict: { detected: false } },
};
beforeEach(() => {
  tauri.reset();
  tauri.onInvoke("core_vps_list", () => base);
  tauri.onInvoke("core_vps_list_runs", () => []);
});
it("uses a local SSH profile by alias or IP and saves the resolved endpoint only", async () => {
  const user = userEvent.setup();
  tauri.onInvoke("core_vps_list", () => ({
    ...base,
    sshHosts: [
      {
        aliases: ["west-1", "203.0.113.8"],
        host: "203.0.113.8",
        user: "ubuntu",
        port: 2202,
      },
    ],
  }));
  tauri.onInvoke("core_vps_save", () => machine);
  render(<VpsDeployPage />);
  await screen.findByText("Tokyo");
  await user.click(screen.getByRole("button", { name: "新增 VPS" }));
  await user.selectOptions(screen.getByLabelText("本机 SSH 主机"), "west-1");
  expect(screen.getByLabelText("SSH 用户")).toHaveValue("ubuntu");
  expect(screen.getByLabelText("SSH · TCP")).toHaveValue(2202);
  expect(screen.queryByText("选择文件")).toBeNull();
  expect(screen.getByText(/将连接 ubuntu@203.0.113.8:2202/)).toBeVisible();
  const host = screen.getByLabelText("服务器地址");
  await user.clear(host);
  await user.type(host, "203.0.113.8");
  expect(screen.getByLabelText("本机 SSH 主机")).toHaveValue("west-1");
  await user.clear(host);
  expect(screen.getByLabelText("SSH 用户")).toHaveValue(defaults.sshUser);
  expect(screen.getByLabelText("SSH · TCP")).toHaveValue(defaults.sshPort);
  await user.type(host, "west-1");
  await user.click(screen.getByText("保存并关闭"));
  expect(
    tauri.calls.find((c) => c.command === "core_vps_save")?.args?.input,
  ).toMatchObject({
    secret: null,
    config: {
      host: "203.0.113.8",
      sshPort: 2202,
      sshUser: "ubuntu",
      sshAuthType: "ssh_config",
      sshKeyPath: null,
      saveSshSecret: false,
    },
  });
});
it("reopens the saved SSH login when two profiles share an address", async () => {
  const user = userEvent.setup();
  const host = machine.config.host;
  const config = {
    ...machine.config,
    sshAuthType: "ssh_config",
    sshUser: "ubuntu",
    sshPort: 2222,
  };
  tauri.onInvoke("core_vps_list", () => ({
    ...base,
    nodes: [{ ...machine, config }],
    sshHosts: [
      { aliases: ["admin"], host, user: "root", port: 22 },
      { aliases: ["work"], host, user: "ubuntu", port: 2222 },
    ],
  }));
  render(<VpsDeployPage />);
  await user.click(await screen.findByText("管理与日志"));
  expect(screen.getByLabelText("SSH 用户")).toHaveValue("ubuntu");
  expect(screen.getByLabelText("SSH · TCP")).toHaveValue(2222);
  await user.selectOptions(screen.getByLabelText("认证方式"), "key_file");
  expect(screen.getByText("选择文件")).toBeVisible();
  await user.selectOptions(screen.getByLabelText("认证方式"), "ssh_config");
  expect(screen.getByLabelText("SSH 用户")).toHaveValue("ubuntu");
  expect(screen.getByLabelText("SSH · TCP")).toHaveValue(2222);
});
it("selects a PEM file without copying its content into the form", async () => {
  const user = userEvent.setup();
  tauri.onInvoke("plugin:dialog|open", () => "/keys/test.pem");
  tauri.onInvoke("core_vps_save", () => machine);
  render(<VpsDeployPage />);
  await screen.findByText("Tokyo");
  await user.click(screen.getByRole("button", { name: "新增 VPS" }));
  await user.type(screen.getByLabelText("服务器地址"), "203.0.113.9");
  await user.click(screen.getByText("选择文件"));
  expect(await screen.findByDisplayValue("/keys/test.pem")).toBeVisible();
  const passphrase = screen.getByLabelText(/私钥口令/);
  await user.type(passphrase, "old");
  tauri.onInvoke("plugin:dialog|open", () => "/keys/new.pem");
  await user.click(screen.getByText("选择文件"));
  expect(await screen.findByDisplayValue("/keys/new.pem")).toBeVisible();
  expect(passphrase).toHaveValue("");
  await user.click(screen.getByText("保存并关闭"));
  expect(
    tauri.calls.find((c) => c.command === "core_vps_save")?.args?.input,
  ).toMatchObject({
    secret: null,
    config: { sshAuthType: "key_file", sshKeyPath: "/keys/new.pem" },
  });
});
it("keeps credentials ephemeral by default and rejects colliding TCP ports", async () => {
  const user = userEvent.setup();
  render(<VpsDeployPage />);
  await screen.findByText("Tokyo");
  await user.click(screen.getByRole("button", { name: "新增 VPS" }));
  expect(screen.getByLabelText(/加密保存 SSH/)).not.toBeChecked();
  await user.type(screen.getByLabelText("服务器地址"), "203.0.113.11");
  const port = screen.getByLabelText("VLESS · TCP");
  await user.clear(port);
  await user.type(port, "22");
  expect(screen.getByText("两个 TCP 端口不能相同")).toBeVisible();
  expect(screen.getByRole("button", { name: "直连验机" })).toBeDisabled();
});
it("warns before deploying after a previously tested SSH port changes", async () => {
  const user = userEvent.setup();
  render(<VpsDeployPage />);
  await user.click(await screen.findByText("管理与日志"));
  const port = screen.getByLabelText("SSH · TCP");
  await user.clear(port);
  await user.type(port, "2222");
  await user.click(screen.getByRole("button", { name: "部署并复验" }));
  expect(await screen.findByText(/当前配置尚未通过验机/)).toBeVisible();
  expect(tauri.calls.some((c) => c.command === "core_vps_deploy")).toBe(false);
});
it("clones ports but not login details or the old host", async () => {
  const user = userEvent.setup();
  render(<VpsDeployPage />);
  await user.click(await screen.findByText("换机克隆"));
  expect(screen.getByLabelText("VLESS · TCP")).toHaveValue(23456);
  expect(screen.getByLabelText("服务器地址")).toHaveValue("");
  expect(screen.getByLabelText(/加密保存 SSH/)).not.toBeChecked();
  expect(screen.getByLabelText("部署密钥")).toHaveValue("vps_1");
});
it("does not silently replace a changed host key", async () => {
  tauri.onInvoke("core_vps_list", () => ({
    ...base,
    challenges: [
      {
        id: machine.id,
        host: machine.config.host,
        port: 22,
        nonce: "nonce",
        keyType: "ssh-ed25519",
        previous: "SHA256:old",
        fingerprint: "SHA256:new",
      },
    ],
  }));
  const user = userEvent.setup();
  render(<VpsDeployPage />);
  await user.click(await screen.findByText("管理与日志"));
  expect(await screen.findByText(/指纹已变化/)).toBeVisible();
  expect(screen.getByText(/SHA256:old/)).toBeVisible();
  expect(screen.getByText(/SHA256:new/)).toBeVisible();
  await user.click(screen.getByText("取消"));
  expect(tauri.calls.some((c) => c.command === "core_vps_trust_host_key")).toBe(
    false,
  );
});
it("searches the offline guide without requesting credentials", async () => {
  const user = userEvent.setup();
  render(<VpsDeployPage />);
  await user.click(screen.getByText("手动命令与排错"));
  await user.type(screen.getByLabelText("搜索排错"), "Hy2");
  expect(screen.getByText("Hy2 连不上")).toBeVisible();
  expect(screen.queryByText("SSH 连接超时")).toBeNull();
  expect(screen.queryByLabelText("SSH 密码")).toBeNull();
});
it("reveals the exported summary in the selected folder", async () => {
  const user = userEvent.setup();
  tauri.onInvoke("core_vps_render_artifacts", () => ({
    files: [],
    links: [],
    qrCodes: [],
  }));
  tauri.onInvoke("plugin:dialog|open", () => "/exports");
  tauri.onInvoke("core_vps_export_artifacts", () => "/exports/keeper-vps-1");
  render(<VpsDeployPage />);
  await user.click(await screen.findByText("交付配置"));
  const button = screen.getByText("导出全部 7 份文件");
  await waitFor(() => expect(button).toBeEnabled());
  await user.click(button);
  await user.click(await screen.findByText("打开文件夹"));
  expect(tauri.calls).toContainEqual({
    command: "plugin:opener|reveal_item_in_dir",
    args: { paths: ["/exports/keeper-vps-1/summary.txt"] },
  });
});
it("covers all seven artifacts and requests clone material only after confirmation", async () => {
  tauri.onInvoke("core_vps_render_artifacts", () => ({
    files: Array.from({ length: 7 }, (_, i) => ({
      name: "file" + i,
      content: "content" + i,
    })),
    links: ["a", "b"],
    qrCodes: [],
  }));
  tauri.onInvoke("core_vps_read_clone_command", () => "sensitive");
  const user = userEvent.setup();
  const write = vi.spyOn(navigator.clipboard, "writeText").mockResolvedValue();
  render(<VpsDeployPage />);
  await user.click(await screen.findByText("交付配置"));
  expect(await screen.findByText("file6")).toBeVisible();
  await user.click(screen.getByText("Clash Verge"));
  for (const [i, label] of [
    "JS 片段",
    "YAML 片段",
    "节点池脚本",
    "订阅覆写",
  ].entries()) {
    await user.click(screen.getByText(label));
    expect(screen.getByText("file" + [2, 3, 4, 1][i])).toBeVisible();
  }
  await user.click(screen.getByText("独立 YAML"));
  expect(screen.getByText("file5")).toBeVisible();
  await user.click(screen.getByText("摘要与克隆"));
  expect(screen.getByText("file0")).toBeVisible();
  await user.click(screen.getByText("复制敏感克隆命令"));
  expect(
    tauri.calls.some((c) => c.command === "core_vps_read_clone_command"),
  ).toBe(false);
  await user.click(screen.getByText("我了解风险，复制"));
  await waitFor(() => expect(write).toHaveBeenCalledWith("sensitive"));
  write.mockRestore();
});
