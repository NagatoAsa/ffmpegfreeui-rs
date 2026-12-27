//! 输出根策略：引擎写路径的根内强制校验。
//!
//! Web 模式把媒体根经 [`EngineConfig::with_output_roots`](crate::queue::engine::EngineConfig::with_output_roots)
//! 交给引擎；桌面模式不设置（`None`）时行为完全不变。校验只针对引擎计算出的**最终输出**
//! （含自动命名、`output_location`/`runtime_use_output_location` 解析后的路径），不修改
//! 命名算法、不改写/迁移输出路径。
//!
//! 安全规则：
//! - 根必须是已存在的绝对目录，[`OutputRoots::new`] 构造时 canonicalize；
//! - 输出必须是绝对路径且父目录存在；父目录 canonicalize 后必须位于某个根之下
//!   （按路径组件前缀比较，`/media` 不会匹配 `/media2`）；
//! - 拒绝 `..` 逃逸到根外、父目录符号链接指向根外、已存在输出文件（符号链接）指向根外；
//! - 已存在输出文件会 canonicalize 后再校验并返回 canonical 输出；悬空符号链接等无法安全
//!   确认的情况一律拒绝（fail-closed）；
//! - 校验与真正写盘之间存在已知 TOCTOU 窗口（不新增目录/文件级锁，沿用调用方串行化）；
//! - 根配置无效时由引擎 fail-closed（所有输出拒绝并记录错误）。

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// 越界输出统一消息前缀（Web 错误 `output_out_of_root` 与任务日志共用）。
pub const OUTPUT_OUT_OF_ROOT_MESSAGE: &str = "输出路径不在允许的媒体根内";

/// 输出根校验失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputRootError {
    /// 输出位于所有允许根之外（父目录解析后越界）。
    OutsideRoot {
        /// 被拒绝的原始输出路径。
        path: PathBuf,
    },
    /// 输出父目录不存在或不是目录。
    ParentMissing {
        /// 被拒绝的原始输出路径。
        path: PathBuf,
    },
    /// 输出根配置无效（缺失/相对/非目录/无法规范化）。
    InvalidRoot {
        /// 无效的根路径（原始配置值）。
        path: PathBuf,
        /// 无效原因。
        reason: String,
    },
    /// 输出路径本身无效（空、相对、无文件名、无法确认等）。
    InvalidPath {
        /// 被拒绝的输出路径。
        path: PathBuf,
    },
}

impl fmt::Display for OutputRootError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutsideRoot { path } => {
                write!(
                    formatter,
                    "{OUTPUT_OUT_OF_ROOT_MESSAGE}：{}",
                    path.display()
                )
            }
            Self::ParentMissing { path } => write!(
                formatter,
                "{OUTPUT_OUT_OF_ROOT_MESSAGE}：{}（父目录不存在）",
                path.display()
            ),
            Self::InvalidRoot { path, reason } => write!(
                formatter,
                "{OUTPUT_OUT_OF_ROOT_MESSAGE}：{}（输出根无效：{reason}）",
                path.display()
            ),
            Self::InvalidPath { path } => write!(
                formatter,
                "{OUTPUT_OUT_OF_ROOT_MESSAGE}：{}（输出路径无效）",
                path.display()
            ),
        }
    }
}

impl std::error::Error for OutputRootError {}

/// 规范化后的允许输出根集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputRoots {
    roots: Vec<PathBuf>,
}

impl OutputRoots {
    /// 构造输出根集合：每个根必须是已存在的绝对目录，构造时 canonicalize。
    ///
    /// 任一根本身无效（缺失/相对/不是目录/无法规范化）即整体返回
    /// [`OutputRootError::InvalidRoot`]，不会静默跳过；空根集合可构造，此时所有输出都会被
    /// [`Self::validate_output`] 拒绝（fail-closed）。
    pub fn new(roots: impl IntoIterator<Item = PathBuf>) -> Result<Self, OutputRootError> {
        let mut canonical = Vec::new();
        for root in roots {
            if !root.is_absolute() {
                return Err(OutputRootError::InvalidRoot {
                    path: root,
                    reason: "输出根必须为绝对路径".to_owned(),
                });
            }
            let metadata = fs::metadata(&root).map_err(|error| OutputRootError::InvalidRoot {
                path: root.clone(),
                reason: format!("输出根必须为已存在的目录（{error}）"),
            })?;
            if !metadata.is_dir() {
                return Err(OutputRootError::InvalidRoot {
                    path: root,
                    reason: "输出根不是目录".to_owned(),
                });
            }
            let resolved =
                fs::canonicalize(&root).map_err(|error| OutputRootError::InvalidRoot {
                    path: root.clone(),
                    reason: format!("输出根无法规范化（{error}）"),
                })?;
            canonical.push(resolved);
        }
        Ok(Self { roots: canonical })
    }

