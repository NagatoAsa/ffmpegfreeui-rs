//! 旧未处理任务缓存（`QueuePendingTasks_v6.json`）清理辅助。
//!
//! v0.11.0 起队列持久化使用 journal v3（见 [`crate::queue::persistence::journal_v3`]）：
//! 旧 pending 缓存**不再读取、写入或迁移**。仅在以下情况删除两个历史位置
//! （`<数据目录>/QueuePendingTasks_v6.json` 与 `<数据目录>/Cache/QueuePendingTasks_v6.json`）：
//! - 成功恢复一个 v3 快照后（引擎 `startup`，即使恢复出空检查点）；
//! - 用户关闭自恢复开关（引擎 `JournalWriter` 禁用路径，设置 UI 接入）。
//!
//! 删除失败只记错误、不阻塞（由调用方记录/提示）。

use std::path::PathBuf;

use crate::settings::DataPaths;

/// 旧 pending 缓存文件名（两处历史位置共用）。
pub const CACHE_FILE_NAME: &str = "QueuePendingTasks_v6.json";

/// 两个历史旧 pending 缓存位置：`<root>/QueuePendingTasks_v6.json` 与
/// `<root>/Cache/QueuePendingTasks_v6.json`。
pub fn legacy_pending_cache_paths(data: &DataPaths) -> [PathBuf; 2] {
    let queue_path = crate::queue::persistence::queue_file_path(data);
    crate::queue::persistence::journal_v3::legacy_pending_cache_paths(&queue_path)
}

/// 删除两个历史旧 pending 缓存（不存在视为成功）；返回聚合错误（若有）。
pub fn delete_legacy_pending_caches(data: &DataPaths) -> Result<(), String> {
    let queue_path = crate::queue::persistence::queue_file_path(data);
    crate::queue::persistence::journal_v3::delete_legacy_pending_caches(&queue_path)
}
