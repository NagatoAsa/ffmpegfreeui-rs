//! 音频编码器数据库。
//!
//! 数据逐条移植自 FFmpegFreeUI 6.6.6 的 `音频编码器数据库_v6.vb`（39 项，无分类）。
//! 与视频侧不同，音频的「默认附加参数」会真正写入命令（如 `-aac_coder nmr`、
//! `-profile:a aac_he`）；「质量参数」「特殊参数」只做 UI 候选/tooltip 文档。
//!
//! 私有 ID（`audio.copy`、`aac.fdk` 等）是预设持久化键；命令行编码器名从数据库查，
//! 未知 ID 由命令生成层给出明确错误而不是静默丢失 `-c:a`。

use std::sync::LazyLock;

/// 音频编码器参数（对应 VB `音频编码器参数数据`：参数名 + 值范围说明 + 说明 + 默认值）。
///
/// 与视频 [`crate::encoder::SpecialParam`] 的差异：音频参数有独立的「说明」与「默认值」，
/// 且默认值为空时「转命令行文本」只输出参数名（如质量参数 `-q:a`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioParam {
    /// 参数名（如 `-q:a`、`-aac_coder`）。
    pub arg: String,
    /// 值范围说明（如 `0/1`、`0~4`）。
    pub range_help: String,
    /// 参数说明（tooltip 括号内文本）。
    pub help: String,
    /// 默认值（非空时「转命令行文本」带值；默认附加参数使用）。
    pub default: String,
}

impl AudioParam {
    /// 构造只有参数名 + 值范围说明的参数（质量参数等）。
    pub fn new(arg: &str, range_help: &str) -> Self {
        Self {
            arg: arg.to_owned(),
            range_help: range_help.to_owned(),
            help: String::new(),
            default: String::new(),
        }
    }

    /// 构造完整参数（参数名 / 值范围说明 / 说明 / 默认值）。
    pub fn with_help(arg: &str, range_help: &str, help: &str) -> Self {
        Self {
            arg: arg.to_owned(),
            range_help: range_help.to_owned(),
            help: help.to_owned(),
            default: String::new(),
        }
    }

    /// 构造带默认值的参数（默认附加参数，如 `-aac_coder nmr`）。
    pub fn with_default(arg: &str, range_help: &str, help: &str, default: &str) -> Self {
        Self {
            arg: arg.to_owned(),
            range_help: range_help.to_owned(),
            help: help.to_owned(),
            default: default.to_owned(),
        }
    }

    /// 转命令行文本（VB `转命令行文本`）：默认值为空时只有参数名。
    pub fn command_text(&self) -> String {
        if self.arg.is_empty() {
            String::new()
        } else if self.default.is_empty() {
            self.arg.clone()
        } else {
            format!("{} {}", self.arg, self.default)
        }
    }

    /// 转说明文本（VB `转说明文本`，含 `0/1` 通用值补全）。
    pub fn help_text(&self) -> String {
        let range = self.range_help_with_generic_hint();
        let mut text = format!("{} {}", self.arg, range).trim().to_owned();
        if !self.help.is_empty() {
            text.push('（');
            text.push_str(&self.help);
            text.push('）');
        }
        text
    }

    /// 值范围说明 + VB `补全通用值说明`（含 `0/1` 且未解释时追加开关含义）。
    fn range_help_with_generic_hint(&self) -> String {
        let text = self.range_help.trim();
        if text.is_empty() {
            return String::new();
        }
        let needs_hint = text.contains("0/1")
            && !text.contains("0=关闭")
            && !text.contains("0 关闭")
            && !text.contains("1 不循环");
        if needs_hint {
            format!("{text}；0=关闭，1=开启")
        } else {
            text.to_owned()
        }
    }
}

/// 音频编码器数据库条目（对应 VB `音频编码器数据`，11 个字段全保留）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioEncoderData {
    /// 私有 ID（稳定键，预设持久化用）。
    pub private_id: String,
    /// 显示名称（UI 下拉用）。
    pub display_name: String,
    /// 命令行编码器名（→ `-c:a`；禁用项为 `-an`）。
    pub command_name: String,
    /// 描述。
    pub description: String,
    /// 质量参数列表（仅候选/文档）。
    pub quality_params: Vec<AudioParam>,
    /// 特殊参数列表（tooltip 文档）。
    pub special_params: Vec<AudioParam>,
    /// 默认附加参数列表（**会写入命令**）。
    pub extra_default_params: Vec<AudioParam>,
    /// 支持说明（输入格式/采样率/声道等）。
    pub support_note: String,
    /// 旧版命令文本别名（`|` 分隔的迁移别名 + 命令行编码器名）。
    pub legacy_aliases: Vec<String>,
    /// 是否复制流。
    pub is_copy: bool,
    /// 是否禁用。
    pub is_disabled: bool,
}

impl AudioEncoderData {
    /// 默认附加参数转命令行片段（跳过空参数名）。
    pub fn default_extra_args(&self) -> Vec<String> {
        self.extra_default_params
            .iter()
            .map(AudioParam::command_text)
            .filter(|text| !text.is_empty())
            .collect()
    }

    /// 构造基础条目（默认无参数；旧版别名先放命令行名，后续可追加迁移别名）。
    fn base(private_id: &str, display_name: &str, command_name: &str, description: &str) -> Self {
        let mut legacy_aliases = Vec::new();
        if !command_name.is_empty() {
            legacy_aliases.push(command_name.to_owned());
        }
        Self {
            private_id: private_id.to_owned(),
            display_name: display_name.to_owned(),
            command_name: command_name.to_owned(),
            description: description.to_owned(),
            quality_params: Vec::new(),
            special_params: Vec::new(),
            extra_default_params: Vec::new(),
            support_note: String::new(),
            legacy_aliases,
            is_copy: false,
            is_disabled: false,
        }
    }

    /// 设置质量参数列表。
    fn with_quality(mut self, quality_params: Vec<AudioParam>) -> Self {
        self.quality_params = quality_params;
        self
    }

    /// 设置特殊参数列表。
    fn with_special(mut self, special_params: Vec<AudioParam>) -> Self {
        self.special_params = special_params;
        self
    }

    /// 设置默认附加参数列表。
    fn with_extra_default(mut self, extra_default_params: Vec<AudioParam>) -> Self {
        self.extra_default_params = extra_default_params;
        self
    }

    /// 设置支持说明。
    fn with_support_note(mut self, support_note: &str) -> Self {
        self.support_note = support_note.to_owned();
        self
    }

    /// 追加旧版命令文本别名（置于命令行名之前，保持 VB 旧版命令索引顺序）。
    fn with_legacy_aliases(mut self, aliases: &[&str]) -> Self {
        let mut merged: Vec<String> = aliases.iter().map(|alias| (*alias).to_owned()).collect();
        for existing in self.legacy_aliases {
            if !merged
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(&existing))
            {
                merged.push(existing);
            }
        }
        self.legacy_aliases = merged;
        self
    }

    /// 标记为复制流。
    fn with_copy(mut self) -> Self {
        self.is_copy = true;
        self
    }

    /// 标记为禁用。
    fn with_disabled(mut self) -> Self {
        self.is_disabled = true;
        self
    }
}

