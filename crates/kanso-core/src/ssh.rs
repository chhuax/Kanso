//! SSH 会话在 core 一侧的接线：提问表、`Interaction` 实现与连接器（ssh.md §3、§4、§6）。
//!
//! 会话层（`kanso-session`）只负责"连上之后的一切"，不认识 Profile、钥匙串与提示通道；
//! 这些都在这里：
//!
//! - [`PromptTable`]：`PromptId → oneshot` 的登记表。提问 future 被丢弃的任何路径
//!   （180 秒超时、会话被关闭时任务被 abort、用户取消）都靠 Drop guard 清表并发 `PromptDismissed`，
//!   所以不会泄漏，也不会漏发。
//! - [`CoreSshConnector`]：实现会话层的 `SshConnector`——读凭据、调用 `kanso_ssh::connect`、
//!   保存用户选择"记住"的凭据，并处理主机密钥变更的确认。带跳板机的 Profile 由它按链逐跳读凭据、
//!   调用 `kanso_ssh::connect_chain`（ssh.md §5）；第一跳可以用 ProxyCommand 作为传输。

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kanso_secret::{OtpRequest, OtpVault, SecretError, SecretKind, SecretRef, SecretStore};
use kanso_session::{BoxFuture, SshConnector};
use kanso_ssh::interaction::{credential_from_response, credential_prompt_request};
use kanso_ssh::{
    AuthMethod, ConnectParams, Connection, HopParams, HostKeyStore, Interaction, KbdRound,
    PROMPT_TIMEOUT, RememberedCredential, RevokedKeys, SshError, accept_changed_key, connect_chain,
};
use kanso_ssh::{HostKeyStoreError, KnownHostKey};
use kanso_types::event::NoticeLevel;
use kanso_types::message::Endpoint;
use kanso_types::profile::KeepaliveConfig;
use kanso_types::prompt::{CredentialKind, PromptRequest, PromptResponse};
use kanso_types::secret::SecretString;
use kanso_types::{CoreEvent, Message, ProfileId, PromptId, SessionId};

use crate::mcp::UserNeed;
use crate::otp::OtpKey;
use crate::platform::EventSink;

/// 提问期望的应答类型；类型不匹配的应答按 `Cancel` 处理（`respond_prompt` 契约）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expects {
    Kbd,
    Credential,
    HostKey,
    SavePath,
    Files,
}

impl Expects {
    fn accepts(self, r: &PromptResponse) -> bool {
        matches!(
            (self, r),
            (
                Expects::Kbd,
                PromptResponse::Answers(_) | PromptResponse::UnlockOtp
            ) | (Expects::Credential, PromptResponse::Credential { .. })
                | (Expects::HostKey, PromptResponse::AcceptHostKey)
                | (Expects::SavePath, PromptResponse::SavePath(_))
                | (Expects::Files, PromptResponse::Files(_))
        )
    }
}

struct Pending {
    session: Option<SessionId>,
    expects: Expects,
    tx: tokio::sync::oneshot::Sender<PromptResponse>,
}

/// 未决提问表。
pub(crate) struct PromptTable {
    events: Arc<dyn EventSink>,
    next: AtomicU64,
    pending: Mutex<HashMap<PromptId, Pending>>,
}

/// future 被丢弃（超时、abort、会话关闭）时清理提问：表里还有这一项就移除并通知 UI 关闭界面。
///
/// 已经被应答或被 `cancel_*` 移除的项不会重复通知。
struct DismissGuard {
    table: Arc<PromptTable>,
    id: PromptId,
}

impl Drop for DismissGuard {
    fn drop(&mut self) {
        if self.table.lock().remove(&self.id).is_some() {
            self.table
                .events
                .on_event(CoreEvent::PromptDismissed { prompt: self.id });
        }
    }
}

