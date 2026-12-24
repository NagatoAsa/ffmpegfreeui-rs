//! 错误诊断规则、匹配会话、无状态分类与失败摘要。
//!
//! 本模块实现：
//! - 157 组规则 / 1213 个句式（[`rules::RULES`]），按出现位置、优先级与固定字符数取最优；
//! - [`DiagnosticSession`] 每个阶段独占一个，逐行接收并维护最佳规则、关键行、NVENC 延迟确认、
//!   `scale_cuda` 延迟确认与最低驱动版本；
//! - [`is_error_output`] 是日志分类、仅错误模式与整行高亮的唯一无状态入口；
//! - [`TaskFailureSummary`] 是失败阶段的瞬态摘要（不持久化）。

pub mod advice;
pub mod rules;

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use advice::{AdviceKind, UNKNOWN_ADVICE, resolve_advice};
use rules::{RULES, Rule};

/// 本程序系统日志前缀（内部错误行由 `is_error_output` 专门判断）。
pub const SYSTEM_PREFIX: &str = "[ffmpegfreeui-rs]";

/// 系统错误行：ffprobe 未能获取时长。
const SYSTEM_FFPROBE_DURATION: &str = "[ffmpegfreeui-rs] ffprobe 未能获取媒体总时长";
/// 系统错误行：处理建议。
const SYSTEM_ADVICE: &str = "[ffmpegfreeui-rs] 处理建议：";
/// 系统错误行：关键日志。
const SYSTEM_KEY_LOG: &str = "[ffmpegfreeui-rs] 关键日志：";
/// 系统错误行：阶段退出码。
const SYSTEM_STAGE: &str = "[ffmpegfreeui-rs] 阶段 ";

/// 关键日志行文本上限（字符数；超长时保留前 511 个字符并追加 `…`）。
pub const MAX_KEY_LOG_CHARS: usize = 512;

/// 截断关键日志原文（按 `char` 边界，不切坏 UTF-8；不超过上限时原样返回）。
pub fn truncate_key_log(text: &str) -> String {
    crate::queue::log::truncate_log_line(text, MAX_KEY_LOG_CHARS)
}

/// 失败阶段瞬态摘要；只随任务快照传递，不参与队列持久化。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskFailureSummary {
    /// 启动进程失败（应由失败引导显示缺失 ffmpeg/ffprobe 指引）。
    SpawnFailed,
    /// FFmpeg/ffprobe 阶段非零退出。
    StageExit {
        /// 退出码（被信号结束时为 `None`）。
        exit_code: Option<i32>,
        /// 当前诊断建议（含动态模板或未知建议）。
        advice: String,
        /// 命中的关键日志原文（无命中为 `None`）。
        key_log: Option<String>,
        /// 阶段显示名。
        stage_display: String,
        /// 是否 ffprobe 阶段（`true` 时不弹失败弹窗）。
        is_probe: bool,
    },
}

/// 编译后的单个句式（一个 `*` 通配符句式对应一个实例）。
#[derive(Debug, Clone)]
struct CompiledPattern {
    rule: &'static Rule,
    /// 原始句式文本（仅测试用于核对命中的具体句式）。
    #[cfg(test)]
    pattern: &'static str,
    fragments: Vec<&'static str>,
    first: &'static str,
    fixed_len: usize,
}

impl CompiledPattern {
    /// 首片段已在 `offset` 命中后，按顺序查找其后的固定片段（`*` 可跨任意文本）。
    fn matches_following(&self, line: &str, offset: usize) -> bool {
        let mut position = offset + self.first.len();
        for fragment in &self.fragments[1..] {
            let Some(found) = find_ascii_ci(line, position, fragment) else {
                return false;
            };
            position = found + fragment.len();
        }
        true
    }
}

/// 首片段前缀树节点；终点的 `entries` 按原表顺序保存句式下标。
#[derive(Debug, Default)]
struct TrieNode {
    children: Vec<(u8, TrieNode)>,
    entries: Vec<usize>,
}

impl TrieNode {
    fn child_or_insert(&mut self, key: u8) -> &mut TrieNode {
        if let Some(index) = self
            .children
            .iter()
            .position(|(existing, _)| *existing == key)
        {
            return &mut self.children[index].1;
        }
        self.children.push((key, TrieNode::default()));
        &mut self.children.last_mut().expect("刚插入的子节点").1
    }

    fn child(&self, key: u8) -> Option<&TrieNode> {
        self.children
            .iter()
            .find(|(existing, _)| *existing == key)
            .map(|(_, node)| node)
    }
}

/// 规则句式索引：按首片段前缀树定位候选，语义等价于全表线性扫描。
struct PatternIndex {
    patterns: Vec<CompiledPattern>,
    root: TrieNode,
    root_has: [bool; 128],
}

impl PatternIndex {
    fn build() -> Self {
        let mut patterns = Vec::new();
        let mut root = TrieNode::default();
        for rule in RULES {
            for pattern in rule.patterns {
                let fragments: Vec<&'static str> = pattern.split('*').collect();
                let first = fragments.first().copied().unwrap_or("");
                let fixed_len = fragments.iter().map(|fragment| fragment.len()).sum();
                let pattern_index = patterns.len();
                let mut node = &mut root;
                for byte in first.bytes() {
                    node = node.child_or_insert(byte.to_ascii_lowercase());
                }
                node.entries.push(pattern_index);
                patterns.push(CompiledPattern {
                    rule,
                    #[cfg(test)]
                    pattern,
                    fragments,
                    first,
                    fixed_len,
                });
            }
        }
        let mut root_has = [false; 128];
        for (key, _) in &root.children {
            if let Some(slot) = root_has.get_mut(*key as usize) {
                *slot = true;
            }
        }
        Self {
            patterns,
            root,
            root_has,
        }
    }
}

static PATTERN_INDEX: LazyLock<PatternIndex> = LazyLock::new(PatternIndex::build);

#[cfg(test)]
fn compiled_patterns() -> &'static [CompiledPattern] {
    &PATTERN_INDEX.patterns
}

/// 未知回退规则（优先级 1，未知建议；不参与句式索引）。
static UNKNOWN_RULE: Rule = Rule {
    id: "UNKNOWN",
    priority: 1,
    kind: AdviceKind::Generic,
    advice: UNKNOWN_ADVICE,
    patterns: &[],
};

static UNKNOWN_PATTERN: CompiledPattern = CompiledPattern {
    rule: &UNKNOWN_RULE,
    #[cfg(test)]
    pattern: "",
    fragments: Vec::new(),
    first: "",
    fixed_len: 0,
};

fn unknown_pattern() -> &'static CompiledPattern {
    &UNKNOWN_PATTERN
}

static NON_ERROR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(?:Input|Output|Chapter|Program) #|Stream #\d+:\d+(?:\[|\(|:| ->)|(?:ffmpeg|ffprobe) version |configuration:|(?:frame|size|progress)\s*=)",
    )
    .expect("非错误正则必须有效")
});

static ERROR_START_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(?:error|fatal):|(?:Error (?:during|while|opening|reading|writing|initializing|parsing|setting|creating|decoding|encoding)|Failed to (?:open|initialize|create|configure|read|write)|Could not (?:open|initialize|create))\b)",
    )
    .expect("错误开头正则必须有效")
});

static NVENC_CAPABILITY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:Codec not supported|RC lookahead|Lookahead level|Max B-frames|10 bit encode|YUV4[24][24]P|Temporal AQ|Weighted Prediction|Lossless encoding|CABAC entropy coding|(?:Each|Middle|Hierarchical) B frame reference mode|Multiple reference frames|Interlaced encoding|Intra refresh|Temporal filtering|Unidirectional B-Frames|Constrained encoding|Multiview not supported|Width \d+ exceeds|Height \d+ exceeds)",
    )
    .expect("NVENC 能力警告正则必须有效")
});

