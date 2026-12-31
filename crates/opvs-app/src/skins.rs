use std::fs;
use std::path::{Component, Path, PathBuf};

use opvs_ui::{
    AccentItem, ChatToastWindow, ControlWindow, DebugWindow, MainWindow, PlaylistWindow, SkinItem,
    Theme, Tr,
};
use serde::{Deserialize, Serialize};
use slint::{Color, ComponentHandle, Image};
use tracing::{info, warn};

const MAX_SKIN_MANIFEST_BYTES: u64 = 128 * 1024;

pub const DEFAULT_SKIN_ID: &str = "builtin:studio-dark";

#[derive(Debug, Clone)]
pub struct AccentSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub name_en: &'static str,
    pub accent: &'static str,
    pub hover: &'static str,
    pub fg: &'static str,
}

impl AccentSpec {
    pub fn display_name(&self, is_en: bool) -> &'static str {
        if is_en {
            self.name_en
        } else {
            self.name
        }
    }
}

pub const ACCENTS: &[AccentSpec] = &[
    AccentSpec {
        id: "gold",
        name: "Золото",
        name_en: "Gold",
        accent: "#f5a623",
        hover: "#ffb83f",
        fg: "#111216",
    },
    AccentSpec {
        id: "antique-gold",
        name: "Сатиновое золото",
        name_en: "Satin Gold",
        accent: "#c58b2a",
        hover: "#d99c35",
        fg: "#ffffff",
    },
    AccentSpec {
        id: "crimson",
        name: "Кримсон",
        name_en: "Crimson",
        accent: "#e11d48",
        hover: "#f43f5e",
        fg: "#ffffff",
    },
    AccentSpec {
        id: "blood",
        name: "Кровавый",
        name_en: "Blood Red",
        accent: "#c80815",
        hover: "#e31b29",
        fg: "#ffffff",
    },
    AccentSpec {
        id: "bordeaux",
        name: "Театральный бордо",
        name_en: "Velvet Bordeaux",
        accent: "#8e1038",
        hover: "#b01949",
        fg: "#ffffff",
    },
    AccentSpec {
        id: "magenta",
        name: "Неон маджента",
        name_en: "Neon Magenta",
        accent: "#ff1493",
        hover: "#ff42a8",
        fg: "#ffffff",
    },
    AccentSpec {
        id: "violet",
        name: "Неон фиолет",
        name_en: "Electric Violet",
        accent: "#8b3dff",
        hover: "#a261ff",
        fg: "#ffffff",
    },
    AccentSpec {
        id: "blue",
        name: "Кобальт",
        name_en: "Cobalt",
        accent: "#256ce1",
        hover: "#3b82f6",
        fg: "#ffffff",
    },
    AccentSpec {
        id: "cyan",
        name: "Кибер-циан",
        name_en: "Cyber Cyan",
        accent: "#00d4ff",
        hover: "#38e0ff",
        fg: "#0a131a",
    },
    AccentSpec {
        id: "emerald",
        name: "Изумруд",
        name_en: "Emerald",
        accent: "#00c27a",
        hover: "#19d98f",
        fg: "#ffffff",
    },
    AccentSpec {
        id: "orange",
        name: "Пламя",
        name_en: "Inferno",
        accent: "#ff5500",
        hover: "#ff7229",
        fg: "#ffffff",
    },
];

fn default_schema_version() -> u32 {
    1
}

/// Декларативный формат скина OPVS (`data/themes/<name>/theme.json`).
/// Все цветовые поля и радиусы опциональны: пропущенные значения автоматически
/// наследуются от базовой студийной палитры (`is_light: false` или `true`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SkinManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub name: String,
    pub subtitle: String,
    pub subtitle_en: String,
    pub author: String,
    pub version: String,
    pub is_light: bool,

    pub bg_canvas: Option<String>,
    pub bg_sidebar: Option<String>,
    pub bg_glass: Option<String>,
    pub bg_bar: Option<String>,
    pub accent: Option<String>,
    pub accent_hover: Option<String>,
    pub accent_fg: Option<String>,
    pub surface: Option<String>,
    pub surface_hover: Option<String>,
    pub border_subtle: Option<String>,
    pub text_primary: Option<String>,
    pub text_muted: Option<String>,
    pub danger: Option<String>,
    pub badge_gold_bg: Option<String>,
    pub badge_gold_fg: Option<String>,

    pub radius_sm: Option<f32>,
    pub radius_md: Option<f32>,
    pub radius_lg: Option<f32>,

    pub texture: Option<String>,
    pub texture_opacity: Option<f32>,
}

impl SkinManifest {
    pub fn display_subtitle(&self, is_en: bool) -> &str {
        if is_en && !self.subtitle_en.is_empty() {
            &self.subtitle_en
        } else {
            &self.subtitle
        }
    }
}