impl PromptTable {
    pub(crate) fn new(events: Arc<dyn EventSink>) -> Arc<PromptTable> {
        Arc::new(PromptTable {
            events,
            next: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<PromptId, Pending>> {
        // 临界区只有 HashMap 的增删，不会留下半更新状态。
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 发出提问并等待应答。`None` 表示被取消（会话关闭、core 关闭）；
    /// future 被丢弃时由 guard 清理。
    pub(crate) fn ask(
        self: &Arc<Self>,
        session: Option<SessionId>,
        request: PromptRequest,
        expects: Expects,
    ) -> impl Future<Output = Option<PromptResponse>> + Send + 'static {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = PromptId::from_raw(self.next.fetch_add(1, Ordering::Relaxed));
        // 先登记再发事件：UI 可能在事件回调返回之前就调用 `respond_prompt`。
        self.lock().insert(
            id,
            Pending {
                session,
                expects,
                tx,
            },
        );
        let guard = DismissGuard {
            table: Arc::clone(self),
            id,
        };
        self.events.on_event(CoreEvent::Prompt {
            prompt: id,
            session,
            request,
        });
        async move {
            let _guard = guard;
            rx.await.ok()
        }
    }

    /// UI 的应答。未知或已过期的 id 静默忽略；类型与请求不匹配按 `Cancel`。
    pub(crate) fn respond(&self, id: PromptId, response: PromptResponse) {
        let Some(pending) = self.lock().remove(&id) else {
            return;
        };
        let response = if pending.expects.accepts(&response) {
            response
        } else {
            PromptResponse::Cancel
        };
        // 接收端已被丢弃说明提问刚好超时，忽略。
        let _ = pending.tx.send(response);
    }

    /// 取消挂在某会话上的全部提问并通知 UI；`None` 表示全部（core 关闭）。
    ///
    /// 先从表里移除再发事件：被唤醒的提问 future 里的 guard 因此不会重复通知。
    pub(crate) fn cancel(&self, session: Option<SessionId>) {
        let removed: Vec<PromptId> = {
            let mut map = self.lock();
            let ids: Vec<PromptId> = map
                .iter()
                .filter(|(_, p)| session.is_none() || p.session == session)
                .map(|(id, _)| *id)
                .collect();
            // 丢弃 Pending 即丢弃 oneshot 发送端，提问方收到 `None` 并按取消处理。
            for id in &ids {
                map.remove(id);
            }
            ids
        };
        for prompt in removed {
            self.events.on_event(CoreEvent::PromptDismissed { prompt });
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }
}

/// `kanso_ssh::Interaction` 的 core 实现：把提问转成 `CoreEvent::Prompt` 并等 UI 应答。
///
/// 180 秒超时由 kanso-ssh 用 `timeout` 包住调用实现，超时丢弃 future，guard 发 `PromptDismissed`。
pub(crate) struct CoreInteraction {
    pub prompts: Arc<PromptTable>,
    pub session: SessionId,
    pub otp: Arc<OtpFill>,
}

/// 一次连接里自动填写验证码所需的状态。
pub(crate) struct OtpFill {
    pub vault: Option<Arc<dyn OtpVault>>,
    pub secrets: Arc<dyn SecretStore>,
    /// 链上各跳的 Profile，从外到内。
    pub hops: Vec<ProfileId>,
    /// 发起连接的 MCP 客户端名称；`None` 表示用户自己打开。
    pub client: Option<String>,
    /// 已经自动填过的跳：每跳最多一次，被拒绝就交给用户，避免触发账户锁定。
    pub used: Mutex<Vec<ProfileId>>,
    /// 用户在系统验证框里点了取消。
    pub declined: AtomicBool,
}

/// 各 Profile 最近一次用掉的验证码周期。服务器通常拒绝重复使用同一个验证码。
static LAST_CODE: Mutex<Option<HashMap<ProfileId, u64>>> = Mutex::new(None);

/// 等待用户确认的 future 被丢弃（超时、关闭会话、MCP 取消）时关掉系统验证框。
struct CancelOnDrop(Arc<dyn OtpRequest>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl OtpFill {
    /// 系统验证框写不了是谁要登录，而这一轮又能用 MFA 密钥回答：要先弹 Kanso 自己的框说明。
    async fn needs_own_dialog(&self, round: &KbdRound) -> bool {
        if self.vault.as_ref().is_none_or(|v| v.shows_reason()) || !crate::otp::asks_for_code(round)
        {
            return false;
        }
        let Some(&profile) = self.hops.get(round.endpoint.via.len()) else {
            return false;
        };
        if self
            .used
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&profile)
        {
            return false;
        }
        let secrets = Arc::clone(&self.secrets);
        let key = SecretRef {
            profile,
            kind: SecretKind::Otp,
        };
        tokio::task::spawn_blocking(move || matches!(secrets.get(&key), Ok(Some(_))))
            .await
            .unwrap_or(false)
    }

    /// 会话设置了 MFA 密钥、且这一轮确实在要验证码时，经用户在系统验证框里确认后给出答案。
    /// 其他情况（没设置、用户拒绝、解密失败）一律返回 `None`，由调用方按没有这个功能处理。
    async fn answer(&self, round: &KbdRound) -> Option<Vec<String>> {
        let vault = self.vault.as_ref()?;
        if !crate::otp::asks_for_code(round) {
            return None;
        }
        // `via` 是这一跳外层的各跳，长度就是它在链上的位置。
        let profile = *self.hops.get(round.endpoint.via.len())?;
        {
            let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
            if used.contains(&profile) {
                return None;
            }
            used.push(profile);
        }
        let secrets = Arc::clone(&self.secrets);
        let secret_ref = SecretRef {
            profile,
            kind: SecretKind::Otp,
        };
        let sealed = tokio::task::spawn_blocking(move || secrets.get(&secret_ref))
            .await
            .ok()?
            .inspect_err(|e| tracing::warn!(error = %e, "failed to read otp key"))
            .ok()??;
        let host = format!("{}:{}", round.endpoint.host, round.endpoint.port);
        let user = round.user.clone();
        let reason = match &self.client {
            Some(client) => Message::OtpUnlockReasonMcp {
                client: client.clone(),
                user,
                host,
            },
            None => Message::OtpUnlockReason { user, host },
        };
        let guard = CancelOnDrop(Arc::from(vault.request(sealed, reason)));
        let request = Arc::clone(&guard.0);
        let key = tokio::task::spawn_blocking(move || request.wait())
            .await
            .ok()?
            .inspect_err(|e| {
                tracing::info!(error = %e, "otp key was not unlocked");
                if matches!(e, SecretError::AccessDenied) {
                    self.declined.store(true, Ordering::Relaxed);
                }
            })
            .ok()?;
        let key = OtpKey::parse(key.expose())?;
        let now = || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        };
        let last = LAST_CODE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_default()
            .get(&profile)
            .copied();
        if last == Some(now() / key.period) {
            let wait = key.period - now() % key.period;
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
        let at = now();
        LAST_CODE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_default()
            .insert(profile, at / key.period);
        Some(vec![key.code(at)])
    }
}

impl Interaction for CoreInteraction {
    fn keyboard_interactive(
        &self,
        round: KbdRound,
    ) -> impl Future<Output = Option<Vec<String>>> + Send {
        let prompts = Arc::clone(&self.prompts);
        let session = self.session;
        let otp = Arc::clone(&self.otp);
        async move {
            if let Some(answers) = otp.answer(&round).await {
                return Some(answers);
            }
            let r = prompts
                .ask(
                    Some(session),
                    round.into_prompt_request(None, false),
                    Expects::Kbd,
                )
                .await?;
            kanso_ssh::interaction::kbd_answers_from_response(r)
        }
    }

    fn credential(
        &self,
        endpoint: &Endpoint,
        user: &str,
        kind: CredentialKind,
    ) -> impl Future<Output = Option<(SecretString, bool)>> + Send {
        let prompts = Arc::clone(&self.prompts);
        let session = self.session;
        let request = credential_prompt_request(endpoint, user, kind);
        async move {
            let r = prompts
                .ask(Some(session), request, Expects::Credential)
                .await?;
            credential_from_response(r)
        }
    }
}

/// 非交互连接（MCP）里"需要人参与"的原因槽，一次连接尝试一个。
///
/// 非交互的 `Interaction` 与主机密钥存储包装在发现需要人参与时写入它；连接失败后由调用方读取，
/// 有值就报 `NeedsUser(原因)`，没有才按普通连接失败处理。
/// 只保留**第一个**原因：后面的失败多半是它的连锁反应（例如私钥口令缺失后回退到密码）。
pub(crate) struct NeedSlot {
    need: Mutex<Option<UserNeed>>,
    /// 发起连接的 MCP 客户端名称（客户端自报，只用于显示）。
    pub client: String,
}

impl NeedSlot {
    pub(crate) fn new(client: &str) -> NeedSlot {
        NeedSlot {
            need: Mutex::default(),
            // 名称来自外部，会显示在系统验证框里：去掉控制字符并限制长度，不让它伪造整段说明。
            client: client
                .chars()
                .filter(|c| !c.is_control())
                .take(40)
                .collect(),
        }
    }

    pub(crate) fn record(&self, need: UserNeed) {
        let mut slot = self.need.lock().unwrap_or_else(|e| e.into_inner());
        slot.get_or_insert(need);
    }

    /// 用户已经完成了 keyboard-interactive 这一步；更早记下的其他原因保留。
    fn clear_keyboard_interactive(&self) {
        let mut slot = self.need.lock().unwrap_or_else(|e| e.into_inner());
        if *slot == Some(UserNeed::KeyboardInteractive) {
            *slot = None;
        }
    }

    pub(crate) fn get(&self) -> Option<UserNeed> {
        *self.need.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// MCP 发起的连接用的 `Interaction`（spec/mcp.md §2.4）。
///
/// - 验证码等 keyboard-interactive 提问：设置了 MFA 密钥的会话先走系统验证框，否则弹出验证码对话框，
///   写明是哪个客户端要登录。用户取消或超时即放弃。
/// - 账户密码、私钥口令：**立即**返回 `None`（按取消处理）并记下原因，不向用户提问。
pub(crate) struct NonInteractive {
    pub prompts: Arc<PromptTable>,
    pub session: SessionId,
    pub slot: Arc<NeedSlot>,
    pub otp: Arc<OtpFill>,
}

impl Interaction for NonInteractive {
    fn keyboard_interactive(
        &self,
        round: KbdRound,
    ) -> impl Future<Output = Option<Vec<String>>> + Send {
        let prompts = Arc::clone(&self.prompts);
        let session = self.session;
        let slot = Arc::clone(&self.slot);
        let otp = Arc::clone(&self.otp);
        async move {
            // 先记下原因：等用户超时的时候这个 future 会被直接丢弃，来不及再记。
            slot.record(UserNeed::KeyboardInteractive);
            let ask = |can_unlock_otp| {
                let request = round
                    .clone()
                    .into_prompt_request(Some(slot.client.clone()), can_unlock_otp);
                prompts.ask(Some(session), request, Expects::Kbd)
            };
            if otp.needs_own_dialog(&round).await {
                let mut response = ask(true).await;
                if response == Some(PromptResponse::UnlockOtp) {
                    // 没有解开（包括在系统框里点了取消）就回到手动输入，不再提供这个按钮。
                    response = match otp.answer(&round).await {
                        Some(answers) => Some(PromptResponse::Answers(answers)),
                        None => ask(false).await,
                    };
                }
                let answers = response.and_then(kanso_ssh::interaction::kbd_answers_from_response);
                if answers.is_some() {
                    slot.clear_keyboard_interactive();
                }
                return answers;
            }
            let mut answers = otp.answer(&round).await;
            // 在系统验证框里点了取消就是拒绝这次登录，不再换一个框接着问。
            if answers.is_none()
                && !otp.declined.load(Ordering::Relaxed)
                && !crate::otp::asks_for_password(&round)
            {
                answers = ask(false)
                    .await
                    .and_then(kanso_ssh::interaction::kbd_answers_from_response);
            }
            if answers.is_some() {
                slot.clear_keyboard_interactive();
            }
            answers
        }
    }

    fn credential(
        &self,
        _endpoint: &Endpoint,
        _user: &str,
        kind: CredentialKind,
    ) -> impl Future<Output = Option<(SecretString, bool)>> + Send {
        self.slot.record(match kind {
            CredentialKind::Password => UserNeed::Password,
            CredentialKind::KeyPassphrase { .. } => UserNeed::KeyPassphrase,
        });
        std::future::ready(None)
    }
}

/// 非交互连接用的主机密钥存储包装：只读，**不写入**。
///
/// kanso-ssh 对未知主机、以及已知主机的新算法密钥都会调用 `add`（ssh.md §3 的 accept-new）；
/// MCP 不能替用户信任新密钥（spec/mcp.md §2.4），所以 `add` 拒绝写入、返回错误让握手失败，
/// 并记下 `UnknownHostKey`。`lookup` 照常，已记录且匹配的主机密钥不受影响。
pub(crate) struct NonInteractiveHostKeys {
    pub inner: Arc<dyn HostKeyStore>,
    pub slot: Arc<NeedSlot>,
}

impl HostKeyStore for NonInteractiveHostKeys {
    fn lookup(&self, host: &str, port: u16) -> Result<Vec<KnownHostKey>, HostKeyStoreError> {
        self.inner.lookup(host, port)
    }

    fn add(
        &self,
        _host: &str,
        _port: u16,
        _key_type: &str,
        _key: &[u8],
    ) -> Result<(), HostKeyStoreError> {
        self.slot.record(UserNeed::UnknownHostKey);
        Err(HostKeyStoreError::Other {
            detail: "unknown host key is not recorded in non-interactive mode".to_owned(),
        })
    }

    fn replace_all(
        &self,
        _host: &str,
        _port: u16,
        _key_type: &str,
        _key: &[u8],
    ) -> Result<(), HostKeyStoreError> {
        // 非交互模式下 `confirm_host_key_change` 直接拒绝，正常不会走到这里；防御性地同样不写入。
        self.slot.record(UserNeed::ChangedHostKey);
        Err(HostKeyStoreError::Other {
            detail: "host key replacement is not allowed in non-interactive mode".to_owned(),
        })
    }
}

/// 从 core 的基础环境快照取出的 SSH 相关值（`new_with_base_env` 能覆盖，所以不直接读进程环境）。
#[derive(Clone, Debug, Default)]
pub(crate) struct SshEnv {
    /// `SSH_AUTH_SOCK`。
    pub agent_socket: Option<PathBuf>,
    /// `HOME`。
    pub home_dir: Option<PathBuf>,
}

/// 一个 SSH Profile（链上的一跳）解析出的连接目标。
#[derive(Clone, Debug)]
pub(crate) struct ConnectSpec {
    pub profile: ProfileId,
    /// Profile 名：作为这一跳的显示名，内层各跳的"经由 X"用它。
    pub name: String,
    /// 不含 `via`：链上的位置由 `connect_chain` 填。
    pub endpoint: Endpoint,
    pub user: String,
    pub auth: AuthMethod,
    /// 这一跳的保活配置（每跳用它自己 Profile 的配置）。
    pub keepalive: KeepaliveConfig,
}

/// 主机密钥存储与吊销查询（Direct 版是同一个 `KnownHostsFile`）。
#[derive(Clone)]
pub(crate) struct HostKeys {
    pub store: Arc<dyn HostKeyStore>,
    pub revoked: Option<Arc<dyn RevokedKeys>>,
}

/// 会话层 `SshConnector` 的 core 实现。
pub(crate) struct CoreSshConnector {
    pub prompts: Arc<PromptTable>,
    pub events: Arc<dyn EventSink>,
    pub secrets: Arc<dyn SecretStore>,
    pub otp: Option<Arc<dyn OtpVault>>,
    pub host_keys: HostKeys,
    pub env: SshEnv,
    /// 从外到内的各跳，最后一个是目标；无跳板时只有目标一项。
    /// 每一跳读**自己** Profile 的凭据（钥匙串）、用自己的认证方式。
    pub chain: Vec<ConnectSpec>,
    /// 第一跳的 ProxyCommand（与跳板机互斥，只能挂在最外层）。
    pub proxy_command: Option<String>,
    /// `Some` 表示 MCP 发起的连接：只为验证码提问、不自动信任未知主机密钥，需要人参与的原因记入这个槽。
    /// 跳板链的每一跳共用同一个槽与同一套规则。
    pub non_interactive: Option<Arc<NeedSlot>>,
}

impl CoreSshConnector {
    /// 读某一跳已保存的凭据。读失败当作没保存过（`SecretStore` 的约定、store-import.md §2）：
    /// 之后认证流程会向用户提问。
    async fn load_saved(&self, spec: &ConnectSpec, kind: SecretKind) -> Option<SecretString> {
        let secrets = Arc::clone(&self.secrets);
        let r = SecretRef {
            profile: spec.profile,
            kind,
        };
        // 钥匙串可能弹授权框而阻塞，必须在阻塞线程里访问。
        match tokio::task::spawn_blocking(move || secrets.get(&r)).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "failed to read saved credential, treating as absent");
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "credential read task failed, treating as absent");
                None
            }
        }
    }

    /// 保存用户在某一跳选择"记住"的凭据（存到那一跳自己的 Profile 下）；
    /// 失败只记日志并发 `Notice`，不影响会话。
    async fn save_remembered(
        &self,
        spec: &ConnectSpec,
        session: SessionId,
        items: Vec<RememberedCredential>,
    ) {
        for item in items {
            let kind = match item.kind {
                CredentialKind::Password => SecretKind::Password,
                CredentialKind::KeyPassphrase { .. } => SecretKind::KeyPassphrase,
            };
            let secrets = Arc::clone(&self.secrets);
            let r = SecretRef {
                profile: spec.profile,
                kind,
            };
            let secret = item.secret;
            let result = tokio::task::spawn_blocking(move || secrets.set(&r, &secret)).await;
            let detail = match result {
                Ok(Ok(())) => continue,
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
            tracing::warn!(%detail, "failed to save remembered credential");
            self.events.on_event(CoreEvent::Notice {
                session: Some(session),
                level: NoticeLevel::Warning,
                message: Message::SecretStoreFailed { detail },
            });
        }
    }
}

impl SshConnector for CoreSshConnector {
    fn connect(&self, session: SessionId) -> BoxFuture<Result<Connection, SshError>> {
        // 需要 'static：把用到的东西克隆进 async 块，而不是借 `&self`。
        let me = CoreSshConnector {
            prompts: Arc::clone(&self.prompts),
            events: Arc::clone(&self.events),
            secrets: Arc::clone(&self.secrets),
            otp: self.otp.clone(),
            host_keys: self.host_keys.clone(),
            env: self.env.clone(),
            chain: self.chain.clone(),
            proxy_command: self.proxy_command.clone(),
            non_interactive: self.non_interactive.clone(),
        };
        Box::pin(async move {
            // 非交互时换成"不写入"的主机密钥存储；吊销查询不涉及写入，照常。
            let host_store: Arc<dyn HostKeyStore> = match &me.non_interactive {
                Some(slot) => Arc::new(NonInteractiveHostKeys {
                    inner: Arc::clone(&me.host_keys.store),
                    slot: Arc::clone(slot),
                }),
                None => Arc::clone(&me.host_keys.store),
            };
            let mut hops = Vec::with_capacity(me.chain.len());
            for (i, spec) in me.chain.iter().enumerate() {
                // 私钥与 agent 认证也读密码：它们失败后会回退到密码（ssh.md §4.1）。
                let saved_password = me.load_saved(spec, SecretKind::Password).await;
                let saved_passphrase = match spec.auth {
                    AuthMethod::PublicKey { .. } => {
                        me.load_saved(spec, SecretKind::KeyPassphrase).await
                    }
                    AuthMethod::Password | AuthMethod::Agent => None,
                };
                hops.push(HopParams {
                    name: spec.name.clone(),
                    connect: ConnectParams {
                        endpoint: spec.endpoint.clone(),
                        user: spec.user.clone(),
                        auth: spec.auth.clone(),
                        saved_password,
                        saved_passphrase,
                        agent_socket: me.env.agent_socket.clone(),
                        home_dir: me.env.home_dir.clone(),
                        host_keys: Arc::clone(&host_store),
                        revoked_keys: me.host_keys.revoked.clone(),
                        keepalive: spec.keepalive.clone(),
                    },
                    proxy_command: if i == 0 {
                        me.proxy_command.clone()
                    } else {
                        None
                    },
                });
            }
            let otp = Arc::new(OtpFill {
                vault: me.otp.clone(),
                secrets: Arc::clone(&me.secrets),
                hops: me.chain.iter().map(|s| s.profile).collect(),
                client: me.non_interactive.as_ref().map(|s| s.client.clone()),
                used: Mutex::default(),
                declined: AtomicBool::new(false),
            });
            let chained = match &me.non_interactive {
                Some(slot) => {
                    let interaction = NonInteractive {
                        prompts: Arc::clone(&me.prompts),
                        session,
                        slot: Arc::clone(slot),
                        otp,
                    };
                    connect_chain(hops, &interaction).await?
                }
                None => {
                    let interaction = CoreInteraction {
                        prompts: Arc::clone(&me.prompts),
                        session,
                        otp,
                    };
                    connect_chain(hops, &interaction).await?
                }
            };
            // `remember` 与 `chain` 逐跳对应：每一跳的"记住"存回那一跳自己的 Profile。
            for (spec, items) in me.chain.iter().zip(chained.remember) {
                me.save_remembered(spec, session, items).await;
            }
            Ok(chained.connection)
        })
    }

    fn confirm_host_key_change(
        &self,
        session: SessionId,
        error: SshError,
    ) -> BoxFuture<Result<bool, SshError>> {
        let prompts = Arc::clone(&self.prompts);
        let store = Arc::clone(&self.host_keys.store);
        let non_interactive = self.non_interactive.clone();
        Box::pin(async move {
            let SshError::HostKeyChanged { endpoint, details } = error else {
                return Ok(false);
            };
            // 非交互：不提问、不替换记录，只记下原因并拒绝。
            if let Some(slot) = non_interactive {
                slot.record(UserNeed::ChangedHostKey);
                return Ok(false);
            }
            // 没有文件概念的存储（MAS 的数据库）没有位置信息：路径留空、行号 0。
            let (path, line) = details
                .known_hosts
                .as_ref()
                .map_or((String::new(), 0), |l| (l.path.clone(), l.line));
            let request = PromptRequest::HostKeyChanged {
                endpoint: endpoint.clone(),
                key_type: details.key_type.clone(),
                fingerprint_sha256: details.fingerprint.clone(),
                known_hosts_path: path,
                line,
            };
            // 主机密钥变更不经 kanso-ssh 的 `Interaction`，所以 180 秒超时要自己加（ssh.md §4.2 同理：
            // 窗口可能已关闭，不能让会话一直挂着）。超时丢弃 future，guard 发 `PromptDismissed`。
            let answer = tokio::time::timeout(
                PROMPT_TIMEOUT,
                prompts.ask(Some(session), request, Expects::HostKey),
            )
            .await;
            if !matches!(answer, Ok(Some(PromptResponse::AcceptHostKey))) {
                return Ok(false);
            }
            // 删除该主机所有旧记录再写入新密钥（ssh.md §3），成功后调用方自动重连。
            accept_changed_key(
                store,
                &endpoint.host,
                endpoint.port,
                &details.key_type,
                &details.key,
            )
            .await?;
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::platform::CollectingEventSink;

    fn table() -> (Arc<PromptTable>, Arc<CollectingEventSink>) {
        let sink = Arc::new(CollectingEventSink::new());
        (PromptTable::new(sink.clone()), sink)
    }

    fn request() -> PromptRequest {
        PromptRequest::ZmodemPickFiles
    }

    /// 一直等不到用户的验证框。
    struct IgnoredVault;
    struct IgnoredRequest(
        std::sync::mpsc::Sender<()>,
        Mutex<std::sync::mpsc::Receiver<()>>,
    );

    impl OtpVault for IgnoredVault {
        fn seal(&self, plain: &SecretString) -> Result<SecretString, kanso_secret::SecretError> {
            Ok(plain.clone())
        }

        fn request(&self, _: SecretString, _: Message) -> Box<dyn OtpRequest> {
            let (tx, rx) = std::sync::mpsc::channel();
            Box::new(IgnoredRequest(tx, Mutex::new(rx)))
        }

        fn shows_reason(&self) -> bool {
            true
        }
    }

    impl OtpRequest for IgnoredRequest {
        fn wait(&self) -> Result<SecretString, kanso_secret::SecretError> {
            let _ = self.1.lock().unwrap().recv();
            Err(kanso_secret::SecretError::AccessDenied)
        }

        fn cancel(&self) {
            let _ = self.0.send(());
        }
    }

    fn code_round() -> KbdRound {
        KbdRound {
            endpoint: Endpoint {
                host: "h".into(),
                port: 22,
                via: Vec::new(),
            },
            user: "u".into(),
            name: String::new(),
            instruction: String::new(),
            preamble: Vec::new(),
            questions: vec![kanso_types::prompt::KbdQuestion {
                text: "Verification code: ".into(),
                echo: false,
            }],
        }
    }

    fn otp_fill(profile: ProfileId) -> Arc<OtpFill> {
        let secrets = kanso_secret::MemorySecretStore::new();
        let key = SecretRef {
            profile,
            kind: SecretKind::Otp,
        };
        secrets.set(&key, &SecretString::new("sealed")).unwrap();
        Arc::new(OtpFill {
            vault: Some(Arc::new(IgnoredVault)),
            secrets: Arc::new(secrets),
            hops: vec![profile],
            client: Some("test".into()),
            used: Mutex::default(),
            declined: AtomicBool::new(false),
        })
    }

    /// 超时由 kanso-ssh 丢弃 future 实现；此时仍要报告“需要用户”，不能当成普通登录失败。
    #[tokio::test]
    async fn timed_out_system_dialog_still_reports_that_the_user_is_needed() {
        let slot = Arc::new(NeedSlot::new("test"));
        let interaction = NonInteractive {
            prompts: table().0,
            session: SessionId::from_raw(1),
            slot: Arc::clone(&slot),
            otp: otp_fill(ProfileId::new()),
        };
        let answer = interaction.keyboard_interactive(code_round());
        let r = tokio::time::timeout(Duration::from_millis(100), answer).await;
        assert!(r.is_err(), "用户没有确认，应该一直等");
        assert_eq!(slot.get(), Some(UserNeed::KeyboardInteractive));
    }

    #[tokio::test]
    async fn respond_delivers_and_clears_without_dismissed() {
        let (t, sink) = table();
        let t2 = Arc::clone(&t);
        let task = tokio::spawn(async move { t2.ask(None, request(), Expects::Kbd).await });
        while t.len() == 0 {
            tokio::task::yield_now().await;
        }
        let id = match sink.take().remove(0) {
            CoreEvent::Prompt { prompt, .. } => prompt,
            e => panic!("{e:?}"),
        };
        t.respond(id, PromptResponse::Answers(vec!["x".into()]));
        assert_eq!(
            task.await.unwrap(),
            Some(PromptResponse::Answers(vec!["x".into()]))
        );
        assert_eq!(t.len(), 0);
        assert!(
            sink.take().is_empty(),
            "已应答的提问不应再发 PromptDismissed"
        );
        // 过期 id 再应答：静默忽略。
        t.respond(id, PromptResponse::Cancel);
        assert!(sink.take().is_empty());
    }

    #[tokio::test]
    async fn mismatched_response_becomes_cancel() {
        let (t, sink) = table();
        let t2 = Arc::clone(&t);
        let task = tokio::spawn(async move { t2.ask(None, request(), Expects::Credential).await });
        while t.len() == 0 {
            tokio::task::yield_now().await;
        }
        let CoreEvent::Prompt { prompt, .. } = sink.take().remove(0) else {
            panic!()
        };
        t.respond(prompt, PromptResponse::AcceptHostKey);
        assert_eq!(task.await.unwrap(), Some(PromptResponse::Cancel));
    }

    #[tokio::test]
    async fn dropped_future_is_dismissed_and_removed() {
        let (t, sink) = table();
        // 模拟超时：future 被 timeout 丢弃。
        let r = tokio::time::timeout(
            Duration::from_millis(20),
            t.ask(None, request(), Expects::Kbd),
        )
        .await;
        assert!(r.is_err());
        assert_eq!(t.len(), 0);
        let events = sink.take();
        assert_eq!(events.len(), 2, "{events:?}");
        let (CoreEvent::Prompt { prompt: a, .. }, CoreEvent::PromptDismissed { prompt: b }) =
            (&events[0], &events[1])
        else {
            panic!("{events:?}")
        };
        assert_eq!(a, b);
    }

    #[tokio::test]
    async fn cancel_session_dismisses_only_that_session() {
        let (t, sink) = table();
        let (s1, s2) = (SessionId::from_raw(1), SessionId::from_raw(2));
        let (ta, tb) = (Arc::clone(&t), Arc::clone(&t));
        let a = tokio::spawn(async move { ta.ask(Some(s1), request(), Expects::Kbd).await });
        let b = tokio::spawn(async move { tb.ask(Some(s2), request(), Expects::Kbd).await });
        while t.len() < 2 {
            tokio::task::yield_now().await;
        }
        sink.take();
        t.cancel(Some(s1));
        assert_eq!(a.await.unwrap(), None);
        assert_eq!(t.len(), 1);
        let events = sink.take();
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(events[0], CoreEvent::PromptDismissed { .. }));
        t.cancel(None);
        assert_eq!(b.await.unwrap(), None);
        assert_eq!(t.len(), 0);
    }
}
