//! 路径相关平台功能：在文件管理器中定位/打开文件与目录。
//! 跨平台：Linux 为主要开发验证平台，Windows 已实现平台集成，macOS 为实验性支持。
//!
//! - [`reveal_in_file_manager`]：单文件定位（打开所在目录，历史 API，行为不变）；
//! - [`reveal_many`]：批量定位（上游 3FUI 6.6.0 行为参考）：Linux 下先尝试调用
//!   `org.freedesktop.FileManager1.ShowItems`（`gdbus`/`dbus-send` 子进程，文件 URI
//!   百分号编码）让文件管理器**多选高亮**；无 D-Bus / FileManager1 / 调用失败时
//!   回退为按父目录去重后打开目录（`xdg-open`/`gio open`），并返回成功/失败明细。
//!
//! Windows 通过 `ShellExecuteW` 由系统外壳打开目录；其他平台回退打开目录。

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
#[cfg_attr(not(target_os = "linux"), allow(unused_imports))]
use std::time::Duration;

/// 定位文件失败的错误（中文可读）。
#[derive(Debug, thiserror::Error)]
pub enum RevealError {
    /// 传入路径为空。
    #[error("无法定位文件：路径为空")]
    EmptyPath,
    /// 没有可用的文件管理器启动命令。
    #[error("无法打开文件管理器：未找到 {tried:?} 中的任何一个命令，请手动打开所在目录")]
    NoLauncher {
        /// 已尝试的命令名。
        tried: Vec<&'static str>,
    },
    /// 启动文件管理器失败。
    #[error("启动文件管理器失败（{program}）：{source}")]
    Spawn {
        /// 命令名。
        program: &'static str,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
}

// ---------------------------------------------------------------------------
// 批量定位（多文件「在文件管理器中定位」）
// ---------------------------------------------------------------------------

/// 定位单个文件失败明细（批量 API 用，不 panic、不中断）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevealFailure {
    /// 相关路径（文件或目录）。
    pub path: PathBuf,
    /// 中文可读原因。
    pub error: String,
}

/// 批量定位结果汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevealOutcome {
    /// 通过 `FileManager1.ShowItems` 成功批量选中的文件（去重，保持输入顺序）。
    pub selected: Vec<PathBuf>,
    /// 回退路径实际打开成功的目录（去重，确定性顺序）。
    pub opened_dirs: Vec<PathBuf>,
    /// 失败明细（打开目录失败等）。
    pub failures: Vec<RevealFailure>,
}

impl RevealOutcome {
    /// 是否完全没有失败。
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.failures.is_empty()
    }

    /// 成功处理的文件数：ShowItems 选中数；回退打开目录时按目录计（0 个文件亦算打开成功）。
    #[must_use]
    pub fn succeeded_files(&self) -> usize {
        self.selected.len()
    }

    /// 中文摘要（供日志/测试；UI 侧会拼接分类计数）。
    #[must_use]
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.selected.is_empty() {
            parts.push(format!("已定位 {} 个文件", self.selected.len()));
        }
        if !self.opened_dirs.is_empty() {
            parts.push(format!("已打开 {} 个目录", self.opened_dirs.len()));
        }
        if !self.failures.is_empty() {
            let first: Vec<String> = self
                .failures
                .iter()
                .take(3)
                .map(|failure| format!("{}：{}", failure.path.display(), failure.error))
                .collect();
            parts.push(format!(
                "失败 {} 个（{}）",
                self.failures.len(),
                first.join("；")
            ));
        }
        if parts.is_empty() {
            "没有可定位的文件".to_owned()
        } else {
            parts.join("；")
        }
    }
}

/// 可注入的定位后端（单测用假实现；生产用 [`SystemRevealLauncher`]）。
pub trait RevealLauncher: Send + Sync {
    /// 尝试 `org.freedesktop.FileManager1.ShowItems` 批量选中文件。
    ///
    /// 返回 `Ok(true)` 表示成功；`Ok(false)` 表示桌面/文件管理器不支持，调用方回退；
    /// 启动失败（如命令不存在）也返回 `Ok(false)`。
    fn show_items(&self, paths: &[PathBuf]) -> std::io::Result<bool>;

    /// 回退：打开目录（不等待文件管理器退出）。
    fn open_directory(&self, directory: &Path) -> std::io::Result<()>;
}

/// 批量定位文件（生产实现：优先 D-Bus FileManager1，失败回退打开父目录）。
///
/// - 去重（同一路径只处理一次）；按父目录分组回退（同一目录只打开一次）；
/// - 不 panic、不等待文件管理器（打开目录为分离启动）；
/// - 返回成功/失败明细，供 UI 汇总通知。
#[must_use]
pub fn reveal_many(paths: &[PathBuf]) -> RevealOutcome {
    reveal_many_with(paths, &SystemRevealLauncher)
}

/// 批量定位（可注入后端，便于单测覆盖 D-Bus 成功/回退/失败分支）。
#[must_use]
pub fn reveal_many_with(paths: &[PathBuf], launcher: &dyn RevealLauncher) -> RevealOutcome {
    let unique = dedupe_paths(paths);
    if unique.is_empty() {
        return RevealOutcome::default();
    }
    match launcher.show_items(&unique) {
        Ok(true) => {
            return RevealOutcome {
                selected: unique,
                ..RevealOutcome::default()
            };
        }
        Ok(false) => {}
        Err(_) => {}
    }
    // 回退：按父目录分组去重后逐目录打开。
    let mut outcome = RevealOutcome::default();
    for directory in batch_directories(&unique) {
        match launcher.open_directory(&directory) {
            Ok(()) => outcome.opened_dirs.push(directory),
            Err(error) => outcome.failures.push(RevealFailure {
                path: directory,
                error: error.to_string(),
            }),
        }
    }
    outcome
}

/// 去重（保持首次出现顺序）。
#[must_use]
pub fn dedupe_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut unique = Vec::with_capacity(paths.len());
    for path in paths {
        if path.as_os_str().is_empty() {
            continue;
        }
        if seen.insert(path.clone()) {
            unique.push(path.clone());
        }
    }
    unique
}

/// 按父目录分组（用于回退打开目录）：返回去重、绝对化后的目录列表。
///
/// 文件 → 父目录；目录 → 自身；无父目录的相对文件 → 当前目录。
#[must_use]
pub fn batch_directories(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut directories = BTreeSet::new();
    for path in paths {
        if path.as_os_str().is_empty() {
            continue;
        }
        let target = if path.is_dir() {
            path.clone()
        } else {
            match path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                Some(parent) => parent.to_path_buf(),
                None => PathBuf::from("."),
            }
        };
        let target = std::path::absolute(&target).unwrap_or(target);
        directories.insert(target);
    }
    directories.into_iter().collect()
}

/// `file://` URI（RFC 8089 风格）：路径先绝对化，再做百分号编码（保留 `/`）。
#[must_use]
pub fn file_uri(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut uri = String::from("file://");
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        absolute.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = absolute.to_string_lossy().into_owned().into_bytes();
    for byte in bytes {
        match byte {
            b'/' | b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                uri.push(byte as char);
            }
            other => {
                let _ = write!(uri, "%{other:02X}");
            }
        }
    }
    uri
}

/// `gdbus` 调用 `ShowItems` 的参数（GVariant 文本格式数组）。
#[must_use]
pub fn gdbus_show_items_argv(uris: &[String]) -> Vec<String> {
    let array = format!(
        "[{}]",
        uris.iter()
            .map(|uri| format!("'{uri}'"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    vec![
        "call".to_owned(),
        "--session".to_owned(),
        "--dest".to_owned(),
        "org.freedesktop.FileManager1".to_owned(),
        "--object-path".to_owned(),
        "/org/freedesktop/FileManager1".to_owned(),
        "--method".to_owned(),
        "org.freedesktop.FileManager1.ShowItems".to_owned(),
        array,
        String::new(),
    ]
}

/// `dbus-send` 调用 `ShowItems` 的参数（`array:string:...` 语法）。
#[must_use]
pub fn dbus_send_show_items_argv(uris: &[String]) -> Vec<String> {
    let array = format!(
        "array:string:{}",
        uris.iter()
            .map(|uri| format!("\"{uri}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    vec![
        "--session".to_owned(),
        "--print-reply".to_owned(),
        "--dest=org.freedesktop.FileManager1".to_owned(),
        "/org/freedesktop/FileManager1".to_owned(),
        "org.freedesktop.FileManager1.ShowItems".to_owned(),
        array,
        "string:".to_owned(),
    ]
}

/// 生产后端：优先 `gdbus` → `dbus-send` 调 FileManager1；回退打开目录。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRevealLauncher;

impl RevealLauncher for SystemRevealLauncher {
    fn show_items(&self, paths: &[PathBuf]) -> std::io::Result<bool> {
        // Windows：shell 原生「打开目录并选中多项」（不启动 explorer.exe）。
        #[cfg(windows)]
        {
            if paths.is_empty() {
                return Ok(true);
            }
            let selected = select_items_in_explorer(paths);
            Ok(selected == paths.len())
        }
        #[cfg(not(windows))]
        {
            let uris: Vec<String> = paths.iter().map(|path| file_uri(path)).collect();
            if uris.is_empty() {
                return Ok(true);
            }
            // 注意：无 D-Bus 会话/无 FileManager1 时命令会失败，这里统一视为「需回退」。
            if run_launcher_with_timeout("gdbus", &gdbus_show_items_argv(&uris)) {
                return Ok(true);
            }
            if run_launcher_with_timeout("dbus-send", &dbus_send_show_items_argv(&uris)) {
                return Ok(true);
            }
            Ok(false)
        }
    }

    fn open_directory(&self, directory: &Path) -> std::io::Result<()> {
        open_directory(directory).map_err(|error| std::io::Error::other(error.to_string()))
    }
}

/// 运行定位命令并等待（带 3s 超时）；命令不存在/失败/超时返回 `false`。
#[cfg(target_os = "linux")]
fn run_launcher_with_timeout(program: &str, args: &[String]) -> bool {
    let Ok(mut child) = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    // 有界等待，避免 D-Bus 会话异常时卡住 UI 后台线程。
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {}
            Err(_) => return false,
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 非 Linux 且非 Windows 平台：无 D-Bus，直接回退打开目录。
#[cfg(all(not(target_os = "linux"), not(windows)))]
fn run_launcher_with_timeout(_program: &str, _args: &[String]) -> bool {
    false
}

/// 在系统文件管理器中打开（并尽量选中）`path` 所在目录。
///
/// - 传入文件 → 打开其父目录（Windows 上同时选中该文件）；
/// - 传入目录 → 打开该目录；
/// - 路径不存在也允许（凭父目录定位，任务失败后常用）。
pub fn reveal_in_file_manager(path: impl AsRef<Path>) -> Result<(), RevealError> {
    let path = path.as_ref();
    if path.as_os_str().is_empty() {
        return Err(RevealError::EmptyPath);
    }
    // Windows：文件存在时用 shell 原生「打开目录并选中」一步完成（对齐 3FUI
    // `explorer /select,` 的观感，但不启动 explorer.exe 进程）。
    // 目录本身仍走「打开该目录」（否则只是在上层目录里高亮它，不是用户要的定位）。
    #[cfg(windows)]
    if path.is_file() && select_items_in_explorer(&[path.to_path_buf()]) > 0 {
        return Ok(());
    }
    let target = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };
    let target = std::path::absolute(&target).unwrap_or(target);
    open_directory(&target)
}

/// 按父目录分组（文件 → 父目录；目录 → 自身），保持首次出现顺序。
///
/// Windows「打开目录并选中多项」用它把同一目录的条目合并成一次 shell 调用，
/// 避免批量定位时弹出多个资源管理器窗口。
#[must_use]
pub fn group_items_by_parent<'a>(
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let mut groups: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for path in paths {
        if path.as_os_str().is_empty() || !seen.insert(path.clone()) {
            continue;
        }
        let parent = if path.is_dir() {
            path.clone()
        } else {
            match path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                Some(parent) => parent.to_path_buf(),
                None => PathBuf::from("."),
            }
        };
        match groups.iter_mut().find(|(group, _)| *group == parent) {
            Some((_, items)) => items.push(path.clone()),
            None => groups.push((parent, vec![path.clone()])),
        }
    }
    groups
}

/// Windows：在资源管理器中打开各条目所在目录并选中它们（原生 shell API）。
///
/// 同目录的条目共用一次调用（一个窗口内多选）；返回成功处理的条目数。
/// 任何条目失败（路径不存在/无权限/COM 不可用）都返回 0，由调用方回退「只打开目录」。
#[cfg(windows)]
#[must_use]
pub fn select_items_in_explorer(paths: &[PathBuf]) -> usize {
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree,
        CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows_sys::Win32::UI::Shell::{
        ILFindLastID, SHOpenFolderAndSelectItems, SHParseDisplayName,
    };

    /// `SHParseDisplayName` 成功返回 0；失败返回 HRESULT 错误码。
    const S_OK: i32 = 0;

    fn parse_pidl(path: &Path) -> Option<*mut ITEMIDLIST> {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut pidl = std::ptr::null_mut();
        // SAFETY: wide 以 NUL 结尾且在调用期间存活；ppidl 可写。
        let status = unsafe {
            SHParseDisplayName(
                wide.as_ptr(),
                std::ptr::null_mut(),
                &mut pidl,
                0,
                std::ptr::null_mut(),
            )
        };
        if status != S_OK || pidl.is_null() {
            return None;
        }
        Some(pidl)
    }

    if paths.is_empty() {
        return 0;
    }
    // COM：shell 的「打开并选中」依赖 COM；返回 S_FALSE(1) 也需配对 CoUninitialize。
    // SAFETY: CoInitializeEx/CoUninitialize 成对出现，仅在 S_OK/S_FALSE 时配对释放。
    let hr = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    let needs_uninit = hr == S_OK || hr == 1;

    let mut selected = 0usize;
    for (directory, items) in group_items_by_parent(paths.iter()) {
        let Some(folder_pidl) = parse_pidl(&directory) else {
            continue;
        };
        // 子项 PIDL：先解析完整路径，再取最后一个 item id（相对父目录）。
        let mut full_pidls: Vec<*mut ITEMIDLIST> = Vec::with_capacity(items.len());
        let mut children: Vec<*const ITEMIDLIST> = Vec::with_capacity(items.len());
        for item in &items {
            if let Some(pidl) = parse_pidl(item) {
                // SAFETY: pidl 非空且有效；ILFindLastID 返回指向 pidl 内部的指针。
                children.push(unsafe { ILFindLastID(pidl) }.cast_const());
                full_pidls.push(pidl);
            }
        }
        if !children.is_empty() {
            // SAFETY: folder_pidl 与 children 在调用期间有效；数组长度与 cidl 一致。
            let status = unsafe {
                SHOpenFolderAndSelectItems(folder_pidl, children.len() as u32, children.as_ptr(), 0)
            };
            if status == S_OK {
                selected += children.len();
            }
        }
        // SAFETY: 释放 SHParseDisplayName 分配的 PIDL（CoTaskMemFree）与 folder PIDL。
        unsafe {
            for pidl in full_pidls {
                CoTaskMemFree(pidl.cast());
            }
            CoTaskMemFree(folder_pidl.cast());
        }
    }
    if needs_uninit {
        // SAFETY: 与上面的 CoInitializeEx 配对。
        unsafe { CoUninitialize() };
    }
    selected
}

// ---------------------------------------------------------------------------
// 回收站（Windows 原生实现 + 可复核的成功判据）
// ---------------------------------------------------------------------------

/// 回收站统计快照（Windows `SHQueryRecycleBinW` 的条目数与总字节数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecycleBinSnapshot {
    /// 该卷当前用户回收站里的条目数。
    pub num_items: i64,
    /// 该卷当前用户回收站占用的总字节数。
    pub size: i64,
}

/// 「这次删除确实进了回收站」的证据来源。
///
/// `SHFileOperationW` 的成功返回值**不足以**判定进回收站：当进程无法在
/// `\<卷\>\$Recycle.Bin\<用户 SID\>` 里创建 `$R`/`$I` 条目时（低完整性/受限令牌、
/// 卷不支持回收站、条目超过配额等），shell32 会**静默降级为永久删除，仍返回 0**
/// 且 `fAnyOperationsAborted = 0`。
///
/// 证据分级（只有 [`RecycleProof::Metadata`] 是单文件专属证据）：
/// - `Metadata`：回收站 `$I` 元数据命中**本次文件**（原路径相同，或文件名 + 大小 +
///   删除时间窗口相同）。这是唯一可以确认「本文件进了回收站」的证据。
/// - `BinDelta`：只能是**整卷**回收站条目数/字节数增量，**不是**本文件专属证据——
///   并发删除的其它文件也会产生同样的增量。它仅用于诊断（日志里说明「有增量但
///   没有本文件的 `$I` 命中」），**不得单独判成功**。
/// - `None`：没有可复核证据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecycleProof {
    /// 仅整卷回收站条目/字节增量：诊断用，**不证明本文件进入回收站**。
    BinDelta,
    /// 回收站 `$I` 元数据命中本次删除（文件系统级、单文件专属证据）。
    Metadata,
    /// 没有任何可复核证据：不能声称「删除到回收站」。
    None,
}

impl RecycleProof {
    /// 是否是「本文件确实进了回收站」的正向证据。
    ///
    /// 只有 `$I` 单文件元数据命中才算确认；仅整卷增量（[`RecycleProof::BinDelta`]）
    /// 不构成成功证据。
    #[must_use]
    pub fn confirmed(self) -> bool {
        matches!(self, Self::Metadata)
    }
}

/// 由「`$I` 是否命中本次文件」与「整卷回收站是否有增量」推导证据等级。
///
/// `$I` 命中优先且唯一可确认；仅整卷增量只能降级为诊断等级 `BinDelta`。
/// 该函数是纯逻辑，便于跨平台单测验证回收站证据的优先级。
#[cfg(any(windows, test))]
#[must_use]
fn recycle_proof_from_evidence(metadata_hit: bool, bin_delta: bool) -> RecycleProof {
    if metadata_hit {
        RecycleProof::Metadata
    } else if bin_delta {
        RecycleProof::BinDelta
    } else {
        RecycleProof::None
    }
}

/// 判定 `SHQueryRecycleBinW` 前后快照是否证明「该卷回收站确实新增了条目」。
///
/// 任一快照缺失（查询不可用：受限令牌、非本地卷、shell namespace 不可用）都返回
/// `false`——查询不可用**不能**当作成功证据。
#[must_use]
pub fn recycle_bin_delta_confirmed(
    before: Option<RecycleBinSnapshot>,
    after: Option<RecycleBinSnapshot>,
) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => {
            after.num_items > before.num_items || after.size > before.size
        }
        _ => false,
    }
}