#[derive(Debug, Clone)]
pub struct SkinSpec {
    pub id: String,
    pub manifest: SkinManifest,
    pub texture_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
struct ResolvedTheme {
    is_light: bool,
    bg_canvas: Color,
    bg_sidebar: Color,
    bg_glass: Color,
    bg_bar: Color,
    accent: Color,
    accent_hover: Color,
    accent_fg: Color,
    surface: Color,
    surface_hover: Color,
    border_subtle: Color,
    text_primary: Color,
    text_muted: Color,
    danger: Color,
    badge_gold_bg: Color,
    badge_gold_fg: Color,
    radius_sm: f32,
    radius_md: f32,
    radius_lg: f32,
    texture_opacity: f32,
}

impl ResolvedTheme {
    fn base(is_light: bool) -> Self {
        if is_light {
            Self {
                is_light: true,
                bg_canvas: Color::from_rgb_u8(0xea, 0xed, 0xf3),
                bg_sidebar: Color::from_rgb_u8(0xe1, 0xe5, 0xee),
                bg_glass: Color::from_argb_u8(0xa6, 0xf6, 0xf8, 0xfc),
                bg_bar: Color::from_argb_u8(0xf6, 0xff, 0xff, 0xff),
                accent: Color::from_rgb_u8(0xc5, 0x8b, 0x2a),
                accent_hover: Color::from_rgb_u8(0xd9, 0x9c, 0x35),
                accent_fg: Color::from_rgb_u8(0xff, 0xff, 0xff),
                surface: Color::from_argb_u8(0xeb, 0xff, 0xff, 0xff),
                surface_hover: Color::from_argb_u8(0xf8, 0xe6, 0xea, 0xf2),
                border_subtle: Color::from_argb_u8(0x24, 0x0f, 0x17, 0x2a),
                text_primary: Color::from_rgb_u8(0x11, 0x11, 0x13),
                text_muted: Color::from_rgb_u8(0x57, 0x57, 0x60),
                danger: Color::from_rgb_u8(0xd9, 0x38, 0x3e),
                badge_gold_bg: Color::from_rgb_u8(0xc5, 0x8b, 0x2a),
                badge_gold_fg: Color::from_rgb_u8(0xff, 0xff, 0xff),
                radius_sm: 7.0,
                radius_md: 11.0,
                radius_lg: 16.0,
                texture_opacity: 0.16,
            }
        } else {
            Self {
                is_light: false,
                bg_canvas: Color::from_rgb_u8(0x0c, 0x0c, 0x0c),
                bg_sidebar: Color::from_rgb_u8(0x11, 0x11, 0x11),
                bg_glass: Color::from_argb_u8(0xa0, 0x14, 0x15, 0x19),
                bg_bar: Color::from_argb_u8(0xf4, 0x12, 0x13, 0x16),
                accent: Color::from_rgb_u8(0xf5, 0xa6, 0x23),
                accent_hover: Color::from_rgb_u8(0xff, 0xb8, 0x3f),
                accent_fg: Color::from_rgb_u8(0x11, 0x11, 0x11),
                surface: Color::from_rgb_u8(0x1e, 0x1e, 0x1e),
                surface_hover: Color::from_rgb_u8(0x2a, 0x2a, 0x2a),
                border_subtle: Color::from_argb_u8(0x1f, 0xff, 0xff, 0xff),
                text_primary: Color::from_rgb_u8(0xf4, 0xf4, 0xf6),
                text_muted: Color::from_rgb_u8(0xa1, 0xa6, 0xb2),
                danger: Color::from_rgb_u8(0xe5, 0x48, 0x4d),
                badge_gold_bg: Color::from_rgb_u8(0xf5, 0xc5, 0x18),
                badge_gold_fg: Color::from_rgb_u8(0x0d, 0x0d, 0x0d),
                radius_sm: 7.0,
                radius_md: 11.0,
                radius_lg: 16.0,
                texture_opacity: 0.24,
            }
        }
    }
}

fn opt_hex(raw: &Option<String>, fallback: Color) -> Color {
    raw.as_deref().and_then(parse_hex_color).unwrap_or(fallback)
}

fn opt_radius(raw: Option<f32>, min_v: f32, max_v: f32, fallback: f32) -> f32 {
    match raw {
        Some(v) if v.is_finite() => v.clamp(min_v, max_v),
        _ => fallback,
    }
}

fn resolve_manifest_theme(m: &SkinManifest) -> ResolvedTheme {
    let base = ResolvedTheme::base(m.is_light);
    let texture_opacity = match m.texture_opacity {
        Some(v) if v.is_finite() => v.clamp(0.05, 0.85),
        _ => base.texture_opacity,
    };

    ResolvedTheme {
        is_light: m.is_light,
        bg_canvas: opt_hex(&m.bg_canvas, base.bg_canvas),
        bg_sidebar: opt_hex(&m.bg_sidebar, base.bg_sidebar),
        bg_glass: opt_hex(&m.bg_glass, base.bg_glass),
        bg_bar: opt_hex(&m.bg_bar, base.bg_bar),
        accent: opt_hex(&m.accent, base.accent),
        accent_hover: opt_hex(&m.accent_hover, base.accent_hover),
        accent_fg: opt_hex(&m.accent_fg, base.accent_fg),
        surface: opt_hex(&m.surface, base.surface),
        surface_hover: opt_hex(&m.surface_hover, base.surface_hover),
        border_subtle: opt_hex(&m.border_subtle, base.border_subtle),
        text_primary: opt_hex(&m.text_primary, base.text_primary),
        text_muted: opt_hex(&m.text_muted, base.text_muted),
        danger: opt_hex(&m.danger, base.danger),
        badge_gold_bg: opt_hex(&m.badge_gold_bg, base.badge_gold_bg),
        badge_gold_fg: opt_hex(&m.badge_gold_fg, base.badge_gold_fg),
        radius_sm: opt_radius(m.radius_sm, 0.0, 20.0, base.radius_sm),
        radius_md: opt_radius(m.radius_md, 0.0, 28.0, base.radius_md),
        radius_lg: opt_radius(m.radius_lg, 0.0, 36.0, base.radius_lg),
        texture_opacity,
    }
}

/// Разбирает hex-цвет в форматах `#RGB`, `#RGBA`, `#RRGGBB`, `#RRGGBBAA` (с `#` или без).
pub fn parse_hex_color(raw: &str) -> Option<Color> {
    let hex = raw.trim().trim_start_matches('#');
    if !hex.is_ascii() {
        return None;
    }
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some(Color::from_rgb_u8(r, g, b))
        }
        4 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            let a = u8::from_str_radix(&hex[3..4], 16).ok()? * 17;
            Some(Color::from_argb_u8(a, r, g, b))
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(Color::from_rgb_u8(r, g, b))
        }
        8 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some(Color::from_argb_u8(a, r, g, b))
        }
        _ => None,
    }
}

