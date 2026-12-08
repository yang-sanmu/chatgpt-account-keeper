//! 单账号 / 批量 Chrome 状态巡检（采集会话四态、`accessToken`、可选优惠资格，并通过 `save_plan` 回填套餐）。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::browser::auto_relogin::{
    auto_relogin_on_session_with_hook, should_attempt_auto_relogin, AutoReloginConfig,
};
use crate::browser::health::{
    check_session_on_automation, merge_status_observation, HealthProbeOptions, SESSION_OK,
    SESSION_OUT, SESSION_REAUTH, SESSION_UNKNOWN,
};
use crate::browser::launcher::BrowserLauncher;
use crate::browser::locks::AccountLockRegistry;
use crate::browser::open_page::OpenPageManager;
use crate::browser::page_scripts::read_chatgpt_url;
use crate::browser::promo::probe_promo_and_plan_on_automation;
use crate::cdp::WaitUntil;
use crate::dto::{
    AccountCheckFailureDto, AccountCheckResultDto, AccountStatusResultDto, AccountView,
};
use crate::error::{codes, CoreError};
use crate::events::CoreEvent;
use crate::mail::{account_id_from_token, PromoCheckOutcome, SharedInboxRegistry};
use crate::network::ProxyManager;
use crate::runtime::queue::{QueueExecutionContext, QueueStage};
use crate::storage::repository::KeeperRepository;
use crate::storage::sealing::SealingBox;

const NAVIGATE_TIMEOUT: Duration = Duration::from_secs(30);

pub struct InspectAccountContext<'a> {
    pub repo: &'a Arc<Mutex<KeeperRepository>>,
    pub sealing: &'a SealingBox,
    pub proxies: &'a Arc<ProxyManager>,
    pub inbox_registry: &'a SharedInboxRegistry,
    pub locks: &'a Arc<AccountLockRegistry>,
    pub launcher: &'a Arc<BrowserLauncher>,
    pub open_pages: &'a Arc<OpenPageManager>,
    pub events_tx: &'a broadcast::Sender<CoreEvent>,
    pub data_dir: &'a Path,
    pub resource_root: &'a Path,
}

/// 验证巡检拿到的 `offers` 套餐归属是否与当前已核验账号一致，防止多账号切换串写 `account_plans`。
pub fn should_backfill_plan(
    expected_email: &str,
    access_token: &str,
    promo_email: Option<&str>,
    promo_account_id: Option<&str>,
) -> bool {
    if let Some(pe) = promo_email.map(str::trim).filter(|s| !s.is_empty()) {
        if !pe.eq_ignore_ascii_case(expected_email.trim()) {
            return false;
        }
    }
    if let (Some(jwt_aid), Some(probe_aid)) = (
        account_id_from_token(access_token),
        promo_account_id.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        if jwt_aid != probe_aid {
            return false;
        }
    }
    true
}

/// 读取账号当前持久化状态（供 `accounts.getStatus`）。
pub fn read_account_status_dto(
    repo: &KeeperRepository,
    sealing: &SealingBox,
    account_id: &str,
) -> Result<AccountStatusResultDto, CoreError> {
    let account = repo
        .get_account(account_id, sealing)?
        .ok_or_else(|| CoreError::not_found("账号不存在"))?;
    Ok(status_dto_from_account_view(&account, false, None, None))
}

pub fn status_dto_from_account_view(
    account: &AccountView,
    skipped: bool,
    skip_kind: Option<String>,
    skip_reason: Option<String>,
) -> AccountStatusResultDto {
    AccountStatusResultDto {
        id: account.id.clone(),
        state: account.state.clone(),
        logged_in: account.logged_in,
        email: account.email.clone(),
        detail: account.status_detail.clone(),
        checked_at: account.checked_at.clone(),
        stale: account.stale,
        last_check_state: account.last_check_state.clone(),
        last_check_detail: account.last_check_detail.clone(),
        confirmed_state: account.confirmed_state.clone(),
        confirmed_at: account.confirmed_at.clone(),
        consecutive_unknowns: account.consecutive_unknowns,
        unknown_since: account.unknown_since.clone(),
        promo_eligibility: account.promo_eligibility.clone(),
        promo_checked_at: account.promo_checked_at.clone(),
        promo_stale: account.promo_stale,
        promo_check_detail: account.promo_check_detail.clone(),
        plan_type: account.plan_type.clone(),
        plan_checked_at: account.plan_checked_at.clone(),
        plan_check_detail: account.plan_check_detail.clone(),
        has_access_token: Some(account.has_access_token),
        access_token_expires_at: account.access_token_expires_at.clone(),
        token_status: None,
        skipped,
        skip_kind,
        skip_reason,
    }
}

