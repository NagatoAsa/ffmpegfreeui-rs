//! 质量评测共享窗口的资源预算（纯函数）。
//!
//! 对齐上游 `画质评测引擎.vb` 的「资源预算与分轮调度」（静态阅读，独立实现）：
//! CPU、可用内存、可用显存共同限制一个窗口内可共享的候选数；内存/显存各保留
//! 25% 余量（下限分别为 384MiB/256MiB）；窗口帧数按实测内存与窗口成本分
//! 4096/2048/512 三档；不可确定硬解设备时只关闭硬解（`hardware`），CUDA
//! 评分模型仍按独立显存成本约束；RAM 探针不可得时走保守回退。

/// 1 MiB 的字节数。
pub const MIB: u64 = 1024 * 1024;

/// 每个窗口的基础主机内存成本。
const HOST_BASE_BYTES: u64 = 96 * MIB;
/// 每个窗口的基础设备内存成本。
const DEVICE_BASE_BYTES: u64 = 96 * MIB;
/// CUDA 评分模型的基础显存成本。
const CUDA_BASE_BYTES: u64 = 256 * MIB;
/// 内存余量下限。
const RAM_HEADROOM_FLOOR: u64 = 384 * MIB;
/// 显存余量下限。
const VRAM_HEADROOM_FLOOR: u64 = 256 * MIB;

/// 单个候选的预算输入（参考/对比两路信息合并后的纯数据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityBudgetPair {
    /// `max(参考宽*高, 对比宽*高)`。
    pub pixels: u64,
    /// 该 pair 的帧数。
    pub frames: u32,
    /// 该候选待处理的评分项数。
    pub pending_jobs: u32,
    /// 是否有待处理的 VMAF 项。
    pub pending_vmaf: bool,
    /// 任一路像素格式是否命中高位深集合。
    pub high_bit_depth: bool,
    /// 参考侧是否为图片。
    pub reference_is_image: bool,
}

/// 资源预算的环境输入（由调用方/平台探针注入，本模块不访问 OS/时间）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityBudgetEnv {
    /// 已钳到 >=1 的线程预算（`CPU-1` 语义或现有 threads 覆盖）。
    pub cpu: u32,
    /// 可用内存；`None` 表示探针不可得（保守回退）。
    pub ram_available: Option<u64>,
    /// 可用显存（全部卡，恰好一张才 `Some`）。
    pub vram_available: Option<u64>,
    /// 可用显存（仅 NVIDIA，恰好一张才 `Some`）。
    pub vram_available_cuda: Option<u64>,
    /// 已测每候选内存（上限下界）。
    pub measured_ram: u64,
    /// 已测每候选显存。
    pub measured_vram: u64,
    /// 是否使用 CUDA 类型的 VMAF 模型。
    pub cuda_model: bool,
    /// 共享候选数上限（默认 4；压力后 1）。
    pub shared_candidate_limit: u32,
    /// 当前 FFmpeg 是否支持限制滤镜帧数。
    pub filter_frame_limit_supported: bool,
}

/// 资源预算结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityBudget {
    /// 该候选（或组）可用候选数；0 表示超预算，需要上层排除。
    pub candidates: u32,
    /// 仅控制 `-hwaccel`；不关闭 CUDA 评分模型。
    pub hardware: bool,
    /// 窗口帧数（至少 512）。
    pub frames: u32,
    /// 每候选主机内存成本。
    pub host_cost: u64,
    /// 每候选设备内存成本。
    pub device_cost: u64,
    /// CUDA 评分显存成本。
    pub cuda_cost: u64,
    /// RAM 探针不可得时的保守回退结果。
    pub fallback: bool,
}

