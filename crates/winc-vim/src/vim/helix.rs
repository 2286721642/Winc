//! Helix 键位：普通与选择模式先选择、后操作，每个光标始终是至少一个字符的选区。
//!
//! 与 Vim 键位共用插入模式、寄存器、宏、命令行、滚动、跳转与文本的求值。这里只有按键表、按键的
//! 解析与命令的分发。选择模式记作 [`Mode::Visual`]，此时可视选区（[`Vim::visual_kind`]）仍为空。
//!
//! 选区在本模块中都不短于一个字符。各选区都恰好是一个字符时，交给宿主的是位于该字符的光标，
//! 宿主的其他命令因此按没有选区处理。

mod change;
mod movement;
mod search;
mod select;

use std::sync::OnceLock;

use winc_core::selection::merge;
use winc_core::{Lines, Selection, movement as grapheme};

use super::{Shared, Vim, swallowed};
use crate::command::{Focusing, Mode, Scrolling};
use crate::host::{AppCommand, Host, Input, Listing, Message};
use crate::key::{Key, Named, notation};
use crate::motion::Want;
use crate::parser::MAX_COUNT;
use crate::text;

pub(super) use change::How;
pub use search::Filter;

/// 按词移动的目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word {
    /// 后一个词的开头。
    NextStart,
    /// 后一个词的末尾。
    NextEnd,
    /// 前一个词的开头。
    PreviousStart,
}

/// 行内的位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InLine {
    /// 行首。
    Start,
    /// 最后一个字符。
    End,
    /// 第一个非空白字符。
    NonBlank,
    /// 次数给出的显示列。
    Column,
}

/// 窗口中的行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InWindow {
    /// 第一行。
    Top,
    /// 中间一行。
    Middle,
    /// 最后一行。
    Bottom,
}

/// 大小写的变换。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    /// 大小写互换。
    Toggle,
    /// 小写。
    Lower,
    /// 大写。
    Upper,
}

/// 进入插入模式的位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Entry {
    /// 选区之前。
    Before,
    /// 选区之后。
    After,
    /// 行首的第一个非空白字符之前。
    LineStart,
    /// 行尾。
    LineEnd,
    /// 在下方新开的一行。
    Below,
    /// 在上方新开的一行。
    Above,
}

/// 一条命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmd {
    /// 左右移动一个字符，越过行的两端。真为向右。
    Char(bool),
    /// 上下移动一个显示行。真为向下。
    Line(bool),
    /// 上下移动一个文本行。真为向下。
    TextLine(bool),
    /// 按词移动。真为只以空白分隔。
    Word(Word, bool),
    /// 查找字符。
    Find {
        /// 是否停在字符之前。
        till: bool,
        /// 是否向后文查找。
        forward: bool,
    },
    /// 重复上一次的字符查找。
    RepeatFind,
    /// 移到行内的位置。
    InLine(InLine),
    /// 移到窗口中的行。
    InWindow(InWindow),
    /// 移到文本开头，有次数时移到该行。
    FileStart,
    /// 移到次数给出的行。
    GotoLine,
    /// 移到最后一行。
    FileEnd,
    /// 移到上一次修改的位置。
    LastChange,
    /// 移到段落的边界。真为向后文。
    Paragraph(bool),
    /// 移到成对的括号。
    MatchPair,
    /// 滚动。
    Scroll(Scrolling),
    /// 后续的滚动命令省去前缀，直到按下 `<Esc>`。
    Sticky,
    /// 在跳转历史中移动。真为后退。
    Jump(bool),
    /// 把当前位置记入跳转历史。
    SaveJump,

    /// 切换选择模式。
    Select,
    /// 选中整个文本。
    SelectAll,
    /// 选中整行，已是整行时延伸到下一行。
    ExtendLine,
    /// 把选区扩大到整行。
    GrowToLines,
    /// 把选区缩小到完整的行。
    ShrinkToLines,
    /// 收为光标所在的一个字符。
    Collapse,
    /// 交换选区的两端。
    Flip,
    /// 使光标位于选区的末端。
    Forward,
    /// 只保留主选区。
    KeepPrimary,
    /// 去掉主选区。
    RemovePrimary,
    /// 把选区复制到相邻的行。真为向下。
    CopyToLine(bool),
    /// 轮换主选区。真为下一个。
    Rotate(bool),
    /// 轮换各选区的文本。真为下一个。
    RotateText(bool),
    /// 按行拆分。
    SplitLines,
    /// 合并全部选区。
    MergeAll,
    /// 合并首尾相接的选区。
    MergeAdjacent,
    /// 去掉两端的空白。
    Trim,
    /// 按显示列对齐。
    Align,
    /// 输入模式，按其匹配改动选区。
    Filter(Filter),
    /// 选中文本对象。真为连同两侧。
    Object(bool),

    /// 输入模式并查找。真为向后文。
    Search(bool),
    /// 重复上一次查找。真为向后文。
    SearchAgain(bool),
    /// 以选区的文本为模式。真为限定词的边界。
    SearchSelection(bool),

    /// 进入插入模式。
    Insert(Entry),
    /// 删除选区并进入插入模式。真为写入寄存器。
    Change(bool),
    /// 删除选区。真为写入寄存器。
    Delete(bool),
    /// 复制选区。
    Yank,
    /// 粘贴。真为在选区之后。
    Paste(bool),
    /// 以寄存器的内容替换选区。
    ReplaceWithYanked,
    /// 把各字符替换为键入的字符。
    ReplaceChar,
    /// 变换大小写。
    Recase(Case),
    /// 改变缩进。真为增加。
    Indent(bool),
    /// 格式化。
    Format,
    /// 合并行。真为选中插入的空格。
    Join(bool),
    /// 增减数。真为增加。
    Add(bool),
    /// 切换行注释。
    Comment,
    /// 新增空行而不进入插入模式。真为在下方。
    BlankLine(bool),
    /// 加上成对的符号。
    SurroundAdd,
    /// 替换成对的符号。
    SurroundReplace,
    /// 删除成对的符号。
    SurroundDelete,
    /// 撤销。
    Undo,
    /// 重做。
    Redo,
    /// 重复上一次插入。
    RepeatInsert,

    /// 指定寄存器。
    Register,
    /// 开始记录宏。
    Record,
    /// 回放宏。
    Play,
    /// 输入命令行。
    CommandLine,
    /// 切换标签。真为下一个。
    Buffer(bool),
    /// 移动焦点。
    Focus(Focusing),
    /// 使用系统剪贴板的命令。
    Clipboard(Clip),
    /// 交给宿主的命令。
    App(Handed),
    /// 按英文名执行宿主的命令。
    Run(&'static str),
}

