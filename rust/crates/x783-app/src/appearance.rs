//! Appearance preferences, Nexode Colour Studio palettes, visualisation selection,
//! colour mapping modes, custom accent/port colours, and brand icon identity.
//!
//! Stored atomically in `appearance.json` alongside `settings.json` inside `paths.settings_dir`
//! so preferences persist across restarts while keeping `settings.json` 100% compatible with
//! the Python v1.5.13 fallback.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use slint::Color;

pub const PORT_COUNT: usize = 8;

/// Y-axis scaling mode for historical power graphs (`Pixel Current`, `Oscilloscope`, `Minimal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum YAxisScaleMode {
    #[default]
    Auto = 0,
    Fixed300W = 1,
}

impl YAxisScaleMode {
    pub const ALL: [YAxisScaleMode; 2] = [Self::Auto, Self::Fixed300W];

    pub fn from_index(idx: i32) -> Self {
        match idx {
            1 => Self::Fixed300W,
            _ => Self::Auto,
        }
    }

    pub const fn index(self) -> i32 {
        self as i32
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Fixed300W => "300 W",
        }
    }
}

/// Default per-port colours from `Nexode-Colour-Studio.html`.
pub const DEFAULT_PORT_HEX: [&str; PORT_COUNT] = [
    "#43e6ab", // C1
    "#46bbff", // C2
    "#b698ff", // C3
    "#ffb95c", // C4
    "#ff79bf", // C5
    "#5de7ed", // C6
    "#e5ed7a", // A
    "#b4c2d8", // DC
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VizStyle {
    Precision = 0,
    #[default]
    PixelCurrent = 1,
    Oscilloscope = 2,
    Radial = 3,
    Minimal = 4,
}

impl VizStyle {
    pub const ALL: [VizStyle; 5] = [
        Self::Precision,
        Self::PixelCurrent,
        Self::Oscilloscope,
        Self::Radial,
        Self::Minimal,
    ];

    pub fn from_index(idx: i32) -> Self {
        Self::ALL
            .get(idx.rem_euclid(Self::ALL.len() as i32) as usize)
            .copied()
            .unwrap_or(Self::PixelCurrent)
    }

    pub const fn index(self) -> i32 {
        self as i32
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Precision => "Precision",
            Self::PixelCurrent => "Pixel Current",
            Self::Oscilloscope => "Oscilloscope",
            Self::Radial => "Radial",
            Self::Minimal => "Minimal",
        }
    }

    pub const fn short_name(self) -> &'static str {
        match self {
            Self::Precision => "Precision",
            Self::PixelCurrent => "Pixel",
            Self::Oscilloscope => "Scope",
            Self::Radial => "Radial",
            Self::Minimal => "Minimal",
        }
    }

    pub const fn supports_history_scrub(self) -> bool {
        matches!(self, Self::PixelCurrent | Self::Oscilloscope | Self::Minimal)
    }

    pub const fn uses_port_sparklines(self) -> bool {
        matches!(self, Self::Oscilloscope | Self::Minimal)
    }

    pub const fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ColourTheme {
    #[default]
    DefaultGreen = 0,
    Graphite = 1,
    Cyberpunk = 2,
    Rainbow = 3,
    Ice = 4,
    Sunset = 5,
}

impl ColourTheme {
    pub const ALL: [ColourTheme; 6] = [
        Self::DefaultGreen,
        Self::Graphite,
        Self::Cyberpunk,
        Self::Rainbow,
        Self::Ice,
        Self::Sunset,
    ];

    pub fn from_index(idx: i32) -> Self {
        Self::ALL
            .get(idx.rem_euclid(Self::ALL.len() as i32) as usize)
            .copied()
            .unwrap_or(Self::DefaultGreen)
    }

