//! `/help`.

use super::*;

/// `/help`'s lines on the keys and the sub-agents of an interactive start.
const TEAM_HELP: &[&str] = &[
    "  Enter                       Give the line to a sub-agent. The prompt stays free: more",
    "                              prompts run at the same time, up to [spawn] max_children;",
    "                              the rest wait. /clear, /reset and /reload-persona wait for",
    "                              the prompts before them.",
    "  Esc, Ctrl-C                 Stop a running shell command, else cancel the latest running",
    "                              prompt and drop the waiting ones; once more for the next. At",
    "                              the tool-approval prompt, deny the tool and cancel the prompt",
    "                              of the sub-agent that asks. With nothing running, clear the line.",
    "  Sub-agents                  Each working sub-agent has a row above the prompt: its name,",
    "                              the time since it got the prompt and what it is doing. Its",
    "                              answer appears when it is complete.",
];

pub(super) async fn print_help(state: &Arc<ReplState>, raw_mode: bool) {
    // What the sub-agents of an interactive start change.
    let team = state.team.is_some();
    print_command_help(team, raw_mode);
    print_prompt_help(team, raw_mode);
    print_approval_help(raw_mode);
    // Custom commands section.
    let cmds = state.commands.read().await;
    if !cmds.is_empty() {
        raw_println(raw_mode, "");
        raw_println(raw_mode, "Custom commands (.agent-cli/commands):");
        for cc in cmds.iter() {
            let first_line = cc.content.lines().next().unwrap_or("");
            raw_println(raw_mode, &format!("  /{}  {}", cc.name, first_line));
        }
    }
}

fn print_command_help(team: bool, raw_mode: bool) {
    raw_println(raw_mode, "Commands:");
    raw_println(raw_mode, "  /list                       List currently running peers (id / name / provider / model / role).");
    raw_println(raw_mode, "  /send [--report|--ask] <peer> <text>");
    raw_println(
        raw_mode,
        "                              Send to a peer (id or name): a one-shot prompt (default),",
    );
    raw_println(
        raw_mode,
        "                              a report added to its conversation with no turn, or an ask",
    );
    raw_println(
        raw_mode,
        "                              that waits for the answer (up to 120s).",
    );
    raw_println(
        raw_mode,
        "  /tools                      List tools enabled for this agent.",
    );
    raw_println(
        raw_mode,
        "  /persona                    Show this agent's persona (role / skills / source path).",
    );
    if team {
        raw_println(raw_mode, "  /reload-persona             Re-resolve and reload the persona once the earlier prompts are");
        raw_println(raw_mode, "                              done; new sub-agents take it up and get the conversation.");
    } else {
        raw_println(raw_mode, "  /reload-persona             Re-resolve and reload the persona; system prompt is replaced, history kept.");
    }
    raw_println(raw_mode, "  /spawn [name] [provider]    Create a detached agent-cli peer that outlives this session.");
    if team {
        raw_println(
            raw_mode,
            "  /background, /bg            Nothing to do: prompts already run in sub-agents.",
        );
    } else {
        raw_println(
            raw_mode,
            "  /background, /bg            Nothing to do: no turn runs while a command is read.",
        );
    }
    raw_println(
        raw_mode,
        "  /stop <peer>                Stop a running peer (id or name); detached agents too.",
    );
    raw_println(
        raw_mode,
        "  /peer <id_or_name>          Show a peer's persona summary.",
    );
    raw_println(
        raw_mode,
        "  /history [n]                Show last n (default 20) user inputs from this session.",
    );
    if team {
        raw_println(raw_mode, "  /clear, /reset              Once the earlier prompts are done, forget the conversation and");
        raw_println(
            raw_mode,
            "                              end the sub-agents (the persona is kept).",
        );
        raw_println(raw_mode, "  /cancel                     Cancel the latest running prompt and drop the waiting ones.");
    } else {
        raw_println(raw_mode, "  /clear, /reset              Clear conversation history (persona / system prompt are kept).");
        raw_println(raw_mode, "  /cancel                     Request cancel of the in-flight AI response or tool call.");
    }
    raw_println(raw_mode, "  /auto [on|off|status]       Toggle tool-approval skip. No arg / 'status' shows current value.");
    raw_println(raw_mode, "  /permissions                Show the config files and the merged [permissions] rules in force.");
    raw_println(
        raw_mode,
        "  /commands                   List custom slash commands from .agent-cli/commands.",
    );
    raw_println(
        raw_mode,
        "  /reload-commands            Re-scan the custom commands directory.",
    );
    raw_println(raw_mode, "  /help                       Show this help.");
    raw_println(raw_mode, "  /quit, /exit                Terminate (full aliases). Ctrl+D, Ctrl+C, SIGTERM also exit cleanly.");
}

