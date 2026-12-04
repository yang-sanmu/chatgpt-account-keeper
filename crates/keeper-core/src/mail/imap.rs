//! 基于 `async-imap` + `tokio-rustls` + `mail-parser` 的 IMAP 连通测试与单飞共享接码邮箱协调器。
//!
//! 对齐 `src/mail/sharedInbox.js`：
//! - 彻底替换手写 IMAP 协议状态机，直接复用 `async-imap`（`runtime-tokio`）；
//! - TLS 显式构造 `rustls::crypto::ring::default_provider()` 并合并系统证书与 `webpki-roots`；
//! - 多个并发重登 Worker 共用一条单飞 IMAP 轮询连接，自动监听 `INBOX` 与 Junk/Spam 文件夹；
//! - 含 40 UID 回扫窗口（兼容 QQ 邮箱乱序索引）、瞬态 `UID FETCH` 断线重连不丢 UID、防抖 settle 窗口与一次性消费。

use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_imap::types::NameAttribute;
use async_imap::{Client as ImapClient, Session as ImapSession};
use futures_util::TryStreamExt;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

use crate::error::CoreError;
use crate::mail::otp_parser::{
    extract_openai_otp, is_openai_auth_message, matches_recipient, normalize_email_address,
    parse_raw_email, ParsedEmail,
};

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_IDLE_GRACE: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const INITIAL_TAIL_UIDS: usize = 50;
const MAX_CACHED_MESSAGES: usize = 250;
const MAX_CONSUME_KEYS: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapConfig {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub user: String,
    pub password: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct MailTestResultDto {
    pub ok: bool,
    pub folders: Vec<String>,
    pub inbox_messages: u32,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct WaitOtpRequest {
    pub email: String,
    pub after_ms: i64,
    pub exclude_codes: HashSet<String>,
    pub timeout: Duration,
    pub settle: Duration,
    pub cancel: Option<CancellationToken>,
}

enum ImapTransport {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl std::fmt::Debug for ImapTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plain(_) => f.write_str("ImapTransport::Plain"),
            Self::Tls(_) => f.write_str("ImapTransport::Tls"),
        }
    }
}

impl AsyncRead for ImapTransport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ImapTransport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

fn build_tls_connector() -> Result<TlsConnector, CoreError> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = roots.add(cert);
    }
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| CoreError::internal(format!("初始化 TLS 协议版本失败：{e}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn connect_and_login(
    config: &ImapConfig,
) -> Result<ImapSession<ImapTransport>, ImapConnError> {
    let host = config.host.trim();
    if host.is_empty() || config.user.trim().is_empty() || config.password.is_empty() {
        return Err(ImapConnError::Auth(
            "请完整填写 IMAP 服务器、端口、邮箱账号与授权码".into(),
        ));
    }
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, config.port)))
        .await
        .map_err(|_| {
            ImapConnError::Transport(format!("连接 IMAP 服务器 {host}:{} 超时", config.port))
        })?
        .map_err(|e| {
            ImapConnError::Transport(format!("无法连接 IMAP 服务器 {host}:{}：{e}", config.port))
        })?;

    let transport = if config.tls {
        let connector = build_tls_connector().map_err(|e| ImapConnError::Transport(e.message))?;
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|_| ImapConnError::Auth(format!("无效的 IMAP 主机名：{host}")))?;
        let tls_stream = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
            .await
            .map_err(|_| ImapConnError::Transport("IMAP TLS 握手超时".into()))?
            .map_err(|e| ImapConnError::Transport(format!("IMAP TLS 握手失败：{e}")))?;
        ImapTransport::Tls(Box::new(tls_stream))
    } else {
        ImapTransport::Plain(tcp)
    };

    let mut client = ImapClient::new(transport);
    tokio::time::timeout(CONNECT_TIMEOUT, client.read_response())
        .await
        .map_err(|_| ImapConnError::Transport("等待 IMAP 服务器欢迎语超时".into()))?
        .map_err(|e| ImapConnError::Transport(format!("读取 IMAP 欢迎语失败：{e}")))?;

    let session = tokio::time::timeout(
        CONNECT_TIMEOUT,
        client.login(config.user.trim(), &config.password),
    )
    .await
    .map_err(|_| ImapConnError::Transport("IMAP 登录超时".into()))?
    .map_err(|(err, _)| classify_login_error(err))?;

    Ok(session)
}

#[derive(Debug)]
enum ImapConnError {
    Auth(String),
    Transport(String),
}

impl ImapConnError {
    fn message(&self) -> &str {
        match self {
            Self::Auth(m) | Self::Transport(m) => m,
        }
    }

    fn is_fatal_auth(&self) -> bool {
        matches!(self, Self::Auth(_))
    }
}