/// Нормализует пользовательский цвет акцента (`#RGB` или `#RRGGBB`) в канонический `#RRGGBB` + `(r, g, b)`.
pub fn normalize_custom_accent_hex(raw: &str) -> Option<(String, u8, u8, u8)> {
    let hex = raw.trim().trim_start_matches('#');
    if !hex.is_ascii() {
        return None;
    }
    let (r, g, b) = match hex.len() {
        3 => (
            u8::from_str_radix(&hex[0..1], 16).ok()? * 17,
            u8::from_str_radix(&hex[1..2], 16).ok()? * 17,
            u8::from_str_radix(&hex[2..3], 16).ok()? * 17,
        ),
        6 => (
            u8::from_str_radix(&hex[0..2], 16).ok()?,
            u8::from_str_radix(&hex[2..4], 16).ok()?,
            u8::from_str_radix(&hex[4..6], 16).ok()?,
        ),
        _ => return None,
    };
    Some((format!("#{r:02X}{g:02X}{b:02X}"), r, g, b))
}

/// Переводит HSV (`h`: 0..360, `s`: 0..1, `v`: 0..1) в `(r, g, b)`.
pub fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let h = h.rem_euclid(360.0);
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = match h {
        h if h < 60.0 => (c, x, 0.0),
        h if h < 120.0 => (x, c, 0.0),
        h if h < 180.0 => (0.0, c, x),
        h if h < 240.0 => (0.0, x, c),
        h if h < 300.0 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

/// Переводит `(r, g, b)` в HSV (`h`: 0..360, `s`: 0..1, `v`: 0..1).
pub fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max_c = rf.max(gf).max(bf);
    let min_c = rf.min(gf).min(bf);
    let delta = max_c - min_c;

    let h = if delta <= 1e-5 {
        0.0
    } else if (max_c - rf).abs() <= 1e-5 {
        60.0 * (((gf - bf) / delta).rem_euclid(6.0))
    } else if (max_c - gf).abs() <= 1e-5 {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };
    let s = if max_c <= 1e-5 { 0.0 } else { delta / max_c };
    (
        h.clamp(0.0, 360.0),
        s.clamp(0.0, 1.0),
        max_c.clamp(0.0, 1.0),
    )
}

/// Вычисляет `(accent, accent_hover, accent_fg)` с автоматическим контрастом текста.
pub fn derive_accent_triplet(r: u8, g: u8, b: u8) -> (Color, Color, Color) {
    let luma = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
    let (hr, hg, hb) = if luma > 215.0 {
        (
            (r as f32 * 0.88).round() as u8,
            (g as f32 * 0.88).round() as u8,
            (b as f32 * 0.88).round() as u8,
        )
    } else {
        (
            (r as f32 + (255.0 - r as f32) * 0.16).round().min(255.0) as u8,
            (g as f32 + (255.0 - g as f32) * 0.16).round().min(255.0) as u8,
            (b as f32 + (255.0 - b as f32) * 0.16).round().min(255.0) as u8,
        )
    };
    let fg = if luma >= 150.0 {
        Color::from_rgb_u8(0x11, 0x12, 0x16)
    } else {
        Color::from_rgb_u8(0xff, 0xff, 0xff)
    };
    (
        Color::from_rgb_u8(r, g, b),
        Color::from_rgb_u8(hr, hg, hb),
        fg,
    )
}

/// Применяет произвольный RGB-акцент к `MainWindow` и возвращает канонический `#RRGGBB`.
pub fn apply_custom_accent_rgb(ui: &MainWindow, r: u8, g: u8, b: u8) -> String {
    let (accent, hover, fg) = derive_accent_triplet(r, g, b);
    let theme = ui.global::<Theme>();
    theme.set_accent(accent);
    theme.set_accent_hover(hover);
    theme.set_accent_fg(fg);
    format!("#{r:02X}{g:02X}{b:02X}")
}