static DRIVER_VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)minimum required Nvidia driver for nvenc is\s+([0-9]+(?:\.[0-9]+)+)\b")
        .expect("最低驱动版本正则必须有效")
});

static API_VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)Required:\s*([0-9]+\.[0-9]+)\s+Found:\s*([0-9]+\.[0-9]+)")
        .expect("NVENC API 版本正则必须有效")
});

/// 无状态识别结果。
#[derive(Debug, Clone, Copy)]
struct Recognized {
    hit: Option<&'static CompiledPattern>,
    /// 正文起始字节位置；`-1` 表示 info 类标签导致的忽略行。
    start: i32,
    warning: bool,
}

/// 按 §2.2.1 候选选择规则扫描句式。
fn match_patterns(line: &str, start_offset: usize) -> Option<&'static CompiledPattern> {
    if line.is_empty() || start_offset >= line.len() {
        return None;
    }
    let index = &*PATTERN_INDEX;
    let mut best: Option<&'static CompiledPattern> = None;
    let mut checked: Option<HashSet<usize>> = (utf16_len(line) > 1024).then(HashSet::new);
    let bytes = line.as_bytes();
    let mut offset = start_offset;
    while offset < line.len() {
        if line.is_char_boundary(offset) {
            let byte = bytes[offset];
            if byte < 128 && index.root_has[byte.to_ascii_lowercase() as usize] {
                let boundary = offset == 0 || {
                    let current = line[offset..].chars().next().expect("字符边界处有字符");
                    let previous = line[..offset].chars().next_back().expect("分段处有前字符");
                    !current.is_alphanumeric() || !previous.is_alphanumeric()
                };
                if boundary {
                    let mut node = &index.root;
                    let mut position = offset;
                    while position < line.len() {
                        let path_byte = bytes[position];
                        if path_byte >= 128 {
                            break;
                        }
                        let Some(child) = node.child(path_byte.to_ascii_lowercase()) else {
                            break;
                        };
                        node = child;
                        if !node.entries.is_empty() {
                            for &pattern_index in &node.entries {
                                let pattern = &index.patterns[pattern_index];
                                if let Some(best_pattern) = best
                                    && (pattern.rule.priority < best_pattern.rule.priority
                                        || (pattern.rule.priority == best_pattern.rule.priority
                                            && pattern.fixed_len <= best_pattern.fixed_len))
                                {
                                    continue;
                                }
                                if let Some(checked) = checked.as_mut()
                                    && pattern.fragments.len() > 1
                                    && !checked.insert(pattern_index)
                                {
                                    continue;
                                }
                                if pattern.matches_following(line, offset) {
                                    best = Some(pattern);
                                }
                            }
                        }
                        position += 1;
                    }
                }
            }
        }
        offset += 1;
    }
    best
}

/// 跳过行首空白与日志级别标签，返回正文起点与标签状态。
fn body_position(line: &str) -> (i32, bool, bool) {
    let mut position = 0usize;
    let mut explicit_error = false;
    let mut warning = false;
    while position < line.len() {
        let character = line[position..].chars().next().expect("字符边界处有字符");
        if character.is_whitespace() {
            position += character.len_utf8();
            continue;
        }
        if character != '[' {
            break;
        }
        let Some(close_offset) = line[position + 1..].find(']') else {
            break;
        };
        let close = position + 1 + close_offset;
        let tag = &line[position + 1..close];
        position = close + 1;
        if tag.chars().count() > 7 {
            continue;
        }
        if tag.eq_ignore_ascii_case("warning") {
            warning = true;
        } else if tag.eq_ignore_ascii_case("error")
            || tag.eq_ignore_ascii_case("fatal")
            || tag.eq_ignore_ascii_case("panic")
        {
            explicit_error = true;
        } else if tag.eq_ignore_ascii_case("info")
            || tag.eq_ignore_ascii_case("verbose")
            || tag.eq_ignore_ascii_case("debug")
            || tag.eq_ignore_ascii_case("trace")
        {
            return (-1, explicit_error, warning);
        }
    }
    (position as i32, explicit_error, warning)
}

/// 匹配日志正文：默认整行扫描；盘符路径与打开输入/输出走特例分支。
fn match_body(line: &str, start: usize) -> Option<&'static CompiledPattern> {
    let bytes = line.as_bytes();
    let drive_path = bytes.len() > start + 3
        && bytes.get(start + 1) == Some(&b':')
        && bytes
            .get(start + 2)
            .is_some_and(|&byte| byte == b'\\' || byte == b'/');
    if drive_path {
        return line
            .rfind(": ")
            .filter(|&reason| reason > start + 2)
            .and_then(|reason| match_patterns(line, reason));
    }
    let body = &line[start..];
    if body.starts_with('E') || body.starts_with('e') {
        let operation = if starts_with_ascii_ci(body, "Error opening input file ") {
            Some("Error opening input")
        } else if starts_with_ascii_ci(body, "Error opening output ")
            && !starts_with_ascii_ci(body, "Error opening output files:")
        {
            Some("Error opening output")
        } else {
            None
        };
        if let Some(operation) = operation {
            let reason = line
                .rfind(": ")
                .filter(|&reason| reason > start + operation.len());
            return match reason {
                Some(reason) => {
                    let combined = format!("{operation}{}", &line[reason..]);
                    match_patterns(&combined, 0)
                }
                None => match_patterns(operation, 0),
            };
        }
    }
    match_patterns(line, 0)
}

/// 无状态识别（§2.2 全流程）。
fn recognize(line: &str) -> Recognized {
    if line.is_empty() || line.starts_with(SYSTEM_PREFIX) {
        return Recognized {
            hit: None,
            start: 0,
            warning: false,
        };
    }
    let (start, explicit_error, warning) = body_position(line);
    if start < 0 || warning {
        return Recognized {
            hit: None,
            start,
            warning,
        };
    }
    let start_index = start as usize;
    let hit = match_body(line, start_index);
    if explicit_error {
        return Recognized {
            hit: hit.map(|_| unknown_pattern()),
            start,
            warning,
        };
    }
    if hit.is_some()
        && start > 0
        && contains_ascii_ci(&line[..start_index], "_nvenc @")
        && NVENC_CAPABILITY_RE.is_match(&line[start_index..])
    {
        return Recognized {
            hit: None,
            start,
            warning: true,
        };
    }
    if start_index >= line.len() {
        return Recognized {
            hit: None,
            start,
            warning,
        };
    }
    let body = &line[start_index..];
    let Some(hit) = hit else {
        let first_char = body
            .chars()
            .next()
            .map(|character| character.to_ascii_uppercase());
        if matches!(first_char, Some('E' | 'F' | 'C')) && ERROR_START_RE.is_match(body) {
            return Recognized {
                hit: Some(unknown_pattern()),
                start,
                warning,
            };
        }
        return Recognized {
            hit: None,
            start,
            warning,
        };
    };
    if NON_ERROR_RE.is_match(body) {
        return Recognized {
            hit: None,
            start,
            warning,
        };
    }
    if start > 0
        && line.chars().next().is_some_and(char::is_whitespace)
        && let Some(colon) = body.find(':')
        && colon > 0
    {
        let previous_is_whitespace = body[..colon]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace);
        if previous_is_whitespace || !body[..colon].contains(' ') {
            return Recognized {
                hit: None,
                start,
                warning,
            };
        }
    }
    Recognized {
        hit: Some(hit),
        start,
        warning,
    }
}

