use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
    sync::{LazyLock, Mutex, PoisonError},
};

use anyhow::Result;
use palette::{
    FromColor, Lab, Lch, Mix, Srgb, Xyz,
    chromatic_adaptation::AdaptIntoUnclamped,
    white_point::{D50, D65},
};
use ratatui::style::Color;
use serde::Deserialize;
use syntect::highlighting::{ScopeSelectors, StyleModifier, Theme, ThemeItem};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Appearance {
    #[default]
    Dark,
    Light,
}

impl Appearance {
    pub fn toggle(self) -> Self {
        if self == Self::Dark {
            Self::Light
        } else {
            Self::Dark
        }
    }
    pub fn name(self) -> &'static str {
        if self == Self::Dark { "dark" } else { "light" }
    }
}

#[derive(Clone)]
pub struct Colors {
    pub bg: Color,
    pub fg: Color,
    pub dim: Color,
    pub chrome: Color,
    pub separator: Color,
    pub empty: Color,
    pub context: Color,
    pub added: Color,
    pub deleted: Color,
    pub accent: Color,
    /// The status color of a modified file in the Files tree and file headers.
    pub modified: Color,
    /// The status color of a renamed or copied file in the Files tree and file headers.
    pub renamed: Color,
    pub add_bg: Color,
    pub del_bg: Color,
    pub add_word: Color,
    pub del_word: Color,
}

// Values are read as JSON: themes also hold lists and nulls where a color would be.
#[derive(Clone, Debug, Deserialize)]
struct ThemeData {
    colors: HashMap<String, serde_json::Value>,
    #[serde(rename = "tokenColors", default, deserialize_with = "tokens")]
    tokens: Vec<Token>,
    /// `dark`, `light`, `hc`, `hcDark` or `hcLight`; read as JSON so that another value is not
    /// an error.
    #[serde(rename = "type", default)]
    kind: serde_json::Value,
}

/// The `tokenColors` entries that are objects with an object of `settings`. VS Code also
/// allows a path to a separate file there, which reads as no entries.
fn tokens<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Token>, D::Error> {
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Array(entries) => entries
            .into_iter()
            .filter_map(|entry| serde_json::from_value(entry).ok())
            .collect(),
        _ => Vec::new(),
    })
}

#[derive(Clone, Debug, Deserialize)]
struct Token {
    // Themes often start with an entry that has settings and no scope.
    #[serde(default)]
    scope: serde_json::Value,
    #[serde(default)]
    settings: HashMap<String, serde_json::Value>,
}

/// A VS Code or Shiki theme file's colors, for [`crate::engine::Engine::set_theme`]. Colors
/// it lacks fall back to similar ones, then to the built-in theme's; `docs/embedding.md` lists
/// them.
#[derive(Clone, Debug)]
pub struct CustomTheme {
    data: ThemeData,
}

impl CustomTheme {
    /// Reads a theme file's JSON. Fails when it is not JSON or has no `colors` object; the
    /// error's message says which, for the person who chose the file.
    pub fn from_json(json: &str) -> Result<Self> {
        let data = serde_json::from_str(json).map_err(|error| {
            if error.is_data() {
                anyhow::anyhow!("not a VS Code or Shiki theme: {error}")
            } else {
                anyhow::anyhow!("not JSON (comments and trailing commas are not allowed): {error}")
            }
        })?;
        Ok(Self { data })
    }

    /// Whether the theme is dark or light, from its `type`: `dark`, `hc` or `hcDark` is dark,
    /// `light` or `hcLight` is light. `None` when it has no `type` or another one.
    /// [`crate::engine::Engine::set_theme`] does not use it; a host sets
    /// `Options::appearance` from it.
    pub fn appearance(&self) -> Option<Appearance> {
        match self.data.kind.as_str()? {
            "dark" | "hc" | "hcDark" => Some(Appearance::Dark),
            "light" | "hcLight" => Some(Appearance::Light),
            _ => None,
        }
    }
}

