//! Helix 键位的修改命令：对全部选区一次修改，并把选区换算到修改之后的文本上。

use winc_core::{Change, Lines, Selection};

use super::{Case, Entry, cursor, directed, lines_of};
use crate::command::{Action, Mode, Operator};
use crate::host::{Host, Message};
use crate::operator::{self, normalized};
use crate::parser::{Body, Command};
use crate::register::{Content, Kind, Source};
use crate::text;
use crate::vim::{MAX_OUTPUT, Shared, Vim, edit, number, surround};

use super::select::is_linewise;

/// 一处修改：把 `0..1` 的文本换成给出的文字。
type Edit = (usize, usize, String);

/// 插入开始时的状态。
#[derive(Debug, Clone)]
pub(super) struct Held {
    /// 进入插入模式的命令。
    how: How,
    /// 进入之前的选区。离开之后恢复，为空时收为光标。
    ranges: Vec<Selection>,
    /// 各插入点。
    points: Vec<usize>,
    /// 文本的长度。
    end: usize,
}

/// 进入插入模式的命令，供重复插入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::vim) enum How {
    /// 在选区旁或新开的行上插入。
    At(Entry),
    /// 删除选区之后插入。真为写入寄存器。
    Change(Option<char>, bool),
}

/// 修改前后位置的换算。
#[derive(Debug, Default)]
pub(super) struct Mapped {
    /// 各处修改：原来的起点与终点、修改之后的起点与终点。
    edits: Vec<(usize, usize, usize, usize)>,
}

impl Mapped {
    /// 返回位置 `pos` 修改之后的位置。`after` 为真时恰在该处插入的文字算在它之前。
    fn pos(&self, pos: usize, after: bool) -> usize {
        let index = self.edits.partition_point(|edit| edit.0 <= pos);
        let Some(&(from, to, start, end)) = index.checked_sub(1).map(|at| &self.edits[at]) else {
            return pos;
        };
        if pos >= to && (pos > from || after) {
            end + (pos - to)
        } else {
            (start + (pos - from)).min(end)
        }
    }

    /// 换算选区：恰在两端插入的文字不进入选区。
    fn range(&self, s: Selection) -> Selection {
        let from = self.pos(s.from(), true);
        directed(from, self.pos(s.to(), false).max(from), s)
    }
}

/// 把写入寄存器的各段文本合成寄存器的内容。只有一段且以换行结尾时按行。
fn content(texts: &[String]) -> Content {
    if let [only] = texts
        && let Some(lines) = only.strip_suffix('\n')
    {
        return Content {
            kind: Kind::Linewise,
            text: lines.to_owned(),
        };
    }
    Content {
        kind: Kind::Charwise,
        text: texts.join("\n"),
    }
}

/// 把 `text` 重复 `count` 次。超过上限时返回 `None`。
fn repeated(text: &str, count: usize) -> Option<String> {
    (text.len().saturating_mul(count) <= MAX_OUTPUT).then(|| text.repeat(count))
}

impl Vim {
    /// 应用一组按位置排列、互不重叠的修改。宿主不接受时提示并返回 `None`。
    ///
    /// 同一位置的多处插入按先后合成一处。
    fn apply_edits(&mut self, host: &mut impl Host, edits: Vec<Edit>) -> Option<Mapped> {
        let mut merged: Vec<Edit> = Vec::with_capacity(edits.len());
        for edit in edits {
            match merged.last_mut() {
                Some(last) if last.0 == edit.0 && last.0 == last.1 => {
                    last.1 = edit.1;
                    last.2.push_str(&edit.2);
                }
                _ => merged.push(edit),
            }
        }
        let Some(first) = merged.first().map(|edit| edit.0) else {
            return Some(Mapped::default());
        };
        let size: usize = merged.iter().map(|edit| edit.2.len()).sum();
        if size > MAX_OUTPUT || !merged.iter().all(|edit| host.fits(edit.0, edit.1)) {
            self.error(host, Message::TooLarge);
            return None;
        }
        let mut mapped = Mapped::default();
        let (mut removed, mut inserted) = (0, 0);
        for (from, to, new) in &merged {
            let len = new.chars().count();
            let start = from + inserted - removed;
            mapped.edits.push((*from, *to, start, start + len));
            inserted += len;
            removed += to - from;
        }
        let text = host.text();
        let changes = (merged.into_iter().rev())
            .map(|(from, to, inserted)| Change {
                start: from,
                removed: text.substring(from, to),
                inserted,
            })
            .collect();
        let line = text::line_of(text, first);
        let at = self.caret(host);
        self.edit(host, changes, at, line).then_some(mapped)
    }

