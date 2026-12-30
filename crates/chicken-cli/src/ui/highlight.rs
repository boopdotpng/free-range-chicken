//! Syntax highlighting for fenced code in assistant prose. Syntect's definitions take a moment
//! to load, so `preload` starts that on a background thread at startup; until it finishes,
//! code renders in the plain code color rather than blocking a frame. Results are cached per
//! block, so streaming more prose doesn't re-highlight earlier code.
use ratatui::style::{Color, Modifier, Style};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::OnceLock;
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

// A streaming fence grows a line at a time. Keep its parser and replace the
// previous prefix instead of retaining a quadratic number of styled spans.
struct Block {
    light: bool,
    token: String,
    code: String,
    styled: Highlighted,
    // Lean uses its own highlighter instead of Syntect.
    parser: Option<HighlightLines<'static>>,
}

// Only the UI thread renders. Bound both the number of parsers and the total
// source bytes they cover, including blocks from earlier conversations.
const MAX_BLOCKS: usize = 32;
const MAX_SOURCE: usize = 256 * 1024;
thread_local! {
    static CACHE: RefCell<VecDeque<Block>> = const { RefCell::new(VecDeque::new()) };
}

pub fn preload() {
    std::thread::spawn(|| {
        let _ = load_assets();
    });
}

#[cfg(test)]
pub(crate) fn preload_sync() {
    load_assets();
}

fn load_assets() -> &'static Assets {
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
            syntaxes: two_face::syntax::extra_newlines(),
            dark,
            light,
        }
    })
}

/// Styled lines for `code`, or None while definitions load or for an unknown language.
pub fn highlight(lang: &str, code: &str) -> Option<Highlighted> {
    let light = super::theme::is_light();
    let token = lang.split([',', ' ', '{']).next().unwrap_or("").trim();
    let cached = CACHE.with_borrow_mut(|cache| {
        // Never resume after a partial line: new bytes can change its tokenization.
        let idx = cache.iter().rposition(|b| {
            b.light == light
                && b.token == token
                && (b.code == code || (b.code.ends_with('\n') && code.starts_with(&b.code)))
        })?;
        cache.remove(idx)
    });
    let mut block = if let Some(block) = cached {
        block
    } else {
        let parser = if matches!(token.to_ascii_lowercase().as_str(), "lean" | "lean4") {
            None
        } else {
            let assets = ASSETS.get()?;
            let syntax = assets
                .syntaxes
                .find_syntax_by_token(token)
                .or_else(|| assets.syntaxes.find_syntax_by_extension(alias(token)))?;
            let theme = if light { &assets.light } else { &assets.dark };
            Some(HighlightLines::new(syntax, theme))
        };
        Block {
            light,
            token: token.to_owned(),
            code: String::new(),
            styled: Vec::new(),
            parser,
        }
    };
    let suffix = &code[block.code.len()..];
    if !suffix.is_empty() {
        match &mut block.parser {
            Some(parser) => {
                append_lines(&mut block.styled, parser, suffix, &ASSETS.get()?.syntaxes)?
            }
            None => block.styled = highlight_lean(code, light),
        }
        block.code.push_str(suffix);
    }
    if code.len() + token.len() > MAX_SOURCE {
        return Some(block.styled);
    }
    let styled = block.styled.clone();
    CACHE.with_borrow_mut(|cache| {
        let mut bytes = code.len()
            + token.len()
            + cache
                .iter()
                .map(|b| b.code.len() + b.token.len())
                .sum::<usize>();
        while cache.len() >= MAX_BLOCKS || bytes > MAX_SOURCE {
            let evicted = cache.pop_front().unwrap();
            bytes -= evicted.code.len() + evicted.token.len();
        }
        cache.push_back(block);
    });
    Some(styled)
}

