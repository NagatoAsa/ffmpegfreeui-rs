//! NVML 动态加载（Windows：`nvml.dll`；Linux M2 将使用 `libnvidia-ml.so.1`）。
//!
//! 由 `gpu::windows` 在枚举到 NVIDIA 适配器时按需加载；加载失败/符号缺失只影响
//! 温度、功耗等附加指标，不影响 DXGI/PDH 的主数据。**不 spawn 任何子进程。**
//!
//! 实现要点：
//! - 只用 `LoadLibraryW` 加载**绝对路径**，不经过当前目录/`PATH` 搜索，避免 DLL 劫持；
//! - 必需符号（init/shutdown/count/handle）齐全且 `nvmlInit_v2` 返回 0 才算加载成功，
//!   否则立即 `FreeLibrary` 并返回 `None`；
//! - 可选指标符号按需解析，缺失时对应 getter 返回 `None`；任何调用失败也返回 `None`，
//!   绝不 panic；
//! - `Drop` 中 `nvmlShutdown` + `FreeLibrary` 各调用一次。

use std::ffi::c_char;
use std::mem::size_of;
use std::path::{Path, PathBuf};

use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, FARPROC, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

/// NVML 成功返回码（`NVML_SUCCESS`）。
const NVML_SUCCESS: i32 = 0;

/// GPU 温度传感器编号（`NVML_TEMPERATURE_GPU`）。
const NVML_TEMPERATURE_GPU: u32 = 0;

/// `nvmlPciInfo_t.busIdLegacy` 的长度（`NVML_DEVICE_PCI_BUS_ID_BUFFER_V2_SIZE`）。
const NVML_DEVICE_PCI_BUS_ID_BUFFER_V2_SIZE: usize = 16;

/// `nvmlPciInfo_t.busId` 的长度（`NVML_DEVICE_PCI_BUS_ID_BUFFER_SIZE`）。
const NVML_DEVICE_PCI_BUS_ID_BUFFER_SIZE: usize = 32;

/// `nvmlDeviceGetName` 的名字缓冲区大小（`NVML_DEVICE_NAME_V2_BUFFER_SIZE`）。
const NVML_DEVICE_NAME_BUFFER_SIZE: usize = 96;

/// `nvmlDevice_t`：指向驱动内部设备对象的句柄。
type NvmlDevice = *mut core::ffi::c_void;

/// `nvmlReturn_t` 在 ABI 上是 C 枚举，等价于 `int`。
type NvmlReturn = i32;

// —— FFI 函数类型（签名摘自 nvml.h） ——

/// `nvmlReturn_t nvmlInit_v2(void)`。
type FnInit = unsafe extern "system" fn() -> NvmlReturn;

/// `nvmlReturn_t nvmlShutdown(void)`。
type FnShutdown = unsafe extern "system" fn() -> NvmlReturn;

/// `nvmlReturn_t nvmlDeviceGetCount_v2(unsigned int *deviceCount)`。
type FnDeviceGetCount = unsafe extern "system" fn(*mut u32) -> NvmlReturn;

/// `nvmlReturn_t nvmlDeviceGetHandleByIndex_v2(unsigned int index, nvmlDevice_t *device)`。
type FnDeviceGetHandleByIndex = unsafe extern "system" fn(u32, *mut NvmlDevice) -> NvmlReturn;

/// `nvmlReturn_t nvmlDeviceGetName(nvmlDevice_t device, char *name, unsigned int length)`。
type FnDeviceGetName = unsafe extern "system" fn(NvmlDevice, *mut c_char, u32) -> NvmlReturn;

/// `nvmlReturn_t nvmlDeviceGetUtilizationRates(nvmlDevice_t device, nvmlUtilization_t *utilization)`。
type FnDeviceGetUtilizationRates =
    unsafe extern "system" fn(NvmlDevice, *mut NvmlUtilization) -> NvmlReturn;

/// `nvmlReturn_t nvmlDeviceGetMemoryInfo(nvmlDevice_t device, nvmlMemory_t *memory)`。
type FnDeviceGetMemoryInfo = unsafe extern "system" fn(NvmlDevice, *mut NvmlMemory) -> NvmlReturn;

/// `nvmlReturn_t nvmlDeviceGetTemperature(nvmlDevice_t device, nvmlTemperatureSensors_t sensorType, unsigned int *temp)`。
type FnDeviceGetTemperature = unsafe extern "system" fn(NvmlDevice, u32, *mut u32) -> NvmlReturn;