    /// 应用修改 `edits`，再把选区 `ranges` 换算到修改之后。返回是否已应用。
    pub(super) fn apply_mapped(
        &mut self,
        host: &mut impl Host,
        edits: Vec<Edit>,
        ranges: Vec<Selection>,
        primary: usize,
    ) -> bool {
        let Some(mapped) = self.apply_edits(host, edits) else {
            return false;
        };
        let ranges = ranges.into_iter().map(|s| mapped.range(s)).collect();
        self.set_ranges(host, ranges, primary);
        true
    }

    /// 把各选区的文本换成 `texts`，返回换成的文本的选区。
    pub(super) fn rewrite(
        &mut self,
        host: &mut impl Host,
        ranges: &[Selection],
        texts: Vec<String>,
    ) -> Option<Vec<Selection>> {
        let lens: Vec<usize> = texts.iter().map(|text| text.chars().count()).collect();
        let edits = (ranges.iter().zip(texts))
            .map(|(s, text)| (s.from(), s.to(), text))
            .collect();
        self.apply_edits(host, edits)?;
        let (mut removed, mut inserted) = (0, 0);
        let changed = ranges.iter().zip(lens).map(|(s, len)| {
            let start = s.from() + inserted - removed;
            inserted += len;
            removed += s.to() - s.from();
            directed(start, start + len, *s)
        });
        Some(changed.collect())
    }

    /// 以 `f` 变换各选区的文本，选区保持覆盖变换之后的文本，回到普通模式。
    fn transform(&mut self, host: &mut impl Host, f: impl Fn(&str) -> String) {
        if self.blocked(host) {
            return;
        }
        let (ranges, primary) = self.ranges(host);
        let Some(texts) = self.texts(host, &ranges) else {
            return;
        };
        let texts = texts.iter().map(|text| f(text)).collect();
        if let Some(ranges) = self.rewrite(host, &ranges, texts) {
            self.mode = Mode::Normal;
            self.set_ranges(host, ranges, primary);
        }
    }

    /// 把各选区中换行符之外的字符换成 `with`。
    pub(super) fn replace_chars(&mut self, host: &mut impl Host, with: char) {
        self.transform(host, |text| edit::replaced(text, with));
    }

    /// 变换各选区的大小写。
    pub(super) fn recase_ranges(&mut self, host: &mut impl Host, case: Case) {
        let operator = match case {
            Case::Toggle => Operator::ToggleCase,
            Case::Lower => Operator::Lowercase,
            Case::Upper => Operator::Uppercase,
        };
        self.transform(host, |text| operator::recased(text, operator));
    }

    /// 把选区 `ranges` 的文本写入寄存器，返回是否成功。
    fn store(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        register: Option<char>,
        ranges: &[Selection],
        source: Source,
    ) -> bool {
        let Some(texts) = self.texts(host, ranges) else {
            return false;
        };
        let texts: Vec<String> = texts.into_iter().map(normalized).collect();
        let written = Self::write_register(shared, host, register, content(&texts), source);
        if written && register != Some('_') {
            shared.pieces = Some(texts);
        }
        written
    }

    /// 复制各选区（`only` 为真时只复制主选区），回到普通模式。
    pub(super) fn yank_ranges(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        register: Option<char>,
        only: bool,
    ) {
        let (ranges, primary) = self.ranges(host);
        let copied = if only {
            &ranges[primary..=primary]
        } else {
            &ranges[..]
        };
        if self.store(shared, host, register, copied, Source::Yank) {
            for range in copied {
                host.yanked(range.from(), range.to());
            }
            self.mode = Mode::Normal;
        }
    }

