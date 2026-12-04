//! 命令参数写入器、Windows 风格 argv 切分与 3FUI 占位符（Task 8）。
//!
//! 3FUI 的命令是**单个字符串**（交给 Windows 进程参数解析）。Rust 版同时保留：
//! - `display`：与 3FUI 逐字符兼容的显示文本（复制/日志/对拍用）；
//! - `argv`：由 display 按 Windows 规则切分出的参数数组（执行用）。
//!
//! `Q()` 规则（3FUI）：`<...>` 占位符不加引号；普通值包双引号且仅把内部 `"` 转义为 `\"`
//! （反斜杠不转义）。

/// 命令行错误（消息为简体中文，含可操作提示）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    /// 双引号未闭合（无法切分为 argv）。
    #[error("命令行引号未闭合：{0}（请检查自定义参数中的双引号是否成对）")]
    UnterminatedQuote(String),
}

/// `ArgWriter` 的片段：`Token` 为完整参数（display 原样输出），
/// `Raw` 为已拼好的原始片段（如多参数子串），两者在 display 中都以单空格分隔。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// 完整参数。
    Token(String),
    /// 原始片段（内部可含空格，不再拆分）。
    Raw(String),
}

impl Part {
    fn text(&self) -> &str {
        match self {
            Part::Token(text) | Part::Raw(text) => text,
        }
    }

    fn is_blank(&self) -> bool {
        self.text().trim().is_empty()
    }
}

/// 命令参数写入器：同时产出 3FUI 兼容 `display` 与可执行 `argv`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArgWriter {
    parts: Vec<Part>,
}

/// 完成后的命令：显示文本 + 参数数组。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuiltCommand {
    /// 3FUI 逐字符兼容的显示文本（单空格连接、过滤空白项）。
    pub display: String,
    /// 由 display 按 Windows 规则切分出的参数数组。
    pub argv: Vec<String>,
}

impl ArgWriter {
    /// 新建空写入器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一个完整参数（display 原样输出）。
    pub fn push(&mut self, value: impl Into<String>) {
        self.parts.push(Part::Token(value.into()));
    }

    /// 追加原始片段（display 原样输出）。
    pub fn raw(&mut self, value: impl Into<String>) {
        self.parts.push(Part::Raw(value.into()));
    }

    /// 将若干参数用单空格连接为一个原始片段后追加（空值与空白值跳过）。
    pub fn raw_join<I, S>(&mut self, values: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let joined = values
            .into_iter()
            .map(|value| value.as_ref().trim().to_owned())
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !joined.is_empty() {
            self.parts.push(Part::Raw(joined));
        }
    }

    /// 是否没有任何有效参数。
    pub fn is_empty(&self) -> bool {
        self.parts.iter().all(Part::is_blank)
    }

    /// 完成：`display` 用单空格连接（过滤空白片段）；`argv` 按 Windows 规则切分。
    pub fn finish(self) -> BuiltCommand {
        let display = self
            .parts
            .iter()
            .filter(|part| !part.is_blank())
            .map(Part::text)
            .collect::<Vec<_>>()
            .join(" ");
        let argv = match tokenize_windows(&display) {
            Ok(argv) => argv,
            Err(error) => {
                debug_assert!(false, "内部命令 display 无法切分：{error}：{display}");
                display
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            }
        };
        BuiltCommand { display, argv }
    }
}

/// 3FUI `Q()`：`<...>` 占位符原样返回；其他值包双引号且仅把内部 `"` 转义为 `\"`。
pub fn quote_windows(value: &str) -> String {
    if value.starts_with('<') && value.ends_with('>') {
        return value.to_owned();
    }
    format!("\"{}\"", value.replace('"', "\\\""))
}

