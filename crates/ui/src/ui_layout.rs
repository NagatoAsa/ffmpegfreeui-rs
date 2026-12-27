//! 窗口几何持久化（`<数据目录>/ui-layout.json`，默认即 `data/ui-layout.json`）。
//!
//! 只做「JSON 文件 ↔ 值」两件事：不依赖 egui 上下文，便于单测；窗口尺寸/位置由
//! [`crate::app`] 在主窗口首帧下发、变化时落盘。
//!
//! 字段：`window_w` / `window_h` 表示**逻辑工作区**（egui 点，与 UI 缩放解耦）；
//! `window_x` / `window_y` 表示外框左上角屏幕坐标，新保存写**物理像素**并带
//! `"window_pos_unit": "physical"` 标记；读取无标记的旧文件时按旧语义（egui 点，当前 ppp）
//! 解释一次，正常保存后升级为物理单位。Wayland 等拿不到外框位置的平台只更新尺寸，
//! 不改写已有 `window_x/y`。
//! 其余字段（如队列表格列宽）用 [`load_raw`] / [`save_raw`] 复用同一文件，
//! 保持「一个布局文件、各模块各写各的键」的语义，互不覆盖。

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// 布局文件名（相对数据目录根 → `data/ui-layout.json`）。
const LAYOUT_FILE_NAME: &str = "ui-layout.json";
/// 尺寸下限（逻辑像素）：低于此值的记录视为脏数据，避免窗口被压成 0×0。
const MIN_WINDOW_W: f32 = 320.0;
/// 高度下限（逻辑像素）。
const MIN_WINDOW_H: f32 = 240.0;
/// 位置单位标记键：新保存的位置为外框左上角物理像素。
const POS_UNIT_KEY: &str = "window_pos_unit";
/// 位置单位标记值：物理像素（缺省/其它值按旧 egui 点解释）。
const POS_UNIT_PHYSICAL: &str = "physical";

/// 布局文件全路径（`root` 是数据目录根，例如 `data/`）。
#[must_use]
pub fn layout_path(root: &Path) -> PathBuf {
    root.join(LAYOUT_FILE_NAME)
}

/// 窗口几何：`w/h` 为逻辑工作区（egui 点）；`x/y` 为外框左上角屏幕坐标，
/// 由 `pos_physical` 标明是物理像素（新格式）还是旧版 egui 点（无标记旧文件）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowLayout {
    /// 客户区宽度（`ViewportCommand::InnerSize` 语义）。
    pub w: f32,
    /// 客户区高度。
    pub h: f32,
    /// 外框左上角屏幕 x。
    pub x: f32,
    /// 外框左上角屏幕 y。
    pub y: f32,
    /// `x/y` 是否为物理像素（新保存）；`false` 表示旧文件的 egui 点语义。
    pub pos_physical: bool,
}

impl WindowLayout {
    /// 尺寸是否可用（非零且达到最小值）；`x/y` 允许为负（多显示器左侧屏）。
    #[must_use]
    pub fn has_usable_size(&self) -> bool {
        self.w >= MIN_WINDOW_W && self.h >= MIN_WINDOW_H
    }
}

/// 读取整个布局对象；文件缺失/损坏/非对象时返回 `None`（调用方按默认值处理）。
///
/// 浏览器端不读写本机布局文件（布局/列宽不跨刷新持久化，仅 egui 内存 + localStorage）。
#[must_use]
pub fn load_raw(root: &Path) -> Option<Map<String, Value>> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = root;
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let text = std::fs::read_to_string(layout_path(root)).ok()?;
        match serde_json::from_str::<Value>(&text).ok()? {
            Value::Object(map) => Some(map),
            _ => None,
        }
    }
}

/// 为合并写入读取已有布局对象（仅桌面持久化）。
///
/// 只有文件不存在才视为空布局（随后原子创建新文件）；文件存在但不可读、JSON 损坏或
/// 根值不是对象时返回错误，调用方不得用新内容覆盖原文件。其它读取错误原样返回。
#[cfg(not(target_arch = "wasm32"))]
fn load_for_update(root: &Path) -> std::io::Result<Option<Map<String, Value>>> {
    let path = layout_path(root);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("布局文件根值不是 JSON 对象：{}", path.display()),
        )),
        Err(error) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("布局文件 JSON 无法解析（{}）：{error}", path.display()),
        )),
    }
}

/// 把单个键写入布局文件（保留其它键）；用于列宽等后续布局字段复用。
///
/// 文件不存在时原子创建；文件存在但不可读、JSON 损坏或根值不是对象时返回错误，
/// 不改动原文件。目录不可写/磁盘满等写入失败也返回错误，由调用方决定是否提示；
/// 本函数不 panic。
pub fn save_raw(root: &Path, key: &str, value: Value) -> std::io::Result<()> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (root, key, value);
        Ok(())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut map = load_for_update(root)?.unwrap_or_default();
        map.insert(key.to_owned(), value);
        write_object(root, &map)
    }
}