    /// 删除各选区。`yank` 为真时写入寄存器。
    pub(super) fn delete_ranges(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        register: Option<char>,
        yank: bool,
    ) {
        if self.blocked(host) {
            return;
        }
        let (ranges, primary) = self.ranges(host);
        let source = Source::Delete { numbered: true };
        if yank && !self.store(shared, host, register, &ranges, source) {
            return;
        }
        let texts = vec![String::new(); ranges.len()];
        if let Some(ranges) = self.rewrite(host, &ranges, texts) {
            self.mode = Mode::Normal;
            self.set_ranges(host, ranges, primary);
        }
    }

    /// 返回寄存器中依次用于各选区的文本，换行为 `\n`。寄存器为空时提示并返回 `None`。
    fn stored(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        register: Option<char>,
    ) -> Option<Vec<String>> {
        let Some(content) = Self::read_register(shared, host, register) else {
            self.error(host, Message::EmptyRegister(register.unwrap_or('"')));
            return None;
        };
        if let Some(pieces) = &shared.pieces
            && pieces.len() > 1
            && content.kind == Kind::Charwise
            && pieces.join("\n") == content.text
        {
            return Some(pieces.clone());
        }
        let mut text = normalized(content.text);
        if content.kind == Kind::Linewise {
            text.push('\n');
        }
        Some(vec![text])
    }

    /// 把寄存器的内容粘贴到各选区之后（`after` 为真）或之前，并选中粘贴的文本。内容按行时
    /// 粘贴到所在行的下方或上方。
    pub(super) fn paste_ranges(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        register: Option<char>,
        after: bool,
        count: usize,
    ) {
        if self.blocked(host) {
            return;
        }
        let Some(values) = self.stored(shared, host, register) else {
            return;
        };
        let linewise = values.iter().any(|value| value.ends_with('\n'));
        let (ranges, primary) = self.ranges(host);
        let text = host.text();
        let ending = host.line_ending();
        let mut edits = Vec::with_capacity(ranges.len());
        // 各选区粘贴的文本在修改之后的选区。
        let mut pasted = Vec::with_capacity(ranges.len());
        let mut grown = 0;
        for (index, range) in ranges.iter().enumerate() {
            let value = &values[index.min(values.len() - 1)];
            let Some(value) = repeated(value, count) else {
                return self.error(host, Message::TooLarge);
            };
            let mut value = value.replace('\n', ending);
            let (first, last) = lines_of(text, *range);
            let mut lead = 0;
            let pos = match (linewise, after) {
                (true, false) => text.line_start(first),
                (true, true) if last + 1 < text.line_count() => text.line_start(last + 1),
                (true, true) => {
                    // 最后一行没有换行符：换行移到粘贴的文本之前。
                    let end = value.strip_suffix(ending).unwrap_or(&value).len();
                    value.truncate(end);
                    value.insert_str(0, ending);
                    lead = ending.chars().count();
                    text.end_pos()
                }
                (false, false) => range.from(),
                (false, true) => range.to(),
            };
            let len = value.chars().count();
            let start = pos + grown;
            pasted.push(directed(start + lead, start + len, *range));
            grown += len;
            edits.push((pos, pos, value));
        }
        if self.apply_edits(host, edits).is_some() {
            self.mode = Mode::Normal;
            self.set_ranges(host, pasted, primary);
        }
    }

    /// 以寄存器的内容替换各选区。
    pub(super) fn replace_ranges(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        register: Option<char>,
        count: usize,
    ) {
        if self.blocked(host) {
            return;
        }
        let Some(values) = self.stored(shared, host, register) else {
            return;
        };
        let (ranges, primary) = self.ranges(host);
        let mut texts = Vec::with_capacity(ranges.len());
        for index in 0..ranges.len() {
            let value = &values[index.min(values.len() - 1)];
            let Some(value) = repeated(value, count) else {
                return self.error(host, Message::TooLarge);
            };
            texts.push(value.replace('\n', host.line_ending()));
        }
        if let Some(ranges) = self.rewrite(host, &ranges, texts) {
            self.mode = Mode::Normal;
            self.set_ranges(host, ranges, primary);
        }
    }

