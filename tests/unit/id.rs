use super::*;

impl GroupId {
    /// Generate a fresh, collision-resistant group id (`group-<ULID>`).
    /// Reserved for auto-created groups (a launcher forming a cohort id for its
    /// spawned children); no caller forms one yet, so it stands with the tests.
    fn generate() -> Self {
        GroupId(format!("group-{}", Ulid::new()))
    }
}

#[test]
fn unique_ids() {
    let a = AgentId::new();
    let b = AgentId::new();
    assert_ne!(a, b);
    assert!(a.as_str().starts_with("agent-"));
}

#[test]
fn parse_roundtrip() {
    let id = AgentId::new();
    let s = id.to_string();
    let parsed: AgentId = s.parse().unwrap();
    assert_eq!(id, parsed);
}

#[test]
fn group_generate_and_parse() {
    let g = GroupId::generate();
    assert!(g.as_str().starts_with("group-"));
    let parsed: GroupId = "team".parse().unwrap();
    assert_eq!(parsed.as_str(), "team");
    assert!("".parse::<GroupId>().is_err());
}
