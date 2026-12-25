//! Native Rust + Slint (`software-only`) Concept D Dashboard for UGREEN Nexode Pro 300W (X783).

slint::include_modules!();

pub mod activity;
pub mod appearance;
pub mod autostart;
pub mod brand_icons;
pub mod buildinfo;
pub mod control;
pub mod graphics;
pub mod power_viz;
pub mod preview;
pub mod selftest;
pub mod setup;
#[cfg(simulator)]
pub mod sim;
pub mod state;
pub mod win_platform;