/// 质量参数构造器：`参数(参数名, 值范围说明)`。
fn audio_param(arg: &str, range_help: &str) -> AudioParam {
    AudioParam::new(arg, range_help)
}

/// 特殊参数构造器：`参数(参数名, 值范围说明, 说明)`。
fn audio_special(arg: &str, range_help: &str, help: &str) -> AudioParam {
    AudioParam::with_help(arg, range_help, help)
}

/// AudioToolbox 编码器共用参数（VB `AudioToolbox参数`）。
fn audio_toolbox_specials() -> Vec<AudioParam> {
    vec![
        audio_special(
            "-aac_at_mode",
            "auto/cbr/abr/cvbr/vbr",
            "码率模式：vbr 配合 -q:a；cbr/abr/cvbr 配合 -b:a；auto 有 -q:a 时用 VBR，否则用 CBR",
        ),
        audio_special("-aac_at_quality", "0~2", "质量/速度级别；0=默认"),
    ]
}

/// 音频编码器构造器：`基础(私有ID, 显示名称, 命令行编码器名, 描述)`。
fn aenc(
    private_id: &str,
    display_name: &str,
    command_name: &str,
    description: &str,
) -> AudioEncoderData {
    AudioEncoderData::base(private_id, display_name, command_name, description)
}