/// 回收站删除的最终判定：shell 报告成功、源路径确实消失、且 `$I` 单文件元数据命中，
/// 三者缺一不可。
///
/// 这是「日志不得谎报『删除到回收站』」的唯一出口：任一条件不成立就返回 `false`，
/// 由调用方回退永久删除并如实记录。仅整卷回收站增量（`BinDelta`）**不算**证据：
/// 并发删除的其它文件也会让整卷计数增加。
#[must_use]
pub fn recycle_attempt_confirmed(
    operation_result: u32,
    aborted: bool,
    source_removed: bool,
    proof: RecycleProof,
) -> bool {
    operation_result == 0 && !aborted && source_removed && proof.confirmed()
}

/// 解析回收站 `$I` 元数据里的原始路径（Vista 及以后：version = 2）。
///
/// 布局：`u64 version`、`u64 文件大小`、`u64 删除时间(FILETIME)`、
/// `u32 路径字符数`、`UTF-16LE 原始路径`。长度字段越界时按可用字节截断，
/// 不 panic（回收站目录内容不可全信）。v1（Win9x/NT4）格式不解析。
#[must_use]
pub fn decode_recycle_metadata_path(bytes: &[u8]) -> Option<String> {
    const HEADER: usize = 28;
    if bytes.len() < HEADER {
        return None;
    }
    let version = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    if version != 2 {
        return None;
    }
    let declared_chars = u32::from_le_bytes(bytes[24..HEADER].try_into().ok()?) as usize;
    let available_chars = (bytes.len() - HEADER) / 2;
    let take = declared_chars.min(available_chars);
    if take == 0 {
        return None;
    }
    let utf16: Vec<u16> = (0..take)
        .map(|index| {
            let offset = HEADER + index * 2;
            u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
        })
        .collect();
    let text = String::from_utf16_lossy(&utf16);
    let trimmed = text.trim_end_matches('\0');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// 产品进程/线程的令牌事实（诊断用；用于证明「产品令牌是否真的受限」）。
///
/// 语义（`winnt.h`）：`TokenIsRestricted = 40`（该令牌是否由 `CreateRestrictedToken` 建立且带
/// restricting SID 列表）、`TokenRestrictedSids = 11`（列表长度）、`TokenIntegrityLevel = 25`
/// （完整性级别 SID 的最后一个子授权：0x1000 Low / 0x2000 Medium / 0x3000 High / 0x4000 System）、
/// `TokenType = 8`（1=primary、2=impersonation）；`impersonating` 表示该线程当前是否持有
/// impersonation 令牌（用 `OpenThreadToken` 探测，随后 `RevertToSelf` 回进程令牌）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TokenFacts {
    /// 令牌用户 SID（`S-1-5-21-…`）；取失败时为 `未知`。
    pub user_sid: String,
    /// `TokenIsRestricted`（`None` = 查询失败）。
    pub restricted: Option<bool>,
    /// `TokenRestrictedSids` 的数量。
    pub restricting_sids: Option<u32>,
    /// 完整性级别标签：`Low`/`Medium`/`High`/`System`/`Untrusted`/`Protected`/`未知`。
    pub integrity: &'static str,
    /// 该线程是否持有 impersonation 令牌（`None` = 无法判定）。
    pub impersonating: Option<bool>,
}

impl TokenFacts {
    /// 单行文本（`sid=… restricted=… restricting_sids=… integrity=… impersonation=…`）。
    #[must_use]
    pub fn text(&self) -> String {
        fn tri(value: Option<bool>) -> &'static str {
            match value {
                Some(true) => "是",
                Some(false) => "否",
                None => "未知",
            }
        }
        format!(
            "sid={} restricted={} restricting_sids={} integrity={} impersonation={}",
            if self.user_sid.is_empty() {
                "未知"
            } else {
                self.user_sid.as_str()
            },
            tri(self.restricted),
            match self.restricting_sids {
                Some(count) => count.to_string(),
                None => "未知".to_owned(),
            },
            self.integrity,
            tri(self.impersonating),
        )
    }
}

/// 专用 STA 线程未能正常返回结果时的中止原因（诊断字段）。
///
/// 旧实现把 `recv_timeout` 的所有 `Err(_)` 都当超时：工作线程 panic 导致通道
/// `Disconnected` 时会被误报成「超时」。这里把「真正超时」与「线程已结束（panic /
/// 提前退出）」分开记录，原因文案不得把 panic 写成超时。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecycleAbort {
    /// 线程正常返回了结果。
    #[default]
    NotAborted,
    /// `recv_timeout` 超时：线程在期限内没有返回（可能卡在 shell 模态 UI），按失败处理且不 join。
    Timeout,
    /// 工作线程无法创建（`std::thread::Builder::spawn` 失败），shell 未执行。
    SpawnFailed,
    /// 通道在超时前断开（`Disconnected`）且 `join` 确认线程 panic；**不是**超时。
    WorkerPanicked,
    /// 通道在超时前断开，但 `join` 显示线程正常退出却没有发送结果（不应发生）。
    WorkerExited,
}

/// 中止原因标签（诊断行用）。
#[must_use]
pub fn abort_label(abort: RecycleAbort) -> &'static str {
    match abort {
        RecycleAbort::NotAborted => "无",
        RecycleAbort::Timeout => "超时",
        RecycleAbort::SpawnFailed => "线程创建失败",
        RecycleAbort::WorkerPanicked => "工作线程 panic",
        RecycleAbort::WorkerExited => "工作线程提前退出",
    }
}

/// 把 `recv_timeout` 的失败分支映射为中止原因（决定「超时」还是「线程已结束」）。
///
/// `Disconnected` 表示发送端已随工作线程结束而丢弃；线程此时已终止，`join` 的结果
/// 决定是 panic（`worker_panicked = true`）还是正常退出但没有结果。该函数是纯逻辑，
/// 便于跨平台单测证明两种情形不会被混同。
#[cfg(any(windows, test))]
#[must_use]
fn abort_from_recv_error(
    error: std::sync::mpsc::RecvTimeoutError,
    worker_panicked: bool,
) -> RecycleAbort {
    match error {
        std::sync::mpsc::RecvTimeoutError::Timeout => RecycleAbort::Timeout,
        std::sync::mpsc::RecvTimeoutError::Disconnected => {
            if worker_panicked {
                RecycleAbort::WorkerPanicked
            } else {
                RecycleAbort::WorkerExited
            }
        }
    }
}

/// 线程 panic 载荷 → 单行、限长的诊断文本（保持 [`RecycleAttemptReport::line`] 不含换行）。
#[cfg(any(windows, test))]
#[must_use]
fn panic_payload_text(payload: &(dyn std::any::Any + Send)) -> String {
    let text = if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "（无文本 panic 信息）".to_owned()
    };
    let mut sanitized: String = text
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .take(160)
        .collect();
    sanitized = sanitized.trim().to_owned();
    if sanitized.is_empty() {
        "（空 panic 信息）".to_owned()
    } else {
        sanitized
    }
}

/// 一次回收站尝试的可复核诊断快照。
///
/// 每次尝试都往 stderr 写一行 [`RecycleAttemptReport::line`]：令牌事实、调用线程套间、
/// 专用 STA 线程的 `CoInitializeEx` HRESULT/套间、`SHFileOperationW` 返回值、回收站目录与可写性、
/// `SHQueryRecycleBinW` 前后快照、`$I` 扫描结果、中止原因、证据等级与原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecycleAttemptReport {
    /// 产品进程/线程令牌事实。
    pub token: TokenFacts,
    /// 调用方线程（引擎工作线程）的 COM 套间标签：`STA`/`MTA`/`NA`/`MAIN-STA`/`NONE`(未初始化)。
    pub caller_apartment: &'static str,
    /// 专用 STA 线程 `CoInitializeEx(APARTMENTTHREADED)` 的 HRESULT；线程未启动/超时时为
    /// [`SKIPPED_OPERATION_HR`]（打印为「未执行」，不得用 0 冒充成功）。
    pub worker_init_hr: i32,
    /// 专用 STA 线程初始化后的套间标签（正常应为 `STA`/`MAIN-STA`）。
    pub worker_apartment: &'static str,
    /// `SHFileOperationW` 返回值（HRESULT 风格；0 = 成功）。未执行时为 [`SKIPPED_OPERATION_HR`]。
    pub operation_hr: u32,
    /// `SHFileOperationW` 的 `fAnyOperationsAborted`。
    pub aborted: bool,
    /// 预检/校验使用的回收站目录（诊断用；`None` = 拿不到卷根或 SID）。
    pub bin_dir: Option<String>,
    /// 回收站目录写预检结果。**仅作诊断**，不再据此跳过 shell。
    pub bin_writable: Option<bool>,
    /// `SHQueryRecycleBinW` 前快照的 HRESULT（`None` = 未查询）。
    pub qbin_hr: Option<i32>,
    /// `SHQueryRecycleBinW` 前快照（`None` = 查询不可用）。
    pub bin_before: Option<RecycleBinSnapshot>,
    /// `SHQueryRecycleBinW` 后快照。
    pub bin_after: Option<RecycleBinSnapshot>,
    /// `$I` 元数据扫描是否命中本次原路径（**独立于证据等级**，仅整卷增量时也照实打印）。
    pub metadata_hit: bool,
    /// 原路径是否已消失。
    pub source_removed: bool,
    /// 最终证据等级（只有 `Metadata` 可确认成功）。
    pub proof: RecycleProof,
    /// 专用 STA 线程的中止原因：区分「真正超时」与「线程 panic/提前退出」。
    pub abort: RecycleAbort,
    /// 线程 panic 的文本信息（仅 `abort = WorkerPanicked` 时可能非空）。
    pub worker_panic: Option<String>,
}