/// 使用系统剪贴板的命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clip {
    /// 复制各选区。
    Yank,
    /// 复制主选区。
    YankPrimary,
    /// 粘贴。真为在选区之后。
    Paste(bool),
    /// 替换选区。
    Replace,
}

/// 交给宿主的命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handed {
    /// 转到定义。
    Definition,
    /// 重命名符号。
    Rename,
    /// 显示说明。
    Hover,
    /// 打开光标处的路径。
    OpenFile,
    /// 在全部文件中查找。
    SearchFiles,
    /// 上一个文档。
    Alternate,
    /// 列出打开的文档。
    Buffers,
    /// 关闭其他标签。
    Only,
    /// 关闭当前标签。
    Close,
}

impl Cmd {
    /// 命令之后还要键入的字符数。
    fn args(self) -> usize {
        match self {
            Self::SurroundReplace => 2,
            Self::Find { .. }
            | Self::ReplaceChar
            | Self::SurroundAdd
            | Self::SurroundDelete
            | Self::Object(_)
            | Self::Register => 1,
            _ => 0,
        }
    }
}

/// 按键表：按键记法与命令，没有一项是另一项的前缀。
#[rustfmt::skip]
const KEYS: &[(&str, Cmd)] = &[
    ("h", Cmd::Char(false)), ("<Left>", Cmd::Char(false)),
    ("l", Cmd::Char(true)), ("<Right>", Cmd::Char(true)),
    ("j", Cmd::Line(true)), ("<Down>", Cmd::Line(true)),
    ("k", Cmd::Line(false)), ("<Up>", Cmd::Line(false)),
    ("w", Cmd::Word(Word::NextStart, false)), ("W", Cmd::Word(Word::NextStart, true)),
    ("e", Cmd::Word(Word::NextEnd, false)), ("E", Cmd::Word(Word::NextEnd, true)),
    ("b", Cmd::Word(Word::PreviousStart, false)), ("B", Cmd::Word(Word::PreviousStart, true)),
    ("f", Cmd::Find { till: false, forward: true }), ("F", Cmd::Find { till: false, forward: false }),
    ("t", Cmd::Find { till: true, forward: true }), ("T", Cmd::Find { till: true, forward: false }),
    ("<M-.>", Cmd::RepeatFind),
    ("<Home>", Cmd::InLine(InLine::Start)), ("<End>", Cmd::InLine(InLine::End)),
    ("G", Cmd::GotoLine),
    ("<C-b>", Cmd::Scroll(Scrolling::PageUp)), ("<PageUp>", Cmd::Scroll(Scrolling::PageUp)),
    ("<C-f>", Cmd::Scroll(Scrolling::PageDown)), ("<PageDown>", Cmd::Scroll(Scrolling::PageDown)),
    ("<C-u>", Cmd::Scroll(Scrolling::HalfUp)), ("<C-d>", Cmd::Scroll(Scrolling::HalfDown)),
    ("<C-o>", Cmd::Jump(true)), ("<Tab>", Cmd::Jump(false)), ("<C-s>", Cmd::SaveJump),

    ("r", Cmd::ReplaceChar), ("R", Cmd::ReplaceWithYanked),
    ("~", Cmd::Recase(Case::Toggle)), ("`", Cmd::Recase(Case::Lower)), ("<M-`>", Cmd::Recase(Case::Upper)),
    ("i", Cmd::Insert(Entry::Before)), ("a", Cmd::Insert(Entry::After)),
    ("I", Cmd::Insert(Entry::LineStart)), ("A", Cmd::Insert(Entry::LineEnd)),
    ("o", Cmd::Insert(Entry::Below)), ("O", Cmd::Insert(Entry::Above)),
    (".", Cmd::RepeatInsert), ("u", Cmd::Undo), ("U", Cmd::Redo),
    ("y", Cmd::Yank), ("p", Cmd::Paste(true)), ("P", Cmd::Paste(false)), ("\"", Cmd::Register),
    (">", Cmd::Indent(true)), ("<lt>", Cmd::Indent(false)), ("=", Cmd::Format),
    ("d", Cmd::Delete(true)), ("<M-d>", Cmd::Delete(false)),
    ("c", Cmd::Change(true)), ("<M-c>", Cmd::Change(false)),
    ("<C-a>", Cmd::Add(true)), ("<C-x>", Cmd::Add(false)),
    ("Q", Cmd::Record), ("q", Cmd::Play),

    ("s", Cmd::Filter(Filter::Select)), ("S", Cmd::Filter(Filter::Split)),
    ("K", Cmd::Filter(Filter::Keep)), ("<M-K>", Cmd::Filter(Filter::Remove)),
    ("<M-s>", Cmd::SplitLines), ("<M-->", Cmd::MergeAll), ("<M-_>", Cmd::MergeAdjacent),
    ("&", Cmd::Align), ("_", Cmd::Trim), (";", Cmd::Collapse), ("<M-;>", Cmd::Flip), ("<M-:>", Cmd::Forward),
    (",", Cmd::KeepPrimary), ("<M-,>", Cmd::RemovePrimary),
    ("C", Cmd::CopyToLine(true)), ("<M-C>", Cmd::CopyToLine(false)),
    ("(", Cmd::Rotate(false)), (")", Cmd::Rotate(true)),
    ("<M-(>", Cmd::RotateText(false)), ("<M-)>", Cmd::RotateText(true)),
    ("%", Cmd::SelectAll), ("x", Cmd::ExtendLine), ("X", Cmd::GrowToLines), ("<M-x>", Cmd::ShrinkToLines),
    ("J", Cmd::Join(false)), ("<M-J>", Cmd::Join(true)), ("<C-c>", Cmd::Comment),
    ("<M-o>", Cmd::Run("Expand Selection")), ("<M-Up>", Cmd::Run("Expand Selection")),
    ("<M-i>", Cmd::Run("Shrink Selection")), ("<M-Down>", Cmd::Run("Shrink Selection")),
    ("v", Cmd::Select), (":", Cmd::CommandLine),

    ("/", Cmd::Search(true)), ("?", Cmd::Search(false)),
    ("n", Cmd::SearchAgain(true)), ("N", Cmd::SearchAgain(false)),
    ("*", Cmd::SearchSelection(true)), ("<M-*>", Cmd::SearchSelection(false)),

    ("gg", Cmd::FileStart), ("ge", Cmd::FileEnd), ("g|", Cmd::InLine(InLine::Column)),
    ("gh", Cmd::InLine(InLine::Start)), ("gl", Cmd::InLine(InLine::End)), ("gs", Cmd::InLine(InLine::NonBlank)),
    ("gt", Cmd::InWindow(InWindow::Top)), ("gc", Cmd::InWindow(InWindow::Middle)),
    ("gb", Cmd::InWindow(InWindow::Bottom)),
    ("gj", Cmd::TextLine(true)), ("gk", Cmd::TextLine(false)), ("g.", Cmd::LastChange),
    ("gd", Cmd::App(Handed::Definition)), ("gD", Cmd::Run("Go to Declaration")),
    ("gy", Cmd::Run("Go to Type Definition")), ("gi", Cmd::Run("Go to Implementation")),
    ("gr", Cmd::Run("Find All References")), ("gf", Cmd::App(Handed::OpenFile)),
    ("ga", Cmd::App(Handed::Alternate)), ("gn", Cmd::Buffer(true)), ("gp", Cmd::Buffer(false)),

    ("mm", Cmd::MatchPair), ("ms", Cmd::SurroundAdd), ("mr", Cmd::SurroundReplace), ("md", Cmd::SurroundDelete),
    ("ma", Cmd::Object(true)), ("mi", Cmd::Object(false)),

    ("Z", Cmd::Sticky),
    ("zz", Cmd::Scroll(Scrolling::Center)), ("zc", Cmd::Scroll(Scrolling::Center)),
    ("zt", Cmd::Scroll(Scrolling::Top)), ("zb", Cmd::Scroll(Scrolling::Bottom)),
    ("zj", Cmd::Scroll(Scrolling::LineDown)), ("z<Down>", Cmd::Scroll(Scrolling::LineDown)),
    ("zk", Cmd::Scroll(Scrolling::LineUp)), ("z<Up>", Cmd::Scroll(Scrolling::LineUp)),
    ("z<C-f>", Cmd::Scroll(Scrolling::PageDown)), ("z<PageDown>", Cmd::Scroll(Scrolling::PageDown)),
    ("z<C-b>", Cmd::Scroll(Scrolling::PageUp)), ("z<PageUp>", Cmd::Scroll(Scrolling::PageUp)),
    ("z<C-d>", Cmd::Scroll(Scrolling::HalfDown)), ("z<C-u>", Cmd::Scroll(Scrolling::HalfUp)),
    ("z/", Cmd::Search(true)), ("z?", Cmd::Search(false)),
    ("zn", Cmd::SearchAgain(true)), ("zN", Cmd::SearchAgain(false)),

    ("]p", Cmd::Paragraph(true)), ("[p", Cmd::Paragraph(false)),
    ("]d", Cmd::Run("Go to Next Problem")), ("[d", Cmd::Run("Go to Previous Problem")),
    ("]g", Cmd::Run("Go to Next Difference")), ("[g", Cmd::Run("Go to Previous Difference")),
    ("]<Space>", Cmd::BlankLine(true)), ("[<Space>", Cmd::BlankLine(false)),

    ("<C-w>h", Cmd::Focus(Focusing::Left)), ("<C-w>j", Cmd::Focus(Focusing::Down)),
    ("<C-w>k", Cmd::Focus(Focusing::Up)), ("<C-w>l", Cmd::Focus(Focusing::Right)),
    ("<C-w>w", Cmd::Focus(Focusing::Next)), ("<C-w><C-w>", Cmd::Focus(Focusing::Next)),
    ("<C-w>v", Cmd::Run("Split Editor Right")), ("<C-w>s", Cmd::Run("Split Editor Down")),
    ("<C-w>q", Cmd::App(Handed::Close)), ("<C-w>o", Cmd::App(Handed::Only)),

    ("<Space>f", Cmd::Run("Go to File")), ("<Space>b", Cmd::App(Handed::Buffers)),
    ("<Space>s", Cmd::Run("Go to Symbol in Editor")), ("<Space>d", Cmd::Run("Show or Hide Problems")),
    ("<Space>g", Cmd::Run("Git: Show Uncommitted Changes")), ("<Space>/", Cmd::App(Handed::SearchFiles)),
    ("<Space>?", Cmd::Run("Show All Commands")), ("<Space>k", Cmd::App(Handed::Hover)),
    ("<Space>r", Cmd::App(Handed::Rename)), ("<Space>a", Cmd::Run("Show Code Actions")),
    ("<Space>c", Cmd::Comment), ("<Space>C", Cmd::Run("Toggle Block Comment")),
    ("<Space>y", Cmd::Clipboard(Clip::Yank)), ("<Space>Y", Cmd::Clipboard(Clip::YankPrimary)),
    ("<Space>p", Cmd::Clipboard(Clip::Paste(true))), ("<Space>P", Cmd::Clipboard(Clip::Paste(false))),
    ("<Space>R", Cmd::Clipboard(Clip::Replace)),
    ("<Space>wh", Cmd::Focus(Focusing::Left)), ("<Space>wj", Cmd::Focus(Focusing::Down)),
    ("<Space>wk", Cmd::Focus(Focusing::Up)), ("<Space>wl", Cmd::Focus(Focusing::Right)),
    ("<Space>ww", Cmd::Focus(Focusing::Next)),
    ("<Space>wv", Cmd::Run("Split Editor Right")), ("<Space>ws", Cmd::Run("Split Editor Down")),
    ("<Space>wq", Cmd::App(Handed::Close)), ("<Space>wo", Cmd::App(Handed::Only)),
];

