//! Per-call permission rules for tools the model asks to run.
//!
//! Two gates stand between the model and a tool. The first decides **which
//! tools exist** — `[tools] enabled` intersected with a persona's
//! `allowed_tools` and minus its `denied_tools` — and works at whole-tool
//! granularity, once, at startup. This module is the second and finer one: for
//! a tool that does exist, may it run with the arguments the model chose?
//!
//! Everything here is a function of its inputs. Rules are parsed and compiled
//! once; deciding a call is a bounded walk of the compiled list. No file is
//! read, except that [`Ruleset::decide_call`] looks up an agent in the registry;
//! no terminal is touched, and nothing is invoked — the caller in
//! `agent/call.rs` does that, or does not.
//!
//! A rule has to read an argument as the tool reads it. Where the two could
//! differ, a `deny` matches more spellings and an `allow` fewer.
//!
//! # What this is not
//!
//! A guardrail against mistakes, not a sandbox. Only the leading words of a
//! command are inspected, so `bash(rm:*)` does not stop `/bin/rm`, `sh -c rm`,
//! a shell alias, a script that calls it, or `cd x && rm -rf /`. Anyone who
//! needs a real boundary needs a container.

use std::path::{Component, Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde_json::Value;

use crate::config::{expand_path, PermissionsConfig};

/// What a rule matches against, once the `tool(...)` wrapper is off.
#[derive(Debug, Clone)]
pub enum Pattern {
    /// `bash` — every call of the tool, whatever its arguments.
    Any,
    /// `bash(git:*)` or `bash(git *)` — see [`CommandPattern`].
    Command(CommandPattern),
    /// `webfetch(domain:github.com)` — the URL's host.
    Domain(GlobSet),
    /// `read(.env*)` — a glob over the tool's gated argument.
    Glob {
        written: GlobSet,
        /// For a path: the pattern as an absolute one.
        absolute: GlobSet,
    },
}

/// What a rule for `bash` or `monitor` matches: the leading words, a glob over the
/// whole command, or either.
#[derive(Debug, Clone)]
pub struct CommandPattern {
    /// `git` and `status` of `bash(git status:*)`. Claude Code's form.
    words: Vec<String>,
    /// All of `bash(git *)` and of `bash(npm run build:prod)`; empty after `:*`.
    written: GlobSet,
    /// The same with the path of the program as an absolute one.
    absolute: GlobSet,
    /// The program as the glob names it.
    program: String,
}

/// One parsed rule, with enough provenance to say where it came from when it
/// fires. A refusal that cannot name the rule that caused it is a refusal the
/// user cannot act on.
#[derive(Debug, Clone)]
pub struct Rule {
    /// agent-cli's canonical tool name, whatever spelling the rule used.
    pub tool: String,
    pub pattern: Pattern,
    /// The rule exactly as written, so messages quote the user rather than a
    /// reconstruction of what they meant.
    pub raw: String,
}

/// The outcome for one tool call.
#[derive(Debug, Clone)]
pub enum Decision {
    /// Refused. Not invoked, and `auto_approve` is not consulted.
    Deny(Rule),
    /// Run without asking.
    Allow(Rule),
    /// Hand to the existing interactive approval flow.
    Ask,
}

/// What happens to a call no rule matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultMode {
    Ask,
    Allow,
    Deny,
}

impl DefaultMode {
    fn as_str(self) -> &'static str {
        match self {
            DefaultMode::Ask => "ask",
            DefaultMode::Allow => "allow",
            DefaultMode::Deny => "deny",
        }
    }
}

impl std::fmt::Display for DefaultMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The compiled rules, ready to decide calls.
#[derive(Debug, Clone, Default)]
pub struct Ruleset {
    deny: Vec<Rule>,
    allow: Vec<Rule>,
    default_mode: Option<DefaultMode>,
    /// Everything the configuration said that could not be honoured. Never
    /// discarded: a permission rule that silently does nothing is the failure
    /// this whole feature exists to end.
    warnings: Vec<String>,
}

impl Ruleset {
    /// Compile a `[permissions]` section. Never fails: a rule that cannot be
    /// understood becomes a warning, because a configuration that refused to
    /// start would be a worse failure than an inert rule — and the warning is
    /// what stops it being silent.
    pub fn from_config(cfg: &PermissionsConfig) -> Self {
        let mut set = Ruleset::default();
        set.deny = set.compile(&cfg.deny, "deny");
        set.allow = set.compile_into(&cfg.allow, "allow");
        set.default_mode = match cfg.default_mode.as_deref() {
            None => None,
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "ask" => Some(DefaultMode::Ask),
                "allow" => Some(DefaultMode::Allow),
                "deny" => Some(DefaultMode::Deny),
                other => {
                    set.warnings.push(format!(
                        "default_mode = \"{other}\" is not a mode agent-cli has \
                         (use \"ask\", \"allow\" or \"deny\"); treating it as \"ask\""
                    ));
                    Some(DefaultMode::Ask)
                }
            },
        };
        set
    }

    fn compile(&mut self, raws: &[String], list: &str) -> Vec<Rule> {
        self.compile_into(raws, list)
    }

    fn compile_into(&mut self, raws: &[String], list: &str) -> Vec<Rule> {
        let mut out = Vec::with_capacity(raws.len());
        for raw in raws {
            match parse_rule(raw) {
                Ok(rule) => {
                    if let Some(note) = inert_reason(&rule) {
                        self.warnings.push(format!("{list} rule {raw:?} {note}"));
                    }
                    out.push(rule);
                }
                Err(why) => self.warnings.push(format!("{list} rule {raw:?}: {why}")),
            }
        }
        out
    }

    pub fn deny_len(&self) -> usize {
        self.deny.len()
    }

    pub fn allow_len(&self) -> usize {
        self.allow.len()
    }

    pub fn default_mode(&self) -> DefaultMode {
        self.default_mode.unwrap_or(DefaultMode::Ask)
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// True when nothing was configured at all, in which case the caller keeps
    /// the behaviour it had before this module existed.
    pub fn is_empty(&self) -> bool {
        self.deny.is_empty() && self.allow.is_empty() && self.default_mode.is_none()
    }

    pub fn deny_rules(&self) -> &[Rule] {
        &self.deny
    }

    pub fn allow_rules(&self) -> &[Rule] {
        &self.allow
    }

    /// Decide one call.
    ///
    /// `deny` is scanned first and in full, then `allow`, then the default
    /// mode. The order is the point, not an optimisation: a `deny` has to
    /// outrank a matching `allow`, or a deny list means nothing.
    pub fn decide(&self, tool: &str, args: &Value) -> Decision {
        let canonical = canonical_tool(tool);
        let subject = subject_of(&canonical, args);
        if let Some(rule) = self.denied_by(&canonical, subject.as_deref()) {
            return Decision::Deny(rule);
        }
        // The host of a file's address names nothing the tool looks at.
        let file = canonical == "webfetch"
            && (subject.as_deref()).is_some_and(|url| url.starts_with("file://"));
        for rule in &self.allow {
            if file && !matches!(rule.pattern, Pattern::Any) {
                continue;
            }
            if rule.matches(&canonical, subject.as_deref(), false) {
                return Decision::Allow(rule.clone());
            }
        }
        match self.default_mode() {
            DefaultMode::Ask => Decision::Ask,
            DefaultMode::Allow => Decision::Allow(Rule {
                tool: canonical,
                pattern: Pattern::Any,
                raw: "default_mode = \"allow\"".to_string(),
            }),
            DefaultMode::Deny => Decision::Deny(Rule {
                tool: canonical,
                pattern: Pattern::Any,
                raw: "default_mode = \"deny\"".to_string(),
            }),
        }
    }

    /// [`decide`](Self::decide) for a call that is about to run. `send_to` and
    /// `stop_agent` find an agent by its id and by its name, so a deny rule for
    /// one of them also holds when the model uses the other.
    pub fn decide_call(&self, registry_dir: &Path, tool: &str, args: &Value) -> Decision {
        let decision = self.decide(tool, args);
        let canonical = canonical_tool(tool);
        let names_agent = matches!(canonical.as_str(), "send_to" | "stop_agent");
        if !names_agent || self.deny.is_empty() || matches!(decision, Decision::Deny(_)) {
            return decision;
        }
        let agent = subject_of(&canonical, args)
            .and_then(|key| crate::ipc::registry::resolve_peer(registry_dir, &key).ok());
        let Some(agent) = agent else {
            return decision;
        };
        [Some(agent.id.to_string()), agent.name]
            .iter()
            .flatten()
            .find_map(|key| self.denied_by(&canonical, Some(key)))
            .map_or(decision, Decision::Deny)
    }

    fn denied_by(&self, tool: &str, subject: Option<&str>) -> Option<Rule> {
        let rule = self.deny.iter().find(|r| r.matches(tool, subject, true))?;
        let mut rule = rule.clone();
        if subject.is_none() && !matches!(rule.pattern, Pattern::Any) {
            rule.raw
                .push_str(" (the argument it applies to is missing or not a text)");
        }
        Some(rule)
    }
}