/// 两行是否属于同一 NVENC 编码器（§2.3）。
fn same_encoder(previous: &str, current: &str) -> bool {
    let Some(previous_start) = find_ascii_ci(previous, 0, "_nvenc @") else {
        return true;
    };
    let Some(current_start) = find_ascii_ci(current, 0, "_nvenc @") else {
        return true;
    };
    let Some(previous_end) = previous[previous_start..]
        .find(']')
        .map(|offset| previous_start + offset)
    else {
        return false;
    };
    let Some(current_end) = current[current_start..]
        .find(']')
        .map(|offset| current_start + offset)
    else {
        return false;
    };
    previous[previous_start..previous_end]
        .eq_ignore_ascii_case(&current[current_start..current_end])
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// 诊断会话：每个阶段独占，不跨阶段复用、不持久化。
#[derive(Debug, Clone, Default)]
pub struct DiagnosticSession {
    best: Option<&'static CompiledPattern>,
    key_log: Option<String>,
    min_driver_version: Option<String>,
    driver_source_line: Option<String>,
    pending_scale_cuda: Option<String>,
    device_limit: Option<&'static CompiledPattern>,
    device_limit_line: Option<String>,
    last_line: Option<String>,
    last_hit: Option<&'static CompiledPattern>,
    last_start: i32,
    last_warning: bool,
}

impl DiagnosticSession {
    /// 新建空会话。
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一行（stdout/stderr 已按到达顺序处理），返回该行是否为错误输出。
    pub fn accept(&mut self, line: &str) -> bool {
        if line.trim().is_empty() {
            return false;
        }
        let recognized = if self.last_line.as_deref() == Some(line) {
            Recognized {
                hit: self.last_hit,
                start: self.last_start,
                warning: self.last_warning,
            }
        } else {
            let recognized = recognize(line);
            self.last_line = (utf16_len(line) <= 1024).then(|| line.to_owned());
            self.last_hit = recognized.hit;
            self.last_start = recognized.start;
            self.last_warning = recognized.warning;
            recognized
        };

        // `Nvenc initialized successfully` 表示设备已可用，清除逐卡能力限制。
        if self.device_limit.is_some()
            && contains_ascii_ci(line, "Nvenc initialized successfully")
            && self
                .device_limit_line
                .as_deref()
                .is_some_and(|saved| same_encoder(saved, line))
        {
            self.device_limit = None;
            self.device_limit_line = None;
        }

        if recognized.start < 0 {
            return false;
        }
        let start = recognized.start as usize;

        if recognized.warning {
            if NVENC_CAPABILITY_RE.is_match(&line[start..]) {
                let matched = match_patterns(line, 0);
                self.device_limit = matched;
                self.device_limit_line = matched.map(|_| line.to_owned());
            }
            return false;
        }

        let mut hit = recognized.hit;
        let mut effective_line = line.to_owned();
        if self.pending_scale_cuda.is_some() {
            let detail = &line[start..];
            if starts_with_ascii_ci(detail, "Link '") {
                if contains_ascii_ci(line, "scale_cuda") {
                    let pending = self
                        .pending_scale_cuda
                        .take()
                        .expect("已确认存在待确认转换行");
                    effective_line = format!("{pending}  {line}");
                    hit = match_patterns(&effective_line, 0);
                }
            } else if !(starts_with_ascii_ci(detail, "Pixel formats:")
                || starts_with_ascii_ci(detail, "src:")
                || starts_with_ascii_ci(detail, "dst:"))
            {
                self.pending_scale_cuda = None;
            }
        }

        let Some(mut hit) = hit else {
            return false;
        };

        if hit.first == "Impossible to convert between the formats"
            && !contains_ascii_ci(&effective_line, "scale_cuda")
        {
            self.pending_scale_cuda = Some(effective_line.clone());
        }

        if hit.rule.kind == AdviceKind::NvencDeviceUnavailable
            && let Some(limit_pattern) = self.device_limit
            && let Some(saved_line) = self.device_limit_line.clone()
            && same_encoder(&saved_line, &effective_line)
        {
            hit = limit_pattern;
            effective_line = saved_line;
            self.device_limit = None;
            self.device_limit_line = None;
        }

        if hit.rule.kind == AdviceKind::NvencDriverRequired {
            let same = self.min_driver_version.is_none()
                || same_encoder(self.key_log.as_deref().unwrap_or(""), &effective_line);
            if same
                && let Some(captures) = DRIVER_VERSION_RE.captures(&effective_line)
                && let Some(version) = captures.get(1)
            {
                self.min_driver_version = Some(version.as_str().to_owned());
                self.driver_source_line = Some(effective_line.clone());
            }
        }

        if self
            .best
            .is_none_or(|best| hit.rule.priority > best.rule.priority)
        {
            self.best = Some(hit);
            self.key_log = Some(effective_line);
        }
        true
    }

    /// 当前建议；无命中返回未知建议，动态规则在此拼接。
    pub fn advice(&self) -> String {
        let Some(best) = self.best else {
            return UNKNOWN_ADVICE.to_owned();
        };
        let driver_version = self.available_driver_version();
        let api_versions = if best.rule.kind == AdviceKind::NvencApiObsolete {
            self.key_log.as_deref().and_then(parse_api_versions)
        } else {
            None
        };
        resolve_advice(
            best.rule.kind,
            best.rule.advice,
            driver_version,
            api_versions,
        )
    }

    /// 当前关键日志原文；无命中为 `None`。
    pub fn key_log(&self) -> Option<&str> {
        self.key_log.as_deref()
    }

    /// 当前最佳规则编号（`R001`–`R157`，未知规则为 `UNKNOWN`）；供测试与诊断自检。
    pub fn best_rule_id(&self) -> Option<&'static str> {
        self.best.map(|pattern| pattern.rule.id)
    }

    /// 生成建议时可采用的最低驱动版本：仅当版本原文与关键行属于同一编码器。
    fn available_driver_version(&self) -> Option<&str> {
        let source_line = self.driver_source_line.as_deref()?;
        let key_line = self.key_log.as_deref().unwrap_or("");
        if same_encoder(source_line, key_line) {
            self.min_driver_version.as_deref()
        } else {
            None
        }
    }
}

/// 从关键行提取 `(FFmpeg 要求版本, 当前驱动支持版本)`。
fn parse_api_versions(key_line: &str) -> Option<(&str, &str)> {
    let captures = API_VERSION_RE.captures(key_line)?;
    Some((captures.get(1)?.as_str(), captures.get(2)?.as_str()))
}

/// 是否错误输出（日志分类、仅错误模式与整行高亮的唯一无状态入口）。
pub fn is_error_output(line: &str) -> bool {
    if line.starts_with(SYSTEM_PREFIX) {
        return line.starts_with(SYSTEM_FFPROBE_DURATION)
            || line.starts_with(SYSTEM_ADVICE)
            || line.starts_with(SYSTEM_KEY_LOG)
            || (line.starts_with(SYSTEM_STAGE) && line.contains(" 退出码 "));
    }
    if line.is_empty() {
        return false;
    }
    recognize(line).hit.is_some()
}

fn starts_with_ascii_ci(text: &str, prefix: &str) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|bytes| bytes.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn find_ascii_ci(haystack: &str, from: usize, needle: &str) -> Option<usize> {
    let needle_bytes = needle.as_bytes();
    if needle_bytes.is_empty() {
        return Some(from.min(haystack.len()));
    }
    let haystack_bytes = haystack.as_bytes();
    if from > haystack_bytes.len() || needle_bytes.len() > haystack_bytes.len() - from {
        return None;
    }
    let first = needle_bytes[0].to_ascii_lowercase();
    let last_start = haystack_bytes.len() - needle_bytes.len();
    let mut offset = from;
    while offset <= last_start {
        if haystack_bytes[offset].to_ascii_lowercase() == first
            && haystack_bytes[offset..offset + needle_bytes.len()]
                .eq_ignore_ascii_case(needle_bytes)
        {
            return Some(offset);
        }
        offset += 1;
    }
    None
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    find_ascii_ci(haystack, 0, needle).is_some()
}

#[cfg(test)]
mod tests {
    use super::rules::{PATTERN_COUNT, RULE_COUNT, RULES, Rule};
    use super::*;

