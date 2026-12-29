//! Windows 系统监控数据源：CPU（NtQuerySystemInformation 每核时间）、内存、磁盘、进程。
//!
//! 与 Linux `/proc`、`/sys` 解析保持同一套快照结构（[`super::CpuTimes`]、[`super::MemSnapshot`]
//! 等），因此 UI/差分逻辑无需分支。所有 Win32 调用失败时降级为空值/`None`，不 panic。

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::SystemInformation::{
    GetLogicalProcessorInformationEx, GetSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    RelationProcessorCore, SYSTEM_INFO, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorCount, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_VM_READ,
};

use super::{CoreTimes, CpuTimes, DiskSnapshot, MemSnapshot, ProcPidStat, ProcStatus};

/// `SystemProcessorPerformanceInformation` 信息类（ntdll）。
const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: u32 = 8;
/// `GetActiveProcessorCount(ALL_PROCESSOR_GROUPS)`。
const ALL_PROCESSOR_GROUPS: u16 = 0xFFFF;

/// 每个逻辑处理器的累计时间（100ns 单位；KernelTime 含 IdleTime）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SystemProcessorPerformanceInformation {
    idle_time: i64,
    kernel_time: i64,
    user_time: i64,
    dpc_time: i64,
    interrupt_time: i64,
    interrupt_count: u32,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        system_information_class: u32,
        system_information: *mut c_void,
        system_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

/// 采样两次调用之间的 CPU 累计时间（每核 + 汇总）。
pub(super) fn cpu_times() -> CpuTimes {
    let size = std::mem::size_of::<SystemProcessorPerformanceInformation>();
    let mut capacity = 256usize;
    for _ in 0..3 {
        let mut buffer = vec![SystemProcessorPerformanceInformation::default(); capacity];
        let mut returned = 0u32;
        // SAFETY: 缓冲区可写且长度按元素数换算；NtQuerySystemInformation 失败时返回负 NTSTATUS。
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
                buffer.as_mut_ptr() as *mut c_void,
                (capacity * size) as u32,
                &mut returned,
            )
        };
        if status >= 0 {
            let count = (returned as usize / size).min(capacity);
            if count == 0 {
                break;
            }
            let mut cores = Vec::with_capacity(count);
            for item in &buffer[..count] {
                let total = item.kernel_time.max(0) as u64 + item.user_time.max(0) as u64;
                let idle = item.idle_time.max(0) as u64;
                cores.push(CoreTimes {
                    total_ticks: total,
                    idle_ticks: idle.min(total),
                });
            }
            let mut total = CoreTimes::default();
            for core in &cores {
                total.total_ticks = total.total_ticks.saturating_add(core.total_ticks);
                total.idle_ticks = total.idle_ticks.saturating_add(core.idle_ticks);
            }
            return CpuTimes { total, cores };
        }
        let required = returned as usize / size + 1;
        if required <= capacity {
            break;
        }
        capacity = required;
    }
    CpuTimes::default()
}

/// 内存总量/可用量/页面文件（commit）信息。
pub(super) fn mem_snapshot() -> MemSnapshot {
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: 结构体已按 Win32 要求设置 dwLength 且可写。
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok == 0 {
        return MemSnapshot::default();
    }
    let total = status.ullTotalPhys;
    let available = status.ullAvailPhys.min(total);
    let commit_limit = status.ullTotalPageFile;
    let commit_available = status.ullAvailPageFile.min(commit_limit);
    // Windows 的页面文件统计包含物理内存：swap 口径用「提交上限 - 物理内存」近似。
    let swap_total = commit_limit.saturating_sub(total);
    let swap_free = commit_available.saturating_sub(available).min(swap_total);
    MemSnapshot {
        total_bytes: total,
        free_bytes: available,
        available_bytes: available,
        buffers_bytes: 0,
        cached_bytes: 0,
        sreclaimable_bytes: 0,
        shmem_bytes: 0,
        dirty_bytes: 0,
        writeback_bytes: 0,
        swap_total_bytes: swap_total,
        swap_free_bytes: swap_free,
        committed_bytes: commit_limit.saturating_sub(commit_available),
        commit_limit_bytes: commit_limit,
    }
}

/// CPU 型号（注册表 `ProcessorNameString`；失败时回退 `PROCESSOR_IDENTIFIER`）。
pub(super) fn cpu_model_name() -> Option<String> {
    let subkey = to_wide("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0");
    let value = to_wide("ProcessorNameString");
    let mut buffer = [0u16; 256];
    let mut bytes = (buffer.len() * std::mem::size_of::<u16>()) as u32;
    // SAFETY: 输出缓冲区足够大且可写；失败时返回非 0 Win32 错误码。
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr() as *mut c_void,
            &mut bytes,
        )
    };
    if status == 0 {
        let chars = (bytes as usize / std::mem::size_of::<u16>()).saturating_sub(1);
        let name = String::from_utf16_lossy(&buffer[..chars.min(buffer.len())]);
        let name = name.trim();
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    std::env::var("PROCESSOR_IDENTIFIER")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// 逻辑处理器数量（`GetActiveProcessorCount`）。
pub(super) fn logical_core_count() -> usize {
    // SAFETY: 纯查询调用。
    let count = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) } as usize;
    if count == 0 { 1 } else { count }
}

