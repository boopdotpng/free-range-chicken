//! Syntax highlighting for fenced code in assistant prose. Syntect's definitions take a moment
//! to load, so `preload` starts that on a background thread at startup; until it finishes,
//! code renders in the plain code color rather than blocking a frame. Results are cached per
//! block, so streaming more prose doesn't re-highlight earlier code.
use ratatui::style::{Color, Modifier, Style};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Mutex, OnceLock};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;

struct Assets {
    syntaxes: SyntaxSet,
    dark: Theme,
    light: Theme,
}

/// Lines of styled runs.
pub type Highlighted = Vec<Vec<(Style, String)>>;

static ASSETS: OnceLock<Assets> = OnceLock::new();
/// Highlighted code by hash of (is_light, language, code).
static CACHE: OnceLock<Mutex<HashMap<u64, Highlighted>>> = OnceLock::new();

pub fn preload() {
    std::thread::spawn(|| {
        ASSETS.get_or_init(|| {
            let mut themes = ThemeSet::load_defaults();
            let dark = themes
                .themes
                .remove("base16-ocean.dark")
                .unwrap_or_default();
            let light = themes
                .themes
                .remove("InspiredGitHub")
                .or_else(|| themes.themes.remove("base16-ocean.light"))
                .unwrap_or_else(|| dark.clone());
            Assets {
                syntaxes: SyntaxSet::load_defaults_newlines(),
                dark,
                light,
            }
        });
    });
}

/// Styled lines for `code`, or None while definitions load or for an unknown language.
pub fn highlight(lang: &str, code: &str) -> Option<Highlighted> {
    let assets = ASSETS.get()?;
    let light = super::theme::is_light();
    let mut h = DefaultHasher::new();
    (light, lang, code).hash(&mut h);
    let key = h.finish();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().ok()?.get(&key) {
        return Some(hit.clone());
    }
    let token = lang.split([',', ' ', '{']).next().unwrap_or("").trim();
    let syntax = assets
        .syntaxes
        .find_syntax_by_token(token)
        .or_else(|| assets.syntaxes.find_syntax_by_extension(alias(token)))?;
    let theme = if light { &assets.light } else { &assets.dark };
    let mut lines = HighlightLines::new(syntax, theme);
    let mut out = Vec::new();
    for line in LinesWithEndings::from(code) {
        let ranges = lines.highlight_line(line, &assets.syntaxes).ok()?;
        out.push(
            ranges
                .into_iter()
                .map(|(s, text)| {
                    let mut style = Style::new().fg(Color::Rgb(
                        s.foreground.r,
                        s.foreground.g,
                        s.foreground.b,
                    ));
                    if s.font_style.contains(FontStyle::BOLD) {
                        style = style.add_modifier(Modifier::BOLD);
                    }
                    if s.font_style.contains(FontStyle::ITALIC) {
                        style = style.add_modifier(Modifier::ITALIC);
                    }
                    (style, text.trim_end_matches(['\n', '\r']).to_owned())
                })
                .collect(),
        );
    }
    cache.lock().ok()?.insert(key, out.clone());
    Some(out)
}

/// Fence names syntect's defaults don't know by token.
fn alias(token: &str) -> &str {
    match token {
        "ts" | "typescript" | "tsx" => "js",
        "shell" | "zsh" | "console" => "sh",
        "jsonc" => "json",
        "toml" => "ini",
        other => other,
    }
}
