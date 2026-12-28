//! Helix 键位的移动：求出每个选区新的光标，普通模式下选中经过的词，选择模式下延伸选区。

use winc_core::{Lines, Selection, movement as grapheme};

use super::{InLine, InWindow, Word, cursor, line_start, put};
use crate::command::{Mode, Motion};
use crate::host::Host;
use crate::motion::{self, Env, MAX_STEPS, Want, WantUpdate};
use crate::parser::Movement;
use crate::text;
use crate::vim::Vim;

/// 是否为换行符的一部分。
fn is_break(c: char) -> bool {
    matches!(c, '\n' | '\r')
}

/// 相邻的字符 `before` 与 `after`（按移动的方向排列）之间是否为按词移动的目标。
fn reached(word: Word, big: bool, before: char, after: char) -> bool {
    // 换行符自成一类。
    let class = |c: char| (!is_break(c)).then(|| text::class(Some(c), big));
    if class(before) == class(after) {
        return false;
    }
    let blank = |c: char| class(c).is_none_or(|class| class == 0);
    match word {
        Word::NextStart => is_break(after) || !blank(after),
        Word::NextEnd | Word::PreviousStart => is_break(after) || !blank(before),
    }
}

/// 从 `origin` 起移动一个词，返回经过的选区。
fn next_word(text: &impl Lines, word: Word, big: bool, origin: Selection) -> Selection {
    let forward = word != Word::PreviousStart;
    let before = |pos: usize| pos.checked_sub(1).and_then(|pos| text.char_at(pos));
    let ahead = |pos: usize| {
        if forward {
            text.char_at(pos)
        } else {
            before(pos)
        }
    };
    let advance = |pos: usize| if forward { pos + 1 } else { pos - 1 };
    let Selection {
        mut anchor,
        mut head,
    } = origin;
    let mut last = if forward {
        before(head)
    } else {
        text.char_at(head)
    };
    while let Some(c) = ahead(head).filter(|c| is_break(*c)) {
        last = Some(c);
        head = advance(head);
    }
    if last.is_some_and(is_break) {
        anchor = head;
    }
    let start = head;
    while let Some(c) = ahead(head) {
        if last.is_none_or(|last| reached(word, big, last, c)) {
            if head != start {
                break;
            }
            anchor = head;
        }
        last = Some(c);
        head = advance(head);
    }
    Selection::new(anchor, head)
}

/// 从选区 `s` 起移动 `count` 个词。
fn words(text: &impl Lines, s: Selection, word: Word, big: bool, count: usize) -> Selection {
    let forward = word != Word::PreviousStart;
    if s.head == if forward { text.end_pos() } else { 0 } {
        return s;
    }
    let at = cursor(text, s);
    let next = grapheme::next_grapheme(text, at);
    let mut s = if forward {
        Selection::new(at, next)
    } else {
        Selection::new(next, at)
    };
    for _ in 0..count {
        let moved = next_word(text, word, big, s);
        if moved == s {
            break;
        }
        s = moved;
    }
    s
}

/// 返回从 `from` 起（`forward` 为真）或在它之前的第 `count` 个字符 `c` 的位置，跨行查找。
///
/// 只检查 [`MAX_STEPS`] 行。
fn nth_char(text: &impl Lines, c: char, from: usize, forward: bool, count: usize) -> Option<usize> {
    let mut left = count.max(1);
    let mut line = text.line_of(from);
    for _ in 0..MAX_STEPS {
        let start = text.line_start(line);
        let content = text.line_content(line);
        // 行尾的换行符算作行的最后一个字符。
        let ends = (line + 1 < text.line_count()).then_some('\n');
        let found = (content.slice().chars().chain(ends).enumerate())
            .filter(|(_, found)| *found == c)
            .map(|(col, _)| start + col);
        if forward {
            for pos in found.filter(|pos| *pos >= from) {
                left -= 1;
                if left == 0 {
                    return Some(pos);
                }
            }
            line += 1;
            if line >= text.line_count() {
                return None;
            }
        } else {
            let found: Vec<usize> = found.take_while(|pos| *pos < from).collect();
            if let Some(index) = found.len().checked_sub(left) {
                return Some(found[index]);
            }
            left -= found.len();
            line = line.checked_sub(1)?;
        }
    }
    None
}