fn print_prompt_help(team: bool, raw_mode: bool) {
    raw_println(raw_mode, "");
    raw_println(raw_mode, "At the prompt:");
    raw_println(
        raw_mode,
        "  !<command>                  Run a shell command right away (no approval); its output",
    );
    raw_println(
        raw_mode,
        "                              is shown and handed to the model as context. Esc stops it.",
    );
    raw_println(
        raw_mode,
        "  Tab                         Complete the slash command being typed, from the list",
    );
    raw_println(
        raw_mode,
        "                              shown on the row above the prompt.",
    );
    raw_println(
        raw_mode,
        "  Mouse wheel                 Scroll back through this session's log with the prompt",
    );
    raw_println(
        raw_mode,
        "                              line pinned; the screen's bottom line reads inverted",
    );
    raw_println(
        raw_mode,
        "                              \"Message below\" while you are scrolled — no spinner, no",
    );
    raw_println(
        raw_mode,
        "                              elapsed time, at rest or mid-turn — and Esc or scrolling",
    );
    raw_println(
        raw_mode,
        "                              to the bottom always returns to the live view with the",
    );
    raw_println(
        raw_mode,
        "                              prompt re-displayed.",
    );
    raw_println(
        raw_mode,
        "  Mouse drag                  Select a range of the log; releasing copies it to the",
    );
    raw_println(
        raw_mode,
        "                              clipboard as plain text. Shift-drag selects with the",
    );
    raw_println(
        raw_mode,
        "                              terminal instead ([ui] mouse_select, copy_command).",
    );
    if team {
        for line in TEAM_HELP {
            raw_println(raw_mode, line);
        }
    } else {
        raw_println(raw_mode, "  Enter while a turn runs     / and ! commands run at once, without stopping the turn;");
        raw_println(
            raw_mode,
            "                              prompts, custom commands, /clear, /reset and",
        );
        raw_println(
            raw_mode,
            "                              /reload-persona are queued and run in order after it.",
        );
        raw_println(
            raw_mode,
            "  Esc                         Stop a running turn or shell command (the shell command",
        );
        raw_println(raw_mode, "                              first, if both run) and drop the queue; at the tool-approval");
        raw_println(
            raw_mode,
            "                              prompt, deny the pending tool. After the stop, the line",
        );
        raw_println(
            raw_mode,
            "                              reads [info] cancelled by user and the prompt is",
        );
        raw_println(raw_mode, "                              re-displayed.");
        raw_println(
            raw_mode,
            "  Subagents                   Each running subagent shows its name and operating",
        );
        raw_println(
            raw_mode,
            "                              time stacked above the clock block; the row goes when",
        );
        raw_println(raw_mode, "                              the subagent ends, and the clock takes the bottom line back");
        raw_println(raw_mode, "                              while the agent runs, the prompt when you can type again.");
    }
}

fn print_approval_help(raw_mode: bool) {
    raw_println(raw_mode, "");
    raw_println(raw_mode, "Tool approval can be skipped via:");
    raw_println(
        raw_mode,
        "  - REPL command  : /auto on  (toggleable at runtime)",
    );
    raw_println(
        raw_mode,
        "  - CLI flag      : agent-cli run --auto-approve-tools",
    );
    raw_println(
        raw_mode,
        "  - Config file   : [runtime] auto_approve_tools = true",
    );
    raw_println(
        raw_mode,
        "  None of these override a [permissions] deny rule: a deny is refused",
    );
    raw_println(raw_mode, "  even with /auto on. See /permissions.");
}
