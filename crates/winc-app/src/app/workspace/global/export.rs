//! 复制搜索结果、生成搜索结果文档，定位文档中各行对应的源文件。

use std::ops::ControlFlow;

use winc_core::text::{Line, line_slice};
use winc_editor::Content;

use super::*;
use crate::field::single_line;

impl App {
    /// 把当前全局搜索结果的全部匹配行（同一行多处匹配仅输出一次）复制到剪贴板。
    pub(in crate::app) fn copy_all_global_search_results(&mut self) {
        let files = self.export_files(&self.panels.global.engine);
        self.export_results(files, None);
    }

    /// 把非空的搜索结果文本写入剪贴板并给出轻提示。
    pub(in crate::app::workspace) fn copy_search_text(&mut self, text: String) {
        if !text.is_empty() && self.set_clipboard_code(text, None, false) {
            self.flash(t!("workspace-search-line-copied"));
        }
    }

    /// 把第 `index` 个结果行（匹配行）所在那一行的文字复制到剪贴板，不带行尾。
    pub(super) fn copy_result_line(&mut self, index: usize) {
        let Some(&ResultRow::Match(f, m)) = self.panels.global.rows().get(index) else {
            return;
        };
        let file = &self.panels.global.engine.results[f];
        let file = self.export_file(&file.path, &file.relative, &file.matches[m..=m]);
        self.export_results(vec![file], None);
    }

    /// 将当前全局搜索结果按文件与行号整理后打开到新的可编辑未命名标签页，便于二次搜索、编辑或保存。
    pub(in crate::app) fn open_search_results_in_editor(&mut self) {
        let global = &self.panels.global;
        if global.engine.results.iter().all(|f| f.matches.is_empty()) {
            return;
        }
        let query = global.query.text().to_owned();
        let summary = export_summary(&global.engine, &query);
        let files = self.export_files(&global.engine);
        self.export_results(files, Some((query, summary)));
    }

    /// 返回 `engine` 的全部结果中的匹配行，用于 [`Self::export_results`]。
    pub(in crate::app::workspace) fn export_files(
        &self,
        engine: &ProjectSearch,
    ) -> Vec<ExportFile> {
        (engine.results.iter())
            .filter(|file| !file.matches.is_empty())
            .map(|file| self.export_file(&file.path, &file.relative, &file.matches))
            .collect()
    }

    /// 每个匹配行只保留一份预览。已打开的文档取当前版本，后台读取时也能看到未保存的修改。
    fn export_file(&self, path: &Path, relative: &str, matches: &[LineMatch]) -> ExportFile {
        let source = match self.result_document(path) {
            Some(doc) => doc
                .text()
                .snapshot()
                .map_or(Source::Preview, Source::Document),
            None if untitled_id(path).is_some() || winc_backend::is_remote(path) => Source::Preview,
            None => Source::Disk,
        };
        let lines = matches
            .chunk_by(|a, b| a.line == b.line)
            .map(|group| ExportLine {
                line: group[0].line,
                text: group[0].preview.clone(),
                full: false,
            })
            .collect();
        ExportFile {
            path: path.to_owned(),
            relative: relative.to_owned(),
            source,
            lines,
        }
    }

