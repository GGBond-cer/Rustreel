//! 输入框统一编辑状态机。
//!
//! 搜索 / 评论 / 私信 / 弹幕 / 我的 / 关注 / 直播间输入框共用这一套选区 + caret + 拖选状态：
//! - 字符下标统一按 Unicode 标量（`char`）计数，避免 CJK / emoji / 代理对错位；
//! - 选区用 `anchor` 表示起点，与 `caret` 构成 `[min, max)`；`anchor == None` 即无选区；
//! - 所有文本变更（输入、退格、Delete、粘贴、剪切）都先处理选区再落到 caret 处。

pub const VK_BACKSPACE: u32 = 0x08;
pub const VK_HOME: u32 = 0x24;
pub const VK_LEFT: u32 = 0x25;
pub const VK_RIGHT: u32 = 0x27;
pub const VK_END: u32 = 0x23;
pub const VK_DELETE: u32 = 0x2E;

#[derive(Clone, Debug, Default)]
pub struct EditState {
    /// 选区锚点（字符下标）。None 表示无选区或选区已折叠。
    pub anchor: Option<usize>,
    /// 插入符位置（字符下标，0..=文本字符数）。
    pub caret: usize,
    /// 鼠标左键拖选进行中（按下即置位，松开结束；单击未拖动时 caret == 按下位置）。
    pub dragging: bool,
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices().nth(char_idx).map(|(i, _)| i).unwrap_or(s.len())
}

impl EditState {
    /// 焦点切到新输入框时重置：caret 落到末尾、清除选区与拖拽态。
    pub fn reset(&mut self, len_chars: usize) {
        self.anchor = None;
        self.caret = len_chars;
        self.dragging = false;
    }

    /// 把 caret / anchor 夹回当前文本长度；选区退化时折叠为无选区。
    pub fn normalize(&mut self, len_chars: usize) {
        if self.caret > len_chars {
            self.caret = len_chars;
        }
        if let Some(a) = self.anchor {
            let a = a.min(len_chars);
            if a == self.caret {
                self.anchor = None;
            } else {
                self.anchor = Some(a);
            }
        }
    }

    /// 当前选区 `[start, end)`（按文本当前字符数夹取）。无选区返回 None。
    pub fn sel_range(&self, len_chars: usize) -> Option<(usize, usize)> {
        let a = self.anchor?.min(len_chars);
        let c = self.caret.min(len_chars);
        if a == c {
            None
        } else if a < c {
            Some((a, c))
        } else {
            Some((c, a))
        }
    }

    #[inline]
    pub fn has_selection(&self, len_chars: usize) -> bool {
        self.sel_range(len_chars).is_some()
    }

    /// 全选（Ctrl+A）。空文本时保持无选区。
    pub fn select_all(&mut self, len_chars: usize) {
        self.dragging = false;
        if len_chars == 0 {
            self.anchor = None;
            self.caret = 0;
        } else {
            self.anchor = Some(0);
            self.caret = len_chars;
        }
    }

    /// 单击/右键定位：取消选区、定位 caret，并结束拖拽。
    pub fn set_caret(&mut self, pos: usize, len_chars: usize) {
        self.caret = pos.min(len_chars);
        self.anchor = None;
        self.dragging = false;
    }

    /// 左键按下：无 Shift 时作为一次新的拖选起点（先清掉旧选区，拖动后重新形成）。
    /// Shift 点击从原 caret（或现有选区锚点）扩展到点击位置。
    pub fn begin_drag(&mut self, pos: usize, len_chars: usize, extend: bool) {
        let pos = pos.min(len_chars);
        if extend {
            let base = self.anchor.unwrap_or(self.caret.min(len_chars));
            self.anchor = Some(base.min(len_chars));
            self.caret = pos;
            self.normalize(len_chars);
            self.dragging = true;
        } else {
            self.caret = pos;
            self.anchor = None;
            self.dragging = true;
        }
    }

    /// 拖动更新选区：锚点固定在按下位置，caret 跟随鼠标。
    pub fn drag_to(&mut self, pos: usize, len_chars: usize) {
        let pos = pos.min(len_chars);
        if let Some(a) = self.anchor {
            self.caret = pos;
            self.anchor = Some(a.min(len_chars));
        } else {
            // 尚未形成选区：从按下时的 caret 起算锚点。
            let start = self.caret.min(len_chars);
            if pos != start {
                self.anchor = Some(start);
                self.caret = pos;
            }
        }
        self.normalize(len_chars);
    }

