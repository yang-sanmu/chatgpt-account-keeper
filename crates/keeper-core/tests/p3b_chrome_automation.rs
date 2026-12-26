//! P3b 真实受控 Chrome 本地集成验收测试：
//! 1. 双源 OOPIF iCloud 全流程（`127.0.0.1:<portA>` 嵌入 `localhost:<portB>/applications/hidemyemail/` 跨站 OOPIF）：
//!    同步绑定账号指纹 → 固定标签/备注创建 → 丢回包仅查列表核对零重发 → `-41015` 冷却与手动 0 成功保原冷却 → 批量“停用→永久删除”；
//! 2. ChatGPT DOM 真实 Chrome 测试：
//!    `page` 只读选择器自检（不发送、清空输入）→ `conversation` 深度自检 → 延迟回显多行对话仅单次提交 → `autoRelogin` 跨源跳转可靠取消。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use keeper_core::browser::{
    auto_relogin_on_session, auto_relogin_on_session_with_hook, extract_next_question,
    find_chrome_executable, probe_selectors, send_prompt, AutoReloginConfig, BrowserEngine,
    BrowserLauncher, BrowserRunRegistry, IcloudAccountWorker, IcloudAccountWorkerOptions,
    IcloudEndpointConfig, LaunchProxyOptions, LaunchSpec, SelectorsConfig, SendPromptOptions,
    ICLOUD_PROFILE_REL, ICLOUD_RESOURCE_ID,
};
use keeper_core::cdp::{CdpClient, HeadlessIdentityCache, WaitUntil};
use keeper_core::mail::SharedInboxRegistry;
use keeper_core::network::ProxyManager;
use keeper_core::storage::repository::{AccountCredentials, KeeperRepository};
use keeper_core::storage::sealing::{MasterKey, SealingBox};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct MockHmeRow {
    anonymous_id: String,
    hme: String,
    label: String,
    note: String,
    is_active: bool,
    create_ts: i64,
}

struct IcloudFixture {
    port_a: u16,
    port_b: u16,
    next_candidate_seq: usize,
    rows: Vec<MockHmeRow>,
    reserve_posts: usize,
    last_reserve_body: Option<Value>,
    deactivate_posts: Vec<String>,
    delete_posts: Vec<String>,
    drop_next_reserve: bool,
    hide_once_in_list: Option<String>,
    return_41015_next: bool,
    /// 在收到 reserve POST 瞬间检查数据库中是否已落盘 pendingCreate
    repo_for_intent_check: Arc<Mutex<KeeperRepository>>,
    saw_durable_intent_before_reserve: bool,
}

async fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_length]).to_string();
    Some((method, path, body))
}

async fn write_http(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &str,
) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
}

async fn spawn_icloud_dual_servers(state: Arc<Mutex<IcloudFixture>>) -> (u16, u16) {
    let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_a = listener_a.local_addr().unwrap().port();
    let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_b = listener_b.local_addr().unwrap().port();
    {
        let mut st = state.lock().unwrap();
        st.port_a = port_a;
        st.port_b = port_b;
    }

    let st_a = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener_a.accept().await else {
                break;
            };
            let st = Arc::clone(&st_a);
            tokio::spawn(async move {
                let Some((method, path, _)) = read_http_request(&mut stream).await else {
                    return;
                };
                if method == "OPTIONS" {
                    write_http(
                        &mut stream,
                        "204 No Content",
                        "text/plain",
                        "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\n",
                        "",
                    )
                    .await;
                    return;
                }
                let (port_a, port_b) = {
                    let g = st.lock().unwrap();
                    (g.port_a, g.port_b)
                };
                let api_origin = format!("http://localhost:{port_b}");
                let base_path = path.split('?').next().unwrap_or(&path);
                match base_path {
                    "/icloudplus/" => {
                        let html = format!(
                            r#"<!doctype html><meta charset="utf-8"><body><iframe id="settings" src="http://127.0.0.1:{port_a}/applications/settings/index.html" style="width:1200px;height:800px;border:0"></iframe></body>"#
                        );
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", &html)
                            .await;
                    }
                    "/applications/settings/index.html" => {
                        let html = format!(
                            r#"<!doctype html><meta charset="utf-8"><body>
<div id="root"></div>
<script>
const api = {api_json};
(async () => {{
  await fetch(api + '/v2/hme/list?dsid=98765');
  document.getElementById('root').innerHTML = `
    <article aria-label="隐藏邮件地址" style="position:relative;width:300px;height:120px">
      <h2>隐藏邮件地址</h2>
      <button id="manage" aria-haspopup="dialog" aria-label="Show more options" style="position:absolute;inset:0;width:100%;height:100%;background:transparent;border:0"></button>
    </article>`;
  document.getElementById('manage').onclick = () => {{
    document.getElementById('root').innerHTML =
      '<iframe id="hme-oopif" title="隐藏邮件地址" src="' + api + '/applications/hidemyemail/current/zh-CN/index.html" style="width:1100px;height:750px;border:0"></iframe>';
  }};
}})();
</script></body>"#,
                            api_json = serde_json::to_string(&api_origin).unwrap()
                        );
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", &html)
                            .await;
                    }
                    _ => {
                        write_http(&mut stream, "404 Not Found", "text/plain", "", "not found")
                            .await;
                    }
                }
            });
        }
    });

    let st_b = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener_b.accept().await else {
                break;
            };
            let st = Arc::clone(&st_b);
            tokio::spawn(async move {
                let Some((method, path, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let cors = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\n";
                if method == "OPTIONS" {
                    write_http(&mut stream, "204 No Content", "text/plain", cors, "").await;
                    return;
                }
                let base_path = path.split('?').next().unwrap_or(&path);
                if base_path.starts_with("/applications/hidemyemail/") {
                    let cand = {
                        let mut g = st.lock().unwrap();
                        g.next_candidate_seq += 1;
                        format!("oopif-cand-{}@icloud.com", g.next_candidate_seq)
                    };
                    let html = build_hme_oopif_html(&cand);
                    write_http(
                        &mut stream,
                        "200 OK",
                        "text/html; charset=utf-8",
                        cors,
                        &html,
                    )
                    .await;
                    return;
                }

                if base_path == "/v2/hme/list" {
                    let payload = {
                        let mut g = st.lock().unwrap();
                        let hidden = g.hide_once_in_list.take();
                        let items: Vec<Value> = g
                            .rows
                            .iter()
                            .filter(|r| hidden.as_deref() != Some(r.hme.as_str()))
                            .map(|r| {
                                json!({
                                    "anonymousId": r.anonymous_id,
                                    "hme": r.hme,
                                    "label": r.label,
                                    "note": r.note,
                                    "isActive": r.is_active,
                                    "createTimestamp": r.create_ts
                                })
                            })
                            .collect();
                        json!({
                            "success": true,
                            "result": {
                                "forwardToEmails": ["owner@example.com"],
                                "hmeEmails": items
                            }
                        })
                    };
                    write_http(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        cors,
                        &payload.to_string(),
                    )
                    .await;
                    return;
                }

                if base_path == "/v2/hme/reserve" && method == "POST" {
                    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let action = {
                        let mut g = st.lock().unwrap();
                        g.reserve_posts += 1;
                        g.last_reserve_body = Some(parsed.clone());

                        // 在 reserve 到达服务端时检查 SQLite icloud_accounts 是否已落盘 durable intent！
                        let stored_raw = g
                            .repo_for_intent_check
                            .lock()
                            .unwrap()
                            .get_icloud_account(ICLOUD_RESOURCE_ID)
                            .ok()
                            .flatten()
                            .map(|row| row.data_json);
                        if let Some(raw) = stored_raw {
                            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                                if v.pointer("/pendingCreate/email").and_then(Value::as_str)
                                    == parsed.get("hme").and_then(Value::as_str)
                                {
                                    g.saw_durable_intent_before_reserve = true;
                                }
                            }
                        }

                        if g.return_41015_next {
                            g.return_41015_next = false;
                            "41015"
                        } else {
                            let hme = parsed
                                .get("hme")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown@icloud.com")
                                .to_string();
                            let label = parsed
                                .get("label")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let note = parsed
                                .get("note")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let seq = g.reserve_posts;
                            let id = format!("created-{seq}");
                            g.rows.push(MockHmeRow {
                                anonymous_id: id,
                                hme,
                                label,
                                note,
                                is_active: true,
                                create_ts: 1_792_660_000_000 + (seq as i64) * 1_000,
                            });
                            if g.drop_next_reserve {
                                g.drop_next_reserve = false;
                                "drop"
                            } else {
                                "ok"
                            }
                        }
                    };
                    match action {
                        "drop" => {
                            // 服务端已提交，立即断开连接模拟丢回包
                            drop(stream);
                            return;
                        }
                        "41015" => {
                            let resp = json!({
                                "success": false,
                                "error": {
                                    "errorCode": "-41015",
                                    "errorMessage": "You have reached the limit of addresses you can create right now.",
                                    "retryAfter": 3600
                                }
                            });
                            write_http(
                                &mut stream,
                                "200 OK",
                                "application/json",
                                cors,
                                &resp.to_string(),
                            )
                            .await;
                            return;
                        }
                        _ => {
                            write_http(
                                &mut stream,
                                "200 OK",
                                "application/json",
                                cors,
                                r#"{"success":true}"#,
                            )
                            .await;
                            return;
                        }
                    }
                }

                if base_path == "/v2/hme/deactivate" && method == "POST" {
                    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let id = parsed
                        .get("anonymousId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    {
                        let mut g = st.lock().unwrap();
                        g.deactivate_posts.push(id.clone());
                        if let Some(row) = g.rows.iter_mut().find(|r| r.anonymous_id == id) {
                            row.is_active = false;
                        }
                    }
                    write_http(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        cors,
                        r#"{"success":true}"#,
                    )
                    .await;
                    return;
                }

                if base_path == "/v2/hme/delete" && method == "POST" {
                    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let id = parsed
                        .get("anonymousId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    {
                        let mut g = st.lock().unwrap();
                        g.delete_posts.push(id.clone());
                        g.rows.retain(|r| r.anonymous_id != id);
                    }
                    write_http(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        cors,
                        r#"{"success":true}"#,
                    )
                    .await;
                    return;
                }

                write_http(
                    &mut stream,
                    "404 Not Found",
                    "text/plain",
                    cors,
                    "not found",
                )
                .await;
            });
        }
    });

    (port_a, port_b)
}

fn build_hme_oopif_html(candidate: &str) -> String {
    format!(
        r#"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"></head><body>
<main id="app"></main>
<div id="modal-host"></div>
<script>
const CANDIDATE = {cand_json};
let items = [];

async function loadList() {{
  const res = await fetch('/v2/hme/list?dsid=98765');
  const data = await res.json();
  items = data.result.hmeEmails || [];
  renderHome();
}}

function renderHome() {{
  const active = items.filter(x => x.isActive);
  const inactive = items.filter(x => !x.isActive);
  const app = document.getElementById('app');
  app.innerHTML = `
    <h1>隐藏邮件地址</h1>
    <button id="add-btn">添加</button>
    <section class="HomePage-activeEmailList">
      ${{active.map(r => `<button class="hme-row" data-id="${{r.anonymousId}}"><span class="label">${{r.label}}</span><span class="searchable-card-subtitle">${{r.hme}}</span></button>`).join('')}}
    </section>
    <section class="HomePage-inactiveEmailList">
      ${{inactive.map(r => `<button class="hme-row" data-id="${{r.anonymousId}}"><span class="label">${{r.label}}</span><span class="searchable-card-subtitle">${{r.hme}}</span></button>`).join('')}}
    </section>
  `;
  document.getElementById('add-btn').onclick = renderAdd;
  app.querySelectorAll('.hme-row').forEach(btn => {{
    btn.onclick = () => {{
      const row = items.find(x => x.anonymousId === btn.dataset.id);
      if (row) renderDetail(row);
    }};
  }});
}}

function renderAdd() {{
  const app = document.getElementById('app');
  app.innerHTML = `
    <div class="AddEmailPage" style="height:240px;overflow-y:auto;border:1px solid #ccc;">
      <p class="GeneratedEmail-hme" id="gen-email"></p>
      <input id="label-input" aria-label="为电子邮件地址设置标签（例如“购物”）" placeholder="为电子邮件地址设置标签" style="display:block;width:240px;height:32px;" />
      <div style="height:280px;"></div>
      <textarea id="note-input" style="display:block;width:240px;height:48px;"></textarea>
      <div style="height:120px;"></div>
      <button id="submit-btn" disabled>创建电子邮件地址</button>
    </div>`;
  setTimeout(() => {{
    const g = document.getElementById('gen-email');
    if (g) g.textContent = CANDIDATE;
  }}, 200);
  const lbl = document.getElementById('label-input');
  const note = document.getElementById('note-input');
  const submit = document.getElementById('submit-btn');
  lbl.oninput = () => {{ submit.disabled = !lbl.value.trim(); }};
  submit.onclick = async () => {{
    try {{
      const res = await fetch('/v2/hme/reserve?dsid=98765', {{
        method: 'POST',
        headers: {{ 'content-type': 'application/json' }},
        body: JSON.stringify({{ hme: CANDIDATE, label: lbl.value, note: note.value }})
      }});
      const json = await res.json();
      if (json.success) {{
        app.innerHTML = '<p>已创建电子邮件地址</p>';
      }} else {{
        app.innerHTML = '<p>请稍后再试</p>';
      }}
    }} catch (e) {{
      app.innerHTML = '<p>网络中断</p>';
    }}
  }};
}}

function renderDetail(row) {{
  const app = document.getElementById('app');
  const actionBtn = row.isActive
    ? '<button id="act-btn">停用电子邮件地址</button>'
    : '<button id="act-btn">删除地址</button>';
  app.innerHTML = `
    <div class="EmailDetail-hmeField">
      <span class="LabeledField-value">${{row.hme}}</span>
    </div>
    ${{actionBtn}}
  `;
  document.getElementById('act-btn').onclick = () => {{
    const host = document.getElementById('modal-host');
    const prompt = row.isActive ? '是否要停用此电子邮件地址？' : '是否要删除此电子邮件地址？';
    const confirmLabel = row.isActive ? '停用' : '删除';
    host.innerHTML = `
      <div role="dialog">
        <div id="alert-panel">
          <h2>${{prompt}}</h2>
          <button id="cancel-modal">取消</button>
          <button id="confirm-modal">${{confirmLabel}}</button>
        </div>
      </div>`;
    document.getElementById('confirm-modal').onclick = async () => {{
      const ep = row.isActive ? '/v2/hme/deactivate?dsid=98765' : '/v2/hme/delete?dsid=98765';
      const res = await fetch(ep, {{
        method: 'POST',
        headers: {{ 'content-type': 'application/json' }},
        body: JSON.stringify({{ anonymousId: row.anonymousId }})
      }});
      const json = await res.json();
      if (json.success) {{
        host.innerHTML = '';
        await loadList();
      }}
    }};
  }};
}}

loadList();
</script></body></html>"#,
        cand_json = serde_json::to_string(candidate).unwrap()
    )
}