/// Возвращает текущий активный акцент в виде `(h, s, v, "#RRGGBB")` для синхронизации палитры.
pub fn current_accent_hsv_hex(ui: &MainWindow) -> (f32, f32, f32, String) {
    let acc = ui.global::<Theme>().get_accent();
    let (r, g, b) = (acc.red(), acc.green(), acc.blue());
    let (h, s, v) = rgb_to_hsv(r, g, b);
    (h, s, v, format!("#{r:02X}{g:02X}{b:02X}"))
}

fn clean_fs_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(stripped) => PathBuf::from(stripped),
        None => path.to_path_buf(),
    }
}

/// Безопасно разрешает относительный путь текстуры строго внутри папки скина.
fn resolve_texture_path(base_dir: &Path, raw_rel: &str) -> Option<PathBuf> {
    let trimmed = raw_rel.trim();
    if trimmed.is_empty() || trimmed.len() > 260 || trimmed.chars().any(|c| c.is_control()) {
        return None;
    }

    let rel = Path::new(trimmed);
    let mut clean_rel = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => clean_rel.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                warn!(
                    texture = trimmed,
                    "Skipped skin texture: path escapes theme directory"
                );
                return None;
            }
        }
    }

    let canon_base = fs::canonicalize(base_dir).ok()?;
    let canon_file = fs::canonicalize(canon_base.join(clean_rel)).ok()?;
    if !canon_file.is_file() || !canon_file.starts_with(&canon_base) {
        return None;
    }
    Some(clean_fs_path(&canon_file))
}

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

fn builtin_skins() -> Vec<SkinSpec> {
    vec![
        SkinSpec {
            id: DEFAULT_SKIN_ID.into(),
            manifest: SkinManifest {
                schema_version: 1,
                name: "OPVS Studio Dark".into(),
                subtitle: "Графитовый студийный тёмный".into(),
                subtitle_en: "Graphite studio dark".into(),
                author: "OPVS".into(),
                version: "1.0".into(),
                is_light: false,
                bg_canvas: s("#0c0c0c"),
                bg_sidebar: s("#111111"),
                bg_glass: s("#141519a0"),
                bg_bar: s("#121316f4"),
                accent: s("#f5a623"),
                accent_hover: s("#ffb83f"),
                accent_fg: s("#111111"),
                surface: s("#1e1e1e"),
                surface_hover: s("#2a2a2a"),
                border_subtle: s("#ffffff1f"),
                text_primary: s("#f4f4f6"),
                text_muted: s("#a1a6b2"),
                danger: s("#e5484d"),
                badge_gold_bg: s("#f5c518"),
                badge_gold_fg: s("#0d0d0d"),
                radius_sm: Some(7.0),
                radius_md: Some(11.0),
                radius_lg: Some(16.0),
                texture: None,
                texture_opacity: Some(0.24),
            },
            texture_path: None,
        },
        SkinSpec {
            id: "builtin:studio-light".into(),
            manifest: SkinManifest {
                schema_version: 1,
                name: "OPVS Studio Light".into(),
                subtitle: "Чистый студийный свет + сатиновое золото".into(),
                subtitle_en: "Clean studio white + satin gold".into(),
                author: "OPVS".into(),
                version: "1.0".into(),
                is_light: true,
                bg_canvas: s("#eaedf3"),
                bg_sidebar: s("#e1e5ee"),
                bg_glass: s("#f6f8fca6"),
                bg_bar: s("#fffffff6"),
                accent: s("#c58b2a"),
                accent_hover: s("#d99c35"),
                accent_fg: s("#ffffff"),
                surface: s("#ffffffeb"),
                surface_hover: s("#e6eaf2f8"),
                border_subtle: s("#0f172a24"),
                text_primary: s("#111113"),
                text_muted: s("#575760"),
                danger: s("#d9383e"),
                badge_gold_bg: s("#c58b2a"),
                badge_gold_fg: s("#ffffff"),
                radius_sm: Some(7.0),
                radius_md: Some(11.0),
                radius_lg: Some(16.0),
                texture: None,
                texture_opacity: Some(0.16),
            },
            texture_path: None,
        },
        SkinSpec {
            id: "builtin:oled-black".into(),
            manifest: SkinManifest {
                schema_version: 1,
                name: "OPVS OLED".into(),
                subtitle: "Абсолютный чёрный для кино".into(),
                subtitle_en: "True OLED black for cinema".into(),
                author: "OPVS".into(),
                version: "1.0".into(),
                is_light: false,
                bg_canvas: s("#000000"),
                bg_sidebar: s("#050608"),
                bg_glass: s("#0a0b0ea0"),
                bg_bar: s("#050608f4"),
                accent: s("#f5a623"),
                accent_hover: s("#ffb83f"),
                accent_fg: s("#111216"),
                surface: s("#12141ad8"),
                surface_hover: s("#1d202aeb"),
                border_subtle: s("#ffffff22"),
                text_primary: s("#f6f7f9"),
                text_muted: s("#9ba2b2"),
                danger: s("#e5484d"),
                badge_gold_bg: s("#f5c518"),
                badge_gold_fg: s("#0d0d0d"),
                radius_sm: Some(7.0),
                radius_md: Some(11.0),
                radius_lg: Some(16.0),
                texture: None,
                texture_opacity: Some(0.22),
            },
            texture_path: None,
        },
        SkinSpec {
            id: "builtin:iron-forge".into(),
            manifest: SkinManifest {
                schema_version: 1,
                name: "Iron Forge".into(),
                subtitle: "Тёмный металл + янтарный акцент".into(),
                subtitle_en: "Dark forged metal + amber accent".into(),
                author: "OPVS".into(),
                version: "1.0".into(),
                is_light: false,
                bg_canvas: s("#0d0a09"),
                bg_sidebar: s("#130e0c"),
                bg_glass: s("#181210a6"),
                bg_bar: s("#140f0cf0"),
                accent: s("#d96b27"),
                accent_hover: s("#f08036"),
                accent_fg: s("#ffffff"),
                surface: s("#281e19cc"),
                surface_hover: s("#3b2c24e6"),
                border_subtle: s("#ffae6b30"),
                text_primary: s("#fff3e8"),
                text_muted: s("#bfa797"),
                danger: s("#ef4444"),
                badge_gold_bg: s("#f59e0b"),
                badge_gold_fg: s("#140f0c"),
                radius_sm: Some(6.0),
                radius_md: Some(10.0),
                radius_lg: Some(14.0),
                texture: None,
                texture_opacity: Some(0.30),
            },
            texture_path: None,
        },
    ]
}

