//! 全局呼出快捷键（Windows `Alt+Shift+Space`）监听句柄。
//!
//! Windows 平台下在独立后台线程 `"landdive-hotkey"` 中注册 Win32 全局热键
//! `MOD_ALT | MOD_SHIFT | MOD_NOREPEAT + VK_SPACE`，触发时执行回调（通常发送
//! `BarEvent::Activate` 呼出并聚焦控制栏）；若热键被其他软件占用则记录告警并优雅降级，
//! 绝不崩溃。`stop()` / `Drop` 通过 `PostThreadMessageW(tid, WM_QUIT, 0, 0)` 安全注销并
//! 带超时回收线程，避免退出阶段死锁。非 Windows 平台提供零开销 no-op 存根。

use std::sync::Arc;

/// 热键触发回调类型。
pub type HotkeyCallback = Arc<dyn Fn() + Send + Sync>;

#[cfg(windows)]
mod imp {
    use std::{
        mem::zeroed,
        ptr,
        sync::{Arc, Condvar, Mutex, mpsc},
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    use windows_sys::Win32::{
        System::Threading::GetCurrentThreadId,
        UI::{
            Input::KeyboardAndMouse::{
                MOD_ALT, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, UnregisterHotKey, VK_SPACE,
            },
            WindowsAndMessaging::{
                GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_HOTKEY,
                WM_QUIT,
            },
        },
    };

    use super::HotkeyCallback;

    const HOTKEY_ID: i32 = 0x4C44;
    const STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
    const STOP_TIMEOUT: Duration = Duration::from_millis(600);

    struct ActiveHotkey {
        tid: u32,
        done: Arc<(Mutex<bool>, Condvar)>,
        thread: Option<JoinHandle<()>>,
    }

    pub struct GlobalHotkeyHandle {
        inner: Option<ActiveHotkey>,
    }

    impl std::fmt::Debug for GlobalHotkeyHandle {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("GlobalHotkeyHandle")
                .field("active", &self.inner.is_some())
                .finish()
        }
    }

    impl GlobalHotkeyHandle {
        /// 启动默认全局呼出热键 `Alt+Shift+Space` 监听线程。
        pub fn start(on_trigger: HotkeyCallback) -> Self {
            Self::start_with_binding(
                MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
                u32::from(VK_SPACE),
                "Alt+Shift+Space",
                on_trigger,
            )
        }

        /// 创建一个未注册任何热键的空句柄（用于禁用全局热键或无头测试）。
        pub fn disabled() -> Self {
            Self { inner: None }
        }

        /// 是否成功注册了全局快捷键并正在监听。
        pub fn is_active(&self) -> bool {
            self.inner.is_some()
        }

        /// 安全注销热键并退出监听线程（幂等，带超时防阻塞，绝不死锁）。
        pub fn stop(&mut self) {
            let Some(mut active) = self.inner.take() else {
                return;
            };
            unsafe {
                if PostThreadMessageW(active.tid, WM_QUIT, 0, 0) == 0 {
                    thread::sleep(Duration::from_millis(10));
                    let _ = PostThreadMessageW(active.tid, WM_QUIT, 0, 0);
                }
            }

            let (lock, cv) = &*active.done;
            let deadline = Instant::now() + STOP_TIMEOUT;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (next_guard, wait_res) = cv
                    .wait_timeout(finished, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                finished = next_guard;
                if wait_res.timed_out() {
                    break;
                }
            }
            let thread_exited = *finished;
            drop(finished);

            if thread_exited && let Some(handle) = active.thread.take() {
                let _ = handle.join();
            } else if !thread_exited {
                crate::output::append_runtime_log(
                    "HOTKEY",
                    "Global hotkey listener stop timed out; detaching thread cleanly",
                );
            }
        }