/// The highlighter keeps every scope atom it reads (a dot-separated part of a scope name) for
/// as long as the process runs, in one table of 65,533 that the grammars share, and panics
/// when a grammar loaded later can't add to it. Theme files, all of them together over the
/// life of the process, may add at most `THEME_ATOM_BUDGET` atoms; a token entry that would
/// go past it is left out and the theme still loads. 8,192 is 10 times the 760 atoms that
/// the 65 Shiki themes use together, and leaves over 57,000 for the bundled grammars, which
/// use about 2,900.
const THEME_ATOM_BUDGET: usize = 8192;

/// The atoms theme files have added, for `THEME_ATOM_BUDGET`.
static THEME_ATOMS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// The atoms `ScopeSelectors::from_str` adds to the highlighter's table for `selectors`, split
/// as it splits them: selectors at `,` and `|`, exclusions at ` -`, scopes at whitespace,
/// and atoms at `.` after trailing dots are trimmed.
fn atoms(selectors: &str) -> impl Iterator<Item = &str> {
    selectors
        .split([',', '|'])
        .flat_map(|selector| selector.split(" -"))
        .flat_map(str::split_whitespace)
        .flat_map(|scope| scope.trim_end_matches('.').split('.'))
}

/// `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa`, and its alpha (255 when it has none).
fn rgba(value: &str) -> Result<(Color, u8)> {
    let hex = value.trim_start_matches('#');
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        anyhow::bail!("{value} is not a color");
    }
    let hex: String = match hex.len() {
        3 | 4 => hex.chars().flat_map(|c| [c, c]).collect(),
        6 | 8 => hex.to_owned(),
        _ => anyhow::bail!("{value} is not a color"),
    };
    let n = u32::from_str_radix(&hex[..6], 16)?;
    let alpha = match hex.get(6..) {
        Some(alpha) if !alpha.is_empty() => u8::from_str_radix(alpha, 16)?,
        _ => 255,
    };
    Ok((Color::Rgb((n >> 16) as u8, (n >> 8) as u8, n as u8), alpha))
}

fn syntect_color(color: Color) -> syntect::highlighting::Color {
    let Color::Rgb(r, g, b) = color else {
        unreachable!("theme colors are RGB")
    };
    syntect::highlighting::Color { r, g, b, a: 255 }
}

pub fn load(appearance: Appearance) -> Result<(Colors, Theme)> {
    load_with(appearance, None)
}

/// [`load`], or `custom` in place of the built-in theme.
pub(crate) fn load_with(
    appearance: Appearance,
    custom: Option<&CustomTheme>,
) -> Result<(Colors, Theme)> {
    let input = match appearance {
        Appearance::Dark => include_str!("../assets/pierre/pierre-dark.json"),
        Appearance::Light => include_str!("../assets/pierre/pierre-light.json"),
    };
    let pierre = serde_json::from_str(input)?;
    build(
        custom.map_or(&pierre, |custom| &custom.data),
        &pierre,
        appearance,
    )
}