fn classify_login_error(err: async_imap::error::Error) -> ImapConnError {
    match err {
        async_imap::error::Error::No(msg) => {
            ImapConnError::Auth(format!("IMAP 登录失败，请检查账号或授权码：{msg}"))
        }
        async_imap::error::Error::Bad(msg) => {
            ImapConnError::Auth(format!("IMAP 登录被拒绝：{msg}"))
        }
        other => ImapConnError::Transport(format!("IMAP 登录通信失败：{other}")),
    }
}

/// 筛选需要监听的文件夹：固定 `INBOX` + Junk/Spam 文件夹。
pub fn select_target_folders(listed: &[(String, Vec<String>)]) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |name: &str| {
        if !name.is_empty() && seen.insert(name.to_string()) {
            names.push(name.to_string());
        }
    };
    push("INBOX");
    for (name, attrs) in listed {
        let attr_junk = attrs.iter().any(|a| {
            let lower = a.to_ascii_lowercase();
            lower == "\\junk" || lower == "\\spam"
        });
        let lower_name = name.to_ascii_lowercase();
        let name_match = matches!(
            lower_name.as_str(),
            "junk"
                | "spam"
                | "bulk"
                | "bulk mail"
                | "[gmail]/spam"
                | "[gmail]/junk"
                | "&v4nxppcutvy-"
        );
        if attr_junk || name_match {
            push(name);
        }
    }
    names
}

async fn list_session_folders(session: &mut ImapSession<ImapTransport>) -> Vec<String> {
    let Ok(Ok(stream)) =
        tokio::time::timeout(CONNECT_TIMEOUT, session.list(Some(""), Some("*"))).await
    else {
        return vec!["INBOX".into()];
    };
    let Ok(Ok(names)) = tokio::time::timeout(CONNECT_TIMEOUT, stream.try_collect::<Vec<_>>()).await
    else {
        return vec!["INBOX".into()];
    };
    let listed: Vec<(String, Vec<String>)> = names
        .into_iter()
        .map(|item| {
            let normalized_attrs = item
                .attributes()
                .iter()
                .map(|a| match a {
                    NameAttribute::Extension(cow) => cow.to_string(),
                    other => format!("\\{other:?}"),
                })
                .collect();
            (item.name().to_string(), normalized_attrs)
        })
        .collect();
    select_target_folders(&listed)
}

/// 探测 IMAP 连接并校验登录凭据。
pub async fn test_imap_connection(config: &ImapConfig) -> MailTestResultDto {
    if config.host.trim().is_empty() || config.user.trim().is_empty() || config.password.is_empty()
    {
        return MailTestResultDto {
            ok: false,
            folders: Vec::new(),
            inbox_messages: 0,
            message: "请完整填写 IMAP 服务器、端口、邮箱账号与授权码".into(),
        };
    }

    let mut session = match connect_and_login(config).await {
        Ok(s) => s,
        Err(err) => {
            return MailTestResultDto {
                ok: false,
                folders: Vec::new(),
                inbox_messages: 0,
                message: err.message().to_string(),
            };
        }
    };

    let folders = list_session_folders(&mut session).await;
    let examine = tokio::time::timeout(CONNECT_TIMEOUT, session.examine("INBOX")).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), session.logout()).await;

    match examine {
        Ok(Ok(mailbox)) => MailTestResultDto {
            ok: true,
            inbox_messages: mailbox.exists,
            message: format!(
                "连接成功：INBOX 共 {} 封邮件，将监听文件夹：{}",
                mailbox.exists,
                folders.join(", ")
            ),
            folders,
        },
        Ok(Err(e)) => MailTestResultDto {
            ok: false,
            folders: Vec::new(),
            inbox_messages: 0,
            message: format!("打开 INBOX 失败：{e}"),
        },
        Err(_) => MailTestResultDto {
            ok: false,
            folders: Vec::new(),
            inbox_messages: 0,
            message: "打开 INBOX 超时".into(),
        },
    }
}

