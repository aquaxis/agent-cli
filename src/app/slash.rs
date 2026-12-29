use super::*;

use futures::future::BoxFuture;

mod help;

use self::help::print_help;

/// Where a command's messages to the agent go. The line loop waits on the
/// agent's own bounded channel; the raw loop may not wait on anything, so it
/// hands them to the relay's unbounded one.
pub(super) trait AgentOutlet {
    async fn deliver(&self, input: AgentInput) -> std::result::Result<(), String>;
}

impl AgentOutlet for mpsc::Sender<AgentInput> {
    async fn deliver(&self, input: AgentInput) -> std::result::Result<(), String> {
        self.send(input).await.map_err(|e| e.to_string())
    }
}

impl AgentOutlet for mpsc::UnboundedSender<AgentInput> {
    async fn deliver(&self, input: AgentInput) -> std::result::Result<(), String> {
        self.send(input).map_err(|e| e.to_string())
    }
}

/// The one message a command that had to wait for something ends with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Report {
    pub(super) failed: bool,
    pub(super) text: String,
}

impl Report {
    pub(super) fn done(text: impl Into<String>) -> Self {
        Self {
            failed: false,
            text: text.into(),
        }
    }

    pub(super) fn failed(text: impl Into<String>) -> Self {
        Self {
            failed: true,
            text: text.into(),
        }
    }

    pub(super) fn print(&self, raw_mode: bool) {
        if self.failed {
            raw_eprintln(raw_mode, &self.text);
        } else {
            raw_println(raw_mode, &self.text);
        }
    }
}

/// The waiting part of a command, not started yet. The raw loop runs it on a
/// task of its own and prints the [`Report`] when it arrives.
pub(super) struct BackgroundCommand(pub(super) BoxFuture<'static, Report>);

impl std::fmt::Debug for BackgroundCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BackgroundCommand")
    }
}

/// Finish a command that has to wait. In raw mode the work is handed to the
/// caller, because the loop that would wait here is the one that reads the
/// keys. Elsewhere there are no keys to read, so it is simply awaited.
async fn wait_or_defer(
    raw_mode: bool,
    work: impl std::future::Future<Output = Report> + Send + 'static,
) -> CommandResult {
    if raw_mode {
        return CommandResult::Background(BackgroundCommand(Box::pin(work)));
    }
    work.await.print(raw_mode);
    CommandResult::Continue
}

/// Outcome of `handle_repl_command` (custom-command support).
///
/// - `Continue`: command completed (or unknown); redraw the prompt (existing behavior).
/// - `SubmittedPrompt`: a custom command sent a `UserPrompt` to the agent; the
///   caller must drain stale idle notifications and enter `PromptState::Pending`
///   (same as a normal user prompt).
/// - `Quit`: terminate the REPL (`/quit`, `/exit`).
/// - `SpawnedAsk`: a `/send --ask` was handed to a background runner; the
///   caller stores it and lets a dedicated select arm print the outcome, so
///   the loop keeps taking keys while the reply is unpaid on its way.
/// - `Background`: raw mode only — the rest of the command waits for another
///   process; the caller runs it off the loop and prints its report.
#[derive(Debug)]
pub(super) enum CommandResult {
    Continue,
    SubmittedPrompt,
    Quit,
    SpawnedAsk(crate::tools::send_to::PeerAsk),
    Background(BackgroundCommand),
}

/// `/auto [on|off|status]` handler.
pub(super) fn handle_auto_command(arg: &str, state: &Arc<ReplState>, raw_mode: bool) {
    let arg = arg.trim().to_ascii_lowercase();
    match arg.as_str() {
        "on" | "true" | "1" => {
            state.auto_approve.store(true, Ordering::SeqCst);
            let msg = "[auto] tool approval: on (skipping y/N prompts)";
            raw_println(raw_mode, &state.theme.out(Role::Info, msg));
        }
        "off" | "false" | "0" => {
            state.auto_approve.store(false, Ordering::SeqCst);
            let msg = "[auto] tool approval: off (will ask y/N for each tool call)";
            raw_println(raw_mode, &state.theme.out(Role::Info, msg));
        }
        "" | "status" => {
            let cur = if state.auto_approve.load(Ordering::SeqCst) {
                "on"
            } else {
                "off"
            };
            let msg = format!("[auto] tool approval: {cur}");
            raw_println(raw_mode, &state.theme.out(Role::Info, &msg));
        }
        other => {
            let msg = format!("usage: /auto [on|off|status]  (got: {other})");
            raw_eprintln(raw_mode, &state.theme.err(Role::Info, &msg));
        }
    }
}