/// 返回解析之后的按键表。
fn table() -> &'static [(Vec<Key>, Cmd)] {
    static TABLE: OnceLock<Vec<(Vec<Key>, Cmd)>> = OnceLock::new();
    TABLE.get_or_init(|| {
        (KEYS.iter())
            .map(|(keys, cmd)| (notation::parse(keys), *cmd))
            .collect()
    })
}

/// Helix 键位是否有以 `key` 开头的命令。
pub fn helix_defines(key: Key) -> bool {
    table().iter().any(|(keys, _)| keys.first() == Some(&key))
}

/// 返回按键表中按英文名执行的宿主命令。
pub fn helix_app_commands() -> impl Iterator<Item = &'static str> {
    KEYS.iter().filter_map(|(_, cmd)| match cmd {
        Cmd::Run(name) => Some(*name),
        _ => None,
    })
}

/// Helix 键位的状态。
#[derive(Debug, Default)]
pub(super) struct Helix {
    /// 是否启用。
    pub(super) on: bool,
    /// 未完成的命令已输入的全部按键，用于显示。
    keys: Vec<Key>,
    /// 其中用于查表的按键。
    typed: Vec<Key>,
    /// 次数。
    count: Option<u32>,
    /// 寄存器。
    register: Option<char>,
    /// 等待字符的命令与已键入的字符。
    waiting: Option<(Cmd, Vec<char>)>,
    /// 滚动命令是否省去前缀。
    sticky: bool,
    /// 上下移动时各选区的期望列。为空时按光标所在的列。
    wants: Vec<Want>,
    /// 上一次的字符查找。
    last_find: Option<(bool, bool, char)>,
    /// 等待模式的输入。
    pub(super) asking: Option<search::Asking>,
    /// 插入开始时的状态。
    held: Option<change::Held>,
}

