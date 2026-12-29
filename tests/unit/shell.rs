use super::*;
use tokio::io::AsyncWriteExt;

#[test]
fn a_leading_bang_is_a_shell_command() {
    assert_eq!(classify_line("!ls -la", true), Line::Shell("ls -la"));
    // The line arrives trimmed, but leading blanks must not defeat it.
    assert_eq!(classify_line("   !echo hi", true), Line::Shell("echo hi"));
    assert_eq!(classify_line("!  echo hi", true), Line::Shell("echo hi"));
}

#[test]
fn a_bang_alone_asks_for_usage() {
    assert_eq!(classify_line("!", true), Line::ShellUsage);
    assert_eq!(classify_line("!   ", true), Line::ShellUsage);
}

#[test]
fn everything_else_keeps_its_meaning() {
    assert_eq!(classify_line("/help", true), Line::Command("help"));
    assert_eq!(classify_line("", true), Line::Empty);
    assert_eq!(classify_line("   ", true), Line::Empty);
    // A `!` that is not first is ordinary text, not a command.
    assert_eq!(
        classify_line("what does ! mean", true),
        Line::Prompt("what does ! mean")
    );
    assert_eq!(classify_line("really?!", true), Line::Prompt("really?!"));
}

#[test]
fn with_the_feature_off_a_bang_line_is_an_ordinary_prompt() {
    assert_eq!(classify_line("!ls", false), Line::Prompt("!ls"));
    assert_eq!(classify_line("!", false), Line::Prompt("!"));
    // The other arms are unaffected by the switch.
    assert_eq!(classify_line("/help", false), Line::Command("help"));
    assert_eq!(classify_line("hello", false), Line::Prompt("hello"));
}

fn outcome(status: ShellStatus, output: &str, truncated: bool) -> ShellOutcome {
    ShellOutcome {
        command: "git status --short".into(),
        status,
        output: output.into(),
        truncated,
    }
}

#[test]
fn the_context_message_carries_the_command_status_and_output() {
    let msg = context_message(&outcome(ShellStatus::Exited(0), " M src/app.rs\n", false));
    assert!(msg.contains("$ git status --short"), "{msg}");
    assert!(msg.contains("exit status: 0"), "{msg}");
    assert!(msg.contains(" M src/app.rs"), "{msg}");
    assert!(!msg.contains(TRUNCATED_MARK));
}

#[test]
fn a_failed_cancelled_or_timed_out_command_is_distinguishable() {
    let failed = context_message(&outcome(ShellStatus::Exited(2), "boom", false));
    assert!(failed.contains("exit status: 2"), "{failed}");
    let cancelled = context_message(&outcome(ShellStatus::Cancelled, "partial", false));
    assert!(cancelled.contains("cancelled by the user"), "{cancelled}");
    let timed = context_message(&outcome(
        ShellStatus::TimedOut { after_ms: 1000 },
        "",
        false,
    ));
    assert!(timed.contains("timed out after 1000 ms"), "{timed}");
    assert!(timed.contains("output: (none)"), "{timed}");
    let bad = context_message(&outcome(ShellStatus::Failed("nope".into()), "", false));
    assert!(bad.contains("could not be started: nope"), "{bad}");
}

#[test]
fn a_truncated_output_says_so() {
    let msg = context_message(&outcome(ShellStatus::Exited(0), "tail lines", true));
    assert!(msg.contains(TRUNCATED_MARK), "{msg}");
    assert!(msg.contains("tail lines"), "{msg}");
}

#[test]
fn cap_output_keeps_the_tail_and_reports_the_cut() {
    let small = "short output";
    assert_eq!(cap_output(small, 1), (small.to_string(), false));

    let big: String = (0..500).map(|i| format!("line {i}\n")).collect();
    let (capped, cut) = cap_output(&big, 1);
    assert!(cut);
    assert!(capped.len() <= 1024);
    assert!(
        capped.contains("line 499"),
        "the end of the output is what matters"
    );
    assert!(!capped.contains("line 0\n"));
    // The cut lands on a line boundary rather than mid-line.
    assert!(capped.starts_with("line "), "{capped:?}");
}

#[test]
fn cap_output_handles_degenerate_caps_and_multibyte_text() {
    let (empty, cut) = cap_output("anything", 0);
    assert!(cut);
    assert!(empty.is_empty());
    // Cutting must land on a character boundary, never inside a code point.
    let cjk = "あ".repeat(2000);
    let (capped, cut) = cap_output(&cjk, 1);
    assert!(cut);
    assert!(capped.chars().all(|c| c == 'あ'));
    assert!(capped.len() <= 1024);
}

fn cfg(timeout_ms: u64, max_output_kb: u64) -> ShellConfig {
    ShellConfig {
        enabled: true,
        timeout_ms,
        max_output_kb,
        context: true,
    }
}

#[tokio::test]
async fn a_job_without_a_group_of_its_own_is_ended_as_a_whole() {
    let dir = tempfile::tempdir().unwrap();
    let late = dir.path().join("late");
    // The first one ignores the request to end.
    let script = format!(
        "(trap '' TERM; sleep 1; sleep 1; touch {0}) & bash -c 'sleep 1.5; touch {0}'; true",
        late.display()
    );
    let mut child = Command::new("bash").args(["-c", &script]).spawn().unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    terminate(&mut child).await;
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert!(!late.exists(), "went on running");
}