    pub const fn index(self) -> i32 {
        self as i32
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::DefaultGreen => "Default Green",
            Self::Graphite => "Graphite",
            Self::Cyberpunk => "Cyberpunk",
            Self::Rainbow => "Rainbow",
            Self::Ice => "Ice",
            Self::Sunset => "Sunset",
        }
    }

    pub const fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }

    /// Recommended colour mapping that lets each theme's visual identity shine immediately
    /// (matching `Nexode-Colour-Studio.html`), while `DefaultGreen` keeps its uniform green look.
    /// Users can still override the colour mapping independently afterwards.
    pub const fn recommended_mapping(self) -> ColourMapping {
        match self {
            Self::DefaultGreen => ColourMapping::SingleColour,
            Self::Graphite => ColourMapping::ByPort,
            Self::Cyberpunk | Self::Rainbow | Self::Ice | Self::Sunset => ColourMapping::Gradient,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ColourMapping {
    #[default]
    SingleColour = 0,
    ByPort = 1,
    Gradient = 2,
}

impl ColourMapping {
    pub const ALL: [ColourMapping; 3] = [Self::SingleColour, Self::ByPort, Self::Gradient];

    pub fn from_index(idx: i32) -> Self {
        Self::ALL
            .get(idx.rem_euclid(Self::ALL.len() as i32) as usize)
            .copied()
            .unwrap_or(Self::SingleColour)
    }

    pub const fn index(self) -> i32 {
        self as i32
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::SingleColour => "Single colour",
            Self::ByPort => "By port",
            Self::Gradient => "Gradient",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AppIconChoice {
    #[default]
    MatrixCore = 0,
    KineticArc = 1,
    PulseRail = 2,
}

impl AppIconChoice {
    pub const ALL: [AppIconChoice; 3] = [Self::MatrixCore, Self::KineticArc, Self::PulseRail];

    pub fn from_index(idx: i32) -> Self {
        Self::ALL
            .get(idx.rem_euclid(Self::ALL.len() as i32) as usize)
            .copied()
            .unwrap_or(Self::MatrixCore)
    }

    pub const fn index(self) -> i32 {
        self as i32
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::MatrixCore => "Matrix Core",
            Self::KineticArc => "Kinetic Arc",
            Self::PulseRail => "Pulse Rail",
        }
    }

    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::MatrixCore => "Pixel matrix",
            Self::KineticArc => "Power arc around a USB-C port",
            Self::PulseRail => "Three rising bars",
        }
    }
}

/// Independent of the flyout's five instrument styles. Old profiles keep their choices.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverviewStyle {
    #[default]
    Line,
    Pixel,
    Bars,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphPalette {
    #[default]
    Aurora,
    Jade,
    Sunset,
    Spectrum,
}

impl GraphPalette {
    pub fn stops(self, dark: bool) -> &'static [(u8, u8, u8)] {
        match (self, dark) {
            (Self::Aurora, true) => &[(169,161,255), (114,175,255), (85,216,235), (105,242,191)],
            (Self::Aurora, false) => &[(99,94,218), (53,110,224), (0,151,175), (0,134,108)],
            (Self::Jade, true) => &[(89,218,185), (123,244,186)],
            (Self::Jade, false) => &[(0,152,136), (0,133,102)],
            (Self::Sunset, true) => &[(183,153,255), (253,143,176), (255,189,114)],
            (Self::Sunset, false) => &[(128,80,200), (197,83,142), (216,105,59)],
            // Shared authoritative Rainbow stops with ColourTheme::Rainbow for consistent rendering
            // across Dashboard Overview and Flyout (serde name stays "spectrum" for compatibility).
            (Self::Spectrum, true) => STOPS_RAINBOW_DARK,
            (Self::Spectrum, false) => STOPS_RAINBOW_LIGHT,
        }
    }
}

/// When a graph shows which transport supplied its readings. The Overview and the Flyout each have their own choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TransportDisplay {
    /// While a completed change of transport lies in the range of the graph.
    #[default]
    OnChange = 0,
    Always = 1,
    Never = 2,
}

impl TransportDisplay {
    pub const ALL: [Self; 3] = [Self::OnChange, Self::Always, Self::Never];

    pub fn from_index(idx: i32) -> Self {
        Self::ALL.into_iter().find(|d| d.index() == idx).unwrap_or_default()
    }

    pub const fn index(self) -> i32 {
        self as i32
    }

    /// Whether a graph is to show its history, given whether a change lies in its range.
    pub const fn shows(self, changed: bool) -> bool {
        match self {
            Self::OnChange => changed,
            Self::Always => true,
            Self::Never => false,
        }
    }
}

/// Persistent user appearance & identity preferences (`appearance.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceSettings {
    pub version: u32,
    pub dark: bool,
    pub visualization: VizStyle,
    pub overview_style: OverviewStyle,
    pub graph_palette: GraphPalette,
    pub theme: ColourTheme,
    pub mapping: ColourMapping,
    /// Historical Y-axis scaling (`Auto` adaptive ceiling with hysteresis vs. `Fixed300W`).
    pub y_scale_mode: YAxisScaleMode,
    /// Independent application UI accent theme (decoupled from Overview and Flyout graph palettes).
    /// Fresh installations default to Rainbow; pre-r5.6.9 profiles migrate to Default Green.
    pub accent_theme: ColourTheme,
    /// Optional `#RRGGBB` override for the active accent colour (empty = `accent_theme` default).
    pub custom_accent: String,
    /// Individual `#RRGGBB` colours for C1, C2, C3, C4, C5, C6, A, DC.
    pub port_colours: [String; PORT_COUNT],
    /// Pixel spacing (`3..=7` logical px, default `4`) for Pixel Current.
    pub pixel_pitch: u8,
    /// Disables flowing pixel motion & value interpolation transitions (0 FPS when idle).
    pub reduced_motion: bool,
    /// Transport history below the Overview graph, and marks at its changes: whether it may appear at all. Versions
    /// before r5.6.3 know only this; it is kept in step with `overview_history`.
    pub overview_transport: bool,
    /// When it appears.
    pub overview_history: TransportDisplay,
    /// The same pair for the historical styles of the flyout. Versions before r5.6.4 know only the first.
    pub flyout_transport: bool,
    pub flyout_history: TransportDisplay,
    /// Selected application icon (independent of dashboard colour theme).
    pub icon_choice: AppIconChoice,
}

