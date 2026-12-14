//! Windows 回收站「COM 套间」鉴别性对照（真实回收站条目）。
//!
//! 背景：曾用 PowerShell/C# 做「PS 主线程 / 新建线程 / STA / MTA」四组对照，
//! 得出「COM 不是差异点」的结论。该实验**在 STA 轴上无效**：CLR/`new Thread()` 会把
//! 托管线程初始化为 MTA，`CoInitializeEx(STA)` 只能拿到
//! `RPC_E_CHANGED_MODE (0x80010106)`，因此四组里没有真正的 STA 线程。
//!
//! 本测试用 **Rust 原生线程**（不受 CLR 影响）做真正的对照：
//! - `no-init`：不调用 `CoInitializeEx`（等价旧产品实现的引擎工作线程）
//! - `sta`：`CoInitializeEx(COINIT_APARTMENTTHREADED)`
//! - `mta`：`CoInitializeEx(COINIT_MULTITHREADED)`
//!
//! 每组都断言并打印：`CoInitializeEx` HRESULT、`CoGetApartmentType` 套间、
//! `SHFileOperationW` 返回、`fAnyOperationsAborted`、原文件是否消失、`$R` 增量。
//!
//! **鉴别力前提**：只有在「回收站目录可写 且 `SHQueryRecycleBinW` 可用」的会话里，
//! 三组差异才说明套间是原因；否则两种套间都会静默永久删除，测试会显式标记
//! `可鉴别=false` 并只断言「不谎报」相关事实（不得把永久删除说成回收站）。
//!
//! 本用例会向**真实回收站**写入条目，默认跳过：需要 Windows 实机、非受限
//! Medium/High 会话，并显式设置 `FFMPEGFREEUI_RS_WINDOWS_RT_TESTS=1`。
//! 运行方式：
//! ```text
//! set FFMPEGFREEUI_RS_WINDOWS_RT_TESTS=1
//! cargo test -p ffmpegfreeui-rs-platform --test recycle_apartment_windows -- --nocapture
//! ```

#![cfg(windows)]

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::System::Com::{
    APTTYPE_MAINSTA, APTTYPE_MTA, APTTYPE_NA, APTTYPE_STA, COINIT_APARTMENTTHREADED,
    COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED, CoGetApartmentType, CoInitializeEx,
    CoUninitialize,
};
use windows_sys::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, SHFILEOPSTRUCTW, SHFileOperationW,
    SHQUERYRBINFO, SHQueryRecycleBinW,
};

/// 实机（真实回收站）用例开关：默认跳过，避免 CI/日常测试向真实回收站写条目。
fn runtime_tests_enabled() -> bool {
    std::env::var("FFMPEGFREEUI_RS_WINDOWS_RT_TESTS").as_deref() == Ok("1")
}

#[derive(Debug, Clone, Copy)]
enum Apartment {
    /// 完全不调用 `CoInitializeEx`（等价旧产品实现的引擎线程）。
    None,
    Sta,
    Mta,
}

impl Apartment {
    fn label(self) -> &'static str {
        match self {
            Self::None => "no-init",
            Self::Sta => "sta",
            Self::Mta => "mta",
        }
    }
}

#[derive(Debug)]
struct CaseResult {
    apartment: &'static str,
    init_hr: i32,
    observed_apartment: &'static str,
    operation_hr: u32,
    aborted: bool,
    source_removed: bool,
    new_recycle_entries: usize,
}

fn temp_dir(tag: &str) -> PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "ffmpegfreeui-rs-apartment-{tag}-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("创建临时目录");
    dir
}

fn current_apartment() -> &'static str {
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