/// Print, once at startup, everything the `[permissions]` section said that
/// could not be honoured.
///
/// A rule that silently does nothing is the failure this whole feature exists
/// to end, so these are never swallowed — not even the ones that are merely
/// inert.
pub(super) fn report_permission_warnings(rules: &crate::permissions::Ruleset, theme: &Theme) {
    for warning in rules.warnings() {
        eprintln!(
            "{}",
            theme.err(Role::Info, &format!("[permissions] {warning}"))
        );
        tracing::warn!(target: "permissions", "{warning}");
    }
}

/// `/permissions` — the config files, the merged rules, and what happens
/// to a call none of them matched.
pub(super) fn handle_permissions_command(state: &Arc<ReplState>, raw_mode: bool) {
    let rules = &state.permissions;
    let theme = &state.theme;
    let mut out = String::new();

    for (i, path) in state.config_source.layers.iter().enumerate() {
        let rank = if i + 1 == state.config_source.layers.len() {
            "config"
        } else {
            "base  "
        };
        let state_note = if path.exists() { "" } else { "  (absent)" };
        out.push_str(&format!("  {rank}: {}{state_note}\n", path.display()));
    }

    if rules.is_empty() {
        out.push_str(
            "  no rules configured — every tool call goes to the y/N prompt\n  \
             (add a [permissions] section to config.toml)\n",
        );
    } else {
        out.push_str(&format!("  deny ({}):\n", rules.deny_len()));
        for rule in rules.deny_rules() {
            out.push_str(&format!("    {}\n", rule.raw));
        }
        out.push_str(&format!("  allow ({}):\n", rules.allow_len()));
        for rule in rules.allow_rules() {
            out.push_str(&format!("    {}\n", rule.raw));
        }
        out.push_str(&format!("  default_mode: {}\n", rules.default_mode()));
        out.push_str("  a deny outranks an allow, the default mode, and /auto on\n");
    }
    if state.team.is_some() {
        out.push_str("  these rules decide for the sub-agents too\n");
    }
    for warning in rules.warnings() {
        out.push_str(&format!("  warning: {warning}\n"));
    }

    raw_println(
        raw_mode,
        &theme.out(Role::Info, &format!("[permissions]\n{}", out.trim_end())),
    );
}

/// Built-in REPL slash command names (the `match cmd` arms in
/// `handle_repl_command`). Used for live candidate suggestions.
pub(super) const BUILTIN_COMMANDS: &[&str] = &[
    "quit",
    "exit",
    "help",
    "auto",
    "permissions",
    "clear",
    "reset",
    "history",
    "list",
    "send",
    "spawn",
    "background",
    "bg",
    "stop",
    "tools",
    "persona",
    "reload-persona",
    "peer",
    "cancel",
    "commands",
    "reload-commands",
];

/// Return command names (without `/`) that start with `prefix`, built-in names
/// first (in declaration order) then custom names (sorted), deduplicated. A
/// custom command that collides with a built-in is dropped (built-ins take
/// precedence). An empty `prefix` matches all.
pub(super) fn slash_candidates(prefix: &str, custom_names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for b in BUILTIN_COMMANDS {
        if b.starts_with(prefix) {
            out.push((*b).to_string());
        }
    }
    let builtin_set: std::collections::HashSet<&str> = BUILTIN_COMMANDS.iter().copied().collect();
    let mut customs: Vec<String> = custom_names
        .iter()
        .filter(|c| c.starts_with(prefix) && !builtin_set.contains(c.as_str()))
        .cloned()
        .collect();
    customs.sort();
    out.extend(customs);
    out
}

