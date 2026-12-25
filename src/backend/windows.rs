//! Windows desktop input backend using Win32 virtual-desktop `SendInput` for
//! pointer positioning and `enigo` for buttons, scroll, and keyboard input.
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
#[cfg(not(windows))]
use enigo::Coordinate;
use enigo::{Axis, Direction, Enigo, Key as EnigoKey, Keyboard, Mouse, Settings};
use serde_json::Value;
use tokio::time::{sleep, timeout};

use super::{capture::Monitor, keys};
use crate::cursor::Cursor;

/// Windows virtual-desktop bounds in physical pixels (`SM_*VIRTUALSCREEN`).
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VirtualDesktop {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

/// Map a signed physical virtual-desktop pixel coordinate `(target_x, target_y)`
/// into `[0, 65535]` for Win32 `SendInput` with
/// `MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
///
/// Targets the center of the pixel's `[0, 65536)` bucket so Windows' internal
/// `floor(dx * width / 65536) + x` lands on the exact target pixel across
/// negative-offset and mixed-DPI multi-monitor layouts.
#[cfg(any(windows, test))]
pub(crate) fn virtual_desktop_absolute(
    target_x: i32,
    target_y: i32,
    desktop: VirtualDesktop,
) -> Result<(i32, i32)> {
    ensure!(
        desktop.width > 0 && desktop.height > 0,
        "Invalid Windows virtual desktop size ({}x{})",
        desktop.width,
        desktop.height
    );
    let axis = |coord: i32, origin: i32, extent: i32| -> i32 {
        let extent = i64::from(extent);
        let rel = (i64::from(coord) - i64::from(origin)).clamp(0, extent - 1);
        let normalized = ((rel * 2 + 1) * 65_536) / (2 * extent);
        normalized.clamp(0, 65_535) as i32
    };
    Ok((
        axis(target_x, desktop.x, desktop.width),
        axis(target_y, desktop.y, desktop.height),
    ))
}

pub struct Windows {
    monitor: Monitor,
    cursor: Cursor,
    enigo: Option<Arc<Mutex<Enigo>>>,
    buttons: BTreeSet<String>,
    held_keys: Vec<EnigoKey>,
    #[cfg(test)]
    key_events: Option<Vec<(EnigoKey, Direction)>>,
    #[cfg(test)]
    scroll_events: Option<Vec<(i32, i32)>>,
    #[cfg(test)]
    text_events: Option<Vec<String>>,
    #[cfg(test)]
    fail_input: bool,
    pub modifiers: Vec<String>,
    pending_keys: Vec<EnigoKey>,
}

enum HeldInput<'a> {
    Key(EnigoKey),
    Button(&'a str),
}

impl Windows {
    pub fn new(monitor: Monitor) -> Self {
        Self {
            cursor: Cursor::center(monitor.screen),
            monitor,
            enigo: None,
            buttons: BTreeSet::new(),
            held_keys: vec![],
            #[cfg(test)]
            key_events: None,
            #[cfg(test)]
            scroll_events: None,
            #[cfg(test)]
            text_events: None,
            #[cfg(test)]
            fail_input: false,
            modifiers: vec![],
            pending_keys: vec![],
        }
    }

    /// Current top-left virtual-desktop pixel origin of the captured monitor/region.
    pub(crate) fn origin(&self) -> (i32, i32) {
        if self.monitor.screen.width > 0 && self.monitor.screen.height > 0 {
            self.monitor.position(Cursor { x: 0, y: 0 })
        } else {
            self.monitor.offset
        }
    }

    async fn with_enigo<F>(&mut self, op: F) -> Result<()>
    where
        F: FnOnce(&mut Enigo) -> Result<()> + Send + 'static,
    {
        #[cfg(test)]
        {
            ensure!(!self.fail_input, "Injected Windows input failure");
            if self.key_events.is_some() {
                return Ok(());
            }
        }
        let enigo = if let Some(existing) = &self.enigo {
            existing.clone()
        } else {
            let created = timeout(
                Duration::from_secs(3),
                tokio::task::spawn_blocking(|| {
                    Enigo::new(&Settings::default())
                        .map_err(|e| anyhow!("Failed to initialize Windows input via enigo: {e}"))
                }),
            )
            .await
            .context("Initializing Windows input timed out")??;
            let shared = Arc::new(Mutex::new(created?));
            self.enigo = Some(shared.clone());
            shared
        };
        timeout(
            Duration::from_secs(3),
            tokio::task::spawn_blocking(move || {
                let mut guard = enigo
                    .lock()
                    .map_err(|_| anyhow!("Windows input lock poisoned"))?;
                op(&mut guard)
            }),
        )
        .await
        .context("Windows input timed out")??
    }

    async fn move_to(&mut self, cursor: Cursor) -> Result<()> {
        // The native SendInput path bypasses with_enigo, including its test double.
        #[cfg(test)]
        if self.key_events.is_some() {
            ensure!(!self.fail_input, "Injected Windows input failure");
            self.cursor = cursor;
            return Ok(());
        }
        let (sx, sy) = self.monitor.position(cursor);
        #[cfg(windows)]
        {
            timeout(
                Duration::from_secs(3),
                tokio::task::spawn_blocking(move || send_virtual_desktop_move(sx, sy)),
            )
            .await
            .context("Windows pointer move timed out")???;
        }
        #[cfg(not(windows))]
        {
            self.with_enigo(move |enigo| {
                enigo
                    .move_mouse(sx, sy, Coordinate::Abs)
                    .map_err(|e| anyhow!("Windows pointer move failed: {e}"))
            })
            .await?;
        }
        self.cursor = cursor;
        Ok(())
    }

    async fn button(&mut self, button: &str, down: bool) -> Result<()> {
        let enigo_button = keys::enigo_button(button)?;
        if down {
            self.buttons.insert(button.to_owned());
        }
        let dir = if down {
            Direction::Press
        } else {
            Direction::Release
        };
        self.with_enigo(move |enigo| {
            enigo
                .button(enigo_button, dir)
                .map_err(|e| anyhow!("Windows mouse button failed: {e}"))
        })
        .await?;
        if !down {
            self.buttons.remove(button);
        }
        Ok(())
    }

    pub(crate) fn has_holds(&self) -> bool {
        !self.buttons.is_empty()
            || !self.held_keys.is_empty()
            || !self.pending_keys.is_empty()
            || !self.modifiers.is_empty()
    }

    async fn release_pending_keys(&mut self) -> Result<()> {
        if !self.pending_keys.is_empty() {
            let keys: Vec<EnigoKey> = self.pending_keys.drain(..).rev().collect();
            #[cfg(test)]
            if let Some(events) = &mut self.key_events {
                for &key in &keys {
                    events.push((key, Direction::Release));
                }
            }
            if self.enigo.is_some() {
                self.with_enigo(move |enigo| {
                    let mut result = Ok(());
                    for key in keys {
                        let release = enigo
                            .key(key, Direction::Release)
                            .map_err(|e| anyhow!("Windows key release failed: {e}"));
                        result = result.and(release);
                    }
                    result
                })
                .await?;
            }
        }
        Ok(())
    }

    async fn start_pointer_modifiers(&mut self) -> Result<()> {
        if self.modifiers.is_empty() || !self.held_keys.is_empty() {
            return Ok(());
        }
        let mods: Vec<EnigoKey> = self
            .modifiers
            .iter()
            .map(|m| keys::enigo_modifier(m))
            .collect::<Result<_>>()?;
        self.pending_keys = mods.clone();
        #[cfg(test)]
        if let Some(events) = &mut self.key_events {
            for &key in &mods {
                events.push((key, Direction::Press));
            }
        }
        self.with_enigo(move |enigo| {
            for key in mods {
                enigo
                    .key(key, Direction::Press)
                    .map_err(|e| anyhow!("Windows modifier press failed: {e}"))?;
            }
            Ok(())
        })
        .await
    }

    async fn press(&mut self, key: &str, mods: &[String]) -> Result<()> {
        if is_alt_f4_combo(key, mods) && self.foreground_is_self_process() {
            bail!("Refused Alt+F4 while Landdive's own control bar has focus");
        }
        self.ensure_foreground_not_uipi_blocked()?;
        let mut enigo_mods: Vec<EnigoKey> = mods
            .iter()
            .map(|m| keys::enigo_modifier(m))
            .collect::<Result<_>>()?;
        let target = match keys::enigo_key(key)? {
            EnigoKey::Unicode(ch) => {
                if let Some((vk, shifted)) = keys::windows_us_vk(ch) {
                    if shifted
                        && !enigo_mods.contains(&EnigoKey::Shift)
                        && !enigo_mods.contains(&EnigoKey::RShift)
                    {
                        enigo_mods.push(EnigoKey::Shift);
                    }
                    EnigoKey::Other(vk)
                } else if enigo_mods.is_empty() {
                    return self.type_part(key).await;
                } else {
                    EnigoKey::Unicode(ch)
                }
            }
            mapped => mapped,
        };
        enigo_mods.retain(|m| !self.held_keys.contains(m));
        self.pending_keys = enigo_mods.clone();
        #[cfg(test)]
        if let Some(events) = &mut self.key_events {
            for &m in &enigo_mods {
                events.push((m, Direction::Press));
            }
            events.push((target, Direction::Click));
            for &m in enigo_mods.iter().rev() {
                events.push((m, Direction::Release));
            }
        }
        self.with_enigo(move |enigo| {
            for &m in &enigo_mods {
                enigo
                    .key(m, Direction::Press)
                    .map_err(|e| anyhow!("Windows modifier press failed: {e}"))?;
            }
            let click_result = enigo
                .key(target, Direction::Click)
                .map_err(|e| anyhow!("Windows key press failed: {e}"));
            let mut release_err = None;
            for &m in enigo_mods.iter().rev() {
                if let Err(e) = enigo.key(m, Direction::Release)
                    && release_err.is_none()
                {
                    release_err = Some(anyhow!("Windows modifier release failed: {e}"));
                }
            }
            click_result?;
            if let Some(err) = release_err {
                return Err(err);
            }
            Ok(())
        })
        .await?;
        self.pending_keys.clear();
        Ok(())
    }

    async fn type_part(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let owned = text.to_owned();
        #[cfg(test)]
        if let Some(events) = &mut self.text_events {
            events.push(owned.clone());
            return self
                .with_enigo(move |enigo| {
                    enigo
                        .text(&owned)
                        .map_err(|e| anyhow!("Windows text input failed: {e}"))
                })
                .await;
        }
        #[cfg(windows)]
        {
            let budget = Duration::from_secs(5).max(Duration::from_millis(
                (owned.chars().count() as u64)
                    .saturating_mul(15)
                    .saturating_add(3000),
            ));
            timeout(
                budget,
                tokio::task::spawn_blocking(move || send_unicode_text(&owned)),
            )
            .await
            .context("Windows text input timed out")???;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            self.with_enigo(move |enigo| {
                enigo
                    .text(&owned)
                    .map_err(|e| anyhow!("Windows text input failed: {e}"))
            })
            .await
        }
    }

    async fn type_text(&mut self, text: &str) -> Result<()> {
        ensure!(!text.contains('\0'), "Invalid text");
        self.ensure_foreground_not_uipi_blocked()?;
        let text = text.replace("\r\n", "\n").replace('\r', "\n");

        #[cfg(windows)]
        {
            #[cfg(test)]
            let is_test_double = self.text_events.is_some();
            #[cfg(not(test))]
            let is_test_double = false;

            if !is_test_double && !text.contains('\t') && should_use_clipboard_paste(&text) {
                let clipboard_text = text.clone();
                let pasted = timeout(
                    Duration::from_secs(5),
                    tokio::task::spawn_blocking(move || {
                        paste_text_via_stealth_clipboard(&clipboard_text)
                    }),
                )
                .await;
                if matches!(pasted, Ok(Ok(Ok(())))) {
                    return Ok(());
                }
                // Fall back seamlessly to KEYEVENTF_UNICODE when clipboard paste is unavailable.
            }
        }

        for chunk in text.split_inclusive(['\n', '\t']) {
            let part = chunk.trim_end_matches(['\n', '\t']);
            if !part.is_empty() {
                self.type_part(part).await?;
            }
            if chunk.ends_with('\n') {
                self.press("enter", &[]).await?;
            }
            if chunk.ends_with('\t') {
                self.press("tab", &[]).await?;
            }
        }
        Ok(())
    }

    async fn hotkey(&mut self, cmd: &Value) -> Result<()> {
        if let Some(name) = cmd["name"].as_str() {
            let Some((key, mods)) = resolve_named_hotkey(name) else {
                bail!("Unsupported hotkey: {name}");
            };
            let mods: Vec<String> = mods.iter().map(|m| (*m).to_owned()).collect();
            return self.press(key, &mods).await;
        }
        let keys: Vec<String> = serde_json::from_value(cmd["keys"].clone())?;
        let (key, mods) = keys.split_last().context("Empty hotkey")?;
        self.press(key, mods).await
    }

    fn foreground_is_self_process(&self) -> bool {
        #[cfg(test)]
        if self.key_events.is_some() {
            return false;
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetForegroundWindow, GetWindowThreadProcessId,
            };
            // SAFETY: querying the foreground window and its owning PID is read-only.
            unsafe {
                let hwnd = GetForegroundWindow();
                if hwnd.is_null() {
                    return false;
                }
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, &mut pid);
                pid != 0 && pid == std::process::id()
            }
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn ensure_not_self_window_at(&self, cursor: Cursor) -> Result<()> {
        #[cfg(test)]
        if self.key_events.is_some() {
            return Ok(());
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::POINT;
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetWindowThreadProcessId, WindowFromPoint,
            };
            let (sx, sy) = self.monitor.position(cursor);
            // SAFETY: read-only hit-test against top-level windows on the current desktop.
            let hits_self = unsafe {
                let hwnd = WindowFromPoint(POINT { x: sx, y: sy });
                if hwnd.is_null() {
                    false
                } else {
                    let mut pid = 0u32;
                    GetWindowThreadProcessId(hwnd, &mut pid);
                    pid != 0 && pid == std::process::id()
                }
            };
            ensure!(
                !hits_self,
                "Refused pointer action at ({sx}, {sy}): coordinates hit Landdive's own control bar — target another location"
            );
        }
        #[cfg(not(windows))]
        {
            let _ = cursor;
        }
        Ok(())
    }

    fn ensure_target_not_uipi_blocked_at(&self, cursor: Cursor) -> Result<()> {
        #[cfg(test)]
        if self.key_events.is_some() {
            return Ok(());
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::POINT;
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetWindowThreadProcessId, WindowFromPoint,
            };
            let (sx, sy) = self.monitor.position(cursor);
            // SAFETY: read-only window hit-test and PID lookup.
            let pid = unsafe {
                let hwnd = WindowFromPoint(POINT { x: sx, y: sy });
                if hwnd.is_null() {
                    0
                } else {
                    let mut pid = 0u32;
                    GetWindowThreadProcessId(hwnd, &mut pid);
                    pid
                }
            };
            if is_pid_uipi_elevated(pid) {
                bail!(
                    "Blocked by Windows UIPI: target window at ({sx}, {sy}) (pid={pid}) is running elevated/administrator. Please handle it manually or restart Landdive as Administrator."
                );
            }
        }
        #[cfg(not(windows))]
        {
            let _ = cursor;
        }
        Ok(())
    }

    fn ensure_foreground_not_uipi_blocked(&self) -> Result<()> {
        #[cfg(test)]
        if self.key_events.is_some() {
            return Ok(());
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetForegroundWindow, GetWindowThreadProcessId,
            };
            // SAFETY: read-only foreground window query.
            let pid = unsafe {
                let hwnd = GetForegroundWindow();
                if hwnd.is_null() {
                    0
                } else {
                    let mut pid = 0u32;
                    GetWindowThreadProcessId(hwnd, &mut pid);
                    pid
                }
            };
            if is_pid_uipi_elevated(pid) {
                bail!(
                    "Blocked by Windows UIPI: active foreground window (pid={pid}) is running elevated/administrator. Please handle it manually or restart Landdive as Administrator."
                );
            }
        }
        Ok(())
    }

    async fn drag(&mut self, cmd: &Value, button: &str) -> Result<()> {
        keys::enigo_button(button)?;
        if let Some(start) = cmd.get("from") {
            let start_cursor = self.cursor.target(start, self.monitor.screen)?;
            self.ensure_not_self_window_at(start_cursor)?;
            self.ensure_target_not_uipi_blocked_at(start_cursor)?;
            self.move_to(start_cursor).await?;
        } else {
            self.ensure_not_self_window_at(self.cursor)?;
            self.ensure_target_not_uipi_blocked_at(self.cursor)?;
        }
        let target = cmd.get("to").unwrap_or(cmd);
        if target.get("x").is_none() && target.get("y").is_none() {
            return self.hold_input(HeldInput::Button(button), true).await;
        }
        let start = self.cursor;
        let end = start.target(target, self.monitor.screen)?;
        self.ensure_not_self_window_at(end)?;
        self.ensure_target_not_uipi_blocked_at(end)?;
        self.hold_input(HeldInput::Button(button), true).await?;
        for i in 1..=8 {
            sleep(Duration::from_millis(15)).await;
            let interpolate = |x: u32, y: u32| (x * (8 - i) + y * i + 4) / 8;
            self.move_to(Cursor {
                x: interpolate(start.x, end.x),
                y: interpolate(start.y, end.y),
            })
            .await?;
        }
        self.hold_input(HeldInput::Button(button), false).await
    }

    async fn key_edge(&mut self, key: EnigoKey, down: bool) -> Result<()> {
        if self.held_keys.contains(&key) == down {
            return Ok(());
        }
        let dir = if down {
            // Record the press before awaiting I/O so cancellation can release it.
            self.held_keys.push(key);
            Direction::Press
        } else {
            Direction::Release
        };
        #[cfg(test)]
        if let Some(events) = &mut self.key_events {
            events.push((key, dir));
        }
        self.with_enigo(move |enigo| {
            enigo
                .key(key, dir)
                .map_err(|e| anyhow!("Windows key event failed: {e}"))
        })
        .await?;
        if !down {
            self.held_keys.retain(|&held| held != key);
        }
        Ok(())
    }

    async fn hold(&mut self, key: &str, down: bool) -> Result<()> {
        if key.is_empty() {
            ensure!(!down, "Missing key, character or button in computer.hold");
            self.release_buttons().await;
            return self.release_held_keys().await;
        }
        if let Ok(target) = keys::enigo_modifier(key) {
            self.modifiers
                .retain(|m| !keys::enigo_modifier(m).is_ok_and(|held| held == target));
            if down {
                self.modifiers.push(key.to_owned());
            }
            if !self.held_keys.is_empty() || !self.buttons.is_empty() {
                self.key_edge(target, down).await?;
            }
            return Ok(());
        }
        let target = match keys::enigo_key(key)? {
            // Enigo can fall back to typing Unicode, even on release.
            EnigoKey::Unicode(c) => match keys::windows_us_vk(c) {
                Some((vk, _)) => EnigoKey::Other(vk),
                None => bail!("Unsupported held key: {key}"),
            },
            key => key,
        };
        self.hold_input(HeldInput::Key(target), down).await
    }

    // A drag can span several commands. Keep deferred modifiers physically down
    // until the last regular key or mouse button is released.
    async fn hold_input(&mut self, input: HeldInput<'_>, down: bool) -> Result<()> {
        if down && matches!(input, HeldInput::Key(_)) {
            self.ensure_foreground_not_uipi_blocked()?;
        }
        let mods = self
            .modifiers
            .iter()
            .map(|m| keys::enigo_modifier(m))
            .collect::<Result<Vec<_>>>()?;
        if down {
            for &m in &mods {
                self.key_edge(m, true).await?;
            }
        }
        match input {
            HeldInput::Key(key) => self.key_edge(key, down).await?,
            HeldInput::Button(button) if self.buttons.contains(button) != down => {
                self.button(button, down).await?;
            }
            HeldInput::Button(_) => {}
        }
        if !down && self.buttons.is_empty() && self.held_keys.iter().all(|k| mods.contains(k)) {
            for m in mods.into_iter().rev() {
                self.key_edge(m, false).await?;
            }
        }
        Ok(())
    }

    fn inspect(&self) -> String {
        let (w, h) = *self.monitor.dimensions.read().unwrap();
        let screen = self.monitor.screen;
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut description = format!("display={w}x{h}; stream={}x{}", screen.width, screen.height);
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
            append_window_info(&mut description, unsafe { GetForegroundWindow() });
        }
        description
    }

    async fn action(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        let button = cmd["button"].as_str().unwrap_or("left");
        match kind {
            "computer.move" => {
                self.move_to(self.cursor.target(cmd, self.monitor.screen)?)
                    .await?
            }
            "computer.click" => {
                let count = cmd
                    .get("count")
                    .or_else(|| cmd.get("clicks"))
                    .map_or(Some(1), Value::as_u64)
                    .context("Invalid click count")?;
                ensure!((1..=3).contains(&count), "Invalid click count");
                keys::enigo_button(button)?;
                let target_cursor = if cmd.get("x").is_some() || cmd.get("y").is_some() {
                    self.cursor.target(cmd, self.monitor.screen)?
                } else {
                    self.cursor
                };
                self.ensure_not_self_window_at(target_cursor)?;
                self.ensure_target_not_uipi_blocked_at(target_cursor)?;
                if cmd.get("x").is_some() || cmd.get("y").is_some() {
                    self.move_to(target_cursor).await?;
                }
                self.start_pointer_modifiers().await?;
                for _ in 0..count {
                    self.button(button, true).await?;
                    self.button(button, false).await?;
                }
                self.release_pending_keys().await?;
            }
            "computer.drag" => self.drag(cmd, button).await?,
            "computer.scroll" => {
                // A lone numeric y is the legacy scroll delta, not a position.
                let vertical = cmd.get("dy").is_some() || cmd.get("delta_y").is_some();
                let legacy = !vertical
                    && cmd.get("x").is_none()
                    && cmd.get("dx").is_none()
                    && cmd.get("delta_x").is_none()
                    && cmd["y"].is_number();
                let (dx, raw_dy) = keys::scroll(cmd);
                let dy = if vertical || legacy { raw_dy } else { 0 };
                let has_pos = !legacy && (cmd.get("x").is_some() || cmd.get("y").is_some());
                let target_cursor = if has_pos {
                    self.cursor.target(cmd, self.monitor.screen)?
                } else {
                    self.cursor
                };
                self.ensure_not_self_window_at(target_cursor)?;
                self.ensure_target_not_uipi_blocked_at(target_cursor)?;
                if has_pos {
                    self.move_to(target_cursor).await?;
                }
                #[cfg(test)]
                if let Some(events) = &mut self.scroll_events {
                    events.push((dx, dy));
                }
                self.start_pointer_modifiers().await?;
                let scroll_result = self
                    .with_enigo(move |enigo| {
                        if dy != 0 {
                            enigo
                                .scroll(-dy, Axis::Vertical)
                                .map_err(|e| anyhow!("Windows vertical scroll failed: {e}"))?;
                        }
                        if dx != 0 {
                            enigo
                                .scroll(-dx, Axis::Horizontal)
                                .map_err(|e| anyhow!("Windows horizontal scroll failed: {e}"))?;
                        }
                        Ok(())
                    })
                    .await;
                let release_result = self.release_pending_keys().await;
                scroll_result?;
                release_result?;
            }
            "computer.hold" | "computer.release" => {
                let down = kind == "computer.hold";
                let field = |name: &str| cmd[name].as_str().filter(|s| !s.is_empty());
                let key = field("key").or_else(|| field("character"));
                if let Some(button) = field("button") {
                    ensure!(key.is_none(), "Ambiguous keyboard and mouse target");
                    let button = button.to_ascii_lowercase();
                    keys::enigo_button(&button)?;
                    if down {
                        let target_cursor = if cmd.get("x").is_some() || cmd.get("y").is_some() {
                            self.cursor.target(cmd, self.monitor.screen)?
                        } else {
                            self.cursor
                        };
                        self.ensure_not_self_window_at(target_cursor)?;
                        self.ensure_target_not_uipi_blocked_at(target_cursor)?;
                        if cmd.get("x").is_some() || cmd.get("y").is_some() {
                            self.move_to(target_cursor).await?;
                        }
                    }
                    self.hold_input(HeldInput::Button(&button), down).await?;
                } else {
                    self.hold(&key.unwrap_or("").to_ascii_lowercase(), down)
                        .await?;
                }
            }
            "computer.press" => {
                let key = cmd["character"]
                    .as_str()
                    .or_else(|| cmd["key"].as_str())
                    .context("Missing key")?;
                self.press(key, &self.modifiers.clone()).await?;
            }
            "computer.hotkey" => self.hotkey(cmd).await?,
            "computer.text" => {
                self.type_text(cmd["text"].as_str().context("Missing text")?)
                    .await?
            }
            "computer.open" => {
                let target = cmd["target"]
                    .as_str()
                    .or_else(|| cmd["app"].as_str())
                    .or_else(|| cmd["url"].as_str())
                    .context("Missing target for computer.open")?
                    .to_owned();
                let opened = timeout(
                    Duration::from_secs(5),
                    tokio::task::spawn_blocking(move || super::win_open::open_target(&target)),
                )
                .await
                .context("Windows open target timed out")???;
                println!("[COMMAND OUTPUT] opened={opened}");
            }
            "computer.inspect" => println!("[COMMAND OUTPUT] {}", self.inspect()),
            _ => bail!("Unsupported command: {kind}"),
        }
        Ok(())
    }

    async fn release_held_keys(&mut self) -> Result<()> {
        self.modifiers.clear();
        let mut result = self.release_pending_keys().await;
        for key in self.held_keys.clone().into_iter().rev() {
            result = result.and(self.key_edge(key, false).await);
        }
        // A stale entry would turn the next hold of that key into a no-op.
        self.held_keys.clear();
        result
    }

    pub async fn execute(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        let result = self.action(kind, cmd).await;
        if result.is_err() {
            self.release_buttons().await;
            if let Err(e) = self.release_held_keys().await {
                eprintln!("[INPUT] Releasing keys: {e:#}");
            }
        }
        result
    }

    async fn release_buttons(&mut self) {
        for button in self.buttons.clone() {
            if let Err(e) = self.button(&button, false).await {
                eprintln!("[INPUT] Releasing {button}: {e:#}");
            }
        }
        // A stale entry would retry a phantom button release on every future cleanup.
        self.buttons.clear();
    }

    pub async fn reset(&mut self) {
        self.release_buttons().await;
        if let Err(e) = self.release_held_keys().await {
            eprintln!("[INPUT] Releasing keys: {e:#}");
        }
        if let Some(enigo) = self.enigo.take() {
            let _ = tokio::task::spawn_blocking(move || drop(enigo)).await;
        }
    }
}

