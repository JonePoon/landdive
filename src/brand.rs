//! Centralized Landdive brand identity, window metadata, and endpoint constants.

pub const ICON: &[u8] = include_bytes!("brand/mark.png");
pub const WORDMARK: &[u8] = include_bytes!("brand/wordmark.png");
pub const WORDMARK_DARK: &[u8] = include_bytes!("brand/wordmark-dark.png");

pub const APP_NAME: &str = "Landdive";
pub const SHORT_NAME: &str = "LDive";
pub const APP_ID: &str = "com.landdive.desktop";
pub const OVERLAY_WINDOW_CLASS: &str = "LanddiveOverlayWindow";
pub const OVERLAY_WINDOW_TITLE: &str = "landdive-overlay";
pub const TRAY_THREAD_NAME: &str = "landdive-tray";
pub const CONFIG_DIR_NAME: &str = "landdive";
pub const UPDATE_REPO: &str = "JonePoon/landdive";
pub const PUBLISHER: &str = "Landdive";
pub const CLOUD_GATEWAY_URL: &str = "https://api.landdive.ai/v1";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brand_constants_are_non_empty_and_consistent() {
        assert!(!ICON.is_empty());
        assert!(!WORDMARK.is_empty());
        assert!(!WORDMARK_DARK.is_empty());
        assert_eq!(APP_NAME, "Landdive");
        assert_eq!(SHORT_NAME, "LDive");
        assert_eq!(APP_ID, "com.landdive.desktop");
        assert_eq!(OVERLAY_WINDOW_CLASS, "LanddiveOverlayWindow");
        assert_eq!(OVERLAY_WINDOW_TITLE, "landdive-overlay");
        assert_eq!(TRAY_THREAD_NAME, "landdive-tray");
        assert_eq!(CONFIG_DIR_NAME, "landdive");
        assert_eq!(UPDATE_REPO, "JonePoon/landdive");
        assert_eq!(PUBLISHER, "Landdive");
        assert!(CLOUD_GATEWAY_URL.starts_with("https://"));
    }
}