/// `data`'s colors; the diff's own colors that it lacks are `pierre`'s.
fn build(data: &ThemeData, pierre: &ThemeData, appearance: Appearance) -> Result<(Colors, Theme)> {
    // The first of `keys` that `theme` has as a color, with its alpha.
    let first = |theme: &ThemeData, keys: &[&str]| {
        keys.iter()
            .filter_map(|key| theme.colors.get(*key)?.as_str())
            .find_map(|value| rgba(value).ok())
    };
    let own = |keys: &[&str]| first(data, keys);
    let get = |keys: &[&str]| -> Result<(Color, u8)> {
        own(keys)
            .or_else(|| first(pierre, keys))
            .ok_or_else(|| anyhow::anyhow!("the theme has no {} color", keys.join(" or ")))
    };
    let bg = get(&["editor.background"])?.0;
    // A color drawn as it is, as VS Code draws it: its alpha blended over the background.
    // The added and deleted colors are not: they only give the tints their hue.
    let over = |(color, alpha): (Color, u8)| alpha_mix(bg, color, f32::from(alpha) / 255.0);
    let fg = over(get(&["editor.foreground", "foreground"])?);
    // The first of `keys` that reads as an added or deleted color: a theme's Git colors are
    // sometimes its text color or a gray, which would tint changed lines like unchanged ones.
    let hue = |keys: &[&str], added: bool| -> Result<Color> {
        [data, pierre]
            .into_iter()
            .find_map(|theme| {
                keys.iter()
                    .filter_map(|key| theme.colors.get(*key)?.as_str())
                    .filter_map(|value| Some(rgba(value).ok()?.0))
                    .find(|color| fits(*color, added))
            })
            .ok_or_else(|| anyhow::anyhow!("the theme has no {} color", keys.join(" or ")))
    };
    let added = hue(
        &[
            "gitDecoration.addedResourceForeground",
            "editorGutter.addedBackground",
            "terminal.ansiGreen",
        ],
        true,
    )?;
    let deleted = hue(
        &[
            "gitDecoration.deletedResourceForeground",
            "editorGutter.deletedBackground",
            "terminal.ansiRed",
        ],
        false,
    )?;
    let accent = over(get(&[
        "gitDecoration.modifiedResourceForeground",
        "editorGutter.modifiedBackground",
        "terminal.ansiBlue",
    ])?);
    let dark = appearance == Appearance::Dark;
    let custom = !std::ptr::eq(data, pierre);
    let least = custom.then_some(dark);
    let add_bg = tint(bg, added, if dark { 0.20 } else { 0.12 }, least);
    let del_bg = tint(bg, deleted, if dark { 0.20 } else { 0.12 }, least);
    let colors = Colors {
        bg,
        fg,
        added,
        deleted,
        dim: own(&["editorLineNumber.foreground"])
            .map(over)
            .unwrap_or_else(|| lab_mix(bg, fg, 0.45)),
        // Text on it is the editor's text color, so a sidebar much darker or lighter than the
        // editor (as in Slack Ochin) is not used.
        chrome: own(&["sideBar.background"])
            .map(over)
            .filter(|side| (lab(*side).l - lab(bg).l).abs() <= 25.0)
            .unwrap_or(bg),
        accent,
        // The terminal blue matches the modified accent in dark and is darker in light, where
        // the accent is too faint for a single status letter on the sidebar background.
        modified: own(&["terminal.ansiBlue"]).map(over).unwrap_or(accent),
        renamed: own(&["terminal.ansiMagenta"]).map(over).unwrap_or(accent),
        separator: lab_mix(bg, fg, if dark { 0.15 } else { 0.04 }),
        empty: lab_mix(bg, fg, if dark { 0.18 } else { 0.10 }),
        context: lab_mix(bg, fg, if dark { 0.075 } else { 0.015 }),
        add_bg,
        del_bg,
        add_word: alpha_mix(add_bg, added, if dark { 0.20 } else { 0.15 }),
        del_word: alpha_mix(del_bg, deleted, if dark { 0.20 } else { 0.15 }),
    };
    let mut syntax = Theme::default();
    syntax.settings.foreground = Some(syntect_color(fg));
    syntax.settings.background = Some(syntect_color(bg));
    let mut budget = custom.then(|| THEME_ATOMS.lock().unwrap_or_else(PoisonError::into_inner));
    for token in &data.tokens {
        let scopes = match &token.scope {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Array(items) => items
                .iter()
                .filter_map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(","),
            _ => continue,
        };
        // An entry whose color or scope the diff can't read is left out, not the theme.
        let Some(Ok(fg)) = token
            .settings
            .get("foreground")
            .and_then(|fg| fg.as_str())
            .map(rgba)
        else {
            continue;
        };
        if let Some(known) = &mut budget {
            let atoms: HashSet<&str> = atoms(&scopes).collect();
            let new = atoms.iter().filter(|atom| !known.contains(**atom)).count();
            if known.len() + new > THEME_ATOM_BUDGET {
                continue;
            }
            known.extend(atoms.into_iter().map(str::to_owned));
        }
        let Ok(scope) = ScopeSelectors::from_str(&scopes) else {
            continue;
        };
        syntax.scopes.push(ThemeItem {
            scope,
            style: StyleModifier {
                foreground: Some(syntect_color(over(fg))),
                ..StyleModifier::default()
            },
        });
    }
    Ok((colors, syntax))
}

