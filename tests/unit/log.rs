use super::*;

#[tokio::test]
async fn an_entry_is_in_the_file_when_the_write_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let id = AgentId::new();
    let log = ConversationLog::open(dir.path(), &id).await.unwrap();
    let folder = dir.path().join(id.as_str());
    let file = std::fs::read_dir(folder).unwrap().next().unwrap().unwrap();
    for n in 1..=300 {
        log.write(LogEvent::User { text: "x" }).await.unwrap();
        let text = std::fs::read_to_string(file.path()).unwrap();
        assert!(text.ends_with('\n'), "entry {n} is not complete");
        assert_eq!(text.lines().count(), n);
    }
}
