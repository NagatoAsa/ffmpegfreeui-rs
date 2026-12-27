//! 共享组合控件：只依赖 `theme`/`widgets`/`highlight` 与 core 语义数据，不持有全局可变状态。
//!
//! - [`badge`]：语义状态徽标（复用 `widgets::chip` 视觉）；
//! - [`menu`]：上下文菜单项/勾选项/分隔线；
//! - [`overview`]：参数总览唯一渲染器（行号、类别前缀、警告行、20px 行距、CJK 换行）。

pub mod badge;
pub mod menu;
pub mod notice;
pub mod output_area;
pub mod overview;
pub mod settings;
