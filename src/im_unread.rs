//! 私信未读领域逻辑：口径计算、本地待确认已读账本、角标汇总、轮询调度与已读上报规则。
//!
//! 三个量的含义固定如下：
//!
//! - `ChatEntry.unread`：服务端已读游标推导出的真实未读（会话列表显示用）。
//!   优先用 init 响应里 ConversationSettingInfo 自带的本人游标；缺游标时才只读回退查
//!   `get_read_index`。ConversationInfoV2.field 10 不是未读数，不参与任何计算。
//! - `ChatEntry.local_cleared`：用户在本地点开会话后已清零、但服务端列表还没确认清掉的额度。
//!   [`UnreadLedger`] 是这组额度的权威账本，`ChatEntry.local_cleared` 只是随列表/缓存物化的镜像。
//! - `Shell.unread_messages`：主界面消息图标角标。会话列表变化时取 [`display_total`]；
//!   后台原生总量轮询返回时用 [`badge_from_native`] 扣除待确认额度，并以本地已展示未读为下限。

use crate::feed::{pb_fields, ChatEntry, ImMsg, ImMsgKind};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// 服务端返回的本人已读游标（ConversationSettingInfo 的 read_index/read_seq）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SelfReadCursor {
    pub read_index: i64,
    pub read_seq: i64,
}

/// 解析 get_read_index 响应，取本人在该会话的已读游标。
/// 响应结构：repeated field 1 { 1: uid, 3: read_index, 4: read_seq }。
pub(crate) fn parse_read_index_self_cursor(resp: &[u8], my_uid: i64) -> Option<SelfReadCursor> {
    if resp.is_empty() {
        return None;
    }
    let fs = pb_fields(resp).ok()?;
    let mut best: Option<SelfReadCursor> = None;
    let mut fallback: Option<SelfReadCursor> = None;
    for f in fs.iter().filter(|f| f.n == 1 && !f.raw.is_empty()) {
        let Ok(inner) = pb_fields(&f.raw) else { continue };
        let mut uid = 0i64;
        let mut cur = SelfReadCursor::default();
        for g in inner {
            match g.n {
                1 => uid = g.v as i64,
                3 => cur.read_index = g.v as i64,
                4 => cur.read_seq = g.v as i64,
                _ => {}
            }
        }
        if uid != 0 && fallback.is_none() {
            fallback = Some(cur);
        }
        if my_uid != 0 && uid == my_uid {
            if best.map(|b| cur.read_seq > b.read_seq).unwrap_or(true) {
                best = Some(cur);
            }
        }
    }
    best.or_else(|| if my_uid == 0 { fallback } else { None })
}

/// 真实未读 = 会话最新消息序号 - 本人已读序号（两者同为 seq 尺度）。
/// 没有本人已读记录（空响应）按 0 处理；缺少 seq 时用会话内索引差 / 10000 兜底。
pub(crate) fn unread_from_read_cursor(last_seq: i64, last_idx: i64, cursor: Option<SelfReadCursor>) -> u32 {
    let Some(c) = cursor else { return 0 };
    let unread: i64 = if last_seq > 0 {
        (last_seq - c.read_seq).max(0)
    } else if last_idx > 0 && c.read_index > 0 {
        ((last_idx - c.read_index) / 10_000).max(0)
    } else {
        0
    };
    unread.min(u32::MAX as i64) as u32
}

/// 只有用户可见的普通消息才计入未读；系统提示和带 do_not_increase_unread 标记的不算。
pub(crate) fn msg_counts_unread(m: &ImMsg) -> bool {
    !m.no_unread_increase && !matches!(m.kind, ImMsgKind::Hidden | ImMsgKind::Notice)
}