impl Default for AppearanceSettings {
    /// Factory defaults for fresh installations (r5.6.9):
    /// Dark theme, independent UGREEN green application accent, Overview Line + Rainbow (`Spectrum`),
    /// Flyout Minimal + Rainbow (`Gradient`). Existing saved profiles retain their preferences via `load()`.
    fn default() -> Self {
        Self {
            version: 4,
            dark: true,
            visualization: VizStyle::Minimal,
            overview_style: OverviewStyle::Line,
            graph_palette: GraphPalette::Spectrum,
            theme: ColourTheme::Rainbow,
            mapping: ColourMapping::Gradient,
            y_scale_mode: YAxisScaleMode::Auto,
            accent_theme: ColourTheme::DefaultGreen,
            custom_accent: String::new(),
            port_colours: DEFAULT_PORT_HEX.map(String::from),
            pixel_pitch: 4,
            reduced_motion: false,
            overview_transport: true,
            overview_history: TransportDisplay::OnChange,
            flyout_transport: true,
            flyout_history: TransportDisplay::OnChange,
            icon_choice: AppIconChoice::MatrixCore,
        }
    }
}

/// Legacy defaults used only when deserializing omitted fields in pre-r5.6.9 `appearance.json` files
/// so existing users (including partial v1–v4 JSON files) never have their saved look altered on upgrade.
impl AppearanceSettings {
    fn legacy_default() -> Self {
        Self {
            version: 4,
            dark: true,
            visualization: VizStyle::PixelCurrent,
            overview_style: OverviewStyle::Line,
            graph_palette: GraphPalette::Aurora,
            theme: ColourTheme::DefaultGreen,
            mapping: ColourMapping::SingleColour,
            y_scale_mode: YAxisScaleMode::Auto,
            accent_theme: ColourTheme::DefaultGreen,
            custom_accent: String::new(),
            port_colours: DEFAULT_PORT_HEX.map(String::from),
            pixel_pitch: 4,
            reduced_motion: false,
            overview_transport: true,
            overview_history: TransportDisplay::OnChange,
            flyout_transport: true,
            flyout_history: TransportDisplay::OnChange,
            icon_choice: AppIconChoice::MatrixCore,
        }
    }
}

impl AppearanceSettings {
    pub fn validated(&mut self) {
        // One-time v1 -> v2 upgrade: earlier v1 builds kept SingleColour when switching to
        // multi-hue themes (e.g. Rainbow became monochrome lavender). Upgrade those untouched
        // v1 profiles to the theme's recommended mapping while preserving explicit v2 overrides.
        if self.version < 2
            && self.theme != ColourTheme::DefaultGreen
            && self.mapping == ColourMapping::SingleColour
            && self.custom_accent.is_empty()
        {
            self.mapping = self.theme.recommended_mapping();
        }
        // The switches became choices: v2 -> v3 in the Overview, v3 -> v4 in the Flyout. An older version that saves the
        // file writes its own number without the newer field, so its switch decides again.
        let choice = |shown: bool, known: bool, saved| match (shown, known) {
            (false, _) => TransportDisplay::Never,
            (true, false) => TransportDisplay::OnChange,
            (true, true) => saved,
        };
        self.set_overview_history(choice(self.overview_transport, self.version >= 3, self.overview_history));
        self.set_flyout_history(choice(self.flyout_transport, self.version >= 4, self.flyout_history));
        self.version = 4;
        if !is_valid_hex(&self.custom_accent) {
            self.custom_accent.clear();
        } else {
            self.custom_accent = normalize_hex(&self.custom_accent);
        }
        for (i, c) in self.port_colours.iter_mut().enumerate() {
            if is_valid_hex(c) {
                *c = normalize_hex(c);
            } else {
                *c = DEFAULT_PORT_HEX[i].to_string();
            }
        }
        self.pixel_pitch = self.pixel_pitch.clamp(3, 7);
    }

    /// Select a Flyout graph palette/theme and apply its recommended colour mapping while keeping
    /// the application accent independent (`accent_theme` and `custom_accent` are preserved).
    pub fn apply_theme(&mut self, theme: ColourTheme) {
        self.theme = theme;
        self.mapping = theme.recommended_mapping();
    }

    pub fn set_overview_history(&mut self, display: TransportDisplay) {
        self.overview_history = display;
        self.overview_transport = display != TransportDisplay::Never;
    }

    pub fn set_flyout_history(&mut self, display: TransportDisplay) {
        self.flyout_history = display;
        self.flyout_transport = display != TransportDisplay::Never;
    }

    /// What the Overview section of the Appearance workspace offers. The scale is shared with the Flyout.
    pub fn reset_overview(&mut self) {
        let d = Self::default();
        self.overview_style = d.overview_style;
        self.graph_palette = d.graph_palette;
        self.y_scale_mode = d.y_scale_mode;
        self.set_overview_history(d.overview_history);
    }

    /// What the Flyout section offers. Application accent remains independent of graph palettes.
    pub fn reset_flyout(&mut self) {
        let d = Self::default();
        self.visualization = d.visualization;
        self.apply_theme(d.theme);
        self.pixel_pitch = d.pixel_pitch;
        self.set_flyout_history(d.flyout_history);
    }

    /// Reset the independent application accent back to the factory default (UGREEN green).
    pub fn reset_accent(&mut self) {
        self.custom_accent.clear();
        self.accent_theme = Self::default().accent_theme;
    }

    pub fn reset_port_colours(&mut self) {
        self.port_colours = DEFAULT_PORT_HEX.map(String::from);
    }