/// Build the single-line suggestion string shown below the prompt when the
/// user is typing a `/<name>` command (no space yet). Returns `None` when
/// there is nothing useful to suggest (no match, or the typed text is already
/// the sole exact match).
pub(super) fn command_suggestion(prefix: &str, custom_names: &[String]) -> Option<String> {
    let cands = slash_candidates(prefix, custom_names);
    if cands.is_empty() {
        return None;
    }
    if cands.len() == 1 && cands[0] == prefix {
        return None;
    }
    let display = cands
        .iter()
        .map(|c| format!("/{}", c))
        .collect::<Vec<_>>()
        .join("  ");
    Some(display)
}

/// Compute the live command suggestion for the current input line. Returns
/// `None` unless the line starts with `/` and has no space (i.e. the user is
/// still typing the command name).
pub(super) async fn current_suggestion(state: &Arc<ReplState>, line: &str) -> Option<String> {
    let after = line.strip_prefix('/')?;
    if after.contains(' ') {
        return None;
    }
    let customs: Vec<String> = state
        .commands
        .read()
        .await
        .iter()
        .map(|c| c.name.clone())
        .collect();
    command_suggestion(after, &customs)
}

/// Longest prefix shared by every candidate. Empty when the list is empty or
/// the candidates diverge at the first character.
pub(super) fn longest_common_prefix(cands: &[String]) -> String {
    let Some(first) = cands.first() else {
        return String::new();
    };
    let mut end = first.len();
    for c in &cands[1..] {
        let mut common = 0;
        for ((i, a), (_, b)) in first.char_indices().zip(c.char_indices()) {
            if a != b {
                break;
            }
            common = i + a.len_utf8();
        }
        end = end.min(common);
    }
    first[..end].to_string()
}

/// Tab completion for the slash-command being typed. Returns the replacement
/// line, or `None` when there is nothing to complete.
///
/// - Exactly one candidate: complete it and append a space, so an argument can
///   be typed straight away (`/sen` → `/send `).
/// - Several candidates: extend as far as they agree (`/re` →
///   `/reload-` for `reload-persona` / `reload-commands`). The candidate list is
///   already on screen above the prompt, so nothing else is printed.
/// - Nothing to add, no match, not a slash command, or an argument already
///   started: `None`, and the keypress is a no-op.
pub(super) fn command_completion(line: &str, custom_names: &[String]) -> Option<String> {
    let prefix = line.strip_prefix('/')?;
    if prefix.contains(' ') {
        return None;
    }
    let cands = slash_candidates(prefix, custom_names);
    match cands.len() {
        0 => None,
        1 => Some(format!("/{} ", cands[0])),
        _ => {
            let lcp = longest_common_prefix(&cands);
            (lcp.len() > prefix.len()).then(|| format!("/{lcp}"))
        }
    }
}

/// Truncate `s` to fit within `max_chars` display columns (command names are
/// ASCII, so char-based truncation is accurate), appending `…` when truncated.
pub(super) fn truncate_suggestion(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// Split what follows the `/` into the command name and its argument.
pub(super) fn split_command(rest: &str) -> (&str, &str) {
    let mut parts = rest.splitn(2, ' ');
    let cmd = parts.next().unwrap_or("").trim();
    let arg = parts.next().unwrap_or("").trim();
    (cmd, arg)
}

/// What a name that is not a built-in resolves to among the custom commands.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CustomMatch {
    /// A command of exactly this name (its index).
    Exact(usize),
    /// The only command whose name starts with it (its index).
    Prefix(usize),
    /// Several commands start with it (their indices).
    Ambiguous(Vec<usize>),
    Unknown,
}

/// Resolve `cmd` against the custom command names: the exact name first, then
/// a prefix that names one command only. Pure, and shared by the dispatch and
/// by the mid-turn classification, so a line cannot be sorted as one thing and
/// run as another.
pub(super) fn match_custom<'a>(cmd: &str, names: impl Iterator<Item = &'a str>) -> CustomMatch {
    let mut prefixed = Vec::new();
    for (i, name) in names.enumerate() {
        if name == cmd {
            return CustomMatch::Exact(i);
        }
        if name.starts_with(cmd) {
            prefixed.push(i);
        }
    }
    match prefixed.len() {
        0 => CustomMatch::Unknown,
        1 => CustomMatch::Prefix(prefixed[0]),
        _ => CustomMatch::Ambiguous(prefixed),
    }
}