/// `nvmlReturn_t nvmlDeviceGetPowerUsage(nvmlDevice_t device, unsigned int *power)`。
type FnDeviceGetPowerUsage = unsafe extern "system" fn(NvmlDevice, *mut u32) -> NvmlReturn;

/// `nvmlReturn_t nvmlDeviceGetPciInfo_v3(nvmlDevice_t device, nvmlPciInfo_t *pci)`
/// （v2/旧入口签名相同）。
type FnDeviceGetPciInfo = unsafe extern "system" fn(NvmlDevice, *mut NvmlPciInfo) -> NvmlReturn;

// —— FFI 结构（`#[repr(C)]` 镜像 nvml.h） ——

/// `nvmlUtilization_t`：`unsigned int gpu; unsigned int memory;`。
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct NvmlUtilization {
    /// GPU 占用百分比。
    gpu: u32,
    /// 显存读写占用百分比。
    memory: u32,
}

/// `nvmlMemory_t`：三个 `unsigned long long`（单位均为字节）。
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct NvmlMemory {
    /// 显存总量。
    total: u64,
    /// 空闲显存。
    free: u64,
    /// 已用显存。
    used: u64,
}

/// `nvmlPciInfo_t` 的 `#[repr(C)]` 镜像。
///
/// 布局见 nvml.h：`char busIdLegacy[16]`、`domain`/`bus`/`device`/`pciDeviceId`/
/// `pciSubSystemId` 五个 `unsigned int`、`char busId[32]`（完整的
/// `00000000:01:00.0` 形式）。该结构属于 NVML 公开 ABI，历代驱动布局不变。
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct NvmlPciInfo {
    /// 旧式 16 字节 busId（截断的 `domain:bus:device.function`）。
    bus_id_legacy: [c_char; NVML_DEVICE_PCI_BUS_ID_BUFFER_V2_SIZE],
    /// PCI 域。
    domain: u32,
    /// PCI 总线号。
    bus: u32,
    /// PCI 设备号。
    device: u32,
    /// 设备 ID 与厂商 ID 的组合（16+16 位）。
    pci_device_id: u32,
    /// 子系统 ID 与设备 ID 的组合（16+16 位）。
    pci_sub_system_id: u32,
    /// 完整 32 字节 busId（NUL 结尾的 ASCII）。
    bus_id: [c_char; NVML_DEVICE_PCI_BUS_ID_BUFFER_SIZE],
}

/// 从 DLL 解析出的 NVML 入口集合。
struct Symbols {
    init: FnInit,
    shutdown: FnShutdown,
    get_count: FnDeviceGetCount,
    get_handle_by_index: FnDeviceGetHandleByIndex,
    get_name: Option<FnDeviceGetName>,
    get_utilization_rates: Option<FnDeviceGetUtilizationRates>,
    get_memory_info: Option<FnDeviceGetMemoryInfo>,
    get_temperature: Option<FnDeviceGetTemperature>,
    get_power_usage: Option<FnDeviceGetPowerUsage>,
    get_pci_info: Option<FnDeviceGetPciInfo>,
}

/// 已加载的 NVML 句柄。
#[derive(Debug)]
pub struct Nvml {
    /// `HMODULE` 的地址位。用 `usize` 保存是为了让 `Nvml` 自动满足 `Send + Sync`
    /// （驱动 DLL 是进程级资源；`Drop` 时还原成 [`HMODULE`]）。
    module: usize,
    /// `nvmlShutdown`，`Drop` 中调用一次。
    shutdown: FnShutdown,
    /// `nvmlDeviceGetCount_v2`。
    get_count: FnDeviceGetCount,
    /// `nvmlDeviceGetHandleByIndex_v2`。
    get_handle_by_index: FnDeviceGetHandleByIndex,
    /// `nvmlDeviceGetName`（可选，公开 API 暂未暴露，供自检/测试使用）。
    get_name: Option<FnDeviceGetName>,
    /// `nvmlDeviceGetUtilizationRates`（可选）。
    get_utilization_rates: Option<FnDeviceGetUtilizationRates>,
    /// `nvmlDeviceGetMemoryInfo`（可选）。
    get_memory_info: Option<FnDeviceGetMemoryInfo>,
    /// `nvmlDeviceGetTemperature`（可选）。
    get_temperature: Option<FnDeviceGetTemperature>,
    /// `nvmlDeviceGetPowerUsage`（可选）。
    get_power_usage: Option<FnDeviceGetPowerUsage>,
    /// `nvmlDeviceGetPciInfo_v3`/`_v2`/旧入口（可选）。
    ///
    /// M2 用 PCI BDF 把 NVML 设备与 DXGI 适配器精确对齐后启用；M1 按枚举顺序映射，
    /// 因此这里暂时允许未使用。
    #[allow(dead_code)]
    get_pci_info: Option<FnDeviceGetPciInfo>,
}

