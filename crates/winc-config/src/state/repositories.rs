//! 读写现场中的仓库列表改动，以及各仓库的收藏分支和日志主干分支。

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::json::Json;

/// 一组目录的仓库列表上，用户在自动查找的结果之外做的改动。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionRepositories {
    /// 手动添加的仓库的根目录，按添加的顺序：查找不到（层数之外、依赖目录里）时仍然列出。
    pub added: Vec<PathBuf>,
    /// 从列表中移除的仓库的根目录：查找、打开其中的文件时不再加入，直到再次手动添加。
    pub removed: Vec<PathBuf>,
}

impl SessionRepositories {
    /// 是否没有任何改动。
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

/// 读出现场 `s` 中的仓库改动；没有记录时为空。
pub(super) fn read_repositories(s: &BTreeMap<String, Json>) -> SessionRepositories {
    let Some(r) = s.get("repositories").and_then(Json::as_object) else {
        return SessionRepositories::default();
    };
    let paths = |key: &str| -> Vec<PathBuf> {
        let items = r.get(key).and_then(Json::as_array).into_iter().flatten();
        items.filter_map(Json::as_str).map(PathBuf::from).collect()
    };
    SessionRepositories {
        added: paths("added"),
        removed: paths("removed"),
    }
}

/// 返回仓库改动 `repositories` 在状态文件中的写法；没有改动时返回 `None`，不写这一项。
pub(super) fn repositories_json(repositories: &SessionRepositories) -> Option<Json> {
    if repositories.is_empty() {
        return None;
    }
    let paths = |list: &[PathBuf]| {
        let items = list
            .iter()
            .map(|p| Json::String(p.to_string_lossy().into_owned()));
        Json::Array(items.collect())
    };
    let mut fields = Vec::new();
    if !repositories.added.is_empty() {
        fields.push(("added", paths(&repositories.added)));
    }
    if !repositories.removed.is_empty() {
        fields.push(("removed", paths(&repositories.removed)));
    }
    Some(Json::object(fields))
}

/// 序列化分支标识：本地为 `"local:<name>"`，远程为 `"remote:<name>"`。
pub(super) fn format_branch_key(remote: bool, name: &str) -> String {
    let prefix = if remote { "remote:" } else { "local:" };
    format!("{prefix}{name}")
}

/// 解析 `"local:<name>"` 或 `"remote:<name>"` 分支标识；为空或格式不符时返回 `None`。
fn parse_branch_key(text: &str) -> Option<(bool, String)> {
    let (remote, name) = if let Some(name) = text.strip_prefix("remote:") {
        (true, name)
    } else {
        (false, text.strip_prefix("local:")?)
    };
    (!name.is_empty()).then(|| (remote, name.to_owned()))
}

/// 读取 `favoriteBranches`：每个仓库根目录对应一个字符串数组（`"local:<name>"` 或 `"remote:<name>"`）。
pub(super) fn favorite_branches(json: Option<&Json>) -> BTreeMap<PathBuf, Vec<(bool, String)>> {
    let Some(Json::Object(repos)) = json else {
        return BTreeMap::new();
    };
    repos
        .iter()
        .filter_map(|(repo, value)| {
            let items = value.as_array()?;
            let mut entries = Vec::new();
            for item in items {
                let Some(key) = item.as_str().and_then(parse_branch_key) else {
                    continue;
                };
                if !entries.contains(&key) {
                    entries.push(key);
                }
            }
            (!repo.is_empty() && !entries.is_empty()).then(|| (PathBuf::from(repo), entries))
        })
        .collect()
}

/// 读取 `logTrunkBranches`：每个仓库根目录对应一个分支标识（`"local:<name>"` 或 `"remote:<name>"`）。
pub(super) fn log_trunk_branches(json: Option<&Json>) -> BTreeMap<PathBuf, (bool, String)> {
    let Some(Json::Object(repos)) = json else {
        return BTreeMap::new();
    };
    repos
        .iter()
        .filter_map(|(repo, value)| {
            let key = value.as_str().and_then(parse_branch_key)?;
            (!repo.is_empty()).then(|| (PathBuf::from(repo), key))
        })
        .collect()
}
