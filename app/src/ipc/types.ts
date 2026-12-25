// 单进程内置核心（keeper-core）前端类型定义。
// 强类型命令绑定来自 tauri-specta 生成的 ./coreBindings，这里补充前端 UI 需要的精确枚举窄化、
// 事件信封和业务方法契约。

import type * as Core from "./coreBindings";
import type {
  AccountTokensResultDto,
  ActivityDto,
  CustomConfigDetailsDto,
  CustomConfigPreviewResultDto,
  DataRootCheck as CoreDataRootCheck,
  HistoryAccountDto,
  HistoryEntryDto,
  MailSettingsDto,
  MailSettingsPatch,
  MailTestInput,
  MailTestResultDto,
  OpenPageEntryDto,
  RemoveAccountResult,
  RemoveGroupResult,
  UpdateStatus as CoreUpdateStatus,
} from "./coreBindings";

export type AppTheme = "dark" | "light" | "system";
export type CloseBehavior = "ask" | "minimizeToTray" | "exitAll";
export type UpdatePolicy = "notifyOnly" | "installAtSafePoint";

export type JsonValue = unknown;

export interface DesktopSettings {
  theme: AppTheme;
  closeBehavior: CloseBehavior;
  startAtLogin: boolean;
  autoStartScheduler: boolean;
  updatePolicy: UpdatePolicy;
  ignoredUpdateVersion?: string | null;
  pendingLegacyImportRoot?: string | null;
}

export interface StartupInfo {
  version: string;
  dataDirectory: string;
  cacheDirectory: string;
  stateDirectory: string;
  agentLogFile: string;
  ipcKeyFile?: string;
  endpoint: string;
  isDevelopment: boolean;
  dataDirectoryFromEnv?: boolean;
  initialized: boolean;
  bootstrapWarning: string | null;
  coreError?: ApiError | null;
  settings: DesktopSettings;
}

export interface ConnectionSnapshot {
  connected: boolean;
  status: string;
  detail: string;
  agentVersion?: string | null;
  instanceId?: string | null;
}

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
  | "NOT_IMPLEMENTED"
  | "INTERNAL";

export interface IpcError {
  code: ErrorCode | string;
  message: string;
  retryable: boolean;
  details?: JsonValue;
}

export interface ApiError {
  code: string;
  message: string;
  retryable: boolean;
  details?: unknown;
}

export type SwitchRule = "random" | "sequential";
export type PromoEligibility = "free_trial" | "half_price" | "both" | "none";

export interface Account {
  id: string;
  email: string | null;
  note: string;
  enabled: boolean;
  groupId: string | null;
  groupName: string | null;
  switchRule: SwitchRule;
  minWindows: number;
  maxWindows: number;
  status: string;
  statusCheckedAt: string | null;
  stale: boolean;
  lastCheckState?: string | null;
  lastCheckDetail?: string | null;
  promoEligibility: PromoEligibility | null;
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
  exitNode: string | null;
  exitNodeMissing: boolean;
  rotationTopic: string | null;
  rotationDone: number;
  rotationTarget: number;
  nextRunAt: string | null;
  lastRunAt: string | null;
  lastRunOk: boolean | null;
  lastRunReason?: string | null;
  pageOpen: boolean;
  profileDir?: string;
  gptName?: string | null;
  /// 核心认为这个账号此刻正在被占用（含自动调度与人工/后台操作）。
  running: boolean;
}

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
  switchRule: SwitchRule;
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
  promoEligibility: PromoEligibility | null;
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

export type AccountArray = AccountResult[];

export interface AccountPatch {
  note?: string;
  groupId?: string | null;
  enabled?: boolean;
  switchRule?: SwitchRule;
  minWindows?: number;
  maxWindows?: number;
}

export interface AccountUpdateParams {
  id: string;
  patch: AccountPatch;
}

export interface AccountRemoveParams {
  id: string;
  profileAction?: "detach" | "archive" | "purge";
}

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
  promoEligibility: PromoEligibility | null;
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

export interface AccountCredentialsParams {
  id: string;
  email?: string | null;
  password?: string | null;
  totpSecret?: string | null;
}

export interface AccountReloginParams {
  ids: [string, ...string[]];
  proxyId?: string;
  force?: boolean;
  headless?: boolean;
}

export interface AccountPlanParams {
  ids: [string, ...string[]];
  proxyId: string;
  single?: boolean;
}

