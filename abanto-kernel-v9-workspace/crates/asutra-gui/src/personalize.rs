#![deny(unsafe_op_in_unsafe_fn)]

//! Live Theme Engine & `ASUTRA PERSONALIZE` Settings State ported from v8.0 `personalize.rs`.
//! Powered directly by `xml_ui::parse_theme_xml` (`COSMIC`, `LIGHT`, `NEON`, `EMERALD`)
//! with zero heap allocation and zero syscalls.

use crate::layout::{ShellParadigm, CORNER_RADIUS_DEFAULT};
use crate::trash::DEFAULT_TRASH_RETENTION_DAYS;
use crate::xml_ui::{parse_theme_xml, XmlTheme};

pub const BREEZE_THEME_XML: &[u8] = include_bytes!("../ui/theme.xml");
pub const PLASMA_3D_THEME_XML: &[u8] = include_bytes!("../themes/asutra_plasma_3d.xml");
pub const DESKTOP_LAYOUT_XML: &[u8] = include_bytes!("../ui/desktop.xml");
pub const PANEL_LAYOUT_XML: &[u8] = include_bytes!("../ui/panel.xml");
pub const LAUNCHER_LAYOUT_XML: &[u8] = include_bytes!("../ui/launcher.xml");

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum ThemeId {
    Cosmic = 0,
    Light = 1,
    Neon = 2,
    Emerald = 3,
    BreezeDark = 4,
}

impl ThemeId {
    pub fn name_bytes(self) -> &'static [u8] {
        match self {
            ThemeId::Cosmic => b"COSMIC",
            ThemeId::Light => b"LIGHT",
            ThemeId::Neon => b"NEON",
            ThemeId::Emerald => b"EMERALD",
            ThemeId::BreezeDark => b"BREEZE",
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            ThemeId::BreezeDark => ThemeId::Cosmic,
            ThemeId::Cosmic => ThemeId::Light,
            ThemeId::Light => ThemeId::Neon,
            ThemeId::Neon => ThemeId::Emerald,
            ThemeId::Emerald => ThemeId::BreezeDark,
        }
    }

    pub fn from_action(act: &[u8]) -> Option<Self> {
        if act == b"theme:breeze" {
            Some(ThemeId::BreezeDark)
        } else if act == b"theme:cosmic" {
            Some(ThemeId::Cosmic)
        } else if act == b"theme:light" {
            Some(ThemeId::Light)
        } else if act == b"theme:neon" {
            Some(ThemeId::Neon)
        } else if act == b"theme:emerald" {
            Some(ThemeId::Emerald)
        } else {
            None
        }
    }

    pub fn xml_doc(self) -> &'static [u8] {
        match self {
            ThemeId::BreezeDark => BREEZE_THEME_XML,
            ThemeId::Cosmic => {
                b"<asutra-desktop><theme name=\"COSMIC\" grad_top=\"#0D2E5C\" grad_mid=\"#154C8A\" grad_bot=\"#07162D\" bg=\"#122747\" fg=\"#F8FAFC\" border=\"#38BDF8\" hover_bg=\"#0EA5E9\" pressed_bg=\"#0F172A\" radius=\"8\" alpha=\"232\"/></asutra-desktop>"
            }
            ThemeId::Light => {
                b"<asutra-desktop><theme name=\"LIGHT\" grad_top=\"#93C5FD\" grad_mid=\"#DBEAFE\" grad_bot=\"#CBD5E1\" bg=\"#EFF6FF\" fg=\"#0F172A\" border=\"#2563EB\" hover_bg=\"#1D4ED8\" pressed_bg=\"#E2E8F0\" radius=\"10\" alpha=\"242\"/></asutra-desktop>"
            }
            ThemeId::Neon => {
                b"<asutra-desktop><theme name=\"NEON\" grad_top=\"#2E1065\" grad_mid=\"#4C1D95\" grad_bot=\"#090414\" bg=\"#17092B\" fg=\"#FDF4FF\" border=\"#F472B6\" hover_bg=\"#22D3EE\" pressed_bg=\"#1E0B38\" radius=\"6\" alpha=\"228\"/></asutra-desktop>"
            }
            ThemeId::Emerald => {
                b"<asutra-desktop><theme name=\"EMERALD\" grad_top=\"#064E3B\" grad_mid=\"#047857\" grad_bot=\"#021A14\" bg=\"#072E24\" fg=\"#ECFDF5\" border=\"#34D399\" hover_bg=\"#10B981\" pressed_bg=\"#05241C\" radius=\"8\" alpha=\"234\"/></asutra-desktop>"
            }
        }
    }
}

#[derive(Copy, Clone)]
pub struct PersonalizeState {
    pub theme_id: ThemeId,
    pub theme: XmlTheme,
    pub shell: ShellParadigm,
    pub glass_enabled: bool,
    pub corner_radius: u8,
    pub trash_retention_days: u16,
}

impl PersonalizeState {
    pub const fn new() -> Self {
        Self {
            theme_id: ThemeId::BreezeDark,
            theme: XmlTheme::BREEZE_DARK_DEFAULT,
            shell: ShellParadigm::BreezePlasma,
            glass_enabled: true,
            corner_radius: CORNER_RADIUS_DEFAULT,
            trash_retention_days: DEFAULT_TRASH_RETENTION_DAYS,
        }
    }