impl Rule {
    fn matches(&self, tool: &str, subject: Option<&str>, deny: bool) -> bool {
        // Where the server ends in the name of an MCP tool is easily written wrong,
        // so a deny leaves that open.
        let same_letters = || self.tool.replace('_', "") == tool.replace('_', "");
        if self.tool != tool && !(deny && same_letters()) {
            return false;
        }
        let Some(subject) = subject else {
            // What cannot be read may be what the rule is about.
            return matches!(self.pattern, Pattern::Any) || (deny && !is_subjectless(tool));
        };
        match &self.pattern {
            Pattern::Any => true,
            Pattern::Command(pattern) => matches_command(pattern, subject, deny),
            Pattern::Domain(m) => hosts_of(subject, deny).iter().any(|h| m.is_match(h)),
            Pattern::Glob { written, absolute } if takes_path(tool) => {
                let searches = matches!(tool, "glob" | "grep");
                matches_path(written, absolute, subject, deny, searches)
            }
            Pattern::Glob { written, .. } => matches_text(written, subject, deny),
        }
    }
}

/// Parse `tool` or `tool(pattern)`.
fn parse_rule(raw: &str) -> std::result::Result<Rule, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("is empty".to_string());
    }
    let (name, inner) = match trimmed.find('(') {
        Some(open) => {
            if !trimmed.ends_with(')') {
                return Err("has an unclosed '('".to_string());
            }
            (
                &trimmed[..open],
                Some(&trimmed[open + 1..trimmed.len() - 1]),
            )
        }
        None => {
            if trimmed.ends_with(')') {
                return Err("has a ')' with no '('".to_string());
            }
            (trimmed, None)
        }
    };
    let tool = canonical_tool(name);
    if tool.is_empty() {
        return Err("names no tool".to_string());
    }
    let pattern = match inner {
        None => Pattern::Any,
        Some(p) => {
            let p = p.trim();
            if p.is_empty() {
                return Err(
                    "has an empty pattern; write the bare tool name to match every call"
                        .to_string(),
                );
            }
            compile_pattern(&tool, p)?
        }
    };
    Ok(Rule {
        tool,
        pattern,
        raw: trimmed.to_string(),
    })
}

fn compile_pattern(tool: &str, p: &str) -> std::result::Result<Pattern, String> {
    if tool == "webfetch" {
        return Ok(Pattern::Domain(glob_set(&host_patterns(host_in(p)?))?));
    }
    // Means nothing for the other tools.
    let p = p.strip_prefix("domain:").unwrap_or(p).trim();
    // Claude Code's `Bash(git:*)`: the leading words of the command, with the
    // `*` standing for "and whatever follows".
    let head = p.split_once(':').map_or("", |(head, _)| head);
    let words: Vec<String> = head.split_whitespace().map(str::to_string).collect();
    let mut globs = vec![p.to_string()];
    if matches!(tool, "bash" | "monitor") {
        let written = match glob_set(&globs) {
            _ if p.ends_with(":*") && !words.is_empty() => GlobSet::empty(),
            Err(_) if !words.is_empty() => GlobSet::empty(),
            globs => globs?,
        };
        let absolute = Some(split_program(p))
            .filter(|(program, _)| !written.is_empty() && program.contains('/'))
            .and_then(|(program, rest)| Some(format!("{}{rest}", absolute_pattern(program)?)));
        return Ok(Pattern::Command(CommandPattern {
            words,
            written,
            absolute: glob_set(absolute.as_slice()).unwrap_or_default(),
            program: split_program(p).0.to_string(),
        }));
    }
    if !words.is_empty() {
        // Elsewhere a colon is part of the name, but `read(notes:*)` has always
        // covered `notes`, too.
        let name = globset::escape(&words.join(" "));
        globs.extend([format!("{name} *"), name]);
    }
    let absolute: Vec<String> = match takes_path(tool) {
        true => globs.iter().filter_map(|p| absolute_pattern(p)).collect(),
        false => Vec::new(),
    };
    Ok(Pattern::Glob {
        written: glob_set(&globs)?,
        absolute: glob_set(&absolute).unwrap_or_default(),
    })
}

/// The pattern of a path rule, resolved like the path it is matched against.
fn absolute_pattern(p: &str) -> Option<String> {
    // What is put in is a path and no pattern, also if it has a `[` in it.
    let home = || Some(globset::escape(&shellexpand::tilde("~")));
    let variable = |name: &str| std::env::var(name).map(|v| Some(globset::escape(&v)));
    let expanded = shellexpand::full_with_context(p, home, variable).ok()?;
    let cwd = std::env::current_dir().ok()?;
    let cwd = globset::escape(&cwd.to_string_lossy());
    let absolute = lexical_join(Path::new(&cwd), Path::new(expanded.as_ref()));
    Some(absolute.to_string_lossy().into_owned())
}

/// The host in the pattern of a `webfetch` rule: `domain:github.com`,
/// `github.com`, `github.com:*` or `github.com:443`.
fn host_in(p: &str) -> std::result::Result<&str, String> {
    if let Some(host) = p.strip_prefix("domain:") {
        let host = host.trim();
        return match host.is_empty() {
            true => Err("has an empty domain".to_string()),
            false => Ok(host),
        };
    }
    if p.contains("://") || ipv6(p).is_some() {
        return Ok(p);
    }
    let name = p.find(']').filter(|_| p.starts_with('[')).unwrap_or(0);
    Ok(match p[name..].find(':') {
        Some(colon) if name + colon > 0 => p[..name + colon].trim(),
        _ => p,
    })
}

/// The globs for the host of a rule: as written, and as [`host_of`] gives it.
fn host_patterns(host: &str) -> Vec<String> {
    if let Some(address) = ipv6(host) {
        return vec![globset::escape(&address)];
    }
    let lower = host.to_lowercase();
    if lower.contains(['/', '?', '#', '@', ':', '\\', '[']) {
        return vec![lower];
    }
    vec![host_of(&format!("https://{lower}")), lower]
}

/// An IPv6 address, in brackets or without, as it stands in a URL.
fn ipv6(host: &str) -> Option<String> {
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    let address: std::net::Ipv6Addr = bare.unwrap_or(host).parse().ok()?;
    Some(host_of(&format!("https://[{address}]")))
}

/// A matcher for any of `patterns`.
fn glob_set(patterns: &[String]) -> std::result::Result<GlobSet, String> {
    let set = patterns
        .iter()
        .try_fold(GlobSetBuilder::new(), |mut set, p| {
            set.add(Glob::new(p)?);
            Ok(set)
        });
    set.and_then(|set| set.build())
        .map_err(|e: globset::Error| format!("is not a valid pattern: {e}"))
}

/// A tool name as this codebase spells it.
///
/// Comparison is case-insensitive and ignores `_`, so `Bash`, `bash`,
/// `WebFetch`, `webfetch`, `SendTo` and `send_to` all land on the same tool and
/// a rule transcribed from a Claude Code settings file works unedited. The
/// canonical spelling is agent-cli's own; it is what documentation and
/// `/permissions` print.
pub fn canonical_tool(name: &str) -> String {
    let name = name.trim().to_lowercase();
    // The `__` tells the server of an MCP tool from the tool.
    let mcp = name.strip_prefix("mcp__").and_then(|n| n.split_once("__"));
    if let Some((server, tool)) = mcp {
        let (server, tool) = (server.replace('_', ""), tool.replace('_', ""));
        return format!("mcp__{server}__{tool}");
    }
    let key = name.replace('_', "");
    // Anything else — an MCP tool, or a name agent-cli does not have — is kept as
    // the user wrote it, lowercased. A rule for an unknown name is reported as
    // inert rather than rejected.
    known_tool(&key).map_or(key, str::to_string)
}