impl Nvml {
    /// 尝试加载 NVML；系统没有 NVIDIA 驱动/库时返回 `None`。
    #[must_use]
    pub fn load() -> Option<Self> {
        let module = load_library()?;
        // SAFETY: `module` 由 `load_library` 里的 LoadLibraryW 打开且尚未释放。
        let Some(symbols) = (unsafe { resolve_symbols(module) }) else {
            // SAFETY: 同上；必需符号缺失，释放刚打开的模块句柄。
            unsafe { free_library(module) };
            return None;
        };
        // SAFETY: `nvmlInit_v2` 是无参函数并返回 nvmlReturn_t，符号已按准确签名解析；
        // 此时模块句柄仍有效。返回非 0 表示初始化失败，无需（也不应）调用 shutdown。
        if unsafe { (symbols.init)() } != NVML_SUCCESS {
            // SAFETY: 初始化未成功，直接释放模块句柄（仅此一次）。
            unsafe { free_library(module) };
            return None;
        }
        Some(Self {
            module: module.0 as usize,
            shutdown: symbols.shutdown,
            get_count: symbols.get_count,
            get_handle_by_index: symbols.get_handle_by_index,
            get_name: symbols.get_name,
            get_utilization_rates: symbols.get_utilization_rates,
            get_memory_info: symbols.get_memory_info,
            get_temperature: symbols.get_temperature,
            get_power_usage: symbols.get_power_usage,
            get_pci_info: symbols.get_pci_info,
        })
    }

    /// 设备数量。
    #[must_use]
    pub fn device_count(&self) -> u32 {
        let mut count = 0u32;
        // SAFETY: `get_count` 是 nvmlDeviceGetCount_v2 的准确签名；传入指向本栈上 u32
        // 的有效指针，驱动只会写入该变量。
        let result = unsafe { (self.get_count)(&mut count) };
        if result == NVML_SUCCESS {
            count
        } else {
            0
        }
    }

    /// PCI bus id（`00000000:01:00.0`），用于和 DXGI 适配器对齐。
    ///
    /// M1 尚未启用（DXGI 侧没有 BDF 字段）；保留给 M2 的精确对齐。
    #[allow(dead_code)]
    #[must_use]
    pub fn pci_bus_id(&self, index: u32) -> Option<String> {
        let get_pci_info = self.get_pci_info?;
        let device = self.device(index)?;
        let mut info = NvmlPciInfo::default();
        // SAFETY: 签名匹配 `nvmlDeviceGetPciInfo_v3`；`info` 是 `#[repr(C)]` 的
        // nvmlPciInfo_t 镜像，位于栈上且可写，驱动按该布局填充。
        let result = unsafe { get_pci_info(device, &mut info) };
        if result != NVML_SUCCESS {
            return None;
        }
        // 优先使用 32 字节 busId；个别旧入口可能只填了 legacy 16 字节字段。
        bus_id_string(&info.bus_id).or_else(|| bus_id_string(&info.bus_id_legacy))
    }

    /// GPU 利用率（%）。
    #[must_use]
    pub fn utilization_percent(&self, index: u32) -> Option<f64> {
        let get_utilization = self.get_utilization_rates?;
        let device = self.device(index)?;
        let mut utilization = NvmlUtilization::default();
        // SAFETY: 签名匹配 nvmlDeviceGetUtilizationRates；`utilization` 是栈上有效的
        // nvmlUtilization_t 镜像，驱动只会按结构布局写入。
        let result = unsafe { get_utilization(device, &mut utilization) };
        if result == NVML_SUCCESS {
            Some(f64::from(utilization.gpu))
        } else {
            None
        }
    }