/// Returns `true` when the key + modifier combination is `Alt+F4`.
fn is_alt_f4_combo(key: &str, mods: &[String]) -> bool {
    let key_is_f4 = key.trim().eq_ignore_ascii_case("f4");
    if !key_is_f4 {
        return false;
    }
    mods.iter().any(|m| {
        let lower = m.trim().to_ascii_lowercase().replace('-', "_");
        matches!(
            lower.as_str(),
            "alt"
                | "lalt"
                | "ralt"
                | "left_alt"
                | "right_alt"
                | "menu"
                | "option"
                | "left_option"
                | "right_option"
        )
    })
}

/// Decide whether `text` should prefer stealth clipboard paste (`Ctrl+V` with Win+V exclusion
/// and automatic clipboard restoration) over per-character `KEYEVENTF_UNICODE` synthesis.
///
/// Short pure-ASCII text stays on `KEYEVENTF_UNICODE` for maximum terminal/game compatibility;
/// longer text or multi-line / non-ASCII (e.g. CJK) strings of length >= 4 use clipboard paste.
#[cfg(any(windows, test))]
fn should_use_clipboard_paste(text: &str) -> bool {
    let char_count = text.chars().count();
    if char_count < 4 {
        return false;
    }
    text.chars().any(|c| !c.is_ascii() || c == '\n' || c == '\r') || char_count >= 32
}

