//! The provider a section of the user's own below `[provider]` describes, and
//! — since the kinds on the table of built-in defaults answer as
//! [`ResolvedKind::Configured`] too — each of the four: `strata`, `maya`,
//! `coralbricks` and `llama.cpp`, with the defaults of the table laid over
//! what their section leaves unset.
//!
//! No new wire is spoken here: `api = "openai"` is the Chat Completions wire
//! `CodexProvider` puts on the line, `api = "anthropic"` the Messages wire of
//! `ClaudeProvider`. This module only carries the section into the matching
//! constructor — a configured provider answers as the constructor's kind would,
//! under the name of its section.

use crate::ai::claude::ClaudeProvider;
use crate::ai::codex::CodexProvider;
use crate::ai::Provider;
use crate::config::{ConfigSource, ConfiguredProvider, Wire};
use crate::error::Result;

/// The provider `section` describes, on the wire it named (or its kind's), the
/// diagnostics naming the configuration file `source` was read from, the way
/// the wire's own constructor names it for a kind of the program's.
///
/// `model` and `base_url` are carried in the same way: the wire's constructor
/// would fill them with the kind's defaults, and `ConfiguredProvider` already
/// holds the value the section and the kind's default leave in the key. Every
/// key of the section travels: the sampling keys too, so the openai wire can
/// write each one into the request body only when it is set.
pub fn build(section: &ConfiguredProvider, source: &ConfigSource) -> Result<Box<dyn Provider>> {
    let entry = crate::config::ProviderEntry {
        model: Some(section.model.clone()),
        base_url: Some(section.base_url.clone()),
        api_key_env: section.api_key_env.clone(),
        temperature: section.temperature,
        request_timeout_secs: section.request_timeout_secs,
        max_tokens: section.max_tokens,
        top_k: section.top_k,
        top_p: section.top_p,
        min_p: section.min_p,
        repeat_penalty: section.repeat_penalty,
        repeat_last_n: section.repeat_last_n,
        seed: section.seed,
        ..Default::default()
    };
    Ok(match section.wire {
        Wire::OpenAi => Box::new(CodexProvider::from_parts_with_source(
            section.name.clone(),
            entry,
            source,
        )?),
        Wire::Anthropic => Box::new(ClaudeProvider::from_parts_with_source(
            section.name.clone(),
            entry,
            source,
        )?),
    })
}
