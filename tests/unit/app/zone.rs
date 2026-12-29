use super::*;
use crate::app::tests::{test_indicator, test_state_with_indicator, CaptureSink};
use std::process::{Command, Stdio};
use std::time::Instant;

/// Set in the process that takes the locks.
const LOCKS_HERE: &str = "AGENT_CLI_TEST_LOCK_ORDER";

/// A writer holds the screen and asks for the zone, as every print does, while
/// another thread disarms.
fn disarm_against_a_writer() {
    let indicator = test_indicator(&CaptureSink::default());
    zone_arm(&test_state_with_indicator(Arc::new(std::sync::Mutex::new(
        indicator,
    ))));
    let screen = lock_screen();
    let (started, disarming) = std::sync::mpsc::channel();
    let disarm = std::thread::spawn(move || {
        started.send(()).unwrap();
        zone_disarm();
    });
    disarming.recv().unwrap();
    // Time for the other thread to come to the lock it has to wait for.
    std::thread::sleep(Duration::from_millis(500));
    assert!(zone_armed(), "the zone stands until its rows are written");
    drop(screen);
    disarm.join().unwrap();
    assert!(!zone_armed(), "and is gone afterwards");
}

/// The locks and the armed zone belong to the whole process, and two threads
/// that wait for each other never come back. So this test runs itself once more
/// in a process of its own, which no other test shares and which can be killed.
#[test]
fn a_disarm_and_a_writer_do_not_wait_for_each_other() {
    if std::env::var_os(LOCKS_HERE).is_some() {
        return disarm_against_a_writer();
    }
    let name = "app::zone::tests::a_disarm_and_a_writer_do_not_wait_for_each_other";
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name])
        .env(LOCKS_HERE, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let mut hangs = false;
    while !hangs && child.try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(20));
        hangs = start.elapsed() > Duration::from_secs(20);
    }
    if hangs {
        child.kill().unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(!hangs, "the two threads wait for each other");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && said.contains("1 passed"),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