    /// 规范化后的根列表（保持输入顺序）。
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// 校验一个最终输出路径，成功时返回 canonical 输出路径。
    ///
    /// - 空路径/相对路径/无文件名 → [`OutputRootError::InvalidPath`]；
    /// - 父目录不存在或不是目录 → [`OutputRootError::ParentMissing`]；
    /// - 父目录 canonicalize 后不在任何根内（含 `..` 逃逸、父目录符号链接指向根外）→
    ///   [`OutputRootError::OutsideRoot`]；
    /// - 输出文件已存在：canonicalize 后必须仍在根内（拒绝指向根外的文件符号链接）；
    ///   悬空符号链接/无法规范化 → [`OutputRootError::InvalidPath`]；
    /// - 输出文件不存在：返回 canonical 父目录 + 文件名（不创建任何目录/文件）。
    ///
    /// 校验只读文件系统，不创建/改写/删除任何文件。
    pub fn validate_output(&self, path: &Path) -> Result<PathBuf, OutputRootError> {
        if path.as_os_str().is_empty() {
            return Err(OutputRootError::InvalidPath {
                path: path.to_path_buf(),
            });
        }
        if !path.is_absolute() {
            return Err(OutputRootError::InvalidPath {
                path: path.to_path_buf(),
            });
        }
        // 用路径组件拆分父目录与文件名：最后一个组件必须是普通文件名（拒绝 `/root/.`、
        // `/root/..`、根路径等没有文件名的路径），并保留父目录中的 `.`/`..` 供
        // canonicalize 解析（`..` 逃逸由 canonicalize 后仍须位于根内来拒绝）。
        let mut components = path.components().collect::<Vec<_>>();
        let Some(Component::Normal(file_name)) = components.pop() else {
            return Err(OutputRootError::InvalidPath {
                path: path.to_path_buf(),
            });
        };
        let file_name = file_name.to_os_string();
        let mut parent = PathBuf::new();
        for component in &components {
            parent.push(component.as_os_str());
        }
        let canonical_parent = match fs::canonicalize(&parent) {
            Ok(parent) => parent,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Err(OutputRootError::ParentMissing {
                    path: path.to_path_buf(),
                });
            }
            Err(_) => {
                return Err(OutputRootError::InvalidPath {
                    path: path.to_path_buf(),
                });
            }
        };
        if !canonical_parent.is_dir() {
            return Err(OutputRootError::ParentMissing {
                path: path.to_path_buf(),
            });
        }
        if !self.contains(&canonical_parent) {
            return Err(OutputRootError::OutsideRoot {
                path: path.to_path_buf(),
            });
        }
        let candidate = canonical_parent.join(&file_name);
        match fs::symlink_metadata(&candidate) {
            Ok(_) => {
                // 已存在（普通文件或符号链接）：解析到真实目标并再次校验根内。
                let target =
                    fs::canonicalize(&candidate).map_err(|_| OutputRootError::InvalidPath {
                        path: path.to_path_buf(),
                    })?;
                if self.contains(&target) {
                    Ok(target)
                } else {
                    Err(OutputRootError::OutsideRoot {
                        path: path.to_path_buf(),
                    })
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if self.contains(&candidate) {
                    Ok(candidate)
                } else {
                    Err(OutputRootError::OutsideRoot {
                        path: path.to_path_buf(),
                    })
                }
            }
            Err(_) => Err(OutputRootError::InvalidPath {
                path: path.to_path_buf(),
            }),
        }
    }