    /// 显存（已用, 总量）字节。
    #[must_use]
    pub fn memory_used_total(&self, index: u32) -> Option<(u64, u64)> {
        let get_memory_info = self.get_memory_info?;
        let device = self.device(index)?;
        let mut memory = NvmlMemory::default();
        // SAFETY: 签名匹配 nvmlDeviceGetMemoryInfo；`memory` 是栈上有效的
        // nvmlMemory_t 镜像，驱动只会按结构布局写入。
        let result = unsafe { get_memory_info(device, &mut memory) };
        if result == NVML_SUCCESS && memory.total > 0 {
            Some((memory.used, memory.total))
        } else {
            None
        }
    }

    /// 温度（摄氏度）。
    #[must_use]
    pub fn temperature_c(&self, index: u32) -> Option<f64> {
        let get_temperature = self.get_temperature?;
        let device = self.device(index)?;
        let mut temperature = 0u32;
        // SAFETY: 签名匹配 nvmlDeviceGetTemperature；`NVML_TEMPERATURE_GPU` 是合法的
        // 传感器枚举值，指针指向栈上有效的 u32。
        let result = unsafe { get_temperature(device, NVML_TEMPERATURE_GPU, &mut temperature) };
        if result == NVML_SUCCESS {
            Some(f64::from(temperature))
        } else {
            None
        }
    }

    /// 功耗（瓦）。
    #[must_use]
    pub fn power_watts(&self, index: u32) -> Option<f64> {
        let get_power_usage = self.get_power_usage?;
        let device = self.device(index)?;
        let mut milliwatts = 0u32;
        // SAFETY: 签名匹配 nvmlDeviceGetPowerUsage；指针指向栈上有效的 u32，
        // 驱动写入的是毫瓦（unsigned int）。
        let result = unsafe { get_power_usage(device, &mut milliwatts) };
        if result == NVML_SUCCESS {
            Some(f64::from(milliwatts) / 1000.0)
        } else {
            None
        }
    }

    /// 设备名。公开 API 暂未暴露，仅用于加载后的自检与测试。
    #[allow(dead_code)]
    fn device_name(&self, index: u32) -> Option<String> {
        let get_name = self.get_name?;
        let device = self.device(index)?;
        let mut buffer: [c_char; NVML_DEVICE_NAME_BUFFER_SIZE] = [0; NVML_DEVICE_NAME_BUFFER_SIZE];
        // SAFETY: 签名匹配 nvmlDeviceGetName；缓冲区长度为实际容量，驱动最多写入
        // `length` 字节（含 NUL）。
        let result = unsafe { get_name(device, buffer.as_mut_ptr(), buffer.len() as u32) };
        if result != NVML_SUCCESS {
            return None;
        }
        let len = buffer
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(buffer.len());
        if len == 0 {
            return None;
        }
        let bytes: Vec<u8> = buffer[..len].iter().map(|&byte| byte as u8).collect();
        String::from_utf8(bytes)
            .ok()
            .filter(|name| !name.is_empty())
    }

    /// 取指定序号的设备句柄；越界或调用失败返回 `None`。
    fn device(&self, index: u32) -> Option<NvmlDevice> {
        let mut device: NvmlDevice = core::ptr::null_mut();
        // SAFETY: `get_handle_by_index` 是 nvmlDeviceGetHandleByIndex_v2 的准确签名；
        // 写入目标是栈上有效的指针变量。失败时驱动不会填写该变量。
        let result = unsafe { (self.get_handle_by_index)(index, &mut device) };
        if result == NVML_SUCCESS && !device.is_null() {
            Some(device)
        } else {
            None
        }
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        // SAFETY: `shutdown` 是 nvmlShutdown 的准确签名，且 `load` 中已确认
        // `nvmlInit_v2` 成功；`Drop` 只执行一次，因此 shutdown 恰好调用一次。
        unsafe {
            (self.shutdown)();
        }
        let module = HMODULE(self.module as *mut core::ffi::c_void);
        // SAFETY: `module` 由 LoadLibraryW 返回并在此恰好释放一次，之后不再使用该句柄。
        unsafe {
            let _ = FreeLibrary(module);
        }
    }
}