fn append_lines(
    out: &mut Highlighted,
    parser: &mut HighlightLines<'_>,
    code: &str,
    syntaxes: &SyntaxSet,
) -> Option<()> {
    for line in LinesWithEndings::from(code) {
        let ranges = parser.highlight_line(line, syntaxes).ok()?;
        out.push(
            ranges
                .into_iter()
                .map(|(s, text)| {
                    let mut style =
                        Style::new().fg(Color::Rgb(s.foreground.r, s.foreground.g, s.foreground.b));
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
    Some(())
}

/// Fence names whose common markdown tag differs from syntect/two-face's token.
fn alias(token: &str) -> &str {
    match token.to_ascii_lowercase().as_str() {
        "shell" | "zsh" | "console" => "sh",
        "jsonc" => "json",
        "dockerfile" => "Dockerfile",
        _ => token,
    }
}

/// Built-in Lean 4 syntax highlighter (syntect's default syntax set doesn't ship Lean).
fn highlight_lean(code: &str, light: bool) -> Highlighted {
    let style = |dark, bright| Style::new().fg(if light { bright } else { dark });
    let plain = style(Color::Rgb(192, 197, 206), Color::Rgb(51, 51, 51));
    let keyword = style(Color::Rgb(180, 142, 173), Color::Rgb(167, 29, 93));
    let command = style(Color::Rgb(208, 135, 112), Color::Rgb(121, 93, 163));
    let ty = style(Color::Rgb(235, 203, 139), Color::Rgb(0, 134, 179));
    let ctor = style(Color::Rgb(143, 161, 179), Color::Rgb(0, 92, 197));
    let string = style(Color::Rgb(163, 190, 140), Color::Rgb(24, 54, 145));
    let number = style(Color::Rgb(208, 135, 112), Color::Rgb(0, 134, 179));
    let comment = style(Color::Rgb(101, 115, 126), Color::Rgb(150, 152, 150))
        .add_modifier(Modifier::ITALIC);
    let op = style(Color::Rgb(143, 161, 179), Color::Rgb(167, 29, 93));

    let push = |runs: &mut Vec<(Style, String)>, style: Style, text: &str| {
        if text.is_empty() {
            return;
        }
        if let Some((last_style, last_text)) = runs.last_mut()
            && *last_style == style
        {
            last_text.push_str(text);
        } else {
            runs.push((style, text.to_owned()));
        }
    };

    let mut out = Vec::new();
    let mut block_depth = 0usize;

    for raw_line in code.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        let mut runs = Vec::new();
        let bytes = line.as_bytes();
        let mut i = 0;

        while i < line.len() {
            // Line comment `-- ...`
            if block_depth == 0 && line[i..].starts_with("--") {
                push(&mut runs, comment, &line[i..]);
                break;
            }
            // Nested `/- ... -/` comments can span multiple lines.
            if block_depth > 0 || line[i..].starts_with("/-") {
                let start = i;
                while i < line.len() {
                    if line[i..].starts_with("/-") {
                        block_depth += 1;
                        i += 2;
                    } else if line[i..].starts_with("-/") {
                        block_depth -= 1;
                        i += 2;
                        if block_depth == 0 {
                            break;
                        }
                    } else {
                        i += line[i..].chars().next().map_or(1, char::len_utf8);
                    }
                }
                push(&mut runs, comment, &line[start..i]);
                continue;
            }
            // String literal `"..."`
            if bytes[i] == b'"' {
                let start = i;
                i += 1;
                while i < line.len() {
                    if bytes[i] == b'\\' {
                        i += 1;
                        if i < line.len() {
                            i += line[i..].chars().next().map_or(1, char::len_utf8);
                        }
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += line[i..].chars().next().map_or(1, char::len_utf8);
                    }
                }
                push(&mut runs, string, &line[start..i]);
                continue;
            }
            // `#eval`, `#check`, `#print`, ...
            if bytes[i] == b'#' {
                let start = i;
                i += 1;
                i += line[i..]
                    .find(|c: char| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(line.len() - i);
                let style = if i > start + 1 { command } else { op };
                push(&mut runs, style, &line[start..i]);
                continue;
            }
            // Dot-constructor / projection like `.light`, `.dark`
            if bytes[i] == b'.' && line[i + 1..].starts_with(is_lean_ident_start) {
                let start = i;
                i = lean_ident_end(line, i + 1);
                push(&mut runs, ctor, &line[start..i]);
                continue;
            }
            // Number literal
            if bytes[i].is_ascii_digit() {
                let start = i;
                while i < line.len()
                    && (bytes[i].is_ascii_alphanumeric()
                        || bytes[i] == b'_'
                        || (bytes[i] == b'.'
                            && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)))
                {
                    i += 1;
                }
                push(&mut runs, number, &line[start..i]);
                continue;
            }
            let ch = line[i..].chars().next().unwrap();
            // Identifier or keyword (including Unicode Greek/math idents like `α`, `β`)
            if is_lean_ident_start(ch) {
                let start = i;
                i = lean_ident_end(line, i + ch.len_utf8());
                let word = &line[start..i];
                let style = if is_lean_keyword(word) {
                    keyword
                } else if is_lean_builtin_type(word) || ch.is_uppercase() {
                    ty
                } else {
                    plain
                };
                push(&mut runs, style, word);
                continue;
            }
            // Operators
            if matches!(
                ch,
                ':' | '=' | '|' | '<' | '>' | '+' | '-' | '*' | '/' | '!' | '?' | '&' | '@'
                    | '→' | '←' | '↔' | '∀' | '∃' | 'λ' | '≠' | '≤' | '≥' | '∧' | '∨' | '¬'
                    | '×' | '∘' | '⟨' | '⟩'
            ) {
                let start = i;
                i += ch.len_utf8();
                push(&mut runs, op, &line[start..i]);
                continue;
            }
            let start = i;
            i += ch.len_utf8();
            push(&mut runs, plain, &line[start..i]);
        }
        out.push(runs);
    }
    if code.ends_with('\n') && out.last().is_some_and(Vec::is_empty) {
        out.pop();
    }
    out
}

fn is_lean_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn lean_ident_end(line: &str, start: usize) -> usize {
    let tail = &line[start..];
    let ends = |c: char| !c.is_alphanumeric() && !matches!(c, '_' | '\'' | '!' | '?');
    start + tail.find(ends).unwrap_or(tail.len())
}

fn is_lean_builtin_type(w: &str) -> bool {
    matches!(w, "Type" | "Prop" | "Sort")
}

fn is_lean_keyword(w: &str) -> bool {
    matches!(
        w,
        "inductive"
            | "coinductive"
            | "structure"
            | "class"
            | "instance"
            | "def"
            | "theorem"
            | "lemma"
            | "example"
            | "abbrev"
            | "opaque"
            | "axiom"
            | "constant"
            | "where"
            | "match"
            | "with"
            | "deriving"
            | "fun"
            | "let"
            | "in"
            | "if"
            | "then"
            | "else"
            | "do"
            | "return"
            | "for"
            | "while"
            | "unless"
            | "by"
            | "have"
            | "show"
            | "from"
            | "calc"
            | "import"
            | "open"
            | "namespace"
            | "end"
            | "section"
            | "variable"
            | "variables"
            | "universe"
            | "universes"
            | "set_option"
            | "attribute"
            | "mutual"
            | "partial"
            | "noncomputable"
            | "private"
            | "protected"
            | "scoped"
            | "local"
            | "macro"
            | "syntax"
            | "elab"
            | "notation"
            | "infix"
            | "infixl"
            | "infixr"
            | "prefix"
            | "postfix"
            | "extends"
            | "renaming"
            | "hiding"
            | "export"
            | "true"
            | "false"
            | "sorry"
            | "admit"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growing_fence_matches_full_parse_and_replaces_prefixes() {
        load_assets();
        CACHE.with_borrow_mut(VecDeque::clear);
        let mut code = String::new();
        for line in ["/* comment\n", "still a comment */\n", "let x = 42;\n"] {
            code.push_str(line);
            highlight("rust", &code).unwrap();
        }
        assert_eq!(CACHE.with_borrow(VecDeque::len), 1);
        let incremental = highlight("rust", &code).unwrap();
        CACHE.with_borrow_mut(VecDeque::clear);
        assert_eq!(incremental, highlight("rust", &code).unwrap());
        highlight("rust", "le").unwrap();
        let completed = highlight("rust", "let x = 2;").unwrap();
        CACHE.with_borrow_mut(VecDeque::clear);
        assert_eq!(completed, highlight("rust", "let x = 2;").unwrap());
    }

    #[test]
    fn cache_evicts_old_blocks_and_bounds_source_bytes() {
        CACHE.with_borrow_mut(VecDeque::clear);
        for n in 0..MAX_BLOCKS + 1 {
            highlight("lean", &format!("-- {n}\n")).unwrap();
        }
        assert_eq!(CACHE.with_borrow(VecDeque::len), MAX_BLOCKS);
        for ch in ["a", "b"] {
            highlight("lean", &format!("-- {}", ch.repeat(MAX_SOURCE / 2))).unwrap();
        }
        assert_eq!(CACHE.with_borrow(VecDeque::len), 1);
    }

    #[test]
    fn highlights_lean4_keywords_types_and_commands() {
        let snippet = "inductive Theme where\n  | light\n  deriving Repr\n#eval toggle .light -- test\n";
        let lines = highlight("lean", snippet).expect("lean should highlight without syntect");
        assert_eq!(lines.len(), 4);
        // Keyword `inductive`, type `Theme`, keyword `where` should have distinct styles from plain space.
        let kw_style = lines[0].iter().find(|(_, t)| t == "inductive").unwrap().0;
        let ty_style = lines[0].iter().find(|(_, t)| t == "Theme").unwrap().0;
        assert_ne!(kw_style, ty_style);
        // `#eval` command, `.light` ctor, and `-- test` comment all highlighted.
        let cmd_style = lines[3].iter().find(|(_, t)| t == "#eval").unwrap().0;
        let ctor_style = lines[3].iter().find(|(_, t)| t == ".light").unwrap().0;
        let comment_style = lines[3].iter().find(|(_, t)| t.starts_with("--")).unwrap().0;
        assert_ne!(cmd_style, ctor_style);
        assert!(comment_style.add_modifier.contains(Modifier::ITALIC));
        // Multi-byte UTF-8 character immediately after backslash in string literal must not panic.
        let utf8 = "def s := \"\\λ\\→\\é\" -- ok\n";
        let lines = highlight("lean", utf8).expect("lean utf8 escape");
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn two_face_highlights_modern_languages() {
        let _ = load_assets();
        for (lang, sample) in [
            ("rust", "fn main() { let x = 1; }\n"),
            ("ts", "type Theme = 'light' | 'dark';\nconst x: Theme = 'light';\n"),
            ("tsx", "export const App = () => <div className=\"a\" />;\n"),
            ("swift", "struct Theme { let light: Bool }\n"),
            ("kotlin", "data class Theme(val light: Boolean)\n"),
            ("zig", "const std = @import(\"std\");\n"),
            ("nix", "{ pkgs }: pkgs.hello\n"),
            ("toml", "[package]\nname = \"chicken\"\n"),
            ("dockerfile", "FROM rust:1.85\nRUN cargo build\n"),
            ("python", "def toggle(x: bool) -> bool:\n    return not x\n"),
        ] {
            let lines = highlight(lang, sample)
                .unwrap_or_else(|| panic!("expected syntax highlighting for {lang}"));
            let distinct_styles: std::collections::HashSet<_> = lines
                .iter()
                .flat_map(|l| l.iter().map(|(s, _)| *s))
                .collect();
            assert!(
                distinct_styles.len() >= 2,
                "expected multiple token styles for {lang}, got {lines:?}"
            );
        }
    }
}
