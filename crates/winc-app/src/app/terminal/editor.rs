//! 编辑器到终端：在终端中打开一个目录、把文件拖进终端插入路径、把选中的代码发到终端执行
//! （⌃⇧↩）。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use winc_backend::{Target, remote};
use winc_core::Lines;
use winc_i18n::t;
use winc_pty::input;
use winc_pty::protocol::Modes;

use super::upload::{MAX_UPLOAD, Payload, paste_text, too_large, upload};
use super::{App, Focus, HeldInput, TermTab, UserEvent, bytes_path, os_bytes};
use crate::app::NoticeKind;

/// 向终端写入括号粘贴的代码后，延后写入回车的间隔（30 ms，取自调参；见
/// [`statement::PythonInput`]）。
///
/// Python 3.14 交互式解释器在同一轮输入读取中会将紧接粘贴结束序列到达的回车并入粘贴内容；
/// 该间隔足以让解释器先读完粘贴序列，同时不产生可察觉的执行延迟。
const PASTE_SETTLE: Duration = Duration::from_millis(30);

/// 返回拖到或粘贴到终端中的文件 `path` 的文字：该文件在所在主机上的路径，按需加引号。
///
/// Windows 本机的路径，以及用 cmd 或 PowerShell 登录的 Windows 主机上的路径，按 Windows 命令行的
/// 规则加双引号（[`windows_quote`]），其余按 shell 的规则加单引号（[`shell_quote`]）。
pub(super) fn path_text(path: &Path) -> String {
    let native = winc_backend::host_text(path);
    let windows = match winc_backend::locate(path) {
        Some(at) => remote::host(&at.target).is_some_and(|host| !host.posix_shell()),
        None => cfg!(windows),
    };
    if windows {
        windows_quote(&native)
    } else {
        shell_quote(Path::new(&native))
    }
}

/// 只把接收端所在发行版的路径换成 Linux 路径。跨发行版时，资源管理器的 UNC 路径保留完整地址，
/// 文件树的虚拟路径不能直接交给另一台主机。
fn dropped_path(path: &Path, tab: &TermTab) -> Option<String> {
    let quoted = match (tab.wsl_distro(), winc_backend::locate(path)) {
        (Some(distro), Some(at)) => {
            if !at.target.distro()?.eq_ignore_ascii_case(distro) {
                return None;
            }
            shell_quote(Path::new(std::str::from_utf8(&at.path).ok()?))
        }
        (Some(distro), None) => match winc_editor::wsl::locate(path) {
            Some(file) if file.distro.eq_ignore_ascii_case(distro) => {
                shell_quote(Path::new(&file.path))
            }
            _ => shell_quote(path),
        },
        (None, Some(at)) if at.target.distro().is_some() => {
            if tab.remote_target.is_some() {
                return None;
            }
            path_text(&crate::app::remote::mounts::wsl_share(&at)?)
        }
        (None, _) => path_text(path),
    };
    Some(quoted)
}

/// 拖到远端终端的一项内容：目标主机上已有的路径文本（加好引号），或要先传到目标主机的文件。
enum DropItem {
    Text(String),
    Upload(PathBuf),
}

/// 编码拖到终端的各个路径（已加引号）：每个路径后跟一个空格；程序开启括号粘贴时，每个路径
/// 各作为一次独立的括号粘贴（空格在括号内末尾：shell 拼接后路径之间仍有空格分隔，而按单个路径
/// 解析一次粘贴的程序会忽略首尾空白，能把多张图片各自识别为一张附件）。
fn drop_input_bytes(texts: &[String], modes: Modes) -> Vec<u8> {
    let mut bytes = Vec::new();
    for text in texts {
        let mut item = String::with_capacity(text.len() + 1);
        item.push_str(text);
        item.push(' ');
        input::paste(&item, modes, &mut bytes);
    }
    bytes
}