/// 沿用旧 `statusRefreshFailure` 规则判定单账号状态刷新是否应标记为失败终态。
pub fn status_refresh_failure(status: &AccountStatusResultDto) -> Option<String> {
    if status.skipped {
        return None;
    }
    let check_detail = status
        .last_check_detail
        .as_deref()
        .or(status.detail.as_deref())
        .and_then(|s| s.lines().next())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match status.token_status.as_deref() {
        Some("failed") => return Some("保存 accessToken 失败".into()),
        Some("unavailable") => {
            return Some(match check_detail {
                Some(d) => format!("未获取到 accessToken：{d}"),
                None => "未获取到 accessToken".into(),
            });
        }
        _ => {}
    }
    if status
        .last_check_state
        .as_deref()
        .or(status.state.as_deref())
        == Some(SESSION_UNKNOWN)
    {
        return Some(check_detail.unwrap_or("未确认账号登录状态").to_string());
    }
    None
}

/// 执行单账号 Headless Chrome 巡检（供 `accounts.refreshStatus` 与批量 `accounts.inspect` 复用）。
pub async fn refresh_account_status(
    ctx: &InspectAccountContext<'_>,
    account_id: &str,
    proxy_id_override: Option<&str>,
    operation_id: Option<String>,
    cancel: &CancellationToken,
) -> Result<AccountStatusResultDto, CoreError> {
    refresh_account_status_with_queue(
        ctx,
        account_id,
        proxy_id_override,
        false,
        operation_id,
        None,
        cancel,
    )
    .await
}

/// 统一后台队列调用的单账号状态巡检入口（支持外部持锁、`auto_relogin` 与分阶段上报）。
pub async fn refresh_account_status_with_queue(
    ctx: &InspectAccountContext<'_>,
    account_id: &str,
    proxy_id_override: Option<&str>,
    auto_relogin: bool,
    operation_id: Option<String>,
    queue_ctx: Option<&QueueExecutionContext>,
    cancel: &CancellationToken,
) -> Result<AccountStatusResultDto, CoreError> {
    let trimmed_override = proxy_id_override.map(str::trim).filter(|s| !s.is_empty());

    match trimmed_override {
        Some(pid) => {
            ctx.proxies
                .with_plan_proxy(pid, Some(cancel), |proxy_url| {
                    refresh_account_status_with_proxy_url(
                        ctx,
                        account_id,
                        Some(proxy_url),
                        auto_relogin,
                        operation_id,
                        queue_ctx,
                        cancel,
                    )
                })
                .await
        }
        None => {
            refresh_account_status_with_proxy_url(
                ctx,
                account_id,
                None,
                auto_relogin,
                operation_id,
                queue_ctx,
                cancel,
            )
            .await
        }
    }
}