    /// 在后台读出各行原文，整理成结果文档或剪贴板文本。任务只弱引用接收端，窗口关闭或
    /// 同类任务取代它后停止读取。
    pub(in crate::app::workspace) fn export_results(
        &mut self,
        files: Vec<ExportFile>,
        document: Option<(String, String)>,
    ) {
        if files.is_empty() {
            return;
        }
        let global = &mut self.panels.global;
        if let Some((query, summary)) = document {
            global.exporting = Arc::default();
            let slot = Arc::downgrade(&global.exporting);
            self.spawn_blocking_then(UserEvent::SearchExported, move || {
                let Some(files) = read_files(files, || slot.strong_count() == 0) else {
                    return;
                };
                let (text, targets) = format_files(files, summary);
                if let Some(slot) = slot.upgrade() {
                    let _ = slot.set(SearchDocument {
                        query,
                        text,
                        targets,
                    });
                }
            });
        } else {
            let ticket = self.clipboard.write_ticket();
            global.copying = Arc::default();
            let slot = Arc::downgrade(&global.copying);
            self.spawn_blocking_then(UserEvent::SearchExported, move || {
                let Some(files) =
                    read_files(files, || slot.strong_count() == 0 || !ticket.is_current())
                else {
                    return;
                };
                let lines = files.iter().flat_map(|file| &file.lines);
                let lines: Vec<&str> = lines.map(|line| line.text.as_str()).collect();
                if let Some(slot) = slot.upgrade() {
                    let _ = slot.set((ticket.at(), lines.join("\n")));
                }
            });
        }
    }

    /// 接收后台导出的结果。读取结束与窗口收到通知之间也可能发生新的复制或剪切。
    pub(in crate::app) fn poll_search_export(&mut self) {
        let global = &mut self.panels.global;
        let copy = Arc::get_mut(&mut global.copying).and_then(OnceLock::take);
        let document = Arc::get_mut(&mut global.exporting).and_then(OnceLock::take);
        if let Some((at, text)) = copy
            && self.clipboard.is_current(at)
        {
            self.copy_search_text(text);
        }
        if let Some(SearchDocument {
            query,
            text,
            targets,
        }) = document
        {
            self.open_formatted_search_results(&query, &text, targets);
        }
    }

    /// 将已整理好的搜索结果文本打开到新的可编辑未命名标签页，并记录各行对应的原始位置。
    pub(in crate::app::workspace) fn open_formatted_search_results(
        &mut self,
        query: &str,
        text: &str,
        targets: Vec<Option<SearchEditorTarget>>,
    ) {
        let title = search_editor_title(query);
        let index = self.editor.open_untitled_with(&title, text);
        let doc = &self.editor.documents[index];
        let (id, revision) = (doc.id, doc.revision);
        if !targets.is_empty() {
            self.panels.global.result_editors.insert(
                id,
                SearchEditorLinks {
                    revision,
                    lines: targets,
                },
            );
        }
        self.set_focus(Focus::Editor);
        self.relayout();
        self.ensure_caret_visible();
        self.request_redraw();
    }

    /// 返回当前结果标签页中字符位置 `pos` 所在行对应的原始文件、行号和列号；文档已被编辑、
    /// 不是结果标签页或该行不可跳转时返回 `None`。
    pub(in crate::app) fn search_result_target_at(
        &self,
        pos: usize,
    ) -> Option<(PathBuf, Option<usize>, usize)> {
        let doc = self.editor.active()?;
        let links = self
            .panels
            .global
            .result_editors
            .get(&doc.id)
            .filter(|links| links.revision == doc.revision)?;
        let (line, col) = doc.text().pos_to_line_col(pos);
        let target = links.lines.get(line)?.as_ref()?;
        let col = match (target.line, target.text_col) {
            (Some(_), Some(start)) => col.saturating_sub(start),
            _ => 0,
        };
        Some((target.path.clone(), target.line, col))
    }

    /// 打开结果标签页中一行对应的原始文件；有行号时把光标放到第 `line` 行第 `col` 列（从 0 起）。
    pub(in crate::app) fn open_search_result_target(
        &mut self,
        path: &Path,
        line: Option<usize>,
        col: usize,
    ) {
        let then = move |app: &mut App| {
            if let Some(line) = line {
                app.jump_to(line, col, 0);
            }
        };
        if untitled_id(path).is_some() {
            self.open_untitled_result(path, then);
        } else {
            self.open_path_then(path, then);
        }
    }