/// 构建全量 39 项音频编码器数据库（顺序与 VB `初始化编码器()` 一致）。
fn build_audio_encoders() -> Vec<AudioEncoderData> {
    let mut list = Vec::with_capacity(39);

    list.push(
        aenc(
            "audio.copy",
            "复制流",
            "copy",
            "直接复制源音频，不重新编码。",
        )
        .with_copy(),
    );
    list.push(aenc("audio.disable", "禁用", "-an", "不输出音频流。").with_disabled());

    // ---- AAC 家族 ----
    let aac_specials = || {
        vec![
            audio_special(
                "-aac_coder",
                "nmr/twoloop/fast",
                "编码算法：nmr=默认，twoloop=旧版质量优先，fast=旧版速度优先",
            ),
            audio_special(
                "-aac_nmr_speed",
                "0~4",
                "NMR 搜索速度：0=最慢且质量最高，4=最快",
            ),
            audio_special(
                "-aac_rc",
                "cbr/abr",
                "仅用于 NMR 的目标码率模式：cbr=恒定码率（默认），abr=平均码率；配合 -b:a",
            ),
            audio_special(
                "-aac_ms",
                "auto/0/1",
                "M/S 立体声：auto=自动，0=关闭，1=强制",
            ),
            audio_special("-aac_is", "0/1", "强度立体声，默认 1"),
            audio_special("-aac_pns", "0/1", "感知噪声替代，低码率时可能有益"),
            audio_special("-aac_tns", "0/1", "时域噪声整形"),
            audio_special("-aac_pce", "0/1", "写入 PCE 声道配置"),
            audio_special(
                "-aac_allow_71wide",
                "0/1",
                "允许 7.1(wide) 声道布局不使用 PCE",
            ),
        ]
    };
    let aac_native_support = "输入：fltp；采样率：7.35~96 kHz 的标准 AAC 档位。";
    list.push(
        aenc(
            "aac.native",
            "AAC",
            "aac",
            "FFmpeg 原生 AAC；包含 NMR 的新版构建默认使用 NMR，可用 -aac_coder 切换算法。",
        )
        .with_quality(vec![
            audio_param("-q:a", "可变质量：0.1~2.0 常用；越高越清晰、体积越大"),
            audio_param("-b:a", "目标码率：如 128k/192k/320k"),
        ])
        .with_special(aac_specials())
        .with_support_note(aac_native_support),
    );
    list.push(
        aenc(
            "aac.nmr",
            "NMR AAC",
            "aac",
            "FFmpeg 原生 AAC，显式选择 NMR 模式；需要支持 -aac_coder nmr 的 FFmpeg。",
        )
        .with_extra_default(vec![AudioParam::with_default(
            "-aac_coder",
            "nmr",
            "固定使用 NMR",
            "nmr",
        )])
        .with_quality(vec![
            audio_param("-q:a", "可变质量：0.1~2.0 常用；越高越清晰、体积越大"),
            audio_param("-b:a", "目标码率：如 96k/128k/192k/320k"),
        ])
        .with_special(aac_specials().into_iter().skip(1).collect())
        .with_support_note(aac_native_support)
        .with_legacy_aliases(&["nmraac", "aac -aac_coder nmr", "aac -aac_coder:a nmr"]),
    );

    let fdk_specials = || {
        vec![
            audio_special("-afterburner", "0/1", "质量后处理，默认 1"),
            audio_special(
                "-signaling",
                "default/implicit/explicit_sbr/explicit_hierarchical",
                "SBR/PS 信令：default=自动，implicit=兼容，explicit_sbr=显式 SBR，explicit_hierarchical=分层",
            ),
            audio_special("-latm", "0/1", "输出 LATM/LOAS"),
        ]
    };
    let fdk_frame_length = audio_special("-frame_length", "-1/1024", "AAC 帧长：-1=自动");
    list.push(
        aenc(
            "aac.fdk",
            "FDK AAC",
            "libfdk_aac",
            "Fraunhofer FDK AAC；需要含 libfdk_aac 的 FFmpeg。",
        )
        .with_quality(vec![
            audio_param("-vbr", "质量模式：0=关闭；1~5，越高越清晰、体积越大"),
            audio_param("-b:a", "目标码率：如 64k/96k/128k/192k"),
        ])
        .with_special({
            let mut special = fdk_specials();
            special.push(fdk_frame_length);
            special
        })
        .with_support_note("输入：s16；采样率：8~96 kHz；声道布局包括 mono、stereo、5.1、7.1、7.1(wide) 和 5.1.2(back)。"),
    );
    list.push(
        aenc(
            "aac.fdk.xhe",
            "FDK xHE-AAC",
            "libfdk_xhe_aac",
            "Fraunhofer FDK xHE-AAC；需要含 libfdk_xhe_aac 的 FFmpeg。",
        )
        .with_quality(vec![
            audio_param("-vbr", "VBR 模式：-1=默认；0~6"),
            audio_param("-b:a", "目标码率：如 32k/64k/96k/128k"),
        ])
        .with_special(vec![
            audio_special(
                "-live_loudness_level",
                "-31~-10 LUFS",
                "实时编码目标响度；未设置时实时编码使用 -24 LUFS",
            ),
            audio_special(
                "-rap_interval",
                "时长，如 1s/2s",
                "随机访问点间隔，默认 -0.000001 秒",
            ),
            audio_special(
                "-stream_id",
                "-1/0~65535",
                "同一自适应集内的流唯一 ID，默认 -1",
            ),
        ])
        .with_support_note("输入：flt；采样率：44.1/48 kHz；声道：mono/stereo。"),
    );
    list.push(
        aenc(
            "aac.fdk.he",
            "FDK AAC HE",
            "libfdk_aac",
            "HE-AAC，适合低码率 mono/stereo。",
        )
        .with_extra_default(vec![AudioParam::with_default(
            "-profile:a",
            "aac_he",
            "固定为 HE-AAC",
            "aac_he",
        )])
        .with_quality(vec![
            audio_param("-vbr", "质量模式：0=关闭；1~5，越高越清晰、体积越大"),
            audio_param("-b:a", "目标码率：低码率常用 24k~96k"),
        ])
        .with_special(fdk_specials())
        .with_support_note("输入：s16；采样率：8~96 kHz；推荐 mono/stereo。")
        .with_legacy_aliases(&["libfdk_aac -profile:a aac_he"]),
    );
    list.push(
        aenc(
            "aac.fdk.hev2",
            "FDK AAC HE v2",
            "libfdk_aac",
            "HE-AAC v2，适合极低码率立体声。",
        )
        .with_extra_default(vec![AudioParam::with_default(
            "-profile:a",
            "aac_he_v2",
            "固定为 HE-AAC v2",
            "aac_he_v2",
        )])
        .with_quality(vec![
            audio_param("-vbr", "质量模式：0=关闭；1~5，越高越清晰、体积越大"),
            audio_param("-b:a", "目标码率：常用 16k~64k"),
        ])
        .with_special(fdk_specials())
        .with_support_note("输入：s16；采样率：8~96 kHz；推荐 stereo。")
        .with_legacy_aliases(&["libfdk_aac -profile:a aac_he_v2"]),
    );
    list.push(
        aenc(
            "aac.audiotoolbox",
            "AudioToolbox AAC",
            "aac_at",
            "Apple AudioToolbox AAC 编码器。",
        )
        .with_quality(vec![
            audio_param(
                "-q:a",
                "可变质量：配合 -aac_at_mode auto/vbr；0=最高，14=最低",
            ),
            audio_param("-b:a", "目标码率：如 128k/192k/256k"),
        ])
        .with_special(audio_toolbox_specials())
        .with_support_note("输入：s16/u8；声道布局包括 mono、stereo、5.1(side) 和 7.1(wide)。"),
    );
    list.push(
        aenc(
            "aac.mediafoundation",
            "Media Foundation AAC",
            "aac_mf",
            "Windows Media Foundation AAC 编码器。",
        )
        .with_quality(vec![audio_param("-b:a", "目标码率：如 128k/192k/256k")])
        .with_support_note("输入：s16；实际编码能力由系统 Media Foundation 组件决定。"),
    );

    // ---- MP3 ----
    list.push(
        aenc(
            "mp3.lame",
            "LAME MP3",
            "libmp3lame",
            "MP3 已无法满足音质佬的有损高音质，建议考虑 AAC。",
        )
        .with_quality(vec![
            audio_param("-q:a", "可变质量：0=最高，9=最低；常用 0~4"),
            audio_param("-b:a", "目标码率：如 128k/192k/320k"),
        ])
        .with_special(vec![
            audio_special("-abr", "0/1", "平均码率：设为 1 后配合 -b:a"),
            audio_special("-joint_stereo", "0/1", "联合立体声，适合中低码率"),
            audio_special("-reservoir", "0/1", "启用比特储备，允许帧间分配码率"),
        ])
        .with_support_note("输入：s16p/fltp/s32p；采样率：8~48 kHz；mono/stereo。"),
    );
    list.push(
        aenc(
            "mp3.mediafoundation",
            "Media Foundation MP3",
            "mp3_mf",
            "Windows Media Foundation MP3 编码器。",
        )
        .with_quality(vec![audio_param("-b:a", "目标码率：如 128k/192k/320k")])
        .with_support_note("输入：s16；实际编码能力由系统 Media Foundation 组件决定。"),
    );

    // ---- Opus / FLAC / ALAC ----
    list.push(
        aenc(
            "opus.libopus",
            "Opus",
            "libopus",
            "现代网络音频编码，在有损小体积音频中质量最高，需要注意目标设备和应用是否支持，如果要编码超过立体声的声道需要显式声明。",
        )
        .with_quality(vec![audio_param(
            "-b:a",
            "目标码率：语音 24k~64k；音乐 96k~256k；最高约 512k",
        )])
        .with_special(vec![
            audio_special(
                "-vbr",
                "off/on/constrained",
                "码率模式：off=固定，on=可变（默认），constrained=受限可变",
            ),
            audio_special(
                "-application",
                "voip/audio/lowdelay",
                "用途：voip=语音，audio=音乐，lowdelay=低延迟",
            ),
            audio_special(
                "-frame_duration",
                "2.5~120 ms",
                "帧长，默认 20 ms；越短延迟越低、效率越差",
            ),
            audio_special("-packet_loss", "0~100 (%)", "预期丢包率，用于鲁棒性优化"),
            audio_special("-fec", "0/1", "带内前向纠错；丢包率大于 0 时才有意义"),
            audio_special("-dtx", "0/1", "静音时减少发送"),
        ])
        .with_support_note("输入：s16/flt；采样率：8/12/16/24/48 kHz。"),
    );
    list.push(
        aenc("flac.native", "FLAC", "flac", "无损压缩，适合音乐归档。")
            .with_quality(vec![audio_param(
                "-compression_level",
                "压缩强度：0=最快、体积较大；12=最慢、体积较小",
            )])
            .with_special(vec![
                audio_special(
                    "-lpc_type",
                    "none/fixed/levinson/cholesky",
                    "LPC：none=不用，fixed=固定预测，levinson/cholesky=更充分搜索",
                ),
                audio_special("-min_partition_order", "-1/0~8", "最小分区阶数，-1=自动"),
                audio_special("-max_partition_order", "-1/0~8", "最大分区阶数，-1=自动"),
                audio_special(
                    "-ch_mode",
                    "auto/indep/left_side/right_side/mid_side",
                    "立体声去相关：auto=自动，indep=独立，mid_side=中侧",
                ),
            ])
            .with_support_note("输入：s16/s32。"),
    );
    list.push(
        aenc(
            "alac.native",
            "ALAC",
            "alac",
            "Apple 无损音频，适合苹果设备。",
        )
        .with_special(vec![
            audio_special(
                "-min_prediction_order",
                "1~30",
                "最小预测阶数；越高搜索越充分",
            ),
            audio_special(
                "-max_prediction_order",
                "1~30",
                "最大预测阶数；越高搜索越充分",
            ),
        ])
        .with_support_note(
            "输入：s16p/s32p；声道布局包括 mono、stereo、5.1、6.1(back) 和 7.1(wide)。",
        ),
    );
    list.push(
        aenc(
            "alac.audiotoolbox",
            "AudioToolbox ALAC",
            "alac_at",
            "Apple AudioToolbox ALAC 无损编码器。",
        )
        .with_special(audio_toolbox_specials())
        .with_support_note("输入：s16/u8。"),
    );

    // ---- PCM/WAV ----
    list.push(
        aenc(
            "pcm.s16le",
            "WAV 16bit",
            "pcm_s16le",
            "未压缩 16-bit PCM WAV；码率由采样率、位深和声道数决定。",
        )
        .with_support_note("输入：s16。"),
    );
    list.push(
        aenc(
            "pcm.s24le",
            "WAV 24bit",
            "pcm_s24le",
            "未压缩 24-bit PCM，常用于制作中间文件。",
        )
        .with_support_note("输入：s32；输出：24-bit PCM。"),
    );
    list.push(
        aenc(
            "pcm.s32le",
            "WAV 32bit",
            "pcm_s32le",
            "未压缩 32-bit PCM，适合高精度中间文件。",
        )
        .with_support_note("输入：s32。"),
    );
    list.push(
        aenc(
            "pcm.s64le",
            "WAV 64bit",
            "pcm_s64le",
            "未压缩 64-bit PCM，体积很大，仅适合特殊流程。",
        )
        .with_support_note("输入：s64。"),
    );
    list.push(
        aenc(
            "pcm.f32le",
            "WAV 32bit Float",
            "pcm_f32le",
            "未压缩 32 位浮点 PCM WAV，常用于音频处理中间文件。",
        )
        .with_support_note("输入：flt。"),
    );
    list.push(
        aenc(
            "pcm.f64le",
            "WAV 64bit Float",
            "pcm_f64le",
            "未压缩 64 位浮点 PCM WAV。",
        )
        .with_support_note("输入：dbl。"),
    );
    list.push(
        aenc(
            "pcm.alaw.audiotoolbox",
            "AudioToolbox PCM A-law",
            "pcm_alaw_at",
            "AudioToolbox G.711 A-law，固定 8-bit 对数量化 PCM。",
        )
        .with_special(audio_toolbox_specials())
        .with_support_note("输入：s16/u8。"),
    );
    list.push(
        aenc(
            "pcm.mulaw.audiotoolbox",
            "AudioToolbox PCM mu-law",
            "pcm_mulaw_at",
            "AudioToolbox G.711 mu-law，固定 8-bit 对数量化 PCM。",
        )
        .with_special(audio_toolbox_specials())
        .with_support_note("输入：s16/u8。"),
    );

    // ---- AC-3 / E-AC-3 / DTS / TrueHD ----
    let dolby_specials = || {
        vec![
            audio_special("-dialnorm", "-31~-1 dB", "对白归一化；常用 -31，不主动衰减"),
            audio_special(
                "-dmix_mode",
                "notindicated/ltrt/loro/dplii",
                "立体声下混：ltrt=Lt/Rt，loro=Lo/Ro，dplii=Pro Logic II",
            ),
            audio_special("-dsur_mode", "notindicated/on/off", "Dolby Surround 标记"),
            audio_special("-stereo_rematrixing", "0/1", "立体声重矩阵，通常保持开启"),
        ]
    };
    let dolby_support = "输入：fltp；采样率：32/44.1/48 kHz；声道：mono 至 5.1。";
    list.push(
        aenc(
            "ac3.native",
            "ATSC A/52A (AC3)",
            "ac3",
            "AC-3，适合 DVD、电视和家庭影院兼容。",
        )
        .with_quality(vec![audio_param("-b:a", "固定码率：192k~640k，最高 640k")])
        .with_special(dolby_specials())
        .with_support_note(dolby_support),
    );
    list.push(
        aenc(
            "ac3.mediafoundation",
            "Media Foundation AC-3",
            "ac3_mf",
            "Windows Media Foundation AC-3 编码器。",
        )
        .with_quality(vec![audio_param("-b:a", "目标码率：如 192k/384k/640k")])
        .with_support_note("输入和能力由系统 Media Foundation 组件决定。"),
    );
    list.push(
        aenc(
            "eac3.native",
            "ATSC A/52B (EAC3)",
            "eac3",
            "E-AC-3，AC-3 的扩展格式，适合流媒体和高码率。",
        )
        .with_quality(vec![audio_param(
            "-b:a",
            "固定码率：常用 384k~1536k；更高值取决于封装和播放器",
        )])
        .with_special(dolby_specials())
        .with_support_note(dolby_support),
    );
    list.push(
        aenc(
            "dts.dca",
            "DTS Coherent Acoustics",
            "dca",
            "DTS 编码器；实验性实现，必要时加 -strict -2。",
        )
        .with_quality(vec![audio_param("-b:a", "固定码率：常用 768k~1536k")])
        .with_special(vec![
            audio_special("-dca_adpcm", "0/1", "ADPCM 模式，仅特殊兼容场景使用"),
            audio_special("-strict", "-2", "允许实验性编码器"),
        ])
        .with_support_note(
            "输入：s32；采样率：8~48 kHz；声道：mono、stereo、quad(side)、5.0(side)、5.1(side)。",
        ),
    );
    list.push(
        aenc(
            "truehd.native",
            "TrueHD",
            "truehd",
            "Dolby TrueHD 无损编码器；实验性实现，必要时加 -strict -2。",
        )
        .with_special(vec![
            audio_special(
                "-max_interval",
                "8~128",
                "新 header 最大间隔帧数；越大 header 越少",
            ),
            audio_special(
                "-lpc_type",
                "levinson/cholesky",
                "LPC 算法；cholesky 搜索更充分",
            ),
            audio_special(
                "-prediction_order",
                "estimation/search",
                "预测阶数选择方法，默认 estimation",
            ),
            audio_special("-strict", "-2", "允许实验性编码器"),
        ])
        .with_support_note("输入：s16p/s32p；采样率：44.1~192 kHz；声道：mono 至 5.1。"),
    );
    list.push(
        aenc(
            "mlp.native",
            "Meridian Lossless Packing (MLP)",
            "mlp",
            "MLP 无损编码，常用于 DVD-Audio；实验性实现。",
        )
        .with_extra_default(vec![AudioParam::with_default(
            "-strict:a",
            "-2",
            "允许实验性音频编码器",
            "-2",
        )])
        .with_special(vec![
            audio_special("-max_interval", "8~128", "新帧头的最大间隔，默认 16 帧"),
            audio_special("-lpc_type", "levinson/cholesky", "LPC 算法，默认 levinson"),
            audio_special(
                "-prediction_order",
                "estimation/search",
                "预测阶数选择方法，默认 estimation",
            ),
        ])
        .with_support_note(
            "输入：s16p/s32p；采样率：44.1/48/88.2/96/176.4/192 kHz；最多 5.1 声道。",
        ),
    );
    list.push(
        aenc(
            "speex.libspeex",
            "Speex",
            "libspeex",
            "面向语音的有损编码。",
        )
        .with_quality(vec![
            AudioParam::with_help("-cbr_quality", "0~10", "CBR 质量，默认 8"),
            AudioParam::with_help("-q:a", "0~10", "VBR 质量"),
            audio_param("-b:a", "目标码率，与 -abr 1 配合可启用平均码率模式"),
        ])
        .with_special(vec![
            audio_special("-abr", "0/1", "平均码率模式，默认关闭"),
            audio_special("-vad", "0/1", "语音活动检测"),
            audio_special("-dtx", "0/1", "静音时减少发送"),
            audio_special("-frames_per_packet", "1~8", "每个数据包的帧数，默认 1"),
        ])
        .with_support_note("输入：s16；采样率：8/16/32 kHz；mono/stereo。"),
    );

    // ---- 其它 ----
    list.push(
        aenc(
            "ilbc.audiotoolbox",
            "AudioToolbox iLBC",
            "ilbc_at",
            "AudioToolbox iLBC，低码率语音编码。",
        )
        .with_special(audio_toolbox_specials())
        .with_support_note("输入：s16/u8。"),
    );
    list.push(
        aenc("tta.native", "True Audio", "tta", "TTA 无损音频编码器。")
            .with_support_note("输入：u8/s16/s32。"),
    );
    list.push(
        aenc(
            "vorbis.libvorbis",
            "Vorbis (ogg)",
            "libvorbis",
            "OGG 音频，在一些轻框架游戏上和特殊场景用到，但是个人没事别用。",
        )
        .with_quality(vec![
            audio_param("-q:a", "可变质量：-1~10；越高越清晰、体积越大"),
            audio_param("-b:a", "目标码率：未设置 -q:a 时用于码率控制"),
        ])
        .with_special(vec![audio_special(
            "-iblock",
            "-15~0",
            "瞬态块偏置；越低越强调瞬态保护",
        )])
        .with_support_note("输入：fltp。"),
    );
    list.push(
        aenc(
            "ra.real144",
            "RealAudio 1.0 (14.4K)",
            "real_144",
            "仅用于旧 RealAudio 兼容；固定 14.4k。",
        )
        .with_support_note("输入：s16；采样率：8 kHz；单声道。"),
    );
    list.push(
        aenc(
            "wavpack.native",
            "WavPack",
            "wavpack",
            "WavPack 无损/混合编码；默认无损，混合模式请使用自定义参数。",
        )
        .with_special(vec![
            audio_special("-joint_stereo", "0/1/auto", "联合立体声：auto=自动"),
            audio_special("-optimize_mono", "0/1", "仅对单声道有效"),
        ])
        .with_support_note("输入：u8p/s16p/s32p/fltp。"),
    );
    list.push(
        aenc("mp2.twolame", "LAME MP2", "libtwolame", "MP2，旧广播等。")
            .with_quality(vec![audio_param("-b:a", "固定码率：常用 128k~384k")])
            .with_special(vec![
                audio_special(
                    "-mode",
                    "auto/stereo/joint_stereo/dual_channel/mono",
                    "声道模式：auto=自动，joint_stereo=联合立体声，dual_channel=双单声道",
                ),
                audio_special(
                    "-psymodel",
                    "-1/0~4",
                    "心理声学模型；-1=自动，数值越高越复杂",
                ),
                audio_special("-error_protection", "0/1", "CRC 错误保护，略增体积"),
                audio_special("-energy_levels", "0/1", "写入能量级别信息"),
            ])
            .with_support_note("输入：flt/fltp/s16/s16p；采样率：16~48 kHz；mono/stereo。"),
    );
    list.push(
        aenc(
            "amr.nb.opencore",
            "AMR-NB",
            "libopencore_amrnb",
            "AMR-NB 窄带语音编码器。",
        )
        .with_quality(vec![audio_param(
            "-b:a",
            "离散码率：4.75k/5.15k/5.9k/6.7k/7.4k/7.95k/10.2k/12.2k",
        )])
        .with_special(vec![audio_special(
            "-dtx",
            "0/1",
            "静音时发送舒适噪声以降低码率",
        )])
        .with_support_note("输入：s16；通常为 8 kHz mono。"),
    );
    list.push(
        aenc(
            "amr.wb.vo",
            "AMR-WB",
            "libvo_amrwbenc",
            "AMR-WB 宽带语音编码器。",
        )
        .with_quality(vec![audio_param(
            "-b:a",
            "离散码率：6.6k/8.85k/12.65k/14.25k/15.85k/18.25k/19.85k/23.05k/23.85k",
        )])
        .with_special(vec![audio_special(
            "-dtx",
            "0/1",
            "静音时发送舒适噪声以降低码率",
        )])
        .with_support_note("输入：s16；通常为 16 kHz mono。"),
    );

    list
}