/// The theme's colors for drawing on the terminal's own background and foreground.
///
/// The base surfaces (diff, plain context, sidebar, label row, footer) and plain text become
/// `Color::Reset`. The tints keep explicit colors from the `appearance` palette, which should
/// match the terminal: a dark palette on a dark terminal, a light one on a light terminal.
/// The terminal's background is not known and is often lighter or bluer than the theme's,
/// so hunk headers are mixed more strongly, and the
/// dark tints start from a slightly lighter base than #0a0a0a.
pub(crate) fn on_terminal(appearance: Appearance, custom: Option<&CustomTheme>) -> Result<Colors> {
    let colors = load_with(appearance, custom)?.0;
    let dark = appearance == Appearance::Dark;
    let fg = colors.fg;
    // Dark terminals are rarely as dark as the theme's #0a0a0a, so the dark tints start from
    // a slightly lighter base and sit on #1e1e1e or #1e2230 as they do on black.
    let base = if dark {
        lab_mix(colors.bg, fg, 0.06)
    } else {
        colors.bg
    };
    let least = custom.is_some().then_some(dark);
    let add_bg = tint(base, colors.added, if dark { 0.22 } else { 0.12 }, least);
    let del_bg = tint(base, colors.deleted, if dark { 0.22 } else { 0.12 }, least);
    Ok(Colors {
        bg: Color::Reset,
        fg: Color::Reset,
        chrome: Color::Reset,
        context: Color::Reset,
        separator: lab_mix(base, fg, if dark { 0.16 } else { 0.09 }),
        empty: lab_mix(base, fg, if dark { 0.12 } else { 0.10 }),
        add_bg,
        del_bg,
        add_word: alpha_mix(add_bg, colors.added, if dark { 0.20 } else { 0.15 }),
        del_word: alpha_mix(del_bg, colors.deleted, if dark { 0.20 } else { 0.15 }),
        ..colors
    })
}

fn components(color: Color) -> (u8, u8, u8) {
    let Color::Rgb(r, g, b) = color else {
        unreachable!("theme colors are RGB")
    };
    (r, g, b)
}

fn lab(color: Color) -> Lab<D50, f32> {
    let (r, g, b) = components(color);
    let xyz: Xyz<D65, f32> = Xyz::from_color(Srgb::new(r, g, b).into_format::<f32>());
    let xyz: Xyz<D50, f32> = xyz.adapt_into_unclamped();
    Lab::from_color(xyz)
}

/// Whether `color` reads as an added color (green, cyan or blue: LCh hue 95° to 305°) or a
/// deleted one (orange, red, pink or magenta: 320° to 77°). Grays and the hues between the
/// ranges (golden yellows, the text color of some themes, and violets) count as neither;
/// pale yellows and blue violets fall inside the added range.
fn fits(color: Color, added: bool) -> bool {
    let lch = Lch::from_color(lab(color));
    let hue = lch.hue.into_positive_degrees();
    lch.chroma >= 15.0
        && if added {
            (95.0..=305.0).contains(&hue)
        } else {
            !(77.0..320.0).contains(&hue)
        }
}

/// `bg` mixed `amount` of the way to `color`. For a theme file (`least` is whether it is dark)
/// it is mixed further, up to 40%, when `color` is close to `bg`, so that its changed lines
/// stand out about as much as the built-in theme's.
fn tint(bg: Color, color: Color, amount: f32, least: Option<bool>) -> Color {
    let amount = least.map_or(amount, |dark| {
        let (a, b) = (lab(bg), lab(color));
        let distance = ((a.l - b.l).powi(2) + (a.a - b.a).powi(2) + (a.b - b.b).powi(2)).sqrt();
        let least = if dark { 14.0 } else { 7.5 };
        amount.max((least / distance).min(0.4))
    });
    lab_mix(bg, color, amount)
}

fn lab_mix(a: Color, b: Color, amount: f32) -> Color {
    let a = lab(a);
    let b = lab(b);
    let mixed: Xyz<D50, f32> = Xyz::from_color(a.mix(b, amount));
    let adapted: Xyz<D65, f32> = mixed.adapt_into_unclamped();
    let color: Srgb<u8> = Srgb::from_color(adapted).into_format();
    Color::Rgb(color.red, color.green, color.blue)
}

fn alpha_mix(a: Color, b: Color, amount: f32) -> Color {
    let a = components(a);
    let b = components(b);
    let blend = |a: u8, b: u8| (a as f32 * (1.0 - amount) + b as f32 * amount).round() as u8;
    Color::Rgb(blend(a.0, b.0), blend(a.1, b.1), blend(a.2, b.2))
}
