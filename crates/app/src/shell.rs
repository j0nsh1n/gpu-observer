//! Pure window navigation and visibility rules for the GPU Observer desktop shell.
//!
//! No Tauri runtime types live here so every security and visibility rule can
//! be unit-tested without starting a webview.

/// Base window title when idle or viewing without an active CSV recording.
pub const WINDOW_TITLE: &str = "GPU Observer";
/// Window title while a CSV recording is active so recording is never silent.
pub const WINDOW_TITLE_RECORDING: &str = "GPU Observer — Recording";

/// Allows only the bundled frontend (`tauri://localhost/...`) with no port,
/// no credentials, and no control characters or backslashes. Every external
/// URL, `file://`, `asset://`, `javascript:`, and `data:` navigation is denied.
pub fn allow_navigation(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > 2048
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b < 0x20 || b == 0x7f || b == b'\\')
    {
        return false;
    }
    let Some((scheme, rest)) = raw.split_once(':') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("tauri") {
        return false;
    }
    let Some(rest) = rest.strip_prefix("//") else {
        return false;
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return false;
    }
    authority.eq_ignore_ascii_case("localhost")
}

/// True only when the window is visible and not minimised.
pub fn is_window_viewing(visible: bool, minimized: bool) -> bool {
    visible && !minimized
}

/// Selects the window title for the current recording state.
pub fn window_title(recording: bool) -> &'static str {
    if recording {
        WINDOW_TITLE_RECORDING
    } else {
        WINDOW_TITLE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_allows_only_bundled_tauri_localhost() {
        let allowed = [
            "tauri://localhost/",
            "tauri://localhost/index.html",
            "tauri://localhost/styles.css",
            "TAURI://LocalHost/index.html#view=both",
        ];
        for url in allowed {
            assert!(allow_navigation(url), "expected allowed: {url}");
        }

        let blocked = [
            "",
            "http://127.0.0.1:8095/",
            "https://example.com/",
            "http://tauri.localhost/",
            "http://ipc.localhost/observer_live",
            "ipc://localhost/observer_live",
            "asset://localhost/etc/passwd",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "tauri://evil/",
            "tauri://localhost:8080/",
            "tauri://user@localhost/",
            "tauri://localhost\\@evil/",
            "tauri://localhost/\n",
        ];
        for url in blocked {
            assert!(!allow_navigation(url), "expected blocked: {url}");
        }
    }

    #[test]
    fn window_viewing_requires_visible_and_not_minimized() {
        assert!(is_window_viewing(true, false));
        assert!(!is_window_viewing(false, false));
        assert!(!is_window_viewing(true, true));
        assert!(!is_window_viewing(false, true));
    }

    #[test]
    fn title_reflects_recording_state() {
        assert_eq!(window_title(false), "GPU Observer");
        assert!(window_title(true).contains("Recording"));
    }
}
