use super::*;

/// A bare `agent-cli update` builds from `main`, i.e. it is exactly
/// `agent-cli update --ref main`; an explicit ref still wins.
#[test]
fn target_ref_defaults_to_main() {
    assert_eq!(target_ref(None), "main");
    assert_eq!(target_ref(Some("v0.11.0")), "v0.11.0");
    assert_eq!(target_ref(Some("feat/x")), "feat/x");
    // An empty or whitespace-only `--ref` is not a ref; fall back.
    assert_eq!(target_ref(Some("")), "main");
    assert_eq!(target_ref(Some("  ")), "main");
    assert_eq!(target_ref(Some(" main ")), "main");
}

/// The default ref is a branch, so `cargo install` is invoked with
/// `--branch` rather than `--tag`.
#[test]
fn the_default_ref_is_treated_as_a_branch() {
    assert!(is_branch_ref(&target_ref(None)));
}

#[test]
fn repo_slug_parses_github_https() {
    assert_eq!(
        repo_slug("https://github.com/aquaxis/agent-cli"),
        Some(("aquaxis".into(), "agent-cli".into()))
    );
    assert_eq!(
        repo_slug("https://github.com/aquaxis/agent-cli.git/"),
        Some(("aquaxis".into(), "agent-cli".into()))
    );
    assert_eq!(repo_slug("https://example.com/x/y"), None);
}

#[test]
fn parse_semver_variants() {
    assert_eq!(parse_semver("v0.6.0"), Some((0, 6, 0)));
    assert_eq!(parse_semver("0.6.0"), Some((0, 6, 0)));
    assert_eq!(parse_semver("v1.2.3-rc1"), Some((1, 2, 3)));
    assert_eq!(parse_semver("0.6"), None);
    assert_eq!(parse_semver("x"), None);
}

#[test]
fn is_newer_compares_semver() {
    assert!(is_newer("v0.7.0", "0.6.0"));
    assert!(is_newer("0.6.1", "0.6.0"));
    assert!(is_newer("1.0.0", "0.6.0"));
    assert!(!is_newer("0.6.0", "0.6.0"));
    assert!(!is_newer("0.5.9", "0.6.0"));
    assert!(!is_newer("garbage", "0.6.0"));
}

#[test]
fn tag_from_release_json_extracts() {
    let body = r#"{"tag_name":"v0.6.0","name":"Release v0.6.0"}"#;
    assert_eq!(tag_from_release_json(body).as_deref(), Some("v0.6.0"));
    assert_eq!(tag_from_release_json("{}"), None);
}

#[test]
fn newest_tag_picks_max_by_semver_not_list_order() {
    let body = r#"[{"name":"v0.5.0"},{"name":"v0.6.0"},{"name":"v0.5.9"},{"name":"nightly"}]"#;
    assert_eq!(newest_tag_from_tags_json(body).as_deref(), Some("v0.6.0"));
    assert_eq!(newest_tag_from_tags_json("[]"), None);
}

#[test]
fn install_prefix_from_bin_layout() {
    assert_eq!(
        install_prefix(Path::new("/home/u/.local/bin/agent-cli")),
        Some(PathBuf::from("/home/u/.local"))
    );
}

#[test]
fn is_branch_ref_distinguishes_tag_from_branch() {
    assert!(is_branch_ref("main"));
    assert!(is_branch_ref("feat/x"));
    assert!(!is_branch_ref("v0.6.0"));
    assert!(!is_branch_ref("0.6.0"));
}