pub(super) async fn handle_repl_command(
    rest: &str,
    input_tx: &impl AgentOutlet,
    state: &Arc<ReplState>,
    raw_mode: bool,
) -> CommandResult {
    run_repl_command(rest, input_tx, state, raw_mode, true).await
}

/// [`handle_repl_command`] with the history write as a parameter: a queued
/// line was recorded when it was submitted, so `record` is `false` when it
/// finally runs.
pub(super) async fn run_repl_command(
    rest: &str,
    input_tx: &impl AgentOutlet,
    state: &Arc<ReplState>,
    raw_mode: bool,
    record: bool,
) -> CommandResult {
    let (cmd, arg) = split_command(rest);
    let mut result = CommandResult::Continue;
    match cmd {
        "quit" | "exit" => return CommandResult::Quit,
        "help" => print_help(state, raw_mode).await,
        "auto" => handle_auto_command(arg, state, raw_mode),
        "permissions" => handle_permissions_command(state, raw_mode),
        // The Team carries both out once the prompts before them are done.
        "clear" | "reset" => {
            // Clear conversation history (keep only system prompt).
            if input_tx.deliver(AgentInput::ClearHistory).await.is_err() {
                raw_eprintln(raw_mode, "[error] failed to send clear request");
            }
        }
        "history" => print_history(arg, state, raw_mode).await,
        "list" => list_peers(&state.registry_dir, raw_mode),
        "send" => {
            result = send_to_peer(
                arg,
                &state.registry_dir,
                &state.id,
                state.name.as_deref(),
                raw_mode,
            )
            .await;
        }
        "spawn" => result = spawn_peer(arg, state, raw_mode).await,
        "background" | "bg" => {
            let line = background_answer(state, raw_mode);
            if raw_mode {
                raw_eprintln(true, &state.theme.err(Role::Info, line));
            } else {
                raw_eprintln(false, line);
            }
        }
        "stop" => result = stop_peer_cmd(arg, &state.registry_dir, raw_mode).await,
        "tools" => print_tools(state, raw_mode),
        "persona" => {
            let p = state.persona.read().await;
            print_persona(&p, raw_mode);
        }
        "reload-persona" => reload_persona(state, input_tx, raw_mode).await,
        "peer" => peer_summary(arg, &state.registry_dir, raw_mode),
        "cancel" => {
            // Same signal as `Esc` during a turn: stops an in-flight turn (e.g.
            // one started by a peer prompt) rather than merely asking for it.
            // Raised only while a turn is actually in flight — raised while
            // the agent is idle, the flag would sit un-consumed (nothing is
            // unwinding, and the unwind-end clear never runs) and every later
            // peer prompt would skip until a manual prompt ran.
            // With sub-agents no turn is ever in flight here, and the Team acts
            // on the message.
            raise_cancel_if_turn_in_flight(&state.cancel, &state.turn_in_flight);
            let _ = input_tx.deliver(AgentInput::Cancel).await;
        }
        "commands" => print_custom_commands(state, raw_mode).await,
        "reload-commands" => reload_custom_commands(state, raw_mode).await,
        // Built-in commands take precedence; otherwise it is a custom one.
        _ => {
            let sent = run_custom_command(cmd, arg, input_tx, state, raw_mode, record).await;
            if let Some(result) = sent {
                return result;
            }
        }
    }
    // Record built-in commands in history, except quit/exit.
    if record {
        push_history(state, &command_line(cmd, arg)).await;
    }
    result
}

/// What `/background` says. No turn holds the prompt for it to free.
pub(super) fn background_answer(state: &ReplState, raw_mode: bool) -> &'static str {
    if raw_mode && state.team.is_some() {
        "[background] prompts already run in sub-agents; the prompt is free"
    } else {
        // Without sub-agents lines are read between turns only.
        "[background] nothing to hand over: no turn is running"
    }
}

async fn print_history(arg: &str, state: &Arc<ReplState>, raw_mode: bool) {
    let n: usize = arg.parse().unwrap_or(20);
    let hist = state.history.read().await;
    let total = hist.len();
    let start = total.saturating_sub(n);
    for (i, line) in hist.iter().enumerate().skip(start) {
        // Past input is replayed dimmed, so it stays distinct from the
        // line the user is writing now.
        let entry = format!("{:>4}  {}", i + 1, line);
        raw_println(raw_mode, &state.theme.out(Role::HistoryEntry, &entry));
    }
    if total == 0 {
        raw_println(raw_mode, "(empty)");
    }
}

