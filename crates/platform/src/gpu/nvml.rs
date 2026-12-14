//! NVML 动态加载（Windows：`nvml.dll`；Linux：`libnvidia-ml.so.1`）。
//!
//! 由 `gpu::windows` / `gpu::linux` 在枚举到 NVIDIA 适配器时按需加载；加载失败/符号缺失
//! 只影响 NVIDIA 指标，不影响其它厂商的主数据。**不 spawn 任何子进程。**
//!
//! 实现要点：
//! - 只用绝对路径加载，不经过当前目录/`PATH`/`LD_LIBRARY_PATH` 搜索，避免库劫持：
//!   Windows 用 `LoadLibraryW`，Linux 用 `dlopen(RTLD_NOW | RTLD_LOCAL)`；
//! - 必需符号（init/shutdown/count/handle）齐全且 `nvmlInit_v2` 返回 0 才算加载成功，
//!   否则立即释放模块句柄并返回 `None`；
//! - 可选指标符号按需解析，缺失时对应 getter 返回 `None`；任何调用失败也返回 `None`，
//!   绝不 panic；
//! - `Drop` 中 `nvmlShutdown` + 释放模块句柄各调用一次；
//! - 平台 ABI：Windows 为 `extern "system"`，Linux 为 `extern "C"`；结构布局均镜像
//!   `nvml.h`（公开 ABI，历代驱动不变）。
//!
//! Linux 测试/非标准安装可用环境变量 `FFMPEGFREEUI_RS_NVML_PATH` 指向一个**绝对路径**的库；
//! 设置后只尝试该路径（相对路径直接视为无效），便于验证缺失/损坏库的降级行为。

use std::ffi::c_char;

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

// —— FFI 函数类型（签名摘自 nvml.h；ABI 按平台选择） ——

/// 按平台 ABI 声明 NVML 入口类型。
macro_rules! nvml_fn_types {
    ($abi:literal) => {
        /// `nvmlReturn_t nvmlInit_v2(void)`。
        type FnInit = unsafe extern $abi fn() -> NvmlReturn;

        /// `nvmlReturn_t nvmlShutdown(void)`。
        type FnShutdown = unsafe extern $abi fn() -> NvmlReturn;

        /// `nvmlReturn_t nvmlDeviceGetCount_v2(unsigned int *deviceCount)`。
        type FnDeviceGetCount = unsafe extern $abi fn(*mut u32) -> NvmlReturn;

        /// `nvmlReturn_t nvmlDeviceGetHandleByIndex_v2(unsigned int index, nvmlDevice_t *device)`。
        type FnDeviceGetHandleByIndex = unsafe extern $abi fn(u32, *mut NvmlDevice) -> NvmlReturn;

        /// `nvmlReturn_t nvmlDeviceGetName(nvmlDevice_t device, char *name, unsigned int length)`。
        type FnDeviceGetName =
            unsafe extern $abi fn(NvmlDevice, *mut c_char, u32) -> NvmlReturn;

        /// `nvmlReturn_t nvmlDeviceGetUtilizationRates(nvmlDevice_t device, nvmlUtilization_t *utilization)`。
        type FnDeviceGetUtilizationRates =
            unsafe extern $abi fn(NvmlDevice, *mut NvmlUtilization) -> NvmlReturn;

        /// `nvmlReturn_t nvmlDeviceGetMemoryInfo(nvmlDevice_t device, nvmlMemory_t *memory)`。
        type FnDeviceGetMemoryInfo =
            unsafe extern $abi fn(NvmlDevice, *mut NvmlMemory) -> NvmlReturn;

        /// `nvmlReturn_t nvmlDeviceGetTemperature(nvmlDevice_t device, nvmlTemperatureSensors_t sensorType, unsigned int *temp)`。
        type FnDeviceGetTemperature =
            unsafe extern $abi fn(NvmlDevice, u32, *mut u32) -> NvmlReturn;

        /// `nvmlReturn_t nvmlDeviceGetPowerUsage(nvmlDevice_t device, unsigned int *power)`。
        type FnDeviceGetPowerUsage = unsafe extern $abi fn(NvmlDevice, *mut u32) -> NvmlReturn;

        /// `nvmlReturn_t nvmlDeviceGetPciInfo_v3(nvmlDevice_t device, nvmlPciInfo_t *pci)`
        /// （v2/旧入口签名相同）。
        type FnDeviceGetPciInfo =
            unsafe extern $abi fn(NvmlDevice, *mut NvmlPciInfo) -> NvmlReturn;
    };
}