async fn refresh_account_status_with_proxy_url(
    ctx: &InspectAccountContext<'_>,
    account_id: &str,
    override_proxy_url: Option<String>,
    auto_relogin: bool,
    operation_id: Option<String>,
    queue_ctx: Option<&QueueExecutionContext>,
    cancel: &CancellationToken,
) -> Result<AccountStatusResultDto, CoreError> {
    // 先校验账号存在；若账号正被占锁（如打开网页），返回 skipped 而不是强行抢占用户窗口
    let (promo_check_enabled, current_view, credentials, imap_config) = {
        let repo = ctx
            .repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏"))?;
        let account = repo
            .get_account(account_id, ctx.sealing)?
            .ok_or_else(|| CoreError::not_found("账号不存在"))?;
        let settings = repo.get_settings()?;
        let creds = if auto_relogin {
            Some(repo.read_account_credentials(ctx.sealing, account_id)?)
        } else {
            None
        };
        let imap = if auto_relogin {
            repo.get_imap_secret_config(ctx.sealing)?
        } else {
            None
        };
        (settings.promo_check_enabled, account, creds, imap)
    };

    let _lock_guard = if queue_ctx.is_some() {
        None
    } else {
        match ctx.locks.try_acquire(account_id) {
            Ok(g) => Some(g),
            Err(err) => {
                return Ok(status_dto_from_account_view(
                    &current_view,
                    true,
                    Some("busy".into()),
                    Some(err.message),
                ));
            }
        }
    };

    let pre_acquired_slot = if let Some(qctx) = queue_ctx {
        qctx.set_stage(QueueStage::WaitingChrome, Some("等待 Chrome 槽".into()));
        let slot = qctx
            .slots
            .acquire_chrome_slot(false, cancel, Some(account_id.to_string()))
            .await?;
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "巡检已取消", false));
        }
        qctx.revalidate()?;
        qctx.set_stage(QueueStage::Launching, Some("正在启动 Chrome".into()));
        Some(slot)
    } else {
        None
    };

    let effective_source = queue_ctx
        .map(|q| q.effective_source().as_str().to_string())
        .unwrap_or_else(|| "manual".into());

    let (_, spec) = ctx
        .launcher
        .prepare_account_spec(
            super::launcher::AccountLaunchRequest {
                account_id,
                headless: true,
                purpose: "status-check",
                effective_source: Some(effective_source),
                operation_id,
                override_proxy_url,
                proxy_bypass: Vec::new(),
            },
            cancel,
        )
        .await?;

    let handle = match ctx
        .launcher
        .launch_automation_with_slot(spec, pre_acquired_slot, cancel)
        .await
    {
        Ok(h) => h,
        Err((err, close_reason)) => {
            if let Some(aborted) =
                classify_aborted_inspection(&current_view, cancel, close_reason.as_deref())
            {
                return aborted;
            }
            return Err(err);
        }
    };
    let run_id = handle.run_id.clone();
    if let Some(qctx) = queue_ctx {
        qctx.attach_browser_run(&run_id);
        qctx.set_stage(QueueStage::Running, Some("正在检查登录状态".into()));
    }
    let target_url = read_chatgpt_url(ctx.data_dir, ctx.resource_root);

    let inspect_result = async {
        if let Err(err) = handle
            .client
            .navigate_and_wait(
                &handle.primary_session_id,
                &target_url,
                WaitUntil::DomContentLoaded,
                NAVIGATE_TIMEOUT,
                cancel,
            )
            .await
        {
            return Ok((
                crate::browser::health::HealthCheckResult {
                    state: SESSION_UNKNOWN.into(),
                    email: None,
                    name: None,
                    detail: Some(format!("打开 ChatGPT 页面失败：{err}")),
                    access_token: None,
                },
                None,
            ));
        }

        let mut health = check_session_on_automation(
            &handle.client,
            &handle.primary_session_id,
            ctx.data_dir,
            &HealthProbeOptions {
                capture_access_token: true,
                ..HealthProbeOptions::default()
            },
            cancel,
        )
        .await;

        // 巡检开启 autoRelogin 且命中掉线/401 时，在同一受管 Chrome 会话内直接自动重登
        if auto_relogin
            && should_attempt_auto_relogin(
                Some(&health.state),
                Some(&health.state),
                health.detail.as_deref(),
                health.detail.as_deref(),
                if health.access_token.is_some() {
                    Some("saved")
                } else {
                    Some("unavailable")
                },
            )
        {
            if let Some(ref creds) = credentials {
                let on_cleared = || -> Result<(), CoreError> {
                    let cleared_view = {
                        let repo = ctx
                            .repo
                            .lock()
                            .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                        repo.clear_access_token(account_id)?;
                        repo.get_account(account_id, ctx.sealing)?
                    };
                    if let Some(mut view) = cleared_view {
                        view.page_open = ctx.open_pages.is_page_open(account_id);
                        let dto = status_dto_from_account_view(&view, false, None, None);
                        if let Ok(payload) = serde_json::to_value(&dto) {
                            let _ = ctx
                                .events_tx
                                .send(CoreEvent::new("accountStatus.changed", payload));
                        }
                        if let Ok(payload) = serde_json::to_value(&view) {
                            let _ = ctx
                                .events_tx
                                .send(CoreEvent::new("account.changed", payload));
                        }
                    }
                    Ok(())
                };
                let relogin = auto_relogin_on_session_with_hook(
                    &handle.client,
                    &handle.primary_session_id,
                    ctx.data_dir,
                    current_view.email.as_deref(),
                    creds,
                    imap_config.as_ref(),
                    ctx.inbox_registry,
                    &AutoReloginConfig {
                        home_url: target_url.clone(),
                        force: false,
                        skip_initial_check: true,
                        ..AutoReloginConfig::default()
                    },
                    Some(&on_cleared),
                    cancel,
                )
                .await;
                if let Some(err) = relogin.storage_error {
                    return Err(err);
                }
                if relogin.ok {
                    if let Some(next_health) = relogin.health {
                        health = next_health;
                    }
                } else if let Some(msg) = relogin.detail {
                    health.detail = Some(format!("自动重登失败：{msg}"));
                }
            }
        }

        let promo_eval = if health.state == SESSION_OK {
            Some(
                probe_promo_and_plan_on_automation(
                    &handle.client,
                    &handle.primary_session_id,
                    ctx.data_dir,
                    promo_check_enabled,
                    cancel,
                )
                .await,
            )
        } else {
            None
        };
        Ok::<_, CoreError>((health, promo_eval))
    }
    .await;

    if let Some(qctx) = queue_ctx {
        qctx.set_stage(QueueStage::Closing, Some("正在关闭 Chrome".into()));
    }
    let close_tag = if cancel.is_cancelled() {
        "status-check-cancelled"
    } else {
        "status-check-complete"
    };
    handle.close(close_tag).await;

    let (health, promo_eval) = match inspect_result {
        Ok(pair) => pair,
        Err(err) => return Err(err),
    };

    // 区分主动中止（取消令牌 / 用户关窗 / 打开网页抢占 / 应用退出）与真实探测失败，避免污染上次健康/优惠观测。
    let close_reason = ctx
        .launcher
        .runs()
        .get(&run_id)
        .and_then(|r| r.close_reason);
    if let Some(aborted) =
        classify_aborted_inspection(&current_view, cancel, close_reason.as_deref())
    {
        return aborted;
    }

    // 持久化身份、四态状态、accessToken 以及 `save_plan` 套餐回填
    let (mut updated_view, token_status) = {
        let repo = ctx
            .repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏"))?;

        // 同步账号邮箱与名称（仅明确有效结果才更新账号表身份）
        if health.state == SESSION_OK {
            let _ = repo.update_account_profile_identity(
                account_id,
                health.email.as_deref(),
                health.name.as_deref(),
            )?;
        }

        let prev_status = repo.get_account_status(account_id)?;
        let unconfirmed_promo =
            (promo_check_enabled && health.state != SESSION_OK).then(|| PromoCheckOutcome {
                ok: false,
                eligibility: None,
                detail: Some("账号会话未确认，本次未检查优惠资格".into()),
            });
        let promo_outcome = promo_eval
            .as_ref()
            .and_then(|e| e.promo.as_ref())
            .or(unconfirmed_promo.as_ref());
        let next_status = merge_status_observation(
            prev_status.as_ref(),
            &health.state,
            health.email.as_deref(),
            health.detail.as_deref(),
            promo_outcome,
            None,
        );
        let mut token_status = "unavailable".to_string();
        if health.state == SESSION_OK {
            repo.save_account_status(account_id, &next_status)?;
            if let (Some(email), Some(token)) =
                (health.email.as_deref(), health.access_token.as_deref())
            {
                match repo.save_access_token_for_email(ctx.sealing, account_id, email, token) {
                    Ok(Some(sealed)) => {
                        token_status = "saved".into();
                        if let Some(ref pe) = promo_eval {
                            if let Some(ref plan_type) = pe.plan_type {
                                if should_backfill_plan(
                                    email,
                                    token,
                                    pe.email.as_deref(),
                                    pe.account_id.as_deref(),
                                ) {
                                    let _ =
                                        repo.save_plan(account_id, &sealed, Some(plan_type), None)?;
                                }
                            }
                        }
                    }
                    Ok(None) => {
                        token_status = "unavailable".into();
                    }
                    Err(_) => {
                        token_status = "failed".into();
                    }
                }
            }
        } else {
            let clear_token = matches!(health.state.as_str(), SESSION_OUT | SESSION_REAUTH);
            repo.save_status_and_maybe_clear_token(account_id, &next_status, clear_token)?;
        }

        let view = repo
            .get_account(account_id, ctx.sealing)?
            .ok_or_else(|| CoreError::not_found("账号不存在"))?;
        (view, token_status)
    };

    updated_view.page_open = ctx.open_pages.is_page_open(account_id);
    let mut dto = status_dto_from_account_view(&updated_view, false, None, None);
    dto.token_status = Some(token_status);
    if let Ok(payload) = serde_json::to_value(&dto) {
        let _ = ctx
            .events_tx
            .send(CoreEvent::new("accountStatus.changed", payload));
    }
    if let Ok(payload) = serde_json::to_value(&updated_view) {
        let _ = ctx
            .events_tx
            .send(CoreEvent::new("account.changed", payload));
    }
    Ok(dto)
}

