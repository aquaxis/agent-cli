//! Test helper: `MockProvider` that returns scripted `ProviderEvent` sequences.
use std::sync::Mutex;

use super::*;

pub struct MockProvider {
    pub model: String,
    scripts: Mutex<Vec<Vec<ProviderEvent>>>,
}

impl MockProvider {
    /// `scripts[i]` is the event sequence emitted on the i-th `complete_stream` call.
    pub fn new(scripts: Vec<Vec<ProviderEvent>>) -> Self {
        Self {
            model: "mock".into(),
            scripts: Mutex::new(scripts),
        }
    }
}

#[async_trait]
impl Provider for MockProvider {
    fn name(&self) -> &str {
        "mock"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: true,
            tool_use: true,
            thinking: false,
        }
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn turn_can_move(&self) -> bool {
        true
    }

    async fn complete_stream(
        &self,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<EventStream<'_>> {
        let mut guard = self.scripts.lock().unwrap();
        let events = if guard.is_empty() {
            vec![ProviderEvent::Done]
        } else {
            guard.remove(0)
        };
        let stream = futures::stream::iter(events);
        Ok(Box::pin(stream))
    }
}
