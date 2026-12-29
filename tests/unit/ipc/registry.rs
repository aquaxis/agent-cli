use super::*;

fn sample(group: Option<GroupId>) -> RegistryEntry {
    RegistryEntry {
        id: AgentId::new(),
        name: Some("a".into()),
        group,
        pid: 1,
        started_at: Utc::now(),
        provider: "ollama".into(),
        model: "m".into(),
        socket: PathBuf::from("/tmp/a.sock"),
        persona: None,
        ancestors: Vec::new(),
        turn: None,
    }
}

/// Lineage survives a round trip, and an agent nobody spawned writes the
/// same JSON it wrote before lineage existed.
#[test]
fn lineage_roundtrips_and_stays_out_of_an_unparented_entry() {
    let root = AgentId::new();
    let mut entry = sample(None);
    entry.ancestors = vec![root.clone()];
    let raw = serde_json::to_string(&entry).unwrap();
    let back: RegistryEntry = serde_json::from_str(&raw).unwrap();
    assert_eq!(back.parent().map(AgentId::as_str), Some(root.as_str()));
    assert_eq!(back.depth(), 1);

    let unparented = serde_json::to_string(&sample(None)).unwrap();
    assert!(
        !unparented.contains("ancestors"),
        "an agent a human started must serialise as it always did: {unparented}"
    );
}

/// An entry without ancestors loads as a root (the older-version shape).
#[test]
fn an_entry_without_ancestors_loads_as_a_root() {
    let old = r#"{
            "id": "agent-01ABC",
            "name": "old",
            "pid": 1,
            "started_at": "2026-01-01T00:00:00Z",
            "provider": "ollama",
            "model": "m",
            "socket": "/tmp/old.sock",
            "persona": null
        }"#;
    let entry: RegistryEntry = serde_json::from_str(old).expect("older files must still load");
    assert!(entry.ancestors.is_empty());
    assert_eq!(entry.depth(), 0);
    assert!(entry.parent().is_none());
    // The degrade rule: absence in the file is absence in the entry, so
    // the parent's row falls back to the name-and-operating-time face.
    assert!(entry.turn.is_none());
}

/// The turn state survives the same file round trip every other
/// transport shares, and an idle entry omits the key.
#[test]
fn the_turn_state_survives_the_registry_round_trip() {
    let mut busy = sample(None);
    busy.turn = Some("tool bash".into());
    let raw = serde_json::to_string(&busy).unwrap();
    assert!(raw.contains("\"turn\""), "{raw}");
    let back: RegistryEntry = serde_json::from_str(&raw).unwrap();
    assert_eq!(back.turn.as_deref(), Some("tool bash"));

    let idle = sample(None);
    let raw = serde_json::to_string(&idle).unwrap();
    assert!(!raw.contains("\"turn\""), "{raw}");
    let back: RegistryEntry = serde_json::from_str(&raw).unwrap();
    assert!(back.turn.is_none());
}

#[test]
fn the_tree_helpers_answer_children_and_descendants() {
    let root = AgentId::new();
    let child = AgentId::new();
    let grandchild = AgentId::new();

    let mut c = sample(None);
    c.id = child.clone();
    c.ancestors = vec![root.clone()];
    let mut g = sample(None);
    g.id = grandchild.clone();
    g.ancestors = vec![root.clone(), child.clone()];
    let outsider = sample(None);

    assert_eq!(c.distance_from(&root), Some(1));
    assert_eq!(g.distance_from(&root), Some(2));
    assert_eq!(g.distance_from(&child), Some(1));
    assert_eq!(outsider.distance_from(&root), None);
    assert!(g.is_descendant_of(&root));
    assert!(!outsider.is_descendant_of(&root));
    // The chain is what makes a grandchild reachable even if the agent in
    // between has exited: nothing here consults the middle entry.
    assert_eq!(c.parent().map(AgentId::as_str), Some(root.as_str()));
    assert_eq!(g.parent().map(AgentId::as_str), Some(child.as_str()));
}

#[test]
fn the_ancestor_chain_survives_the_environment_encoding() {
    let a = AgentId::new();
    let b = AgentId::new();
    let encoded = ancestors_to_env(&[a.clone(), b.clone()]);
    assert_eq!(encoded, format!("{},{}", a.as_str(), b.as_str()));
    // Decoding happens through the environment, so exercise the parser the
    // same way `ancestors_from_env` does.
    let decoded: Vec<AgentId> = encoded
        .split(',')
        .filter_map(|s| s.trim().parse::<AgentId>().ok())
        .collect();
    assert_eq!(decoded.len(), 2);
    assert_eq!(decoded[1].as_str(), b.as_str());
}

#[test]
fn entry_roundtrips_with_group() {
    let entry = sample(Some(GroupId("team".into())));
    let raw = serde_json::to_string(&entry).unwrap();
    assert!(raw.contains("\"group\""));
    let back: RegistryEntry = serde_json::from_str(&raw).unwrap();
    assert_eq!(back.group.as_ref().map(GroupId::as_str), Some("team"));
}

#[test]
fn ungrouped_entry_omits_group_key() {
    let entry = sample(None);
    let raw = serde_json::to_string(&entry).unwrap();
    assert!(!raw.contains("\"group\""));
}

/// It has no socket, which nobody else's entry lacks while its process runs.
#[test]
fn the_entry_of_a_one_shot_stays_unlisted_until_its_process_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let mut ended = std::process::Command::new("true").spawn().unwrap();
    ended.wait().unwrap();
    let write = |pid: u32, socket: &Path| {
        let entry = testing::entry(pid, socket);
        let path = dir.path().join(format!("{}.json", entry.id));
        std::fs::write(&path, serde_json::to_vec(&entry).unwrap()).unwrap();
        path
    };
    let own = std::process::id();
    let one_shot = write(own, Path::new(""));
    let dead_one_shot = write(ended.id(), Path::new(""));
    let without_its_socket = write(own, &dir.path().join("gone.sock"));
    assert!(list_entries(dir.path()).unwrap().is_empty());
    assert!(one_shot.exists());
    assert!(!dead_one_shot.exists());
    assert!(!without_its_socket.exists());
}

#[test]
fn legacy_entry_without_group_loads() {
    // A registry JSON written before the group feature has no `group` key.
    let legacy = r#"{
            "id": "agent-01",
            "name": "old",
            "pid": 1,
            "started_at": "2026-01-01T00:00:00Z",
            "provider": "ollama",
            "model": "m",
            "socket": "/tmp/old.sock",
            "persona": null
        }"#;
    let parsed: RegistryEntry = serde_json::from_str(legacy).unwrap();
    assert!(parsed.group.is_none());
}
