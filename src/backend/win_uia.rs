//! Windows UI Automation (UIA) foreground window control perception.
//!
//! Runs on a single persistent MTA COM thread (`landdive-uia`) with bounded
//! single-flight dispatch, layered BFS traversal (`TreeScope_Children`), and
//! hard node/depth/time budgets so heavyweight Electron/Chrome/Excel trees
//! never stall the target app or leak worker threads.
//!
//! Privacy rule: any element whose `IsPassword` property is `true` — or cannot
//! be read — or whose `Edit` metadata indicates a password field has its
//! bounding rect recorded in `sensitive_rects` for downstream pixel masking
//! and is skipped along with its entire subtree; `ValuePattern` is never queried.

#[cfg(any(windows, test))]
use std::collections::HashSet;
#[cfg(test)]
use std::collections::VecDeque;
#[cfg(windows)]
use std::time::Duration;

/// Default maximum number of UI elements retained in a snapshot.
pub const DEFAULT_MAX_ELEMENTS: usize = 80;

/// Maximum UTF-8 byte length of [`format_for_prompt`] output.
pub const MAX_PROMPT_BYTES: usize = 4000;

/// Hard timeout for a single UIA foreground snapshot so slow apps never stall the agent.
#[cfg(windows)]
const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(1500);

/// Upper bounds for layered BFS traversal of the UIA tree in one snapshot.
const MAX_WALK_NODES: usize = 600;
const MAX_WALK_DEPTH: usize = 16;

/// Per-snapshot wall-clock budget for BFS expansion inside the UIA worker thread.
#[cfg(windows)]
const WALK_TIME_BUDGET: Duration = Duration::from_millis(650);

/// Process executable names (ASCII lowercase) treated as sensitive security /
/// password manager applications whose screens must be masked or withheld.
const SENSITIVE_PROCESS_NAMES: &[&str] = &[
    "1password.exe",
    "bitwarden.exe",
    "keepass.exe",
    "keepassxc.exe",
    "enpass.exe",
    "dashlane.exe",
    "lastpass.exe",
    "roboform.exe",
];

/// Returns `true` when `process_name` matches a known password manager or
/// sensitive credential vault executable.
pub fn is_sensitive_process(process_name: &str) -> bool {
    let normalized = process_name.trim().to_ascii_lowercase();
    SENSITIVE_PROCESS_NAMES.contains(&normalized.as_str())
}

/// Summary of a single visible UI control mapped to capture screen coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiElementSummary {
    pub index: usize,
    pub control_type: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub center_x: i32,
    pub center_y: i32,
    pub enabled: bool,
    pub focused: bool,
    pub multiline: bool,
}

/// Snapshot of the foreground window and its key visible UI controls.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForegroundUiSnapshot {
    pub window_title: String,
    pub process_name: String,
    pub elements: Vec<UiElementSummary>,
    /// Sensitive rectangles `(left, top, right, bottom)` in target stream coordinates
    /// (password controls or the entire target window for sensitive apps) to mask.
    pub sensitive_rects: Vec<(i32, i32, i32, i32)>,
    /// `true` when the target foreground process hits the sensitive password-manager blacklist.
    pub is_sensitive_app: bool,
}

/// Capture a foreground UI Automation snapshot using explicit physical capture dimensions.
///
/// When `capture_width > 0 && capture_height > 0`, those exact physical dimensions
/// are used for coordinate projection instead of heuristic monitor inference.
/// Returns `None` on non-Windows platforms, when another snapshot is already in flight,
/// on timeout, when no non-self visible window exists, or if UIA fails.
#[cfg(windows)]
pub async fn snapshot_foreground_with_capture(
    screen_width: u32,
    screen_height: u32,
    origin_x: i32,
    origin_y: i32,
    capture_width: u32,
    capture_height: u32,
    max_elements: usize,
) -> Option<ForegroundUiSnapshot> {
    if screen_width == 0 || screen_height == 0 {
        return None;
    }
    let rx = win_impl::dispatch_snapshot(win_impl::SnapshotRequestParams {
        screen_width,
        screen_height,
        origin_x,
        origin_y,
        capture_width,
        capture_height,
        max_elements,
    })?;
    match tokio::time::timeout(SNAPSHOT_TIMEOUT, rx).await {
        Ok(Ok(snapshot)) => snapshot,
        Ok(Err(_)) | Err(_) => None,
    }
}

/// Non-Windows stub: UI Automation is only available on Windows.
#[cfg(not(windows))]
pub async fn snapshot_foreground_with_capture(
    _screen_width: u32,
    _screen_height: u32,
    _origin_x: i32,
    _origin_y: i32,
    _capture_width: u32,
    _capture_height: u32,
    _max_elements: usize,
) -> Option<ForegroundUiSnapshot> {
    None
}

/// Capture a foreground UI Automation snapshot mapped to capture screen coordinates.
///
/// Preserves the legacy 5-argument signature by delegating to
/// [`snapshot_foreground_with_capture`] with `(0, 0)` capture dimensions so physical
/// dimensions fall back to monitor inference.
pub async fn snapshot_foreground(
    screen_width: u32,
    screen_height: u32,
    origin_x: i32,
    origin_y: i32,
    max_elements: usize,
) -> Option<ForegroundUiSnapshot> {
    snapshot_foreground_with_capture(
        screen_width,
        screen_height,
        origin_x,
        origin_y,
        0,
        0,
        max_elements,
    )
    .await
}