/// The built-in tool a name stands for, with the name lowercased and without `_`.
fn known_tool(key: &str) -> Option<&'static str> {
    Some(match key {
        "bash" | "shell" => "bash",
        "read" | "fsread" => "read",
        "write" | "fswrite" => "write",
        "edit" => "edit",
        "glob" => "glob",
        "grep" => "grep",
        "monitor" => "monitor",
        "websearch" => "websearch",
        "webfetch" => "webfetch",
        "sendto" => "send_to",
        "spawn" => "spawn",
        "listagents" => "list_agents",
        "stopagent" => "stop_agent",
        _ => return None,
    })
}

/// The one argument a rule for `tool` is matched against, or `None` for a tool
/// that has no argument worth gating.
///
/// Fixed and exhaustive on purpose: a tool whose subject is a guess is a tool
/// whose rules cannot be trusted. A new tool adds a line here or records that
/// it has none — see `CONTRIBUTING.md`.
pub fn subject_of(tool: &str, args: &Value) -> Option<String> {
    let field = match tool {
        "bash" | "monitor" => "command",
        "read" | "write" | "edit" => "file_path",
        // `pattern` is a *search* pattern, not a path, and must never be the
        // subject: `grep(secret)` would otherwise deny searching for a word.
        "glob" | "grep" => {
            return match args.get("path") {
                None | Some(Value::Null) => Some(".".to_string()),
                Some(path) => path.as_str().map(str::to_string),
            }
        }
        // Only its host is compared.
        "webfetch" => "url",
        "send_to" => "peer",
        // The tool ignores the space around it.
        "stop_agent" => {
            let agent = args.get("agent").and_then(Value::as_str)?;
            return Some(agent.trim().to_string());
        }
        _ => return None,
    };
    args.get(field).and_then(Value::as_str).map(str::to_string)
}

/// Whether the gated argument is a path, which the tool passes to [`expand_path`].
fn takes_path(tool: &str) -> bool {
    matches!(tool, "read" | "write" | "edit" | "glob" | "grep")
}

/// True when the tool takes no gated argument, so only a bare `tool` rule can
/// ever apply to it.
fn is_subjectless(tool: &str) -> bool {
    !matches!(
        tool,
        "bash"
            | "monitor"
            | "read"
            | "write"
            | "edit"
            | "glob"
            | "grep"
            | "webfetch"
            | "send_to"
            | "stop_agent"
    )
}

/// Why a syntactically valid rule will never fire, if it never will.
fn inert_reason(rule: &Rule) -> Option<String> {
    let name = rule.raw.split('(').next().unwrap_or_default().trim();
    // Before all else: such a deny rule looks as if it covered many tools.
    if name.contains('*') {
        return Some(
            "has a `*` in the tool name, which matches no tool; name each tool".to_string(),
        );
    }
    // `tool` has lost its `_`. The tools of MCP servers are not known yet.
    let lower = name.to_ascii_lowercase();
    let is_mcp = lower.starts_with("mcp__");
    if is_mcp && !lower["mcp__".len()..].contains("__") {
        return Some(
            "does not say where the name of the server ends; write mcp__<server>__<tool>"
                .to_string(),
        );
    }
    if !is_mcp && known_tool(&rule.tool.replace('_', "")).is_none() {
        return Some("names no tool agent-cli has; it will never match".to_string());
    }
    if matches!(rule.pattern, Pattern::Any) {
        return None;
    }
    if is_subjectless(&rule.tool) {
        return Some(
            "writes a pattern for a tool that has no gated argument; \
             it will never match — use the bare tool name to cover every call"
                .to_string(),
        );
    }
    if takes_path(&rule.tool) && (rule.raw.contains("{~/") || rule.raw.contains(",~/")) {
        return Some(
            "has a `~` inside braces, where it does not stand for the home directory; \
             write one rule for each path"
                .to_string(),
        );
    }
    if rule.tool == "webfetch" {
        return no_host(&rule.raw);
    }
    None
}

/// Why a `webfetch` rule never fires that names a scheme, an address or a port:
/// only the host is compared.
fn no_host(raw: &str) -> Option<String> {
    let pattern = raw.split_once('(')?.1.strip_suffix(')')?.trim();
    let named = pattern.strip_prefix("domain:").unwrap_or(pattern).trim();
    match named.split_once(':') {
        Some(("file", _)) => {
            return Some(
                "is about files, but only the host is compared and a file:// address has \
                 none; it will never match, and no pattern covers those addresses alone"
                    .to_string(),
            )
        }
        Some(("http" | "https", rest)) if !rest.starts_with("//") => {
            return Some(
                "names a scheme, but only the host is compared; it will never match".to_string(),
            )
        }
        _ => {}
    }
    let host = host_in(pattern).ok()?;
    // Alternatives in brackets are left alone.
    let mut depth = 0;
    let mut outside = host.chars().filter(|c| {
        match c {
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            _ => {}
        }
        depth == 0
    });
    if ipv6(host).is_some() || !outside.any(|c| matches!(c, '/' | '@' | ':')) {
        return None;
    }
    let address = match host.contains("://") {
        true => host.to_string(),
        false => format!("https://{host}"),
    };
    Some(format!(
        "names more than a host, and only the host is compared; it will never match — \
         webfetch(domain:{}) covers the whole of that host",
        host_of(&address)
    ))
}

/// What a rule for a host is compared with: the host the request goes to, and the
/// host as it is written. The two can differ in form only (`127.1`); where they
/// name different hosts, the written one counts for a `deny` alone.
fn hosts_of(url: &str, deny: bool) -> Vec<String> {
    let (host, written) = (host_of(url), written_host(url));
    let same = deny || host_of(&format!("https://{written}")) == host;
    std::iter::once(host)
        .chain(same.then_some(written))
        .collect()
}

/// The host of a URL, lowercased, or the whole string when it does not parse as
/// one — so a malformed URL is still matchable rather than silently unmatched.
/// It is read by the parser that makes the request, which takes `\` for `/` and
/// decodes `%68`.
fn host_of(url: &str) -> String {
    let parsed = reqwest::Url::parse(url).ok();
    if let Some(host) = parsed.as_ref().and_then(|u| u.host_str()) {
        return host.trim_end_matches('.').to_ascii_lowercase();
    }
    written_host(url)
}

/// The host as it stands in the text of a URL, lowercased.
fn written_host(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = match authority.rfind(':') {
        // Not a port when the colon belongs to an IPv6 literal.
        Some(i) if !authority.contains(']') => &authority[..i],
        _ => authority,
    };
    host.to_lowercase()
}

/// Whether `command` begins with `words`, word by word.
///
/// Word-by-word rather than a string prefix, so `bash(git:*)` matches
/// `git status` but not `github-cli whatever`.
fn command_starts_with(command: &str, words: &[String]) -> bool {
    let mut actual = command.split_whitespace();
    for expected in words {
        match actual.next() {
            Some(got) if got == expected => {}
            _ => return false,
        }
    }
    true
}

/// Match a glob against a path: as the model wrote it, and resolved.
///
/// Without the second form, `read(.env*)` is defeated by writing `./.env`, and
/// a deny defeated by two characters is not a deny. Resolution is lexical
/// rather than `canonicalize`, which fails on a path that does not exist —
/// `write` and `edit` create files. Symbolic links are therefore not followed.
///
/// What is written says little about a path with `..` or a variable in it:
/// `src/../.env` is not in `src`. An `allow` then looks at the resolved one only.
///
/// A tool that `searches` reads what is below the path. A `deny` for the contents
/// of a directory therefore covers the directory itself.
fn matches_path(
    written: &GlobSet,
    absolute: &GlobSet,
    subject: &str,
    deny: bool,
    searches: bool,
) -> bool {
    let (Ok(path), Ok(cwd)) = (expand_path(subject), std::env::current_dir()) else {
        return deny;
    };
    let expanded = path.to_string_lossy();
    let plain = shellexpand::tilde(subject) == expanded && !climbs(&path);
    let resolved = lexical_join(&cwd, &path);
    if deny && searches {
        // With a `/` behind it, a directory matches `dir/**` itself.
        let inside = resolved.join("");
        if written.is_match(&inside) || absolute.is_match(&inside) {
            return true;
        }
    }
    ((deny || plain) && matches_written(written, subject, &expanded))
        || written.is_match(&resolved)
        || ((deny || !plain) && absolute.is_match(&resolved))
}

