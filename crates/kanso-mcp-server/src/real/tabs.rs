//! MCP 打开的标签登记表（spec/mcp.md §3.3）：`标签 -> 打开它的客户端编号`，跨客户端共享。
//!
//! 只有这张表里的标签才算"由 MCP 打开"，`kanso_close_tab` 据此限制只能关自己打开的标签。
//! 客户端断开时它的条目全部移除（标签变成普通标签），之后任何客户端都不能再关闭它。
//! 这些标签转入"遗留"表，闲置满 [`ORPHAN_GRACE`] 后由 [`McpTabs::sweep`] 自动关闭。
//!
//! # 锁与回调
//!
//! 与 `Registry` 一样，delegate 回调在持表锁时发出，保证宿主看到的"打开 / 释放"顺序与表的变化一致
//! （回调契约禁止重入）。加锁顺序：`McpTabs` → `Registry`（登记时要读客户端信息）；`Registry` 从不反向取本表的锁。
//! 本表在每次 `start` 重建，不跨 stop/start 保留：停止时所有客户端都已断开，条目本来就要清掉。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use kanso_core::Core;
use kanso_types::SessionId;
use kanso_types::event::{Activity, SessionState};
use kanso_types::profile::SessionKind;
use tokio::sync::Notify;

use super::gate::TabGate;
use super::registry::Registry;
use crate::McpServerDelegate;

/// 客户端断开后，它打开的标签闲置多久自动关闭（spec/mcp.md §3.3）。
pub(super) const ORPHAN_GRACE: Duration = Duration::from_secs(5 * 60);

struct Owner {
    client: u64,
    /// 打开时设置的标题；之后不同说明用户改过名。
    title: Option<String>,
}

struct Orphan {
    title: Option<String>,
    /// 客户端断开或最近一次被 MCP 使用的时刻。
    idle_since: Instant,
}

/// 遗留标签的处理办法。
enum Verdict {
    /// 标签已不在，或用户操作过：不再管它。
    Forget,
    /// 还在使用，下次再看。
    Keep,
    Close,
}

#[derive(Default)]
pub(super) struct McpTabs {
    owners: Mutex<HashMap<SessionId, Owner>>,
    /// 加锁顺序：`owners` → `orphans`。
    orphans: Mutex<HashMap<SessionId, Orphan>>,
    /// 有新的遗留标签时唤醒清理任务。
    pub(super) orphaned: Notify,
}

impl McpTabs {
    fn lock(&self) -> MutexGuard<'_, HashMap<SessionId, Owner>> {
        // 只是一张映射表，没有跨字段不变式，中毒后继续使用。
        self.owners.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn orphans(&self) -> MutexGuard<'_, HashMap<SessionId, Orphan>> {
        self.orphans.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 登记 `client_id` 打开了 `tab`，并回调 `on_session_opened`。返回 `false` 表示该客户端已经断开：
    /// 不登记也不回调，标签留作普通标签。
    ///
    /// 存在性检查、登记、回调在同一把表锁内完成：连接任务结束时先从 `Registry` 移除客户端、再取本表的锁清理
    /// （见 `conn::handle`）。若检查通过则登记一定先于清理，清理能看到它；若检查未通过则不会留下孤儿条目。
    /// 没有这层保证，"打开标签的调用恰好在客户端断开时完成"会让标签永远带着"由 MCP 打开"标记。
    pub(super) fn register(
        &self,
        registry: &Registry,
        delegate: &Arc<dyn McpServerDelegate>,
        tab: SessionId,
        client_id: u64,
        title: Option<String>,
    ) -> bool {
        let mut owners = self.lock();
        let Some(client) = registry.client(client_id) else {
            return false;
        };
        owners.insert(
            tab,
            Owner {
                client: client_id,
                title,
            },
        );
        delegate.on_session_opened(tab, client);
        true
    }

    /// 标签是不是由 MCP 打开的（任一客户端）。
    pub(super) fn contains(&self, tab: SessionId) -> bool {
        self.lock().contains_key(&tab)
    }

    /// 标签是不是 `client_id` 打开的。
    pub(super) fn is_owner(&self, tab: SessionId, client_id: u64) -> bool {
        self.lock().get(&tab).is_some_and(|o| o.client == client_id)
    }