fn classify_aborted_inspection(
    current_view: &AccountView,
    cancel: &CancellationToken,
    close_reason: Option<&str>,
) -> Option<Result<AccountStatusResultDto, CoreError>> {
    if close_reason == Some("preempted-by-open-page") {
        return Some(Ok(status_dto_from_account_view(
            current_view,
            true,
            Some("held".into()),
            Some("账号已打开网页窗口，已跳过本次巡检".into()),
        )));
    }
    if cancel.is_cancelled()
        || matches!(
            close_reason,
            Some("user-requested" | "app-shutdown" | "status-check-cancelled")
        )
    {
        return Some(Err(CoreError::new(codes::CANCELLED, "巡检已取消", false)));
    }
    None
}

/// 批量巡检账号（供 `accounts.inspect`）：指定覆盖节点时整个批次复用同一临时代理通道。
pub async fn inspect_accounts_batch<FProgress>(
    ctx: &InspectAccountContext<'_>,
    ids: &[String],
    proxy_id_override: Option<&str>,
    auto_relogin: bool,
    operation_id: Option<String>,
    cancel: &CancellationToken,
    on_progress: FProgress,
) -> Result<AccountCheckResultDto, CoreError>
where
    FProgress: Fn(u32, u32, u32, u32) + Send + Sync,
{
    let trimmed_override = proxy_id_override.map(str::trim).filter(|s| !s.is_empty());

    match trimmed_override {
        Some(pid) => {
            ctx.proxies
                .with_plan_proxy(pid, Some(cancel), |proxy_url| {
                    inspect_accounts_loop(
                        ctx,
                        ids,
                        Some(proxy_url),
                        auto_relogin,
                        operation_id,
                        cancel,
                        on_progress,
                    )
                })
                .await
        }
        None => {
            inspect_accounts_loop(
                ctx,
                ids,
                None,
                auto_relogin,
                operation_id,
                cancel,
                on_progress,
            )
            .await
        }
    }
}

