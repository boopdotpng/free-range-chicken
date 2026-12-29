//! The slash commands a frontend offers, for the `/` menu above the composer. The app shell
//! still decides what each one does; this is the list it shows and filters.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    /// With the slash, e.g. `/effort`.
    pub name: &'static str,
    /// Optional arguments as shown, e.g. `on|off`; empty if it takes none.
    pub args: &'static str,
    pub about: &'static str,
}

impl Command {
    pub fn takes_args(&self) -> bool {
        !self.args.is_empty()
    }

    /// Enter in the menu runs it at once even though it takes arguments: alone is the usual
    /// use (`/model` opens the picker, `/copy` copies the last reply, `/fast`, `/focus`, `/theme` toggle).
    pub fn runs_alone(&self) -> bool {
        matches!(self.name, "/model" | "/copy" | "/fast" | "/focus" | "/loop" | "/theme" | "/yolo")
    }
}

/// Whether `text` invokes a known command (`/name` alone or followed by arguments), and which.
/// Unknown `/words` are ordinary text.
pub fn parse(text: &str) -> Option<(&'static Command, &str)> {
    let t = text.trim();
    let rest = t.strip_prefix('/')?;
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let name = name.to_ascii_lowercase();
    let cmd = COMMANDS
        .iter()
        .chain(ALIASES)
        .find(|c| c.name[1..] == name)?;
    Some((cmd, args.trim()))
}

/// Accepted but not listed in the menu.
const ALIASES: &[Command] = &[Command { name: "/exit", args: "", about: "leave chicken" }];

/// Every command, in menu order. Arguments are all optional.
pub const COMMANDS: &[Command] = &[
    Command { name: "/agents", args: "", about: "list subagents (Ctrl+T)" },
    Command { name: "/btw", args: "<question>", about: "quick side question without touching thread history" },
    Command { name: "/compact", args: "", about: "compact context now while keeping JS state" },
    Command { name: "/copy", args: "[N]", about: "copy the last reply (or the Nth last) as Markdown" },
    Command { name: "/fast", args: "on|off", about: "fast mode, billed higher; alone, toggle it" },
    Command { name: "/focus", args: "on|off", about: "pure chat view, hiding tool activity and receipts" },
    Command { name: "/kill", args: "", about: "stop background commands" },
    Command { name: "/loop", args: "<time> <prompt> | stop", about: "repeat a prompt every 5m, 1h, 1h20m…" },
    Command { name: "/model", args: "", about: "pick model and effort" },
    Command { name: "/new", args: "", about: "start a fresh thread" },
    Command { name: "/resume", args: "", about: "switch to another thread here" },
    Command { name: "/stats", args: "", about: "usage, context and cache report" },
    Command { name: "/theme", args: "auto|dark|light", about: "switch color scheme; alone, toggle" },
    Command { name: "/usage", args: "", about: "chat tokens, API cost, and subscription limits" },
    Command { name: "/voice", args: "", about: "record a voice note (Ctrl+R)" },
    Command { name: "/yolo", args: "on|off", about: "disable local credential fence; alone, toggle" },
    Command { name: "/quit", args: "", about: "leave chicken (Ctrl+D)" },
];

/// The commands the draft could be completing, or none if it isn't a bare `/word` (a space or a
/// newline means the name is done and arguments follow). Prefix matches first, then names that
/// merely contain the query.
pub fn matching(draft: &str) -> Vec<&'static Command> {
    let Some(query) = draft.strip_prefix('/') else {
        return Vec::new();
    };
    if query.chars().any(char::is_whitespace) {
        return Vec::new();
    }
    let query = query.to_ascii_lowercase();
    let prefix = COMMANDS.iter().filter(|c| c.name[1..].starts_with(&query));
    let inner = COMMANDS
        .iter()
        .filter(|c| !c.name[1..].starts_with(&query) && c.name[1..].contains(&query));
    prefix.chain(inner).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(draft: &str) -> Vec<&'static str> {
        matching(draft).iter().map(|c| c.name).collect()
    }

    #[test]
    fn slash_alone_lists_everything() {
        assert_eq!(names("/").len(), COMMANDS.len());
    }

    #[test]
    fn filters_by_prefix_then_substring() {
        assert_eq!(names("/f"), vec!["/fast", "/focus"]);
        assert_eq!(names("/c"), vec!["/compact", "/copy", "/focus", "/voice"]);
        assert_eq!(names("/ST"), vec!["/stats", "/fast"]);
        assert_eq!(names("/kill"), vec!["/kill"]);
        assert!(names("/zzz").is_empty());
    }

    #[test]
    fn only_while_typing_the_name() {
        assert!(names("hello").is_empty());
        assert!(names("/model sol").is_empty());
        assert!(names("/model\n").is_empty());
        assert!(names("").is_empty());
    }

    #[test]
    fn parses_known_commands_only() {
        assert_eq!(parse("/kill").map(|(c, a)| (c.name, a)), Some(("/kill", "")));
        assert_eq!(parse("  /model sol 6.2 ").map(|(c, a)| (c.name, a)), Some(("/model", "sol 6.2")));
        assert_eq!(parse("/Fast on").map(|(c, a)| (c.name, a)), Some(("/fast", "on")));
        // Effort is Shift+Tab only; images open by click or Ctrl+O.
        assert!(parse("/effort high").is_none() && parse("/image").is_none());
        assert_eq!(parse("/exit").map(|(c, _)| c.name), Some("/exit"));
        assert!(parse("/killall").is_none());
        assert!(parse("/usr/bin is odd").is_none());
        assert!(parse("kill").is_none());
    }

    #[test]
    fn arguments_are_listed() {
        let fast = COMMANDS.iter().find(|c| c.name == "/fast").unwrap();
        assert_eq!(fast.args, "on|off");
        assert!(fast.takes_args());
        assert!(!COMMANDS.iter().find(|c| c.name == "/kill").unwrap().takes_args());
        assert!(!COMMANDS.iter().find(|c| c.name == "/model").unwrap().takes_args());
        assert!(COMMANDS.iter().find(|c| c.name == "/model").unwrap().runs_alone());
        assert!(fast.runs_alone());
    }
}
