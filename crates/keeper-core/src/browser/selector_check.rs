//! ChatGPT 选择器自检（对齐 `src/selectorCheck.js`）：
//! - `page` 深度（默认只读）：校验输入、发送按钮探测并用 Ctrl/Meta+A + Backspace 完整清空测试文本，不留下对话；
//! - `conversation` 深度（`deep: true`）：真实发送 `"hello"` 验证 `stopButton`（若未观察到则标记 `inconclusive`）与 `assistantMessage` 新节点增长。

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::browser::chat::{
    eval_chat_script, normalize_input_text, send_prompt, validate_selector_config,
    RunAccountContext, SelectorsConfig, SendPromptOptions,
};
use crate::browser::health::{
    check_session_on_automation, merge_status_observation, HealthCheckResult, HealthProbeOptions,
    SESSION_OK, SESSION_OUT, SESSION_REAUTH,
};
use crate::browser::inspection::status_dto_from_account_view;
use crate::browser::launcher::AccountLaunchRequest;
use crate::browser::page_scripts::load_raw_selectors_json;
use crate::cdp::{CdpClient, WaitUntil};
use crate::error::{codes, CoreError};
use crate::events::CoreEvent;
use crate::runtime::queue::{QueueExecutionContext, QueueStage};

const PROBE_TEXT: &str = "hello";
const COMPOSER_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const COMPOSER_POLL_INTERVAL: Duration = Duration::from_millis(200);

fn is_degradable_group(name: &str) -> bool {
    matches!(name, "sendButton" | "stopButton" | "loginIndicators")
}