/// `SHFileOperationW` 未执行时的占位 HRESULT（线程未启动/超时/启动失败）。
pub const SKIPPED_OPERATION_HR: u32 = u32::MAX;

impl RecycleAttemptReport {
    /// 单行诊断（写 stderr；不含换行）。
    #[must_use]
    pub fn line(&self) -> String {
        let panic = self
            .worker_panic
            .as_deref()
            .map(|text| format!("（panic 信息={text}）"))
            .unwrap_or_default();
        format!(
            "[ffmpegfreeui-rs][回收站诊断] 令牌：{}；调用线程套间={}；\
             专用线程 CoInitializeEx(STA)={} 套间={}；回收站目录={} 可写={}；\
             SHQueryRecycleBinW hr={} {}→{}；SHFileOperationW hr={} aborted={}；\
             $I 扫描={}；原路径消失={}；中止原因={}{}；证据等级={}；原因={}",
            self.token.text(),
            self.caller_apartment,
            hr_text(self.worker_init_hr as u32),
            self.worker_apartment,
            self.bin_dir.as_deref().unwrap_or("未知"),
            match self.bin_writable {
                Some(true) => "是",
                Some(false) => "否",
                None => "无法判定",
            },
            match self.qbin_hr {
                Some(hr) => format!("0x{hr:08X}"),
                None => "未查询".to_owned(),
            },
            snapshot_text(self.bin_before),
            snapshot_text(self.bin_after),
            hr_text(self.operation_hr),
            self.aborted,
            if self.metadata_hit {
                "命中"
            } else {
                "未命中"
            },
            self.source_removed,
            abort_label(self.abort),
            panic,
            proof_label(self.proof),
            recycle_cause_hint(self),
        )
    }
}

/// HRESULT 文本：`0x00000000`；占位值显示为「未执行」。
#[must_use]
pub fn hr_text(hr: u32) -> String {
    if hr == SKIPPED_OPERATION_HR {
        "未执行".to_owned()
    } else {
        format!("0x{hr:08X}")
    }
}

/// 回收站快照文本：`条目数/字节数` 或「不可用」。
#[must_use]
pub fn snapshot_text(snapshot: Option<RecycleBinSnapshot>) -> String {
    match snapshot {
        Some(snapshot) => format!("{}/{}", snapshot.num_items, snapshot.size),
        None => "不可用".to_owned(),
    }
}

/// 证据等级标签（诊断字段）。
///
/// `BinDelta` 明确标注「仅整卷」，提醒读日志的人它不是本文件专属证据；
/// 只有 `Metadata` 是单文件命中、可确认成功。
#[must_use]
pub fn proof_label(proof: RecycleProof) -> &'static str {
    match proof {
        RecycleProof::BinDelta => "BinDelta(仅整卷)",
        RecycleProof::Metadata => "Metadata(本文件 $I 命中)",
        RecycleProof::None => "None",
    }
}

/// 失败原因定位（与证据等级分开，避免「判定」一词同时指证据与结论）。
///
/// 依据实测事实分档，不做无根据推断：
/// - 线程超时 / 线程 panic / 线程创建失败 → 各自独立文案（panic 不得写成超时）；
/// - shell 返回非 0 / 被取消 → 各自独立文案；
/// - **失败但回收站目录可写** → shell 侧静默降级（令牌 restricting SID 或卷策略）；
/// - **仅有整卷增量、没有本文件 `$I` 命中** → 增量可能来自并发删除，不能当成功；
/// - 失败且目录不可写/未知 → 指向令牌不可写或查询不可用，并留给诊断字段继续定位。
#[must_use]
pub fn recycle_cause_hint(report: &RecycleAttemptReport) -> &'static str {
    match report.abort {
        RecycleAbort::Timeout => {
            return "shell 调用超时（专用线程期限内未返回，可能被模态 UI 阻塞）";
        }
        RecycleAbort::WorkerPanicked => {
            return "专用 STA 线程 panic 退出（不是超时；见 panic 信息与 stderr）";
        }
        RecycleAbort::SpawnFailed => {
            return "专用 STA 线程创建失败（shell 未执行）";
        }
        RecycleAbort::WorkerExited => {
            return "专用 STA 线程提前退出且未返回结果（shell 未执行）";
        }
        RecycleAbort::NotAborted => {}
    }
    if report.operation_hr == SKIPPED_OPERATION_HR {
        return "专用线程未执行 shell（线程启动失败或未完成）";
    }
    if report.operation_hr != 0 {
        return "SHFileOperationW 返回错误码（见 hr）";
    }
    if report.aborted {
        return "shell 报告操作被取消（fAnyOperationsAborted=1）";
    }
    if report.proof.confirmed() {
        return "已确认进入回收站（$I 元数据命中本次文件）";
    }
    if report.proof == RecycleProof::BinDelta {
        return "整卷回收站条目/字节有增量，但未命中本次文件的 $I 元数据：\
                增量可能来自并发删除的其它文件，不能证明本文件进入回收站";
    }
    if report.bin_writable == Some(true) {
        return "回收站目录可写且 shell 返回成功，但未出现本文件的 $R/$I 条目：\
                shell 在此令牌/策略下静默降级为永久删除";
    }
    "未确认进入回收站：回收站目录不可写或查询不可用（见令牌与 hr 字段）"
}

/// 把文件移到系统回收站（Windows：`SHFileOperationW(FO_DELETE | FOF_ALLOWUNDO)`）。
///
/// **整条链路都在同一个专用 STA 线程里完成**：`RevertToSelf` 回到进程令牌 →
/// 采令牌事实 → 回收站目录与写预检（**仅诊断，不再据此跳过 shell**）→ `SHQueryRecycleBinW` 前快照
/// → `SHFileOperationW` → 后快照 + `$I` 扫描。这样预检、快照、shell 与校验共享同一令牌上下文，
/// 不会再出现「调用线程套间/令牌不同」造成的自相矛盾。
///
/// 预检只写日志、不做门禁：实测过预检 false-negative 会把本可回收的文件回退成永久删除，
/// 因此判据只由「`$I` 元数据是否命中本次文件」决定（[`recycle_attempt_confirmed`]）；
/// 整卷回收站增量只作诊断，不单独构成成功证据。
#[cfg(windows)]
#[must_use]
pub fn recycle_to_trash(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    let outcome = recycle_on_dedicated_sta_thread(path);
    let report = RecycleAttemptReport {
        token: outcome.token,
        caller_apartment: outcome.caller_apartment,
        worker_init_hr: outcome.worker_init_hr,
        worker_apartment: outcome.worker_apartment,
        operation_hr: outcome.operation_hr,
        aborted: outcome.aborted,
        bin_dir: outcome.bin_dir,
        bin_writable: outcome.bin_writable,
        qbin_hr: outcome.qbin_hr,
        bin_before: outcome.bin_before,
        bin_after: outcome.bin_after,
        metadata_hit: outcome.metadata_hit,
        source_removed: outcome.source_removed,
        proof: outcome.proof,
        abort: outcome.abort,
        worker_panic: outcome.worker_panic,
    };
    eprintln!("{}", report.line());
    recycle_attempt_confirmed(
        report.operation_hr,
        report.aborted,
        report.source_removed,
        report.proof,
    )
}

/// 非 Windows：无进程内回收站实现（Unix 由 core 的 `gio trash` 负责）。
#[cfg(not(windows))]
#[must_use]
pub fn recycle_to_trash(_path: &Path) -> bool {
    false
}

/// 专用 STA 线程完成一次回收站尝试后的全部结果。
#[cfg(windows)]
struct RecycleOutcome {
    token: TokenFacts,
    caller_apartment: &'static str,
    worker_init_hr: i32,
    worker_apartment: &'static str,
    operation_hr: u32,
    aborted: bool,
    bin_dir: Option<String>,
    bin_writable: Option<bool>,
    qbin_hr: Option<i32>,
    bin_before: Option<RecycleBinSnapshot>,
    bin_after: Option<RecycleBinSnapshot>,
    metadata_hit: bool,
    source_removed: bool,
    proof: RecycleProof,
    abort: RecycleAbort,
    worker_panic: Option<String>,
}

#[cfg(windows)]
impl RecycleOutcome {
    /// 线程未运行（启动失败/超时/panic/提前退出）时的占位结果：HRESULT 一律用「未执行」哨兵，不用 0。
    #[cfg(windows)]
    fn not_run(
        caller_apartment: &'static str,
        worker_apartment: &'static str,
        abort: RecycleAbort,
        worker_panic: Option<String>,
    ) -> Self {
        Self {
            token: TokenFacts::default(),
            caller_apartment,
            worker_init_hr: SKIPPED_OPERATION_HR as i32,
            worker_apartment,
            operation_hr: SKIPPED_OPERATION_HR,
            aborted: false,
            bin_dir: None,
            bin_writable: None,
            qbin_hr: None,
            bin_before: None,
            bin_after: None,
            metadata_hit: false,
            source_removed: false,
            proof: RecycleProof::None,
            abort,
            worker_panic,
        }
    }
}

/// 在专用 STA 线程里执行完整回收站流程（超时 30 s；超时按失败处理且不 join）。
///
/// 结果通道区分两种失败：`Timeout`（线程仍在跑，可能卡在 shell 模态 UI）与
/// `Disconnected`（线程已结束：join 后区分 panic 与正常退出但没有结果）。两者在
/// [`RecycleAbort`]、诊断行与原因文案中分别记录，不会把 panic 写成「超时」。
///
/// 标志说明：`FOF_ALLOWUNDO`（进回收站）+ `FOF_NOCONFIRMATION`（不问用户）+
/// `FOF_NOERRORUI`（后台进程不弹错误 UI，避免工作线程被模态框卡死）；曾额外加过
/// `FOF_SILENT`，已去掉以排除标志差异。`fFlags` 是 16 位
/// （`FILEOPERATION_FLAGS` 低半部），`FOFX_*` 放不进来。
#[cfg(windows)]
fn recycle_on_dedicated_sta_thread(path: &Path) -> RecycleOutcome {
    use std::os::windows::ffi::OsStrExt;
    use std::sync::mpsc;
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, SHFILEOPSTRUCTW,
        SHFileOperationW,
    };

    const TIMEOUT: Duration = Duration::from_secs(30);
    let caller_apartment = apartment_label_current_thread();
    let target = path.to_path_buf();
    let (tx, rx) = mpsc::channel::<RecycleOutcome>();
    let spawned = std::thread::Builder::new()
        .name("recycle-sta".to_owned())
        .spawn(move || {
            // SAFETY: 本线程内 CoInitializeEx/CoUninitialize 成对；S_OK/S_FALSE 才需要配对。
            const S_OK: i32 = 0;
            const S_FALSE: i32 = 1;
            let init_hr = unsafe {
                CoInitializeEx(
                    std::ptr::null(),
                    (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
                )
            };
            let worker_apartment = apartment_label_current_thread();

            // 统一令牌上下文：先记录是否有 impersonation，再 RevertToSelf 回到进程令牌，
            // 之后所有探测/快照/shell/校验都在该令牌下发生。
            let impersonating = thread_impersonating();
            // SAFETY: 无参调用；成功即线程不再 impersonate。
            let _reverted = unsafe { windows_sys::Win32::Security::RevertToSelf() } != 0;
            let token = token_facts(impersonating);

            let bin_dir_path = recycle_bin_dir_of(&target);
            let bin_dir = bin_dir_path
                .as_ref()
                .map(|dir| dir.to_string_lossy().to_string());
            let bin_writable = bin_dir_path.as_deref().and_then(probe_bin_writable);
            let volume_root = volume_root_of(&target);
            let (bin_before, qbin_hr) = match volume_root.as_deref() {
                Some(root) => query_recycle_bin_with_hr(root),
                None => (None, None),
            };

            // 删除前记下大小：`$I` 元数据里有原始大小，用于「按名字 + 大小」二次命中。
            let size_before = std::fs::metadata(&target)
                .map(|meta| meta.len())
                .unwrap_or(0);
            let started_at = std::time::SystemTime::now();

            let mut from: Vec<u16> = target.as_os_str().encode_wide().collect();
            from.push(0);
            from.push(0);
            let mut operation = SHFILEOPSTRUCTW {
                hwnd: std::ptr::null_mut(),
                wFunc: FO_DELETE,
                pFrom: from.as_ptr(),
                pTo: std::ptr::null(),
                fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI) as u16,
                fAnyOperationsAborted: 0,
                hNameMappings: std::ptr::null_mut(),
                lpszProgressTitle: std::ptr::null(),
            };
            // SAFETY: 结构体字段与 from 缓冲区在调用期间有效；SHFileOperationW 阻塞完成。
            let result = unsafe { SHFileOperationW(&mut operation) };
            let aborted = operation.fAnyOperationsAborted != 0;
            let source_removed = !target.exists();

            // 校验 + `$I` 扫描（`$I` 结果独立于证据等级，始终记录）。
            let (proof, metadata_hit) = if result == 0 && !aborted {
                verify_recycled(
                    &target,
                    volume_root.as_deref(),
                    bin_before,
                    size_before,
                    started_at,
                )
            } else {
                (RecycleProof::None, false)
            };
            let bin_after = volume_root.as_deref().and_then(query_recycle_bin);

            if init_hr == S_OK || init_hr == S_FALSE {
                // SAFETY: 与上面的 CoInitializeEx 配对。
                unsafe { CoUninitialize() };
            }
            let _ = tx.send(RecycleOutcome {
                token,
                caller_apartment,
                worker_init_hr: init_hr,
                worker_apartment,
                operation_hr: result as u32,
                aborted,
                bin_dir,
                bin_writable,
                qbin_hr,
                bin_before,
                bin_after,
                metadata_hit,
                source_removed,
                proof,
                abort: RecycleAbort::NotAborted,
                worker_panic: None,
            });
        });

    let handle = match spawned {
        Ok(handle) => handle,
        Err(_) => {
            return RecycleOutcome::not_run(
                caller_apartment,
                "SPAWN-FAILED",
                RecycleAbort::SpawnFailed,
                None,
            );
        }
    };
    match rx.recv_timeout(TIMEOUT) {
        Ok(outcome) => outcome,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // 真正的超时：线程仍在跑（可能卡在 shell 模态 UI），不 join，按失败处理。
            RecycleOutcome::not_run(caller_apartment, "TIMEOUT", RecycleAbort::Timeout, None)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            // 通道断开 = 发送端已随工作线程结束而丢弃，线程此时已终止；join 会立即返回，
            // 用它区分「线程 panic」与「正常退出但没有发送结果」——两者都不是超时。
            match handle.join() {
                Ok(()) => RecycleOutcome::not_run(
                    caller_apartment,
                    "EXITED",
                    abort_from_recv_error(mpsc::RecvTimeoutError::Disconnected, false),
                    None,
                ),
                Err(payload) => RecycleOutcome::not_run(
                    caller_apartment,
                    "PANICKED",
                    abort_from_recv_error(mpsc::RecvTimeoutError::Disconnected, true),
                    Some(panic_payload_text(payload.as_ref())),
                ),
            }
        }
    }
}

