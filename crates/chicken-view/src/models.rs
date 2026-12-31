//! Models as a frontend shows them: short names for the composer rule, the `/model` picker's
//! list and selection, `/model <query>` matching, and each model's own effort levels.
use crate::controls::{Shown, shown};
use crate::format::tokens;
use chicken_core::models::ModelInfo;
use chicken_core::types::{DEFAULT_MODEL, ReasoningEffort};

pub fn is_default(slug: &str) -> bool {
    slug == DEFAULT_MODEL
}

/// `claude-opus-5-6` → `("opus", "5.6")`, without the release date some slugs end in.
fn claude_parts(slug: &str) -> Option<(&str, String)> {
    let (family, version) = slug.strip_prefix("claude-")?.split_once('-')?;
    let parts: Vec<&str> = version.split('-').filter(|p| p.len() < 8).collect();
    Some((family, parts.join(".")))
}

/// `gpt-6.2-sol` → `sol 6.2`; `claude-opus-5-6` → `opus 5.6`; `gemini-4-neon` → `neon 4`; the default model is just `astra`.
/// Anything else stays as its slug.
pub fn short_name(slug: &str) -> String {
    if let Some((version, family)) = slug.strip_prefix("gpt-").and_then(|s| s.split_once('-')) {
        return if is_default(slug) {
            family.to_owned()
        } else {
            format!("{family} {version}")
        };
    }
    if let Some((family, version)) = claude_parts(slug) {
        return format!("{family} {version}");
    }
    if let Some(rest) = slug.strip_prefix("gemini-") {
        return match rest.split_once('-') {
            Some((version, family)) if version.chars().next().is_some_and(|c| c.is_ascii_digit()) => {
                format!("{family} {version}")
            }
            _ => rest.replace('-', " "),
        };
    }
    slug.to_owned()
}

