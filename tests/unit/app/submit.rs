use super::*;

fn customs() -> Vec<String> {
    ["review", "deploy", "deliver", "help"]
        .map(String::from)
        .to_vec()
}

fn class(line: &str) -> LineClass {
    classify_submission(line, true, &customs())
}

#[test]
fn what_belongs_to_the_conversation_is_queued() {
    for line in [
        "explain this",
        "  explain this  ",
        "/clear",
        "/reset",
        "/reload-persona",
        // A custom command, by name and by a prefix only it has.
        "/review",
        "/review src/main.rs",
        "/rev src/main.rs",
    ] {
        assert_eq!(class(line), LineClass::Queue, "{line}");
    }
}

#[test]
fn every_other_builtin_and_what_only_prints_runs_at_once() {
    for cmd in BUILTIN_COMMANDS {
        let expected = match *cmd {
            "clear" | "reset" | "reload-persona" => LineClass::Queue,
            "cancel" => LineClass::Cancel,
            _ => LineClass::Now,
        };
        assert_eq!(class(&format!("/{cmd}")), expected, "/{cmd}");
        assert_eq!(class(&format!("/{cmd} arg")), expected, "/{cmd} arg");
    }
    // Unknown, ambiguous (deploy / deliver), and a bare `!`.
    for line in ["/nope", "/de", "/", "!", "!  "] {
        assert_eq!(class(line), LineClass::Now, "{line}");
    }
}

#[test]
fn a_bang_line_is_a_shell_command_only_while_the_shell_is_on() {
    assert_eq!(class("!ls"), LineClass::Shell);
    assert_eq!(
        classify_submission("!ls", false, &customs()),
        LineClass::Queue
    );
    assert_eq!(class("   "), LineClass::Blank);
}

#[test]
fn a_busy_prompt_routes_each_class_its_own_way() {
    use LineClass::*;
    for (class, route) in [
        (Blank, Route::Ignore),
        (Shell, Route::Run),
        (Now, Route::Run),
        (Queue, Route::Queue),
        (Cancel, Route::Cancel),
    ] {
        assert_eq!(route_submission(class, true, false), route, "{class:?}");
        // At rest every line takes the one submit path.
        assert_eq!(route_submission(class, false, false), Route::Run);
    }
    // One `!` command at a time; nothing else minds it.
    assert_eq!(route_submission(Shell, true, true), Route::RefuseShell);
    assert_eq!(route_submission(Now, true, true), Route::Run);
    assert_eq!(route_submission(Queue, true, true), Route::Queue);
}

#[test]
fn the_queue_keeps_the_order_and_counts_what_it_drops() {
    let mut q = LineQueue::default();
    assert!(q.is_empty());
    assert_eq!(q.drop_all(), None, "nothing dropped, nothing said");
    for l in ["one", "/clear", "two"] {
        q.push(l.to_string());
    }
    assert_eq!(q.pop().as_deref(), Some("one"));
    assert_eq!(q.pop().as_deref(), Some("/clear"));
    assert_eq!(
        q.drop_all().as_deref(),
        Some("[info] 1 queued line dropped (still in the input history)")
    );
    assert!(q.is_empty());
    q.push("a".into());
    q.push("b".into());
    assert!(q.drop_all().unwrap().contains("2 queued lines dropped"));
}

#[test]
fn the_first_cancel_stops_the_shell_command_and_the_next_the_turn() {
    assert_eq!(cancel_target(Some(false), true), CancelTarget::Shell);
    // Asked already, not finished yet: the turn is next all the same.
    assert_eq!(cancel_target(Some(true), true), CancelTarget::Turn);
    assert_eq!(cancel_target(None, true), CancelTarget::Turn);
    assert_eq!(cancel_target(Some(false), false), CancelTarget::Shell);
    assert_eq!(cancel_target(Some(true), false), CancelTarget::Nothing);
    assert_eq!(cancel_target(None, false), CancelTarget::Nothing);
}

#[test]
fn a_turn_that_ends_beside_a_shell_command_leaves_the_prompt_to_it() {
    assert!(resting_state(true).is_shell());
    assert!(resting_state(false).is_ready());
}

#[test]
fn only_the_end_of_the_submitted_turn_releases_it() {
    let progress = TurnProgress::default();
    let mut own = OwnTurns::default();
    // An approval of another agent's turn: nothing was submitted, so that
    // turn's end is what the prompt waits for.
    assert!(own.all_ended(&progress));

    own.submit();
    progress.turn_started(0);
    assert!(progress.peer_open());
    progress.turn_ended(0);
    assert!(!progress.peer_open());
    assert!(!own.all_ended(&progress), "a peer's turn ended, not ours");
    progress.turn_started(1);
    assert!(!progress.peer_open());
    progress.turn_ended(1);
    assert!(own.all_ended(&progress));

    // A cancelled turn still ends: its end does not release the next one.
    own.submit();
    own.submit();
    progress.turn_ended(2);
    assert!(!own.all_ended(&progress));
    progress.turn_ended(3);
    assert!(own.all_ended(&progress));
}

#[test]
fn the_queued_notice_stays_on_one_row() {
    assert_eq!(queued_notice("next question", 80), "[queued] next question");
    let long = queued_notice(&"word ".repeat(50), 40);
    assert!(crate::editor::str_display_width(&long) < 40, "{long}");
    assert!(long.starts_with("[queued] word"));
}