/// 给 Windows 命令行用的路径：只有字母、数字和 `\ / : . _ -` 时原样，否则用双引号包起来。
///
/// Windows 的文件名中不能有 `"`，引号内不需要转义。
fn windows_quote(path: &str) -> String {
    let safe = |c: char| c.is_alphanumeric() || matches!(c, '\\' | '/' | ':' | '.' | '_' | '-');
    if !path.is_empty() && path.chars().all(safe) {
        path.to_owned()
    } else {
        format!("\"{path}\"")
    }
}

/// 字符 `c` 在 shell 中是否不需要引号。
pub(crate) fn shell_safe(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(
            c,
            '/' | '.' | '_' | '-' | '+' | ',' | ':' | '@' | '%' | '=' | '~'
        )
}

/// 给 shell 用的路径：只有安全的字符（[`shell_safe`]）时原样，否则用单引号包起来（里面的
/// 单引号写成 `'\''`）。
pub(crate) fn shell_quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    if !text.is_empty() && text.chars().all(shell_safe) {
        return text.into_owned();
    }
    winc_pty::scripts::single_quoted(&text)
}

impl App {
    /// 模块开着时「在终端中打开」用内置的终端：在 `dir` 新建一个标签。
    ///
    /// 返回是否处理了。
    pub(crate) fn open_in_builtin_terminal(&mut self, dir: &Path) -> bool {
        if !self.terminal_enabled() {
            return false;
        }
        self.new_terminal_tab_in(os_bytes(dir.as_os_str()));
        true
    }

    /// 拖动的文件在 `(x, y)` 松手时所落入的终端栏，包括编辑区中的终端。该栏有终端标签时返回
    /// 栏序号。
    pub(in crate::app) fn terminal_drop_group(&self, x: f32, y: f32) -> Option<usize> {
        self.terminal_group_at(x, y)
            .filter(|&at| !self.terminal.group_tabs(at).is_empty())
    }