#[cfg(windows)]
nvml_fn_types!("system");
#[cfg(target_os = "linux")]
nvml_fn_types!("C");

/// 从动态库解析出的 NVML 入口集合。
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
    /// 动态库模块句柄的地址位（`HMODULE`/`dlopen` 指针）。用 `usize` 保存是为了让
    /// `Nvml` 自动满足 `Send + Sync`（驱动库是进程级资源）。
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
    /// Linux provider 用 PCI BDF 把 NVML 设备与 sysfs 适配器精确对齐；Windows 侧仍按
    /// 枚举顺序近似，因此该入口在 Windows 下允许未使用。
    #[allow(dead_code)]
    get_pci_info: Option<FnDeviceGetPciInfo>,
}

impl Nvml {
    /// 尝试加载 NVML；系统没有 NVIDIA 驱动/库时返回 `None`。
    #[must_use]
    pub fn load() -> Option<Self> {
        let module = platform::load_library()?;
        // SAFETY: `module` 由 `platform::load_library` 打开且尚未释放。
        let Some(symbols) = (unsafe { resolve_symbols(module) }) else {
            // SAFETY: 同上；必需符号缺失，释放刚打开的模块句柄。
            unsafe { platform::free_library(module) };
            return None;
        };
        // SAFETY: `nvmlInit_v2` 是无参函数并返回 nvmlReturn_t，符号已按准确签名解析；
        // 此时模块句柄仍有效。返回非 0 表示初始化失败，无需（也不应）调用 shutdown。
        if unsafe { (symbols.init)() } != NVML_SUCCESS {
            // SAFETY: 初始化未成功，直接释放模块句柄（仅此一次）。
            unsafe { platform::free_library(module) };
            return None;
        }
        Some(Self {
            module,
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
        if result == NVML_SUCCESS { count } else { 0 }
    }

    /// PCI bus id（`00000000:01:00.0`），用于和 sysfs/适配器 PCI BDF 对齐。
    ///
    /// Windows 侧暂按枚举顺序映射（未使用），Linux 用它与 sysfs BDF 精确对齐。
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
        // SAFETY: `module` 由平台 load 返回并在此恰好释放一次，之后不再使用该句柄。
        unsafe {
            platform::free_library(self.module);
        }
    }
}

/// 解析并校验全部 NVML 符号；任一必需符号缺失时返回 `None`。
///
/// # Safety
///
/// `module` 必须是已打开且尚未释放的 NVML 模块句柄。
unsafe fn resolve_symbols(module: usize) -> Option<Symbols> {
    // SAFETY: 调用方保证 `module` 有效；符号名以 NUL 结尾，类型与 nvml.h 声明一致。
    let init = unsafe { platform::resolve_symbol(module, b"nvmlInit_v2\0") }?;
    // SAFETY: 同上。
    let shutdown = unsafe { platform::resolve_symbol(module, b"nvmlShutdown\0") }?;
    // SAFETY: 同上。
    let get_count = unsafe { platform::resolve_symbol(module, b"nvmlDeviceGetCount_v2\0") }?;
    // SAFETY: 同上。
    let get_handle_by_index =
        unsafe { platform::resolve_symbol(module, b"nvmlDeviceGetHandleByIndex_v2\0") }?;
    // SAFETY: 同上；以下均为可选符号，缺失只影响对应指标。
    let get_name = unsafe { platform::resolve_symbol(module, b"nvmlDeviceGetName\0") };
    // SAFETY: 同上。
    let get_utilization_rates =
        unsafe { platform::resolve_symbol(module, b"nvmlDeviceGetUtilizationRates\0") };
    // 内存信息固定使用初代入口：`nvmlMemory_v2_t` 额外含 version/reserved 字段，
    // 不同驱动版本的结构布局存在差异；初代 `nvmlMemory_t { total, free, used }`
    // 布局最稳定，足够这一用途。
    // SAFETY: 同上。
    let get_memory_info = unsafe { platform::resolve_symbol(module, b"nvmlDeviceGetMemoryInfo\0") };
    // SAFETY: 同上。
    let get_temperature =
        unsafe { platform::resolve_symbol(module, b"nvmlDeviceGetTemperature\0") };
    // SAFETY: 同上。
    let get_power_usage = unsafe { platform::resolve_symbol(module, b"nvmlDeviceGetPowerUsage\0") };
    // SAFETY: 同上；PCI 信息优先用 v3，其次 v2/旧入口（三者签名与结构相同）。
    let pci_v3 = unsafe { platform::resolve_symbol(module, b"nvmlDeviceGetPciInfo_v3\0") };
    // SAFETY: 同上。
    let pci_v2 = unsafe { platform::resolve_symbol(module, b"nvmlDeviceGetPciInfo_v2\0") };
    // SAFETY: 同上。
    let pci_v1 = unsafe { platform::resolve_symbol(module, b"nvmlDeviceGetPciInfo\0") };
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

// ---------------------------------------------------------------------------
// 平台动态库加载
// ---------------------------------------------------------------------------

/// Windows：`LoadLibraryW` 绝对路径 + `GetProcAddress`。
#[cfg(windows)]
mod platform {
    use std::mem::size_of;
    use std::path::PathBuf;

    use windows::Win32::Foundation::{FARPROC, FreeLibrary, HMODULE};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::core::{PCSTR, PCWSTR};

    /// 打开 NVML 动态库，返回可用于 `GetProcAddress`/`FreeLibrary` 的地址位。
    pub(super) fn load_library() -> Option<usize> {
        for path in candidate_paths() {
            let wide = to_wide_null(&path);
            // SAFETY: `wide` 在调用期间存活且以 NUL 结尾；传入的是绝对路径，
            // LoadLibraryW 不会走当前目录/`PATH` 搜索（避免 DLL 劫持）。加载失败只返回
            // Err，继续尝试下一个候选路径。
            if let Ok(module) = unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) } {
                return Some(module.0 as usize);
            }
        }
        None
    }

