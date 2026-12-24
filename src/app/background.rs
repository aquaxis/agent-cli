//! `/background`: the input loop's side of moving the running turn to a
//! sub-agent. The agent's side is `Agent::try_hand_over`.
//!
//! The loop never waits: a job starts the sub-agent, the request then waits in
//! the shared slot, and one `select!` arm hears about both steps. As soon as
//! the turn is over the hand-over is called off and the sub-agent stopped.

use std::future::Future;

use tokio::task::JoinSet;

use super::*;
use crate::hand_over::{HandOverNews, HandOverRequest, HandOverSlot, SpareAgent};

/// What `/background` has to know about this session. Taken at startup, when
/// the provider is built.
pub(crate) struct HandOverSetup {
    /// [`crate::ai::Provider::turn_can_move`].
    pub(super) turn_can_move: bool,
    /// The provider kind to launch the sub-agent with: the one asked for, not
    /// an alias's target.
    pub(super) launch_kind: String,
    /// The provider kind and the model in use, as the registry shows them.
    pub(super) kind: String,
    pub(super) model: String,
    pub(super) config: Config,
    pub(super) slot: Arc<HandOverSlot>,
}

/// Everything the decision depends on.
#[derive(Debug, Clone, Copy)]
pub(super) struct HandOverCheck {
    pub(super) in_progress: bool,
    /// The prompt waits for a turn submitted here.
    pub(super) own_turn: bool,
    /// The turn that runs was started by another agent.
    pub(super) peer_turn: bool,
    pub(super) turn_can_move: bool,
    /// The sub-agent will be able to report.
    pub(super) can_report: bool,
}

/// Why the turn cannot move now, or `None` when it can.
pub(super) fn hand_over_refusal(check: HandOverCheck, kind: &str) -> Option<String> {
    if check.in_progress {
        Some("a hand-over is already in progress (Esc cancels it together with the turn)".into())
    } else if check.peer_turn {
        Some(
            "the running turn was started by another agent, which waits for its answer here".into(),
        )
    } else if !check.own_turn {
        Some("nothing to hand over: no turn is running".into())
    } else if !check.turn_can_move {
        Some(format!(
            "the {kind} backend runs the work in a session of its own, which cannot be moved"
        ))
    } else if !check.can_report {
        Some(
            "the sub-agent could not report its result: send_to is not available to it \
             ([tools] enabled, the persona's tool lists, or a [permissions] deny rule)"
                .into(),
        )
    } else {
        None
    }
}

/// Whether a sub-agent of this configuration and persona can send its report.
pub(super) fn sub_agent_can_report(
    config: &Config,
    persona: &Persona,
    permissions: &crate::permissions::Ruleset,
) -> bool {
    let tools = ToolRegistry::build(
        config,
        persona.frontmatter.allowed_tools.as_deref(),
        persona.frontmatter.denied_tools.as_deref(),
    );
    let report = serde_json::json!({"peer": "agent", "text": "", "delivery": "report"});
    tools.get("send_to").is_some()
        && !matches!(
            permissions.decide("send_to", &report),
            crate::permissions::Decision::Deny(_)
        )
}

/// The launch arguments of the sub-agent: this session's own settings.
pub(super) fn sub_agent_args(
    setup: &HandOverSetup,
    persona: &Persona,
    group: Option<&crate::id::GroupId>,
    name: String,
) -> RunArgs {
    RunArgs {
        name: Some(name),
        group: group.map(|g| g.to_string()),
        provider: Some(setup.launch_kind.clone()),
        model: Some(setup.model.clone()),
        persona: persona
            .source_path
            .as_deref()
            .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())),
        auto_approve_tools: false,
        exit_when_idle: true,
        await_hand_over: true,
    }
}

enum Stage {
    Idle,
    /// The sub-agent is being started.
    Starting {
        turn: usize,
        ready: oneshot::Receiver<SpareAgent>,
    },
    /// The request is in the slot or the agent is working on it.
    Offered {
        turn: usize,
        news: oneshot::Receiver<HandOverNews>,
    },
}

