//! 关闭文件后保留的撤销历史：同一个文件再次打开且内容没有变化时接着使用。

use std::path::PathBuf;

use super::*;

/// 保留的撤销历史占用内存的上限（字节），超过时丢弃最早关闭的文件的。
///
/// 与单个文档的撤销历史上限相同，取自调参。
const MAX_KEPT_BYTES: usize = 64 << 20;

/// 各个已关闭文件的撤销历史，最近关闭的在后。
#[derive(Default)]
pub(crate) struct ClosedHistories(Vec<ClosedHistory>);

/// 一个已关闭文件的撤销历史，以及关闭时文件的状态，据此判断内容是否变过。
struct ClosedHistory {
    path: PathBuf,
    mtime: Option<Stamp>,
    len: u64,
    encoding: Encoding,
    /// 文本的长度（字符）。
    chars: usize,
    history: History,
    replaced: Vec<(u64, Content)>,
}

impl ClosedHistories {
    /// 留下即将关闭的 `document` 的撤销历史。
    ///
    /// 没有撤销历史、有未保存的修改、与磁盘上的文件不一致的文档，以及大文件的不保留。
    pub(crate) fn keep(&mut self, document: &mut Document) {
        let (Some(path), Some(rope)) = (&document.path, document.text.rope()) else {
            return;
        };
        if document.history.is_empty()
            || document.is_dirty()
            || document.history.in_provisional()
            || document.disk_mtime.is_none()
            || document.conflict
            || document.deleted_on_disk
        {
            return;
        }
        let (path, chars) = (path.clone(), rope.len_chars());
        self.0.retain(|kept| kept.path != path);
        self.0.push(ClosedHistory {
            path,
            mtime: document.disk_mtime,
            len: document.disk_len,
            encoding: document.encoding,
            chars,
            history: std::mem::take(&mut document.history),
            replaced: std::mem::take(&mut document.replaced),
        });
        let mut bytes: usize = self.0.iter().map(|kept| kept.history.bytes()).sum();
        while bytes > MAX_KEPT_BYTES {
            bytes -= self.0.remove(0).history.bytes();
        }
    }

    /// 把刚读入的 `document` 对应的撤销历史交还给它，关闭之后文件变过时丢弃。
    pub(crate) fn restore(&mut self, document: &mut Document) {
        let Some(at) = (self.0.iter()).position(|kept| document.path.as_ref() == Some(&kept.path))
        else {
            return;
        };
        let mut kept = self.0.remove(at);
        let chars = document.text.rope().map(Rope::len_chars);
        if document.unsupported.is_none()
            && (document.disk_mtime, document.disk_len) == (kept.mtime, kept.len)
            && (document.encoding, chars) == (kept.encoding, Some(kept.chars))
        {
            kept.history.reopened();
            document.history = kept.history;
            document.replaced = kept.replaced;
        }
    }

    /// 文件改名后按 `renamed` 给出的新路径保留，没有改名的返回 `None`。
    pub(crate) fn rename(&mut self, renamed: impl Fn(&PathBuf) -> Option<PathBuf>) {
        for kept in &mut self.0 {
            if let Some(path) = renamed(&kept.path) {
                kept.path = path;
            }
        }
    }
}
