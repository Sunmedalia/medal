//! Placeholder for Wave 1 `runtime-bridge`: `~/.medal/desktop.json` preferences persistence.

use crate::state::types::DesktopPreferences;

/// Return default desktop preferences until Wave 1 implements disk persistence.
pub fn load_default_preferences() -> DesktopPreferences {
    DesktopPreferences::default()
}
