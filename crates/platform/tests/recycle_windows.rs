//! Windows 回收站删除回归测试（真实回收站条目）。
//!
//! 背景一：`FailedOutputDelete::RecycleBin` 是默认设置（「删除到回收站」）。
//! 更早的实现在非 Unix 平台 `recycle_file` 恒返回 `false` → 走 `fs::remove_file` 分支 →
//! **永久删除**，用户以为能从回收站找回，实际不可恢复。
//!
//! 背景二：`SHFileOperationW(FO_DELETE | FOF_ALLOWUNDO)` 在**无法写入**
//! `\<卷\>\$Recycle.Bin\<用户 SID\>` 时（低完整性令牌、受限令牌、卷不支持回收站、
//! 条目超过配额……）会**静默降级为永久删除，并且仍然返回 0**、
//! `fAnyOperationsAborted = 0`、原路径消失。旧的成功判据
//! `result == 0 && !aborted && !exists` 因此会把永久删除记成「删除到回收站」。
//!
//! 本文件的断言就是验收口径：**声称成功就必须有回收站条目为证**；
//! 没有证据时必须返回 `false`（由引擎回退永久删除并如实记录）。
//! 两种环境（回收站可写 / 不可写）都通过，而旧实现会在不可写环境里失败。
//!
//! 真实资源用例默认跳过：需要 Windows 实机且显式设置
//! `FFMPEGFREEUI_RS_WINDOWS_RT_TESTS=1`（避免 CI/日常测试向真实回收站写条目）。

#![cfg(windows)]

use ffmpegfreeui_rs_platform::paths::{decode_recycle_metadata_path, recycle_to_trash};

/// 实机（真实回收站）用例开关：默认跳过，避免 CI/日常测试产生真实副作用。
fn runtime_tests_enabled() -> bool {
    std::env::var("FFMPEGFREEUI_RS_WINDOWS_RT_TESTS").as_deref() == Ok("1")
}

/// 唯一临时目录（避免与并发测试/其它进程冲突）。
fn temp_dir(tag: &str) -> std::path::PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "ffmpegfreeui-rs-recycle-{tag}-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("创建临时目录");
    dir
}

/// 文件所在卷的根（测试只用到盘符根，如 `C:\`）。
fn volume_root(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let text = path.to_string_lossy().to_string();
    if text.len() >= 2 && text.as_bytes()[1] == b':' {
        return Some(std::path::PathBuf::from(format!("{}:\\", &text[..1])));
    }
    None
}

/// 独立于平台实现的回收站铁证：在 `\<卷\>\$Recycle.Bin\*` 的所有可读 SID 子目录里，
/// 找 `$I` 元数据记录的原始路径是否等于本路径（用公开的解码函数，自证不自引）。
fn recycle_bin_has_metadata_for(path: &std::path::Path) -> bool {
    let Some(root) = volume_root(path) else {
        return false;
    };
    let bin_root = root.join("$Recycle.Bin");
    let Ok(sid_dirs) = std::fs::read_dir(&bin_root) else {
        return false;
    };
    let expected = path.to_string_lossy().to_lowercase();
    for sid_dir in sid_dirs.flatten() {
        let Ok(entries) = std::fs::read_dir(sid_dir.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("$I") {
                continue;
            }
            let Ok(bytes) = std::fs::read(entry.path()) else {
                continue;
            };
            if let Some(original) = decode_recycle_metadata_path(&bytes) {
                if original.to_lowercase() == expected {
                    return true;
                }
            }
        }
    }
    false
}

/// 当前令牌能否在回收站目录里创建文件（决定本机走「成功」还是「回退」分支）。
fn recycle_bin_writable(path: &std::path::Path) -> Option<bool> {
    let root = volume_root(path)?;
    let bin_root = root.join("$Recycle.Bin");
    let entries = std::fs::read_dir(bin_root).ok()?;
    for sid_dir in entries.flatten() {
        let probe = sid_dir.path().join("ffmpegfreeui-rs-write-probe.tmp");
        match std::fs::write(&probe, b"x") {
            Ok(()) => {
                let _ = std::fs::remove_file(&probe);
                return Some(true);
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(_) => continue,
        }
    }
    Some(false)
}

/// 核心回归：返回 `true` 必须有回收站条目为证；返回 `false` 时不得相反地存在条目。
#[test]
fn recycle_to_trash_reports_success_only_with_recycle_bin_entry() {
    if !runtime_tests_enabled() {
        eprintln!("跳过：真实回收站用例需 Windows 实机且设置 FFMPEGFREEUI_RS_WINDOWS_RT_TESTS=1");
        return;
    }
    let dir = temp_dir("ok");
    let file = dir.join("报废 输出 中文 名.mp4");
    std::fs::write(&file, vec![b'x'; 786_480]).expect("写临时文件");
    assert!(file.is_file(), "测试前置：文件应存在");

    let writable = recycle_bin_writable(&file);
    let recycled = recycle_to_trash(&file);
    eprintln!(
        "[recycle-windows] 回收站目录可写={writable:?}；recycle_to_trash={recycled}；原路径仍存在={}",
        file.exists()
    );

    if recycled {
        assert!(!file.exists(), "声称进入回收站后原路径不应再存在");
        assert!(
            recycle_bin_has_metadata_for(&file),
            "返回 true 就必须能在 $Recycle.Bin 的 $I 元数据里找到原路径（否则是把永久删除谎报成回收站）"
        );
    } else if file.exists() {
        // shell 没有删除（回收站不可用且未降级）：返回 false 正确，调用方会永久删除。
        std::fs::remove_file(&file).ok();
    } else {
        // shell 静默永久删除了：必须没有回收站条目，且我们确实返回了 false（未谎报）。
        assert!(
            !recycle_bin_has_metadata_for(&file),
            "返回 false 但回收站里确有条目：这是假阴性，会让正常回收退化成永久删除"
        );
        eprintln!(
            "[recycle-windows] 环境限制：本令牌无法写入回收站目录，shell32 静默永久删除；\
             回收站端口如实返回 false（引擎将记录「回收站不可用，已回退永久删除」）"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// 路径不存在时必须返回 `false`，不得伪装成功（调用方据此回退/决定是否清理）。
#[test]
fn recycle_to_trash_reports_false_for_missing_path() {
    let dir = temp_dir("missing");
    let file = dir.join("不存在.mp4");
    assert!(
        !recycle_to_trash(&file),
        "路径不存在时必须返回 false（调用方据此回退），不得伪装成功"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 目录也能进回收站（`should_cleanup_failed_output` 目前只清理 `.mp4` 文件，
/// 但回收站端口本身按 `SHFileOperationW` 语义支持目录；这里防止实现退化成只处理文件）。
#[test]
fn recycle_to_trash_handles_directory_without_false_success() {
    if !runtime_tests_enabled() {
        eprintln!("跳过：真实回收站用例需 Windows 实机且设置 FFMPEGFREEUI_RS_WINDOWS_RT_TESTS=1");
        return;
    }
    let dir = temp_dir("dir");
    let target = dir.join("报废 目录");
    std::fs::create_dir_all(&target).expect("创建子目录");
    std::fs::write(target.join("残留.bin"), b"x").expect("写文件");

    let recycled = recycle_to_trash(&target);
    eprintln!("[recycle-windows] 目录：recycle_to_trash={recycled}");
    if recycled {
        assert!(!target.exists(), "目录进回收站后原路径不应再存在");
    } else if target.exists() {
        let _ = std::fs::remove_dir_all(&target);
    } else {
        assert!(
            !recycle_bin_has_metadata_for(&target),
            "返回 false 但目录确有回收站条目：假阴性"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
