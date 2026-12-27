//! Host file-manager integration is unavailable in a browser.

use std::path::PathBuf;

/// A failure to reveal/open a host path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevealFailure {
    /// Path.
    pub path: PathBuf,
    /// Error text.
    pub error: String,
}

/// Result of a batch reveal request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevealOutcome {
    /// Files selected.
    pub selected: Vec<PathBuf>,
    /// Directories opened.
    pub opened_dirs: Vec<PathBuf>,
    /// Failures.
    pub failures: Vec<RevealFailure>,
}

impl RevealOutcome {
    /// No failures?
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.failures.is_empty()
    }

    /// Number of files selected.
    #[must_use]
    pub fn succeeded_files(&self) -> usize {
        self.selected.len()
    }

    /// 失败项数量。
    #[must_use]
    pub fn failed_files(&self) -> usize {
        self.failures.len()
    }

    /// Summary text.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "已定位 {} 个文件，已打开 {} 个目录，失败 {} 个",
            self.selected.len(),
            self.opened_dirs.len(),
            self.failures.len()
        )
    }
}

/// Browser cannot open the host file manager. A real port would map this to a
/// server-side reveal endpoint or simply drop the action.
#[must_use]
pub fn reveal_many(paths: &[PathBuf]) -> RevealOutcome {
    RevealOutcome {
        failures: paths
            .iter()
            .map(|path| RevealFailure {
                path: path.clone(),
                error: "Web 端不支持调用本机文件管理器".to_owned(),
            })
            .collect(),
        ..RevealOutcome::default()
    }
}

/// Browser cannot open a host file.
pub fn open_file(_path: &std::path::Path) -> Result<(), String> {
    Err("Web 端不支持打开本机文件；请使用复制路径或下载".to_owned())
}