    /// 返回各选区覆盖的行，相接与重叠的合成一段。
    fn line_groups(&self, host: &impl Host, ranges: &[Selection]) -> Vec<(usize, usize)> {
        let mut groups: Vec<(usize, usize)> = Vec::new();
        for range in ranges {
            let (first, last) = lines_of(host.text(), *range);
            match groups.last_mut() {
                Some(group) if first <= group.1 + 1 => group.1 = group.1.max(last),
                _ => groups.push((first, last)),
            }
        }
        groups
    }

    /// 增加（`right` 为真）或减少各选区所在行的缩进。
    pub(super) fn indent_ranges(&mut self, host: &mut impl Host, right: bool, count: usize) {
        if self.blocked(host) {
            return;
        }
        let (ranges, primary) = self.ranges(host);
        let edits = (self.line_groups(host, &ranges).into_iter())
            .flat_map(|(first, last)| {
                let mut changes = operator::shift(host, first, last, count, !right);
                changes.reverse();
                changes
            })
            .map(|change| {
                let end = change.start + change.removed.chars().count();
                (change.start, end, change.inserted)
            })
            .collect();
        if self.apply_mapped(host, edits, ranges, primary) {
            self.mode = Mode::Normal;
        }
    }

    /// 合并各选区之内的行，只有一行时与下一行合并。`select` 为真时选中插入的空格。
    pub(super) fn join_ranges(&mut self, host: &mut impl Host, select: bool) {
        if self.blocked(host) {
            return;
        }
        let (ranges, primary) = self.ranges(host);
        let text = host.text();
        let mut lines: Vec<usize> = Vec::new();
        for range in &ranges {
            let (first, last) = lines_of(text, *range);
            let last = last.max(first + 1).min(text::last_line(text));
            let from = lines.last().map_or(first, |line| first.max(line + 1));
            lines.extend(from..last);
        }
        let edits: Vec<Edit> = (lines.into_iter())
            .map(|line| {
                let next = text.line_start(line + 1);
                let end = next + text::indent_chars(text, line + 1);
                let empty = end == text.line_end(line + 1);
                let space = if empty { "" } else { " " };
                (text.line_end(line), end, space.to_owned())
            })
            .collect();
        if edits.is_empty() {
            self.failed = true;
            return;
        }
        let Some(mapped) = self.apply_edits(host, edits) else {
            return;
        };
        let spaces: Vec<Selection> = (mapped.edits.iter())
            .filter(|edit| edit.3 > edit.2)
            .map(|edit| Selection::new(edit.2, edit.3))
            .collect();
        if select && !spaces.is_empty() {
            self.set_ranges(host, spaces, 0);
        } else {
            let ranges = ranges.into_iter().map(|s| mapped.range(s)).collect();
            self.set_ranges(host, ranges, primary);
        }
    }

    /// 把各选区起点处的数增加（`up` 为真）或减少 `by`，并选中结果。
    pub(super) fn add_numbers(&mut self, host: &mut impl Host, up: bool, by: usize) {
        if self.blocked(host) {
            return;
        }
        let by = u64::try_from(by).unwrap_or(u64::MAX);
        let (mut ranges, primary) = self.ranges(host);
        let text = host.text();
        let mut found = Vec::new();
        let mut last_end = 0;
        for (index, range) in ranges.iter().enumerate() {
            let (line, col) = text.pos_to_line_col(range.from());
            let start = text.line_start(line);
            if !host.fits(start, text.line_end(line)) {
                continue;
            }
            let chars: Vec<char> = text.line_content(line).slice().chars().collect();
            let Some(number) =
                number::find(&chars, col).filter(|n| (n.start..n.end).contains(&col))
            else {
                continue;
            };
            let (from, to) = (start + number.start, start + number.end);
            if from < last_end {
                continue;
            }
            last_end = to;
            let new = number::changed(number, &chars[number.start..number.end], by, !up);
            found.push((index, from, to, new));
        }
        if found.is_empty() {
            self.failed = true;
            return;
        }
        let edits = (found.iter())
            .map(|(_, from, to, new)| (*from, *to, new.clone()))
            .collect();
        let Some(mapped) = self.apply_edits(host, edits) else {
            return;
        };
        for range in &mut ranges {
            *range = mapped.range(*range);
        }
        for ((index, ..), edit) in found.iter().zip(&mapped.edits) {
            ranges[*index] = directed(edit.2, edit.3, ranges[*index]);
        }
        self.set_ranges(host, ranges, primary);
    }