export interface AccountPromoParams {
  ids: [string, ...string[]];
  proxyId: string;
}

export interface AccountInspectParams {
  ids: [string, ...string[]];
  proxyId?: string;
  autoRelogin?: boolean;
}

export interface AccountTokenParams {
  ids: [string, ...string[]];
}

export type AccountTokenResult = AccountTokensResultDto;

export interface AccountRefreshStatusParams {
  id: string;
  proxyId?: string;
}

export interface SelectorCheckParams {
  id: string;
  deep?: boolean;
}

export interface LoginParams {
  accountId: string;
  force?: boolean;
  closeOnSuccess?: boolean;
  checkPromoOnSuccess?: boolean;
}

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

export interface Group {
  id: string;
  name: string;
  proxyId: string | null;
  timezone: string | null;
  locale: string | null;
}

export interface GroupResult {
  id: string;
  sortOrder?: number;
  name: string;
  proxyId: string | null;
  timezone: string | null;
  locale: string | null;
  tzManual?: boolean;
}

export type GroupArray = GroupResult[];

export interface GroupPatch {
  name?: string;
  proxyId?: string | null;
  timezone?: string | null;
  locale?: string | null;
}

export interface GroupCreateParams {
  name: string;
  proxyId?: string | null;
  timezone?: string | null;
  locale?: string | null;
}

export interface GroupUpdateParams {
  id: string;
  patch: GroupPatch;
}

export interface ConversationSet {
  topic: string;
  minRounds: number;
  maxRounds: number;
}

export interface ConversationResult {
  id?: string;
  sortOrder?: number;
  topic: string;
  minRounds: number;
  maxRounds: number;
}

export interface ConversationMap {
  [k: string]: ConversationSet;
}

export interface ConversationUpsertParams {
  name: string;
  set: ConversationSet;
}

export interface AgentSettings {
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
}

export interface SettingsResult extends AgentSettings {
  schedulerEnabled?: boolean;
}

export interface SettingsUpdateParams {
  patch?: Partial<AgentSettings>;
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

export interface SchedulerAccountState {
  nextRunAt?: string | null;
  lastRunAt?: string | null;
  lastRunOk?: boolean | null;
  reason?: string | null;
  busy?: boolean;
}

export interface SchedulerState {
  running: boolean;
  enabled: boolean;
  accounts: Record<string, SchedulerAccountState>;
  lastResults?: Record<string, unknown>;
  message?: string;
}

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

export interface NetworkConfigParams {
  mode: "direct" | "system" | "relay";
  relayProxyId: string | null;
  systemProxyUrl: string | null;
  outboundInterface: string | null;
  autoOutboundInterface?: boolean;
}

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

export interface NetworkCapabilitiesResult {
  platform: string;
  available: boolean;
  status: string;
  reason: string;
  message: string;
}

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
      configured: boolean;
      host: string;
      updatedAt: string | null;
      count: number;
    } | null;
    clashVergeDir: string | null;
    basePort: number;
    basePortShifted: boolean;
  };
  subscription: {
    configured: boolean;
    host: string;
    updatedAt: string | null;
    count: number;
  } | null;
  runtime: {
    path: string | null;
    found: boolean;
  } | null;
}

export type ProxyState = ProxyStateResult;
export type ProxyNode = ProxyStateResult["nodes"][number];
export type ProxyStatus = ProxyStateResult["status"];
export type ProxySubscription = ProxyStateResult["subscription"];
export type ProxyRuntime = ProxyStateResult["runtime"];

export interface CustomProxyDetails {
  id?: string;
  name: string;
  protocol: "http" | "socks5" | "https";
  server: string;
  port: number;
  username: string;
  password: string;
}

export interface CustomProxyParams {
  input: string;
  protocol?: "http" | "socks5";
}

export interface RenameCustomProxyParams {
  id: string;
  name: string;
}

export interface RenameNodeParams {
  id: string;
  name: string | null;
}

export interface CustomConfigInputParams {
  input: string;
}

export type CustomConfigPreviewResult = CustomConfigPreviewResultDto;
export type CustomConfigDetails = CustomConfigDetailsDto;

export interface SaveCustomConfigParams {
  id?: string;
  items: [
    { name: string; yaml: string; directOutbound?: boolean },
    ...{ name: string; yaml: string; directOutbound?: boolean }[]
  ];
}