    /// 返回文件 `path` 第 `line` 行（从 0 起）的文字，不带行尾。
    ///
    /// 文件打开着时取文档里的（可能还没保存），否则读磁盘上的文件。超大文件、远端文件或刚被删掉的
    /// 文件返回 `None`。
    pub(in crate::app::workspace) fn line_text(&self, path: &Path, line: usize) -> Option<String> {
        if let Some(doc) = self.result_document(path) {
            let rope = doc.text().rope()?;
            return (line < rope.len_lines()).then(|| line_slice(rope, line).to_string());
        }
        // 未命名文档的键不是路径；远端文件或超过上限的大文件不在界面线程整篇读盘。
        if untitled_id(path).is_some() || winc_backend::is_remote(path) {
            return None;
        }
        let meta = winc_backend::fs::metadata(path).ok()?;
        if meta.len > EXPORT_MAX_FILE_BYTES {
            return None;
        }
        let bytes = winc_backend::fs::read(path).ok()?;
        let (text, _) = winc_editor::encoding::decode_unknown(&bytes);
        text.lines().nth(line).map(str::to_owned)
    }
}

/// 后台整理好的结果文档和逐行跳转表。
pub(super) struct SearchDocument {
    query: String,
    text: String,
    targets: Vec<Option<SearchEditorTarget>>,
}

enum Source {
    Document(Content),
    Disk,
    Preview,
}

/// 要导出的一个文件中的匹配行。
pub(in crate::app::workspace) struct ExportFile {
    /// 结果的键，见 [`winc_editor::FileResult::path`]。
    path: PathBuf,
    relative: String,
    source: Source,
    /// 按行号升序，每行一项。
    lines: Vec<ExportLine>,
}

/// 要导出的一行。
struct ExportLine {
    /// 行号（从 0 起）。
    line: usize,
    text: String,
    /// `text` 是否为原文。为 `false` 时是侧栏显示的预览，去掉了行首空白、可能截去两端。
    full: bool,
}

/// 已打开的文档和磁盘文件共用一次导出的原文预算。超出预算的行以及后续各行保留预览。
fn read_files(mut files: Vec<ExportFile>, cancelled: impl Fn() -> bool) -> Option<Vec<ExportFile>> {
    let mut budget = EXPORT_MAX_TOTAL_BYTES as usize;
    for file in &mut files {
        if cancelled() {
            return None;
        }
        if budget == 0 {
            break;
        }
        file.read(&mut budget, &cancelled);
    }
    (!cancelled()).then_some(files)
}

impl ExportFile {
    fn read(&mut self, budget: &mut usize, cancelled: &dyn Fn() -> bool) {
        match &self.source {
            // 原文件被截短或覆盖后，大文件快照中的行索引不再可靠。
            Source::Document(Content::Large(log)) if log.original_changed() => {}
            Source::Document(text) => {
                for line in &mut self.lines {
                    if cancelled() || line.line >= text.line_count() {
                        break;
                    }
                    // 比剩余预算多取一个 UTF-8 字符，区分刚好放得下和被截断的行。
                    let filled = match text.line_prefix(line.line, *budget + 4) {
                        Line::Slice(s) => line.fill(budget, s.len_bytes(), || s.to_string()),
                        Line::Owned(s) => line.fill(budget, s.len(), || s),
                    };
                    if filled.is_break() {
                        break;
                    }
                }
            }
            Source::Disk => {
                let wanted: Vec<usize> = self.lines.iter().map(|line| line.line).collect();
                let mut lines = self.lines.iter_mut();
                let _ = winc_editor::read_lines(&self.path, &wanted, cancelled, |text| {
                    let Some(line) = lines.next() else {
                        return ControlFlow::Break(());
                    };
                    line.fill(budget, text.len(), || text.to_owned())
                });
            }
            Source::Preview => {}
        }
    }
}