fn config_fingerprint(config: &ImapConfig) -> String {
    let mut hasher = Sha256::new();
    hasher.update(config.host.trim().to_ascii_lowercase().as_bytes());
    hasher.update(b"\0");
    hasher.update(config.port.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(if config.tls { b"1" } else { b"0" });
    hasher.update(b"\0");
    hasher.update(config.user.trim().to_ascii_lowercase().as_bytes());
    hasher.update(b"\0");
    hasher.update(config.password.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

struct FolderState {
    uid_validity: Option<u32>,
    highest_uid: u32,
    tail_start_uid: u32,
    fetched_uids: HashSet<u32>,
}

struct CachedMessage {
    consume_key: String,
    uid: u32,
    timestamp_ms: i64,
    code: String,
    parsed: ParsedEmail,
}

struct OtpWaiter {
    id: u64,
    email: String,
    after_ms: i64,
    exclude_codes: HashSet<String>,
    settle_ms: i64,
    first_matched_at: Option<i64>,
    tx: Option<tokio::sync::oneshot::Sender<Result<String, CoreError>>>,
}

struct CoordinatorShared {
    disposed: bool,
    poll_loop_running: bool,
    next_waiter_id: u64,
    waiters: Vec<OtpWaiter>,
    recent_messages: VecDeque<CachedMessage>,
    consumed_order: VecDeque<String>,
    consumed_keys: HashSet<String>,
}

impl CoordinatorShared {
    fn new() -> Self {
        Self {
            disposed: false,
            poll_loop_running: false,
            next_waiter_id: 1,
            waiters: Vec::new(),
            recent_messages: VecDeque::new(),
            consumed_order: VecDeque::new(),
            consumed_keys: HashSet::new(),
        }
    }

    fn record_message(&mut self, entry: CachedMessage) {
        self.recent_messages.push_back(entry);
        while self.recent_messages.len() > MAX_CACHED_MESSAGES {
            self.recent_messages.pop_front();
        }
    }

    fn mark_consumed(&mut self, key: String) {
        if self.consumed_keys.insert(key.clone()) {
            self.consumed_order.push_back(key);
            while self.consumed_order.len() > MAX_CONSUME_KEYS {
                if let Some(oldest) = self.consumed_order.pop_front() {
                    self.consumed_keys.remove(&oldest);
                }
            }
        }
    }

    fn try_resolve_waiters(&mut self, now: i64) {
        let mut idx = 0;
        while idx < self.waiters.len() {
            let matched = {
                let waiter = &self.waiters[idx];
                self.recent_messages
                    .iter()
                    .filter(|msg| {
                        !self.consumed_keys.contains(&msg.consume_key)
                            && !waiter.exclude_codes.contains(&msg.code)
                            && msg.timestamp_ms >= waiter.after_ms
                            && matches_recipient(&msg.parsed, &waiter.email)
                    })
                    .max_by_key(|msg| (msg.timestamp_ms, msg.uid))
                    .map(|msg| (msg.consume_key.clone(), msg.code.clone()))
            };

            let Some((consume_key, code)) = matched else {
                idx += 1;
                continue;
            };

            let first_at = *self.waiters[idx].first_matched_at.get_or_insert(now);
            if now - first_at < self.waiters[idx].settle_ms {
                idx += 1;
                continue;
            }

            self.mark_consumed(consume_key);
            let mut waiter = self.waiters.remove(idx);
            if let Some(tx) = waiter.tx.take() {
                let _ = tx.send(Ok(code));
            }
        }
    }

    fn reject_all_waiters(&mut self, err: &CoreError) {
        for mut waiter in self.waiters.drain(..) {
            if let Some(tx) = waiter.tx.take() {
                let _ = tx.send(Err(err.clone()));
            }
        }
    }
}

struct PollConnectionState {
    session: Option<ImapSession<ImapTransport>>,
    folders: Option<Vec<String>>,
    folder_states: HashMap<String, FolderState>,
}

/// 单飞共享接码邮箱协调器。
pub struct SharedInboxCoordinator {
    config: ImapConfig,
    fingerprint: String,
    poll_interval: Duration,
    idle_grace: Duration,
    shared: StdMutex<CoordinatorShared>,
    conn: AsyncMutex<PollConnectionState>,
    wakeup: Notify,
}

impl SharedInboxCoordinator {
    pub fn new(config: ImapConfig) -> Arc<Self> {
        Self::with_timings(config, DEFAULT_POLL_INTERVAL, DEFAULT_IDLE_GRACE)
    }

    pub fn with_timings(
        config: ImapConfig,
        poll_interval: Duration,
        idle_grace: Duration,
    ) -> Arc<Self> {
        let fingerprint = config_fingerprint(&config);
        Arc::new(Self {
            config,
            fingerprint,
            poll_interval,
            idle_grace,
            shared: StdMutex::new(CoordinatorShared::new()),
            conn: AsyncMutex::new(PollConnectionState {
                session: None,
                folders: None,
                folder_states: HashMap::new(),
            }),
            wakeup: Notify::new(),
        })
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn waiter_count(&self) -> usize {
        self.shared.lock().map(|g| g.waiters.len()).unwrap_or(0)
    }

    /// 等待指定邮箱收到最新的 OpenAI 6 位验证码（多个并发调用自动共享一条 IMAP 轮询连接）。
    pub async fn wait_for_otp(
        self: &Arc<Self>,
        request: WaitOtpRequest,
    ) -> Result<String, CoreError> {
        let normalized = normalize_email_address(&request.email);
        if normalized.is_empty() || !normalized.contains('@') {
            return Err(CoreError::validation("等待验证码需要有效的目标邮箱"));
        }
        if request
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(CoreError::internal("等待邮箱验证码已取消"));
        }

        let (tx, rx) = tokio::sync::oneshot::channel();
        let waiter_id;
        let should_spawn_loop;
        {
            let mut shared = self.shared.lock().unwrap();
            if shared.disposed {
                return Err(CoreError::internal("接码协调器已关闭"));
            }
            waiter_id = shared.next_waiter_id;
            shared.next_waiter_id += 1;
            shared.waiters.push(OtpWaiter {
                id: waiter_id,
                email: normalized.clone(),
                after_ms: request.after_ms,
                exclude_codes: request.exclude_codes,
                settle_ms: request.settle.as_millis() as i64,
                first_matched_at: None,
                tx: Some(tx),
            });
            shared.try_resolve_waiters(now_ms());
            if !shared.poll_loop_running && !shared.waiters.is_empty() {
                shared.poll_loop_running = true;
                should_spawn_loop = true;
            } else {
                should_spawn_loop = false;
            }
        }

        if should_spawn_loop {
            let this = Arc::clone(self);
            tokio::spawn(async move {
                this.run_poll_loop().await;
            });
        } else {
            self.wakeup.notify_one();
        }

        let cancel_fut = async {
            match &request.cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };

        let result = tokio::select! {
            res = rx => match res {
                Ok(inner) => inner,
                Err(_) => Err(CoreError::internal("接码协调器已关闭")),
            },
            _ = tokio::time::sleep(request.timeout) => {
                Err(CoreError::internal(format!(
                    "等待邮箱 {normalized} 验证码超时（{} 秒内未收到）",
                    request.timeout.as_secs()
                )))
            }
            _ = cancel_fut => {
                Err(CoreError::internal("等待邮箱验证码已取消"))
            }
        };

        if result.is_err() {
            if let Ok(mut shared) = self.shared.lock() {
                shared.waiters.retain(|w| w.id != waiter_id);
            }
        }
        result
    }

    async fn run_poll_loop(self: Arc<Self>) {
        loop {
            let (disposed, has_waiters) = {
                let shared = self.shared.lock().unwrap();
                (shared.disposed, !shared.waiters.is_empty())
            };
            if disposed {
                break;
            }
            if !has_waiters {
                // 等待短暂空闲宽限期，若期间没有新 waiter 则安全登出 IMAP 连接
                tokio::select! {
                    _ = tokio::time::sleep(self.idle_grace) => {
                        let still_empty = {
                            let mut shared = self.shared.lock().unwrap();
                            if shared.waiters.is_empty() || shared.disposed {
                                shared.poll_loop_running = false;
                                true
                            } else {
                                false
                            }
                        };
                        if still_empty {
                            self.logout_session().await;
                            return;
                        }
                        continue;
                    }
                    _ = self.wakeup.notified() => {
                        continue;
                    }
                }
            }

            match self.poll_once().await {
                Ok(()) => {
                    let mut shared = self.shared.lock().unwrap();
                    shared.try_resolve_waiters(now_ms());
                }
                Err(err) if err.is_fatal_auth() => {
                    let core_err = CoreError::validation(err.message().to_string());
                    {
                        let mut shared = self.shared.lock().unwrap();
                        shared.reject_all_waiters(&core_err);
                        shared.poll_loop_running = false;
                    }
                    self.logout_session().await;
                    return;
                }
                Err(_) => {
                    // 瞬态网络/FETCH 错误：poll_once 已断开旧连接，下一轮自动重连并重试未拉取 UID
                }
            }

            let wait_for = {
                let shared = self.shared.lock().unwrap();
                if shared.disposed {
                    break;
                }
                if shared.waiters.is_empty() {
                    continue;
                }
                let has_settling = shared.waiters.iter().any(|w| w.first_matched_at.is_some());
                if has_settling {
                    self.poll_interval.min(Duration::from_millis(500))
                } else {
                    self.poll_interval
                }
            };

            tokio::select! {
                _ = tokio::time::sleep(wait_for) => {}
                _ = self.wakeup.notified() => {}
            }
            if let Ok(mut shared) = self.shared.lock() {
                shared.try_resolve_waiters(now_ms());
            }
        }

        if let Ok(mut shared) = self.shared.lock() {
            shared.poll_loop_running = false;
        }
        self.logout_session().await;
    }

    async fn poll_once(&self) -> Result<(), ImapConnError> {
        let mut conn = self.conn.lock().await;
        if conn.session.is_none() {
            let mut session = connect_and_login(&self.config).await?;
            let folders = list_session_folders(&mut session).await;
            conn.folders = Some(folders);
            conn.session = Some(session);
        }

        let folders = conn
            .folders
            .clone()
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| vec!["INBOX".into()]);
        let has_waiters = self.waiter_count() > 0;
        let PollConnectionState {
            session,
            folder_states,
            ..
        } = &mut *conn;
        let Some(active_session) = session.as_mut() else {
            return Err(ImapConnError::Transport("IMAP 会话未就绪".into()));
        };

        let poll_res = poll_folders(
            active_session,
            &folders,
            folder_states,
            &self.shared,
            has_waiters,
        )
        .await;
        if let Err(err) = poll_res {
            *session = None;
            return Err(err);
        }
        Ok(())
    }

    async fn logout_session(&self) {
        let session = {
            let mut conn = self.conn.lock().await;
            conn.session.take()
        };
        if let Some(mut s) = session {
            let _ = tokio::time::timeout(Duration::from_secs(3), s.logout()).await;
        }
    }

    pub fn dispose_sync(&self) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.disposed = true;
            shared.reject_all_waiters(&CoreError::internal("接码协调器已关闭"));
        }
        self.wakeup.notify_waiters();
    }

    pub async fn dispose(&self) {
        self.dispose_sync();
        self.logout_session().await;
    }
}