async fn sleep_cancellable_probe(
    duration: Duration,
    client: &CdpClient,
    cancel: &CancellationToken,
) -> Result<(), CoreError> {
    tokio::select! {
        _ = tokio::time::sleep(duration) => Ok(()),
        _ = cancel.cancelled() => Err(CoreError::new(codes::CANCELLED, "选择器自检已取消", false)),
        _ = client.wait_closed() => Err(CoreError::internal("浏览器窗口已关闭，选择器自检已终止")),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectorGroupProbe {
    pub status: String,
    pub matched: Option<String>,
    pub matched_index: Option<i32>,
    pub detail: String,
    pub total_count: Option<usize>,
    pub visible_count: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectorCheckReport {
    pub ok: bool,
    pub status: String,
    pub depth: String,
    pub summary: String,
    pub reason: Option<String>,
    pub code: Option<String>,
    pub groups: BTreeMap<String, SelectorGroupProbe>,
}

/// 纯函数：汇总各选择器组探测状态并生成清晰中文结论。
pub fn summarize_selector_report(
    depth: &str,
    groups: &BTreeMap<String, SelectorGroupProbe>,
) -> SelectorCheckReport {
    let mut failed = Vec::new();
    let mut degraded = Vec::new();
    let mut fallback = Vec::new();
    let mut inconclusive = Vec::new();

    for (name, probe) in groups {
        match probe.status.as_str() {
            "failed" if is_degradable_group(name) => degraded.push(name.as_str()),
            "failed" => failed.push(name.as_str()),
            "fallback" => fallback.push(name.as_str()),
            "inconclusive" => inconclusive.push(name.as_str()),
            _ => {}
        }
    }

    let (ok, status, summary, reason) = if !failed.is_empty() {
        let msg = format!("选择器失效：{}，请更新 selectors.json", failed.join("、"));
        (false, "failed".to_string(), msg.clone(), Some(msg))
    } else if !degraded.is_empty() || !fallback.is_empty() {
        let mut parts = Vec::new();
        if !degraded.is_empty() {
            if degraded.contains(&"sendButton") {
                parts.push(format!(
                    "可降级选择器未命中：{}（实际发送将回退为回车提交）",
                    degraded.join("、")
                ));
            } else {
                parts.push(format!("可降级选择器未命中：{}", degraded.join("、")));
            }
        }
        if !fallback.is_empty() {
            parts.push(format!("已命中回退项：{}", fallback.join("、")));
        }
        let msg = format!(
            "选择器可用但已降级：{}（建议尽快检查主选择器）",
            parts.join("；")
        );
        (true, "degraded".to_string(), msg, None)
    } else if !inconclusive.is_empty() {
        let msg = format!(
            "主要选择器正常（{} 未观察到瞬态状态，标记为未定）",
            inconclusive.join("、")
        );
        (true, "ok".to_string(), msg, None)
    } else {
        let label = if depth == "conversation" {
            "深度选择器自检通过：所有主选择器均正常"
        } else {
            "只读选择器自检通过：输入框与发送控件均正常"
        };
        (true, "ok".to_string(), label.to_string(), None)
    };

    SelectorCheckReport {
        ok,
        status,
        depth: depth.to_string(),
        summary,
        reason,
        code: (!ok).then(|| "SELECTOR_CHECK_FAILED".to_string()),
        groups: groups.clone(),
    }
}

/// 在已打开且已登录的 ChatGPT 页面上执行 `page` / `conversation` 探测器。
pub async fn probe_selectors(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    selectors: &SelectorsConfig,
    deep: bool,
    cancel: &CancellationToken,
) -> Result<SelectorCheckReport, CoreError> {
    let depth = if deep { "conversation" } else { "page" };
    let mut groups: BTreeMap<String, SelectorGroupProbe> = BTreeMap::new();

    // 1. 探测 composer：在有限可取消等待期内重查可见性，避免 SPA 异步挂载误报失效
    let composer_deadline = Instant::now() + COMPOSER_WAIT_TIMEOUT;
    let composer_res = loop {
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "选择器自检已取消", false));
        }
        let res = eval_chat_script(
            client,
            session_id,
            data_dir,
            &json!({
                "action": "focusComposer",
                "selectors": selectors.composer,
            }),
            cancel,
        )
        .await?;
        if res.get("found").and_then(Value::as_bool) == Some(true)
            || Instant::now() >= composer_deadline
        {
            break res;
        }
        sleep_cancellable_probe(COMPOSER_POLL_INTERVAL, client, cancel).await?;
    };

    let composer_found = composer_res
        .get("found")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // 1.5 探测 loginIndicators（只读可见匹配，失配或回退命中按可降级处理）
    let login_probe = eval_chat_script(
        client,
        session_id,
        data_dir,
        &json!({
            "action": "findVisible",
            "selectors": selectors.login_indicators,
            "requireEnabled": false,
            "scroll": false,
        }),
        cancel,
    )
    .await?;
    if login_probe.get("found").and_then(Value::as_bool) == Some(true) {
        let idx = login_probe
            .get("matchedIndex")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        groups.insert(
            "loginIndicators".into(),
            SelectorGroupProbe {
                status: if idx == 0 { "ok" } else { "fallback" }.into(),
                matched: login_probe
                    .get("matched")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                matched_index: Some(idx),
                detail: if idx == 0 {
                    "命中主登录状态指示选择器".into()
                } else {
                    format!("命中第 {} 个回退登录状态指示选择器", idx + 1)
                },
                total_count: None,
                visible_count: Some(1),
            },
        );
    } else {
        groups.insert(
            "loginIndicators".into(),
            SelectorGroupProbe {
                status: "failed".into(),
                matched: None,
                matched_index: None,
                detail: "未找到可见的登录状态指示元素（旧版备用判断不可用，自动对话仍会执行会话健康检查）"
                    .into(),
                total_count: Some(0),
                visible_count: Some(0),
            },
        );
    }

    if !composer_found {
        groups.insert(
            "composer".into(),
            SelectorGroupProbe {
                status: "failed".into(),
                matched: None,
                matched_index: None,
                detail: "未找到可见的输入框元素".into(),
                total_count: Some(0),
                visible_count: Some(0),
            },
        );
        return Ok(summarize_selector_report(depth, &groups));
    }

    let comp_idx = composer_res
        .get("matchedIndex")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let comp_sel = composer_res
        .get("matched")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let cx = composer_res.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let cy = composer_res.get("y").and_then(Value::as_f64).unwrap_or(0.0);

    groups.insert(
        "composer".into(),
        SelectorGroupProbe {
            status: if comp_idx == 0 { "ok" } else { "fallback" }.into(),
            matched: comp_sel,
            matched_index: Some(comp_idx),
            detail: if comp_idx == 0 {
                "命中主输入框选择器".into()
            } else {
                format!("命中第 {} 个回退输入框选择器", comp_idx + 1)
            },
            total_count: None,
            visible_count: Some(1),
        },
    );

    if !deep {
        // 只读探测：写入 "hello" 并复核写入 -> 探测 sendButton -> 完整清空并核验 found:true && text==""
        client.click_at(session_id, cx, cy, cancel).await?;
        client.select_all_and_delete(session_id, cancel).await?;
        client.insert_text(session_id, PROBE_TEXT, cancel).await?;
        tokio::time::sleep(Duration::from_millis(250)).await;

        let after_write = eval_chat_script(
            client,
            session_id,
            data_dir,
            &json!({
                "action": "readComposer",
                "selectors": selectors.composer,
            }),
            cancel,
        )
        .await?;
        let write_ok = after_write.get("found").and_then(Value::as_bool) == Some(true)
            && after_write
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| normalize_input_text(t) == PROBE_TEXT);

        let send_probe = eval_chat_script(
            client,
            session_id,
            data_dir,
            &json!({
                "action": "findVisible",
                "selectors": selectors.send_button,
                "requireEnabled": true,
            }),
            cancel,
        )
        .await?;

        // 无论 sendButton 结果如何，都必须立即清空探测文本
        client.click_at(session_id, cx, cy, cancel).await?;
        client.select_all_and_delete(session_id, cancel).await?;
        tokio::time::sleep(Duration::from_millis(120)).await;

        let after_clear = eval_chat_script(
            client,
            session_id,
            data_dir,
            &json!({
                "action": "readComposer",
                "selectors": selectors.composer,
            }),
            cancel,
        )
        .await?;
        let clear_found = after_clear.get("found").and_then(Value::as_bool) == Some(true);
        let clear_empty = after_clear
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| normalize_input_text(t).is_empty());

        if !write_ok || !clear_found || !clear_empty {
            let detail = if !write_ok {
                "只读自检向输入框写入测试文本后回读不一致或输入框不可读"
            } else if !clear_found {
                "只读自检清空后未能回读到输入框元素"
            } else {
                "只读自检写入测试文本后未能清空输入框"
            };
            groups.insert(
                "composer".into(),
                SelectorGroupProbe {
                    status: "failed".into(),
                    matched: groups.get("composer").and_then(|g| g.matched.clone()),
                    matched_index: groups.get("composer").and_then(|g| g.matched_index),
                    detail: detail.into(),
                    total_count: None,
                    visible_count: Some(if clear_found { 1 } else { 0 }),
                },
            );
        }

        if send_probe.get("found").and_then(Value::as_bool) == Some(true) {
            let idx = send_probe
                .get("matchedIndex")
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            groups.insert(
                "sendButton".into(),
                SelectorGroupProbe {
                    status: if idx == 0 { "ok" } else { "fallback" }.into(),
                    matched: send_probe
                        .get("matched")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    matched_index: Some(idx),
                    detail: if idx == 0 {
                        "命中主发送按钮选择器".into()
                    } else {
                        format!("命中第 {} 个回退发送按钮选择器", idx + 1)
                    },
                    total_count: None,
                    visible_count: Some(1),
                },
            );
        } else {
            groups.insert(
                "sendButton".into(),
                SelectorGroupProbe {
                    status: "failed".into(),
                    matched: None,
                    matched_index: None,
                    detail: "输入测试文本后未找到可见且可用的发送按钮（实际发送将回退为回车提交）"
                        .into(),
                    total_count: Some(0),
                    visible_count: Some(0),
                },
            );
        }

        groups.insert(
            "stopButton".into(),
            SelectorGroupProbe {
                status: "skipped".into(),
                matched: None,
                matched_index: None,
                detail: "只读模式跳过（需启用深度自检）".into(),
                total_count: None,
                visible_count: None,
            },
        );
        groups.insert(
            "assistantMessage".into(),
            SelectorGroupProbe {
                status: "skipped".into(),
                matched: None,
                matched_index: None,
                detail: "只读模式跳过（需启用深度自检）".into(),
                total_count: None,
                visible_count: None,
            },
        );

        return Ok(summarize_selector_report(depth, &groups));
    }

    // 深度探测（conversation）：先按各候选记录发送前可见节点基线，再真实发送 "hello"
    let before_counts = eval_chat_script(
        client,
        session_id,
        data_dir,
        &json!({
            "action": "countSelectors",
            "selectors": selectors.assistant_message,
        }),
        cancel,
    )
    .await?;
    let before_visible_counts: Vec<u64> = before_counts
        .get("visibleCounts")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| v.as_u64().unwrap_or(0)).collect())
        .unwrap_or_default();

    let send_opts = SendPromptOptions {
        timeout_ms: 90_000,
        stable_ms: 2_000,
        poll_ms: 300,
        pre_send_pause_ms: Some(150),
        ..SendPromptOptions::default()
    };

    match send_prompt(
        client, session_id, data_dir, selectors, PROBE_TEXT, &send_opts, cancel,
    )
    .await
    {
        Ok(outcome) => {
            if let Some(ref btn_sel) = outcome.used_send_button {
                let idx = selectors
                    .send_button
                    .iter()
                    .position(|s| s == btn_sel)
                    .unwrap_or(0) as i32;
                groups.insert(
                    "sendButton".into(),
                    SelectorGroupProbe {
                        status: if idx == 0 { "ok" } else { "fallback" }.into(),
                        matched: Some(btn_sel.clone()),
                        matched_index: Some(idx),
                        detail: if idx == 0 {
                            "命中主发送按钮选择器".into()
                        } else {
                            format!("命中第 {} 个回退发送按钮选择器", idx + 1)
                        },
                        total_count: None,
                        visible_count: Some(1),
                    },
                );
            } else {
                groups.insert(
                    "sendButton".into(),
                    SelectorGroupProbe {
                        status: "fallback".into(),
                        matched: None,
                        matched_index: None,
                        detail: "未命中发送按钮选择器，已通过回车提交".into(),
                        total_count: Some(0),
                        visible_count: Some(0),
                    },
                );
            }

            let stop_probe = match outcome.observed_stop_button {
                Some((sel, idx)) => SelectorGroupProbe {
                    status: if idx == 0 { "ok" } else { "fallback" }.into(),
                    matched: Some(sel),
                    matched_index: Some(idx),
                    detail: if idx == 0 {
                        "流式生成期间命中主停止按钮选择器".into()
                    } else {
                        format!("流式生成期间命中第 {} 个回退停止按钮选择器", idx + 1)
                    },
                    total_count: None,
                    visible_count: Some(1),
                },
                None => SelectorGroupProbe {
                    status: "inconclusive".into(),
                    matched: None,
                    matched_index: None,
                    detail: if outcome.observed_generating {
                        "观测到流式生成态，但未观测到可见的停止按钮选择器".into()
                    } else {
                        "回复极快完成，未捕获到瞬态停止按钮".into()
                    },
                    total_count: None,
                    visible_count: Some(0),
                },
            };
            groups.insert("stopButton".into(), stop_probe);

            let after_counts = eval_chat_script(
                client,
                session_id,
                data_dir,
                &json!({
                    "action": "countSelectors",
                    "selectors": selectors.assistant_message,
                }),
                cancel,
            )
            .await?;
            let after_vis = after_counts
                .get("visibleCount")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let after_visible_counts: Vec<u64> = after_counts
                .get("visibleCounts")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|v| v.as_u64().unwrap_or(0)).collect())
                .unwrap_or_default();

            // 按候选顺序找到第一个相对发送前基线出现新增可见回复节点的选择器，避免把本轮新回复误归给仅匹配旧回复的主选择器
            let grew_match = selectors
                .assistant_message
                .iter()
                .enumerate()
                .find_map(|(i, sel)| {
                    let before = before_visible_counts.get(i).copied().unwrap_or(0);
                    let after = after_visible_counts.get(i).copied().unwrap_or(0);
                    (after > before).then(|| (sel.clone(), i as i32))
                });

            let (asst_status, asst_matched, asst_idx, asst_detail) = match grew_match {
                Some((sel, idx)) if idx == 0 => (
                    "ok",
                    Some(sel),
                    Some(idx),
                    format!(
                        "命中主回复选择器（新增回复 {} 字符）",
                        outcome.reply.chars().count()
                    ),
                ),
                Some((sel, idx)) => (
                    "fallback",
                    Some(sel),
                    Some(idx),
                    format!(
                        "命中第 {} 个回退回复选择器（新增回复 {} 字符）",
                        idx + 1,
                        outcome.reply.chars().count()
                    ),
                ),
                None => (
                    "failed",
                    None,
                    None,
                    "发送后未观测到新增助手回复节点".into(),
                ),
            };
            groups.insert(
                "assistantMessage".into(),
                SelectorGroupProbe {
                    status: asst_status.into(),
                    matched: asst_matched,
                    matched_index: asst_idx,
                    detail: asst_detail,
                    total_count: after_counts
                        .get("totalCount")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize),
                    visible_count: Some(after_vis),
                },
            );
        }
        Err(err) => {
            groups.insert(
                "assistantMessage".into(),
                SelectorGroupProbe {
                    status: "failed".into(),
                    matched: None,
                    matched_index: None,
                    detail: err.message,
                    total_count: None,
                    visible_count: None,
                },
            );
        }
    }

    Ok(summarize_selector_report(depth, &groups))
}

