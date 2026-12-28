//! Helix 键位的查找与按模式改动选区：`/` `?` `n` `N` `*`、`s` `S` `K` `Alt-K`。
//!
//! 模式是正则表达式，不经过 Vim 写法的转换，含大写字母时区分大小写。

use winc_core::{Lines, Selection};

use super::{Cmd, directed, times};
use crate::command::Mode;
use crate::host::{Host, Message, Query};
use crate::text;
use crate::vim::search::{self, MAX_MATCHES, Prompt};
use crate::vim::{Shared, Vim};

/// 按模式的匹配改动选区的方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    /// 选中各选区之内的匹配。
    Select,
    /// 以匹配为界拆分各选区。
    Split,
    /// 保留含有匹配的选区。
    Keep,
    /// 去掉含有匹配的选区。
    Remove,
}

/// 等待输入模式期间保存的状态。
#[derive(Debug, Clone)]
pub(in crate::vim) struct Asking {
    /// 输入的种类。
    pub(in crate::vim) prompt: Prompt,
    /// 查找的次数。
    count: usize,
    /// 输入开始时的选区。
    ranges: Vec<Selection>,
    /// 其中主选区的下标。
    primary: usize,
}

/// 返回模式 `pattern` 的查询：不含大写字母时忽略大小写。
fn query(pattern: &str) -> Query {
    Query {
        regex: pattern.to_owned(),
        ignore_case: !pattern.chars().any(char::is_uppercase),
        ends_literal: false,
    }
}

/// 按位置先后逐个取出匹配。相邻的范围共用已找到的下一处匹配，不重复扫描。
struct Matches<'a> {
    /// 查询。
    query: &'a Query,
    /// 上一次找到的匹配。`None` 表示还没有找过。
    next: Option<Option<(usize, usize)>>,
}

impl Matches<'_> {
    /// 返回起点在 `from..to` 之内的第一处非空匹配，终点不超过 `to`。`from` 不小于上一次的值。
    fn next(&mut self, host: &mut impl Host, from: usize, to: usize) -> Option<(usize, usize)> {
        let mut from = from;
        for _ in 0..MAX_MATCHES {
            let found = match self.next {
                Some(None) => None,
                Some(Some(found)) if found.0 >= from => Some(found),
                _ => search::find(host, self.query, from, true),
            };
            self.next = Some(found);
            let (start, end) = found.filter(|found| found.0 < to)?;
            if end > start {
                return Some((start, end.min(to)));
            }
            from = start + 1;
        }
        None
    }
}

impl Vim {
    /// 命令 `cmd` 需要先输入文字时进入等待输入的状态并返回真。
    pub(super) fn helix_ask(
        &mut self,
        host: &mut impl Host,
        cmd: &Cmd,
        count: Option<u32>,
    ) -> bool {
        let prompt = match *cmd {
            Cmd::Search(forward) => Prompt::Search { forward },
            Cmd::Filter(filter) => Prompt::Filter(filter),
            Cmd::CommandLine => {
                if self.sandboxed {
                    self.failed = true;
                } else {
                    self.mode = Mode::Normal;
                    self.line.clear();
                    self.cmdline = true;
                }
                return true;
            }
            _ => return false,
        };
        let (ranges, primary) = self.ranges(host);
        self.helix.asking = Some(Asking {
            prompt,
            count: times(count),
            ranges,
            primary,
        });
        true
    }

    /// 选区回到输入开始时的状态。
    pub(in crate::vim) fn helix_restore(&mut self, host: &mut impl Host, asking: &Asking) {
        self.set_ranges(host, asking.ranges.clone(), asking.primary);
    }

    /// 输入过程中调用：按 `pattern` 预览结果。没有结果时选区回到输入开始时的状态。
    pub(in crate::vim) fn helix_preview(&mut self, host: &mut impl Host, pattern: &str) {
        let Some(asking) = self.helix.asking.clone() else {
            return;
        };
        self.helix_restore(host, &asking);
        let query = query(pattern);
        if !pattern.is_empty() && host.prepare_query(&query) {
            self.answer(host, &asking, &query, true);
        }
    }

    /// 输入完成：以 `pattern` 执行等待中的命令。为空时查找沿用上一次的模式，其余命令不执行。
    pub(in crate::vim) fn helix_submit(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        pattern: &str,
    ) {
        let Some(asking) = self.helix.asking.take() else {
            return;
        };
        self.helix_restore(host, &asking);
        if !pattern.is_empty() {
            shared.remember_search(pattern);
            shared.set_search_pattern(pattern.to_owned());
        } else if !matches!(asking.prompt, Prompt::Search { .. }) {
            return;
        }
        if let Some(query) = self.last_query(shared, host)
            && !self.answer(host, &asking, &query, shared.options.wrapscan)
        {
            self.error(host, Message::NotFound);
        }
    }

    /// 返回上一次的模式的查询。没有模式或模式有误时提示并返回 `None`。
    fn last_query(&mut self, shared: &Shared, host: &mut impl Host) -> Option<Query> {
        let Some(pattern) = shared.search_pattern() else {
            self.error(host, Message::NoSearch);
            return None;
        };
        let query = query(pattern);
        if !host.prepare_query(&query) {
            self.error(host, Message::BadPattern(0));
            return None;
        }
        Some(query)
    }

