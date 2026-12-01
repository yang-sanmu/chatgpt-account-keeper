/* eslint-disable */
/**
 * GENERATED FILE — DO NOT EDIT.
 * Sources: contracts/ipc-v1.schema.json, contracts/ipc-v1.methods.schema.json,
 *          src/agent/methodContracts.js
 * Regenerate with: npm run ipc:generate
 */

/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "temporaryWindowArray".
 */
export type TemporaryWindowArray = TemporaryWindowResult[];
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "temporaryWindowTrashArray".
 */
export type TemporaryWindowTrashArray = TemporaryWindowTrashItem[];
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "temporaryWindowHomepagePresetArray".
 */
export type TemporaryWindowHomepagePresetArray = TemporaryWindowHomepagePreset[];
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "historyEntryArray".
 */
export type HistoryEntryArray = HistoryEntryResult[];
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountArray".
 */
export type AccountArray = AccountResult[];
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "groupArray".
 */
export type GroupArray = GroupResult[];
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "historyAccountArray".
 */
export type HistoryAccountArray = HistoryAccountResult[];
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "jsonValue".
 */
export type JsonValue = unknown;
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "errorCode".
 */
export type ErrorCode =
  | "VALIDATION_FAILED"
  | "NOT_FOUND"
  | "RESOURCE_BUSY"
  | "PROFILE_IN_USE"
  | "PROXY_UNAVAILABLE"
  | "ALREADY_OPEN"
  | "LOGIN_FORCE_CONFLICT"
  | "CHROME_NOT_FOUND"
  | "AGENT_DRAINING"
  | "PROTOCOL_MISMATCH"
  | "FRAME_TOO_LARGE"
  | "INTERNAL";
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "operationArray".
 */
export type OperationArray = Operation[];
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "method".
 */
export type Method =
  | "icloud.getState"
  | "icloud.saveConfig"
  | "icloud.open"
  | "icloud.close"
  | "icloud.sync"
  | "icloud.create"
  | "icloud.runNow"
  | "icloud.delete"
  | "icloud.cancelDelete"
  | "icloud.stop"
  | "icloud.updateLocal"
  | "icloud.acknowledge"
  | "temporaryWindows.list"
  | "temporaryWindows.save"
  | "temporaryWindows.open"
  | "temporaryWindows.close"
  | "temporaryWindows.remove"
  | "temporaryWindows.detectRegion"
  | "temporaryWindows.clearData"
  | "temporaryWindows.scanChromeProfiles"
  | "temporaryWindows.importChromeProfiles"
  | "temporaryWindows.listTrash"
  | "temporaryWindows.restore"
  | "temporaryWindows.purgeTrash"
  | "temporaryWindows.emptyTrash"
  | "temporaryWindows.listHomepagePresets"
  | "temporaryWindows.addHomepagePreset"
  | "temporaryWindows.removeHomepagePreset"
  | "environments.get"
  | "environments.update"
  | "environments.reset"
  | "network.getCapabilities"
  | "network.getConfig"
  | "network.updateConfig"
  | "system.hello"
  | "system.bootstrap"
  | "system.getActivity"
  | "system.prepareUpdate"
  | "system.shutdown"
  | "accounts.list"
  | "accounts.create"
  | "accounts.update"
  | "accounts.remove"
  | "accounts.getStatus"
  | "accounts.refreshStatus"
  | "accounts.inspect"
  | "accounts.relogin"
  | "accounts.setCredentials"
  | "accounts.checkPlans"
  | "accounts.checkPromos"
  | "accounts.readAccessTokens"
  | "accounts.runNow"
  | "accounts.checkSelectors"
  | "browser.startLogin"
  | "browser.getTask"
  | "browser.openPage"
  | "browser.closePage"
  | "browser.listOpenPages"
  | "accounts.history"
  | "history.query"
  | "history.listAccounts"
  | "groups.list"
  | "groups.create"
  | "groups.update"
  | "groups.remove"
  | "proxies.getState"
  | "proxies.importSubscription"
  | "proxies.addSubscriptions"
  | "proxies.updateSubscription"
  | "proxies.refreshSubscriptions"
  | "proxies.removeSubscription"
  | "proxies.importCustom"
  | "proxies.previewCustomConfig"
  | "proxies.getCustom"
  | "proxies.getCustomConfig"
  | "proxies.saveCustom"
  | "proxies.saveCustomConfig"
  | "proxies.renameCustom"
  | "proxies.renameNode"
  | "proxies.removeCustom"
  | "proxies.refreshSubscription"
  | "proxies.setRuntimeDirectory"
  | "proxies.setNodeEnabled"
  | "proxies.setNodeDirectOutbound"
  | "proxies.testNode"
  | "proxies.testAll"
  | "profiles.scan"
  | "profiles.cleanCache"
  | "profiles.archiveOrphan"
  | "profiles.purgeOrphan"
  | "profiles.restoreArchive"
  | "profiles.purgeArchive"
  | "conversations.list"
  | "conversations.upsert"
  | "conversations.remove"
  | "scheduler.getState"
  | "scheduler.start"
  | "scheduler.stop"
  | "settings.get"
  | "settings.update"
  | "mail.getSettings"
  | "mail.updateSettings"
  | "mail.testConnection"
  | "operations.get"
  | "operations.listActive"
  | "operations.list"
  | "queue.getSnapshot"
  | "browserRuns.list"
  | "browserRuns.close";
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "eventName".
 */
export type EventName =
  | "icloud.changed"
  | "temporaryWindows.changed"
  | "temporaryWindowsTrash.changed"
  | "temporaryWindowsHomepagePresets.changed"
  | "account.changed"
  | "account.removed"
  | "accountStatus.changed"
  | "openPage.changed"
  | "operation.changed"
  | "group.changed"
  | "proxyState.changed"
  | "proxyNode.tested"
  | "profile.changed"
  | "conversation.changed"
  | "scheduler.changed"
  | "scheduler.accountChanged"
  | "history.appended"
  | "settings.changed"
  | "agent.draining"
  | "agent.readyForUpdate"
  | "queue.changed"
  | "browserRun.changed";
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "proxyNodeTestedPayload".
 */
export type ProxyNodeTestedPayload =
  | {
      id: string;
      ok: true;
      delay: number | null;
      testedAt: string;
    }
  | {
      id: string;
      ok: false;
      message: string;
      testedAt: string;
    };
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "profileChangedPayload".
 */
export type ProfileChangedPayload =
  | {
      kind: "profile-scan";
      name: null;
      result: ProfileScanResult;
    }
  | {
      kind:
        | "profile-cache-clean"
        | "profile-orphan-archive"
        | "profile-orphan-purge"
        | "profile-archive-restore"
        | "profile-archive-purge";
      name: string | null;
      result: JsonValue;
    };
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "groupChangedPayload".
 */
export type GroupChangedPayload =
  | GroupResult
  | {
      id: string;
      removed: true;
    };
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "conversationChangedPayload".
 */
export type ConversationChangedPayload =
  | {
      name: string;
      set: ConversationResult;
    }
  | {
      name: string;
      removed: true;
    };
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "event".
 */