/// 当前线程是否持有 impersonation 令牌（`OpenThreadToken(..., open_as_self=true)`）。
#[cfg(windows)]
fn thread_impersonating() -> Option<bool> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: token 可写；线程句柄为伪句柄，无需关闭。
    let ok = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) };
    if ok != 0 {
        // SAFETY: token 由 OpenThreadToken 产生，成对关闭。
        unsafe { CloseHandle(token) };
        return Some(true);
    }
    // 失败通常就是 ERROR_NO_TOKEN（没有 impersonation）；其他错误按未知处理。
    let error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    const ERROR_NO_TOKEN: i32 = 1008;
    if error == ERROR_NO_TOKEN {
        Some(false)
    } else {
        None
    }
}

/// 采集当前（进程）令牌的用户 SID、`TokenIsRestricted`、restricting SID 数、完整性级别。
#[cfg(windows)]
fn token_facts(impersonating: Option<bool>) -> TokenFacts {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: token 可写；进程句柄是伪句柄。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return TokenFacts::default();
    }
    let facts = TokenFacts {
        user_sid: token_user_sid(token).unwrap_or_default(),
        restricted: token_is_restricted(token),
        restricting_sids: token_restricted_sid_count(token),
        integrity: token_integrity_label(token),
        impersonating,
    };
    // SAFETY: 与 OpenProcessToken 配对。
    unsafe { CloseHandle(token) };
    facts
}

/// SID 固定头长度：`Revision`(1) + `SubAuthorityCount`(1) + `IdentifierAuthority`(6)。
#[cfg(any(windows, test))]
const SID_HEADER_LEN: usize = 8;

/// `SID_MAX_SUB_AUTHORITIES`（`winnt.h`）：一个 SID 最多 15 个子授权。
#[cfg(any(windows, test))]
const SID_MAX_SUB_AUTHORITIES: usize = 15;

/// 校验 SID 缓冲区并返回其声明总长度（固定头 + 子授权）。
///
/// 以下任一情况返回 `None`，调用方据此输出「未知」，**不得继续读**：
/// 空缓冲区、不足固定头、`SubAuthorityCount` 超过 [`SID_MAX_SUB_AUTHORITIES`]、
/// 或声明长度超过实际可用字节（截断）。读取全部走安全切片下标，不 panic、不越界。
#[cfg(any(windows, test))]
#[must_use]
fn sid_declared_len(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < SID_HEADER_LEN {
        return None;
    }
    let count = usize::from(bytes[1]);
    if count > SID_MAX_SUB_AUTHORITIES {
        return None;
    }
    // count <= 15，`SID_HEADER_LEN + count * 4` 不会溢出。
    let declared = SID_HEADER_LEN + count * 4;
    if declared > bytes.len() {
        return None;
    }
    Some(declared)
}

/// 读取 SID 的最后一个子授权（完整性级别 RID 用）。
///
/// 无子授权（`SubAuthorityCount = 0`）或缓冲区非法/截断时返回 `None`。
#[cfg(any(windows, test))]
#[must_use]
fn sid_last_sub_authority(bytes: &[u8]) -> Option<u32> {
    let declared = sid_declared_len(bytes)?;
    let count = usize::from(bytes[1]);
    if count == 0 {
        return None;
    }
    let offset = declared - 4;
    Some(u32::from_le_bytes(
        bytes[offset..offset + 4].try_into().ok()?,
    ))
}

/// SID 字节 → `S-1-…` 字符串（纯 helper，可在任意平台单测）。
///
/// 缓冲区非法/截断时返回 `None`（显示为「未知」），绝不按声明的
/// `SubAuthorityCount` 越界读。
#[cfg(any(windows, test))]
#[must_use]
fn sid_bytes_to_string(bytes: &[u8]) -> Option<String> {
    let declared = sid_declared_len(bytes)?;
    let revision = bytes[0];
    let authority = bytes[2..SID_HEADER_LEN]
        .iter()
        .fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte));
    let count = usize::from(bytes[1]);
    debug_assert_eq!(SID_HEADER_LEN + count * 4, declared);
    let mut text = format!("S-{revision}-{authority}");
    for index in 0..count {
        let offset = SID_HEADER_LEN + index * 4;
        let value = u32::from_le_bytes(bytes[offset..offset + 4].try_into().ok()?);
        let _ = write!(text, "-{value}");
    }
    Some(text)
}

/// 完整性级别 RID → 标签（`TokenIntegrityLevel` SID 的最后一个子授权）。
#[cfg(any(windows, test))]
#[must_use]
fn integrity_label_from_rid(rid: u32) -> &'static str {
    match rid {
        0x0000 => "Untrusted",
        0x1000 => "Low",
        0x2000 => "Medium",
        0x3000 => "High",
        0x4000 => "System",
        0x5000 => "Protected",
        _ => "其他",
    }
}

/// 从 `GetTokenInformation` 的输出缓冲区里取出 SID 字节切片。
///
/// `TOKEN_USER` 与 `TOKEN_MANDATORY_LABEL` 的首字段都是 `SID_AND_ATTRIBUTES`，其 `Sid`
/// 指针指向同一缓冲区。这里显式校验：缓冲区至少容纳结构体（`header_len`）、SID 指针非空、
/// SID 落在结构体之后且在缓冲区内、SID 声明的长度不越过缓冲区末尾；任一不满足返回 `None`。
/// 校验通过后返回从 SID 起始处到缓冲区末尾的只读切片，后续读取全部由
/// [`sid_declared_len`] 约束。
#[cfg(any(windows, test))]
fn sid_slice_from_token_buffer(buffer: &[u8], header_len: usize) -> Option<&[u8]> {
    if buffer.len() < header_len {
        return None;
    }
    // SAFETY: 已确认 buffer.len() >= header_len，且 TOKEN_USER / TOKEN_MANDATORY_LABEL 的
    // 首字段都是 `SID_AND_ATTRIBUTES.Sid`（指针）。`read_unaligned` 允许 buffer 未按指针对齐；
    // 读取范围严格限制在已校验的 header_len 内。
    let sid_ptr = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<*const u8>()) };
    if sid_ptr.is_null() {
        return None;
    }
    let buffer_start = buffer.as_ptr() as usize;
    let sid_start = sid_ptr as usize;
    let offset = sid_start.checked_sub(buffer_start)?;
    // SID 必须位于结构体之后、缓冲区之内；越界（含指向其它分配）一律拒绝。
    if offset < header_len || offset >= buffer.len() {
        return None;
    }
    let sid_bytes = &buffer[offset..];
    // 校验 SID 自身声明的长度不超出缓冲区末尾。
    sid_declared_len(sid_bytes)?;
    Some(sid_bytes)
}

#[cfg(windows)]
fn token_user_sid(token: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_USER, TokenUser};

    let mut size: u32 = 0;
    // SAFETY: 先取长度；buffer 为空且长度为 0 是文档允许的。
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut size) };
    if size == 0 {
        return None;
    }
    let mut buffer = vec![0u8; size as usize];
    // SAFETY: buffer 容量与长度一致；成功时 API 在缓冲区写入 TOKEN_USER（含 SID）。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    };
    if ok == 0 {
        return None;
    }
    // 读取前校验缓冲区长度与 SID 指针偏移；非法返回 None（不按未校验指针读 SID）。
    let sid_bytes = sid_slice_from_token_buffer(&buffer, std::mem::size_of::<TOKEN_USER>())?;
    sid_bytes_to_string(sid_bytes)
}

/// `TokenIsRestricted = 40`（`BOOLEAN`）。
#[cfg(windows)]
fn token_is_restricted(token: windows_sys::Win32::Foundation::HANDLE) -> Option<bool> {
    use windows_sys::Win32::Security::GetTokenInformation;
    const TOKEN_IS_RESTRICTED: i32 = 40;
    // 注意：BOOLEAN 由 API 按 4 字节写入，缓冲区必须是 4 字节（用 u32 而不是 u8，避免越界写）。
    let mut value: u32 = 0;
    let mut size: u32 = 0;
    // SAFETY: 出参是 4 字节可写缓冲，长度与实际分配一致。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_IS_RESTRICTED,
            std::ptr::from_mut(&mut value).cast(),
            4,
            &mut size,
        )
    };
    if ok == 0 { None } else { Some(value != 0) }
}

/// `TokenRestrictedSids = 11`（`TOKEN_GROUPS`：`DWORD GroupCount` + 数组）。
#[cfg(windows)]
fn token_restricted_sid_count(token: windows_sys::Win32::Foundation::HANDLE) -> Option<u32> {
    use windows_sys::Win32::Security::GetTokenInformation;
    const TOKEN_RESTRICTED_SIDS: i32 = 11;
    let mut size: u32 = 0;
    // SAFETY: 先取长度。
    unsafe {
        GetTokenInformation(
            token,
            TOKEN_RESTRICTED_SIDS,
            std::ptr::null_mut(),
            0,
            &mut size,
        )
    };
    if size == 0 {
        return None;
    }
    let mut buffer = vec![0u8; size as usize];
    // SAFETY: buffer 容量与长度一致；TOKEN_GROUPS 首字段是 GroupCount。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_RESTRICTED_SIDS,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    };
    if ok == 0 {
        return None;
    }
    // 防御：TOKEN_GROUPS 首字段是 DWORD GroupCount；成功返回至少应写入 4 字节。
    if buffer.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([
        buffer[0], buffer[1], buffer[2], buffer[3],
    ]))
}

/// `TokenIntegrityLevel = 25`（`TOKEN_MANDATORY_LABEL`：`SID_AND_ATTRIBUTES` →
/// 完整性 SID 的最后一个子授权）。
#[cfg(windows)]
fn token_integrity_label(token: windows_sys::Win32::Foundation::HANDLE) -> &'static str {
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_MANDATORY_LABEL};
    const TOKEN_INTEGRITY_LEVEL: i32 = 25;
    let mut size: u32 = 0;
    // SAFETY: 先取长度。
    unsafe {
        GetTokenInformation(
            token,
            TOKEN_INTEGRITY_LEVEL,
            std::ptr::null_mut(),
            0,
            &mut size,
        )
    };
    if size == 0 {
        return "未知";
    }
    let mut buffer = vec![0u8; size as usize];
    // SAFETY: buffer 容量与长度一致；成功时 API 在缓冲区写入 TOKEN_MANDATORY_LABEL（含 SID）。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_INTEGRITY_LEVEL,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    };
    if ok == 0 {
        return "未知";
    }
    // 读取前校验结构体长度、SID 指针偏移与 SID 声明长度；非法一律「未知」。
    let Some(sid_bytes) =
        sid_slice_from_token_buffer(&buffer, std::mem::size_of::<TOKEN_MANDATORY_LABEL>())
    else {
        return "未知";
    };
    let Some(rid) = sid_last_sub_authority(sid_bytes) else {
        return "未知";
    };
    integrity_label_from_rid(rid)
}

/// 当前线程的 COM 套间标签（`CoGetApartmentType`）。
///
/// `NONE` = 该线程没有初始化 COM；`STA`/`MTA`/`NA`/`MAIN-STA` 来自 `APTTYPE`。
#[cfg(windows)]
fn apartment_label_current_thread() -> &'static str {
    use windows_sys::Win32::System::Com::{
        APTTYPE_MAINSTA, APTTYPE_MTA, APTTYPE_NA, APTTYPE_STA, CoGetApartmentType,
    };
    let mut apartment_type = 0;
    let mut qualifier = 0;
    // SAFETY: 两个出参都是可写的局部变量。
    let hr = unsafe { CoGetApartmentType(&mut apartment_type, &mut qualifier) };
    if hr != 0 {
        return "NONE";
    }
    match apartment_type {
        APTTYPE_STA => "STA",
        APTTYPE_MTA => "MTA",
        APTTYPE_NA => "NA",
        APTTYPE_MAINSTA => "MAIN-STA",
        _ => "OTHER",
    }
}

/// 回收站目录 `\<卷\>\$Recycle.Bin\<当前用户 SID\>`。
#[cfg(windows)]
fn recycle_bin_dir_of(path: &Path) -> Option<PathBuf> {
    let volume_root = volume_root_of(path)?;
    let sid = current_user_sid()?;
    Some(volume_root.join("$Recycle.Bin").join(sid))
}

/// 回收站目录写探测（**仅诊断**，不参与决策）：能否在该目录创建并删除临时文件。
///
/// 教训：把预检当门禁会在 false-negative 时把本可回收的文件回退成永久删除，
/// 因此这里只记录事实，判据仍由「shell 是否真的建了条目」决定。
#[cfg(windows)]
fn probe_bin_writable(dir: &Path) -> Option<bool> {
    let probe = dir.join(format!("ffmpegfreeui-rs-rb-probe-{}", std::process::id()));
    match std::fs::write(&probe, b"x") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            Some(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Some(false),
        Err(_) => None,
    }
}