fn print_tools(state: &Arc<ReplState>, raw_mode: bool) {
    if state.tool_names.is_empty() {
        raw_println(raw_mode, "(no tools enabled)");
    } else {
        raw_println(raw_mode, &format!("tools: {}", state.tool_names.join(", ")));
    }
    if let Some(team) = state.team.as_ref().filter(|t| !t.mcp_servers.is_empty()) {
        let servers = team.mcp_servers.join(", ");
        raw_println(
            raw_mode,
            &format!("MCP servers (connected by each sub-agent): {servers}"),
        );
    }
}

/// List custom commands with file path and first line.
async fn print_custom_commands(state: &Arc<ReplState>, raw_mode: bool) {
    let cmds = state.commands.read().await;
    if cmds.is_empty() {
        raw_println(raw_mode, "(no custom commands)");
    } else {
        for cc in cmds.iter() {
            let first_line = cc.content.lines().next().unwrap_or("");
            raw_println(
                raw_mode,
                &format!("  /{}  {}  [{}]", cc.name, first_line, cc.path.display()),
            );
        }
    }
}

/// Re-scan the commands directory without restarting.
async fn reload_custom_commands(state: &Arc<ReplState>, raw_mode: bool) {
    let dir = state.commands_dir.clone();
    let new_cmds = custom_commands::discover(&dir);
    let count = new_cmds.len();
    let mut cmds = state.commands.write().await;
    *cmds = new_cmds;
    raw_println(
        raw_mode,
        &format!("[reload-commands] {} command(s) loaded", count),
    );
}

/// Look up a custom command file — by its name, or by a prefix only one of them
/// has — and send its expanded content as a user prompt. `None` when no command
/// was found.
async fn run_custom_command(
    cmd: &str,
    arg: &str,
    input_tx: &impl AgentOutlet,
    state: &Arc<ReplState>,
    raw_mode: bool,
    record: bool,
) -> Option<CommandResult> {
    let cmds = state.commands.read().await.clone();
    let (cc, by_prefix) = match match_custom(cmd, cmds.iter().map(|c| c.name.as_str())) {
        CustomMatch::Exact(i) => (&cmds[i], false),
        CustomMatch::Prefix(i) => (&cmds[i], true),
        CustomMatch::Ambiguous(matches) => {
            raw_println(raw_mode, &format!("ambiguous command: /{cmd} matches:"));
            for cc in matches.into_iter().map(|i| &cmds[i]) {
                let first_line = cc.content.lines().next().unwrap_or("");
                raw_println(raw_mode, &format!("  /{}  {}", cc.name, first_line));
            }
            return None;
        }
        CustomMatch::Unknown => {
            raw_eprintln(raw_mode, &format!("unknown command: {cmd}"));
            return None;
        }
    };
    let prompt = custom_commands::expand_template(&cc.content, arg);
    if by_prefix {
        raw_println(raw_mode, &format!("[auto] /{} → /{}", cmd, cc.name));
    }
    if input_tx
        .deliver(AgentInput::UserPrompt(prompt))
        .await
        .is_err()
    {
        raw_eprintln(raw_mode, "[error] failed to send custom command prompt");
        return Some(CommandResult::Continue);
    }
    if record {
        // Recorded under the resolved name.
        push_history(state, &command_line(&cc.name, arg)).await;
    }
    Some(CommandResult::SubmittedPrompt)
}

/// A command as it is written to the input history.
fn command_line(cmd: &str, arg: &str) -> String {
    if arg.is_empty() {
        format!("/{cmd}")
    } else {
        format!("/{cmd} {arg}")
    }
}