    /// 仅当标签是 `client_id` 打开的才移除并返回 `true`。检查与移除原子完成，
    /// 两个并发的 `kanso_close_tab` 只会有一个成功去关闭标签。
    pub(super) fn remove_if_owner(&self, tab: SessionId, client_id: u64) -> bool {
        let mut owners = self.lock();
        if owners.get(&tab).is_some_and(|o| o.client == client_id) {
            owners.remove(&tab);
            true
        } else {
            false
        }
    }

    /// 清掉已被用户关闭的标签的条目；`exists` 判断标签是否还在。
    pub(super) fn prune(&self, exists: impl Fn(SessionId) -> bool) {
        self.lock().retain(|tab, _| exists(*tab));
    }

    /// 客户端断开：移除它打开的全部条目，并对仍存在的标签回调 `on_session_released`
    /// （变成普通标签，并转入遗留表）。已被用户关掉的标签没有可去标记的对象，不回调。
    pub(super) fn release_client(
        &self,
        delegate: &Arc<dyn McpServerDelegate>,
        client_id: u64,
        now: Instant,
        exists: impl Fn(SessionId) -> bool,
    ) {
        let mut owners = self.lock();
        let mut released: Vec<SessionId> = owners
            .iter()
            .filter(|(_, owner)| owner.client == client_id)
            .map(|(tab, _)| *tab)
            .collect();
        // HashMap 无序；按标签 id 排序，让回调顺序稳定。
        released.sort_by_key(|tab| tab.raw());
        for tab in released {
            let title = owners.remove(&tab).and_then(|o| o.title);
            if exists(tab) {
                self.orphans().insert(
                    tab,
                    Orphan {
                        title,
                        idle_since: now,
                    },
                );
                delegate.on_session_released(tab);
            }
        }
        self.orphaned.notify_one();
    }

    pub(super) fn has_orphans(&self) -> bool {
        !self.orphans().is_empty()
    }

    /// 另一个客户端用了遗留标签：重新计时。
    pub(super) fn touch(&self, tab: SessionId, now: Instant) {
        if let Some(orphan) = self.orphans().get_mut(&tab) {
            orphan.idle_since = now;
        }
    }

    /// 关闭闲置到期的遗留标签（spec/mcp.md §3.3）。同步读 core，调用方放进阻塞线程池。
    pub(super) fn sweep(
        &self,
        core: &Core,
        gate: &Arc<TabGate>,
        delegate: &Arc<dyn McpServerDelegate>,
        now: Instant,
    ) {
        let due: Vec<(SessionId, Option<String>)> = self
            .orphans()
            .iter()
            .filter(|(_, o)| o.idle_since + ORPHAN_GRACE <= now)
            .map(|(tab, o)| (*tab, o.title.clone()))
            .collect();
        for (tab, title) in due {
            // 持有写权直到关闭完成，避免恰好关掉别的客户端正要写入的标签。
            let Ok(_lease) = gate.acquire(tab) else {
                continue;
            };
            match judge(core, tab, title.as_deref()) {
                Verdict::Keep => {}
                Verdict::Forget => {
                    self.orphans().remove(&tab);
                }
                Verdict::Close => {
                    self.orphans().remove(&tab);
                    core.close_session(tab);
                    delegate.on_session_closed(tab);
                }
            }
        }
    }
}

fn judge(core: &Core, tab: SessionId, title: Option<&str>) -> Verdict {
    let Some(status) = core.mcp_session_status(tab) else {
        return Verdict::Forget;
    };
    if status.user_touched || status.info.custom_title.as_deref() != title {
        return Verdict::Forget;
    }
    if status.transferring || status.sender_active {
        return Verdict::Keep;
    }
    match status.info.state {
        SessionState::Closed(_) => Verdict::Close,
        // 纯 SFTP 标签没有命令可判断是否空闲，只在断开后关闭。
        SessionState::Connected
            if status.activity == Activity::Idle && status.info.kind != SessionKind::Sftp =>
        {
            Verdict::Close
        }
        SessionState::Connected | SessionState::Connecting => Verdict::Keep,
    }
}