fn example_skin_manifest() -> SkinManifest {
    SkinManifest {
        schema_version: 1,
        name: "Emerald Glass (Example)".into(),
        subtitle: "Эталонный кастомный скин • положи bg.png рядом".into(),
        subtitle_en: "Reference custom skin • drop bg.png alongside".into(),
        author: "OPVS".into(),
        version: "1.0".into(),
        is_light: false,
        bg_canvas: s("#0a0e14"),
        bg_sidebar: s("#0d131c"),
        bg_glass: s("#121a26c8"),
        bg_bar: s("#0e141ef0"),
        accent: s("#00c27a"),
        accent_hover: s("#19d98f"),
        accent_fg: s("#ffffff"),
        surface: s("#1a2434d4"),
        surface_hover: s("#253349eb"),
        border_subtle: s("#7ef5cc26"),
        text_primary: s("#eefbf6"),
        text_muted: s("#93b3a8"),
        danger: s("#e5484d"),
        badge_gold_bg: s("#34d399"),
        badge_gold_fg: s("#07130f"),
        radius_sm: Some(8.0),
        radius_md: Some(12.0),
        radius_lg: Some(18.0),
        texture: s("bg.png"),
        texture_opacity: Some(0.28),
    }
}

fn ensure_themes_template(themes_dir: &Path) {
    if themes_dir.exists() {
        return;
    }
    let sample_dir = themes_dir.join("custom-example");
    if fs::create_dir_all(&sample_dir).is_ok() {
        let sample = example_skin_manifest();
        if let Ok(json) = serde_json::to_string_pretty(&sample) {
            let _ = fs::write(sample_dir.join("theme.json"), json);
        }
    }
}

fn load_custom_skins_from_dir(themes_dir: &Path) -> Vec<SkinSpec> {
    let Ok(entries) = fs::read_dir(themes_dir) else {
        return Vec::new();
    };

    let mut custom = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let (manifest_path, base_dir, id_part) = if path.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let mp = path.join("theme.json");
            (mp, path, name)
        } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
            let name = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "custom".into());
            let parent = path.parent().unwrap_or(themes_dir).to_path_buf();
            (path, parent, name)
        } else {
            continue;
        };

        let Ok(meta) = fs::metadata(&manifest_path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_SKIN_MANIFEST_BYTES {
            warn!(
                path = %manifest_path.display(),
                "Skipped skin: missing file or exceeds 128 KB limit"
            );
            continue;
        }

        match fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<SkinManifest>(&raw).ok())
        {
            Some(mut manifest) => {
                if manifest.name.trim().is_empty() {
                    manifest.name = id_part.clone();
                } else {
                    manifest.name = manifest.name.trim().chars().take(64).collect();
                }
                manifest.subtitle = manifest.subtitle.trim().chars().take(128).collect();
                manifest.subtitle_en = manifest.subtitle_en.trim().chars().take(128).collect();
                manifest.author = manifest.author.trim().chars().take(48).collect();
                if manifest.subtitle.is_empty() {
                    manifest.subtitle = format!("data/themes/{id_part}");
                }

                let tex_path = manifest
                    .texture
                    .as_deref()
                    .and_then(|rel| resolve_texture_path(&base_dir, rel));

                custom.push(SkinSpec {
                    id: format!("custom:{id_part}"),
                    manifest,
                    texture_path: tex_path,
                });
            }
            None => {
                warn!("Failed to parse skin manifest: {}", manifest_path.display());
            }
        }
    }

    custom.sort_by(|a, b| {
        a.manifest
            .name
            .to_lowercase()
            .cmp(&b.manifest.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    custom
}

pub fn load_all_skins(user_themes_dir: &Path, bundled_themes_dir: &Path) -> Vec<SkinSpec> {
    ensure_themes_template(user_themes_dir);
    let mut skins = builtin_skins();
    if bundled_themes_dir != user_themes_dir {
        skins.extend(load_custom_skins_from_dir(bundled_themes_dir));
    }
    for user_skin in load_custom_skins_from_dir(user_themes_dir) {
        if let Some(existing) = skins.iter_mut().find(|s| s.id == user_skin.id) {
            *existing = user_skin;
        } else {
            skins.push(user_skin);
        }
    }
    skins
}

/// Подбирает скин по сохранённому ID (поддерживает старый `"default"` -> `builtin:studio-dark`).
pub fn resolve_skin_id<'a>(skins: &'a [SkinSpec], wanted: &str) -> Option<&'a SkinSpec> {
    let trimmed = wanted.trim();
    let target = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        DEFAULT_SKIN_ID
    } else {
        trimmed
    };
    skins
        .iter()
        .find(|s| s.id == target)
        .or_else(|| skins.iter().find(|s| s.id == DEFAULT_SKIN_ID))
        .or_else(|| skins.first())
}