    /// 左键松开：结束拖拽态；选区退化时回到无选区。
    pub fn finish_drag(&mut self, len_chars: usize) {
        self.dragging = false;
        self.normalize(len_chars);
    }

    fn remove_range(buf: &mut String, start: usize, end: usize) {
        let bs = byte_idx(buf, start);
        let be = byte_idx(buf, end);
        buf.replace_range(bs..be, "");
    }

    /// 删除当前选区（若有）。返回选区起点；无选区返回 None。
    pub fn delete_selection(&mut self, buf: &mut String) -> Option<usize> {
        let len = char_len(buf);
        let (start, end) = self.sel_range(len)?;
        Self::remove_range(buf, start, end);
        self.caret = start;
        self.anchor = None;
        Some(start)
    }

    /// 在 caret 处插入字符串（有选区时先删除选区），遵守字符数上限；返回文本是否变化。
    pub fn insert_str(&mut self, buf: &mut String, add: &str, max_chars: usize) -> bool {
        if add.is_empty() {
            return false;
        }
        let len = char_len(buf);
        let (start, end) = self.sel_range(len).unwrap_or((self.caret.min(len), self.caret.min(len)));
        let base_len = len - (end - start);
        let avail = max_chars.saturating_sub(base_len);
        if avail == 0 {
            return false;
        }
        let take: String = add.chars().take(avail).collect();
        if take.is_empty() {
            return false;
        }
        let bs = byte_idx(buf, start);
        let be = byte_idx(buf, end);
        buf.replace_range(bs..be, &take);
        self.caret = start + take.chars().count();
        self.anchor = None;
        true
    }

    /// 在 caret 处插入单个字符（有选区时替换选区）。
    pub fn insert_char(&mut self, buf: &mut String, c: char, max_chars: usize) -> bool {
        let mut tmp = [0u8; 4];
        let s: &str = c.encode_utf8(&mut tmp);
        self.insert_str(buf, s, max_chars)
    }

    /// 退格：有选区先删选区（本次只删选区），否则删 caret 前一个字符。
    pub fn backspace(&mut self, buf: &mut String) -> bool {
        let len = char_len(buf);
        if self.delete_selection(buf).is_some() {
            return true;
        }
        let c = self.caret.min(len);
        if c == 0 {
            self.caret = 0;
            return false;
        }
        Self::remove_range(buf, c - 1, c);
        self.caret = c - 1;
        true
    }

    /// Delete：有选区先删选区，否则删 caret 后一个字符。
    pub fn delete_forward(&mut self, buf: &mut String) -> bool {
        let len = char_len(buf);
        if self.delete_selection(buf).is_some() {
            return true;
        }
        let c = self.caret.min(len);
        if c >= len {
            self.caret = len;
            return false;
        }
        Self::remove_range(buf, c, c + 1);
        self.caret = c;
        true
    }

    /// 复制当前选区文本；无选区返回 None。
    pub fn copy_text(&self, buf: &str) -> Option<String> {
        let len = char_len(buf);
        let (s, e) = self.sel_range(len)?;
        Some(buf.chars().skip(s).take(e - s).collect())
    }

    /// 剪切当前选区：返回选区文本并删除；无选区返回 None。
    pub fn cut(&mut self, buf: &mut String) -> Option<String> {
        let text = self.copy_text(buf)?;
        let len = char_len(buf);
        if let Some((s, e)) = self.sel_range(len) {
            Self::remove_range(buf, s, e);
            self.caret = s;
            self.anchor = None;
        }
        Some(text)
    }

    fn move_horizontal(&mut self, len: usize, dir: i32, shift: bool) {
        if !shift {
            if let Some((s, e)) = self.sel_range(len) {
                self.caret = if dir < 0 { s } else { e };
                self.anchor = None;
                return;
            }
        }
        let old = self.caret.min(len);
        if shift && self.anchor.is_none() {
            self.anchor = Some(old);
        }
        let next = if dir < 0 { old.saturating_sub(1) } else { (old + 1).min(len) };
        self.caret = next;
        self.normalize(len);
    }

    pub fn move_left(&mut self, len: usize, shift: bool) {
        self.move_horizontal(len, -1, shift);
    }

    pub fn move_right(&mut self, len: usize, shift: bool) {
        self.move_horizontal(len, 1, shift);
    }