impl Helix {
    /// 是否没有未完成的命令。
    pub(super) fn is_idle(&self) -> bool {
        self.keys.is_empty() && !self.sticky
    }

    /// 返回未完成的命令已输入的按键。
    pub(super) fn pending(&self) -> &[Key] {
        &self.keys
    }

    /// 下一个按键是否为写入文本或在文本中查找的字符。
    pub(super) fn awaits_text(&self) -> bool {
        (self.waiting.as_ref())
            .is_some_and(|(cmd, _)| matches!(cmd, Cmd::Find { .. } | Cmd::ReplaceChar))
    }

    /// 丢弃未完成的命令。
    pub(super) fn cancel(&mut self) {
        self.sticky = false;
        self.clear();
    }

    /// 清除已输入的按键。滚动命令省去前缀时保留前缀。
    fn clear(&mut self) {
        self.keys.clear();
        self.typed.clear();
        self.count = None;
        self.register = None;
        self.waiting = None;
        if self.sticky {
            self.keys.push(Key::char('Z'));
            self.typed.push(Key::char('z'));
        }
    }

    /// 丢弃与文档有关的状态。
    pub(super) fn detach(&mut self) {
        self.cancel();
        self.wants.clear();
        self.asking = None;
        self.held = None;
    }
}

/// 返回选区 `s` 中光标所在字符的位置。
pub(super) fn cursor(text: &impl Lines, s: Selection) -> usize {
    if s.head > s.anchor {
        grapheme::prev_grapheme(text, s.head)
    } else {
        s.head
    }
}

