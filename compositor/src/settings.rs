//! The `WESTON_RDP_*` environment variables WSLg's Weston reads, which this compositor honors
//! where it has the feature: set in `.wslgconfig`, WSLGd passes them to the compositor.
//!
//! - `WESTON_RDP_CLIPBOARD`, `WESTON_RDP_AUDIO_PLAYBACK`, `WESTON_RDP_AUDIO_CAPTURE`,
//!   `WESTON_RDP_APPLIST`, `WESTON_RDP_SHARED_MEMORY` (graphics redirection): `false` turns the
//!   feature off.
//! - `WESTON_RDP_DISABLE_AUDIO_PLAYBACK_DYNAMIC_VIRTUAL_CHANNEL`: `true` sends audio output on the
//!   RDPSND static channel instead of AUDIO_PLAYBACK_DVC.
//! - `WESTON_RDP_MONITOR_REFRESH_RATE`: how often apps may draw, per second (60).
//! - `WESTON_RDP_WINDOW_SHADOW_REMOTING`: `false` leaves the shadows apps draw around their
//!   windows out of the client's windows, which the client then resizes from margins at their
//!   edges, when it can. Maximized and fullscreen windows leave them out either way.
//! - `WESTON_RDP_WINDOW_ZORDER_SYNC`, `WESTON_RDP_WINDOW_SNAP_ARRANGE`,
//!   `WESTON_RDP_APPEND_DISTRONAME_TITLE`: `false` turns the behavior off.
//! - `WESTON_RDP_COPY_WARNING_TITLE`: titles warn of copy mode (no graphics redirection). On, as in
//!   Weston, except on ARM.
//! - `WESTON_RDP_HI_DPI_SCALING`, `WESTON_RDP_FRACTIONAL_HI_DPI_SCALING`,
//!   `WESTON_RDP_FRACTIONAL_HI_DPI_SCALING_ROUNDUP`, `WESTON_RDP_DEBUG_DESKTOP_SCALING_FACTOR`: see
//!   `scale`.
//! - `WESTON_RDP_DISPLAY_POWER_BY_SCREENUPDATE`: windows changing keep the client's display on, as
//!   input does (off).
//! - `WESTON_RDP_DEBUG_LEVEL` and `WESTON_RDP_DEBUG_CLIPBOARD_LEVEL` (0 none to 5 verbose): the log
//!   level, unless `RUST_LOG` sets it.
//! - `WESTON_RDPRAIL_SHELL_APP_LIST_PATH`: see `applist`.

/// A boolean setting: `true` or `1`, `false` or `0`, as Weston's `read_rdp_config_bool` takes
/// them; anything else, or nothing, is `default`.
pub(crate) fn bool_setting(name: &str, default: bool) -> bool {
    parse_bool(std::env::var(name).ok().as_deref()).unwrap_or(default)
}

/// An integer setting, as Weston's `read_rdp_config_int` takes it; anything else is `default`.
pub(crate) fn int_setting(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

/// Whether the client's windows include the shadows apps draw around their windows.
pub(crate) fn window_shadow_remoting() -> bool {
    static REMOTING: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *REMOTING.get_or_init(|| bool_setting("WESTON_RDP_WINDOW_SHADOW_REMOTING", true))
}

/// The refresh rate apps draw at, per second.
pub(crate) fn refresh_rate() -> u32 {
    static RATE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *RATE.get_or_init(|| u32::try_from(int_setting("WESTON_RDP_MONITOR_REFRESH_RATE", 60).clamp(1, 1000)).unwrap_or(60))
}

/// The log filter for WSLg's debug levels, unless `RUST_LOG` gives one.
pub(crate) fn log_filter() -> String {
    let level = |name: &str, default: &str| -> String {
        match int_setting(name, -1) {
            0 => "off",
            1 => "error",
            2 => "warn",
            3 => "info",
            4 => "debug",
            5.. => "trace",
            _ => default,
        }
        .to_owned()
    };
    format!(
        "info,wslg_compositor={},wslg_compositor::clipboard={}",
        level("WESTON_RDP_DEBUG_LEVEL", "debug"),
        level("WESTON_RDP_DEBUG_CLIPBOARD_LEVEL", "debug"),
    )
}

fn parse_bool(value: Option<&str>) -> Option<bool> {
    match value? {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_bool;

    #[test]
    fn booleans_follow_weston() {
        assert_eq!(parse_bool(Some("true")), Some(true));
        assert_eq!(parse_bool(Some("1")), Some(true));
        assert_eq!(parse_bool(Some("false")), Some(false));
        assert_eq!(parse_bool(Some("0")), Some(false));
        assert_eq!(parse_bool(Some("yes")), None);
        assert_eq!(parse_bool(None), None);
    }
}