/// 读取窗口几何；文件缺失、字段缺失或数值不可用时返回 `None`。
#[must_use]
pub fn load(root: &Path) -> Option<WindowLayout> {
    let map = load_raw(root)?;
    let layout = WindowLayout {
        w: map.get("window_w")?.as_f64()? as f32,
        h: map.get("window_h")?.as_f64()? as f32,
        x: map.get("window_x")?.as_f64()? as f32,
        y: map.get("window_y")?.as_f64()? as f32,
        pos_physical: map
            .get(POS_UNIT_KEY)
            .and_then(Value::as_str)
            .is_some_and(|unit| unit == POS_UNIT_PHYSICAL),
    };
    let finite = [layout.w, layout.h, layout.x, layout.y]
        .iter()
        .all(|value| value.is_finite());
    (finite && layout.has_usable_size()).then_some(layout)
}

/// 写窗口尺寸（必填，逻辑工作区）与位置（可选；单位为外框左上角物理像素）。
///
/// 与 [`load_raw`] 合并写回：不覆盖同一文件里的其它布局键。已有文件损坏或不可读时
/// 返回错误并保留原文件，只有文件不存在才创建新布局。`pos` 为 `None`（Wayland 等拿不到
/// 外框位置）时只更新尺寸，不改写已有 `window_x/y` 及其单位标记。
pub fn save_window(root: &Path, size: (f32, f32), pos: Option<(f32, f32)>) -> std::io::Result<()> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (root, size, pos);
        Ok(())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let (w, h) = size;
        if !w.is_finite() || !h.is_finite() || w < MIN_WINDOW_W || h < MIN_WINDOW_H {
            return Ok(());
        }
        let mut map = load_for_update(root)?.unwrap_or_default();
        map.insert("window_w".to_owned(), Value::from(f64::from(w)));
        map.insert("window_h".to_owned(), Value::from(f64::from(h)));
        if let Some((x, y)) = pos
            && x.is_finite()
            && y.is_finite()
        {
            map.insert("window_x".to_owned(), Value::from(f64::from(x)));
            map.insert("window_y".to_owned(), Value::from(f64::from(y)));
            map.insert(POS_UNIT_KEY.to_owned(), Value::from(POS_UNIT_PHYSICAL));
        }
        write_object(root, &map)
    }
}