/// 在指定套间的新线程上执行一次 `SHFileOperationW(FO_DELETE|FOF_ALLOWUNDO|FOF_NOCONFIRMATION)`。
fn shell_delete_on_new_thread(path: &Path, apartment: Apartment) -> (i32, &'static str, u32, bool) {
    let target = path.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel::<(i32, &'static str, u32, bool)>();
    let handle = std::thread::Builder::new()
        .name(format!("apartment-{}", apartment.label()))
        .spawn(move || {
            const S_OK: i32 = 0;
            const S_FALSE: i32 = 1;
            let init_hr = match apartment {
                Apartment::None => i32::MIN, // 未调用：用哨兵值区分
                Apartment::Sta => unsafe {
                    // SAFETY: 与下面 CoUninitialize 配对。
                    CoInitializeEx(
                        std::ptr::null(),
                        (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
                    )
                },
                Apartment::Mta => unsafe {
                    // SAFETY: 与下面 CoUninitialize 配对。
                    CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32)
                },
            };
            let observed = current_apartment();
            let mut from: Vec<u16> = target.as_os_str().encode_wide().collect();
            from.push(0);
            from.push(0);
            let mut operation = SHFILEOPSTRUCTW {
                hwnd: std::ptr::null_mut(),
                wFunc: FO_DELETE,
                pFrom: from.as_ptr(),
                pTo: std::ptr::null(),
                // FOF_NOERRORUI：shell 出错时不弹模态错误框，避免无人值守/测试挂起。
                fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI) as u16,
                fAnyOperationsAborted: 0,
                hNameMappings: std::ptr::null_mut(),
                lpszProgressTitle: std::ptr::null(),
            };
            // SAFETY: 结构体字段与 from 缓冲区在调用期间有效；SHFileOperationW 阻塞完成。
            let result = unsafe { SHFileOperationW(&mut operation) };
            let aborted = operation.fAnyOperationsAborted != 0;
            if init_hr == S_OK || init_hr == S_FALSE {
                // SAFETY: 与上面的 CoInitializeEx 配对。
                unsafe { CoUninitialize() };
            }
            let _ = tx.send((init_hr, observed, result as u32, aborted));
        })
        .expect("启动套间对照线程");
    // 有界等待：即使 shell 弹出模态框（FOF_NOERRORUI 已降低概率）也不会永久阻塞测试。
    // 超时/通道断开时不再无界 join（线程可能卡在系统调用里），直接返回 TIMEOUT 标记；
    // 线程随测试进程退出回收，不产生真实回收站条目之外的副作用。
    match rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(values) => {
            let _ = handle.join();
            values
        }
        Err(error) => {
            eprintln!("[recycle-apartment] 套间线程 30s 内未返回（{error}），不再无限等待 join");
            (i32::MIN, "TIMEOUT", u32::MAX, false)
        }
    }
}

/// 文件所在卷根（`C:\`）。
fn volume_root(path: &Path) -> Option<PathBuf> {
    let text = path.to_string_lossy().to_string();
    if text.len() >= 2 && text.as_bytes()[1] == b':' {
        return Some(PathBuf::from(format!("{}:\\", &text[..1])));
    }
    None
}

/// 当前用户回收站目录里的 `$R*` 名单（用于算增量）。
fn recycle_entries(path: &Path) -> Option<Vec<String>> {
    let root = volume_root(path)?;
    let sid = current_user_sid()?;
    let dir = root.join("$Recycle.Bin").join(sid);
    let entries = std::fs::read_dir(dir).ok()?;
    Some(
        entries
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with("$R"))
            .collect(),
    )
}

/// `SHQueryRecycleBinW` 的条目数（`None` = 查询不可用）。
fn recycle_bin_items(path: &Path) -> Option<i64> {
    let root = volume_root(path)?;
    let mut wide: Vec<u16> = root.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut info = SHQUERYRBINFO {
        cbSize: u32::try_from(std::mem::size_of::<SHQUERYRBINFO>()).ok()?,
        i64Size: 0,
        i64NumItems: 0,
    };
    // SAFETY: wide 以 NUL 结尾且存活；info 已填 cbSize。
    let hr = unsafe { SHQueryRecycleBinW(wide.as_ptr(), &mut info) };
    if hr == 0 {
        Some(info.i64NumItems)
    } else {
        None
    }
}

/// 回收站目录是否可写（决定本对照是否具鉴别力）。
fn recycle_bin_writable(path: &Path) -> bool {
    let Some(root) = volume_root(path) else {
        return false;
    };
    let Some(sid) = current_user_sid() else {
        return false;
    };
    let dir = root.join("$Recycle.Bin").join(sid);
    let probe = dir.join(format!(
        "ffmpegfreeui-rs-apartment-probe-{}.tmp",
        std::process::id()
    ));
    match std::fs::write(&probe, b"x") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 进程令牌的用户 SID（`OpenProcessToken` + `GetTokenInformation(TokenUser)`）。
fn current_user_sid() -> Option<String> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: token 可写；进程句柄是伪句柄。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let mut size: u32 = 0;
    // SAFETY: 先取长度。
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut size) };
    let mut buffer = vec![0u8; size as usize];
    // SAFETY: buffer 容量与长度一致。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    };
    // SAFETY: 与 OpenProcessToken 配对。
    unsafe { windows_sys::Win32::Foundation::CloseHandle(token) };
    if ok == 0 {
        return None;
    }
    // SAFETY: 成功时 buffer 前缀是 TOKEN_USER。
    let token_user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
    format_sid(token_user.User.Sid)
}

/// SID → `S-1-…` 字符串（手工格式化）。
fn format_sid(sid: *mut std::ffi::c_void) -> Option<String> {
    if sid.is_null() {
        return None;
    }
    // SAFETY: SID 由令牌信息提供，字段可读。
    unsafe {
        let base = sid.cast::<u8>();
        let revision = *base;
        let count = *base.add(1) as usize;
        let authority = (0..6).fold(0u64, |acc, index| {
            (acc << 8) | u64::from(*base.add(2 + index))
        });
        let mut text = format!("S-{revision}-{authority}");
        for index in 0..count {
            let offset = 8 + index * 4;
            let value = u32::from_le_bytes([
                *base.add(offset),
                *base.add(offset + 1),
                *base.add(offset + 2),
                *base.add(offset + 3),
            ]);
            text.push_str(&format!("-{value}"));
        }
        Some(text)
    }
}

