use super::*;
use crate::app::tests::{test_indicator, test_state_with_indicator, CaptureSink};
use std::process::{Command, Stdio};
use std::time::Instant;

/// Set in the process that takes the locks.
const LOCKS_HERE: &str = "AGENT_CLI_TEST_LOCK_ORDER";

/// The zone is armed as for a turn.
fn arm() {
    let indicator = test_indicator(&CaptureSink::default());
    zone_arm(&test_state_with_indicator(Arc::new(std::sync::Mutex::new(
        indicator,
    ))));
}

/// Time for another thread to come to the lock it has to wait for.
fn let_it_wait() {
    std::thread::sleep(Duration::from_millis(500));
}

/// A writer holds the screen and asks for the zone, as every print does, while
/// another thread disarms.
fn disarm_against_a_writer() {
    arm();
    let screen = lock_screen();
    let (started, disarming) = std::sync::mpsc::channel();
    let disarm = std::thread::spawn(move || {
        started.send(()).unwrap();
        zone_disarm();
    });
    disarming.recv().unwrap();
    let_it_wait();
    assert!(zone_armed(), "the zone stands until its rows are written");
    drop(screen);
    disarm.join().unwrap();
    assert!(!zone_armed(), "and is gone afterwards");
}

/// The live screen comes back while a writer has it, then while a writer asks
/// for it, and at last after the end of the turn.
fn show_against_a_writer() {
    arm();
    zone_hide();
    let screen = lock_screen();
    let show = std::thread::spawn(zone_show);
    let_it_wait();
    assert!(!zone_on_screen(), "the show waits for the writer");
    drop(screen);
    show.join().unwrap();
    assert!(zone_on_screen());

    zone_hide();
    // Nobody can write the caret while this is held.
    let out = std::io::stdout().lock();
    let show = std::thread::spawn(zone_show);
    let_it_wait();
    assert!(zone_on_screen(), "the show is at the caret");
    let writer = std::thread::spawn(|| drop(lock_screen()));
    let_it_wait();
    let waits = !writer.is_finished();
    drop(out);
    assert!(waits, "the writer waits until the caret is written");
    show.join().unwrap();
    writer.join().unwrap();

    zone_hide();
    zone_disarm();
    assert!(zone_armed(), "the hand-over waits for the live screen");
    zone_show();
    assert!(!zone_armed(), "and is made up for with it");
}

/// The locks and the armed zone belong to the whole process, and two threads
/// that wait for each other never come back. So the test `name` runs itself once
/// more in a process of its own, which no other test shares and which can be
/// killed; there it does `locks`.
fn in_a_process_of_its_own(name: &str, locks: fn()) {
    if std::env::var_os(LOCKS_HERE).is_some() {
        return locks();
    }
    let name = format!("app::zone::tests::{name}");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name])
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

#[test]
fn a_disarm_and_a_writer_do_not_wait_for_each_other() {
    in_a_process_of_its_own(
        "a_disarm_and_a_writer_do_not_wait_for_each_other",
        disarm_against_a_writer,
    );
}

#[test]
fn a_show_keeps_the_screen_until_the_caret_is_written() {
    in_a_process_of_its_own(
        "a_show_keeps_the_screen_until_the_caret_is_written",
        show_against_a_writer,
    );
}
