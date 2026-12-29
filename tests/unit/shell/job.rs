use super::*;

async fn wait(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

#[tokio::test]
async fn a_dropped_command_is_ended_even_without_a_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let late = dir.path().join("late");
    let path = late.display();
    let command = format!("(sleep 1; touch {path}) & bash -c 'sleep 1; touch {path}'; true");
    let on_another_runtime = std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let job = {
            let _inside = runtime.enter();
            ToolJob::spawn(&command).unwrap()
        };
        std::thread::sleep(Duration::from_millis(300));
        drop(runtime);
        drop(job);
    });
    on_another_runtime.join().unwrap();
    wait(1_500).await;
    assert!(!late.exists(), "went on running");
}

#[tokio::test]
async fn a_command_is_asked_first_and_killed_if_it_does_not_listen() {
    let dir = tempfile::tempdir().unwrap();
    let (said, late) = (dir.path().join("said"), dir.path().join("late"));
    let command = format!(
        "(trap '' TERM; sleep 1; sleep 1; touch {}) & \
             trap 'echo bye; touch {}; exit' TERM; while :; do sleep 0.05; done",
        late.display(),
        said.display()
    );
    let job = ToolJob::spawn(&command).unwrap();
    wait(500).await;
    let begun = Instant::now();
    job.end().await;
    assert!(begun.elapsed() < Duration::from_secs(1));
    assert!(said.exists(), "it could not say goodbye");
    wait(2_000).await;
    assert!(!late.exists(), "went on running");
}

#[tokio::test]
async fn a_command_may_start_something_to_clean_up() {
    let dir = tempfile::tempdir().unwrap();
    let clean = dir.path().join("clean");
    let command = format!(
        "trap 'sleep 0.1 && touch {}; exit' TERM; while :; do sleep 0.05; done",
        clean.display()
    );
    let job = ToolJob::spawn(&command).unwrap();
    wait(500).await;
    job.end().await;
    assert!(clean.exists(), "its helper was ended");
}

#[tokio::test]
async fn a_background_job_of_a_finished_command_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let late = dir.path().join("late");
    let command = format!("(sleep 0.5; touch {}) >/dev/null 2>&1 &", late.display());
    let mut job = ToolJob::spawn(&command).unwrap();
    job.child.wait().await.unwrap();
    job.finished();
    wait(1_000).await;
    assert!(late.exists());
}

/// As a server that a client in the command has handed its output to.
#[tokio::test]
async fn a_stranger_with_the_output_pipe_is_left_alone() {
    let job = ToolJob::spawn("sleep 30").unwrap();
    let output = format!("/proc/{}/fd/1", job.child.id().unwrap());
    let output = std::fs::OpenOptions::new().write(true).open(output);
    let mut stranger = std::process::Command::new("sleep")
        .arg("30")
        .stdout(output.unwrap())
        .spawn()
        .unwrap();
    wait(200).await;
    job.end().await;
    wait(100).await;
    assert!(stranger.try_wait().unwrap().is_none(), "it was ended");
    stranger.kill().unwrap();
    stranger.wait().unwrap();
}

#[test]
fn a_later_process_with_the_same_pid_is_not_signalled() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let (process, parent) = look_at(child.id() as libc::pid_t).unwrap();
    assert_eq!(parent, std::process::id() as libc::pid_t);
    let earlier = Process {
        start: process.start - 1,
        ..process
    };
    earlier.signal(libc::SIGKILL);
    std::thread::sleep(Duration::from_millis(100));
    assert!(child.try_wait().unwrap().is_none(), "it was ended");
    process.signal(libc::SIGKILL);
    child.wait().unwrap();
    assert_eq!(look_at(process.pid), None);
}