/// 把 `s` 的两端限制在文本之内并对齐到字素边界，为空时扩大到一个字符。
fn widened(text: &impl Lines, s: Selection) -> Selection {
    let s = s.clamped(text.end_pos());
    let from = grapheme::snap_to_grapheme(text, s.from());
    if s.is_empty() {
        return Selection::new(from, grapheme::next_grapheme(text, from));
    }
    let to = match grapheme::snap_to_grapheme(text, s.to()) {
        to if to == s.to() && to > from => to,
        to => grapheme::next_grapheme(text, to.max(from)),
    };
    directed(from, to, s)
}

/// 返回 `from` 至 `to` 的选区，方向与 `like` 相同。
fn directed(from: usize, to: usize, like: Selection) -> Selection {
    if like.head < like.anchor {
        Selection::new(to, from)
    } else {
        Selection::new(from, to)
    }
}

/// 把选区 `s` 的光标移到 `pos` 处的字符：`extend` 为真时保留起点所在的字符，否则收为光标。
fn put(text: &impl Lines, s: Selection, pos: usize, extend: bool) -> Selection {
    if !extend {
        return Selection::point(pos);
    }
    let anchor = if s.head >= s.anchor && pos < s.anchor {
        grapheme::next_grapheme(text, s.anchor)
    } else if s.head < s.anchor && pos >= s.anchor {
        grapheme::prev_grapheme(text, s.anchor)
    } else {
        s.anchor
    };
    if anchor <= pos {
        Selection::new(anchor, grapheme::next_grapheme(text, pos))
    } else {
        Selection::new(anchor, pos)
    }
}