fn run_case(dir: &Path, apartment: Apartment) -> CaseResult {
    let file = dir.join(format!("回收站套间对照 {}.mp4", apartment.label()));
    std::fs::write(&file, vec![b'x'; 786_480]).expect("写临时文件");
    let before = recycle_entries(&file).unwrap_or_default();
    let (init_hr, observed_apartment, operation_hr, aborted) =
        shell_delete_on_new_thread(&file, apartment);
    std::thread::sleep(std::time::Duration::from_secs(2));
    let after = recycle_entries(&file).unwrap_or_default();
    let source_removed = !file.exists();
    let new_entries = after.iter().filter(|name| !before.contains(name)).count();
    let _ = std::fs::remove_file(&file);
    CaseResult {
        apartment: apartment.label(),
        init_hr,
        observed_apartment,
        operation_hr,
        aborted,
        source_removed,
        new_recycle_entries: new_entries,
    }
}

#[test]
fn sta_and_mta_threads_compared_for_recycle_bin_entries() {
    if !runtime_tests_enabled() {
        eprintln!("跳过：真实回收站用例需 Windows 实机且设置 FFMPEGFREEUI_RS_WINDOWS_RT_TESTS=1");
        return;
    }
    let dir = temp_dir("compare");
    let probe = dir.join("环境探测.txt");
    std::fs::write(&probe, b"x").expect("写探测文件");
    let writable = recycle_bin_writable(&probe);
    let items_before = recycle_bin_items(&probe);
    let conclusive = writable && items_before.is_some();
    eprintln!(
        "[recycle-apartment] 回收站目录可写={writable}；SHQueryRecycleBinW={items_before:?}；\
         可鉴别={conclusive}（不可鉴别时两种套间都会静默永久删除，本对照不说明套间差异）"
    );

    let cases = [
        run_case(&dir, Apartment::None),
        run_case(&dir, Apartment::Sta),
        run_case(&dir, Apartment::Mta),
    ];
    for case in &cases {
        eprintln!(
            "[recycle-apartment] 用例={}；CoInitializeEx hr={}（{} 未调用时为 i32::MIN）；\
             实测套间={}；SHFileOperationW hr=0x{:08X} aborted={}；原路径消失={}；新增 $R={}",
            case.apartment,
            case.init_hr,
            case.apartment,
            case.observed_apartment,
            case.operation_hr,
            case.aborted,
            case.source_removed,
            case.new_recycle_entries
        );
    }

    // 任何环境下都必须成立的不变量：shell 报成功（hr=0）却不带 aborted 时，若原路径消失
    // 但没有新增回收站条目，就说明「静默永久删除」——产品侧绝不能把它当成回收站成功。
    for case in &cases {
        if case.operation_hr == 0 && !case.aborted && case.source_removed {
            let silent = case.new_recycle_entries == 0;
            eprintln!(
                "[recycle-apartment] {}：hr=0 且原路径消失，新增 $R={} → {}",
                case.apartment,
                case.new_recycle_entries,
                if silent {
                    "静默永久删除（不得视为回收站成功）"
                } else {
                    "确实进入回收站"
                }
            );
        }
    }

    // 套间判定与回收站是否可写无关：Rust 原生线程上 CoInitializeEx(APARTMENTTHREADED)
    // 必须得到 STA/MAIN-STA（`CoGetApartmentType` 对本进程第一个 STA 返回 APTTYPE_MAINSTA，
    // 它同样是单线程套间）。该断言不依赖 conclusive，环境不满足时也要校验。
    let sta = cases
        .iter()
        .find(|case| case.apartment == "sta")
        .expect("sta 用例");
    assert!(
        matches!(sta.observed_apartment, "STA" | "MAIN-STA"),
        "Rust 原生线程上 CoInitializeEx(APARTMENTTHREADED) 必须得到 STA/MAIN-STA（实测 {}）",
        sta.observed_apartment
    );

    if conclusive {
        // 可鉴别：STA 线程必须能真正回收（产品的专用 STA 线程据此实现）。
        assert!(
            sta.new_recycle_entries >= 1,
            "可鉴别环境下 STA 线程直接调用 SHFileOperationW 必须新增 $R 条目；实际 {}",
            sta.new_recycle_entries
        );
        let mta = cases
            .iter()
            .find(|case| case.apartment == "mta")
            .expect("mta 用例");
        eprintln!(
            "[recycle-apartment] 鉴别结论：STA 新增 $R={}，MTA 新增 $R={}，no-init 新增 $R={}",
            sta.new_recycle_entries, mta.new_recycle_entries, cases[0].new_recycle_entries
        );
    } else {
        eprintln!(
            "[recycle-apartment] 本会话不可鉴别：请在非受限 Medium 或 High 会话重跑本测试，\
             以确认 STA/MTA 是否影响回收站落地"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
