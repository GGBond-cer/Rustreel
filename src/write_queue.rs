//! 交互写接口统一队列（隐藏官方页通道）与乐观状态协调。
//!
//! 设计要点（对齐官方网页端实测约束）：
//! - 所有需要登录态的网页写接口都在登录过的官方隐藏页里由页面自己的安全 SDK 发送，
//!   由页面补齐 `a_bogus`、`msToken`、ticket-guard 与 `x-tt-session-dtrait`，不自己拼签名塞进 URL。
//! - 同一交互目标（同一视频赞/收藏、同一评论赞/踩）在未发出的排队阶段合并为最新意图，
//!   避免连点产生来回震荡写请求。
//! - 结果回写 UI 前校验 `desired` 是否仍等于该请求的 `on`：若用户已做了更新的点击，
//!   旧请求只更新 `confirmed` 基线，不覆盖 UI、不弹过期错误 toast、不做盲回滚。
//! - 队列按优先级 + FIFO 出队，绝不进入 `feed-worker` 与拉流/上报抢串行通道。

use serde_json::Value;
use std::collections::HashMap;

use crate::feed::query_escape;

/// 与隐藏官方页同源（官方 PC 页内 fetch 默认走 www.douyin.com，避免跨域 CORS 预检；与已验证的关注回退同源一致）。
pub const WRITE_HOST: &str = "https://www.douyin.com";
pub const FORM_CT: &str = "application/x-www-form-urlencoded; charset=UTF-8";
pub const JSON_CT: &str = "application/json";
/// 参考实现 `sendResult` 中写请求使用的官方基础 query（不附 `msToken`/`a_bogus`，交给页面 SDK 注入）。
pub const WRITE_BASE_QUERY: &str =
    "device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=170400&version_name=17.4.0";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WriteKey {
    VideoLike(String),
    VideoCollect(String),
    CommentLike(String),
    CommentDislike(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// 视频赞 / 收藏：最高频、用户感知最直接。
    VideoToggle = 0,
    /// 评论赞 / 评论踩：同一优先级保证「先取消赞再点踩」严格按入队顺序执行。
    CommentToggle = 1,
    /// 其它一次性写操作（发评论、不感兴趣、弹幕、稍后再看）。
    Other = 2,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WriteKind {
    VideoLike { aweme_id: String, on: bool },
    VideoCollect { aweme_id: String, aweme_type: i64, on: bool },
    VideoDislike { aweme_id: String },
    CommentLike { aweme_id: String, cid: String, level: u32, on: bool },
    CommentDislike { aweme_id: String, cid: String, level: u32, on: bool },
    CommentPublish { aweme_id: String, text: String, reply_id: String, reply_to_reply_id: String, text_extra: String },
    Danmaku { aweme_id: String, uid: String, offset_ms: u64, text: String },
    WatchLater { aweme_id: String },
}

impl WriteKind {
    pub fn key(&self) -> Option<WriteKey> {
        match self {
            WriteKind::VideoLike { aweme_id, .. } => Some(WriteKey::VideoLike(aweme_id.clone())),
            WriteKind::VideoCollect { aweme_id, .. } => Some(WriteKey::VideoCollect(aweme_id.clone())),
            WriteKind::CommentLike { cid, .. } => Some(WriteKey::CommentLike(cid.clone())),
            WriteKind::CommentDislike { cid, .. } => Some(WriteKey::CommentDislike(cid.clone())),
            _ => None,
        }
    }

    pub fn priority(&self) -> Priority {
        match self {
            WriteKind::VideoLike { .. } | WriteKind::VideoCollect { .. } => Priority::VideoToggle,
            WriteKind::CommentLike { .. } | WriteKind::CommentDislike { .. } => Priority::CommentToggle,
            _ => Priority::Other,
        }
    }

    pub fn target_on(&self) -> Option<bool> {
        match self {
            WriteKind::VideoLike { on, .. }
            | WriteKind::VideoCollect { on, .. }
            | WriteKind::CommentLike { on, .. }
            | WriteKind::CommentDislike { on, .. } => Some(*on),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            WriteKind::VideoLike { .. } => "video_like",
            WriteKind::VideoCollect { .. } => "video_collect",
            WriteKind::VideoDislike { .. } => "video_dislike",
            WriteKind::CommentLike { .. } => "comment_like",
            WriteKind::CommentDislike { .. } => "comment_dislike",
            WriteKind::CommentPublish { .. } => "comment_publish",
            WriteKind::Danmaku { .. } => "danmaku",
            WriteKind::WatchLater { .. } => "watchlater",
        }
    }
}

#[derive(Clone, Debug)]
pub struct QueuedWrite {
    pub id: u64,
    pub seq: u64,
    pub kind: WriteKind,
}

pub struct PageWriteRequest {
    pub url: String,
    pub content_type: String,
    pub body: String,
    /// 页内最大尝试次数（实测常规写为 3，dislike 明确为 1）。
    pub tries: u32,
    /// 收到 HTTP 200 非零 `status_code`（非 8）时是否也重试。
    /// 发评论等怕重复落库的接口为 false：只在网关层拒绝（403/5xx/空响应/传输错误）时重试。
    pub retry_biz: bool,
}

fn write_url(path: &str, extra: &str) -> String {
    let mut q = WRITE_BASE_QUERY.to_string();
    if !extra.is_empty() {
        q.push('&');
        q.push_str(extra);
    }
    format!("{}{}?{}", WRITE_HOST, path, q)
}

/// 构造隐藏官方页内 `fetch` 直接使用的 URL / Content-Type / body。
pub fn build_request(kind: &WriteKind) -> PageWriteRequest {
    match kind {
        WriteKind::VideoLike { aweme_id, on } => PageWriteRequest {
            url: write_url("/aweme/v1/web/commit/item/digg/", ""),
            content_type: FORM_CT.into(),
            body: format!("aweme_id={}&item_type=0&type={}", query_escape(aweme_id), if *on { 1 } else { 0 }),
            tries: 3,
            retry_biz: true,
        },
        WriteKind::VideoCollect { aweme_id, aweme_type, on } => PageWriteRequest {
            url: write_url("/aweme/v1/web/aweme/collect/", ""),
            content_type: FORM_CT.into(),
            body: format!(
                "action={}&aweme_id={}&aweme_type={}",
                if *on { 1 } else { 0 },
                query_escape(aweme_id),
                aweme_type
            ),
            tries: 3,
            retry_biz: true,
        },
        WriteKind::CommentLike { aweme_id, cid, level, on } => {
            // 官方模块 35040 / 参考实现 SetCommentLiked：参数全部在 query，body 为空；路径无末尾斜杠。
            // 取消点赞是 digg_type=2（传 0 会被服务端判 status_code=5 参数不合法）。
            let extra = format!(
                "cid={}&aweme_id={}&digg_type={}&channel_id=0&app_name=aweme&item_type=0&level={}&enter_from=video_detail&previous_page=video_detail",
                query_escape(cid),
                query_escape(aweme_id),
                if *on { 1 } else { 2 },
                level
            );
            PageWriteRequest {
                url: write_url("/aweme/v1/web/comment/digg", &extra),
                content_type: FORM_CT.into(),
                body: String::new(),
                tries: 3,
                retry_biz: true,
            }
        }
        WriteKind::CommentDislike { aweme_id, cid, level, on } => {
            // digg_type=3 点踩 / 4 取消点踩（同 `/aweme/v1/web/comment/digg`）。
            let extra = format!(
                "cid={}&aweme_id={}&digg_type={}&channel_id=0&app_name=aweme&item_type=0&level={}&enter_from=video_detail&previous_page=video_detail",
                query_escape(cid),
                query_escape(aweme_id),
                if *on { 3 } else { 4 },
                level
            );
            PageWriteRequest {
                url: write_url("/aweme/v1/web/comment/digg", &extra),
                content_type: FORM_CT.into(),
                body: String::new(),
                tries: 3,
                retry_biz: true,
            }
        }
        WriteKind::VideoDislike { aweme_id } => {
            // 参考实现 MarkNotInterested：query 与 body 均带 aweme_id，tries=1。
            let item = format!("aweme_id={}", query_escape(aweme_id));
            PageWriteRequest {
                url: write_url("/aweme/v1/web/commit/dislike/item/", &item),
                content_type: FORM_CT.into(),
                body: item,
                tries: 1,
                retry_biz: false,
            }
        }
        WriteKind::CommentPublish { aweme_id, text, reply_id, reply_to_reply_id, text_extra } => {
            let mut body = format!("aweme_id={}", query_escape(aweme_id));
            if !reply_id.is_empty() {
                body.push_str(&format!("&reply_id={}", query_escape(reply_id)));
            }
            if !reply_to_reply_id.is_empty() && reply_to_reply_id != "0" && reply_to_reply_id != reply_id {
                body.push_str(&format!("&reply_to_reply_id={}", query_escape(reply_to_reply_id)));
            }
            let te = if text_extra.trim().is_empty() { "[]" } else { text_extra.as_str() };
            body.push_str(&format!(
                "&comment_send_celltime=0&comment_video_celltime=0&one_level_comment_rank=-1&paste_edit_method=non_paste&text={}&text_extra={}",
                query_escape(text),
                query_escape(te)
            ));
            PageWriteRequest {
                url: write_url("/aweme/v1/web/comment/publish", "app_name=aweme&enter_from=video_detail&previous_page=video_detail"),
                content_type: FORM_CT.into(),
                body,
                tries: 2,
                retry_biz: false,
            }
        }
        WriteKind::Danmaku { aweme_id, uid, offset_ms, text } => {
            // 官方模块：item_id/offset_time/text/user_id 等放 query，空 form body。
            let extra = format!(
                "item_id={}&offset_time={}&text={}&user_id={}&enter_from=video_detail&previous_page=video_detail",
                query_escape(aweme_id),
                offset_ms,
                query_escape(text),
                query_escape(uid)
            );
            PageWriteRequest {
                url: write_url("/aweme/v1/web/danmaku/post_v2/", &extra),
                content_type: FORM_CT.into(),
                body: String::new(),
                tries: 3,
                retry_biz: true,
            }
        }
        WriteKind::WatchLater { aweme_id } => {
            // 官方与参考实现均为纯 JSON（无尾随冒号），Content-Type: application/json。
            let body = serde_json::json!({
                "item_to_playinfo": {
                    aweme_id.clone(): { "play_duration": 0, "loop_status": 0 }
                },
                "action_type": 1
            })
            .to_string();
            PageWriteRequest {
                url: write_url("/aweme/v1/web/watchlater/upsert/", ""),
                content_type: JSON_CT.into(),
                body,
                tries: 2,
                retry_biz: false,
            }
        }
    }
}

pub fn json_i64(v: &Value, key: &str) -> Option<i64> {
    v.get(key).and_then(|x| x.as_i64().or_else(|| x.as_u64().map(|u| u as i64)).or_else(|| x.as_str().and_then(|s| s.trim().parse().ok())))
}

/// 解析页面内写接口回执（对齐官方前端模块与参考实现 `outcome()`）：
/// - `status_code` 必须存在且为 0 才算成功；缺失（多为 HTML 验证页/网关异常）返回可重试 Err，绝不 `unwrap_or(0)` 当成功；
/// - 只有 `status_code == 8` 是未登录；`status_code == 4` 是风控/身份验证，文案不带“用户未登录”，避免误触发强制重新登录；
/// - 点赞对齐官方 `item/digg` 封装模块（client-entry~4.31325f04.js）：`status_code===0 && is_digg===undefined` 时官方置 `statusCode=-1` 判异常，
///   因此要求 `is_digg` 字段在场（允许布尔/数字/字符串），但**绝不把 `is_digg` 取值与目标 `on` 比对**——官方调用方（client-entry~63949b7a / routes-route）
///   只解构 `statusCode`，成功分支完全按本地请求 `action` 更新 UI；服务端幂等/合并回包常出现 `status_code=0, is_digg=false`（也是客户端误报“抖音未更新点赞状态”的根因）；
/// - 收藏官方响应本身没有 `is_collect` 字段（官方模块 303476 只取 `status_code`），不臆造 `is_collect` 校验。
pub fn parse_write_response(kind: &WriteKind, text: &str) -> Result<Value, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("响应解析失败：{}", e))?;
    let code = json_i64(&v, "status_code").or_else(|| json_i64(&v, "statusCode"));
    let Some(code) = code else {
        return Err(format!("{}响应缺少 status_code（疑似网关拦截或验证页）", kind.label()));
    };
    let msg = v.get("status_msg").or_else(|| v.get("statusMsg")).and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let msg_short: String = msg.chars().take(48).collect();
    if code == 8 {
        return Err(format!("用户未登录 status_code=8 {}", msg_short).trim_end().to_string());
    }
    if code == 4 {
        return Err(format!("{}触发风控或身份验证 status_code=4 {}", kind.label(), msg_short).trim_end().to_string());
    }
    if code != 0 {
        if msg_short.is_empty() {
            return Err(format!("{} status_code={}", kind.label(), code));
        }
        return Err(format!("{} status_code={} msg={}", kind.label(), code, msg_short));
    }
    if matches!(kind, WriteKind::CommentPublish { .. }) && v.get("comment").map(|c| c.is_null()).unwrap_or(false) {
        return Err("评论未被服务端接收（comment=null）".into());
    }
    if matches!(kind, WriteKind::VideoLike { .. }) && v.get("is_digg").is_none() {
        return Err("点赞响应缺少 is_digg 字段（官方模块判 statusCode=-1）".into());
    }
    Ok(v)
}