    pub fn reset_all(&mut self) {
        let dark = self.dark;
        *self = Self {
            dark,
            ..Self::default()
        };
    }

    /// Resolve the active palette for the current theme, light/dark mode, and custom overrides.
    pub fn resolved_palette(&self, dark_override: Option<bool>) -> ResolvedPalette {
        let dark = dark_override.unwrap_or(self.dark);
        let base = theme_tokens(self.theme, dark);
        let default_accent = theme_tokens(self.accent_theme, dark).accent;
        let accent = parse_hex(&self.custom_accent)
            .map(|c| if dark { c } else { adapt_for_light(c) })
            .unwrap_or(default_accent);
        let mut ports = [(0u8, 0u8, 0u8); PORT_COUNT];
        for i in 0..PORT_COUNT {
            let raw = parse_hex(&self.port_colours[i])
                .unwrap_or_else(|| parse_hex(DEFAULT_PORT_HEX[i]).unwrap());
            // Keep custom/port colours legible on light backgrounds without washing out hue
            ports[i] = if dark { raw } else { adapt_for_light(raw) };
        }
        ResolvedPalette {
            dark,
            window_bg: base.window_bg,
            surface: base.surface,
            glass: base.glass,
            rule: base.rule,
            track: base.track,
            ink: base.ink,
            quiet: base.quiet,
            accent,
            theme_accent: base.accent,
            stops: base.stops,
            ports,
            mapping: self.mapping,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ThemeTokens {
    window_bg: (u8, u8, u8),
    surface: (u8, u8, u8),
    glass: (u8, u8, u8),
    rule: (u8, u8, u8),
    track: (u8, u8, u8),
    ink: (u8, u8, u8),
    quiet: (u8, u8, u8),
    accent: (u8, u8, u8),
    stops: &'static [(u8, u8, u8)],
}

const STOPS_DEFAULT_GREEN_DARK: &[(u8, u8, u8)] = &[(42, 209, 152), (92, 230, 177), (152, 245, 210)];
const STOPS_DEFAULT_GREEN_LIGHT: &[(u8, u8, u8)] = &[(0, 102, 75), (0, 123, 91), (20, 163, 127)];
const STOPS_GRAPHITE_DARK: &[(u8, u8, u8)] = &[(64, 218, 172), (119, 230, 238), (149, 167, 255)];
const STOPS_GRAPHITE_LIGHT: &[(u8, u8, u8)] = &[(5, 150, 105), (2, 132, 199), (79, 70, 229)];
const STOPS_CYBER_DARK: &[(u8, u8, u8)] = &[
    (37, 242, 255),
    (121, 136, 255),
    (190, 99, 255),
    (255, 58, 190),
    (255, 243, 106),
];
const STOPS_CYBER_LIGHT: &[(u8, u8, u8)] = &[
    (0, 153, 168),
    (79, 93, 230),
    (154, 54, 224),
    (217, 28, 150),
    (201, 147, 0),
];
const STOPS_RAINBOW_DARK: &[(u8, u8, u8)] = &[
    (255, 99, 131),
    (255, 172, 90),
    (246, 235, 116),
    (86, 237, 172),
    (73, 216, 255),
    (134, 119, 255),
    (233, 117, 251),
];
const STOPS_RAINBOW_LIGHT: &[(u8, u8, u8)] = &[
    (225, 29, 72),
    (217, 119, 6),
    (182, 120, 0),
    (5, 150, 105),
    (2, 132, 199),
    (79, 70, 229),
    (162, 28, 175),
];
const STOPS_ICE_DARK: &[(u8, u8, u8)] = &[(96, 131, 255), (96, 217, 255), (215, 255, 250)];
const STOPS_ICE_LIGHT: &[(u8, u8, u8)] = &[(59, 91, 219), (2, 132, 199), (13, 148, 136)];
const STOPS_SUNSET_DARK: &[(u8, u8, u8)] = &[
    (172, 115, 255),
    (255, 92, 159),
    (255, 139, 81),
    (255, 226, 129),
];
const STOPS_SUNSET_LIGHT: &[(u8, u8, u8)] = &[
    (124, 58, 237),
    (219, 39, 119),
    (234, 88, 12),
    (202, 138, 4),
];

fn theme_tokens(theme: ColourTheme, dark: bool) -> ThemeTokens {
    match (theme, dark) {
        // Original Live-Power-Delivery-Mockups.html Default Green (#5ce6b1 dark / #007b5b light)
        (ColourTheme::DefaultGreen, true) => ThemeTokens {
            window_bg: (17, 21, 23),
            surface: (26, 30, 33),
            glass: (16, 20, 22),
            rule: (50, 56, 60),
            track: (40, 47, 49),
            ink: (244, 247, 248),
            quiet: (165, 173, 179),
            accent: (92, 230, 177), // #5ce6b1
            stops: STOPS_DEFAULT_GREEN_DARK,
        },
        (ColourTheme::DefaultGreen, false) => ThemeTokens {
            window_bg: (237, 241, 240),
            surface: (246, 247, 247),
            glass: (237, 241, 240),
            rule: (212, 218, 218),
            track: (209, 217, 216),
            ink: (22, 33, 38),
            quiet: (83, 96, 101),
            accent: (0, 123, 91), // #007b5b
            stops: STOPS_DEFAULT_GREEN_LIGHT,
        },
        (ColourTheme::Graphite, true) => ThemeTokens {
            window_bg: (16, 20, 22),
            surface: (26, 30, 33),
            glass: (16, 20, 22),
            rule: (52, 58, 62),
            track: (37, 44, 49),
            ink: (246, 247, 250),
            quiet: (174, 182, 194),
            accent: (85, 229, 176), // #55e5b0
            stops: STOPS_GRAPHITE_DARK,
        },
        (ColourTheme::Graphite, false) => ThemeTokens {
            window_bg: (236, 240, 243),
            surface: (246, 248, 249),
            glass: (235, 239, 241),
            rule: (209, 216, 220),
            track: (207, 215, 220),
            ink: (22, 32, 38),
            quiet: (84, 97, 106),
            accent: (5, 133, 99),
            stops: STOPS_GRAPHITE_LIGHT,
        },
        (ColourTheme::Cyberpunk, true) => ThemeTokens {
            window_bg: (13, 10, 28),
            surface: (25, 24, 44),
            glass: (13, 10, 28),
            rule: (55, 49, 79),
            track: (34, 29, 56),
            ink: (246, 247, 250),
            quiet: (176, 173, 200),
            accent: (65, 245, 242), // #41f5f2
            stops: STOPS_CYBER_DARK,
        },
        (ColourTheme::Cyberpunk, false) => ThemeTokens {
            window_bg: (237, 234, 248),
            surface: (247, 245, 252),
            glass: (235, 231, 246),
            rule: (211, 204, 232),
            track: (215, 209, 234),
            ink: (25, 21, 43),
            quiet: (91, 83, 120),
            accent: (0, 134, 148),
            stops: STOPS_CYBER_LIGHT,
        },
        (ColourTheme::Rainbow, true) => ThemeTokens {
            window_bg: (14, 17, 26),
            surface: (26, 28, 39),
            glass: (14, 17, 26),
            rule: (50, 54, 71),
            track: (35, 39, 55),
            ink: (246, 247, 250),
            quiet: (173, 179, 199),
            accent: (190, 196, 255), // #bec4ff
            stops: STOPS_RAINBOW_DARK,
        },
        (ColourTheme::Rainbow, false) => ThemeTokens {
            window_bg: (237, 239, 248),
            surface: (247, 248, 252),
            glass: (236, 238, 246),
            rule: (210, 214, 230),
            track: (212, 216, 232),
            ink: (24, 27, 40),
            quiet: (86, 92, 116),
            accent: (76, 86, 200),
            stops: STOPS_RAINBOW_LIGHT,
        },
        (ColourTheme::Ice, true) => ThemeTokens {
            window_bg: (10, 20, 31),
            surface: (20, 35, 52),
            glass: (10, 20, 31),
            rule: (43, 64, 84),
            track: (27, 45, 64),
            ink: (244, 249, 253),
            quiet: (158, 183, 204),
            accent: (130, 222, 255), // #82deff
            stops: STOPS_ICE_DARK,
        },
        (ColourTheme::Ice, false) => ThemeTokens {
            window_bg: (232, 242, 249),
            surface: (244, 249, 253),
            glass: (229, 240, 248),
            rule: (196, 217, 234),
            track: (200, 220, 235),
            ink: (15, 34, 51),
            quiet: (75, 104, 128),
            accent: (3, 111, 166),
            stops: STOPS_ICE_LIGHT,
        },
        (ColourTheme::Sunset, true) => ThemeTokens {
            window_bg: (23, 14, 19),
            surface: (38, 28, 33),
            glass: (23, 14, 19),
            rule: (72, 48, 58),
            track: (51, 32, 40),
            ink: (251, 245, 242),
            quiet: (196, 169, 178),
            accent: (255, 173, 112), // #ffad70
            stops: STOPS_SUNSET_DARK,
        },
        (ColourTheme::Sunset, false) => ThemeTokens {
            window_bg: (246, 236, 233),
            surface: (252, 247, 245),
            glass: (244, 233, 230),
            rule: (227, 205, 199),
            track: (229, 210, 205),
            ink: (43, 24, 29),
            quiet: (117, 83, 92),
            accent: (194, 76, 20),
            stops: STOPS_SUNSET_LIGHT,
        },
    }
}

/// Concrete resolved RGB palette for rendering both Slint UI chrome and `tiny-skia` graphics.
#[derive(Debug, Clone)]
pub struct ResolvedPalette {
    pub dark: bool,
    pub window_bg: (u8, u8, u8),
    pub surface: (u8, u8, u8),
    pub glass: (u8, u8, u8),
    pub rule: (u8, u8, u8),
    pub track: (u8, u8, u8),
    pub ink: (u8, u8, u8),
    pub quiet: (u8, u8, u8),
    /// Independent application accent (UI chrome, active controls, Colour Studio slot 0).
    pub accent: (u8, u8, u8),
    /// The selected Flyout graph theme's own single-colour trace/port ink (independent of app accent).
    pub theme_accent: (u8, u8, u8),
    pub stops: &'static [(u8, u8, u8)],
    pub ports: [(u8, u8, u8); PORT_COUNT],
    pub mapping: ColourMapping,
}

impl ResolvedPalette {
    /// Interpolate the theme's gradient spectrum at `u` in `0.0..=1.0`.
    pub fn spectrum(&self, u: f32) -> (u8, u8, u8) {
        let stops = self.stops;
        if stops.is_empty() {
            return self.accent;
        }
        if stops.len() == 1 {
            return stops[0];
        }
        let t = u.clamp(0.0, 1.0) * (stops.len() - 1) as f32;
        let i = (t.floor() as usize).min(stops.len() - 1);
        if i + 1 >= stops.len() {
            return stops[stops.len() - 1];
        }
        mix_rgb(stops[i], stops[i + 1], t - i as f32)
    }

    /// Ink colour for a specific port (`0..8`) under the current colour mapping.
    pub fn port_ink(&self, idx: usize) -> (u8, u8, u8) {
        let i = idx.min(PORT_COUNT - 1);
        match self.mapping {
            ColourMapping::ByPort => self.ports[i],
            ColourMapping::Gradient => self.spectrum(i as f32 / (PORT_COUNT - 1) as f32),
            ColourMapping::SingleColour => self.theme_accent,
        }
    }

    /// Active primary `--live` colour (isolates port ink when a single port is inspected).
    pub fn live_ink(&self, inspected_port: Option<usize>) -> (u8, u8, u8) {
        match inspected_port {
            Some(p) => self.port_ink(p),
            None => match self.mapping {
                ColourMapping::SingleColour => self.theme_accent,
                _ => self.accent,
            },
        }
    }

    /// Resolve which port band owns watt level `w` in a stacked port slice.
    pub fn band_colour(&self, port_watts: &[f32; PORT_COUNT], w: f32) -> (u8, u8, u8) {
        let mut cursor = 0.0f32;
        let mut last = self.theme_accent;
        for (i, &pw) in port_watts.iter().enumerate() {
            if pw > 0.05 {
                cursor += pw;
                last = self.ports[i];
                if w < cursor {
                    return last;
                }
            }
        }
        last
    }

    /// Colour along a 0..300 W meter (Precision bar / Radial arc).
    pub fn meter_colour(
        &self,
        port_watts: &[f32; PORT_COUNT],
        watts_pos: f32,
        inspected_port: Option<usize>,
    ) -> (u8, u8, u8) {
        if let Some(p) = inspected_port {
            return self.port_ink(p);
        }
        match self.mapping {
            ColourMapping::ByPort => self.band_colour(port_watts, watts_pos),
            ColourMapping::Gradient => self.spectrum((watts_pos / 300.0).clamp(0.0, 1.0)),
            ColourMapping::SingleColour => self.theme_accent,
        }
    }

    pub fn slint_color(rgb: (u8, u8, u8)) -> Color {
        Color::from_rgb_u8(rgb.0, rgb.1, rgb.2)
    }

    pub fn theme_swatch_stops(theme: ColourTheme, dark: bool) -> &'static [(u8, u8, u8)] {
        theme_tokens(theme, dark).stops
    }

    pub fn theme_accent(theme: ColourTheme, dark: bool) -> (u8, u8, u8) {
        theme_tokens(theme, dark).accent
    }
}

pub fn mix_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| -> u8 {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (lerp(a.0, b.0), lerp(a.1, b.1), lerp(a.2, b.2))
}

/// A port colour for light surfaces: the same hue, dark enough for a thin line on white (3:1).
fn adapt_for_light(rgb: (u8, u8, u8)) -> (u8, u8, u8) {
    let darker = |factor: f32| {
        let part = |c: u8| (f32::from(c) * factor).round() as u8;
        (part(rgb.0), part(rgb.1), part(rgb.2))
    };
    // Perceived luma (0..255); gently darken very bright pastels on light surfaces for crisp contrast
    let luma = 0.299 * rgb.0 as f32 + 0.587 * rgb.1 as f32 + 0.114 * rgb.2 as f32;
    let mut factor = if luma > 155.0 { (138.0 / luma).clamp(0.55, 0.92) } else { 1.0 };
    while contrast_on_white(darker(factor)) < 3.0 {
        factor *= 0.98;
    }
    darker(factor)
}

fn contrast_on_white(rgb: (u8, u8, u8)) -> f32 {
    let linear = |c: u8| {
        let c = f32::from(c) / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    1.05 / (0.2126 * linear(rgb.0) + 0.7152 * linear(rgb.1) + 0.0722 * linear(rgb.2) + 0.05)
}

pub fn is_valid_hex(s: &str) -> bool {
    let t = s.trim();
    let hex = t.strip_prefix('#').unwrap_or(t);
    hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn normalize_hex(s: &str) -> String {
    let t = s.trim();
    let hex = t.strip_prefix('#').unwrap_or(t);
    format!("#{}", hex.to_ascii_lowercase())
}

pub fn parse_hex(s: &str) -> Option<(u8, u8, u8)> {
    let t = s.trim();
    let hex = t.strip_prefix('#').unwrap_or(t);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r, g, b))
}

pub fn format_hex(rgb: (u8, u8, u8)) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2)
}