    /// 文件拖到了第 `group` 个终端栏（见 [`Self::terminal_drop_group`]）的 `(x, y)` 处：改用该处的
    /// 窗格，在光标处插入加好引号的各个路径，每个路径后面跟一个空格（程序开启了括号粘贴时，
    /// 每个路径各作为一次独立的括号粘贴发送，支持把单张图片识别为附件的终端程序）。
    ///
    /// 程序在本机或在 WSL 中时，路径按程序所在的环境换算（[`dropped_path`]）；在非 WSL 的远端
    /// 主机上时，目标主机上的文件直接插入其远端路径，本机或其他主机上的文件先传到目标主机的
    /// 缓存目录（[`upload`]），传好后再把那里的路径发给程序（与粘贴文件相同）。任一路径含控制
    /// 字符时不插入。
    pub(in crate::app) fn drop_paths_on_terminal(
        &mut self,
        group: usize,
        x: f32,
        y: f32,
        paths: &[PathBuf],
    ) {
        // 同一栏里的窗格也可以连接不同的主机。先选中落点，再取实际接收输入的终端。
        self.focus_terminal_group(group);
        if self.terminal.group_at != group {
            return;
        }
        self.focus_terminal_pane_at(x, y);

        let mut items = Vec::new();
        let mut folders = Vec::new();
        let upload_target = {
            let Some(tab) = self.terminal.tab() else {
                return;
            };
            // WSL 能经共享路径直接读取本机文件（见 dropped_path），无需上传；其余远端标签
            // 优先取当前目录所在的主机，与粘贴时的目标（见 paste::Destination）一致。
            let remote: Option<Target> = if tab.wsl_distro().is_some() {
                None
            } else {
                winc_backend::locate(&bytes_path(&tab.cwd))
                    .map(|at| at.target)
                    .or_else(|| tab.remote_target.clone())
                    .filter(|target| target.distro().is_none())
            };
            for path in paths {
                match &remote {
                    None => {
                        let Some(quoted) = dropped_path(path, tab) else {
                            return;
                        };
                        items.push(DropItem::Text(quoted));
                    }
                    Some(target) => {
                        if winc_backend::locate(path).is_some_and(|at| &at.target == target) {
                            items.push(DropItem::Text(path_text(path)));
                        } else if winc_backend::fs::is_dir(path) {
                            folders.push(winc_editor::display_name(path).into_owned());
                        } else {
                            items.push(DropItem::Upload(path.clone()));
                        }
                    }
                }
            }
            remote
        };
        if items
            .iter()
            .any(|item| matches!(item, DropItem::Text(text) if text.contains(char::is_control)))
        {
            return;
        };
        if !folders.is_empty() {
            self.notify(
                NoticeKind::Warning,
                t!("terminal-drop-folder", name = folders.join(", ")),
            );
        }
        if items.is_empty() {
            return;
        }

        let needs_upload = items.iter().any(|item| matches!(item, DropItem::Upload(_)));
        let Some(target) = upload_target.filter(|_| needs_upload) else {
            let texts: Vec<String> = items
                .into_iter()
                .filter_map(|item| match item {
                    DropItem::Text(text) => Some(text),
                    DropItem::Upload(_) => None,
                })
                .collect();
            self.send_terminal_drop(&texts);
            return;
        };

        let total = items
            .iter()
            .map(|item| match item {
                DropItem::Upload(path) => {
                    winc_backend::fs::metadata(path).map_or(0, |meta| meta.len)
                }
                DropItem::Text(_) => 0,
            })
            .sum::<u64>();
        if total > MAX_UPLOAD {
            self.notify(NoticeKind::Warning, too_large(total));
            return;
        }

        let Some(id) = self.terminal.tab().map(|tab| tab.id) else {
            return;
        };
        let host = target.as_str().to_owned();
        let task = move || -> Result<Vec<String>, String> {
            let files: Vec<PathBuf> = (items.iter())
                .filter_map(|item| match item {
                    DropItem::Upload(path) => Some(path.clone()),
                    DropItem::Text(_) => None,
                })
                .collect();
            let mut uploaded =
                (upload(&target, Payload::Files(files)).map_err(|e| e.to_string())?).into_iter();
            let texts = (items.into_iter())
                .map(|item| match item {
                    DropItem::Text(text) => text,
                    DropItem::Upload(_) => (uploaded.next())
                        .map(|path| paste_text(std::slice::from_ref(&path)))
                        .unwrap_or_default(),
                })
                .collect();
            Ok(texts)
        };
        match self.link.proxy.clone() {
            Some(proxy) => {
                self.flash(t!("terminal-drop-upload-started", host = host));
                winc_editor::background::spawn_blocking(move || {
                    let _ = proxy.send_event(UserEvent::TerminalDropUploaded(id, task()));
                });
            }
            None => {
                let result = winc_backend::remote::allow_blocking(task);
                self.terminal_drop_uploaded(id, result);
            }
        }
    }

    /// 拖到远端终端的文件已传到目标主机（[`App::drop_paths_on_terminal`]）：该标签仍是正在看的
    /// 标签时，把每个远端路径作为一次括号粘贴发给它；否则提示文件已传到了哪里。失败时说明原因。
    pub(crate) fn terminal_drop_uploaded(&mut self, id: u16, result: Result<Vec<String>, String>) {
        let texts = match result {
            Ok(texts) => texts,
            Err(error) => {
                self.notify(
                    NoticeKind::Error,
                    t!("terminal-drop-upload-failed", error = error),
                );
                return;
            }
        };
        if self.terminal.tab().is_some_and(|tab| tab.id == id) {
            self.send_terminal_drop(&texts);
        } else {
            self.notify(
                NoticeKind::Done,
                t!("terminal-upload-elsewhere", path = texts.join(" ")),
            );
        }
    }

    /// 把拖入得到的各个路径文本（已加引号）写入正在看的终端：每个路径后跟一个空格，程序开启
    /// 括号粘贴时各包成一次括号粘贴（内部末尾带空格：连续多次粘贴之间在 shell 里仍有空格分隔，
    /// 而按单路径解析粘贴内容的程序会忽略首尾空白）。
    fn send_terminal_drop(&mut self, texts: &[String]) {
        let Some(id) = self.terminal.tab().map(|tab| tab.id) else {
            return;
        };
        let modes = self.terminal.tab().map_or_else(Modes::default, |t| t.modes);
        let bytes = drop_input_bytes(texts, modes);
        if self.terminal_input_to(id, &bytes) {
            self.set_focus(Focus::Terminal);
        }
        self.request_redraw();
    }