/// Format a [`ForegroundUiSnapshot`] into a compact prompt section strictly bounded
/// to at most [`MAX_PROMPT_BYTES`] (4000) UTF-8 bytes.
pub fn format_for_prompt(snapshot: &ForegroundUiSnapshot) -> String {
    let mut out = String::new();
    let title = sanitize_inline(&snapshot.window_title, 120);
    let proc_name = sanitize_inline(&snapshot.process_name, 64);

    let header = if proc_name.is_empty() {
        format!("Foreground Window: \"{title}\"\n")
    } else {
        format!("Foreground Window: \"{title}\" ({proc_name})\n")
    };
    push_bounded(&mut out, &header, MAX_PROMPT_BYTES);

    if snapshot.elements.is_empty() {
        push_bounded(&mut out, "Visible UI Elements: (none)\n", MAX_PROMPT_BYTES);
        return out;
    }

    push_bounded(
        &mut out,
        "Visible UI Elements (screen px, center @ (x,y)):\n",
        MAX_PROMPT_BYTES,
    );

    // Reserve enough room for a truncation notice if we run out of budget.
    const RESERVE_FOR_NOTICE: usize = 48;
    let total = snapshot.elements.len();

    for (pos, el) in snapshot.elements.iter().enumerate() {
        let name = sanitize_inline(&el.name, 72);
        let state = if el.enabled { "" } else { " [disabled]" };
        let line = if name.is_empty() {
            format!(
                "[{}] {} @ ({},{}) rect=({},{},{}x{}){}\n",
                el.index, el.control_type, el.center_x, el.center_y, el.x, el.y, el.w, el.h, state
            )
        } else {
            format!(
                "[{}] {} \"{}\" @ ({},{}) rect=({},{},{}x{}){}\n",
                el.index,
                el.control_type,
                name,
                el.center_x,
                el.center_y,
                el.x,
                el.y,
                el.w,
                el.h,
                state
            )
        };

        let remaining = total - pos;
        let limit = if remaining > 1 {
            MAX_PROMPT_BYTES.saturating_sub(RESERVE_FOR_NOTICE)
        } else {
            MAX_PROMPT_BYTES
        };

        if out.len() + line.len() > limit {
            let notice = format!("... ({remaining} more elements omitted)\n");
            push_bounded(&mut out, &notice, MAX_PROMPT_BYTES);
            break;
        }
        out.push_str(&line);
    }

    out
}

/// Append `segment` into `buf` without exceeding `max_bytes` and never splitting a UTF-8 char.
fn push_bounded(buf: &mut String, segment: &str, max_bytes: usize) {
    let avail = max_bytes.saturating_sub(buf.len());
    if avail == 0 {
        return;
    }
    if segment.len() <= avail {
        buf.push_str(segment);
        return;
    }
    let mut end = avail;
    while end > 0 && !segment.is_char_boundary(end) {
        end -= 1;
    }
    buf.push_str(&segment[..end]);
}

/// Collapse whitespace, strip quotes/control chars, and cap length by char count.
fn sanitize_inline(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::new();
    let mut prev_space = true;
    let mut count = 0usize;
    for ch in raw.chars() {
        let mapped = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else if ch == '"' {
            '\''
        } else {
            ch
        };
        if mapped == ' ' {
            if !prev_space {
                if count >= max_chars {
                    break;
                }
                cleaned.push(' ');
                count += 1;
                prev_space = true;
            }
        } else {
            if count >= max_chars {
                break;
            }
            cleaned.push(mapped);
            count += 1;
            prev_space = false;
        }
    }
    cleaned.trim_end().to_owned()
}

/// Pure representation of a cached UIA node so filtering, privacy, BFS limits,
/// and coordinate projection can be tested deterministically on any OS.
#[cfg(test)]
#[derive(Clone, Debug)]
struct RawUiaNode {
    control_type_id: i32,
    name: String,
    automation_id: String,
    enabled: bool,
    is_password: bool,
    is_offscreen: bool,
    /// Bounding rectangle in physical virtual-desktop pixels: `(left, top, right, bottom)`.
    rect: (i32, i32, i32, i32),
    children: Vec<RawUiaNode>,
}

/// Lock-free single-flight admission gate so concurrent UIA snapshot requests never
/// queue up behind a slow app or spawn extra worker threads.
#[cfg(any(windows, test))]
#[derive(Clone, Default)]
struct SingleFlightGate {
    in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(any(windows, test))]
struct SingleFlightGuard {
    in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(any(windows, test))]
impl Drop for SingleFlightGuard {
    fn drop(&mut self) {
        self.in_flight
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(any(windows, test))]
impl SingleFlightGate {
    fn try_acquire(&self) -> Option<SingleFlightGuard> {
        self.in_flight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .ok()?;
        Some(SingleFlightGuard {
            in_flight: self.in_flight.clone(),
        })
    }
}

/// Map UIA `ControlTypeId` to `(label, is_interactive, allow_unnamed)`.
/// Returns `None` for structural containers whose children should still be traversed.
#[cfg(any(windows, test))]
fn classify_control_type(id: i32) -> Option<(&'static str, bool, bool)> {
    match id {
        50000 => Some(("Button", true, false)),
        50031 => Some(("SplitButton", true, false)),
        50004 => Some(("Edit", true, true)),
        50030 => Some(("Document", true, true)),
        50011 => Some(("MenuItem", true, false)),
        50019 => Some(("TabItem", true, false)),
        50005 => Some(("Hyperlink", true, false)),
        50007 => Some(("ListItem", true, false)),
        50024 => Some(("TreeItem", true, false)),
        50002 => Some(("CheckBox", true, true)),
        50013 => Some(("RadioButton", true, true)),
        50003 => Some(("ComboBox", true, true)),
        50015 => Some(("Slider", true, true)),
        50029 => Some(("DataItem", true, false)),
        50020 => Some(("Text", false, false)),
        _ => None,
    }
}

/// Detect whether an `Edit` control's name or AutomationId clearly identifies a
/// password/passcode input even if a custom toolkit forgets to set `IsPassword`.
#[cfg(any(windows, test))]
fn looks_like_password_edit(control_type_id: i32, name: &str, automation_id: &str) -> bool {
    if control_type_id != 50004 {
        return false;
    }
    has_password_keyword(name) || has_password_keyword(automation_id)
}

#[cfg(any(windows, test))]
fn has_password_keyword(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    for needle in [
        "password",
        "passwd",
        "passcode",
        "passphrase",
        "pincode",
        "pin code",
        "pin码",
        "密码",
        "口令",
    ] {
        if lower.contains(needle) {
            return true;
        }
    }
    // Check token boundaries for short abbreviations (`pwd`, `pin`) so words like
    // "shipping" or "opinion" never trigger false positives.
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(token, "pwd" | "pin") || token.ends_with("pwd") {
            return true;
        }
    }
    false
}

/// Capture coordinate space mapping physical virtual-desktop coordinates onto stream pixels.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug)]
struct CaptureViewport {
    origin_x: i32,
    origin_y: i32,
    capture_w: u32,
    capture_h: u32,
    screen_w: u32,
    screen_h: u32,
}