pub fn build_skin_items(skins: &[SkinSpec], active_id: &str, is_en: bool) -> Vec<SkinItem> {
    skins
        .iter()
        .map(|s| {
            let base_sub = s.manifest.display_subtitle(is_en);
            let mut sub = if !s.manifest.author.is_empty()
                && s.id.starts_with("custom:")
                && !base_sub.contains(&s.manifest.author)
            {
                format!("{} • {}", s.manifest.author, base_sub)
            } else {
                base_sub.to_string()
            };
            if s.texture_path.is_some() {
                sub.push_str(if is_en {
                    " • texture"
                } else {
                    " • текстура"
                });
            }
            SkinItem {
                id: s.id.clone().into(),
                name: s.manifest.name.clone().into(),
                subtitle: sub.into(),
                active: s.id == active_id,
            }
        })
        .collect()
}

pub fn build_accent_items(active_id: &str, is_en: bool) -> Vec<AccentItem> {
    let norm = if active_id.eq_ignore_ascii_case("ruby") {
        "crimson"
    } else {
        active_id
    };
    ACCENTS
        .iter()
        .map(|a| AccentItem {
            id: a.id.into(),
            name: a.display_name(is_en).into(),
            swatch: parse_hex_color(a.accent).unwrap_or_else(|| Color::from_rgb_u8(245, 166, 35)),
            active: a.id == norm,
        })
        .collect()
}

/// Применяет пресет акцента по ID либо произвольный HEX (`#RRGGBB` / `#RGB`).
pub fn apply_accent(ui: &MainWindow, accent_id: &str, is_en: bool) -> Option<String> {
    let trimmed = accent_id.trim();
    let canonical = if trimmed.eq_ignore_ascii_case("ruby") {
        "crimson"
    } else {
        trimmed
    };
    if let Some(spec) = ACCENTS.iter().find(|a| a.id == canonical) {
        let theme = ui.global::<Theme>();
        if let Some(c) = parse_hex_color(spec.accent) {
            theme.set_accent(c);
        }
        if let Some(c) = parse_hex_color(spec.hover) {
            theme.set_accent_hover(c);
        }
        if let Some(c) = parse_hex_color(spec.fg) {
            theme.set_accent_fg(c);
        }
        return Some(spec.display_name(is_en).to_string());
    }
    if let Some((hex, r, g, b)) = normalize_custom_accent_hex(trimmed) {
        apply_custom_accent_rgb(ui, r, g, b);
        return Some(hex);
    }
    None
}

pub fn apply_skin(ui: &MainWindow, skin: &SkinSpec) {
    let theme = ui.global::<Theme>();
    let resolved = resolve_manifest_theme(&skin.manifest);

    theme.set_is_light(resolved.is_light);
    theme.set_bg_canvas(resolved.bg_canvas);
    theme.set_bg_sidebar(resolved.bg_sidebar);
    theme.set_bg_glass(resolved.bg_glass);
    theme.set_bg_bar(resolved.bg_bar);
    theme.set_accent(resolved.accent);
    theme.set_accent_hover(resolved.accent_hover);
    theme.set_accent_fg(resolved.accent_fg);
    theme.set_surface(resolved.surface);
    theme.set_surface_hover(resolved.surface_hover);
    theme.set_border_subtle(resolved.border_subtle);
    theme.set_text_primary(resolved.text_primary);
    theme.set_text_muted(resolved.text_muted);
    theme.set_danger(resolved.danger);
    theme.set_badge_gold_bg(resolved.badge_gold_bg);
    theme.set_badge_gold_fg(resolved.badge_gold_fg);
    theme.set_radius_sm(resolved.radius_sm);
    theme.set_radius_md(resolved.radius_md);
    theme.set_radius_lg(resolved.radius_lg);
    theme.set_skin_opacity(resolved.texture_opacity);

    if let Some(tex) = skin.texture_path.as_deref() {
        apply_texture_file(ui, tex);
    } else {
        theme.set_has_skin_texture(false);
        theme.set_skin_texture(Image::default());
    }

    crate::win_drop::set_popup_menu_theme(resolved.is_light);
    ui.set_active_skin_name(skin.manifest.name.clone().into());
    info!(skin = %skin.manifest.name, id = %skin.id, is_light = resolved.is_light, "Applied skin");
}

