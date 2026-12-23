//! Native Windows caption-drag handoff for the borderless control bar.
//!
//! Why this exists instead of relying solely on `ViewportCommand::StartDrag`:
//! - `egui-winit` drops `ViewportCommand::StartDrag` whenever `window.has_focus()`
//!   is false, which breaks dragging the borderless bar from an unfocused state.
//! - `winit` 0.30.13's `Window::drag_window()` passes `&points as *const _ as LPARAM`
//!   instead of packed signed 16-bit screen coordinates and never resets its
//!   `dragging` flag if `WM_EXITSIZEMOVE` does not fire.
//!
//! Because posting `WM_NCLBUTTONDOWN(HTCAPTION, ...)` directly bypasses `winit`'s
//! internal `dragging` flag, `winit` will not post a synthetic `WM_LBUTTONUP` on
//! `WM_EXITSIZEMOVE`, leaving `egui` permanently stuck with the primary button
//! pressed. This controller installs a `SetWindowSubclass` hook that tracks the
//! native move lifecycle, guards against duplicate triggers, swallows stale
//! `WM_NCLBUTTONDOWN` messages cancelled by an early `WM_LBUTTONUP`, and
//! synthesizes a cursor-primed `WM_LBUTTONUP` when the move ends.

use std::sync::atomic::{AtomicU8, Ordering};

#[cfg(windows)]
use std::{
    num::NonZeroIsize,
    sync::{Arc, atomic::AtomicPtr},
};

#[cfg(windows)]
use super::NativeDragOutcome;

#[cfg(windows)]
const DRAG_SUBCLASS_ID: usize = 0x4646_4452; // "FFDR"

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum CaptionDragPhase {
    /// No native caption move is in flight.
    Idle = 0,
    /// Posted `WM_NCLBUTTONDOWN(HTCAPTION)` and waiting for Windows to process it.
    Pending = 1,
    /// Primary release or cancel arrived while `Pending` before our posted
    /// `WM_NCLBUTTONDOWN(HTCAPTION)` was dequeued; swallow that single stale message.
    Cancelling = 2,
    /// Windows entered the modal size/move loop (`WM_ENTERSIZEMOVE`) for our drag.
    InSizeMove = 3,
    /// The window received `WM_NCDESTROY`; never start drags or post messages again.
    Destroyed = 4,
}