export interface TestAllProxiesParams {
  scope?: "all" | "custom" | "source" | "unassigned";
  sourceId?: string | null;
  ids?: [string, ...string[]];
}

export interface AddSubscriptionsParams {
  urls: [string, ...string[]];
  names?: [string | null, ...(string | null)[]];
}

export interface UpdateSubscriptionParams {
  id: string;
  name?: string;
  url?: string;
}

export interface RefreshSubscriptionsParams {
  ids?: [string, ...string[]];
}

export interface SubscriptionParams {
  url: string;
}

export interface RuntimeDirectoryParams {
  directory?: string;
  clashVergeDir?: string;
}

export interface NodeEnabledParams {
  id: string;
  enabled: boolean;
}

export interface NodeDirectOutboundParams {
  id?: string;
  ids?: [string, ...string[]];
  directOutbound: boolean;
}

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

export type IcloudSite = "cn" | "global";
export type IcloudApplyMode = "single" | "batch" | "until_limit";

export interface IcloudGlobalConfig {
  mode: IcloudApplyMode;
  batchSize: number;
  intervalMinutes: number;
  maxEmailCount: number | null;
}

export interface IcloudConfigOverrides {
  mode?: IcloudApplyMode;
  batchSize?: number;
  intervalMinutes?: number;
  /** undefined/null = 沿用全局；0 = 单独设为不限制；>=1 = 单账号上限 */
  maxEmailCount?: number;
}

export interface IcloudConfig {
  enabled: boolean;
  mode?: IcloudApplyMode;
  batchSize?: number;
  intervalMinutes: number;
  /** null/undefined = 不限制；>=1 = 生效的单账号邮箱上限 */
  maxEmailCount?: number | null;
  overrides?: IcloudConfigOverrides;
  label: string;
  note: string;
  networkMode: "direct" | "inherit" | "system";
  proxyId?: string | null;
  site?: IcloudSite;
}

export interface IcloudConfigSavePayload {
  enabled: boolean;
  mode?: IcloudApplyMode | null;
  batchSize?: number | null;
  intervalMinutes?: number | null;
  /** null = 沿用全局；0 = 单独设为不限制；>=1 = 单账号上限 */
  maxEmailCount?: number | null;
  label: string;
  note: string;
  networkMode: "direct" | "inherit" | "system";
  proxyId?: string | null;
  site?: IcloudSite;
}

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

export interface IcloudHistoryEntry {
  at: string;
  action: string;
  outcome: string;
  message: string;
}

export type IcloudAccountStatus =
  | "not_logged_in"
  | "idle"
  | "running"
  | "deleting"
  | "cooldown"
  | "cap_reached"
  | "needs_login"
  | "paused"
  | "uncertain";

export interface IcloudState {
  config: IcloudConfig;
  status: IcloudAccountStatus;
  busy: boolean;
  browserOpen: boolean;
  bound: boolean;
  nextRunAt: string | null;
  cooldownUntil: string | null;
  lastSyncAt: string | null;
  lastMessage: string;
  pendingEmail: string | null;
  emails: IcloudEmail[];
  history: IcloudHistoryEntry[];
}

export interface IcloudAccountState extends IcloudState {
  accountId: string;
  displayName: string;
  sortOrder: number;
  profileRel: string;
}

export interface IcloudOverviewState {
  accounts: IcloudAccountState[];
  globalConfig?: IcloudGlobalConfig;
}

export interface IcloudAccountCreateParams {
  displayName: string;
  site?: IcloudSite;
  proxyId?: string;
}

export interface IcloudAccountRenameParams {
  accountId: string;
  displayName: string;
}

export interface IcloudAccountRemoveParams {
  accountId: string;
  purgeProfile?: boolean;
}

export interface IcloudAccountTargetParams {
  accountId: string;
}

export interface IcloudSaveConfigParams {
  accountId: string;
  config: IcloudConfigSavePayload;
}

export interface IcloudSaveGlobalConfigParams {
  config: IcloudGlobalConfig;
  applyToAllAccounts?: boolean;
}

export interface IcloudDeleteParams {
  emails: [string, ...string[]];
  syncUnmatched?: boolean;
}

export interface IcloudPlanDeleteParams {
  emails: [string, ...string[]];
}

export interface IcloudDeletePlanGroup {
  accountId: string;
  displayName: string;
  emails: string[];
}