/// 按上游公式计算一组候选的资源预算。
///
/// 空候选组返回 `candidates=0`（无候选可准入），成本字段仍按公式给出；
/// `ram_available=None` 时无论显存是否可用都返回保守回退结果
/// （1 候选、软件、512 帧、`fallback=true`），成本字段仍计算供诊断。
pub fn budget(pairs: &[QualityBudgetPair], env: &QualityBudgetEnv) -> QualityBudget {
    let pixels = pairs.iter().map(|pair| pair.pixels).max().unwrap_or(0);
    let pending_jobs = pairs
        .iter()
        .map(|pair| u64::from(pair.pending_jobs))
        .max()
        .unwrap_or(0);
    let max_frames = pairs
        .iter()
        .map(|pair| u64::from(pair.frames))
        .max()
        .unwrap_or(0);
    let has_vmaf = pairs.iter().any(|pair| pair.pending_vmaf);
    let cuda = has_vmaf && env.cuda_model;
    let high_bit_depth = pairs.iter().any(|pair| pair.high_bit_depth);

    let frame_bytes = pixels
        .div_ceil(256)
        .saturating_mul(256)
        .saturating_mul(if high_bit_depth { 6 } else { 3 });
    let host_frame_factor = 24u64
        .saturating_add(4u64.saturating_mul(pending_jobs))
        .saturating_add(if has_vmaf { 10 } else { 0 });
    let host_cost = HOST_BASE_BYTES
        .saturating_add(frame_bytes.saturating_mul(host_frame_factor))
        .saturating_add(
            max_frames.saturating_mul(48u64.saturating_mul(pending_jobs).saturating_add(96)),
        )
        .max(env.measured_ram);
    let device_cost = DEVICE_BASE_BYTES.saturating_add(frame_bytes.saturating_mul(32));
    let cuda_cost = if cuda {
        CUDA_BASE_BYTES.saturating_add(
            pixels
                .saturating_mul(if high_bit_depth { 6 } else { 2 })
                .saturating_mul(20),
        )
    } else {
        0
    };

    let Some(first) = pairs.first() else {
        return QualityBudget {
            candidates: 0,
            hardware: false,
            frames: 512,
            host_cost,
            device_cost,
            cuda_cost,
            fallback: env.ram_available.is_none(),
        };
    };

    let Some(ram) = env.ram_available else {
        return QualityBudget {
            candidates: 1,
            hardware: false,
            frames: 512,
            host_cost,
            device_cost,
            cuda_cost,
            fallback: true,
        };
    };

    // 上游「可用显存(cuda)」：CUDA 评分只统计 NVIDIA 单卡，否则统计任意单卡；
    // 参考是图片且不用 CUDA 评分时完全不看显存。
    let video = if first.reference_is_image && !cuda {
        None
    } else if cuda {
        env.vram_available_cuda
    } else {
        env.vram_available
    };
    let device_with_cuda = device_cost.saturating_add(cuda_cost);
    let mut capacity = concurrency_limit(
        env.cpu,
        ram,
        video,
        host_cost,
        env.measured_vram.max(device_with_cuda),
    );
    // 上游 `hardware` 条件：除了本次容量计算所用的显存口径外，多卡/无卡/采样
    // 失败（全卡口径为 `None`）也要关闭硬解。CUDA 评分模型不受 `hardware` 影响。
    let hardware = !first.reference_is_image
        && capacity > 0
        && video.is_some()
        && (!cuda || env.vram_available.is_some());
    if !hardware {
        let software_device_cost = if cuda {
            cuda_cost.max(env.measured_vram)
        } else {
            0
        };
        capacity = concurrency_limit(env.cpu, ram, video, host_cost, software_device_cost);
    }
    let frames = if ram > host_cost.saturating_mul(4) {
        4096
    } else if ram > host_cost.saturating_mul(2) {
        2048
    } else {
        512
    };
    let frames = if env.filter_frame_limit_supported {
        frames
    } else {
        frames.min(512)
    };
    let candidates = capacity.min(env.shared_candidate_limit.max(1));
    QualityBudget {
        candidates,
        hardware,
        frames,
        host_cost,
        device_cost,
        cuda_cost,
        fallback: false,
    }
}

/// 是否为上游认定的高位深/4:4:4/ RGB 像素格式（ASCII 忽略大小写）。
pub fn is_high_bit_depth_pix_fmt(pix_fmt: &str) -> bool {
    const PATTERNS: [&str; 9] = ["10", "12", "14", "16", "48", "64", "444", "rgb", "bgr"];
    let lower = pix_fmt.to_ascii_lowercase();
    PATTERNS.iter().any(|pattern| lower.contains(pattern))
}