/// 渲染计数：以服务端确认的基线状态 `baseline_on` 与基线计数 `base_count` 为基准，
/// 仅在当前展示意图 `current_on` 与基线不同时加减 1（修复「已赞作品 digg_count 已含自己的赞又 +1 / 取消赞不减」）。
pub fn display_count_with_intent(base_count: u64, baseline_on: bool, current_on: bool) -> u64 {
    if baseline_on == current_on {
        base_count
    } else if current_on {
        base_count.saturating_add(1)
    } else {
        base_count.saturating_sub(1)
    }
}

/// 状态迁移时同步计数：只有状态真的改变才增减，保证乐观点击后的成功回执绝不二次加数。
pub fn apply_comment_like_state(liked: &mut bool, digg: &mut u64, now_on: bool) {
    if *liked == now_on {
        return;
    }
    *digg = if now_on { digg.saturating_add(1) } else { digg.saturating_sub(1) };
    *liked = now_on;
}

/// 写队列 + 乐观状态基线（纯内存，可在 UI 线程每帧非阻塞推进）。
#[derive(Default)]
pub struct Scheduler {
    queue: Vec<QueuedWrite>,
    seq_next: u64,
    desired: HashMap<WriteKey, bool>,
    confirmed: HashMap<WriteKey, bool>,
}