/// `$I` 元数据扫描的重试次数：shell 先把文件数据落到 `$R`，`$I` 可能稍晚出现。
#[cfg(any(windows, test))]
const RECYCLE_VERIFY_ATTEMPTS: u32 = 10;

/// `$I` 元数据扫描的重试间隔（10 × 50 ms ≈ 500 ms 总预算）。
#[cfg(any(windows, test))]
const RECYCLE_VERIFY_INTERVAL: Duration = Duration::from_millis(50);

/// 回收站校验：以回收站 `$I` 元数据是否命中**本次文件**为准；短暂重试以容忍 shell
/// 写完文件数据后才落 `$I` 的时间差（10 × 50 ms，总计约 500 ms）。
///
/// 整卷 `SHQueryRecycleBinW` 增量只在最后作为诊断等级（`BinDelta`）记录：它不是本文件
/// 专属证据，并发删除的其它文件也会让整卷计数增加，因此**不能**据此提前判成功。
#[cfg(windows)]
fn verify_recycled(
    path: &Path,
    volume_root: Option<&Path>,
    bin_before: Option<RecycleBinSnapshot>,
    size_before: u64,
    started_at: std::time::SystemTime,
) -> (RecycleProof, bool) {
    let mut metadata_hit = false;
    for attempt in 0..RECYCLE_VERIFY_ATTEMPTS {
        if recycle_metadata_matches(path, size_before, started_at) {
            metadata_hit = true;
            break;
        }
        if attempt + 1 < RECYCLE_VERIFY_ATTEMPTS {
            std::thread::sleep(RECYCLE_VERIFY_INTERVAL);
        }
    }
    // 只有 `$I` 命中才可能返回 Metadata；仅整卷增量降级为诊断等级 BinDelta。
    let bin_delta =
        recycle_bin_delta_confirmed(bin_before, volume_root.and_then(query_recycle_bin));
    (
        recycle_proof_from_evidence(metadata_hit, bin_delta),
        metadata_hit,
    )
}

/// 在当前用户的回收站目录里找本次删除的 `$I` 元数据。
#[cfg(windows)]
fn recycle_metadata_matches(
    path: &Path,
    size_before: u64,
    started_at: std::time::SystemTime,
) -> bool {
    let Some(bin_dir) = recycle_bin_dir_of(path) else {
        return false;
    };
    recycle_metadata_matches_in(&bin_dir, path, size_before, started_at)
}

/// 在指定回收站目录里找本次删除的 `$I` 元数据（目录可注入，便于单测）。
///
/// 判据（任一成立即可）：`$I` 里记录的原始路径与本路径相同；或 文件名 + 原始大小都相同
/// 且删除时间不早于本次操作（`$I` 名与 `$R` 名同源，无法事先知道）。
#[cfg(windows)]
fn recycle_metadata_matches_in(
    bin_dir: &Path,
    path: &Path,
    size_before: u64,
    started_at: std::time::SystemTime,
) -> bool {
    let Ok(entries) = std::fs::read_dir(bin_dir) else {
        return false;
    };
    let expected_path = path.as_os_str().to_string_lossy().to_string();
    let expected_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    // 容忍 shell 侧时间戳精度差：删除时间只要不早于操作前 2 秒即算本次。
    let not_before = started_at
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(started_at);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("$I") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > 64 * 1024 {
            continue;
        }
        if let Ok(modified) = metadata.modified()
            && modified < not_before
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        let Some(original) = decode_recycle_metadata_path(&bytes) else {
            continue;
        };
        if paths_equal_ignoring_case(&original, &expected_path) {
            return true;
        }
        // 元数据里的原始大小在 `$I` 头部第 8..16 字节。
        let recorded_size = bytes
            .get(8..16)
            .and_then(|slice| <[u8; 8]>::try_from(slice).ok())
            .map(u64::from_le_bytes)
            .unwrap_or(u64::MAX);
        if size_before > 0
            && recorded_size == size_before
            && paths_equal_ignoring_case(
                Path::new(&original)
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default()
                    .as_str(),
                &expected_name,
            )
        {
            return true;
        }
    }
    false
}

/// 两个路径是否相同（Windows 路径大小写不敏感，忽略末尾分隔符）。
#[cfg(windows)]
fn paths_equal_ignoring_case(left: &str, right: &str) -> bool {
    left.trim_end_matches(['\\', '/'])
        .eq_ignore_ascii_case(right.trim_end_matches(['\\', '/']))
}

/// 文件所在卷的根（如 `C:\`）：优先 `GetVolumePathNameW`，失败时退回盘符前缀。
#[cfg(windows)]
fn volume_root_of(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut buffer = vec![0u16; 512];
    // SAFETY: wide 以 NUL 结尾且在调用期间存活；buffer 容量与传入长度一致。
    let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
    if ok != 0 {
        let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(0);
        if length > 0 {
            let root = String::from_utf16_lossy(&buffer[..length]);
            if !root.is_empty() {
                return Some(PathBuf::from(root));
            }
        }
    }
    // 回退：`C:\dir\file` → `C:\`；UNC/相对路径没有盘符根，返回 None（校验退化为 `$I` 扫描）。
    let text = path.as_os_str().to_string_lossy().to_string();
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return Some(PathBuf::from(format!("{}:\\", &text[..1])));
    }
    None
}

/// `SHQueryRecycleBinW` 查询某卷回收站条目数/总字节数；HRESULT 非 0（受限令牌、非本地卷、
/// shell namespace 不可用）返回 `None`。
#[cfg(windows)]
fn query_recycle_bin(volume_root: &Path) -> Option<RecycleBinSnapshot> {
    query_recycle_bin_with_hr(volume_root).0
}

/// 同 [`query_recycle_bin`]，额外返回 `SHQueryRecycleBinW` 的 HRESULT（诊断用）。
#[cfg(windows)]
fn query_recycle_bin_with_hr(volume_root: &Path) -> (Option<RecycleBinSnapshot>, Option<i32>) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW};

    let mut root = volume_root.as_os_str().encode_wide().collect::<Vec<u16>>();
    root.push(0);
    let mut info = SHQUERYRBINFO {
        cbSize: u32::try_from(std::mem::size_of::<SHQUERYRBINFO>()).unwrap_or(0),
        i64Size: 0,
        i64NumItems: 0,
    };
    // SAFETY: root 以 NUL 结尾且在调用期间存活；info 已按文档填写 cbSize。
    let hr = unsafe { SHQueryRecycleBinW(root.as_ptr(), &mut info) };
    if hr != 0 {
        return (None, Some(hr));
    }
    (
        Some(RecycleBinSnapshot {
            num_items: info.i64NumItems,
            size: info.i64Size,
        }),
        Some(0),
    )
}

/// 当前进程令牌的用户 SID 字符串（`S-1-5-21-…`）。
///
/// 用 `OpenProcessToken` + `GetTokenInformation(TokenUser)` 而不是
/// `WindowsIdentity::GetCurrent()`：受限令牌无法被复制，托管 API 在沙箱内会抛
/// `Invalid token for impersonation`。
#[cfg(windows)]
fn current_user_sid() -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
    // SAFETY: token 可写；进程句柄为伪句柄，无需关闭。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let mut size: u32 = 0;
    // SAFETY: 第一次调用只取所需长度（buffer 为空、长度为 0 是文档允许的）。
    unsafe {
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut size);
    }
    if size == 0 {
        // SAFETY: token 由 OpenProcessToken 产生，成对关闭。
        unsafe { CloseHandle(token) };
        return None;
    }
    let mut buffer = vec![0u8; size as usize];
    // SAFETY: buffer 容量与传入长度一致；成功时内容是 TOKEN_USER。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    };
    // SAFETY: 与 OpenProcessToken 成对。
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return None;
    }
    // 读取前校验缓冲区长度与 SID 指针偏移；非法返回 None（不按未校验指针读 SID）。
    let sid_bytes = sid_slice_from_token_buffer(&buffer, std::mem::size_of::<TOKEN_USER>())?;
    sid_bytes_to_string(sid_bytes)
}

#[cfg(target_os = "linux")]
fn open_directory(directory: &Path) -> Result<(), RevealError> {
    // 优先 xdg-open；容器/精简系统没有时回退 gio open。
    let candidates: &[(&str, &[&str])] = &[("xdg-open", &[]), ("gio", &["open"])];
    let mut tried = Vec::new();
    for (program, prefix_args) in candidates {
        tried.push(*program);
        match spawn_detached(program, prefix_args, directory) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(RevealError::Spawn { program, source }),
        }
    }
    Err(RevealError::NoLauncher { tried })
}

#[cfg(windows)]
fn open_directory(directory: &Path) -> Result<(), RevealError> {
    // Windows：ShellExecuteW 交给系统外壳打开目录（不直接 spawn explorer）。
    open_with_shell(directory).map_err(|error| RevealError::Spawn {
        program: "ShellExecuteW",
        source: std::io::Error::other(error),
    })
}

/// Windows：用默认关联程序打开文件（`ShellExecuteW`，不创建控制台窗口）。
#[cfg(windows)]
pub fn open_file(path: &Path) -> Result<(), String> {
    open_with_shell(path)
}