    pub fn move_home(&mut self, len: usize, shift: bool) {
        if !shift {
            self.caret = 0;
            self.anchor = None;
            return;
        }
        let old = self.caret.min(len);
        if self.anchor.is_none() {
            self.anchor = Some(old);
        }
        self.caret = 0;
        self.normalize(len);
    }

    pub fn move_end(&mut self, len: usize, shift: bool) {
        if !shift {
            self.caret = len;
            self.anchor = None;
            return;
        }
        let old = self.caret.min(len);
        if self.anchor.is_none() {
            self.anchor = Some(old);
        }
        self.caret = len;
        self.normalize(len);
    }
}

/// 是否属于编辑类按键（长按自动重复需要进入编辑队列）。
pub fn is_edit_key(vk: u32) -> bool {
    matches!(vk, VK_BACKSPACE | VK_DELETE | VK_LEFT | VK_RIGHT | VK_HOME | VK_END)
}

/// 处理编辑类按键（退格 / Delete / 方向 / Home / End），自动重复次数 `repeat_count` 逐次执行。
/// 返回 None 表示不是编辑类按键；Some(true) 表示文本变化；Some(false) 表示仅 caret/选区变化或已到边界。
pub fn handle_edit_key(edit: &mut EditState, buf: &mut String, vk: u32, shift: bool, repeat_count: u16) -> Option<bool> {
    let n = (repeat_count.max(1) as usize).min(256);
    match vk {
        VK_BACKSPACE => {
            let mut changed = false;
            for _ in 0..n {
                if edit.backspace(buf) {
                    changed = true;
                } else {
                    break;
                }
            }
            Some(changed)
        }
        VK_DELETE => {
            let mut changed = false;
            for _ in 0..n {
                if edit.delete_forward(buf) {
                    changed = true;
                } else {
                    break;
                }
            }
            Some(changed)
        }
        VK_LEFT | VK_RIGHT | VK_HOME | VK_END => {
            let len = char_len(buf);
            for _ in 0..n {
                match vk {
                    VK_LEFT => edit.move_left(len, shift),
                    VK_RIGHT => edit.move_right(len, shift),
                    VK_HOME => edit.move_home(len, shift),
                    _ => edit.move_end(len, shift),
                }
            }
            Some(false)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit_with(text: &str, caret: usize) -> (EditState, String) {
        let mut e = EditState::default();
        e.reset(text.chars().count());
        e.set_caret(caret, text.chars().count());
        (e, text.to_string())
    }

    #[test]
    fn insert_at_caret_and_limits() {
        let (mut e, mut buf) = edit_with("ab", 1);
        assert!(e.insert_char(&mut buf, '中', 10));
        assert_eq!(buf, "a中b");
        assert_eq!(e.caret, 2);
        assert!(e.insert_str(&mut buf, "xy", 5));
        assert_eq!(buf, "a中xyb");
        assert_eq!(e.caret, 4);
        // 已达上限后再插入无效
        assert!(!e.insert_str(&mut buf, "zzz", 5));
        assert_eq!(buf, "a中xyb");
        // 超限的粘贴只取可容纳的前几个字符
        let (mut e2, mut b2) = edit_with("ab", 1);
        assert!(e2.insert_str(&mut b2, "wxyz", 4));
        assert_eq!(b2, "awxb");
        assert_eq!(e2.caret, 3);
    }

    #[test]
    fn backspace_and_delete_forward_repeat() {
        let (mut e, mut buf) = edit_with("abcdef", 3);
        // caret=3 时连续退格 2 次：删掉 c、b
        assert_eq!(handle_edit_key(&mut e, &mut buf, VK_BACKSPACE, false, 2), Some(true));
        assert_eq!(buf, "adef");
        assert_eq!(e.caret, 1);
        // 从 caret=1 连续 Delete 2 次：删掉 d、e
        assert_eq!(handle_edit_key(&mut e, &mut buf, VK_DELETE, false, 2), Some(true));
        assert_eq!(buf, "af");
        // 再连续 Delete：只剩 f 一个字符，删掉一次后到尾部停止
        assert_eq!(handle_edit_key(&mut e, &mut buf, VK_DELETE, false, 3), Some(true));
        assert_eq!(buf, "a");
        assert_eq!(handle_edit_key(&mut e, &mut buf, VK_DELETE, false, 3), Some(false));
        // 混合 CJK / 英文 / emoji：每次只删一个字符
        let (mut e, mut buf) = edit_with("中a文", 3);
        assert!(e.backspace(&mut buf));
        assert_eq!(buf, "中a");
        let (mut e, mut buf) = edit_with("A😀中", 1);
        assert!(e.delete_forward(&mut buf));
        assert_eq!(buf, "A中");
        assert_eq!(e.caret, 1);
    }

    #[test]
    fn selection_survives_and_replaces_on_input() {
        let (mut e, mut buf) = edit_with("你好world世界", 0);
        e.begin_drag(2, 11, false);
        e.drag_to(7, 11);
        assert_eq!(e.sel_range(11), Some((2, 7)));
        assert_eq!(e.copy_text(&buf).as_deref(), Some("world"));
        assert_eq!(e.caret, 7);
        // 拖回中点：选区仍在，但方向反了也要正确夹取
        e.drag_to(4, 11);
        assert_eq!(e.sel_range(11), Some((2, 4)));
        e.drag_to(7, 11);
        // 输入替换选区
        assert!(e.insert_char(&mut buf, '你', 50));
        assert_eq!(buf, "你好你世界");
        assert_eq!(e.caret, 3);
        assert_eq!(e.sel_range(11), None);
    }

    #[test]
    fn backspace_with_selection_deletes_selection_only_then_chars() {
        let (mut e, mut buf) = edit_with("abcdef", 0);
        e.select_all(6);
        assert_eq!(handle_edit_key(&mut e, &mut buf, VK_BACKSPACE, false, 1), Some(true));
        assert_eq!(buf, "");
        assert_eq!(e.caret, 0);
        let (mut e, mut buf) = edit_with("abcdef", 2);
        e.begin_drag(2, 6, false);
        e.drag_to(4, 6);
        // 长按退格：第一次删选区 cd，随后两次继续删前面的 b、a
        assert_eq!(handle_edit_key(&mut e, &mut buf, VK_BACKSPACE, false, 3), Some(true));
        assert_eq!(buf, "ef");
        assert_eq!(e.caret, 0);
    }

    #[test]
    fn cut_copy_paste_behaviour() {
        let (mut e, mut buf) = edit_with("抖音abc测试", 8);
        assert_eq!(e.copy_text(&buf), None);
        assert_eq!(e.cut(&mut buf), None);
        e.select_all(8);
        assert_eq!(e.cut(&mut buf).as_deref(), Some("抖音abc测试"));
        assert_eq!(buf, "");
        assert_eq!(e.copy_text(&buf), None);
        assert!(e.insert_str(&mut buf, "粘贴", 10));
        assert_eq!(buf, "粘贴");
        // 粘贴到中间并截断到上限
        let (mut e, mut buf) = edit_with("ab", 1);
        assert!(e.insert_str(&mut buf, "1234", 5));
        assert_eq!(buf, "a123b");
        assert_eq!(e.caret, 4);
    }

    #[test]
    fn move_keys_and_shift_extend() {
        let (mut e, mut buf) = edit_with("中文AB", 4);
        assert_eq!(handle_edit_key(&mut e, &mut buf, VK_LEFT, false, 2), Some(false));
        assert_eq!(e.caret, 2);
        assert_eq!(handle_edit_key(&mut e, &mut buf, VK_LEFT, true, 1), Some(false));
        assert_eq!(e.sel_range(4), Some((1, 2)));
        assert_eq!(handle_edit_key(&mut e, &mut buf, VK_END, false, 1), Some(false));
        assert_eq!(e.caret, 4);
        assert_eq!(e.sel_range(4), None);
        assert_eq!(handle_edit_key(&mut e, &mut buf, VK_HOME, false, 1), Some(false));
        assert_eq!(e.caret, 0);
    }

    #[test]
    fn drag_from_press_caret_and_finish() {
        let (mut e, mut buf) = edit_with("hello", 5);
        e.begin_drag(1, 5, false);
        assert_eq!(e.sel_range(5), None);
        e.drag_to(4, 5);
        assert_eq!(e.sel_range(5), Some((1, 4)));
        e.drag_to(1, 5);
        assert_eq!(e.sel_range(5), None);
        e.finish_drag(5);
        assert!(!e.dragging);
        // 单击（不拖动）后锚点保持无选区
        e.begin_drag(3, 5, false);
        e.finish_drag(5);
        assert_eq!(e.caret, 3);
        assert_eq!(e.sel_range(5), None);
        let _ = &mut buf;
    }
}