#[cfg(windows)]
fn is_current_process_elevated() -> bool {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::sync::OnceLock;
    use windows_sys::Win32::{
        Foundation::HANDLE,
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    static SELF_ELEVATED: OnceLock<bool> = OnceLock::new();
    *SELF_ELEVATED.get_or_init(|| {
        // SAFETY: querying the current process's own token elevation is read-only.
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0
                || token.is_null()
            {
                return false;
            }
            let _guard = OwnedHandle::from_raw_handle(token);
            let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut ret_len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                (&mut elev as *mut TOKEN_ELEVATION).cast(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            );
            ok != 0 && elev.TokenIsElevated != 0
        }
    })
}

/// Detect whether `pid` belongs to a higher-privilege (elevated/administrator) Windows process
/// that UIPI would silently drop synthetic input for.
#[cfg(windows)]
fn is_pid_uipi_elevated(pid: u32) -> bool {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_ACCESS_DENIED, GetLastError, HANDLE},
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        System::Threading::{
            OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };

    if pid == 0 || pid == std::process::id() || is_current_process_elevated() {
        return false;
    }
    // SAFETY: read-only process/token query with automatic RAII handle cleanup.
    unsafe {
        let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc_handle.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let _proc_guard = OwnedHandle::from_raw_handle(proc_handle);
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token) == 0 || token.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let _token_guard = OwnedHandle::from_raw_handle(token);
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        ok != 0 && elev.TokenIsElevated != 0
    }
}