/// `gpt-6.2-sol` → `GPT-6.2-Sol`, `gemini-4-neon` → `Gemini 4 Neon`, for events carrying a slug.
pub fn display_from_slug(slug: &str) -> String {
    if claude_parts(slug).is_some() {
        return format!("Claude {}", footer_name(slug));
    }
    if slug.starts_with("gemini-") {
        return slug
            .split('-')
            .map(|part| {
                let mut c = part.chars();
                c.next()
                    .map(|f| f.to_uppercase().chain(c).collect::<String>())
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join(" ");
    }
    slug.split('-')
        .map(|part| {
            if part == "gpt" {
                "GPT".to_owned()
            } else {
                let mut c = part.chars();
                c.next()
                    .map(|f| f.to_uppercase().chain(c).collect::<String>())
                    .unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// The note when a request first goes out on a different model: `now on GPT-6.2-Sol · 500k`.
pub fn applied_note(slug: &str, context_window: u64) -> String {
    format!("now on {} · {}", display_from_slug(slug), tokens(context_window))
}

/// Compact version-first name for the footer, independent of `/model` aliases.
fn footer_name(slug: &str) -> String {
    if let Some((family, version)) = claude_parts(slug) {
        return format!("{} {version}", display_from_slug(family));
    }
    if let Some(rest) = slug.strip_prefix("gpt-") {
        return display_from_slug(rest).replace('-', " ");
    }
    if let Some(rest) = slug.strip_prefix("gemini-") {
        return display_from_slug(rest).replace('-', " ");
    }
    slug.to_owned()
}

/// Always show the active model, including the default. Preserve pending switches.
pub fn label(requested: &str, applied: Option<&str>, initial: &str) -> Shown<String> {
    match shown(requested, applied, initial) {
        Shown::Settled(s) => Shown::Settled(footer_name(s)),
        Shown::Pending { from, to } => Shown::Pending {
            from: footer_name(from),
            to: footer_name(to),
        },
    }
}

/// The levels Shift+Up/Down, Shift+Tab, and `/effort` move through on this model.
/// Never Codex's harness modes (`ultra`, `persistent`): the API rejects them as efforts.
pub fn efforts(model: &ModelInfo) -> Vec<ReasoningEffort> {
    let api: Vec<_> = model.efforts.iter().copied().filter(|e| e.is_api_level()).collect();
    if api.is_empty() { ReasoningEffort::API_LEVELS.to_vec() } else { api }
}

/// Shift+Tab / bare `/effort`: the next of this model's levels, wrapping.
pub fn next_effort(current: ReasoningEffort, model: &ModelInfo) -> ReasoningEffort {
    current.cycle_within(&efforts(model))
}

/// Shift+Up / Shift+Down: step up (`delta > 0`) or down (`delta < 0`) through this model's
/// effort levels, clamping at the lowest and highest levels.
pub fn step_effort(current: ReasoningEffort, model: &ModelInfo, delta: isize) -> ReasoningEffort {
    let levels = efforts(model);
    let cur = model.clamp_effort(current);
    let idx = levels.iter().enumerate()
        .min_by_key(|(_, e)| (**e as i32 - cur as i32).abs())
        .map_or(0, |(i, _)| i as isize);
    let next = (idx + delta).clamp(0, levels.len() as isize - 1) as usize;
    levels[next]
}

/// `/model <query>`: an exact slug, a unique slug prefix (with or without `gpt-`), or a short
/// name (`sol 6.2`, or `sol` when only one model has that family). Hidden models match only by
/// exact slug.
pub fn resolve<'a>(catalog: &'a [ModelInfo], query: &str) -> Result<&'a ModelInfo, String> {
    let q = query.trim().to_ascii_lowercase();
    if let Some(m) = catalog.iter().find(|m| m.slug == q) {
        return Ok(m);
    }
    let listed = || catalog.iter().filter(|m| m.listed);
    let tries: [fn(&ModelInfo, &str) -> bool; 3] = [
        |m, q| {
            short_name(&m.slug) == q
                || m.display_name.eq_ignore_ascii_case(q)
                || footer_name(&m.slug).eq_ignore_ascii_case(q)
        },
        |m, q| {
            m.slug.starts_with(q)
                || m.slug.strip_prefix("gpt-").is_some_and(|s| s.starts_with(q))
                || m.slug.strip_prefix("gemini-").is_some_and(|s| s.starts_with(q))
                || m.slug.strip_prefix("claude-").is_some_and(|s| s.starts_with(q))
        },
        |m, q| short_name(&m.slug).starts_with(q),
    ];
    for t in tries {
        let found: Vec<&ModelInfo> = listed().filter(|m| t(m, &q)).collect();
        match found.len() {
            0 => continue,
            1 => return Ok(found[0]),
            _ => {
                let names: Vec<&str> = found.iter().map(|m| m.slug.as_str()).collect();
                return Err(format!("“{query}” could be {}", names.join(", ")));
            }
        }
    }
    Err(format!("No model “{query}” · /model lists them"))
}

/// The `/model` picker: listed models (plus the current one if hidden), the one in use marked,
/// ↑↓ to choose.
#[derive(Clone, Debug)]
pub struct Picker {
    pub models: Vec<ModelInfo>,
    /// The model the next request will use.
    pub current: String,
    pub selected: usize,
}

impl Picker {
    pub fn new(catalog: &[ModelInfo], current: &ModelInfo) -> Self {
        let mut models: Vec<ModelInfo> = catalog
            .iter()
            .filter(|m| m.listed || m.slug == current.slug)
            .cloned()
            .collect();
        if !models.iter().any(|m| m.slug == current.slug) {
            models.insert(0, current.clone());
        }
        let selected = models.iter().position(|m| m.slug == current.slug).unwrap_or(0);
        Self {
            models,
            current: current.slug.clone(),
            selected,
        }
    }

    pub fn up(&mut self) {
        let n = self.models.len().max(1);
        self.selected = (self.selected + n - 1) % n;
    }

    pub fn down(&mut self) {
        self.selected = (self.selected + 1) % self.models.len().max(1);
    }

    pub fn chosen(&self) -> Option<&ModelInfo> {
        self.models.get(self.selected)
    }

    pub fn is_current(&self, i: usize) -> bool {
        self.models.get(i).is_some_and(|m| m.slug == self.current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Session;
    use chicken_core::types::AgentEvent;
    use ReasoningEffort::*;

    fn model(slug: &str, window: u64, efforts: &[ReasoningEffort], listed: bool) -> ModelInfo {
        ModelInfo {
            slug: slug.into(),
            display_name: display_from_slug(slug),
            description: String::new(),
            context_window: window,
            efforts: efforts.to_vec(),
            default_effort: Medium,
            input_modalities: vec!["text".into()],
            fast: false,
            listed,
            provider: chicken_core::models::ProviderKind::Codex,
            thought_config_id: None,
        }
    }

    fn catalog() -> Vec<ModelInfo> {
        vec![
            ModelInfo::default_model(),
            model("gpt-6.2-astra", 272_000, &[Low, Medium, High, Xhigh], true),
            model("gpt-6.2-sol", 500_000, &[Low, Medium, High], true),
            model("gpt-6.1-sol", 500_000, &[Low, Medium, High], true),
            model("gpt-6-luna", 128_000, &[Low, Medium], true),
            model("codex-auto-review", 272_000, &[], false),
        ]
    }

    #[test]
    fn names() {
        assert_eq!(short_name("gpt-6.2-sol"), "sol 6.2");
        assert_eq!(short_name("gpt-6-luna"), "luna 6");
        assert_eq!(short_name("gpt-6.3-astra"), "astra");
        assert_eq!(short_name("gemini-4-neon"), "neon 4");
        assert_eq!(short_name("codex-auto-review"), "codex-auto-review");
        assert_eq!(display_from_slug("gpt-6.2-sol"), "GPT-6.2-Sol");
        assert_eq!(display_from_slug("gemini-4-neon"), "Gemini 4 Neon");
        assert_eq!(applied_note("gpt-6.2-sol", 500_000), "now on GPT-6.2-Sol · 500k");
        assert_eq!(applied_note("gemini-4-neon", 1_000_000), "now on Gemini 4 Neon · 1M");
        assert_eq!(footer_name("gemini-4-neon"), "4 Neon");
        assert_eq!(short_name("claude-opus-5-6"), "opus 5.6");
        assert_eq!(footer_name("claude-haiku-4-5-20251001"), "Haiku 4.5");
        assert_eq!(display_from_slug("claude-fable-5"), "Claude Fable 5");
    }

    #[test]
    fn footer_names_the_default_and_pending_models() {
        let d = DEFAULT_MODEL;
        assert_eq!(label(d, None, d), Shown::Settled("6.3 Astra".into()));
        assert_eq!(label(d, Some(d), d), Shown::Settled("6.3 Astra".into()));
        assert_eq!(
            label("gpt-6.2-sol", Some("gpt-6.2-sol"), d),
            Shown::Settled("6.2 Sol".into())
        );
        // Picked, not yet sent: `6.3 Astra → 6.2 Sol`.
        assert_eq!(
            label("gpt-6.2-sol", None, d),
            Shown::Pending { from: "6.3 Astra".into(), to: "6.2 Sol".into() }
        );
        // And back.
        assert_eq!(
            label(d, Some("gpt-6.2-sol"), d),
            Shown::Pending { from: "6.2 Sol".into(), to: "6.3 Astra".into() }
        );
    }

    #[test]
    fn model_is_pending_until_applied() {
        let mut s = Session::new();
        let d = DEFAULT_MODEL;
        assert!(matches!(label("gpt-6.2-sol", s.model.as_deref(), d), Shown::Pending { .. }));
        s.apply(&AgentEvent::ModelApplied { model: "gpt-6.2-sol".into(), context_window: 500_000 });
        assert_eq!(s.model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(
            label("gpt-6.2-sol", s.model.as_deref(), d),
            Shown::Settled("6.2 Sol".into())
        );
        // The first request confirms without a ModelApplied.
        let mut s = Session::new();
        s.confirm_model("gpt-6.2-sol");
        assert_eq!(label("gpt-6.2-sol", s.model.as_deref(), d), Shown::Settled("6.2 Sol".into()));
        // Only the first: a later confirm doesn't overwrite what ModelApplied said.
        s.confirm_model("gpt-6-luna");
        assert_eq!(s.model.as_deref(), Some("gpt-6.2-sol"));
    }

    #[test]
    fn picker_lists_listed_models_and_starts_on_current() {
        let cat = catalog();
        let p = Picker::new(&cat, &cat[2]);
        assert_eq!(p.models.len(), 5);
        assert_eq!(p.selected, 2);
        assert!(p.is_current(2) && !p.is_current(0));
        let mut p = Picker::new(&cat, &cat[0]);
        p.up();
        assert_eq!(p.chosen().unwrap().slug, "gpt-6-luna");
        p.down();
        p.down();
        assert_eq!(p.chosen().unwrap().slug, "gpt-6.2-astra");
        // A hidden current model still shows, so the marker has somewhere to go.
        let p = Picker::new(&cat, &cat[5]);
        assert!(p.models.iter().any(|m| m.slug == "codex-auto-review"));
        assert!(p.is_current(p.selected));
    }

    #[test]
    fn resolves_slugs_prefixes_and_short_names() {
        let cat = catalog();
        let slug = |q: &str| resolve(&cat, q).map(|m| m.slug.clone());
        assert_eq!(slug("gpt-6.2-sol").unwrap(), "gpt-6.2-sol");
        assert_eq!(slug("6.2-sol").unwrap(), "gpt-6.2-sol");
        assert_eq!(slug("sol 6.1").unwrap(), "gpt-6.1-sol");
        assert_eq!(slug("luna").unwrap(), "gpt-6-luna");
        assert_eq!(slug("astra").unwrap(), "gpt-6.3-astra");
        assert_eq!(slug("6.3 Astra").unwrap(), "gpt-6.3-astra");
        assert_eq!(slug("GPT-6.2-Sol").unwrap(), "gpt-6.2-sol");
        assert!(slug("sol").unwrap_err().contains("gpt-6.2-sol"));
        assert!(slug("gpt-6.").is_err());
        assert!(slug("zzz").unwrap_err().starts_with("No model"));
        // Hidden: exact slug only.
        assert_eq!(slug("codex-auto-review").unwrap(), "codex-auto-review");
        assert!(slug("codex").is_err());
    }

    #[test]
    fn effort_cycles_through_the_models_own_levels() {
        let astra = ModelInfo::default_model();
        let mut e = High;
        let mut seen = vec![];
        for _ in 0..5 {
            e = next_effort(e, &astra);
            seen.push(e);
        }
        assert_eq!(seen, vec![Xhigh, Max, Low, Medium, High]);
        let sol = &catalog()[2];
        assert_eq!(next_effort(High, sol), Low);
        // A level the model lacks (after a switch that didn't clamp) starts from its first.
        assert_eq!(next_effort(Max, sol), Low);
        // A model that lists no levels falls back to the classic five.
        let bare = &catalog()[5];
        assert_eq!(efforts(bare), ReasoningEffort::API_LEVELS.to_vec());
    }

    #[test]
    fn switching_clamps_effort_to_the_new_model() {
        let sol = &catalog()[2];
        assert_eq!(sol.clamp_effort(Max), High);
        assert_eq!(sol.clamp_effort(Medium), Medium);
    }

    #[test]
    fn effort_steps_up_and_down_clamping_at_ends() {
        let astra = ModelInfo::default_model();
        assert_eq!(step_effort(High, &astra, 1), Xhigh);
        assert_eq!(step_effort(Xhigh, &astra, 1), Max);
        assert_eq!(step_effort(Max, &astra, 1), Max);
        assert_eq!(step_effort(High, &astra, -1), Medium);
        assert_eq!(step_effort(Medium, &astra, -1), Low);
        assert_eq!(step_effort(Low, &astra, -1), Low);

        let sol = &catalog()[2];
        assert_eq!(step_effort(High, sol, 1), High);
        assert_eq!(step_effort(High, sol, -1), Medium);
        assert_eq!(step_effort(Low, sol, -1), Low);
        let bare = &catalog()[5];
        assert_eq!(step_effort(Max, bare, -1), Xhigh);
        assert_eq!(step_effort(Max, bare, 1), Max);
    }
}