    /// 切换各选区所在行的行注释。
    pub(super) fn comment_ranges(&mut self, host: &mut impl Host) {
        if self.blocked(host) {
            return;
        }
        let (ranges, primary) = self.ranges(host);
        // 注释符号加在行首一侧：以到行尾的距离记下选区的两端，行首的一端留在行首。
        let text = host.text();
        let place = |pos: usize| {
            let line = text.line_of(pos);
            (
                line,
                pos == text.line_start(line),
                text.line_end(line) - pos,
            )
        };
        let ends: Vec<_> = (ranges.iter())
            .map(|s| (place(s.anchor), place(s.head)))
            .collect();
        let mut changed = false;
        for (first, last) in self.line_groups(host, &ranges).into_iter().rev() {
            changed |= host.toggle_comment(first, last);
        }
        self.failed |= !changed;
        let text = host.text();
        let back = |(line, first, left): (usize, bool, usize)| {
            let (start, end) = (text.line_start(line), text.line_end(line));
            if first {
                start
            } else {
                end.saturating_sub(left).max(start)
            }
        };
        let ranges = (ends.into_iter())
            .map(|(anchor, head)| Selection::new(back(anchor), back(head)))
            .collect();
        self.mode = Mode::Normal;
        self.set_ranges(host, ranges, primary);
    }

    /// 在各选区的下方（`below` 为真）或上方新增 `count` 个空行，选区留在原来的文本上。
    pub(super) fn blank_lines(&mut self, host: &mut impl Host, below: bool, count: usize) {
        if self.blocked(host) {
            return;
        }
        let Some(lines) = repeated(host.line_ending(), count) else {
            return self.error(host, Message::TooLarge);
        };
        let (ranges, primary) = self.ranges(host);
        let text = host.text();
        let mut places: Vec<usize> = (ranges.iter())
            .map(|s| {
                let (first, last) = lines_of(text, *s);
                if below {
                    text.line_end(last)
                } else {
                    text.line_start(first)
                }
            })
            .collect();
        places.dedup();
        let edits = (places.into_iter())
            .map(|pos| (pos, pos, lines.clone()))
            .collect();
        self.apply_mapped(host, edits, ranges, primary);
    }

    /// 在各选区的两端加上成对的符号 `with`。
    pub(super) fn surround_add(&mut self, host: &mut impl Host, with: char) {
        if self.blocked(host) {
            return;
        }
        let Some((open, close)) = pair_text(with) else {
            self.failed = true;
            return;
        };
        let (ranges, primary) = self.ranges(host);
        let (before, both) = (
            open.chars().count(),
            open.chars().count() + close.chars().count(),
        );
        let mut edits = Vec::with_capacity(ranges.len() * 2);
        let mut changed = Vec::with_capacity(ranges.len());
        for (index, range) in ranges.iter().enumerate() {
            edits.push((range.from(), range.from(), open.clone()));
            edits.push((range.to(), range.to(), close.clone()));
            let start = range.from() + index * both;
            let end = range.to() + index * both + before + (both - before);
            changed.push(directed(start, end, *range));
        }
        if self.apply_edits(host, edits).is_some() {
            self.mode = Mode::Normal;
            self.set_ranges(host, changed, primary);
        }
    }