/// `accounts.checkSelectors` 完整入口：获取账号锁 -> 启动受管 Chrome -> 校验登录态 -> 探测选择器 -> 回收浏览器。
pub async fn check_selectors_for_account(
    ctx: &RunAccountContext<'_>,
    account_id: &str,
    deep: bool,
    operation_id: Option<String>,
    cancel: &CancellationToken,
) -> Result<SelectorCheckReport, CoreError> {
    check_selectors_for_account_with_queue(ctx, account_id, deep, operation_id, None, cancel).await
}

/// 统一后台队列调用的选择器自检入口（`queue_ctx` 存在时复用外部已持有的账号锁并按阶段上报）。
pub async fn check_selectors_for_account_with_queue(
    ctx: &RunAccountContext<'_>,
    account_id: &str,
    deep: bool,
    operation_id: Option<String>,
    queue_ctx: Option<&QueueExecutionContext>,
    cancel: &CancellationToken,
) -> Result<SelectorCheckReport, CoreError> {
    if let Some(raw) = load_raw_selectors_json(ctx.data_dir, ctx.resource_root) {
        let config_errors = validate_selector_config(&raw);
        if !config_errors.is_empty() {
            return Err(CoreError::validation(config_errors.join("；")));
        }
    }

    let settings = {
        let repo = ctx
            .repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏"))?;
        if repo.get_account(account_id, ctx.sealing)?.is_none() {
            return Err(CoreError::not_found("账号不存在"));
        }
        repo.get_settings()?
    };

    let _lock_guard = if queue_ctx.is_some() {
        None
    } else {
        Some(ctx.locks.try_acquire(account_id)?)
    };

    let pre_acquired_slot = if let Some(qctx) = queue_ctx {
        qctx.set_stage(QueueStage::WaitingChrome, Some("等待 Chrome 槽".into()));
        let slot = qctx
            .slots
            .acquire_chrome_slot(false, cancel, Some(account_id.to_string()))
            .await?;
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "选择器自检已取消", false));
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
            AccountLaunchRequest {
                account_id,
                headless: settings.headless,
                purpose: "selector-check",
                effective_source: Some(effective_source),
                operation_id,
                override_proxy_url: None,
                proxy_bypass: Vec::new(),
            },
            cancel,
        )
        .await?;

    let handle = ctx
        .launcher
        .launch_automation_with_slot(spec, pre_acquired_slot, cancel)
        .await
        .map_err(|(err, _)| err)?;
    if let Some(qctx) = queue_ctx {
        qctx.attach_browser_run(&handle.run_id);
        qctx.set_stage(QueueStage::Running, Some("正在执行选择器自检".into()));
    }
    let selectors = SelectorsConfig::load(ctx.data_dir, ctx.resource_root);

    let report_res = async {
        handle
            .client
            .navigate_and_wait(
                &handle.primary_session_id,
                selectors.entry_url(),
                WaitUntil::DomContentLoaded,
                Duration::from_secs(45),
                cancel,
            )
            .await
            .map_err(CoreError::from)?;

        let health = check_session_on_automation(
            &handle.client,
            &handle.primary_session_id,
            ctx.data_dir,
            &HealthProbeOptions::default(),
            cancel,
        )
        .await;
        persist_selector_health_observation(ctx, account_id, &health)?;
        if health.state != SESSION_OK {
            return Err(CoreError::new(
                codes::INTERNAL,
                health
                    .detail
                    .unwrap_or_else(|| "账号未登录，无法执行选择器自检".into()),
                false,
            ));
        }

        probe_selectors(
            &handle.client,
            &handle.primary_session_id,
            ctx.data_dir,
            &selectors,
            deep,
            cancel,
        )
        .await
    }
    .await;

    if let Some(qctx) = queue_ctx {
        qctx.set_stage(QueueStage::Closing, Some("正在关闭 Chrome".into()));
    }
    let close_reason = if cancel.is_cancelled() {
        "selector-check-cancelled"
    } else {
        "selector-check-complete"
    };
    handle.close(close_reason).await;

    report_res
}