/// Project a physical desktop rect `(left, top, right, bottom)` onto target stream bounds
/// `(left, top, right, bottom)`. Returns `None` when outside the capture region or when
/// visible width/height <= 2px.
#[cfg(any(windows, test))]
fn map_rect_to_screen_bounds(
    rect: (i32, i32, i32, i32),
    vp: CaptureViewport,
) -> Option<(i32, i32, i32, i32)> {
    if vp.capture_w == 0 || vp.capture_h == 0 || vp.screen_w == 0 || vp.screen_h == 0 {
        return None;
    }
    let (left, top, right, bottom) = rect;
    let raw_w = i64::from(right) - i64::from(left);
    let raw_h = i64::from(bottom) - i64::from(top);
    if raw_w <= 2 || raw_h <= 2 {
        return None;
    }

    let rel_l = (i64::from(left) - i64::from(vp.origin_x)) as f64;
    let rel_t = (i64::from(top) - i64::from(vp.origin_y)) as f64;
    let rel_r = (i64::from(right) - i64::from(vp.origin_x)) as f64;
    let rel_b = (i64::from(bottom) - i64::from(vp.origin_y)) as f64;

    let sx = f64::from(vp.screen_w) / f64::from(vp.capture_w);
    let sy = f64::from(vp.screen_h) / f64::from(vp.capture_h);

    let max_x = vp.screen_w as i32;
    let max_y = vp.screen_h as i32;

    let x0 = (rel_l * sx).round() as i32;
    let y0 = (rel_t * sy).round() as i32;
    let x1 = (rel_r * sx).round() as i32;
    let y1 = (rel_b * sy).round() as i32;

    // Reject elements wholly outside the captured screen.
    if x1 <= 0 || y1 <= 0 || x0 >= max_x || y0 >= max_y {
        return None;
    }

    let cx0 = x0.clamp(0, max_x);
    let cy0 = y0.clamp(0, max_y);
    let cx1 = x1.clamp(0, max_x);
    let cy1 = y1.clamp(0, max_y);

    if cx1 - cx0 <= 2 || cy1 - cy0 <= 2 {
        return None;
    }
    Some((cx0, cy0, cx1, cy1))
}

/// Project a physical desktop rect `(left, top, right, bottom)` onto capture screen pixels.
/// Returns `None` when outside the capture region or when visible width/height <= 2px.
#[cfg(any(windows, test))]
fn map_rect_to_screen(
    rect: (i32, i32, i32, i32),
    vp: CaptureViewport,
) -> Option<(i32, i32, i32, i32, i32, i32)> {
    let (cx0, cy0, cx1, cy1) = map_rect_to_screen_bounds(rect, vp)?;
    let w = cx1 - cx0;
    let h = cy1 - cy0;
    let max_x = vp.screen_w as i32;
    let max_y = vp.screen_h as i32;
    let center_x = (cx0 + w / 2).clamp(0, max_x.saturating_sub(1));
    let center_y = (cy0 + h / 2).clamp(0, max_y.saturating_sub(1));
    Some((cx0, cy0, w, h, center_x, center_y))
}

#[cfg(any(windows, test))]
type SensitiveRect = (i32, i32, i32, i32);

#[cfg(any(windows, test))]
type CollectedElements = (Vec<UiElementSummary>, Vec<SensitiveRect>);

#[cfg(any(windows, test))]
struct ElementAccumulator {
    viewport: CaptureViewport,
    seen: HashSet<(String, String, i32, i32)>,
    seen_sensitive: HashSet<(i32, i32, i32, i32)>,
    interactive: Vec<UiElementSummary>,
    passive_text: Vec<UiElementSummary>,
    sensitive_rects: Vec<(i32, i32, i32, i32)>,
}

#[cfg(any(windows, test))]
impl ElementAccumulator {
    fn new(viewport: CaptureViewport) -> Self {
        Self {
            viewport,
            seen: HashSet::new(),
            seen_sensitive: HashSet::new(),
            interactive: Vec::new(),
            passive_text: Vec::new(),
            sensitive_rects: Vec::new(),
        }
    }