/// 严格 Windows 风格切分（供 argv 使用）。
///
/// 规则（与 3FUI 的 `Q()` 输出配套）：
/// - 空白分隔参数；双引号分组，引号本身不进参数；
/// - 引号内的 `\"` 表示字面 `"`；其他反斜杠原样保留（3FUI 不对反斜杠二次转义）；
/// - 空双引号 `""` 产生空参数（Windows 行为）；
/// - `<...>` 占位符整体作为一个参数（即使内部含空格）；
/// - 引号未闭合返回 [`CommandError::UnterminatedQuote`]。
pub fn tokenize_windows(input: &str) -> Result<Vec<String>, CommandError> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                in_token = true;
                loop {
                    match chars.next() {
                        Some('\\') => {
                            if chars.peek() == Some(&'"') {
                                chars.next();
                                current.push('"');
                            } else {
                                current.push('\\');
                            }
                        }
                        Some('"') => break,
                        Some(other) => current.push(other),
                        None => {
                            return Err(CommandError::UnterminatedQuote(current));
                        }
                    }
                }
            }
            '\\' => {
                in_token = true;
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    current.push('\\');
                }
            }
            ch if ch.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            '<' => {
                in_token = true;
                current.push('<');
                for inner in chars.by_ref() {
                    current.push(inner);
                    if inner == '>' {
                        break;
                    }
                }
            }
            other => {
                in_token = true;
                current.push(other);
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

/// 3FUI 命令行占位符（`Placeholders`）：输入/输出与派生路径。
///
/// `apply` 按 3FUI `应用自定义参数通配字符串`（`预设区段_剪辑自定义_v6.vb:104-128`）的
/// 固定 10 步顺序替换：`<\InputFileWithOutExtension>` → `<\InputFilePath>` →
/// `<InputFileWithOutExtension>` → `<InputFileNameWithOutExtension>` → `<InputFilePath>` →
/// `<InputFileName>` → `<InputFile>` → `<OutputFile>` → `<输入文件>` → `<输出文件>`。
///
/// 3FUI 仅声明常量 `<媒体总时长>`（`预设命令行核心_v6.vb:9`），替换表没有该项；
/// 这里保留 `duration` 字段仅为 API 兼容，不参与替换。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placeholders<'a> {
    /// 输入文件（真实路径或 `<输入文件>` 占位符）。
    pub input: &'a str,
    /// 输出文件（真实路径或 `<输出文件>` 占位符）。
    pub output: &'a str,
    /// 媒体总时长（秒文本，可为空）。
    pub duration: &'a str,
    /// 预览模式：文件派生占位符保留字面量（不做路径推导）。
    pub preview: bool,
}

impl Placeholders<'_> {
    fn input_is_placeholder(&self) -> bool {
        let trimmed = self.input.trim();
        trimmed == "<输入文件>" || trimmed == "<InputFile>"
    }

    fn derived(&self) -> DerivedPlaceholders {
        if self.preview || self.input_is_placeholder() {
            return DerivedPlaceholders {
                input_without_extension: "<InputFileWithOutExtension>".to_owned(),
                input_path_only: "<InputFilePath>".to_owned(),
                input_file_name: "<InputFileName>".to_owned(),
                input_name_without_extension: "<InputFileNameWithOutExtension>".to_owned(),
                escaped_without_extension: "<\\InputFileWithOutExtension>".to_owned(),
                escaped_path: "<\\InputFilePath>".to_owned(),
            };
        }
        let input_without_extension =
            crate::command::naming::without_extension_keep_separator(self.input);
        let input_path_only = crate::command::naming::directory_keep_separator(self.input);
        let input_file_name = crate::command::naming::file_name_keep_separator(self.input);
        let input_name_without_extension =
            crate::command::naming::file_name_without_extension_keep_separator(self.input);
        DerivedPlaceholders {
            escaped_without_extension: crate::command::naming::convert_filter_path(
                &input_without_extension,
            ),
            escaped_path: crate::command::naming::convert_filter_path(&input_path_only),
            input_without_extension,
            input_path_only,
            input_file_name,
            input_name_without_extension,
        }
    }

    /// 按 3FUI 固定顺序替换占位符。
    pub fn apply(&self, text: &str) -> String {
        let derived = self.derived();
        text.replace(
            "<\\InputFileWithOutExtension>",
            &derived.escaped_without_extension,
        )
        .replace("<\\InputFilePath>", &derived.escaped_path)
        .replace(
            "<InputFileWithOutExtension>",
            &derived.input_without_extension,
        )
        .replace(
            "<InputFileNameWithOutExtension>",
            &derived.input_name_without_extension,
        )
        .replace("<InputFilePath>", &derived.input_path_only)
        .replace("<InputFileName>", &derived.input_file_name)
        .replace("<InputFile>", self.input)
        .replace("<OutputFile>", self.output)
        .replace("<输入文件>", self.input)
        .replace("<输出文件>", self.output)
    }
}