async fn poll_folders(
    session: &mut ImapSession<ImapTransport>,
    folders: &[String],
    folder_states: &mut HashMap<String, FolderState>,
    shared: &StdMutex<CoordinatorShared>,
    has_waiters: bool,
) -> Result<(), ImapConnError> {
    for folder in folders {
        let mailbox = match tokio::time::timeout(CONNECT_TIMEOUT, session.examine(folder)).await {
            Ok(Ok(mb)) => mb,
            Ok(Err(async_imap::error::Error::No(_))) => {
                folder_states.remove(folder);
                continue;
            }
            Ok(Err(e)) => {
                return Err(ImapConnError::Transport(format!(
                    "EXAMINE {folder} 失败：{e}"
                )));
            }
            Err(_) => {
                return Err(ImapConnError::Transport(format!("EXAMINE {folder} 超时")));
            }
        };

        if mailbox.exists == 0 {
            folder_states.insert(
                folder.clone(),
                FolderState {
                    uid_validity: mailbox.uid_validity,
                    highest_uid: 0,
                    tail_start_uid: 1,
                    fetched_uids: HashSet::new(),
                },
            );
            continue;
        }

        let reset_state = folder_states.get(folder).is_some_and(
            |st| matches!((st.uid_validity, mailbox.uid_validity), (Some(a), Some(b)) if a != b),
        );
        if reset_state {
            folder_states.remove(folder);
        }

        let target_uids: Vec<u32> = if !folder_states.contains_key(folder) {
            let all_set =
                match tokio::time::timeout(CONNECT_TIMEOUT, session.uid_search("ALL")).await {
                    Ok(Ok(uids)) => uids,
                    Ok(Err(e)) => {
                        return Err(ImapConnError::Transport(format!(
                            "UID SEARCH ALL 失败：{e}"
                        )));
                    }
                    Err(_) => return Err(ImapConnError::Transport("UID SEARCH ALL 超时".into())),
                };
            let mut all_sorted: Vec<u32> = all_set.into_iter().collect();
            all_sorted.sort_unstable();
            let start = all_sorted.len().saturating_sub(INITIAL_TAIL_UIDS);
            let tail = all_sorted[start..].to_vec();
            let tail_start = tail
                .first()
                .copied()
                .unwrap_or_else(|| mailbox.uid_next.unwrap_or(1).max(1));
            folder_states.insert(
                folder.clone(),
                FolderState {
                    uid_validity: mailbox.uid_validity,
                    highest_uid: 0,
                    tail_start_uid: tail_start,
                    fetched_uids: HashSet::new(),
                },
            );
            tail
        } else {
            let state = folder_states.get(folder).unwrap();
            if !has_waiters
                && mailbox
                    .uid_next
                    .is_some_and(|next| next <= state.highest_uid.saturating_add(1))
            {
                continue;
            }
            let lookback_start = state
                .tail_start_uid
                .max(1)
                .max(state.highest_uid.saturating_sub(40));
            let query = format!("UID {lookback_start}:*");
            let candidates =
                match tokio::time::timeout(CONNECT_TIMEOUT, session.uid_search(&query)).await {
                    Ok(Ok(uids)) => uids,
                    Ok(Err(e)) => {
                        return Err(ImapConnError::Transport(format!("UID SEARCH 失败：{e}")));
                    }
                    Err(_) => return Err(ImapConnError::Transport("UID SEARCH 超时".into())),
                };
            let mut pending: Vec<u32> = candidates
                .into_iter()
                .filter(|&uid| uid >= lookback_start && !state.fetched_uids.contains(&uid))
                .collect();
            pending.sort_unstable();
            pending
        };

        if target_uids.is_empty() {
            if let Some(state) = folder_states.get_mut(folder) {
                if state.highest_uid == 0 {
                    if let Some(next) = mailbox.uid_next.filter(|&n| n > 1) {
                        state.highest_uid = next - 1;
                    }
                }
            }
            continue;
        }

        let sequence = target_uids
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let fetched_messages = {
            let stream = match tokio::time::timeout(
                CONNECT_TIMEOUT,
                session.uid_fetch(&sequence, "(UID INTERNALDATE BODY.PEEK[])"),
            )
            .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    return Err(ImapConnError::Transport(format!("UID FETCH 失败：{e}")));
                }
                Err(_) => return Err(ImapConnError::Transport("UID FETCH 超时".into())),
            };
            match tokio::time::timeout(CONNECT_TIMEOUT, stream.try_collect::<Vec<_>>()).await {
                Ok(Ok(items)) => items,
                Ok(Err(e)) => {
                    return Err(ImapConnError::Transport(format!("UID FETCH 流失败：{e}")));
                }
                Err(_) => return Err(ImapConnError::Transport("UID FETCH 读取超时".into())),
            }
        };

        let mut folder_entries = Vec::new();
        for msg in &fetched_messages {
            let Some(uid) = msg.uid else { continue };
            let Some(body) = msg.body() else { continue };
            let parsed = parse_raw_email(body);
            if !is_openai_auth_message(&parsed) {
                continue;
            }
            let Some(code) = extract_openai_otp(&parsed) else {
                continue;
            };
            let internal_ms = msg.internal_date().map(|dt| dt.timestamp_millis());
            let timestamp_ms = internal_ms.or(parsed.date_ms).unwrap_or_else(now_ms);
            let consume_key = format!(
                "{folder}:{}:{uid}:{code}",
                mailbox.uid_validity.unwrap_or(0)
            );
            folder_entries.push(CachedMessage {
                consume_key,
                uid,
                timestamp_ms,
                code,
                parsed,
            });
        }

        // 先落盘本文件夹消息缓存再推进该文件夹 UID 进度，避免后续文件夹断开导致已读 UID 丢失。
        if !folder_entries.is_empty() {
            if let Ok(mut guard) = shared.lock() {
                for entry in folder_entries {
                    guard.record_message(entry);
                }
            }
        }

        if let Some(state) = folder_states.get_mut(folder) {
            if !fetched_messages.is_empty() {
                for msg in &fetched_messages {
                    if let Some(uid) = msg.uid.filter(|&u| u > 0) {
                        state.fetched_uids.insert(uid);
                        if uid > state.highest_uid {
                            state.highest_uid = uid;
                        }
                    }
                }
                if state.fetched_uids.len() > 600 {
                    let mut sorted: Vec<u32> = state.fetched_uids.iter().copied().collect();
                    sorted.sort_unstable();
                    let keep_from = sorted.len().saturating_sub(300);
                    state.fetched_uids = sorted[keep_from..].iter().copied().collect();
                }
            } else if state.highest_uid == 0 {
                if let Some(&last_uid) = target_uids.last() {
                    state.highest_uid = last_uid;
                }
            }
        }
    }
    Ok(())
}

