//! Bridges the active Omarchy theme into libadwaita's named colors.
//!
//! Omarchy publishes the current theme's palette at a stable path,
//! `~/.local/state/omarchy/current/theme/colors.toml` (a symlink that Omarchy
//! re-points when you switch themes; older installs kept it under
//! `~/.config/omarchy`, which is still checked). Calix already styles itself entirely
//! through libadwaita named colors (`@accent_bg_color`, `@window_fg_color`,
//! `@borders`, …), so matching the desktop theme is just a matter of reading
//! that palette and overriding those colors — in both spellings libadwaita
//! understands: the legacy `@define-color` names and the modern `:root`
//! custom properties (`--accent-bg-color`, …) that 1.6+ widgets read.
//!
//! The palette is read at startup and again whenever Omarchy switches themes.
//! `omarchy theme set` deletes and replaces the `theme` directory, then
//! rewrites `theme.name` beside it, so the watch sits on `current/` rather
//! than on `colors.toml` itself — a watch on the file dies with the directory
//! it was in. On a machine without Omarchy the file is simply absent and we
//! fall back to stock Adwaita.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

pub struct ThemeOverrides {
    /// CSS `@define-color` block overriding libadwaita's named colors.
    pub css: String,
    /// Whether the theme's background is dark, so the caller can force the
    /// matching libadwaita color scheme (symbolic icons and dark-aware
    /// widgets key off this rather than the overridden colors).
    pub dark: bool,
}

/// Only the keys we map. Everything is optional so a partial or unfamiliar
/// `colors.toml` degrades gracefully instead of failing the whole read.
///
/// Omarchy names the semantic hues (`red`, `green`, `yellow`). Current
/// palettes also ship the ANSI slots (`color1`, `color2`, `color3`) with the
/// same values. Those are separate keys: a serde alias would treat `green` and
/// `color2` as one field and reject the file, which is what left the window
/// stuck on the last palette that parsed.
#[derive(serde::Deserialize)]
struct Palette {
    /// `"dark"` or `"light"` — the theme's own declaration of which it is,
    /// which beats inferring it from the background.
    mode: Option<String>,
    accent: Option<String>,
    background: Option<String>,
    foreground: Option<String>,
    red: Option<String>,    // -> destructive / error
    green: Option<String>,  // -> success
    yellow: Option<String>, // -> warning
    #[serde(rename = "color1")]
    color1: Option<String>,
    #[serde(rename = "color2")]
    color2: Option<String>,
    #[serde(rename = "color3")]
    color3: Option<String>,
}

/// The named hue when the palette has one, otherwise the older ANSI slot.
fn hue<'a>(named: &'a Option<String>, indexed: &'a Option<String>) -> Option<&'a str> {
    named.as_deref().or(indexed.as_deref())
}

/// Reads the active Omarchy theme and returns libadwaita color overrides, or
/// `None` if Omarchy isn't present or the palette is unusable (in which case
/// the app keeps its stock Adwaita colors).
pub fn theme_overrides() -> Option<ThemeOverrides> {
    let path = palette_paths(
        &crate::xdg::host_state_home(),
        &crate::xdg::host_config_home(),
    )
    .into_iter()
    .find(|path| path.exists())?;
    let contents = std::fs::read_to_string(&path).ok()?;
    let overrides = overrides_from_toml(&contents);
    if overrides.is_none() {
        eprintln!("calix: no usable palette in {}", path.display());
    }
    overrides
}

/// The monospace family the desktop's terminal uses, so the calendar grid can
/// be set in the same face as everything else on screen. `None` means fall back
/// to whatever fontconfig calls `monospace`.
///
/// Read from `~/.config/alacritty/alacritty.toml`, which is where Omarchy keeps
/// the font — the theme files carry colors only, and the font is a user choice
/// that survives theme switches. `import`s aren't followed: a font declared only
/// in an imported file falls back rather than being chased across files.
pub fn terminal_font_family() -> Option<String> {
    let path = crate::xdg::host_config_home().join("alacritty/alacritty.toml");
    font_family_from_toml(&std::fs::read_to_string(path).ok()?)
}