pub fn apply_texture_file(ui: &MainWindow, path: &Path) -> bool {
    match Image::load_from_path(path) {
        Ok(img) => {
            let theme = ui.global::<Theme>();
            theme.set_skin_texture(img);
            theme.set_has_skin_texture(true);
            info!(texture = %path.display(), "Loaded skin texture");
            true
        }
        Err(err) => {
            warn!("Failed to load skin texture {}: {err}", path.display());
            false
        }
    }
}

fn copy_theme_globals(src: &Theme<'_>, dst: &Theme<'_>) {
    dst.set_is_light(src.get_is_light());
    dst.set_bg_canvas(src.get_bg_canvas());
    dst.set_bg_sidebar(src.get_bg_sidebar());
    dst.set_bg_glass(src.get_bg_glass());
    dst.set_bg_bar(src.get_bg_bar());
    dst.set_accent(src.get_accent());
    dst.set_accent_hover(src.get_accent_hover());
    dst.set_accent_fg(src.get_accent_fg());
    dst.set_surface(src.get_surface());
    dst.set_surface_hover(src.get_surface_hover());
    dst.set_border_subtle(src.get_border_subtle());
    dst.set_text_primary(src.get_text_primary());
    dst.set_text_muted(src.get_text_muted());
    dst.set_danger(src.get_danger());
    dst.set_badge_gold_bg(src.get_badge_gold_bg());
    dst.set_badge_gold_fg(src.get_badge_gold_fg());
    dst.set_radius_sm(src.get_radius_sm());
    dst.set_radius_md(src.get_radius_md());
    dst.set_radius_lg(src.get_radius_lg());
    dst.set_has_skin_texture(src.get_has_skin_texture());
    dst.set_skin_texture(src.get_skin_texture());
    dst.set_skin_opacity(src.get_skin_opacity());
    dst.set_ui_scale(src.get_ui_scale());
}

/// Синхронизирует все токены `Theme` и язык `Tr` из главного окна в откреплённый `PlaylistWindow`.
pub fn sync_theme_to_playlist(main_ui: &MainWindow, pl_ui: &PlaylistWindow) {
    copy_theme_globals(&main_ui.global::<Theme>(), &pl_ui.global::<Theme>());
    pl_ui
        .global::<Tr>()
        .set_lang(main_ui.global::<Tr>().get_lang());
}

/// Синхронизирует все токены `Theme` и язык `Tr` из главного окна в откреплённый `ControlWindow` (`F7`).
pub fn sync_theme_to_control(main_ui: &MainWindow, ctrl_ui: &ControlWindow) {
    copy_theme_globals(&main_ui.global::<Theme>(), &ctrl_ui.global::<Theme>());
    ctrl_ui
        .global::<Tr>()
        .set_lang(main_ui.global::<Tr>().get_lang());
}

/// Синхронизирует `Theme` и `Tr` в owned popup-окно Дебаггера (`F12`).
pub fn sync_theme_to_debug(main_ui: &MainWindow, dbg_ui: &DebugWindow) {
    copy_theme_globals(&main_ui.global::<Theme>(), &dbg_ui.global::<Theme>());
    dbg_ui
        .global::<Tr>()
        .set_lang(main_ui.global::<Tr>().get_lang());
}