export interface IcloudDeletePlan {
  total: number;
  groups: IcloudDeletePlanGroup[];
  unmatched: string[];
}

export interface IcloudUpdateLocalItem {
  accountId: string;
  id: string;
}

export interface IcloudLocalParams {
  items: [IcloudUpdateLocalItem, ...IcloudUpdateLocalItem[]];
  usage?: "unknown" | "unused" | "used";
  localNote?: string;
}

export interface TemporaryWindowSiteAccounts {
  site: string;
  accounts: [string, ...string[]];
}

export interface TemporaryWindowClearDataParams {
  id: string;
  clearLinkedAccounts?: boolean;
}

export interface ChromeProfileScanParams {
  userDataDir?: string | null;
}

export interface ChromeProfileProxyExtension {
  id: string;
  name: string;
}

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

export interface ChromeProfileImportItem {
  directory: string;
  name: string;
  groupId?: string | null;
  note?: string;
  homepage?: string;
  proxyId: string;
  timezoneMode?: "auto" | "fixed";
  localeMode?: "auto" | "fixed";
  timezone?: string | null;
  locale?: string | null;
  linkedAccounts?: TemporaryWindowSiteAccounts[];
}

export interface ChromeProfileImportParams {
  userDataDir?: string | null;
  skipCache?: boolean;
  clearSessions?: boolean;
  items: [ChromeProfileImportItem, ...ChromeProfileImportItem[]];
}

export interface TemporaryWindowGroup {
  id: string;
  name: string;
  sortOrder: number;
  createdAt: string;
  updatedAt: string;
}

export type TemporaryWindowGroupArray = TemporaryWindowGroup[];

export interface TemporaryWindowGroupCreateParams {
  name: string;
}

export interface TemporaryWindowGroupRenameParams {
  id: string;
  name: string;
}

export interface TemporaryWindowMoveGroupParams {
  ids: string[];
  groupId: string | null;
}

export interface TemporaryWindowSaveParams {
  id?: string;
  name: string;
  groupId?: string | null;
  note?: string;
  homepage?: string;
  browserEngine?: "chrome" | "edge";
  proxyId: string;
  timezoneMode?: "auto" | "fixed";
  localeMode?: "auto" | "fixed";
  timezone?: string | null;
  locale?: string | null;
  linkedAccounts?: TemporaryWindowSiteAccounts[];
}

