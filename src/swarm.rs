//! How far an agent may go in creating agents of its own.
//!
//! A peer runs headless, which means it approves its own tool calls, and it is
//! launched with its parent's configuration — so a `spawn`-enabled agent
//! produces `spawn`-enabled children. Without a bound, one instruction can grow
//! a tree of processes that nobody asked for and nothing stops.
//!
//! The bound is this module: a pure decision over (live children, depth,
//! limits), so the whole policy is one table and one unit test. It governs the
//! **`spawn` tool** — the autonomous path. `agent-cli spawn` and `/spawn` are a
//! person deciding, and are deliberately not bounded.

use crate::config::SpawnConfig;

/// What `[spawn]` allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpawnLimits {
    /// Live direct children one agent may have. 0 forbids autonomous spawning.
    pub max_children: u32,
    /// How deep a chain of spawned agents may go. An agent at this depth may
    /// not spawn, so 0 also forbids it.
    pub max_depth: u32,
    /// `[spawn] exit_when_idle`, carried with the limits: whether the peers
    /// the `spawn` tool launches end their own session when their work is
    /// done (`--exit-when-idle`). The default is `true`: a fire-and-forget
    /// spawn that stands by forever would leak a process per spawn; the tool
    /// call's own argument overrides it per launch. `agent-cli spawn` passes
    /// the flag only when it is given, and `/spawn` always sets it.
    pub exit_when_idle: bool,
}

impl Default for SpawnLimits {
    /// The shipped defaults, so a test or a caller without configuration gets
    /// the same policy a fresh install has.
    fn default() -> Self {
        Self::from(&SpawnConfig::default())
    }
}

impl From<&SpawnConfig> for SpawnLimits {
    fn from(cfg: &SpawnConfig) -> Self {
        Self {
            max_children: cfg.max_children,
            max_depth: cfg.max_depth,
            exit_when_idle: cfg.exit_when_idle,
        }
    }
}

/// The verdict on one `spawn` tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allowance {
    Allowed,
    /// Refused, carrying the sentence the model is given: which limit, its
    /// configured value, and what the agent would have to change.
    Denied(String),
}

/// May an agent at `depth`, with `live_children` live direct children, create
/// one more?
///
/// Depth is answered before breadth: being too deep is the more fundamental
/// refusal — no amount of stopping children changes it — so reporting it first
/// tells the model something it can act on.
pub fn spawn_allowance(live_children: u32, depth: u32, limits: SpawnLimits) -> Allowance {
    if limits.max_children == 0 {
        return Allowance::Denied(
            "spawning is disabled: [spawn] max_children is 0. No agent may create another."
                .to_string(),
        );
    }
    if depth >= limits.max_depth {
        return Allowance::Denied(format!(
            "spawn depth limit reached: this agent is at depth {depth} and [spawn] max_depth is \
             {}. Agents this deep may not create more agents; do the work here, or ask the agent \
             that created you.",
            limits.max_depth
        ));
    }
    if live_children >= limits.max_children {
        return Allowance::Denied(format!(
            "child limit reached: {live_children} live child agent(s) and [spawn] max_children is \
             {}. Stop one with stop_agent before creating another, or reuse an existing child \
             with send_to.",
            limits.max_children
        ));
    }
    Allowance::Allowed
}

#[cfg(test)]
#[path = "../tests/unit/swarm.rs"]
mod tests;