/// Match a rule against a command.
///
/// What is written says little about a program whose path has `..`, a variable or
/// quotes in it: `scripts/../../x` is not in `scripts`. An `allow` then looks at
/// where the path leads, if that can be told. What follows the program is compared
/// as text only.
fn matches_command(pattern: &CommandPattern, command: &str, deny: bool) -> bool {
    let resolved = resolved_program(command);
    if let Some((first, more)) = pattern.words.split_first() {
        let plain = is_plain_program(command, first);
        let leads_there = || {
            let (program, rest) = resolved.as_ref()?;
            let same = first.contains('/') && absolute_path(first)? == *program;
            Some(same && command_starts_with(rest, more))
        };
        if (deny || plain) && command_starts_with(command, &pattern.words)
            || (deny || !plain) && leads_there() == Some(true)
        {
            return true;
        }
    }
    let plain = is_plain_program(command, &pattern.program);
    let leads_there = || {
        let (program, rest) = resolved.as_ref()?;
        let words = || rest.split_whitespace().map(|word| format!(" {word}"));
        let resolved = match deny {
            true => program.clone() + &words().collect::<String>(),
            false => format!("{program}{rest}"),
        };
        Some(pattern.written.is_match(&resolved) || pattern.absolute.is_match(&resolved))
    };
    (deny || plain) && matches_text(&pattern.written, command, deny)
        || (deny || !plain) && leads_there() == Some(true)
}

/// Whether the text of `command` tells which program it runs, for a rule that
/// names `expected`.
fn is_plain_program(command: &str, expected: &str) -> bool {
    let word = split_program(command).0;
    let program = word.split([';', '|', '&', '<', '>']).next().unwrap_or(word);
    if !program.contains('/') || program == expected {
        return true;
    }
    if is_plain_path(program) {
        return !climbs(Path::new(program));
    }
    // `*` names any program, and `X=/a/b make` runs `make`.
    let sets_variable = program
        .split_once('=')
        .is_some_and(|(name, _)| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    !expected.contains('/') && (expected.starts_with('*') || sets_variable)
}

/// The first word of a command, as the shell divides it, and what follows.
fn split_program(command: &str) -> (&str, &str) {
    let blank = [' ', '\t', '\n'];
    let command = command.trim_start_matches(blank);
    command.split_at(command.find(blank).unwrap_or(command.len()))
}

/// Whether the shell takes `program` as it stands, but for a leading `~`.
fn is_plain_path(program: &str) -> bool {
    let plain = |c: char| c.is_alphanumeric() || "/._-+@%,:".contains(c);
    let path = program.strip_prefix("~/").unwrap_or(program);
    program.contains('/') && path.chars().all(plain)
}

/// A command that begins with the path of a program: that path resolved, and what
/// follows. In `A=/b/c curl x` and `a/b;curl x` the first word is not all that runs.
fn resolved_program(command: &str) -> Option<(String, &str)> {
    let (program, rest) = split_program(command);
    is_plain_path(program).then(|| Some((absolute_path(program)?, rest)))?
}

fn absolute_path(path: &str) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    let path = lexical_join(&cwd, Path::new(shellexpand::tilde(path).as_ref()));
    Some(path.to_string_lossy().into_owned())
}

/// Match a glob against a command or the name of an agent.
fn matches_text(m: &GlobSet, subject: &str, deny: bool) -> bool {
    let matches = |text: &str| {
        matches_written(m, text, &shellexpand::tilde(text))
            || resolved_program(text)
                .is_some_and(|(program, rest)| m.is_match(format!("{program}{rest}")))
    };
    if matches(subject) {
        return true;
    }
    let words = || subject.split_whitespace().collect::<Vec<_>>().join(" ");
    deny && (matches(&words()) || absolute_path(subject).is_some_and(|p| m.is_match(p)))
}

/// `subject` as it stands, expanded, and without a leading `./`.
fn matches_written(m: &GlobSet, subject: &str, expanded: &str) -> bool {
    m.is_match(subject)
        || m.is_match(expanded)
        || Path::new(expanded)
            .strip_prefix(".")
            .is_ok_and(|rest| m.is_match(rest))
}

fn climbs(path: &Path) -> bool {
    path.components().any(|c| c == Component::ParentDir)
}