    /// ⌃⇧↩：把编辑区选中的代码发到正在看的终端执行，见 [`Self::run_in_terminal`]。
    ///
    /// 没有选中文字时发送光标所在的一条语句（括号闭合为止，Python 还包括缩进的块），发送后
    /// 光标移到下一条语句，可以接着逐条运行。
    pub(in crate::app) fn send_to_terminal(&mut self) {
        let Some(doc) = self.editor.active() else {
            return;
        };
        let python = doc.highlighter.language().id == "python";
        let content = doc.text();
        let count = content.line_count();
        let line_text = |n: usize| {
            let span = (n < count).then(|| content.line_span(n))?;
            let text = doc.text_range(span.start, span.end)?;
            Some(text.trim_end_matches(['\n', '\r']).to_owned())
        };
        let selection = doc.selection;
        let (range, next) = if selection.is_empty() {
            // 没有选中文字：发送光标所在的一条语句，光标移到下一条语句。
            let lines = statement::statement(line_text, content.line_of(selection.head), python);
            let next = statement::next_code_line(line_text, lines.end);
            let start = content.line_span(lines.start).start;
            let end = content.line_span(lines.end.max(lines.start + 1) - 1).end;
            (start..end, next)
        } else {
            (selection.range(), None)
        };
        let Some(code) = doc.text_range(range.start, range.end) else {
            return;
        };
        if let Some(next) = next {
            let start = content.line_span(next).start;
            let indent =
                line_text(next).map_or(0, |l| l.chars().take_while(|c| c.is_whitespace()).count());
            if let Some(doc) = self.editor.active_mut() {
                doc.collapse_selections();
                doc.selection = winc_core::Selection::point(start + indent);
            }
            self.ensure_caret_visible();
        }
        self.run_in_terminal(&code, python);
    }

    /// 把代码 `text` 发到正在看的终端执行（⌃⇧↩）。
    /// `python` 为真时按 Python 交互式解释器的规则输入（见 [`statement::python_bytes`]）。
    ///
    /// 多行的在 shell 开着括号粘贴时整段粘进去再回车，不会一行一行地执行到一半。还没有终端时
    /// 新建一个，正在看的是已退出的运行标签时改用空闲的 shell 或新建一个。焦点留在原处。
    pub(in crate::app) fn run_in_terminal(&mut self, text: &str, python: bool) {
        self.send_code_to_terminal(text, python, false);
    }

    /// 把 Shell 命令 `text` 发到空闲的 shell 终端执行（如 Markdown 预览中代码块的运行按钮）。
    ///
    /// 当前活动终端正在运行前台程序（如 Agent、TUI、任务终端），或者没有显示且位于其他主机时，
    /// 不向其输入，而是优先切换到同组中位于打开的目录所在主机的空闲 shell 标签，没有时新建一个
    /// 终端标签来执行。
    pub(in crate::app) fn run_shell_in_terminal(&mut self, text: &str) {
        self.send_code_to_terminal(text, false, true);
    }