/// Alacritty's font family, from either spelling of the same table:
/// `[font] normal = { family = "…" }` or `[font.normal] family = "…"`.
fn font_family_from_toml(contents: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct AlacrittyConfig {
        font: Option<Font>,
    }
    #[derive(serde::Deserialize)]
    struct Font {
        normal: Option<FontFace>,
    }
    #[derive(serde::Deserialize)]
    struct FontFace {
        family: Option<String>,
    }

    let config: AlacrittyConfig = toml::from_str(contents).ok()?;
    config
        .font?
        .normal?
        .family
        .map(|family| family.trim().to_string())
        .filter(|family| !family.is_empty())
        // The name is interpolated into a CSS declaration, and no real family
        // contains either character.
        .filter(|family| !family.contains(['"', ';']))
}

/// Where `colors.toml` may live, newest layout first. Omarchy moved the
/// `current` symlink out of `~/.config/omarchy` and into `~/.local/state/omarchy`;
/// both are checked so the theming works either side of that move.
fn palette_paths(state_home: &Path, config_home: &Path) -> [PathBuf; 2] {
    [
        state_home.join("omarchy/current/theme/colors.toml"),
        config_home.join("omarchy/current/theme/colors.toml"),
    ]
}

/// Directories to watch for a theme switch, newest layout first.
///
/// `omarchy theme set` removes `current/theme` and moves the staged theme into
/// its place, then rewrites `current/theme.name`. Both of those are children of
/// `current/`. Watching `colors.toml` itself does not survive the replace.
/// The GTK frontend is what watches; this stays here so the path can be tested
/// without a display.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub(crate) fn theme_switch_dirs(state_home: &Path, config_home: &Path) -> [PathBuf; 2] {
    palette_paths(state_home, config_home).map(|path| {
        path.parent()
            .and_then(|theme| theme.parent())
            .map(Path::to_path_buf)
            .unwrap_or(path)
    })
}