/// 物理核心分组（逻辑处理器序号；`GetLogicalProcessorInformationEx`）。
///
/// 返回每个物理核心包含的逻辑处理器序号（按处理器组顺序压缩为连续序号）；查询失败
/// 返回空列表，调用方降级为每逻辑核心独立组。
pub(super) fn physical_core_groups() -> Vec<Vec<usize>> {
    let mut required = 0u32;
    // SAFETY: 空缓冲区查询只写入所需字节数（返回 false + ERROR_INSUFFICIENT_BUFFER）。
    unsafe {
        GetLogicalProcessorInformationEx(
            RelationProcessorCore,
            std::ptr::null_mut(),
            &mut required,
        );
    }
    if required == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u8; required as usize];
    let mut returned = 0u32;
    // SAFETY: buffer 可写且长度至少为 required（API 要求）；API 最多写入 required 字节。
    let ok = unsafe {
        GetLogicalProcessorInformationEx(
            RelationProcessorCore,
            buffer
                .as_mut_ptr()
                .cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>(),
            &mut returned,
        )
    };
    if ok == 0 || returned == 0 || returned as usize > buffer.len() {
        return Vec::new();
    }
    super::parse_windows_processor_core_info(&buffer[..returned as usize])
}

/// 指定路径所在卷的容量（`GetDiskFreeSpaceExW`）。
pub(super) fn disk_usage(path: &Path) -> Result<DiskSnapshot, std::io::Error> {
    let wide = to_wide(path.as_os_str());
    let mut available = 0u64;
    let mut total = 0u64;
    let mut free = 0u64;
    // SAFETY: 路径以 NUL 结尾且三个输出指针均指向可写 u64。
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(DiskSnapshot {
        total_bytes: total,
        free_bytes: free,
        available_bytes: available,
    })
}

/// 进程累计 CPU 时间 / 内存 / 启动时间（供 `Monitor::sample_process` 差分）。
pub(super) fn process_stat(pid: u32) -> Option<ProcPidStat> {
    let handle = open_process(pid)?;
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: 进程句柄有效；四个 FILETIME 输出指针可写。
    let times_ok =
        unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: 结构体已设置 cb 且可写。
    let mem_ok = unsafe { GetProcessMemoryInfo(handle, &mut counters, counters.cb) } != 0;
    // SAFETY: 句柄由本函数创建，此处关闭。
    unsafe {
        let _ = CloseHandle(handle);
    }
    if times_ok == 0 {
        return None;
    }
    let page = page_size().max(1);
    Some(ProcPidStat {
        pid,
        comm: format!("pid-{pid}"),
        state: 'R',
        utime_ticks: filetime_ticks(user),
        stime_ticks: filetime_ticks(kernel),
        start_time_ticks: filetime_ticks(creation),
        rss_pages: if mem_ok {
            (counters.WorkingSetSize as u64) / page
        } else {
            0
        },
        vsize_bytes: if mem_ok {
            counters.PagefileUsage as u64
        } else {
            0
        },
    })
}

/// 进程内存（RSS / 提交字节）；进程不存在或无权限时返回 `None`。
pub(super) fn process_status(pid: u32) -> Option<ProcStatus> {
    let handle = open_process(pid)?;
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: 结构体已设置 cb 且可写。
    let ok = unsafe { GetProcessMemoryInfo(handle, &mut counters, counters.cb) };
    // SAFETY: 句柄由本函数创建，此处关闭。
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    Some(ProcStatus {
        rss_bytes: counters.WorkingSetSize as u64,
        vm_size_bytes: counters.PagefileUsage as u64,
        threads: 0,
        peak_rss_bytes: Some(counters.PeakWorkingSetSize as u64),
    })
}

/// 系统页大小（`GetSystemInfo`；失败回退 4096）。
pub(super) fn page_size() -> u64 {
    let mut info = SYSTEM_INFO::default();
    // SAFETY: 结构体可写且由系统填充。
    unsafe {
        GetSystemInfo(&mut info);
    }
    let size = info.dwPageSize as u64;
    if size == 0 { 4096 } else { size }
}

fn open_process(pid: u32) -> Option<HANDLE> {
    // SAFETY: 标准 Win32 调用；失败返回空句柄。
    let handle =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(handle)
    }
}

fn filetime_ticks(value: FILETIME) -> u64 {
    ((value.dwHighDateTime as u64) << 32) | value.dwLowDateTime as u64
}

fn to_wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}