#[tokio::test]
async fn real_chrome_dual_origin_oopif_icloud_full_lifecycle_reconcile_cooldown_and_delete() {
    if find_chrome_executable().is_err() {
        eprintln!("跳过测试：未检测到本机 Google Chrome");
        return;
    }

    let root = std::env::temp_dir().join(format!("keeper-p3b-icloud-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let repo = Arc::new(Mutex::new(
        KeeperRepository::open_in_memory(Some("p3b-test")).unwrap(),
    ));
    let (events_tx, _) = broadcast::channel(128);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        root.clone(),
        root.clone(),
        root.clone(),
    ));
    let sealing = SealingBox::from_master_key(&MasterKey::generate());
    let launcher = Arc::new(BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::new(HeadlessIdentityCache::default()),
        Arc::clone(&repo),
        sealing,
        proxies,
        root.clone(),
    ));

    let fixture = Arc::new(Mutex::new(IcloudFixture {
        port_a: 0,
        port_b: 0,
        next_candidate_seq: 0,
        rows: vec![
            MockHmeRow {
                anonymous_id: "active-1".into(),
                hme: "active-1@icloud.com".into(),
                label: "G".into(),
                note: "原有活跃".into(),
                is_active: true,
                create_ts: 1_792_600_000_000,
            },
            MockHmeRow {
                anonymous_id: "inactive-1".into(),
                hme: "inactive-1@icloud.com".into(),
                label: "G".into(),
                note: "原有停用".into(),
                is_active: false,
                create_ts: 1_792_590_000_000,
            },
        ],
        reserve_posts: 0,
        last_reserve_body: None,
        deactivate_posts: Vec::new(),
        delete_posts: Vec::new(),
        drop_next_reserve: false,
        hide_once_in_list: None,
        return_41015_next: false,
        repo_for_intent_check: Arc::clone(&repo),
        saw_durable_intent_before_reserve: false,
    }));

    let (port_a, _port_b) = spawn_icloud_dual_servers(Arc::clone(&fixture)).await;
    let endpoints = IcloudEndpointConfig {
        home_url: format!("http://127.0.0.1:{port_a}/icloudplus/"),
        allow_loopback_hme: true,
        profile_dir_override: Some(root.join("icloud-profile")),
    };

    let mgr = IcloudAccountWorker::new(IcloudAccountWorkerOptions {
        account_id: ICLOUD_RESOURCE_ID.into(),
        display_name: "默认 iCloud".into(),
        sort_order: 0,
        profile_rel: ICLOUD_PROFILE_REL.into(),
        created_at: 0,
        initial_data: None,
        repo: Arc::clone(&repo),
        browser_runs: Arc::clone(&runs),
        launcher: Arc::clone(&launcher),
        events_tx,
        data_dir: root.clone(),
        endpoints,
        global_config: None,
        background_semaphore: None,
        on_changed: None,
        clock: None,
        browser_factory: None,
    });

    // 1. 首次同步：验证跨源列表拦截、SHA-256 绑定与本地未知标记
    mgr.sync(None).await.expect("首次 iCloud 同步失败");
    let st = mgr.state();
    assert!(st.bound);
    assert_eq!(st.emails.len(), 2);
    assert!(st.emails.iter().all(|e| e.usage == "unknown"));

    // 2. 正常创建：验证提交前落盘 durable intent 与固定标签/备注
    mgr.save_config(&json!({
        "enabled": true,
        "mode": "until_limit",
        "batchSize": 5,
        "intervalMinutes": 60,
        "label": "固定标签",
        "note": "固定云端备注",
        "networkMode": "direct"
    }))
    .unwrap();
    let created_res = mgr.create(None).await.expect("正常创建失败");
    let created_email = created_res["email"].as_str().unwrap().to_string();
    {
        let g = fixture.lock().unwrap();
        assert_eq!(g.reserve_posts, 1);
        assert!(
            g.saw_durable_intent_before_reserve,
            "reserve POST 到达服务端前必须已将 pendingCreate 落盘至 SQLite"
        );
        assert_eq!(
            g.last_reserve_body.as_ref().unwrap(),
            &json!({
                "hme": created_email,
                "label": "固定标签",
                "note": "固定云端备注"
            })
        );
    }
    assert_eq!(
        mgr.state()
            .emails
            .iter()
            .find(|e| e.email == created_email)
            .unwrap()
            .usage,
        "unused"
    );

    // 3. 硬验收线：丢回包 + 首次列表延迟未见候选 -> 仅列表核对重试收敛 -> 零重发（reserve_posts 仅 +1）
    {
        let mut g = fixture.lock().unwrap();
        g.drop_next_reserve = true;
        // 下一次生成的候选名将是 oopif-cand-(next_candidate_seq+1)
        let expected_cand = format!("oopif-cand-{}@icloud.com", g.next_candidate_seq + 1);
        g.hide_once_in_list = Some(expected_cand);
    }
    mgr.create(None)
        .await
        .expect("丢回包应通过仅列表同步核对自动收敛");
    assert_eq!(
        fixture.lock().unwrap().reserve_posts,
        2,
        "丢回包场景下绝不允许重发 reserve 请求"
    );
    assert_eq!(mgr.state().pending_email, None);
    assert_eq!(mgr.state().emails.len(), 4);

    // 4. 硬验收线：-41015 冷却 + 冷却期间手动 runNow 0 成功保留原冷却
    fixture.lock().unwrap().return_41015_next = true;
    let rate_err = mgr
        .create(None)
        .await
        .expect_err("-41015 应触发 rate_limit 冷却");
    assert!(
        rate_err.message.contains("冷却")
            || rate_err.message.contains("频繁")
            || rate_err.message.contains("限制"),
        "unexpected rate_limit message: {}",
        rate_err.message
    );
    assert_eq!(mgr.state().status, "cooldown");
    assert!(mgr.state().cooldown_until.is_some());
    let posts_after_first_41015 = fixture.lock().unwrap().reserve_posts;
    let saved_cooldown = mgr.state().cooldown_until.clone();
    let saved_next_run = mgr.state().next_run_at.clone();

    fixture.lock().unwrap().return_41015_next = true;
    let manual_retry = mgr.run_now(None).await.expect("手动重试应触达服务端");
    assert_eq!(manual_retry["limited"], true);
    assert_eq!(manual_retry["count"], 0);
    assert_eq!(
        fixture.lock().unwrap().reserve_posts,
        posts_after_first_41015 + 1
    );
    assert_eq!(mgr.state().status, "cooldown");
    assert_eq!(mgr.state().cooldown_until, saved_cooldown);
    assert_eq!(mgr.state().next_run_at, saved_next_run);

    // 5. 硬验收线：批量删除（active 先停用再永删 + inactive 直接永删 + absent 跳过）
    let del_res = mgr
        .delete(
            &[
                "active-1@icloud.com".into(),
                "inactive-1@icloud.com".into(),
                "absent@icloud.com".into(),
            ],
            None,
            None,
        )
        .await
        .expect("批量删除应成功");
    assert_eq!(del_res["ok"], true);
    assert_eq!(del_res["count"], 2);
    assert_eq!(del_res["skipped"], 1);
    {
        let g = fixture.lock().unwrap();
        assert_eq!(g.deactivate_posts, vec!["active-1".to_string()]);
        assert_eq!(
            g.delete_posts,
            vec!["active-1".to_string(), "inactive-1".to_string()]
        );
    }

    mgr.shutdown().await;
    runs.close_all("test-done").await;
    assert!(runs.list().active.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

struct ChatReloginFixture {
    port_b: u16,
    chat_submissions: usize,
    last_chat_prompt: Option<String>,
    reached_cross_origin_step2: Arc<AtomicBool>,
}

async fn spawn_chat_and_relogin_servers(state: Arc<Mutex<ChatReloginFixture>>) -> (u16, u16) {
    let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_a = listener_a.local_addr().unwrap().port();
    let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_b = listener_b.local_addr().unwrap().port();
    state.lock().unwrap().port_b = port_b;

    let st_a = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener_a.accept().await else {
                break;
            };
            let st = Arc::clone(&st_a);
            tokio::spawn(async move {
                let Some((method, path, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let base_path = path.split('?').next().unwrap_or(&path);
                let port_b = st.lock().unwrap().port_b;
                match base_path {
                    "/chat" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body>
<div id="turns"></div>
<textarea id="prompt-textarea" style="width:400px;height:80px"></textarea>
<button data-testid="send-button" id="send-btn" disabled>Send</button>
<button data-testid="stop-button" id="stop-btn" style="display:none">Stop</button>
<script>
const ta = document.getElementById('prompt-textarea');
const sendBtn = document.getElementById('send-btn');
const stopBtn = document.getElementById('stop-btn');
const turns = document.getElementById('turns');
let turnSeq = 0;
function syncBtn() { sendBtn.disabled = !ta.value.trim(); }
ta.addEventListener('input', syncBtn);
sendBtn.onclick = async () => {
  const prompt = ta.value;
  if (!prompt.trim()) return;
  ta.value = '';
  syncBtn();
  const id = ++turnSeq;
  await fetch('/api/submit', { method: 'POST', body: JSON.stringify({ prompt }) });
  // 延迟回显：600ms 后才渲染用户气泡并进入生成态
  setTimeout(() => {
    const u = document.createElement('article');
    u.setAttribute('data-testid', 'conversation-turn-u-' + id);
    u.innerHTML = `<div data-message-author-role="user" data-message-id="u-${id}"></div>`;
    u.querySelector('[data-message-author-role="user"]').textContent = prompt;
    turns.appendChild(u);

    stopBtn.style.display = 'inline-block';
    const a = document.createElement('article');
    a.setAttribute('data-testid', 'conversation-turn-a-' + id);
    a.style.display = 'contents';
    a.innerHTML = `<div data-message-author-role="assistant" data-message-id="a-${id}" data-is-streaming="true" style="display:contents"><div class="markdown">生成中...</div></div>`;
    turns.appendChild(a);

    setTimeout(() => {
      const role = a.querySelector('[data-message-author-role="assistant"]');
      role.setAttribute('data-is-streaming', 'false');
      role.querySelector('.markdown').textContent = '收到回答 #' + id + '\n【下一问：**展开讲讲单进程架构？**】';
      stopBtn.style.display = 'none';
    }, 500);
  }, 600);
};
</script></body>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    "/api/submit" if method == "POST" => {
                        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        {
                            let mut g = st.lock().unwrap();
                            g.chat_submissions += 1;
                            g.last_chat_prompt = parsed
                                .get("prompt")
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                        }
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    "/auth/login" => {
                        let html = format!(
                            r#"<!doctype html><meta charset="utf-8"><body>
<input type="email" name="email" autocomplete="username" />
<button type="submit">Continue</button>
<script>
document.querySelector('button').onclick = () => {{
  window.location.href = 'http://localhost:{port_b}/u/login/password';
}};
</script></body>"#
                        );
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", &html)
                            .await;
                    }
                    _ => {
                        write_http(&mut stream, "404 Not Found", "text/plain", "", "not found")
                            .await;
                    }
                }
            });
        }
    });

    let st_b = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener_b.accept().await else {
                break;
            };
            let st = Arc::clone(&st_b);
            tokio::spawn(async move {
                let Some((_, path, _)) = read_http_request(&mut stream).await else {
                    return;
                };
                if path.starts_with("/u/login/password") {
                    st.lock()
                        .unwrap()
                        .reached_cross_origin_step2
                        .store(true, Ordering::SeqCst);
                    // 模拟慢速跨站加载，测试取消令牌在跨页跳转期间能否可靠秒停
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    write_http(
                        &mut stream,
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        "<!doctype html><body><input type='password' name='password' /></body>",
                    )
                    .await;
                    return;
                }
                write_http(&mut stream, "404 Not Found", "text/plain", "", "not found").await;
            });
        }
    });

    (port_a, port_b)
}