    /// 把各选区两侧的符号 `old` 换成 `new`，`new` 为 `None` 时删除。
    pub(super) fn surround_replace(&mut self, host: &mut impl Host, old: char, new: Option<char>) {
        if self.blocked(host) {
            return;
        }
        let (open, close) = match new.map(pair_text) {
            Some(Some(pair)) => pair,
            Some(None) => {
                self.failed = true;
                return;
            }
            None => (String::new(), String::new()),
        };
        let (ranges, primary) = self.ranges(host);
        let mut edits: Vec<Edit> = Vec::new();
        for range in &ranges {
            let at = cursor(host.text(), *range);
            if let Some(pair) = self.helix_pair(host, at, old) {
                edits.push((pair.open.0, pair.open.1, open.clone()));
                edits.push((pair.close.0, pair.close.1, close.clone()));
            }
        }
        if edits.is_empty() {
            self.failed = true;
            return;
        }
        edits.sort_by_key(|edit| edit.0);
        edits.dedup_by_key(|edit| edit.0);
        if self.apply_mapped(host, edits, ranges, primary) {
            self.mode = Mode::Normal;
        }
    }

    /// 撤销或重做 `count` 次。
    pub(super) fn undo_ranges(&mut self, host: &mut impl Host, undo: bool, count: usize) {
        if self.blocked(host) {
            return;
        }
        for _ in 0..count {
            if !(if undo { host.undo() } else { host.redo() }) {
                break;
            }
        }
        self.helix_sync(host);
    }

    /// 进入插入模式，各光标位于 `points`。`ranges` 是离开之后恢复的选区。
    fn insert_points(
        &mut self,
        host: &mut impl Host,
        how: How,
        points: Vec<usize>,
        ranges: Vec<Selection>,
        primary: usize,
    ) {
        let command = Command {
            register: None,
            count: None,
            body: Body::Action {
                action: Action::Insert,
                arg: None,
            },
        };
        self.begin_insert(host, command, points[primary], None);
        let cursors = points.iter().map(|pos| Selection::point(*pos)).collect();
        host.set_selections(cursors, primary);
        self.shown = Some(host.selection());
        self.helix.held = Some(Held {
            how,
            ranges,
            points,
            end: host.text().end_pos(),
        });
    }

    /// 在 `entry` 给出的位置进入插入模式。
    pub(super) fn insert_beside(&mut self, host: &mut impl Host, entry: Entry) {
        if self.blocked(host) {
            return;
        }
        let (ranges, primary) = self.ranges(host);
        let text = host.text();
        let how = How::At(entry);
        let line = |s: &Selection| text.line_of(cursor(text, *s));
        let points: Vec<usize> = match entry {
            Entry::Before => ranges.iter().map(Selection::from).collect(),
            Entry::After => ranges.iter().map(Selection::to).collect(),
            Entry::LineStart => (ranges.iter())
                .map(|s| text.line_start(line(s)) + text::indent_chars(text, line(s)))
                .collect(),
            Entry::LineEnd => ranges.iter().map(|s| text.line_end(line(s))).collect(),
            Entry::Below | Entry::Above => {
                let below = entry == Entry::Below;
                let mut lines: Vec<usize> = Vec::with_capacity(ranges.len());
                let mut index = 0;
                for (at, range) in ranges.iter().enumerate() {
                    let (first, last) = lines_of(text, *range);
                    let line = if below { last } else { first };
                    if lines.last() != Some(&line) {
                        lines.push(line);
                    }
                    if at == primary {
                        index = lines.len() - 1;
                    }
                }
                // 从后往前新开各行，已得到的位置随文本变长后移。
                let mut points: Vec<usize> = Vec::with_capacity(lines.len());
                for line in lines.into_iter().rev() {
                    let before = host.text().end_pos();
                    self.open_line(host, line, below);
                    let grown = host.text().end_pos().saturating_sub(before);
                    points.iter_mut().for_each(|pos| *pos += grown);
                    points.push(host.selection().head);
                }
                points.reverse();
                self.insert_points(host, how, points, Vec::new(), index);
                return;
            }
        };
        let kept = match entry {
            Entry::Before | Entry::After => ranges,
            _ => Vec::new(),
        };
        self.insert_points(host, how, points, kept, primary);
    }