/// What the loop's arm heard; see [`HandOver::next`].
pub(super) enum HandOverStep {
    Ready(Box<SpareAgent>),
    /// The sub-agent did not come up. Its job reports why.
    NoAgent,
    News(HandOverNews),
    AgentGone,
}

/// The loop's one hand-over, if any.
pub(super) struct HandOver {
    stage: Stage,
    child_prompt: Option<String>,
}

impl HandOver {
    pub(super) fn new() -> Self {
        Self {
            stage: Stage::Idle,
            child_prompt: None,
        }
    }

    pub(super) fn in_progress(&self) -> bool {
        !matches!(self.stage, Stage::Idle)
    }

    /// Start one for turn `turn`: `launch` brings the sub-agent up.
    pub(super) fn start(
        &mut self,
        turn: usize,
        child_prompt: Option<String>,
        jobs: &mut JoinSet<Report>,
        launch: impl Future<Output = std::result::Result<SpareAgent, String>> + Send + 'static,
    ) {
        let (ready_tx, ready) = oneshot::channel();
        jobs.spawn(async move {
            match launch.await {
                Ok(child) => match ready_tx.send(child) {
                    Ok(()) => Report::silent(),
                    // Called off while it was starting.
                    Err(child) => stop_unused(child, "the turn was over before it was ready").await,
                },
                Err(why) => Report::failed(format!(
                    "[background] no sub-agent: {why}. The turn is not affected"
                )),
            }
        });
        self.child_prompt = child_prompt;
        self.stage = Stage::Starting { turn, ready };
    }

    /// The next step, for a `select!` arm. Cancel-safe; pending when idle.
    pub(super) async fn next(&mut self) -> HandOverStep {
        match &mut self.stage {
            Stage::Idle => std::future::pending().await,
            Stage::Starting { ready, .. } => match ready.await {
                Ok(child) => HandOverStep::Ready(Box::new(child)),
                Err(_) => HandOverStep::NoAgent,
            },
            Stage::Offered { news, .. } => match news.await {
                Ok(news) => HandOverStep::News(news),
                Err(_) => HandOverStep::AgentGone,
            },
        }
    }

    /// Act on a step. `over` tells whether a turn has ended or was cancelled.
    pub(super) fn advance(
        &mut self,
        step: HandOverStep,
        slot: &HandOverSlot,
        cancel: &CancelToken,
        jobs: &mut JoinSet<Report>,
    ) {
        match (step, std::mem::replace(&mut self.stage, Stage::Idle)) {
            (HandOverStep::Ready(child), Stage::Starting { turn, .. }) => {
                let (news_tx, news) = oneshot::channel();
                slot.offer(HandOverRequest {
                    turn,
                    child: *child,
                    child_prompt: self.child_prompt.take(),
                    news: news_tx,
                });
                // A turn that is over by now is noticed by `call_off`, which
                // runs before the loop waits again.
                self.stage = Stage::Offered { turn, news };
            }
            (HandOverStep::News(HandOverNews::Unused { child, why }), _) => {
                jobs.spawn(async move { stop_unused(*child, &why).await });
            }
            // Esc and the confirmation crossed: the user has read "cancelled",
            // so the truth needs a line of its own.
            (HandOverStep::News(HandOverNews::Moved { child }), Stage::Offered { turn, .. })
                if cancel.own_cancelled(turn) =>
            {
                jobs.spawn(std::future::ready(Report::done(format!(
                    "[background] the turn had already moved to {child}; /stop ends it"
                ))));
            }
            _ => {}
        }
    }