/// Serializes `/spawn`: the new peer is told from the others by what the
/// registry holds before and after the launch, so two launches must not
/// overlap now that neither holds the prompt.
pub(super) static SPAWN_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `/spawn [name] [provider]` — launch a detached agent-cli peer sharing this
/// session's config (and therefore its `registry_dir`). The child outlives this
/// process (design §5, §6).
pub(super) async fn spawn_peer(arg: &str, state: &Arc<ReplState>, raw_mode: bool) -> CommandResult {
    let mut it = arg.split_whitespace();
    let name = it.next().map(|s| s.to_string());
    let provider = it.next().map(|s| s.to_string());
    let run_args = RunArgs {
        name,
        // Inherit the launcher's group so the spawned child joins the same cohort.
        group: state.group.as_ref().map(|g| g.to_string()),
        provider,
        model: None,
        persona: None,
        auto_approve_tools: false,
        // A peer the REPL's /spawn creates exits when its work is done,
        // matching the spawn tool's children.
        exit_when_idle: true,
    };
    // A peer the REPL spawns belongs to this session's tree.
    // The child's chain is this session's chain plus this session itself.
    let mut chain = state.ancestors.clone();
    chain.push(state.id.clone());
    let config_chain = state.config_source.chain().to_vec();
    let registry_dir = state.registry_dir.clone();
    if raw_mode {
        raw_println(raw_mode, "[spawn] starting a detached agent");
    }
    wait_or_defer(raw_mode, async move {
        let _one_at_a_time = SPAWN_GATE.lock().await;
        match crate::commands::spawn_detached(&config_chain, &registry_dir, &run_args, &chain).await
        {
            Ok(entry) => Report::done(format!(
                "[spawn] detached agent id={} name={} pid={}",
                entry.id,
                entry.name.as_deref().unwrap_or("-"),
                entry.pid
            )),
            Err(e) => Report::failed(format!("[spawn] failed: {e}")),
        }
    })
    .await
}

/// `/stop <peer>` — request a peer (id or name) to shut down (design §7).
pub(super) async fn stop_peer_cmd(arg: &str, registry_dir: &Path, raw_mode: bool) -> CommandResult {
    let peer = arg.trim().to_string();
    if peer.is_empty() {
        raw_eprintln(raw_mode, "usage: /stop <peer>");
        return CommandResult::Continue;
    }
    let registry_dir = registry_dir.to_path_buf();
    if raw_mode {
        raw_println(raw_mode, &format!("[stop] asking {peer} to shut down"));
    }
    wait_or_defer(raw_mode, async move {
        match crate::commands::stop_peer(&registry_dir, &peer).await {
            Ok(outcome) => Report::done(outcome),
            Err(e) => Report::failed(format!("[stop] {e}")),
        }
    })
    .await
}

pub(super) fn list_peers(registry_dir: &Path, raw_mode: bool) {
    match crate::ipc::registry::list_entries(registry_dir) {
        Ok(entries) => {
            if entries.is_empty() {
                raw_println(raw_mode, "(no agents running)");
                return;
            }
            for e in entries {
                let role = e
                    .persona
                    .as_ref()
                    .map(|p| p.role.clone())
                    .unwrap_or_default();
                raw_println(
                    raw_mode,
                    &format!(
                        "{}\t{}\t{}\t{}\t{}",
                        e.id,
                        e.name.clone().unwrap_or_else(|| "-".into()),
                        e.provider,
                        e.model,
                        role
                    ),
                );
            }
        }
        Err(e) => raw_eprintln(raw_mode, &format!("[error] {e}")),
    }
}

/// Parse the `/send` argument: an optional delivery option (`--prompt`, the
/// silent default; `--report`; `--ask`) followed by `<peer> <text>`. The
/// option reads naturally in either slot — `/send --ask <peer> <text>` or
/// `/send <peer> --report <text>` — and an unknown `--` word surfaces the
/// `send_to` tool's exact error, so both surfaces reject the same vocabulary.
/// The deprecated `wait_reply` boolean stays a tool-side concept.
pub(super) fn parse_send_args(
    arg: &str,
) -> std::result::Result<(Delivery, String, String), String> {
    const USAGE: &str = "usage: /send [--report|--ask] <peer> <text>";
    // Leading option tokens.
    let mut delivery: Option<Delivery> = None;
    let mut rest = arg;
    loop {
        let (tok, after) = match rest.split_once(' ') {
            Some((f, a)) => (f, a.trim_start()),
            None => (rest, ""),
        };
        if tok.starts_with("--") {
            delivery = Some(resolve_option_token(tok)?);
            rest = after;
        } else {
            break;
        }
    }
    // The peer, then possibly one option token right after it.
    let (peer_token, tail) = match rest.split_once(' ') {
        Some((f, a)) => (f, a.trim_start()),
        None => (rest, ""),
    };
    if tail.starts_with("--") {
        let (tok, after) = match tail.split_once(' ') {
            Some((f, a)) => (f, a.trim_start()),
            None => (tail, ""),
        };
        delivery = Some(resolve_option_token(tok)?);
        rest = after;
    } else {
        rest = tail;
    }
    let peer = peer_token.trim();
    let text = rest.trim();
    if peer.is_empty() || text.is_empty() {
        return Err(USAGE.to_string());
    }
    Ok((
        delivery.unwrap_or(Delivery::Prompt),
        peer.to_string(),
        text.to_string(),
    ))
}