/// 用 init 响应里自带的最近消息计算真实未读：
/// 统计 seq 大于本人已读 seq 且会提升未读的可见消息；若最近消息窗口未覆盖到已读游标，
/// 则用 seq 差减去窗口内已知的免未读消息做保守估计。
pub(crate) fn unread_count_from_messages(msgs: &[ImMsg], cursor: SelfReadCursor, last_seq: i64, last_idx: i64) -> u32 {
    let has_seq = msgs.iter().any(|m| m.seq > 0) && last_seq > 0;
    if !has_seq {
        return unread_from_read_cursor(last_seq, last_idx, Some(cursor));
    }
    let mut count: i64 = 0;
    let mut suppressed: i64 = 0;
    let mut oldest = i64::MAX;
    for m in msgs {
        if m.seq > 0 {
            oldest = oldest.min(m.seq);
        }
        if m.seq > cursor.read_seq {
            if msg_counts_unread(m) {
                count += 1;
            } else {
                suppressed += 1;
            }
        }
    }
    if oldest == i64::MAX {
        return 0;
    }
    let covered = oldest <= cursor.read_seq.saturating_add(1);
    let unread = if covered {
        count
    } else {
        let total_new = (last_seq - cursor.read_seq).max(0);
        total_new.saturating_sub(suppressed).max(count)
    };
    unread.max(0).min(u32::MAX as i64) as u32
}

fn saturating_sum_u32<I: IntoIterator<Item = u32>>(values: I) -> u32 {
    let mut total: u64 = 0;
    for v in values {
        total = total.saturating_add(v as u64);
    }
    total.min(u32::MAX as u64) as u32
}

/// 会话列表的界面未读总数：只统计服务端真实未读 `unread`，本地已清零的额度不显示。
pub(crate) fn display_total(chats: &[ChatEntry]) -> u32 {
    saturating_sum_u32(chats.iter().map(|c| c.unread))
}

/// 已读上报请求里的 `total_unread_count`：界面未读 + 本地已读待确认额度。
pub(crate) fn server_visible_total(chats: &[ChatEntry]) -> u32 {
    saturating_sum_u32(chats.iter().map(|c| c.unread.saturating_add(c.local_cleared)))
}

/// 后台原生未读总数换算为界面角标：
/// 原生总量包含服务端尚未确认清除的旧未读，先减去本地待确认额度；
/// 再以本地会话列表已展示的未读数为下限，避免重复扣减把其它会话的真实未读压没。
pub(crate) fn badge_from_native(native_total: u32, pending_total: u32, local_shown: u32) -> u32 {
    native_total.saturating_sub(pending_total).max(local_shown)
}

/// 点开会话后的本地清零结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OpenReadClear {
    /// 本次从 `unread` 清掉的额度。
    pub cleared_now: u32,
    /// 清零后该会话累计待确认的本地已读额度（0 表示没有待确认项）。
    pub pending_total: u32,
}

/// 本地已读待确认账本：会话 id -> 本地已清但服务端列表尚未确认的未读额度。
#[derive(Clone, Debug, Default)]
pub(crate) struct UnreadLedger {
    pending: HashMap<String, u32>,
}

impl UnreadLedger {
    pub(crate) fn clear(&mut self) {
        self.pending.clear();
    }

    /// 用一份会话列表重建账本（登录恢复时按账号缓存重建）。
    pub(crate) fn seed_from_chats(&mut self, chats: &[ChatEntry]) {
        self.pending.clear();
        self.remember_chats(chats);
    }

    /// 增量记录列表里已有的待确认额度，不删除账本里其它条目（面板缓存铺底用）。
    pub(crate) fn remember_chats(&mut self, chats: &[ChatEntry]) {
        for c in chats {
            if c.local_cleared > 0 {
                self.pending.insert(c.id.clone(), c.local_cleared);
            }
        }
    }

    pub(crate) fn pending_total(&self) -> u32 {
        saturating_sum_u32(self.pending.values().copied())
    }

    #[cfg(test)]
    pub(crate) fn pending_for(&self, conv_id: &str) -> u32 {
        self.pending.get(conv_id).copied().unwrap_or(0)
    }