        pub(crate) fn start_with_binding(
            modifiers: u32,
            vk: u32,
            label: &'static str,
            on_trigger: HotkeyCallback,
        ) -> Self {
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<u32>>(1);
            let done = Arc::new((Mutex::new(false), Condvar::new()));
            let done_bg = Arc::clone(&done);

            let spawned = thread::Builder::new()
                .name("landdive-hotkey".into())
                .spawn(move || {
                    struct ExitSignal(Arc<(Mutex<bool>, Condvar)>);
                    impl Drop for ExitSignal {
                        fn drop(&mut self) {
                            let (lock, cv) = &*self.0;
                            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                            *finished = true;
                            cv.notify_all();
                        }
                    }
                    let _signal = ExitSignal(done_bg);

                    unsafe {
                        // 先强制创建当前线程 Win32 消息队列，确保 PostThreadMessageW 不会失败。
                        let mut msg: MSG = zeroed();
                        let _ = PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_NOREMOVE);

                        if RegisterHotKey(ptr::null_mut(), HOTKEY_ID, modifiers, vk) == 0 {
                            let err = std::io::Error::last_os_error();
                            crate::output::append_runtime_log(
                                "HOTKEY",
                                &format!(
                                    "RegisterHotKey({label}) failed (possibly occupied by another app): {err}"
                                ),
                            );
                            let _ = ready_tx.send(None);
                            return;
                        }

                        let tid = GetCurrentThreadId();
                        crate::output::append_runtime_log(
                            "HOTKEY",
                            &format!("Registered global hotkey {label} (tid={tid})"),
                        );
                        let _ = ready_tx.send(Some(tid));

                        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                            if msg.message == WM_HOTKEY && msg.wParam as i32 == HOTKEY_ID {
                                on_trigger();
                            }
                        }

                        let _ = UnregisterHotKey(ptr::null_mut(), HOTKEY_ID);
                        crate::output::append_runtime_log(
                            "HOTKEY",
                            &format!("Unregistered global hotkey {label}"),
                        );
                    }
                });

            let handle = match spawned {
                Ok(h) => h,
                Err(err) => {
                    crate::output::append_runtime_log(
                        "HOTKEY",
                        &format!("Failed to spawn landdive-hotkey thread: {err}"),
                    );
                    return Self::disabled();
                }
            };

            match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
                Ok(Some(tid)) => Self {
                    inner: Some(ActiveHotkey {
                        tid,
                        done,
                        thread: Some(handle),
                    }),
                },
                Ok(None) => {
                    let _ = handle.join();
                    Self::disabled()
                }
                Err(_) => {
                    crate::output::append_runtime_log(
                        "HOTKEY",
                        "Timed out waiting for landdive-hotkey startup handshake",
                    );
                    Self::disabled()
                }
            }
        }
    }

    impl Drop for GlobalHotkeyHandle {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::HotkeyCallback;

    #[derive(Debug, Default)]
    pub struct GlobalHotkeyHandle;

    impl GlobalHotkeyHandle {
        pub fn start(_on_trigger: HotkeyCallback) -> Self {
            Self
        }

        pub fn disabled() -> Self {
            Self
        }

        pub fn is_active(&self) -> bool {
            false
        }

        pub fn stop(&mut self) {}
    }
}

pub use imp::GlobalHotkeyHandle;

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    #[test]
    fn disabled_handle_is_inactive_and_stop_is_idempotent() {
        let mut handle = GlobalHotkeyHandle::disabled();
        assert!(!handle.is_active());
        handle.stop();
        handle.stop();
        assert!(!handle.is_active());
    }

    #[cfg(windows)]
    #[test]
    fn windows_hotkey_lifecycle_starts_stops_and_degrades_cleanly_on_conflict() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_F24,
        };

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = Arc::clone(&hits);
        let cb: HotkeyCallback = Arc::new(move || {
            hits_cb.fetch_add(1, Ordering::Relaxed);
        });

        // 使用极冷门组合键 Ctrl+Alt+Shift+F24 测试真实注册、冲突优雅降级与安全注销退出，
        // 避免干扰用户正在使用的 Alt+Shift+Space。
        let modifiers = MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT;
        let vk = u32::from(VK_F24);

        let mut first =
            GlobalHotkeyHandle::start_with_binding(modifiers, vk, "Ctrl+Alt+Shift+F24", cb.clone());
        let first_active = first.is_active();

        if first_active {
            // 同键二次注册必须优雅降级返回 inactive，绝不 panic。
            let second = GlobalHotkeyHandle::start_with_binding(
                modifiers,
                vk,
                "Ctrl+Alt+Shift+F24-dup",
                cb.clone(),
            );
            assert!(!second.is_active());
            drop(second);
        }

        // stop() 后幂等且状态变为 inactive，并且线程安全退出不死锁。
        first.stop();
        assert!(!first.is_active());
        first.stop();

        if first_active {
            // 注销后应可重新注册成功，并在 Drop 时自动注销退出。
            let third = GlobalHotkeyHandle::start_with_binding(
                modifiers,
                vk,
                "Ctrl+Alt+Shift+F24-rebind",
                cb,
            );
            assert!(third.is_active());
            drop(third);
        }
        assert_eq!(hits.load(Ordering::Relaxed), 0);
    }
}
