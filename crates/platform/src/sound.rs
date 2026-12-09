//! 系统提示音（Windows：`PlaySoundW` 别名；其它平台由调用方使用桌面音效文件）。
//!
//! 不 spawn 子进程；异步播放，失败静默。

/// 播放队列完成/失败提示音。
///
/// Windows 使用系统事件别名 `SystemAsterisk` / `SystemHand`；
/// 其它平台为空操作（Linux 调用方仍走 paplay/aplay 路径）。
pub fn play_completion(has_error: bool) {
    #[cfg(windows)]
    {
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn PlaySoundW(sound: *const u16, module: *mut core::ffi::c_void, flags: u32) -> i32;
        }

        const SND_ALIAS: u32 = 0x0001_0000;
        const SND_ASYNC: u32 = 0x0001;
        const SND_NODEFAULT: u32 = 0x0002;

        let alias: Vec<u16> = (if has_error {
            "SystemHand"
        } else {
            "SystemAsterisk"
        })
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
        // SAFETY: alias 以 NUL 结尾且调用期间存活；异步播放，不等待/不释放。
        unsafe {
            let _ = PlaySoundW(
                alias.as_ptr(),
                std::ptr::null_mut(),
                SND_ALIAS | SND_ASYNC | SND_NODEFAULT,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = has_error;
    }
}
