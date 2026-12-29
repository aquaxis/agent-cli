use super::*;

#[tokio::test]
async fn an_agent_task_that_panics_is_a_failure() {
    let mut panics: AgentTask = tokio::spawn(async { panic!("on purpose") });
    let failure = agent_failure(&mut panics).await.unwrap();
    assert!(failure.contains("panicked"), "{failure}");
    let mut ends: AgentTask = tokio::spawn(async { Ok(()) });
    assert_eq!(agent_failure(&mut ends).await, None);
}