    /// 用户点开会话：立即把该会话未读并入本地待确认额度并清零显示未读。
    pub(crate) fn clear_on_open(&mut self, c: &mut ChatEntry) -> OpenReadClear {
        let cleared_now = c.unread;
        c.local_cleared = c.local_cleared.saturating_add(cleared_now);
        c.unread = 0;
        let pending_total = c.local_cleared;
        if pending_total > 0 {
            self.pending.insert(c.id.clone(), pending_total);
        } else {
            self.pending.remove(&c.id);
        }
        OpenReadClear { cleared_now, pending_total }
    }

    /// 合并一次服务端会话列表，返回账本是否发生变化（用于递增角标请求代次）。
    ///
    /// 对账规则（逐会话）：
    /// - 服务端未读 > 待确认额度：扣掉待确认部分，剩余 `unread` 继续显示，待确认额度保留；
    /// - 0 < 服务端未读 <= 待确认额度：全部视为旧未读尚未清完，继续记入待确认；
    /// - 服务端未读 = 0：视为服务端已确认清除，撤掉该会话的待确认额度；
    /// - 当前正打开的会话仍有服务端未读：并入待确认额度并清零显示。
    /// 列表里未返回的会话保持原账本条目，等待后续列表确认。
    pub(crate) fn apply_server_list(&mut self, list: &mut [ChatEntry], open_id: Option<&str>) -> bool {
        let mut changed = false;
        for ch in list.iter_mut() {
            // 镜像字段每次以服务端返回值为起点重新物化，避免沿用上一次列表的旧值。
            ch.local_cleared = 0;
            if let Some(&pending) = self.pending.get(&ch.id) {
                if pending > 0 {
                    if ch.unread > pending {
                        ch.unread -= pending;
                        ch.local_cleared = pending;
                    } else if ch.unread > 0 {
                        ch.local_cleared = ch.unread;
                        ch.unread = 0;
                    }
                }
            }
            if open_id == Some(ch.id.as_str()) && ch.unread > 0 {
                ch.local_cleared = ch.local_cleared.saturating_add(ch.unread);
                ch.unread = 0;
                changed = true;
            }
        }
        let mut next = self.pending.clone();
        for ch in list.iter() {
            if ch.local_cleared > 0 {
                if next.get(&ch.id).copied() != Some(ch.local_cleared) {
                    changed = true;
                }
                next.insert(ch.id.clone(), ch.local_cleared);
            } else if next.remove(&ch.id).is_some() {
                changed = true;
            }
        }
        self.pending = next;
        changed
    }
}

// ---------------------------------------------------------------- 后台轮询与已读上报规则

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnreadTask {
    Notices,
    Messages,
}

static UNREAD_JITTER_STATE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// 0..=max_inclusive 的轻量抖动，避免固定整秒轮询形成明显机器节奏。
pub(crate) fn unread_jitter_secs(max_inclusive: u64) -> u64 {
    use std::sync::atomic::Ordering;
    let mut x = UNREAD_JITTER_STATE.load(Ordering::Relaxed);
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    let next = x.max(1);
    UNREAD_JITTER_STATE.store(next, Ordering::Relaxed);
    next % (max_inclusive + 1)
}

pub(crate) fn unread_notice_interval() -> Duration {
    Duration::from_secs(30 + unread_jitter_secs(10))
}

pub(crate) fn unread_message_interval() -> Duration {
    if crate::render::is_minimized() {
        Duration::from_secs(120 + unread_jitter_secs(60))
    } else {
        Duration::from_secs(60 + unread_jitter_secs(15))
    }
}

pub(crate) fn unread_backoff_delay(fails: u32) -> Duration {
    match fails {
        1 => Duration::from_secs(60),
        2 => Duration::from_secs(120),
        3 => Duration::from_secs(300),
        _ => Duration::from_secs(600),
    }
}