    fn rule(id: &str) -> &'static Rule {
        RULES
            .iter()
            .find(|rule| rule.id == id)
            .unwrap_or_else(|| panic!("缺少规则 {id}"))
    }

    fn base(id: &str) -> &'static str {
        rule(id).advice
    }

    fn assert_error_rule(line: &str, expected: &str) {
        let mut session = DiagnosticSession::new();
        assert!(session.accept(line), "应识别为错误：{line:?}");
        assert_eq!(session.best_rule_id(), Some(expected), "规则不符：{line:?}");
        assert_eq!(
            session.key_log(),
            Some(line),
            "关键日志应为原始行：{line:?}"
        );
    }

    fn assert_unknown(line: &str) {
        let mut session = DiagnosticSession::new();
        assert!(session.accept(line), "应回退为未知错误：{line:?}");
        assert_eq!(
            session.best_rule_id(),
            Some("UNKNOWN"),
            "应为未知规则：{line:?}"
        );
        assert_eq!(session.key_log(), Some(line));
        assert_eq!(session.advice(), UNKNOWN_ADVICE);
    }

    fn assert_not_error(line: &str) {
        let mut session = DiagnosticSession::new();
        assert!(!session.accept(line), "不应识别为错误：{line:?}");
        assert_eq!(session.best_rule_id(), None, "不应有最佳规则：{line:?}");
        assert_eq!(session.key_log(), None, "不应有关键日志：{line:?}");
        assert_eq!(session.advice(), UNKNOWN_ADVICE);
    }

    #[test]
    fn rule_table_invariants() {
        assert_eq!(RULES.len(), 157);
        assert_eq!(RULE_COUNT, RULES.len());
        let pattern_count: usize = RULES.iter().map(|rule| rule.patterns.len()).sum();
        assert_eq!(pattern_count, 1213);
        assert_eq!(PATTERN_COUNT, pattern_count);

        let mut priorities = [0usize; 7];
        let mut advice_seen = HashSet::new();
        let mut non_generic_kinds = 0usize;
        for (index, rule) in RULES.iter().enumerate() {
            assert_eq!(
                rule.id,
                format!("R{:03}", index + 1),
                "规则编号必须连续唯一"
            );
            assert!(
                (1..=6).contains(&rule.priority),
                "{} 优先级越界：{}",
                rule.id,
                rule.priority
            );
            priorities[rule.priority as usize] += 1;
            assert!(!rule.advice.trim().is_empty(), "{} 建议为空", rule.id);
            assert!(
                !rule.advice.contains('\n') && !rule.advice.contains('\r'),
                "{} 建议不得含换行",
                rule.id
            );
            assert!(
                advice_seen.insert(rule.advice),
                "{} 建议与其他规则重复",
                rule.id
            );
            if rule.kind != AdviceKind::Generic {
                non_generic_kinds += 1;
            }
            assert!(!rule.patterns.is_empty(), "{} 没有句式", rule.id);
            for pattern in rule.patterns {
                assert!(!pattern.is_empty(), "{} 含空句式", rule.id);
                assert!(
                    !pattern.starts_with('*'),
                    "{} 句式不得以 * 开头：{pattern:?}",
                    rule.id
                );
                let fragments: Vec<&str> = pattern.split('*').collect();
                assert!(
                    !fragments[0].is_empty(),
                    "{} 首片段为空：{pattern:?}",
                    rule.id
                );
                assert!(
                    fragments.iter().all(|fragment| !fragment.is_empty()),
                    "{} 含空片段：{pattern:?}",
                    rule.id
                );
            }
        }
        assert_eq!(priorities, [0, 1, 4, 12, 58, 54, 28]);
        assert_eq!(non_generic_kinds, 4);
        assert_eq!(rule("R093").kind, AdviceKind::NvencApiObsolete);
        assert_eq!(rule("R094").kind, AdviceKind::NvencDriverRequired);
        assert_eq!(rule("R095").kind, AdviceKind::NvencLibMissing);
        assert_eq!(rule("R103").kind, AdviceKind::NvencDeviceUnavailable);
    }

    /// 测试侧独立句式匹配（不复用索引实现），用于逐句式自匹配核对。
    fn probe_matches(pattern: &CompiledPattern, line: &str) -> bool {
        if !starts_with_ascii_ci(line, pattern.first) {
            return false;
        }
        let mut position = pattern.first.len();
        for fragment in &pattern.fragments[1..] {
            let Some(found) = find_ascii_ci(line, position, fragment) else {
                return false;
            };
            position = found + fragment.len();
        }
        true
    }

    /// 线性全表参考实现（同 tie 规则），用于核对索引实现不改变匹配结果。
    fn reference_match(line: &str) -> Option<&'static CompiledPattern> {
        let mut candidates: Vec<(usize, &'static CompiledPattern)> =
            compiled_patterns().iter().enumerate().collect();
        candidates.sort_by(|(index_a, a), (index_b, b)| {
            a.first
                .to_ascii_lowercase()
                .cmp(&b.first.to_ascii_lowercase())
                .then(index_a.cmp(index_b))
        });
        let mut best: Option<&'static CompiledPattern> = None;
        for (offset, _) in line.char_indices() {
            let boundary = offset == 0 || {
                let current = line[offset..].chars().next().expect("当前字符");
                let previous = line[..offset].chars().next_back().expect("前一字符");
                !current.is_alphanumeric() || !previous.is_alphanumeric()
            };
            if !boundary {
                continue;
            }
            for &(_, pattern) in &candidates {
                if !starts_with_ascii_ci(&line[offset..], pattern.first) {
                    continue;
                }
                if let Some(best_pattern) = best {
                    let better = pattern.rule.priority > best_pattern.rule.priority
                        || (pattern.rule.priority == best_pattern.rule.priority
                            && pattern.fixed_len > best_pattern.fixed_len);
                    if !better {
                        continue;
                    }
                }
                if pattern.matches_following(line, offset) {
                    best = Some(pattern);
                }
            }
        }
        best
    }

    #[test]
    fn every_pattern_self_matches() {
        assert_eq!(compiled_patterns().len(), 1213);
        for pattern in compiled_patterns() {
            assert!(!pattern.first.is_empty());
            assert!(!pattern.pattern.is_empty());
            assert!(!pattern.pattern.starts_with('*'));
            assert_eq!(
                pattern.fixed_len,
                pattern
                    .fragments
                    .iter()
                    .map(|fragment| fragment.len())
                    .sum::<usize>()
            );
            let probe = pattern.pattern.replace('*', " x ");
            assert!(
                probe_matches(pattern, &probe),
                "句式无法匹配自身探针：{:?}",
                pattern.pattern
            );
            let matched = match_patterns(&probe, 0).expect("索引应至少命中自身");
            let (matched_priority, matched_fixed) = (matched.rule.priority, matched.fixed_len);
            let (own_priority, own_fixed) = (pattern.rule.priority, pattern.fixed_len);
            assert!(
                matched_priority > own_priority
                    || (matched_priority == own_priority && matched_fixed >= own_fixed),
                "索引命中结果劣于自身：{:?} -> {:?}",
                pattern.pattern,
                matched.pattern
            );
        }
    }

    #[test]
    fn indexed_matcher_matches_linear_reference_corpus() {
        let mut corpus: Vec<String> = Vec::new();
        for (index, pattern) in compiled_patterns().iter().enumerate() {
            if index % 11 != 0 {
                continue;
            }
            let probe = pattern.pattern.replace('*', " x ");
            corpus.push(probe.clone());
            corpus.push(format!("prefix {probe} suffix"));
            corpus.push(format!("[h264_nvenc @ 0x100] {probe}"));
        }
        corpus.extend(
            [
                "xxxInvalid argument",
                "Invalid argument",
                " Invalid argument",
                "_invalid argument",
                "前缀Invalid argument",
                "😀Invalid argument",
                "[error] Invalid argument",
                "[error] novel text",
                "[warning] 10 bit encode not supported",
                "[warning] No space left on device",
                "  title : Cannot find color",
                "  foo bar: Error while decoding",
                "  Error: Invalid argument",
                "  Error: frobnicate",
                "C:\\Users\\demo\\Invalid argument.mp4: Permission denied",
                "Error opening input file C:\\Users\\demo\\Invalid argument.mp4: No such file or directory",
                "Error opening output file C:\\Users\\demo\\out.mp4: Invalid argument",
                "Error opening output files: Encoder not found",
                "Error opening outputNo such file or directory",
                "Error opening output: Invalid argument",
                "Input link parameters do not match",
                "AMFEncoder Init() failed",
                "Failed to allocate 1 packet and 2 buffer",
                "InitializeEncoder failed: out of memory; exceeds maximum",
                "No space left on device and Operation not permitted",
                "Operation not permitted and No space left on device",
                "Impossible to convert between the formats supported by the filter 'graph'",
                "Impossible to convert between the formats supported by scale_cuda",
                "[h264_nvenc @ 0x100] 10 bit encode not supported",
                "[h264_nvenc @ 0x100] No NVENC capable devices found",
                "Error while frobnicating",
                "error: something",
                "Could not open file",
                " Failed to open magic thing",
                "Input #0, mov,mp4, from 'Invalid argument.mp4':",
                "Output #0, mp4, to 'Invalid argument.mp4':",
                "Stream #0:0: Video: h264, yuv420p, Invalid argument",
                "frame= 10 Invalid argument",
                "configuration: --enable-gpl Invalid argument",
                "ffmpeg version 9.0.3 Invalid argument",
                "😀No space left on device 中文",
                "错误 No space left on device",
                "错误No space left on device",
                "\u{0}Invalid argument",
                "中Invalid argument",
                "Invalid argument中",
                "\tInvalid argument",
            ]
            .into_iter()
            .map(str::to_owned),
        );
        for line in corpus {
            let indexed = match_patterns(&line, 0).map(|pattern| pattern.pattern);
            let reference = reference_match(&line).map(|pattern| pattern.pattern);
            assert_eq!(indexed, reference, "索引与线性参考不一致：{line:?}");
        }
    }

    #[test]
    fn representative_inputs_cover_all_rules() {
        let mut covered = 0usize;
        for rule in RULES {
            let mut found = None;
            'outer: for pattern in rule.patterns {
                for suffix in ["", " detail", ": detail"] {
                    let line = format!("{}{suffix}", pattern.replace('*', " x "));
                    let mut session = DiagnosticSession::new();
                    if !session.accept(&line) {
                        continue;
                    }
                    if session.best_rule_id() != Some(rule.id) {
                        continue;
                    }
                    assert_eq!(session.key_log(), Some(line.as_str()));
                    assert_eq!(session.advice(), rule.advice);
                    found = Some(line);
                    break 'outer;
                }
            }
            assert!(found.is_some(), "规则 {} 没有可单独胜出的代表输入", rule.id);
            covered += 1;
        }
        assert_eq!(covered, 157);
    }

    #[test]
    fn real_world_style_fixture_lines() {
        assert_error_rule(
            "[in#0 @ 0x0] Error opening input: No such file or directory",
            "R009",
        );
        assert_error_rule("Unrecognized option 'definitely-not-option'.", "R045");
        assert_error_rule(
            "[vost#0:0 @ 0x0] Unknown encoder 'definitely_not_encoder'",
            "R076",
        );
        assert_error_rule(
            "[out#0 @ 0x0] -t value must be non-negative; aborting.",
            "R049",
        );
        assert_error_rule(
            "[AVFormatContext @ 0x0] Unable to choose an output format for 'out-noext';",
            "R136",
        );
        assert_error_rule("[h264_nvenc @ 0x0] Cannot load libcuda.so.1", "R102");
        assert_error_rule(
            "[vost#0:0/h264_qsv @ 0x0] [enc:h264_qsv @ 0x0] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height",
            "R151",
        );
        assert_error_rule(
            "Impossible to convert between the formats supported by the filter 'Parsed_null_0' and the filter 'auto_scale_0'",
            "R065",
        );
        // NVENC 逐卡能力警告：单独出现不是错误，随后无可用设备时才作为根因。
        assert_not_error("[h264_nvenc @ 0x0] 10 bit encode not supported");
        assert_error_rule("[h264_nvenc @ 0x0] No NVENC capable devices found", "R103");
    }

    #[test]
    fn first_fragment_boundary_and_case_rules() {
        assert_not_error("xxxInvalid argument");
        assert_error_rule("Invalid argument", "R156");
        assert_error_rule(" Invalid argument", "R156");
        assert_error_rule("_invalid argument", "R156");
        assert_error_rule("INVALID ARGUMENT", "R156");
        assert_error_rule("prefix Invalid argument suffix", "R156");
        assert_not_error("前缀Invalid argument");
        assert_error_rule("😀Invalid argument", "R156");
        assert_error_rule("Invalid argument 😀", "R156");

        for line in [
            "Invalid argument",
            "No space left on device",
            "Error while decoding",
            "  foo bar: Error while decoding",
            "😀No space left on device 中文",
            "错误 No space left on device",
            "Error opening outputNo such file or directory",
        ] {
            assert!(is_error_output(line), "无状态分类应为错误：{line:?}");
        }
        for line in [
            "xxxInvalid argument",
            "前缀Invalid argument",
            "错误No space left on device",
            "everything is fine",
            "",
            "   ",
            "\t\r\n",
        ] {
            assert!(!is_error_output(line), "无状态分类不应为错误：{line:?}");
        }
    }

    #[test]
    fn metadata_and_indented_colon_exclusions() {
        for line in [
            "Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'Invalid argument.mp4':",
            "Output #0, mp4, to 'Invalid argument.mp4':",
            "Stream #0:0: Video: h264, yuv420p, Invalid argument",
            "Chapter #0:0: start 0",
            "Program #1: Invalid argument",
            "ffmpeg version 9.0.3 Invalid argument",
            "ffprobe version 9.0.3 Invalid argument",
            "configuration: --enable-gpl Invalid argument",
            "frame= 10 Invalid argument",
            "  title : Cannot find color",
            "  title:Cannot find color",
            "  title           : Error while decoding",
            "  Error: Invalid argument",
        ] {
            assert_not_error(line);
            assert!(!is_error_output(line), "不得判错：{line:?}");
        }
        // 首冒号前含普通空格的真实错误不受缩进冒号排除。
        assert_error_rule("  foo bar: Error while decoding", "R150");
        // 缩进后的错误开头且没有句式命中时仍走未知回退（§2.2 第 8 步先于排除）。
        assert_unknown("  Error: frobnicate");
    }

    #[test]
    fn level_tags_and_explicit_error_quirk() {
        for line in [
            "[error] Invalid argument",
            "[error] Conversion failed!",
            "[fatal] Invalid argument",
            "[panic] Invalid argument",
            "[ERROR] Invalid argument",
            "[h264 @ 0x123456] [error] Invalid argument",
        ] {
            assert_unknown(line);
            assert!(is_error_output(line), "显式错误命中应判错：{line:?}");
        }
        for line in [
            "[error] completely novel text",
            "[error]",
            "[error][info] Invalid argument",
            "[info] Invalid argument",
            "[verbose] Invalid argument",
            "[debug] Invalid argument",
            "[trace] Invalid argument",
            "[warning] No space left on device",
            "[warning] Invalid argument",
            "[warning]",
        ] {
            assert_not_error(line);
            assert!(!is_error_output(line), "级别/警告行不得判错：{line:?}");
        }
        assert_error_rule("[1234] Invalid argument", "R156");
        assert_unknown("error: something");
        assert_unknown("fatal: something");
    }

    #[test]
    fn priority_tie_break_and_cross_line_best() {
        // 同行优先级：高优先级胜出。
        assert_error_rule("Error opening output: Invalid argument", "R146");
        assert_error_rule("Error while opening encoder: Unknown encoder 'x'", "R076");
        assert_error_rule(
            "Unable to choose an output format: Error initializing the muxer",
            "R136",
        );
        assert_error_rule(
            "Impossible to convert between the formats supported by scale_cuda",
            "R064",
        );

        // 同优先级固定字符数大者胜出；仍相同则按候选顺序保留先出现者。
        let matched = |line: &str| match_patterns(line, 0).expect("应有命中").pattern;
        assert_eq!(
            matched("Input link parameters do not match"),
            "Input link*parameters*do not match"
        );
        assert_eq!(matched("AMFEncoder Init() failed"), "AMF*Init() failed");
        assert_eq!(
            matched("Failed to allocate 1 packet and 2 buffer"),
            "Failed to allocate*buffer"
        );
        assert_eq!(
            matched("InitializeEncoder failed: out of memory; exceeds maximum"),
            "InitializeEncoder failed*exceeds maximum"
        );

        // 跨位置同优先级同固定长度：保留更早出现者。
        let mut session = DiagnosticSession::new();
        assert!(session.accept("No space left on device and Operation not permitted"));
        assert_eq!(session.best_rule_id(), Some("R001"));
        let mut session = DiagnosticSession::new();
        assert!(session.accept("Operation not permitted and No space left on device"));
        assert_eq!(session.best_rule_id(), Some("R002"));

        // 跨行：高优先级替换；同优先级保留首条与首行关键日志。
        let mut session = DiagnosticSession::new();
        assert!(session.accept("Invalid argument"));
        assert!(session.accept("Error while decoding"));
        assert!(session.accept("Error while opening encoder"));
        assert_eq!(session.best_rule_id(), Some("R150"));
        assert_eq!(session.key_log(), Some("Error while decoding"));
        assert_eq!(session.advice(), base("R150"));
        assert!(session.accept("Cannot load nvEncodeAPI"));
        assert_eq!(session.best_rule_id(), Some("R095"));
        assert_eq!(session.key_log(), Some("Cannot load nvEncodeAPI"));
        assert_eq!(session.advice(), base("R095"));

        // 同优先级保留首个命中行，即使后行固定长度更大。
        let mut session = DiagnosticSession::new();
        assert!(session.accept("No space left on device"));
        assert!(session.accept("ID3D12VideoDevice3 interface is not supported"));
        assert_eq!(session.best_rule_id(), Some("R001"));
        assert_eq!(session.key_log(), Some("No space left on device"));

        // 重复行不会替换最佳结果。
        assert!(session.accept("ID3D12VideoDevice3 interface is not supported"));
        assert_eq!(session.best_rule_id(), Some("R001"));
        assert_eq!(session.key_log(), Some("No space left on device"));
    }

    #[test]
    fn path_and_opening_input_output_specials() {
        assert_error_rule(
            "C:\\Users\\demo\\Invalid argument.mp4: Permission denied",
            "R002",
        );
        assert_error_rule(
            "C:/Users/demo/Invalid argument.mp4: Permission denied",
            "R002",
        );
        assert_error_rule(
            "Error opening input file C:\\Users\\demo\\Invalid argument.mp4: No such file or directory",
            "R009",
        );
        assert_error_rule(
            "error opening input file out.mp4: No such file or directory",
            "R009",
        );
        assert_error_rule(
            "Error opening output file C:\\Users\\demo\\out.mp4: Invalid argument",
            "R146",
        );
        assert_error_rule("Error opening output files: Encoder not found", "R076");
        assert_not_error("C:\\Users\\demo\\Invalid argument.mp4");
        assert_error_rule("/tmp/Invalid argument.mp4: Permission denied", "R002");
        assert_unknown("error: something else");
    }

    #[test]
    fn unknown_fallback_and_system_error_lines() {
        assert_unknown("Error while frobnicating");
        assert_unknown("Could not open file");
        assert_unknown("Failed to open magic thing");
        assert_unknown("Error during frob");
        assert_not_error("Could not frobnicate");
        assert_not_error("everything is fine");
        assert_not_error("[ffmpegfreeui-rs] 任务开始");

        // 系统前缀四类错误行由无状态分类专门判定。
        for line in [
            "[ffmpegfreeui-rs] ffprobe 未能获取媒体总时长",
            "[ffmpegfreeui-rs] ffprobe 未能获取媒体总时长。请确认文件完好；如果素材是直播流或本身没有时长信息，请换用不依赖总时长的预设。",
            "[ffmpegfreeui-rs] 处理建议：测试建议",
            "[ffmpegfreeui-rs] 关键日志：Invalid argument",
            "[ffmpegfreeui-rs] 阶段 编码 退出码 1",
            "[ffmpegfreeui-rs] 阶段 编码 退出码 未知",
        ] {
            assert!(is_error_output(line), "系统错误行应判错：{line:?}");
        }
        for line in [
            "[ffmpegfreeui-rs] 任务开始",
            "[ffmpegfreeui-rs] 阶段 编码 完成",
            "[ffmpegfreeui-rs] 阶段 编码 退出码",
            "[ffmpegfreeui-rs] 已获取媒体总时长：1.000s",
            "[ffmpegfreeui-rs] 处理建议",
            "[ffmpegfreeui-rs] Invalid argument",
        ] {
            assert!(!is_error_output(line), "普通系统行不得判错：{line:?}");
        }

        let mut session = DiagnosticSession::new();
        assert!(!session.accept("[ffmpegfreeui-rs] 处理建议：测试建议"));
        assert_eq!(session.best_rule_id(), None);
        assert_eq!(session.advice(), UNKNOWN_ADVICE);
        assert_eq!(DiagnosticSession::new().advice(), UNKNOWN_ADVICE);
    }

    #[test]
    fn nvenc_device_limit_delayed_confirmation_and_clear() {
        // 有标签 warning 的能力警告：不计错误，记录设备限制。
        let warning = "[warning] 10 bit encode not supported";
        let device = "[h264_nvenc @ 0x100] No NVENC capable devices found";
        let mut session = DiagnosticSession::new();
        assert!(!session.accept(warning));
        assert_eq!(session.best_rule_id(), None);
        assert_eq!(session.advice(), UNKNOWN_ADVICE);
        assert!(session.accept(device));
        assert_eq!(session.best_rule_id(), Some("R084"));
        assert_eq!(session.key_log(), Some(warning));
        assert_eq!(session.advice(), base("R084"));

        // 无标签但带 `_nvenc @` 的逐卡能力警告同样记录，且本身不计错误。
        let warning = "[h264_nvenc @ 0x100] 10 bit encode not supported";
        let mut session = DiagnosticSession::new();
        assert!(!session.accept(warning));
        assert_eq!(session.best_rule_id(), None);
        assert_eq!(session.advice(), UNKNOWN_ADVICE);
        assert!(session.accept(device));
        assert_eq!(session.best_rule_id(), Some("R084"));
        assert_eq!(session.key_log(), Some(warning));

        // 不同编码器不替换。
        let mut session = DiagnosticSession::new();
        assert!(!session.accept("[h264_nvenc @ 0x100] 10 bit encode not supported"));
        assert!(session.accept("[hevc_nvenc @ 0x200] No NVENC capable devices found"));
        assert_eq!(session.best_rule_id(), Some("R103"));
        assert_eq!(
            session.key_log(),
            Some("[hevc_nvenc @ 0x200] No NVENC capable devices found")
        );
        assert_eq!(session.advice(), base("R103"));

        // `Nvenc initialized successfully` 清除设备限制。
        let mut session = DiagnosticSession::new();
        assert!(!session.accept("[h264_nvenc @ 0x100] 10 bit encode not supported"));
        assert!(!session.accept("[h264_nvenc @ 0x100] Nvenc initialized successfully"));
        assert!(session.accept("[h264_nvenc @ 0x100] No NVENC capable devices found"));
        assert_eq!(session.best_rule_id(), Some("R103"));
        assert_eq!(session.advice(), base("R103"));

        // 警告正文没有命中规则时不保存设备限制。
        let mut session = DiagnosticSession::new();
        assert!(!session.accept("[warning] Codec not supported"));
        assert!(session.accept(device));
        assert_eq!(session.best_rule_id(), Some("R103"));
        assert_eq!(session.key_log(), Some(device));
        assert_eq!(session.advice(), base("R103"));
    }

    #[test]
    fn scale_cuda_delayed_confirmation() {
        let first = "Impossible to convert between the formats supported by the filter 'graph' and the filter 'out'";
        let link = "Link 'Parsed_scale_cuda_0' 1920x1080";
        let combined = format!("{first}  {link}");

        let mut session = DiagnosticSession::new();
        assert!(session.accept(first));
        assert_eq!(session.best_rule_id(), Some("R065"));
        assert_eq!(session.advice(), base("R065"));
        assert!(session.accept(link));
        assert_eq!(session.best_rule_id(), Some("R064"));
        assert_eq!(session.key_log(), Some(combined.as_str()));
        assert_eq!(session.advice(), base("R064"));

        // 仅 `Pixel formats:` / `src:` / `dst:` 保留等待。
        for keep in ["Pixel formats: yuv420p -> cuda", "src: cuda", "dst: cuda"] {
            let mut session = DiagnosticSession::new();
            assert!(session.accept(first));
            assert!(!session.accept(keep));
            assert!(session.accept(link));
            assert_eq!(session.best_rule_id(), Some("R064"));
            assert_eq!(session.key_log(), Some(combined.as_str()));
        }

        // Link 行不含 scale_cuda 时保留等待。
        let mut session = DiagnosticSession::new();
        assert!(session.accept(first));
        assert!(!session.accept("Link 'Parsed_scale_0' 1920x1080"));
        assert!(session.accept(link));
        assert_eq!(session.best_rule_id(), Some("R064"));
        assert_eq!(session.key_log(), Some(combined.as_str()));

        // 其它行清空等待，后续 Link 行不误合并。
        let mut session = DiagnosticSession::new();
        assert!(session.accept(first));
        assert!(session.accept("Error while filtering: oops"));
        assert!(!session.accept(link));
        assert_eq!(session.best_rule_id(), Some("R065"));
        assert_eq!(session.key_log(), Some(first));
        assert_eq!(session.advice(), base("R065"));

        // 非 Link 行即使包含 scale_cuda 也不合并。
        let mut session = DiagnosticSession::new();
        assert!(session.accept(first));
        assert!(!session.accept("something scale_cuda"));
        assert!(!session.accept(link));
        assert_eq!(session.best_rule_id(), Some("R065"));
        assert_eq!(session.key_log(), Some(first));
    }

    #[test]
    fn nvenc_driver_and_api_dynamic_advice() {
        let api_line =
            "Driver does not support the required nvenc API version. Required: 13.0 Found: 12.1";
        let api_detail = "实测该驱动可用的 NVENC API 版本是 12.1，而 FFmpeg 要求 13.0。";
        let ending =
            "若这块显卡已经停止驱动更新，可改用能兼容旧驱动的 FFmpeg 构建，或者切换到软件编码。";

        // 无数据：基础文案。
        assert_error_rule("Driver does not support the required nvenc API", "R093");
        let mut session = DiagnosticSession::new();
        assert!(session.accept("Driver does not support the required nvenc API"));
        assert_eq!(session.advice(), base("R093"));

        // 只有 API 版本。
        let mut session = DiagnosticSession::new();
        assert!(session.accept(api_line));
        assert_eq!(session.best_rule_id(), Some("R093"));
        assert_eq!(
            session.advice(),
            format!(
                "NVIDIA 驱动偏旧。请安装适配这块显卡的新版 NVIDIA 驱动并重启电脑。{api_detail}{ending}"
            )
        );

        // R094 提取最低驱动版本；同一编码器时 R095/R094 建议前置驱动版本。
        let driver_line =
            "[h264_nvenc @ 0x100] minimum required Nvidia driver for nvenc is 551.86 or newer";
        let lib_line = "[h264_nvenc @ 0x100] Cannot load nvEncodeAPI";
        let mut session = DiagnosticSession::new();
        assert!(session.accept(driver_line));
        assert_eq!(session.best_rule_id(), Some("R094"));
        assert_eq!(
            session.advice(),
            format!(
                "本次 NVENC 编码要求 NVIDIA 驱动 551.86 或更高版本。{}",
                base("R094")
            )
        );
        assert!(session.accept(lib_line));
        assert_eq!(session.best_rule_id(), Some("R095"));
        assert_eq!(
            session.advice(),
            format!(
                "本次 NVENC 编码要求 NVIDIA 驱动 551.86 或更高版本。{}",
                base("R095")
            )
        );

        // 不同编码器不拼接驱动版本。
        let mut session = DiagnosticSession::new();
        assert!(session.accept(driver_line));
        assert!(session.accept("[hevc_nvenc @ 0x200] Cannot load nvEncodeAPI"));
        assert_eq!(session.best_rule_id(), Some("R095"));
        assert_eq!(session.advice(), base("R095"));

        // 不同编码器的 R094 不会覆盖已记录的最低驱动版本。
        let mut session = DiagnosticSession::new();
        assert!(session.accept(driver_line));
        assert!(session.accept(
            "[hevc_nvenc @ 0x200] minimum required Nvidia driver for nvenc is 580.00 or newer"
        ));
        assert_eq!(session.best_rule_id(), Some("R094"));
        assert_eq!(session.key_log(), Some(driver_line));
        assert_eq!(
            session.advice(),
            format!(
                "本次 NVENC 编码要求 NVIDIA 驱动 551.86 或更高版本。{}",
                base("R094")
            )
        );

        // R093：仅有驱动版本；驱动 + API；API 但不同编码器不拼接。
        let mut session = DiagnosticSession::new();
        assert!(session.accept(driver_line));
        assert!(
            session.accept("[h264_nvenc @ 0x100] Driver does not support the required nvenc API")
        );
        assert_eq!(session.best_rule_id(), Some("R093"));
        assert_eq!(
            session.advice(),
            format!("NVIDIA 驱动偏旧。请安装 551.86 或更高版本的 NVIDIA 驱动并重启电脑。{ending}")
        );

        let api_h264 = "[h264_nvenc @ 0x100] Driver does not support the required nvenc API version. Required: 13.0 Found: 12.1";
        let mut session = DiagnosticSession::new();
        assert!(session.accept(driver_line));
        assert!(session.accept(api_h264));
        assert_eq!(session.best_rule_id(), Some("R093"));
        assert_eq!(
            session.advice(),
            format!(
                "NVIDIA 驱动偏旧。请安装 551.86 或更高版本的 NVIDIA 驱动并重启电脑。{api_detail}{ending}"
            )
        );

        let api_hevc = "[hevc_nvenc @ 0x200] Driver does not support the required nvenc API version. Required: 13.0 Found: 12.1";
        let mut session = DiagnosticSession::new();
        assert!(session.accept(driver_line));
        assert!(session.accept(api_hevc));
        assert_eq!(session.best_rule_id(), Some("R093"));
        assert_eq!(
            session.advice(),
            format!(
                "NVIDIA 驱动偏旧。请安装适配这块显卡的新版 NVIDIA 驱动并重启电脑。{api_detail}{ending}"
            )
        );
    }

    #[test]
    fn long_lines_unicode_and_empty_inputs() {
        let long = format!("Invalid argument {}", "x".repeat(16 * 1024 + 100));
        assert!(is_error_output(&long));
        let mut session = DiagnosticSession::new();
        assert!(session.accept(&long));
        assert_eq!(session.best_rule_id(), Some("R156"));
        assert_eq!(session.key_log(), Some(long.as_str()));
        assert_eq!(session.advice(), base("R156"));

        let long_multi = format!(
            "Impossible to convert between the formats {} scale_cuda",
            "y".repeat(5000)
        );
        let mut session = DiagnosticSession::new();
        assert!(session.accept(&long_multi));
        assert_eq!(session.best_rule_id(), Some("R064"));
        assert_eq!(session.key_log(), Some(long_multi.as_str()));

        let repeated = "Impossible to convert between the formats ".repeat(400);
        let mut session = DiagnosticSession::new();
        assert!(session.accept(&repeated));
        assert_eq!(session.best_rule_id(), Some("R065"));
        assert_eq!(session.key_log(), Some(repeated.as_str()));

        assert_error_rule("😀No space left on device 中文", "R001");
        assert_error_rule("错误 No space left on device", "R001");
        assert_not_error("错误No space left on device");
        assert_error_rule("\u{0}Invalid argument", "R156");

        for line in ["", "   ", "\t\r\n"] {
            assert_not_error(line);
            assert!(!is_error_output(line));
        }
        assert!(!is_error_output(&"x".repeat(2000)));
    }

    #[test]
    fn key_log_truncation_is_safe_at_char_boundaries() {
        let exact = "中".repeat(MAX_KEY_LOG_CHARS);
        assert_eq!(truncate_key_log(&exact), exact);

        let over = format!("{}{}", "中".repeat(MAX_KEY_LOG_CHARS), "文");
        let truncated = truncate_key_log(&over);
        assert_eq!(truncated.chars().count(), MAX_KEY_LOG_CHARS);
        assert_eq!(
            truncated,
            format!("{}…", "中".repeat(MAX_KEY_LOG_CHARS - 1))
        );

        let emoji = "😀".repeat(600);
        let truncated = truncate_key_log(&emoji);
        assert_eq!(truncated.chars().count(), MAX_KEY_LOG_CHARS);
        assert!(truncated.ends_with('…'));
        assert!(std::str::from_utf8(truncated.as_bytes()).is_ok());

        let short = "Invalid argument";
        assert_eq!(truncate_key_log(short), short);
        assert_eq!(MAX_KEY_LOG_CHARS, 512);
    }

    #[test]
    fn task_failure_summary_variants() {
        let spawn = TaskFailureSummary::SpawnFailed;
        let stage = TaskFailureSummary::StageExit {
            exit_code: Some(1),
            advice: "建议".to_owned(),
            key_log: Some("关键日志".to_owned()),
            stage_display: "编码".to_owned(),
            is_probe: false,
        };
        let probe = TaskFailureSummary::StageExit {
            exit_code: None,
            advice: "建议".to_owned(),
            key_log: None,
            stage_display: "FFprobe获取时长".to_owned(),
            is_probe: true,
        };
        assert_eq!(spawn.clone(), TaskFailureSummary::SpawnFailed);
        assert_ne!(stage, probe);
        match stage.clone() {
            TaskFailureSummary::StageExit {
                exit_code,
                advice,
                key_log,
                stage_display,
                is_probe,
            } => {
                assert_eq!(exit_code, Some(1));
                assert_eq!(advice, "建议");
                assert_eq!(key_log.as_deref(), Some("关键日志"));
                assert_eq!(stage_display, "编码");
                assert!(!is_probe);
            }
            TaskFailureSummary::SpawnFailed => panic!("应为阶段退出"),
        }
        match probe {
            TaskFailureSummary::StageExit {
                exit_code,
                key_log,
                is_probe,
                ..
            } => {
                assert_eq!(exit_code, None);
                assert_eq!(key_log, None);
                assert!(is_probe);
            }
            TaskFailureSummary::SpawnFailed => panic!("应为阶段退出"),
        }
    }

    /// 复核后的 7 条文案修订：精确文案 + 关键语义要素 + 禁止旧漂移措辞。
    #[test]
    fn revised_advice_keeps_upstream_semantics() {
        struct RevisedAdviceCase {
            line: &'static str,
            id: &'static str,
            expected: &'static str,
            contains: &'static [&'static str],
            excludes: &'static [&'static str],
        }
        let cases = [
            RevisedAdviceCase {
                line: "Error reading the value for option",
                id: "R052",
                expected: "参数文件打不开。请检查预设或脚本的路径，并核对文件编码（例如 UTF-8）及每一行选项的写法。",
                contains: &["文件编码", "UTF-8", "每一行选项的写法"],
                excludes: &["编码设置"],
            },
            RevisedAdviceCase {
                line: "Invalid force_key_frames expression",
                id: "R053",
                expected: "强制关键帧的设置无效。请先删除自定义的关键帧表达式，改为按时间间隔来设置关键帧。",
                contains: &["按时间间隔", "关键帧"],
                excludes: &["统一的帧间隔"],
            },
            RevisedAdviceCase {
                line: "No option name near",
                id: "R061",
                expected: "滤镜的参数解析不了。请对照报错位置检查选项名、等号、冒号和引号；引用 Windows 路径时，请检查盘符冒号是否按滤镜语法转义。",
                contains: &["盘符冒号", "转义"],
                excludes: &["要特别处理"],
            },
            RevisedAdviceCase {
                line: "OpenEncodeSessionEx failed: out of memory",
                id: "R105",
                expected: "NVENC 会话可能开得太多，或显存可能被占满。请退出录屏、直播及其他转码软件，把并发设为 1，再看看显存被谁占着。",
                contains: &["NVENC", "可能"],
                excludes: &["会话开了太多"],
            },
            RevisedAdviceCase {
                line: "Using global_quality with nvenc is not supported",
                id: "R108",
                expected: "NVENC 不支持 global_quality 参数，请把它删掉；固定量化请改用 constqp 模式，并自行指定 QP。",
                contains: &["NVENC", "global_quality", "constqp", "QP"],
                excludes: &["这个编码器"],
            },
            RevisedAdviceCase {
                line: "Error creating a MFX session",
                id: "R119",
                expected: "Intel QSV 初始化没有成功。请确认 Intel 显卡在系统中已启用，安装或更新与设备匹配的 Intel 显卡驱动；也可以重新选择设备，或改用软件编解码。",
                contains: &["安装", "更新", "Intel 显卡驱动"],
                excludes: &["驱动与设备匹配"],
            },
            RevisedAdviceCase {
                line: "ID3D12Device3 interface is not supported",
                id: "R127",
                expected: "Direct3D 硬件编码设备用不了。请先给 Windows 和显卡驱动打上更新，然后确认显卡能编码哪些格式，或改用厂商自己的硬件编码器。",
                contains: &["Direct3D 硬件编码设备"],
                excludes: &["硬编码"],
            },
        ];
        for RevisedAdviceCase {
            line,
            id,
            expected,
            contains,
            excludes,
        } in cases
        {
            let mut session = DiagnosticSession::new();
            assert!(session.accept(line), "应识别为错误：{line:?}");
            assert_eq!(session.best_rule_id(), Some(id), "命中规则应为 {id}");
            let advice = session.advice();
            assert_eq!(advice, expected, "{id} 修订文案不符");
            assert_eq!(rule(id).advice, expected, "{id} 规则表文案不符");
            for needle in contains {
                assert!(advice.contains(needle), "{id} 文案应包含 {needle:?}");
            }
            for needle in excludes {
                assert!(!advice.contains(needle), "{id} 文案不应包含 {needle:?}");
            }
        }
    }
}