/// 上游「并发上限」：CPU、内存余量、显存/设备成本共同限制窗口内候选数。
fn concurrency_limit(
    cpu: u32,
    ram: u64,
    video: Option<u64>,
    host_cost: u64,
    device_cost: u64,
) -> u32 {
    let mut slots = (cpu / 3).clamp(1, 4);
    let ram_reserve = RAM_HEADROOM_FLOOR.max(ram / 4);
    let ram_slots = ram.saturating_sub(ram_reserve) / host_cost.max(1);
    if ram_slots < u64::from(slots) {
        slots = ram_slots as u32;
    }
    if device_cost > 0 {
        let Some(video) = video else {
            return slots.min(1);
        };
        let vram_reserve = VRAM_HEADROOM_FLOOR.max(video / 4);
        let vram_slots = video
            .saturating_sub(vram_reserve)
            .checked_div(device_cost)
            .unwrap_or(0);
        if vram_slots < u64::from(slots) {
            slots = vram_slots as u32;
        }
    }
    slots
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST_A: u64 = 274_989_696;
    const DEVICE_A: u64 = 299_728_896;
    const HOST_CUDA_A: u64 = 337_197_696;
    const CUDA_COST_A: u64 = 351_379_456;

    fn base_pair() -> QualityBudgetPair {
        QualityBudgetPair {
            pixels: 1920 * 1080,
            frames: 1000,
            pending_jobs: 1,
            pending_vmaf: false,
            high_bit_depth: false,
            reference_is_image: false,
        }
    }

    fn image_pair() -> QualityBudgetPair {
        QualityBudgetPair {
            reference_is_image: true,
            ..base_pair()
        }
    }

    fn base_env() -> QualityBudgetEnv {
        QualityBudgetEnv {
            cpu: 16,
            ram_available: Some(64 * 1024 * MIB),
            vram_available: Some(64 * 1024 * MIB),
            vram_available_cuda: Some(64 * 1024 * MIB),
            measured_ram: 0,
            measured_vram: 0,
            cuda_model: false,
            shared_candidate_limit: 4,
            filter_frame_limit_supported: true,
        }
    }

    #[test]
    fn cpu_limit_caps_candidates_at_one_four_and_sixteen_cores() {
        let mut env = base_env();
        for (cpu, expected) in [(0, 1), (1, 1), (4, 1), (9, 3), (16, 4)] {
            env.cpu = cpu;
            let result = budget(&[image_pair()], &env);
            assert_eq!(result.candidates, expected, "cpu={cpu}");
        }
    }

    #[test]
    fn ram_reserves_quarter_with_384_mib_floor() {
        let mut env = base_env();
        env.ram_available = Some(4 * HOST_A);
        let result = budget(&[image_pair()], &env);
        assert_eq!(result.host_cost, HOST_A);
        assert_eq!(
            result.candidates, 2,
            "384MiB floor beats the 25% reserve for a small host cost"
        );
        assert!(!result.fallback);

        let big = QualityBudgetPair {
            pixels: 3840 * 2160,
            frames: 10_000,
            pending_jobs: 4,
            ..image_pair()
        };
        let big_host = 1_098_871_296;
        env.ram_available = Some(4 * big_host);
        let result = budget(&[big], &env);
        assert_eq!(result.host_cost, big_host);
        assert_eq!(result.candidates, 3, "25% reserve leaves 3 of 4 slots");
        env.ram_available = Some(6 * big_host);
        assert_eq!(budget(&[big], &env).candidates, 4);

        // 恰好整除边界与下一档（ram/4 高于 384MiB 下限；余量按整除向下取整）。
        let host = 1_258_291_200;
        assert_eq!(concurrency_limit(16, 1_677_721_600, None, host, 0), 1);
        assert_eq!(concurrency_limit(16, 1_677_721_596, None, host, 0), 0);
        assert_eq!(concurrency_limit(16, 6 * host, None, host, 0), 4);
    }

    #[test]
    fn gpu_device_cost_reserves_vram_with_256_mib_floor() {
        let pair = QualityBudgetPair {
            pixels: 320 * 240,
            frames: 100,
            ..base_pair()
        };
        let mut env = base_env();
        let device = 108_036_096;
        env.vram_available = Some(4 * device);
        let result = budget(&[pair], &env);
        assert_eq!(result.host_cost, 107_128_896);
        assert_eq!(result.device_cost, device);
        assert!(result.hardware);
        assert_eq!(
            result.candidates, 1,
            "VRAM floor leaves only one device cost"
        );

        env.vram_available = Some(10 * device);
        let result = budget(&[pair], &env);
        assert!(result.hardware);
        assert_eq!(result.candidates, 4, "CPU cap 4 is reached");
    }

    #[test]
    fn concurrency_limit_without_video_and_with_device_cost_is_at_most_one() {
        let huge = 64 * 1024 * MIB;
        assert_eq!(concurrency_limit(16, huge, None, 100 * MIB, MIB), 1);
        assert_eq!(concurrency_limit(16, huge, None, 100 * MIB, 0), 4);
        assert_eq!(concurrency_limit(16, huge, Some(huge), 100 * MIB, MIB), 4);
        assert_eq!(concurrency_limit(1, huge, None, 100 * MIB, 0), 1);
    }

    #[test]
    fn missing_vram_only_disables_hardware_for_software_cpu_metrics() {
        let mut env = base_env();
        env.vram_available = None;
        env.vram_available_cuda = None;
        let result = budget(&[base_pair()], &env);
        assert_eq!(result.host_cost, HOST_A);
        assert!(!result.hardware);
        assert_eq!(result.candidates, 4);
        assert_eq!(result.frames, 4096);
        assert!(!result.fallback);

        let mut cuda_env = base_env();
        cuda_env.cuda_model = true;
        cuda_env.vram_available = None;
        cuda_env.vram_available_cuda = None;
        let cuda_pair = QualityBudgetPair {
            pending_vmaf: true,
            ..base_pair()
        };
        let result = budget(&[cuda_pair], &cuda_env);
        assert_eq!(result.host_cost, HOST_CUDA_A);
        assert_eq!(result.cuda_cost, CUDA_COST_A);
        assert!(!result.hardware);
        assert_eq!(result.candidates, 1);
    }

    #[test]
    fn cuda_uses_nvidia_vram_for_capacity_and_requires_both_views_for_hardware() {
        let pair = QualityBudgetPair {
            pending_vmaf: true,
            ..base_pair()
        };
        let mut env = base_env();
        env.cuda_model = true;
        let total = DEVICE_A + CUDA_COST_A;

        env.vram_available = Some(64 * 1024 * MIB);
        env.vram_available_cuda = Some(4 * total);
        let result = budget(&[pair], &env);
        assert_eq!(result.host_cost, HOST_CUDA_A);
        assert_eq!(result.device_cost, DEVICE_A);
        assert_eq!(result.cuda_cost, CUDA_COST_A);
        assert!(result.hardware);
        assert_eq!(result.candidates, 3, "capacity uses NVIDIA-only VRAM");

        env.vram_available_cuda = None;
        let result = budget(&[pair], &env);
        assert!(!result.hardware);
        assert_eq!(result.candidates, 1);

        env.vram_available = None;
        env.vram_available_cuda = Some(64 * 1024 * MIB);
        let result = budget(&[pair], &env);
        assert!(
            !result.hardware,
            "multi-card (all-card view unavailable) disables hardware decode"
        );
        assert_eq!(
            result.candidates, 4,
            "CUDA scoring can still share by NVIDIA VRAM"
        );
    }

    #[test]
    fn hardware_is_disabled_for_image_references() {
        let mut env = base_env();
        let result = budget(&[image_pair()], &env);
        assert!(!result.hardware);
        assert_eq!(result.candidates, 4);
        assert_eq!(result.frames, 4096);

        env.cuda_model = true;
        let cuda_image = QualityBudgetPair {
            pending_vmaf: true,
            ..image_pair()
        };
        let result = budget(&[cuda_image], &env);
        assert!(!result.hardware);
        assert_eq!(result.host_cost, HOST_CUDA_A);
        assert_eq!(result.cuda_cost, CUDA_COST_A);
        assert_eq!(result.candidates, 4);
    }

    #[test]
    fn window_frames_follow_ram_tiers_and_filter_frame_limit_cap() {
        let pair = image_pair();
        let mut env = base_env();
        for (ram, expected) in [
            (4 * HOST_A + 1, 4096),
            (4 * HOST_A, 2048),
            (2 * HOST_A + 1, 2048),
            (2 * HOST_A, 512),
            (0, 512),
        ] {
            env.ram_available = Some(ram);
            let result = budget(&[pair], &env);
            assert_eq!(result.frames, expected, "ram={ram}");
            assert!(!result.fallback);
        }

        env.ram_available = Some(4 * HOST_A + 1);
        env.filter_frame_limit_supported = false;
        let result = budget(&[pair], &env);
        assert_eq!(result.frames, 512);
        assert_eq!(result.candidates, 2);
    }

    #[test]
    fn high_bit_depth_costs_use_six_bytes_and_pix_fmt_patterns() {
        let low = QualityBudgetPair {
            pixels: 257,
            frames: 10,
            pending_jobs: 1,
            ..image_pair()
        };
        let high = QualityBudgetPair {
            high_bit_depth: true,
            ..low
        };
        let env = base_env();
        let result = budget(&[low], &env);
        assert_eq!(result.host_cost, 100_707_744);
        assert_eq!(result.device_cost, 100_712_448);
        let result = budget(&[high], &env);
        assert_eq!(result.host_cost, 100_750_752);
        assert_eq!(result.device_cost, 100_761_600);

        for fmt in [
            "yuv420p10le",
            "yuv420p12le",
            "yuv420p14le",
            "yuv420p16le",
            "yuv420p48le",
            "yuv420p64le",
            "yuv444p",
            "rgb24",
            "bgr24",
            "p010le",
            "YUV444P",
            "RGB24",
        ] {
            assert!(is_high_bit_depth_pix_fmt(fmt), "{fmt}");
        }
        for fmt in ["yuv420p", "yuv422p", "yuvj420p", "gray", "gbrp", "nv21"] {
            assert!(!is_high_bit_depth_pix_fmt(fmt), "{fmt}");
        }
    }

    #[test]
    fn measured_ram_and_vram_raise_cost_lower_bounds() {
        let mut env = base_env();
        env.measured_vram = 1024 * MIB;
        env.vram_available = Some(4 * 1024 * MIB);
        let result = budget(&[base_pair()], &env);
        assert_eq!(result.host_cost, HOST_A);
        assert_eq!(result.candidates, 3);
        assert!(result.hardware);

        let mut env = base_env();
        env.measured_ram = 4 * HOST_A;
        env.ram_available = Some(10 * HOST_A);
        let result = budget(&[image_pair()], &env);
        assert_eq!(result.host_cost, 4 * HOST_A);
        assert_eq!(result.frames, 2048);
        assert_eq!(result.candidates, 1);
        assert!(!result.fallback);
    }

    #[test]
    fn shared_candidate_limit_caps_capacity_and_zero_is_defensive() {
        let pair = image_pair();
        let mut env = base_env();
        for (limit, expected) in [(0, 1), (1, 1), (2, 2), (4, 4), (9, 4)] {
            env.shared_candidate_limit = limit;
            let result = budget(&[pair], &env);
            assert_eq!(result.candidates, expected, "limit={limit}");
        }
    }

    #[test]
    fn ram_unknown_falls_back_to_one_software_candidate_and_512_frames() {
        let mut env = base_env();
        env.ram_available = None;
        env.cuda_model = true;
        let pair = QualityBudgetPair {
            pending_jobs: 2,
            pending_vmaf: true,
            high_bit_depth: true,
            ..base_pair()
        };
        let result = budget(&[pair], &env);
        assert_eq!(result.candidates, 1);
        assert!(!result.hardware);
        assert_eq!(result.frames, 512);
        assert!(result.fallback);
        assert_eq!(result.host_cost, 623_402_496);
        assert_eq!(result.device_cost, 498_794_496);
        assert_eq!(result.cuda_cost, 517_267_456);

        env.cuda_model = false;
        let result = budget(&[base_pair()], &env);
        assert_eq!(result.candidates, 1);
        assert!(!result.hardware);
        assert_eq!(result.frames, 512);
        assert!(result.fallback);
    }

    #[test]
    fn known_zero_ram_and_insufficient_capacity_yield_zero_candidates() {
        let mut env = base_env();
        env.ram_available = Some(0);
        let result = budget(&[base_pair()], &env);
        assert_eq!(result.candidates, 0);
        assert!(!result.fallback);
        assert!(!result.hardware);
        assert_eq!(result.frames, 512);

        let mut env = base_env();
        env.ram_available = Some(HOST_A);
        let result = budget(&[image_pair()], &env);
        assert_eq!(result.candidates, 0);
        assert!(!result.fallback);
        assert_eq!(result.frames, 512);
    }

    #[test]
    fn host_cost_includes_vmaf_and_max_frames_terms() {
        let env = base_env();
        let pair = QualityBudgetPair {
            pixels: 257,
            frames: 100,
            ..image_pair()
        };
        let result = budget(&[pair], &env);
        assert_eq!(result.host_cost, 100_720_704);
        assert_eq!(result.device_cost, 100_712_448);
        assert_eq!(result.cuda_cost, 0);

        let vmaf = QualityBudgetPair {
            pending_vmaf: true,
            ..pair
        };
        let result = budget(&[vmaf], &env);
        assert_eq!(result.host_cost, 100_736_064, "+10*frame for VMAF");
        assert_eq!(result.cuda_cost, 0);

        let two_jobs = QualityBudgetPair {
            pending_jobs: 2,
            ..vmaf
        };
        assert_eq!(budget(&[two_jobs], &env).host_cost, 100_747_008);

        let more_frames = QualityBudgetPair {
            frames: 200,
            ..pair
        };
        assert_eq!(budget(&[more_frames], &env).host_cost, 100_735_104);

        let mut cuda_env = base_env();
        cuda_env.cuda_model = true;
        let result = budget(&[vmaf], &cuda_env);
        assert_eq!(
            result.cuda_cost, 268_445_736,
            "CUDA cost uses unrounded pixels"
        );
        let cuda_high = QualityBudgetPair {
            high_bit_depth: true,
            ..vmaf
        };
        assert_eq!(budget(&[cuda_high], &cuda_env).cuda_cost, 268_466_296);
    }

    #[test]
    fn pairs_aggregate_maxima_and_first_pair_controls_reference_image() {
        let first = QualityBudgetPair {
            pixels: 257,
            frames: 10,
            pending_jobs: 1,
            pending_vmaf: false,
            high_bit_depth: false,
            reference_is_image: false,
        };
        let second = QualityBudgetPair {
            pixels: 1024,
            frames: 20,
            pending_jobs: 2,
            pending_vmaf: true,
            high_bit_depth: true,
            reference_is_image: true,
        };
        let env = base_env();
        let result = budget(&[first, second], &env);
        assert_eq!(result.host_cost, 100_925_184);
        assert_eq!(result.device_cost, 100_859_904);
        assert_eq!(result.cuda_cost, 0);
        assert!(result.hardware, "first pair is a video reference");
        assert_eq!(result.candidates, 4);
        assert_eq!(result.frames, 4096);

        let result = budget(&[second, first], &env);
        assert_eq!(result.host_cost, 100_925_184);
        assert!(
            !result.hardware,
            "first pair is an image reference; video VRAM is ignored"
        );
        assert_eq!(result.candidates, 4);
    }

    #[test]
    fn saturating_costs_and_capacity_never_overflow() {
        let extreme = QualityBudgetPair {
            pixels: u64::MAX,
            frames: u32::MAX,
            pending_jobs: u32::MAX,
            pending_vmaf: true,
            high_bit_depth: true,
            reference_is_image: false,
        };
        let mut env = base_env();
        env.ram_available = None;
        env.cuda_model = true;
        env.vram_available = Some(u64::MAX);
        env.vram_available_cuda = Some(u64::MAX);
        let result = budget(&[extreme], &env);
        assert_eq!(result.host_cost, u64::MAX);
        assert_eq!(result.device_cost, u64::MAX);
        assert_eq!(result.cuda_cost, u64::MAX);
        assert_eq!(result.candidates, 1);
        assert!(!result.hardware);
        assert_eq!(result.frames, 512);
        assert!(result.fallback);

        env.ram_available = Some(u64::MAX);
        let result = budget(&[extreme], &env);
        assert_eq!(result.candidates, 0);
        assert_eq!(result.host_cost, u64::MAX);
        assert_eq!(result.frames, 512);
        assert!(!result.fallback);
        assert!(!result.hardware);
    }

    #[test]
    fn empty_pairs_have_no_candidates_and_still_report_costs() {
        let env = base_env();
        let result = budget(&[], &env);
        assert_eq!(result.candidates, 0);
        assert!(!result.hardware);
        assert_eq!(result.frames, 512);
        assert_eq!(result.host_cost, 96 * MIB);
        assert_eq!(result.device_cost, 96 * MIB);
        assert_eq!(result.cuda_cost, 0);
        assert!(!result.fallback);

        let mut unknown = env;
        unknown.ram_available = None;
        let result = budget(&[], &unknown);
        assert_eq!(result.candidates, 0);
        assert!(result.fallback);
    }
}