export type Event =
  | (EventBase & {
      event: "icloud.changed";
      payload: IcloudState;
    })
  | (EventBase & {
      event: "temporaryWindows.changed";
      payload: TemporaryWindowArray;
    })
  | (EventBase & {
      event: "temporaryWindowsTrash.changed";
      payload: TemporaryWindowTrashArray;
    })
  | (EventBase & {
      event: "temporaryWindowsHomepagePresets.changed";
      payload: TemporaryWindowHomepagePresetArray;
    })
  | (EventBase & {
      event: "operation.changed";
      payload: Operation;
    })
  | (EventBase & {
      event: "proxyNode.tested";
      payload: ProxyNodeTestedPayload;
    })
  | (EventBase & {
      event: "profile.changed";
      payload: ProfileChangedPayload;
    })
  | (EventBase & {
      event: "group.changed";
      payload: GroupChangedPayload;
    })
  | (EventBase & {
      event: "conversation.changed";
      payload: ConversationChangedPayload;
    })
  | (EventBase & {
      event: "scheduler.accountChanged";
      payload: SchedulerAccountChangedPayload;
    })
  | (EventBase & {
      event:
        | "account.changed"
        | "account.removed"
        | "accountStatus.changed"
        | "openPage.changed"
        | "proxyState.changed"
        | "scheduler.changed"
        | "history.appended"
        | "settings.changed"
        | "agent.draining"
        | "agent.readyForUpdate"
        | "queue.changed"
        | "browserRun.changed";
    });

