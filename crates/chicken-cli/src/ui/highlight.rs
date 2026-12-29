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
    let (plain, keyword, command, ty, ctor, string, number, comment, op) = if light {
        (
            Style::new().fg(Color::Rgb(51, 51, 51)),
            Style::new().fg(Color::Rgb(167, 29, 93)),
            Style::new().fg(Color::Rgb(121, 93, 163)),
            Style::new().fg(Color::Rgb(0, 134, 179)),
            Style::new().fg(Color::Rgb(0, 92, 197)),
            Style::new().fg(Color::Rgb(24, 54, 145)),
            Style::new().fg(Color::Rgb(0, 134, 179)),
            Style::new()
                .fg(Color::Rgb(150, 152, 150))
                .add_modifier(Modifier::ITALIC),
            Style::new().fg(Color::Rgb(167, 29, 93)),
        )
    } else {
        (
            Style::new().fg(Color::Rgb(192, 197, 206)),
            Style::new().fg(Color::Rgb(180, 142, 173)),
            Style::new().fg(Color::Rgb(208, 135, 112)),
            Style::new().fg(Color::Rgb(235, 203, 139)),
            Style::new().fg(Color::Rgb(143, 161, 179)),
            Style::new().fg(Color::Rgb(163, 190, 140)),
            Style::new().fg(Color::Rgb(208, 135, 112)),
            Style::new()
                .fg(Color::Rgb(101, 115, 126))
                .add_modifier(Modifier::ITALIC),
            Style::new().fg(Color::Rgb(143, 161, 179)),
        )
    };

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
            // Inside a nested `/- ... -/` block comment.
            if block_depth > 0 {
                let start = i;
                while i < line.len() && block_depth > 0 {
                    if line[i..].starts_with("/-") {
                        block_depth += 1;
                        i += 2;
                    } else if line[i..].starts_with("-/") {
                        block_depth -= 1;
                        i += 2;
                    } else {
                        i += line[i..].chars().next().map_or(1, char::len_utf8);
                    }
                }
                push(&mut runs, comment, &line[start..i]);
                continue;
            }
            // Line comment `-- ...`
            if line[i..].starts_with("--") {
                push(&mut runs, comment, &line[i..]);
                break;
            }
            // Block comment open `/-`
            if line[i..].starts_with("/-") {
                let start = i;
                block_depth = 1;
                i += 2;
                while i < line.len() && block_depth > 0 {
                    if line[i..].starts_with("/-") {
                        block_depth += 1;
                        i += 2;
                    } else if line[i..].starts_with("-/") {
                        block_depth -= 1;
                        i += 2;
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
                    if bytes[i] == b'\\' && i + 1 < line.len() {
                        i += 2;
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
                while i < line.len() {
                    let ch = line[i..].chars().next().unwrap();
                    if ch.is_alphanumeric() || ch == '_' {
                        i += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                let style = if i > start + 1 { command } else { op };
                push(&mut runs, style, &line[start..i]);
                continue;
            }
            // Dot-constructor / projection like `.light`, `.dark`
            if bytes[i] == b'.'
                && line[i + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphabetic() || c == '_')
            {
                let start = i;
                i += 1;
                while i < line.len() {
                    let ch = line[i..].chars().next().unwrap();
                    if is_lean_ident_cont(ch) {
                        i += ch.len_utf8();
                    } else {
                        break;
                    }
                }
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
                i += ch.len_utf8();
                while i < line.len() {
                    let next = line[i..].chars().next().unwrap();
                    if is_lean_ident_cont(next) {
                        i += next.len_utf8();
                    } else {
                        break;
                    }
                }
                let word = &line[start..i];
                let style = if is_lean_keyword(word) {
                    keyword
                } else if is_lean_builtin_type(word)
                    || word.chars().next().is_some_and(char::is_uppercase)
                {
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

fn is_lean_ident_cont(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '\'' | '!' | '?')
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
