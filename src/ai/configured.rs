//! The provider a section of the user's own below `[provider]` describes.
//!
//! No new wire is spoken here: `api = "openai"` is the Chat Completions wire
//! `CodexProvider` puts on the line, `api = "anthropic"` the Messages wire of
//! `ClaudeProvider`. This module only carries the section into the matching
//! constructor — a configured provider answers as the constructor's kind would,
//! under the name of its section.

use crate::ai::claude::ClaudeProvider;
use crate::ai::codex::CodexProvider;
use crate::ai::Provider;
use crate::config::{ConfiguredProvider, Wire};
use crate::error::Result;

/// The provider `section` describes, on the wire its `api` names.
///
/// `model` and `base_url` are carried in the same way: the wire's constructor
/// would fill them with the kind's defaults, and a configured provider has no
/// defaults. `ai::build` checks the section first (`Config::resolve_kind`), so
/// what reaches here satisfies both keys.
pub fn build(section: &ConfiguredProvider) -> Result<Box<dyn Provider>> {
    let entry = crate::config::ProviderEntry {
        model: Some(section.model.clone()),
        base_url: Some(section.base_url.clone()),
        api_key_env: section.api_key_env.clone(),
        temperature: section.temperature,
        request_timeout_secs: section.request_timeout_secs,
        ..Default::default()
    };
    Ok(match section.wire {
        Wire::OpenAi => Box::new(CodexProvider::from_parts(section.name.clone(), entry)?),
        Wire::Anthropic => Box::new(ClaudeProvider::from_parts(section.name.clone(), entry)?),
    })
}
