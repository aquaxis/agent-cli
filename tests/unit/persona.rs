use super::*;
use tempfile::TempDir;

#[test]
fn parse_persona_file() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("alice.md");
    std::fs::write(
        &path,
        "---\nname: alice\nrole: Code reviewer\nskills:\n  - Rust\n  - Static analysis\n---\nYou are a senior reviewer.",
    )
    .unwrap();
    let p = Persona::load(&path).unwrap();
    assert_eq!(p.frontmatter.role, "Code reviewer");
    assert_eq!(p.frontmatter.skills.len(), 2);
    assert!(p.body.contains("senior"));
}

#[test]
fn missing_role_errors() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("bad.md");
    std::fs::write(&path, "---\nname: bad\nrole: \n---\nbody").unwrap();
    let err = Persona::load(&path).unwrap_err();
    assert!(matches!(err, AppError::Persona(_)));
}

#[test]
fn builtin_used_when_nothing_specified() {
    let dir = TempDir::new().unwrap();
    let r = resolve(None, "", dir.path(), Some("none"), None).unwrap();
    assert!(r.builtin_used);
    assert!(!r.project_used);
    assert_eq!(r.persona.frontmatter.role, "General-purpose assistant");
}

/// A project persona, written as `.agent-cli/persona.md` under `dir`.
fn write_project_persona(dir: &Path, role: &str) -> PathBuf {
    let path = crate::config::local_persona_candidate_in(dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!("---\nname: project\nrole: {role}\n---\nProject instructions."),
    )
    .unwrap();
    path
}

/// A persona file at `<dir>/<name>.md`, the `<agents_dir>/<name>.md`
/// convention.
fn write_named_persona(dir: &Path, name: &str, role: &str) -> PathBuf {
    let path = dir.join(format!("{name}.md"));
    std::fs::write(&path, format!("---\nname: {name}\nrole: {role}\n---\nbody")).unwrap();
    path
}

/// With the three earlier steps missing, `.agent-cli/persona.md` is the
/// role the agent runs as — the directory states it.
#[test]
fn project_persona_is_used_when_nothing_else_matches() {
    let project = TempDir::new().unwrap();
    let agents = TempDir::new().unwrap();
    let path = write_project_persona(project.path(), "Project reviewer");

    let r = resolve(None, "", agents.path(), Some("unknown"), Some(&path)).unwrap();

    assert_eq!(r.persona.frontmatter.role, "Project reviewer");
    assert_eq!(r.persona.source_path.as_deref(), Some(path.as_path()));
    assert!(r.project_used);
    assert!(!r.builtin_used);
    // The body reaches the system prompt like any other persona's.
    assert!(r
        .persona
        .to_system_prompt()
        .contains("Project instructions."));
}

/// Every mechanism that resolves a persona today keeps winning — the
/// project file is additive, not a new top priority.
#[test]
fn explicit_and_named_personas_outrank_the_project_persona() {
    let project = TempDir::new().unwrap();
    let agents = TempDir::new().unwrap();
    let local = write_project_persona(project.path(), "Project reviewer");
    let explicit = write_named_persona(project.path(), "explicit", "Explicit role");
    let named = write_named_persona(agents.path(), "alice", "Named role");

    // 1. `--persona` wins.
    let r = resolve(
        Some(&explicit),
        "",
        agents.path(),
        Some("alice"),
        Some(&local),
    )
    .unwrap();
    assert_eq!(r.persona.frontmatter.role, "Explicit role");
    assert!(!r.project_used);

    // 2. `[runtime] persona_file` wins.
    let r = resolve(
        None,
        explicit.to_str().unwrap(),
        agents.path(),
        Some("alice"),
        Some(&local),
    )
    .unwrap();
    assert_eq!(r.persona.frontmatter.role, "Explicit role");
    assert!(!r.project_used);

    // 3. `<agents_dir>/<name>.md` wins — a spawned `--name alice` keeps its
    //    own role in a directory that happens to carry a project persona.
    let r = resolve(None, "", agents.path(), Some("alice"), Some(&local)).unwrap();
    assert_eq!(r.persona.frontmatter.role, "Named role");
    assert_eq!(r.persona.source_path.as_deref(), Some(named.as_path()));
    assert!(!r.project_used);
}

