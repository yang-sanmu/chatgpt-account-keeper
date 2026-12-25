// Tauri IPC 通信封装层
// 统一错误处理、窄化与幂等键生成，避免各 UI 组件分散硬编码 invoke 字符串

import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type {
  Account,
  AgentEventEnvelope,
  ApiError,
  BootstrapSnapshot,
  ConnectionSnapshot,
  DataRootCheck,
  DesktopSettings,
  ExitProgress,
  PromoEligibility,
  StartupInfo,
  UpdateStatus,
  IpcMethod,
  IpcParams,
  IpcResult,
} from "./types";
import { TAURI_EVENTS } from "./constants";
import {
  commands as coreCommands,
  type AccountCredentialsInput as CoreAccountCredentialsInput,
  type AccountInspectInput as CoreAccountInspectInput,
  type AccountPatch as CoreAccountPatch,
  type AccountPlanQueryInput as CoreAccountPlanQueryInput,
  type AccountPromoQueryInput as CoreAccountPromoQueryInput,
  type AccountRefreshStatusInput as CoreAccountRefreshStatusInput,
  type AccountReloginInput as CoreAccountReloginInput,
  type AddSubscriptionsInput as CoreAddSubscriptionsInput,
  type AppSettingsPatch as CoreAppSettingsPatch,
  type ChromeProfileImportParamsInput as CoreChromeProfileImportParamsInput,
  type ChromeProfileScanParamsInput as CoreChromeProfileScanParamsInput,
  type ConversationUpsertInput as CoreConversationUpsertInput,
  type CreateAccountInput as CoreCreateAccountInput,
  type CreateGroupInput as CoreCreateGroupInput,
  type CustomProxyDetailsDto as CoreCustomProxyDetailsDto,
  type EnvironmentResetInput as CoreEnvironmentResetInput,
  type EnvironmentUpdateInput as CoreEnvironmentUpdateInput,
  type GroupPatch as CoreGroupPatch,
  type HistoryQueryInput as CoreHistoryQueryInput,
  type IcloudAccountCreateInput as CoreIcloudAccountCreateInput,
  type IcloudAccountRemoveInput as CoreIcloudAccountRemoveInput,
  type IcloudAccountRenameInput as CoreIcloudAccountRenameInput,
  type IcloudAccountTargetInput as CoreIcloudAccountTargetInput,
  type IcloudDeleteInput as CoreIcloudDeleteInput,
  type IcloudLocalUpdateInput as CoreIcloudLocalUpdateInput,
  type IcloudPlanDeleteInput as CoreIcloudPlanDeleteInput,
  type IcloudSaveConfigInput as CoreIcloudSaveConfigInput,
  type IcloudSaveGlobalConfigInput as CoreIcloudSaveGlobalConfigInput,
  type ImportCustomProxyInput as CoreImportCustomProxyInput,
  type LoginStartInput as CoreLoginStartInput,
  type MailSettingsPatch as CoreMailSettingsPatch,
  type MailTestInput as CoreMailTestInput,
  type NetworkConfig as CoreNetworkConfig,
  type OperationListInput as CoreOperationListInput,
  type ProfileCleanInput as CoreProfileCleanInput,
  type ProfileKindNameInput as CoreProfileKindNameInput,
  type RefreshSubscriptionsInput as CoreRefreshSubscriptionsInput,
  type RemoveAccountInput as CoreRemoveAccountInput,
  type SaveCustomConfigInput as CoreSaveCustomConfigInput,
  type SelectorCheckInput as CoreSelectorCheckInput,
  type SetNodeDirectOutboundInput as CoreSetNodeDirectOutboundInput,
  type TemporaryWindowClearDataInput as CoreTemporaryWindowClearDataInput,
  type TemporaryWindowGroupCreateInput as CoreTemporaryWindowGroupCreateInput,
  type TemporaryWindowGroupRenameInput as CoreTemporaryWindowGroupRenameInput,
  type TemporaryWindowHomepagePresetAddInput as CoreTemporaryWindowHomepagePresetAddInput,
  type TemporaryWindowMoveGroupInput as CoreTemporaryWindowMoveGroupInput,
  type TemporaryWindowRestoreInput as CoreTemporaryWindowRestoreInput,
  type TemporaryWindowSaveInput as CoreTemporaryWindowSaveInput,
  type TestAllNodesInput as CoreTestAllNodesInput,
  type UpdateSubscriptionInput as CoreUpdateSubscriptionInput,
} from "./coreBindings";

// 规范化后端返回的错误对象，确保无论 Rust 抛出什么都有稳定的 code 和可读 message
export function normalizeApiError(error: unknown): ApiError {
  if (typeof error === "object" && error !== null) {
    const errObj = error as Record<string, unknown>;
    const code =
      typeof errObj.code === "string" && errObj.code.trim().length > 0
        ? errObj.code
        : "INTERNAL";
    const message =
      typeof errObj.message === "string" && errObj.message.trim().length > 0
        ? errObj.message
        : "发生了未知错误";
    const retryable = Boolean(errObj.retryable);
    return { code, message, retryable, details: errObj.details };
  }
  if (typeof error === "string") {
    return {
      code: "INTERNAL",
      message: error,
      retryable: false,
    };
  }
  return {
    code: "INTERNAL",
    message: "内部服务异常",
    retryable: false,
  };
}