struct DerivedPlaceholders {
    input_without_extension: String,
    input_path_only: String,
    input_file_name: String,
    input_name_without_extension: String,
    escaped_without_extension: String,
    escaped_path: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_argv_agree_on_quoted_paths() {
        let mut writer = ArgWriter::new();
        writer.push("-i");
        writer.push(quote_windows("/videos/输入 测试.mp4"));
        writer.push("-metadata");
        writer.push(quote_windows("title=一个 \"引号\" 值"));
        writer.push("<输入文件>");
        let command = writer.finish();

        assert_eq!(
            command.display,
            "-i \"/videos/输入 测试.mp4\" -metadata \"title=一个 \\\"引号\\\" 值\" <输入文件>"
        );
        assert_eq!(
            command.argv,
            vec![
                "-i",
                "/videos/输入 测试.mp4",
                "-metadata",
                "title=一个 \"引号\" 值",
                "<输入文件>",
            ]
        );
        // display 再切分应幂等
        let reparsed = tokenize_windows(&command.display).expect("切分 display");
        assert_eq!(reparsed, command.argv);
    }

    #[test]
    fn placeholders_replace_in_3fui_order() {
        let placeholders = Placeholders {
            input: "C:\\videos\\输入 测试.mp4",
            output: "C:\\outputs\\输出 测试.mkv",
            duration: "123.456",
            preview: false,
        };
        let text = "<\\InputFileWithOutExtension>|<\\InputFilePath>|<InputFileWithOutExtension>|<InputFileNameWithOutExtension>|<InputFilePath>|<InputFileName>|<InputFile>|<OutputFile>|<输入文件>|<输出文件>|<媒体总时长>";
        assert_eq!(
            placeholders.apply(text),
            "C\\:\\\\videos\\\\输入 测试|C\\:\\\\videos|C:\\videos\\输入 测试|输入 测试|C:\\videos|输入 测试.mp4|C:\\videos\\输入 测试.mp4|C:\\outputs\\输出 测试.mkv|C:\\videos\\输入 测试.mp4|C:\\outputs\\输出 测试.mkv|<媒体总时长>"
        );

        // 预览模式：文件派生占位符保留字面量（仅整文件/输出/时长替换）
        let preview = Placeholders {
            input: "<输入文件>",
            output: "<输出文件>",
            duration: "",
            preview: true,
        };
        assert_eq!(
            preview.apply("<InputFileName>|<InputFile>|<OutputFile>"),
            "<InputFileName>|<输入文件>|<输出文件>"
        );
    }

    #[test]
    fn tokenize_windows_roundtrip() {
        assert_eq!(
            tokenize_windows(r#"a "b c" d"#).expect("切分"),
            vec!["a", "b c", "d"]
        );
        // 引号内 `\"` 表示字面引号；反斜杠不再二次转义
        assert_eq!(
            tokenize_windows(r#""a\"b" c"#).expect("切分"),
            vec!["a\"b", "c"]
        );
        // 空双引号保留空参数（Windows 行为）
        assert_eq!(tokenize_windows(r#""""#).expect("空参数"), vec![""]);
        // 未闭合引号 → 明确错误
        assert!(matches!(
            tokenize_windows("\"unterminated"),
            Err(CommandError::UnterminatedQuote(_))
        ));
        // 3FUI 占位符整体一个 token
        assert_eq!(
            tokenize_windows("<输入文件>").expect("占位符"),
            vec!["<输入文件>"]
        );
        assert_eq!(tokenize_windows("   ").expect("空白"), Vec::<String>::new());
    }

    #[test]
    fn arg_writer_raw_join_and_blank_filtering() {
        let mut writer = ArgWriter::new();
        writer.push("");
        writer.push("-hide_banner");
        writer.raw_join([" -y ", "", "<输入文件>"]);
        let command = writer.finish();
        assert_eq!(command.display, "-hide_banner -y <输入文件>");
        assert_eq!(command.argv, vec!["-hide_banner", "-y", "<输入文件>"]);
    }
}
