use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{AppError, Result};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PersonaFrontmatter {
    #[serde(default)]
    pub name: Option<String>,
    pub role: String,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub denied_tools: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct Persona {
    pub frontmatter: PersonaFrontmatter,
    pub body: String,
    pub source_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonaSummary {
    pub role: String,
    pub skills: Vec<String>,
    pub description: Option<String>,
    pub source_path: Option<PathBuf>,
}

const BUILTIN_BODY: &str = "You are a general-purpose AI assistant running on agent-cli.\n\
Respond to user requests concisely and accurately, using tools as needed.";

impl Persona {
    pub fn builtin_default() -> Self {
        Persona {
            frontmatter: PersonaFrontmatter {
                name: Some("default".into()),
                role: "General-purpose assistant".into(),
                skills: vec!["Conversation".into(), "Tool execution".into()],
                description: Some("Built-in default persona".into()),
                model: None,
                temperature: None,
                allowed_tools: None,
                denied_tools: None,
            },
            body: BUILTIN_BODY.to_string(),
            source_path: None,
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            AppError::persona(format!(
                "failed to read persona file {}: {e}",
                path.display()
            ))
        })?;
        let (front, body) = split_frontmatter(&raw)?;
        let frontmatter: PersonaFrontmatter = serde_yaml::from_str(front)
            .map_err(|e| AppError::persona(format!("invalid YAML frontmatter: {e}")))?;
        if frontmatter.role.trim().is_empty() {
            return Err(AppError::persona(
                "`role` is required in persona frontmatter",
            ));
        }
        Ok(Persona {
            frontmatter,
            body: body.trim().to_string(),
            source_path: Some(path.to_path_buf()),
        })
    }

    pub fn to_system_prompt(&self) -> String {
        let mut s = String::new();
        s.push_str(BUILTIN_BODY);
        s.push_str("\n\n# Role\n");
        s.push_str(&self.frontmatter.role);
        if !self.frontmatter.skills.is_empty() {
            s.push_str("\n\n# Skills\n");
            for sk in &self.frontmatter.skills {
                s.push_str(&format!("- {sk}\n"));
            }
        }
        if let Some(desc) = &self.frontmatter.description {
            if !desc.trim().is_empty() {
                s.push_str("\n# Description\n");
                s.push_str(desc);
                s.push('\n');
            }
        }
        if !self.body.trim().is_empty() {
            s.push_str("\n# Details\n");
            s.push_str(&self.body);
        }
        s
    }

    pub fn summary(&self) -> PersonaSummary {
        PersonaSummary {
            role: self.frontmatter.role.clone(),
            skills: self.frontmatter.skills.clone(),
            description: self.frontmatter.description.clone(),
            source_path: self.source_path.clone(),
        }
    }
}

fn split_frontmatter(raw: &str) -> Result<(&str, &str)> {
    let raw = raw.trim_start_matches('\u{feff}');
    let stripped = raw.strip_prefix("---").ok_or_else(|| {
        AppError::persona("persona file must begin with YAML frontmatter (`---`)")
    })?;
    // Find next "---" delimiter
    let after_first = stripped.trim_start_matches('\n');
    let end = after_first
        .find("\n---")
        .ok_or_else(|| AppError::persona("missing closing `---` for YAML frontmatter"))?;
    let yaml = &after_first[..end];
    let rest = &after_first[end + 4..];
    let body = rest.trim_start_matches('\n');
    Ok((yaml, body))
}

#[derive(Debug, Clone)]
pub struct PersonaResolution {
    pub persona: Persona,
    pub builtin_used: bool,
    /// The project-local `.agent-cli/persona.md` is what resolved. Reported at
    /// load so a discovered persona is never a silent one.
    pub project_used: bool,
}

/// Resolve the persona this agent runs as. First hit wins:
///
/// 1. `--persona <path>` — explicit, missing is an error
/// 2. `[runtime] persona_file` — explicit, missing is an error
/// 3. `<agents_dir>/<name>.md` — convention, missing falls through
/// 4. `.agent-cli/persona.md` — the project's own role, missing falls through
/// 5. the built-in default
///
/// `project_persona` is the candidate path of step 4 (see
/// `config::local_persona_candidate_in`); its existence is tested here, so a
/// caller may hold the same candidate across a session. The two explicit
/// mechanisms error on a missing file because the user asked for that file;
/// the two conventions do not, because absent means "not configured". A
/// convention file that *exists* and fails to load is still an error — a wrong
/// role must not be presented as an intended one.
pub fn resolve(
    cli_path: Option<&Path>,
    runtime_persona_file: &str,
    agents_dir: &Path,
    name: Option<&str>,
    project_persona: Option<&Path>,
) -> Result<PersonaResolution> {
    if let Some(p) = cli_path {
        if !p.exists() {
            return Err(AppError::persona(format!(
                "persona file not found: {}",
                p.display()
            )));
        }
        return Ok(PersonaResolution {
            persona: Persona::load(p)?,
            builtin_used: false,
            project_used: false,
        });
    }
    if !runtime_persona_file.is_empty() {
        let p = crate::config::expand_path(runtime_persona_file)?;
        if !p.exists() {
            return Err(AppError::persona(format!(
                "persona file not found: {}",
                p.display()
            )));
        }
        return Ok(PersonaResolution {
            persona: Persona::load(&p)?,
            builtin_used: false,
            project_used: false,
        });
    }
    if let Some(n) = name {
        let candidate = agents_dir.join(format!("{n}.md"));
        if candidate.exists() {
            return Ok(PersonaResolution {
                persona: Persona::load(&candidate)?,
                builtin_used: false,
                project_used: false,
            });
        }
    }
    if let Some(p) = project_persona {
        if p.is_file() {
            // Nothing on the command line pointed here, so the error has to say
            // where "here" is: `Persona::load` names the file when it cannot be
            // read, but its frontmatter faults describe only the fault.
            let persona = Persona::load(p).map_err(|e| match e {
                AppError::Persona(msg) => {
                    AppError::persona(format!("project persona {}: {msg}", p.display()))
                }
                other => other,
            })?;
            return Ok(PersonaResolution {
                persona,
                builtin_used: false,
                project_used: true,
            });
        }
    }
    Ok(PersonaResolution {
        persona: Persona::builtin_default(),
        builtin_used: true,
        project_used: false,
    })
}

#[cfg(test)]
#[path = "../tests/unit/persona.rs"]
mod tests;