    /// 删除各选区并进入插入模式。选区都是整行时留下一个缩进相同的空行。
    pub(super) fn change_ranges(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        register: Option<char>,
        yank: bool,
    ) {
        if self.blocked(host) {
            return;
        }
        let (ranges, primary) = self.ranges(host);
        let source = Source::Delete { numbered: true };
        if yank && !self.store(shared, host, register, &ranges, source) {
            return;
        }
        let text = host.text();
        let whole = ranges.iter().all(|s| is_linewise(text, *s));
        let (kept, texts): (Vec<Selection>, Vec<String>) = (ranges.iter())
            .map(|s| {
                if !whole {
                    return (*s, String::new());
                }
                let (first, last) = lines_of(text, *s);
                let start = text.line_start(first);
                let indent = if host.keeps_indent() {
                    text.substring(start, start + text::indent_chars(text, first))
                } else {
                    String::new()
                };
                (Selection::new(start, text.line_end(last)), indent)
            })
            .unzip();
        if let Some(ranges) = self.rewrite(host, &kept, texts) {
            let points = ranges.iter().map(Selection::to).collect();
            let how = How::Change(register, yank);
            self.insert_points(host, how, points, Vec::new(), primary);
        }
    }

    /// 插入模式中光标被移动之后调用：离开时不再恢复进入之前的选区。
    pub(in crate::vim) fn helix_insert_moved(&mut self) {
        self.helix.held = None;
    }

    /// 离开插入模式：记下这次插入，恢复进入之前的选区，否则光标留在插入点。
    pub(in crate::vim) fn helix_leave_insert(&mut self, shared: &mut Shared, host: &mut impl Host) {
        let held = self.helix.held.take();
        let all = host.selections();
        let primary = host.selection();
        let index = all.iter().position(|s| *s == primary).unwrap_or(0);
        let end = host.text().end_pos();
        self.finish_insert(shared, host, false);
        if !self.replaying
            && let Some(repeat) = &shared.repeat
        {
            let how = held
                .as_ref()
                .map_or(How::At(Entry::Before), |held| held.how);
            shared.helix_insert = Some((how, repeat.inputs.clone()));
        }
        let kept = held
            .and_then(|held| restored(&held, &all, end))
            .unwrap_or(all);
        self.set_ranges(host, kept, index);
    }

    /// 重复 `count` 次上一次插入。
    pub(super) fn repeat_insert(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        count: usize,
    ) {
        let Some((how, inputs)) = shared.helix_insert.clone() else {
            self.failed = true;
            return;
        };
        self.replaying = true;
        for _ in 0..count {
            if !self.spend(host) {
                break;
            }
            match how {
                How::At(entry) => self.insert_beside(host, entry),
                How::Change(register, yank) => self.change_ranges(shared, host, register, yank),
            }
            if self.mode != Mode::Insert {
                break;
            }
            for input in &inputs {
                self.play(host, input);
            }
            self.helix_leave_insert(shared, host);
        }
        self.replaying = false;
    }
}

/// 返回离开插入模式之后恢复的选区：`all` 是离开时的各光标，`end` 是文本的长度。
///
/// 在选区之前插入时选区仍是原来的文本，在选区之后插入时包含插入的文字。光标的个数改变或光标
/// 之外的文本被修改过时返回 `None`。
fn restored(held: &Held, all: &[Selection], end: usize) -> Option<Vec<Selection>> {
    if held.ranges.len() != all.len() {
        return None;
    }
    let mut ranges = Vec::with_capacity(all.len());
    // 之前的各处插入使文本变长的字符数，可以为负。
    let mut grown = 0isize;
    for ((range, point), cursor) in held.ranges.iter().zip(&held.points).zip(all) {
        let len = range.to() - range.from();
        let start = range.from().checked_add_signed(grown)?;
        grown = cursor.head.checked_signed_diff(*point)?;
        ranges.push(if held.how == How::At(Entry::After) {
            Selection::new(start.min(cursor.head), cursor.head)
        } else {
            Selection::new(cursor.head + len, cursor.head)
        });
    }
    (held.end.checked_add_signed(grown) == Some(end)).then_some(ranges)
}

/// 返回符号 `with` 对应的一对文字。括号的任一侧都表示不含空白的一对。
fn pair_text(with: char) -> Option<(String, String)> {
    surround::pair_of(match with {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        with => with,
    })
    .filter(|_| !with.is_alphanumeric())
}