// 统一业务调用通道：全部方法直连单进程 tauri-specta 强类型命令
export async function agentCall<M extends IpcMethod>(
  method: M,
  params: IpcParams<M>,
  _commandId?: string
): Promise<IpcResult<M>> {
  try {
    const raw = (params ?? {}) as Record<string, unknown>;
    switch (method) {
      case "accounts.list":
        return (await coreCommands.coreListAccounts()) as unknown as IpcResult<M>;
      case "accounts.create":
        return (await coreCommands.coreCreateAccount(
          raw as CoreCreateAccountInput
        )) as unknown as IpcResult<M>;
      case "accounts.update":
        return (await coreCommands.coreUpdateAccount(
          String(raw.id ?? ""),
          (raw.patch ?? {}) as CoreAccountPatch
        )) as unknown as IpcResult<M>;
      case "accounts.remove": {
        const input: CoreRemoveAccountInput = {
          id: String(raw.id ?? ""),
          ...(typeof raw.profileAction === "string" ? { profileAction: raw.profileAction } : {}),
        };
        return (await coreCommands.coreRemoveAccount(input)) as unknown as IpcResult<M>;
      }
      case "groups.list":
        return (await coreCommands.coreListGroups()) as unknown as IpcResult<M>;
      case "groups.create":
        return (await coreCommands.coreCreateGroup(
          raw as CoreCreateGroupInput
        )) as unknown as IpcResult<M>;
      case "groups.update":
        return (await coreCommands.coreUpdateGroup(
          String(raw.id ?? ""),
          (raw.patch ?? {}) as CoreGroupPatch
        )) as unknown as IpcResult<M>;
      case "groups.remove":
        return (await coreCommands.coreRemoveGroup(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "settings.get":
        return (await coreCommands.coreGetSettings()) as unknown as IpcResult<M>;
      case "settings.update":
        return (await coreCommands.coreUpdateSettings(
          (raw.patch ?? raw) as CoreAppSettingsPatch
        )) as unknown as IpcResult<M>;
      case "accounts.setCredentials":
        return (await coreCommands.coreAccountsSetCredentials(
          raw as unknown as CoreAccountCredentialsInput
        )) as unknown as IpcResult<M>;
      case "accounts.readAccessTokens":
        return (await coreCommands.coreAccountsReadAccessTokens(
          Array.isArray(raw.ids) ? (raw.ids as string[]) : []
        )) as unknown as IpcResult<M>;
      case "accounts.checkPlans":
        return (await coreCommands.coreAccountsCheckPlans(
          raw as unknown as CoreAccountPlanQueryInput
        )) as unknown as IpcResult<M>;
      case "accounts.checkPromos":
        return (await coreCommands.coreAccountsCheckPromos(
          raw as unknown as CoreAccountPromoQueryInput
        )) as unknown as IpcResult<M>;
      case "network.getCapabilities":
        return (await coreCommands.coreNetworkGetCapabilities()) as unknown as IpcResult<M>;
      case "vps.list": {
        return (await coreCommands.coreVpsList()) as IpcResult<M>;
      }
      case "vps.save": {
        const input = params as IpcParams<"vps.save">;
        return (await coreCommands.coreVpsSave(input.input)) as IpcResult<M>;
      }
      case "vps.remove": {
        const input = params as IpcParams<"vps.remove">;
        return (await coreCommands.coreVpsRemove(input.id, input.removeProxies)) as IpcResult<M>;
      }
      case "vps.trustHostKey": {
        const input = params as IpcParams<"vps.trustHostKey">;
        return (await coreCommands.coreVpsTrustHostKey(input.id, input.nonce, input.replace)) as IpcResult<M>;
      }
      case "vps.probe": {
        const input = params as IpcParams<"vps.probe">;
        return (await coreCommands.coreVpsProbe(input.input)) as IpcResult<M>;
      }
      case "vps.deploy": {
        const input = params as IpcParams<"vps.deploy">;
        return (await coreCommands.coreVpsDeploy(input.input)) as IpcResult<M>;
      }
      case "vps.verify": {
        const input = params as IpcParams<"vps.verify">;
        return (await coreCommands.coreVpsVerify(input.input)) as IpcResult<M>;
      }
      case "vps.diagnose": {
        const input = params as IpcParams<"vps.diagnose">;
        return (await coreCommands.coreVpsDiagnose(input.input)) as IpcResult<M>;
      }
      case "vps.cancelRun": {
        const input = params as IpcParams<"vps.cancelRun">;
        return (await coreCommands.coreVpsCancelRun(input.id)) as IpcResult<M>;
      }
      case "vps.listRuns": {
        const input = params as IpcParams<"vps.listRuns">;
        return (await coreCommands.coreVpsListRuns(input.id)) as IpcResult<M>;
      }
      case "vps.renderArtifacts": {
        const input = params as IpcParams<"vps.renderArtifacts">;
        return (await coreCommands.coreVpsRenderArtifacts(input.input)) as IpcResult<M>;
      }
      case "vps.readCloneCommand": {
        const input = params as IpcParams<"vps.readCloneCommand">;
        return (await coreCommands.coreVpsReadCloneCommand(input.id, input.confirmed)) as IpcResult<M>;
      }
      case "vps.exportArtifacts": {
        const input = params as IpcParams<"vps.exportArtifacts">;
        return (await coreCommands.coreVpsExportArtifacts(input.input, input.folder)) as IpcResult<M>;
      }
      case "vps.importToProxies": {
        const input = params as IpcParams<"vps.importToProxies">;
        return (await coreCommands.coreVpsImportToProxies(input.input)) as IpcResult<M>;
      }
      case "vps.clashPoolPreview": {
        const input = params as IpcParams<"vps.clashPoolPreview">;
        return (await coreCommands.coreVpsClashPoolPreview(input.input, input.folder)) as IpcResult<M>;
      }
      case "vps.clashPoolApply": {
        const input = params as IpcParams<"vps.clashPoolApply">;
        return (await coreCommands.coreVpsClashPoolApply(input.input, input.folder, input.preview)) as IpcResult<M>;
      }
      case "vps.manual": {
        const input = params as IpcParams<"vps.manual">;
        return (await coreCommands.coreVpsManual(input.config)) as IpcResult<M>;
      }
      case "doPool.state": {
        return (await coreCommands.coreDoPoolState()) as IpcResult<M>;
      }
      case "doPool.saveSettings": {
        const input = params as IpcParams<"doPool.saveSettings">;
        return (await coreCommands.coreDoPoolSaveSettings(input.settings)) as IpcResult<M>;
      }
      case "doPool.saveAutoDownSchedule": {
        const input = params as IpcParams<"doPool.saveAutoDownSchedule">;
        return (await coreCommands.coreDoPoolSaveAutoDownSchedule(input.input)) as IpcResult<M>;
      }
      case "doPool.startAutoDownCountdown": {
        const input = params as IpcParams<"doPool.startAutoDownCountdown">;
        return (await coreCommands.coreDoPoolStartAutoDownCountdown(input.input)) as IpcResult<M>;
      }
      case "doPool.cancelAutoDownCountdown": {
        return (await coreCommands.coreDoPoolCancelAutoDownCountdown()) as IpcResult<M>;
      }
      case "doPool.createPresetLocal": {
        const input = params as IpcParams<"doPool.createPresetLocal">;
        return (await coreCommands.coreDoPoolCreatePresetLocal(input.input)) as IpcResult<M>;
      }
      case "doPool.clonePresetFromVps": {
        const input = params as IpcParams<"doPool.clonePresetFromVps">;
        return (await coreCommands.coreDoPoolClonePresetFromVps(input.input)) as IpcResult<M>;
      }
      case "doPool.importPresetManual": {
        const input = params as IpcParams<"doPool.importPresetManual">;
        return (await coreCommands.coreDoPoolImportPresetManual(input.input)) as IpcResult<M>;
      }
      case "doPool.activatePreset": {
        const input = params as IpcParams<"doPool.activatePreset">;
        return (await coreCommands.coreDoPoolActivatePreset(input.id)) as IpcResult<M>;
      }
      case "doPool.removePreset": {
        const input = params as IpcParams<"doPool.removePreset">;
        return (await coreCommands.coreDoPoolRemovePreset(input.id)) as IpcResult<M>;
      }
      case "doPool.saveAccount": {
        const input = params as IpcParams<"doPool.saveAccount">;
        return (await coreCommands.coreDoAccountSave(input.input)) as IpcResult<M>;
      }
      case "doPool.removeAccount": {
        const input = params as IpcParams<"doPool.removeAccount">;
        return (await coreCommands.coreDoAccountRemove(input.input)) as IpcResult<M>;
      }
      case "doPool.purgeAccountProfile": {
        const input = params as IpcParams<"doPool.purgeAccountProfile">;
        return (await coreCommands.coreDoAccountPurgeProfile(input.id)) as IpcResult<M>;
      }
      case "doPool.openAccountBrowser": {
        const input = params as IpcParams<"doPool.openAccountBrowser">;
        return (await coreCommands.coreDoAccountOpenBrowser(input.input)) as IpcResult<M>;
      }
      case "doPool.closeAccountBrowser": {
        const input = params as IpcParams<"doPool.closeAccountBrowser">;
        return (await coreCommands.coreDoAccountCloseBrowser(input.accountId)) as IpcResult<M>;
      }
      case "doPool.deleteSnapshot": {
        const input = params as IpcParams<"doPool.deleteSnapshot">;
        return (await coreCommands.coreDoSnapshotDelete(input.input)) as IpcResult<M>;
      }
      case "doPool.importJson": {
        const input = params as IpcParams<"doPool.importJson">;
        return (await coreCommands.coreDoPoolImportJson(input.input)) as IpcResult<M>;
      }
      case "doPool.fetchCatalog": {
        const input = params as IpcParams<"doPool.fetchCatalog">;
        return (await coreCommands.coreDoPoolFetchCatalog(input.input)) as IpcResult<M>;
      }
      case "doPool.sync": {
        const input = params as IpcParams<"doPool.sync">;
        return (await coreCommands.coreDoPoolSync(input.input)) as IpcResult<M>;
      }
      case "doPool.buildSnapshots": {
        const input = params as IpcParams<"doPool.buildSnapshots">;
        return (await coreCommands.coreDoPoolBuildSnapshots(input.input)) as IpcResult<M>;
      }
      case "doPool.up": {
        const input = params as IpcParams<"doPool.up">;
        return (await coreCommands.coreDoPoolUp(input.input)) as IpcResult<M>;
      }
      case "doPool.down": {
        const input = params as IpcParams<"doPool.down">;
        return (await coreCommands.coreDoPoolDown(input.input)) as IpcResult<M>;
      }
      case "doPool.recreateDroplet": {
        const input = params as IpcParams<"doPool.recreateDroplet">;
        return (await coreCommands.coreDoPoolRecreateDroplet(input.input)) as IpcResult<M>;
      }
      case "doPool.importProxies": {
        const input = params as IpcParams<"doPool.importProxies">;
        return (await coreCommands.coreDoPoolImportProxies(input.input)) as IpcResult<M>;
      }
      case "doPool.cancelRun": {
        const input = params as IpcParams<"doPool.cancelRun">;
        return (await coreCommands.coreDoPoolCancelRun(input.id)) as IpcResult<M>;
      }
      case "doPool.renderArtifacts": {
        const input = params as IpcParams<"doPool.renderArtifacts">;
        return (await coreCommands.coreDoPoolRenderArtifacts(input.input)) as IpcResult<M>;
      }
      case "doPool.exportJson": {
        const input = params as IpcParams<"doPool.exportJson">;
        return (await coreCommands.coreDoPoolExportJson(input.input)) as IpcResult<M>;
      }
      case "doPool.exportBundle": {
        const input = params as IpcParams<"doPool.exportBundle">;
        return (await coreCommands.coreDoPoolExportBundle(input.input)) as IpcResult<M>;
      }
      case "doPool.clashSyncPreview": {
        const input = params as IpcParams<"doPool.clashSyncPreview">;
        return (await coreCommands.coreDoPoolClashSyncPreview(input.input)) as IpcResult<M>;
      }
      case "doPool.clashSyncApply": {
        const input = params as IpcParams<"doPool.clashSyncApply">;
        return (await coreCommands.coreDoPoolClashSyncApply(input.input, input.preview)) as IpcResult<M>;
      }
      case "network.getConfig":
        return (await coreCommands.coreNetworkGetConfig()) as unknown as IpcResult<M>;
      case "network.updateConfig":
        return (await coreCommands.coreNetworkUpdateConfig(
          raw as unknown as CoreNetworkConfig
        )) as unknown as IpcResult<M>;
      case "proxies.getState":
        return (await coreCommands.coreProxiesGetState()) as unknown as IpcResult<M>;
      case "proxies.importSubscription":
        return (await coreCommands.coreProxiesImportSubscription(
          String(raw.url ?? "")
        )) as unknown as IpcResult<M>;
      case "proxies.addSubscriptions":
        return (await coreCommands.coreProxiesAddSubscriptions(
          raw as unknown as CoreAddSubscriptionsInput
        )) as unknown as IpcResult<M>;
      case "proxies.updateSubscription":
        return (await coreCommands.coreProxiesUpdateSubscription(
          raw as unknown as CoreUpdateSubscriptionInput
        )) as unknown as IpcResult<M>;
      case "proxies.refreshSubscriptions":
        return (await coreCommands.coreProxiesRefreshSubscriptions(
          raw as unknown as CoreRefreshSubscriptionsInput
        )) as unknown as IpcResult<M>;
      case "proxies.removeSubscription":
        return (await coreCommands.coreProxiesRemoveSubscription(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "proxies.refreshSubscription":
        return (await coreCommands.coreProxiesRefreshSubscription()) as unknown as IpcResult<M>;
      case "proxies.importCustom":
        return (await coreCommands.coreProxiesImportCustom(
          raw as unknown as CoreImportCustomProxyInput
        )) as unknown as IpcResult<M>;
      case "proxies.previewCustomConfig":
        return (await coreCommands.coreProxiesPreviewCustomConfig(
          String(raw.input ?? "")
        )) as unknown as IpcResult<M>;
      case "proxies.getCustom":
        return (await coreCommands.coreProxiesGetCustom(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "proxies.getCustomConfig":
        return (await coreCommands.coreProxiesGetCustomConfig(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "proxies.saveCustom":
        return (await coreCommands.coreProxiesSaveCustom(
          raw as unknown as CoreCustomProxyDetailsDto
        )) as unknown as IpcResult<M>;
      case "proxies.saveCustomConfig":
        return (await coreCommands.coreProxiesSaveCustomConfig(
          raw as unknown as CoreSaveCustomConfigInput
        )) as unknown as IpcResult<M>;
      case "proxies.renameCustom":
        return (await coreCommands.coreProxiesRenameCustom(
          String(raw.id ?? ""),
          String(raw.name ?? "")
        )) as unknown as IpcResult<M>;
      case "proxies.renameNode":
        return (await coreCommands.coreProxiesRenameNode(
          String(raw.id ?? ""),
          raw.name == null ? null : String(raw.name)
        )) as unknown as IpcResult<M>;
      case "proxies.removeCustom":
        return (await coreCommands.coreProxiesRemoveCustom(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "proxies.setRuntimeDirectory": {
        const dir = raw.directory ?? raw.clashVergeDir ?? null;
        return (await coreCommands.coreProxiesSetRuntimeDirectory(
          dir == null ? null : String(dir)
        )) as unknown as IpcResult<M>;
      }
      case "proxies.setNodeEnabled":
        return (await coreCommands.coreProxiesSetNodeEnabled(
          String(raw.id ?? ""),
          Boolean(raw.enabled)
        )) as unknown as IpcResult<M>;
      case "proxies.setNodeDirectOutbound":
        return (await coreCommands.coreProxiesSetNodeDirectOutbound(
          raw as unknown as CoreSetNodeDirectOutboundInput
        )) as unknown as IpcResult<M>;
      case "proxies.testNode":
        return (await coreCommands.coreProxiesTestNode(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "proxies.testAll":
        return (await coreCommands.coreProxiesTestAll(
          raw as unknown as CoreTestAllNodesInput
        )) as unknown as IpcResult<M>;
      case "mail.getSettings":
        return (await coreCommands.coreMailGetSettings()) as unknown as IpcResult<M>;
      case "mail.updateSettings":
        return (await coreCommands.coreMailUpdateSettings(
          (raw.patch ?? raw) as CoreMailSettingsPatch
        )) as unknown as IpcResult<M>;
      case "mail.testConnection":
        return (await coreCommands.coreMailTestConnection(
          raw as CoreMailTestInput
        )) as unknown as IpcResult<M>;
      case "browserRuns.list":
        return (await coreCommands.coreBrowserRunsList()) as unknown as IpcResult<M>;
      case "browserRuns.close":
        return (await coreCommands.coreBrowserRunsClose(
          String(raw.browserRunId ?? "")
        )) as unknown as IpcResult<M>;
      case "browser.listOpenPages":
        return (await coreCommands.coreBrowserListOpenPages()) as unknown as IpcResult<M>;
      case "browser.openPage":
        return (await coreCommands.coreBrowserOpenPage(
          String(raw.accountId ?? ""),
          raw.url == null ? null : String(raw.url)
        )) as unknown as IpcResult<M>;
      case "browser.closePage":
        return (await coreCommands.coreBrowserClosePage(
          String(raw.accountId ?? "")
        )) as unknown as IpcResult<M>;
      case "accounts.getStatus":
        return (await coreCommands.coreAccountsGetStatus(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "accounts.refreshStatus":
        return (await coreCommands.coreAccountsRefreshStatus(
          raw as unknown as CoreAccountRefreshStatusInput
        )) as unknown as IpcResult<M>;
      case "accounts.inspect":
        return (await coreCommands.coreAccountsInspect(
          raw as unknown as CoreAccountInspectInput
        )) as unknown as IpcResult<M>;
      case "environments.get":
        return (await coreCommands.coreEnvironmentsGet(
          String(raw.accountId ?? "")
        )) as unknown as IpcResult<M>;
      case "environments.update":
        return (await coreCommands.coreEnvironmentsUpdate(
          raw as unknown as CoreEnvironmentUpdateInput
        )) as unknown as IpcResult<M>;
      case "environments.reset":
        return (await coreCommands.coreEnvironmentsReset(
          raw as unknown as CoreEnvironmentResetInput
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.list":
        return (await coreCommands.coreTemporaryWindowsList()) as unknown as IpcResult<M>;
      case "temporaryWindows.save":
        return (await coreCommands.coreTemporaryWindowsSave(
          raw as unknown as CoreTemporaryWindowSaveInput
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.open":
        return (await coreCommands.coreTemporaryWindowsOpen(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.close":
        return (await coreCommands.coreTemporaryWindowsClose(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.remove":
        return (await coreCommands.coreTemporaryWindowsRemove(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.detectRegion":
        return (await coreCommands.coreTemporaryWindowsDetectRegion(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.clearData":
        return (await coreCommands.coreTemporaryWindowsClearData(
          raw as unknown as CoreTemporaryWindowClearDataInput
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.scanChromeProfiles":
        return (await coreCommands.coreTemporaryWindowsScanChromeProfiles(
          raw as unknown as CoreChromeProfileScanParamsInput
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.importChromeProfiles":
        return (await coreCommands.coreTemporaryWindowsImportChromeProfiles(
          raw as unknown as CoreChromeProfileImportParamsInput
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.listTrash":
        return (await coreCommands.coreTemporaryWindowsListTrash()) as unknown as IpcResult<M>;
      case "temporaryWindows.restore":
        return (await coreCommands.coreTemporaryWindowsRestore(
          raw as unknown as CoreTemporaryWindowRestoreInput
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.purgeTrash":
        return (await coreCommands.coreTemporaryWindowsPurgeTrash(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.emptyTrash":
        return (await coreCommands.coreTemporaryWindowsEmptyTrash()) as unknown as IpcResult<M>;
      case "temporaryWindows.listHomepagePresets":
        return (await coreCommands.coreTemporaryWindowsListHomepagePresets()) as unknown as IpcResult<M>;
      case "temporaryWindows.addHomepagePreset":
        return (await coreCommands.coreTemporaryWindowsAddHomepagePreset(
          raw as unknown as CoreTemporaryWindowHomepagePresetAddInput
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.removeHomepagePreset":
        return (await coreCommands.coreTemporaryWindowsRemoveHomepagePreset(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.listGroups":
        return (await coreCommands.coreTemporaryWindowsListGroups()) as unknown as IpcResult<M>;
      case "temporaryWindows.createGroup":
        return (await coreCommands.coreTemporaryWindowsCreateGroup(
          raw as unknown as CoreTemporaryWindowGroupCreateInput
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.renameGroup":
        return (await coreCommands.coreTemporaryWindowsRenameGroup(
          raw as unknown as CoreTemporaryWindowGroupRenameInput
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.removeGroup":
        return (await coreCommands.coreTemporaryWindowsRemoveGroup(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "temporaryWindows.moveToGroup":
        return (await coreCommands.coreTemporaryWindowsMoveToGroup(
          raw as unknown as CoreTemporaryWindowMoveGroupInput
        )) as unknown as IpcResult<M>;
      case "browser.startLogin":
        return (await coreCommands.coreBrowserStartLogin(
          raw as unknown as CoreLoginStartInput
        )) as unknown as IpcResult<M>;
      case "browser.getTask":
        return (await coreCommands.coreBrowserGetTask(
          String(raw.taskId ?? "")
        )) as unknown as IpcResult<M>;
      case "accounts.runNow":
        return (await coreCommands.coreAccountsRunNow(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "accounts.checkSelectors":
        return (await coreCommands.coreAccountsCheckSelectors(
          raw as unknown as CoreSelectorCheckInput
        )) as unknown as IpcResult<M>;
      case "accounts.relogin":
        return (await coreCommands.coreAccountsRelogin(
          raw as unknown as CoreAccountReloginInput
        )) as unknown as IpcResult<M>;
      case "conversations.list":
        return (await coreCommands.coreConversationsList()) as unknown as IpcResult<M>;
      case "conversations.upsert":
        return (await coreCommands.coreConversationsUpsert(
          raw as unknown as CoreConversationUpsertInput
        )) as unknown as IpcResult<M>;
      case "conversations.remove":
        return (await coreCommands.coreConversationsRemove(
          String(raw.name ?? "")
        )) as unknown as IpcResult<M>;
      case "accounts.history":
      case "history.query":
        return (await coreCommands.coreHistoryQuery(
          raw as unknown as CoreHistoryQueryInput
        )) as unknown as IpcResult<M>;
      case "history.listAccounts":
        return (await coreCommands.coreHistoryListAccounts()) as unknown as IpcResult<M>;
      case "icloud.getState":
        return (await coreCommands.coreIcloudGetState()) as unknown as IpcResult<M>;
      case "icloud.getAccountState":
        return (await coreCommands.coreIcloudGetAccountState(
          raw as unknown as CoreIcloudAccountTargetInput
        )) as unknown as IpcResult<M>;
      case "icloud.addAccount":
        return (await coreCommands.coreIcloudAddAccount(
          raw as unknown as CoreIcloudAccountCreateInput
        )) as unknown as IpcResult<M>;
      case "icloud.renameAccount":
        return (await coreCommands.coreIcloudRenameAccount(
          raw as unknown as CoreIcloudAccountRenameInput
        )) as unknown as IpcResult<M>;
      case "icloud.removeAccount":
        return (await coreCommands.coreIcloudRemoveAccount(
          raw as unknown as CoreIcloudAccountRemoveInput
        )) as unknown as IpcResult<M>;
      case "icloud.saveConfig":
        return (await coreCommands.coreIcloudSaveConfig(
          raw as unknown as CoreIcloudSaveConfigInput
        )) as unknown as IpcResult<M>;
      case "icloud.saveGlobalConfig":
        return (await coreCommands.coreIcloudSaveGlobalConfig(
          raw as unknown as CoreIcloudSaveGlobalConfigInput
        )) as unknown as IpcResult<M>;
      case "icloud.open":
        return (await coreCommands.coreIcloudOpen(
          raw as unknown as CoreIcloudAccountTargetInput
        )) as unknown as IpcResult<M>;
      case "icloud.close":
        return (await coreCommands.coreIcloudClose(
          raw as unknown as CoreIcloudAccountTargetInput
        )) as unknown as IpcResult<M>;
      case "icloud.sync":
        return (await coreCommands.coreIcloudSync(
          raw as unknown as CoreIcloudAccountTargetInput
        )) as unknown as IpcResult<M>;
      case "icloud.create":
        return (await coreCommands.coreIcloudCreate(
          raw as unknown as CoreIcloudAccountTargetInput
        )) as unknown as IpcResult<M>;
      case "icloud.runNow":
        return (await coreCommands.coreIcloudRunNow(
          raw as unknown as CoreIcloudAccountTargetInput
        )) as unknown as IpcResult<M>;
      case "icloud.planDelete":
        return (await coreCommands.coreIcloudPlanDelete(
          raw as unknown as CoreIcloudPlanDeleteInput
        )) as unknown as IpcResult<M>;
      case "icloud.delete":
        return (await coreCommands.coreIcloudDelete(
          raw as unknown as CoreIcloudDeleteInput
        )) as unknown as IpcResult<M>;
      case "icloud.cancelDelete":
        return (await coreCommands.coreIcloudCancelDelete()) as unknown as IpcResult<M>;
      case "icloud.stop":
        return (await coreCommands.coreIcloudStop(
          raw as unknown as CoreIcloudAccountTargetInput
        )) as unknown as IpcResult<M>;
      case "icloud.updateLocal":
        return (await coreCommands.coreIcloudUpdateLocal(
          raw as unknown as CoreIcloudLocalUpdateInput
        )) as unknown as IpcResult<M>;
      case "icloud.acknowledge":
        return (await coreCommands.coreIcloudAcknowledge(
          raw as unknown as CoreIcloudAccountTargetInput
        )) as unknown as IpcResult<M>;
      case "profiles.scan":
        return (await coreCommands.coreProfilesScan()) as unknown as IpcResult<M>;
      case "profiles.cleanCache":
        return (await coreCommands.coreProfilesCleanCache(
          raw as CoreProfileCleanInput
        )) as unknown as IpcResult<M>;
      case "profiles.archiveOrphan":
        return (await coreCommands.coreProfilesArchiveOrphan(
          String(raw.name ?? "")
        )) as unknown as IpcResult<M>;
      case "profiles.purgeOrphan":
        return (await coreCommands.coreProfilesPurgeOrphan(
          String(raw.name ?? "")
        )) as unknown as IpcResult<M>;
      case "profiles.purgeOwnedOrphan":
        return (await coreCommands.coreProfilesPurgeOwnedOrphan(
          raw as unknown as CoreProfileKindNameInput
        )) as unknown as IpcResult<M>;
      case "profiles.restoreArchive":
        return (await coreCommands.coreProfilesRestoreArchive(
          String(raw.name ?? "")
        )) as unknown as IpcResult<M>;
      case "profiles.purgeArchive":
        return (await coreCommands.coreProfilesPurgeArchive(
          String(raw.name ?? "")
        )) as unknown as IpcResult<M>;
      case "scheduler.getState":
        return (await coreCommands.coreSchedulerGetState()) as unknown as IpcResult<M>;
      case "scheduler.start":
        return (await coreCommands.coreSchedulerStart()) as unknown as IpcResult<M>;
      case "scheduler.stop":
        return (await coreCommands.coreSchedulerStop()) as unknown as IpcResult<M>;
      case "operations.get":
        return (await coreCommands.coreOperationsGet(
          String(raw.id ?? "")
        )) as unknown as IpcResult<M>;
      case "operations.listActive":
        return (await coreCommands.coreOperationsListActive()) as unknown as IpcResult<M>;
      case "operations.list":
        return (await coreCommands.coreOperationsList(
          raw as CoreOperationListInput
        )) as unknown as IpcResult<M>;
      case "queue.getSnapshot":
        return (await coreCommands.coreQueueGetSnapshot()) as unknown as IpcResult<M>;
      case "system.getActivity":
        return (await coreCommands.coreSystemGetActivity()) as unknown as IpcResult<M>;
      case "system.bootstrap":
        return (await coreCommands.coreBootstrap()) as unknown as IpcResult<M>;
      default: {
        const unhandled: never = method;
        throw {
          code: "NOT_IMPLEMENTED",
          message: `未实现的单进程核心命令：${String(unhandled)}`,
          retryable: false,
        } satisfies ApiError;
      }
    }
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 用户二次确认后重置主密钥并清空不可解密的敏感凭据
export async function resetKeyAndSecrets(confirm: boolean): Promise<BootstrapSnapshot> {
  try {
    return (await coreCommands.coreResetKeyAndSecrets(confirm)) as unknown as BootstrapSnapshot;
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 生成用于变更类操作的幂等键
export async function newCommandId(): Promise<string> {
  try {
    return await coreCommands.newCommandId();
  } catch {
    return "xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx".replace(/[xy]/g, (c) => {
      const r = (Math.random() * 16) | 0;
      const v = c === "x" ? r : (r & 0x3) | 0x8;
      return v.toString(16);
    });
  }
}

// 获取启动期初始信息
export async function getStartupInfo(): Promise<StartupInfo> {
  try {
    return (await coreCommands.getStartupInfo()) as StartupInfo;
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 初始化并连接进程内核心（start=true 允许在空白目录首次建库）
export async function connectAgent(start: boolean): Promise<ConnectionSnapshot> {
  try {
    return await coreCommands.connectAgent(start);
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 手动触发一次全量状态快照同步
export async function refreshBootstrap(): Promise<void> {
  try {
    await coreCommands.refreshBootstrap();
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 保存桌面客户端设置（保存至 desktop.json）
export async function saveSettings(next: DesktopSettings): Promise<void> {
  try {
    await coreCommands.saveSettings(next);
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 排空核心检查点并安全退出应用
export async function exitAll(force = false): Promise<void> {
  try {
    await coreCommands.exitAll(force);
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 隐藏窗口至系统托盘
export async function hideToTray(): Promise<void> {
  try {
    await coreCommands.hideToTray();
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 托盘触发需要用户选择的动作时，让承载询问框的主窗口可见。
export async function showMainWindow(): Promise<void> {
  try {
    const window = getCurrentWindow();
    await window.show();
    await window.unminimize();
    await window.setFocus();
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 检查数据目录有效性
export async function checkDataRoot(path: string): Promise<DataRootCheck> {
  try {
    return await coreCommands.checkDataRoot(path);
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 切换并指定新的数据目录（需要重启生效）
export async function useDataRoot(path: string): Promise<void> {
  try {
    await coreCommands.useDataRoot(path);
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 检查应用自更新
export async function checkUpdate(): Promise<UpdateStatus> {
  try {
    return await coreCommands.checkUpdate();
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 安装应用自更新
export async function installUpdate(): Promise<void> {
  try {
    await coreCommands.installUpdate();
  } catch (error) {
    throw normalizeApiError(error);
  }
}

// 账号原始对象字段兼容归一化
export function normalizeAccount(raw: unknown): Account {
  const r = (typeof raw === "object" && raw !== null ? raw : {}) as Record<string, unknown>;
  const id = typeof r.id === "string" ? r.id : String(r.accountId ?? "");
  const email = typeof r.email === "string" && r.email.length > 0 ? r.email : null;
  const note = typeof r.note === "string" ? r.note : "";
  const enabled = typeof r.enabled === "boolean" ? r.enabled : true;
  const groupId = typeof r.groupId === "string" && r.groupId.length > 0 ? r.groupId : null;
  const groupName = typeof r.groupName === "string" ? r.groupName : null;
  const switchRule = r.switchRule === "sequential" ? "sequential" : "random";
  const minWindows = typeof r.minWindows === "number" && r.minWindows >= 1 ? r.minWindows : 1;
  const maxWindows = typeof r.maxWindows === "number" && r.maxWindows >= 1 ? r.maxWindows : 1;

  let status = "unknown";
  if (typeof r.status === "string" && r.status.length > 0) {
    status = r.status;
  } else if (typeof r.state === "string" && r.state.length > 0) {
    status = r.state;
  } else if (Object.hasOwn(r, "state") && r.state === null) {
    status = "unknown";
  } else if (r.loggedIn === false) {
    status = "out";
  } else if (r.loggedIn === true) {
    status = "ok";
  }

  const statusCheckedAt =
    typeof r.statusCheckedAt === "string"
      ? r.statusCheckedAt
      : typeof r.checkedAt === "string"
      ? r.checkedAt
      : null;

  const stale = Boolean(r.stale);
  const lastCheckState = typeof r.lastCheckState === "string" ? r.lastCheckState : null;
  const lastCheckDetail = typeof r.lastCheckDetail === "string" ? r.lastCheckDetail : null;
  const promoEligibility = (
    r.promoEligibility === "free_trial" ||
    r.promoEligibility === "half_price" ||
    r.promoEligibility === "both" ||
    r.promoEligibility === "none"
  )
    ? (r.promoEligibility satisfies PromoEligibility)
    : null;
  const promoCheckedAt =
    typeof r.promoCheckedAt === "string" ? r.promoCheckedAt : null;
  const promoStale = Boolean(r.promoStale);
  const promoCheckDetail =
    typeof r.promoCheckDetail === "string" ? r.promoCheckDetail : null;
  const exitNode =
    typeof r.exitNode === "string"
      ? r.exitNode
      : typeof r.proxyName === "string"
      ? r.proxyName
      : null;
  const exitNodeMissing = Boolean(r.exitNodeMissing || r.proxyMissing);

  const rotationTopic =
    typeof r.rotationTopic === "string"
      ? r.rotationTopic
      : typeof r.rotationCurrentSet === "string"
      ? r.rotationCurrentSet
      : null;

  const rotationDone =
    typeof r.rotationDone === "number"
      ? r.rotationDone
      : typeof r.rotationWindowsDone === "number"
      ? r.rotationWindowsDone
      : 0;

  const rotationTarget =
    typeof r.rotationTarget === "number"
      ? r.rotationTarget
      : typeof r.rotationWindowsTarget === "number"
      ? r.rotationWindowsTarget
      : 0;

  const nextRunAt = typeof r.nextRunAt === "string" ? r.nextRunAt : null;
  const lastRunAt = typeof r.lastRunAt === "string" ? r.lastRunAt : null;
  const lastRunOk = typeof r.lastRunOk === "boolean" ? r.lastRunOk : null;
  const lastRunReason =
    typeof r.lastRunReason === "string"
      ? r.lastRunReason
      : typeof r.statusDetail === "string"
      ? r.statusDetail
      : null;

  const pageOpen = Boolean(r.pageOpen);
  const running = Boolean(r.running);
  const profileDir = typeof r.profileDir === "string" ? r.profileDir : undefined;
  const gptName = typeof r.gptName === "string" ? r.gptName : null;

  return {
    id,
    email,
    note,
    enabled,
    groupId,
    groupName,
    switchRule,
    minWindows,
    maxWindows,
    status,
    statusCheckedAt,
    stale,
    lastCheckState,
    lastCheckDetail,
    promoEligibility,
    promoCheckedAt,
    promoStale,
    promoCheckDetail,
    planType: typeof r.planType === "string" ? r.planType : null,
    planCheckedAt: typeof r.planCheckedAt === "string" ? r.planCheckedAt : null,
    planCheckDetail: typeof r.planCheckDetail === "string" ? r.planCheckDetail : null,
    hasAccessToken: typeof r.hasAccessToken === "boolean" ? r.hasAccessToken : undefined,
    accessTokenExpiresAt: typeof r.accessTokenExpiresAt === "string" ? r.accessTokenExpiresAt : null,
    hasPassword: typeof r.hasPassword === "boolean" ? r.hasPassword : undefined,
    hasTotpSecret: typeof r.hasTotpSecret === "boolean" ? r.hasTotpSecret : undefined,
    exitNode,
    exitNodeMissing,
    rotationTopic,
    rotationDone,
    rotationTarget,
    nextRunAt,
    lastRunAt,
    lastRunOk,
    lastRunReason,
    pageOpen,
    profileDir,
    gptName,
    running,
  };
}

// 统一监听各种 Tauri 事件
export async function subscribeTauriEvents(handlers: {
  onBootstrap?: (snapshot: BootstrapSnapshot) => void;
  onAgentEvent?: (event: AgentEventEnvelope) => void;
  onConnection?: (conn: ConnectionSnapshot) => void;
  onUpdate?: (update: UpdateStatus) => void;
  onTrayAction?: (action: string) => void;
  onCloseRequested?: () => void;
  onExitProgress?: (progress: ExitProgress) => void;
}): Promise<UnlistenFn[]> {
  const unlisteners: UnlistenFn[] = [];

  if (handlers.onBootstrap) {
    unlisteners.push(
      await listen<BootstrapSnapshot>(TAURI_EVENTS.BOOTSTRAP, (e) => {
        handlers.onBootstrap?.(e.payload);
      })
    );
  }

  if (handlers.onAgentEvent) {
    unlisteners.push(
      await listen<AgentEventEnvelope>(TAURI_EVENTS.AGENT_EVENT, (e) => {
        handlers.onAgentEvent?.(e.payload);
      })
    );
  }

  if (handlers.onConnection) {
    unlisteners.push(
      await listen<ConnectionSnapshot>(TAURI_EVENTS.CONNECTION, (e) => {
        handlers.onConnection?.(e.payload);
      })
    );
  }

  if (handlers.onUpdate) {
    unlisteners.push(
      await listen<UpdateStatus>(TAURI_EVENTS.UPDATE, (e) => {
        handlers.onUpdate?.(e.payload);
      })
    );
  }

  if (handlers.onTrayAction) {
    unlisteners.push(
      await listen<string>(TAURI_EVENTS.TRAY_ACTION, (e) => {
        handlers.onTrayAction?.(e.payload);
      })
    );
  }

  if (handlers.onExitProgress) {
    unlisteners.push(
      await listen<ExitProgress>(TAURI_EVENTS.EXIT, (event) => {
        handlers.onExitProgress?.(event.payload);
      })
    );
  }

  if (handlers.onCloseRequested) {
    unlisteners.push(
      await listen<void>(TAURI_EVENTS.CLOSE_REQUESTED, () => {
        handlers.onCloseRequested?.();
      })
    );
  }

  return unlisteners;
}