/// Windows：`ShellExecuteW("open", path)`；文件/目录共用。
#[cfg(windows)]
fn open_with_shell(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: 两个 PCWSTR 都以 NUL 结尾且在调用期间存活；hwnd/参数/目录传空表示默认。
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        Err(format!(
            "ShellExecuteW 打开失败（{}）：返回 {}",
            path.display(),
            result as isize
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn open_directory(directory: &Path) -> Result<(), RevealError> {
    spawn_detached("xdg-open", &[], directory).map_err(|source| RevealError::Spawn {
        program: "xdg-open",
        source,
    })
}

/// 分离启动文件管理器：stdin/stdout/stderr 全部丢弃，不等待进程结束。
#[cfg(unix)]
fn spawn_detached(
    program: &'static str,
    prefix_args: &[&'static str],
    directory: &Path,
) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;

    let mut command = std::process::Command::new(program);
    command
        .args(prefix_args)
        .arg(directory)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // 新进程组：文件管理器不继承我们的进程组，避免被任务终止操作误杀。
    command.process_group(0);
    let mut child = command.spawn()?;
    // 不让文件管理器成为僵尸：交给后台线程收尸（spawn 失败也无妨）。
    let _ = std::thread::Builder::new()
        .name("ffmpegfreeui-rs-reveal-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// 非 Unix 且非 Windows 平台（如 wasm/redox）：无原生外壳，退回 `xdg-open`。
#[cfg(all(not(unix), not(windows)))]
fn spawn_detached(
    program: &'static str,
    prefix_args: &[&'static str],
    directory: &Path,
) -> std::io::Result<()> {
    crate::command::new(program)
        .args(prefix_args)
        .arg(directory)
        .spawn()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffmpeg::test_support::TempDir;

    #[test]
    fn empty_path_is_rejected() {
        let err = reveal_in_file_manager("").expect_err("空路径应报错");
        assert!(matches!(err, RevealError::EmptyPath));
        assert!(err.to_string().contains("路径"));
    }

    #[test]
    fn file_resolves_to_existing_parent_without_launching() {
        let dir = TempDir::new("reveal");
        let file = dir.path().join("输出.mkv");
        std::fs::write(&file, b"x").unwrap();
        // 只校验路径推导，不真正打开文件管理器（测试环境无显示器）。
        let resolved = if file.is_dir() {
            file.clone()
        } else {
            file.parent().unwrap().to_path_buf()
        };
        assert_eq!(resolved, std::path::absolute(dir.path()).unwrap());
    }

    // ---- 批量定位（纯函数 / 注入后端） ----

    #[derive(Debug)]
    enum FakeShow {
        Ok(bool),
        Err,
    }

    #[derive(Debug)]
    struct FakeLauncher {
        show: FakeShow,
        opened: std::sync::Mutex<Vec<PathBuf>>,
        fail: std::sync::Mutex<Vec<PathBuf>>,
    }

    impl FakeLauncher {
        fn new(show: FakeShow) -> Self {
            Self {
                show,
                opened: std::sync::Mutex::new(Vec::new()),
                fail: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl RevealLauncher for FakeLauncher {
        fn show_items(&self, _paths: &[PathBuf]) -> std::io::Result<bool> {
            match self.show {
                FakeShow::Ok(value) => Ok(value),
                FakeShow::Err => Err(std::io::Error::other("无 D-Bus 会话")),
            }
        }

        fn open_directory(&self, directory: &Path) -> std::io::Result<()> {
            if self.fail.lock().unwrap().contains(&directory.to_path_buf()) {
                return Err(std::io::Error::other("无法打开目录"));
            }
            self.opened.lock().unwrap().push(directory.to_path_buf());
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_uri_percent_encodes_reserved_and_non_ascii() {
        assert_eq!(
            file_uri(Path::new("/tmp/输出 文件.mkv")),
            "file:///tmp/%E8%BE%93%E5%87%BA%20%E6%96%87%E4%BB%B6.mkv"
        );
        assert_eq!(
            file_uri(Path::new("/tmp/a#b%c?.mkv")),
            "file:///tmp/a%23b%25c%3F.mkv"
        );
        // 保留字符与未保留字符：`/ - . _ ~` 不编码。
        assert_eq!(
            file_uri(Path::new("/tmp/plain-1_2.3~.mkv")),
            "file:///tmp/plain-1_2.3~.mkv"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dedupe_and_directory_grouping() {
        let paths = vec![
            PathBuf::from("/media/a/x.mkv"),
            PathBuf::from("/media/a/y.mkv"),
            PathBuf::from("/media/b/z.mkv"),
            PathBuf::from("/media/a/x.mkv"),
        ];
        let unique = dedupe_paths(&paths);
        assert_eq!(unique.len(), 3, "重复路径只保留一次");
        let dirs = batch_directories(&unique);
        assert_eq!(
            dirs,
            vec![PathBuf::from("/media/a"), PathBuf::from("/media/b")],
            "同一父目录只回退打开一次，且顺序确定"
        );
        assert!(dedupe_paths(&[PathBuf::new()]).is_empty(), "空路径被忽略");
        assert!(batch_directories(&[]).is_empty());
    }

    /// 同目录条目必须合并成一次 shell 调用（一个窗口多选），
    /// 不能每个文件各弹一个资源管理器窗口。
    #[cfg(windows)]
    #[test]
    fn group_items_by_parent_merges_same_directory_and_dedupes() {
        let paths = [
            PathBuf::from("C:\\输出\\a.mkv"),
            PathBuf::from("C:\\输出\\b.mkv"),
            PathBuf::from("C:\\其它\\c.mkv"),
            PathBuf::from("C:\\输出\\a.mkv"),
        ];
        let groups = group_items_by_parent(paths.iter());
        assert_eq!(groups.len(), 2, "两个父目录 → 两次调用：{groups:?}");
        assert_eq!(groups[0].0, PathBuf::from("C:\\输出"));
        assert_eq!(
            groups[0].1,
            vec![
                PathBuf::from("C:\\输出\\a.mkv"),
                PathBuf::from("C:\\输出\\b.mkv")
            ],
            "同一目录的条目合并并去重（保持首次出现顺序）"
        );
        assert_eq!(groups[1].0, PathBuf::from("C:\\其它"));
        assert!(group_items_by_parent([].iter()).is_empty());
    }

    #[test]
    fn dbus_argv_contains_file_uris() {
        let uris = vec![
            "file:///tmp/a.mkv".to_owned(),
            "file:///tmp/b%20%E6%96%87%E4%BB%B6.mkv".to_owned(),
        ];
        let gdbus = gdbus_show_items_argv(&uris);
        assert_eq!(gdbus[0], "call");
        assert!(
            gdbus
                .iter()
                .any(|arg| arg == "org.freedesktop.FileManager1")
        );
        let array = &gdbus[8];
        assert!(array.starts_with('[') && array.ends_with(']'));
        assert!(array.contains("file:///tmp/a.mkv"));
        assert!(array.contains("file:///tmp/b%20%E6%96%87%E4%BB%B6.mkv"));
        assert_eq!(gdbus[9], "", "startup id 为空字符串");

        let dbus_send = dbus_send_show_items_argv(&uris);
        assert!(
            dbus_send
                .iter()
                .any(|arg| arg == "--dest=org.freedesktop.FileManager1")
        );
        let array = dbus_send
            .iter()
            .find(|arg| arg.starts_with("array:string:"))
            .expect("dbus-send 应包含 array:string: 参数");
        assert!(array.contains("\"file:///tmp/a.mkv\""));
        assert!(dbus_send.iter().any(|arg| arg == "string:"));
    }

    #[test]
    fn reveal_many_prefers_show_items() {
        let launcher = FakeLauncher::new(FakeShow::Ok(true));
        let paths = vec![
            PathBuf::from("/media/a/x.mkv"),
            PathBuf::from("/media/a/y.mkv"),
        ];
        let outcome = reveal_many_with(&paths, &launcher);
        assert_eq!(outcome.selected, paths, "ShowItems 成功时直接批量选中");
        assert!(outcome.opened_dirs.is_empty());
        assert!(outcome.failures.is_empty());
        assert!(outcome.is_success());
        assert!(outcome.summary().contains("已定位 2 个文件"));
    }

    #[cfg(unix)]
    #[test]
    fn reveal_many_falls_back_to_grouped_directories() {
        let launcher = FakeLauncher::new(FakeShow::Ok(false));
        let paths = vec![
            PathBuf::from("/media/a/x.mkv"),
            PathBuf::from("/media/a/y.mkv"),
            PathBuf::from("/media/b/z.mkv"),
        ];
        let outcome = reveal_many_with(&paths, &launcher);
        assert!(outcome.selected.is_empty());
        assert_eq!(
            outcome.opened_dirs,
            vec![PathBuf::from("/media/a"), PathBuf::from("/media/b")]
        );
        assert_eq!(launcher.opened.lock().unwrap().len(), 2);
        assert!(outcome.is_success());
        assert!(outcome.summary().contains("已打开 2 个目录"));
    }

    #[cfg(unix)]
    #[test]
    fn reveal_many_falls_back_on_show_items_error_and_reports_failures() {
        let launcher = FakeLauncher::new(FakeShow::Err);
        launcher
            .fail
            .lock()
            .unwrap()
            .push(PathBuf::from("/media/b"));
        let paths = vec![
            PathBuf::from("/media/a/x.mkv"),
            PathBuf::from("/media/b/z.mkv"),
        ];
        let outcome = reveal_many_with(&paths, &launcher);
        assert_eq!(outcome.opened_dirs, vec![PathBuf::from("/media/a")]);
        assert_eq!(outcome.failures.len(), 1, "打开失败的目录进入失败明细");
        assert_eq!(outcome.failures[0].path, PathBuf::from("/media/b"));
        assert!(!outcome.is_success());
        assert!(outcome.summary().contains("失败 1 个"));
    }

    #[test]
    fn reveal_many_empty_input_is_noop() {
        let launcher = FakeLauncher::new(FakeShow::Err);
        assert_eq!(reveal_many_with(&[], &launcher), RevealOutcome::default());
    }

    /// 真实回退冒烟（手动运行）：把 PATH 临时换成只含假 `xdg-open` 的目录（无 gdbus/dbus-send/gio），
    /// 验证无 D-Bus/FileManager1 时 `reveal_many` 回退为按目录打开且不 panic。
    /// 父测试不改写自身环境，只通过 `Command.env("PATH", ...)` 为隔离子进程设置初始 PATH。
    /// 运行：`--ignored reveal_many_real_fallback_without_launchers --nocapture`。
    #[test]
    #[ignore = "手动运行验证无 D-Bus 回退（通过子进程隔离设置 PATH）"]
    fn reveal_many_real_fallback_without_launchers() {
        const CHILD_ENV: &str = "FFMPEGFREEUI_RS_REVEAL_FALLBACK_CHILD";
        const ROOT_ENV: &str = "FFMPEGFREEUI_RS_REVEAL_FALLBACK_ROOT";
        const TEST_NAME: &str = "reveal_many_real_fallback_without_launchers";

        if std::env::var_os(CHILD_ENV).is_some() {
            let root =
                PathBuf::from(std::env::var_os(ROOT_ENV).expect("隔离子进程缺少临时目录路径"));
            let first = root.join("输出 一.mkv");
            let second = root.join("输出 二.mkv");
            let marker = root.join("opened-dirs.txt");
            let outcome = reveal_many(&[first, second]);
            eprintln!("[real reveal_many fallback] {outcome:?}");
            assert!(
                !outcome.opened_dirs.is_empty(),
                "无 gdbus/dbus-send 时应回退打开目录：{outcome:?}"
            );
            assert!(
                outcome.selected.is_empty(),
                "无 D-Bus 时不应有 ShowItems 选中"
            );
            // spawn_detached 是分离启动：等假 xdg-open 脚本落盘（≤2s）。
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let mut opened = String::new();
            while std::time::Instant::now() < deadline {
                opened = std::fs::read_to_string(&marker).unwrap_or_default();
                if opened.contains("reveal-fallback") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                opened.contains("reveal-fallback"),
                "假 xdg-open 应收到目录参数，实际：{opened:?}"
            );
            return;
        }

        use std::process::Command;

        let dir = TempDir::new("reveal-fallback");
        let first = dir.path().join("输出 一.mkv");
        let second = dir.path().join("输出 二.mkv");
        std::fs::write(&first, b"x").unwrap();
        std::fs::write(&second, b"x").unwrap();
        let bin = dir.path().join("fake-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let marker = dir.path().join("opened-dirs.txt");
        let script = bin.join("xdg-open");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho \"$1\" >> {:?}\nexit 0\n", marker),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let exe = std::env::current_exe().expect("定位当前测试程序");
        let output = Command::new(&exe)
            .args([TEST_NAME, "--ignored", "--nocapture", "--test-threads=1"])
            .env("PATH", &bin)
            .env(CHILD_ENV, "1")
            .env(ROOT_ENV, dir.path())
            .output()
            .expect("启动 reveal_many 回退隔离测试子进程");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "reveal_many 回退隔离子进程失败\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("1 passed; 0 failed"),
            "reveal_many 回退隔离子进程未恰好执行 1 个目标用例\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let opened = std::fs::read_to_string(&marker).unwrap_or_default();
        assert!(
            opened.contains("reveal-fallback"),
            "假 xdg-open 应收到目录参数，实际：{opened:?}"
        );
    }

    /// 真实桌面冒烟（手动运行）：`--ignored reveal_many_real_filemanager1`。
    /// 会在文件管理器中多选高亮两个临时文件；无 FileManager1/无 D-Bus 时回退打开目录。
    #[test]
    #[ignore = "真实桌面：会打开文件管理器；手动运行验证 FileManager1 路径"]
    fn reveal_many_real_filemanager1() {
        let dir = TempDir::new("reveal-many-real");
        let first = dir.path().join("输出 一.mkv");
        let second = dir.path().join("输出 二.mkv");
        std::fs::write(&first, b"x").unwrap();
        std::fs::write(&second, b"x").unwrap();
        let outcome = reveal_many(&[first, second]);
        eprintln!("[real reveal_many] {outcome:?}");
        assert!(
            !outcome.selected.is_empty() || !outcome.opened_dirs.is_empty(),
            "真实桌面应至少成功选中或回退打开目录：{outcome:?}"
        );
    }

    // ---- 回收站成功判据（不得把「静默永久删除」当成「删除到回收站」） ----

    fn snapshot(num_items: i64, size: i64) -> RecycleBinSnapshot {
        RecycleBinSnapshot { num_items, size }
    }

    #[test]
    fn bin_delta_requires_actual_increase() {
        assert!(recycle_bin_delta_confirmed(
            Some(snapshot(52, 1000)),
            Some(snapshot(53, 1000))
        ));
        assert!(recycle_bin_delta_confirmed(
            Some(snapshot(52, 1000)),
            Some(snapshot(52, 1786))
        ));
        assert!(
            !recycle_bin_delta_confirmed(Some(snapshot(52, 1000)), Some(snapshot(52, 1000))),
            "条目数与大小都没变时不得判成功"
        );
        assert!(
            !recycle_bin_delta_confirmed(Some(snapshot(52, 1000)), Some(snapshot(51, 900))),
            "条目减少（别人清空回收站）不得判成功"
        );
    }

    #[test]
    fn bin_delta_unavailable_is_not_evidence() {
        // 受限令牌下 SHQueryRecycleBinW 返回 E_ACCESSDENIED；查询不可用不能算成功证据。
        assert!(!recycle_bin_delta_confirmed(None, Some(snapshot(53, 1000))));
        assert!(!recycle_bin_delta_confirmed(Some(snapshot(52, 1000)), None));
        assert!(!recycle_bin_delta_confirmed(None, None));
    }

    #[test]
    fn confirmation_requires_metadata_and_shell_success_and_source_removed() {
        // 唯一成功形态：shell 成功 + 源消失 + `$I` 单文件元数据命中。
        assert!(recycle_attempt_confirmed(
            0,
            false,
            true,
            RecycleProof::Metadata
        ));
        // 仅整卷 BinDelta：并发删除的其它文件也会产生同样增量，不得单独判成功。
        assert!(
            !recycle_attempt_confirmed(0, false, true, RecycleProof::BinDelta),
            "仅整卷 BinDelta 不是本文件专属证据，不得声称「删除到回收站」"
        );
        // shell 说成功、文件消失，但回收站没有证据 → 这正是「静默永久删除」。
        assert!(
            !recycle_attempt_confirmed(0, false, true, RecycleProof::None),
            "无回收站证据时不得声称「删除到回收站」"
        );
        // 其余条件缺一不可。
        assert!(!recycle_attempt_confirmed(
            0,
            true,
            true,
            RecycleProof::Metadata
        ));
        assert!(!recycle_attempt_confirmed(
            5,
            false,
            true,
            RecycleProof::Metadata
        ));
        assert!(!recycle_attempt_confirmed(
            0,
            false,
            false,
            RecycleProof::Metadata
        ));
    }

    /// 回收站单文件证据：`$I` 命中优先且唯一可确认；仅整卷增量只能降级为诊断等级。
    #[test]
    fn evidence_priority_requires_single_file_metadata() {
        assert_eq!(
            recycle_proof_from_evidence(true, true),
            RecycleProof::Metadata,
            "$I 命中优先于整卷增量"
        );
        assert_eq!(
            recycle_proof_from_evidence(true, false),
            RecycleProof::Metadata
        );
        assert_eq!(
            recycle_proof_from_evidence(false, true),
            RecycleProof::BinDelta,
            "没有 $I 命中时，整卷增量只能降级为诊断等级"
        );
        assert_eq!(
            recycle_proof_from_evidence(false, false),
            RecycleProof::None
        );
        assert!(recycle_proof_from_evidence(true, false).confirmed());
        assert!(
            !recycle_proof_from_evidence(false, true).confirmed(),
            "BinDelta-only 不得确认成功"
        );
    }

    /// 回收站单文件证据：保留 10 × 50 ms（约 500 ms）的 `$I` 写入时间差重试预算。
    #[test]
    fn metadata_scan_retry_budget_stays_500ms() {
        assert_eq!(RECYCLE_VERIFY_ATTEMPTS, 10);
        assert_eq!(RECYCLE_VERIFY_INTERVAL, Duration::from_millis(50));
        assert_eq!(
            RECYCLE_VERIFY_INTERVAL * RECYCLE_VERIFY_ATTEMPTS,
            Duration::from_millis(500)
        );
    }

    /// 构造一条 Vista+ 版 `$I` 元数据。
    fn recycle_metadata(version: u64, size: u64, delete_ticks: u64, path: &str) -> Vec<u8> {
        let utf16: Vec<u16> = path.encode_utf16().collect();
        let mut bytes = Vec::with_capacity(28 + utf16.len() * 2);
        bytes.extend_from_slice(&version.to_le_bytes());
        bytes.extend_from_slice(&size.to_le_bytes());
        bytes.extend_from_slice(&delete_ticks.to_le_bytes());
        bytes.extend_from_slice(&(utf16.len() as u32).to_le_bytes());
        for unit in utf16 {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn decode_recycle_metadata_reads_original_path() {
        let path = r"C:/Users/测试/Project/报废 输入 120s_2026.12.12-15.33.02.mp4";
        let bytes = recycle_metadata(2, 786_480, 0, path);
        assert_eq!(decode_recycle_metadata_path(&bytes).as_deref(), Some(path));
    }

    #[test]
    fn decode_recycle_metadata_rejects_unsupported_and_truncated() {
        let path = r"C:\temp\a.mp4";
        // v1（Win9x/NT4）不解析。
        assert_eq!(
            decode_recycle_metadata_path(&recycle_metadata(1, 10, 0, path)),
            None
        );
        // 头部不完整。
        assert_eq!(decode_recycle_metadata_path(&[0u8; 27]), None);
        // 声明长度大于实际字节：按可用字节截断，不 panic、不越界。
        let mut bytes = recycle_metadata(2, 10, 0, path);
        bytes[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        let decoded = decode_recycle_metadata_path(&bytes).expect("应截断后仍解析");
        assert!(decoded.starts_with(r"C:\temp\a.mp4"), "实际：{decoded}");
        // 空路径。
        assert_eq!(
            decode_recycle_metadata_path(&recycle_metadata(2, 0, 0, "")),
            None
        );
    }

    // ---- SID 读取边界（纯 helper，Linux 也可单测） ----

    /// 构造 SID 字节缓冲：`Revision` + `SubAuthorityCount` + 6 字节 authority + 子授权。
    fn sid_bytes(revision: u8, authority: [u8; 6], sub_authorities: &[u32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(SID_HEADER_LEN + sub_authorities.len() * 4);
        bytes.push(revision);
        bytes.push(u8::try_from(sub_authorities.len()).expect("子授权数应能放进 u8"));
        bytes.extend_from_slice(&authority);
        for value in sub_authorities {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn sid_helpers_reject_empty_and_truncated_buffers_without_panic() {
        // 合法用户 SID：S-1-5-21-4218153329-1656218585-4226591478-1001。
        let valid = sid_bytes(
            1,
            [0, 0, 0, 0, 0, 5],
            &[21, 4_218_153_329, 1_656_218_585, 4_226_591_478, 1001],
        );
        assert_eq!(valid.len(), SID_HEADER_LEN + 5 * 4);
        assert_eq!(sid_declared_len(&valid), Some(valid.len()));
        assert_eq!(
            sid_bytes_to_string(&valid).as_deref(),
            Some("S-1-5-21-4218153329-1656218585-4226591478-1001")
        );
        assert_eq!(sid_last_sub_authority(&valid), Some(1001));

        // 空缓冲：所有 helper 都返回 None（不 panic、不越界读）。
        assert_eq!(sid_declared_len(&[]), None);
        assert_eq!(sid_last_sub_authority(&[]), None);
        assert_eq!(sid_bytes_to_string(&[]), None);

        // 任意长度截断（0..len）都必须安全返回 None。
        for len in 0..valid.len() {
            let truncated = &valid[..len];
            assert_eq!(sid_declared_len(truncated), None, "截断到 {len} 字节");
            assert_eq!(sid_last_sub_authority(truncated), None, "截断到 {len} 字节");
            assert_eq!(sid_bytes_to_string(truncated), None, "截断到 {len} 字节");
        }

        // 合法 SID 后有多余字节：只读声明长度，不影响解析。
        let mut with_extra = valid.clone();
        with_extra.extend_from_slice(&[0xAA; 8]);
        assert_eq!(
            sid_bytes_to_string(&with_extra),
            sid_bytes_to_string(&valid)
        );
        assert_eq!(sid_last_sub_authority(&with_extra), Some(1001));

        // 子授权数为 0：字符串可格式化，但「最后一个子授权」必须为 None。
        let no_sub = sid_bytes(1, [0, 0, 0, 0, 0, 5], &[]);
        assert_eq!(sid_bytes_to_string(&no_sub).as_deref(), Some("S-1-5"));
        assert_eq!(sid_last_sub_authority(&no_sub), None);

        // 子授权数超过 SID_MAX_SUB_AUTHORITIES：拒绝，绝不按声明越界读。
        let mut too_many = valid.clone();
        too_many[1] = 16;
        assert_eq!(sid_declared_len(&too_many), None);
        assert_eq!(sid_last_sub_authority(&too_many), None);
        assert_eq!(sid_bytes_to_string(&too_many), None);

        // 声明 5 个子授权但只给 4 个：截断 → None。
        let mut short = valid.clone();
        short.truncate(valid.len() - 4);
        assert_eq!(sid_declared_len(&short), None);
        assert_eq!(sid_last_sub_authority(&short), None);
    }

    /// 构造模拟 `GetTokenInformation` 输出：`header_len` 字节结构体 + SID，首字段写入指向 SID 的指针。
    fn token_buffer_with_sid(header_len: usize, sid: &[u8]) -> Vec<u8> {
        let mut buffer = vec![0u8; header_len + sid.len()];
        let sid_addr = buffer.as_ptr() as usize + header_len;
        buffer[..std::mem::size_of::<usize>()].copy_from_slice(&sid_addr.to_le_bytes());
        buffer[header_len..].copy_from_slice(sid);
        buffer
    }

    /// SID 读取边界：`TOKEN_USER` / `TOKEN_MANDATORY_LABEL` 的 SID 指针偏移与缓冲区边界校验。
    #[test]
    fn token_buffer_sid_slice_validates_offset_and_bounds() {
        let sid = sid_bytes(1, [0, 0, 0, 0, 0, 5], &[21, 1001]);
        // 合法布局：SID 位于结构体之后。
        let buffer = token_buffer_with_sid(16, &sid);
        let slice = sid_slice_from_token_buffer(&buffer, 16).expect("合法布局必须命中");
        assert_eq!(sid_bytes_to_string(slice), sid_bytes_to_string(&sid));

        // 缓冲区不足结构体长度：None（读取结构体之前就拒绝）。
        assert_eq!(sid_slice_from_token_buffer(&buffer[..8], 16), None);

        // 空 Sid 指针：None。
        let mut null_ptr = buffer.clone();
        null_ptr[..std::mem::size_of::<usize>()].fill(0);
        assert_eq!(sid_slice_from_token_buffer(&null_ptr, 16), None);

        // 指针指向结构体内部：偏移校验拒绝，不按未校验指针读 SID。
        let mut inside = buffer.clone();
        let inside_addr = inside.as_ptr() as usize + 4;
        inside[..std::mem::size_of::<usize>()].copy_from_slice(&inside_addr.to_le_bytes());
        assert_eq!(sid_slice_from_token_buffer(&inside, 16), None);

        // 指针指向缓冲区末尾之外：边界校验拒绝。
        let mut outside = buffer.clone();
        let outside_addr = outside.as_ptr() as usize + outside.len();
        outside[..std::mem::size_of::<usize>()].copy_from_slice(&outside_addr.to_le_bytes());
        assert_eq!(sid_slice_from_token_buffer(&outside, 16), None);

        // SID 声明长度超过缓冲区剩余字节：None（截断）。
        let truncated = token_buffer_with_sid(16, &sid[..sid.len() - 1]);
        assert_eq!(sid_slice_from_token_buffer(&truncated, 16), None);
    }

    #[test]
    fn integrity_rid_maps_to_labels_and_unknown_is_reported() {
        let high = sid_bytes(1, [0, 0, 0, 0, 0, 16], &[0x3000]);
        assert_eq!(sid_last_sub_authority(&high), Some(0x3000));
        for (rid, label) in [
            (0x0000, "Untrusted"),
            (0x1000, "Low"),
            (0x2000, "Medium"),
            (0x3000, "High"),
            (0x4000, "System"),
            (0x5000, "Protected"),
        ] {
            assert_eq!(integrity_label_from_rid(rid), label, "rid=0x{rid:04X}");
        }
        assert_eq!(integrity_label_from_rid(0x1234), "其他");
        // 完整性 SID 没有子授权时必须判「未知」而不是 panic。
        assert_eq!(
            sid_last_sub_authority(&sid_bytes(1, [0, 0, 0, 0, 0, 16], &[])),
            None
        );
    }

    // ---- 回收站诊断行（令牌/套间/HRESULT 必须可记录、可断言） ----

    fn sample_token() -> TokenFacts {
        TokenFacts {
            user_sid: "S-1-5-21-4218153329-1656218585-4226591478-1001".to_owned(),
            restricted: Some(false),
            restricting_sids: Some(0),
            integrity: "Medium",
            impersonating: Some(false),
        }
    }

    #[test]
    fn token_facts_text_covers_all_fields() {
        let text = sample_token().text();
        assert!(text.contains("sid=S-1-5-21-4218153329"), "{text}");
        assert!(text.contains("restricted=否"), "{text}");
        assert!(text.contains("restricting_sids=0"), "{text}");
        assert!(text.contains("integrity=Medium"), "{text}");
        assert!(text.contains("impersonation=否"), "{text}");
        // 未知值也要能打印，不能 panic 或输出空。
        let unknown = TokenFacts::default().text();
        assert!(unknown.contains("sid=未知"), "{unknown}");
        assert!(unknown.contains("restricted=未知"), "{unknown}");
        assert!(unknown.contains("restricting_sids=未知"), "{unknown}");
        assert!(unknown.contains("impersonation=未知"), "{unknown}");
        // 受限令牌形态。
        let restricted = TokenFacts {
            restricted: Some(true),
            restricting_sids: Some(4),
            integrity: "Low",
            impersonating: Some(true),
            ..sample_token()
        }
        .text();
        assert!(restricted.contains("restricted=是"), "{restricted}");
        assert!(restricted.contains("restricting_sids=4"), "{restricted}");
        assert!(restricted.contains("integrity=Low"), "{restricted}");
        assert!(restricted.contains("impersonation=是"), "{restricted}");
    }

    #[test]
    fn attempt_report_line_records_token_apartment_hr_and_snapshots() {
        let report = RecycleAttemptReport {
            token: sample_token(),
            bin_dir: None,
            qbin_hr: Some(0),
            caller_apartment: "MTA",
            worker_init_hr: 0,
            worker_apartment: "STA",
            operation_hr: 0,
            aborted: false,
            bin_writable: Some(true),
            bin_before: Some(snapshot(52, 11_428_392_685)),
            bin_after: Some(snapshot(52, 11_428_392_685)),
            metadata_hit: false,
            source_removed: true,
            proof: RecycleProof::None,
            abort: RecycleAbort::NotAborted,
            worker_panic: None,
        };
        let line = report.line();
        // 必须先给出产品自身令牌事实。
        assert!(line.contains("令牌：sid=S-1-5-21-"), "{line}");
        assert!(line.contains("restricted=否"), "{line}");
        assert!(line.contains("integrity=Medium"), "{line}");
        assert!(line.contains("impersonation=否"), "{line}");
        assert!(line.contains("调用线程套间=MTA"), "{line}");
        assert!(
            line.contains("专用线程 CoInitializeEx(STA)=0x00000000"),
            "{line}"
        );
        assert!(line.contains("套间=STA"), "{line}");
        assert!(line.contains("SHFileOperationW hr=0x00000000"), "{line}");
        assert!(line.contains("可写=是"), "{line}");
        assert!(
            line.contains("SHQueryRecycleBinW hr=0x00000000 52/11428392685→52/11428392685"),
            "{line}"
        );
        // 字段名是「证据等级」，取值为枚举名。
        assert!(line.contains("证据等级=None"), "{line}");
        assert!(line.contains("$I 扫描=未命中"), "{line}");
        assert!(
            line.contains("原因=回收站目录可写且 shell 返回成功"),
            "{line}"
        );
    }

    /// 回收站单文件证据：仅整卷 BinDelta（没有本文件 `$I` 命中）时必须如实判失败，原因要指出并发风险。
    #[test]
    fn bin_delta_only_report_is_not_confirmed() {
        let report = RecycleAttemptReport {
            token: sample_token(),
            bin_dir: Some(r"C:\$Recycle.Bin\S-1-5-21-1001".to_owned()),
            qbin_hr: Some(0),
            caller_apartment: "MTA",
            worker_init_hr: 0,
            worker_apartment: "STA",
            operation_hr: 0,
            aborted: false,
            bin_writable: Some(true),
            bin_before: Some(snapshot(56, 11_431_538_605)),
            bin_after: Some(snapshot(57, 11_432_325_085)),
            metadata_hit: false,
            source_removed: true,
            proof: RecycleProof::BinDelta,
            abort: RecycleAbort::NotAborted,
            worker_panic: None,
        };
        let line = report.line();
        assert!(line.contains("证据等级=BinDelta(仅整卷)"), "{line}");
        assert!(line.contains("$I 扫描=未命中"), "{line}");
        assert!(!line.contains("已确认进入回收站"), "{line}");
        assert!(line.contains("原因=整卷回收站条目/字节有增量"), "{line}");
        assert!(line.contains("并发删除"), "{line}");
        // 判定出口同样必须是失败：BinDelta 不能单独算成功。
        assert!(!recycle_attempt_confirmed(
            report.operation_hr,
            report.aborted,
            report.source_removed,
            report.proof
        ));
    }

    /// 回收站单文件证据：`$I` 单文件元数据命中时原因才是「已确认进入回收站」。
    #[test]
    fn metadata_report_confirms_single_file_evidence() {
        let report = RecycleAttemptReport {
            token: sample_token(),
            bin_dir: Some(r"C:\$Recycle.Bin\S-1-5-21-1001".to_owned()),
            qbin_hr: Some(0),
            caller_apartment: "MTA",
            worker_init_hr: 0,
            worker_apartment: "STA",
            operation_hr: 0,
            aborted: false,
            bin_writable: Some(true),
            bin_before: Some(snapshot(56, 11_431_538_605)),
            bin_after: Some(snapshot(57, 11_432_325_085)),
            metadata_hit: true,
            source_removed: true,
            proof: RecycleProof::Metadata,
            abort: RecycleAbort::NotAborted,
            worker_panic: None,
        };
        let line = report.line();
        assert!(line.contains("证据等级=Metadata(本文件 $I 命中)"), "{line}");
        assert!(line.contains("$I 扫描=命中"), "{line}");
        assert!(line.contains("原因=已确认进入回收站"), "{line}");
        assert!(recycle_attempt_confirmed(
            report.operation_hr,
            report.aborted,
            report.source_removed,
            report.proof
        ));
    }

    /// 线程未启动时 HRESULT 必须是「未执行」哨兵，不能是 0。
    #[test]
    fn not_started_thread_uses_skipped_sentinel() {
        let report = RecycleAttemptReport {
            token: sample_token(),
            bin_dir: None,
            qbin_hr: None,
            caller_apartment: "NONE",
            worker_init_hr: SKIPPED_OPERATION_HR as i32,
            worker_apartment: "TIMEOUT",
            operation_hr: SKIPPED_OPERATION_HR,
            aborted: false,
            bin_writable: Some(false),
            bin_before: None,
            bin_after: None,
            metadata_hit: false,
            source_removed: false,
            proof: RecycleProof::None,
            abort: RecycleAbort::Timeout,
            worker_panic: None,
        };
        let line = report.line();
        assert!(
            line.contains("专用线程 CoInitializeEx(STA)=未执行"),
            "未启动必须是「未执行」而不是 0x00000000：{line}"
        );
        assert!(line.contains("SHFileOperationW hr=未执行"), "{line}");
        assert!(line.contains("SHQueryRecycleBinW hr=未查询"), "{line}");
        assert!(line.contains("回收站目录=未知"), "{line}");
        assert!(line.contains("中止原因=超时"), "{line}");
        assert!(line.contains("原因=shell 调用超时"), "{line}");
        assert!(!line.contains("工作线程 panic"), "{line}");
        // 哨兵本身与 SKIPPED_OPERATION_HR 一致（i32 -1 ≡ u32::MAX）。
        assert_eq!(SKIPPED_OPERATION_HR as i32 as u32, SKIPPED_OPERATION_HR);
    }

    #[test]
    fn proof_label_and_text_helpers_agree() {
        assert_eq!(proof_label(RecycleProof::BinDelta), "BinDelta(仅整卷)");
        assert_eq!(
            proof_label(RecycleProof::Metadata),
            "Metadata(本文件 $I 命中)"
        );
        assert_eq!(proof_label(RecycleProof::None), "None");
        assert_eq!(abort_label(RecycleAbort::NotAborted), "无");
        assert_eq!(abort_label(RecycleAbort::Timeout), "超时");
        assert_eq!(abort_label(RecycleAbort::SpawnFailed), "线程创建失败");
        assert_eq!(abort_label(RecycleAbort::WorkerPanicked), "工作线程 panic");
        assert_eq!(abort_label(RecycleAbort::WorkerExited), "工作线程提前退出");
        assert_eq!(hr_text(SKIPPED_OPERATION_HR), "未执行");
        assert_eq!(hr_text(0), "0x00000000");
        assert_eq!(hr_text(0x8007_0005), "0x80070005");
        assert_eq!(snapshot_text(None), "不可用");
        assert_eq!(snapshot_text(Some(snapshot(3, 9))), "3/9");
    }
    /// 预检不可写 / 查询不可用时仍要如实打印事实，但不得再据此跳过 shell。
    #[test]
    fn unsupported_query_and_unwritable_bin_are_reported_not_fatal() {
        let report = RecycleAttemptReport {
            token: sample_token(),
            bin_dir: Some(r"C:\$Recycle.Bin\S-1-5-21-1001".to_owned()),
            qbin_hr: Some(-2147024891),
            caller_apartment: "NONE",
            worker_init_hr: 0,
            worker_apartment: "STA",
            operation_hr: 0,
            aborted: false,
            bin_writable: Some(false),
            bin_before: None,
            bin_after: None,
            metadata_hit: false,
            source_removed: true,
            proof: RecycleProof::None,
            abort: RecycleAbort::NotAborted,
            worker_panic: None,
        };
        let line = report.line();
        assert!(
            line.contains(r"回收站目录=C:\$Recycle.Bin\S-1-5-21-1001"),
            "{line}"
        );
        assert!(line.contains("可写=否"), "{line}");
        assert!(
            line.contains("SHQueryRecycleBinW hr=0x80070005 不可用→不可用"),
            "{line}"
        );
        // 关键：shell 已尝试过，原因不得再写「未调用 shell」（误判就出在这里）。
        assert!(!line.contains("未调用 shell"), "{line}");
        assert!(line.contains("证据等级=None"), "{line}");
    }

    /// 「确认阻断点后修正日志原因」——原因必须按实测事实分档。
    #[test]
    fn cause_hint_names_the_actual_blocker() {
        let base =
            |proof: RecycleProof, operation_hr: u32, writable: Option<bool>| RecycleAttemptReport {
                token: sample_token(),
                bin_dir: None,
                qbin_hr: Some(0),
                caller_apartment: "MTA",
                worker_init_hr: 0,
                worker_apartment: "STA",
                operation_hr,
                aborted: false,
                bin_writable: writable,
                bin_before: Some(snapshot(52, 1000)),
                bin_after: Some(snapshot(52, 1000)),
                metadata_hit: false,
                source_removed: true,
                proof,
                abort: RecycleAbort::NotAborted,
                worker_panic: None,
            };
        // 线程未执行 shell：原因必须是「未执行」档，而不是指向目录可写性。
        assert!(
            recycle_cause_hint(&base(RecycleProof::None, SKIPPED_OPERATION_HR, Some(false)))
                .contains("未执行 shell")
        );
        // shell 报错。
        assert!(
            recycle_cause_hint(&base(RecycleProof::None, 5, Some(true))).contains("返回错误码")
        );
        // 目录可写 + shell 返回 0 + 无条目 = shell 静默降级（实测形态）。
        let silently_degraded = recycle_cause_hint(&base(RecycleProof::None, 0, Some(true)));
        assert!(
            silently_degraded.contains("静默降级"),
            "{silently_degraded}"
        );
        assert!(silently_degraded.contains("可写"), "{silently_degraded}");
        // 成功档：必须是 $I 单文件命中。
        assert!(
            recycle_cause_hint(&base(RecycleProof::Metadata, 0, Some(true)))
                .contains("已确认进入回收站")
        );
        // 回收站单文件证据：仅整卷增量时不确认，原因要指出可能是并发删除。
        let bin_delta_only = recycle_cause_hint(&base(RecycleProof::BinDelta, 0, Some(true)));
        assert!(bin_delta_only.contains("并发删除"), "{bin_delta_only}");
        assert!(
            !bin_delta_only.contains("已确认进入回收站"),
            "{bin_delta_only}"
        );
        // 被取消档。
        let mut aborted = base(RecycleProof::None, 0, Some(true));
        aborted.aborted = true;
        assert!(recycle_cause_hint(&aborted).contains("取消"));
    }

    /// 超时与 panic 诊断：`recv_timeout` 的 Timeout 与 Disconnected（panic/提前退出）必须映射成不同原因。
    #[test]
    fn abort_mapping_distinguishes_timeout_and_disconnected() {
        use std::sync::mpsc::{RecvTimeoutError, channel};

        let (tx, rx) = channel::<()>();
        let timeout = rx
            .recv_timeout(Duration::from_millis(1))
            .expect_err("sender 存活且无消息时应超时");
        assert_eq!(timeout, RecvTimeoutError::Timeout);
        assert_eq!(abort_from_recv_error(timeout, false), RecycleAbort::Timeout);
        // 即使 join 的 panic 标志为 true，Timeout 也不能被改写成 panic。
        assert_eq!(abort_from_recv_error(timeout, true), RecycleAbort::Timeout);

        drop(tx);
        let disconnected = rx
            .recv_timeout(Duration::from_millis(1))
            .expect_err("sender 已丢弃时应返回 Disconnected");
        assert_eq!(disconnected, RecvTimeoutError::Disconnected);
        assert_eq!(
            abort_from_recv_error(disconnected, true),
            RecycleAbort::WorkerPanicked
        );
        assert_eq!(
            abort_from_recv_error(disconnected, false),
            RecycleAbort::WorkerExited
        );
    }

    /// 超时与 panic 诊断：panic 载荷转成单行、限长文本；非文本载荷也要能处理。
    #[test]
    fn panic_payload_text_is_single_line_and_bounded() {
        let text_payload: &(dyn std::any::Any + Send) = &"崩溃\n第二行";
        let text = panic_payload_text(text_payload);
        assert_eq!(text, "崩溃 第二行", "换行必须清理，保证诊断行单行");

        let long_payload: String = "x".repeat(300);
        let bounded: &(dyn std::any::Any + Send) = &long_payload;
        assert_eq!(panic_payload_text(bounded).chars().count(), 160);

        let non_text: u32 = 42;
        let fallback: &(dyn std::any::Any + Send) = &non_text;
        assert!(panic_payload_text(fallback).contains("无文本"));
    }

    /// 超时与 panic 诊断：panic 诊断行不得写成「超时」，原因也必须是 panic 档。
    #[test]
    fn worker_panic_is_reported_as_panic_not_timeout() {
        let report = RecycleAttemptReport {
            token: sample_token(),
            bin_dir: None,
            qbin_hr: None,
            caller_apartment: "MTA",
            worker_init_hr: SKIPPED_OPERATION_HR as i32,
            worker_apartment: "PANICKED",
            operation_hr: SKIPPED_OPERATION_HR,
            aborted: false,
            bin_writable: None,
            bin_before: None,
            bin_after: None,
            metadata_hit: false,
            source_removed: false,
            proof: RecycleProof::None,
            abort: RecycleAbort::WorkerPanicked,
            worker_panic: Some("线程内断言失败".to_owned()),
        };
        let line = report.line();
        assert!(line.contains("中止原因=工作线程 panic"), "{line}");
        assert!(line.contains("panic 信息=线程内断言失败"), "{line}");
        assert!(!line.contains("中止原因=超时"), "{line}");
        let cause = recycle_cause_hint(&report);
        assert!(cause.contains("panic"), "{cause}");
        // 不得落到「shell 调用超时」这一档；文案里的「不是超时」是明确否定，可以保留。
        assert!(!cause.contains("shell 调用超时"), "{cause}");
    }

    // ---- 回收站 `$I` 扫描（Windows：注入临时“回收站目录”覆盖正/反向命中） ----

    #[cfg(windows)]
    fn write_metadata(dir: &std::path::Path, name: &str, size: u64, path: &str) -> PathBuf {
        let file = dir.join(name);
        let bytes = recycle_metadata(2, size, 0, path);
        std::fs::write(&file, bytes).expect("写 $I 元数据");
        file
    }

    #[cfg(windows)]
    #[test]
    fn metadata_scan_matches_exact_original_path() {
        let dir = TempDir::new("rb-exact");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let target = PathBuf::from(r"C:\输出\报废 输入 120s_2026.12.12-15.33.02.mp4");
        write_metadata(
            &bin,
            "$IAAAAAA.mp4",
            786_480,
            r"C:\输出\报废 输入 120s_2026.12.12-15.33.02.mp4",
        );
        // 其它条目不应干扰。
        write_metadata(&bin, "$IBBBBBB.mkv", 1, r"C:\别的\文件.mkv");
        std::fs::write(bin.join("$RAAAAAA.mp4"), vec![0u8; 16]).unwrap();

        let started_at = std::time::SystemTime::now() - Duration::from_secs(60);
        assert!(
            recycle_metadata_matches_in(&bin, &target, 786_480, started_at),
            "原路径逐字相同必须命中"
        );
        // 大小写不敏感（Windows 路径语义）。
        let upper = PathBuf::from(r"C:\输出\报废 输入 120s_2026.12.12-15.33.02.MP4");
        assert!(recycle_metadata_matches_in(
            &bin, &upper, 786_480, started_at
        ));
    }

    #[cfg(windows)]
    #[test]
    fn metadata_scan_matches_name_and_size_and_rejects_stale_entries() {
        let dir = TempDir::new("rb-name-size");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // 只写「同名 + 同大小」，路径前缀不同（shell 侧可能做 `\\?\` 或规范化）。
        let entry = write_metadata(&bin, "$ICCCCCC.mp4", 786_480, r"\\?\C:\输出\报废.mp4");
        let target = PathBuf::from(r"C:\另一个前缀\报废.mp4");
        let started_at = std::time::SystemTime::now() - Duration::from_secs(60);
        assert!(
            recycle_metadata_matches_in(&bin, &target, 786_480, started_at),
            "同名 + 同大小必须命中（$I 名不可预知）"
        );
        // 大小不同则不命中。
        assert!(!recycle_metadata_matches_in(&bin, &target, 123, started_at));

        // 早于本次操作 2 秒以上的老条目不算本次删除。
        let stale = std::time::SystemTime::now() - Duration::from_secs(3600);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&entry)
            .expect("打开 $I");
        file.set_modified(stale).expect("改 mtime");
        drop(file);
        assert!(
            !recycle_metadata_matches_in(&bin, &target, 786_480, std::time::SystemTime::now()),
            "mtime 早于本次操作的条目不得被当成本次删除"
        );
    }

    #[cfg(windows)]
    #[test]
    fn metadata_scan_tolerates_missing_directory_and_garbage_entries() {
        let dir = TempDir::new("rb-missing");
        let target = PathBuf::from(r"C:\输出\报废.mp4");
        let started_at = std::time::SystemTime::now();
        assert!(
            !recycle_metadata_matches_in(&dir.path().join("不存在"), &target, 1, started_at),
            "目录不存在时必须返回 false（不能 panic）"
        );
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("$IGARBAG"), [0u8; 3]).unwrap();
        std::fs::write(bin.join("not-a-metadata.txt"), b"xxxx").unwrap();
        assert!(!recycle_metadata_matches_in(&bin, &target, 1, started_at));
    }
}