    fn send_code_to_terminal(&mut self, text: &str, python: bool, need_idle_shell: bool) {
        if !self.terminal_enabled() {
            self.flash(winc_i18n::t!("terminal-module-disabled"));
            return;
        }
        // 前一次发送的代码若有尚未写入的回车，先一并写出，避免本次输入插在其前。
        self.flush_held_terminal_input();
        let text = text.trim_end_matches(['\n', '\r']);
        if text.trim().is_empty() {
            return;
        }
        let encode = |modes: Modes| {
            let mut bytes = Vec::new();
            let mut later = Vec::new();
            if python {
                let input = statement::python_bytes(text, modes);
                (bytes, later) = (input.now, input.later);
            } else if text.contains('\n') {
                input::paste(text, modes, &mut bytes);
                bytes.push(b'\r');
            } else {
                bytes.extend_from_slice(text.as_bytes());
                bytes.push(b'\r');
            }
            (bytes, later)
        };

        let focus = self.focus;
        // 命令属于打开的目录，不切换到其他主机上的终端。
        let host = self.open_folder_host();
        let shown = self.terminal.group_shown(self.terminal.group_at);
        let crashed = self.terminal.crashed;
        let unusable = self.terminal.tab().is_some_and(|tab| {
            // 已退出的运行标签重新启动的是它的程序，不是 shell。
            let finished = !crashed && tab.ended.is_some() && tab.run.is_some();
            let busy = !crashed && tab.ended.is_none() && !tab_is_idle_shell(tab);
            finished || need_idle_shell && (busy || !shown && tab.remote_target != host)
        });
        if unusable {
            let idle = (self.terminal.tabs.iter())
                .position(|tab| tab.remote_target == host && tab_is_idle_shell(tab));
            if let Some(idle) = idle {
                self.activate_terminal_tab(idle);
            } else {
                let (bytes, _) = encode(Modes::default());
                self.terminal.pending_input = Some(bytes);
                self.new_terminal_tab();
                self.set_focus(focus);
                self.request_redraw();
                return;
            }
        }

        let dead =
            self.terminal.crashed || self.terminal.tab().is_some_and(|tab| tab.ended.is_some());
        let modes = match dead || self.terminal.tabs.is_empty() {
            true => Modes::default(),
            false => self.terminal.tab().map_or_else(Modes::default, |t| t.modes),
        };
        let (bytes, later) = encode(modes);

        // shell 已退出、伪终端已断开或辅助进程已中止：重启终端，代码留待辅助进程就绪后写入。
        if self.terminal.tabs.is_empty() {
            self.terminal.pending_input = Some(bytes);
            self.new_terminal_tab();
        } else {
            let dock = self.terminal.group_dock(self.terminal.group_at);
            self.reveal_terminal_dock(dock);
            self.set_dock_open(dock, true);
            self.relayout();
            if self.terminal_restart_needs_confirm() {
                // 不替用户结束还可能在运行的程序：说明原因，由用户自己重新启动。
                self.flash(winc_i18n::t!("terminal-disconnected"));
            } else if dead {
                self.terminal.pending_input = Some(bytes);
                self.restart_terminal_tab();
            } else {
                self.terminal_input(bytes);
                self.hold_terminal_input(later);
            }
        }
        self.set_focus(focus);
        self.request_redraw();
    }

    /// 将 `bytes` 登记为当前活动终端的延后输入。
    fn hold_terminal_input(&mut self, bytes: Vec<u8>) {
        let t = &mut self.terminal;
        if let (false, Some(tab)) = (bytes.is_empty(), t.tabs.get(t.active)) {
            let due = Instant::now() + PASTE_SETTLE;
            t.held_input = Some(HeldInput {
                tab: tab.id,
                due,
                bytes,
            });
        }
    }

    /// 立即写出已登记的延后终端输入。
    pub(super) fn flush_held_terminal_input(&mut self) {
        if let Some(held) = self.terminal.held_input.take() {
            self.terminal.write_input(held.tab, &held.bytes);
        }
    }

    /// 在到达预定时刻时写出延后的终端输入；尚未到期时返回唤醒时刻。
    pub(in crate::app) fn terminal_held_input_tick(&mut self, now: Instant) -> Option<Instant> {
        let due = self.terminal.held_input.as_ref()?.due;
        if now < due {
            return Some(due);
        }
        self.flush_held_terminal_input();
        None
    }
}

/// 终端标签是否处于空闲的交互式 shell（无前台程序且未进入 TUI 交互模式）。
fn tab_is_idle_shell(tab: &TermTab) -> bool {
    tab.is_plain_shell() && tab.busy().is_none()
}

mod statement;

#[cfg(test)]
mod tests;