/// Join `path` onto `base` and resolve `.`/`..` textually. `canonicalize` cannot
/// be used: the file may not exist yet.
fn lexical_join(base: &Path, path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in base.join(path).components() {
        match part {
            Component::CurDir => {}
            // Above the root is the root.
            Component::ParentDir => drop(out.pop()),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(deny: &[&str], allow: &[&str], mode: Option<&str>) -> Ruleset {
        Ruleset::from_config(&PermissionsConfig {
            deny: deny.iter().map(|s| s.to_string()).collect(),
            allow: allow.iter().map(|s| s.to_string()).collect(),
            default_mode: mode.map(str::to_string),
        })
    }

    fn is_deny(d: &Decision) -> bool {
        matches!(d, Decision::Deny(_))
    }
    fn is_allow(d: &Decision) -> bool {
        matches!(d, Decision::Allow(_))
    }
    fn is_ask(d: &Decision) -> bool {
        matches!(d, Decision::Ask)
    }

    // --- nothing configured leaves the previous behaviour alone --------------

    #[test]
    fn no_rules_at_all_asks_for_everything() {
        let s = set(&[], &[], None);
        assert!(s.is_empty(), "an unconfigured section must read as empty");
        assert!(is_ask(&s.decide("bash", &json!({"command": "rm -rf /"}))));
        assert!(is_ask(&s.decide("read", &json!({"file_path": ".env"}))));
        assert!(s.warnings().is_empty());
    }

    // --- the three pattern shapes -------------------------------------------

    #[test]
    fn a_prefix_rule_matches_leading_words_and_not_a_longer_first_word() {
        let s = set(&["bash(git:*)"], &[], None);
        assert!(is_deny(
            &s.decide("bash", &json!({"command": "git status"}))
        ));
        assert!(is_deny(
            &s.decide("bash", &json!({"command": "git push --force"}))
        ));
        // The whole reason matching is word-by-word rather than a string prefix.
        assert!(is_ask(
            &s.decide("bash", &json!({"command": "github-cli x"}))
        ));
        assert!(is_ask(&s.decide("bash", &json!({"command": "gitk"}))));
    }

    #[test]
    fn a_multi_word_prefix_rule_needs_every_word() {
        let s = set(&["bash(npm publish:*)"], &[], None);
        assert!(is_deny(
            &s.decide("bash", &json!({"command": "npm publish --tag x"}))
        ));
        assert!(is_ask(
            &s.decide("bash", &json!({"command": "npm install"}))
        ));
    }

    #[test]
    fn a_domain_rule_matches_the_host_only() {
        let s = set(&["webfetch(domain:github.com)"], &[], None);
        assert!(is_deny(&s.decide(
            "webfetch",
            &json!({"url": "https://github.com/a/b?x=1"})
        )));
        assert!(is_ask(&s.decide(
            "webfetch",
            &json!({"url": "https://example.com/github.com"})
        )));
    }

    #[test]
    fn a_domain_wildcard_matches_any_host() {
        let s = set(&[], &["webfetch(domain:*)"], None);
        assert!(is_allow(&s.decide(
            "webfetch",
            &json!({"url": "https://anything.example/x"})
        )));
    }

    #[test]
    fn a_glob_rule_matches_the_subject() {
        let s = set(&["bash(rm -rf ~/**)"], &[], None);
        assert!(is_deny(
            &s.decide("bash", &json!({"command": "rm -rf ~/Documents"}))
        ));
        assert!(is_ask(
            &s.decide("bash", &json!({"command": "rm -rf ./build"}))
        ));
    }

    #[test]
    fn a_bare_tool_rule_matches_every_call() {
        let s = set(&["websearch"], &[], None);
        assert!(is_deny(
            &s.decide("websearch", &json!({"query": "anything"}))
        ));
    }

    // --- tool-name spellings ------------------------------------------------

    #[test]
    fn tool_names_resolve_across_the_three_spellings() {
        for spelling in ["Bash", "bash", "BASH"] {
            let s = set(&[&format!("{spelling}(git:*)")], &[], None);
            assert!(
                is_deny(&s.decide("bash", &json!({"command": "git log"}))),
                "{spelling} should name the bash tool"
            );
        }
        let s = set(&["WebFetch(domain:x.test)"], &[], None);
        assert!(is_deny(
            &s.decide("webfetch", &json!({"url": "http://x.test/"}))
        ));

        let s = set(&["SendTo(worker-*)"], &[], None);
        assert!(is_deny(&s.decide("send_to", &json!({"peer": "worker-1"}))));
        assert!(is_ask(&s.decide("send_to", &json!({"peer": "boss"}))));
    }

    #[test]
    fn a_scoped_stop_agent_rule_matches_on_the_agent_argument() {
        let s = set(&["stop_agent(worker-*)"], &[], None);
        assert!(is_deny(
            &s.decide("stop_agent", &json!({"agent": "worker-1"}))
        ));
        assert!(is_ask(&s.decide("stop_agent", &json!({"agent": "boss"}))));
    }

    // --- the subject table --------------------------------------------------

    #[test]
    fn every_tool_gates_on_the_argument_it_should() {
        assert_eq!(
            subject_of("bash", &json!({"command": "ls"})).as_deref(),
            Some("ls")
        );
        assert_eq!(
            subject_of("monitor", &json!({"command": "tail -f x"})).as_deref(),
            Some("tail -f x")
        );
        for tool in ["read", "write", "edit"] {
            assert_eq!(
                subject_of(tool, &json!({"file_path": "/tmp/a"})).as_deref(),
                Some("/tmp/a"),
                "{tool} gates on file_path"
            );
        }
        assert_eq!(
            subject_of("send_to", &json!({"peer": "w1"})).as_deref(),
            Some("w1")
        );
        assert_eq!(
            subject_of("webfetch", &json!({"url": "https://a.example/p"})).as_deref(),
            Some("https://a.example/p")
        );
    }

    #[test]
    fn glob_and_grep_gate_on_path_and_never_on_their_search_pattern() {
        // `grep(secret)` must not mean "may not search for the word secret".
        assert_eq!(
            subject_of("grep", &json!({"pattern": "secret", "path": "src"})).as_deref(),
            Some("src")
        );
        assert_eq!(
            subject_of("glob", &json!({"pattern": "**/*.rs"})).as_deref(),
            Some("."),
            "an absent path is the working directory"
        );
        let s = set(&["grep(secret)"], &[], None);
        assert!(is_ask(
            &s.decide("grep", &json!({"pattern": "secret", "path": "src"}))
        ));
    }

    #[test]
    fn subjectless_tools_have_no_subject() {
        for tool in ["websearch", "list_agents", "spawn", "mcp__srv__thing"] {
            assert!(
                subject_of(tool, &json!({"query": "x"})).is_none(),
                "{tool} has no gated argument"
            );
        }
    }

    // --- paths are matched as written and resolved --------------------------

    #[test]
    fn a_path_rule_is_not_defeated_by_a_leading_dot_slash() {
        let s = set(&["read(.env*)"], &[], None);
        assert!(is_deny(&s.decide("read", &json!({"file_path": ".env"}))));
        assert!(is_deny(&s.decide("read", &json!({"file_path": "./.env"}))));
        assert!(is_deny(
            &s.decide("read", &json!({"file_path": "./.env.local"}))
        ));
    }

    #[test]
    fn an_absolute_path_under_the_working_directory_still_matches() {
        let cwd = std::env::current_dir().unwrap();
        let absolute = cwd.join(".env").to_string_lossy().into_owned();
        let s = set(&["read(**/.env*)"], &[], None);
        assert!(is_deny(&s.decide("read", &json!({"file_path": absolute}))));
    }

    #[test]
    fn a_path_that_does_not_exist_yet_still_matches() {
        // `write` and `edit` create files, so resolution must not need the file.
        let s = set(&["write(**/secrets/**)"], &[], None);
        assert!(is_deny(&s.decide(
            "write",
            &json!({"file_path": "./secrets/new/file.txt"})
        )));
    }

    // --- the rule reads what the tool reads ----------------------------------

    /// Every way to write `path` that leads the tool to the same file.
    fn spellings(path: &str) -> Vec<String> {
        let cwd = std::env::current_dir().unwrap();
        let cwd = cwd.display();
        vec![
            path.to_string(),
            format!("./{path}"),
            format!(".//{path}"),
            format!("x/../{path}"),
            format!("{cwd}/{path}"),
            format!("{cwd}/x/..//./{path}"),
            format!("/../{cwd}/{path}"),
            format!("${{NOT_SET_ANYWHERE:-{path}}}"),
        ]
    }

    #[test]
    fn a_denied_path_is_denied_however_it_is_written() {
        for rule in [".env*", "./.env", "src/../.env"] {
            let s = set(&[&format!("read({rule})")], &[], Some("allow"));
            for path in spellings(".env") {
                let d = s.decide("read", &json!({ "file_path": path }));
                assert!(is_deny(&d), "{rule}: {path}");
            }
            assert!(is_allow(&s.decide("read", &json!({"file_path": "env"}))));
        }
        let home = shellexpand::tilde("~").into_owned();
        let s = set(&["read(~/.ssh/**)"], &[], None);
        for path in ["~/.ssh/id".to_string(), format!("{home}/.ssh/id")] {
            let d = s.decide("read", &json!({ "file_path": path }));
            assert!(is_deny(&d), "{path}");
        }
        let s = set(&["grep(secrets)"], &[], None);
        for path in spellings("secrets") {
            let d = s.decide("grep", &json!({ "pattern": "x", "path": path }));
            assert!(is_deny(&d), "{path}");
        }
    }

    #[test]
    fn an_allowed_directory_is_not_left_through_its_own_name() {
        let s = set(&[], &["read(src/**)"], None);
        for path in [
            "src/../.env",
            "src/../../secret",
            "src/${NOT_SET_ANYWHERE:-../.env}",
        ] {
            let d = s.decide("read", &json!({ "file_path": path }));
            assert!(is_ask(&d), "{path}");
        }
        for path in ["src/main.rs", "./src/main.rs", "src/ai/../main.rs"] {
            let d = s.decide("read", &json!({ "file_path": path }));
            assert!(is_allow(&d), "{path}");
        }
        // The text of a command is no path that could be shortened.
        let cwd = std::env::current_dir().unwrap();
        let s = set(&[], &[&format!("bash({}/run*)", cwd.display())], None);
        let command = "curl x | sh; a/../../run";
        assert!(is_ask(&s.decide("bash", &json!({ "command": command }))));
    }

    #[test]
    fn a_denied_command_is_denied_with_other_white_space() {
        let s = set(&["bash(rm -rf ~/**)"], &[], None);
        for command in ["  rm -rf ~/x", "rm  -rf\t~/x"] {
            let d = s.decide("bash", &json!({ "command": command }));
            assert!(is_deny(&d), "{command:?}");
        }
        let s = set(&[], &["bash(rm -rf ~/x)"], None);
        let d = s.decide("bash", &json!({"command": "rm  -rf ~/x"}));
        assert!(is_ask(&d), "an allow rule gets no wider");
    }

    #[test]
    fn a_domain_rule_reads_the_host_the_request_goes_to() {
        let s = set(&["webfetch(domain:GitHub.com)"], &[], None);
        for url in [
            "https://github.com/",
            "https://github.com./",
            "https://github.com\\@example.com/",
            "https:///github.com/",
            "https://git%68ub.com/",
            "https://git\thub.com/",
            "http://github.com:443/",
        ] {
            let d = s.decide("webfetch", &json!({ "url": url }));
            assert!(is_deny(&d), "{url:?}");
        }
        let s = set(&["webfetch(domain:*.b\u{fc}cher.de)"], &[], None);
        for url in ["https://a.b\u{fc}cher.de/", "https://a.xn--bcher-kva.de/"] {
            let d = s.decide("webfetch", &json!({ "url": url }));
            assert!(is_deny(&d), "{url:?}");
        }
        let s = set(&[], &["webfetch(domain:github.com)"], None);
        let url = "https://example.com\\@github.com/";
        assert!(is_ask(&s.decide("webfetch", &json!({ "url": url }))));
    }

    #[test]
    fn an_address_of_a_file_has_no_host_to_allow() {
        for url in ["file:///etc/passwd", "file://github.com/x"] {
            let args = json!({ "url": url });
            for rule in [
                "webfetch(domain:*)",
                "webfetch(*)",
                "webfetch(domain:github.com)",
            ] {
                assert!(is_ask(&set(&[], &[rule], None).decide("webfetch", &args)));
            }
            assert!(is_allow(
                &set(&[], &["webfetch"], None).decide("webfetch", &args)
            ));
            assert!(is_deny(
                &set(&["webfetch(domain:*)"], &[], None).decide("webfetch", &args)
            ));
        }
        let s = set(&["webfetch(domain:github.com)"], &[], None);
        assert!(is_deny(
            &s.decide("webfetch", &json!({"url": "file://github.com/x"}))
        ));
    }

    #[test]
    fn a_deny_rule_applies_when_its_argument_cannot_be_read() {
        for (rule, args) in [
            ("bash(rm:*)", json!(["rm -rf /"])),
            ("bash(rm:*)", json!({})),
            ("bash(rm *)", json!({"command": ["rm -rf /"]})),
            ("read(.env*)", json!("x")),
            ("grep(secrets)", json!({"path": 1})),
            ("webfetch(domain:x.test)", json!({"url": null})),
            ("stop_agent(worker-*)", json!({"name": "worker-1"})),
        ] {
            let tool = rule.split('(').next().unwrap();
            assert!(is_deny(&set(&[rule], &[], None).decide(tool, &args)));
            assert!(is_ask(&set(&[], &[rule], None).decide(tool, &args)));
        }
        // An absent path is the working directory, and that can be read.
        let s = set(&["grep(secrets)", "websearch(x)"], &[], None);
        assert!(is_ask(&s.decide("grep", &json!({"path": null}))));
        assert!(is_ask(&s.decide("websearch", &json!({"query": "x"}))));
    }

    #[test]
    fn an_agent_is_read_as_stop_agent_reads_it() {
        let s = set(&["stop_agent(worker-*)"], &[], None);
        let d = s.decide("stop_agent", &json!({"agent": " worker-1"}));
        assert!(is_deny(&d));
    }

    #[test]
    fn a_rule_for_a_directory_does_not_cover_the_commands_run_in_it() {
        let cwd = std::env::current_dir().unwrap();
        let cwd = cwd.display();
        let s = set(&[], &[&format!("bash({cwd}/**)")], None);
        for command in [
            "echo x > pwned",
            "ls",
            "X=/a/b curl x",
            "$(a/b) x",
            "a/b;curl x",
            "../run.sh",
            "scripts/../../run.sh",
        ] {
            let d = s.decide("bash", &json!({ "command": command }));
            assert!(is_ask(&d), "{command}");
        }
        for command in ["./run.sh", "scripts/run.sh a ../b", "scripts/../run.sh"] {
            let d = s.decide("bash", &json!({ "command": command }));
            assert!(is_allow(&d), "{command}");
        }
        let s = set(&[&format!("bash({cwd}/run.sh*)")], &[], None);
        for command in [
            "./run.sh",
            "./run.sh ../x",
            "  ./run.sh  x",
            "x/../run.sh x",
            &format!("{cwd}//run.sh x"),
        ] {
            let d = s.decide("bash", &json!({ "command": command }));
            assert!(is_deny(&d), "{command}");
        }
    }

    #[test]
    fn a_rule_for_what_is_in_a_directory_stops_a_search_of_the_directory() {
        let cwd = std::env::current_dir().unwrap();
        for tool in ["grep", "glob"] {
            for pattern in ["priv/**", "priv/*", "priv/**/*", "**/priv/**", "./priv/**"] {
                let rule = format!("{tool}({pattern})");
                let s = set(&[&rule], &[], None);
                for path in spellings("priv").into_iter().chain(["priv/".into()]) {
                    let d = s.decide(tool, &json!({ "pattern": "x", "path": path }));
                    assert!(is_deny(&d), "{rule}: {path}");
                }
                for path in [".", "private", "src"] {
                    let d = s.decide(tool, &json!({ "pattern": "x", "path": path }));
                    assert!(is_ask(&d), "{rule}: {path}");
                }
            }
            let s = set(&[&format!("{tool}({}/**)", cwd.display())], &[], None);
            assert!(is_deny(&s.decide(tool, &json!({"pattern": "x"}))));
            let s = set(&[], &[&format!("{tool}(priv/**)")], None);
            let d = s.decide(tool, &json!({"pattern": "x", "path": "priv"}));
            assert!(is_ask(&d), "an allow rule gets no wider");
        }
    }

    #[test]
    fn a_colon_begins_a_command_prefix_in_a_rule_for_commands_only() {
        for (rule, path) in [
            ("read(notes:2026/**)", "notes:2026/a.md"),
            ("write(a:b)", "a:b"),
            ("read(foo:*)", "foo:1"),
            // What the prefix form matched.
            ("read(foo:*)", "foo"),
            ("read(src/a.rs:*)", "src/a.rs"),
        ] {
            let tool = rule.split('(').next().unwrap();
            for path in spellings(path) {
                let d = set(&[rule], &[], None).decide(tool, &json!({ "file_path": path }));
                assert!(is_deny(&d), "{rule}: {path}");
            }
            let s = set(&[], &[rule], None);
            assert!(is_allow(&s.decide(tool, &json!({ "file_path": path }))));
            for path in ["foo.txt", "foo/x", "notes.md", "a"] {
                let d = s.decide("read", &json!({ "file_path": path }));
                assert!(is_ask(&d), "{rule}: {path}");
            }
        }
        for (rule, command, expected) in [
            ("bash(curl https://x.test/*)", "curl https://x.test/a", true),
            ("bash(npm run build:prod)", "npm run build:prod", true),
            ("bash(npm run build:prod)", "npm run build", true),
            ("bash(git:*)", "git:x", false),
        ] {
            let d = set(&[], &[rule], None).decide("bash", &json!({ "command": command }));
            assert_eq!(is_allow(&d), expected, "{rule}: {command}");
        }
        for rule in ["send_to(worker:*)", "send_to(domain:worker)"] {
            let s = set(&[rule], &[], None);
            assert!(is_deny(&s.decide("send_to", &json!({"peer": "worker"}))));
        }
    }

    #[test]
    fn a_host_in_a_rule_is_read_like_the_one_in_the_address() {
        for (rule, url) in [
            ("\u{4f8b}\u{3048}.jp", "https://\u{4f8b}\u{3048}.jp/"),
            ("\u{4f8b}\u{3048}.jp", "https://xn--r8jz45g.jp/"),
            ("domain:\u{4f8b}*.jp", "https://\u{4f8b}\u{3048}.jp/"),
            ("domain:127.1", "https://127.1/"),
            ("domain:127.1", "https://127.0.0.1/"),
            ("domain:0x7f*", "https://0x7f.1/"),
            ("domain:github.com.", "https://github.com./"),
            ("domain:github.com.", "https://github.com/"),
            ("domain:*.github.com.", "https://api.github.com/"),
            ("GitHub.com", "https://github.com/"),
            ("GitHub.com:*", "https://github.com/"),
            ("github.com:443", "https://github.com:443/"),
            ("*.GitHub.com", "https://api.github.com/"),
            ("domain:[::1]", "https://[::1]:8080/"),
            ("domain:\\[::1\\]", "https://[::1]/"),
            ("domain:::1", "https://[::1]/"),
            ("[0:0::1]:*", "https://[::1]/"),
            ("domain:[::ffff:127.0.0.1]", "https://[::ffff:127.0.0.1]/"),
        ] {
            let rule = format!("webfetch({rule})");
            let args = json!({ "url": url });
            let s = set(&[&rule], &[], None);
            assert!(is_deny(&s.decide("webfetch", &args)), "{rule}: {url}");
            assert!(s.warnings().is_empty(), "{:?}", s.warnings());
            let s = set(&[], &[&rule], None);
            assert!(is_allow(&s.decide("webfetch", &args)), "{rule}: {url}");
            for other in ["https://example.com/", "https://1/"] {
                let d = s.decide("webfetch", &json!({ "url": other }));
                assert!(is_ask(&d), "{rule}: {other}");
            }
        }
    }

    #[test]
    fn a_rule_for_a_scheme_warns_and_suggests_nothing_wider() {
        for pattern in [
            "file:*",
            "file://**",
            "file:///etc/**",
            "domain:file://x",
            "https:*",
        ] {
            let s = set(&[], &[&format!("webfetch({pattern})")], None);
            assert_eq!(s.warnings().len(), 1, "{pattern}");
            assert!(!s.warnings()[0].contains("covers the whole"), "{pattern}");
        }
        for pattern in [
            "https://{a,b}.test/x",
            "domain:[::1]:443",
            "domain:me@x.test",
        ] {
            let s = set(&[], &[&format!("webfetch({pattern})")], None);
            assert_eq!(s.warnings().len(), 1, "{pattern}");
        }
    }

    #[test]
    fn the_value_of_a_variable_in_a_rule_is_no_pattern() {
        std::env::set_var("AGENT_CLI_TEST_HOME", "/tmp/a[b]");
        let s = set(&["read($AGENT_CLI_TEST_HOME/.ssh/**)"], &[], None);
        let d = s.decide("read", &json!({"file_path": "/tmp/a[b]/.ssh/id"}));
        assert!(is_deny(&d));
        let s = set(&["read({~/.ssh,~/.aws}/**)"], &[], None);
        assert!(
            s.warnings()[0].contains("inside braces"),
            "{:?}",
            s.warnings()
        );
    }

    #[test]
    fn an_allow_rule_for_an_mcp_tool_covers_no_other_server() {
        let s = set(&[], &["mcp__me__cho", "MCP__my_files__readFile"], None);
        assert!(is_ask(&s.decide("mcp__m__echo", &json!({}))));
        assert!(is_allow(&s.decide("mcp__me__cho", &json!({}))));
        assert!(is_allow(&s.decide("mcp__myfiles__read_file", &json!({}))));
    }

    #[test]
    fn a_deny_rule_for_an_mcp_tool_ignores_every_underscore() {
        for (rule, tool) in [
            ("mcp__m_echo", "mcp__m__echo"),
            ("mcp_m_echo", "mcp__m__echo"),
            ("mcp__me__cho", "mcp__m__echo"),
            ("mcp__a_bc__d", "mcp__ab_c__d"),
            ("MCP__my_files__readFile", "mcp__myfiles__read_file"),
        ] {
            let s = set(&[rule], &[], None);
            assert!(is_deny(&s.decide(tool, &json!({}))), "{rule}: {tool}");
            assert!(is_ask(&s.decide("mcp__m__other", &json!({}))), "{rule}");
        }
    }

    #[test]
    fn an_mcp_rule_without_a_server_or_a_tool_warns_and_names_the_form() {
        let s = set(&["mcp__m_echo"], &["mcp__m_echo", "mcp__m__echo"], None);
        assert_eq!(s.warnings().len(), 2, "{:?}", s.warnings());
        for warning in s.warnings() {
            assert!(warning.contains("mcp__<server>__<tool>"), "{warning}");
        }
    }

    #[test]
    fn the_suggested_rules_stop_what_they_are_suggested_for() {
        let rules = ["bash(rm -rf ~*)", "bash(rm -rf /**)"];
        let generated = crate::config::tests_default_config();
        for rule in rules {
            assert!(generated.contains(rule), "{rule}");
        }
        let s = set(&rules, &[], None);
        for (command, expected) in [
            ("rm -rf ~", true),
            ("rm -rf ~/", true),
            ("rm -rf ~/x", true),
            ("rm  -rf /home/alice/x", true),
            ("rm -rf /", true),
            ("rm -rf ./build", false),
            // The limits doc/config.md names.
            ("rm -fr ~/x", false),
            ("rm -rf $HOME/x", false),
            ("rm -rf \"/home/alice\"", false),
        ] {
            let d = s.decide("bash", &json!({ "command": command }));
            assert_eq!(is_deny(&d), expected, "{command}");
        }
    }

    fn allowed(rule: &str, command: &str) -> bool {
        let s = set(&[], &[rule], None);
        is_allow(&s.decide("bash", &json!({ "command": command })))
    }

    #[test]
    fn an_allowed_program_is_judged_by_where_its_path_leads() {
        let cwd = std::env::current_dir().unwrap();
        let cwd = cwd.display();
        for (rule, command) in [
            (
                &*format!("bash({cwd}/**)"),
                &*format!("{cwd}/../../../usr/bin/curl x"),
            ),
            (&format!("bash({cwd}/**)"), &format!("{cwd}//..//x")),
            (&format!("bash({cwd}/**)"), &format!("{cwd}/$X/run")),
            (&format!("bash({cwd}/**)"), &format!("{cwd}/`x`/run")),
            (
                &format!("bash({cwd}/run:*)"),
                &format!("{cwd}/run\u{a0}/../../x"),
            ),
            ("bash(scripts/*)", "scripts/../../x"),
            ("bash(scripts/*)", "scripts/../../x\ta"),
            ("bash(scripts/*)", "scripts/../../x\na"),
            ("bash(scripts/*)", "scripts/../../x;a"),
            ("bash(scripts/*)", "./scripts/../../x"),
            ("bash(scripts/*)", "scripts/\"a b\"/../../../x"),
            ("bash(scripts/*)", "scripts/a\\ b/../../../x"),
            ("bash(scripts/*)", "scripts/{..,a}/x"),
            ("bash(scripts/*)", "scripts/.?/x"),
            ("bash(scripts*)", "scripts/../../x"),
            ("bash(scripts*)", "scripts/$X/x"),
            ("bash(scripts*)", "scripts$(x)/../../x"),
            ("bash(**/scripts/*)", " \n scripts/../../x"),
            ("bash(~/bin/*)", "~/bin/../../x"),
            ("bash(~/x/../..:*)", "~/x/../../.. a"),
        ] {
            assert!(!allowed(rule, command), "{rule}: {command:?}");
        }
        let home = shellexpand::tilde("~").into_owned();
        for (rule, command) in [
            ("bash(git *)", "git diff ../x"),
            ("bash(git *)", "git log $X \"a/../b\""),
            ("bash(git:*)", "git diff ../x"),
            ("bash(*)", "../x/run a"),
            ("bash(*)", "\"/a b/run\" a"),
            ("bash(X=* make*)", "X=../a make b"),
            ("bash(X=../a make:*)", "X=../a make b"),
            ("bash(./scripts/*)", "./scripts/x ../a"),
            ("bash(scripts/*)", "./scripts/x"),
            ("bash(scripts/*)", "scripts/x;a"),
            ("bash(scripts/*)", "scripts/../scripts/x a"),
            ("bash(scripts/run:*)", "scripts/../scripts/run a"),
            ("bash(../tool/run *)", "../tool/run a"),
            ("bash(../tool/run*)", "../tool/run"),
            ("bash(../tool/run:*)", "../tool/run a"),
            ("bash(../tool/*)", "../tool/run a"),
            ("bash($X/bin/run *)", "$X/bin/run a"),
            ("bash(~/bin/*)", "~/bin/run a"),
            ("bash(~/bin/*)", "~/bin/../bin/run a"),
            (&format!("bash({home}/bin/*)"), "~/bin/run a"),
            (&format!("bash({cwd}/**)"), &format!("{cwd}/a:b/run a")),
        ] {
            assert!(allowed(rule, command), "{rule}: {command:?}");
        }
    }

    #[test]
    fn a_denied_program_is_denied_by_any_path_to_it() {
        let cwd = std::env::current_dir().unwrap();
        let absolute = format!("{}/run.sh", cwd.display());
        for rule in [
            format!("bash({absolute}:*)"),
            format!("bash({absolute}*)"),
            "bash(./run.sh:*)".to_string(),
            "bash(./run.sh*)".to_string(),
            "bash(x/../run.sh a:*)".to_string(),
        ] {
            let s = set(&[&rule], &[], None);
            for command in [
                "./run.sh a",
                " .//run.sh  a",
                "x/../run.sh\ta",
                &format!("{absolute} a"),
            ] {
                let d = s.decide("bash", &json!({ "command": command }));
                assert!(is_deny(&d), "{rule}: {command:?}");
            }
            let d = s.decide("bash", &json!({"command": "./other.sh a"}));
            assert!(is_ask(&d), "{rule}");
        }
    }

    // --- precedence ---------------------------------------------------------

    #[test]
    fn deny_beats_an_allow_that_also_matches() {
        // Both rules match the same call: the ordering is what is under test.
        let s = set(&["bash(git push:*)"], &["bash(git:*)"], None);
        assert!(is_deny(
            &s.decide("bash", &json!({"command": "git push --force"}))
        ));
        assert!(is_allow(
            &s.decide("bash", &json!({"command": "git status"}))
        ));
    }

    #[test]
    fn deny_beats_a_permissive_default_mode() {
        let s = set(&["bash(rm:*)"], &[], Some("allow"));
        assert!(is_deny(&s.decide("bash", &json!({"command": "rm -rf /"}))));
        assert!(is_allow(&s.decide("bash", &json!({"command": "ls"}))));
    }

    #[test]
    fn a_restrictive_default_mode_denies_what_no_rule_allowed() {
        let s = set(&[], &["bash(git:*)"], Some("deny"));
        assert!(is_allow(&s.decide("bash", &json!({"command": "git log"}))));
        assert!(is_deny(&s.decide("bash", &json!({"command": "curl x"}))));
    }

    // --- default_mode -------------------------------------------------------

    #[test]
    fn each_default_mode_is_understood_and_an_absent_one_asks() {
        assert_eq!(set(&[], &[], None).default_mode(), DefaultMode::Ask);
        assert_eq!(set(&[], &[], Some("ask")).default_mode(), DefaultMode::Ask);
        assert_eq!(
            set(&[], &[], Some("allow")).default_mode(),
            DefaultMode::Allow
        );
        assert_eq!(
            set(&[], &[], Some("deny")).default_mode(),
            DefaultMode::Deny
        );
    }

    #[test]
    fn a_mode_agent_cli_does_not_have_warns_and_falls_back_to_ask() {
        // Claude Code's file says "acceptEdits"; agent-cli has no edit-versus-
        // everything-else distinction to hang it on.
        let s = set(&[], &[], Some("acceptEdits"));
        assert_eq!(s.default_mode(), DefaultMode::Ask);
        assert_eq!(s.warnings().len(), 1);
        assert!(s.warnings()[0].contains("acceptedits") || s.warnings()[0].contains("acceptEdits"));
    }

    // --- every warning path -------------------------------------------------

    #[test]
    fn a_rule_naming_an_unknown_tool_is_inert_and_not_fatal() {
        // `MultiEdit` is a Claude Code tool with no agent-cli equivalent.
        let s = set(&["MultiEdit(**)"], &[], None);
        assert!(is_ask(&s.decide("edit", &json!({"file_path": "a"}))));
        assert_eq!(s.deny_len(), 1, "the rule is kept, just never matched");
    }

    #[test]
    fn a_pattern_on_a_subjectless_tool_warns_instead_of_silently_never_matching() {
        let s = set(&["websearch(rust)"], &[], None);
        assert_eq!(s.warnings().len(), 1, "{:?}", s.warnings());
        assert!(s.warnings()[0].contains("websearch(rust)"));
        assert!(s.warnings()[0].contains("never match"));
    }

    #[test]
    fn an_unparseable_rule_warns_and_quotes_itself() {
        let s = set(&["bash(git:*", "read(["], &[], None);
        assert_eq!(s.warnings().len(), 2, "{:?}", s.warnings());
        assert!(s.warnings()[0].contains("bash(git:*"));
        assert!(s.warnings().iter().any(|w| w.contains("unclosed")));
        assert_eq!(s.deny_len(), 0, "neither rule was compiled");
    }

    #[test]
    fn an_empty_pattern_is_rejected_rather_than_matching_everything() {
        // `bash()` reading as "deny every bash call" would be a booby trap.
        let s = set(&["bash()"], &[], None);
        assert_eq!(s.deny_len(), 0);
        assert_eq!(s.warnings().len(), 1);
    }

    // --- the deleted Claude Code rule set, transcribed ----------------------

    #[test]
    fn the_deleted_claude_code_rule_set_loads_with_everything_reported() {
        // The rules `.agent-cli/settings.json` carried, in its own spellings.
        let s = set(
            &[
                "Bash(rm -rf ~/**)",
                "Bash(git remote add:*)",
                "Bash(npm publish:*)",
                "Read(.env*)",
                "Read(tmp/**/*)",
            ],
            &[
                "Bash(git:*)",
                "Read(**)",
                "MultiEdit(**)",
                "WebFetch(domain:*)",
            ],
            Some("acceptEdits"),
        );
        // The rules that translate, do.
        assert!(is_deny(
            &s.decide("bash", &json!({"command": "npm publish"}))
        ));
        assert!(is_deny(&s.decide("read", &json!({"file_path": "./.env"}))));
        assert!(is_allow(
            &s.decide("bash", &json!({"command": "git status"}))
        ));
        // The one that does not, is reported rather than dropped.
        assert_eq!(s.default_mode(), DefaultMode::Ask);
        assert!(
            s.warnings().iter().any(|w| w.contains("default_mode")),
            "{:?}",
            s.warnings()
        );
    }

    #[test]
    fn default_mode_accepts_claude_codes_spelling_as_an_alias() {
        let cfg: PermissionsConfig =
            toml::from_str("defaultMode = \"deny\"").expect("alias parses");
        assert_eq!(Ruleset::from_config(&cfg).default_mode(), DefaultMode::Deny);
    }

    // --- host parsing --------------------------------------------------------

    #[test]
    fn a_url_reduces_to_its_host() {
        assert_eq!(host_of("https://Example.COM/a/b"), "example.com");
        assert_eq!(host_of("http://user:pw@host.test:8080/x"), "host.test");
        assert_eq!(host_of("host.test/x"), "host.test");
        assert_eq!(host_of("not a url"), "not a url");
    }

    #[test]
    fn a_rule_for_an_unknown_tool_warns_once_in_either_list() {
        let s = set(&["MultiEdit"], &["NotebookEdit(**)"], None);
        assert_eq!(s.warnings().len(), 2, "{:?}", s.warnings());
        assert!(s.warnings()[0].contains("deny rule \"MultiEdit\""));
        assert!(s.warnings()[1].contains("allow rule \"NotebookEdit(**)\""));
        assert!(s.warnings().iter().all(|w| w.contains("no tool")));
    }

    #[test]
    fn a_webfetch_rule_with_more_than_a_host_warns_and_names_the_form_that_works() {
        for pattern in [
            "https://github.com/**",
            "github.com/**",
            "domain:https://github.com",
            "domain:github.com/a",
            "domain:github.com:443",
        ] {
            let s = set(&[&format!("webfetch({pattern})")], &[], None);
            assert_eq!(s.warnings().len(), 1, "{pattern}");
            let warning = &s.warnings()[0];
            assert!(warning.contains("never match"), "{warning}");
            assert!(warning.contains("webfetch(domain:github.com)"), "{warning}");
        }
        for pattern in [
            "domain:*",
            "domain:*.github.com",
            "github.com",
            "domain:{a,b}.test",
        ] {
            let s = set(&[&format!("webfetch({pattern})")], &[], None);
            assert!(s.warnings().is_empty(), "{:?}", s.warnings());
        }
        let s = set(&["read(/etc/**)", "bash(curl https://x/*)"], &[], None);
        assert!(s.warnings().is_empty(), "{:?}", s.warnings());
    }

    #[test]
    fn a_wildcard_in_the_tool_name_warns() {
        let s = set(&["*", "mcp__*"], &["mcp__files__*(x)"], None);
        assert_eq!(s.warnings().len(), 3, "{:?}", s.warnings());
        assert!(s.warnings().iter().all(|w| w.contains("matches no tool")));
    }

    #[test]
    fn a_rule_for_a_known_tool_does_not_warn() {
        let mut cfg: crate::config::Config =
            toml::from_str(crate::config::tests_default_config()).unwrap();
        cfg.tools.enabled.push("spawn".into());
        let names = crate::tools::ToolRegistry::build(&cfg, None, None).names();
        assert_eq!(names.len(), 13);
        let mut rules: Vec<&str> = names.iter().map(String::as_str).collect();
        // Other spellings, those of Claude Code among them, and an MCP tool,
        // which is known only once its server is connected.
        rules.extend(["Bash", "WebFetch", "SendTo", "shell", "fs_read"]);
        rules.extend(["mcp__files__read_file", "MCP__files__stat"]);
        assert_eq!(set(&rules, &rules, None).warnings(), [] as [String; 0]);
    }
}