export interface TemporaryWindowResult {
  id: string;
  name: string;
  groupId?: string | null;
  note: string;
  homepage: string;
  browserEngine?: "chrome" | "edge";
  proxyId: string;
  timezoneMode?: "auto" | "fixed";
  localeMode?: "auto" | "fixed";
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

export type TemporaryWindowArray = TemporaryWindowResult[];

export interface TemporaryWindowTrashItem {
  id: string;
  name: string;
  groupId?: string | null;
  groupName?: string | null;
  note: string;
  homepage: string;
  browserEngine?: "chrome" | "edge";
  proxyId: string;
  timezoneMode: "auto" | "fixed";
  localeMode: "auto" | "fixed";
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

export type TemporaryWindowTrashArray = TemporaryWindowTrashItem[];

export interface TemporaryWindowRestoreParams {
  id: string;
  proxyId?: string | null;
}

export interface TemporaryWindowHomepagePreset {
  id: string;
  label: string;
  url: string;
  createdAt: string;
}

export type TemporaryWindowHomepagePresetArray = TemporaryWindowHomepagePreset[];

export interface TemporaryWindowHomepagePresetAddParams {
  label?: string;
  url: string;
}

export interface EnvironmentUpdateParams {
  accountId: string;
  expectedVersion: number;
  locale: string;
  timezone: string;
}

export interface EnvironmentResetParams {
  accountId: string;
  expectedVersion: number;
}

export interface EnvironmentConfiguration {
  accountId: string;
  mode: "inherit" | "fixed";
  locale: string | null;
  timezone: string | null;
  version: number;
  updatedAt: string | null;
}

export interface EnvironmentSnapshot {
  mode: "inherit" | "fixed";
  version: number;
  groupId: string | null;
  locale: string;
  timezoneId: string | null;
  localeSource: "account" | "group_manual" | "group_auto" | "application_default";
  timezoneSource: "account" | "group_manual" | "group_auto" | "browser_default";
}

export interface EnvironmentStateResult {
  configuration: EnvironmentConfiguration;
  next: EnvironmentSnapshot;
  running: EnvironmentSnapshot[];
  pending: boolean;
  probePending: boolean;
}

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

export type OperationArray = Operation[];
export type OperationState = Operation["state"];

export interface OperationListParams {
  limit?: number;
  includeTerminal?: boolean;
}

export interface AccountCheckResult {
  total: number;
  succeeded: number;
  successIds?: string[];
  promoResults?: Record<string, PromoEligibility>;
  failures: { id: string; detail: string }[];
}

export type HistoryAccountResult = HistoryAccountDto;
export type HistoryAccountArray = HistoryAccountResult[];
export type HistoryEntryResult = HistoryEntryDto;
export type HistoryEntryArray = HistoryEntryResult[];
export type HistoryAccount = HistoryAccountResult;
export type HistoryEntry = HistoryEntryResult;
export type HistoryRound = HistoryEntryResult["rounds"][number];

export interface HistoryQueryParams {
  accountId: string;
  limit?: number;
}

export interface QueueSnapshot {
  queuedTotal: number;
  waiting: {
    queued?: number;
    workSlot?: number;
    account?: number;
    chrome?: number;
  };
  running: number;
  closing: number;
  workSlots: { used: number; limit: number };
  chromeSlots: { used: number; limit: number };
}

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
  workSlots: { used: number; limit: number };
  chromeSlots: { used: number; limit: number };
  bySource: { [k: string]: number };
  byWorkKind: { [k: string]: number };
  admissionPaused: boolean;
  browserRuns?: {
    active: number;
    byPurpose: { [k: string]: number };
  };
}

export type BrowserRunPurpose =
  | "icloud"
  | "temporary-window"
  | "login"
  | "open-page"
  | "manual-run"
  | "scheduled-run"
  | "status-check"
  | "selector-check";

export type BrowserRunState =
  | "waiting"
  | "launching"
  | "running"
  | "closing"
  | "closed"
  | "close_failed";

export interface BrowserRun {
  browserRunId: string;
  accountId: string;
  operationId: string | null;
  purpose: BrowserRunPurpose;
  effectiveSource: string | null;
  profilePath: string | null;
  rootPid: number | null;
  rootStartTime: number | null;
  debugEndpointFingerprint: string | null;
  launcherRunToken: string | null;
  brokerGenerationId: string | null;
  startedAt: string;
  state: BrowserRunState;
  closeReason: string | null;
  closeError: string | null;
}

export interface BrowserRunListResult {
  active: BrowserRun[];
  recent: BrowserRun[];
  chromeOccupancy: number;
  quarantined: {
    accountId: string;
    reason: string;
  }[];
}

export interface BrowserRunCloseParams {
  browserRunId: string;
}

export interface BrowserRunCloseResult {
  ok: boolean;
  run: BrowserRun | null;
}

/// Profile 类型：ChatGPT 账号 / 临时窗口 / iCloud 账号 / DO 账号。
export type ProfileKind = "chatgpt" | "temporary-window" | "icloud" | "do";

export interface ProfileInfo {
  /// 旧版核心不返回该字段，缺省视为 chatgpt。
  kind: ProfileKind;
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
  kinds: ProfileKindSummary[];
  backups: ProfileBackups | null;
}

export interface ProfileKindSummary {
  kind: ProfileKind;
  label: string;
  root: string;
  count: number;
  linked: number;
  orphans: number;
  busy: number;
  bytes: number;
  cacheBytes: number;
  trashCount: number;
  trashBytes: number;
  error: string | null;
}

export interface ProfileBackups {
  path: string;
  count: number;
  bytes: number;
}

export interface ProfileCleanParams {
  kind?: ProfileKind;
  scope?: "all" | "linked" | "orphan";
  name?: string;
}

export interface ProfileKindNameParams {
  kind: ProfileKind;
  name: string;
}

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

export type GroupChangedPayload =
  | GroupResult
  | {
      id: string;
      removed: true;
    };

export type ConversationChangedPayload =
  | {
      name: string;
      set: ConversationResult;
    }
  | {
      name: string;
      removed: true;
    };

export interface OpenPageMap {
  [k: string]: OpenPageEntryDto;
}

export type MailSettingsResult = MailSettingsDto;
export type MailSettingsUpdateParams = MailSettingsPatch;
export type MailTestParams = MailTestInput;
export type MailTestResult = MailTestResultDto;

export type OkResult = RemoveAccountResult | RemoveGroupResult;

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
      promoEligibility: PromoEligibility | null;
      promoCheckedAt: string | null;
      promoStale: boolean;
      promoCheckDetail: string | null;
    };
  };
  openPages: OpenPageMap;
  temporaryWindows?: TemporaryWindowArray;
  temporaryWindowGroups?: TemporaryWindowGroupArray;
  temporaryWindowsTrash?: TemporaryWindowTrashArray;
  temporaryWindowHomepagePresets?: TemporaryWindowHomepagePresetArray;
  icloud?: IcloudOverviewState | null;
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

