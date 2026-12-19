//! 程序数据目录。
//!
//! 配置放在 exe 旁边的 `Data` 文件夹里，这样整个程序是自包含的：拷贝、备份、
//! 换机器都只涉及一个目录。
//!
//! 代价是程序必须放在可写位置。`Program Files` 这类受保护目录下写不进去，
//! 此时会退回 `%LOCALAPPDATA%\Data`，并且界面上的保存错误会如实提示用户。

use std::path::PathBuf;

/// exe 同目录下的数据文件夹名。
const DATA_DIR_NAME: &str = "Data";

/// 数据目录。优先 exe 旁边的 `Data`；不可写时退回 `%LOCALAPPDATA%\Data`。
pub fn data_dir() -> Option<PathBuf> {
    if let Some(dir) = beside_exe() {
        if ensure_writable(&dir) {
            return Some(dir);
        }
    }
    fallback_dir()
}

fn beside_exe() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(|p| p.join(DATA_DIR_NAME))
}

fn fallback_dir() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    let dir = base.join(DATA_DIR_NAME);
    ensure_writable(&dir).then_some(dir)
}

/// 目录存在且能写入。新建目录也算可写。
fn ensure_writable(dir: &PathBuf) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    // 真正试探一次写入：只检查权限位在 Windows 上不可靠
    let probe = dir.join(".write-test");
    match std::fs::write(&probe, b"") {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}