/// 依次尝试已知的绝对路径，返回第一个成功加载的 NVML 模块句柄。
fn load_library() -> Option<HMODULE> {
    for path in candidate_paths() {
        let wide = to_wide_null(&path);
        // SAFETY: `wide` 在调用期间存活且以 NUL 结尾；传入的是绝对路径，
        // LoadLibraryW 不会走当前目录/`PATH` 搜索（避免 DLL 劫持）。加载失败只返回
        // Err，继续尝试下一个候选路径。
        if let Ok(module) = unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) } {
            return Some(module);
        }
    }
    None
}

/// 候选 DLL 绝对路径（顺序即优先级）：
///
/// 1. `%SystemRoot%\System32\nvml.dll` —— DCH 驱动随显示驱动把 NVML 装进 System32；
/// 2. `%ProgramW6432%\NVIDIA Corporation\NVSMI\nvml.dll` —— 旧式/标准安装的回退位置。
fn candidate_paths() -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(2);
    if let Some(root) = absolute_env_path("SystemRoot") {
        paths.push(root.join("System32").join("nvml.dll"));
    }
    if let Some(root) = absolute_env_path("ProgramW6432") {
        paths.push(
            root.join("NVIDIA Corporation")
                .join("NVSMI")
                .join("nvml.dll"),
        );
    }
    paths
}

/// 读取环境变量并只接受绝对路径；相对路径/空值直接丢弃，避免触发搜索路径。
fn absolute_env_path(name: &str) -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os(name)?);
    path.is_absolute().then_some(path)
}

