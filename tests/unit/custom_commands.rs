use super::*;
use std::io::Write;
use tempfile::TempDir;

fn write_file(dir: &Path, name: &str, content: &str) {
    let p = dir.join(name);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut f = std::fs::File::create(&p).unwrap();
    f.write_all(content.as_bytes()).unwrap();
}

#[test]
fn discover_finds_md_files() {
    let dir = TempDir::new().unwrap();
    write_file(dir.path(), "a.md", "alpha");
    write_file(dir.path(), "b.md", "beta");
    write_file(dir.path(), "c.txt", "ignored");
    let cmds = discover(dir.path());
    let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["a", "b"]);
    assert_eq!(cmds[0].content, "alpha");
}

#[test]
fn discover_missing_dir_returns_empty() {
    let cmds = discover(Path::new("/nonexistent/dir/does/not/exist"));
    assert!(cmds.is_empty());
}

#[test]
fn expand_template_arguments() {
    let out = expand_template("Hello $ARGUMENTS", "world foo");
    assert_eq!(out, "Hello world foo");
}

#[test]
fn expand_template_positional() {
    let out = expand_template("$1 and $2 and $3", "alpha beta");
    assert_eq!(out, "alpha and beta and ");
}

#[test]
fn expand_template_at_file() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("target.txt");
    std::fs::write(&target, "FILE CONTENT").unwrap();
    let template = format!("Before @{} After", target.display());
    let out = expand_template(&template, "");
    assert!(out.contains("FILE CONTENT"), "{}", out);
    assert!(out.starts_with("Before "), "{}", out);
    assert!(out.ends_with(" After"), "{}", out);
}

#[test]
fn expand_template_at_missing_file() {
    let out = expand_template("See @/no/such/path/here.txt", "");
    assert!(
        out.contains("[error: cannot read @/no/such/path/here.txt]"),
        "{}",
        out
    );
}

#[test]
fn expand_template_combined() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("data.md");
    std::fs::write(&target, "DATA").unwrap();
    let template = format!("@{}\nQuestion: $ARGUMENTS", target.display());
    let out = expand_template(&template, "what is this?");
    assert!(out.contains("DATA"), "{}", out);
    assert!(out.contains("Question: what is this?"), "{}", out);
}

#[test]
fn resolve_dir_default_on_empty() {
    let p = resolve_dir("");
    assert_eq!(p, PathBuf::from(".agent-cli/commands"));
}

#[test]
fn resolve_dir_respects_override() {
    let p = resolve_dir("/tmp/cmds");
    assert_eq!(p, PathBuf::from("/tmp/cmds"));
}
