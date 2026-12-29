use std::future::pending;

use super::*;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn the_script_is_of_the_branch_the_installer_uses() {
    let main = "https://raw.githubusercontent.com/aquaxis/aiprj/main/install.sh";
    assert_eq!(script_url(None), main);
    assert_eq!(script_url(Some("")), main);
    assert_eq!(
        script_url(Some("feat/x")),
        "https://raw.githubusercontent.com/aquaxis/aiprj/feat/x/install.sh"
    );
}

#[test]
fn the_target_is_never_an_option_and_has_no_tilde() {
    assert_eq!(target(Path::new(".")), Path::new("."));
    assert_eq!(target(Path::new("a b")), Path::new("a b"));
    assert_eq!(target(Path::new("-x")), Path::new("./-x"));
    let home = PathBuf::from(shellexpand::tilde("~").as_ref());
    assert_eq!(target(Path::new("~/x")), home.join("x"));
}

#[test]
fn only_files_that_are_there_are_named() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(replaced_files(&dir.join("absent")).is_empty());
    write(&dir.join(".aiprj/instructions.md"), "mine");
    write(&dir.join(".claude/settings.local.json"), "{}");
    assert!(replaced_files(dir).is_empty());

    let settings = dir.join(".claude/settings.json");
    write(&settings, "{}");
    assert_eq!(replaced_files(dir), [settings.display().to_string()]);
    let config = dir.join(CONFIG);
    write(&config, "");
    assert_eq!(
        replaced_files(dir),
        [config.display().to_string(), settings.display().to_string()]
    );
}

#[test]
fn a_link_is_named_with_the_file_it_leads_to() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join(CONFIG);
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    // It leads nowhere, and still counts.
    std::os::unix::fs::symlink("/absent/shared.toml", &config).unwrap();
    assert_eq!(
        replaced_files(tmp.path()),
        [format!(
            "{} (a link to /absent/shared.toml)",
            config.display()
        )]
    );
}

/// The stand-in writes down its arguments and what is beside it.
#[tokio::test]
async fn the_installer_gets_the_directory_as_one_argument() {
    let tmp = tempfile::tempdir().unwrap();
    let seen = tmp.path().join("seen");
    let script = format!(
        "{{ printf '%s\\n' \"$@\"; ls -A \"${{0%/*}}\"; echo \"$0\"; cat; }} > '{}'",
        seen.display()
    );
    for dir in ["/a dir/with  spaces", "./-x", "$(id);'\"*"] {
        install(&script, Path::new(dir), pending()).await.unwrap();
        let seen = std::fs::read_to_string(&seen).unwrap();
        let lines: Vec<&str> = seen.lines().collect();
        assert_eq!(lines[..3], ["--", dir, "install.sh"]);
        assert_eq!(lines.len(), 4, "stdin must be empty: {seen}");
        let script_dir = Path::new(lines[3]).parent().unwrap();
        assert!(!script_dir.exists(), "{script_dir:?} was left behind");
    }
}

#[tokio::test]
async fn a_failed_installer_is_an_error_with_its_status() {
    let dir = Path::new("some/dir");
    let error = install("exit 3", dir, pending())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("exit status: 3"), "{error}");
    assert!(error.contains("some/dir"), "{error}");
    let error = install("kill -9 $$", dir, pending())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("signal: 9"), "{error}");
}

#[test]
fn a_missing_user_configuration_leads_to_setup() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    let notice = missing(&config).unwrap();
    assert!(notice.contains("`agent-cli setup`"), "{notice}");
    assert!(notice.contains(&config.display().to_string()), "{notice}");
    write(&config, "");
    assert_eq!(missing(&config), None);
}

/// `setup` refuses this one.
#[test]
fn a_user_configuration_that_is_a_dangling_link_has_to_be_repaired_first() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.toml");
    std::os::unix::fs::symlink("/absent/dotfiles.toml", &config).unwrap();
    let notice = missing(&config).unwrap();
    assert!(notice.contains("/absent/dotfiles.toml"), "{notice}");
    assert!(notice.contains("remove the link"), "{notice}");
    assert!(!notice.contains("creates it"), "{notice}");
}

/// The installer has begun once `begun` is there.
async fn begun(begun: &Path) {
    while !begun.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A signal to agent-cli alone reaches none of the programs the installer runs.
#[tokio::test]
async fn nothing_of_an_interrupted_installer_goes_on() {
    // As `sh` waits for curl, and with a program that does not heed SIGTERM and
    // writes into the temporary directory to the last.
    for work in [
        "sh -c 'sleep 1; touch \"$0/late\"' \"$2\"",
        "sh -c 'trap \"\" TERM; i=0; while [ $i -lt 100000 ]; do i=$((i+1)); \
             : > \"$TMPDIR/$i\"; done; touch \"$0/late\"' \"$2\"",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let started = tmp.path().join("started");
        let script = format!("echo \"$TMPDIR\" > \"$2/dir\"; touch \"$2/started\"\n{work}\n:");
        let error = install(&script, tmp.path(), begun(&started)).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains("interrupted"), "{error}");
        let own = std::fs::read_to_string(tmp.path().join("dir")).unwrap();
        assert!(!Path::new(own.trim()).exists(), "{own} was left behind");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!tmp.path().join("late").exists(), "{work} went on");
        assert!(!Path::new(own.trim()).exists(), "{own} came back");
    }
}

#[tokio::test]
async fn nothing_outlives_the_installer_however_it_ends() {
    let tmp = tempfile::tempdir().unwrap();
    let started = tmp.path().join("started");
    let late = |end: &str| format!("(sleep 1; touch \"$2/late\") & touch \"$2/started\"\n{end}");
    install(&late("exit 0"), tmp.path(), pending())
        .await
        .unwrap();
    install(&late("exit 3"), tmp.path(), pending())
        .await
        .unwrap_err();
    std::fs::remove_file(&started).unwrap();
    // Given up without a word, as by a panic.
    let script = late("wait");
    tokio::select! {
        _ = install(&script, tmp.path(), pending()) => panic!("it cannot be over"),
        _ = begun(&started) => {}
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!tmp.path().join("late").exists());
}

#[tokio::test]
async fn the_notice_names_only_what_the_installed_file_switches_on() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("new project");
    let config = dir.join(CONFIG);
    assert_eq!(notice(&config), None);

    let script = r#"mkdir -p "$2/.agent-cli"
printf '[runtime]\nauto_approve_tools = true\n[tools]\nenabled = ["bash", "spawn"]\n' > "$2/.agent-cli/config.toml""#;
    install(script, &dir, pending()).await.unwrap();
    let both = notice(&config).unwrap();
    assert!(both.contains("auto_approve_tools"), "{both}");
    assert!(both.contains("spawn"), "{both}");
    assert!(both.contains(&config.display().to_string()), "{both}");

    write(&config, "[runtime]\nauto_approve_tools = true\n");
    assert!(!notice(&config).unwrap().contains("spawn"));
    write(&config, "[tools]\nenabled = [\"spawn\"]\n");
    assert!(!notice(&config).unwrap().contains("auto_approve_tools"));
    for off in [
        "",
        "# auto_approve_tools = true, \"spawn\"\n",
        "[runtime]\nauto_approve_tools = false\n[tools]\nenabled = [\"bash\"]\n",
        "not toml",
    ] {
        write(&config, off);
        assert_eq!(notice(&config), None, "{off:?}");
    }
}