    fn record_sensitive_rect(&mut self, rect: (i32, i32, i32, i32)) {
        if let Some(bounds) = map_rect_to_screen_bounds(rect, self.viewport)
            && self.seen_sensitive.insert(bounds)
        {
            self.sensitive_rects.push(bounds);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_visible_node(
        &mut self,
        control_type_id: i32,
        raw_name: &str,
        raw_automation_id: &str,
        enabled: bool,
        rect: (i32, i32, i32, i32),
        focused: bool,
        multiline: bool,
    ) {
        if let Some((label, is_interactive, allow_unnamed)) = classify_control_type(control_type_id)
            && let Some((x, y, w, h, center_x, center_y)) = map_rect_to_screen(rect, self.viewport)
        {
            let mut name = sanitize_inline(raw_name, 80);
            if name.is_empty() && is_interactive {
                name = sanitize_inline(raw_automation_id, 60);
            }
            if !name.is_empty() || allow_unnamed {
                let dedup_key = (label.to_owned(), name.clone(), center_x / 4, center_y / 4);
                if self.seen.insert(dedup_key) {
                    let summary = UiElementSummary {
                        index: 0,
                        control_type: label.to_owned(),
                        name,
                        x,
                        y,
                        w,
                        h,
                        center_x,
                        center_y,
                        enabled,
                        focused,
                        multiline,
                    };
                    if is_interactive {
                        self.interactive.push(summary);
                    } else {
                        self.passive_text.push(summary);
                    }
                }
            }
        }
    }

    fn finish(self, max_elements: usize) -> CollectedElements {
        if max_elements == 0 {
            return (Vec::new(), self.sensitive_rects);
        }
        // Prioritize interactive controls first, then fill remaining slots with visible Text nodes.
        let mut result = Vec::with_capacity(
            max_elements.min(self.interactive.len() + self.passive_text.len()),
        );
        for el in self.interactive.into_iter().take(max_elements) {
            result.push(el);
        }
        if result.len() < max_elements {
            let remaining = max_elements - result.len();
            for el in self.passive_text.into_iter().take(remaining) {
                result.push(el);
            }
        }
        for (idx, el) in result.iter_mut().enumerate() {
            el.index = idx + 1;
        }
        (result, self.sensitive_rects)
    }
}

/// Filter, deduplicate, and project a raw UIA tree using bounded layered BFS.
///
/// Any password node (or password-like `Edit` control) records its projected
/// bounding rect into `sensitive_rects` and discards its entire subtree.
#[cfg(test)]
fn collect_elements_and_sensitive_with_limits(
    root: &RawUiaNode,
    viewport: CaptureViewport,
    max_elements: usize,
    max_nodes: usize,
    max_depth: usize,
) -> CollectedElements {
    let mut acc = ElementAccumulator::new(viewport);
    let mut queue: VecDeque<(&RawUiaNode, usize)> = VecDeque::new();
    queue.push_back((root, 0));
    let mut visited = 0usize;

    while let Some((node, depth)) = queue.pop_front() {
        if visited >= max_nodes {
            break;
        }
        visited += 1;

        // Strict privacy: capture sensitive bounds for downstream pixel masking and
        // never expose a password control or anything inside its subtree.
        if node.is_password
            || looks_like_password_edit(node.control_type_id, &node.name, &node.automation_id)
        {
            acc.record_sensitive_rect(node.rect);
            continue;
        }

        // Skip offscreen ghost controls (never suppress the root window node itself).
        if depth > 0 && node.is_offscreen {
            continue;
        }

        let rect_h = node.rect.3 - node.rect.1;
        let is_multiline = node.control_type_id == 50030
            || (node.control_type_id == 50004 && rect_h >= 48);
        acc.record_visible_node(
            node.control_type_id,
            &node.name,
            &node.automation_id,
            node.enabled,
            node.rect,
            false,
            is_multiline,
        );

        if depth < max_depth {
            for child in &node.children {
                if visited + queue.len() >= max_nodes {
                    break;
                }
                queue.push_back((child, depth + 1));
            }
        }
    }

    acc.finish(max_elements)
}

#[cfg(test)]
fn collect_elements_and_sensitive(
    root: &RawUiaNode,
    viewport: CaptureViewport,
    max_elements: usize,
) -> CollectedElements {
    collect_elements_and_sensitive_with_limits(
        root,
        viewport,
        max_elements,
        MAX_WALK_NODES,
        MAX_WALK_DEPTH,
    )
}

#[cfg(windows)]
mod win_impl {
    use std::{
        collections::VecDeque,
        ffi::c_void,
        mem::size_of,
        path::Path,
        sync::{OnceLock, mpsc},
        time::Instant,
    };

    use tokio::sync::oneshot;
    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
            },
            Graphics::{
                Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
                Gdi::{
                    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
                },
            },
            System::{
                Com::{
                    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                    CoUninitialize,
                },
                Threading::{
                    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                    QueryFullProcessImageNameW,
                },
            },
            UI::{
                Accessibility::{
                    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest,
                    IUIAutomationCondition, IUIAutomationElement, TreeScope_Children,
                    TreeScope_Element, UIA_AutomationIdPropertyId,
                    UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
                    UIA_IsEnabledPropertyId, UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId,
                    UIA_NamePropertyId, UIA_ProcessIdPropertyId,
                },
                WindowsAndMessaging::{
                    EnumChildWindows, EnumWindows, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow,
                    GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
                    GetWindowThreadProcessId, IsIconic, IsWindowVisible, SM_CXVIRTUALSCREEN,
                    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WS_EX_APPWINDOW,
                    WS_EX_TOOLWINDOW,
                },
            },
        },
        core::{BOOL, Interface, PWSTR},
    };

    use super::{
        CaptureViewport, ElementAccumulator, ForegroundUiSnapshot, MAX_WALK_DEPTH, MAX_WALK_NODES,
        SingleFlightGate, SingleFlightGuard, WALK_TIME_BUDGET, is_sensitive_process,
        looks_like_password_edit, map_rect_to_screen_bounds,
    };

    const UIA_CONNECTION_TIMEOUT_MS: u32 = 500;
    const UIA_TRANSACTION_TIMEOUT_MS: u32 = 800;

    pub(super) struct SnapshotRequestParams {
        pub(super) screen_width: u32,
        pub(super) screen_height: u32,
        pub(super) origin_x: i32,
        pub(super) origin_y: i32,
        pub(super) capture_width: u32,
        pub(super) capture_height: u32,
        pub(super) max_elements: usize,
    }

    struct SnapshotRequest {
        params: SnapshotRequestParams,
        reply: oneshot::Sender<Option<ForegroundUiSnapshot>>,
        _guard: SingleFlightGuard,
    }

    struct UiaWorker {
        tx: mpsc::SyncSender<SnapshotRequest>,
        gate: SingleFlightGate,
    }

    static UIA_WORKER: OnceLock<Option<UiaWorker>> = OnceLock::new();

    struct ComGuard(bool);

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balances CoInitializeEx on this dedicated MTA thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    fn init_com_mta() -> Option<ComGuard> {
        // SAFETY: called once at startup of the dedicated `landdive-uia` thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Some(ComGuard(true))
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread already initialized with another apartment model; do not uninitialize.
            Some(ComGuard(false))
        } else {
            None
        }
    }

    fn create_uia_instance() -> Option<IUIAutomation> {
        // SAFETY: COM is initialized on this dedicated thread; IUIAutomation stays confined here.
        unsafe {
            let uia: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
            if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
                let _ = uia2.SetConnectionTimeout(UIA_CONNECTION_TIMEOUT_MS);
                let _ = uia2.SetTransactionTimeout(UIA_TRANSACTION_TIMEOUT_MS);
            }
            Some(uia)
        }
    }

    fn worker() -> Option<&'static UiaWorker> {
        UIA_WORKER
            .get_or_init(|| {
                let (tx, rx) = mpsc::sync_channel::<SnapshotRequest>(1);
                let spawned = std::thread::Builder::new()
                    .name("landdive-uia".into())
                    .spawn(move || {
                        let Some(_com) = init_com_mta() else {
                            return;
                        };
                        let mut uia = create_uia_instance();
                        while let Ok(req) = rx.recv() {
                            let snapshot = snapshot_on_worker(&mut uia, req.params);
                            let _ = req.reply.send(snapshot);
                        }
                    });
                match spawned {
                    Ok(_) => Some(UiaWorker {
                        tx,
                        gate: SingleFlightGate::default(),
                    }),
                    Err(_) => None,
                }
            })
            .as_ref()
    }

    pub(super) fn dispatch_snapshot(
        params: SnapshotRequestParams,
    ) -> Option<oneshot::Receiver<Option<ForegroundUiSnapshot>>> {
        let worker = worker()?;
        let guard = worker.gate.try_acquire()?;
        let (reply, rx) = oneshot::channel();
        let req = SnapshotRequest {
            params,
            reply,
            _guard: guard,
        };
        worker.tx.try_send(req).ok()?;
        Some(rx)
    }

    struct ProcessHandle(HANDLE);

    impl Drop for ProcessHandle {
        fn drop(&mut self) {
            // SAFETY: handle returned by OpenProcess and owned uniquely here.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn pid_of(hwnd: HWND) -> u32 {
        let mut pid = 0u32;
        // SAFETY: valid out pointer; stale hwnd leaves pid == 0.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        pid
    }

    fn window_title(hwnd: HWND) -> String {
        let mut buf = [0u16; 512];
        // SAFETY: valid writable buffer for GetWindowTextW.
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if len <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
            .trim()
            .to_owned()
    }

    fn class_name(hwnd: HWND) -> String {
        let mut buf = [0u16; 256];
        // SAFETY: valid writable buffer.
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        if len <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }

    fn process_name_of(pid: u32) -> String {
        if pid == 0 {
            return String::new();
        }
        // SAFETY: limited query permission only, wrapped in RAII ProcessHandle.
        let Ok(handle) =
            (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
        else {
            return String::new();
        };
        let proc = ProcessHandle(handle);
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: buf holds `len` u16 elements and `len` receives written code units.
        let ok = unsafe {
            QueryFullProcessImageNameW(
                proc.0,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        }
        .is_ok();
        if !ok || len == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(full)
    }

    fn is_cloaked(hwnd: HWND) -> bool {
        let mut cloaked: u32 = 0;
        // SAFETY: `cloaked` is a valid u32 out buffer of size 4 bytes.
        let ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut c_void,
                size_of::<u32>() as u32,
            )
        }
        .is_ok();
        ok && cloaked != 0
    }

    fn window_rect(hwnd: HWND) -> Option<RECT> {
        let mut rect = RECT::default();
        // SAFETY: valid out pointer.
        unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
        Some(rect)
    }

    fn rects_intersect(a: RECT, b: (i32, i32, i32, i32)) -> bool {
        let (bl, bt, br, bb) = b;
        a.right > bl && a.left < br && a.bottom > bt && a.top < bb
    }

    fn is_usable_window(hwnd: HWND, self_pid: u32) -> bool {
        if hwnd.0.is_null() {
            return false;
        }
        let pid = pid_of(hwnd);
        if pid == 0 || pid == self_pid {
            return false;
        }
        // SAFETY: read-only window state queries on a candidate HWND.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return false;
            }
            if is_cloaked(hwnd) {
                return false;
            }
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if (ex & WS_EX_TOOLWINDOW.0) != 0 && (ex & WS_EX_APPWINDOW.0) == 0 {
                return false;
            }
        }
        let Some(rect) = window_rect(hwnd) else {
            return false;
        };
        if rect.right - rect.left <= 2 || rect.bottom - rect.top <= 2 {
            return false;
        }
        let class = class_name(hwnd);
        if matches!(
            class.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            return false;
        }
        true
    }

    /// For Store/UWP windows hosted by `ApplicationFrameWindow`, find the hosted
    /// child window's PID so `process_name` reflects the real app rather than the host.
    fn resolve_effective_pid(hwnd: HWND, host_pid: u32) -> u32 {
        if class_name(hwnd) != "ApplicationFrameWindow" {
            return host_pid;
        }
        unsafe extern "system" fn find_child_pid(child: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: lparam points to `(host_pid, found_pid)` alive during EnumChildWindows.
            let state = unsafe { &mut *(lparam.0 as *mut (u32, Option<u32>)) };
            let child_pid = pid_of(child);
            if child_pid != 0 && child_pid != state.0 {
                state.1 = Some(child_pid);
                return BOOL(0);
            }
            BOOL(1)
        }
        let mut state: (u32, Option<u32>) = (host_pid, None);
        // SAFETY: callback only reads/writes `state`, which lives on this stack frame.
        let _ = unsafe {
            EnumChildWindows(
                Some(hwnd),
                Some(find_child_pid),
                LPARAM(&mut state as *mut (u32, Option<u32>) as isize),
            )
        };
        state.1.unwrap_or(host_pid)
    }

    fn pick_target_window(self_pid: u32, capture_bounds: (i32, i32, i32, i32)) -> Option<HWND> {
        // SAFETY: Win32 query returning the current foreground window handle.
        let fg = unsafe { GetForegroundWindow() };
        let fg_usable = is_usable_window(fg, self_pid);
        if fg_usable
            && window_rect(fg).is_some_and(|rect| rects_intersect(rect, capture_bounds))
        {
            return Some(fg);
        }

        // Foreground window belongs to Landdive, is unusable, or sits on a different
        // monitor outside `capture_bounds`: walk top-level windows in Z-order and pick
        // the topmost non-self visible window intersecting `capture_bounds`.
        unsafe extern "system" fn collect_hwnds(hwnd: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: lparam points to `Vec<HWND>` alive for the duration of EnumWindows.
            let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
            list.push(hwnd);
            BOOL(1)
        }

        let mut hwnds: Vec<HWND> = Vec::new();
        // SAFETY: callback pushes into local `hwnds`.
        if unsafe {
            EnumWindows(
                Some(collect_hwnds),
                LPARAM(&mut hwnds as *mut Vec<HWND> as isize),
            )
        }
        .is_err()
        {
            return fg_usable.then_some(fg);
        }

        let mut fallback: Option<HWND> = fg_usable.then_some(fg);
        for hwnd in hwnds {
            if !is_usable_window(hwnd, self_pid) {
                continue;
            }
            let title = window_title(hwnd);
            if title.is_empty() {
                continue;
            }
            if let Some(rect) = window_rect(hwnd)
                && rects_intersect(rect, capture_bounds)
            {
                return Some(hwnd);
            }
            if fallback.is_none() {
                fallback = Some(hwnd);
            }
        }
        fallback
    }

    /// Infer the physical pixel dimensions of the captured monitor/desktop matching
    /// `(origin_x, origin_y)` and aspect ratio of `(screen_width, screen_height)`.
    fn resolve_capture_dimensions(
        origin_x: i32,
        origin_y: i32,
        screen_width: u32,
        screen_height: u32,
    ) -> (u32, u32) {
        let aspect_matches = |w: i32, h: i32| -> bool {
            if w <= 0 || h <= 0 {
                return false;
            }
            let phys = f64::from(w) / f64::from(h);
            let stream = f64::from(screen_width) / f64::from(screen_height);
            ((phys - stream).abs() / stream.max(0.01)) < 0.025
        };

        // 1. Check the monitor covering (origin_x, origin_y).
        // SAFETY: GDI queries with valid stack-allocated structs.
        unsafe {
            let hmon = MonitorFromPoint(
                POINT {
                    x: origin_x.saturating_add(1),
                    y: origin_y.saturating_add(1),
                },
                MONITOR_DEFAULTTONEAREST,
            );
            if !hmon.0.is_null() {
                let mut info = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(hmon, &mut info).as_bool() {
                    let rc = info.rcMonitor;
                    let mw = rc.right - rc.left;
                    let mh = rc.bottom - rc.top;
                    if rc.left == origin_x && rc.top == origin_y && aspect_matches(mw, mh) {
                        return (mw as u32, mh as u32);
                    }
                }
            }

            // 2. Check the full virtual desktop (e.g. `--monitors all`).
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if vx == origin_x && vy == origin_y && aspect_matches(vw, vh) {
                return (vw as u32, vh as u32);
            }
        }

        // 3. Fallback: assume 1:1 with caller-provided dimensions.
        (screen_width, screen_height)
    }

    /// Controlled layered BFS walk using `TreeScope_Children` so huge DOM/spreadsheet
    /// trees are bounded by `MAX_WALK_NODES`, `MAX_WALK_DEPTH`, and `WALK_TIME_BUDGET`.
    fn walk_uia_bfs(
        root: IUIAutomationElement,
        filter: &IUIAutomationCondition,
        elem_cache: &IUIAutomationCacheRequest,
        viewport: CaptureViewport,
        max_elements: usize,
    ) -> super::CollectedElements {
        let mut acc = ElementAccumulator::new(viewport);
        let mut queue: VecDeque<(IUIAutomationElement, usize)> = VecDeque::new();
        queue.push_back((root, 0));
        let start = Instant::now();
        let mut visited = 0usize;

        while let Some((el, depth)) = queue.pop_front() {
            if visited >= MAX_WALK_NODES || start.elapsed() >= WALK_TIME_BUDGET {
                break;
            }
            visited += 1;

            // SAFETY: reads only cached properties prepared on this dedicated MTA thread.
            unsafe {
                let rect = el
                    .CachedBoundingRectangle()
                    .map(|r| (r.left, r.top, r.right, r.bottom))
                    .ok();

                // Strict privacy (fail-closed): if IsPassword is true OR unreadable,
                // record its bounds for pixel masking and skip the node + entire subtree.
                let is_password = el
                    .CachedIsPassword()
                    .map(|b| b.as_bool())
                    .unwrap_or(true);
                if is_password {
                    if let Some(r) = rect {
                        acc.record_sensitive_rect(r);
                    }
                    continue;
                }

                // Skip offscreen ghost controls (never suppress depth 0 root window).
                let is_offscreen = el
                    .CachedIsOffscreen()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                if depth > 0 && is_offscreen {
                    continue;
                }

                let control_type_id = el.CachedControlType().map(|c| c.0).unwrap_or(0);
                let name = el.CachedName().map(|s| s.to_string()).unwrap_or_default();
                let automation_id = el
                    .CachedAutomationId()
                    .map(|s| s.to_string())
                    .unwrap_or_default();

                if looks_like_password_edit(control_type_id, &name, &automation_id) {
                    if let Some(r) = rect {
                        acc.record_sensitive_rect(r);
                    }
                    continue;
                }

                let enabled = el
                    .CachedIsEnabled()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                let _pid = el.CachedProcessId().unwrap_or(0);

                if let Some(r) = rect {
                    let focused = if matches!(control_type_id, 50004 | 50030 | 50003) {
                        el.CurrentHasKeyboardFocus().map(|b| b.as_bool()).unwrap_or(false)
                    } else {
                        false
                    };
                    let multiline = control_type_id == 50030
                        || (control_type_id == 50004 && (r.3 - r.1) >= 48);
                    acc.record_visible_node(control_type_id, &name, &automation_id, enabled, r, focused, multiline);
                }

                if depth < MAX_WALK_DEPTH
                    && visited + queue.len() < MAX_WALK_NODES
                    && start.elapsed() < WALK_TIME_BUDGET
                    && let Ok(arr) = el.FindAllBuildCache(TreeScope_Children, filter, elem_cache)
                {
                    let count = arr.Length().unwrap_or(0).max(0);
                    for i in 0..count {
                        if visited + queue.len() >= MAX_WALK_NODES
                            || start.elapsed() >= WALK_TIME_BUDGET
                        {
                            break;
                        }
                        if let Ok(child_el) = arr.GetElement(i) {
                            queue.push_back((child_el, depth + 1));
                        }
                    }
                }
            }
        }

        acc.finish(max_elements)
    }

    fn snapshot_on_worker(
        uia_slot: &mut Option<IUIAutomation>,
        params: SnapshotRequestParams,
    ) -> Option<ForegroundUiSnapshot> {
        let (capture_w, capture_h) = if params.capture_width > 0 && params.capture_height > 0 {
            (params.capture_width, params.capture_height)
        } else {
            resolve_capture_dimensions(
                params.origin_x,
                params.origin_y,
                params.screen_width,
                params.screen_height,
            )
        };
        let capture_bounds = (
            params.origin_x,
            params.origin_y,
            params.origin_x.saturating_add(capture_w as i32),
            params.origin_y.saturating_add(capture_h as i32),
        );

        let self_pid = std::process::id();
        let hwnd = pick_target_window(self_pid, capture_bounds)?;
        let host_pid = pid_of(hwnd);
        let effective_pid = resolve_effective_pid(hwnd, host_pid);
        let title = window_title(hwnd);
        let proc_name = process_name_of(effective_pid);
        let is_sensitive_app = is_sensitive_process(&proc_name);

        let viewport = CaptureViewport {
            origin_x: params.origin_x,
            origin_y: params.origin_y,
            capture_w,
            capture_h,
            screen_w: params.screen_width,
            screen_h: params.screen_height,
        };

        if is_sensitive_app {
            let mut sensitive_rects = Vec::new();
            if let Some(rc) = window_rect(hwnd)
                && let Some(bounds) =
                    map_rect_to_screen_bounds((rc.left, rc.top, rc.right, rc.bottom), viewport)
            {
                sensitive_rects.push(bounds);
            } else {
                sensitive_rects.push((
                    0,
                    0,
                    params.screen_width as i32,
                    params.screen_height as i32,
                ));
            }
            return Some(ForegroundUiSnapshot {
                window_title: title,
                process_name: proc_name,
                elements: Vec::new(),
                sensitive_rects,
                is_sensitive_app: true,
            });
        }

        if uia_slot.is_none() {
            *uia_slot = create_uia_instance();
        }
        let uia = uia_slot.as_ref()?;

        // SAFETY: COM is initialized on this dedicated MTA thread; all UIA objects stay local.
        let (elem_cache, filter) = unsafe {
            let Ok(cache) = uia.CreateCacheRequest() else {
                // Reset cached COM instance so the next snapshot can recover cleanly.
                *uia_slot = None;
                return None;
            };
            for prop in [
                UIA_NamePropertyId,
                UIA_ControlTypePropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_IsEnabledPropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_IsPasswordPropertyId,
                UIA_AutomationIdPropertyId,
                UIA_ProcessIdPropertyId,
            ] {
                cache.AddProperty(prop).ok()?;
            }
            cache.SetTreeScope(TreeScope_Element).ok()?;
            let filter = uia.ControlViewCondition().ok()?;
            cache.SetTreeFilter(&filter).ok()?;
            (cache, filter)
        };

        // SAFETY: valid HWND and cache request on the MTA worker thread.
        let root = unsafe { uia.ElementFromHandleBuildCache(hwnd, &elem_cache).ok()? };
        let (elements, sensitive_rects) =
            walk_uia_bfs(root, &filter, &elem_cache, viewport, params.max_elements);

        Some(ForegroundUiSnapshot {
            window_title: title,
            process_name: proc_name,
            elements,
            sensitive_rects,
            is_sensitive_app: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(
        control_type_id: i32,
        name: &str,
        rect: (i32, i32, i32, i32),
        is_password: bool,
        children: Vec<RawUiaNode>,
    ) -> RawUiaNode {
        RawUiaNode {
            control_type_id,
            name: name.to_owned(),
            automation_id: String::new(),
            enabled: true,
            is_password,
            is_offscreen: false,
            rect,
            children,
        }
    }

    #[test]
    fn password_node_and_entire_subtree_are_strictly_excluded_and_recorded_as_sensitive() {
        let secret_child = node(50000, "Reveal Secret", (100, 100, 220, 140), false, vec![]);
        let password_box = node(
            50004,
            "Master Password",
            (100, 100, 400, 140),
            true,
            vec![secret_child],
        );
        let named_pwd_edit = RawUiaNode {
            control_type_id: 50004,
            name: String::from("登录密码"),
            automation_id: String::from("login_pwd"),
            enabled: true,
            is_password: false,
            is_offscreen: false,
            rect: (100, 220, 400, 260),
            children: vec![node(50020, "leaked", (110, 225, 200, 250), false, vec![])],
        };
        let normal_edit = RawUiaNode {
            control_type_id: 50004,
            name: "Shipping Address".into(),
            automation_id: "shipping_addr".into(),
            enabled: true,
            is_password: false,
            is_offscreen: false,
            rect: (100, 280, 400, 320),
            children: vec![],
        };
        let submit_btn = node(50000, "Sign In", (100, 160, 220, 200), false, vec![]);
        let root = node(
            50032,
            "Login Window",
            (0, 0, 800, 600),
            false,
            vec![password_box, named_pwd_edit, normal_edit, submit_btn],
        );

        let viewport = CaptureViewport {
            origin_x: 0,
            origin_y: 0,
            capture_w: 1280,
            capture_h: 720,
            screen_w: 1280,
            screen_h: 720,
        };
        let (elements, sensitive_rects) = collect_elements_and_sensitive(&root, viewport, 80);
        assert_eq!(elements.len(), 2);
        assert_eq!(elements[0].control_type, "Edit");
        assert_eq!(elements[0].name, "Shipping Address");
        assert_eq!(elements[1].control_type, "Button");
        assert_eq!(elements[1].name, "Sign In");
        assert_eq!(
            sensitive_rects,
            vec![(100, 100, 400, 140), (100, 220, 400, 260)]
        );
    }

    #[test]
    fn offscreen_controls_are_skipped_and_document_control_is_supported() {
        let offscreen_btn = RawUiaNode {
            control_type_id: 50000,
            name: "Hidden Ghost".into(),
            automation_id: String::new(),
            enabled: true,
            is_password: false,
            is_offscreen: true,
            rect: (10, 10, 120, 40),
            children: vec![node(50000, "Hidden Child", (15, 15, 100, 35), false, vec![])],
        };
        let rich_doc = node(50030, "飞书文档编辑区", (40, 80, 900, 600), false, vec![]);
        let root = node(
            50032,
            "Feishu",
            (0, 0, 1280, 720),
            false,
            vec![offscreen_btn, rich_doc],
        );
        let viewport = CaptureViewport {
            origin_x: 0,
            origin_y: 0,
            capture_w: 1280,
            capture_h: 720,
            screen_w: 1280,
            screen_h: 720,
        };
        let (elements, sensitive_rects) = collect_elements_and_sensitive(&root, viewport, 80);
        assert!(sensitive_rects.is_empty());
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0].control_type, "Document");
        assert_eq!(elements[0].name, "飞书文档编辑区");
    }

    #[test]
    fn bfs_walk_respects_node_and_depth_caps_and_prefers_shallow_controls() {
        let deep_leaf = node(50000, "Too Deep", (10, 10, 100, 40), false, vec![]);
        let level2 = node(50033, "Pane2", (0, 0, 400, 400), false, vec![deep_leaf]);
        let level1 = node(50033, "Pane1", (0, 0, 400, 400), false, vec![level2]);
        let shallow_btn = node(50000, "Top Toolbar", (200, 10, 320, 42), false, vec![]);
        let root = node(
            50032,
            "Browser",
            (0, 0, 800, 600),
            false,
            vec![level1, shallow_btn],
        );
        let viewport = CaptureViewport {
            origin_x: 0,
            origin_y: 0,
            capture_w: 800,
            capture_h: 600,
            screen_w: 800,
            screen_h: 600,
        };

        // Depth limit 2 excludes depth-3 `Too Deep`, keeping depth-1 `Top Toolbar`.
        let (elements_depth, _) =
            collect_elements_and_sensitive_with_limits(&root, viewport, 80, 600, 2);
        assert_eq!(elements_depth.len(), 1);
        assert_eq!(elements_depth[0].name, "Top Toolbar");

        // Tight node limit 3 visits root, Pane1, and Top Toolbar before deeper descendants.
        let (elements_nodes, _) =
            collect_elements_and_sensitive_with_limits(&root, viewport, 80, 3, 16);
        assert_eq!(elements_nodes.len(), 1);
        assert_eq!(elements_nodes[0].name, "Top Toolbar");
    }

    #[test]
    fn sensitive_process_blacklist_detects_password_managers_case_insensitively() {
        for blocked in [
            "1Password.exe",
            "bitwarden.exe",
            "KeePass.exe",
            "KeePassXC.exe",
            "ENPASS.EXE",
            "Dashlane.exe",
            "LastPass.exe",
            "RoboForm.exe",
        ] {
            assert!(
                is_sensitive_process(blocked),
                "expected `{blocked}` to be classified as sensitive"
            );
        }
        for safe in ["notepad.exe", "chrome.exe", "code.exe", ""] {
            assert!(!is_sensitive_process(safe));
        }
    }

    #[test]
    fn single_flight_gate_drops_concurrent_requests_and_recovers_on_drop() {
        let gate = SingleFlightGate::default();
        let first = gate.try_acquire();
        assert!(first.is_some());
        assert!(gate.try_acquire().is_none());
        drop(first);
        assert!(gate.try_acquire().is_some());
    }

    #[test]
    fn maps_negative_monitor_origin_and_scales_physical_pixels_to_screen() {
        // 4K physical monitor at negative X offset (-1920, 540), size 1920x1080 -> stream 1280x720.
        let btn = node(
            50000,
            "确认",
            (-1920 + 960, 540 + 540, -1920 + 1140, 540 + 600),
            false,
            vec![],
        );
        let tiny = node(
            50000,
            "Tiny",
            (-1920 + 10, 540 + 10, -1920 + 12, 540 + 12),
            false,
            vec![],
        );
        let offscreen = node(50000, "Outside", (500, 100, 600, 140), false, vec![]);
        let root = node(
            50032,
            "Dialog",
            (-1920, 540, 0, 1620),
            false,
            vec![btn, tiny, offscreen],
        );

        let viewport = CaptureViewport {
            origin_x: -1920,
            origin_y: 540,
            capture_w: 1920,
            capture_h: 1080,
            screen_w: 1280,
            screen_h: 720,
        };
        let (elements, _) = collect_elements_and_sensitive(&root, viewport, 80);
        assert_eq!(elements.len(), 1);
        let el = &elements[0];
        assert_eq!(el.name, "确认");
        assert_eq!((el.x, el.y, el.w, el.h), (640, 360, 120, 40));
        assert_eq!((el.center_x, el.center_y), (700, 380));
    }

    #[test]
    fn prioritizes_interactive_controls_and_respects_max_elements() {
        let mut children = Vec::new();
        for i in 0..5 {
            children.push(node(
                50020,
                &format!("Label {i}"),
                (10, 20 + i * 30, 200, 44 + i * 30),
                false,
                vec![],
            ));
        }
        for i in 0..3 {
            children.push(node(
                50000,
                &format!("Btn {i}"),
                (220, 20 + i * 30, 320, 44 + i * 30),
                false,
                vec![],
            ));
        }
        let root = node(50032, "App", (0, 0, 800, 600), false, children);

        let viewport = CaptureViewport {
            origin_x: 0,
            origin_y: 0,
            capture_w: 800,
            capture_h: 600,
            screen_w: 800,
            screen_h: 600,
        };
        let (elements, _) = collect_elements_and_sensitive(&root, viewport, 4);
        assert_eq!(elements.len(), 4);
        assert_eq!(elements[0].control_type, "Button");
        assert_eq!(elements[1].control_type, "Button");
        assert_eq!(elements[2].control_type, "Button");
        assert_eq!(elements[3].control_type, "Text");
        assert_eq!(elements[3].index, 4);
    }

    #[test]
    fn format_for_prompt_respects_4000_byte_limit_with_multibyte_chinese() {
        let elements: Vec<UiElementSummary> = (1..=150)
            .map(|i| UiElementSummary {
                focused: false,
                multiline: false,
                index: i,
                control_type: "Button".into(),
                name: format!("中文按钮名称测试项目编号_{i}_非常长的控件描述文本"),
                x: 10,
                y: (i as i32) * 5,
                w: 120,
                h: 32,
                center_x: 70,
                center_y: (i as i32) * 5 + 16,
                enabled: i % 2 == 0,
            })
            .collect();
        let snapshot = ForegroundUiSnapshot {
            window_title: "无标题 - 记事本".into(),
            process_name: "notepad.exe".into(),
            elements,
            sensitive_rects: Vec::new(),
            is_sensitive_app: false,
        };

        let formatted = format_for_prompt(&snapshot);
        assert!(
            formatted.len() <= MAX_PROMPT_BYTES,
            "formatted len {} exceeded {}",
            formatted.len(),
            MAX_PROMPT_BYTES
        );
        assert!(formatted.contains("无标题 - 记事本"));
        assert!(formatted.contains("notepad.exe"));
        assert!(formatted.contains("more elements omitted"));
    }

    #[tokio::test]
    async fn snapshot_foreground_completes_within_timeout_and_respects_bounds() {
        for snap in [
            snapshot_foreground(1280, 720, 0, 0, 40).await,
            snapshot_foreground_with_capture(1280, 720, 0, 0, 1920, 1080, 40).await,
        ]
        .into_iter()
        .flatten()
        {
            assert!(snap.elements.len() <= 40);
            for el in &snap.elements {
                assert!(el.w > 2 && el.h > 2);
                assert!((0..1280).contains(&el.center_x));
                assert!((0..720).contains(&el.center_y));
            }
            for &(l, t, r, b) in &snap.sensitive_rects {
                assert!(r > l && b > t);
                assert!(l >= 0 && t >= 0 && r <= 1280 && b <= 720);
            }
            let prompt = format_for_prompt(&snap);
            assert!(prompt.len() <= MAX_PROMPT_BYTES);
        }
    }
}