impl CaptionDragPhase {
    fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Idle,
            1 => Self::Pending,
            2 => Self::Cancelling,
            3 => Self::InSizeMove,
            _ => Self::Destroyed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptionDragBegin {
    Proceed,
    AlreadyActive,
    Destroyed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NcLButtonDownAction {
    /// Forward to `DefSubclassProc` without modifying drag state.
    PassThrough,
    /// Swallow our own stale `WM_NCLBUTTONDOWN(HTCAPTION)` after an earlier release/cancel.
    Swallow,
    /// Forward to `DefSubclassProc`, then call `on_nclbutton_down_caption_post`.
    TrackThroughDefProc,
}

/// Lock-free state machine shared between `BarApp` and the Win32 subclass proc.
///
/// Using atomics avoids mutex deadlocks when `DefSubclassProc` synchronously
/// re-enters the subclass callback with nested `WM_ENTERSIZEMOVE`,
/// `WM_EXITSIZEMOVE`, `WM_CANCELMODE`, or `WM_NCDESTROY` messages.
pub(super) struct CaptionDragState {
    phase: AtomicU8,
    #[cfg(windows)]
    subclass_ref: AtomicPtr<Self>,
}

impl CaptionDragState {
    pub(super) fn new() -> Self {
        Self {
            phase: AtomicU8::new(CaptionDragPhase::Idle as u8),
            #[cfg(windows)]
            subclass_ref: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    pub(super) fn phase(&self) -> CaptionDragPhase {
        CaptionDragPhase::from_u8(self.phase.load(Ordering::Acquire))
    }

    pub(super) fn begin_drag(&self) -> CaptionDragBegin {
        match self.phase.compare_exchange(
            CaptionDragPhase::Idle as u8,
            CaptionDragPhase::Pending as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => CaptionDragBegin::Proceed,
            Err(current) => match CaptionDragPhase::from_u8(current) {
                CaptionDragPhase::Destroyed => CaptionDragBegin::Destroyed,
                CaptionDragPhase::Idle
                | CaptionDragPhase::Pending
                | CaptionDragPhase::Cancelling
                | CaptionDragPhase::InSizeMove => CaptionDragBegin::AlreadyActive,
            },
        }
    }

    /// Roll back a `begin_drag()` call when `PostMessageW` failed so no
    /// `WM_NCLBUTTONDOWN` was ever queued.
    pub(super) fn rollback_pending(&self) {
        let mut current = self.phase.load(Ordering::Acquire);
        loop {
            match CaptionDragPhase::from_u8(current) {
                CaptionDragPhase::Pending | CaptionDragPhase::Cancelling => {
                    match self.phase.compare_exchange_weak(
                        current,
                        CaptionDragPhase::Idle as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return,
                        Err(actual) => current = actual,
                    }
                }
                CaptionDragPhase::Idle
                | CaptionDragPhase::InSizeMove
                | CaptionDragPhase::Destroyed => return,
            }
        }
    }

    /// Record a real `WM_LBUTTONUP` reaching the window proc.
    ///
    /// If our drag is still `Pending` (the user released the button before our
    /// posted `WM_NCLBUTTONDOWN` was dequeued), mark it `Cancelling` so we
    /// swallow that single stale `WM_NCLBUTTONDOWN(HTCAPTION)` when it arrives.
    pub(super) fn on_lbutton_up(&self) {
        let _ = self.phase.compare_exchange(
            CaptionDragPhase::Pending as u8,
            CaptionDragPhase::Cancelling as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Record `WM_CANCELMODE`. Returns `true` if the caller should synthesize a
    /// primary release because a pending drag was cancelled before `WM_LBUTTONUP`.
    pub(super) fn on_cancel_mode(&self) -> bool {
        self.phase
            .compare_exchange(
                CaptionDragPhase::Pending as u8,
                CaptionDragPhase::Cancelling as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(super) fn on_nclbutton_down_caption_pre(&self) -> NcLButtonDownAction {
        match self.phase() {
            CaptionDragPhase::Cancelling => {
                if self
                    .phase
                    .compare_exchange(
                        CaptionDragPhase::Cancelling as u8,
                        CaptionDragPhase::Idle as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    NcLButtonDownAction::Swallow
                } else {
                    NcLButtonDownAction::PassThrough
                }
            }
            CaptionDragPhase::Pending => NcLButtonDownAction::TrackThroughDefProc,
            CaptionDragPhase::Idle | CaptionDragPhase::InSizeMove | CaptionDragPhase::Destroyed => {
                NcLButtonDownAction::PassThrough
            }
        }
    }

    /// Called immediately after `DefSubclassProc` returns from a tracked
    /// `WM_NCLBUTTONDOWN(HTCAPTION)`.
    ///
    /// In a normal drag, `WM_ENTERSIZEMOVE` and `WM_EXITSIZEMOVE` have already
    /// moved the state to `Idle` and synthesized release. If `DefWindowProcW`
    /// short-circuited (for example, the button was released outside after
    /// `ReleaseCapture()` or inside the pre-drag threshold loop without firing
    /// `WM_ENTERSIZEMOVE`/`WM_EXITSIZEMOVE`), this resets to `Idle` and returns
    /// `true` so the caller synthesizes the primary button release.
    pub(super) fn on_nclbutton_down_caption_post(&self) -> bool {
        let mut current = self.phase.load(Ordering::Acquire);
        loop {
            match CaptionDragPhase::from_u8(current) {
                CaptionDragPhase::Pending | CaptionDragPhase::InSizeMove => {
                    match self.phase.compare_exchange_weak(
                        current,
                        CaptionDragPhase::Idle as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return true,
                        Err(actual) => current = actual,
                    }
                }
                CaptionDragPhase::Cancelling => {
                    match self.phase.compare_exchange_weak(
                        current,
                        CaptionDragPhase::Idle as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return false,
                        Err(actual) => current = actual,
                    }
                }
                CaptionDragPhase::Idle | CaptionDragPhase::Destroyed => return false,
            }
        }
    }

    pub(super) fn on_enter_size_move(&self) {
        let _ = self.phase.compare_exchange(
            CaptionDragPhase::Pending as u8,
            CaptionDragPhase::InSizeMove as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Called after `DefSubclassProc` finishes handling `WM_EXITSIZEMOVE`.
    /// Returns `true` when our drag completed and the caller must synthesize
    /// a primary button release for `winit`/`egui`.
    pub(super) fn on_exit_size_move(&self) -> bool {
        self.phase
            .compare_exchange(
                CaptionDragPhase::InSizeMove as u8,
                CaptionDragPhase::Idle as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(super) fn on_nc_destroy(&self) {
        self.phase
            .store(CaptionDragPhase::Destroyed as u8, Ordering::Release);
    }
}

/// Pack signed 16-bit screen coordinates into a Win32 `LPARAM` (`MAKELPARAM`).
///
/// `WM_NCLBUTTONDOWN` carries two signed 16-bit screen coordinates, not a
/// `POINT` pointer. Returns `None` if either coordinate overflows `i16`.
pub(super) fn caption_position(x: i32, y: i32) -> Option<isize> {
    let x = i16::try_from(x).ok()?;
    let y = i16::try_from(y).ok()?;
    Some(pack_lparam_i16(x, y))
}

pub(super) fn pack_lparam_i16(x: i16, y: i16) -> isize {
    (u32::from(x as u16) | (u32::from(y as u16) << 16)) as isize
}

pub(super) fn clamp_i16(value: i32) -> i16 {
    value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

/// Pick an adjacent X coordinate guaranteed to differ from `x` without
/// crossing the client-area boundary, so a priming `WM_MOUSEMOVE` bypasses
/// `winit`'s `last_position` deduplication and restores `egui-winit`'s cached
/// pointer position after `WM_MOUSELEAVE`.
pub(super) fn release_prime_x(x: i16, in_client: bool) -> i16 {
    if in_client {
        if x > 0 { x - 1 } else { x + 1 }
    } else if x < 0 {
        x.checked_sub(1).unwrap_or(x + 1)
    } else {
        x.checked_add(1).unwrap_or(x - 1)
    }
}

#[cfg(windows)]
#[derive(Default)]
pub(super) struct WindowsDragController {
    hwnd: Option<NonZeroIsize>,
    installed: Option<(NonZeroIsize, Arc<CaptionDragState>)>,
}

#[cfg(windows)]
impl WindowsDragController {
    pub(super) fn sync_window_handle(&mut self, frame: &eframe::Frame) {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};

        let next = frame
            .window_handle()
            .ok()
            .and_then(|handle| match handle.as_raw() {
                RawWindowHandle::Win32(window) => Some(window.hwnd),
                _ => None,
            });
        if self.hwnd != next {
            self.detach();
            self.hwnd = next;
        }
    }

    pub(super) fn start_caption_drag(&mut self) -> NativeDragOutcome {
        use windows_sys::Win32::{
            Foundation::{HWND, POINT},
            UI::{
                Input::KeyboardAndMouse::ReleaseCapture,
                WindowsAndMessaging::{GetCursorPos, HTCAPTION, PostMessageW, WM_NCLBUTTONDOWN},
            },
        };

        let Some(raw_hwnd) = self.hwnd else {
            return NativeDragOutcome::Fallback;
        };
        let hwnd = raw_hwnd.get() as HWND;

        let Some(state) = self.ensure_subclass(raw_hwnd) else {
            return NativeDragOutcome::Fallback;
        };

        if state.phase() != CaptionDragPhase::Idle {
            return NativeDragOutcome::AlreadyActive;
        }

        // Query cursor position before mutating drag state so failures leave
        // the state machine untouched and fall back cleanly.
        let mut point = POINT { x: 0, y: 0 };
        // SAFETY: `point` is a valid out-pointer on the stack.
        if unsafe { GetCursorPos(&mut point) } == 0 {
            return NativeDragOutcome::Fallback;
        }
        let Some(position) = caption_position(point.x, point.y) else {
            return NativeDragOutcome::Fallback;
        };

        match state.begin_drag() {
            CaptionDragBegin::Proceed => {}
            CaptionDragBegin::AlreadyActive | CaptionDragBegin::Destroyed => {
                return NativeDragOutcome::AlreadyActive;
            }
        }

        // SAFETY: `hwnd` is owned by the eframe UI thread and guarded by our
        // subclass. Only packed integer screen coordinates are posted.
        let posted = unsafe {
            ReleaseCapture();
            PostMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as usize, position) != 0
        };
        if posted {
            NativeDragOutcome::Started
        } else {
            state.rollback_pending();
            NativeDragOutcome::Fallback
        }
    }

    fn ensure_subclass(&mut self, raw_hwnd: NonZeroIsize) -> Option<Arc<CaptionDragState>> {
        use windows_sys::Win32::{Foundation::HWND, UI::Shell::SetWindowSubclass};

        if let Some((installed_hwnd, state)) = &self.installed
            && *installed_hwnd == raw_hwnd
            && state.phase() != CaptionDragPhase::Destroyed
            && !state.subclass_ref.load(Ordering::Acquire).is_null()
        {
            return Some(Arc::clone(state));
        }

        self.detach();

        let state = Arc::new(CaptionDragState::new());
        let raw_ptr = Arc::into_raw(Arc::clone(&state)) as *mut CaptionDragState;
        state.subclass_ref.store(raw_ptr, Ordering::Release);

        // SAFETY: `raw_hwnd` is the live Win32 HWND owned by the UI thread.
        // Ownership of `raw_ptr` transfers to the subclass registration on
        // success and is reclaimed via `reclaim_subclass_ref` on
        // `RemoveWindowSubclass` (from either `WM_NCDESTROY` or `detach`).
        let installed = unsafe {
            SetWindowSubclass(
                raw_hwnd.get() as HWND,
                Some(drag_subclass_proc),
                DRAG_SUBCLASS_ID,
                raw_ptr as usize,
            ) != 0
        };
        if installed {
            self.installed = Some((raw_hwnd, Arc::clone(&state)));
            Some(state)
        } else {
            // SAFETY: `SetWindowSubclass` failed, so no callback holds `raw_ptr`.
            unsafe { reclaim_subclass_ref(&state) };
            None
        }
    }

    pub(super) fn detach(&mut self) {
        use windows_sys::Win32::{Foundation::HWND, UI::Shell::RemoveWindowSubclass};

        let Some((raw_hwnd, state)) = self.installed.take() else {
            return;
        };
        // Skip calling `RemoveWindowSubclass` on a destroyed HWND if
        // `WM_NCDESTROY` already detached and reclaimed the subclass reference.
        if state.subclass_ref.load(Ordering::Acquire).is_null() {
            return;
        }
        // SAFETY: `raw_hwnd` was subclassed with `drag_subclass_proc` and
        // `DRAG_SUBCLASS_ID`. We only reclaim the raw `Arc` pointer when
        // `RemoveWindowSubclass` confirms it removed our registration.
        unsafe {
            if RemoveWindowSubclass(
                raw_hwnd.get() as HWND,
                Some(drag_subclass_proc),
                DRAG_SUBCLASS_ID,
            ) != 0
            {
                reclaim_subclass_ref(&state);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsDragController {
    fn drop(&mut self) {
        self.detach();
    }
}

#[cfg(windows)]
unsafe fn reclaim_subclass_ref(state: &CaptionDragState) {
    let raw = state
        .subclass_ref
        .swap(std::ptr::null_mut(), Ordering::AcqRel);
    if !raw.is_null() {
        // SAFETY: `raw` was produced by `Arc::into_raw` when installing the
        // subclass, and the atomic `swap(null)` guarantees single reclamation.
        unsafe {
            drop(Arc::from_raw(raw));
        }
    }
}

#[cfg(windows)]
unsafe fn synthesize_primary_release(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::ScreenToClient,
        UI::{
            Controls::WM_MOUSELEAVE,
            WindowsAndMessaging::{
                GetClientRect, GetCursorPos, PostMessageW, WM_LBUTTONUP, WM_MOUSEMOVE,
            },
        },
    };

    let mut cursor = POINT { x: 0, y: 0 };
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `hwnd` is live on the UI thread and `cursor`/`rect` are valid stack out-pointers.
    let (x, y, in_client) = unsafe {
        if GetCursorPos(&mut cursor) != 0 && ScreenToClient(hwnd, &mut cursor) != 0 {
            let in_client = GetClientRect(hwnd, &mut rect) != 0
                && (rect.left..rect.right).contains(&cursor.x)
                && (rect.top..rect.bottom).contains(&cursor.y);
            (clamp_i16(cursor.x), clamp_i16(cursor.y), in_client)
        } else {
            (0, 0, true)
        }
    };

    let prime_x = release_prime_x(x, in_client);
    let prime_lparam = pack_lparam_i16(prime_x, y);
    let cur_lparam = pack_lparam_i16(x, y);

    // Prime `winit` with two distinct `WM_MOUSEMOVE` coordinates before
    // `WM_LBUTTONUP`. A `WM_MOUSELEAVE` arriving during (or queued ahead of)
    // `WM_EXITSIZEMOVE` clears `egui-winit`'s `pointer_pos_in_points` without
    // clearing `winit`'s `last_position`, which would cause `egui-winit` to
    // drop a bare `WM_LBUTTONUP`.
    // SAFETY: `hwnd` is live and only integer values are posted.
    unsafe {
        let _ = PostMessageW(hwnd, WM_MOUSEMOVE, 0, prime_lparam);
        let _ = PostMessageW(hwnd, WM_MOUSEMOVE, 0, cur_lparam);
        let _ = PostMessageW(hwnd, WM_LBUTTONUP, 0, cur_lparam);
        if !in_client {
            let _ = PostMessageW(hwnd, WM_MOUSELEAVE, 0, 0);
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn drag_subclass_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
    uid_subclass: usize,
    dw_ref_data: usize,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass},
        WindowsAndMessaging::{
            HTCAPTION, WM_CANCELMODE, WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE, WM_LBUTTONUP,
            WM_NCDESTROY, WM_NCLBUTTONDOWN,
        },
    };

    let raw = dw_ref_data as *const CaptionDragState;
    if raw.is_null() {
        // SAFETY: forwarding unhandled call directly to the next subclass proc.
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }

    // Hold a strong `Arc` on the stack for the duration of this callback so
    // `state` stays valid across nested `DefSubclassProc` calls even if
    // `WM_NCDESTROY` runs re-entrantly inside a modal move loop and drops the
    // subclass's own reference.
    // SAFETY: `dw_ref_data` holds a live `Arc::into_raw` reference owned by
    // this subclass registration until `RemoveWindowSubclass` succeeds.
    let state = unsafe {
        Arc::increment_strong_count(raw);
        Arc::from_raw(raw)
    };

    if msg == WM_NCDESTROY {
        state.on_nc_destroy();
        // SAFETY: remove the subclass during `WM_NCDESTROY` before forwarding
        // to `DefSubclassProc`, and reclaim its raw `Arc` reference once.
        unsafe {
            if RemoveWindowSubclass(hwnd, Some(drag_subclass_proc), uid_subclass) != 0 {
                reclaim_subclass_ref(&state);
            }
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }
    }

    match msg {
        WM_LBUTTONUP => {
            state.on_lbutton_up();
            // SAFETY: forwarding to the next subclass handler.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        WM_CANCELMODE => {
            let synthesize = state.on_cancel_mode();
            // SAFETY: forwarding to the next subclass handler.
            let res = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            if synthesize && state.phase() != CaptionDragPhase::Destroyed {
                // SAFETY: `hwnd` is still live on the UI thread.
                unsafe { synthesize_primary_release(hwnd) };
            }
            res
        }
        WM_ENTERSIZEMOVE => {
            state.on_enter_size_move();
            // SAFETY: forwarding to the next subclass handler.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        WM_EXITSIZEMOVE => {
            // SAFETY: let `winit` clear `MARKER_IN_SIZE_MOVE` before queuing the release.
            let res = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            if state.on_exit_size_move() {
                // SAFETY: `on_exit_size_move` only returns `true` when moving
                // out of `InSizeMove`, so `hwnd` was not destroyed.
                unsafe { synthesize_primary_release(hwnd) };
            }
            res
        }
        WM_NCLBUTTONDOWN if wparam == HTCAPTION as usize => {
            match state.on_nclbutton_down_caption_pre() {
                NcLButtonDownAction::Swallow => 0,
                NcLButtonDownAction::PassThrough => {
                    // SAFETY: forwarding to the next subclass handler.
                    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
                }
                NcLButtonDownAction::TrackThroughDefProc => {
                    // SAFETY: `state` is pinned alive by our stack `Arc` across
                    // the modal loop, including re-entrant `WM_NCDESTROY`.
                    let res = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                    if state.on_nclbutton_down_caption_post() {
                        // SAFETY: `on_nclbutton_down_caption_post` returns
                        // `false` if `WM_NCDESTROY` ran.
                        unsafe { synthesize_primary_release(hwnd) };
                    }
                    res
                }
            }
        }
        _ => {
            // SAFETY: `WM_MOUSELEAVE` and all other messages pass straight
            // through to `winit`; release synthesis unconditionally primes the
            // cursor position so `egui-winit` never drops `WM_LBUTTONUP`.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_position_preserves_signed_desktop_coordinates() {
        for (x, y) in [
            (0, 0),
            (-1920, 240),
            (3840, -1080),
            (-32768, 32767),
            (32767, -32768),
        ] {
            let packed = caption_position(x, y).unwrap();
            assert_eq!(packed as i16 as i32, x);
            assert_eq!((packed >> 16) as i16 as i32, y);
        }
        assert_eq!(caption_position(32768, 0), None);
        assert_eq!(caption_position(0, -32769), None);
        assert_eq!(caption_position(i32::MAX, i32::MIN), None);
    }

    #[test]
    fn release_prime_x_is_distinct_and_preserves_client_side() {
        for x in [0, 1, 50, i16::MAX] {
            let prime = release_prime_x(x, true);
            assert_ne!(prime, x);
            assert!(prime >= 0);
        }
        for x in [i16::MIN, -20, -1] {
            let prime = release_prime_x(x, false);
            assert_ne!(prime, x);
            assert!(prime < 0);
        }
        for x in [0, 200, i16::MAX] {
            let prime = release_prime_x(x, false);
            assert_ne!(prime, x);
            assert!(prime >= 0);
        }
        assert_eq!(clamp_i16(i32::MAX), i16::MAX);
        assert_eq!(clamp_i16(i32::MIN), i16::MIN);
        assert_eq!(clamp_i16(-123), -123);
    }

    #[test]
    fn normal_drag_synthesizes_release_once_on_exit_size_move() {
        let state = CaptionDragState::new();
        assert_eq!(state.phase(), CaptionDragPhase::Idle);

        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
        assert_eq!(state.phase(), CaptionDragPhase::Pending);

        assert_eq!(
            state.on_nclbutton_down_caption_pre(),
            NcLButtonDownAction::TrackThroughDefProc
        );
        state.on_enter_size_move();
        assert_eq!(state.phase(), CaptionDragPhase::InSizeMove);

        // WM_EXITSIZEMOVE completes the move and requests synthetic release.
        assert!(state.on_exit_size_move());
        assert_eq!(state.phase(), CaptionDragPhase::Idle);

        // Once DefSubclassProc(WM_NCLBUTTONDOWN) unwinds, no duplicate release.
        assert!(!state.on_nclbutton_down_caption_post());
        assert_eq!(state.phase(), CaptionDragPhase::Idle);

        // Subsequent drags work cleanly.
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
    }

    #[test]
    fn reentrancy_guard_blocks_duplicate_triggers_until_idle() {
        let state = CaptionDragState::new();
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
        assert_eq!(state.begin_drag(), CaptionDragBegin::AlreadyActive);

        state.on_enter_size_move();
        assert_eq!(state.begin_drag(), CaptionDragBegin::AlreadyActive);

        assert!(state.on_exit_size_move());
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);

        // Early WM_LBUTTONUP enters Cancelling; still active until stale message is swallowed.
        state.on_lbutton_up();
        assert_eq!(state.phase(), CaptionDragPhase::Cancelling);
        assert_eq!(state.begin_drag(), CaptionDragBegin::AlreadyActive);
        assert_eq!(
            state.on_nclbutton_down_caption_pre(),
            NcLButtonDownAction::Swallow
        );
        assert_eq!(state.phase(), CaptionDragPhase::Idle);
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
    }

    #[test]
    fn post_failure_rollback_restores_idle_without_clobbering_other_phases() {
        let state = CaptionDragState::new();
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
        state.rollback_pending();
        assert_eq!(state.phase(), CaptionDragPhase::Idle);
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);

        // Even if WM_LBUTTONUP raced before PostMessageW failed, rollback still resets to Idle.
        state.on_lbutton_up();
        assert_eq!(state.phase(), CaptionDragPhase::Cancelling);
        state.rollback_pending();
        assert_eq!(state.phase(), CaptionDragPhase::Idle);

        // Rollback must not clobber InSizeMove or Destroyed.
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
        state.on_enter_size_move();
        state.rollback_pending();
        assert_eq!(state.phase(), CaptionDragPhase::InSizeMove);

        state.on_nc_destroy();
        state.rollback_pending();
        assert_eq!(state.phase(), CaptionDragPhase::Destroyed);
    }

    #[test]
    fn early_lbutton_up_swallows_stale_nclbuttondown_without_synthetic_release() {
        let state = CaptionDragState::new();
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);

        // Real WM_LBUTTONUP arrived ahead of our posted WM_NCLBUTTONDOWN.
        state.on_lbutton_up();
        assert_eq!(state.phase(), CaptionDragPhase::Cancelling);

        // Stale WM_NCLBUTTONDOWN(HTCAPTION) is swallowed and resets to Idle.
        assert_eq!(
            state.on_nclbutton_down_caption_pre(),
            NcLButtonDownAction::Swallow
        );
        assert_eq!(state.phase(), CaptionDragPhase::Idle);

        // Unrelated WM_NCLBUTTONDOWN while Idle passes straight through.
        assert_eq!(
            state.on_nclbutton_down_caption_pre(),
            NcLButtonDownAction::PassThrough
        );
    }

    #[test]
    fn short_circuit_nclbuttondown_synthesizes_release_and_resets_idle() {
        // Case 1: DefWindowProcW returns without WM_ENTERSIZEMOVE/WM_EXITSIZEMOVE.
        let state = CaptionDragState::new();
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
        assert_eq!(
            state.on_nclbutton_down_caption_pre(),
            NcLButtonDownAction::TrackThroughDefProc
        );
        assert!(state.on_nclbutton_down_caption_post());
        assert_eq!(state.phase(), CaptionDragPhase::Idle);

        // Case 2: WM_ENTERSIZEMOVE fired, but WM_EXITSIZEMOVE did not before unwind.
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
        assert_eq!(
            state.on_nclbutton_down_caption_pre(),
            NcLButtonDownAction::TrackThroughDefProc
        );
        state.on_enter_size_move();
        assert!(state.on_nclbutton_down_caption_post());
        assert_eq!(state.phase(), CaptionDragPhase::Idle);

        // Case 3: Real WM_LBUTTONUP arrived during DefSubclassProc before WM_ENTERSIZEMOVE.
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
        assert_eq!(
            state.on_nclbutton_down_caption_pre(),
            NcLButtonDownAction::TrackThroughDefProc
        );
        state.on_lbutton_up();
        assert_eq!(state.phase(), CaptionDragPhase::Cancelling);
        assert!(!state.on_nclbutton_down_caption_post());
        assert_eq!(state.phase(), CaptionDragPhase::Idle);
    }

    #[test]
    fn cancel_mode_handles_pending_and_in_size_move() {
        let state = CaptionDragState::new();
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
        assert!(state.on_cancel_mode());
        assert_eq!(state.phase(), CaptionDragPhase::Cancelling);
        assert_eq!(
            state.on_nclbutton_down_caption_pre(),
            NcLButtonDownAction::Swallow
        );
        assert_eq!(state.phase(), CaptionDragPhase::Idle);

        // During InSizeMove, Windows exits the modal loop with WM_EXITSIZEMOVE.
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
        state.on_enter_size_move();
        assert!(!state.on_cancel_mode());
        assert_eq!(state.phase(), CaptionDragPhase::InSizeMove);
        assert!(state.on_exit_size_move());
        assert_eq!(state.phase(), CaptionDragPhase::Idle);
    }

    #[test]
    fn external_size_move_while_idle_does_not_synthesize_release() {
        let state = CaptionDragState::new();
        state.on_enter_size_move();
        assert_eq!(state.phase(), CaptionDragPhase::Idle);
        assert!(!state.on_exit_size_move());
        assert_eq!(state.phase(), CaptionDragPhase::Idle);
        assert!(!state.on_cancel_mode());
        state.on_lbutton_up();
        assert_eq!(state.phase(), CaptionDragPhase::Idle);
    }

    #[test]
    fn nc_destroy_mid_drag_blocks_release_synthesis_and_future_drags() {
        let state = CaptionDragState::new();
        assert_eq!(state.begin_drag(), CaptionDragBegin::Proceed);
        assert_eq!(
            state.on_nclbutton_down_caption_pre(),
            NcLButtonDownAction::TrackThroughDefProc
        );
        state.on_enter_size_move();

        // Simulate re-entrant WM_NCDESTROY inside DefSubclassProc.
        state.on_nc_destroy();
        assert_eq!(state.phase(), CaptionDragPhase::Destroyed);

        // Neither WM_EXITSIZEMOVE nor WM_NCLBUTTONDOWN unwind posts to the dead HWND.
        assert!(!state.on_exit_size_move());
        assert!(!state.on_nclbutton_down_caption_post());
        assert_eq!(state.begin_drag(), CaptionDragBegin::Destroyed);
        assert_eq!(
            state.on_nclbutton_down_caption_pre(),
            NcLButtonDownAction::PassThrough
        );
    }
}
