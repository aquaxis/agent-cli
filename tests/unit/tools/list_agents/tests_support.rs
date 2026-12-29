//! Registry fixtures shared by the agent-management tools' tests.

use crate::id::AgentId;
use crate::ipc::registry::{RegistryEntry, RegistryHandle};
use crate::swarm::SpawnLimits;
use crate::tools::ToolCtx;
use chrono::Utc;
use std::path::{Path, PathBuf};

/// Register an agent whose pid is alive (this process') and whose socket
/// file exists, so `list_entries` keeps it. `ancestors` is the chain, root
/// first.
pub(crate) async fn register(dir: &Path, name: &str, ancestors: &[AgentId]) -> AgentId {
    let id = AgentId::new();
    let socket = dir.join(format!("{}.sock", id.as_str()));
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(&socket, b"").unwrap();
    let entry = RegistryEntry {
        id: id.clone(),
        name: Some(name.to_string()),
        group: None,
        pid: std::process::id(),
        started_at: Utc::now(),
        provider: "ollama".into(),
        model: "test-model".into(),
        socket,
        persona: None,
        ancestors: ancestors.to_vec(),
        turn: None,
    };
    let handle = RegistryHandle::register(dir, &entry).await.unwrap();
    // Keep the files after the handle drops: this is a fixture, not a run.
    std::mem::forget(handle);
    id
}

pub(crate) fn ctx(dir: &Path, me: AgentId, ancestors: &[AgentId]) -> ToolCtx {
    ToolCtx {
        self_id: me,
        group: None,
        registry_dir: PathBuf::from(dir),
        config_source: Default::default(),
        event_tx: None,
        ancestors: ancestors.to_vec(),
        spawn_limits: SpawnLimits {
            max_children: 4,
            max_depth: 2,
            exit_when_idle: true,
        },
        spawn_exit_when_idle: true,
    }
}