    /// Give the hand-over up if its turn has ended or was cancelled. Called
    /// whenever the loop comes round.
    pub(super) fn call_off(
        &mut self,
        over: impl Fn(usize) -> bool,
        slot: &HandOverSlot,
        jobs: &mut JoinSet<Report>,
    ) {
        const WHY: &str = "the turn was over before the hand-over";
        match &mut self.stage {
            Stage::Starting { turn, ready } if over(*turn) => {
                // Dropping the receiver tells the job, unless the sub-agent is
                // in the channel already.
                if let Ok(child) = ready.try_recv() {
                    jobs.spawn(stop_unused(child, WHY));
                }
                self.stage = Stage::Idle;
            }
            Stage::Offered { turn, .. } if over(*turn) => {
                // Not in the slot: the agent has it and its news will come.
                if let Some(request) = slot.withdraw() {
                    jobs.spawn(stop_unused(request.child, WHY));
                    self.stage = Stage::Idle;
                }
            }
            _ => {}
        }
    }

    /// The session ends: get hold of a sub-agent that has no work yet. The
    /// turn has to be cancelled first, so that the agent lets go of it.
    pub(super) async fn close(&mut self, slot: &HandOverSlot) -> Option<SpareAgent> {
        match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Idle => None,
            // Not started yet: it ends by itself when it finds its parent gone.
            Stage::Starting { mut ready, .. } => ready.try_recv().ok(),
            Stage::Offered { news, .. } => match slot.withdraw() {
                Some(request) => Some(request.child),
                None => match tokio::time::timeout(Duration::from_secs(1), news).await {
                    Ok(Ok(HandOverNews::Unused { child, .. })) => Some(*child),
                    _ => None,
                },
            },
        }
    }
}

async fn stop_unused(mut child: SpareAgent, why: &str) -> Report {
    let label = child.label();
    if child.end().await {
        Report::done(format!("[background] {why}; stopped the unused {label}"))
    } else {
        Report::failed(format!(
            "[background] {why}, but the unused {label} could not be stopped (pid {})",
            child.entry().pid
        ))
    }
}

