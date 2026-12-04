//! Bounded reads for user-selected tool input files.
use std::{io::Read, path::Path};

pub(crate) fn read_file(path: &Path, limit: usize) -> Result<(String, Vec<u8>), String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("文件名无效 / Invalid filename")?
        .to_owned();
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // A selected path can be replaced after selection. Avoid hanging a worker
    // when it is replaced by a FIFO; descriptor metadata is checked below.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|_| "无法打开文件 / Could not open file")?;
    let info = file
        .metadata()
        .map_err(|_| "无法读取文件信息 / Could not inspect file")?;
    if !info.is_file() || info.len() > limit as u64 {
        return Err("文件无效或超过大小限制 / Invalid file or exceeds size limit".into());
    }
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "无法读取文件 / Could not read file")?;
    if bytes.is_empty() || bytes.len() > limit {
        return Err("文件为空或超过大小限制 / File is empty or exceeds size limit".into());
    }
    Ok((name, bytes))
}
