use super::*;
use std::cell::RefCell;

/// Capture what the OSC 52 route would write.
fn capture(text: &str, copy_command: &str) -> (Outcome, String) {
    let seen = RefCell::new(String::new());
    let outcome = copy(text, copy_command, |s| {
        seen.borrow_mut().push_str(s);
        Ok(())
    });
    (outcome, seen.into_inner())
}

#[test]
fn base64_matches_the_known_vectors() {
    // RFC 4648 §10.
    assert_eq!(base64(b""), "");
    assert_eq!(base64(b"f"), "Zg==");
    assert_eq!(base64(b"fo"), "Zm8=");
    assert_eq!(base64(b"foo"), "Zm9v");
    assert_eq!(base64(b"foob"), "Zm9vYg==");
    assert_eq!(base64(b"fooba"), "Zm9vYmE=");
    assert_eq!(base64(b"foobar"), "Zm9vYmFy");
}

#[test]
fn base64_handles_multibyte_text() {
    assert_eq!(base64("あ".as_bytes()), "44GC");
}

#[test]
fn osc52_has_the_expected_shape() {
    assert_eq!(osc52("foo", false), "\u{1b}]52;c;Zm9v\u{7}");
}

#[test]
fn osc52_is_wrapped_for_tmux() {
    let seq = osc52("foo", true);
    assert!(
        seq.starts_with("\u{1b}]52;c;Zm9v\u{7}"),
        "bare form first: {seq:?}"
    );
    assert!(
        seq.contains("\u{1b}Ptmux;\u{1b}\u{1b}]52;c;Zm9v\u{7}\u{1b}\\"),
        "wrapped form second: {seq:?}"
    );
    assert_eq!(
        seq.matches("]52;c;Zm9v").count(),
        2,
        "one payload, two forms: {seq:?}"
    );
}

#[test]
fn copying_writes_the_sequence_and_reports_size_and_route() {
    let (outcome, written) = capture("hello\nworld", "");
    assert_eq!(
        outcome,
        Outcome::Sent {
            bytes: 11,
            lines: 2,
            route: Route::Osc52
        }
    );
    assert!(
        written.contains("]52;c;"),
        "the sequence was written: {written:?}"
    );
    let msg = outcome.message();
    assert!(msg.contains("2 lines"), "{msg}");
    assert!(msg.contains("osc52"), "{msg}");
    assert!(!msg.contains("hello"), "the text must not be echoed: {msg}");
}

#[test]
fn an_empty_selection_copies_nothing() {
    let (outcome, written) = capture("", "");
    assert_eq!(outcome, Outcome::Empty);
    assert!(written.is_empty(), "nothing goes to the terminal");
    assert_eq!(outcome.message(), "nothing selected");
    // And the REPL does not print it: an empty report is no report.
    assert!(outcome.is_empty(), "the display skips it");
    assert!(!outcome.is_failure(), "it is not an error either");
}

#[test]
fn an_oversized_selection_is_refused_not_truncated() {
    let big = "x".repeat(OSC52_LIMIT + 1);
    let (outcome, written) = capture(&big, "");
    assert_eq!(
        outcome,
        Outcome::TooLarge {
            bytes: OSC52_LIMIT + 1,
            limit: OSC52_LIMIT
        }
    );
    assert!(written.is_empty(), "a partial copy is worse than none");
    assert!(
        outcome.message().contains("copy_command"),
        "the way out is named"
    );
    // One byte under the limit still goes.
    let ok = "x".repeat(OSC52_LIMIT);
    let (outcome, written) = capture(&ok, "");
    assert!(matches!(outcome, Outcome::Sent { .. }));
    assert!(!written.is_empty());
}

#[test]
fn a_configured_command_is_used_instead_of_the_terminal() {
    let file = std::env::temp_dir().join(format!("agent-cli-clip-{}", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let cmd = format!("cat > {}", file.display());
    let (outcome, written) = capture("piped text", &cmd);
    assert!(
        matches!(
            outcome,
            Outcome::Sent {
                route: Route::Command(_),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert!(written.is_empty(), "the terminal route is not used as well");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "piped text");
    let _ = std::fs::remove_file(&file);
}

#[test]
fn a_failing_command_is_reported_rather_than_falling_back() {
    let (outcome, written) = capture("text", "exit 3");
    match &outcome {
        Outcome::Failed { route, reason } => {
            assert_eq!(route, &Route::Command("exit 3".to_string()));
            assert!(reason.contains('3'), "the exit status is named: {reason}");
        }
        other => panic!("expected a failure, got {other:?}"),
    }
    assert!(
        written.is_empty(),
        "a broken copy_command must not silently fall back to the terminal"
    );
    assert!(outcome.is_failure());
}

#[test]
fn a_command_larger_than_the_osc52_limit_is_still_allowed() {
    // The limit belongs to the escape sequence, not to a pipe.
    let big = "x".repeat(OSC52_LIMIT + 10);
    let (outcome, _) = capture(&big, "cat > /dev/null");
    assert!(matches!(outcome, Outcome::Sent { .. }), "{outcome:?}");
}
