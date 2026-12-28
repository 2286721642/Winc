//! 按范围读取文件，以及以局部改动保存文件页面。

use super::*;

/// 要读取的起点和字节数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::plugins::code) struct Range {
    offset: u64,
    length: usize,
}

/// 局部改动所依据的文件及其磁盘版本。
type Source = (PathBuf, DiskVersion);

/// 写入文件的内容。
#[derive(Clone, Copy)]
pub(super) enum Data<'a> {
    /// 完整内容。
    Whole(&'a [u8]),
    /// 对给出的文件及其版本所作的局部改动。
    Patched(&'a [fs::Patch], (&'a Path, fs::Metadata)),
}

impl Data<'_> {
    /// 目标的版本为 `meta` 时写入 `path`。
    pub(super) fn publish(
        self,
        path: &Path,
        meta: &mut Option<fs::Metadata>,
        protected: &[PathBuf],
        access: &fs::FileAccess<'_>,
    ) -> std::io::Result<Vec<u8>> {
        match self {
            Self::Whole(bytes) => access.write_excluding(path, bytes, Some(meta), protected),
            Self::Patched(edits, source) => access
                .patch_checked(path, source, edits, meta, protected)
                .map(|()| Vec::new()),
        }
    }
}

/// 读取 `winc/readFile` 的 `range` 及读取的范围，未按范围读取时返回 `None`。
pub(super) fn range(params: &Json) -> Result<Option<Range>, Reason> {
    let bad = |field| Reason::BadParams {
        method: "winc/readFile",
        field,
    };
    match params.get("range") {
        None | Some(Json::Bool(false)) => return Ok(None),
        Some(Json::Bool(true)) if params.get("staged").is_none() => {}
        Some(_) => return Err(bad("range")),
    }
    let number =
        |field, min, max| messages::integer(params.get(field), min, max).ok_or_else(|| bad(field));
    Ok(Some(Range {
        offset: number("offset", 0.0, messages::MAX_INTEGER)?,
        length: number("length", 1.0, MAX_CHUNK as f64)? as usize,
    }))
}

/// 读取 `winc/writeFile` 的 `edits`：按起点排列、互不重叠的改动，须有保存凭据。
pub(super) fn patches(params: &Json, file: FileRef) -> Result<Request, Reason> {
    let bad = |field| Reason::BadParams {
        method: "winc/writeFile",
        field,
    };
    let others = ["text", "base64", "offset", "length"];
    if others.iter().any(|field| params.get(field).is_some()) {
        return Err(bad("edits"));
    }
    let token = params.get("saveToken").and_then(Json::as_str);
    let token = token.filter(|token| (1..=64).contains(&token.len()));
    let token = token.ok_or_else(|| bad("saveToken"))?.to_owned();
    let list = (params.get("edits").and_then(Json::as_array)).ok_or_else(|| bad("edits"))?;
    let (mut end, mut bytes) = (0, 0);
    let edits = list.iter().map(|edit| {
        let number = |field| messages::integer(edit.get(field), 0.0, messages::MAX_INTEGER);
        let (offset, length) = (number("offset")?, number("length")?);
        let data = base64::decode(edit.get("base64")?.as_str()?)?;
        bytes += data.len();
        if offset < end || bytes > PLUGIN_TEXT_LIMIT {
            return None;
        }
        end = offset.checked_add(length)?;
        Some(fs::Patch {
            offset,
            length,
            data,
        })
    });
    let edits = edits
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| bad("edits"))?;
    Ok(Request::Host(HostRequest::Patch(file, edits, token)))
}

impl PageFile {
    /// 读取文件页面或其他文件的一段。文件页面首次读取时记下磁盘版本，此后版本不同时，`rebase`
    /// 为真则换成新版本并在应答中注明，否则返回冲突。
    pub(super) fn range(
        &self,
        path: &Path,
        range: Range,
        rebase: bool,
        access: &fs::FileAccess<'_>,
    ) -> Result<Json, Failure> {
        let read = || {
            let (data, seen) = access.read_range(path, range.offset, range.length)?;
            let mut changed = false;
            if let Some(disk) = &self.disk {
                let mut version = disk.lock().unwrap_or_else(PoisonError::into_inner);
                changed = version.metadata().is_some_and(|old| *old != seen);
                if !version.record_read(Some(seen), rebase) {
                    return Err(std::io::ErrorKind::AlreadyExists.into());
                }
            }
            Ok((data, seen.len, changed))
        };
        let (data, length, changed) = read().map_err(|error| self.failure(path, &error, false))?;
        Ok(Json::object([
            ("base64", Json::String(encode_base64(&data))),
            ("length", Json::Number(length as f64)),
            ("changed", Json::Bool(changed)),
        ]))
    }

    /// 以局部改动保存文件页面。
    pub(super) fn patch(
        &self,
        path: &Path,
        edits: &[fs::Patch],
        (source, disk): &Source,
        access: &fs::FileAccess<'_>,
    ) -> Result<Json, Failure> {
        let seen = (disk.lock().unwrap_or_else(PoisonError::into_inner))
            .metadata()
            .copied()
            .ok_or_else(|| (CONFLICT, t!("plugin-page-conflict").to_owned()))?;
        let data = Data::Patched(edits, (source, seen));
        self.complete(path, Some(data), access, None)?;
        Ok(Json::object([("written", Json::Bool(true))]))
    }
}

impl App {
    /// 保存凭据 `token` 所属的页面显示的文件及其磁盘版本，另存为时改动仍以这个文件为准。
    pub(super) fn patch_source(&self, plugin: &str, token: &str) -> Result<Source, Failure> {
        let plugins = self.plugins.as_ref().ok_or_else(denied)?;
        let pending = (plugins.code.saving.iter())
            .find(|p| p.plugin == plugin && p.holds(token))
            .ok_or_else(denied)?;
        let disk = (plugins.pages.get(pending.tab)).and_then(|page| page.disk.clone());
        Ok((pending.file.clone(), disk.ok_or_else(denied)?))
    }

    /// 标签 `tab` 中的文件页面没有修改或正在放弃修改，读到新的磁盘版本时可以直接换用。
    pub(super) fn page_may_rebase(&self, tab: DocumentId) -> bool {
        let mut saving = self.plugins.iter().flat_map(|p| &p.code.saving);
        if saving.any(|p| p.tab == tab && p.destination().is_none()) {
            return true;
        }
        let clean = self.editor.document(tab).is_some_and(|doc| !doc.is_dirty());
        clean && !self.page_request_pending(tab)
    }
}
