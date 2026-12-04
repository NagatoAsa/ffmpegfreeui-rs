//! 路径与命名辅助（Task 8）。
//!
//! 3FUI 的预设与输出路径可能来自 Windows（`\`）或 Linux（`/`），本模块所有函数
//! 保持调用方传入的分隔符风格（与 3FUI `保持分隔符` 系列一致），不强制统一。

/// 最后一个路径分隔符（`/` 或 `\`）的字符索引。
pub fn last_separator_index(value: &str) -> Option<usize> {
    value.rfind(['/', '\\'])
}

/// 取目录部分（保持分隔符风格）；无分隔符返回空串。
pub fn directory_keep_separator(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    match last_separator_index(value) {
        None => String::new(),
        Some(0) => value[..1].to_owned(),
        Some(index) => value[..index].to_owned(),
    }
}

/// 取文件名部分（保持分隔符风格）；以分隔符结尾返回空串。
pub fn file_name_keep_separator(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    match last_separator_index(value) {
        None => value.to_owned(),
        Some(index) if index >= value.len() - 1 => String::new(),
        Some(index) => value[index + 1..].to_owned(),
    }
}

/// 取不含扩展名的文件名部分（保留 `.` 在其他位置；`.hidden` 视为无扩展名）。
pub fn file_name_without_extension_keep_separator(value: &str) -> String {
    let name = file_name_keep_separator(value);
    if name.is_empty() {
        return name;
    }
    match name.rfind('.') {
        Some(0) | None => name,
        Some(index) => name[..index].to_owned(),
    }
}

/// 取不含扩展名的完整路径（保持分隔符风格）。
pub fn without_extension_keep_separator(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let directory = directory_keep_separator(value);
    let name = file_name_without_extension_keep_separator(value);
    if name.is_empty() {
        return String::new();
    }
    join_keep_separator(&directory, &name, value)
}

/// 3FUI `合并路径保持分隔符`：目录与文件名合并，分隔符风格跟随 `style_source`。
pub fn join_keep_separator(directory: &str, file_name: &str, style_source: &str) -> String {
    if directory.is_empty() {
        return file_name.to_owned();
    }
    if file_name.is_empty() {
        return directory.to_owned();
    }
    if directory.ends_with('/') || directory.ends_with('\\') {
        return format!("{directory}{file_name}");
    }
    let separator = if style_source.contains('/') && !style_source.contains('\\') {
        "/"
    } else {
        "\\"
    };
    format!("{directory}{separator}{file_name}")
}

/// 取输出容器后缀（小写、含点）；无扩展名返回空串。
///
/// 兼容 `/` 与 `\` 两种路径风格；目录名中的点不参与判断（如 `C:\a.b\c` → 空）。
pub fn suffix_of(path: &str) -> String {
    let name = file_name_keep_separator(path);
    match name.rfind('.') {
        Some(0) | None => String::new(),
        Some(index) => name[index..].to_lowercase(),
    }
}

/// 把 Windows 非法文件名字符替换为 `_`（与 3FUI `安全文件名` 的字符集一致）。
pub fn sanitize_windows_file_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                ch
            }
        })
        .collect()
}

/// 3FUI `清理二次编码日志文件名`：trim、Windows 非法字符替换为 `_`，空 → `input`。
///
/// 同一规则用于二次编码日志名与帧服务器脚本后缀（`预设命令行核心_v6.vb:282-290`）。
pub fn sanitize_passlog_file_name(value: &str) -> String {
    let sanitized = sanitize_windows_file_name(value.trim());
    if sanitized.is_empty() {
        "input".to_owned()
    } else {
        sanitized
    }
}

/// 3FUI `将路径转换为FFmpeg滤镜接受的格式`（滤镜层路径转义）。
pub fn convert_filter_path(path: &str) -> String {
    if path.is_empty() {
        return path.to_owned();
    }
    if let Some(rest) = path.strip_prefix("\\\\") {
        return format!("\\\\{}", rest.replace('\\', "\\\\"));
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        let drive = &path[..1];
        let rest = &path[2..];
        return format!("{drive}\\:{}", rest.replace('\\', "\\\\"));
    }
    path.replace('\\', "\\\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_separator_path_helpers() {
        assert_eq!(directory_keep_separator("C:\\a\\b\\c.mkv"), "C:\\a\\b");
        assert_eq!(file_name_keep_separator("C:\\a\\b\\c.mkv"), "c.mkv");
        assert_eq!(
            file_name_without_extension_keep_separator("C:\\a\\b\\c.mkv"),
            "c"
        );
        assert_eq!(
            without_extension_keep_separator("C:\\a\\b\\c.mkv"),
            "C:\\a\\b\\c"
        );
        assert_eq!(
            file_name_keep_separator("/videos/输入 测试.mp4"),
            "输入 测试.mp4"
        );
        assert_eq!(
            file_name_without_extension_keep_separator("/videos/输入 测试.mp4"),
            "输入 测试"
        );
        assert_eq!(directory_keep_separator("a.mkv"), "");
        assert_eq!(file_name_keep_separator("C:\\a\\"), "");
        assert_eq!(
            file_name_without_extension_keep_separator(".hidden"),
            ".hidden"
        );
    }

    #[test]
    fn join_keep_separator_uses_source_style() {
        assert_eq!(
            join_keep_separator("C:\\a", "b.mkv", "C:\\a\\c"),
            "C:\\a\\b.mkv"
        );
        assert_eq!(
            join_keep_separator("/videos", "b.mkv", "/videos/c.mkv"),
            "/videos/b.mkv"
        );
        assert_eq!(
            join_keep_separator("C:\\a\\", "b.mkv", "C:\\a\\c"),
            "C:\\a\\b.mkv"
        );
        assert_eq!(join_keep_separator("", "b.mkv", "x"), "b.mkv");
        assert_eq!(join_keep_separator("C:\\a", "", "x"), "C:\\a");
    }

    #[test]
    fn suffix_of_normalizes_container_suffix() {
        assert_eq!(suffix_of("/outputs/输出 测试.MKV"), ".mkv");
        assert_eq!(suffix_of("C:\\out\\a.BsF"), ".bsf");
        assert_eq!(suffix_of("/outputs/no_extension"), "");
        assert_eq!(suffix_of("C:\\a.b\\c"), "");
        assert_eq!(suffix_of(""), "");
    }

    #[test]
    fn sanitize_windows_file_name_replaces_invalid_chars() {
        assert_eq!(
            sanitize_windows_file_name("预设<1>:a/b\\c|d?e*f\"g"),
            "预设_1__a_b_c_d_e_f_g"
        );
        assert_eq!(sanitize_windows_file_name("正常 名称"), "正常 名称");
    }
}