/// 私信未读轮询遇到登录失效/风控验证时暂停，保留旧角标；不能像通知接口那样触发全局会话过期检查。
pub(crate) fn unread_auth_stop_err(err: &str) -> bool {
    crate::shell::is_session_expired_err(err)
        || err.contains("请先登录")
        || err.contains("未登录")
        || err.contains("HTTP 401")
        || err.contains("HTTP 403")
        || err.contains("需要安全验证")
        || err.contains("风控")
        || err.contains("verify")
        || err.contains("status 4 ")
        || err.contains("status 8 ")
}

/// 合并调度：同一时刻只允许一路后台未读请求；通知优先，其次私信。
pub(crate) fn unread_next_task(
    now: Instant,
    notice_due: Option<Instant>,
    message_due: Option<Instant>,
    messages_allowed: bool,
) -> Option<UnreadTask> {
    let notice_due = notice_due.map(|t| now >= t).unwrap_or(true);
    let message_due = messages_allowed && message_due.map(|t| now >= t).unwrap_or(true);
    if notice_due {
        Some(UnreadTask::Notices)
    } else if message_due {
        Some(UnreadTask::Messages)
    } else {
        None
    }
}

/// 待发送的会话已读上报参数（本地已清零，等待隐藏页同源网络上下文回执）。
#[derive(Clone, Debug)]
pub(crate) struct PendingMarkRead {
    pub conv_id: String,
    pub conv_type: i32,
    pub short_id: i64,
    pub read_index: i64,
    pub conv_unread_count: u32,
    pub total_unread_count: u32,
}

/// 从已清零的会话条目构造已读上报参数。
pub(crate) fn pending_mark_read(c: &ChatEntry, chats: &[ChatEntry]) -> PendingMarkRead {
    PendingMarkRead {
        conv_id: c.id.clone(),
        conv_type: c.conv_type,
        short_id: c.short_id,
        read_index: c.last_msg_index,
        conv_unread_count: c.local_cleared,
        total_unread_count: server_visible_total(chats),
    }
}

/// 已读上报总开关：默认关闭，需显式设置 `RUSTDY_IM_MARK_READ=1` 才启用；`0/false/off/no` 关闭。
pub(crate) fn im_mark_read_enabled() -> bool {
    match std::env::var("RUSTDY_IM_MARK_READ") {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !(v.is_empty() || v == "0" || v == "false" || v == "off" || v == "no")
        }
        Err(_) => false,
    }
}

/// 隐藏页不可用/超时属于可跳过的暂时状态，不计入风控失败。
pub(crate) fn im_mark_read_page_skip_err(err: &str) -> bool {
    err.contains("隐藏页")
}