/// Absent is not an error — a missing `persona.md`, and a bare
/// `.agent-cli` directory, both fall through to the built-in default.
#[test]
fn absent_project_persona_falls_through_to_builtin() {
    let project = TempDir::new().unwrap();
    let agents = TempDir::new().unwrap();
    let candidate = crate::config::local_persona_candidate_in(project.path());

    // Nothing there at all.
    let r = resolve(None, "", agents.path(), None, Some(&candidate)).unwrap();
    assert!(r.builtin_used);
    assert!(!r.project_used);

    // A bare `.agent-cli` directory is not a match either.
    std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
    let r = resolve(None, "", agents.path(), None, Some(&candidate)).unwrap();
    assert!(r.builtin_used);
    assert!(!r.project_used);

    // Neither is a *directory* named persona.md.
    std::fs::create_dir(&candidate).unwrap();
    let r = resolve(None, "", agents.path(), None, Some(&candidate)).unwrap();
    assert!(r.builtin_used);
}

/// Present but malformed is an error naming the file — a wrong role must
/// not be presented as an intended one.
#[test]
fn malformed_project_persona_errors_instead_of_falling_back() {
    let agents = TempDir::new().unwrap();
    for bad in [
        "no frontmatter at all",
        "---\nname: x\nrole: \n---\nbody",
        "---\nrole: [unclosed\n---\nbody",
        "---\nname: x\n---\nbody",
    ] {
        let project = TempDir::new().unwrap();
        let path = crate::config::local_persona_candidate_in(project.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bad).unwrap();

        let err = resolve(None, "", agents.path(), None, Some(&path)).unwrap_err();
        assert!(
            matches!(err, AppError::Persona(_)),
            "expected a persona error for {bad:?}, got {err:?}"
        );
        // The file has to be named: nothing on the command line pointed
        // here, so the message is the only way to find it.
        let msg = err.to_string();
        assert!(
            msg.contains(&path.display().to_string()),
            "error for {bad:?} does not name the file: {msg}"
        );
    }
}

/// The candidate is a path, not a snapshot of existence — a `persona.md`
/// written after the candidate was resolved is picked up by the next
/// resolution, which is what makes `/reload-persona` work.
#[test]
fn a_persona_written_after_startup_is_picked_up_on_the_next_resolution() {
    let project = TempDir::new().unwrap();
    let agents = TempDir::new().unwrap();
    let candidate = crate::config::local_persona_candidate_in(project.path());

    let r = resolve(None, "", agents.path(), None, Some(&candidate)).unwrap();
    assert!(r.builtin_used);

    write_project_persona(project.path(), "Arrived later");

    let r = resolve(None, "", agents.path(), None, Some(&candidate)).unwrap();
    assert!(r.project_used);
    assert_eq!(r.persona.frontmatter.role, "Arrived later");
}

/// Document consistency check: all bundled sample personas must be
/// loadable via `Persona::load`.
#[test]
fn bundled_example_personas_parse() {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = manifest_dir.join("example").join("agents");
    let entries = std::fs::read_dir(&dir).expect("example/agents missing");
    let mut count = 0;
    for entry in entries {
        let entry = entry.unwrap();
        if entry.path().extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        let p = Persona::load(&entry.path())
            .unwrap_or_else(|e| panic!("failed to load {}: {e}", entry.path().display()));
        assert!(
            !p.frontmatter.role.trim().is_empty(),
            "{} has empty role",
            entry.path().display()
        );
        count += 1;
    }
    assert!(
        count >= 3,
        "expected at least 3 sample personas, found {count}"
    );
}