/// 返回字符查找的目标：`at` 是光标的位置。
fn find_target(
    text: &impl Lines,
    at: usize,
    till: bool,
    forward: bool,
    c: char,
    count: usize,
) -> Option<usize> {
    if forward {
        let from = grapheme::next_grapheme(text, at);
        // 已停在目标之前时找下一个。
        let count = count.saturating_add(usize::from(till && text.char_at(from) == Some(c)));
        let pos = nth_char(text, c, from, true, count)?;
        Some(if till {
            grapheme::prev_grapheme(text, pos)
        } else {
            pos
        })
    } else {
        let before = grapheme::prev_grapheme(text, at);
        let beside = till && before < at && text.char_at(before) == Some(c);
        let pos = nth_char(
            text,
            c,
            at,
            false,
            count.saturating_add(usize::from(beside)),
        )?;
        Some(if till {
            grapheme::next_grapheme(text, pos)
        } else {
            pos
        })
    }
}

/// 从选区 `s` 起移动 `count` 个段落。`extend` 为真时保留起点。
fn paragraphs(
    text: &impl Lines,
    s: Selection,
    forward: bool,
    count: usize,
    extend: bool,
) -> Selection {
    let lines = text.line_count();
    let empty = |line: usize| line < lines && text.line_len(line) == 0;
    let at = cursor(text, s);
    let mut line = text.line_of(at);
    let (head, anchor) = if forward {
        let leaves = empty(line)
            && !empty(line + 1)
            && grapheme::next_grapheme(text, at) == line_start(text, line + 1);
        line += usize::from(leaves);
        for _ in 0..count {
            let before = line;
            while line < lines && !empty(line) {
                line += 1;
            }
            while empty(line) {
                line += 1;
            }
            if line == before {
                break;
            }
        }
        (line_start(text, line), if leaves { s.head } else { at })
    } else {
        let enters = line > 0 && empty(line - 1) && !empty(line);
        let first = text.line_start(line) == at;
        line += usize::from(enters && !first);
        for _ in 0..count {
            let before = line;
            while line > 0 && empty(line - 1) {
                line -= 1;
            }
            while line > 0 && !empty(line - 1) {
                line -= 1;
            }
            if line == before {
                break;
            }
        }
        let anchor = if enters && first { at } else { s.head };
        (line_start(text, line), anchor)
    };
    if extend {
        Selection::new(put(text, s, head, true).anchor, head)
    } else {
        Selection::new(anchor, head)
    }
}

impl Vim {
    /// 是否在选择模式下：移动时延伸选区。
    pub(super) fn extends(&self) -> bool {
        self.mode == Mode::Visual
    }

    /// 把每个选区的光标移到 `target` 给出的位置。返回 `None` 的选区不变，都不变时命令失败。
    fn move_to<H: Host>(
        &mut self,
        host: &mut H,
        mut target: impl FnMut(&H, Selection) -> Option<usize>,
    ) {
        let extend = self.extends();
        let (mut ranges, primary) = self.ranges(host);
        let mut moved = false;
        for range in &mut ranges {
            if let Some(pos) = target(&*host, *range) {
                *range = put(host.text(), *range, pos, extend);
                moved = true;
            }
        }
        self.failed |= !moved;
        self.set_ranges(host, ranges, primary);
    }

    /// 左右移动 `count` 个字符。
    pub(super) fn move_chars(&mut self, host: &mut impl Host, right: bool, count: usize) {
        self.move_to(host, |host, s| {
            let text = host.text();
            let mut pos = cursor(text, s);
            for _ in 0..count {
                let next = if right {
                    grapheme::next_grapheme(text, pos)
                } else {
                    grapheme::prev_grapheme(text, pos)
                };
                if next == pos {
                    break;
                }
                pos = next;
            }
            Some(pos)
        });
    }

    /// 上下移动 `count` 行，保持期望列。`display` 为真时按显示行。
    pub(super) fn move_lines(
        &mut self,
        host: &mut impl Host,
        down: bool,
        display: bool,
        count: usize,
    ) {
        let motion = match (down, display) {
            (true, true) => Motion::DisplayDown,
            (false, true) => Motion::DisplayUp,
            (true, false) => Motion::Down,
            (false, false) => Motion::Up,
        };
        let extend = self.extends();
        let (mut ranges, primary) = self.ranges(host);
        let mut wants = Vec::with_capacity(ranges.len());
        for (index, range) in ranges.iter_mut().enumerate() {
            let text = host.text();
            let from = cursor(text, *range);
            let want = match self.helix.wants.get(index) {
                Some(want) => *want,
                None => Want::Cell(text::want_cell(text, from, host.tab_width())),
            };
            let evaluate = |count: usize| {
                let env = Env {
                    host: &*host,
                    from,
                    want,
                    count: Some(u32::try_from(count).unwrap_or(u32::MAX)),
                    operator: None,
                    visual: true,
                };
                motion::evaluate(&env, Movement { motion, arg: None }, &mut None)
            };
            // 次数超过剩余的行数时移到第一行或最后一行。
            let line = text::line_of(text, from);
            let rest = if down {
                text::last_line(text) - line
            } else {
                line
            };
            let moved = evaluate(count).or_else(|| (rest > 0).then(|| evaluate(rest)).flatten());
            let Some(moved) = moved else {
                wants.push(want);
                continue;
            };
            *range = put(text, *range, moved.pos, extend);
            wants.push(match moved.want {
                WantUpdate::Set(want) => want,
                _ => want,
            });
        }
        let count = ranges.len();
        self.set_ranges(host, ranges, primary);
        if host.selections().len() == count {
            self.helix.wants = wants;
        }
    }

