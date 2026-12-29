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
#[path = "../tests/unit/permissions.rs"]
mod tests;