#[cfg(windows)]
fn paste_text_via_stealth_clipboard(text: &str) -> Result<()> {
    use std::mem::size_of;
    use windows_sys::Win32::{
        Foundation::GlobalFree,
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
                OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        },
        UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
        },
    };

    const CF_UNICODETEXT: u32 = 13;
    const VK_CONTROL_U16: u16 = 0x11;
    const VK_V_U16: u16 = b'V' as u16;

    static CLIPBOARD_LOCK: Mutex<()> = Mutex::new(());
    let _lock = CLIPBOARD_LOCK
        .lock()
        .map_err(|_| anyhow!("Windows clipboard lock poisoned"))?;

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: pairs with a successful `OpenClipboard` call on this thread.
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    fn open_clipboard_retry() -> Result<ClipboardGuard> {
        for _ in 0..10 {
            // SAFETY: passing null associates the clipboard temporarily with the current task.
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                return Ok(ClipboardGuard);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        bail!(
            "OpenClipboard failed: {}",
            std::io::Error::last_os_error()
        )
    }

    fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            bail!("Empty clipboard buffer");
        }
        // SAFETY: allocates a GMEM_MOVEABLE block, copies bytes into it, and transfers
        // ownership to Windows upon `SetClipboardData` success (freeing it on any failure).
        unsafe {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            ensure!(!hmem.is_null(), "GlobalAlloc failed for clipboard payload");
            let dst = GlobalLock(hmem).cast::<u8>();
            if dst.is_null() {
                let _ = GlobalFree(hmem);
                bail!("GlobalLock failed for clipboard payload");
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(format, hmem.cast()).is_null() {
                let _ = GlobalFree(hmem);
                bail!(
                    "SetClipboardData({format}) failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        Ok(())
    }

    fn write_stealth_markers() {
        let zero = 0u32.to_ne_bytes();
        // Exclude from Win+V clipboard history, cloud sync, and clipboard monitor chains.
        let formats = unsafe {
            [
                RegisterClipboardFormatW(windows_sys::w!(
                    "ExcludeClipboardContentFromMonitorProcessing"
                )),
                RegisterClipboardFormatW(windows_sys::w!("CanIncludeInClipboardHistory")),
                RegisterClipboardFormatW(windows_sys::w!("CanUploadToCloudClipboard")),
            ]
        };
        for fmt in formats {
            if fmt != 0 {
                let _ = set_clipboard_bytes(fmt, &zero);
            }
        }
    }

    fn read_saved_unicode_text() -> Option<Vec<u8>> {
        // SAFETY: called while clipboard is open on this thread.
        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                return None;
            }
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                return None;
            }
            let size_bytes = GlobalSize(handle);
            if size_bytes < 2 {
                return None;
            }
            let ptr = GlobalLock(handle).cast::<u16>();
            if ptr.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr, size_bytes / 2);
            let nul_pos = slice
                .iter()
                .position(|&u| u == 0)
                .unwrap_or(slice.len().saturating_sub(1));
            let mut out = Vec::with_capacity((nul_pos + 1) * 2);
            for &unit in &slice[..nul_pos] {
                out.extend_from_slice(&unit.to_ne_bytes());
            }
            out.extend_from_slice(&0u16.to_ne_bytes());
            let _ = GlobalUnlock(handle);
            Some(out)
        }
    }

    fn restore_clipboard(saved: Option<Vec<u8>>) {
        let Ok(guard) = open_clipboard_retry() else {
            return;
        };
        unsafe {
            if EmptyClipboard() != 0
                && let Some(bytes) = saved
            {
                let _ = set_clipboard_bytes(CF_UNICODETEXT, &bytes);
                write_stealth_markers();
            }
        }
        drop(guard);
    }

    // Encode text using Windows CRLF line endings + NUL terminator.
    let crlf = text.replace('\n', "\r\n");
    let mut payload_bytes = Vec::with_capacity((crlf.len() + 1) * 2);
    for unit in crlf.encode_utf16() {
        payload_bytes.extend_from_slice(&unit.to_ne_bytes());
    }
    payload_bytes.extend_from_slice(&0u16.to_ne_bytes());

    let saved = {
        let guard = open_clipboard_retry()?;
        let saved = read_saved_unicode_text();
        // SAFETY: clipboard is open on this thread.
        let emptied = unsafe { EmptyClipboard() != 0 };
        if !emptied {
            drop(guard);
            bail!(
                "EmptyClipboard failed: {}",
                std::io::Error::last_os_error()
            );
        }
        if let Err(err) = set_clipboard_bytes(CF_UNICODETEXT, &payload_bytes) {
            drop(guard);
            restore_clipboard(saved);
            return Err(err);
        }
        write_stealth_markers();
        drop(guard);
        saved
    };

    // Synthesize Ctrl+V atomically after releasing the clipboard so the target app can open it.
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_CONTROL_U16,
                    wScan: 0,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_V_U16,
                    wScan: 0,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_V_U16,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_CONTROL_U16,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    ];
    let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        restore_clipboard(saved);
        bail!(
            "Windows SendInput Ctrl+V failed ({sent}/{}): {}",
            inputs.len(),
            std::io::Error::last_os_error()
        );
    }

    // Give the focused app time to consume CF_UNICODETEXT before restoring prior clipboard data.
    std::thread::sleep(Duration::from_millis(60));
    restore_clipboard(saved);
    Ok(())
}