/// 原子写布局对象：先写 `ui-layout.json.tmp` 再改名替换，避免半截 JSON（仅桌面持久化）。
#[cfg(not(target_arch = "wasm32"))]
fn write_object(root: &Path, map: &Map<String, Value>) -> std::io::Result<()> {
    let path = layout_path(root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text =
        serde_json::to_string_pretty(&Value::Object(map.clone())).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text.as_bytes())?;
    match std::fs::rename(&tmp, &path) {
        Ok(()) => Ok(()),
        Err(error) => {
            // 改名失败时清理临时文件，避免残留（原文件保持不变）。
            let _ = std::fs::remove_file(&tmp);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个用例独立临时目录（进程内唯一，避免并发测试互相覆盖）。
    fn temp_root(tag: &str) -> PathBuf {
        let mut root = std::env::temp_dir();
        root.push(format!(
            "ffmpegfreeui-rs-ui-layout-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn missing_file_loads_as_none() {
        let root = temp_root("missing");
        assert!(load(&root).is_none());
        assert!(load_raw(&root).is_none());
    }

    #[test]
    fn save_window_roundtrips_size_and_position() {
        let root = temp_root("roundtrip");
        save_window(&root, (1184.0, 661.0), Some((120.0, 80.0))).expect("写入成功");
        let layout = load(&root).expect("回读成功");
        assert!((layout.w - 1184.0).abs() < f32::EPSILON);
        assert!((layout.h - 661.0).abs() < f32::EPSILON);
        assert!((layout.x - 120.0).abs() < f32::EPSILON);
        assert!((layout.y - 80.0).abs() < f32::EPSILON);
        // 只更新尺寸时位置保持上次写入值。
        save_window(&root, (1280.0, 720.0), None).expect("写入成功");
        let layout = load(&root).expect("回读成功");
        assert!((layout.w - 1280.0).abs() < f32::EPSILON);
        assert!((layout.x - 120.0).abs() < f32::EPSILON);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corrupt_file_is_not_overwritten_and_tiny_size_is_ignored() {
        let corrupt_root = temp_root("corrupt");
        std::fs::create_dir_all(&corrupt_root).expect("创建目录");
        let corrupt_path = layout_path(&corrupt_root);
        std::fs::write(&corrupt_path, b"{ not json").expect("写脏数据");
        assert!(load(&corrupt_root).is_none(), "损坏文件必须降级为默认布局");
        assert!(load_raw(&corrupt_root).is_none());
        let error = save_window(&corrupt_root, (1184.0, 661.0), Some((0.0, 0.0)))
            .expect_err("损坏布局必须拒绝覆盖");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            std::fs::read(&corrupt_path).expect("读取原损坏文件"),
            b"{ not json",
            "写入失败时原文件字节必须保持不变"
        );
        let _ = std::fs::remove_dir_all(corrupt_root);

        let root = temp_root("tiny");
        save_window(&root, (1184.0, 661.0), Some((0.0, 0.0))).expect("新文件写入成功");
        assert!(load(&root).is_some());
        // 过小尺寸被拒绝，不污染已有记录。
        save_window(&root, (10.0, 10.0), None).expect("忽略过小尺寸");
        let layout = load(&root).expect("回读成功");
        assert!((layout.w - 1184.0).abs() < f32::EPSILON);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn saves_refuse_invalid_non_object_and_unreadable_layouts() {
        for (tag, contents) in [
            ("invalid-json", &b"{ not json"[..]),
            ("non-object", &b"[]"[..]),
            ("null", &b"null"[..]),
            ("invalid-utf8", &[0xff, 0xfe, 0xfd][..]),
        ] {
            let root = temp_root(tag);
            std::fs::create_dir_all(&root).expect("创建目录");
            let path = layout_path(&root);
            std::fs::write(&path, contents).expect("写损坏或非对象布局");
            for result in [
                save_raw(&root, "queue_column_widths", Value::from(320.0)),
                save_window(&root, (1184.0, 661.0), Some((0.0, 0.0))),
            ] {
                let error = result.expect_err("已有布局不可安全合并时必须拒绝覆盖");
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{tag}");
                assert_eq!(std::fs::read(&path).expect("读取原布局"), contents, "{tag}");
                assert!(
                    !path.with_extension("json.tmp").exists(),
                    "{tag}：拒绝覆盖时不应写临时文件"
                );
            }
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn save_raw_preserves_other_layout_keys() {
        let root = temp_root("raw");
        save_window(&root, (1184.0, 661.0), Some((10.0, 20.0))).expect("写入成功");
        save_raw(&root, "queue_name_column_width", Value::from(320.0)).expect("写入成功");
        let map = load_raw(&root).expect("回读成功");
        assert_eq!(
            map.get("queue_name_column_width").and_then(Value::as_f64),
            Some(320.0)
        );
        assert!(map.contains_key("window_w"), "列宽写入不得清掉窗口字段");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn saved_position_is_physical_and_legacy_position_stays_logical() {
        let root = temp_root("pos-units");
        save_window(&root, (1184.0, 661.0), Some((250.0, 140.0))).expect("写入成功");
        let map = load_raw(&root).expect("回读原始对象");
        assert_eq!(
            map.get(POS_UNIT_KEY).and_then(Value::as_str),
            Some(POS_UNIT_PHYSICAL),
            "新保存位置必须带物理单位标记"
        );
        let layout = load(&root).expect("回读成功");
        assert!(layout.pos_physical);
        assert!((layout.x - 250.0).abs() < f32::EPSILON);
        assert!((layout.y - 140.0).abs() < f32::EPSILON);

        // 无标记的旧文件按旧语义（egui 点）解释一次，不丢 x/y。
        let legacy_root = temp_root("pos-legacy");
        std::fs::create_dir_all(&legacy_root).expect("创建目录");
        std::fs::write(
            layout_path(&legacy_root),
            br#"{"window_w":1184.0,"window_h":661.0,"window_x":100.0,"window_y":50.0}"#,
        )
        .expect("写旧格式布局");
        let legacy = load(&legacy_root).expect("旧布局应可读");
        assert!(!legacy.pos_physical, "旧文件位置是 egui 点而非物理像素");
        assert!((legacy.x - 100.0).abs() < f32::EPSILON);
        assert!((legacy.y - 50.0).abs() < f32::EPSILON);
        // 只更新尺寸（拿不到位置）不升级/不改写旧位置与标记。
        save_window(&legacy_root, (1280.0, 720.0), None).expect("写入成功");
        let map = load_raw(&legacy_root).expect("回读原始对象");
        assert_eq!(map.get("window_x").and_then(Value::as_f64), Some(100.0));
        assert_eq!(map.get("window_y").and_then(Value::as_f64), Some(50.0));
        assert!(!map.contains_key(POS_UNIT_KEY));
        let legacy_after = load(&legacy_root).expect("回读成功");
        assert!(!legacy_after.pos_physical);
        // 正常取得位置后保存才升级为物理单位。
        save_window(&legacy_root, (1280.0, 720.0), Some((300.0, 200.0))).expect("写入成功");
        let upgraded = load(&legacy_root).expect("回读成功");
        assert!(upgraded.pos_physical);
        assert!((upgraded.x - 300.0).abs() < f32::EPSILON);
        assert!((upgraded.y - 200.0).abs() < f32::EPSILON);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(legacy_root);
    }
}