    /// 路径是否位于某个根之下（按路径组件前缀比较，根已 canonicalize）。
    fn contains(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| path.starts_with(root))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-output-roots-{}-{tag}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建测试临时目录");
        dir
    }

    fn root_and_outside(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = temp_dir(tag);
        let root = base.join("media");
        let outside = base.join("outside");
        fs::create_dir_all(&root).expect("创建媒体根");
        fs::create_dir_all(&outside).expect("创建根外目录");
        (
            base,
            fs::canonicalize(&root).expect("规范化媒体根"),
            fs::canonicalize(&outside).expect("规范化根外目录"),
        )
    }

    fn roots(root: &Path) -> OutputRoots {
        OutputRoots::new(vec![root.to_path_buf()]).expect("构造输出根")
    }

    fn assert_root_error(error: &OutputRootError, expected_path: &Path) {
        let text = error.to_string();
        assert!(
            text.starts_with(OUTPUT_OUT_OF_ROOT_MESSAGE),
            "错误文本必须以根消息开头：{text}"
        );
        let expected = expected_path.to_string_lossy().into_owned();
        assert!(
            text.contains(&expected),
            "错误文本必须含路径 {expected}：{text}"
        );
    }

    #[test]
    fn validate_output_accepts_nonexistent_file_under_root() {
        let (base, root, _outside) = root_and_outside("accept-new");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).expect("创建子目录");
        let output = sub.join("new-output.mp4");
        assert!(!output.exists());
        let validated = roots(&root)
            .validate_output(&output)
            .expect("根内不存在的新文件应通过");
        assert_eq!(validated, sub.join("new-output.mp4"));
        assert!(!output.exists(), "校验不得创建输出文件");
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn validate_output_accepts_existing_file_under_root() {
        let (base, root, _outside) = root_and_outside("accept-existing");
        let output = root.join("existing.mp4");
        fs::write(&output, b"existing").expect("写已存在输出");
        let validated = roots(&root)
            .validate_output(&output)
            .expect("根内已存在文件应通过");
        assert_eq!(validated, root.join("existing.mp4"));
        assert_eq!(fs::read(&output).expect("仍可读"), b"existing");
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn validate_output_accepts_file_directly_under_root() {
        let (base, root, _outside) = root_and_outside("accept-direct");
        let output = root.join("direct.mp4");
        let validated = roots(&root)
            .validate_output(&output)
            .expect("根下直接文件应通过");
        assert_eq!(validated, output);
        assert!(!output.exists());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn validate_output_accepts_dotdot_staying_inside_root() {
        let (base, root, _outside) = root_and_outside("dotdot-inside");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).expect("创建子目录");
        let output = sub.join("..").join("inside.mp4");
        let validated = roots(&root)
            .validate_output(&output)
            .expect("根内 .. 不逃逸应通过");
        assert_eq!(validated, root.join("inside.mp4"));
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn validate_output_rejects_dotdot_escape() {
        let (base, root, outside) = root_and_outside("dotdot-escape");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).expect("创建子目录");
        let escape = sub.join("..").join("..").join("outside").join("out.mp4");
        let error = roots(&root)
            .validate_output(&escape)
            .expect_err(".. 逃逸到根外必须拒绝");
        match &error {
            OutputRootError::OutsideRoot { path } => assert_eq!(path, &escape),
            other => panic!("期望 OutsideRoot，实际 {other:?}"),
        }
        assert_root_error(&error, &escape);
        assert!(!outside.join("out.mp4").exists());
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn validate_output_rejects_symlink_file_outside_root() {
        use std::os::unix::fs::symlink;

        let (base, root, outside) = root_and_outside("symlink-file");
        let target = outside.join("target.mp4");
        fs::write(&target, b"outside").expect("写根外目标");
        let link = root.join("link.mp4");
        symlink(&target, &link).expect("创建符号链接");
        let error = roots(&root)
            .validate_output(&link)
            .expect_err("根内符号链接指向根外文件必须拒绝");
        assert!(
            matches!(error, OutputRootError::OutsideRoot { .. }),
            "{error:?}"
        );
        assert_root_error(&error, &link);
        assert_eq!(fs::read(&target).expect("根外目标仍可读"), b"outside");
        assert_eq!(fs::read(&link).expect("链接仍可读"), b"outside");
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn validate_output_rejects_symlink_parent_outside_root() {
        use std::os::unix::fs::symlink;

        let (base, root, outside) = root_and_outside("symlink-parent");
        let link = root.join("linked");
        symlink(&outside, &link).expect("创建目录符号链接");
        let output = link.join("out.mp4");
        let error = roots(&root)
            .validate_output(&output)
            .expect_err("父目录符号链接指向根外必须拒绝");
        assert!(
            matches!(error, OutputRootError::OutsideRoot { .. }),
            "{error:?}"
        );
        assert_root_error(&error, &output);
        assert!(!outside.join("out.mp4").exists());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn validate_output_rejects_missing_parent() {
        let (base, root, _outside) = root_and_outside("missing-parent");
        let output = root.join("missing-dir").join("out.mp4");
        let error = roots(&root)
            .validate_output(&output)
            .expect_err("父目录不存在必须拒绝");
        match &error {
            OutputRootError::ParentMissing { path } => assert_eq!(path, &output),
            other => panic!("期望 ParentMissing，实际 {other:?}"),
        }
        assert_root_error(&error, &output);
        assert!(
            !root.join("missing-dir").exists(),
            "校验不得创建缺失的输出目录"
        );
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn validate_output_rejects_absolute_outside() {
        let (base, root, outside) = root_and_outside("absolute-outside");
        let output = outside.join("out.mp4");
        let error = roots(&root)
            .validate_output(&output)
            .expect_err("根外绝对路径必须拒绝");
        assert!(
            matches!(error, OutputRootError::OutsideRoot { .. }),
            "{error:?}"
        );
        assert_root_error(&error, &output);
        assert!(!output.exists());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn validate_output_rejects_relative_root() {
        let (base, root, _outside) = root_and_outside("relative-path");
        let roots = roots(&root);
        for relative in [PathBuf::from("relative/out.mp4"), PathBuf::from("out.mp4")] {
            let error = roots
                .validate_output(&relative)
                .expect_err("相对输出路径必须拒绝");
            assert!(
                matches!(error, OutputRootError::InvalidPath { .. }),
                "{error:?}"
            );
            assert_root_error(&error, &relative);
        }
        let empty = PathBuf::new();
        assert!(matches!(
            roots.validate_output(&empty),
            Err(OutputRootError::InvalidPath { .. })
        ));
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn output_roots_new_rejects_missing_or_relative_root() {
        let (base, root, _outside) = root_and_outside("new-invalid");
        let missing = base.join("missing-root");
        let error = OutputRoots::new(vec![missing.clone()]).expect_err("缺失根必须拒绝");
        match &error {
            OutputRootError::InvalidRoot { path, reason } => {
                assert_eq!(path, &missing);
                assert!(reason.contains("输出根"), "原因应说明输出根：{reason}");
            }
            other => panic!("期望 InvalidRoot，实际 {other:?}"),
        }
        assert_root_error(&error, &missing);
        assert!(error.to_string().contains("输出根"), "{error}");

        let relative = PathBuf::from("relative-root");
        let error = OutputRoots::new(vec![relative.clone()]).expect_err("相对根必须拒绝");
        match &error {
            OutputRootError::InvalidRoot { path, reason } => {
                assert_eq!(path, &relative);
                assert!(reason.contains("绝对"), "原因应说明绝对路径：{reason}");
            }
            other => panic!("期望 InvalidRoot，实际 {other:?}"),
        }
        assert_root_error(&error, &relative);

        // 一个合法根 + 一个非法根：整体拒绝（不得静默忽略非法根）。
        assert!(OutputRoots::new(vec![root.clone(), missing.clone()]).is_err());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn output_roots_new_rejects_non_directory_root() {
        let (base, _root, _outside) = root_and_outside("new-file-root");
        let file = base.join("not-a-directory");
        fs::write(&file, b"file").expect("写文件根");
        let error = OutputRoots::new(vec![file.clone()]).expect_err("文件根必须拒绝");
        match &error {
            OutputRootError::InvalidRoot { path, reason } => {
                assert_eq!(path, &file);
                assert!(reason.contains("目录"), "原因应说明不是目录：{reason}");
            }
            other => panic!("期望 InvalidRoot，实际 {other:?}"),
        }
        assert_root_error(&error, &file);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn output_roots_new_canonicalizes_and_lists_roots() {
        let (base, root, _outside) = root_and_outside("new-canonical");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).expect("创建子目录");
        let alias = sub.join("..");
        let canonical = fs::canonicalize(&root).expect("规范化根");
        let roots = OutputRoots::new(vec![alias]).expect("合法根应通过");
        assert_eq!(roots.roots(), std::slice::from_ref(&canonical));
        assert_eq!(
            roots
                .validate_output(&canonical.join("out.mp4"))
                .expect("规范化根内输出应通过"),
            canonical.join("out.mp4")
        );
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn validate_output_rejects_everything_when_no_roots_configured() {
        let (base, _root, outside) = root_and_outside("empty-roots");
        let roots = OutputRoots::new(Vec::new()).expect("空根集合可构造（fail-closed）");
        assert!(roots.roots().is_empty());
        let output = outside.join("out.mp4");
        let error = roots
            .validate_output(&output)
            .expect_err("没有配置任何根时必须拒绝");
        assert!(
            matches!(error, OutputRootError::OutsideRoot { .. }),
            "{error:?}"
        );
        assert_root_error(&error, &output);
        let _ = fs::remove_dir_all(base);
    }
}