    /// 按词移动。
    pub(super) fn move_words(&mut self, host: &mut impl Host, word: Word, big: bool, count: usize) {
        let extend = self.extends();
        self.each_range(host, |text, s| {
            let moved = words(text, s, word, big, count);
            if extend {
                put(text, s, cursor(text, moved), true)
            } else {
                moved
            }
        });
    }

    /// 查找字符 `c`，普通模式下选中光标到目标之间的文本。
    pub(super) fn find_char(
        &mut self,
        host: &mut impl Host,
        till: bool,
        forward: bool,
        c: char,
        count: usize,
    ) {
        let extend = self.extends();
        let mut found = false;
        self.each_range(host, |text, s| {
            let at = cursor(text, s);
            let Some(pos) = find_target(text, at, till, forward, c, count) else {
                return s;
            };
            found = true;
            let from = if extend { s } else { Selection::point(at) };
            put(text, from, pos, true)
        });
        self.failed |= !found;
    }

    /// 移到行内的位置。`count` 是显示列。
    pub(super) fn move_in_line(&mut self, host: &mut impl Host, place: InLine, count: usize) {
        self.move_to(host, |host, s| {
            let text = host.text();
            let line = text.line_of(cursor(text, s));
            Some(match place {
                InLine::Start => text.line_start(line),
                InLine::End => text::last_char(text, line),
                InLine::NonBlank => text::first_non_blank(text, line),
                InLine::Column => text::pos_at_cell(text, line, count - 1, host.tab_width()),
            })
        });
    }

    /// 移到窗口中的行。
    pub(super) fn move_in_window(
        &mut self,
        host: &mut impl Host,
        place: InWindow,
        count: Option<u32>,
    ) {
        let motion = match place {
            InWindow::Top => Motion::WindowTop,
            InWindow::Middle => Motion::WindowMiddle,
            InWindow::Bottom => Motion::WindowBottom,
        };
        let env = Env {
            host: &*host,
            from: self.caret(host),
            want: self.want,
            count,
            operator: None,
            visual: true,
        };
        match motion::evaluate(&env, Movement { motion, arg: None }, &mut None) {
            Some(moved) => {
                let text = host.text();
                let pos = text.line_start(text.line_of(moved.pos));
                self.goto_pos(host, pos);
            }
            None => self.failed = true,
        }
    }

    /// 记下当前位置之后把各选区的光标移到 `pos`。
    pub(super) fn goto_pos(&mut self, host: &mut impl Host, pos: usize) {
        self.set_context(host, self.caret(host));
        self.move_to(host, |_, _| Some(pos));
    }

    /// 移到第 `line` 行（从 0 起）的行首，超出文本时移到最后一行。
    pub(super) fn goto_line(&mut self, host: &mut impl Host, line: usize) {
        let text = host.text();
        let pos = text.line_start(line.min(text::last_line(text)));
        self.goto_pos(host, pos);
    }

    /// 按段落移动。
    pub(super) fn move_paragraphs(&mut self, host: &mut impl Host, forward: bool, count: usize) {
        let extend = self.extends();
        self.each_range(host, |text, s| paragraphs(text, s, forward, count, extend));
    }

    /// 光标在括号上时移到与之成对的括号。
    pub(super) fn match_pair(&mut self, host: &mut impl Host) {
        self.move_to(host, |host, s| {
            let text = host.text();
            let at = cursor(text, s);
            let bracket = matches!(text.char_at(at)?, '(' | ')' | '[' | ']' | '{' | '}');
            bracket.then(|| motion::pair::matching(text, at)).flatten()
        });
    }
}