    /// 解析一个导出符号并转换成函数指针。
    ///
    /// # Safety
    ///
    /// - `module` 必须是仍存活的 DLL 模块句柄地址；
    /// - `T` 必须是 `name` 对应导出函数的**准确**签名（ABI、参数、返回值全部一致），
    ///   否则调用该函数指针是未定义行为。
    pub(super) unsafe fn resolve_symbol<T: Copy>(module: usize, name: &'static [u8]) -> Option<T> {
        debug_assert_eq!(name.last(), Some(&0), "符号名必须以 NUL 结尾");
        debug_assert_eq!(size_of::<T>(), size_of::<FARPROC>(), "函数指针宽度应一致");
        let module = HMODULE(module as *mut core::ffi::c_void);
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
    /// `module` 必须由 [`load_library`] 返回且此前未被释放；调用后不得再使用该句柄。
    pub(super) unsafe fn free_library(module: usize) {
        let module = HMODULE(module as *mut core::ffi::c_void);
        // SAFETY: 调用方保证句柄有效且只释放一次；返回值只表示引用计数是否归零，忽略即可。
        unsafe {
            let _ = FreeLibrary(module);
        }
    }

    /// 候选 DLL 绝对路径（顺序即优先级）：
    ///
    /// 1. `%SystemRoot%\System32\nvml.dll` —— DCH 驱动随显示驱动把 NVML 装进 System32；
    /// 2. `%Program432%\NVIDIA Corporation\NVSMI\nvml.dll` —— 旧式/标准安装的回退位置。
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
    fn to_wide_null(path: &std::path::Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
}

/// Linux：`dlopen` 绝对路径 + `dlsym`。
#[cfg(target_os = "linux")]
mod platform {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    /// 打开 NVML 动态库，返回 `dlopen` 句柄的地址位。
    pub(super) fn load_library() -> Option<usize> {
        for path in candidate_paths() {
            let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
                // 路径含 NUL 字节，跳过（不 panic）。
                continue;
            };
            // SAFETY: `c_path` 在调用期间存活且以 NUL 结尾；使用 RTLD_NOW | RTLD_LOCAL
            // 立即解析全部符号并避免污染全局符号表。加载失败返回空指针。
            let handle =
                unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !handle.is_null() {
                return Some(handle as usize);
            }
        }
        None
    }

    /// 解析一个导出符号并转换成函数指针。
    ///
    /// # Safety
    ///
    /// - `module` 必须是仍存活的 `dlopen` 句柄地址；
    /// - `T` 必须是 `name` 对应导出函数的**准确**签名（ABI、参数、返回值全部一致），
    ///   否则调用该函数指针是未定义行为。
    pub(super) unsafe fn resolve_symbol<T: Copy>(module: usize, name: &'static [u8]) -> Option<T> {
        debug_assert_eq!(name.last(), Some(&0), "符号名必须以 NUL 结尾");
        debug_assert_eq!(
            std::mem::size_of::<T>(),
            std::mem::size_of::<*mut core::ffi::c_void>(),
            "函数指针宽度应一致"
        );
        // SAFETY: 调用方保证 `module` 有效；`name` 是以 NUL 结尾的 ASCII 字节串。
        // `dlsym` 在符号缺失时返回空指针，同时也可能合法返回空值（本用途不会）。
        let symbol = unsafe {
            libc::dlsym(
                module as *mut core::ffi::c_void,
                name.as_ptr().cast::<core::ffi::c_char>(),
            )
        };
        if symbol.is_null() {
            return None;
        }
        // SAFETY: `symbol` 非空且与 `T` 同为函数指针宽度（见上面的 debug_assert）；
        // 调用方保证 `T` 是该符号的准确签名，因此可按 `T` 读取这段指针宽度内存。
        Some(unsafe { core::mem::transmute_copy::<*mut core::ffi::c_void, T>(&symbol) })
    }

    /// 关闭动态库句柄。
    ///
    /// # Safety
    ///
    /// `module` 必须由 [`load_library`] 返回且此前未被关闭；调用后不得再使用该句柄。
    pub(super) unsafe fn free_library(module: usize) {
        // SAFETY: 调用方保证句柄有效且只关闭一次。
        unsafe {
            libc::dlclose(module as *mut core::ffi::c_void);
        }
    }

    /// 候选 `.so` 绝对路径（顺序即优先级）。
    ///
    /// 覆盖 Fedora/Arch 的 `/usr/lib64`、Debian/Ubuntu 的 multiarch 目录、
    /// NVIDIA 容器工具链的 `/usr/local/nvidia/lib64`，以及不带 soname 的安装。
    fn candidate_paths() -> Vec<PathBuf> {
        // 测试/非标准安装的显式覆盖：只接受绝对路径，且设置后不再回退到默认候选，
        // 便于验证「坏路径 → load 返回 None，不 panic」。
        if let Some(requested) = std::env::var_os("FFMPEGFREEUI_RS_NVML_PATH") {
            let requested = PathBuf::from(requested);
            return if requested.is_absolute() {
                vec![requested]
            } else {
                Vec::new()
            };
        }
        let mut paths = vec![PathBuf::from("/usr/lib64/libnvidia-ml.so.1")];
        if let Some(multiarch) = multiarch_libdir() {
            paths.push(
                PathBuf::from("/usr/lib")
                    .join(multiarch)
                    .join("libnvidia-ml.so.1"),
            );
        }
        paths.push(PathBuf::from("/usr/lib/libnvidia-ml.so.1"));
        paths.push(PathBuf::from("/usr/local/nvidia/lib64/libnvidia-ml.so.1"));
        // 没有 soname 的安装（部分容器/手动安装）。
        paths.push(PathBuf::from("/usr/lib64/libnvidia-ml.so"));
        paths.push(PathBuf::from("/usr/lib/libnvidia-ml.so"));
        paths
    }

    /// 当前架构的 Debian multiarch 目录名；未知架构返回 `None`。
    fn multiarch_libdir() -> Option<&'static str> {
        match std::env::consts::ARCH {
            "x86_64" => Some("x86_64-linux-gnu"),
            "aarch64" => Some("aarch64-linux-gnu"),
            "riscv64" => Some("riscv64-linux-gnu"),
            "powerpc64le" => Some("powerpc64le-linux-gnu"),
            "s390x" => Some("s390x-linux-gnu"),
            "i686" => Some("i386-linux-gnu"),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Nvml;

    /// `load` 在有无 NVIDIA 驱动时都不 panic；有设备时检查指标自洽。
    #[test]
    fn load_is_safe_and_metrics_are_consistent() {
        let Some(nvml) = Nvml::load() else {
            eprintln!("NVML 不可用（未安装 NVIDIA 驱动或 nvml 库不存在），跳过指标检查");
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

    /// `FFMPEGFREEUI_RS_NVML_PATH` 指向不存在/损坏的库时必须安全返回 `None`。
    #[cfg(target_os = "linux")]
    #[test]
    fn broken_nvml_override_returns_none_without_panic() {
        const CHILD_ENV: &str = "FFMPEGFREEUI_RS_NVML_TEST_CHILD";
        const PATH_ENV: &str = "FFMPEGFREEUI_RS_NVML_PATH";
        const TEST_NAME: &str = "broken_nvml_override_returns_none_without_panic";

        // 子进程由父测试通过 Command.env 设定初始 PATH_ENV，自身不改写进程环境。
        if let Ok(mode) = std::env::var(CHILD_ENV) {
            match mode.as_str() {
                "broken" => assert!(
                    Nvml::load().is_none(),
                    "损坏的 NVML 库应降级为 None，不应 panic"
                ),
                "missing" => assert!(Nvml::load().is_none(), "缺失的 NVML 库应降级为 None"),
                "relative" => assert!(Nvml::load().is_none(), "相对路径覆盖应被拒绝"),
                "empty" => assert!(Nvml::load().is_none(), "空路径覆盖应降级为 None"),
                other => panic!("未知 NVML 子进程模式：{other}"),
            }
            return;
        }

        use std::path::Path;
        use std::process::{Command, Output};

        fn assert_child_passed(output: &Output, mode: &str) {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "NVML 子进程（{mode}）失败\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(
                stdout.contains("1 passed; 0 failed"),
                "NVML 子进程（{mode}）未恰好执行 1 个目标用例\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
        }

        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-nvml-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("创建临时目录");
        let broken = root.join("libnvidia-ml.so.1");
        std::fs::write(&broken, b"not an ELF shared object").expect("写入坏库文件");
        let missing = root.join("missing.so");
        let exe = std::env::current_exe().expect("定位当前测试程序");
        // 1) 损坏库；2) 不存在；3) 相对路径；4) 空值。每个分支都在独立子进程内执行，
        // 环境变量只作为子进程的初始环境传入，父测试进程不调用 set_var/remove_var。
        let cases = [
            ("broken", broken.as_path()),
            ("missing", missing.as_path()),
            ("relative", Path::new("relative/libnvidia-ml.so.1")),
            ("empty", Path::new("")),
        ];
        let mut outputs = Vec::new();
        for (mode, path) in cases {
            let output = Command::new(&exe)
                .args([TEST_NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD_ENV, mode)
                .env(PATH_ENV, path)
                .output()
                .unwrap_or_else(|error| panic!("启动 NVML 子进程（{mode}）失败：{error}"));
            outputs.push((mode, output));
        }

        let _ = std::fs::remove_dir_all(root);
        for (mode, output) in &outputs {
            assert_child_passed(output, mode);
        }
    }
}
