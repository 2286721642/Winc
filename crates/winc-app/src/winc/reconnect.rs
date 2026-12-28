//! 共享 SSH 连接的断开。

use winc_backend::Target;

use super::{Shared, WindowKey};

impl Shared {
    /// 是否还有其他窗口使用该主机。目录快照在事件结束时刷新，需排除刚关闭目录的窗口。
    pub(crate) fn other_window_on(&self, target: &Target, except: Option<WindowKey>) -> bool {
        let root = winc_backend::virtual_path(target, b"/");
        // 附加目录与主目录必须位于同一主机，见 Workspace::add_folder。
        self.roots
            .borrow()
            .iter()
            .any(|(key, folder)| Some(*key) != except && folder.starts_with(&root))
    }
}