    /// 以查询 `query` 执行输入 `asking`，返回是否有结果。
    fn answer(&mut self, host: &mut impl Host, asking: &Asking, query: &Query, wrap: bool) -> bool {
        match asking.prompt {
            Prompt::Search { forward } => {
                let from = self.caret(host);
                let found = self.search_step(host, query, forward, asking.count, wrap);
                if found && self.helix.asking.is_none() {
                    self.set_context(host, from);
                }
                found
            }
            Prompt::Filter(filter) => self.filter(host, filter, query),
            Prompt::Command => false,
        }
    }

    /// 按查询 `query` 的匹配改动各选区，返回是否有结果。没有结果时选区不变。
    fn filter(&mut self, host: &mut impl Host, filter: Filter, query: &Query) -> bool {
        let limit = host.max_selections();
        let (ranges, primary) = self.ranges(host);
        let mut matches = Matches { query, next: None };
        let mut out: Vec<Selection> = Vec::new();
        let mut index = 0;
        for (at, range) in ranges.iter().enumerate() {
            if at <= primary {
                index = out.len();
            }
            let (mut from, to) = (range.from(), range.to());
            match filter {
                Filter::Keep | Filter::Remove => {
                    let found = matches.next(host, from, to).is_some();
                    if found == (filter == Filter::Keep) {
                        out.push(*range);
                    }
                }
                Filter::Select => {
                    while out.len() < limit
                        && let Some((start, end)) = matches.next(host, from, to)
                    {
                        out.push(directed(start, end, *range));
                        from = end;
                    }
                }
                Filter::Split => {
                    while out.len() < limit
                        && let Some((start, end)) = matches.next(host, from, to)
                    {
                        if start > from {
                            out.push(directed(from, start, *range));
                        }
                        from = end;
                    }
                    if from < to {
                        out.push(directed(from, to, *range));
                    }
                }
            }
        }
        if out.is_empty() {
            return false;
        }
        let index = index.min(out.len() - 1);
        self.set_ranges(host, out, index);
        true
    }

    /// 从主选区起查找第 `count` 处匹配：普通模式下移动主选区，选择模式下新增一个选区。
    fn search_step(
        &mut self,
        host: &mut impl Host,
        query: &Query,
        forward: bool,
        count: usize,
        wrap: bool,
    ) -> bool {
        let extend = self.extends();
        let (mut ranges, mut primary) = self.ranges(host);
        let end = host.text().end_pos();
        let mut any = false;
        for _ in 0..count.min(MAX_MATCHES) {
            let last = ranges[primary];
            let mut found = if forward {
                Matches { query, next: None }.next(host, last.to(), end)
            } else {
                backward(host, query, last.from())
            };
            if found.is_none() && wrap {
                found = if forward {
                    Matches { query, next: None }.next(host, 0, end)
                } else {
                    backward(host, query, end)
                };
            }
            let Some((start, end)) = found else {
                break;
            };
            any = true;
            let range = directed(start, end, last);
            if !extend {
                ranges[primary] = range;
            } else if ranges.len() < host.max_selections() {
                ranges.push(range);
                primary = ranges.len() - 1;
            }
        }
        if any {
            self.set_ranges(host, ranges, primary);
        }
        any
    }

    /// `n`、`N`：重复上一次查找。
    pub(super) fn search_ranges(
        &mut self,
        shared: &Shared,
        host: &mut impl Host,
        forward: bool,
        count: usize,
    ) {
        let Some(query) = self.last_query(shared, host) else {
            return;
        };
        let from = self.caret(host);
        if self.search_step(host, &query, forward, count, shared.options.wrapscan) {
            self.set_context(host, from);
        } else {
            self.error(host, Message::NotFound);
        }
    }

    /// 把各选区的文本合成查找的模式，选区不变。`whole` 为真时在词的两端加上词的边界。
    pub(super) fn search_selection(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        whole: bool,
    ) {
        let (ranges, _) = self.ranges(host);
        let Some(texts) = self.texts(host, &ranges) else {
            return;
        };
        let text = host.text();
        let is_word = |pos: usize| text::class(text.char_at(pos), false) >= 2;
        // 词的一端：两侧的字符中恰有一个属于词。
        let boundary =
            |pos: usize| whole && (pos.checked_sub(1).is_some_and(is_word) != is_word(pos));
        let mut patterns: Vec<String> = Vec::new();
        for (range, text) in ranges.iter().zip(texts) {
            let mut pattern = String::new();
            if is_word(range.from()) && boundary(range.from()) {
                pattern.push_str("\\b");
            }
            for c in text.chars() {
                crate::pattern::push_literal(&mut pattern, c);
            }
            if range.to() > 0 && is_word(range.to() - 1) && boundary(range.to()) {
                pattern.push_str("\\b");
            }
            if !patterns.contains(&pattern) {
                patterns.push(pattern);
            }
        }
        let pattern = patterns.join("|");
        shared.remember_search(&pattern);
        shared.set_search_pattern(pattern);
    }
}

/// 返回终点不超过 `before` 的最后一处非空匹配。
fn backward(host: &mut impl Host, query: &Query, before: usize) -> Option<(usize, usize)> {
    let mut from = before;
    for _ in 0..MAX_MATCHES {
        let found = search::find(host, query, from, false)?;
        if found.1 > found.0 && found.1 <= before {
            return Some(found);
        }
        from = found.0;
    }
    None
}