/// Resolve an option token that carries its dashes (`--report` → Report; an
/// unknown `--verbose` errors with the tool's exact text, dashes and all).
pub(super) fn resolve_option_token(tok: &str) -> std::result::Result<Delivery, String> {
    match Delivery::resolve(Some(tok.trim_start_matches('-')), false) {
        Ok(d) => Ok(d),
        // The stripped word is not vocabulary either: re-resolve the token as
        // written so the error names what was typed.
        Err(_) => Delivery::resolve(Some(tok), false),
    }
}

/// The prompt `/send` delivers: always from this session (`own_id`, and its
/// display name when it has one), never from the peer it is addressed to —
/// the target would otherwise see the message as sent by itself.
pub(super) fn send_prompt_message(
    own_id: &crate::id::AgentId,
    own_name: Option<&str>,
    text: String,
) -> crate::ipc::IpcMessage {
    crate::ipc::IpcMessage::Prompt {
        from: own_id.clone(),
        from_name: own_name.map(str::to_string),
        text,
        reply_to: None,
    }
}

/// `/send <peer> [--prompt|--report|--ask] <text>`. Every delivery goes out
/// with `own_id` (this session) as its sender; the resolved target only
/// supplies the socket and the name in the confirmation.
pub(super) async fn send_to_peer(
    arg: &str,
    registry_dir: &Path,
    own_id: &crate::id::AgentId,
    own_name: Option<&str>,
    raw_mode: bool,
) -> CommandResult {
    let (delivery, peer_name, text) = match parse_send_args(arg) {
        Ok(parsed) => parsed,
        Err(why) => {
            raw_eprintln(raw_mode, &format!("[error] {why}"));
            return CommandResult::Continue;
        }
    };
    match crate::ipc::registry::resolve_peer(registry_dir, &peer_name) {
        Ok(p) => match delivery {
            Delivery::Prompt => {
                let msg = send_prompt_message(own_id, own_name, text);
                wait_or_defer(raw_mode, async move {
                    match crate::ipc::client::send(&p.socket, &msg).await {
                        Ok(crate::ipc::IpcMessage::Ack { .. }) => {
                            Report::done(format!("delivered to {}", p.id))
                        }
                        Ok(crate::ipc::IpcMessage::Error { message }) => {
                            Report::failed(format!("[error] {} refused: {message}", p.id))
                        }
                        Ok(other) => {
                            Report::failed(format!("[error] unexpected response: {other:?}"))
                        }
                        Err(e) => Report::failed(format!("[error] {e}")),
                    }
                })
                .await
            }
            Delivery::Report => {
                use crate::tools::send_to::deliver_report;
                let (sender, registry_dir) = (own_id.clone(), registry_dir.to_path_buf());
                wait_or_defer(raw_mode, async move {
                    let own_id = &sender;
                    match deliver_report(own_id, &registry_dir, &peer_name, &text).await {
                        Ok(outcome) => Report::done(outcome),
                        Err(why) => Report::failed(format!("[error] {why}")),
                    }
                })
                .await
            }
            // The runner binds the reply socket and waits on its own task; the
            // loop keeps taking keys and its ask arm (`on_ask_outcome`) prints the outcome
            // when it arrives, so a slow peer cannot hold the prompt hostage.
            Delivery::Ask => {
                let ask = crate::tools::send_to::PeerAsk::spawn(
                    own_id,
                    registry_dir.to_path_buf(),
                    peer_name,
                    text,
                );
                raw_println(
                    raw_mode,
                    &format!("[send] asked {} (waiting for the reply, up to 120s)", p.id),
                );
                CommandResult::SpawnedAsk(ask)
            }
        },
        Err(e) => {
            raw_eprintln(raw_mode, &format!("[error] {e}"));
            CommandResult::Continue
        }
    }
}