impl ExportLine {
    /// 原文必须整行放得下，才能据此换算从结果文档跳回源文件的列号。
    fn fill(
        &mut self,
        budget: &mut usize,
        len: usize,
        text: impl FnOnce() -> String,
    ) -> ControlFlow<()> {
        let Some(left) = budget.checked_sub(len) else {
            *budget = 0;
            return ControlFlow::Break(());
        };
        self.text = text();
        self.full = true;
        *budget = left;
        if left == 0 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

/// 返回结果文档首行的摘要：文件数、匹配数和查询。
pub(in crate::app::workspace) fn export_summary(engine: &ProjectSearch, query: &str) -> String {
    let files = (engine.results.iter())
        .filter(|f| !f.matches.is_empty())
        .count();
    let total: usize = engine.results.iter().map(|f| f.matches.len()).sum();
    let more = if engine.is_truncated() || engine.gave_up() || engine.remote_failed() {
        "+"
    } else {
        ""
    };
    let summary = t!(
        "workspace-search-summary",
        files = files,
        total = total,
        more = more
    );
    match single_line(query) {
        single if single.is_empty() => format!("# {summary}"),
        single => format!("# {summary} — {single}"),
    }
}

/// 把 `files` 整理为以 `summary` 开头、按文件分组、行号右对齐的纯文本，同时返回每一行对应的原始
/// 位置。
fn format_files(
    files: Vec<ExportFile>,
    summary: String,
) -> (String, Vec<Option<SearchEditorTarget>>) {
    use std::fmt::Write;

    let mut out = summary;
    out.push('\n');
    let mut targets = vec![None];
    for file in files {
        let _ = writeln!(out, "\n{}:", single_line(&file.relative));
        targets.push(None);
        targets.push(Some(SearchEditorTarget {
            path: file.path.clone(),
            line: None,
            text_col: None,
        }));
        let max_line = file.lines.last().map_or(1, |last| last.line + 1);
        let width = max_line.to_string().len().max(2);
        for ExportLine { line, text, full } in file.lines {
            let prefix = format!("  {:>width$}: ", line + 1);
            // 大文件只按 LF 分行。单独的 CR 在结果文档中也只能占一列，以免后续跳转错行。
            let _ = writeln!(out, "{prefix}{}", single_line(&text));
            targets.push(Some(SearchEditorTarget {
                path: file.path.clone(),
                line: Some(line),
                text_col: full.then_some(prefix.len()),
            }));
        }
    }
    (out, targets)
}

/// 复制或导出位置列表时单个文件的字节上限，以及一次操作读取原文的字节上限。
pub(in crate::app::workspace) const EXPORT_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
pub(in crate::app::workspace) const EXPORT_MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024;

/// 生成搜索结果标签页的标题：把多行查询压为单行，并在过长时截断。
fn search_editor_title(query: &str) -> String {
    const MAX_CHARS: usize = 24;
    let single = query.replace(['\r', '\n'], " ");
    let trimmed = single.trim();
    if trimmed.is_empty() {
        return t!("workspace-sidebar-search").to_owned();
    }
    let mut chars = trimmed.chars();
    let short: String = chars.by_ref().take(MAX_CHARS).collect();
    let shown = if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    };
    t!("workspace-search-editor-title", query = shown)
}

#[cfg(test)]
#[test]
fn export_keeps_the_end_of_a_long_line_in_an_open_log() {
    use std::io::Write;

    // 直接用大文件存储打开一行，避免构造超过大文件阈值的日志。
    let text = format!("{}\rERROR", "x".repeat(winc_core::text::MAX_LINE_BYTES));
    let mut file = tempfile::tempfile().unwrap();
    writeln!(file, "{text}").unwrap();
    let log = winc_editor::LargeText::open(file).unwrap();
    let mut result = ExportFile {
        path: "app.log".into(),
        relative: "app.log".into(),
        source: Source::Document(Content::Large(Box::new(log))),
        lines: vec![ExportLine {
            line: 0,
            text: "… ERROR".into(),
            full: false,
        }],
    };
    let mut budget = text.len();
    result.read(&mut budget, &|| false);
    assert_eq!(result.lines[0].text, text);
    let (shown, targets) = format_files(vec![result], String::new());
    assert!(shown.ends_with("↵ERROR\n"));
    assert_eq!(ropey::Rope::from_str(&shown).len_lines(), targets.len() + 1);
}