/// Launch the sub-agent and make sure it is what was asked for.
async fn launch(state: Arc<ReplState>, args: RunArgs) -> std::result::Result<SpareAgent, String> {
    let _one_at_a_time = SPAWN_GATE.lock().await;
    let mut chain = state.ancestors.clone();
    chain.push(state.id.clone());
    let started = crate::commands::spawn_detached(
        state.config_source.chain(),
        &state.registry_dir,
        &args,
        &chain,
    )
    .await;
    match started {
        Ok(entry) => {
            let setup = &state.hand_over;
            let (kind, model) = (entry.provider.clone(), entry.model.clone());
            let mut child = SpareAgent::new(entry);
            if (kind.as_str(), model.as_str()) == (&setup.kind, &setup.model) {
                return Ok(child);
            }
            child.end().await;
            Err(format!(
                "it came up with {kind} ({model}) instead of {} ({})",
                setup.kind, setup.model
            ))
        }
        Err(e) => {
            // It may only have been slow. Nobody will give it work now.
            let name = args.name.unwrap_or_default();
            let registry_dir = state.registry_dir.clone();
            tokio::spawn(async move {
                for _ in 0..120 {
                    if let Ok(entry) = crate::ipc::registry::resolve_peer(&registry_dir, &name) {
                        drop(SpareAgent::new(entry));
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            });
            Err(e.to_string())
        }
    }
}

/// `/background`. Prints one line: why not, or that it has begun.
pub(super) async fn begin_hand_over(
    state: &Arc<ReplState>,
    prompt_state: &PromptState,
    own_turns: &OwnTurns,
    hand_over: &mut HandOver,
    jobs: &mut JoinSet<Report>,
) {
    if state.team.is_some() {
        let line = "[background] prompts already run in sub-agents; the prompt is free";
        raw_eprintln(true, &state.theme.err(Role::Info, line));
        return;
    }
    let setup = &state.hand_over;
    let persona = state.persona.read().await.clone();
    let refusal = hand_over_refusal(
        HandOverCheck {
            in_progress: hand_over.in_progress(),
            own_turn: prompt_state.is_pending(),
            peer_turn: state.turns.peer_open() && state.suppress.load(Ordering::SeqCst) == 0,
            turn_can_move: setup.turn_can_move,
            can_report: sub_agent_can_report(&setup.config, &persona, &state.permissions),
        },
        &setup.kind,
    );
    if let Some(why) = refusal {
        raw_eprintln(
            true,
            &state.theme.err(Role::Info, &format!("[background] {why}")),
        );
        return;
    }
    let unique = AgentId::new().as_str().to_ascii_lowercase();
    let name = format!("bg-{}", &unique[unique.len() - 6..]);
    // The persona the sub-agent will find: if its file was edited since, its
    // system prompt differs from ours and ours has to go along.
    let args = sub_agent_args(setup, &persona, state.group.as_ref(), name.clone());
    let child_prompt = persona::resolve(
        args.persona.as_deref(),
        &state.persona_file_setting,
        &state.agents_dir,
        Some(&name),
        state.project_persona_path.as_deref(),
    )
    .ok()
    .map(|r| r.persona.to_system_prompt());
    raw_println(
        true,
        &state.theme.out(
            Role::Info,
            &format!("[background] starting the sub-agent {name}; the turn goes on here until it takes over"),
        ),
    );
    hand_over.start(
        own_turns.latest(),
        child_prompt,
        jobs,
        launch(state.clone(), args),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hand_over::testing::{entry, gone, stray_process};

    const MOVABLE: HandOverCheck = HandOverCheck {
        in_progress: false,
        own_turn: true,
        peer_turn: false,
        turn_can_move: true,
        can_report: true,
    };

    #[test]
    fn a_turn_moves_only_when_nothing_speaks_against_it() {
        assert_eq!(hand_over_refusal(MOVABLE, "codex"), None);
        for (check, says) in [
            (
                HandOverCheck {
                    own_turn: false,
                    ..MOVABLE
                },
                "no turn is running",
            ),
            (
                HandOverCheck {
                    own_turn: false,
                    peer_turn: true,
                    ..MOVABLE
                },
                "started by another agent",
            ),
            // The user's own prompt waits behind the peer's turn.
            (
                HandOverCheck {
                    peer_turn: true,
                    ..MOVABLE
                },
                "started by another agent",
            ),
            (
                HandOverCheck {
                    in_progress: true,
                    ..MOVABLE
                },
                "already in progress",
            ),
            (
                HandOverCheck {
                    turn_can_move: false,
                    ..MOVABLE
                },
                "the claude-cli backend",
            ),
            (
                HandOverCheck {
                    can_report: false,
                    ..MOVABLE
                },
                "send_to is not available",
            ),
        ] {
            let why = hand_over_refusal(check, "claude-cli").expect("refused");
            assert!(why.contains(says), "{why}");
        }
    }

    #[test]
    fn a_sub_agent_without_send_to_cannot_report() {
        let mut config: Config = toml::from_str(crate::config::tests_default_config()).unwrap();
        config.tools.enabled = vec!["bash".into(), "send_to".into()];
        let rules = crate::permissions::Ruleset::default();
        let mut persona = Persona::builtin_default();
        assert!(sub_agent_can_report(&config, &persona, &rules));

        persona.frontmatter.denied_tools = Some(vec!["send_to".into()]);
        assert!(!sub_agent_can_report(&config, &persona, &rules));
        persona.frontmatter.denied_tools = None;
        persona.frontmatter.allowed_tools = Some(vec!["bash".into()]);
        assert!(!sub_agent_can_report(&config, &persona, &rules));
        persona.frontmatter.allowed_tools = None;

        let mut denied = config.clone();
        denied.permissions.deny = vec!["send_to".into()];
        let deny = crate::permissions::Ruleset::from_config(&denied.permissions);
        assert!(!sub_agent_can_report(&config, &persona, &deny));

        config.tools.enabled = vec!["bash".into()];
        assert!(!sub_agent_can_report(&config, &persona, &rules));
    }

    #[test]
    fn only_backends_whose_requests_stand_alone_can_move() {
        let movable = |toml: &str| {
            let mut cfg: Config = toml::from_str(toml).unwrap();
            ai::build(&mut cfg, &ConfigSource::default())
                .unwrap()
                .turn_can_move()
        };
        std::env::set_var("AGENT_CLI_TEST_BG_KEY", "k");
        for (kind, more, expected) in [
            ("strata", "", true),
            ("ollama", "", true),
            ("\"llama.cpp\"", "", true),
            ("codex", "", true),
            ("claude", "", true),
            ("opencode", "", true),
            ("claude-cli", "keyless", false),
            ("codex-cli", "keyless", false),
            // No key means a local server, which runs the loop itself.
            ("opencode", "keyless", false),
        ] {
            let key = if more == "keyless" {
                ""
            } else {
                "api_key_env = \"AGENT_CLI_TEST_BG_KEY\"\n"
            };
            let toml = format!(
                "[provider]\nkind = \"{}\"\n[provider.{kind}]\nmodel = \"m\"\n{key}",
                kind.trim_matches('"')
            );
            assert_eq!(movable(&toml), expected, "{kind} {more}");
        }
    }

    #[test]
    fn the_sub_agent_is_launched_with_this_sessions_settings() {
        let setup = HandOverSetup {
            turn_can_move: true,
            launch_kind: "opencode-go".into(),
            kind: "opencode".into(),
            model: "m1".into(),
            config: toml::from_str(crate::config::tests_default_config()).unwrap(),
            slot: Arc::default(),
        };
        let mut persona = Persona::builtin_default();
        let group = crate::id::GroupId("g".into());
        let args = sub_agent_args(&setup, &persona, Some(&group), "bg-1".into());
        assert_eq!(args.name.as_deref(), Some("bg-1"));
        assert_eq!(args.group.as_deref(), Some("g"));
        // The alias, so that its endpoint defaults apply there too.
        assert_eq!(args.provider.as_deref(), Some("opencode-go"));
        assert_eq!(args.model.as_deref(), Some("m1"));
        assert_eq!(args.persona, None);
        assert!(args.exit_when_idle && args.await_hand_over);

        persona.source_path = Some("roles/dev.md".into());
        let args = sub_agent_args(&setup, &persona, None, "bg-2".into());
        assert!(args.persona.unwrap().is_absolute());
    }

    /// A sub-agent process to hand over, with the socket file a live one has.
    fn spare(dir: &Path) -> (SpareAgent, u32) {
        let pid = stray_process("exec sleep 60");
        let socket = dir.join(format!("{pid}.sock"));
        std::fs::write(&socket, "").unwrap();
        (SpareAgent::new(entry(pid, &socket)), pid)
    }

    /// Bring a hand-over for turn 1 to the point where the request waits.
    async fn offered(
        dir: &Path,
        slot: &HandOverSlot,
        jobs: &mut JoinSet<Report>,
    ) -> (HandOver, u32) {
        let mut h = HandOver::new();
        let (child, pid) = spare(dir);
        h.start(1, Some("P".into()), jobs, async move { Ok(child) });
        assert!(h.in_progress());
        let step = h.next().await;
        h.advance(step, slot, &CancelToken::default(), jobs);
        assert_eq!(jobs.join_next().await.unwrap().unwrap(), Report::silent());
        (h, pid)
    }

    #[tokio::test]
    async fn the_request_reaches_the_agent_and_its_success_ends_the_hand_over() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, mut jobs) = (HandOverSlot::default(), JoinSet::new());
        let (mut h, pid) = offered(dir.path(), &slot, &mut jobs).await;
        let request = slot.take(1).expect("offered for its turn");
        assert_eq!(request.child_prompt.as_deref(), Some("P"));
        request.child.keep();
        request
            .news
            .send(HandOverNews::Moved { child: "x".into() })
            .unwrap();
        let step = h.next().await;
        h.advance(step, &slot, &CancelToken::default(), &mut jobs);
        assert!(!h.in_progress());
        assert!(jobs.is_empty(), "the agent has said it");
        let mut cleanup = SpareAgent::new(entry(pid, &dir.path().join("none")));
        assert!(cleanup.end().await);
    }

    #[tokio::test]
    async fn a_turn_that_is_over_calls_the_hand_over_off_at_every_stage() {
        let dir = tempfile::tempdir().unwrap();
        let slot = HandOverSlot::default();

        // The request waits.
        let mut jobs = JoinSet::new();
        let (mut h, pid) = offered(dir.path(), &slot, &mut jobs).await;
        h.call_off(|_| false, &slot, &mut jobs);
        assert!(h.in_progress(), "the turn still runs");
        h.call_off(|turn| turn == 1, &slot, &mut jobs);
        assert!(!h.in_progress());
        assert!(slot.withdraw().is_none());
        let report = jobs.join_next().await.unwrap().unwrap();
        assert!(report.text.contains("stopped the unused"), "{report:?}");
        assert!(gone(pid).await);

        // The sub-agent is still starting.
        let mut jobs = JoinSet::new();
        let (go, wait) = oneshot::channel::<()>();
        let (child, pid) = spare(dir.path());
        let mut h = HandOver::new();
        h.start(1, None, &mut jobs, async move {
            let _ = wait.await;
            Ok(child)
        });
        h.call_off(|_| true, &slot, &mut jobs);
        assert!(!h.in_progress(), "a new one may begin");
        go.send(()).unwrap();
        let report = jobs.join_next().await.unwrap().unwrap();
        assert!(report.text.contains("stopped the unused"), "{report:?}");
        assert!(gone(pid).await);

        // The agent has the request: its news settles it.
        let mut jobs = JoinSet::new();
        let (mut h, pid) = offered(dir.path(), &slot, &mut jobs).await;
        let request = slot.take(1).unwrap();
        h.call_off(|_| true, &slot, &mut jobs);
        assert!(h.in_progress());
        request
            .news
            .send(HandOverNews::Unused {
                child: Box::new(request.child),
                why: "the turn was cancelled".into(),
            })
            .unwrap();
        let step = h.next().await;
        h.advance(step, &slot, &CancelToken::default(), &mut jobs);
        assert!(!h.in_progress());
        jobs.join_next().await.unwrap().unwrap();
        assert!(gone(pid).await);
    }

    #[tokio::test]
    async fn a_sub_agent_that_does_not_start_leaves_the_turn_alone() {
        let (slot, mut jobs) = (HandOverSlot::default(), JoinSet::new());
        let mut h = HandOver::new();
        h.start(1, None, &mut jobs, async { Err("no such model".into()) });
        let step = h.next().await;
        h.advance(step, &slot, &CancelToken::default(), &mut jobs);
        assert!(!h.in_progress());
        assert!(slot.withdraw().is_none());
        let report = jobs.join_next().await.unwrap().unwrap();
        assert!(report.failed && report.text.contains("no such model"));
    }

    #[tokio::test]
    async fn a_cancel_that_crossed_the_confirmation_is_told_the_truth() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, mut jobs) = (HandOverSlot::default(), JoinSet::new());
        let (mut h, pid) = offered(dir.path(), &slot, &mut jobs).await;
        let request = slot.take(1).unwrap();
        request.child.keep();
        request
            .news
            .send(HandOverNews::Moved {
                child: "kid".into(),
            })
            .unwrap();
        let cancel = CancelToken::default();
        cancel.cancel_own(1);
        let step = h.next().await;
        h.advance(step, &slot, &cancel, &mut jobs);
        let report = jobs.join_next().await.unwrap().unwrap();
        assert!(report.text.contains("already moved to kid"), "{report:?}");
        let mut cleanup = SpareAgent::new(entry(pid, &dir.path().join("none")));
        assert!(cleanup.end().await);
    }

    #[tokio::test]
    async fn leaving_the_session_takes_the_unused_sub_agent_back() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, mut jobs) = (HandOverSlot::default(), JoinSet::new());
        let (mut h, pid) = offered(dir.path(), &slot, &mut jobs).await;
        let child = h.close(&slot).await.expect("still ours");
        drop(child);
        assert!(gone(pid).await);
        assert!(h.close(&slot).await.is_none());
    }
}
