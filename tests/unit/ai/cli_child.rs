use super::*;

/// A child that gets nothing but its output read.
fn child(script: &str) -> Child {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", script]);
    spawn_piped(cmd, "test", "sh").unwrap()
}

#[tokio::test]
async fn a_line_that_is_not_utf8_does_not_end_the_output() {
    let mut child = child("printf 'a\\n\\377b\\nc\\n'; printf 'a\\n\\377b\\nc\\n' >&2");
    let (tx, mut errors) = tokio::sync::mpsc::unbounded_channel();
    drain_stderr(&mut child, move |line| tx.send(line).is_ok()).unwrap();
    let mut stdout = take_stdout(&mut child, "test").unwrap();
    for expected in ["a", "\u{fffd}b", "c"] {
        assert_eq!(errors.recv().await.as_deref(), Some(expected));
        let line = stdout.next_line().await.unwrap();
        assert_eq!(line.as_deref(), Some(expected));
    }
    assert_eq!(errors.recv().await, None);
    assert_eq!(stdout.next_line().await.unwrap(), None);
}

#[tokio::test]
async fn a_line_that_was_read_in_part_is_not_lost() {
    let mut child = child("printf half; read -r go; echo ' and half'");
    let mut stdout = take_stdout(&mut child, "test").unwrap();
    let limit = Duration::from_millis(300);
    let read = tokio::time::timeout(limit, stdout.next_line()).await;
    assert!(read.is_err(), "the line has not ended");
    drop(child.stdin.take());
    let line = stdout.next_line().await.unwrap();
    assert_eq!(line.as_deref(), Some("half and half"));
}