pub(super) fn print_persona(persona: &Persona, raw_mode: bool) {
    raw_println(
        raw_mode,
        &format!(
            "name        : {}",
            persona.frontmatter.name.as_deref().unwrap_or("-")
        ),
    );
    raw_println(
        raw_mode,
        &format!("role        : {}", persona.frontmatter.role),
    );
    if !persona.frontmatter.skills.is_empty() {
        raw_println(
            raw_mode,
            &format!("skills      : {}", persona.frontmatter.skills.join(", ")),
        );
    }
    if let Some(d) = &persona.frontmatter.description {
        raw_println(raw_mode, &format!("description : {d}"));
    }
    if let Some(t) = &persona.frontmatter.temperature {
        raw_println(raw_mode, &format!("temperature : {t}"));
    }
    if let Some(allow) = &persona.frontmatter.allowed_tools {
        raw_println(raw_mode, &format!("allowed     : {}", allow.join(", ")));
    }
    if let Some(deny) = &persona.frontmatter.denied_tools {
        raw_println(raw_mode, &format!("denied      : {}", deny.join(", ")));
    }
    if let Some(p) = &persona.source_path {
        raw_println(raw_mode, &format!("source      : {}", p.display()));
    } else {
        raw_println(raw_mode, "source      : (builtin default)");
    }
}

pub(super) async fn reload_persona(
    state: &Arc<ReplState>,
    input_tx: &impl AgentOutlet,
    raw_mode: bool,
) {
    // The Team applies it when the prompts before it are done, and says so.
    let applied = match &state.team {
        Some(_) => None,
        None => match apply_persona(state).await {
            Ok(message) => Some(message),
            Err(e) => {
                raw_eprintln(raw_mode, &format!("[error] {e}"));
                return;
            }
        },
    };
    let prompt = state.persona.read().await.to_system_prompt();
    if let Err(e) = input_tx.deliver(AgentInput::SetSystemPrompt(prompt)).await {
        raw_eprintln(raw_mode, &format!("[error] {e}"));
        return;
    }
    if let Some(message) = applied {
        raw_println(raw_mode, &message);
    }
}

/// Resolve the persona again and make it this session's. Returns what to tell
/// the user.
pub(super) async fn apply_persona(state: &ReplState) -> std::result::Result<String, String> {
    let resolution = persona::resolve(
        state.cli_persona_path.as_deref(),
        &state.persona_file_setting,
        &state.agents_dir,
        state.name.as_deref(),
        state.project_persona_path.as_deref(),
    )
    .map_err(|e| e.to_string())?;
    let source = match &resolution.persona.source_path {
        Some(path) => path.display().to_string(),
        None => "(builtin default)".to_string(),
    };
    *state.persona.write().await = resolution.persona;
    Ok(format!("persona reloaded from {source}"))
}

pub(super) fn peer_summary(arg: &str, registry_dir: &Path, raw_mode: bool) {
    let key = arg.trim();
    if key.is_empty() {
        raw_eprintln(raw_mode, "usage: /peer <id_or_name>");
        return;
    }
    match crate::ipc::registry::resolve_peer(registry_dir, key) {
        Ok(e) => {
            // Through the raw seam like every REPL line: CR+LF in raw mode,
            // and the rows are counted for the prompt's hold.
            raw_println(
                raw_mode,
                &format!(
                    "[{}] name={} provider={} model={}",
                    e.id,
                    e.name.unwrap_or_else(|| "-".into()),
                    e.provider,
                    e.model
                ),
            );
            if let Some(p) = &e.persona {
                raw_println(raw_mode, &format!("role        : {}", p.role));
                if !p.skills.is_empty() {
                    raw_println(raw_mode, &format!("skills      : {}", p.skills.join(", ")));
                }
                if let Some(d) = &p.description {
                    raw_println(raw_mode, &format!("description : {d}"));
                }
            } else {
                raw_println(raw_mode, "(no persona summary)");
            }
        }
        Err(e) => raw_eprintln(raw_mode, &format!("[error] {e}")),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/app/slash.rs"]
mod tests;