export interface KeeperIPCV1GeneratedSchema {
  icloudConfig?: IcloudConfig;
  icloudEmail?: IcloudEmail;
  icloudState?: IcloudState;
  icloudDeleteParams?: IcloudDeleteParams;
  icloudLocalParams?: IcloudLocalParams;
  temporaryWindowSiteAccounts?: TemporaryWindowSiteAccounts;
  temporaryWindowClearDataParams?: TemporaryWindowClearDataParams;
  chromeProfileScanParams?: ChromeProfileScanParams;
  chromeProfileProxyExtension?: ChromeProfileProxyExtension;
  chromeProfileCandidate?: ChromeProfileCandidate;
  chromeProfileScanResult?: ChromeProfileScanResult;
  chromeProfileImportItem?: ChromeProfileImportItem;
  chromeProfileImportParams?: ChromeProfileImportParams;
  temporaryWindowSaveParams?: TemporaryWindowSaveParams;
  temporaryWindowResult?: TemporaryWindowResult;
  temporaryWindowArray?: TemporaryWindowArray;
  temporaryWindowTrashItem?: TemporaryWindowTrashItem;
  temporaryWindowTrashArray?: TemporaryWindowTrashArray;
  temporaryWindowRestoreParams?: TemporaryWindowRestoreParams;
  temporaryWindowHomepagePreset?: TemporaryWindowHomepagePreset;
  temporaryWindowHomepagePresetArray?: TemporaryWindowHomepagePresetArray;
  temporaryWindowHomepagePresetAddParams?: TemporaryWindowHomepagePresetAddParams;
  networkConfigParams?: NetworkConfigParams;
  networkConfigResult?: NetworkConfigResult;
  environmentUpdateParams?: EnvironmentUpdateParams;
  environmentResetParams?: EnvironmentResetParams;
  environmentConfiguration?: EnvironmentConfiguration;
  environmentSnapshot?: EnvironmentSnapshot;
  environmentStateResult?: EnvironmentStateResult;
  networkCapabilitiesResult?: NetworkCapabilitiesResult;
  emptyParams?: EmptyParams;
  openPageMap?: OpenPageMap;
  loginTaskResult?: LoginTaskResult;
  accountResult?: AccountResult;
  historyEntryResult?: HistoryEntryResult;
  historyEntryArray?: HistoryEntryArray;
  accountArray?: AccountArray;
  accountStatusResult?: AccountStatusResult;
  groupResult?: GroupResult;
  groupArray?: GroupArray;
  conversationResult?: ConversationResult;
  conversationMap?: ConversationMap;
  settingsResult?: SettingsResult;
  schedulerResult?: SchedulerResult;
  historyAccountResult?: HistoryAccountResult;
  historyAccountArray?: HistoryAccountArray;
  proxyStateResult?: ProxyStateResult;
  okResult?: OkResult;
  acceptedResult?: AcceptedResult;
  operationResult?: Operation;
  operationArray?: OperationArray;
  accountPlanParams?: AccountPlanParams;
  accountPromoParams?: AccountPromoParams;
  accountInspectParams?: AccountInspectParams;
  accountReloginParams?: AccountReloginParams;
  accountCredentialsParams?: AccountCredentialsParams;
  accountTokenParams?: AccountTokenParams;
  accountTokenResult?: AccountTokenResult;
  idParams?: IdParams;
  accountRefreshStatusParams?: AccountRefreshStatusParams;
  selectorCheckParams?: SelectorCheckParams;
  taskIdParams?: TaskIdParams;
  operationListParams?: OperationListParams;
  queueSnapshotResult?: QueueSnapshotResult;
  browserRun?: BrowserRun;
  browserRunListResult?: BrowserRunListResult;
  browserRunCloseParams?: BrowserRunCloseParams;
  browserRunCloseResult?: BrowserRunCloseResult;
  accountIdParams?: AccountIdParams;
  helloParams?: HelloParams;
  helloResult?: HelloResult;
  prepareUpdateParams?: PrepareUpdateParams;
  prepareUpdateResult?: PrepareUpdateResult;
  shutdownParams?: ShutdownParams;
  bootstrapResult?: BootstrapResult;
  activityResult?: ActivityResult;
  accountPatch?: AccountPatch;
  accountCreateParams?: AccountPatch;
  accountUpdateParams?: AccountUpdateParams;
  accountRemoveParams?: AccountRemoveParams;
  loginParams?: LoginParams;
  historyQueryParams?: HistoryQueryParams;
  groupCreateParams?: GroupCreateParams;
  groupUpdateParams?: GroupUpdateParams;
  customProxyParams?: CustomProxyParams;
  customProxyDetails?: CustomProxyDetails;
  renameCustomProxyParams?: RenameCustomProxyParams;
  renameNodeParams?: RenameNodeParams;
  customConfigInputParams?: CustomConfigInputParams;
  customConfigPreviewResult?: CustomConfigPreviewResult;
  customConfigDetails?: CustomConfigDetails;
  saveCustomConfigParams?: SaveCustomConfigParams;
  testAllProxiesParams?: TestAllProxiesParams;
  addSubscriptionsParams?: AddSubscriptionsParams;
  updateSubscriptionParams?: UpdateSubscriptionParams;
  refreshSubscriptionsParams?: RefreshSubscriptionsParams;
  subscriptionParams?: SubscriptionParams;
  runtimeDirectoryParams?: RuntimeDirectoryParams;
  nodeEnabledParams?: NodeEnabledParams;
  nodeDirectOutboundParams?: NodeDirectOutboundParams;
  profileCleanParams?: ProfileCleanParams;
  nameParams?: NameParams;
  conversationUpsertParams?: ConversationUpsertParams;
  settingsUpdateParams?: SettingsUpdateParams;
  mailSettingsResult?: MailSettingsResult;
  mailSettingsUpdateParams?: MailSettingsUpdateParams;
  mailTestParams?: MailTestParams;
  mailTestResult?: MailTestResult;
  jsonValue?: JsonValue;
  protocolVersion?: ProtocolVersion;
  method?: Method;
  request?: Request;
  successResponse?: SuccessResponse;
  errorCode?: ErrorCode;
  ipcError?: IpcError;
  errorResponse?: ErrorResponse;
  eventName?: EventName;
  eventBase?: EventBase;
  proxyNodeTestedPayload?: ProxyNodeTestedPayload;
  profileInfo?: ProfileInfo;
  profileScanResult?: ProfileScanResult;
  profileChangedPayload?: ProfileChangedPayload;
  groupChangedPayload?: GroupChangedPayload;
  conversationChangedPayload?: ConversationChangedPayload;
  schedulerAccountChangedPayload?: SchedulerAccountChangedPayload;
  event?: Event;
  operation?: Operation;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "icloudConfig".
 */
export interface IcloudConfig {
  enabled: boolean;
  mode?: "single" | "batch" | "until_limit";
  batchSize?: number;
  intervalMinutes: number;
  label: string;
  note: string;
  networkMode: "direct" | "inherit" | "system";
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "icloudEmail".
 */
export interface IcloudEmail {
  id: string;
  email: string;
  label: string;
  cloudNote: string;
  localNote: string;
  usage: "unknown" | "unused" | "used";
  remoteState: "active" | "inactive" | "missing";
  createdAt: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "icloudState".
 */
export interface IcloudState {
  config: IcloudConfig;
  status: "not_logged_in" | "idle" | "running" | "deleting" | "cooldown" | "needs_login" | "paused" | "uncertain";
  busy: boolean;
  browserOpen: boolean;
  bound: boolean;
  nextRunAt: string | null;
  cooldownUntil: string | null;
  lastSyncAt: string | null;
  lastMessage: string;
  pendingEmail: string | null;
  emails: IcloudEmail[];
  /**
   * @maxItems 50
   */
  history: {
    at: string;
    action: string;
    outcome: string;
    message: string;
  }[];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "icloudDeleteParams".
 */
export interface IcloudDeleteParams {
  /**
   * @minItems 1
   * @maxItems 1000
   */
  emails: [string, ...string[]];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "icloudLocalParams".
 */
export interface IcloudLocalParams {
  /**
   * @minItems 1
   * @maxItems 10000
   */
  ids: [string, ...string[]];
  usage?: "unknown" | "unused" | "used";
  localNote?: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "temporaryWindowSiteAccounts".
 */
export interface TemporaryWindowSiteAccounts {
  site: string;
  /**
   * @minItems 1
   * @maxItems 50
   */
  accounts: [string, ...string[]];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "temporaryWindowClearDataParams".
 */
export interface TemporaryWindowClearDataParams {
  id: string;
  clearLinkedAccounts?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "chromeProfileScanParams".
 */
export interface ChromeProfileScanParams {
  userDataDir?: string | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "chromeProfileProxyExtension".
 */
export interface ChromeProfileProxyExtension {
  id: string;
  name: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "chromeProfileCandidate".
 */
export interface ChromeProfileCandidate {
  directory: string;
  displayName: string;
  email: string | null;
  gaiaName: string | null;
  totalBytes: number;
  withoutCacheBytes: number;
  cacheBytes: number;
  hasCookies: boolean;
  hasSync: boolean;
  syncState: "enabled" | "disabled" | "unknown";
  proxyExtensions: ChromeProfileProxyExtension[];
  alreadyImportedCount: number;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "chromeProfileScanResult".
 */
export interface ChromeProfileScanResult {
  userDataDir: string | null;
  exists: boolean;
  hasLocalState: boolean;
  hasOsCrypt: boolean;
  hasDpapiKey: boolean;
  hasAppBoundEncryption: boolean;
  chromeRunning: boolean;
  lockReason: string | null;
  availableBytes: number | null;
  profiles: ChromeProfileCandidate[];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "chromeProfileImportItem".
 */
export interface ChromeProfileImportItem {
  directory: string;
  name: string;
  note?: string;
  homepage?: string;
  proxyId: string;
  timezoneMode?: "auto" | "fixed";
  localeMode?: "auto" | "fixed";
  timezone?: string | null;
  locale?: string | null;
  /**
   * @maxItems 50
   */
  linkedAccounts?: TemporaryWindowSiteAccounts[];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "chromeProfileImportParams".
 */
export interface ChromeProfileImportParams {
  userDataDir?: string | null;
  skipCache?: boolean;
  clearSessions?: boolean;
  /**
   * @minItems 1
   * @maxItems 50
   */
  items: [ChromeProfileImportItem, ...ChromeProfileImportItem[]];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "temporaryWindowSaveParams".
 */
export interface TemporaryWindowSaveParams {
  id?: string;
  name: string;
  note?: string;
  homepage?: string;
  browserEngine?: "chrome" | "edge";
  proxyId: string;
  timezoneMode?: "auto" | "fixed";
  localeMode?: "auto" | "fixed";
  timezone?: string | null;
  locale?: string | null;
  /**
   * @maxItems 50
   */
  linkedAccounts?: TemporaryWindowSiteAccounts[];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "temporaryWindowResult".
 */
export interface TemporaryWindowResult {
  id: string;
  name: string;
  note: string;
  homepage: string;
  browserEngine?: "chrome" | "edge";
  proxyId: string;
  timezoneMode?: "auto" | "fixed";
  localeMode?: "auto" | "fixed";
  /**
   * @maxItems 50
   */
  linkedAccounts?: TemporaryWindowSiteAccounts[];
  pendingProxyExtensionCheck?: boolean;
  createdAt: string;
  updatedAt: string;
  timezone: string | null;
  locale: string | null;
  exitIp: string | null;
  detectedAt: string | null;
  proxyName: string | null;
  proxyUnavailable: boolean;
  state: "closed" | "busy" | "open" | "close_failed";
  openedAt: string | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "temporaryWindowTrashItem".
 */
export interface TemporaryWindowTrashItem {
  id: string;
  name: string;
  note: string;
  homepage: string;
  browserEngine?: "chrome" | "edge";
  proxyId: string;
  timezoneMode: "auto" | "fixed";
  localeMode: "auto" | "fixed";
  /**
   * @maxItems 50
   */
  linkedAccounts: TemporaryWindowSiteAccounts[];
  pendingProxyExtensionCheck: boolean;
  createdAt: string;
  updatedAt: string;
  deletedAt: string;
  timezone: string | null;
  locale: string | null;
  exitIp: string | null;
  detectedAt: string | null;
  proxyName: string | null;
  proxyExists: boolean;
  proxyUnavailable: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "temporaryWindowRestoreParams".
 */
export interface TemporaryWindowRestoreParams {
  id: string;
  proxyId?: string | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "temporaryWindowHomepagePreset".
 */
export interface TemporaryWindowHomepagePreset {
  id: string;
  label: string;
  url: string;
  createdAt: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "temporaryWindowHomepagePresetAddParams".
 */
export interface TemporaryWindowHomepagePresetAddParams {
  label?: string;
  url: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "networkConfigParams".
 */
export interface NetworkConfigParams {
  mode: "direct" | "system" | "relay";
  relayProxyId: string | null;
  systemProxyUrl: string | null;
  outboundInterface: string | null;
  autoOutboundInterface?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "networkConfigResult".
 */
export interface NetworkConfigResult {
  config: NetworkConfigParams;
  systemProxy: {
    server: string | null;
    source: "manual" | "windows" | "environment" | "pac" | "unavailable" | "none";
    detail: string;
  };
  environment?: {
    source: "windows-powershell" | "os-network-interfaces";
    interfaces: {
      name: string;
      description: string | null;
      status: "up" | "down" | "unknown";
      ipv4: string | null;
      gateway: string | null;
      metric: number | null;
      recommended: boolean;
    }[];
    recommendedInterface: string | null;
    effectiveOutboundInterface: string | null;
    outboundInterfaceSource: "manual" | "auto" | "none";
    outboundInterfaceWarning: string | null;
    tunConflict: {
      detected: boolean;
      adapterName: string | null;
      description: string | null;
      fakeIpDetected: boolean;
      detail: string | null;
    };
  };
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "environmentUpdateParams".
 */
export interface EnvironmentUpdateParams {
  accountId: string;
  expectedVersion: number;
  locale: string;
  timezone: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "environmentResetParams".
 */
export interface EnvironmentResetParams {
  accountId: string;
  expectedVersion: number;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "environmentConfiguration".
 */
export interface EnvironmentConfiguration {
  accountId: string;
  mode: "inherit" | "fixed";
  locale: string | null;
  timezone: string | null;
  version: number;
  updatedAt: string | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "environmentSnapshot".
 */
export interface EnvironmentSnapshot {
  mode: "inherit" | "fixed";
  version: number;
  groupId: string | null;
  locale: string;
  timezoneId: string | null;
  localeSource: "account" | "group_manual" | "group_auto" | "application_default";
  timezoneSource: "account" | "group_manual" | "group_auto" | "browser_default";
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "environmentStateResult".
 */
export interface EnvironmentStateResult {
  configuration: EnvironmentConfiguration;
  next: EnvironmentSnapshot;
  running: EnvironmentSnapshot[];
  pending: boolean;
  probePending: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "networkCapabilitiesResult".
 */
export interface NetworkCapabilitiesResult {
  platform: string;
  available: false;
  status: "unavailable";
  reason: "M1_NOT_ACCEPTED";
  message: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "emptyParams".
 */
export interface EmptyParams {}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "openPageMap".
 */
export interface OpenPageMap {
  [k: string]: {
    url: string;
    openedAt: string;
  };
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "loginTaskResult".
 */
export interface LoginTaskResult {
  accountId: string;
  force: boolean;
  status: "opening" | "clearing" | "waiting" | "promo" | "token" | "saving" | "success" | "failed" | "timeout";
  message: string;
  startedAt: string;
  finishedAt?: string;
  code?: string;
  conflictTaskId?: string;
  email?: string | null;
  tokenStatus?: "saved" | "unavailable" | "failed";
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountResult".
 */
export interface AccountResult {
  id: string;
  sortOrder?: number;
  note?: string;
  email?: string | null;
  gptName?: string | null;
  profileName?: string;
  profileDir?: string;
  groupId?: string | null;
  enabled: boolean;
  switchRule: "random" | "sequential";
  minWindows: number;
  maxWindows: number;
  rotation?: {
    currentSet: string | null;
    windowsDone: number;
    windowsTarget: number;
  };
  state: "ok" | "reauth" | "out" | "unknown" | null;
  loggedIn: boolean;
  statusDetail: string | null;
  checkedAt: string | null;
  stale: boolean;
  lastCheckState: "ok" | "reauth" | "out" | "unknown" | null;
  lastCheckDetail: string | null;
  confirmedState: "ok" | "reauth" | "out" | null;
  confirmedAt: string | null;
  consecutiveUnknowns: number;
  unknownSince: string | null;
  promoEligibility: "free_trial" | "half_price" | "both" | "none" | null;
  promoCheckedAt: string | null;
  promoStale: boolean;
  promoCheckDetail: string | null;
  planType?: string | null;
  planCheckedAt?: string | null;
  planCheckDetail?: string | null;
  hasAccessToken?: boolean;
  accessTokenExpiresAt?: string | null;
  hasPassword?: boolean;
  hasTotpSecret?: boolean;
  pageOpen: boolean;
  rotationCurrentSet: string | null;
  rotationWindowsDone: number;
  rotationWindowsTarget: number;
  groupName: string | null;
  proxyId: string | null;
  proxyName: string | null;
  proxyMissing: boolean;
  nextRunAt: string | null;
  lastRunAt: string | null;
  running: boolean;
  lastRunOk: boolean | null;
  lastRunReason: string | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "historyEntryResult".
 */
export interface HistoryEntryResult {
  time: string | null;
  ok: boolean | null;
  setName: string | null;
  topic: string | null;
  totalRounds: number;
  targetRounds: number | null;
  stopReason: string | null;
  error: string | null;
  needReauth: boolean;
  rounds: {
    question: string | null;
    answer: string | null;
    at: string | null;
  }[];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountStatusResult".
 */
export interface AccountStatusResult {
  id: string;
  state: "ok" | "reauth" | "out" | "unknown" | null;
  loggedIn: boolean;
  email: string | null;
  detail: string | null;
  checkedAt: string | null;
  stale: boolean;
  lastCheckState: "ok" | "reauth" | "out" | "unknown" | null;
  lastCheckDetail: string | null;
  confirmedState: "ok" | "reauth" | "out" | null;
  confirmedAt: string | null;
  consecutiveUnknowns: number;
  unknownSince: string | null;
  promoEligibility: "free_trial" | "half_price" | "both" | "none" | null;
  promoCheckedAt: string | null;
  promoStale: boolean;
  promoCheckDetail: string | null;
  planType?: string | null;
  planCheckedAt?: string | null;
  planCheckDetail?: string | null;
  hasAccessToken?: boolean;
  accessTokenExpiresAt?: string | null;
  skipped: boolean;
  skipKind: string | null;
  skipReason: string | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "groupResult".
 */
export interface GroupResult {
  id: string;
  sortOrder?: number;
  name: string;
  proxyId: string | null;
  timezone: string | null;
  locale: string | null;
  tzManual?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "conversationResult".
 */
export interface ConversationResult {
  id?: string;
  sortOrder?: number;
  topic: string;
  minRounds: number;
  maxRounds: number;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "conversationMap".
 */
export interface ConversationMap {
  [k: string]: {
    topic: string;
    minRounds: number;
    maxRounds: number;
  };
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "settingsResult".
 */
export interface SettingsResult {
  intervalMinutes: number;
  jitterMinutes: number;
  headless: boolean;
  statusCheckMinutes: number;
  statusCheckOnStartup: boolean;
  statusCheckEnabled?: boolean;
  promoCheckEnabled?: boolean;
  scheduledPromoCheckEnabled?: boolean;
  openPageTimeoutMinutes: number;
  profileAutoCleanEnabled: boolean;
  schedulerEnabled?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "schedulerResult".
 */
export interface SchedulerResult {
  running: boolean;
  enabled: boolean;
  accounts: {
    [k: string]: {
      nextAt: string | null;
      lastAt: string | null;
      busy: boolean;
    };
  };
  lastResults: {
    [k: string]: {
      ok: boolean;
      reason: string | null;
      time: string;
    };
  };
  message?: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "historyAccountResult".
 */
export interface HistoryAccountResult {
  accountId: string;
  entryCount: number;
  deleted: boolean;
  lastAt?: string | null;
  lastOk?: boolean | null;
  note?: string | null;
  email?: string | null;
  gptName?: string | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "proxyStateResult".
 */
export interface ProxyStateResult {
  network?: NetworkConfigResult;
  subscriptions?: {
    id: string;
    name: string;
    configured: boolean;
    host: string | null;
    updatedAt: string | null;
    attemptedAt: string | null;
    error: string | null;
    count: number;
    missingCount: number;
  }[];
  nodes: {
    id: string;
    sourceId?: string;
    name: string;
    originalName?: string | null;
    customNamed?: boolean;
    customKind?: "simple" | "yaml";
    type: string | null;
    server: string | null;
    port: number | null;
    enabled: boolean;
    missing: boolean;
    directOutbound?: boolean;
    udpOnly?: boolean;
    udpSupported?: boolean;
    latencyMs: number | null;
    latencyOk: boolean | null;
    latencyMessage: string | null;
    latencyTestedAt: string | null;
    localPort: number | null;
  }[];
  status: {
    running: boolean;
    mihomo: {
      path: string | null;
      found: boolean;
    };
    nodeCount: number;
    routedNodeCount: number;
    subscription: {
      configured: true;
      host: string;
      updatedAt: string | null;
      count: number;
    } | null;
    clashVergeDir: string | null;
    basePort: number;
    basePortShifted: boolean;
  };
  subscription: {
    configured: true;
    host: string;
    updatedAt: string | null;
    count: number;
  } | null;
  runtime: {
    path: string | null;
    found: boolean;
  } | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "okResult".
 */
export interface OkResult {
  ok: boolean;
  profile?: JsonValue;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "acceptedResult".
 */
export interface AcceptedResult {
  accepted: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "operationResult".
 *
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "operation".
 */
export interface Operation {
  id: string;
  kind: string;
  resourceId: string | null;
  state: "queued" | "running" | "waiting_user" | "succeeded" | "failed" | "timed_out" | "cancelled";
  stage: string | null;
  effectiveSource?: "manual" | "scheduled" | "background" | null;
  message: string | null;
  progress: number | null;
  startedAt: string;
  updatedAt: string;
  finishedAt: string | null;
  result: JsonValue;
  error: IpcError | null;
  blocksUpdate: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "ipcError".
 */
export interface IpcError {
  code: ErrorCode;
  message: string;
  retryable: boolean;
  details?: JsonValue;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountPlanParams".
 */
export interface AccountPlanParams {
  /**
   * @minItems 1
   */
  ids: [string, ...string[]];
  proxyId: string;
  /**
   * 账号卡片发起的单账号查询，独立于批量任务
   */
  single?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountPromoParams".
 */
export interface AccountPromoParams {
  /**
   * @minItems 1
   */
  ids: [string, ...string[]];
  proxyId: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountInspectParams".
 */
export interface AccountInspectParams {
  /**
   * @minItems 1
   */
  ids: [string, ...string[]];
  /**
   * 省略时使用各账号的分组节点
   */
  proxyId?: string;
  /**
   * 遇到会话失效或 401 时自动重新登录
   */
  autoRelogin?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountReloginParams".
 */
export interface AccountReloginParams {
  /**
   * @minItems 1
   */
  ids: [string, ...string[]];
  /**
   * 省略时使用各账号的分组节点
   */
  proxyId?: string;
  /**
   * 即使当前仍显示在线也强制重新登录
   */
  force?: boolean;
  /**
   * 覆盖自动重登的无头模式设置
   */
  headless?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountCredentialsParams".
 */
export interface AccountCredentialsParams {
  id: string;
  email?: string | null;
  password?: string | null;
  totpSecret?: string | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountTokenParams".
 */
export interface AccountTokenParams {
  /**
   * @minItems 1
   * @maxItems 100
   */
  ids: [string, ...string[]];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountTokenResult".
 */
export interface AccountTokenResult {
  /**
   * @maxItems 100
   */
  tokens: string[];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "idParams".
 */
export interface IdParams {
  id: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountRefreshStatusParams".
 */
export interface AccountRefreshStatusParams {
  id: string;
  /**
   * 仅覆盖本次巡检的节点，省略时使用账号分组节点
   */
  proxyId?: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "selectorCheckParams".
 */
export interface SelectorCheckParams {
  id: string;
  deep?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "taskIdParams".
 */
export interface TaskIdParams {
  taskId: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "operationListParams".
 */
export interface OperationListParams {
  limit?: number;
  includeTerminal?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "queueSnapshotResult".
 */
export interface QueueSnapshotResult {
  queuedTotal: number;
  waiting: {
    queued: number;
    workSlot: number;
    account: number;
    chrome: number;
  };
  running: number;
  closing: number;
  workSlots: {
    used: number;
    limit: number;
  };
  chromeSlots: {
    used: number;
    limit: number;
  };
  bySource: {
    [k: string]: number;
  };
  byWorkKind: {
    [k: string]: number;
  };
  admissionPaused: boolean;
  browserRuns?: {
    active: number;
    byPurpose: {
      [k: string]: number;
    };
  };
  broker?: {
    running: boolean;
    generationId: string | null;
  } | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "browserRun".
 */
export interface BrowserRun {
  browserRunId: string;
  accountId: string;
  operationId: string | null;
  purpose:
    | "icloud"
    | "temporary-window"
    | "login"
    | "open-page"
    | "manual-run"
    | "scheduled-run"
    | "status-check"
    | "selector-check";
  effectiveSource: string | null;
  profilePath: string | null;
  rootPid: number | null;
  rootStartTime: number | null;
  debugEndpointFingerprint: string | null;
  launcherRunToken: string | null;
  brokerGenerationId: string | null;
  startedAt: string;
  state: "waiting" | "launching" | "running" | "closing" | "closed" | "close_failed";
  closeReason: string | null;
  closeError: string | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "browserRunListResult".
 */
export interface BrowserRunListResult {
  active: BrowserRun[];
  recent: BrowserRun[];
  chromeOccupancy: number;
  quarantined: {
    accountId: string;
    reason: string;
  }[];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "browserRunCloseParams".
 */
export interface BrowserRunCloseParams {
  browserRunId: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "browserRunCloseResult".
 */
export interface BrowserRunCloseResult {
  ok: boolean;
  run: BrowserRun | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountIdParams".
 */
export interface AccountIdParams {
  accountId: string;
  url?: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "helloParams".
 */
export interface HelloParams {
  protocol: ProtocolVersion;
  clientVersion: string;
  capabilities: string[];
  authToken?: string;
  dataRoot?: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "protocolVersion".
 */
export interface ProtocolVersion {
  major: number;
  minor: number;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "helloResult".
 */
export interface HelloResult {
  protocol: {
    major: 1;
    minMinor: number;
    maxMinor: number;
  };
  agentVersion: string;
  buildId: string;
  dataSchemaVersion: number;
  instanceId: string;
  dataRoot: string | null;
  capabilities: string[];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "prepareUpdateParams".
 */
export interface PrepareUpdateParams {
  commit?: boolean;
  reason?: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "prepareUpdateResult".
 */
export interface PrepareUpdateResult {
  ready: boolean;
  committed?: boolean;
  draining: boolean;
  scheduler: SchedulerResult;
  openPages: OpenPageMap;
  operations: OperationArray;
  blockers: {
    kind: "open-page" | "operation" | "account-busy" | "chrome-reclaim-failed";
    resourceId: string;
    detail: JsonValue;
  }[];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "shutdownParams".
 */
export interface ShutdownParams {
  reason?: string;
  force?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "bootstrapResult".
 */
export interface BootstrapResult {
  instanceId: string;
  revision: number;
  accounts: AccountArray;
  statuses: {
    [k: string]: {
      state: "ok" | "reauth" | "out" | "unknown" | null;
      loggedIn: boolean | null;
      email: string | null;
      detail: string | null;
      checkedAt: string | null;
      lastCheckState: "ok" | "reauth" | "out" | "unknown" | null;
      lastCheckDetail: string | null;
      confirmedState: "ok" | "reauth" | "out" | null;
      confirmedAt: string | null;
      consecutiveUnknowns: number;
      unknownSince: string | null;
      stale: boolean;
      promoEligibility: "free_trial" | "half_price" | "both" | "none" | null;
      promoCheckedAt: string | null;
      promoStale: boolean;
      promoCheckDetail: string | null;
    };
  };
  openPages: OpenPageMap;
  temporaryWindows?: TemporaryWindowArray;
  temporaryWindowsTrash?: TemporaryWindowTrashArray;
  temporaryWindowHomepagePresets?: TemporaryWindowHomepagePresetArray;
  icloud?: IcloudState;
  groups: GroupArray;
  proxies: ProxyStateResult;
  conversations: ConversationMap;
  scheduler: SchedulerResult;
  settings: SettingsResult;
  operations: OperationArray;
  activeOperations: OperationArray;
  historyAccounts: HistoryAccountArray;
  draining: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "activityResult".
 */
export interface ActivityResult {
  draining: boolean;
  scheduler: SchedulerResult;
  openPages: OpenPageMap;
  operations: OperationArray;
  blockers: {
    kind: "open-page" | "operation" | "account-busy" | "chrome-reclaim-failed";
    resourceId: string;
    detail: JsonValue;
  }[];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountPatch".
 *
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountCreateParams".
 */
export interface AccountPatch {
  note?: string;
  groupId?: string | null;
  enabled?: boolean;
  switchRule?: "random" | "sequential";
  minWindows?: number;
  maxWindows?: number;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountUpdateParams".
 */
export interface AccountUpdateParams {
  id: string;
  patch: AccountPatch;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "accountRemoveParams".
 */
export interface AccountRemoveParams {
  id: string;
  profileAction?: "detach" | "archive" | "purge";
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "loginParams".
 */
export interface LoginParams {
  accountId: string;
  force?: boolean;
  /**
   * 登录成功后关闭浏览器，省略时保持旧版自动关闭行为
   */
  closeOnSuccess?: boolean;
  /**
   * 登录成功后复用当前页面检查一次优惠资格，不受自动巡检设置影响
   */
  checkPromoOnSuccess?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "historyQueryParams".
 */
export interface HistoryQueryParams {
  accountId: string;
  limit?: number;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "groupCreateParams".
 */
export interface GroupCreateParams {
  name: string;
  proxyId?: string | null;
  timezone?: string | null;
  locale?: string | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "groupUpdateParams".
 */
export interface GroupUpdateParams {
  id: string;
  patch: {
    name?: string;
    proxyId?: string | null;
    timezone?: string | null;
    locale?: string | null;
  };
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "customProxyParams".
 */
export interface CustomProxyParams {
  input: string;
  protocol?: "http" | "socks5";
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "customProxyDetails".
 */
export interface CustomProxyDetails {
  id?: string;
  name: string;
  protocol: "http" | "socks5" | "https";
  server: string;
  port: number;
  username: string;
  password: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "renameCustomProxyParams".
 */
export interface RenameCustomProxyParams {
  id: string;
  name: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "renameNodeParams".
 */
export interface RenameNodeParams {
  id: string;
  name: string | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "customConfigInputParams".
 */
export interface CustomConfigInputParams {
  input: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "customConfigPreviewResult".
 */
export interface CustomConfigPreviewResult {
  nodes: {
    name: string;
    type: string;
    server: string;
    port: number;
    yaml: string;
    udpOnly?: boolean;
  }[];
  skipped: number;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "customConfigDetails".
 */
export interface CustomConfigDetails {
  id: string;
  name: string;
  type: string;
  server: string;
  port: number;
  yaml: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "saveCustomConfigParams".
 */
export interface SaveCustomConfigParams {
  id?: string;
  /**
   * @minItems 1
   * @maxItems 100
   */
  items: [
    {
      name: string;
      yaml: string;
      directOutbound?: boolean;
    },
    ...{
      name: string;
      yaml: string;
      directOutbound?: boolean;
    }[]
  ];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "testAllProxiesParams".
 */
export interface TestAllProxiesParams {
  scope?: "all" | "custom" | "source" | "unassigned";
  sourceId?: string | null;
  /**
   * @minItems 1
   * @maxItems 10000
   */
  ids?: [string, ...string[]];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "addSubscriptionsParams".
 */
export interface AddSubscriptionsParams {
  /**
   * @minItems 1
   * @maxItems 32
   */
  urls: [string, ...string[]];
  /**
   * @minItems 1
   * @maxItems 32
   */
  names?: [string | null, ...(string | null)[]];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "updateSubscriptionParams".
 */
export interface UpdateSubscriptionParams {
  id: string;
  name?: string;
  url?: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "refreshSubscriptionsParams".
 */
export interface RefreshSubscriptionsParams {
  /**
   * @minItems 1
   * @maxItems 32
   */
  ids?: [string, ...string[]];
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "subscriptionParams".
 */
export interface SubscriptionParams {
  url: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "runtimeDirectoryParams".
 */
export interface RuntimeDirectoryParams {
  directory?: string;
  clashVergeDir?: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "nodeEnabledParams".
 */
export interface NodeEnabledParams {
  id: string;
  enabled: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "nodeDirectOutboundParams".
 */
export interface NodeDirectOutboundParams {
  id?: string;
  /**
   * @minItems 1
   * @maxItems 10000
   */
  ids?: [string, ...string[]];
  directOutbound: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "profileCleanParams".
 */
export interface ProfileCleanParams {
  scope?: "all" | "linked" | "orphan";
  name?: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "nameParams".
 */
export interface NameParams {
  name: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "conversationUpsertParams".
 */
export interface ConversationUpsertParams {
  name: string;
  set: {
    topic: string;
    minRounds: number;
    maxRounds: number;
  };
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "settingsUpdateParams".
 */
export interface SettingsUpdateParams {
  patch?: {
    intervalMinutes?: number;
    jitterMinutes?: number;
    headless?: boolean;
    statusCheckMinutes?: number;
    statusCheckOnStartup?: boolean;
    statusCheckEnabled?: boolean;
    promoCheckEnabled?: boolean;
    scheduledPromoCheckEnabled?: boolean;
    openPageTimeoutMinutes?: number;
    profileAutoCleanEnabled?: boolean;
  };
  intervalMinutes?: number;
  jitterMinutes?: number;
  headless?: boolean;
  statusCheckMinutes?: number;
  statusCheckOnStartup?: boolean;
  statusCheckEnabled?: boolean;
  promoCheckEnabled?: boolean;
  scheduledPromoCheckEnabled?: boolean;
  openPageTimeoutMinutes?: number;
  profileAutoCleanEnabled?: boolean;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "mailSettingsResult".
 */
export interface MailSettingsResult {
  imapHost: string | null;
  imapPort: number;
  imapTls: boolean;
  imapUser: string | null;
  imapPasswordConfigured: boolean;
  autoReloginDefault: boolean;
  reloginHeadless: boolean | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "mailSettingsUpdateParams".
 */
export interface MailSettingsUpdateParams {
  imapHost?: string | null;
  imapPort?: number;
  imapTls?: boolean;
  imapUser?: string | null;
  imapPassword?: string | null;
  autoReloginDefault?: boolean;
  reloginHeadless?: boolean | null;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "mailTestParams".
 */
export interface MailTestParams {
  imapHost?: string;
  imapPort?: number;
  imapTls?: boolean;
  imapUser?: string;
  imapPassword?: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "mailTestResult".
 */
export interface MailTestResult {
  ok: boolean;
  folders: string[];
  inboxMessages: number;
  message: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "request".
 */
export interface Request {
  id: string;
  method: Method;
  params: {};
  commandId?: string;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "successResponse".
 */
export interface SuccessResponse {
  id: string;
  result: JsonValue;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "errorResponse".
 */
export interface ErrorResponse {
  id: string | null;
  error: IpcError;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "eventBase".
 */
export interface EventBase {
  event: EventName;
  seq: number;
  instanceId: string;
  revision: number;
  occurredAt: string;
  payload: JsonValue;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "profileInfo".
 */
export interface ProfileInfo {
  archived?: boolean;
  name: string;
  linked: boolean;
  accountIds: string[];
  accountLabels: string[];
  nonStandardReference: boolean;
  busy: boolean;
  bytes: number;
  files: number;
  cacheBytes: number;
  cacheFiles: number;
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "profileScanResult".
 */
export interface ProfileScanResult {
  profiles: ProfileInfo[];
  orphans: ProfileInfo[];
  archives?: ProfileInfo[];
  totals: {
    profiles: number;
    linked: number;
    orphans: number;
    bytes: number;
    cacheBytes: number;
    orphanBytes: number;
    archiveCount: number;
    archiveBytes: number;
    trashCount: number;
    trashBytes: number;
  };
}
/**
 * This interface was referenced by `KeeperIPCV1GeneratedSchema`'s JSON-Schema
 * via the `definition` "schedulerAccountChangedPayload".
 */
export interface SchedulerAccountChangedPayload {
  accountId: string;
  nextAt: string | null;
  lastAt: string | null;
  busy: boolean;
  lastResultState: "succeeded" | "failed" | null;
  lastResult: {
    ok: boolean;
    reason: string | null;
    time: string;
  } | null;
}

export interface IpcMethodContracts {
  "icloud.getState": { params: Record<string, never>; result: IcloudState };
  "icloud.saveConfig": { params: IcloudConfig; result: IcloudState };
  "icloud.open": { params: Record<string, never>; result: Operation };
  "icloud.close": { params: Record<string, never>; result: Operation };
  "icloud.sync": { params: Record<string, never>; result: Operation };
  "icloud.create": { params: Record<string, never>; result: Operation };
  "icloud.runNow": { params: Record<string, never>; result: Operation };
  "icloud.delete": { params: IcloudDeleteParams; result: Operation };
  "icloud.cancelDelete": { params: Record<string, never>; result: IcloudState };
  "icloud.stop": { params: Record<string, never>; result: IcloudState };
  "icloud.updateLocal": { params: IcloudLocalParams; result: IcloudState };
  "icloud.acknowledge": { params: Record<string, never>; result: IcloudState };
  "temporaryWindows.list": { params: Record<string, never>; result: TemporaryWindowArray };
  "temporaryWindows.save": { params: TemporaryWindowSaveParams; result: TemporaryWindowResult };
  "temporaryWindows.open": { params: IdParams; result: Operation };
  "temporaryWindows.close": { params: IdParams; result: Operation };
  "temporaryWindows.remove": { params: IdParams; result: Operation };
  "temporaryWindows.clearData": { params: TemporaryWindowClearDataParams; result: Operation };
  "temporaryWindows.detectRegion": { params: IdParams; result: Operation };
  "temporaryWindows.scanChromeProfiles": { params: ChromeProfileScanParams; result: Operation };
  "temporaryWindows.importChromeProfiles": { params: ChromeProfileImportParams; result: Operation };
  "temporaryWindows.listTrash": { params: Record<string, never>; result: TemporaryWindowTrashArray };
  "temporaryWindows.restore": { params: TemporaryWindowRestoreParams; result: Operation };
  "temporaryWindows.purgeTrash": { params: IdParams; result: Operation };
  "temporaryWindows.emptyTrash": { params: Record<string, never>; result: Operation };
  "temporaryWindows.listHomepagePresets": { params: Record<string, never>; result: TemporaryWindowHomepagePresetArray };
  "temporaryWindows.addHomepagePreset": { params: TemporaryWindowHomepagePresetAddParams; result: TemporaryWindowHomepagePresetArray };
  "temporaryWindows.removeHomepagePreset": { params: IdParams; result: TemporaryWindowHomepagePresetArray };
  "environments.get": { params: AccountIdParams; result: EnvironmentStateResult };
  "environments.update": { params: EnvironmentUpdateParams; result: EnvironmentStateResult };
  "environments.reset": { params: EnvironmentResetParams; result: EnvironmentStateResult };
  "network.getCapabilities": { params: Record<string, never>; result: NetworkCapabilitiesResult };
  "network.getConfig": { params: Record<string, never>; result: NetworkConfigResult };
  "network.updateConfig": { params: NetworkConfigParams; result: NetworkConfigResult };
  "system.hello": { params: HelloParams; result: HelloResult };
  "system.bootstrap": { params: Record<string, never>; result: BootstrapResult };
  "system.getActivity": { params: Record<string, never>; result: ActivityResult };
  "system.prepareUpdate": { params: PrepareUpdateParams; result: PrepareUpdateResult };
  "system.shutdown": { params: ShutdownParams; result: AcceptedResult };
  "accounts.list": { params: Record<string, never>; result: AccountArray };
  "accounts.create": { params: AccountPatch; result: AccountResult };
  "accounts.update": { params: AccountUpdateParams; result: AccountResult };
  "accounts.remove": { params: AccountRemoveParams; result: OkResult };
  "accounts.getStatus": { params: IdParams; result: AccountStatusResult };
  "accounts.refreshStatus": { params: AccountRefreshStatusParams; result: Operation };
  "accounts.inspect": { params: AccountInspectParams; result: Operation };
  "accounts.relogin": { params: AccountReloginParams; result: Operation };
  "accounts.setCredentials": { params: AccountCredentialsParams; result: AccountResult };
  "accounts.checkPlans": { params: AccountPlanParams; result: Operation };
  "accounts.checkPromos": { params: AccountPromoParams; result: Operation };
  "accounts.readAccessTokens": { params: AccountTokenParams; result: AccountTokenResult };
  "accounts.runNow": { params: IdParams; result: Operation };
  "accounts.checkSelectors": { params: SelectorCheckParams; result: Operation };
  "browser.startLogin": { params: LoginParams; result: Operation };
  "browser.openPage": { params: AccountIdParams; result: Operation };
  "browser.closePage": { params: AccountIdParams; result: OkResult };
  "browser.listOpenPages": { params: Record<string, never>; result: OpenPageMap };
  "browser.getTask": { params: TaskIdParams; result: LoginTaskResult };
  "history.query": { params: HistoryQueryParams; result: HistoryEntryArray };
  "accounts.history": { params: HistoryQueryParams; result: HistoryEntryArray };
  "history.listAccounts": { params: Record<string, never>; result: HistoryAccountArray };
  "groups.list": { params: Record<string, never>; result: GroupArray };
  "groups.create": { params: GroupCreateParams; result: GroupResult };
  "groups.update": { params: GroupUpdateParams; result: GroupResult };
  "groups.remove": { params: IdParams; result: OkResult };
  "proxies.getState": { params: Record<string, never>; result: ProxyStateResult };
  "proxies.importSubscription": { params: SubscriptionParams; result: Operation };
  "proxies.addSubscriptions": { params: AddSubscriptionsParams; result: Operation };
  "proxies.updateSubscription": { params: UpdateSubscriptionParams; result: Operation };
  "proxies.refreshSubscriptions": { params: RefreshSubscriptionsParams; result: Operation };
  "proxies.removeSubscription": { params: IdParams; result: Operation };
  "proxies.importCustom": { params: CustomProxyParams; result: Operation };
  "proxies.previewCustomConfig": { params: CustomConfigInputParams; result: CustomConfigPreviewResult };
  "proxies.getCustom": { params: IdParams; result: CustomProxyDetails };
  "proxies.getCustomConfig": { params: IdParams; result: CustomConfigDetails };
  "proxies.saveCustom": { params: CustomProxyDetails; result: Operation };
  "proxies.saveCustomConfig": { params: SaveCustomConfigParams; result: Operation };
  "proxies.renameCustom": { params: RenameCustomProxyParams; result: Operation };
  "proxies.renameNode": { params: RenameNodeParams; result: Operation };
  "proxies.removeCustom": { params: IdParams; result: Operation };
  "proxies.refreshSubscription": { params: Record<string, never>; result: Operation };
  "proxies.setRuntimeDirectory": { params: RuntimeDirectoryParams; result: Operation };
  "proxies.setNodeEnabled": { params: NodeEnabledParams; result: Operation };
  "proxies.setNodeDirectOutbound": { params: NodeDirectOutboundParams; result: Operation };
  "proxies.testNode": { params: IdParams; result: Operation };
  "proxies.testAll": { params: TestAllProxiesParams; result: Operation };
  "profiles.scan": { params: Record<string, never>; result: Operation };
  "profiles.cleanCache": { params: ProfileCleanParams; result: Operation };
  "profiles.archiveOrphan": { params: NameParams; result: Operation };
  "profiles.purgeOrphan": { params: NameParams; result: Operation };
  "profiles.restoreArchive": { params: NameParams; result: Operation };
  "profiles.purgeArchive": { params: NameParams; result: Operation };
  "conversations.list": { params: Record<string, never>; result: ConversationMap };
  "conversations.upsert": { params: ConversationUpsertParams; result: ConversationResult };
  "conversations.remove": { params: NameParams; result: OkResult };
  "scheduler.getState": { params: Record<string, never>; result: SchedulerResult };
  "scheduler.start": { params: Record<string, never>; result: SchedulerResult };
  "scheduler.stop": { params: Record<string, never>; result: SchedulerResult };
  "settings.get": { params: Record<string, never>; result: SettingsResult };
  "settings.update": { params: SettingsUpdateParams; result: SettingsResult };
  "mail.getSettings": { params: Record<string, never>; result: MailSettingsResult };
  "mail.updateSettings": { params: MailSettingsUpdateParams; result: MailSettingsResult };
  "mail.testConnection": { params: MailTestParams; result: MailTestResult };
  "operations.get": { params: IdParams; result: Operation };
  "operations.listActive": { params: Record<string, never>; result: OperationArray };
  "operations.list": { params: OperationListParams; result: OperationArray };
  "queue.getSnapshot": { params: Record<string, never>; result: QueueSnapshotResult };
  "browserRuns.list": { params: Record<string, never>; result: BrowserRunListResult };
  "browserRuns.close": { params: BrowserRunCloseParams; result: BrowserRunCloseResult };
}

export type IpcMethod = keyof IpcMethodContracts;
export type IpcParams<M extends IpcMethod> = IpcMethodContracts[M]["params"];
export type IpcResult<M extends IpcMethod> = IpcMethodContracts[M]["result"];

export const OPERATION_METHODS = [
  "icloud.open",
  "icloud.close",
  "icloud.sync",
  "icloud.create",
  "icloud.runNow",
  "icloud.delete",
  "temporaryWindows.open",
  "temporaryWindows.close",
  "temporaryWindows.remove",
  "temporaryWindows.clearData",
  "temporaryWindows.detectRegion",
  "temporaryWindows.scanChromeProfiles",
  "temporaryWindows.importChromeProfiles",
  "temporaryWindows.restore",
  "temporaryWindows.purgeTrash",
  "temporaryWindows.emptyTrash",
  "accounts.refreshStatus",
  "accounts.inspect",
  "accounts.relogin",
  "accounts.checkPlans",
  "accounts.checkPromos",
  "accounts.runNow",
  "accounts.checkSelectors",
  "browser.startLogin",
  "browser.openPage",
  "proxies.importSubscription",
  "proxies.addSubscriptions",
  "proxies.updateSubscription",
  "proxies.refreshSubscriptions",
  "proxies.removeSubscription",
  "proxies.importCustom",
  "proxies.saveCustom",
  "proxies.saveCustomConfig",
  "proxies.renameCustom",
  "proxies.renameNode",
  "proxies.removeCustom",
  "proxies.refreshSubscription",
  "proxies.setRuntimeDirectory",
  "proxies.setNodeEnabled",
  "proxies.setNodeDirectOutbound",
  "proxies.testNode",
  "proxies.testAll",
  "profiles.scan",
  "profiles.cleanCache",
  "profiles.archiveOrphan",
  "profiles.purgeOrphan",
  "profiles.restoreArchive",
  "profiles.purgeArchive",
  "operations.get"
] as const satisfies readonly IpcMethod[];
export type OperationMethod = (typeof OPERATION_METHODS)[number];

/** Tauri 将 Agent 信封的 event 字段改名为 name，并省略 revision。 */
export type AgentEventEnvelope = Event extends infer Envelope
  ? Envelope extends { event: infer Name extends EventName; payload: infer Payload }
    ? Omit<Envelope, "event" | "revision"> & { name: Name; payload: Payload }
    : never
  : never;