fn overrides_from_toml(contents: &str) -> Option<ThemeOverrides> {
    let palette: Palette = toml::from_str(contents)
        .inspect_err(|e| eprintln!("calix: failed to parse Omarchy palette: {e}"))
        .ok()?;

    // Accent, background and foreground are the load-bearing three; without
    // all of them there's nothing coherent to theme, so bail to defaults.
    let accent = palette.accent.as_deref().and_then(parse_hex)?;
    let background = palette.background.as_deref().and_then(parse_hex)?;
    let foreground = palette.foreground.as_deref().and_then(parse_hex)?;

    // The theme says which it is; every other themed app on the desktop reads
    // that declaration, so we follow it rather than second-guessing from the
    // background. Luminance is only the fallback for a palette without `mode`.
    let dark = match palette.mode.as_deref().map(str::trim) {
        Some("dark") => true,
        Some("light") => false,
        _ => luminance(background) < 0.5,
    };

    // Each named color is emitted in both spellings libadwaita understands:
    // the legacy `@define-color name` (which Calix's own CSS references, and
    // which libadwaita < 1.6 widgets read) and the modern `--name-color`
    // custom property in `:root` (which libadwaita >= 1.6 widgets read via
    // `var()`). Overriding only one leaves the other half of the UI on stock
    // Adwaita colors, so we set both to the same value.
    let mut legacy = String::new();
    let mut root = String::new();
    macro_rules! set {
        ($name:literal, $c:expr) => {{
            let hex = to_hex($c);
            let _ = writeln!(legacy, "@define-color {} {};", $name, hex);
            let _ = writeln!(root, "  --{}: {};", $name.replace('_', "-"), hex);
        }};
    }

    // Content surfaces sit flat on the theme background — matching Omarchy's
    // own terminal-derived, largely-flat look — while chrome (headerbar,
    // sidebar, popovers, cards, dialogs) is nudged a few percent off the
    // background so it separates without inventing colors the palette lacks.
    set!("window_bg_color", background);
    set!("window_fg_color", foreground);
    set!("view_bg_color", background);
    set!("view_fg_color", foreground);
    set!("headerbar_bg_color", elevate(background, 0.05, dark));
    set!("headerbar_fg_color", foreground);
    set!("sidebar_bg_color", elevate(background, 0.04, dark));
    set!("sidebar_fg_color", foreground);
    set!("card_bg_color", elevate(background, 0.06, dark));
    set!("card_fg_color", foreground);
    set!("popover_bg_color", elevate(background, 0.06, dark));
    set!("popover_fg_color", foreground);
    set!("dialog_bg_color", elevate(background, 0.05, dark));
    set!("dialog_fg_color", foreground);

    // Each fill gets its ink (`*_fg_color`) and its standalone text color
    // (`accent_color`, `destructive_color`, …), the hue used as text on the
    // window. libadwaita would derive the standalone one, but anything else
    // that defines it wins instead — a user gtk.css or GTK_THEME — and the
    // result needn't read on this background. So it is set here, nudged
    // toward the foreground until it does.
    let ink = |c| readable_on(c, background, foreground);
    set!("accent_bg_color", accent);
    set!("accent_fg_color", on_color(accent));
    set!("accent_color", ink(accent));

    if let Some(c) = hue(&palette.red, &palette.color1).and_then(parse_hex) {
        set!("destructive_bg_color", c);
        set!("destructive_fg_color", on_color(c));
        set!("error_bg_color", c);
        set!("error_fg_color", on_color(c));
        set!("destructive_color", ink(c));
        set!("error_color", ink(c));
    }
    if let Some(c) = hue(&palette.green, &palette.color2).and_then(parse_hex) {
        set!("success_bg_color", c);
        set!("success_fg_color", on_color(c));
        set!("success_color", ink(c));
    }
    if let Some(c) = hue(&palette.yellow, &palette.color3).and_then(parse_hex) {
        set!("warning_bg_color", c);
        set!("warning_fg_color", on_color(c));
        set!("warning_color", ink(c));
    }

    // Grid lines: a faint wash of the foreground, matching how Adwaita defines
    // `borders` as low-alpha ink over the surface. Only the legacy name is
    // needed — Calix's grid CSS reads `@borders`, and libadwaita's own
    // `--border-color` already derives from the (now themed) foreground.
    let _ = writeln!(
        legacy,
        "@define-color borders rgba({}, {}, {}, 0.15);",
        foreground.r, foreground.g, foreground.b
    );

    let css = format!("{legacy}\n:root {{\n{root}}}\n");
    Some(ThemeOverrides { css, dark })
}

#[derive(Clone, Copy)]
struct Rgb {
    r: u8,
    g: u8,
    b: u8,
}

const WHITE: Rgb = Rgb {
    r: 255,
    g: 255,
    b: 255,
};
const BLACK: Rgb = Rgb { r: 0, g: 0, b: 0 };

fn parse_hex(s: &str) -> Option<Rgb> {
    let s = s.trim().trim_start_matches('#');
    // Checked as hex digits, not just as six bytes: byte slicing below would
    // split a multi-byte character, and `from_str_radix` accepts a sign.
    if s.len() != 6 || !s.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(Rgb {
        r: u8::from_str_radix(&s[0..2], 16).ok()?,
        g: u8::from_str_radix(&s[2..4], 16).ok()?,
        b: u8::from_str_radix(&s[4..6], 16).ok()?,
    })
}

fn to_hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)
}

/// Perceived relative luminance in 0.0..=1.0 (Rec. 709 weights).
fn luminance(c: Rgb) -> f32 {
    (0.2126 * c.r as f32 + 0.7152 * c.g as f32 + 0.0722 * c.b as f32) / 255.0
}

/// Blend `a` toward `b`; `t` of 0.0 yields `a`, 1.0 yields `b`.
fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let lerp = |x: u8, y: u8| {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgb {
        r: lerp(a.r, b.r),
        g: lerp(a.g, b.g),
        b: lerp(a.b, b.b),
    }
}

/// Raise a surface off the background: lighter on dark themes, darker on light
/// ones, so stacked chrome reads as elevated in either mode.
fn elevate(base: Rgb, level: f32, dark: bool) -> Rgb {
    mix(base, if dark { WHITE } else { BLACK }, level)
}

