use super::*;

/// An entry for the process `pid`.
pub(crate) fn entry(pid: u32, socket: &Path) -> RegistryEntry {
    RegistryEntry {
        id: AgentId::new(),
        name: Some("test".into()),
        group: None,
        pid,
        started_at: Utc::now(),
        provider: "mock".into(),
        model: "mock".into(),
        socket: socket.to_path_buf(),
        persona: None,
        ancestors: Vec::new(),
        turn: None,
    }
}

pub(crate) async fn gone(pid: u32) -> bool {
    for _ in 0..100 {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}