/// 全量音频编码器数据库（39 项，构建一次后静态复用）。
static AUDIO_ENCODERS: LazyLock<Vec<AudioEncoderData>> = LazyLock::new(build_audio_encoders);

/// 全部音频编码器（39 项，顺序与 3FUI 数据库一致）。
pub fn audio_encoders() -> &'static [AudioEncoderData] {
    &AUDIO_ENCODERS
}

/// 按私有 ID 查找音频编码器（不区分 ASCII 大小写，复刻 VB ID 索引）。
pub fn find_audio_encoder(private_id: &str) -> Option<&'static AudioEncoderData> {
    AUDIO_ENCODERS
        .iter()
        .find(|encoder| encoder.private_id.eq_ignore_ascii_case(private_id))
}

/// 按显示名称查找音频编码器（不区分 ASCII 大小写）。
pub fn find_audio_encoder_by_display_name(display_name: &str) -> Option<&'static AudioEncoderData> {
    AUDIO_ENCODERS
        .iter()
        .find(|encoder| encoder.display_name.eq_ignore_ascii_case(display_name))
}

/// 解析任意音频编码器文本为私有 ID（复刻 VB `解析为私有ID`）。
///
/// 顺序：私有 ID → 显示名称 → 旧版命令文本/命令行编码器名；未命中返回 `None`。
pub fn resolve_audio_private_id(value: &str) -> Option<&'static str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(encoder) = find_audio_encoder(trimmed) {
        return Some(encoder.private_id.as_str());
    }
    if let Some(encoder) = find_audio_encoder_by_display_name(trimmed) {
        return Some(encoder.private_id.as_str());
    }
    AUDIO_ENCODERS
        .iter()
        .find(|encoder| {
            encoder
                .legacy_aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(trimmed))
        })
        .map(|encoder| encoder.private_id.as_str())
}