    pub fn apply_theme(&mut self, id: ThemeId) {
        self.theme_id = id;
        if let Some(parsed) = parse_theme_xml(id.xml_doc()) {
            self.theme = parsed;
            match id {
                ThemeId::BreezeDark => {}
                ThemeId::Cosmic => {
                    self.theme.window_body = 0xFF11_1827;
                    self.theme.window_border_idle = 0xFF33_4155;
                    self.theme.text_muted = 0xFF94_A3B8;
                }
                ThemeId::Light => {
                    self.theme.window_body = 0xFFE2_E8F0;
                    self.theme.window_border_idle = 0xFF64_748B;
                    self.theme.text_muted = 0xFF33_4155;
                }
                ThemeId::Neon => {
                    self.theme.window_body = 0xFF0E_051C;
                    self.theme.window_border_idle = 0xFF7E_22CE;
                    self.theme.text_muted = 0xFFD8_B4FE;
                }
                ThemeId::Emerald => {
                    self.theme.window_body = 0xFF04_1E18;
                    self.theme.window_border_idle = 0xFF05_9669;
                    self.theme.text_muted = 0xFFA7_F3D0;
                }
            }
            self.corner_radius = self.theme.default_radius;
        }
    }

    pub fn cycle_radius(&mut self) {
        self.corner_radius = match self.corner_radius {
            0 => 6,
            6 => 8,
            8 => 12,
            _ => 0,
        };
    }

    pub fn cycle_trash_retention(&mut self) {
        self.trash_retention_days = match self.trash_retention_days {
            7 => 30,
            30 => 90,
            90 => 0,
            _ => 7,
        };
    }

    /// Generates the declarative XML UI fragment for the `ASUTRA PERSONALIZE` window.
    pub fn build_settings_xml(&self) -> &'static [u8] {
        b"<asutra-desktop>\
<panel pad=\"6\" gap=\"6\" h=\"216\" bg=\"#232629\" border=\"#31363B\">\
<label text=\"XML THEME ENGINE (LIVE ZERO-HEAP PARSER)\" fg=\"#3DAEE9\"/>\
<row h=\"24\" gap=\"4\">\
<button w=\"62\" text=\"BREEZE\" action=\"theme:breeze\" bg=\"#232629\" border=\"#3DAEE9\"/>\
<button w=\"62\" text=\"COSMIC\" action=\"theme:cosmic\" bg=\"#1E3A8A\" border=\"#38BDF8\"/>\
<button w=\"56\" text=\"LIGHT\" action=\"theme:light\" bg=\"#475569\" border=\"#93C5FD\"/>\
<button w=\"56\" text=\"NEON\" action=\"theme:neon\" bg=\"#4C1D95\" border=\"#F472B6\"/>\
<button w=\"62\" text=\"EMERLD\" action=\"theme:emerald\" bg=\"#065F46\" border=\"#34D399\"/>\
</row>\
<label text=\"SHELL PARADIGM (LIVE SWITCH)\" fg=\"#3DAEE9\"/>\
<row h=\"24\" gap=\"4\">\
<button w=\"74\" text=\"PLASMA\" action=\"shell:breeze\" bg=\"#232629\" border=\"#3DAEE9\"/>\
<button w=\"74\" text=\"MACOS\" action=\"shell:macos\" bg=\"#1B1E20\" border=\"#7DD3FC\"/>\
<button w=\"74\" text=\"WIN11\" action=\"shell:win11\" bg=\"#1B1E20\" border=\"#60A5FA\"/>\
<button w=\"74\" text=\"HYPR\" action=\"shell:hyprland\" bg=\"#1B1E20\" border=\"#34D399\"/>\
</row>\
<label text=\"GLASS + 30-DAY RECYCLE BIN\" fg=\"#BDC3C7\"/>\
<row h=\"24\" gap=\"6\">\
<button w=\"96\" text=\"TOGGLE GLASS\" action=\"opt:glass\" bg=\"#1B1E20\" border=\"#3DAEE9\"/>\
<button w=\"96\" text=\"RADIUS CYCLE\" action=\"opt:radius\" bg=\"#1B1E20\" border=\"#A78BFA\"/>\
<button w=\"96\" text=\"PURGE CYCLE\" action=\"opt:trash_days\" bg=\"#1B1E20\" border=\"#F59E0B\"/>\
</row>\
<label text=\"UNIFIED ABI POWER MANAGEMENT\" fg=\"#EFF0F1\"/>\
<row h=\"24\" gap=\"6\">\
<button w=\"96\" text=\"SLEEP\" action=\"power:sleep\" bg=\"#1B1E20\" border=\"#3DAEE9\"/>\
<button w=\"96\" text=\"RESTART\" action=\"power:restart\" bg=\"#1B1E20\" border=\"#F59E0B\"/>\
<button w=\"96\" text=\"SHUT DOWN\" action=\"power:off\" bg=\"#7F1D1D\" border=\"#EF4444\"/>\
</row>\
</panel>\
</asutra-desktop>"
    }
}