async fn inspect_accounts_loop<FProgress>(
    ctx: &InspectAccountContext<'_>,
    ids: &[String],
    override_proxy_url: Option<String>,
    auto_relogin: bool,
    operation_id: Option<String>,
    cancel: &CancellationToken,
    on_progress: FProgress,
) -> Result<AccountCheckResultDto, CoreError>
where
    FProgress: Fn(u32, u32, u32, u32) + Send + Sync,
{
    let total = ids.len() as u32;
    let mut done = 0u32;
    let mut success_ids = Vec::new();
    let mut promo_results = BTreeMap::new();
    let mut failures = Vec::new();

    for id in ids {
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "巡检已取消", false));
        }
        match refresh_account_status_with_proxy_url(
            ctx,
            id,
            override_proxy_url.clone(),
            auto_relogin,
            operation_id.clone(),
            None,
            cancel,
        )
        .await
        {
            Ok(status) => {
                done += 1;
                if status.skipped {
                    failures.push(AccountCheckFailureDto {
                        id: id.clone(),
                        detail: status
                            .skip_reason
                            .unwrap_or_else(|| "账号正忙，已跳过本次巡检".into()),
                    });
                } else if let Some(failure) = status_refresh_failure(&status) {
                    failures.push(AccountCheckFailureDto {
                        id: id.clone(),
                        detail: failure,
                    });
                } else if status.last_check_state.as_deref() == Some(SESSION_OK) {
                    success_ids.push(id.clone());
                    if let Some(elig) = status.promo_eligibility {
                        promo_results.insert(id.clone(), elig);
                    }
                } else {
                    let detail = status
                        .last_check_detail
                        .or(status.detail)
                        .unwrap_or_else(|| "未能确认会话在线".into());
                    failures.push(AccountCheckFailureDto {
                        id: id.clone(),
                        detail,
                    });
                }
            }
            Err(err) => {
                done += 1;
                failures.push(AccountCheckFailureDto {
                    id: id.clone(),
                    detail: err.message,
                });
            }
        }
        on_progress(done, total, success_ids.len() as u32, failures.len() as u32);
    }

    Ok(AccountCheckResultDto {
        total,
        succeeded: success_ids.len() as u32,
        success_ids,
        promo_results,
        failures,
    })
}
