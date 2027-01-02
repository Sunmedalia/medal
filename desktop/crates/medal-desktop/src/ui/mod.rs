//! Bare-GPUI workbench views, panels, overlays, and custom primitives.

pub mod approval_card;
pub mod at_popup;
pub mod chat;
pub mod composer;
pub mod inspector;
pub mod modals;
pub mod primitives;
pub mod question_card;
pub mod shell;
pub mod sidebar;
pub mod sidebar_files;
pub mod titlebar;

pub use shell::{MainShell, open_medal_window, register_app_menus_and_keybindings};