/// 返回选区 `s` 覆盖的首末行。
fn lines_of(text: &impl Lines, s: Selection) -> (usize, usize) {
    let last = if s.is_empty() {
        s.from()
    } else {
        grapheme::prev_grapheme(text, s.to()).max(s.from())
    };
    (text.line_of(s.from()), text.line_of(last))
}

/// 返回第 `line` 行行首的位置。行号超出文本时返回文本末尾。
fn line_start(text: &impl Lines, line: usize) -> usize {
    if line < text.line_count() {
        text.line_start(line)
    } else {
        text.end_pos()
    }
}

/// 返回命令的次数，未输入时为 1。
fn times(count: Option<u32>) -> usize {
    count.map_or(1, |n| usize::try_from(n).unwrap_or(usize::MAX))
}

impl Vim {
    /// 打开或关闭 Helix 键位。进行中的插入与等待的输入应当先结束。
    pub fn set_helix(&mut self, on: bool) {
        if self.helix.on != on {
            self.helix = Helix {
                on,
                ..Helix::default()
            };
            self.parser.reset();
            self.visual = None;
            self.shown = None;
            if self.mode == Mode::Visual {
                self.mode = Mode::Normal;
            }
        }
    }

    /// 是否使用 Helix 键位。
    pub fn is_helix(&self) -> bool {
        self.helix.on
    }

    /// 返回各选区（按位置排序，互不重叠，都不短于一个字符）与主选区的下标。
    fn ranges(&self, host: &impl Host) -> (Vec<Selection>, usize) {
        let all = host.selections();
        let primary = host.selection();
        let index = all.iter().position(|s| *s == primary).unwrap_or(0);
        let text = host.text();
        merge(all.iter().map(|s| widened(text, *s)).collect(), index)
    }

    /// 把选区设为 `ranges`，`primary` 是主选区的下标。为空的选区扩大到一个字符，重叠的合并。
    fn set_ranges(&mut self, host: &mut impl Host, ranges: Vec<Selection>, primary: usize) {
        let text = host.text();
        let ranges = ranges.into_iter().map(|s| widened(text, s)).collect();
        let (mut ranges, primary) = merge(ranges, primary);
        let single =
            |s: &Selection| s.is_empty() || grapheme::next_grapheme(text, s.from()) == s.to();
        if ranges.iter().all(single) {
            for range in &mut ranges {
                *range = Selection::point(range.from());
            }
        }
        self.helix.wants.clear();
        self.owned = false;
        host.set_selections(ranges, primary);
        self.shown = Some(host.selection());
    }

    /// 以 `f` 变换每个选区。
    fn each_range<H: Host>(
        &mut self,
        host: &mut H,
        mut f: impl FnMut(&H::Text, Selection) -> Selection,
    ) {
        let (mut ranges, primary) = self.ranges(host);
        let text = host.text();
        for range in &mut ranges {
            *range = f(text, *range);
        }
        self.set_ranges(host, ranges, primary);
    }

    /// 选区被其他操作改动之后，把各选区扩大到至少一个字符，模式不变。
    pub(super) fn helix_sync(&mut self, host: &mut impl Host) {
        if self.confirm.take().is_some() {
            host.end_group();
        }
        let (ranges, primary) = self.ranges(host);
        self.set_ranges(host, ranges, primary);
    }

    /// 处理普通与选择模式下的按键，返回是否已处理。
    pub(super) fn helix_key(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        key: Key,
    ) -> bool {
        if key == Key::named(Named::Esc) {
            if !self.helix.is_idle() {
                self.helix.cancel();
                return true;
            }
            if self.mode == Mode::Visual {
                self.mode = Mode::Normal;
                return true;
            }
            self.failed = true;
            // 多个选区在普通模式下保留。
            return host.selections().len() > 1;
        }
        if let Some((cmd, mut args)) = self.helix.waiting.take() {
            let typed = match key.as_char() {
                None if key == Key::named(Named::Enter) => Some('\n'),
                None if key == Key::named(Named::Tab) => Some('\t'),
                typed => typed,
            };
            let Some(typed) = typed else {
                self.helix.clear();
                self.failed = true;
                return true;
            };
            args.push(typed);
            self.helix.keys.push(key);
            self.helix_command(shared, host, cmd, args);
            return true;
        }
        let first = self.helix.typed.len() <= usize::from(self.helix.sticky);
        if first
            && let Some(digit) = key.as_char().and_then(|c| c.to_digit(10))
            && (digit > 0 || self.helix.count.is_some())
        {
            let count = self.helix.count.unwrap_or(0);
            self.helix.count = Some(
                count
                    .saturating_mul(10)
                    .saturating_add(digit)
                    .min(MAX_COUNT),
            );
            self.helix.keys.push(key);
            return true;
        }
        let idle = self.helix.is_idle();
        self.helix.keys.push(key);
        self.helix.typed.push(key);
        let typed = &self.helix.typed;
        let mut found = table().iter().filter(|(keys, _)| keys.starts_with(typed));
        match found.next() {
            Some((keys, cmd)) if keys.len() == typed.len() => {
                self.helix_command(shared, host, *cmd, Vec::new());
                true
            }
            Some(_) => true,
            None => {
                self.helix.clear();
                self.failed = true;
                !idle || swallowed(key)
            }
        }
    }