/// 把路径转换为 NUL 结尾的 UTF-16（`LoadLibraryW` 的输入）。
fn to_wide_null(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 解析并校验全部 NVML 符号；任一必需符号缺失时返回 `None`。
///
/// # Safety
///
/// `module` 必须是由 [`LoadLibraryW`] 打开且尚未释放的 NVML 模块句柄。
unsafe fn resolve_symbols(module: HMODULE) -> Option<Symbols> {
    // SAFETY: 调用方保证 `module` 有效；符号名以 NUL 结尾，类型与 nvml.h 声明一致。
    let init = unsafe { resolve_symbol(module, b"nvmlInit_v2\0") }?;
    // SAFETY: 同上。
    let shutdown = unsafe { resolve_symbol(module, b"nvmlShutdown\0") }?;
    // SAFETY: 同上。
    let get_count = unsafe { resolve_symbol(module, b"nvmlDeviceGetCount_v2\0") }?;
    // SAFETY: 同上。
    let get_handle_by_index =
        unsafe { resolve_symbol(module, b"nvmlDeviceGetHandleByIndex_v2\0") }?;
    // SAFETY: 同上；以下均为可选符号，缺失只影响对应指标。
    let get_name = unsafe { resolve_symbol(module, b"nvmlDeviceGetName\0") };
    // SAFETY: 同上。
    let get_utilization_rates =
        unsafe { resolve_symbol(module, b"nvmlDeviceGetUtilizationRates\0") };
    // 内存信息固定使用初代入口：`nvmlMemory_v2_t` 额外含 version/reserved 字段，
    // 不同驱动版本的结构布局存在差异；初代 `nvmlMemory_t { total, free, used }`
    // 布局最稳定，足够这一用途。
    // SAFETY: 同上。
    let get_memory_info = unsafe { resolve_symbol(module, b"nvmlDeviceGetMemoryInfo\0") };
    // SAFETY: 同上。
    let get_temperature = unsafe { resolve_symbol(module, b"nvmlDeviceGetTemperature\0") };
    // SAFETY: 同上。
    let get_power_usage = unsafe { resolve_symbol(module, b"nvmlDeviceGetPowerUsage\0") };
    // SAFETY: 同上；PCI 信息优先用 v3，其次 v2/旧入口（三者签名与结构相同）。
    let pci_v3 = unsafe { resolve_symbol(module, b"nvmlDeviceGetPciInfo_v3\0") };
    // SAFETY: 同上。
    let pci_v2 = unsafe { resolve_symbol(module, b"nvmlDeviceGetPciInfo_v2\0") };
    // SAFETY: 同上。
    let pci_v1 = unsafe { resolve_symbol(module, b"nvmlDeviceGetPciInfo\0") };
    Some(Symbols {
        init,
        shutdown,
        get_count,
        get_handle_by_index,
        get_name,
        get_utilization_rates,
        get_memory_info,
        get_temperature,
        get_power_usage,
        get_pci_info: pci_v3.or(pci_v2).or(pci_v1),
    })
}

/// 解析一个导出符号并转换成函数指针。
///
/// `name` 必须是以 NUL 结尾的 ASCII 字节串。
///
/// # Safety
///
/// - `module` 必须是仍存活的 DLL 模块句柄；
/// - `T` 必须是 `name` 对应导出函数的**准确**签名（ABI、参数、返回值全部一致），
///   否则调用该函数指针是未定义行为。
unsafe fn resolve_symbol<T: Copy>(module: HMODULE, name: &'static [u8]) -> Option<T> {
    debug_assert_eq!(name.last(), Some(&0), "符号名必须以 NUL 结尾");
    debug_assert_eq!(size_of::<T>(), size_of::<FARPROC>(), "函数指针宽度应一致");
    // SAFETY: 调用方保证 `module` 有效；`name` 是以 NUL 结尾的 ASCII 字节串，
    // 满足 GetProcAddress 对 PCSTR 的要求。
    let address = unsafe { GetProcAddress(module, PCSTR(name.as_ptr())) }?;
    // SAFETY: `address` 非空且与 `T` 同为函数指针宽度（见上面的 debug_assert）；
    // 调用方保证 `T` 是该符号的准确签名，因此可按 `T` 读取这段指针宽度内存。
    Some(unsafe { core::mem::transmute_copy::<FARPROC, T>(&Some(address)) })
}

/// 释放动态库句柄。
///
/// # Safety
///
/// `module` 必须由 [`LoadLibraryW`] 返回且此前未被释放；调用后不得再使用该句柄。
unsafe fn free_library(module: HMODULE) {
    // SAFETY: 调用方保证句柄有效且只释放一次；返回值只表示引用计数是否归零，忽略即可。
    unsafe {
        let _ = FreeLibrary(module);
    }
}

/// 从定长 C 字符数组里读取 NUL 结尾的 ASCII 字符串，不越界读取。
fn bus_id_string(raw: &[c_char]) -> Option<String> {
    let len = raw.iter().position(|&byte| byte == 0).unwrap_or(raw.len());
    if len == 0 {
        return None;
    }
    // NVML 的 busId 是纯 ASCII（形如 `00000000:01:00.0`），逐字节转换即可。
    let bytes: Vec<u8> = raw[..len].iter().map(|&byte| byte as u8).collect();
    String::from_utf8(bytes)
        .ok()
        .filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::Nvml;

    /// `load` 在有无 NVIDIA 驱动时都不 panic；有设备时检查指标自洽。
    #[test]
    fn load_is_safe_and_metrics_are_consistent() {
        let Some(nvml) = Nvml::load() else {
            eprintln!("NVML 不可用（未安装 NVIDIA 驱动或 nvml.dll 不存在），跳过指标检查");
            return;
        };

        let count = nvml.device_count();
        eprintln!("NVML 已加载，设备数 = {count}");
        assert!(count <= 256, "设备数 {count} 不合理");

        if count == 0 {
            eprintln!("NVML 加载成功但设备数为 0，跳过指标检查");
            return;
        }

        if let Some((used, total)) = nvml.memory_used_total(0) {
            assert!(total > 0, "显存总量应为正数");
            assert!(
                used <= total,
                "已用显存 {used} 字节不应超过总量 {total} 字节"
            );
            eprintln!("设备 0 显存：{used} / {total} 字节");
        }

        // 触摸全部可选 getter：符号缺失或调用失败只应返回 None，不应 panic。
        // 输出实际值便于人工确认真实驱动上的读取结果（测试默认不打印，`--nocapture` 可见）。
        eprintln!(
            "设备 0：name={:?} pci={:?} util={:?}% temp={:?}℃ power={:?}W",
            nvml.device_name(0),
            nvml.pci_bus_id(0),
            nvml.utilization_percent(0),
            nvml.temperature_c(0),
            nvml.power_watts(0),
        );
        if let Some(bus_id) = nvml.pci_bus_id(0) {
            // NVML 的 busId 格式固定为 domain:bus:device.function。
            assert!(
                bus_id.contains(':') && bus_id.contains('.'),
                "busId 格式异常：{bus_id}"
            );
        }
        // 非法索引同样不应 panic。
        let _ = nvml.pci_bus_id(u32::MAX);
        let _ = nvml.memory_used_total(u32::MAX);
    }
}