/// WCAG relative luminance: channels are linearized from sRGB before weighting,
/// unlike `luminance`, which only needs to tell light backgrounds from dark.
fn relative_luminance(c: Rgb) -> f32 {
    let linear = |v: u8| {
        let s = v as f32 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
}

/// A legible ink color to place *on* `c`: whichever of black or white has the
/// higher WCAG contrast ratio against it (the palette only gives us the fill,
/// not its contrasting pair).
fn on_color(c: Rgb) -> Rgb {
    if contrast(BLACK, c) > contrast(WHITE, c) {
        BLACK
    } else {
        WHITE
    }
}

/// `c` as text on `background`: itself if it already meets WCAG AA (4.5:1),
/// otherwise the least blend toward `foreground` that does. The foreground is
/// the theme's own body text, so the blend stays in the palette's family
/// instead of jumping to black or white.
fn readable_on(c: Rgb, background: Rgb, foreground: Rgb) -> Rgb {
    const AA: f32 = 4.5;
    (0..=20)
        .map(|step| mix(c, foreground, step as f32 / 20.0))
        .find(|candidate| contrast(*candidate, background) >= AA)
        // A palette whose own text fails AA: take the stronger of black and
        // white rather than ship something unreadable.
        .unwrap_or_else(|| on_color(background))
}

/// WCAG contrast ratio between two colors, from 1.0 (identical) to 21.0.
fn contrast(a: Rgb, b: Rgb) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The load-bearing part of a real Omarchy palette (Everforest), verbatim —
    /// including the key spellings, which are what this module has to match.
    const EVERFOREST: &str = r##"
mode = "dark"

accent = "#7fbbb3"
selection = "#3d484d"
muted = "#475258"

background = "#2d353b"
dark_background = "#21272c"
lighter_background = "#343f44"

foreground = "#d3c6aa"
light_foreground = "#9da9a0"

red = "#e67e80"
yellow = "#dbbc7f"
green = "#a7c080"
blue = "#7fbbb3"
"##;

    /// The value of a `@define-color` declaration in the emitted CSS.
    fn color(css: &str, name: &str) -> Option<String> {
        let prefix = format!("@define-color {name} ");
        css.lines().find_map(|line| {
            Some(
                line.trim()
                    .strip_prefix(&prefix)?
                    .trim_end_matches(';')
                    .to_string(),
            )
        })
    }

    #[test]
    fn a_color_that_is_not_six_hex_digits_is_refused_without_panicking() {
        // Six bytes, three characters: slicing by byte would split the euro
        // sign. This runs on every theme switch, inside the running app.
        assert!(parse_hex("#a\u{20ac}\u{e9}").is_none());
        assert!(parse_hex("#+f+f+f").is_none());
        assert!(parse_hex("#1A2b3c").is_some());
    }

    #[test]
    fn the_three_load_bearing_colors_reach_the_surfaces_and_the_accent() {
        let overrides = overrides_from_toml(EVERFOREST).expect("a usable palette");
        assert_eq!(
            color(&overrides.css, "window_bg_color").as_deref(),
            Some("#2d353b")
        );
        assert_eq!(
            color(&overrides.css, "window_fg_color").as_deref(),
            Some("#d3c6aa")
        );
        assert_eq!(
            color(&overrides.css, "accent_bg_color").as_deref(),
            Some("#7fbbb3")
        );
    }

    #[test]
    fn a_palette_that_names_a_hue_and_its_ansi_index_still_themes() {
        // Current Omarchy palettes ship both spellings (`green` and `color2`).
        // Reading that as one field rejects the whole file, so the window stays
        // on whatever colors it already had.
        let palette = r##"
mode = "dark"
accent = "#b2fff3"
background = "#05080a"
foreground = "#fff6ff"
green = "#baf7b5"
color2 = "#00ff00"
red = "#ff9fbc"
color1 = "#ff0000"
yellow = "#fff6c3"
color3 = "#ffff00"
"##;
        let overrides = overrides_from_toml(palette).expect("a usable palette");
        // The named hue is the one Omarchy calls the semantic color.
        assert_eq!(
            color(&overrides.css, "success_bg_color").as_deref(),
            Some("#baf7b5")
        );
        assert_eq!(
            color(&overrides.css, "destructive_bg_color").as_deref(),
            Some("#ff9fbc")
        );
        assert_eq!(
            color(&overrides.css, "warning_bg_color").as_deref(),
            Some("#fff6c3")
        );
    }

    #[test]
    fn an_indexed_palette_still_maps_color1_through_color3() {
        // Themes older than the named hues only have the ANSI slots.
        let palette = r##"
accent = "#7fbbb3"
background = "#2d353b"
foreground = "#d3c6aa"
color1 = "#e67e80"
color2 = "#a7c080"
color3 = "#dbbc7f"
"##;
        let overrides = overrides_from_toml(palette).expect("a usable palette");
        assert_eq!(
            color(&overrides.css, "destructive_bg_color").as_deref(),
            Some("#e67e80")
        );
        assert_eq!(
            color(&overrides.css, "success_bg_color").as_deref(),
            Some("#a7c080")
        );
        assert_eq!(
            color(&overrides.css, "warning_bg_color").as_deref(),
            Some("#dbbc7f")
        );
    }

    #[test]
    fn a_themes_semantic_colors_map_to_the_libadwaita_roles() {
        let overrides = overrides_from_toml(EVERFOREST).expect("a usable palette");
        let css = &overrides.css;
        // Omarchy names these by hue, not by index.
        assert_eq!(
            color(css, "destructive_bg_color").as_deref(),
            Some("#e67e80")
        );
        assert_eq!(color(css, "error_bg_color").as_deref(), Some("#e67e80"));
        assert_eq!(color(css, "success_bg_color").as_deref(), Some("#a7c080"));
        assert_eq!(color(css, "warning_bg_color").as_deref(), Some("#dbbc7f"));
    }

    /// Omarchy's Kanagawa, whose accent is its foreground: the theme that
    /// showed busy days in black once `accent_color` was left to be derived.
    const KANAGAWA: &str = r##"
mode = "dark"
accent = "#dcd7ba"
background = "#1f1f28"
foreground = "#dcd7ba"
red = "#c34043"
yellow = "#c0a36e"
green = "#76946a"
"##;

    /// Both spellings of a standalone color, which must agree.
    fn standalone(css: &str, name: &str) -> Rgb {
        let legacy = color(css, name).unwrap_or_else(|| panic!("@define-color {name}"));
        let property = format!("--{}: {legacy};", name.replace('_', "-"));
        assert!(css.contains(&property), "{property} is missing from :root");
        parse_hex(&legacy).expect("a hex color")
    }

    #[test]
    fn the_standalone_accent_is_set_so_nothing_else_can_derive_it() {
        // Left to libadwaita, `accent_color` came from whichever stylesheet
        // defined it last — a user gtk.css, or GTK_THEME — and Kanagawa's busy
        // days were drawn near-black on a near-black sidebar.
        let css = overrides_from_toml(KANAGAWA).expect("a usable palette").css;
        assert_eq!(to_hex(standalone(&css, "accent_color")), "#dcd7ba");
    }

    #[test]
    fn every_standalone_color_reads_on_the_themes_background() {
        // Kanagawa's red is only 2.6:1 on its background, too dim for text.
        for palette in [KANAGAWA, EVERFOREST] {
            let overrides = overrides_from_toml(palette).expect("a usable palette");
            let background = parse_hex(&color(&overrides.css, "window_bg_color").unwrap()).unwrap();
            for name in [
                "accent_color",
                "destructive_color",
                "error_color",
                "success_color",
                "warning_color",
            ] {
                let ink = standalone(&overrides.css, name);
                assert!(
                    contrast(ink, background) >= 4.5,
                    "{name} {} is {:.1}:1 on {}",
                    to_hex(ink),
                    contrast(ink, background),
                    to_hex(background)
                );
            }
        }
    }

    #[test]
    fn a_light_themes_pale_accent_is_darkened_until_it_reads() {
        let palette = r##"
mode = "light"
accent = "#f9e2af"
background = "#eff1f5"
foreground = "#4c4f69"
"##;
        let css = overrides_from_toml(palette).expect("a usable palette").css;
        let ink = standalone(&css, "accent_color");
        let background = parse_hex("#eff1f5").unwrap();
        assert!(contrast(ink, background) >= 4.5);
        assert!(
            luminance(ink) < luminance(parse_hex("#f9e2af").unwrap()),
            "darkened toward the foreground, not lightened"
        );
    }

    #[test]
    fn an_explicit_mode_wins_over_guessing_from_the_background() {
        // A theme can declare itself dark while carrying a light background
        // (Omarchy's own light themes do the reverse); the declaration is the
        // authority, since it's what every other themed app on the desktop reads.
        let palette = r##"
mode = "dark"
accent = "#7fbbb3"
background = "#eeeeee"
foreground = "#111111"
"##;
        assert!(overrides_from_toml(palette).expect("a usable palette").dark);
    }

    #[test]
    fn a_palette_without_a_mode_falls_back_to_the_backgrounds_luminance() {
        let light = r##"
accent = "#7fbbb3"
background = "#eeeeee"
foreground = "#111111"
"##;
        assert!(!overrides_from_toml(light).expect("a usable palette").dark);

        let dark = light.replace("#eeeeee", "#222222");
        assert!(overrides_from_toml(&dark).expect("a usable palette").dark);
    }

    #[test]
    fn a_palette_missing_a_load_bearing_color_yields_no_overrides() {
        // No accent: there's nothing coherent to theme, so the app keeps stock
        // Adwaita rather than half-recoloring itself.
        let palette = r##"
background = "#2d353b"
foreground = "#d3c6aa"
"##;
        assert!(overrides_from_toml(palette).is_none());
        assert!(overrides_from_toml("").is_none());
    }

    #[test]
    fn the_terminal_font_family_is_read_from_an_inline_table() {
        // The spelling Omarchy's own alacritty.toml ships with.
        let config = r##"
[font]
normal = { family = "JetBrainsMono Nerd Font", style = "Regular" }
size = 10
"##;
        assert_eq!(
            font_family_from_toml(config).as_deref(),
            Some("JetBrainsMono Nerd Font")
        );
    }

    #[test]
    fn the_terminal_font_family_is_read_from_a_section_too() {
        // Same structure, other spelling — a hand-edited config may use either.
        let config = r##"
[font.normal]
family = "Berkeley Mono"
"##;
        assert_eq!(
            font_family_from_toml(config).as_deref(),
            Some("Berkeley Mono")
        );
    }

    #[test]
    fn a_config_with_no_font_of_its_own_yields_no_family() {
        // A config that only imports the theme, which carries colors and no font.
        let config = r##"
general.import = [ "~/.local/state/omarchy/current/theme/alacritty.toml" ]

[window]
padding.x = 14
"##;
        assert_eq!(font_family_from_toml(config), None);
        assert_eq!(font_family_from_toml(""), None);
        assert_eq!(font_family_from_toml("this isn't toml at all ["), None);
    }

    #[test]
    fn a_blank_font_family_is_treated_as_absent() {
        // Rather than emitting `font-family: ""` and losing the fallback.
        let config = "[font]\nnormal = { family = \"   \" }\n";
        assert_eq!(font_family_from_toml(config), None);
    }

    #[test]
    fn a_family_that_could_break_out_of_the_css_declaration_is_refused() {
        // The name lands inside a quoted CSS value; nothing legitimate carries
        // a quote or a semicolon, so treat it as absent rather than emit it.
        let config = "[font]\nnormal = { family = 'Mono\"; color: red' }\n";
        assert_eq!(font_family_from_toml(config), None);
    }

    #[test]
    fn the_state_dir_layout_is_preferred_over_the_legacy_config_dir() {
        // Omarchy moved `current` from ~/.config/omarchy to ~/.local/state/omarchy;
        // the newer location has to win, or a machine carrying both reads a stale theme.
        let paths = palette_paths(
            Path::new("/home/ian/.local/state"),
            Path::new("/home/ian/.config"),
        );
        assert_eq!(
            paths[0],
            PathBuf::from("/home/ian/.local/state/omarchy/current/theme/colors.toml")
        );
        assert_eq!(
            paths[1],
            PathBuf::from("/home/ian/.config/omarchy/current/theme/colors.toml")
        );
    }

    #[test]
    fn a_theme_switch_is_watched_on_the_directory_omarchy_replaces() {
        // `colors.toml` is deleted with the theme directory. The stable path is
        // its grandparent, which also holds `theme.name`.
        let dirs = theme_switch_dirs(
            Path::new("/home/ian/.local/state"),
            Path::new("/home/ian/.config"),
        );
        assert_eq!(
            dirs[0],
            PathBuf::from("/home/ian/.local/state/omarchy/current")
        );
        assert_eq!(dirs[1], PathBuf::from("/home/ian/.config/omarchy/current"));
    }

    #[test]
    fn parse_hex_accepts_both_spellings_and_case() {
        assert_eq!(to_hex(parse_hex("#ff8800").unwrap()), "#ff8800");
        // A leading '#' is optional, and casing is normalized on the way out.
        assert_eq!(to_hex(parse_hex("FF8800").unwrap()), "#ff8800");
        // Surrounding whitespace (as toml values sometimes carry) is trimmed.
        assert_eq!(to_hex(parse_hex("  #ff8800  ").unwrap()), "#ff8800");
    }

    #[test]
    fn parse_hex_rejects_malformed_input() {
        assert!(parse_hex("#fff").is_none()); // 3-digit shorthand unsupported
        assert!(parse_hex("#ff88000").is_none()); // too long
        assert!(parse_hex("#gg8800").is_none()); // non-hex digit
        assert!(parse_hex("").is_none());
    }

    #[test]
    fn to_hex_zero_pads_each_channel() {
        assert_eq!(to_hex(Rgb { r: 0, g: 5, b: 16 }), "#000510");
    }

    #[test]
    fn luminance_weights_green_over_red_over_blue() {
        assert_eq!(luminance(WHITE), 1.0);
        assert_eq!(luminance(BLACK), 0.0);
        let pure = |r, g, b| luminance(Rgb { r, g, b });
        // Rec. 709: for equal-intensity primaries, green reads brightest and
        // blue darkest — this ordering is what drives the dark/light decision.
        assert!(pure(0, 255, 0) > pure(255, 0, 0));
        assert!(pure(255, 0, 0) > pure(0, 0, 255));
    }

    #[test]
    fn mix_interpolates_between_endpoints() {
        assert_eq!(to_hex(mix(BLACK, WHITE, 0.0)), "#000000");
        assert_eq!(to_hex(mix(BLACK, WHITE, 1.0)), "#ffffff");
        // 0.5 lands on the rounded midpoint (127.5 rounds to 128).
        assert_eq!(to_hex(mix(BLACK, WHITE, 0.5)), "#808080");
    }

    #[test]
    fn elevate_lightens_on_dark_themes_and_darkens_on_light() {
        let gray = Rgb {
            r: 128,
            g: 128,
            b: 128,
        };
        assert!(luminance(elevate(gray, 0.1, true)) > luminance(gray));
        assert!(luminance(elevate(gray, 0.1, false)) < luminance(gray));
    }

    #[test]
    fn on_color_picks_a_legible_ink() {
        // Black text over a light fill, white text over a dark one.
        assert_eq!(to_hex(on_color(WHITE)), to_hex(BLACK));
        assert_eq!(to_hex(on_color(BLACK)), to_hex(WHITE));
    }

    #[test]
    fn on_color_picks_the_ink_with_more_contrast_on_a_mid_tone() {
        // #8f8f8f: black is 6.5:1, white only 3.2:1 (below WCAG AA).
        let grey = parse_hex("#8f8f8f").unwrap();
        assert_eq!(to_hex(on_color(grey)), to_hex(BLACK));
        // Everforest's red, which destructive buttons fill with: 7.7:1 vs 2.7:1.
        let red = parse_hex("#e67e80").unwrap();
        assert_eq!(to_hex(on_color(red)), to_hex(BLACK));
    }
}