export type BootstrapSnapshot = BootstrapResult;
export type ActivityResult = ActivityDto;

/// 退出进度。由 Rust 的 exit_all 逐阶段发出。
export interface ExitProgress {
  stage: "connecting" | "draining" | "waiting" | "forcing" | "done";
  message: string;
  elapsedSeconds: number;
  /// 是否已经可以提供「强制结束」。开始几秒内刻意为 false，避免诱导用户跳过 checkpoint。
  canForce: boolean;
}

export type DataRootCheck = CoreDataRootCheck;
export type UpdateStatus = CoreUpdateStatus;

export interface IdParams {
  id: string;
}

export interface NameParams {
  name: string;
}

export interface TaskIdParams {
  taskId: string;
}

export interface AccountIdParams {
  accountId: string;
  url?: string;
}

export type EventName =
  | "doPool.changed"
  | "doPool.log"
  | "icloud.changed"
  | "icloud.accountChanged"
  | "temporaryWindows.changed"
  | "temporaryWindowGroups.changed"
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

interface EventEnvelopeBase {
  seq: number;
  instanceId: string;
  occurredAt: string;
}

export type AgentEventEnvelope =
  | (EventEnvelopeBase & { name: "vps.changed"; payload: { id?: string } })
  | (EventEnvelopeBase & { name: "vps.log"; payload: { vpsId: string; runId: string; line: string; stream: string; stage: number | null; progress: number | null; ts: string } })
  | (EventEnvelopeBase & { name: "doPool.changed"; payload: { accountId?: string } })
  | (EventEnvelopeBase & { name: "doPool.log"; payload: { runId: string; level: string; line: string; ts: string } })
  | (EventEnvelopeBase & { name: "icloud.changed"; payload: IcloudOverviewState })
  | (EventEnvelopeBase & { name: "icloud.accountChanged"; payload: IcloudAccountTargetParams })
  | (EventEnvelopeBase & { name: "temporaryWindows.changed"; payload: TemporaryWindowArray })
  | (EventEnvelopeBase & { name: "temporaryWindowGroups.changed"; payload: TemporaryWindowGroupArray })
  | (EventEnvelopeBase & { name: "temporaryWindowsTrash.changed"; payload: TemporaryWindowTrashArray })
  | (EventEnvelopeBase & {
      name: "temporaryWindowsHomepagePresets.changed";
      payload: TemporaryWindowHomepagePresetArray;
    })
  | (EventEnvelopeBase & { name: "operation.changed"; payload: Operation })
  | (EventEnvelopeBase & { name: "proxyNode.tested"; payload: ProxyNodeTestedPayload })
  | (EventEnvelopeBase & { name: "profile.changed"; payload: ProfileChangedPayload })
  | (EventEnvelopeBase & { name: "group.changed"; payload: GroupChangedPayload })
  | (EventEnvelopeBase & { name: "conversation.changed"; payload: ConversationChangedPayload })
  | (EventEnvelopeBase & { name: "scheduler.accountChanged"; payload: SchedulerAccountChangedPayload })
  | (EventEnvelopeBase & {
      name:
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
      payload: JsonValue;
    });

