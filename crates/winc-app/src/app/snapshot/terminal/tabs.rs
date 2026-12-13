//! 竖向终端标签的布局、滚动与拖动，及终端内容区域的隔离。

use super::*;

/// 打开第一个目录时只替换没有输入过内容的终端，用过的保留。
#[test]
fn opening_the_first_folder_keeps_used_terminals() {
    let dir = sample_folder("terminal-first-folder");
    for typed in [false, true] {
        let mut app = blank_app(false);
        show_terminal(&mut app, "");
        let id = app.terminal.tabs[0].id;
        app.terminal.tabs[0].typed = typed;
        app.open_path(&dir);
        let kept = app.terminal.all_tabs().any(|tab| tab.id == id);
        assert_eq!(kept, typed, "typed = {typed}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 关闭窗口（不退出应用）时结束窗口中的终端：Dock 点回来是干净的开始页，打开别的目录时
/// 不会留下上一个目录的终端。
#[cfg(target_os = "macos")]
#[test]
fn closing_the_window_ends_its_terminals() {
    let first = sample_folder("terminal-closed-window-first");
    let second = sample_folder("terminal-closed-window-second");
    let mut app = blank_app(false);
    show_terminal(&mut app, "");
    let id = app.terminal.tabs[0].id;
    app.terminal.tabs[0].typed = true;
    app.open_path(&first);
    assert_eq!(app.editor.root(), Some(first.as_path()));
    assert!(app.terminal.all_tabs().any(|tab| tab.id == id));
    app.request_close_window();
    assert_eq!(app.terminal.tab_count(), 0, "关闭窗口后终端应已结束");
    app.show_window();
    assert_eq!(
        app.terminal.want.len(),
        1,
        "面板展开时窗口回来应自动开一个终端"
    );
    app.open_path(&second);
    assert_eq!(app.editor.root(), Some(second.as_path()));
    assert!(
        !app.terminal.all_tabs().any(|tab| tab.id == id),
        "上一个目录的终端应已关闭"
    );
    let _ = std::fs::remove_dir_all(&first);
    let _ = std::fs::remove_dir_all(&second);
}
