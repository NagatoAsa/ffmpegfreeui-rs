//! wasm-safe minimal runtime identity helpers.

/// 当前进程号；浏览器没有进程概念，返回 0（仅用于临时文件/ID 的唯一性混合，
/// 不得用于 OS 进程操作；真实进程操作由服务端完成）。
#[cfg(target_arch = "wasm32")]
#[must_use]
pub fn process_id() -> u32 {
    0
}

/// 当前进程号（原生平台）。
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn process_id() -> u32 {
    std::process::id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_id_is_available_on_native() {
        #[cfg(not(target_arch = "wasm32"))]
        assert!(process_id() > 0);
        #[cfg(target_arch = "wasm32")]
        assert_eq!(process_id(), 0);
    }
}