/// Resolve named Windows shortcuts into `(key, modifiers)`.
pub(crate) fn resolve_named_hotkey(name: &str) -> Option<(&'static str, &'static [&'static str])> {
    match name.to_ascii_lowercase().as_str() {
        "spotlight" | "spotlight_window" => Some(("win", &[])),
        "show_desktop" => Some(("d", &["win"])),
        "task_view" => Some(("tab", &["win"])),
        "settings" => Some(("i", &["win"])),
        "explorer" | "file_explorer" => Some(("e", &["win"])),
        "run_dialog" | "run" => Some(("r", &["win"])),
        "task_manager" => Some(("esc", &["ctrl", "shift"])),
        "switch_window" => Some(("tab", &["alt"])),
        "space_left" => Some(("left", &["ctrl", "win"])),
        "space_right" => Some(("right", &["ctrl", "win"])),
        _ => None,
    }
}

/// Encode text into grapheme-cluster-preserving UTF-16 batches of at most 20
/// code units. Splits only on extended grapheme boundaries so ZWJ emoji families,
/// combining marks, variation selectors and regional-indicator flags never split.
#[cfg(any(windows, test))]
fn utf16_char_batches(text: &str) -> Vec<Vec<u16>> {
    use unicode_segmentation::UnicodeSegmentation;
    const MAX_UTF16_UNITS: usize = 20;
    let mut batches: Vec<Vec<u16>> = Vec::new();
    let mut current: Vec<u16> = Vec::new();
    for grapheme in text.graphemes(true) {
        let enc: Vec<u16> = grapheme.encode_utf16().collect();
        if enc.len() > MAX_UTF16_UNITS {
            if !current.is_empty() {
                batches.push(std::mem::take(&mut current));
            }
            batches.push(enc);
        } else {
            if current.len() + enc.len() > MAX_UTF16_UNITS && !current.is_empty() {
                batches.push(std::mem::take(&mut current));
            }
            current.extend_from_slice(&enc);
        }
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

#[cfg(windows)]
fn send_unicode_text(text: &str) -> Result<()> {
    use std::mem::size_of;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, SendInput,
    };

    let batches = utf16_char_batches(text);
    let last_idx = batches.len().saturating_sub(1);
    for (idx, units) in batches.into_iter().enumerate() {
        let mut inputs = Vec::with_capacity(units.len() * 2);
        for unit in units {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0,
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0,
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            )
        };
        ensure!(
            sent == inputs.len() as u32,
            "Windows SendInput Unicode text failed ({sent}/{}): {}",
            inputs.len(),
            std::io::Error::last_os_error()
        );
        if idx < last_idx {
            // Gentle 3ms pacing avoids dropped characters in Win11 Notepad/Electron/WeChat.
            std::thread::sleep(Duration::from_millis(3));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn current_virtual_desktop() -> VirtualDesktop {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    unsafe {
        VirtualDesktop {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

#[cfg(windows)]
fn send_virtual_desktop_move(target_x: i32, target_y: i32) -> Result<()> {
    use std::mem::size_of;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, SendInput,
    };

    let desktop = current_virtual_desktop();
    let (dx, dy) = virtual_desktop_absolute(target_x, target_y, desktop)?;
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let sent = unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
    if sent != 1 {
        let err = std::io::Error::last_os_error();
        let uipi_hint = if matches!(err.raw_os_error(), Some(0) | Some(5)) {
            " (may be blocked by Windows UIPI if an elevated window has focus)"
        } else {
            ""
        };
        bail!("Windows SendInput pointer move failed: {err}{uipi_hint}");
    }
    Ok(())
}

#[cfg(windows)]
fn append_window_info(description: &mut String, hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetWindowTextW, GetWindowThreadProcessId,
    };
    if hwnd.is_null() {
        return;
    }
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len > 0 {
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        if !title.trim().is_empty() {
            description.push_str(&format!("; active_title={}", title.trim()));
        }
    }
    let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len > 0 {
        let class = String::from_utf16_lossy(&buf[..len as usize]);
        description.push_str(&format!("; active_class={class}"));
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid != 0
        && let Some(name) = process_name(pid)
    {
        description.push_str(&format!("; active_process={name}"));
    }
}

#[cfg(windows)]
fn process_name(pid: u32) -> Option<String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    // Protected processes can deny even a limited query. Keep the class and title.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            process.as_raw_handle(),
            PROCESS_NAME_WIN32,
            path.as_mut_ptr(),
            &mut len,
        )
    };
    if ok == 0 {
        return None;
    }
    // Only the executable name belongs in command output, never its directory.
    let path = String::from_utf16_lossy(&path[..len as usize]);
    Some(
        std::path::Path::new(&path)
            .file_name()?
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::capture::Compositor;
    use serde_json::json;

    #[cfg(windows)]
    #[test]
    fn inspect_reads_a_message_only_window_without_exposing_its_process_path() -> Result<()> {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE,
        };
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                windows_sys::w!("STATIC"),
                windows_sys::w!("Freefall — test"),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                null_mut(),
                null(),
            )
        };
        ensure!(!hwnd.is_null(), "{}", std::io::Error::last_os_error());
        let mut description = String::new();
        append_window_info(&mut description, hwnd);
        unsafe { DestroyWindow(hwnd) };
        assert!(description.contains("active_title=Freefall — test"));
        assert!(
            description
                .to_ascii_lowercase()
                .contains("active_class=static")
        );
        let exe = std::env::current_exe()?;
        let file_name = exe.file_name().unwrap().to_string_lossy();
        assert!(description.contains(&format!("active_process={file_name}")));
        assert!(!description.contains('\\'));
        Ok(())
    }

    #[tokio::test]
    async fn windows_input_tracks_modifiers_and_initializes_enigo_lazily() -> Result<()> {
        let mut win = Windows::new(Monitor::default_for(Compositor::Windows));
        assert!(win.enigo.is_none());
        win.execute("computer.hold", &json!({"key": "ctrl"}))
            .await?;
        win.execute("computer.hold", &json!({"key": "shift"}))
            .await?;
        assert_eq!(win.modifiers, ["ctrl", "shift"]);
        assert!(win.enigo.is_none());

        win.execute("computer.release", &json!({"key": "ctrl"}))
            .await?;
        assert_eq!(win.modifiers, ["shift"]);

        win.execute("computer.release", &json!({})).await?;
        assert!(win.modifiers.is_empty());

        let err = win
            .execute("computer.hotkey", &json!({"name": "nonexistent"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Unsupported hotkey"));
        assert!(win.enigo.is_none());

        win.reset().await;
        Ok(())
    }

    fn recording_input() -> Windows {
        let mut win = Windows::new(Monitor::default_for(Compositor::Windows));
        win.key_events = Some(vec![]);
        win.scroll_events = Some(vec![]);
        win.text_events = Some(vec![]);
        win
    }

    #[tokio::test]
    async fn holds_characters_once_and_releases_individual_keys() -> Result<()> {
        use Direction::{Press, Release};
        let mut win = recording_input();
        let key = json!({"key": "", "character": "w"});
        let alias = json!({"key": "W"});
        let digit = json!({"character": "2"});
        win.execute("computer.hold", &key).await?;
        win.execute("computer.hold", &alias).await?;
        win.execute("computer.hold", &digit).await?;
        assert!(win.modifiers.is_empty());
        win.execute("computer.release", &alias).await?;
        win.execute("computer.release", &key).await?;
        let w = EnigoKey::Other(u32::from(b'W'));
        let two = EnigoKey::Other(u32::from(b'2'));
        assert_eq!(win.held_keys, [two]);
        win.execute("computer.release", &Value::Null).await?;
        assert_eq!(
            win.key_events.unwrap(),
            [(w, Press), (two, Press), (w, Release), (two, Release)]
        );
        Ok(())
    }

    #[tokio::test]
    async fn holds_arrows_separately_from_mouse_buttons() -> Result<()> {
        let mut win = recording_input();
        let arrow = json!({"key": "left"});
        let button = json!({"key": "", "button": "left"});
        win.execute("computer.hold", &arrow).await?;
        win.execute("computer.hold", &button).await?;
        assert!(win.buttons.contains("left"));
        win.execute("computer.release", &button).await?;
        assert_eq!(win.held_keys, [EnigoKey::LeftArrow]);
        win.reset().await;
        assert!(win.held_keys.is_empty() && win.buttons.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn holds_modifiers_only_while_regular_keys_are_down() -> Result<()> {
        let mut win = recording_input();
        win.hold("ctrl", true).await?;
        win.hold("up", true).await?;
        assert_eq!(win.held_keys, [EnigoKey::Control, EnigoKey::UpArrow]);
        win.start_pointer_modifiers().await?;
        assert!(win.pending_keys.is_empty());
        win.hold("control", false).await?;
        assert_eq!(win.held_keys, [EnigoKey::UpArrow]);
        win.hold("ctrl", true).await?;
        win.hold("up", false).await?;
        assert!(win.held_keys.is_empty());
        assert_eq!(win.modifiers, ["ctrl"]);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_holds_release_previous_keys() -> Result<()> {
        let mut win = recording_input();
        for invalid in [
            json!({}),
            json!({"key": "unknown"}),
            json!({"character": "ab"}),
            json!({"button": "left", "key": "a"}),
        ] {
            win.hold("space", true).await?;
            assert!(win.execute("computer.hold", &invalid).await.is_err());
            assert!(win.held_keys.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn failed_cleanup_does_not_leave_stale_held_keys() -> Result<()> {
        let mut win = recording_input();
        let hold = json!({"character": "a"});
        win.fail_input = true;
        assert!(win.execute("computer.hold", &hold).await.is_err());
        assert!(win.held_keys.is_empty());
        win.fail_input = false;
        win.execute("computer.hold", &hold).await?;
        let a = EnigoKey::Other(u32::from(b'A'));
        assert_eq!(win.held_keys, [a]);
        assert_eq!(
            win.key_events.unwrap(),
            [
                (a, Direction::Press),
                (a, Direction::Release),
                (a, Direction::Press)
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn press_and_hotkey_use_us_virtual_keys_for_ascii_and_shifted_chords() -> Result<()> {
        use Direction::{Click, Press, Release};
        let mut win = recording_input();

        // Ctrl+c uses VK_C (layout-independent) instead of Key::Unicode.
        win.execute("computer.hotkey", &json!({"keys": ["ctrl", "c"]}))
            .await?;
        // Ctrl++ uses Shift + VK_OEM_PLUS instead of enigo's unmasked VkKeyScanExW bug.
        win.execute("computer.hotkey", &json!({"keys": ["ctrl", "+"]}))
            .await?;
        // Space press uses real VK_SPACE, not Unicode text.
        win.execute("computer.press", &json!({"character": " "}))
            .await?;
        // Unmodified ASCII key press uses VK_K for app/game shortcuts.
        win.execute("computer.press", &json!({"character": "k"}))
            .await?;
        // Non-ASCII unmodified press still routes through Unicode text input.
        win.execute("computer.press", &json!({"character": "é"}))
            .await?;

        let vk_c = EnigoKey::Other(u32::from(b'C'));
        let vk_plus = EnigoKey::Other(0xBB);
        let vk_k = EnigoKey::Other(u32::from(b'K'));
        assert_eq!(
            win.key_events.unwrap(),
            [
                (EnigoKey::Control, Press),
                (vk_c, Click),
                (EnigoKey::Control, Release),
                (EnigoKey::Control, Press),
                (EnigoKey::Shift, Press),
                (vk_plus, Click),
                (EnigoKey::Shift, Release),
                (EnigoKey::Control, Release),
                (EnigoKey::Space, Click),
                (vk_k, Click),
            ]
        );
        assert_eq!(win.text_events.unwrap(), ["é"]);
        Ok(())
    }

    #[tokio::test]
    async fn holds_punctuation_keys_via_us_virtual_keys() -> Result<()> {
        use Direction::{Press, Release};
        let mut win = recording_input();

        win.execute("computer.hold", &json!({"character": "-"}))
            .await?;
        win.execute("computer.hold", &json!({"key": "bracketleft"}))
            .await?;
        assert_eq!(
            win.held_keys,
            [EnigoKey::Other(0xBD), EnigoKey::Other(0xDB)]
        );
        win.execute("computer.release", &json!({"key": "minus"}))
            .await?;
        assert_eq!(win.held_keys, [EnigoKey::Other(0xDB)]);
        win.execute("computer.release", &json!({})).await?;
        assert!(win.held_keys.is_empty());

        // Non-ASCII characters still reject cleanly and leave no stale holds.
        assert!(
            win.execute("computer.hold", &json!({"character": "é"}))
                .await
                .is_err()
        );
        assert_eq!(
            win.key_events.unwrap(),
            [
                (EnigoKey::Other(0xBD), Press),
                (EnigoKey::Other(0xDB), Press),
                (EnigoKey::Other(0xBD), Release),
                (EnigoKey::Other(0xDB), Release),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn recorded_pointer_moves_honor_input_failures_without_moving_the_cursor() {
        let mut win = recording_input();
        let initial = win.cursor;
        win.fail_input = true;
        let err = win
            .execute("computer.move", &json!({"x": 25, "y": 50}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Injected Windows input failure"));
        assert_eq!(win.cursor, initial);
    }

    #[tokio::test]
    async fn scroll_moves_to_position_and_disambiguates_legacy_y() -> Result<()> {
        let mut win = recording_input();
        let initial = win.cursor;

        // Legacy lone `y` scrolls vertically without moving the cursor.
        win.execute("computer.scroll", &json!({"y": -120})).await?;
        assert_eq!(win.cursor, initial);

        // Positional `(x, y)` with horizontal `dx` moves cursor and does NOT scroll vertically.
        win.execute("computer.scroll", &json!({"x": 200, "y": 300, "dx": 80}))
            .await?;
        assert_eq!(win.cursor, Cursor { x: 200, y: 300 });

        // Positional `(x, y)` with explicit `dy` moves cursor and scrolls vertically.
        win.execute("computer.scroll", &json!({"x": 400, "y": 500, "dy": -160}))
            .await?;
        assert_eq!(win.cursor, Cursor { x: 400, y: 500 });

        assert_eq!(win.scroll_events.unwrap(), [(0, -3), (2, 0), (0, -4)]);
        Ok(())
    }

    #[tokio::test]
    async fn split_drags_keep_modifiers_until_the_last_held_input_is_released() -> Result<()> {
        use Direction::{Press, Release};
        for kind in ["computer.hold", "computer.drag"] {
            let mut win = recording_input();
            win.hold("shift", true).await?;
            win.execute(kind, &json!({"button": "left"})).await?;
            assert_eq!(win.held_keys, [EnigoKey::Shift]);
            win.execute("computer.move", &json!({"x": 150, "y": 90}))
                .await?;
            win.hold("ctrl", true).await?;
            win.hold("space", true).await?;
            win.hold("space", false).await?;
            assert_eq!(win.held_keys, [EnigoKey::Shift, EnigoKey::Control]);
            win.execute("computer.release", &json!({"button": "left"}))
                .await?;
            assert!(win.buttons.is_empty() && win.held_keys.is_empty());
            assert_eq!(win.modifiers, ["shift", "ctrl"]);
            assert_eq!(
                win.key_events.unwrap(),
                [
                    (EnigoKey::Shift, Press),
                    (EnigoKey::Control, Press),
                    (EnigoKey::Space, Press),
                    (EnigoKey::Space, Release),
                    (EnigoKey::Control, Release),
                    (EnigoKey::Shift, Release),
                ]
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn drag_and_button_hold_apply_modifiers_coordinates_and_cleanup() -> Result<()> {
        use Direction::{Press, Release};
        let mut win = recording_input();

        win.execute("computer.hold", &json!({"key": "shift"}))
            .await?;
        win.execute(
            "computer.drag",
            &json!({"from": {"x": 100, "y": 100}, "to": {"x": 200, "y": 150}}),
        )
        .await?;
        assert_eq!(win.cursor, Cursor { x: 200, y: 150 });
        assert!(win.buttons.is_empty());
        assert_eq!(win.modifiers, ["shift"]);
        assert_eq!(
            win.key_events.as_ref().unwrap(),
            &[(EnigoKey::Shift, Press), (EnigoKey::Shift, Release)]
        );

        // Button hold honors x/y coordinates and clears stale button state even if cleanup fails.
        win.execute(
            "computer.hold",
            &json!({"button": "left", "x": 320, "y": 240}),
        )
        .await?;
        assert_eq!(win.cursor, Cursor { x: 320, y: 240 });
        assert!(win.buttons.contains("left"));

        win.fail_input = true;
        win.reset().await;
        assert!(win.buttons.is_empty());
        assert!(win.modifiers.is_empty());
        Ok(())
    }

    fn windows_floor_inverse(dx: i32, dy: i32, desktop: VirtualDesktop) -> (i32, i32) {
        let px = desktop.x + ((i64::from(dx) * i64::from(desktop.width)) / 65_536) as i32;
        let py = desktop.y + ((i64::from(dy) * i64::from(desktop.height)) / 65_536) as i32;
        (px, py)
    }

    fn windows_round_inverse(dx: i32, dy: i32, desktop: VirtualDesktop) -> (i32, i32) {
        let axis = |n: i32, origin: i32, extent: i32| {
            if extent <= 1 {
                origin
            } else {
                origin + ((f64::from(n) * f64::from(extent - 1)) / 65_535.0).round() as i32
            }
        };
        (
            axis(dx, desktop.x, desktop.width),
            axis(dy, desktop.y, desktop.height),
        )
    }

    #[test]
    fn virtual_desktop_absolute_maps_negative_offsets_and_mixed_dpi_seams_exactly() -> Result<()> {
        // 1080p @ 100% left of 4K @ 150% primary, plus 1440p @ 125% above primary.
        let desktop = VirtualDesktop {
            x: -1920,
            y: -1440,
            width: 5760,
            height: 3600,
        };
        let points = [
            // Far top-left of virtual desktop (negative X and negative Y)
            (-1920, -1440),
            // Left monitor corners & center
            (-1920, 540),
            (-960, 1080),
            (-1, 1619),
            // Exact seam between left monitor (x = -1) and primary (x = 0)
            (-1, 0),
            (0, 0),
            // Upper monitor corners & seam with primary (y = -1 vs y = 0)
            (640, -1440),
            (1920, -720),
            (1920, -1),
            (1920, 0),
            // Primary monitor center and bottom-right corner
            (1920, 1080),
            (3839, 2159),
        ];
        for (x, y) in points {
            let (dx, dy) = virtual_desktop_absolute(x, y, desktop)?;
            assert!((0..=65_535).contains(&dx), "dx out of range: {dx}");
            assert!((0..=65_535).contains(&dy), "dy out of range: {dy}");
            assert_eq!(
                windows_floor_inverse(dx, dy, desktop),
                (x, y),
                "floor inverse mismatch for ({x}, {y}) -> ({dx}, {dy})"
            );
            assert_eq!(
                windows_round_inverse(dx, dy, desktop),
                (x, y),
                "round inverse mismatch for ({x}, {y}) -> ({dx}, {dy})"
            );
        }

        // Out-of-bounds targets clamp cleanly inside [0, 65535].
        let (min_dx, min_dy) = virtual_desktop_absolute(-99_999, -99_999, desktop)?;
        assert_eq!(
            windows_floor_inverse(min_dx, min_dy, desktop),
            (-1920, -1440)
        );
        let (max_dx, max_dy) = virtual_desktop_absolute(99_999, 99_999, desktop)?;
        assert_eq!(windows_floor_inverse(max_dx, max_dy, desktop), (3839, 2159));

        // Invalid desktop sizes fail cleanly without division by zero.
        assert!(
            virtual_desktop_absolute(
                0,
                0,
                VirtualDesktop {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 1080
                }
            )
            .is_err()
        );
        assert!(
            virtual_desktop_absolute(
                0,
                0,
                VirtualDesktop {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 0
                }
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn windows_pointer_pipeline_aligns_single_non_primary_and_all_monitor_layouts() -> Result<()> {
        use crate::{backend::capture::WindowsMonitorInfo, options::Monitors};

        let monitors = vec![
            WindowsMonitorInfo {
                index: 1,
                id: 101,
                device_name: r"\\.\DISPLAY1".into(),
                friendly_name: "Dell U2720Q".into(),
                rect: (0, 0, 3840, 2160),
                scale_percent: 150,
                is_primary: true,
            },
            WindowsMonitorInfo {
                index: 2,
                id: 102,
                device_name: r"\\.\DISPLAY2".into(),
                friendly_name: "LG UltraGear".into(),
                rect: (-1920, 540, 1920, 1080),
                scale_percent: 100,
                is_primary: false,
            },
        ];
        let desktop = VirtualDesktop {
            x: -1920,
            y: 0,
            width: 5760,
            height: 2160,
        };

        // Single non-primary monitor at negative X offset.
        let left_only =
            Monitor::from_windows_monitors(&monitors, &Monitors::Select("DISPLAY2".into()))?;
        let center_cursor = Cursor::center(left_only.screen);
        let (sx, sy) = left_only.position(center_cursor);
        assert_eq!((sx, sy), (-960, 1080));
        let (dx, dy) = virtual_desktop_absolute(sx, sy, desktop)?;
        assert_eq!(windows_floor_inverse(dx, dy, desktop), (-960, 1080));

        // --monitors all spanning both monitors.
        let all = Monitor::from_windows_monitors(&monitors, &Monitors::All)?;
        let views = all.views();
        assert_eq!(views.len(), 2);
        for (view, expected_center) in [
            (views[0].1, (1920, 1080)), // Primary
            (views[1].1, (-960, 1080)), // Left
        ] {
            let cursor = Cursor {
                x: (view.x + view.width / 2.0).round() as u32,
                y: (view.y + view.height / 2.0).round() as u32,
            };
            let (sx, sy) = all.position(cursor);
            assert!(
                (sx - expected_center.0).abs() <= 4 && (sy - expected_center.1).abs() <= 4,
                "expected {expected_center:?}, got ({sx}, {sy})"
            );
            let (dx, dy) = virtual_desktop_absolute(sx, sy, desktop)?;
            assert_eq!(windows_floor_inverse(dx, dy, desktop), (sx, sy));
        }
        Ok(())
    }

    #[test]
    fn named_hotkeys_and_unicode_utf16_batches_cover_windows_shortcuts_and_cjk_emoji() {
        assert_eq!(resolve_named_hotkey("spotlight"), Some(("win", &[][..])));
        assert_eq!(resolve_named_hotkey("show_desktop"), Some(("d", &["win"][..])));
        assert_eq!(resolve_named_hotkey("task_view"), Some(("tab", &["win"][..])));
        assert_eq!(resolve_named_hotkey("settings"), Some(("i", &["win"][..])));
        assert_eq!(resolve_named_hotkey("explorer"), Some(("e", &["win"][..])));
        assert_eq!(resolve_named_hotkey("run_dialog"), Some(("r", &["win"][..])));
        assert_eq!(
            resolve_named_hotkey("task_manager"),
            Some(("esc", &["ctrl", "shift"][..]))
        );
        assert_eq!(
            resolve_named_hotkey("switch_window"),
            Some(("tab", &["alt"][..]))
        );
        assert_eq!(
            resolve_named_hotkey("space_left"),
            Some(("left", &["ctrl", "win"][..]))
        );
        assert_eq!(
            resolve_named_hotkey("space_right"),
            Some(("right", &["ctrl", "win"][..]))
        );
        assert_eq!(resolve_named_hotkey("unknown"), None);

        // 5 UTF-16 units fit into one <=20-unit SendInput batch atomically.
        let batches = utf16_char_batches("你好！🚀");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0], vec!['你' as u16, '好' as u16, '！' as u16, 0xD83D, 0xDE80]);

        // ZWJ family emoji, combining accent and flag must never split across batches.
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        let flag = "\u{1F1E8}\u{1F1F3}";
        let accented = "e\u{301}";
        let long = format!("{family}{flag}{accented}-中文测试内容-{}", "a".repeat(60));
        let long_batches = utf16_char_batches(&long);
        assert!(long_batches.iter().all(|b| b.len() <= 20), "each batch <= 20 UTF-16 units");
        let joined: Vec<u16> = long_batches.concat();
        let decoded = String::from_utf16(&joined).unwrap();
        assert_eq!(decoded, long, "round-trip text identical");
        let cluster_batches = utf16_char_batches(family);
        assert_eq!(cluster_batches.len(), 1, "single ZWJ family cluster stays in one batch");
        assert_eq!(utf16_char_batches(accented), vec![accented.encode_utf16().collect::<Vec<u16>>()]);
    }

    #[tokio::test]
    async fn windows_open_validates_target_and_origin_reflects_monitor() -> Result<()> {
        use crate::{backend::capture::WindowsMonitorInfo, options::Monitors};

        let monitors = vec![WindowsMonitorInfo {
            index: 1,
            id: 10,
            device_name: r"\\.\DISPLAY2".into(),
            friendly_name: "Left".into(),
            rect: (-1920, 540, 1920, 1080),
            scale_percent: 100,
            is_primary: false,
        }];
        let mon = Monitor::from_windows_monitors(&monitors, &Monitors::All)?;
        let mut win = Windows::new(mon);
        assert_eq!(win.origin(), (-1920, 540));

        assert!(
            win.execute("computer.open", &json!({}))
                .await
                .is_err()
        );
        let blocked = win
            .execute("computer.open", &json!({"target": "payload.bat"}))
            .await
            .unwrap_err();
        assert!(blocked.to_string().contains("Blocked"));
        Ok(())
    }

    #[test]
    fn alt_f4_combo_detection_handles_case_and_aliases() {
        assert!(is_alt_f4_combo("f4", &["alt".into()]));
        assert!(is_alt_f4_combo("F4", &["Ctrl".into(), "Menu".into()]));
        assert!(is_alt_f4_combo("f4", &["lalt".into()]));
        assert!(is_alt_f4_combo("f4", &["left_alt".into()]));
        assert!(is_alt_f4_combo("f4", &["right_alt".into()]));
        assert!(is_alt_f4_combo("f4", &["right_option".into()]));
        assert!(is_alt_f4_combo("f4", &["left_option".into()]));
        assert!(!is_alt_f4_combo("f4", &["ctrl".into()]));
        assert!(!is_alt_f4_combo("f5", &["alt".into()]));
        assert!(!is_alt_f4_combo("f4", &[]));
    }

    #[test]
    fn clipboard_paste_heuristic_selects_cjk_multiline_and_long_text_only() {
        assert!(!should_use_clipboard_paste(""));
        assert!(!should_use_clipboard_paste("abc"));
        assert!(!should_use_clipboard_paste("hello world"));
        assert!(!should_use_clipboard_paste("你好啊")); // < 4 chars stays on KEYEVENTF_UNICODE
        assert!(should_use_clipboard_paste("你好世界")); // 4 CJK chars -> stealth clipboard
        assert!(should_use_clipboard_paste("a\nbc")); // 4 chars with newline -> stealth clipboard
        assert!(should_use_clipboard_paste(
            "this is a long ascii sentence exceeding thirty two characters"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn uipi_self_pid_and_zero_pid_are_never_flagged_elevated() {
        assert!(!is_pid_uipi_elevated(0));
        assert!(!is_pid_uipi_elevated(std::process::id()));
    }
}