pub fn appearance_path(directory: &Path) -> PathBuf {
    directory.join("appearance.json")
}

/// Load `appearance.json` from `directory`, surviving missing or corrupt JSON safely.
///
/// Missing file (fresh installation) gets the current factory defaults (`AppearanceSettings::default()`).
/// Existing files preserve every saved preference and backfill any omitted fields with legacy
/// pre-r5.6.9 defaults so existing users never experience unintended visual changes on upgrade.
pub fn load(directory: &Path) -> AppearanceSettings {
    let path = appearance_path(directory);
    let mut cfg = match fs::read_to_string(&path) {
        Ok(text) => parse_existing_appearance(&text),
        Err(_) => AppearanceSettings::default(),
    };
    cfg.validated();
    cfg
}

fn parse_existing_appearance(text: &str) -> AppearanceSettings {
    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(text) else {
        return AppearanceSettings::default();
    };
    let Some(map) = val.as_object_mut() else {
        return AppearanceSettings::default();
    };
    let legacy = serde_json::to_value(AppearanceSettings::legacy_default()).unwrap_or_default();
    if let Some(legacy_map) = legacy.as_object() {
        for (k, v) in legacy_map {
            map.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    serde_json::from_value::<AppearanceSettings>(val).unwrap_or_else(|_| AppearanceSettings::default())
}

/// Atomically save validated `appearance.json` (`fsync` + rename).
pub fn save(cfg: &AppearanceSettings, directory: &Path) -> std::io::Result<()> {
    let mut clean = cfg.clone();
    clean.validated();
    let json = serde_json::to_string_pretty(&clean)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    fs::create_dir_all(directory)?;
    let path = appearance_path(directory);
    let tmp = directory.join("appearance.json.tmp");
    {
        let mut fh = File::create(&tmp)?;
        fh.write_all(json.as_bytes())?;
        fh.flush()?;
        fh.sync_all()?;
    }
    fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_factory_rainbow_minimal_line_dark() {
        let cfg = AppearanceSettings::default();
        assert!(cfg.dark);
        assert_eq!(cfg.accent_theme, ColourTheme::DefaultGreen);
        assert_eq!(cfg.overview_style, OverviewStyle::Line);
        assert_eq!(cfg.graph_palette, GraphPalette::Spectrum);
        assert_eq!(cfg.visualization, VizStyle::Minimal);
        assert_eq!(cfg.theme, ColourTheme::Rainbow);
        assert_eq!(cfg.mapping, ColourMapping::Gradient);
        assert_eq!(cfg.y_scale_mode, YAxisScaleMode::Auto);
        assert_eq!(cfg.icon_choice, AppIconChoice::MatrixCore);
        let pal = cfg.resolved_palette(Some(true));
        assert_eq!(pal.accent, (92, 230, 177)); // UGREEN green accent (#5ce6b1)
        assert_eq!(cfg.resolved_palette(Some(false)).accent, (0, 123, 91)); // Light UGREEN green (#007b5b)
        // Overview Rainbow (Spectrum) and Flyout Rainbow share exact authoritative stops.
        assert_eq!(GraphPalette::Spectrum.stops(true), pal.stops);
        assert_eq!(
            GraphPalette::Spectrum.stops(false),
            cfg.resolved_palette(Some(false)).stops
        );
    }

    #[test]
    fn application_accent_stays_independent_of_graph_palettes() {
        let mut cfg = AppearanceSettings {
            custom_accent: "#ff8b51".into(),
            // Changing Overview graph palette or Flyout palette must never clear or alter the accent.
            graph_palette: GraphPalette::Jade,
            ..Default::default()
        };
        cfg.apply_theme(ColourTheme::Sunset);
        assert_eq!(cfg.custom_accent, "#ff8b51");
        assert_eq!(cfg.accent_theme, ColourTheme::DefaultGreen);
        assert_eq!(cfg.resolved_palette(Some(true)).accent, (255, 139, 81));
        // Explicit accent reset restores the UGREEN green factory accent without changing graph palettes.
        cfg.reset_accent();
        assert!(cfg.custom_accent.is_empty());
        assert_eq!(cfg.graph_palette, GraphPalette::Jade);
        assert_eq!(cfg.theme, ColourTheme::Sunset);
        assert_eq!(cfg.resolved_palette(Some(true)).accent, (92, 230, 177));
    }

    #[test]
    fn recommended_theme_mappings_and_independent_override() {
        let mut cfg = AppearanceSettings::default();
        cfg.apply_theme(ColourTheme::Rainbow);
        assert_eq!(cfg.mapping, ColourMapping::Gradient);
        cfg.apply_theme(ColourTheme::Graphite);
        assert_eq!(cfg.mapping, ColourMapping::ByPort);
        cfg.apply_theme(ColourTheme::DefaultGreen);
        assert_eq!(cfg.mapping, ColourMapping::SingleColour);
        cfg.apply_theme(ColourTheme::Cyberpunk);
        assert_eq!(cfg.mapping, ColourMapping::Gradient);

        // User can override mapping independently and it persists on v2
        cfg.mapping = ColourMapping::SingleColour;
        let dir = tempfile::TempDir::new().unwrap();
        save(&cfg, dir.path()).unwrap();
        let reloaded = load(dir.path());
        assert_eq!(reloaded.theme, ColourTheme::Cyberpunk);
        assert_eq!(reloaded.mapping, ColourMapping::SingleColour);

        // Legacy v1 Rainbow stuck on SingleColour migrates cleanly to Gradient
        let legacy = r#"{"version":1,"dark":true,"visualization":"pixel_current","theme":"rainbow","mapping":"single_colour","custom_accent":""}"#;
        fs::write(appearance_path(dir.path()), legacy).unwrap();
        let migrated = load(dir.path());
        assert_eq!(migrated.version, AppearanceSettings::default().version);
        assert_eq!(migrated.theme, ColourTheme::Rainbow);
        assert_eq!(migrated.mapping, ColourMapping::Gradient);
        // In a v2 file the same mapping was chosen, and stays
        fs::write(appearance_path(dir.path()), legacy.replace(r#""version":1"#, r#""version":2"#)).unwrap();
        assert_eq!(load(dir.path()).mapping, ColourMapping::SingleColour);
    }

    #[test]
    fn persistence_round_trip_and_corrupt_recovery() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut cfg = AppearanceSettings {
            dark: false,
            visualization: VizStyle::Oscilloscope,
            theme: ColourTheme::Cyberpunk,
            mapping: ColourMapping::ByPort,
            custom_accent: "#AA55FF".into(),
            pixel_pitch: 6,
            reduced_motion: true,
            icon_choice: AppIconChoice::PulseRail,
            ..Default::default()
        };
        cfg.port_colours[0] = "#123456".into();
        save(&cfg, dir.path()).unwrap();

        let loaded = load(dir.path());
        assert!(!loaded.dark);
        assert_eq!(loaded.visualization, VizStyle::Oscilloscope);
        assert_eq!(loaded.theme, ColourTheme::Cyberpunk);
        assert_eq!(loaded.mapping, ColourMapping::ByPort);
        assert_eq!(loaded.custom_accent, "#aa55ff");
        assert_eq!(loaded.port_colours[0], "#123456");
        assert_eq!(loaded.pixel_pitch, 6);
        assert!(loaded.reduced_motion);
        assert_eq!(loaded.icon_choice, AppIconChoice::PulseRail);

        // Corrupt file must fall back safely to defaults
        fs::write(appearance_path(dir.path()), "{ not valid json").unwrap();
        let recovered = load(dir.path());
        assert_eq!(recovered, AppearanceSettings::default());
    }

    /// Every reset touches its own section only.
    #[test]
    fn resets_stay_within_their_section() {
        let changed = AppearanceSettings {
            dark: false,
            visualization: VizStyle::Radial,
            overview_style: OverviewStyle::Bars,
            graph_palette: GraphPalette::Sunset,
            theme: ColourTheme::Sunset,
            mapping: ColourMapping::ByPort,
            y_scale_mode: YAxisScaleMode::Fixed300W,
            custom_accent: "#ff00aa".into(),
            port_colours: std::array::from_fn(|_| "#123456".into()),
            pixel_pitch: 6,
            reduced_motion: true,
            overview_transport: false,
            overview_history: TransportDisplay::Never,
            flyout_transport: false,
            flyout_history: TransportDisplay::Never,
            icon_choice: AppIconChoice::KineticArc,
            ..Default::default()
        };
        let d = AppearanceSettings::default();

        let mut got = changed.clone();
        got.reset_overview();
        let mut want = changed.clone();
        want.overview_style = d.overview_style;
        want.graph_palette = d.graph_palette;
        want.y_scale_mode = d.y_scale_mode;
        want.overview_transport = d.overview_transport;
        want.overview_history = d.overview_history;
        assert_eq!(got, want);

        let mut got = changed.clone();
        got.reset_flyout();
        let mut want = changed.clone();
        want.visualization = d.visualization;
        want.theme = d.theme;
        want.mapping = d.mapping;
        want.pixel_pitch = d.pixel_pitch;
        want.flyout_transport = d.flyout_transport;
        want.flyout_history = d.flyout_history;
        assert_eq!(got, want, "resetting Flyout leaves application accent independent");

        let mut got = changed.clone();
        got.reset_accent();
        let mut want = changed.clone();
        want.accent_theme = d.accent_theme;
        want.custom_accent.clear();
        assert_eq!(got, want);

        let mut got = changed.clone();
        got.reset_port_colours();
        assert_eq!(got, AppearanceSettings { port_colours: d.port_colours.clone(), ..changed.clone() });

        let mut got = changed;
        got.reset_all();
        assert_eq!(got, AppearanceSettings { dark: false, ..d }, "the interface theme stays");
    }

    /// Port colours keep their hue in the light theme and are dark enough for a thin line on white.
    #[test]
    fn port_colours_are_legible_in_the_light_theme() {
        let mut cfg = AppearanceSettings::default();
        for custom in [None, Some("#ffffff"), Some("#ffff00"), Some("#000000")] {
            if let Some(hex) = custom {
                cfg.port_colours[0] = hex.into();
            }
            let (dark, light) = (cfg.resolved_palette(Some(true)), cfg.resolved_palette(Some(false)));
            for i in 0..PORT_COUNT {
                assert_eq!(Some(dark.ports[i]), parse_hex(&cfg.port_colours[i]), "the dark theme shows the colour itself");
                assert!(contrast_on_white(light.ports[i]) >= 3.0, "port {i}: {:?}", light.ports[i]);
            }
        }
    }
}