export interface IpcMethodContracts {
  "icloud.getState": { params: Record<string, never>; result: IcloudOverviewState };
  "icloud.getAccountState": { params: IcloudAccountTargetParams; result: IcloudAccountState };
  "icloud.addAccount": { params: IcloudAccountCreateParams; result: IcloudAccountState };
  "icloud.renameAccount": { params: IcloudAccountRenameParams; result: IcloudOverviewState };
  "icloud.removeAccount": { params: IcloudAccountRemoveParams; result: IcloudOverviewState };
  "icloud.saveConfig": { params: IcloudSaveConfigParams; result: IcloudOverviewState };
  "icloud.saveGlobalConfig": { params: IcloudSaveGlobalConfigParams; result: IcloudOverviewState };
  "icloud.open": { params: IcloudAccountTargetParams; result: Operation };
  "icloud.close": { params: IcloudAccountTargetParams; result: Operation };
  "icloud.sync": { params: IcloudAccountTargetParams; result: Operation };
  "icloud.create": { params: IcloudAccountTargetParams; result: Operation };
  "icloud.runNow": { params: IcloudAccountTargetParams; result: Operation };
  "icloud.planDelete": { params: IcloudPlanDeleteParams; result: IcloudDeletePlan };
  "icloud.delete": { params: IcloudDeleteParams; result: Operation };
  "icloud.cancelDelete": { params: Record<string, never>; result: IcloudOverviewState };
  "icloud.stop": { params: IcloudAccountTargetParams; result: IcloudOverviewState };
  "icloud.updateLocal": { params: IcloudLocalParams; result: IcloudOverviewState };
  "icloud.acknowledge": { params: IcloudAccountTargetParams; result: IcloudOverviewState };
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
  "temporaryWindows.listHomepagePresets": {
    params: Record<string, never>;
    result: TemporaryWindowHomepagePresetArray;
  };
  "temporaryWindows.addHomepagePreset": {
    params: TemporaryWindowHomepagePresetAddParams;
    result: TemporaryWindowHomepagePresetArray;
  };
  "temporaryWindows.removeHomepagePreset": {
    params: IdParams;
    result: TemporaryWindowHomepagePresetArray;
  };
  "temporaryWindows.listGroups": {
    params: Record<string, never>;
    result: TemporaryWindowGroupArray;
  };
  "temporaryWindows.createGroup": {
    params: TemporaryWindowGroupCreateParams;
    result: TemporaryWindowGroup;
  };
  "temporaryWindows.renameGroup": {
    params: TemporaryWindowGroupRenameParams;
    result: TemporaryWindowGroup;
  };
  "temporaryWindows.removeGroup": {
    params: IdParams;
    result: TemporaryWindowGroupArray;
  };
  "temporaryWindows.moveToGroup": {
    params: TemporaryWindowMoveGroupParams;
    result: TemporaryWindowArray;
  };
  "environments.get": { params: AccountIdParams; result: EnvironmentStateResult };
  "environments.update": { params: EnvironmentUpdateParams; result: EnvironmentStateResult };
  "environments.reset": { params: EnvironmentResetParams; result: EnvironmentStateResult };
  "network.getCapabilities": { params: Record<string, never>; result: NetworkCapabilitiesResult };
  "vps.list": { params: Record<string, never>; result: Core.VpsList };
  "vps.save": { params: { input: Core.VpsSave }; result: Core.VpsNode };
  "vps.remove": { params: { id: string; removeProxies: boolean }; result: null };
  "vps.trustHostKey": { params: { id: string; nonce: string; replace: boolean }; result: null };
  "vps.probe": { params: { input: Core.VpsStart }; result: Operation };
  "vps.deploy": { params: { input: Core.VpsStart }; result: Operation };
  "vps.verify": { params: { input: Core.VpsStart }; result: Operation };
  "vps.diagnose": { params: { input: Core.VpsStart }; result: Operation };
  "vps.cancelRun": { params: { id: string }; result: null };
  "vps.listRuns": { params: { id: string }; result: Core.VpsRun[] };
  "vps.renderArtifacts": { params: { input: Core.VpsRender }; result: Core.VpsArtifacts };
  "vps.readCloneCommand": { params: { id: string; confirmed: boolean }; result: string };
  "vps.exportArtifacts": { params: { input: Core.VpsRender; folder: string }; result: string };
  "vps.importToProxies": { params: { input: Core.VpsImport }; result: Operation };
  "vps.clashPoolPreview": { params: { input: Core.VpsRender; folder: string | null }; result: Core.VpsPoolPreview };
  "vps.clashPoolApply": { params: { input: Core.VpsRender; folder: string | null; preview: Core.VpsPoolPreview }; result: Core.VpsPoolPreview };
  "vps.manual": { params: { config: Core.VpsConfig }; result: string };
  "doPool.state": { params: Record<string, never>; result: Core.DoPoolState };
  "doPool.saveSettings": { params: { settings: Core.DoPoolSettings }; result: Core.DoPoolSettings };
  "doPool.saveAutoDownSchedule": { params: { input: Core.DoPoolAutoDownScheduleInput }; result: Core.DoPoolAutoDownState };
  "doPool.startAutoDownCountdown": { params: { input: Core.DoPoolAutoDownCountdownInput }; result: Core.DoPoolAutoDownState };
  "doPool.cancelAutoDownCountdown": { params: Record<string, never>; result: Core.DoPoolAutoDownState };
  "doPool.createPresetLocal": { params: { input: Core.DoPoolPresetCreateLocal }; result: Core.DoPoolPreset };
  "doPool.clonePresetFromVps": { params: { input: Core.DoPoolPresetCloneVps }; result: Core.DoPoolPreset };
  "doPool.importPresetManual": { params: { input: Core.DoPoolPresetImportManual }; result: Core.DoPoolPreset };
  "doPool.activatePreset": { params: { id: string }; result: Core.DoPoolPreset };
  "doPool.removePreset": { params: { id: string }; result: null };
  "doPool.saveAccount": { params: { input: Core.DoAccountSave }; result: Core.DoPoolState };
  "doPool.removeAccount": { params: { input: Core.DoAccountRemoveInput }; result: null };
  "doPool.purgeAccountProfile": { params: { id: string }; result: null };
  "doPool.openAccountBrowser": { params: { input: Core.DoAccountBrowserOpenInput }; result: Operation };
  "doPool.closeAccountBrowser": { params: { accountId: string }; result: Operation };
  "doPool.deleteSnapshot": { params: { input: Core.DoSnapshotDeleteInput }; result: null };
  "doPool.importJson": { params: { input: Core.DoPoolImportJsonInput }; result: Core.DoPoolImportJsonResult };
  "doPool.fetchCatalog": { params: { input: Core.DoPoolFetchCatalogInput }; result: Core.DoAccountCatalog };
  "doPool.sync": { params: { input: Core.DoPoolSyncInput }; result: Operation };
  "doPool.buildSnapshots": { params: { input: Core.DoPoolBuildSnapshotsInput }; result: Operation };
  "doPool.up": { params: { input: Core.DoPoolUpInput }; result: Operation };
  "doPool.down": { params: { input: Core.DoPoolDownInput }; result: Operation };
  "doPool.recreateDroplet": { params: { input: Core.DoPoolRecreateDropletInput }; result: Operation };
  "doPool.importProxies": { params: { input: Core.DoPoolImportProxiesInput }; result: Operation };
  "doPool.cancelRun": { params: { id: string }; result: null };
  "doPool.renderArtifacts": { params: { input: Core.DoPoolRenderInput }; result: Core.DoPoolArtifacts };
  "doPool.exportJson": { params: { input: Core.DoPoolJsonExportInput }; result: string };
  "doPool.exportBundle": { params: { input: Core.DoPoolExportBundleInput }; result: string };
  "doPool.clashSyncPreview": { params: { input: Core.DoPoolClashSyncInput }; result: Core.DoPoolClashSyncPreview };
  "doPool.clashSyncApply": { params: { input: Core.DoPoolClashSyncInput; preview: Core.DoPoolClashSyncPreview }; result: Core.DoPoolClashSyncPreview };
  "network.getConfig": { params: Record<string, never>; result: NetworkConfigResult };
  "network.updateConfig": { params: NetworkConfigParams; result: NetworkConfigResult };
  "system.bootstrap": { params: Record<string, never>; result: BootstrapResult };
  "system.getActivity": { params: Record<string, never>; result: ActivityResult };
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
  "proxies.previewCustomConfig": {
    params: CustomConfigInputParams;
    result: CustomConfigPreviewResult;
  };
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
  "profiles.purgeOwnedOrphan": { params: ProfileKindNameParams; result: Operation };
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
  "vps.probe",
  "vps.deploy",
  "vps.verify",
  "vps.diagnose",
  "vps.importToProxies",
  "doPool.openAccountBrowser",
  "doPool.closeAccountBrowser",
  "doPool.sync",
  "doPool.buildSnapshots",
  "doPool.up",
  "doPool.down",
  "doPool.recreateDroplet",
  "doPool.importProxies",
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
  "profiles.purgeOwnedOrphan",
  "profiles.restoreArchive",
  "profiles.purgeArchive",
  "operations.get",
] as const satisfies readonly IpcMethod[];

export type OperationMethod = (typeof OPERATION_METHODS)[number];