impl Scheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn pending_count(&self) -> usize {
        self.queue.len()
    }

    pub fn has_queued_key(&self, key: &WriteKey) -> bool {
        self.queue.iter().any(|q| q.kind.key().as_ref() == Some(key))
    }

    /// 入队写请求；对同一 toggle 目标若已有尚未发出的请求，就地替换为最新意图（保留原队列槽位 seq）。
    /// 返回被替换掉的旧 job id（供调用方清理旧 job 的 UI 上下文）。
    pub fn push(&mut self, id: u64, kind: WriteKind) -> Option<u64> {
        let key = kind.key();
        if let Some(k) = &key {
            if let Some(on) = kind.target_on() {
                self.desired.insert(k.clone(), on);
            }
        }
        if let Some(k) = &key {
            if let Some(pos) = self.queue.iter().position(|q| q.kind.key().as_ref() == Some(k)) {
                let old_id = self.queue[pos].id;
                let seq = self.queue[pos].seq;
                self.queue[pos] = QueuedWrite { id, seq, kind };
                return Some(old_id);
            }
        }
        let seq = self.seq_next;
        self.seq_next = self.seq_next.wrapping_add(1);
        self.queue.push(QueuedWrite { id, seq, kind });
        None
    }

    /// 按（优先级, 入队序号）取下一个待执行 job。
    pub fn pop_next(&mut self) -> Option<QueuedWrite> {
        let idx = self
            .queue
            .iter()
            .enumerate()
            .min_by_key(|(_, q)| (q.kind.priority(), q.seq))
            .map(|(i, _)| i)?;
        Some(self.queue.remove(idx))
    }

    /// 当前 UI 最新意图是否仍等于 `job_on`（false 表示已被用户后续点击取代，禁止覆盖 UI/回滚）。
    pub fn is_desired(&self, key: &WriteKey, job_on: bool) -> bool {
        self.desired.get(key).map(|d| *d == job_on).unwrap_or(false)
    }

    /// 首次见到某 key 时记录服务端/初始确认状态（不覆盖已有 confirmed）。
    pub fn init_confirmed(&mut self, key: WriteKey, on: bool) {
        self.confirmed.entry(key).or_insert(on);
    }

    pub fn confirm(&mut self, key: &WriteKey, on: bool) {
        self.confirmed.insert(key.clone(), on);
    }

    pub fn confirmed(&self, key: &WriteKey) -> Option<bool> {
        self.confirmed.get(key).copied()
    }

    /// 按 job id 移除仍在排队的请求（例如排队超时清理）；返回是否确实移除了排队项。
    pub fn remove_by_id(&mut self, id: u64) -> bool {
        if let Some(pos) = self.queue.iter().position(|q| q.id == id) {
            let removed = self.queue.remove(pos);
            if let Some(k) = removed.kind.key() {
                if !self.has_queued_key(&k) {
                    self.desired.remove(&k);
                }
            }
            true
        } else {
            false
        }
    }

    /// 当某个 key 已没有任何排队请求（且调用方已结算当前在飞请求）时清理 `desired`，
    /// 让后续服务端 feed 刷新能重新同步真实点赞/收藏状态；若还有更新意图在排队则保留。
    pub fn prune_desired(&mut self, key: &WriteKey) {
        if !self.has_queued_key(key) {
            self.desired.remove(key);
        }
    }

    pub fn desired(&self, key: &WriteKey) -> Option<bool> {
        self.desired.get(key).copied()
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.desired.clear();
        self.confirmed.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_pending_toggles_to_latest_intent() {
        let mut s = Scheduler::new();
        let id1 = 1;
        s.push(id1, WriteKind::VideoLike { aweme_id: "a".into(), on: true });
        s.push(2, WriteKind::VideoLike { aweme_id: "b".into(), on: true });
        let replaced = s.push(3, WriteKind::VideoLike { aweme_id: "a".into(), on: false });
        assert_eq!(replaced, Some(1), "应返回被替换的旧 id");
        assert_eq!(s.pending_count(), 2, "同一视频连点不应产生冗余请求");
        // a 保留原槽位（在 b 前面），内容已是取消赞。
        let first = s.pop_next().unwrap();
        assert_eq!(first.id, 3);
        assert_eq!(first.kind.target_on(), Some(false));
        assert!(s.is_desired(&WriteKey::VideoLike("a".into()), false));
        assert!(!s.is_desired(&WriteKey::VideoLike("a".into()), true), "旧的 on=true 必须被判为过期");
        let second = s.pop_next().unwrap();
        assert_eq!(second.id, 2);
        assert!(s.pop_next().is_none());
    }

    #[test]
    fn priority_orders_user_toggles_before_background_but_preserves_mutual_exclusion_order() {
        let mut s = Scheduler::new();
        // 先发评论（低优先级），再发评论取消赞 + 点踩（同优先级按 seq 严格先后），最后点视频赞（最高优先级）。
        s.push(10, WriteKind::CommentPublish { aweme_id: "v".into(), text: "hi".into(), reply_id: "".into(), reply_to_reply_id: "".into(), text_extra: "[]".into() });
        s.push(11, WriteKind::CommentLike { aweme_id: "v".into(), cid: "c1".into(), level: 1, on: false });
        s.push(12, WriteKind::CommentDislike { aweme_id: "v".into(), cid: "c1".into(), level: 1, on: true });
        s.push(13, WriteKind::VideoLike { aweme_id: "v".into(), on: true });
        let order: Vec<u64> = std::iter::from_fn(|| s.pop_next().map(|q| q.id)).collect();
        assert_eq!(order, vec![13, 11, 12, 10]);
    }

    #[test]
    fn confirmed_baseline_survives_superseded_inflight_job() {
        let mut s = Scheduler::new();
        let k = WriteKey::VideoLike("v".into());
        s.init_confirmed(k.clone(), false); // 初始未赞
        s.push(1, WriteKind::VideoLike { aweme_id: "v".into(), on: true });
        let inflight = s.pop_next().unwrap(); // on=true 已在飞
        s.push(2, WriteKind::VideoLike { aweme_id: "v".into(), on: false }); // 用户又点了取消赞
        assert!(!s.is_desired(&k, inflight.kind.target_on().unwrap()), "在飞请求完成后不得覆盖用户新的取消赞");
        assert_eq!(s.confirmed(&k), Some(false), "失败时回滚基线仍是服务端确认的未赞");
    }

    #[test]
    fn digg_request_matches_official_form_body_and_clean_url() {
        let r = build_request(&WriteKind::VideoLike { aweme_id: "7412345678901234567".into(), on: true });
        assert!(r.url.starts_with("https://www.douyin.com/aweme/v1/web/commit/item/digg/?"));
        assert!(r.url.contains("aid=6383"));
        assert!(!r.url.contains("msToken="), "页面 URL 不手塞 msToken，交由页面 SDK 统一注入");
        assert!(!r.url.contains("a_bogus="), "页面 URL 不手塞 a_bogus");
        assert!(!r.url.contains("uifid="), "避免原生签名链路的重复 uifid 问题");
        assert_eq!(r.body, "aweme_id=7412345678901234567&item_type=0&type=1");
        assert_eq!(r.content_type, FORM_CT);
        assert_eq!(r.tries, 3);
        assert!(r.retry_biz);
    }

    #[test]
    fn comment_digg_and_dislike_put_params_in_query_with_empty_body() {
        let r = build_request(&WriteKind::CommentLike { aweme_id: "v1".into(), cid: "c9".into(), level: 1, on: true });
        assert!(r.url.starts_with("https://www.douyin.com/aweme/v1/web/comment/digg?"));
        assert!(r.url.contains("cid=c9"));
        assert!(r.url.contains("aweme_id=v1"));
        assert!(r.url.contains("digg_type=1"));
        assert!(r.url.contains("app_name=aweme"));
        assert!(r.url.contains("level=1"));
        assert!(r.body.is_empty(), "官方 comment/digg body 为空");
        let cancel = build_request(&WriteKind::CommentLike { aweme_id: "v1".into(), cid: "c9".into(), level: 1, on: false });
        assert!(cancel.url.contains("digg_type=2"), "取消评论赞必须是 digg_type=2");

        let off = build_request(&WriteKind::CommentDislike { aweme_id: "v1".into(), cid: "c9".into(), level: 3, on: false });
        assert!(off.url.contains("digg_type=4"));
        assert!(off.url.contains("level=3"));
        assert!(off.body.is_empty());
    }

    #[test]
    fn comment_publish_encodes_reply_to_reply_id_only_when_specific() {
        let direct = build_request(&WriteKind::CommentPublish { aweme_id: "1".into(), text: "hi".into(), reply_id: "root9".into(), reply_to_reply_id: "root9".into(), text_extra: "[]".into() });
        assert!(direct.body.contains("reply_id=root9"));
        assert!(!direct.body.contains("reply_to_reply_id="));
        let sub = build_request(&WriteKind::CommentPublish { aweme_id: "1".into(), text: "hi".into(), reply_id: "root9".into(), reply_to_reply_id: "sub88".into(), text_extra: "[]".into() });
        assert!(sub.body.contains("reply_id=root9") && sub.body.contains("reply_to_reply_id=sub88"), "body={}", sub.body);
        assert_eq!(sub.retry_biz, false, "发评论不做业务盲重试");
    }

    #[test]
    fn watchlater_body_is_valid_json_without_trailing_colon() {
        let r = build_request(&WriteKind::WatchLater { aweme_id: "12345".into() });
        assert_eq!(r.content_type, "application/json");
        assert!(!r.body.ends_with(':'));
        let v: Value = serde_json::from_str(&r.body).expect("must be valid JSON");
        assert_eq!(v["action_type"], 1);
        assert_eq!(v["item_to_playinfo"]["12345"]["loop_status"], 0);
    }

    #[test]
    fn parse_response_checks_status_code_and_is_digg() {
        let k = WriteKind::VideoLike { aweme_id: "1".into(), on: true };
        assert!(parse_write_response(&k, r#"{"status_code":0,"is_digg":true}"#).is_ok());
        assert!(parse_write_response(&k, r#"{"status_code":0}"#).is_err(), "缺 is_digg 字段与官方一致判异常（statusCode=-1），走重试而非硬报错");
        assert!(parse_write_response(&k, r#"{"status_code":0,"is_digg":false}"#).is_ok(), "is_digg=false 时官方与参考实现都不判失败，以 status_code=0 为准");
        assert!(parse_write_response(&k, r#"{"status_code":"0","is_digg":"0"}"#).is_ok(), "字符串数字 status_code 兼容");
        assert!(parse_write_response(&k, r#"{"is_digg":true}"#).is_err(), "缺失 status_code 不能默认当 0 成功");
        assert!(parse_write_response(&k, "<html>verify</html>").is_err(), "非 JSON 判失败并可重试");
        let expired = parse_write_response(&k, r#"{"status_code":8,"status_msg":"用户未登录"}"#).unwrap_err();
        assert!(expired.contains("用户未登录") && expired.contains("status_code=8"));
        let risk = parse_write_response(&k, r#"{"status_code":4,"status_msg":"verify"}"#).unwrap_err();
        assert!(!risk.contains("用户未登录") && risk.contains("status_code=4"), "status_code=4 不能误判为未登录触发登出");
        let ck = WriteKind::VideoCollect { aweme_id: "1".into(), aweme_type: 0, on: true };
        assert!(parse_write_response(&ck, r#"{"status_code":0}"#).is_ok(), "收藏无 is_collect 字段，status_code=0 即成功");
        assert!(parse_write_response(&ck, r#"{"status_code":2154,"status_msg":"collect fail"}"#).is_err());
        let pub_err = parse_write_response(
            &WriteKind::CommentPublish { aweme_id: "1".into(), text: "x".into(), reply_id: "".into(), reply_to_reply_id: "".into(), text_extra: "[]".into() },
            r#"{"status_code":0,"comment":null}"#,
        );
        assert!(pub_err.is_err());
    }

    #[test]
    fn display_count_uses_server_baseline_without_double_plus_one() {
        // 服务端已赞作品：digg_count=100 已包含自己的赞，显示就是 100（不是 101）；取消赞显示 99；取消确认后基线变 99。
        assert_eq!(display_count_with_intent(100, true, true), 100);
        assert_eq!(display_count_with_intent(100, true, false), 99);
        assert_eq!(display_count_with_intent(99, false, false), 99);
        // 未赞作品：点像乐观 +1 变 101，服务端确认后基线 101 仍显示 101，再取消乐观显示 100。
        assert_eq!(display_count_with_intent(100, false, true), 101);
        assert_eq!(display_count_with_intent(101, true, true), 101);
        assert_eq!(display_count_with_intent(101, true, false), 100);
        assert_eq!(display_count_with_intent(0, true, false), 0, "极端计数不一致也不能下溢");
    }

    #[test]
    fn comment_like_count_changes_only_once_across_optimistic_confirm_and_rollback() {
        let mut liked = false;
        let mut digg = 5u64;
        // 点击乐观赞：+1 变 6；成功回执按当前 liked 调用 -> 不变。
        apply_comment_like_state(&mut liked, &mut digg, true);
        assert_eq!((liked, digg), (true, 6));
        apply_comment_like_state(&mut liked, &mut digg, true);
        assert_eq!((liked, digg), (true, 6), "成功回执绝不能重复加一");
        // 连续快速点两次（赞->取消赞->失败回滚到基线 false 等场景）
        apply_comment_like_state(&mut liked, &mut digg, false);
        assert_eq!((liked, digg), (false, 5));
        // 回滚到 confirmed=true 只把 false->true 的差值补回一次
        apply_comment_like_state(&mut liked, &mut digg, true);
        assert_eq!((liked, digg), (true, 6));
        // 过期失败结果（用户已再次点到 true，当前已是 true）不会把状态改成 !on 或乱减 digg
        apply_comment_like_state(&mut liked, &mut digg, true);
        assert_eq!((liked, digg), (true, 6));
    }

    #[test]
    fn scheduler_remove_and_prune_keep_newer_intent() {
        let mut s = Scheduler::new();
        let k = WriteKey::VideoLike("v1".into());
        s.push(1, WriteKind::VideoLike { aweme_id: "v1".into(), on: true });
        s.push(2, WriteKind::VideoLike { aweme_id: "v1".into(), on: false });
        assert_eq!(s.pending_count(), 1);
        assert!(s.remove_by_id(2), "移除合并后的新 job id");
        assert!(!s.is_desired(&k, true), "remove_by_id 同步清理该 key 的 desired");
        s.push(3, WriteKind::VideoLike { aweme_id: "v1".into(), on: true });
        s.prune_desired(&k);
        assert_eq!(s.desired(&k), Some(true), "队列里还有更新意图时 prune_desired 不得清掉 desired");
        assert_eq!(s.pop_next().map(|q| q.id), Some(3));
        s.prune_desired(&k);
        assert_eq!(s.desired(&k), None);
    }

    #[test]
    fn write_requests_use_same_origin_official_endpoints() {
        for kind in [
            WriteKind::VideoLike { aweme_id: "1".into(), on: true },
            WriteKind::VideoCollect { aweme_id: "1".into(), aweme_type: 0, on: true },
            WriteKind::CommentLike { aweme_id: "1".into(), cid: "2".into(), level: 1, on: false },
            WriteKind::CommentDislike { aweme_id: "1".into(), cid: "2".into(), level: 1, on: true },
            WriteKind::VideoDislike { aweme_id: "1".into() },
            WriteKind::CommentPublish { aweme_id: "1".into(), text: "hi".into(), reply_id: "".into(), reply_to_reply_id: "".into(), text_extra: "[]".into() },
            WriteKind::Danmaku { aweme_id: "1".into(), uid: "3".into(), offset_ms: 500, text: "hi".into() },
            WriteKind::WatchLater { aweme_id: "1".into() },
        ] {
            let r = build_request(&kind);
            assert!(r.url.starts_with("https://www.douyin.com/aweme/v1/web/"), "{} url={}", kind.label(), r.url);
            assert!(!r.url.contains("msToken=") && !r.url.contains("a_bogus="), "页面签名由安全 SDK 注入");
        }
    }
}
