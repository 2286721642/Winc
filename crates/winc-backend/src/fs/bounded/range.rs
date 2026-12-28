//! 按范围读取文件，以及用少量改动生成完整的新内容。

use super::*;

/// 用 `data` 替换原文件从 `offset` 起的 `length` 字节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    /// 在原文件中的起点。
    pub offset: u64,
    /// 替换掉的字节数。
    pub length: u64,
    /// 新的内容。
    pub data: Vec<u8>,
}

impl FileAccess<'_> {
    /// 读取从 `offset` 起至多 `len` 字节（不超过 1 MiB），返回数据和文件信息。
    ///
    /// # Errors
    ///
    /// 目标越界、读取期间文件有变化、读取失败、超时或取消时返回错误。
    pub fn read_range(
        &self,
        path: &Path,
        offset: u64,
        len: usize,
    ) -> io::Result<(Vec<u8>, Metadata)> {
        self.check()?;
        let len = len.min(crate::remote::MAX_READ as usize);
        if crate::is_remote(path) {
            return self
                .session
                .ok_or(io::ErrorKind::NotConnected)?
                .read_range(path, self, offset, len as u32);
        }
        let mut version = None;
        let write = None::<fn(&mut dyn io::Write) -> io::Result<()>>;
        let range = Some((offset, len));
        let data = self.local(path, write, Some(&mut version), &[], None, range)?;
        Ok((data, version.ok_or(io::ErrorKind::NotFound)?))
    }

    /// 对 `source` 的内容应用 `patches` 后原子保存到 `path`。`patches` 按起点排列，互不重叠。
    /// `source` 的文件信息须等于 `seen`，`version` 为 `path` 应有的版本。
    ///
    /// # Errors
    ///
    /// 改动超出文件、文件版本不符、传输失败或写入失败时返回错误，目标文件保持不变。
    pub fn patch_checked(
        &self,
        path: &Path,
        (source, seen): (&Path, Metadata),
        patches: &[Patch],
        version: &mut Option<Metadata>,
        protected: &[PathBuf],
    ) -> io::Result<()> {
        let mut length = seen.len;
        let mut end = 0;
        for patch in patches {
            let next = patch.offset.checked_add(patch.length);
            let next = next.filter(|&next| patch.offset >= end && next <= seen.len);
            end = next.ok_or(io::ErrorKind::InvalidInput)?;
            length = length - patch.length + patch.data.len() as u64;
        }
        let length = usize::try_from(length).map_err(|_| io::ErrorKind::FileTooLarge)?;
        let mut content = Patched {
            access: self,
            source,
            seen,
            patches,
            offset: 0,
            part: io::Cursor::default(),
        };
        self.write_from_checked(path, &mut content, length, version, protected)
    }
}

/// 依次给出原文件中未改动的部分和各处新内容。
struct Patched<'a> {
    access: &'a FileAccess<'a>,
    source: &'a Path,
    seen: Metadata,
    /// 尚未给出的改动。
    patches: &'a [Patch],
    /// 原文件中下一个要读取的位置。
    offset: u64,
    part: io::Cursor<std::borrow::Cow<'a, [u8]>>,
}

impl Read for Patched<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let count = self.part.read(buf)?;
            if count > 0 || buf.is_empty() {
                return Ok(count);
            }
            let end = self.patches.first().map_or(self.seen.len, |p| p.offset);
            if self.offset < end {
                let len = usize::try_from(end - self.offset).unwrap_or(usize::MAX);
                let (data, now) = self.access.read_range(self.source, self.offset, len)?;
                if now != self.seen || data.is_empty() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                self.offset += data.len() as u64;
                self.part = io::Cursor::new(data.into());
            } else if let Some((patch, rest)) = self.patches.split_first() {
                self.offset += patch.length;
                self.patches = rest;
                self.part = io::Cursor::new(patch.data.as_slice().into());
            } else {
                return Ok(0);
            }
        }
    }
}

/// 局部保存只替换给出的范围，文件已被改动或范围超出文件时不写入。
#[cfg(test)]
#[test]
fn patched_save_replaces_ranges_and_refuses_changed_files() {
    let base = std::env::temp_dir().join(format!("winc-patched-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let file = base.join("file");
    std::fs::write(&file, b"0123456789").unwrap();
    let access = FileAccess {
        root: Some(&base),
        limit: 64,
        deadline: Instant::now() + std::time::Duration::from_secs(10),
        session: None,
        cancelled: &|| false,
    };
    let patch = |offset, length, data: &[u8]| Patch {
        offset,
        length,
        data: data.to_vec(),
    };
    let (data, seen) = access.read_range(&file, 3, 4).unwrap();
    assert_eq!(data, b"3456");
    let mut version = Some(seen);
    let save = |patches: &[Patch], version: &mut _| {
        access.patch_checked(&file, (&file, seen), patches, version, &[])
    };
    assert!(save(&[patch(8, 3, b"x")], &mut version).is_err());
    let patches = [patch(0, 1, b"AB"), patch(4, 2, b""), patch(10, 0, b"Z")];
    save(&patches, &mut version).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"AB1236789Z");
    assert!(save(&patches, &mut version).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"AB1236789Z");
    std::fs::remove_dir_all(base).unwrap();
}