    /// 命令 `cmd` 的字符已齐时执行，否则继续等待。
    fn helix_command(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        cmd: Cmd,
        args: Vec<char>,
    ) {
        if args.len() < cmd.args() {
            self.helix.waiting = Some((cmd, args));
            return;
        }
        if cmd == Cmd::Register {
            self.helix.register = args.first().copied();
            self.helix.typed.clear();
            return;
        }
        let (count, register) = (self.helix.count, self.helix.register);
        self.helix.sticky |= cmd == Cmd::Sticky;
        self.helix.clear();
        if self.helix_ask(host, cmd, count) {
            return;
        }
        host.begin_group();
        self.helix_run(shared, host, cmd, &args, count, register);
        self.check_context(host);
        if self.mode == Mode::Insert {
            self.insert_group = true;
        } else {
            host.end_group();
        }
    }

    /// 执行命令 `cmd`。`args` 是命令之后键入的字符。
    fn helix_run(
        &mut self,
        shared: &mut Shared,
        host: &mut impl Host,
        cmd: Cmd,
        args: &[char],
        count: Option<u32>,
        register: Option<char>,
    ) {
        let arg = args.first().copied().unwrap_or_default();
        match cmd {
            Cmd::Char(right) => self.move_chars(host, right, times(count)),
            Cmd::Line(down) => self.move_lines(host, down, true, times(count)),
            Cmd::TextLine(down) => self.move_lines(host, down, false, times(count)),
            Cmd::Word(word, big) => self.move_words(host, word, big, times(count)),
            Cmd::Find { till, forward } => {
                self.helix.last_find = Some((till, forward, arg));
                self.find_char(host, till, forward, arg, times(count));
            }
            Cmd::RepeatFind => match self.helix.last_find {
                Some((till, forward, c)) => self.find_char(host, till, forward, c, times(count)),
                None => self.failed = true,
            },
            Cmd::InLine(place) => self.move_in_line(host, place, times(count)),
            Cmd::InWindow(place) => self.move_in_window(host, place, count),
            Cmd::FileStart => self.goto_line(host, times(count) - 1),
            Cmd::GotoLine => {
                if let Some(count) = count {
                    self.goto_line(host, times(Some(count)) - 1);
                }
            }
            Cmd::FileEnd => self.goto_line(host, usize::MAX),
            Cmd::LastChange => match host.mark('.') {
                Some(pos) => self.goto_pos(host, pos),
                None => self.failed = true,
            },
            Cmd::Paragraph(forward) => self.move_paragraphs(host, forward, times(count)),
            Cmd::MatchPair => self.match_pair(host),
            Cmd::Scroll(scrolling) => self.scroll_helix(host, scrolling, count),
            Cmd::Sticky | Cmd::Register => {}
            Cmd::Jump(back) => self.jump(host, back, count),
            Cmd::SaveJump => host.record_jump(self.caret(host)),

            Cmd::Select => {
                self.mode = if self.mode == Mode::Visual {
                    Mode::Normal
                } else {
                    Mode::Visual
                };
            }
            Cmd::SelectAll
            | Cmd::ExtendLine
            | Cmd::GrowToLines
            | Cmd::ShrinkToLines
            | Cmd::Collapse
            | Cmd::Flip
            | Cmd::Forward
            | Cmd::KeepPrimary
            | Cmd::RemovePrimary
            | Cmd::Rotate(_)
            | Cmd::SplitLines
            | Cmd::MergeAll
            | Cmd::MergeAdjacent
            | Cmd::Trim => self.reselect_ranges(host, cmd, times(count)),
            Cmd::CopyToLine(down) => self.copy_to_lines(host, down, times(count)),
            Cmd::RotateText(next) => self.rotate_text(host, next, times(count)),
            Cmd::Align => self.align(host),
            Cmd::Object(around) => self.select_objects(host, arg, around, times(count)),

            // 由 `helix_ask` 处理。
            Cmd::Search(_) | Cmd::Filter(_) | Cmd::CommandLine => {}
            Cmd::SearchAgain(forward) => {
                self.search_ranges(shared, host, forward, times(count));
            }
            Cmd::SearchSelection(whole) => self.search_selection(shared, host, whole),

            Cmd::Insert(entry) => self.insert_beside(host, entry),
            Cmd::Change(yank) => self.change_ranges(shared, host, register, yank),
            Cmd::Delete(yank) => self.delete_ranges(shared, host, register, yank),
            Cmd::Yank => self.yank_ranges(shared, host, register, false),
            Cmd::Paste(after) => self.paste_ranges(shared, host, register, after, times(count)),
            Cmd::ReplaceWithYanked => self.replace_ranges(shared, host, register, times(count)),
            Cmd::ReplaceChar => self.replace_chars(host, arg),
            Cmd::Recase(case) => self.recase_ranges(host, case),
            Cmd::Indent(right) => self.indent_ranges(host, right, times(count)),
            Cmd::Format => {
                let (ranges, primary) = self.ranges(host);
                let (first, last) = lines_of(host.text(), ranges[primary]);
                self.failed |= !host.format_lines(first, last);
            }
            Cmd::Join(select) => self.join_ranges(host, select),
            Cmd::Add(up) => self.add_numbers(host, up, times(count)),
            Cmd::Comment => self.comment_ranges(host),
            Cmd::BlankLine(below) => self.blank_lines(host, below, times(count)),
            Cmd::SurroundAdd => self.surround_add(host, arg),
            Cmd::SurroundReplace => self.surround_replace(host, arg, args.get(1).copied()),
            Cmd::SurroundDelete => self.surround_replace(host, arg, None),
            Cmd::Undo | Cmd::Redo => self.undo_ranges(host, cmd == Cmd::Undo, times(count)),
            Cmd::RepeatInsert => self.repeat_insert(shared, host, times(count)),

            Cmd::Record => self.start_recording(Some(register.unwrap_or('@'))),
            Cmd::Play => {
                self.play_register(shared, host, count, Some(register.unwrap_or('@')));
            }
            Cmd::Clipboard(clip) => {
                let system = Some('+');
                match clip {
                    Clip::Yank => self.yank_ranges(shared, host, system, false),
                    Clip::YankPrimary => self.yank_ranges(shared, host, system, true),
                    Clip::Paste(after) => {
                        self.paste_ranges(shared, host, system, after, times(count));
                    }
                    Clip::Replace => self.replace_ranges(shared, host, system, times(count)),
                }
            }
            Cmd::Buffer(next) => {
                let step = isize::try_from(times(count)).unwrap_or(isize::MAX);
                self.hand(
                    host,
                    AppCommand::BufferStep(if next { step } else { -step }),
                );
            }
            Cmd::Focus(focusing) => self.hand(host, AppCommand::Focus(focusing)),
            Cmd::Run(name) => self.hand(host, AppCommand::Run(name.to_owned())),
            Cmd::App(handed) => {
                let command = match handed {
                    Handed::Definition => AppCommand::Definition,
                    Handed::Rename => AppCommand::Rename,
                    Handed::Hover => AppCommand::Hover,
                    Handed::OpenFile => AppCommand::OpenFile,
                    Handed::SearchFiles => AppCommand::SearchFiles,
                    Handed::Alternate => AppCommand::Alternate,
                    Handed::Buffers => AppCommand::List(Listing::Buffers),
                    Handed::Only => AppCommand::Only,
                    Handed::Close => AppCommand::Quit {
                        write: false,
                        force: false,
                    },
                };
                self.hand(host, command);
            }
        }
    }