/// 音频质量参数名候选集合（VB `获取质量参数名列表`：全库并集、保序去重）。
///
/// 3FUI 不按当前编码器过滤（Rust 后续可在 UI 层按编码器筛选，保留此原始集合）。
pub fn audio_quality_arg_candidates() -> Vec<String> {
    let mut result: Vec<String> = vec![String::new()];
    for encoder in AUDIO_ENCODERS.iter() {
        let quality_args = encoder
            .quality_params
            .iter()
            .map(|param| param.arg.as_str());
        // 只有这 4 个「特殊参数」也是质量下拉框候选（VB `是质量参数下拉框参数`）。
        let quality_special_args = encoder
            .special_params
            .iter()
            .filter(|param| {
                matches!(
                    param.arg.as_str(),
                    "-aac_at_mode" | "-aac_at_quality" | "-aac_nmr_speed" | "-aac_rc" | "-abr"
                )
            })
            .map(|param| param.arg.as_str());
        for arg in quality_args.chain(quality_special_args) {
            let arg = arg.trim();
            if arg.is_empty()
                || result
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(arg))
            {
                continue;
            }
            result.push(arg.to_owned());
        }
    }
    result
}

/// 音频编码器命令行片段（VB `获取命令行片段`）：`-c:a <名> [默认附加参数...]`。
///
/// 禁用项返回 `-an`；未知私有 ID 返回空串（调用方应报错）。
pub fn audio_command_fragment(private_id: &str) -> String {
    let Some(encoder) = find_audio_encoder(private_id) else {
        return String::new();
    };
    if encoder.command_name.is_empty() {
        return String::new();
    }
    if encoder.is_disabled {
        return "-an".to_owned();
    }
    let mut parts = vec![format!("-c:a {}", encoder.command_name)];
    parts.extend(encoder.default_extra_args());
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 对照 VB `初始化编码器()` 的 39 项 `(私有 ID, 显示名称, 命令行编码器名)` 顺序。
    const EXPECTED_AUDIO: &[(&str, &str, &str)] = &[
        ("audio.copy", "复制流", "copy"),
        ("audio.disable", "禁用", "-an"),
        ("aac.native", "AAC", "aac"),
        ("aac.nmr", "NMR AAC", "aac"),
        ("aac.fdk", "FDK AAC", "libfdk_aac"),
        ("aac.fdk.xhe", "FDK xHE-AAC", "libfdk_xhe_aac"),
        ("aac.fdk.he", "FDK AAC HE", "libfdk_aac"),
        ("aac.fdk.hev2", "FDK AAC HE v2", "libfdk_aac"),
        ("aac.audiotoolbox", "AudioToolbox AAC", "aac_at"),
        ("aac.mediafoundation", "Media Foundation AAC", "aac_mf"),
        ("mp3.lame", "LAME MP3", "libmp3lame"),
        ("mp3.mediafoundation", "Media Foundation MP3", "mp3_mf"),
        ("opus.libopus", "Opus", "libopus"),
        ("flac.native", "FLAC", "flac"),
        ("alac.native", "ALAC", "alac"),
        ("alac.audiotoolbox", "AudioToolbox ALAC", "alac_at"),
        ("pcm.s16le", "WAV 16bit", "pcm_s16le"),
        ("pcm.s24le", "WAV 24bit", "pcm_s24le"),
        ("pcm.s32le", "WAV 32bit", "pcm_s32le"),
        ("pcm.s64le", "WAV 64bit", "pcm_s64le"),
        ("pcm.f32le", "WAV 32bit Float", "pcm_f32le"),
        ("pcm.f64le", "WAV 64bit Float", "pcm_f64le"),
        (
            "pcm.alaw.audiotoolbox",
            "AudioToolbox PCM A-law",
            "pcm_alaw_at",
        ),
        (
            "pcm.mulaw.audiotoolbox",
            "AudioToolbox PCM mu-law",
            "pcm_mulaw_at",
        ),
        ("ac3.native", "ATSC A/52A (AC3)", "ac3"),
        ("ac3.mediafoundation", "Media Foundation AC-3", "ac3_mf"),
        ("eac3.native", "ATSC A/52B (EAC3)", "eac3"),
        ("dts.dca", "DTS Coherent Acoustics", "dca"),
        ("truehd.native", "TrueHD", "truehd"),
        ("mlp.native", "Meridian Lossless Packing (MLP)", "mlp"),
        ("speex.libspeex", "Speex", "libspeex"),
        ("ilbc.audiotoolbox", "AudioToolbox iLBC", "ilbc_at"),
        ("tta.native", "True Audio", "tta"),
        ("vorbis.libvorbis", "Vorbis (ogg)", "libvorbis"),
        ("ra.real144", "RealAudio 1.0 (14.4K)", "real_144"),
        ("wavpack.native", "WavPack", "wavpack"),
        ("mp2.twolame", "LAME MP2", "libtwolame"),
        ("amr.nb.opencore", "AMR-NB", "libopencore_amrnb"),
        ("amr.wb.vo", "AMR-WB", "libvo_amrwbenc"),
    ];

    #[test]
    fn audio_db_private_ids_and_quality_args() {
        let encoders = audio_encoders();
        assert_eq!(encoders.len(), 39, "音频编码器应为 39 项");
        for (index, (private_id, display_name, command_name)) in EXPECTED_AUDIO.iter().enumerate() {
            let encoder = &encoders[index];
            assert_eq!(encoder.private_id, *private_id, "第 {index} 项私有 ID 不符");
            assert_eq!(
                encoder.display_name, *display_name,
                "{private_id} 显示名称不符"
            );
            assert_eq!(
                encoder.command_name, *command_name,
                "{private_id} 命令行名不符"
            );
            assert!(!encoder.description.is_empty(), "{private_id} 应有描述");
            // 私有 ID 可用作稳定键查询（大小写不敏感）。
            assert_eq!(
                find_audio_encoder(private_id).map(|e| e.private_id.as_str()),
                Some(*private_id)
            );
        }
        assert_eq!(
            find_audio_encoder("AAC.FDK").unwrap().command_name,
            "libfdk_aac"
        );
        assert_eq!(
            find_audio_encoder_by_display_name("FDK AAC")
                .unwrap()
                .private_id,
            "aac.fdk"
        );
        // 私有 ID 不是命令行名：命令行名查询不走 find_audio_encoder。
        assert!(find_audio_encoder("libfdk_aac").is_none());

        // 复制流 / 禁用哨兵。
        let copy = find_audio_encoder("audio.copy").unwrap();
        assert!(copy.is_copy && !copy.is_disabled);
        assert_eq!(copy.command_name, "copy");
        let disabled = find_audio_encoder("audio.disable").unwrap();
        assert!(disabled.is_disabled && !disabled.is_copy);
        assert_eq!(disabled.command_name, "-an");

        // 质量参数名候选集合（VB 获取质量参数名列表：全库并集、保序去重）。
        assert_eq!(
            audio_quality_arg_candidates(),
            vec![
                "",
                "-q:a",
                "-b:a",
                "-aac_nmr_speed",
                "-aac_rc",
                "-vbr",
                "-aac_at_mode",
                "-aac_at_quality",
                "-abr",
                "-compression_level",
                "-cbr_quality",
            ]
        );
    }

    /// 3FUI 6.6.x：AAC 参数与新增音频编码器数据同步（纯 FFmpeg 数据）。
    #[test]
    fn r5_666_audio_encoder_data_sync() {
        let native = find_audio_encoder("aac.native").unwrap();
        assert_eq!(native.special_params.len(), 9);
        let rc = native
            .special_params
            .iter()
            .find(|param| param.arg == "-aac_rc")
            .expect("AAC 应有 -aac_rc");
        assert_eq!(rc.range_help, "cbr/abr");
        assert!(rc.help.contains("仅用于 NMR"));
        let is = native
            .special_params
            .iter()
            .find(|param| param.arg == "-aac_is")
            .expect("AAC 应有 -aac_is");
        assert_eq!(is.range_help, "0/1");
        assert_eq!(is.help, "强度立体声，默认 1");
        // 质量参数候选包含新增的 -aac_rc（VB 是质量参数下拉框参数）。
        assert!(audio_quality_arg_candidates().contains(&"-aac_rc".to_owned()));

        // 新增 PCM Float / MLP / Speex。
        let f32le = find_audio_encoder("pcm.f32le").unwrap();
        assert_eq!(f32le.display_name, "WAV 32bit Float");
        assert_eq!(f32le.command_name, "pcm_f32le");
        assert_eq!(f32le.support_note, "输入：flt。");
        let f64le = find_audio_encoder("pcm.f64le").unwrap();
        assert_eq!(f64le.command_name, "pcm_f64le");
        assert_eq!(f64le.support_note, "输入：dbl。");

        let mlp = find_audio_encoder("mlp.native").unwrap();
        assert_eq!(mlp.display_name, "Meridian Lossless Packing (MLP)");
        assert_eq!(mlp.command_name, "mlp");
        assert_eq!(mlp.default_extra_args(), vec!["-strict:a -2"]);
        assert_eq!(mlp.special_params.len(), 3);

        let speex = find_audio_encoder("speex.libspeex").unwrap();
        assert_eq!(speex.display_name, "Speex");
        assert_eq!(speex.command_name, "libspeex");
        assert_eq!(
            speex
                .quality_params
                .iter()
                .map(|param| param.arg.as_str())
                .collect::<Vec<_>>(),
            vec!["-cbr_quality", "-q:a", "-b:a"]
        );
        assert_eq!(speex.special_params.len(), 4);
        assert!(audio_command_fragment("mlp.native").starts_with("-c:a mlp -strict:a -2"));

        // RealAudio 补齐支持说明（3FUI 6.6.x）。
        let real = find_audio_encoder("ra.real144").unwrap();
        assert_eq!(real.support_note, "输入：s16；采样率：8 kHz；单声道。");
    }

    #[test]
    fn audio_aliases_resolution_and_command_fragments() {
        // 私有 ID → 私有用；显示名/旧版命令文本同样解析回私有 ID（VB 解析为私有ID）。
        assert_eq!(resolve_audio_private_id("aac.fdk"), Some("aac.fdk"));
        assert_eq!(resolve_audio_private_id(" FDK AAC "), Some("aac.fdk"));
        assert_eq!(resolve_audio_private_id("libfdk_aac"), Some("aac.fdk"));
        assert_eq!(resolve_audio_private_id("nmraac"), Some("aac.nmr"));
        assert_eq!(
            resolve_audio_private_id("aac -aac_coder nmr"),
            Some("aac.nmr")
        );
        assert_eq!(resolve_audio_private_id("aac"), Some("aac.native"));
        assert_eq!(resolve_audio_private_id("copy"), Some("audio.copy"));
        assert_eq!(resolve_audio_private_id("-an"), Some("audio.disable"));
        assert_eq!(resolve_audio_private_id(""), None);
        assert_eq!(resolve_audio_private_id("不存在的编码器"), None);

        let he = find_audio_encoder("aac.fdk.he").unwrap();
        assert!(
            he.legacy_aliases
                .iter()
                .any(|alias| alias == "libfdk_aac -profile:a aac_he")
        );

        // 命令行片段：复制流 `-c:a copy`、禁用 `-an`、默认附加参数会真正输出。
        assert_eq!(
            audio_command_fragment("aac.fdk.he"),
            "-c:a libfdk_aac -profile:a aac_he"
        );
        assert_eq!(
            audio_command_fragment("aac.fdk.hev2"),
            "-c:a libfdk_aac -profile:a aac_he_v2"
        );
        assert_eq!(audio_command_fragment("aac.nmr"), "-c:a aac -aac_coder nmr");
        assert_eq!(audio_command_fragment("aac.native"), "-c:a aac");
        assert_eq!(audio_command_fragment("audio.copy"), "-c:a copy");
        assert_eq!(audio_command_fragment("audio.disable"), "-an");
        assert_eq!(audio_command_fragment("不存在的 ID"), "");
    }

    #[test]
    fn audio_defaults_help_text_and_support_notes() {
        // 默认附加参数的结构：参数名 + 值范围说明 + 说明 + 默认值。
        let nmr = find_audio_encoder("aac.nmr").unwrap();
        assert_eq!(nmr.extra_default_params.len(), 1);
        assert_eq!(nmr.default_extra_args(), vec!["-aac_coder nmr"]);
        let profile = &find_audio_encoder("aac.fdk.he")
            .unwrap()
            .extra_default_params[0];
        assert_eq!(profile.arg, "-profile:a");
        assert_eq!(profile.default, "aac_he");
        assert_eq!(profile.command_text(), "-profile:a aac_he");

        // 质量参数：仅候选/文档，不自动写命令。
        let lame = find_audio_encoder("mp3.lame").unwrap();
        assert_eq!(lame.quality_params[0].arg, "-q:a");
        assert_eq!(lame.quality_params[0].command_text(), "-q:a");

        // tooltip 文本复刻 VB `转说明文本` 的「0/1 补全」规则。
        let native = find_audio_encoder("aac.native").unwrap();
        let pce = native
            .special_params
            .iter()
            .find(|param| param.arg == "-aac_pce")
            .unwrap();
        assert_eq!(pce.range_help, "0/1");
        assert_eq!(
            pce.help_text(),
            "-aac_pce 0/1；0=关闭，1=开启（写入 PCE 声道配置）"
        );
        let coder = native
            .special_params
            .iter()
            .find(|param| param.arg == "-aac_coder")
            .unwrap();
        assert_eq!(
            coder.help_text(),
            "-aac_coder nmr/twoloop/fast（编码算法：nmr=默认，twoloop=旧版质量优先，fast=旧版速度优先）"
        );
        // 范围说明不含 0/1 时不补全。
        let iblock = find_audio_encoder("vorbis.libvorbis")
            .unwrap()
            .special_params
            .iter()
            .find(|param| param.arg == "-iblock")
            .unwrap();
        assert_eq!(
            iblock.help_text(),
            "-iblock -15~0（瞬态块偏置；越低越强调瞬态保护）"
        );

        // 支持说明：除复制流/禁用/RealAudio 外都有。
        for encoder in audio_encoders() {
            if ["audio.copy", "audio.disable"].contains(&encoder.private_id.as_str()) {
                assert_eq!(encoder.support_note, "");
            } else {
                assert!(
                    !encoder.support_note.is_empty(),
                    "{} 缺支持说明",
                    encoder.private_id
                );
            }
        }
    }

    /// 由 VB `音频编码器数据库_v6.vb` 逐条解析出的数据形状：
    /// `(私有 ID, 质量参数数, 特殊参数数, 默认附加参数数)`。
    const EXPECTED_AUDIO_SHAPE: &[(&str, usize, usize, usize)] = &[
        ("audio.copy", 0, 0, 0),
        ("audio.disable", 0, 0, 0),
        ("aac.native", 2, 9, 0),
        ("aac.nmr", 2, 8, 1),
        ("aac.fdk", 2, 4, 0),
        ("aac.fdk.xhe", 2, 3, 0),
        ("aac.fdk.he", 2, 3, 1),
        ("aac.fdk.hev2", 2, 3, 1),
        ("aac.audiotoolbox", 2, 2, 0),
        ("aac.mediafoundation", 1, 0, 0),
        ("mp3.lame", 2, 3, 0),
        ("mp3.mediafoundation", 1, 0, 0),
        ("opus.libopus", 1, 6, 0),
        ("flac.native", 1, 4, 0),
        ("alac.native", 0, 2, 0),
        ("alac.audiotoolbox", 0, 2, 0),
        ("pcm.s16le", 0, 0, 0),
        ("pcm.s24le", 0, 0, 0),
        ("pcm.s32le", 0, 0, 0),
        ("pcm.s64le", 0, 0, 0),
        ("pcm.f32le", 0, 0, 0),
        ("pcm.f64le", 0, 0, 0),
        ("pcm.alaw.audiotoolbox", 0, 2, 0),
        ("pcm.mulaw.audiotoolbox", 0, 2, 0),
        ("ac3.native", 1, 4, 0),
        ("ac3.mediafoundation", 1, 0, 0),
        ("eac3.native", 1, 4, 0),
        ("dts.dca", 1, 2, 0),
        ("truehd.native", 0, 4, 0),
        ("mlp.native", 0, 3, 1),
        ("speex.libspeex", 3, 4, 0),
        ("ilbc.audiotoolbox", 0, 2, 0),
        ("tta.native", 0, 0, 0),
        ("vorbis.libvorbis", 2, 1, 0),
        ("ra.real144", 0, 0, 0),
        ("wavpack.native", 0, 2, 0),
        ("mp2.twolame", 1, 4, 0),
        ("amr.nb.opencore", 1, 1, 0),
        ("amr.wb.vo", 1, 1, 0),
    ];

    #[test]
    fn audio_db_shape_matches_vb_source() {
        assert_eq!(EXPECTED_AUDIO_SHAPE.len(), audio_encoders().len());
        for (index, (private_id, quality, special, extra)) in
            EXPECTED_AUDIO_SHAPE.iter().enumerate()
        {
            let encoder = &audio_encoders()[index];
            assert_eq!(encoder.private_id, *private_id, "第 {index} 项私有 ID");
            assert_eq!(
                encoder.quality_params.len(),
                *quality,
                "{private_id} 质量参数数量"
            );
            assert_eq!(
                encoder.special_params.len(),
                *special,
                "{private_id} 特殊参数数量"
            );
            assert_eq!(
                encoder.extra_default_params.len(),
                *extra,
                "{private_id} 默认附加参数数量"
            );
        }
    }

    #[test]
    fn audio_legacy_aliases_cover_3fui_migration_texts() {
        let expected: &[(&str, &[&str])] = &[
            (
                "aac.nmr",
                &["nmraac", "aac -aac_coder nmr", "aac -aac_coder:a nmr"],
            ),
            ("aac.fdk.he", &["libfdk_aac -profile:a aac_he"]),
            ("aac.fdk.hev2", &["libfdk_aac -profile:a aac_he_v2"]),
        ];
        for (private_id, aliases) in expected {
            let encoder = find_audio_encoder(private_id).unwrap();
            for alias in *aliases {
                assert!(
                    encoder
                        .legacy_aliases
                        .iter()
                        .any(|existing| existing.eq_ignore_ascii_case(alias)),
                    "{private_id} 缺少旧版别名 {alias}"
                );
            }
            // 命令行编码器名也作为解析别名（VB 旧版命令索引的回退）。
            assert!(
                encoder
                    .legacy_aliases
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&encoder.command_name))
            );
        }
    }

    /// 与 VB 数据库机械解析生成的 fixture 全量对照（逐字段）。
    ///
    /// fixture：`crates/core/tests/fixtures/encoder_db_vb.json`（由
    /// `音频编码器数据库_v6.vb` 解析生成，MIT）；覆盖私有 ID/显示名/命令行名/描述/
    /// 质量参数/特殊参数/默认附加参数/支持说明/旧版别名。
    #[test]
    fn audio_db_matches_vb_fixture() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/encoder_db_vb.json"))
                .expect("encoder_db_vb.json 应为合法 JSON");
        let expected = fixture["audio"].as_array().expect("fixture.audio 应为数组");
        assert_eq!(expected.len(), 39);

        let mut errors: Vec<String> = Vec::new();
        macro_rules! check_eq {
            ($left:expr_2021, $right:expr_2021, $($arg:tt)+) => {
                if $left != $right {
                    errors.push(format!("{}：left={:?} right={:?}", format_args!($($arg)+), $left, $right));
                }
            };
        }

        for (index, item) in expected.iter().enumerate() {
            let encoder = &audio_encoders()[index];
            let private_id = item["private_id"].as_str().unwrap();
            check_eq!(
                encoder.private_id.as_str(),
                private_id,
                "第 {index} 项私有 ID"
            );
            check_eq!(
                encoder.display_name.as_str(),
                item["display_name"].as_str().unwrap(),
                "{private_id} 显示名称"
            );
            check_eq!(
                encoder.command_name.as_str(),
                item["command_name"].as_str().unwrap(),
                "{private_id} 命令行名"
            );
            check_eq!(
                encoder.description.as_str(),
                item["description"].as_str().unwrap(),
                "{private_id} 描述"
            );
            check_eq!(
                encoder.support_note.as_str(),
                item["support_note"].as_str().unwrap(),
                "{private_id} 支持说明"
            );

            for (field, actual) in [
                ("quality_params", &encoder.quality_params),
                ("special_params", &encoder.special_params),
                ("extra_default_params", &encoder.extra_default_params),
            ] {
                let entries = item[field].as_array().unwrap();
                check_eq!(actual.len(), entries.len(), "{private_id} {field} 数量");
                for (param, entry) in actual.iter().zip(entries) {
                    let parts = entry.as_array().unwrap();
                    check_eq!(
                        param.arg,
                        parts[0].as_str().unwrap(),
                        "{private_id} {field} 参数名"
                    );
                    check_eq!(
                        param.range_help,
                        parts[1].as_str().unwrap(),
                        "{private_id} {field} 值范围说明"
                    );
                    check_eq!(
                        param.help,
                        parts[2].as_str().unwrap(),
                        "{private_id} {field} 说明"
                    );
                    check_eq!(
                        param.default,
                        parts[3].as_str().unwrap(),
                        "{private_id} {field} 默认值"
                    );
                }
            }

            // 旧版命令文本别名（`|` 分隔）必须都能解析回该私有 ID。
            let legacy_text = item["legacy_command_text"].as_str().unwrap();
            for alias in legacy_text
                .split('|')
                .map(str::trim)
                .filter(|alias| !alias.is_empty())
            {
                if !encoder
                    .legacy_aliases
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(alias))
                {
                    errors.push(format!("{private_id} 缺少旧版别名 {alias:?}"));
                }
            }
            // 命令行编码器名也作为解析别名（VB 旧版命令索引的回退）。
            if !encoder.command_name.is_empty()
                && !encoder
                    .legacy_aliases
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&encoder.command_name))
            {
                errors.push(format!("{private_id} 别名缺少命令行名"));
            }
        }

        assert!(
            errors.is_empty(),
            "与 VB fixture 有 {} 处不一致：\n{}",
            errors.len(),
            errors.join("\n")
        );
    }
}