/// 根据最新 IMAP 配置缓存并复用共享协调器，配置变更时自动重建。
#[derive(Default)]
pub struct SharedInboxRegistry {
    coordinators: StdMutex<HashMap<String, Arc<SharedInboxCoordinator>>>,
}

impl SharedInboxRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_coordinator(&self, config: &ImapConfig) -> Option<Arc<SharedInboxCoordinator>> {
        if config.host.trim().is_empty()
            || config.user.trim().is_empty()
            || config.password.is_empty()
        {
            return None;
        }
        let key = format!(
            "{}:{}:{}:{}",
            config.host.trim().to_ascii_lowercase(),
            config.port,
            u8::from(config.tls),
            config.user.trim().to_ascii_lowercase()
        );
        let fp = config_fingerprint(config);
        let mut map = self.coordinators.lock().unwrap();
        if let Some(existing) = map.get(&key) {
            if existing.fingerprint() == fp {
                return Some(Arc::clone(existing));
            }
            if let Some(old) = map.remove(&key) {
                old.dispose_sync();
            }
        }
        let stale_keys: Vec<String> = map
            .iter()
            .filter(|(_, coord)| coord.fingerprint() != fp && coord.waiter_count() == 0)
            .map(|(k, _)| k.clone())
            .collect();
        for stale in stale_keys {
            if let Some(old) = map.remove(&stale) {
                old.dispose_sync();
            }
        }
        let created = SharedInboxCoordinator::new(config.clone());
        map.insert(key, Arc::clone(&created));
        Some(created)
    }

    pub fn dispose_all_sync(&self) {
        if let Ok(mut map) = self.coordinators.lock() {
            for (_, coord) in map.drain() {
                coord.dispose_sync();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    struct MockMsg {
        uid: u32,
        folder: &'static str,
        raw: String,
    }

    async fn spawn_mock_imap_with_junk_fail(
        messages: Arc<Vec<MockMsg>>,
        fail_first_fetch: Arc<AtomicUsize>,
        fail_junk_examine: Arc<AtomicUsize>,
        login_count: Arc<AtomicUsize>,
    ) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let messages = Arc::clone(&messages);
                let fail_first_fetch = Arc::clone(&fail_first_fetch);
                let fail_junk_examine = Arc::clone(&fail_junk_examine);
                let login_count = Arc::clone(&login_count);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = socket.into_split();
                    let _ = write_half
                        .write_all(b"* OK [CAPABILITY IMAP4rev1] Mock IMAP ready\r\n")
                        .await;
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    let mut current_folder = "INBOX".to_string();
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
                            login_count.fetch_add(1, Ordering::SeqCst);
                            let _ = write_half
                                .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                                .await;
                        } else if upper.starts_with("LIST ") {
                            let _ = write_half
                                .write_all(
                                    b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\Junk) \"/\" \"Junk\"\r\n",
                                )
                                .await;
                            let _ = write_half
                                .write_all(format!("{tag} OK LIST completed\r\n").as_bytes())
                                .await;
                        } else if upper.starts_with("EXAMINE ") {
                            current_folder = rest[8..].trim().trim_matches('"').to_string();
                            if current_folder.eq_ignore_ascii_case("Junk")
                                && fail_junk_examine
                                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                                        v.checked_sub(1)
                                    })
                                    .is_ok()
                            {
                                break;
                            }
                            let folder_msgs: Vec<&MockMsg> = messages
                                .iter()
                                .filter(|m| m.folder.eq_ignore_ascii_case(&current_folder))
                                .collect();
                            let max_uid = folder_msgs.iter().map(|m| m.uid).max().unwrap_or(0);
                            let resp = format!(
                                "* {} EXISTS\r\n* OK [UIDVALIDITY 42] ok\r\n* OK [UIDNEXT {}] ok\r\n{tag} OK [READ-ONLY] EXAMINE completed\r\n",
                                folder_msgs.len(),
                                max_uid + 1
                            );
                            let _ = write_half.write_all(resp.as_bytes()).await;
                        } else if upper.starts_with("UID SEARCH ") {
                            let uids: Vec<String> = messages
                                .iter()
                                .filter(|m| m.folder.eq_ignore_ascii_case(&current_folder))
                                .map(|m| m.uid.to_string())
                                .collect();
                            let search_line = if uids.is_empty() {
                                "* SEARCH\r\n".to_string()
                            } else {
                                format!("* SEARCH {}\r\n", uids.join(" "))
                            };
                            let _ = write_half.write_all(search_line.as_bytes()).await;
                            let _ = write_half
                                .write_all(format!("{tag} OK SEARCH completed\r\n").as_bytes())
                                .await;
                        } else if upper.starts_with("UID FETCH ") {
                            if fail_first_fetch
                                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                                    v.checked_sub(1)
                                })
                                .is_ok()
                            {
                                // 模拟瞬态连接断开，校验协调器重连且不丢 UID
                                break;
                            }
                            for (seq, m) in messages
                                .iter()
                                .filter(|m| m.folder.eq_ignore_ascii_case(&current_folder))
                                .enumerate()
                            {
                                let body_bytes = m.raw.as_bytes();
                                let header = format!(
                                    "* {} FETCH (UID {} INTERNALDATE \"04-Dec-2026 08:00:00 +0000\" BODY[] {{{}}}\r\n",
                                    seq + 1,
                                    m.uid,
                                    body_bytes.len()
                                );
                                let _ = write_half.write_all(header.as_bytes()).await;
                                let _ = write_half.write_all(body_bytes).await;
                                let _ = write_half.write_all(b")\r\n").await;
                            }
                            let _ = write_half
                                .write_all(format!("{tag} OK FETCH completed\r\n").as_bytes())
                                .await;
                        } else if upper.starts_with("LOGOUT") {
                            let _ = write_half
                                .write_all(
                                    format!("* BYE\r\n{tag} OK LOGOUT completed\r\n").as_bytes(),
                                )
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
        port
    }

    async fn spawn_mock_imap(
        messages: Arc<Vec<MockMsg>>,
        fail_first_fetch: Arc<AtomicUsize>,
        login_count: Arc<AtomicUsize>,
    ) -> u16 {
        spawn_mock_imap_with_junk_fail(
            messages,
            fail_first_fetch,
            Arc::new(AtomicUsize::new(0)),
            login_count,
        )
        .await
    }

    #[tokio::test]
    async fn imap_connection_test_and_shared_coordinator_singleflight_and_recovery() {
        let msgs = Arc::new(vec![
            MockMsg {
                uid: 101,
                folder: "INBOX",
                raw: concat!(
                    "From: OpenAI <noreply@tm.openai.com>\r\n",
                    "To: alice@example.com\r\n",
                    "Subject: Your ChatGPT code is 112233\r\n",
                    "Content-Type: text/plain; charset=utf-8\r\n\r\n",
                    "Your verification code is 112233."
                )
                .to_string(),
            },
            MockMsg {
                uid: 202,
                folder: "Junk",
                raw: concat!(
                    "From: OpenAI <noreply@tm.openai.com>\r\n",
                    "Return-Path: <bounces+99-bob.alias=icloud.com@relay.icloud.com>\r\n",
                    "To: catchall@qq.com\r\n",
                    "Subject: Your ChatGPT code is 445566\r\n",
                    "Content-Type: text/plain; charset=utf-8\r\n\r\n",
                    "Your verification code is 445566."
                )
                .to_string(),
            },
        ]);

        // 1) test_imap_connection 应发现 INBOX 与 Junk 并报 INBOX 数量
        let logins = Arc::new(AtomicUsize::new(0));
        let port = spawn_mock_imap(
            Arc::clone(&msgs),
            Arc::new(AtomicUsize::new(0)),
            Arc::clone(&logins),
        )
        .await;
        let cfg = ImapConfig {
            host: "127.0.0.1".into(),
            port,
            tls: false,
            user: "catchall@qq.com".into(),
            password: "secret".into(),
        };
        let test_res = test_imap_connection(&cfg).await;
        assert!(test_res.ok, "unexpected failure: {}", test_res.message);
        assert_eq!(test_res.inbox_messages, 1);
        assert_eq!(test_res.folders, vec!["INBOX", "Junk"]);

        // 2) 并发两个 waiter（含 Junk 文件夹 + VERP）且首次 UID FETCH 瞬断重连不丢 UID
        let fail_once = Arc::new(AtomicUsize::new(1));
        let coord_logins = Arc::new(AtomicUsize::new(0));
        let port2 = spawn_mock_imap(Arc::clone(&msgs), fail_once, Arc::clone(&coord_logins)).await;
        let coord = SharedInboxCoordinator::with_timings(
            ImapConfig { port: port2, ..cfg },
            Duration::from_millis(60),
            Duration::from_millis(120),
        );

        let (r1, r2) = tokio::join!(
            coord.wait_for_otp(WaitOtpRequest {
                email: "alice@example.com".into(),
                after_ms: 0,
                exclude_codes: HashSet::new(),
                timeout: Duration::from_secs(5),
                settle: Duration::from_millis(50),
                cancel: None,
            }),
            coord.wait_for_otp(WaitOtpRequest {
                email: "bob.alias@icloud.com".into(),
                after_ms: 0,
                exclude_codes: HashSet::new(),
                timeout: Duration::from_secs(5),
                settle: Duration::from_millis(50),
                cancel: None,
            })
        );
        assert_eq!(r1.unwrap(), "112233");
        assert_eq!(r2.unwrap(), "445566");
        // 首次连接 + 瞬断重连 = 2 次登录，两个并发 waiter 未各自建连
        assert_eq!(coord_logins.load(Ordering::SeqCst), 2);
        coord.dispose().await;

        // 3) INBOX 成功后 EXAMINE Junk 断开：已读的 INBOX 验证码不能被丢弃/跳 UID
        let port3 = spawn_mock_imap_with_junk_fail(
            Arc::clone(&msgs),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicUsize::new(0)),
        )
        .await;
        let coord3 = SharedInboxCoordinator::with_timings(
            ImapConfig {
                host: "127.0.0.1".into(),
                port: port3,
                tls: false,
                user: "catchall@qq.com".into(),
                password: "secret".into(),
            },
            Duration::from_millis(60),
            Duration::from_millis(120),
        );
        let code = coord3
            .wait_for_otp(WaitOtpRequest {
                email: "alice@example.com".into(),
                after_ms: 0,
                exclude_codes: HashSet::new(),
                timeout: Duration::from_secs(3),
                settle: Duration::from_millis(50),
                cancel: None,
            })
            .await
            .unwrap();
        assert_eq!(code, "112233");
        coord3.dispose().await;
    }
}