    /// 把命令交给宿主，宿主不接受时提示。
    fn hand(&mut self, host: &mut impl Host, command: AppCommand) {
        if !self.hand_over(host, command) {
            self.error(host, Message::Unsupported);
        }
    }

    /// 执行滚动命令：光标没有被移动时选区不变，被移动时选择模式下延伸主选区。
    fn scroll_helix(&mut self, host: &mut impl Host, scrolling: Scrolling, count: Option<u32>) {
        let (mut ranges, primary) = self.ranges(host);
        let before = self.caret(host);
        self.want = match self.helix.wants.get(primary) {
            Some(want) => *want,
            None => Want::Cell(text::want_cell(host.text(), before, host.tab_width())),
        };
        self.scroll(host, scrolling, count);
        let pos = self.caret(host);
        if pos != before {
            ranges[primary] = put(host.text(), ranges[primary], pos, self.mode == Mode::Visual);
        }
        self.set_ranges(host, ranges, primary);
    }

    /// 处理只属于 Helix 键位的插入模式按键，返回是否已处理。
    pub(super) fn helix_insert_key(&mut self, host: &mut impl Host, key: Key) -> bool {
        if key == Key::ctrl('d') {
            self.play(host, &Input::Delete { word: false });
        } else if key == Key::ctrl('x') {
            host.app(AppCommand::Run(
                "Trigger Language Server Completion".to_owned(),
            ));
        } else {
            return false;
        }
        true
    }
}