#[tokio::test]
async fn a_tool_command_stays_in_the_group_of_agent_cli() {
    let mut child = tool_command("sleep 5").spawn().unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let group = unsafe { libc::getpgid(child.id().unwrap() as libc::pid_t) };
    terminate(&mut child).await;
    assert_eq!(group, unsafe { libc::getpgrp() });
}

async fn drain(run: &mut ShellRun) -> (Vec<String>, ShellStatus) {
    let mut lines = Vec::new();
    while let Some(line) = run.next().await {
        match line {
            ShellLine::Out(s) | ShellLine::Err(s) => lines.push(s),
            ShellLine::End(status) => return (lines, status),
        }
    }
    panic!("the run ended without a terminal status");
}

#[tokio::test]
async fn a_command_streams_its_output_and_reports_its_status() {
    let mut run = ShellRun::spawn("echo one; echo two 1>&2; exit 3", &cfg(5_000, 64));
    let (lines, status) = drain(&mut run).await;
    assert_eq!(lines, vec!["one", "two"]);
    assert_eq!(status, ShellStatus::Exited(3));
    let out = run.finish(status);
    assert_eq!(out.command, "echo one; echo two 1>&2; exit 3");
    assert!(out.output.contains("one") && out.output.contains("two"));
    assert!(!out.truncated);
}

#[tokio::test]
async fn a_line_that_is_not_utf8_does_not_end_the_output() {
    let command = "printf 'a\\n\\377b\\r\\n\\nc'";
    for redirect in ["", " 1>&2"] {
        let mut run = ShellRun::spawn(&format!("{command}{redirect}"), &cfg(5_000, 64));
        let (lines, status) = drain(&mut run).await;
        assert_eq!(lines, ["a", "\u{fffd}b", "", "c"]);
        assert_eq!(status, ShellStatus::Exited(0));
    }
}

#[tokio::test]
async fn a_line_that_was_read_in_part_is_not_lost() {
    let (mut command, output) = tokio::io::duplex(64);
    let (mut reader, mut begun) = (BufReader::new(output), Vec::new());
    command.write_all(b"half").await.unwrap();
    let read = next_line(&mut reader, &mut begun);
    let read = tokio::time::timeout(Duration::from_millis(50), read).await;
    assert!(read.is_err(), "the line has not ended");
    command.write_all(b" and half\n").await.unwrap();
    let line = next_line(&mut reader, &mut begun).await.unwrap();
    assert_eq!(line.as_deref(), Some("half and half"));
}

#[tokio::test]
async fn a_command_that_overruns_its_timeout_is_killed() {
    let mut run = ShellRun::spawn("sleep 30", &cfg(300, 64));
    let (_, status) = drain(&mut run).await;
    assert_eq!(status, ShellStatus::TimedOut { after_ms: 300 });
}

#[tokio::test]
async fn cancelling_ends_the_run_and_keeps_what_was_printed() {
    let mut run = ShellRun::spawn("echo first; sleep 30", &cfg(30_000, 64));
    // Wait for the first line, then cancel as the input loop would.
    let first = run.next().await;
    assert_eq!(first, Some(ShellLine::Out("first".into())));
    run.cancel();
    let (_, status) = drain(&mut run).await;
    assert_eq!(status, ShellStatus::Cancelled);
    let out = run.finish(ShellStatus::Cancelled);
    assert!(out.output.contains("first"), "partial output is kept");
}

#[tokio::test]
async fn one_cancel_stops_a_command_whose_output_is_backed_up() {
    // Nothing reads the output, so the runner is blocked handing a line
    // over when the request comes. The request must not be lost.
    let mut run = ShellRun::spawn("yes", &cfg(30_000, 1));
    tokio::time::timeout(Duration::from_secs(10), async {
        while run.rx.len() < 256 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the output backs up");
    assert!(!run.is_stopping());
    run.cancel();
    assert!(run.is_stopping());
    let (_, status) = tokio::time::timeout(Duration::from_secs(10), drain(&mut run))
        .await
        .expect("one request is enough");
    assert_eq!(status, ShellStatus::Cancelled);
}

#[tokio::test]
async fn the_model_copy_is_capped_while_the_command_still_runs_to_the_end() {
    // 400 lines of ~20 bytes against a 1 KiB cap: the run must complete and
    // keep only the tail.
    let mut run = ShellRun::spawn(
        "for i in $(seq 1 400); do echo line-$i; done",
        &cfg(10_000, 1),
    );
    let (lines, status) = drain(&mut run).await;
    assert_eq!(status, ShellStatus::Exited(0));
    assert_eq!(lines.len(), 400, "every line reached the screen");
    let out = run.finish(status);
    assert!(out.truncated, "the model's copy was cut");
    assert!(out.output.len() <= 1024);
    assert!(out.output.contains("line-400"), "the tail is what is kept");
    assert!(!out.output.contains("line-1\n"));
}