/// 已读上报普通失败退避（不立即重试，等待用户下次进入或退避窗口结束）。
pub(crate) fn im_mark_read_backoff_delay(fails: u32) -> Duration {
    match fails {
        1 => Duration::from_secs(30),
        2 => Duration::from_secs(60),
        3 => Duration::from_secs(120),
        _ => Duration::from_secs(300),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(id: &str, unread: u32, local_cleared: u32) -> ChatEntry {
        ChatEntry {
            id: id.to_string(),
            unread,
            local_cleared,
            ..Default::default()
        }
    }

    #[test]
    fn unread_cursor_and_message_window_rules() {
        assert_eq!(unread_from_read_cursor(6981, 1672502469810000, None), 0, "空 read_index 按 0 未读");
        assert_eq!(
            unread_from_read_cursor(24060, 1672502640600000, Some(SelfReadCursor { read_index: 1672502640580000, read_seq: 24058 })),
            2
        );
        assert_eq!(unread_from_read_cursor(10, 0, Some(SelfReadCursor::default())), 10);
        assert_eq!(
            unread_from_read_cursor(0, 1672502640600000, Some(SelfReadCursor { read_index: 1672502640580000, read_seq: 0 })),
            2
        );

        let msgs = vec![
            ImMsg { seq: 11, kind: ImMsgKind::Text, ..Default::default() },
            ImMsg { seq: 12, kind: ImMsgKind::Notice, ..Default::default() },
            ImMsg { seq: 13, kind: ImMsgKind::Text, no_unread_increase: true, ..Default::default() },
            ImMsg { seq: 14, kind: ImMsgKind::Text, ..Default::default() },
        ];
        let cursor = SelfReadCursor { read_index: 1672502400110000, read_seq: 11 };
        assert_eq!(unread_count_from_messages(&msgs, cursor, 14, 1672502400140000), 1);
        // 最近消息窗口未覆盖已读游标（11）时：seq 差 19 条减去窗口内 1 条免未读 = 18。
        let partial = vec![
            ImMsg { seq: 20, kind: ImMsgKind::Text, ..Default::default() },
            ImMsg { seq: 21, kind: ImMsgKind::Notice, ..Default::default() },
        ];
        assert_eq!(unread_count_from_messages(&partial, cursor, 30, 1672502400300000), 18);
        // 窗口覆盖到游标后一位（19）时改按逐条计数：只有 seq 20 的可见消息计入未读。
        let covered = SelfReadCursor { read_index: 1672502400190000, read_seq: 19 };
        assert_eq!(unread_count_from_messages(&partial, covered, 30, 1672502400300000), 1);
    }

    #[test]
    fn ledger_clear_on_open_accumulates_and_clears() {
        let mut ledger = UnreadLedger::default();
        let mut c = chat("c1", 3, 2);
        let opened = ledger.clear_on_open(&mut c);
        assert_eq!(opened, OpenReadClear { cleared_now: 3, pending_total: 5 });
        assert_eq!((c.unread, c.local_cleared), (0, 5));
        assert_eq!(ledger.pending_for("c1"), 5);

        // 已经清零后再点开，不重复累加。
        let again = ledger.clear_on_open(&mut c);
        assert_eq!(again, OpenReadClear { cleared_now: 0, pending_total: 5 });
        assert_eq!(ledger.pending_for("c1"), 5);

        // 没有未读也没有待确认额度时不残留账本条目。
        let mut clean = chat("c2", 0, 0);
        assert_eq!(ledger.clear_on_open(&mut clean).pending_total, 0);
        assert_eq!(ledger.pending_for("c2"), 0);
        assert_eq!(ledger.pending_total(), 5);
    }

    #[test]
    fn ledger_server_merge_drains_pending_and_confirms_zero() {
        let mut ledger = UnreadLedger::default();
        ledger.seed_from_chats(&[chat("a", 0, 5), chat("x", 0, 4)]);
        // 服务端未读 3 小于待确认 5：全部视为旧未读未清完，继续挂账。
        let mut list = vec![chat("a", 3, 0)];
        assert!(ledger.apply_server_list(&mut list, None));
        assert_eq!((list[0].unread, list[0].local_cleared), (0, 3));
        assert_eq!(ledger.pending_for("a"), 3);
        assert_eq!(ledger.pending_for("x"), 4, "列表未返回的会话保持原账本");

        // 服务端未读 0：确认清除，撤掉账本条目。
        let mut list = vec![chat("a", 0, 0)];
        assert!(ledger.apply_server_list(&mut list, None));
        assert_eq!(ledger.pending_for("a"), 0);
        assert_eq!((list[0].unread, list[0].local_cleared), (0, 0));

        // 服务端未读 8 大于待确认 4：扣掉待确认后其余继续显示，且账本未变化。
        let mut list = vec![chat("x", 8, 0)];
        assert!(!ledger.apply_server_list(&mut list, None));
        assert_eq!((list[0].unread, list[0].local_cleared), (4, 4));
        assert_eq!(ledger.pending_for("x"), 4);
    }

    #[test]
    fn ledger_server_merge_folds_open_conversation_unread_into_pending() {
        let mut ledger = UnreadLedger::default();
        let mut list = vec![chat("open", 4, 0), chat("other", 2, 0)];
        let changed = ledger.apply_server_list(&mut list, Some("open"));
        assert!(changed);
        assert_eq!((list[0].unread, list[0].local_cleared), (0, 4));
        assert_eq!((list[1].unread, list[1].local_cleared), (2, 0));
        assert_eq!(ledger.pending_for("open"), 4);
        assert_eq!(ledger.pending_total(), 4);
    }

    #[test]
    fn totals_and_badge_formula() {
        let chats = vec![chat("a", 2, 5), chat("b", 3, 0)];
        assert_eq!(display_total(&chats), 5);
        assert_eq!(server_visible_total(&chats), 10);
        assert_eq!(display_total(&[]), 0);
        let huge = vec![chat("a", u32::MAX, 0), chat("b", 1, 0)];
        assert_eq!(display_total(&huge), u32::MAX);
        assert_eq!(server_visible_total(&huge), u32::MAX);

        assert_eq!(badge_from_native(10, 4, 3), 6);
        assert_eq!(badge_from_native(2, 4, 3), 3, "本地已展示未读是下限");
        assert_eq!(badge_from_native(0, 0, 7), 7);
        assert_eq!(badge_from_native(7, 7, 0), 0);
    }

    #[test]
    fn mark_read_request_uses_local_pending_and_visible_total() {
        let mut c = chat("c", 2, 3);
        c.conv_type = 1;
        c.short_id = 42;
        c.last_msg_index = 12345;
        let chats = vec![c.clone(), chat("d", 4, 1)];
        let req = pending_mark_read(&c, &chats);
        assert_eq!(req.conv_id, "c");
        assert_eq!(req.read_index, 12345);
        assert_eq!(req.conv_unread_count, 3);
        assert_eq!(req.total_unread_count, 10);
    }

    #[test]
    fn unread_backoff_and_auth_stop_rules() {
        assert_eq!(unread_backoff_delay(1), Duration::from_secs(60));
        assert_eq!(unread_backoff_delay(2), Duration::from_secs(120));
        assert_eq!(unread_backoff_delay(3), Duration::from_secs(300));
        assert_eq!(unread_backoff_delay(4), Duration::from_secs(600));
        assert_eq!(unread_backoff_delay(99), Duration::from_secs(600));
        assert!(unread_auth_stop_err("未登录"));
        assert!(unread_auth_stop_err("/v1/message/get_message_by_init HTTP 401"));
        assert!(unread_auth_stop_err("/v1/message/get_message_by_init HTTP 403"));
        assert!(unread_auth_stop_err("status 8 用户未登录"));
        assert!(!unread_auth_stop_err("请求超时"));
    }

    #[test]
    fn merged_scheduler_prioritizes_notices_and_respects_gate() {
        let now = Instant::now();
        let past = now - Duration::from_secs(1);
        let future = now + Duration::from_secs(30);
        assert_eq!(unread_next_task(now, None, None, true), Some(UnreadTask::Notices));
        assert_eq!(unread_next_task(now, Some(future), None, true), Some(UnreadTask::Messages));
        assert_eq!(unread_next_task(now, Some(future), Some(past), false), None);
        assert_eq!(unread_next_task(now, Some(past), Some(past), true), Some(UnreadTask::Notices));
        assert_eq!(unread_next_task(now, Some(past), Some(future), true), Some(UnreadTask::Notices));
        assert_eq!(unread_next_task(now, Some(future), Some(future), true), None);
    }

    #[test]
    fn unread_intervals_stay_in_jitter_bounds() {
        for _ in 0..80 {
            let n = unread_notice_interval().as_secs();
            assert!((30..=40).contains(&n), "notice interval out of range: {}", n);
            let m = unread_message_interval().as_secs();
            assert!((60..=180).contains(&m), "message interval out of range: {}", m);
        }
    }
}