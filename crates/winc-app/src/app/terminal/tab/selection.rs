//! 终端选区覆盖的范围和其中的文字。

use winc_pty::protocol::Attrs;

use super::*;

impl TermTab {
    /// 选区按单位扩好的（起点，终点），终点那一格不含；空选区返回 `None`。
    ///
    /// 矩形选区的两点是它的左上角和右下角。
    pub fn selection_range(&self) -> Option<(Point, Point)> {
        let s = self.selection?;
        let (from, to) = if s.anchor <= s.head {
            (s.anchor, s.head)
        } else {
            (s.head, s.anchor)
        };
        let range = match s.unit {
            Unit::Char => (from, to),
            Unit::Block => {
                let (left, right) = (from.col.min(to.col), from.col.max(to.col));
                if left == right {
                    return None;
                }
                (Point { col: left, ..from }, Point { col: right, ..to })
            }
            Unit::Word => {
                let start = self.word_at(from).map_or_else(
                    || Point {
                        col: self
                            .char_span(from.line, from.col)
                            .map_or(from.col, |(s, _)| s),
                        ..from
                    },
                    |(start, _)| start,
                );
                let end = self.word_at(to).map_or_else(
                    || Point {
                        col: self
                            .char_span(to.line, to.col)
                            .map_or_else(|| to.col.saturating_add(1), |(_, e)| e),
                        ..to
                    },
                    |(_, end)| end,
                );
                (start, end)
            }
            // 按逻辑行选：折成几个显示行的一条命令整条选中。
            Unit::Line => (
                Point {
                    line: self.logical_rows(from.line).0,
                    col: 0,
                },
                Point {
                    line: self.logical_rows(to.line).1,
                    col: usize::MAX,
                },
            ),
        };
        (range.0 < range.1).then_some(range)
    }

    /// 第 `line` 行上选中的格子范围（画选区用）。
    pub fn selected_cols(&self, line: u64) -> Option<(usize, usize)> {
        self.cols_within(self.selection_range()?, line)
    }

    /// 选区的范围为 `(from, to)` 时第 `line` 行上选中的格子，矩形选区的两边不切开宽字符。
    fn cols_within(&self, (from, to): (Point, Point), line: u64) -> Option<(usize, usize)> {
        if line < from.line || line > to.line {
            return None;
        }
        if self.selection.is_some_and(|s| s.unit == Unit::Block) {
            let start = self
                .char_span(line, from.col)
                .map_or(from.col, |(start, _)| start);
            let end = self
                .char_span(line, to.col - 1)
                .map_or(to.col, |(_, end)| end);
            return Some((start, end));
        }
        let start = if line == from.line { from.col } else { 0 };
        let end = if line == to.line { to.col } else { usize::MAX };
        (start < end).then_some((start, end))
    }

    /// 鼠标所在位置 `at`（以格为单位，带小数）对应的整字边界。
    ///
    /// 落在字符的左半边取起点、右半边取终点：窄字符在半格处切换，宽字符在两格
    /// 之间切换，不会停在宽字符中间；行还没取回来或超出内容末尾时按单格四舍五入。
    pub(in crate::app::terminal) fn char_boundary(&self, line: u64, at: f32) -> usize {
        if at <= 0.0 {
            return 0;
        }
        match self.char_span(line, at.floor() as usize) {
            Some((start, end)) if at < (start + end) as f32 * 0.5 => start,
            Some((_, end)) => end,
            None => at.round() as usize,
        }
    }

    /// 第 `line` 行第 `col` 格所在字符的格范围（起点，终点），终点不含。
    ///
    /// 行还没取回来或 `col` 超出内容末尾时返回 `None`。
    fn char_span(&self, line: u64, col: usize) -> Option<(usize, usize)> {
        let row = self.line(line)?;
        let cells = cell_chars(&row.text);
        let &(start, width, _) = cells.iter().find(|&&(start, w, _)| col < start + w)?;
        Some((start, start + width))
    }

    /// 选中的文字：软换行的行接起来不加换行，其余行去掉行尾空格、用换行分开。矩形选区每行都分开。
    ///
    /// 没有选区时返回 `Ok(None)`。
    ///
    /// # Errors
    ///
    /// 选区里有还没缓存的历史行时返回 `Err`，带上要先取回的范围；已经滚出回滚缓冲的行不算缺
    /// （取不回来了）。
    pub fn selected_text(&self) -> Result<Option<String>, (u64, u64)> {
        self.text_of_selection(false)
    }

    /// 同 [`TermTab::selected_text`]，但缺的行直接跳过：取过一次还缺（辅助进程那边已经不再保留）
    /// 时用，不会一直要下去。
    pub fn selected_text_lossy(&self) -> Option<String> {
        self.text_of_selection(true).ok().flatten()
    }

    fn text_of_selection(&self, lossy: bool) -> Result<Option<String>, (u64, u64)> {
        let Some(range) = self.selection_range() else {
            return Ok(None);
        };
        let (from, to) = range;
        let block = self.selection.is_some_and(|s| s.unit == Unit::Block);
        if to.line < self.history.0 {
            return Ok(None);
        }
        let top = from.line.max(self.history.0);
        if !lossy {
            let mut missing = (top..=to.line).filter(|&l| self.line(l).is_none());
            if let Some(first) = missing.next() {
                let last = missing.next_back().unwrap_or(first);
                return Err((first, last + 1));
            }
        }
        let mut text = String::new();
        for l in top..=to.line {
            let Some(line) = self.line(l) else { continue };
            let (start, end) = self.cols_within(range, l).unwrap_or_default();
            let part = cells_text(line, start, end);
            if line.wrapped && l != to.line && !block {
                // 宽字符放不下最后一格而折到下一行时，行末留下的占位空格不属于文字。
                let filler = line
                    .runs
                    .last()
                    .is_some_and(|r| r.style.attrs.has(Attrs::FILLER));
                let part = match filler {
                    true => part.strip_suffix(' ').unwrap_or(&part),
                    false => &part,
                };
                text.push_str(part);
            } else {
                text.push_str(part.trim_end_matches(' '));
                if l != to.line {
                    text.push('\n');
                }
            }
        }
        Ok(Some(text))
    }
}