fn persist_selector_health_observation(
    ctx: &RunAccountContext<'_>,
    account_id: &str,
    health: &HealthCheckResult,
) -> Result<(), CoreError> {
    let updated_view = {
        let repo = ctx
            .repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏"))?;
        repo.in_transaction(|repo| {
            if health.state == SESSION_OK {
                repo.update_account_profile_identity(
                    account_id,
                    health.email.as_deref(),
                    health.name.as_deref(),
                )?;
            }
            let prev = repo.get_account_status(account_id)?;
            let next = merge_status_observation(
                prev.as_ref(),
                &health.state,
                health.email.as_deref(),
                health.detail.as_deref(),
                None,
                None,
            );
            let clear_token = matches!(health.state.as_str(), SESSION_OUT | SESSION_REAUTH);
            repo.save_account_status(account_id, &next)?;
            if clear_token {
                repo.clear_access_token(account_id)?;
            }
            repo.get_account(account_id, ctx.sealing)
        })?
    };

    if let Some(mut view) = updated_view {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_selector_report_distinguishes_ok_degraded_and_failed() {
        let mut ok_map = BTreeMap::new();
        ok_map.insert(
            "composer".into(),
            SelectorGroupProbe {
                status: "ok".into(),
                matched: Some("#prompt-textarea".into()),
                matched_index: Some(0),
                detail: "ok".into(),
                total_count: None,
                visible_count: Some(1),
            },
        );
        ok_map.insert(
            "stopButton".into(),
            SelectorGroupProbe {
                status: "inconclusive".into(),
                matched: None,
                matched_index: None,
                detail: "fast".into(),
                total_count: None,
                visible_count: None,
            },
        );
        let r1 = summarize_selector_report("conversation", &ok_map);
        assert!(r1.ok);
        assert_eq!(r1.status, "ok");

        ok_map.insert(
            "sendButton".into(),
            SelectorGroupProbe {
                status: "fallback".into(),
                matched: Some("button#composer-submit-button".into()),
                matched_index: Some(1),
                detail: "fallback".into(),
                total_count: None,
                visible_count: Some(1),
            },
        );
        let r2 = summarize_selector_report("page", &ok_map);
        assert!(r2.ok);
        assert_eq!(r2.status, "degraded");

        ok_map.insert(
            "assistantMessage".into(),
            SelectorGroupProbe {
                status: "failed".into(),
                matched: None,
                matched_index: None,
                detail: "missing".into(),
                total_count: Some(0),
                visible_count: Some(0),
            },
        );
        let r3 = summarize_selector_report("conversation", &ok_map);
        assert!(!r3.ok);
        assert_eq!(r3.status, "failed");

        // sendButton 属于可降级项：输入框正常、仅 sendButton 失配时应汇总为 ok=true / degraded 并提示回车回退
        let mut send_degraded_map = BTreeMap::new();
        send_degraded_map.insert(
            "composer".into(),
            SelectorGroupProbe {
                status: "ok".into(),
                matched: Some("#prompt-textarea".into()),
                matched_index: Some(0),
                detail: "ok".into(),
                total_count: None,
                visible_count: Some(1),
            },
        );
        send_degraded_map.insert(
            "sendButton".into(),
            SelectorGroupProbe {
                status: "failed".into(),
                matched: None,
                matched_index: None,
                detail: "未找到发送按钮".into(),
                total_count: Some(0),
                visible_count: Some(0),
            },
        );
        let r4 = summarize_selector_report("page", &send_degraded_map);
        assert!(r4.ok);
        assert_eq!(r4.status, "degraded");
        assert!(r4.code.is_none());
        assert!(r4.summary.contains("回车"));
    }
}