#[tokio::test]
async fn real_chrome_chatgpt_chat_single_submit_selector_check_and_relogin_cancel() {
    if find_chrome_executable().is_err() {
        eprintln!("跳过测试：未检测到本机 Google Chrome");
        return;
    }

    let root = std::env::temp_dir().join(format!("keeper-p3b-chat-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let repo = Arc::new(Mutex::new(
        KeeperRepository::open_in_memory(Some("p3b-test")).unwrap(),
    ));
    let (events_tx, _) = broadcast::channel(64);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx));
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        root.clone(),
        root.clone(),
        root.clone(),
    ));
    let sealing = SealingBox::from_master_key(&MasterKey::generate());
    let launcher = Arc::new(BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::new(HeadlessIdentityCache::default()),
        Arc::clone(&repo),
        sealing,
        proxies,
        root.clone(),
    ));

    let reached_step2 = Arc::new(AtomicBool::new(false));
    let fixture = Arc::new(Mutex::new(ChatReloginFixture {
        port_b: 0,
        chat_submissions: 0,
        last_chat_prompt: None,
        reached_cross_origin_step2: Arc::clone(&reached_step2),
    }));
    let (port_a, _port_b) = spawn_chat_and_relogin_servers(Arc::clone(&fixture)).await;

    let cancel = CancellationToken::new();
    let spec = LaunchSpec {
        account_id: "test-chat-acc".into(),
        operation_id: None,
        purpose: "manual-run".into(),
        effective_source: Some("manual".into()),
        user_data_dir: root.join("profile"),
        headless: true,
        engine: BrowserEngine::Chrome,
        environment_mode: "inherit".into(),
        locale: Some("zh-CN".into()),
        timezone_id: None,
        proxy: LaunchProxyOptions {
            server: None,
            bypass: Vec::new(),
            no_proxy_server: true,
        },
        environment_snapshot: None,
        enable_network: false,
    };
    let handle = launcher.launch_automation(spec, &cancel).await.unwrap();
    let chat_url = format!("http://127.0.0.1:{port_a}/chat");
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &chat_url,
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();

    let selectors = SelectorsConfig {
        url: chat_url.clone(),
        ..SelectorsConfig::default()
    };

    // 1. page 只读选择器自检：不得发送消息，且测试文本完整清空
    let page_report = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        false,
        &cancel,
    )
    .await
    .unwrap();
    assert!(page_report.ok, "page 自检应通过：{page_report:?}");
    assert_eq!(fixture.lock().unwrap().chat_submissions, 0);

    // 2. conversation 深度选择器自检：发送 1 次并识别 stopButton + assistantMessage
    let deep_report = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        true,
        &cancel,
    )
    .await
    .unwrap();
    assert!(deep_report.ok, "conversation 自检应通过：{deep_report:?}");
    assert_eq!(fixture.lock().unwrap().chat_submissions, 1);

    // 3. 延迟回显 + 多行提示词 + display:contents 回复 -> 严格单次提交
    let multiline = "第一行问题\n第二行细节";
    let outcome = send_prompt(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        multiline,
        &SendPromptOptions {
            timeout_ms: 20_000,
            stable_ms: 800,
            poll_ms: 150,
            pre_send_pause_ms: Some(100),
            ..SendPromptOptions::default()
        },
        &cancel,
    )
    .await
    .expect("延迟回显单次提交应成功");
    assert_eq!(
        fixture.lock().unwrap().chat_submissions,
        2,
        "延迟回显期间绝不能重复提交"
    );
    assert_eq!(
        fixture.lock().unwrap().last_chat_prompt.as_deref(),
        Some(multiline)
    );
    assert!(outcome.observed_generating);
    assert_eq!(
        extract_next_question(&outcome.reply).as_deref(),
        Some("展开讲讲单进程架构？")
    );

    // 4. autoRelogin 跨源跳转期间取消令牌可靠中断
    let relogin_cancel = CancellationToken::new();
    let cancel_trigger = relogin_cancel.clone();
    let step2_watch = Arc::clone(&reached_step2);
    let cancel_task = tokio::spawn(async move {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if step2_watch.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(150)).await;
                cancel_trigger.cancel();
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        cancel_trigger.cancel();
    });

    let cancel_started = Instant::now();
    let inbox = SharedInboxRegistry::new();
    let relogin_res = auto_relogin_on_session(
        &handle.client,
        &handle.primary_session_id,
        &root,
        Some("user@example.com"),
        &AccountCredentials {
            password: Some("secret-pass".into()),
            totp_secret: None,
        },
        None,
        &inbox,
        &AutoReloginConfig {
            home_url: format!("http://127.0.0.1:{port_a}/chat"),
            login_url: format!("http://127.0.0.1:{port_a}/auth/login"),
            timeout: Duration::from_secs(30),
            force: true,
            skip_initial_check: true,
        },
        &relogin_cancel,
    )
    .await;
    let _ = cancel_task.await;
    assert!(
        reached_step2.load(Ordering::SeqCst),
        "应已进入跨源第二页跳转"
    );
    assert!(
        relogin_res.cancelled,
        "取消后 autoRelogin 必须明确返回 cancelled"
    );
    assert!(
        cancel_started.elapsed() < Duration::from_secs(12),
        "取消后必须迅速收口，不能死等慢响应"
    );

    handle.close("test-done").await;
    runs.close_all("test-done").await;
    assert!(runs.list().active.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn real_chrome_same_origin_icloud_hme_and_502_intent_retention() {
    if find_chrome_executable().is_err() {
        return;
    }

    let root = std::env::temp_dir().join(format!("p3b-icloud-so-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let repo = Arc::new(Mutex::new(
        KeeperRepository::open_in_memory(Some("p3b-same-origin")).unwrap(),
    ));
    let sealing = SealingBox::from_master_key(&MasterKey::generate());
    let (events_tx, _) = broadcast::channel(128);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        root.clone(),
        root.clone(),
        root.clone(),
    ));
    let launcher = Arc::new(BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::new(HeadlessIdentityCache::default()),
        Arc::clone(&repo),
        sealing,
        proxies,
        root.clone(),
    ));

    struct SameOriginState {
        next_seq: usize,
        rows: Vec<MockHmeRow>,
        reserve_posts: usize,
        return_502_next: bool,
        hide_email_remaining_lists: Option<(String, usize)>,
    }

    let st = Arc::new(Mutex::new(SameOriginState {
        next_seq: 0,
        rows: vec![MockHmeRow {
            anonymous_id: "so-existing".into(),
            hme: "so-existing@icloud.com".into(),
            label: "旧".into(),
            note: String::new(),
            is_active: true,
            create_ts: 1_792_600_000_000,
        }],
        reserve_posts: 0,
        return_502_next: false,
        hide_email_remaining_lists: None,
    }));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let st_bg = Arc::clone(&st);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let st_req = Arc::clone(&st_bg);
            tokio::spawn(async move {
                let Some((method, path, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let base = path.split('?').next().unwrap_or(&path);
                match base {
                    "/icloudplus/" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body><iframe id="settings" src="/applications/settings/index.html" style="width:1200px;height:800px;border:0"></iframe></body>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    "/applications/settings/index.html" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body>
<div id="root"></div>
<script>
(async () => {
  await fetch('/v2/hme/list?dsid=98765');
  document.getElementById('root').innerHTML = `
    <article aria-label="隐藏邮件地址" style="position:relative;width:300px;height:120px">
      <h2>隐藏邮件地址</h2>
      <button id="manage" aria-haspopup="dialog" aria-label="Show more options" style="position:absolute;inset:0;width:100%;height:100%;background:transparent;border:0"></button>
    </article>`;
  document.getElementById('manage').onclick = () => {
    document.getElementById('root').innerHTML =
      '<iframe id="hme-same-origin" title="隐藏邮件地址" src="/applications/hidemyemail/current/zh-CN/index.html" style="width:1100px;height:750px;border:0"></iframe>';
  };
})();
</script></body>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    p if p.starts_with("/applications/hidemyemail/") => {
                        let cand = {
                            let mut g = st_req.lock().unwrap();
                            g.next_seq += 1;
                            format!("same-origin-{}@icloud.com", g.next_seq)
                        };
                        let html = build_hme_oopif_html(&cand);
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", &html)
                            .await;
                    }
                    "/v2/hme/list" => {
                        let payload = {
                            let mut g = st_req.lock().unwrap();
                            let hidden = match g.hide_email_remaining_lists.take() {
                                Some((email, rem)) if rem > 1 => {
                                    g.hide_email_remaining_lists = Some((email.clone(), rem - 1));
                                    Some(email)
                                }
                                Some((email, _)) => Some(email),
                                None => None,
                            };
                            let items: Vec<Value> = g
                                .rows
                                .iter()
                                .filter(|r| hidden.as_deref() != Some(r.hme.as_str()))
                                .map(|r| {
                                    json!({
                                        "anonymousId": r.anonymous_id,
                                        "hme": r.hme,
                                        "label": r.label,
                                        "note": r.note,
                                        "isActive": r.is_active,
                                        "createTimestamp": r.create_ts
                                    })
                                })
                                .collect();
                            json!({
                                "success": true,
                                "result": { "forwardToEmails": ["owner@example.com"], "hmeEmails": items }
                            })
                        };
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            &payload.to_string(),
                        )
                        .await;
                    }
                    "/v2/hme/reserve" if method == "POST" => {
                        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let is_502 = {
                            let mut g = st_req.lock().unwrap();
                            g.reserve_posts += 1;
                            let seq = g.reserve_posts;
                            let hme = parsed
                                .get("hme")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let label = parsed
                                .get("label")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let note = parsed
                                .get("note")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            g.rows.push(MockHmeRow {
                                anonymous_id: format!("so-created-{seq}"),
                                hme,
                                label,
                                note,
                                is_active: true,
                                create_ts: 1_792_660_000_000 + (seq as i64) * 1_000,
                            });
                            let flag = g.return_502_next;
                            g.return_502_next = false;
                            flag
                        };
                        if is_502 {
                            write_http(
                                &mut stream,
                                "502 Bad Gateway",
                                "application/json",
                                "",
                                r#"{"success":false,"error":{"errorMessage":"Bad Gateway"}}"#,
                            )
                            .await;
                        } else {
                            write_http(
                                &mut stream,
                                "200 OK",
                                "application/json",
                                "",
                                r#"{"success":true}"#,
                            )
                            .await;
                        }
                    }
                    _ => {
                        write_http(&mut stream, "404 Not Found", "text/plain", "", "not found")
                            .await;
                    }
                }
            });
        }
    });

    let mgr = IcloudAccountWorker::new(IcloudAccountWorkerOptions {
        account_id: ICLOUD_RESOURCE_ID.into(),
        display_name: "默认 iCloud".into(),
        sort_order: 0,
        profile_rel: ICLOUD_PROFILE_REL.into(),
        created_at: 0,
        initial_data: None,
        repo: Arc::clone(&repo),
        browser_runs: Arc::clone(&runs),
        launcher: Arc::clone(&launcher),
        events_tx,
        data_dir: root.clone(),
        endpoints: IcloudEndpointConfig {
            home_url: format!("http://127.0.0.1:{port}/icloudplus/"),
            allow_loopback_hme: true,
            profile_dir_override: Some(root.join("icloud-so-profile")),
        },
        global_config: None,
        background_semaphore: None,
        on_changed: None,
        clock: None,
        browser_factory: None,
    });

    // 1. 同源 HME iframe 同步 + 正常创建必须成功
    mgr.sync(None).await.expect("同源 HME 同步应成功");
    mgr.save_config(&json!({
        "enabled": false,
        "mode": "single",
        "batchSize": 1,
        "intervalMinutes": 60,
        "label": "同源标签",
        "note": "同源备注",
        "networkMode": "direct"
    }))
    .unwrap();
    mgr.create(None)
        .await
        .expect("同源 HME iframe 应能正常创建");
    assert_eq!(st.lock().unwrap().reserve_posts, 1);
    assert_eq!(mgr.state().emails.len(), 2);

    // 2. reserve 返回 HTTP 502 + 列表延迟可见：绝不能把 502 当明确拒绝清掉 pendingCreate
    {
        let mut g = st.lock().unwrap();
        g.return_502_next = true;
        let expected_cand = format!("same-origin-{}@icloud.com", g.next_seq + 1);
        // 持续隐藏候选直到下面显式放开，确保 create 内 pre-sync 与 3 次 reconcileCreated 均未见候选而以 uncertain 收口
        g.hide_email_remaining_lists = Some((expected_cand, 20));
    }
    let err_502 = mgr.create(None).await;
    assert!(
        err_502.is_err(),
        "502 且列表暂未可见时本次 create 应报错待核对"
    );
    assert_eq!(st.lock().unwrap().reserve_posts, 2);
    assert_eq!(mgr.state().status, "uncertain");
    assert!(
        mgr.state().pending_email.is_some(),
        "HTTP 502 绝不能清除 durable intent pendingCreate"
    );

    // 列表最终可见后，再次调 create() 只做列表核对收敛且零重发（reserve_posts 仍为 2）
    st.lock().unwrap().hide_email_remaining_lists = None;
    let reconciled = mgr.create(None).await.expect("列表可见后应仅靠核对收敛");
    assert_eq!(reconciled["reconciled"], true);
    assert_eq!(st.lock().unwrap().reserve_posts, 2);
    assert!(mgr.state().pending_email.is_none());
    assert_eq!(mgr.state().emails.len(), 3);

    mgr.shutdown().await;
    runs.close_all("test-done").await;
    assert!(runs.list().active.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn real_chrome_chat_round2_selector_edges_fixed_tz_handoff_and_relogin_flow() {
    if find_chrome_executable().is_err() {
        return;
    }

    let root = std::env::temp_dir().join(format!("p3b-reg-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let repo = Arc::new(Mutex::new(
        KeeperRepository::open_in_memory(Some("p3b-reg")).unwrap(),
    ));
    let sealing = SealingBox::from_master_key(&MasterKey::generate());
    let (events_tx, _) = broadcast::channel(128);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        root.clone(),
        root.clone(),
        root.clone(),
    ));
    let launcher = Arc::new(BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::new(HeadlessIdentityCache::default()),
        Arc::clone(&repo),
        sealing,
        proxies,
        root.clone(),
    ));

    let email_posts = Arc::new(AtomicUsize::new(0));
    let mfa_posts = Arc::new(AtomicUsize::new(0));
    let reported_tz: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let relogin_authed = Arc::new(AtomicBool::new(false));
    let totp_secret = "JBSWY3DPEHPK3PXP";

    let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_a = listener_a.local_addr().unwrap().port();
    let port_b = listener_b.local_addr().unwrap().port();

    let ep_a = Arc::clone(&email_posts);
    let mp_a = Arc::clone(&mfa_posts);
    let authed_a = Arc::clone(&relogin_authed);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener_a.accept().await else {
                break;
            };
            let ep = Arc::clone(&ep_a);
            let mp = Arc::clone(&mp_a);
            let authed = Arc::clone(&authed_a);
            tokio::spawn(async move {
                let Some((method, path, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let base = path.split('?').next().unwrap_or(&path);
                match base {
                    // 1) 第二轮延迟用户回显页面（预置第一轮 u-1 / a-1）
                    "/chat-round2" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body>
<div id="turns">
  <article data-testid="conversation-turn-u-1"><div data-message-author-role="user" data-message-id="u-1">第一轮问题</div></article>
  <article data-testid="conversation-turn-a-1"><div data-message-author-role="assistant" data-message-id="a-1"><div class="markdown">第一轮旧答案</div></div></article>
</div>
<textarea id="prompt-textarea" style="width:400px;height:80px"></textarea>
<button data-testid="send-button" id="send-btn" disabled>Send</button>
<button data-testid="stop-button" id="stop-btn" style="display:none">Stop</button>
<script>
const ta = document.getElementById('prompt-textarea');
const sendBtn = document.getElementById('send-btn');
const turns = document.getElementById('turns');
ta.addEventListener('input', () => { sendBtn.disabled = !ta.value.trim(); });
sendBtn.onclick = () => {
  const prompt = ta.value;
  ta.value = '';
  sendBtn.disabled = true;
  // 延迟 2200ms 才渲染第二轮用户气泡与新回复（远大于 stable_ms=600ms）
  setTimeout(() => {
    const u = document.createElement('article');
    u.innerHTML = '<div data-message-author-role="user" data-message-id="u-2"></div>';
    u.querySelector('[data-message-author-role="user"]').textContent = prompt;
    turns.appendChild(u);
    const a = document.createElement('article');
    a.innerHTML = '<div data-message-author-role="assistant" data-message-id="a-2"><div class="markdown">第二轮正确新答案</div></div>';
    turns.appendChild(a);
  }, 2200);
};
</script></body>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    // 2) 清空后隐藏输入框的 page 自检夹具
                    "/chat-vanish-composer" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body>
<textarea id="prompt-textarea" style="width:400px;height:80px"></textarea>
<button data-testid="send-button" id="send-btn" disabled>Send</button>
<script>
const ta = document.getElementById('prompt-textarea');
const sendBtn = document.getElementById('send-btn');
let sawText = false;
ta.addEventListener('input', () => {
  sendBtn.disabled = !ta.value.trim();
  if (ta.value.trim()) sawText = true;
  else if (sawText) ta.style.display = 'none';
});
</script></body>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    // 3) 仅 data-is-streaming 无可见 stopButton / 命中回退 stopButton
                    "/chat-stop-edge" => {
                        let fallback_mode = path.contains("fallback=1");
                        let html = format!(
                            r#"<!doctype html><meta charset="utf-8"><body>
<div id="turns"></div>
<textarea id="prompt-textarea" style="width:400px;height:80px"></textarea>
<button data-testid="send-button" id="send-btn" disabled>Send</button>
<button data-testid="stop-button" id="stop0" style="display:none">Stop0</button>
<button aria-label="Stop streaming" id="stop1" style="display:none">Stop1</button>
<script>
const ta = document.getElementById('prompt-textarea');
const sendBtn = document.getElementById('send-btn');
const stop1 = document.getElementById('stop1');
const turns = document.getElementById('turns');
const showFallback = {fallback_mode};
ta.addEventListener('input', () => {{ sendBtn.disabled = !ta.value.trim(); }});
sendBtn.onclick = () => {{
  const prompt = ta.value;
  ta.value = '';
  sendBtn.disabled = true;
  if (showFallback) stop1.style.display = 'inline-block';
  const a = document.createElement('article');
  a.innerHTML = '<div data-message-author-role="assistant" data-message-id="a-edge" data-is-streaming="true"><div class="markdown">流式中</div></div>';
  turns.appendChild(a);
  setTimeout(() => {{
    a.querySelector('[data-message-author-role="assistant"]').setAttribute('data-is-streaming', 'false');
    a.querySelector('.markdown').textContent = '完成:' + prompt;
    stop1.style.display = 'none';
  }}, 700);
}};
</script></body>"#
                        );
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", &html)
                            .await;
                    }
                    // 4) 自动重登全流程（慢 2.5s 邮箱跳转 + 密码 + TOTP MFA + /home）
                    "/home" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body><div id="app">ChatGPT Home</div></body>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    "/api/auth/session" => {
                        let body_json = if authed.load(Ordering::SeqCst) {
                            r#"{"user":{"email":"relogin@example.com","name":"Relogin User"},"accessToken":"tok-fresh-123"}"#
                        } else {
                            "{}"
                        };
                        write_http(&mut stream, "200 OK", "application/json", "", body_json).await;
                    }
                    "/backend-api/me" => {
                        if authed.load(Ordering::SeqCst) {
                            write_http(
                                &mut stream,
                                "200 OK",
                                "application/json",
                                "",
                                r#"{"id":"user-relogin-1","email":"relogin@example.com"}"#,
                            )
                            .await;
                        } else {
                            write_http(
                                &mut stream,
                                "401 Unauthorized",
                                "application/json",
                                "",
                                r#"{"detail":"Unauthorized"}"#,
                            )
                            .await;
                        }
                    }
                    "/relogin/email" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body>
<input type="email" name="email" autocomplete="username" />
<button type="submit" id="cont">Continue</button>
<script>
document.getElementById('cont').onclick = async () => {
  await fetch('/relogin/email-submit', { method: 'POST', body: document.querySelector('input').value });
  setTimeout(() => { window.location.href = '/relogin/password'; }, 2500);
};
</script></body>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    "/relogin/email-submit" if method == "POST" => {
                        ep.fetch_add(1, Ordering::SeqCst);
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    "/relogin/password" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body>
<input type="password" name="password" autocomplete="current-password" />
<button type="submit" id="cont">Continue</button>
<script>
document.getElementById('cont').onclick = () => {
  if (document.querySelector('input').value === 'pass-ok-1') {
    // 慢 3.5 秒跳转（超过旧 1.2s 固定休眠），验证密码等待期不会误判失败
    setTimeout(() => { window.location.href = '/relogin/mfa'; }, 3500);
  }
};
</script></body>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    "/relogin/mfa" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body>
<p>Enter the 6-digit code from your authenticator app (TOTP)</p>
<input type="text" inputmode="numeric" autocomplete="one-time-code" name="code" />
<button type="submit" id="cont">Continue</button>
<script>
document.getElementById('cont').onclick = async () => {
  const code = document.querySelector('input').value;
  const res = await fetch('/relogin/verify-totp', { method: 'POST', body: code });
  // 慢 4.5 秒跳转（超过旧 1.5s 固定休眠），验证 TOTP 仅提交 1 次且不误报失败
  if (res.ok) setTimeout(() => { window.location.href = '/home'; }, 4500);
};
</script></body>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    "/relogin/verify-totp" if method == "POST" => {
                        mp.fetch_add(1, Ordering::SeqCst);
                        let expected = keeper_core::mail::generate_totp_now(totp_secret).unwrap();
                        if body.trim() == expected {
                            authed.store(true, Ordering::SeqCst);
                            write_http(
                                &mut stream,
                                "200 OK",
                                "application/json",
                                "",
                                r#"{"ok":true}"#,
                            )
                            .await;
                        } else {
                            write_http(
                                &mut stream,
                                "400 Bad Request",
                                "application/json",
                                "",
                                r#"{"ok":false}"#,
                            )
                            .await;
                        }
                    }
                    "/relogin/challenge" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body><h1>Verify you are human</h1><p>Cloudflare security check</p></body>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    "/tz-host" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body><div id="host">TZ Host</div></body>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    _ => {
                        write_http(&mut stream, "404 Not Found", "text/plain", "", "not found")
                            .await;
                    }
                }
            });
        }
    });

    let tz_b = Arc::clone(&reported_tz);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener_b.accept().await else {
                break;
            };
            let tz_slot = Arc::clone(&tz_b);
            tokio::spawn(async move {
                let Some((method, path, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let cors = "Access-Control-Allow-Origin: *\r\n";
                let base = path.split('?').next().unwrap_or(&path);
                match base {
                    "/tz-iframe" => {
                        let html = r#"<!doctype html><meta charset="utf-8"><body><script>
const tz = Intl.DateTimeFormat().resolvedOptions().timeZone;
fetch('/tz-report', { method: 'POST', body: tz });
</script></body>"#;
                        write_http(
                            &mut stream,
                            "200 OK",
                            "text/html; charset=utf-8",
                            cors,
                            html,
                        )
                        .await;
                    }
                    "/tz-report" if method == "POST" => {
                        *tz_slot.lock().unwrap() = Some(body.trim().to_string());
                        write_http(&mut stream, "200 OK", "text/plain", cors, "ok").await;
                    }
                    _ => {
                        write_http(
                            &mut stream,
                            "404 Not Found",
                            "text/plain",
                            cors,
                            "not found",
                        )
                        .await;
                    }
                }
            });
        }
    });

    let cancel = CancellationToken::new();
    let handle = launcher
        .launch_automation(
            LaunchSpec {
                account_id: "reg-chat-acc".into(),
                operation_id: None,
                purpose: "manual-run".into(),
                effective_source: Some("manual".into()),
                user_data_dir: root.join("profile-chat"),
                headless: true,
                engine: BrowserEngine::Chrome,
                environment_mode: "inherit".into(),
                locale: Some("zh-CN".into()),
                timezone_id: None,
                proxy: LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                },
                environment_snapshot: None,
                enable_network: false,
            },
            &cancel,
        )
        .await
        .unwrap();

    let selectors = SelectorsConfig {
        url: format!("http://127.0.0.1:{port_a}/chat-round2"),
        ..SelectorsConfig::default()
    };

    // A) 第二轮用户回显延迟 2.2s（stable_ms=600ms）：绝不能返回第一轮答案 a-1
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port_a}/chat-round2"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    let r2 = send_prompt(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        "第二轮问题",
        &SendPromptOptions {
            timeout_ms: 15_000,
            stable_ms: 600,
            poll_ms: 150,
            pre_send_pause_ms: Some(50),
            ..SendPromptOptions::default()
        },
        &cancel,
    )
    .await
    .expect("第二轮延迟回显应等待到真正的新答案");
    assert_eq!(r2.reply_id.as_deref(), Some("a-2"));
    assert_eq!(r2.reply, "第二轮正确新答案");

    // B) page 自检：清空后输入框消失（found:false）必须判 composer 失败
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port_a}/chat-vanish-composer"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    let vanish_report = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        false,
        &cancel,
    )
    .await
    .unwrap();
    assert!(!vanish_report.ok);
    assert_eq!(vanish_report.groups["composer"].status, "failed");

    // C) conversation 自检：仅流式无 stopButton 报告 inconclusive；回退 stopButton 报告 fallback + index=1
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port_a}/chat-stop-edge?fallback=0"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    let stop_none = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        true,
        &cancel,
    )
    .await
    .unwrap();
    assert_eq!(stop_none.groups["stopButton"].status, "inconclusive");
    assert!(stop_none.groups["stopButton"].matched.is_none());

    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port_a}/chat-stop-edge?fallback=1"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    let stop_fb = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        true,
        &cancel,
    )
    .await
    .unwrap();
    assert_eq!(stop_fb.groups["stopButton"].status, "fallback");
    assert_eq!(stop_fb.groups["stopButton"].matched_index, Some(1));

    // D) AutoRelogin：凭据预检失败不清理已有 Cookie；慢 2.5s 邮箱跳转仅提交 1 次并经密码+TOTP成功认证；人机验证立即停止并触发清会话回调
    let inbox = SharedInboxRegistry::new();
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port_a}/home"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    handle
        .client
        .evaluate(
            &handle.primary_session_id,
            "document.cookie = 'keep_me=alive; path=/'",
            false,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .unwrap();

    let precheck_fail = auto_relogin_on_session(
        &handle.client,
        &handle.primary_session_id,
        &root,
        Some("relogin@example.com"),
        &AccountCredentials {
            password: None,
            totp_secret: None,
        },
        None,
        &inbox,
        &AutoReloginConfig {
            home_url: format!("http://127.0.0.1:{port_a}/home"),
            login_url: format!("http://127.0.0.1:{port_a}/relogin/email"),
            timeout: Duration::from_secs(20),
            force: true,
            skip_initial_check: true,
        },
        &cancel,
    )
    .await;
    assert!(!precheck_fail.ok);
    assert!(!precheck_fail.session_cleared);
    let cookie_after_precheck = handle
        .client
        .evaluate(
            &handle.primary_session_id,
            "document.cookie",
            false,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .unwrap();
    assert!(
        cookie_after_precheck
            .as_str()
            .unwrap_or("")
            .contains("keep_me=alive"),
        "凭据预检失败时绝不能清理现有会话 Cookie"
    );

    // 慢 2.5s 邮箱跳转 + 密码 + TOTP 完整走通（且邮箱只提交 1 次）
    let full_ok = auto_relogin_on_session(
        &handle.client,
        &handle.primary_session_id,
        &root,
        Some("relogin@example.com"),
        &AccountCredentials {
            password: Some("pass-ok-1".into()),
            totp_secret: Some(totp_secret.into()),
        },
        None,
        &inbox,
        &AutoReloginConfig {
            home_url: format!("http://127.0.0.1:{port_a}/home"),
            login_url: format!("http://127.0.0.1:{port_a}/relogin/email"),
            timeout: Duration::from_secs(30),
            force: true,
            skip_initial_check: true,
        },
        &cancel,
    )
    .await;
    assert!(full_ok.ok, "完整重登应成功：{full_ok:?}");
    assert_eq!(
        email_posts.load(Ordering::SeqCst),
        1,
        "慢跳转等待期内邮箱只能提交 1 次"
    );
    assert_eq!(
        mfa_posts.load(Ordering::SeqCst),
        1,
        "慢跳转等待期内 TOTP 只能提交 1 次，绝不重提误报失败"
    );
    assert_eq!(
        full_ok.health.as_ref().map(|h| h.state.as_str()),
        Some("ok")
    );

    // 非强制预检在首页已遇到人机验证时：直接返回人工验证结果，不得清除原会话 Cookie 或触发清会话回调
    relogin_authed.store(false, Ordering::SeqCst);
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port_a}/relogin/challenge"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    handle
        .client
        .evaluate(
            &handle.primary_session_id,
            "document.cookie = 'prior_session=fixture; path=/'",
            false,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .unwrap();
    let pre_challenge_cleared = Arc::new(AtomicBool::new(false));
    let pre_flag = Arc::clone(&pre_challenge_cleared);
    let pre_hook = move || -> Result<(), keeper_core::error::CoreError> {
        pre_flag.store(true, Ordering::SeqCst);
        Ok(())
    };
    let pre_blocked = auto_relogin_on_session_with_hook(
        &handle.client,
        &handle.primary_session_id,
        &root,
        Some("relogin@example.com"),
        &AccountCredentials {
            password: Some("pass-ok-1".into()),
            totp_secret: None,
        },
        None,
        &inbox,
        &AutoReloginConfig {
            home_url: format!("http://127.0.0.1:{port_a}/home"),
            login_url: format!("http://127.0.0.1:{port_a}/relogin/email"),
            timeout: Duration::from_secs(20),
            force: false,
            skip_initial_check: false,
        },
        Some(&pre_hook),
        &cancel,
    )
    .await;
    assert!(!pre_blocked.ok);
    assert!(
        !pre_blocked.session_cleared,
        "非强制预检遇人机验证不得清除原会话：{pre_blocked:?}"
    );
    assert!(!pre_challenge_cleared.load(Ordering::SeqCst));
    let cookie_after_pre_challenge = handle
        .client
        .evaluate(
            &handle.primary_session_id,
            "document.cookie",
            false,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .unwrap();
    assert!(
        cookie_after_pre_challenge
            .as_str()
            .unwrap_or("")
            .contains("prior_session=fixture"),
        "非强制预检遇人机验证必须保留原会话 Cookie：{cookie_after_pre_challenge:?}"
    );

    // 强制重登遇到人机验证：立即停止不绕过，且已清会话钩子被触发
    relogin_authed.store(false, Ordering::SeqCst);
    let cleared_hook_fired = Arc::new(AtomicBool::new(false));
    let hook_flag = Arc::clone(&cleared_hook_fired);
    let hook = move || -> Result<(), keeper_core::error::CoreError> {
        hook_flag.store(true, Ordering::SeqCst);
        Ok(())
    };
    let blocked = auto_relogin_on_session_with_hook(
        &handle.client,
        &handle.primary_session_id,
        &root,
        Some("relogin@example.com"),
        &AccountCredentials {
            password: Some("pass-ok-1".into()),
            totp_secret: None,
        },
        None,
        &inbox,
        &AutoReloginConfig {
            home_url: format!("http://127.0.0.1:{port_a}/home"),
            login_url: format!("http://127.0.0.1:{port_a}/relogin/challenge"),
            timeout: Duration::from_secs(20),
            force: true,
            skip_initial_check: true,
        },
        Some(&hook),
        &cancel,
    )
    .await;
    assert!(!blocked.ok);
    assert!(blocked.session_cleared);
    assert!(cleared_hook_fired.load(Ordering::SeqCst));

    // 重登期间关闭 Chrome：必须在数秒内立即收口（绝不空等到 30 秒超时）
    let close_client = handle.client.clone();
    let close_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(800)).await;
        close_client.close();
    });
    let close_started = Instant::now();
    let closed_outcome = auto_relogin_on_session(
        &handle.client,
        &handle.primary_session_id,
        &root,
        Some("relogin@example.com"),
        &AccountCredentials {
            password: Some("pass-ok-1".into()),
            totp_secret: None,
        },
        None,
        &inbox,
        &AutoReloginConfig {
            home_url: format!("http://127.0.0.1:{port_a}/home"),
            login_url: format!("http://127.0.0.1:{port_a}/relogin/email"),
            timeout: Duration::from_secs(30),
            force: true,
            skip_initial_check: true,
        },
        &cancel,
    )
    .await;
    let _ = close_task.await;
    assert!(!closed_outcome.ok);
    assert!(
        close_started.elapsed() < Duration::from_secs(6),
        "重登期间关闭 Chrome 必须立刻收口，实际耗时 {:?}",
        close_started.elapsed()
    );

    handle.close("reg-chat-done").await;

    // E) 固定时区（Pacific/Honolulu）有头登录移交 into_manual_handle 后，新跨站 iframe 仍继承固定时区
    let tz_handle = launcher
        .launch_automation(
            LaunchSpec {
                account_id: "reg-tz-acc".into(),
                operation_id: None,
                purpose: "login".into(),
                effective_source: Some("manual".into()),
                user_data_dir: root.join("profile-tz"),
                headless: false,
                engine: BrowserEngine::Chrome,
                environment_mode: "fixed".into(),
                locale: Some("en-US".into()),
                timezone_id: Some("Pacific/Honolulu".into()),
                proxy: LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                },
                environment_snapshot: None,
                enable_network: false,
            },
            &cancel,
        )
        .await
        .unwrap();
    let ws_url = tz_handle.ws_url.clone();
    let primary_tid = tz_handle.primary_target_id.clone();
    tz_handle
        .client
        .navigate_and_wait(
            &tz_handle.primary_session_id,
            &format!("http://127.0.0.1:{port_a}/tz-host"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();

    let manual_handle = tz_handle.into_manual_handle(&cancel).await.unwrap();

    // 移交后通过独立观测连接在原页面动态注入跨站 localhost iframe，检查其时区
    let obs = CdpClient::connect(&ws_url, Duration::from_secs(5))
        .await
        .unwrap();
    let attach = obs
        .send(
            "Target.attachToTarget",
            json!({ "targetId": primary_tid, "flatten": true }),
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let obs_sid = attach["sessionId"].as_str().unwrap().to_string();
    obs.evaluate(
        &obs_sid,
        &format!(
            "(() => {{ const f = document.createElement('iframe'); f.src = 'http://localhost:{port_b}/tz-iframe'; document.body.appendChild(f); }})()"
        ),
        false,
        Duration::from_secs(5),
        &cancel,
    )
    .await
    .unwrap();

    let tz_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < tz_deadline && reported_tz.lock().unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    obs.close();
    assert_eq!(
        reported_tz.lock().unwrap().as_deref(),
        Some("Pacific/Honolulu"),
        "登录保留窗口移交后新建跨站子帧仍必须继承账号固定时区"
    );

    manual_handle.close("tz-test-done").await;
    runs.close_all("test-done").await;
    assert!(runs.list().active.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn real_chrome_round2_chat_tx_503_reauth_new_chat_url_and_icloud_429_fetch() {
    if find_chrome_executable().is_err() {
        return;
    }

    use keeper_core::browser::{
        run_account_once, AccountLockRegistry, OpenPageManager, RunAccountContext,
    };
    use keeper_core::dto::{ConversationSetInput, CreateAccountInput};
    use keeper_core::storage::repository::OpenOptions;

    let root = std::env::temp_dir().join(format!("p3b-r2-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("config")).unwrap();
    let db_path = root.join("keeper.db");

    let repo = Arc::new(Mutex::new(
        KeeperRepository::open(&OpenOptions::new(db_path.clone())).unwrap(),
    ));
    let sealing = SealingBox::from_master_key(&MasterKey::generate());
    let (events_tx, mut events_rx) = broadcast::channel(128);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
    let locks = Arc::new(AccountLockRegistry::new());
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        root.clone(),
        root.clone(),
        root.clone(),
    ));
    let launcher = Arc::new(BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::new(HeadlessIdentityCache::default()),
        Arc::clone(&repo),
        sealing.clone(),
        Arc::clone(&proxies),
        root.clone(),
    ));
    let open_pages = Arc::new(OpenPageManager::new(
        Arc::clone(&repo),
        sealing.clone(),
        Arc::clone(&locks),
        Arc::clone(&runs),
        Arc::clone(&launcher),
        events_tx.clone(),
        root.clone(),
        root.clone(),
    ));

    // A) ChatGPT 端：单字符串选择器 + newChatUrl + 503 unknown 继续发送 + 精简 question + 同事务双向回滚 + 中途 reauth
    #[derive(Default)]
    struct ChatFixtureState {
        mode: String, // "503" | "out" | "mid_reauth"
        visited_new: usize,
        visited_chat: usize,
        sent_prompts: Vec<String>,
    }
    let chat_st = Arc::new(Mutex::new(ChatFixtureState {
        mode: "503".into(),
        ..Default::default()
    }));

    let chat_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let chat_port = chat_listener.local_addr().unwrap().port();
    let chat_st_srv = Arc::clone(&chat_st);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = chat_listener.accept().await else {
                break;
            };
            let st = Arc::clone(&chat_st_srv);
            tokio::spawn(async move {
                let Some((method, path, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let base = path.split('?').next().unwrap_or(&path);
                let mode = st.lock().unwrap().mode.clone();
                match base {
                    "/chat" => {
                        st.lock().unwrap().visited_chat += 1;
                        let html =
                            "<!doctype html><meta charset=\"utf-8\"><body><p>OLD CHAT</p></body>";
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    "/new" => {
                        st.lock().unwrap().visited_new += 1;
                        let mid_reauth = mode == "mid_reauth";
                        let html = format!(
                            r#"<!doctype html><meta charset="utf-8"><body>
<div id="turns"></div>
<textarea id="only-mine" style="width:400px;height:80px"></textarea>
<button id="send-btn" disabled>Send</button>
<button id="stop-btn" style="display:none">Stop</button>
<script>
const ta = document.getElementById('only-mine');
const sendBtn = document.getElementById('send-btn');
const turns = document.getElementById('turns');
const midReauth = {mid_reauth};
ta.addEventListener('input', () => {{ sendBtn.disabled = !ta.value.trim(); }});
sendBtn.onclick = async () => {{
  const prompt = ta.value;
  ta.value = '';
  sendBtn.disabled = true;
  await fetch('/record-send', {{ method: 'POST', body: prompt }});
  if (midReauth) {{
    document.body.innerHTML = '<div id="modal-no-auth-login"><button data-testid="login-button">Log in</button></div>';
    return;
  }}
  const u = document.createElement('article');
  u.innerHTML = '<div data-message-author-role="user" data-message-id="u-1"></div>';
  u.querySelector('[data-message-author-role="user"]').textContent = prompt;
  turns.appendChild(u);
  const a = document.createElement('article');
  a.innerHTML = '<div data-message-author-role="assistant" data-message-id="a-1"><div class="markdown">精简历史回答正文</div></div>';
  turns.appendChild(a);
}};
</script></body>"#
                        );
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", &html)
                            .await;
                    }
                    "/record-send" if method == "POST" => {
                        st.lock().unwrap().sent_prompts.push(body);
                        write_http(&mut stream, "200 OK", "application/json", "", "{}").await;
                    }
                    "/api/auth/session" => match mode.as_str() {
                        "503" => {
                            write_http(
                                &mut stream,
                                "503 Service Unavailable",
                                "text/plain",
                                "",
                                "temporary 503",
                            )
                            .await;
                        }
                        "out" => {
                            write_http(&mut stream, "200 OK", "application/json", "", "{}").await;
                        }
                        _ => {
                            write_http(
                                &mut stream,
                                "200 OK",
                                "application/json",
                                "",
                                r#"{"user":{"email":"mid@example.com","name":"Mid"},"accessToken":"tok-pre-1"}"#,
                            )
                            .await;
                        }
                    },
                    "/backend-api/me" => {
                        if mode == "mid_reauth" {
                            write_http(
                                &mut stream,
                                "200 OK",
                                "application/json",
                                "",
                                r#"{"id":"u-mid","email":"mid@example.com"}"#,
                            )
                            .await;
                        } else {
                            write_http(
                                &mut stream,
                                "401 Unauthorized",
                                "application/json",
                                "",
                                "{}",
                            )
                            .await;
                        }
                    }
                    _ => {
                        write_http(&mut stream, "404 Not Found", "text/plain", "", "not found")
                            .await;
                    }
                }
            });
        }
    });

    // 写入含单字符串选择器 + newChatUrl 的 selectors.json
    std::fs::write(
        root.join("config").join("selectors.json"),
        serde_json::to_string(&json!({
            "url": format!("http://127.0.0.1:{chat_port}/chat"),
            "newChatUrl": format!("http://127.0.0.1:{chat_port}/new"),
            "composer": "#only-mine",
            "sendButton": "#send-btn",
            "stopButton": "#stop-btn",
            "assistantMessage": "[data-message-author-role='assistant']"
        }))
        .unwrap(),
    )
    .unwrap();

    let acc_id = {
        let mut r = repo.lock().unwrap();
        let acc = r
            .create_account(
                &CreateAccountInput {
                    note: Some("r2-chat".into()),
                    ..Default::default()
                },
                &sealing,
            )
            .unwrap();
        let _ = r.update_account_profile_identity(&acc.id, Some("mid@example.com"), None);
        r.upsert_conversation(
            "set-r2",
            &ConversationSetInput {
                topic: "review-topic".into(),
                min_rounds: 1,
                max_rounds: 1,
            },
        )
        .unwrap();
        acc.id
    };

    let ctx = RunAccountContext {
        repo: &repo,
        sealing: &sealing,
        launcher: &launcher,
        locks: &locks,
        open_pages: &open_pages,
        events_tx: &events_tx,
        data_dir: &root,
        resource_root: &root,
    };
    let cancel = CancellationToken::new();

    // 1. 503 unknown 仍继续发送 + 走 newChatUrl + 单字符串选择器 + question 仅存主题而非完整模板
    run_account_once(&ctx, &acc_id, None, &cancel)
        .await
        .expect("503 unknown 不应阻断可用对话");
    {
        let g = chat_st.lock().unwrap();
        assert_eq!(g.visited_chat, 0, "存在 newChatUrl 时不应导航到 url");
        assert_eq!(g.visited_new, 1, "应优先导航到 newChatUrl");
        assert_eq!(g.sent_prompts.len(), 1);
        assert!(g.sent_prompts[0].contains("review-topic"));
    }
    {
        let r = repo.lock().unwrap();
        let hist = r.query_history(&acc_id, 10).unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(
            hist[0].rounds[0].question.as_deref(),
            Some("review-topic"),
            "历史 question 必须保存精简主题而非完整发送模板"
        );
        assert_eq!(
            r.get_account_status(&acc_id)
                .unwrap()
                .unwrap()
                .state
                .as_deref(),
            Some("unknown")
        );
    }

    // 2. 事务双向回滚（#1）：阻断 run_history 写入 -> 账号状态绝不从 unknown 变为 out
    let fault_conn = rusqlite::Connection::open(&db_path).unwrap();
    fault_conn
        .execute_batch(
            "CREATE TRIGGER block_history_insert BEFORE INSERT ON run_history
             BEGIN SELECT RAISE(ABORT, 'inject_history_fail'); END;",
        )
        .unwrap();
    chat_st.lock().unwrap().mode = "out".into();
    let err_hist = run_account_once(&ctx, &acc_id, None, &cancel).await;
    assert!(err_hist.is_err());
    assert_eq!(
        repo.lock()
            .unwrap()
            .get_account_status(&acc_id)
            .unwrap()
            .unwrap()
            .state
            .as_deref(),
        Some("unknown"),
        "历史写失败时账号状态必须随事务回滚"
    );
    fault_conn
        .execute_batch("DROP TRIGGER block_history_insert;")
        .unwrap();

    // 反向：阻断 account_status 写入 -> 历史不得增加、且绝不发 history.appended 事件
    while events_rx.try_recv().is_ok() {}
    fault_conn
        .execute_batch(
            "CREATE TRIGGER block_status_update BEFORE UPDATE ON account_status
             BEGIN SELECT RAISE(ABORT, 'inject_status_fail'); END;",
        )
        .unwrap();
    chat_st.lock().unwrap().mode = "503".into();
    let err_status = run_account_once(&ctx, &acc_id, None, &cancel).await;
    assert!(err_status.is_err());
    assert_eq!(
        repo.lock()
            .unwrap()
            .query_history(&acc_id, 10)
            .unwrap()
            .len(),
        1,
        "账号状态写失败时历史记录必须回滚"
    );
    let mut emitted_history = false;
    while let Ok(evt) = events_rx.try_recv() {
        if evt.name == "history.appended" {
            emitted_history = true;
        }
    }
    assert!(
        !emitted_history,
        "事务回滚时绝不能发布 history.appended 事件"
    );
    fault_conn
        .execute_batch("DROP TRIGGER block_status_update;")
        .unwrap();
    drop(fault_conn);

    // 3. 对话中途要求重登（#9）：覆盖运行前 ok -> 保存 reauth、清旧令牌、返回 LOGIN_REQUIRED
    repo.lock()
        .unwrap()
        .save_access_token(&sealing, &acc_id, "tok-old-before-chat")
        .unwrap();
    chat_st.lock().unwrap().mode = "mid_reauth".into();
    let mid_err = run_account_once(&ctx, &acc_id, None, &cancel)
        .await
        .expect_err("对话中途要求重登应返回错误");
    assert_eq!(mid_err.code, "LOGIN_REQUIRED");
    {
        let r = repo.lock().unwrap();
        assert_eq!(
            r.get_account_status(&acc_id)
                .unwrap()
                .unwrap()
                .state
                .as_deref(),
            Some("reauth")
        );
        assert!(
            r.read_access_token(&sealing, &acc_id).unwrap().is_none(),
            "对话中途要求重登必须清除旧令牌"
        );
        let hist = r.query_history(&acc_id, 10).unwrap();
        assert!(hist[0].need_reauth);
    }

    // 4. 交互登录写入 account_status 失败时绝不能报告 success（#6）
    {
        use keeper_core::browser::{LoginManager, LoginOptions};
        let login_acc_id = {
            let mut r = repo.lock().unwrap();
            r.create_account(
                &CreateAccountInput {
                    note: Some("r3-login-fail".into()),
                    ..Default::default()
                },
                &sealing,
            )
            .unwrap()
            .id
        };
        let login_mgr = Arc::new(LoginManager::new(
            Arc::clone(&repo),
            sealing.clone(),
            Arc::clone(&locks),
            Arc::clone(&launcher),
            Arc::clone(&open_pages),
            events_tx.clone(),
            root.clone(),
            root.clone(),
        ));
        let login_fault_conn = rusqlite::Connection::open(&db_path).unwrap();
        login_fault_conn
            .execute_batch(
                "CREATE TRIGGER block_login_status_insert BEFORE INSERT ON account_status
                 BEGIN SELECT RAISE(ABORT, 'inject_login_status_fail'); END;",
            )
            .unwrap();
        // mid_reauth 模式下 /api/auth/session 与 /backend-api/me 返回已认证状态
        chat_st.lock().unwrap().mode = "mid_reauth".into();
        let mut started = login_mgr
            .start_login(
                &login_acc_id,
                LoginOptions {
                    force: false,
                    close_on_success: true,
                    check_promo_on_success: false,
                },
                None,
            )
            .await
            .unwrap();
        let login_deadline = Instant::now() + Duration::from_secs(45);
        while Instant::now() < login_deadline {
            let cur = started.updates.borrow().status.clone();
            if matches!(cur.as_str(), "success" | "failed" | "timeout") {
                break;
            }
            let rem = login_deadline.saturating_duration_since(Instant::now());
            if rem.is_zero()
                || tokio::time::timeout(rem, started.updates.changed())
                    .await
                    .is_err()
            {
                break;
            }
        }
        assert_eq!(
            started.updates.borrow().status,
            "failed",
            "交互登录写入账号状态失败时绝不能报告 success"
        );
        login_fault_conn
            .execute_batch("DROP TRIGGER block_login_status_insert;")
            .unwrap();
    }

    // B) iCloud 端：#2 残缺列表保留 pendingCreate + #3 HTTP 429 断流记冷却 + #4 刷新新 OOPIF 立即发包由 Fetch 逃生阀接管
    #[derive(Default)]
    struct IcloudR2Fixture {
        port_b: u16,
        next_seq: usize,
        pad_list_huge: bool,
        omit_label_in_list: bool,
        abort_429_reserve: bool,
        reserve_posts: usize,
        list_hits: usize,
        rows: Vec<MockHmeRow>,
    }
    let ic_st = Arc::new(Mutex::new(IcloudR2Fixture {
        rows: vec![MockHmeRow {
            anonymous_id: "r2-old-1".into(),
            hme: "r2-old-1@icloud.com".into(),
            label: "Old".into(),
            note: "".into(),
            is_active: true,
            create_ts: 1_792_600_000_000,
        }],
        ..Default::default()
    }));

    let ic_listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ic_port_a = ic_listener_a.local_addr().unwrap().port();
    let ic_listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ic_port_b = ic_listener_b.local_addr().unwrap().port();
    ic_st.lock().unwrap().port_b = ic_port_b;

    let ic_a_st = Arc::clone(&ic_st);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = ic_listener_a.accept().await else {
                break;
            };
            let st = Arc::clone(&ic_a_st);
            tokio::spawn(async move {
                let Some((_, path, _)) = read_http_request(&mut stream).await else {
                    return;
                };
                let port_b = st.lock().unwrap().port_b;
                let base = path.split('?').next().unwrap_or(&path);
                if base == "/icloudplus/" {
                    // 主页直接嵌入跨源 OOPIF（模拟刷新后新 OOPIF 立即在首屏请求 /v2/hme/list）
                    let html = format!(
                        r#"<!doctype html><meta charset="utf-8"><body><iframe id="hme" title="隐藏邮件地址" src="http://localhost:{port_b}/applications/hidemyemail/current/zh-CN/index.html" style="width:1200px;height:800px;border:0"></iframe></body>"#
                    );
                    write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", &html).await;
                } else {
                    write_http(&mut stream, "404 Not Found", "text/plain", "", "not found").await;
                }
            });
        }
    });

    let ic_b_st = Arc::clone(&ic_st);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = ic_listener_b.accept().await else {
                break;
            };
            let st = Arc::clone(&ic_b_st);
            tokio::spawn(async move {
                let Some((method, path, _body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let cors = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\n";
                if method == "OPTIONS" {
                    write_http(&mut stream, "204 No Content", "text/plain", cors, "").await;
                    return;
                }
                let base = path.split('?').next().unwrap_or(&path);
                if base.starts_with("/applications/hidemyemail/") {
                    let cand = {
                        let mut g = st.lock().unwrap();
                        g.next_seq += 1;
                        format!("r2-cand-{}@icloud.com", g.next_seq)
                    };
                    let html = build_hme_oopif_html(&cand);
                    write_http(
                        &mut stream,
                        "200 OK",
                        "text/html; charset=utf-8",
                        cors,
                        &html,
                    )
                    .await;
                    return;
                }
                if base == "/v2/hme/list" {
                    let (omit_label, pad_huge, items) = {
                        let mut g = st.lock().unwrap();
                        g.list_hits += 1;
                        (g.omit_label_in_list, g.pad_list_huge, g.rows.clone())
                    };
                    let arr: Vec<Value> = items
                        .iter()
                        .map(|r| {
                            if omit_label {
                                json!({
                                    "anonymousId": r.anonymous_id,
                                    "hme": r.hme,
                                    "note": r.note,
                                    "isActive": r.is_active,
                                    "createTimestamp": r.create_ts
                                })
                            } else {
                                json!({
                                    "anonymousId": r.anonymous_id,
                                    "hme": r.hme,
                                    "label": r.label,
                                    "note": r.note,
                                    "isActive": r.is_active,
                                    "createTimestamp": r.create_ts
                                })
                            }
                        })
                        .collect();
                    let no_store_cors = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\nCache-Control: no-store\r\n";
                    let mut payload = json!({
                        "success": true,
                        "result": { "forwardToEmails": ["owner@example.com"], "hmeEmails": arr }
                    })
                    .to_string();
                    if pad_huge {
                        // 超出 Chrome Network 单资源缓存阈值，稳定触发 Network.getResponseBody 漏读并交由 Fetch 逃生阀接管
                        let pad = " ".repeat(21 * 1024 * 1024);
                        payload.push_str(&pad);
                    }
                    write_http(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        no_store_cors,
                        &payload,
                    )
                    .await;
                    return;
                }
                if base == "/v2/hme/reserve" && method == "POST" {
                    let abort_429 = {
                        let mut g = st.lock().unwrap();
                        g.reserve_posts += 1;
                        let f = g.abort_429_reserve;
                        g.abort_429_reserve = false;
                        f
                    };
                    if abort_429 {
                        // 返回 HTTP 429 + Retry-After: 7200 并在 JSON 响应体中途断流
                        let partial = "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 7200\r\nContent-Length: 200\r\nConnection: close\r\n\r\n{\"success\":false";
                        let _ = stream.write_all(partial.as_bytes()).await;
                        drop(stream);
                        return;
                    }
                    write_http(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        cors,
                        r#"{"success":true}"#,
                    )
                    .await;
                    return;
                }
                write_http(
                    &mut stream,
                    "404 Not Found",
                    "text/plain",
                    cors,
                    "not found",
                )
                .await;
            });
        }
    });

    let ic_mgr = IcloudAccountWorker::new(IcloudAccountWorkerOptions {
        account_id: ICLOUD_RESOURCE_ID.into(),
        display_name: "默认 iCloud".into(),
        sort_order: 0,
        profile_rel: ICLOUD_PROFILE_REL.into(),
        created_at: 0,
        initial_data: None,
        repo: Arc::clone(&repo),
        browser_runs: Arc::clone(&runs),
        launcher: Arc::clone(&launcher),
        events_tx: events_tx.clone(),
        data_dir: root.clone(),
        endpoints: IcloudEndpointConfig {
            home_url: format!("http://127.0.0.1:{ic_port_a}/icloudplus/"),
            allow_loopback_hme: true,
            profile_dir_override: Some(root.join("icloud-r2-profile")),
        },
        global_config: None,
        background_semaphore: None,
        on_changed: None,
        clock: None,
        browser_factory: None,
    });

    // B1. #4：11MB 填充响应导致首次 Network.getResponseBody 漏读，刷新后新 OOPIF 立即（0ms 延迟）发列表请求由 Fetch 逃生阀成功接管
    ic_st.lock().unwrap().pad_list_huge = true;
    ic_mgr
        .sync(None)
        .await
        .expect("刷新后新 OOPIF 立即发包应由预武装 Fetch 逃生阀成功读取");
    assert_eq!(ic_mgr.state().emails.len(), 1);
    assert!(ic_st.lock().unwrap().list_hits >= 2);
    ic_st.lock().unwrap().pad_list_huge = false;

    // B2. #3：匹配候选的 reserve 返回 429 + Retry-After: 7200 并在响应体中途断流 -> 必须记录冷却且清除待核对意图
    ic_mgr
        .save_config(&json!({
            "enabled": false,
            "mode": "single",
            "batchSize": 1,
            "intervalMinutes": 60,
            "label": "G",
            "note": "",
            "networkMode": "direct"
        }))
        .unwrap();
    ic_st.lock().unwrap().abort_429_reserve = true;
    let err_429 = ic_mgr.create(None).await;
    assert!(err_429.is_err());
    assert!(
        ic_mgr.state().cooldown_until.is_some(),
        "429 断流响应必须保留 Retry-After 冷却时间"
    );
    assert!(
        ic_mgr.state().pending_email.is_none(),
        "明确归属本次候选的 429 应识别为创建被拒绝"
    );

    // B3. #2：缺少 label 的残缺列表快照必须被拒绝，不能清除已存在的列表
    ic_st.lock().unwrap().omit_label_in_list = true;
    let bad_list = ic_mgr.sync(None).await;
    assert!(bad_list.is_err(), "缺少 label 字段的列表快照必须被拒绝");
    assert_eq!(ic_mgr.state().emails.len(), 1);

    ic_mgr.shutdown().await;
    runs.close_all("r2-done").await;
    assert!(runs.list().active.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// 第四轮复审真实 Chrome 回归：
/// 1) 邮件验证码服务端接受后延迟 4.5s 跳转 -> 仅提交 1 次并成功认证，不二次进入 IMAP 收码误报失败；
/// 2) 等待共享 IMAP 收码期间关闭 Chrome -> 迅速中止并仅清理当前 waiter，保留同协调器中其他账号的等待者。
#[tokio::test]
async fn real_chrome_round4_email_otp_slow_redirect_and_close_during_imap_wait() {
    if find_chrome_executable().is_err() {
        eprintln!("未检测到 Chrome/Edge，跳过 P3b 第四轮真实 Chrome 回归");
        return;
    }

    use keeper_core::mail::{ImapConfig, WaitOtpRequest};
    use std::collections::HashSet;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let root = std::env::temp_dir().join(format!("p3b-r4-otp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let authed = Arc::new(AtomicBool::new(false));
    let otp_posts = Arc::new(AtomicUsize::new(0));

    // 本地 HTTP 登录服务：/relogin/otp 接收 654321 后延迟 4.5s 跳回 /home
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = listener.local_addr().unwrap().port();
    let authed_srv = Arc::clone(&authed);
    let otp_posts_srv = Arc::clone(&otp_posts);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let authed = Arc::clone(&authed_srv);
            let otp_posts = Arc::clone(&otp_posts_srv);
            tokio::spawn(async move {
                let Some((method, path, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let base = path.split('?').next().unwrap_or(&path);
                if base == "/relogin/otp" {
                    let html = r#"<!doctype html><html><body>
                        <h1>Check your email</h1>
                        <p>Enter the verification code we sent to your inbox.</p>
                        <input name="code" inputmode="numeric" maxlength="6" autocomplete="one-time-code" />
                        <button type="button" id="submit-otp">Continue</button>
                        <button type="button" id="resend-otp">Request a new code</button>
                        <script>
                        document.getElementById('submit-otp').addEventListener('click', () => {
                            const v = document.querySelector('input[name="code"]').value;
                            fetch('/relogin/verify-otp', { method: 'POST', body: v })
                                .then(r => {
                                    if (r.ok) {
                                        setTimeout(() => { window.location.href = '/home'; }, 4500);
                                    }
                                });
                        });
                        </script>
                    </body></html>"#;
                    write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html).await;
                    return;
                }
                if base == "/relogin/verify-otp" && method == "POST" {
                    otp_posts.fetch_add(1, Ordering::SeqCst);
                    if body.trim() == "654321" {
                        authed.store(true, Ordering::SeqCst);
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"ok":true}"#,
                        )
                        .await;
                    } else {
                        write_http(
                            &mut stream,
                            "400 Bad Request",
                            "application/json",
                            "",
                            r#"{"ok":false}"#,
                        )
                        .await;
                    }
                    return;
                }
                if base == "/home" {
                    let html = r#"<!doctype html><html><body><main>Home</main></body></html>"#;
                    write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html).await;
                    return;
                }
                if base == "/api/auth/session" {
                    if authed.load(Ordering::SeqCst) {
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"user":{"email":"otp-slow@example.com"},"accessToken":"tok-otp-ok"}"#,
                        )
                        .await;
                    } else {
                        write_http(&mut stream, "200 OK", "application/json", "", "{}").await;
                    }
                    return;
                }
                if base == "/backend-api/me" {
                    if authed.load(Ordering::SeqCst) {
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"id":"user-otp","email":"otp-slow@example.com"}"#,
                        )
                        .await;
                    } else {
                        write_http(
                            &mut stream,
                            "401 Unauthorized",
                            "application/json",
                            "",
                            r#"{"detail":"unauthorized"}"#,
                        )
                        .await;
                    }
                    return;
                }
                write_http(&mut stream, "404 Not Found", "text/plain", "", "not found").await;
            });
        }
    });

    // 本地明文模拟 IMAP 服务：仅包含 otp-slow@example.com 的 654321 邮件（不包含 otp-close@example.com）
    let imap_messages = Arc::new(vec![(
        101u32,
        concat!(
            "From: OpenAI <noreply@tm.openai.com>\r\n",
            "To: otp-slow@example.com\r\n",
            "Subject: Your ChatGPT code is 654321\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Your ChatGPT verification code is 654321."
        )
        .to_string(),
    )]);
    let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let imap_port = imap_listener.local_addr().unwrap().port();
    let imap_msgs_srv = Arc::clone(&imap_messages);
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = imap_listener.accept().await else {
                break;
            };
            let msgs = Arc::clone(&imap_msgs_srv);
            tokio::spawn(async move {
                let (read_half, mut write_half) = socket.into_split();
                let _ = write_half
                    .write_all(b"* OK [CAPABILITY IMAP4rev1] Mock IMAP ready\r\n")
                    .await;
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    let mut parts = trimmed.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A0");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = write_half
                            .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                            .await;
                    } else if upper.starts_with("LIST ") {
                        let _ = write_half
                            .write_all(
                                format!(
                                    "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST completed\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if upper.starts_with("EXAMINE ") {
                        let resp = format!(
                            "* {} EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n* OK [UIDNEXT 102] ok\r\n{tag} OK [READ-ONLY] EXAMINE completed\r\n",
                            msgs.len()
                        );
                        let _ = write_half.write_all(resp.as_bytes()).await;
                    } else if upper.starts_with("UID SEARCH ") {
                        let uids: Vec<String> = msgs.iter().map(|(u, _)| u.to_string()).collect();
                        let _ = write_half
                            .write_all(
                                format!(
                                    "* SEARCH {}\r\n{tag} OK SEARCH completed\r\n",
                                    uids.join(" ")
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if upper.starts_with("UID FETCH ") {
                        for (idx, (uid, raw)) in msgs.iter().enumerate() {
                            let bytes = raw.as_bytes();
                            let header = format!(
                                "* {} FETCH (UID {} BODY[] {{{}}}\r\n",
                                idx + 1,
                                uid,
                                bytes.len()
                            );
                            let _ = write_half.write_all(header.as_bytes()).await;
                            let _ = write_half.write_all(bytes).await;
                            let _ = write_half.write_all(b")\r\n").await;
                        }
                        let _ = write_half
                            .write_all(format!("{tag} OK FETCH completed\r\n").as_bytes())
                            .await;
                    } else if upper.starts_with("LOGOUT") {
                        let _ = write_half
                            .write_all(format!("* BYE\r\n{tag} OK LOGOUT completed\r\n").as_bytes())
                            .await;
                        break;
                    } else {
                        let _ = write_half
                            .write_all(format!("{tag} OK\r\n").as_bytes())
                            .await;
                    }
                }
            });
        }
    });

    let imap_cfg = ImapConfig {
        host: "127.0.0.1".into(),
        port: imap_port,
        tls: false,
        user: "catchall@example.com".into(),
        password: "secret".into(),
    };
    let inbox = SharedInboxRegistry::new();
    let repo = Arc::new(Mutex::new(
        KeeperRepository::open_in_memory(Some("p3b-r4")).unwrap(),
    ));
    let (events_tx, _) = broadcast::channel(64);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx));
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        root.clone(),
        root.clone(),
        root.clone(),
    ));
    let sealing = SealingBox::from_master_key(&MasterKey::generate());
    let launcher = Arc::new(BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::new(HeadlessIdentityCache::default()),
        Arc::clone(&repo),
        sealing,
        proxies,
        root.clone(),
    ));
    let cancel = CancellationToken::new();

    // Case A: 邮箱验证码接受后 4.5s 慢跳转 -> 仅提交 1 次且重登成功
    let handle_a = launcher
        .launch_automation(
            LaunchSpec {
                account_id: "r4-otp-slow".into(),
                operation_id: None,
                purpose: "status-check".into(),
                effective_source: Some("manual".into()),
                user_data_dir: root.join("profile-a"),
                headless: true,
                engine: BrowserEngine::Chrome,
                environment_mode: "auto".into(),
                locale: Some("en-US".into()),
                timezone_id: Some("UTC".into()),
                proxy: LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                },
                environment_snapshot: None,
                enable_network: false,
            },
            &cancel,
        )
        .await
        .unwrap();

    let slow_outcome = auto_relogin_on_session(
        &handle_a.client,
        &handle_a.primary_session_id,
        &root,
        Some("otp-slow@example.com"),
        &AccountCredentials {
            password: None,
            totp_secret: None,
        },
        Some(&imap_cfg),
        &inbox,
        &AutoReloginConfig {
            home_url: format!("http://127.0.0.1:{http_port}/home"),
            login_url: format!("http://127.0.0.1:{http_port}/relogin/otp"),
            timeout: Duration::from_secs(30),
            force: true,
            skip_initial_check: true,
        },
        &cancel,
    )
    .await;
    assert!(
        slow_outcome.ok,
        "邮件验证码慢跳转应等待成功而非二次收码超时：{slow_outcome:?}"
    );
    assert_eq!(
        otp_posts.load(Ordering::SeqCst),
        1,
        "邮件验证码慢跳转期间只能提交 1 次"
    );
    assert_eq!(
        slow_outcome.health.as_ref().map(|h| h.state.as_str()),
        Some("ok")
    );
    handle_a.close("r4-slow-done").await;

    // Case B: 等待共享 IMAP 收码期间关闭 Chrome -> 迅速中止并只清理自己的 waiter，保留同协调器中兄弟 waiter
    authed.store(false, Ordering::SeqCst);
    let coord = inbox
        .get_coordinator(&imap_cfg)
        .expect("应获取到共享接码协调器");
    let sibling_cancel = CancellationToken::new();
    let sibling_coord = Arc::clone(&coord);
    let sibling_token = sibling_cancel.clone();
    let sibling_task = tokio::spawn(async move {
        sibling_coord
            .wait_for_otp(WaitOtpRequest {
                email: "sibling@example.com".into(),
                after_ms: 0,
                exclude_codes: HashSet::new(),
                timeout: Duration::from_secs(60),
                settle: Duration::from_secs(1),
                cancel: Some(sibling_token),
            })
            .await
    });
    for _ in 0..40 {
        if coord.waiter_count() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(coord.waiter_count(), 1);

    let handle_b = launcher
        .launch_automation(
            LaunchSpec {
                account_id: "r4-otp-close".into(),
                operation_id: None,
                purpose: "status-check".into(),
                effective_source: Some("manual".into()),
                user_data_dir: root.join("profile-b"),
                headless: true,
                engine: BrowserEngine::Chrome,
                environment_mode: "auto".into(),
                locale: Some("en-US".into()),
                timezone_id: Some("UTC".into()),
                proxy: LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                },
                environment_snapshot: None,
                enable_network: false,
            },
            &cancel,
        )
        .await
        .unwrap();

    let close_client = handle_b.client.clone();
    let coord_watch = Arc::clone(&coord);
    let close_task = tokio::spawn(async move {
        for _ in 0..200 {
            if coord_watch.waiter_count() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            coord_watch.waiter_count() >= 2,
            "关闭前应已进入共享 IMAP 接码等待"
        );
        close_client.close();
    });

    let close_started = Instant::now();
    let close_outcome = auto_relogin_on_session(
        &handle_b.client,
        &handle_b.primary_session_id,
        &root,
        Some("otp-close@example.com"),
        &AccountCredentials {
            password: None,
            totp_secret: None,
        },
        Some(&imap_cfg),
        &inbox,
        &AutoReloginConfig {
            home_url: format!("http://127.0.0.1:{http_port}/home"),
            login_url: format!("http://127.0.0.1:{http_port}/relogin/otp"),
            timeout: Duration::from_secs(90),
            force: true,
            skip_initial_check: true,
        },
        &cancel,
    )
    .await;
    close_task.await.unwrap();
    assert!(!close_outcome.ok);
    assert!(
        close_outcome
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("浏览器窗口已关闭"),
        "等待 IMAP 期间关窗应明确返回关窗中止：{close_outcome:?}"
    );
    assert!(
        close_started.elapsed() < Duration::from_secs(12),
        "等待 IMAP 期间关窗必须迅速中止，不应等到 90s 超时，实际耗时 {:?}",
        close_started.elapsed()
    );
    assert_eq!(
        coord.waiter_count(),
        1,
        "关窗中止必须清除当前 waiter 并保留共享邮箱中其他账号的等待者"
    );

    sibling_cancel.cancel();
    let _ = sibling_task.await;
    assert_eq!(coord.waiter_count(), 0);

    handle_b.close("r4-close-done").await;
    inbox.dispose_all_sync();
    runs.close_all("r4-done").await;
    assert!(runs.list().active.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// 第五轮复审真实 Chrome 回归（加载随仓 `config/selectors.json`）：
/// 1) 仅 sendButton 失配但支持回车提交 -> page 只读自检零提交、清空输入、汇总 ok=true / degraded；conversation 深度回车提交 1 次通过；
/// 2) 已有旧回复命中主选择器索引 0，本轮新回复仅命中回退索引 1 -> conversation 深度自检报告 assistantMessage=fallback, matchedIndex=1；
/// 3) 输入框 `#prompt-textarea` 在 1.2s 后异步显示 -> 首次 page 自检等待就绪后通过，不误报 failed。
#[tokio::test]
async fn real_chrome_round5_shipped_selectors_degraded_send_new_reply_and_async_composer() {
    if find_chrome_executable().is_err() {
        eprintln!("未检测到 Chrome/Edge，跳过 P3b 第五轮真实 Chrome 回归");
        return;
    }

    let root = std::env::temp_dir().join(format!("p3b-r5-sel-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let selectors = SelectorsConfig::load(&root, repo_root);
    assert_eq!(
        selectors.assistant_message.first().map(String::as_str),
        Some("[data-message-author-role='assistant']")
    );
    assert_eq!(
        selectors.assistant_message.get(1).map(String::as_str),
        Some("[data-turn='assistant']")
    );

    let enter_submissions = Arc::new(AtomicUsize::new(0));
    let fallback_submissions = Arc::new(AtomicUsize::new(0));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let enter_subs_srv = Arc::clone(&enter_submissions);
    let fallback_subs_srv = Arc::clone(&fallback_submissions);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let enter_subs = Arc::clone(&enter_subs_srv);
            let fallback_subs = Arc::clone(&fallback_subs_srv);
            tokio::spawn(async move {
                let Some((method, path, _body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let base = path.split('?').next().unwrap_or(&path);
                if base == "/enter-only" {
                    let html = r#"<!doctype html><html><body>
                        <div id="thread"></div>
                        <textarea id="prompt-textarea" style="width:320px;height:60px;"></textarea>
                        <script>
                        const ta = document.getElementById('prompt-textarea');
                        ta.addEventListener('keydown', (e) => {
                            if (e.key === 'Enter' && !e.shiftKey) {
                                e.preventDefault();
                                const txt = ta.value.trim();
                                if (!txt) return;
                                ta.value = '';
                                fetch('/api/submit-enter', { method: 'POST', body: txt });
                                const u = document.createElement('div');
                                u.setAttribute('data-message-author-role', 'user');
                                u.textContent = txt;
                                document.getElementById('thread').appendChild(u);
                                setTimeout(() => {
                                    const a = document.createElement('div');
                                    a.setAttribute('data-message-author-role', 'assistant');
                                    a.setAttribute('data-message-id', 'enter-reply-1');
                                    a.innerHTML = '<div class="markdown">回车提交已收到回复</div>';
                                    document.getElementById('thread').appendChild(a);
                                }, 200);
                            }
                        });
                        </script>
                    </body></html>"#;
                    write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html).await;
                    return;
                }
                if base == "/api/submit-enter" && method == "POST" {
                    enter_subs.fetch_add(1, Ordering::SeqCst);
                    write_http(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "",
                        r#"{"ok":true}"#,
                    )
                    .await;
                    return;
                }
                if base == "/old-primary-new-fallback" {
                    let html = r#"<!doctype html><html><body>
                        <div id="thread">
                            <div data-message-author-role="assistant" data-message-id="old-1">
                                <div class="markdown">历史旧回复（命中主选择器索引 0）</div>
                            </div>
                        </div>
                        <textarea id="prompt-textarea" style="width:320px;height:60px;"></textarea>
                        <button type="button" data-testid="send-button">Send</button>
                        <script>
                        const ta = document.getElementById('prompt-textarea');
                        const btn = document.querySelector("[data-testid='send-button']");
                        btn.addEventListener('click', () => {
                            const txt = ta.value.trim();
                            if (!txt) return;
                            ta.value = '';
                            fetch('/api/submit-fallback', { method: 'POST', body: txt });
                            const u = document.createElement('div');
                            u.setAttribute('data-message-author-role', 'user');
                            u.textContent = txt;
                            document.getElementById('thread').appendChild(u);
                            setTimeout(() => {
                                // 本轮新回复仅匹配索引 1 ([data-turn='assistant'])，不带 data-message-author-role
                                const a = document.createElement('article');
                                a.setAttribute('data-turn', 'assistant');
                                a.setAttribute('data-turn-id', 'new-fallback-1');
                                a.innerHTML = '<div class="markdown">新回复仅匹配索引 1 回退选择器</div>';
                                document.getElementById('thread').appendChild(a);
                            }, 200);
                        });
                        </script>
                    </body></html>"#;
                    write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html).await;
                    return;
                }
                if base == "/api/submit-fallback" && method == "POST" {
                    fallback_subs.fetch_add(1, Ordering::SeqCst);
                    write_http(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        "",
                        r#"{"ok":true}"#,
                    )
                    .await;
                    return;
                }
                if base == "/async-composer" {
                    let html = r#"<!doctype html><html><body>
                        <div id="mount">Loading editor...</div>
                        <script>
                        setTimeout(() => {
                            const m = document.getElementById('mount');
                            m.innerHTML = '<textarea id="prompt-textarea" style="width:320px;height:60px;"></textarea><button type="button" data-testid="send-button">Send</button>';
                        }, 1200);
                        </script>
                    </body></html>"#;
                    write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html).await;
                    return;
                }
                write_http(&mut stream, "404 Not Found", "text/plain", "", "not found").await;
            });
        }
    });

    let repo = Arc::new(Mutex::new(
        KeeperRepository::open_in_memory(Some("p3b-r5")).unwrap(),
    ));
    let (events_tx, _) = broadcast::channel(64);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx));
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        root.clone(),
        root.clone(),
        root.clone(),
    ));
    let sealing = SealingBox::from_master_key(&MasterKey::generate());
    let launcher = Arc::new(BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::new(HeadlessIdentityCache::default()),
        Arc::clone(&repo),
        sealing,
        proxies,
        root.clone(),
    ));
    let cancel = CancellationToken::new();

    let handle = launcher
        .launch_automation(
            LaunchSpec {
                account_id: "r5-sel".into(),
                operation_id: None,
                purpose: "selector-check".into(),
                effective_source: Some("manual".into()),
                user_data_dir: root.join("profile"),
                headless: true,
                engine: BrowserEngine::Chrome,
                environment_mode: "auto".into(),
                locale: Some("en-US".into()),
                timezone_id: Some("UTC".into()),
                proxy: LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                },
                environment_snapshot: None,
                enable_network: false,
            },
            &cancel,
        )
        .await
        .unwrap();

    // Case 1: 仅 sendButton 失配但页面支持回车提交
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port}/enter-only"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    let page_degraded = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        false,
        &cancel,
    )
    .await
    .unwrap();
    assert!(
        page_degraded.ok,
        "输入框可写可清且仅 sendButton 失配时只读自检应判 ok=true：{page_degraded:?}"
    );
    assert_eq!(page_degraded.status, "degraded");
    assert_eq!(page_degraded.groups["sendButton"].status, "failed");
    assert_eq!(enter_submissions.load(Ordering::SeqCst), 0);

    let deep_enter = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        true,
        &cancel,
    )
    .await
    .unwrap();
    assert!(
        deep_enter.ok,
        "同页深度自检应通过回车提交成功：{deep_enter:?}"
    );
    assert_eq!(deep_enter.status, "degraded");
    assert_eq!(enter_submissions.load(Ordering::SeqCst), 1);

    // Case 2: 旧回复命中索引 0，新回复仅命中索引 1
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port}/old-primary-new-fallback"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    let fallback_reply = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        true,
        &cancel,
    )
    .await
    .unwrap();
    assert!(fallback_reply.ok);
    assert_eq!(fallback_reply.status, "degraded");
    assert_eq!(fallback_submissions.load(Ordering::SeqCst), 1);
    assert_eq!(fallback_reply.groups["assistantMessage"].status, "fallback");
    assert_eq!(
        fallback_reply.groups["assistantMessage"].matched_index,
        Some(1)
    );
    assert_eq!(
        fallback_reply.groups["assistantMessage"].matched.as_deref(),
        Some("[data-turn='assistant']")
    );

    // Case 3: 输入框 1.2 秒后异步渲染，首次只读自检应等待就绪并通过
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port}/async-composer"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    let async_report = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        false,
        &cancel,
    )
    .await
    .unwrap();
    assert!(
        async_report.ok,
        "1.2s 后异步显示的输入框不应误报 failed：{async_report:?}"
    );
    assert_eq!(async_report.status, "ok");
    assert_eq!(async_report.groups["composer"].status, "ok");
    assert_eq!(async_report.groups["composer"].matched_index, Some(0));
    assert_eq!(async_report.groups["sendButton"].status, "ok");

    handle.close("r5-done").await;
    runs.close_all("r5-done").await;
    assert!(runs.list().active.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// 第六轮复审真实 Chrome 回归：
/// 1) 自动重登在 `account_plans` 写入失败时必须将账号计入 `failures`（而非 `succeeded=1`），同时保留已核实的会话状态；
/// 2) `NetworkCollector::start_streaming` 在多次大体积 `/v2/hme/list` 同步后向订阅者完整派发，不在内部持续堆积响应体。
#[tokio::test]
async fn real_chrome_round6_relogin_token_save_failure_and_streaming_collector() {
    if find_chrome_executable().is_err() {
        eprintln!("未检测到 Chrome/Edge，跳过 P3b 第六轮真实 Chrome 回归");
        return;
    }

    use keeper_core::browser::{
        relogin_accounts_batch, AccountLockRegistry, InspectAccountContext, OpenPageManager,
    };
    use keeper_core::cdp::NetworkCollector;
    use keeper_core::dto::CreateAccountInput;
    use keeper_core::storage::repository::OpenOptions;

    let root = std::env::temp_dir().join(format!("p3b-r6-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("config")).unwrap();
    let db_path = root.join("keeper.sqlite");
    let repo = Arc::new(Mutex::new(
        KeeperRepository::open(&OpenOptions::new(db_path.clone())).unwrap(),
    ));
    let sealing = SealingBox::from_master_key(&MasterKey::generate());
    let (events_tx, _) = broadcast::channel(128);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
    let locks = Arc::new(AccountLockRegistry::new());
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        root.clone(),
        root.clone(),
        root.clone(),
    ));
    let launcher = Arc::new(BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::new(HeadlessIdentityCache::default()),
        Arc::clone(&repo),
        sealing.clone(),
        Arc::clone(&proxies),
        root.clone(),
    ));
    let open_pages = Arc::new(OpenPageManager::new(
        Arc::clone(&repo),
        sealing.clone(),
        Arc::clone(&locks),
        Arc::clone(&runs),
        Arc::clone(&launcher),
        events_tx.clone(),
        root.clone(),
        root.clone(),
    ));
    let inbox = SharedInboxRegistry::new();

    // 本地服务同时提供 ChatGPT 鉴权接口与大响应体 `/v2/hme/list`
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let large_list = format!(
            "{{\"success\":true,\"result\":{{\"hmeEmails\":[{{\"anonymousId\":\"id-1\",\"hme\":\"a@icloud.com\",\"label\":\"L\",\"note\":\"{}\",\"isActive\":true,\"createTimestamp\":1700000000000}}]}}}}",
            "x".repeat(64 * 1024)
        );
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let list_body = large_list.clone();
            tokio::spawn(async move {
                let Some((_method, path, _body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let base = path.split('?').next().unwrap_or(&path);
                match base {
                    "/home" => {
                        write_http(
                            &mut stream,
                            "200 OK",
                            "text/html; charset=utf-8",
                            "",
                            "<!doctype html><html><body><main>Authed Home</main></body></html>",
                        )
                        .await;
                    }
                    "/api/auth/session" => {
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"user":{"email":"tokfail@example.com","name":"TokFail"},"accessToken":"tok-fresh-r6"}"#,
                        )
                        .await;
                    }
                    "/backend-api/me" => {
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"id":"u-r6","email":"tokfail@example.com"}"#,
                        )
                        .await;
                    }
                    "/v2/hme/list" => {
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "Cache-Control: no-store\r\n",
                            &list_body,
                        )
                        .await;
                    }
                    _ => {
                        write_http(&mut stream, "404 Not Found", "text/plain", "", "not found")
                            .await;
                    }
                }
            });
        }
    });

    std::fs::write(
        root.join("config").join("selectors.json"),
        serde_json::to_string(&json!({
            "url": format!("http://127.0.0.1:{port}/home"),
            "composer": ["#prompt-textarea"],
            "sendButton": ["button[data-testid='send-button']"],
            "stopButton": ["button[data-testid='stop-button']"],
            "assistantMessage": ["[data-message-author-role='assistant']"]
        }))
        .unwrap(),
    )
    .unwrap();

    let acc_id = {
        let mut r = repo.lock().unwrap();
        let acc = r
            .create_account(
                &CreateAccountInput {
                    note: Some("r6-token".into()),
                    ..Default::default()
                },
                &sealing,
            )
            .unwrap();
        r.update_account_profile_identity(&acc.id, Some("tokfail@example.com"), None)
            .unwrap();
        r.save_account_credentials(&sealing, &acc.id, Some("pass-r6"), None)
            .unwrap();
        acc.id
    };

    // Case 1: 触发器仅拒绝 account_plans 写入 -> relogin_accounts_batch 必须计为失败，同时保留已核实的 ok 会话态
    let fault_conn = rusqlite::Connection::open(&db_path).unwrap();
    fault_conn
        .execute_batch(
            "CREATE TRIGGER block_r6_token_insert BEFORE INSERT ON account_plans \
             BEGIN SELECT RAISE(ABORT, 'injected token write failure'); END;",
        )
        .unwrap();

    let ctx = InspectAccountContext {
        repo: &repo,
        sealing: &sealing,
        proxies: &proxies,
        inbox_registry: &inbox,
        locks: &locks,
        launcher: &launcher,
        open_pages: &open_pages,
        events_tx: &events_tx,
        data_dir: &root,
        resource_root: &root,
    };
    let cancel = CancellationToken::new();

    let failed_batch = relogin_accounts_batch(
        &ctx,
        std::slice::from_ref(&acc_id),
        None,
        false,
        Some(true),
        None,
        &cancel,
        |_, _, _, _| {},
    )
    .await
    .unwrap();
    assert_eq!(
        failed_batch.succeeded, 0,
        "令牌落库失败绝不能计入成功：{failed_batch:?}"
    );
    assert_eq!(failed_batch.failures.len(), 1);
    assert!(
        failed_batch.failures[0]
            .detail
            .contains("保存 accessToken 失败"),
        "失败原因应明确指出保存 accessToken 失败：{failed_batch:?}"
    );
    {
        let r = repo.lock().unwrap();
        let st = r.get_account_status(&acc_id).unwrap().unwrap();
        assert_eq!(
            st.state.as_deref(),
            Some("ok"),
            "已核实的浏览器会话状态应保留"
        );
        assert!(
            r.read_access_token(&sealing, &acc_id).unwrap().is_none(),
            "写库被拒绝时不应存在已保存令牌"
        );
    }

    // 移除触发器后重试：应成功且令牌落库
    fault_conn
        .execute_batch("DROP TRIGGER block_r6_token_insert;")
        .unwrap();
    drop(fault_conn);

    let ok_batch = relogin_accounts_batch(
        &ctx,
        std::slice::from_ref(&acc_id),
        None,
        false,
        Some(true),
        None,
        &cancel,
        |_, _, _, _| {},
    )
    .await
    .unwrap();
    assert_eq!(ok_batch.succeeded, 1, "移除故障后应成功：{ok_batch:?}");
    assert!(ok_batch.failures.is_empty());
    {
        let r = repo.lock().unwrap();
        assert_eq!(
            r.read_access_token(&sealing, &acc_id).unwrap().as_deref(),
            Some("tok-fresh-r6")
        );
    }

    // Case 2: 流式 NetworkCollector 连续拉取 15 次 64KiB 列表响应，订阅者全量收到而采集器内部不累积历史响应体
    let stream_handle = launcher
        .launch_automation(
            LaunchSpec {
                account_id: "r6-stream".into(),
                operation_id: None,
                purpose: "icloud".into(),
                effective_source: Some("manual".into()),
                user_data_dir: root.join("profile-stream"),
                headless: true,
                engine: BrowserEngine::Chrome,
                environment_mode: "auto".into(),
                locale: Some("en-US".into()),
                timezone_id: Some("UTC".into()),
                proxy: LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                },
                environment_snapshot: None,
                enable_network: true,
            },
            &cancel,
        )
        .await
        .unwrap();

    let collector = NetworkCollector::start_streaming(stream_handle.client.clone(), |url| {
        url.contains("/v2/hme/list")
    });
    let mut rx = collector.subscribe();

    stream_handle
        .client
        .navigate_and_wait(
            &stream_handle.primary_session_id,
            &format!("http://127.0.0.1:{port}/home"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();

    let count_target = 15usize;
    stream_handle
        .client
        .evaluate(
            &stream_handle.primary_session_id,
            &format!(
                "(async () => {{ let ok = 0; for (let i = 0; i < {count_target}; i++) {{ const t = await (await fetch('/v2/hme/list?dsid=98765&n=' + i)).text(); if (t.length > 65536) ok++; }} return ok; }})()"
            ),
            true,
            Duration::from_secs(20),
            &cancel,
        )
        .await
        .unwrap();

    let mut received = 0usize;
    let deadline = Instant::now() + Duration::from_secs(10);
    while received < count_target && Instant::now() < deadline {
        if let Ok(Ok(ex)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            assert!(
                ex.body.as_deref().unwrap_or("").len() > 64 * 1024,
                "流式订阅者应完整收到每次列表响应体"
            );
            received += 1;
        }
    }
    assert_eq!(received, count_target);
    assert_eq!(
        collector.len(),
        0,
        "流式采集器不应在内部保留任何已派发的历史列表响应体"
    );
    assert!(collector.snapshot().is_empty());

    drop(collector);
    stream_handle.close("r6-stream-done").await;
    runs.close_all("r6-done").await;
    assert!(runs.list().active.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// 第七轮复审真实 Chrome 回归：
/// 1) 发送后在本轮用户消息之前重新挂载历史回复、延迟后才在用户消息之后追加新回复 -> 仅返回真正的新回复且仅提交 1 次；
/// 2) 无停止按钮/流式标记时，两段正文间隔 4.4s 追加 -> 遵循 5s 兜底稳定期返回完整正文，不提前截断；
/// 3) 保留另一个 Chrome 标签并关闭对话标签 -> `send_prompt` 立即返回 `PAGE_CLOSED` 而非等到 120s 超时。
#[tokio::test]
async fn real_chrome_round7_chat_history_before_user_quiet_stream_and_tab_close() {
    if find_chrome_executable().is_err() {
        eprintln!("未检测到 Chrome/Edge，跳过 P3b 第七轮真实 Chrome 回归");
        return;
    }

    let root = std::env::temp_dir().join(format!("p3b-r7-chat-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let selectors = SelectorsConfig::load(&root, repo_root);

    let history_subs = Arc::new(AtomicUsize::new(0));
    let quiet_subs = Arc::new(AtomicUsize::new(0));
    let close_subs = Arc::new(AtomicUsize::new(0));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let history_subs_srv = Arc::clone(&history_subs);
    let quiet_subs_srv = Arc::clone(&quiet_subs);
    let close_subs_srv = Arc::clone(&close_subs);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let history_subs = Arc::clone(&history_subs_srv);
            let quiet_subs = Arc::clone(&quiet_subs_srv);
            let close_subs = Arc::clone(&close_subs_srv);
            tokio::spawn(async move {
                let Some((method, path, _body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let base = path.split('?').next().unwrap_or(&path);
                match (method.as_str(), base) {
                    ("GET", "/history-before-user") => {
                        let html = r#"<!doctype html><html><body>
                            <div id="thread"></div>
                            <textarea id="prompt-textarea" style="width:320px;height:60px;"></textarea>
                            <button type="button" data-testid="send-button">Send</button>
                            <script>
                            const ta = document.getElementById('prompt-textarea');
                            const btn = document.querySelector("[data-testid='send-button']");
                            const thread = document.getElementById('thread');
                            btn.addEventListener('click', () => {
                                const txt = ta.value.trim();
                                if (!txt) return;
                                ta.value = '';
                                fetch('/api/sub-history', { method: 'POST', body: txt });
                                // 先在本轮用户消息之前重新挂载历史旧回复，5.5 秒后才在用户消息之后追加真正的新答案
                                const oldReply = document.createElement('div');
                                oldReply.setAttribute('data-message-author-role', 'assistant');
                                oldReply.setAttribute('data-message-id', 'hist-old-1');
                                oldReply.innerHTML = '<div class="markdown">previous turn answer</div>';
                                thread.appendChild(oldReply);

                                const u = document.createElement('div');
                                u.setAttribute('data-message-author-role', 'user');
                                u.setAttribute('data-message-id', 'cur-user-1');
                                u.textContent = txt;
                                thread.appendChild(u);

                                setTimeout(() => {
                                    const fresh = document.createElement('div');
                                    fresh.setAttribute('data-message-author-role', 'assistant');
                                    fresh.setAttribute('data-message-id', 'cur-answer-1');
                                    fresh.innerHTML = '<div class="markdown">true current answer</div>';
                                    thread.appendChild(fresh);
                                }, 5500);
                            });
                            </script>
                        </body></html>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    ("POST", "/api/sub-history") => {
                        history_subs.fetch_add(1, Ordering::SeqCst);
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/quiet-stream") => {
                        let html = r#"<!doctype html><html><body>
                            <div id="thread"></div>
                            <textarea id="prompt-textarea" style="width:320px;height:60px;"></textarea>
                            <button type="button" data-testid="send-button">Send</button>
                            <script>
                            const ta = document.getElementById('prompt-textarea');
                            const btn = document.querySelector("[data-testid='send-button']");
                            const thread = document.getElementById('thread');
                            btn.addEventListener('click', () => {
                                const txt = ta.value.trim();
                                if (!txt) return;
                                ta.value = '';
                                fetch('/api/sub-quiet', { method: 'POST', body: txt });
                                const u = document.createElement('div');
                                u.setAttribute('data-message-author-role', 'user');
                                u.setAttribute('data-message-id', 'q-user-1');
                                u.textContent = txt;
                                thread.appendChild(u);

                                // 无停止按钮且无 streaming 标记：先输出第一段，4.4 秒后再向同一节点追加尾段
                                setTimeout(() => {
                                    const a = document.createElement('div');
                                    a.setAttribute('data-message-author-role', 'assistant');
                                    a.setAttribute('data-message-id', 'q-reply-1');
                                    a.innerHTML = '<div class="markdown" id="q-md">first fragment</div>';
                                    thread.appendChild(a);
                                    setTimeout(() => {
                                        document.getElementById('q-md').textContent = 'first fragment plus final fragment';
                                    }, 4400);
                                }, 150);
                            });
                            </script>
                        </body></html>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    ("POST", "/api/sub-quiet") => {
                        quiet_subs.fetch_add(1, Ordering::SeqCst);
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/never-reply") => {
                        let html = r#"<!doctype html><html><body>
                            <div id="thread"></div>
                            <textarea id="prompt-textarea" style="width:320px;height:60px;"></textarea>
                            <button type="button" data-testid="send-button">Send</button>
                            <script>
                            const ta = document.getElementById('prompt-textarea');
                            const btn = document.querySelector("[data-testid='send-button']");
                            const thread = document.getElementById('thread');
                            btn.addEventListener('click', () => {
                                const txt = ta.value.trim();
                                if (!txt) return;
                                ta.value = '';
                                fetch('/api/sub-close', { method: 'POST', body: txt });
                                const u = document.createElement('div');
                                u.setAttribute('data-message-author-role', 'user');
                                u.textContent = txt;
                                thread.appendChild(u);
                            });
                            </script>
                        </body></html>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    ("POST", "/api/sub-close") => {
                        close_subs.fetch_add(1, Ordering::SeqCst);
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    _ => {
                        write_http(&mut stream, "404 Not Found", "text/plain", "", "not found")
                            .await;
                    }
                }
            });
        }
    });

    let repo = Arc::new(Mutex::new(
        KeeperRepository::open_in_memory(Some("p3b-r7")).unwrap(),
    ));
    let (events_tx, _) = broadcast::channel(64);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx));
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        root.clone(),
        root.clone(),
        root.clone(),
    ));
    let sealing = SealingBox::from_master_key(&MasterKey::generate());
    let launcher = Arc::new(BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::new(HeadlessIdentityCache::default()),
        Arc::clone(&repo),
        sealing,
        proxies,
        root.clone(),
    ));
    let cancel = CancellationToken::new();

    let handle = launcher
        .launch_automation(
            LaunchSpec {
                account_id: "r7-chat".into(),
                operation_id: None,
                purpose: "chat".into(),
                effective_source: Some("manual".into()),
                user_data_dir: root.join("profile"),
                headless: true,
                engine: BrowserEngine::Chrome,
                environment_mode: "auto".into(),
                locale: Some("en-US".into()),
                timezone_id: Some("UTC".into()),
                proxy: LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                },
                environment_snapshot: None,
                enable_network: false,
            },
            &cancel,
        )
        .await
        .unwrap();

    // Case 1: 本轮用户消息之前重新挂载的历史旧回复绝不能被记作本轮答案
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port}/history-before-user"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    let hist_out = send_prompt(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        "this turn question",
        &SendPromptOptions {
            timeout_ms: 25_000,
            pre_send_pause_ms: Some(100),
            ..SendPromptOptions::default()
        },
        &cancel,
    )
    .await
    .expect("应忽略本轮问题前的历史回复并等到真正的新答案");
    assert_eq!(hist_out.reply, "true current answer");
    assert_eq!(hist_out.reply_id.as_deref(), Some("cur-answer-1"));
    assert_eq!(history_subs.load(Ordering::SeqCst), 1);

    // Case 2: 无停止按钮/流式标记时，间隔 4.4s 追加正文必须等满 5s 兜底稳定期并返回完整答案
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port}/quiet-stream"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    let quiet_out = send_prompt(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        "quiet stream question",
        &SendPromptOptions {
            timeout_ms: 25_000,
            pre_send_pause_ms: Some(100),
            ..SendPromptOptions::default()
        },
        &cancel,
    )
    .await
    .expect("无生成指示时应等待 5s 稳定期并拿到完整流式正文");
    assert_eq!(quiet_out.reply, "first fragment plus final fragment");
    assert_eq!(quiet_subs.load(Ordering::SeqCst), 1);

    // Case 3: 保留另一个 Chrome 标签，提交后关闭对话标签 -> 立即返回 PAGE_CLOSED（绝不等满 120s 超时）
    handle
        .client
        .send(
            "Target.createTarget",
            json!({ "url": "about:blank" }),
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let _ = handle
        .client
        .send(
            "Page.bringToFront",
            json!({}),
            Some(&handle.primary_session_id),
            Duration::from_secs(5),
        )
        .await;
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port}/never-reply"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();

    let closer_client = handle.client.clone();
    let closer_target_id = handle.primary_target_id.clone();
    let close_subs_watch = Arc::clone(&close_subs);
    let close_tab_task = tokio::spawn(async move {
        for _ in 0..100 {
            if close_subs_watch.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(close_subs_watch.load(Ordering::SeqCst) >= 1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = closer_client
            .send(
                "Target.closeTarget",
                json!({ "targetId": closer_target_id }),
                None,
                Duration::from_secs(5),
            )
            .await;
    });

    let started = Instant::now();
    let tab_closed_err = send_prompt(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &selectors,
        "close my tab",
        &SendPromptOptions {
            timeout_ms: 120_000,
            pre_send_pause_ms: Some(100),
            ..SendPromptOptions::default()
        },
        &cancel,
    )
    .await
    .expect_err("关闭对话标签后必须立即失败");
    close_tab_task.await.unwrap();
    assert_eq!(tab_closed_err.code, "PAGE_CLOSED");
    assert!(
        handle.client.is_connected(),
        "保留另一标签时 Chrome 进程连接仍应在线"
    );
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "关闭对话标签必须立即返回 PAGE_CLOSED，实际耗时 {:?}",
        started.elapsed()
    );

    handle.close("r7-done").await;
    runs.close_all("r7-done").await;
    assert!(runs.list().active.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// 第八轮复审真实 Chrome 回归：
/// 1) 上一轮仍在生成（可见 stopButton）且输入框已有草稿时，`send_prompt` 直接返回 `CHAT_BUSY`，保留原草稿且 0 次提交；
/// 2) `check_selectors_for_account` 在健康检查返回 `unknown` 时保留已确认状态与令牌，返回 `reauth`（401 令牌失效）时同步写库并清除旧令牌、发布 `accountStatus.changed`；
/// 3) `probe_selectors` 正确探测 `loginIndicators` 的全部失配（degraded）、回退索引 1（degraded）和主选择器命中（ok），且零提交。
#[tokio::test]
async fn real_chrome_round8_chat_busy_selector_reauth_and_login_indicators() {
    if find_chrome_executable().is_err() {
        eprintln!("未检测到 Chrome/Edge，跳过 P3b 第八轮真实 Chrome 回归");
        return;
    }

    use keeper_core::browser::{
        check_selectors_for_account, AccountLockRegistry, AccountStatusRecord, OpenPageManager,
        RunAccountContext,
    };
    use keeper_core::dto::CreateAccountInput;

    let root = std::env::temp_dir().join(format!("p3b-r8-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("config")).unwrap();
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let base_selectors = SelectorsConfig::load(&root, repo_root);

    let busy_subs = Arc::new(AtomicUsize::new(0));
    let probe_subs = Arc::new(AtomicUsize::new(0));
    let me_mode = Arc::new(Mutex::new("unknown".to_string()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let busy_subs_srv = Arc::clone(&busy_subs);
    let probe_subs_srv = Arc::clone(&probe_subs);
    let me_mode_srv = Arc::clone(&me_mode);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let busy_subs = Arc::clone(&busy_subs_srv);
            let probe_subs = Arc::clone(&probe_subs_srv);
            let me_mode = Arc::clone(&me_mode_srv);
            tokio::spawn(async move {
                let Some((method, path, _body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let base = path.split('?').next().unwrap_or(&path);
                match (method.as_str(), base) {
                    ("GET", "/busy-chat") => {
                        let html = r#"<!doctype html><html><body>
                            <div id="thread">
                                <div data-message-author-role="assistant" data-message-id="old-a">
                                    <div class="markdown" id="old-md">Still streaming...</div>
                                </div>
                            </div>
                            <textarea id="prompt-textarea" style="width:320px;height:60px;">keep my draft</textarea>
                            <button type="button" data-testid="stop-button" id="stop-btn">Stop</button>
                            <script>
                            const ta = document.getElementById('prompt-textarea');
                            ta.addEventListener('keydown', (e) => {
                                if (e.key === 'Enter' && !e.shiftKey) {
                                    e.preventDefault();
                                    fetch('/api/sub-busy', { method: 'POST', body: ta.value });
                                }
                            });
                            setTimeout(() => {
                                document.getElementById('old-md').textContent = 'Completed previous turn';
                                document.getElementById('stop-btn').style.display = 'none';
                            }, 800);
                            </script>
                        </body></html>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    ("POST", "/api/sub-busy") => {
                        busy_subs.fetch_add(1, Ordering::SeqCst);
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/probe-page") => {
                        let html = r#"<!doctype html><html><body>
                            <textarea id="prompt-textarea" style="width:320px;height:60px;"></textarea>
                            <button type="button" data-testid="send-button" id="send-btn">Send</button>
                            <script>
                            document.getElementById('send-btn').addEventListener('click', () => {
                                fetch('/api/sub-probe', { method: 'POST', body: 'sent' });
                            });
                            </script>
                        </body></html>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    ("POST", "/api/sub-probe") => {
                        probe_subs.fetch_add(1, Ordering::SeqCst);
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/api/auth/session") => {
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"user":{"email":"r8@example.com","name":"R8"},"accessToken":"tok-stale-r8"}"#,
                        )
                        .await;
                    }
                    ("GET", "/backend-api/me") => {
                        let mode = me_mode.lock().unwrap().clone();
                        if mode == "reauth" {
                            write_http(
                                &mut stream,
                                "401 Unauthorized",
                                "application/json",
                                "",
                                r#"{"detail":"Your authentication token has been invalidated"}"#,
                            )
                            .await;
                        } else {
                            write_http(
                                &mut stream,
                                "503 Service Unavailable",
                                "text/plain",
                                "",
                                "temporary upstream error",
                            )
                            .await;
                        }
                    }
                    _ => {
                        write_http(&mut stream, "404 Not Found", "text/plain", "", "not found")
                            .await;
                    }
                }
            });
        }
    });

    let repo = Arc::new(Mutex::new(
        KeeperRepository::open_in_memory(Some("p3b-r8")).unwrap(),
    ));
    let sealing = SealingBox::from_master_key(&MasterKey::generate());
    let (events_tx, mut events_rx) = broadcast::channel(128);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
    let locks = Arc::new(AccountLockRegistry::new());
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        root.clone(),
        root.clone(),
        root.clone(),
    ));
    let launcher = Arc::new(BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::new(HeadlessIdentityCache::default()),
        Arc::clone(&repo),
        sealing.clone(),
        Arc::clone(&proxies),
        root.clone(),
    ));
    let open_pages = Arc::new(OpenPageManager::new(
        Arc::clone(&repo),
        sealing.clone(),
        Arc::clone(&locks),
        Arc::clone(&runs),
        Arc::clone(&launcher),
        events_tx.clone(),
        root.clone(),
        root.clone(),
    ));
    let cancel = CancellationToken::new();

    // Case 1 & Case 3: 在同一个受管 Chrome 中验证 CHAT_BUSY 与 loginIndicators 探测
    let handle = launcher
        .launch_automation(
            LaunchSpec {
                account_id: "r8-direct".into(),
                operation_id: None,
                purpose: "chat".into(),
                effective_source: Some("manual".into()),
                user_data_dir: root.join("profile-direct"),
                headless: true,
                engine: BrowserEngine::Chrome,
                environment_mode: "auto".into(),
                locale: Some("en-US".into()),
                timezone_id: Some("UTC".into()),
                proxy: LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                },
                environment_snapshot: None,
                enable_network: false,
            },
            &cancel,
        )
        .await
        .unwrap();

    // Case 1: 上一轮仍在生成 -> 立即返回 CHAT_BUSY，草稿保留，0 次提交
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port}/busy-chat"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();
    let busy_err = send_prompt(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &base_selectors,
        "brand new question",
        &SendPromptOptions {
            timeout_ms: 15_000,
            pre_send_pause_ms: Some(50),
            ..SendPromptOptions::default()
        },
        &cancel,
    )
    .await
    .expect_err("上一轮仍在生成时必须拒绝发送并返回 CHAT_BUSY");
    assert_eq!(busy_err.code, "CHAT_BUSY");
    assert_eq!(busy_subs.load(Ordering::SeqCst), 0);
    let draft_after = handle
        .client
        .evaluate(
            &handle.primary_session_id,
            "document.getElementById('prompt-textarea').value",
            false,
            Duration::from_secs(5),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        draft_after.as_str(),
        Some("keep my draft"),
        "CHAT_BUSY 返回时不得覆盖输入框原有草稿"
    );

    // Case 3: loginIndicators 全部失配 / 回退索引 1 / 主选择器索引 0
    handle
        .client
        .navigate_and_wait(
            &handle.primary_session_id,
            &format!("http://127.0.0.1:{port}/probe-page"),
            WaitUntil::DomContentLoaded,
            Duration::from_secs(15),
            &cancel,
        )
        .await
        .unwrap();

    let mut sel_miss = base_selectors.clone();
    sel_miss.login_indicators = vec![".nonexistent-a".into(), ".nonexistent-b".into()];
    let rep_miss = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &sel_miss,
        false,
        &cancel,
    )
    .await
    .unwrap();
    assert!(rep_miss.ok);
    assert_eq!(rep_miss.status, "degraded");
    assert_eq!(rep_miss.groups["loginIndicators"].status, "failed");
    assert!(rep_miss.groups["loginIndicators"].matched.is_none());

    let mut sel_fb = base_selectors.clone();
    sel_fb.login_indicators = vec![".nonexistent-a".into(), "#prompt-textarea".into()];
    let rep_fb = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &sel_fb,
        false,
        &cancel,
    )
    .await
    .unwrap();
    assert!(rep_fb.ok);
    assert_eq!(rep_fb.status, "degraded");
    assert_eq!(rep_fb.groups["loginIndicators"].status, "fallback");
    assert_eq!(rep_fb.groups["loginIndicators"].matched_index, Some(1));
    assert_eq!(
        rep_fb.groups["loginIndicators"].matched.as_deref(),
        Some("#prompt-textarea")
    );

    let mut sel_ok = base_selectors.clone();
    sel_ok.login_indicators = vec!["#prompt-textarea".into(), ".other".into()];
    let rep_ok = probe_selectors(
        &handle.client,
        &handle.primary_session_id,
        &root,
        &sel_ok,
        false,
        &cancel,
    )
    .await
    .unwrap();
    assert!(rep_ok.ok);
    assert_eq!(rep_ok.status, "ok");
    assert_eq!(rep_ok.groups["loginIndicators"].status, "ok");
    assert_eq!(rep_ok.groups["loginIndicators"].matched_index, Some(0));
    assert_eq!(probe_subs.load(Ordering::SeqCst), 0);

    handle.close("r8-direct-done").await;

    // Case 2: check_selectors_for_account 持久化健康观测（unknown 保留确认态与令牌；reauth 落库并清旧令牌且发事件）
    std::fs::write(
        root.join("config").join("selectors.json"),
        serde_json::to_string(&json!({
            "url": format!("http://127.0.0.1:{port}/probe-page"),
            "loginIndicators": ["#prompt-textarea"],
            "composer": ["#prompt-textarea"],
            "sendButton": ["button[data-testid='send-button']"],
            "stopButton": ["button[data-testid='stop-button']"],
            "assistantMessage": ["[data-message-author-role='assistant']"]
        }))
        .unwrap(),
    )
    .unwrap();

    let acc_id = {
        let mut r = repo.lock().unwrap();
        let acc = r
            .create_account(
                &CreateAccountInput {
                    note: Some("r8-health".into()),
                    ..Default::default()
                },
                &sealing,
            )
            .unwrap();
        r.update_account_profile_identity(&acc.id, Some("r8@example.com"), Some("R8"))
            .unwrap();
        r.save_account_status(
            &acc.id,
            &AccountStatusRecord {
                state: Some("ok".into()),
                confirmed_state: Some("ok".into()),
                last_check_state: Some("ok".into()),
                email: Some("r8@example.com".into()),
                ..Default::default()
            },
        )
        .unwrap();
        r.save_access_token_for_email(&sealing, &acc.id, "r8@example.com", "tok-stale-r8")
            .unwrap();
        acc.id
    };

    let ctx = RunAccountContext {
        repo: &repo,
        sealing: &sealing,
        launcher: &launcher,
        locks: &locks,
        open_pages: &open_pages,
        events_tx: &events_tx,
        data_dir: &root,
        resource_root: &root,
    };

    // 2a. unknown（503）：返回错误，但保留原确认态 ok 与已保存令牌
    while events_rx.try_recv().is_ok() {}
    *me_mode.lock().unwrap() = "unknown".into();
    let unk_err = check_selectors_for_account(&ctx, &acc_id, false, None, &cancel).await;
    assert!(unk_err.is_err());
    {
        let r = repo.lock().unwrap();
        let st = r.get_account_status(&acc_id).unwrap().unwrap();
        assert_eq!(st.confirmed_state.as_deref(), Some("ok"));
        assert_eq!(st.last_check_state.as_deref(), Some("unknown"));
        assert_eq!(
            r.read_access_token(&sealing, &acc_id).unwrap().as_deref(),
            Some("tok-stale-r8"),
            "unknown 不应清除已保存令牌"
        );
    }

    // 2b. reauth（401 invalidated）：返回错误，状态更新为 reauth，旧令牌被清除，且发出 accountStatus.changed 事件
    while events_rx.try_recv().is_ok() {}
    *me_mode.lock().unwrap() = "reauth".into();
    let reauth_err = check_selectors_for_account(&ctx, &acc_id, false, None, &cancel).await;
    assert!(reauth_err.is_err());
    {
        let r = repo.lock().unwrap();
        let st = r.get_account_status(&acc_id).unwrap().unwrap();
        assert_eq!(st.state.as_deref(), Some("reauth"));
        assert_eq!(st.confirmed_state.as_deref(), Some("reauth"));
        assert!(
            r.read_access_token(&sealing, &acc_id).unwrap().is_none(),
            "确认 reauth 后必须清除失效旧令牌"
        );
    }
    let mut saw_status_reauth_evt = false;
    while let Ok(evt) = events_rx.try_recv() {
        if evt.name == "accountStatus.changed"
            && evt.payload.get("id").and_then(Value::as_str) == Some(acc_id.as_str())
            && evt.payload.get("state").and_then(Value::as_str) == Some("reauth")
        {
            saw_status_reauth_evt = true;
        }
    }
    assert!(
        saw_status_reauth_evt,
        "自检观测到 reauth 后必须发布 accountStatus.changed 事件"
    );

    runs.close_all("r8-done").await;
    assert!(runs.list().active.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// 第十轮复审真实 Chrome 回归：
/// 1) 多轮对话首答使用旧版无括号 `下一个问题：什么是覆盖索引？` -> 实际发送 2 轮，第二轮问题准确提取且历史记录 2 轮；
/// 2) 双源 OOPIF iCloud `/v2/hme/generate` 返回 HTTP 429 + `Retry-After: 300` -> 立即中止创建、零 `reserve`、保留空 `pendingCreate` 并设置 5 分钟冷却；
/// 3) IMAP 收码期间保留另一空白标签并仅关闭登录标签 -> 迅速中止释放外层调用并清理当前 waiter，保留共享邮箱中的兄弟 waiter。
#[tokio::test]
async fn real_chrome_round10_legacy_next_question_generate_429_and_relogin_tab_close() {
    if find_chrome_executable().is_err() {
        eprintln!("未检测到 Chrome/Edge，跳过 P3b 第十轮真实 Chrome 回归");
        return;
    }

    use keeper_core::browser::{
        run_account_once, AccountLockRegistry, OpenPageManager, RunAccountContext,
    };
    use keeper_core::dto::{ConversationSetInput, CreateAccountInput};
    use keeper_core::mail::{ImapConfig, WaitOtpRequest};
    use std::collections::HashSet;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let root = std::env::temp_dir().join(format!("p3b-r10-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("config")).unwrap();

    let repo = Arc::new(Mutex::new(
        KeeperRepository::open_in_memory(Some("p3b-r10")).unwrap(),
    ));
    let sealing = SealingBox::from_master_key(&MasterKey::generate());
    let (events_tx, _) = broadcast::channel(128);
    let runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
    let locks = Arc::new(AccountLockRegistry::new());
    let proxies = Arc::new(ProxyManager::new(
        Arc::clone(&repo),
        root.clone(),
        root.clone(),
        root.clone(),
    ));
    let launcher = Arc::new(BrowserLauncher::new(
        Arc::clone(&runs),
        Arc::new(HeadlessIdentityCache::default()),
        Arc::clone(&repo),
        sealing.clone(),
        Arc::clone(&proxies),
        root.clone(),
    ));
    let open_pages = Arc::new(OpenPageManager::new(
        Arc::clone(&repo),
        sealing.clone(),
        Arc::clone(&locks),
        Arc::clone(&runs),
        Arc::clone(&launcher),
        events_tx.clone(),
        root.clone(),
        root.clone(),
    ));
    let cancel = CancellationToken::new();

    // Case 1: 多轮对话首答返回旧版 `下一个问题：什么是覆盖索引？` -> 实际发送 2 次，第二轮发该追问
    let sent_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let chat_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let chat_port = chat_listener.local_addr().unwrap().port();
    let sent_srv = Arc::clone(&sent_prompts);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = chat_listener.accept().await else {
                break;
            };
            let sent = Arc::clone(&sent_srv);
            tokio::spawn(async move {
                let Some((method, path, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let base = path.split('?').next().unwrap_or(&path);
                match (method.as_str(), base) {
                    ("GET", "/chat-r10") => {
                        let html = r#"<!doctype html><html><body>
                            <div id="thread"></div>
                            <textarea id="prompt-textarea" style="width:320px;height:60px;"></textarea>
                            <button type="button" data-testid="send-button" id="send-btn">Send</button>
                            <button type="button" data-testid="stop-button" id="stop-btn" style="display:none">Stop</button>
                            <script>
                            const ta = document.getElementById('prompt-textarea');
                            const btn = document.getElementById('send-btn');
                            const stopBtn = document.getElementById('stop-btn');
                            const thread = document.getElementById('thread');
                            let turn = 0;
                            btn.addEventListener('click', () => {
                                const txt = ta.value.trim();
                                if (!txt) return;
                                ta.value = '';
                                turn += 1;
                                const cur = turn;
                                fetch('/api/r10-send', { method: 'POST', body: txt });
                                const u = document.createElement('div');
                                u.setAttribute('data-message-author-role', 'user');
                                u.setAttribute('data-message-id', 'u-' + cur);
                                u.textContent = txt;
                                thread.appendChild(u);
                                stopBtn.style.display = 'inline-block';
                                setTimeout(() => {
                                    const a = document.createElement('div');
                                    a.setAttribute('data-message-author-role', 'assistant');
                                    a.setAttribute('data-message-id', 'a-' + cur);
                                    const md = document.createElement('div');
                                    md.className = 'markdown';
                                    md.textContent = cur === 1
                                        ? 'B+ 树索引能加速查询。\n\n下一个问题：什么是覆盖索引？'
                                        : '覆盖索引是指查询列全部包含在索引叶子节点中。';
                                    a.appendChild(md);
                                    thread.appendChild(a);
                                    stopBtn.style.display = 'none';
                                }, 150);
                            });
                            </script>
                        </body></html>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    ("POST", "/api/r10-send") => {
                        sent.lock().unwrap().push(body);
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"ok":true}"#,
                        )
                        .await;
                    }
                    ("GET", "/api/auth/session") => {
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"user":{"email":"r10@example.com","name":"R10"},"accessToken":"tok-r10"}"#,
                        )
                        .await;
                    }
                    ("GET", "/backend-api/me") => {
                        write_http(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            "",
                            r#"{"id":"u-r10","email":"r10@example.com"}"#,
                        )
                        .await;
                    }
                    ("GET", "/relogin/otp") => {
                        let html = r#"<!doctype html><html><body>
                            <h1>Check your email</h1>
                            <p>Enter the verification code we sent to your inbox.</p>
                            <input name="code" inputmode="numeric" maxlength="6" autocomplete="one-time-code" />
                            <button type="button" id="submit-otp">Continue</button>
                        </body></html>"#;
                        write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", html)
                            .await;
                    }
                    _ => {
                        write_http(&mut stream, "404 Not Found", "text/plain", "", "not found")
                            .await;
                    }
                }
            });
        }
    });

    std::fs::write(
        root.join("config").join("selectors.json"),
        serde_json::to_string(&json!({
            "url": format!("http://127.0.0.1:{chat_port}/chat-r10"),
            "loginIndicators": ["#prompt-textarea"],
            "composer": ["#prompt-textarea"],
            "sendButton": ["button[data-testid='send-button']"],
            "stopButton": ["button[data-testid='stop-button']"],
            "assistantMessage": ["[data-message-author-role='assistant']"]
        }))
        .unwrap(),
    )
    .unwrap();

    let acc_id = {
        let mut r = repo.lock().unwrap();
        let acc = r
            .create_account(
                &CreateAccountInput {
                    note: Some("r10-chat".into()),
                    ..Default::default()
                },
                &sealing,
            )
            .unwrap();
        r.update_account_profile_identity(&acc.id, Some("r10@example.com"), Some("R10"))
            .unwrap();
        r.upsert_conversation(
            "set-r10",
            &ConversationSetInput {
                topic: "数据库索引原理".into(),
                min_rounds: 2,
                max_rounds: 2,
            },
        )
        .unwrap();
        acc.id
    };

    let ctx = RunAccountContext {
        repo: &repo,
        sealing: &sealing,
        launcher: &launcher,
        locks: &locks,
        open_pages: &open_pages,
        events_tx: &events_tx,
        data_dir: &root,
        resource_root: &root,
    };
    let chat_res = run_account_once(&ctx, &acc_id, None, &cancel)
        .await
        .expect("两轮旧版追问格式对话应完整执行");
    assert_eq!(chat_res.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(
        chat_res.get("totalRounds").and_then(Value::as_u64),
        Some(2),
        "首答给出旧版 `下一个问题：` 时应执行完整 2 轮：{chat_res}"
    );
    {
        let prompts = sent_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2, "必须实际提交 2 次：{prompts:?}");
        assert!(
            prompts[1].contains("什么是覆盖索引？"),
            "第二轮问题必须包含从旧版格式提取的追问：{:?}",
            prompts[1]
        );
    }

    // Case 2: 双源 OOPIF iCloud `/v2/hme/generate` 返回 HTTP 429 + Retry-After: 300 -> 零 reserve，进 5 分钟冷却
    let gen_hits = Arc::new(AtomicUsize::new(0));
    let reserve_hits = Arc::new(AtomicUsize::new(0));
    let ic_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ic_port_a = ic_a.local_addr().unwrap().port();
    let ic_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ic_port_b = ic_b.local_addr().unwrap().port();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = ic_a.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let Some((_m, path, _b)) = read_http_request(&mut stream).await else {
                    return;
                };
                if path.starts_with("/icloudplus") {
                    let html = format!(
                        "<!doctype html><html><body><iframe src=\"http://localhost:{ic_port_b}/applications/hidemyemail/\" style=\"width:900px;height:700px;\"></iframe></body></html>"
                    );
                    write_http(&mut stream, "200 OK", "text/html; charset=utf-8", "", &html).await;
                } else {
                    write_http(&mut stream, "404 Not Found", "text/plain", "", "not found").await;
                }
            });
        }
    });

    let gen_srv = Arc::clone(&gen_hits);
    let res_srv = Arc::clone(&reserve_hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = ic_b.accept().await else {
                break;
            };
            let gen_hits = Arc::clone(&gen_srv);
            let res_hits = Arc::clone(&res_srv);
            tokio::spawn(async move {
                let Some((method, path, _body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let base = path.split('?').next().unwrap_or(&path);
                let cors = "Access-Control-Allow-Origin: *\r\nCache-Control: no-store\r\n";
                if base == "/applications/hidemyemail/" {
                    let html = r#"<!doctype html><html><body>
                        <div id="list-ready"></div>
                        <button type="button" id="add-btn" aria-label="添加">+</button>
                        <div id="form-area" style="display:none">
                            <div id="cand-box"></div>
                            <input type="text" placeholder="标签" />
                            <textarea placeholder="备注"></textarea>
                            <button type="button" id="create-btn">创建电子邮件地址</button>
                        </div>
                        <script>
                        window.addEventListener('DOMContentLoaded', () => {
                            fetch('/v2/hme/list?dsid=98765').then(r => r.json()).then(() => {
                                document.getElementById('list-ready').textContent = 'loaded';
                            });
                        });
                        document.getElementById('add-btn').addEventListener('click', () => {
                            document.getElementById('form-area').style.display = 'block';
                            fetch('/v2/hme/generate?dsid=98765', { method: 'POST', body: '{}' });
                        });
                        </script>
                    </body></html>"#;
                    write_http(
                        &mut stream,
                        "200 OK",
                        "text/html; charset=utf-8",
                        cors,
                        html,
                    )
                    .await;
                    return;
                }
                if base == "/v2/hme/list" {
                    let payload = r#"{"success":true,"result":{"hmeEmails":[{"anonymousId":"id-1","hme":"old@icloud.com","label":"G","note":"","isActive":true,"createTimestamp":1700000000000}]}}"#;
                    write_http(&mut stream, "200 OK", "application/json", cors, payload).await;
                    return;
                }
                if base == "/v2/hme/generate" && method == "POST" {
                    gen_hits.fetch_add(1, Ordering::SeqCst);
                    write_http(
                        &mut stream,
                        "429 Too Many Requests",
                        "application/json",
                        "Access-Control-Allow-Origin: *\r\nRetry-After: 300\r\n",
                        r#"{"success":false,"error":{"errorMessage":"rate limited"}}"#,
                    )
                    .await;
                    return;
                }
                if base == "/v2/hme/reserve" && method == "POST" {
                    res_hits.fetch_add(1, Ordering::SeqCst);
                    write_http(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        cors,
                        r#"{"success":true}"#,
                    )
                    .await;
                    return;
                }
                write_http(
                    &mut stream,
                    "404 Not Found",
                    "text/plain",
                    cors,
                    "not found",
                )
                .await;
            });
        }
    });

    let ic_mgr = IcloudAccountWorker::new(IcloudAccountWorkerOptions {
        account_id: ICLOUD_RESOURCE_ID.into(),
        display_name: "默认 iCloud".into(),
        sort_order: 0,
        profile_rel: ICLOUD_PROFILE_REL.into(),
        created_at: 0,
        initial_data: None,
        repo: Arc::clone(&repo),
        browser_runs: Arc::clone(&runs),
        launcher: Arc::clone(&launcher),
        events_tx: events_tx.clone(),
        data_dir: root.clone(),
        endpoints: IcloudEndpointConfig {
            home_url: format!("http://127.0.0.1:{ic_port_a}/icloudplus/"),
            allow_loopback_hme: true,
            profile_dir_override: Some(root.join("icloud-r10-profile")),
        },
        global_config: None,
        background_semaphore: None,
        on_changed: None,
        clock: None,
        browser_factory: None,
    });
    ic_mgr.sync(None).await.expect("首次同步应成功");
    ic_mgr
        .save_config(&json!({
            "enabled": true,
            "mode": "until_limit",
            "batchSize": 5,
            "intervalMinutes": 1,
            "label": "G",
            "note": "",
            "networkMode": "direct"
        }))
        .unwrap();
    let gen_err = ic_mgr.create(None).await;
    assert!(gen_err.is_err(), "generate 429 应中止创建");
    assert_eq!(gen_hits.load(Ordering::SeqCst), 1);
    assert_eq!(reserve_hits.load(Ordering::SeqCst), 0);
    let ic_st = ic_mgr.state();
    assert_eq!(
        ic_st.status, "cooldown",
        "generate 429 必须进入冷却：{ic_st:?}"
    );
    assert!(
        ic_st.pending_email.is_none(),
        "generate 阶段不应遗留 pendingCreate"
    );
    assert!(
        ic_st.cooldown_until.is_some(),
        "generate 429 必须记录 cooldownUntil"
    );
    let cd_ms = ic_mgr
        .snapshot_stored_data()
        .cooldown_until
        .expect("generate 429 必须持久化 cooldown_until");
    let now_now = ic_mgr.now();
    let delta_secs = (cd_ms - now_now) / 1000;
    assert!(
        (240..=360).contains(&delta_secs),
        "Retry-After: 300 冷却应落在约 5 分钟而非 1 小时，实际 {delta_secs}s"
    );
    ic_mgr.shutdown().await;

    // Case 3: IMAP 收码期间保留另一空白标签并仅关闭登录标签 -> 迅速中止并仅清理当前 waiter
    let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let imap_port = imap_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = imap_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let (read_half, mut write_half) = socket.into_split();
                let _ = write_half
                    .write_all(b"* OK [CAPABILITY IMAP4rev1] Mock IMAP ready\r\n")
                    .await;
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    let mut parts = trimmed.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A0");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = write_half
                            .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                            .await;
                    } else if upper.starts_with("LIST ") {
                        let _ = write_half
                            .write_all(
                                format!(
                                    "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST completed\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if upper.starts_with("EXAMINE ") {
                        let _ = write_half
                            .write_all(
                                format!(
                                    "* 0 EXISTS\r\n* OK [UIDVALIDITY 88] ok\r\n* OK [UIDNEXT 1] ok\r\n{tag} OK [READ-ONLY] EXAMINE completed\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if upper.starts_with("UID SEARCH ") {
                        let _ = write_half
                            .write_all(
                                format!("* SEARCH\r\n{tag} OK SEARCH completed\r\n").as_bytes(),
                            )
                            .await;
                    } else if upper.starts_with("LOGOUT") {
                        let _ = write_half
                            .write_all(format!("* BYE\r\n{tag} OK LOGOUT completed\r\n").as_bytes())
                            .await;
                        break;
                    } else {
                        let _ = write_half
                            .write_all(format!("{tag} OK\r\n").as_bytes())
                            .await;
                    }
                }
            });
        }
    });

    let imap_cfg = ImapConfig {
        host: "127.0.0.1".into(),
        port: imap_port,
        tls: false,
        user: "catchall@example.com".into(),
        password: "secret".into(),
    };
    let inbox = SharedInboxRegistry::new();
    let coord = inbox.get_coordinator(&imap_cfg).unwrap();
    let sibling_cancel = CancellationToken::new();
    let sib_coord = Arc::clone(&coord);
    let sib_tok = sibling_cancel.clone();
    let sib_task = tokio::spawn(async move {
        sib_coord
            .wait_for_otp(WaitOtpRequest {
                email: "sibling-r10@example.com".into(),
                after_ms: 0,
                exclude_codes: HashSet::new(),
                timeout: Duration::from_secs(60),
                settle: Duration::from_secs(1),
                cancel: Some(sib_tok),
            })
            .await
    });
    for _ in 0..40 {
        if coord.waiter_count() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(coord.waiter_count(), 1);

    let tab_handle = launcher
        .launch_automation(
            LaunchSpec {
                account_id: "r10-tab-close".into(),
                operation_id: None,
                purpose: "status-check".into(),
                effective_source: Some("manual".into()),
                user_data_dir: root.join("profile-tab"),
                headless: true,
                engine: BrowserEngine::Chrome,
                environment_mode: "auto".into(),
                locale: Some("en-US".into()),
                timezone_id: Some("UTC".into()),
                proxy: LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                },
                environment_snapshot: None,
                enable_network: false,
            },
            &cancel,
        )
        .await
        .unwrap();

    // 保留另一个空白标签，使仅关闭登录标签时整个 Chrome 与 CDP 连接保持在线
    tab_handle
        .client
        .send(
            "Target.createTarget",
            json!({ "url": "about:blank" }),
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let _ = tab_handle
        .client
        .send(
            "Page.bringToFront",
            json!({}),
            Some(&tab_handle.primary_session_id),
            Duration::from_secs(5),
        )
        .await;

    let close_client = tab_handle.client.clone();
    let login_tid = tab_handle.primary_target_id.clone();
    let coord_watch = Arc::clone(&coord);
    let close_tab_task = tokio::spawn(async move {
        for _ in 0..200 {
            if coord_watch.waiter_count() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            coord_watch.waiter_count() >= 2,
            "关闭登录标签前应已进入收码等待"
        );
        let _ = close_client
            .send(
                "Target.closeTarget",
                json!({ "targetId": login_tid }),
                None,
                Duration::from_secs(5),
            )
            .await;
    });

    let started = Instant::now();
    let tab_outcome = auto_relogin_on_session(
        &tab_handle.client,
        &tab_handle.primary_session_id,
        &root,
        Some("tab-close@example.com"),
        &AccountCredentials {
            password: None,
            totp_secret: None,
        },
        Some(&imap_cfg),
        &inbox,
        &AutoReloginConfig {
            home_url: format!("http://127.0.0.1:{chat_port}/chat-r10"),
            login_url: format!("http://127.0.0.1:{chat_port}/relogin/otp"),
            timeout: Duration::from_secs(90),
            force: true,
            skip_initial_check: true,
        },
        &cancel,
    )
    .await;
    close_tab_task.await.unwrap();
    assert!(!tab_outcome.ok);
    assert!(
        tab_outcome
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("浏览器窗口已关闭"),
        "仅关闭登录标签应返回关窗中止：{tab_outcome:?}"
    );
    assert!(
        tab_handle.client.is_connected(),
        "保留另一标签时浏览器 CDP 连接仍应在线"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "仅关闭登录标签必须迅速中止，不应等到 90s 超时，实际耗时 {:?}",
        started.elapsed()
    );
    assert_eq!(
        coord.waiter_count(),
        1,
        "仅关闭登录标签必须清理当前 waiter 并保留共享邮箱兄弟 waiter"
    );

    sibling_cancel.cancel();
    let _ = sib_task.await;
    assert_eq!(coord.waiter_count(), 0);

    tab_handle.close("r10-tab-done").await;
    inbox.dispose_all_sync();
    runs.close_all("r10-done").await;
    assert!(runs.list().active.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}