/// Синхронизирует `Theme` в owned popup-окно превью-тоста чата.
pub fn sync_theme_to_chat_toast(main_ui: &MainWindow, toast_ui: &ChatToastWindow) {
    copy_theme_globals(&main_ui.global::<Theme>(), &toast_ui.global::<Theme>());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_colors_short_and_long_formats() {
        assert_eq!(
            parse_hex_color("#0f8"),
            Some(Color::from_rgb_u8(0, 255, 136))
        );
        assert_eq!(
            parse_hex_color("f0a8"),
            Some(Color::from_argb_u8(0x88, 0xff, 0x00, 0xaa))
        );
        assert_eq!(
            parse_hex_color("#16a374"),
            Some(Color::from_rgb_u8(0x16, 0xa3, 0x74))
        );
        assert_eq!(
            parse_hex_color("#141414eb"),
            Some(Color::from_argb_u8(0xeb, 0x14, 0x14, 0x14))
        );
        assert_eq!(parse_hex_color("#12345"), None);
        assert_eq!(parse_hex_color("not-a-color"), None);
    }

    #[test]
    fn hsv_rgb_roundtrip_and_auto_contrast_work() {
        assert_eq!(hsv_to_rgb(0.0, 1.0, 1.0), (255, 0, 0));
        assert_eq!(hsv_to_rgb(120.0, 1.0, 1.0), (0, 255, 0));
        assert_eq!(hsv_to_rgb(240.0, 1.0, 1.0), (0, 0, 255));

        let (h, s, v) = rgb_to_hsv(0xe1, 0x1d, 0x48);
        let (r2, g2, b2) = hsv_to_rgb(h, s, v);
        assert!((r2 as i16 - 0xe1).abs() <= 1);
        assert!((g2 as i16 - 0x1d).abs() <= 1);
        assert!((b2 as i16 - 0x48).abs() <= 1);

        assert_eq!(
            normalize_custom_accent_hex("e11d48"),
            Some(("#E11D48".to_string(), 0xe1, 0x1d, 0x48))
        );
        assert_eq!(
            normalize_custom_accent_hex("#f0a"),
            Some(("#FF00AA".to_string(), 0xff, 0x00, 0xaa))
        );
        assert_eq!(normalize_custom_accent_hex("#12345"), None);

        // Тёмный кримсон -> белый текст; яркий циан -> тёмный текст
        let (_, _, crimson_fg) = derive_accent_triplet(0xe1, 0x1d, 0x48);
        let (_, _, cyan_fg) = derive_accent_triplet(0x00, 0xd4, 0xff);
        assert_eq!(crimson_fg, Color::from_rgb_u8(0xff, 0xff, 0xff));
        assert_eq!(cyan_fg, Color::from_rgb_u8(0x11, 0x12, 0x16));
    }

    #[test]
    fn minimal_manifest_inherits_defaults_and_clamps_values() {
        let dark_raw = r##"{
            "name": "Minimal Accent",
            "accent": "#16a374",
            "radius_sm": 999.0,
            "texture_opacity": 2.5
        }"##;
        let dark_m: SkinManifest = serde_json::from_str(dark_raw).unwrap();
        let resolved_dark = resolve_manifest_theme(&dark_m);
        let dark_base = ResolvedTheme::base(false);
        assert_eq!(resolved_dark.accent, Color::from_rgb_u8(0x16, 0xa3, 0x74));
        assert_eq!(resolved_dark.bg_canvas, dark_base.bg_canvas);
        assert_eq!(resolved_dark.bg_sidebar, dark_base.bg_sidebar);
        assert_eq!(resolved_dark.danger, dark_base.danger);
        assert_eq!(resolved_dark.radius_sm, 20.0);
        assert_eq!(resolved_dark.radius_lg, dark_base.radius_lg);
        assert_eq!(resolved_dark.texture_opacity, 0.85);

        let light_raw = r##"{ "name": "Light Mini", "is_light": true, "bg_sidebar": "#eef1f5" }"##;
        let light_m: SkinManifest = serde_json::from_str(light_raw).unwrap();
        let resolved_light = resolve_manifest_theme(&light_m);
        let light_base = ResolvedTheme::base(true);
        assert!(resolved_light.is_light);
        assert_eq!(
            resolved_light.bg_sidebar,
            Color::from_rgb_u8(0xee, 0xf1, 0xf5)
        );
        assert_eq!(resolved_light.bg_canvas, light_base.bg_canvas);
        assert_eq!(resolved_light.texture_opacity, 0.16);
    }

    #[test]
    fn load_custom_skins_blocks_texture_traversal_and_handles_invalid_json() {
        let root = std::env::temp_dir().join(format!("opvs_skins_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ok_dir = root.join("neon");
        let bad_tex_dir = root.join("traversal");
        let broken_dir = root.join("broken");
        fs::create_dir_all(&ok_dir).unwrap();
        fs::create_dir_all(&bad_tex_dir).unwrap();
        fs::create_dir_all(&broken_dir).unwrap();

        fs::write(root.join("secret.png"), b"not-allowed").unwrap();
        fs::write(ok_dir.join("bg.png"), b"stub-png").unwrap();
        fs::write(
            ok_dir.join("theme.json"),
            r##"{"name":"Neon","accent":"#00ffcc","texture":"bg.png"}"##,
        )
        .unwrap();
        fs::write(
            bad_tex_dir.join("theme.json"),
            r#"{"name":"Sneaky","texture":"../secret.png"}"#,
        )
        .unwrap();
        fs::write(broken_dir.join("theme.json"), "{ invalid json").unwrap();

        let loaded = load_custom_skins_from_dir(&root);
        assert_eq!(loaded.len(), 2);

        let neon = loaded.iter().find(|s| s.id == "custom:neon").unwrap();
        assert!(neon
            .texture_path
            .as_deref()
            .and_then(|p| p.file_name())
            .map(|n| n == "bg.png")
            .unwrap_or(false));

        let sneaky = loaded.iter().find(|s| s.id == "custom:traversal").unwrap();
        assert!(sneaky.texture_path.is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_skin_id_handles_legacy_default_and_fallback() {
        let builtins = builtin_skins();
        assert_eq!(
            resolve_skin_id(&builtins, "default").unwrap().id,
            DEFAULT_SKIN_ID
        );
        assert_eq!(resolve_skin_id(&builtins, "").unwrap().id, DEFAULT_SKIN_ID);
        assert_eq!(
            resolve_skin_id(&builtins, "builtin:iron-forge").unwrap().id,
            "builtin:iron-forge"
        );
        assert_eq!(
            resolve_skin_id(&builtins, "custom:deleted").unwrap().id,
            DEFAULT_SKIN_ID
        );
    }

    #[test]
    fn skin_and_accent_labels_switch_cleanly_between_ru_and_en() {
        let builtins = builtin_skins();
        let ru_skins = build_skin_items(&builtins, DEFAULT_SKIN_ID, false);
        let en_skins = build_skin_items(&builtins, DEFAULT_SKIN_ID, true);
        assert_eq!(ru_skins[0].subtitle.as_str(), "Графитовый студийный тёмный");
        assert_eq!(en_skins[0].subtitle.as_str(), "Graphite studio dark");

        let ru_accents = build_accent_items("gold", false);
        let en_accents = build_accent_items("gold", true);
        assert_eq!(ru_accents[0].name.as_str(), "Золото");
        assert_eq!(en_accents[0].name.as_str(), "Gold");
    }
}
