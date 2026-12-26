//! The chain of configuration files: which there are, and how one overlays the
//! other.

use std::path::{Path, PathBuf};

use super::expand_path;
use crate::error::{AppError, Result};

/// The ordered chain of config files that make up the effective configuration,
/// **lowest priority first**. Never empty.
///
/// Configuration is layered: the user-level file is the base and a project-local
/// `.agent-cli/config.toml` is the overlay that wins key by key. Before this was
/// a chain, a project-local file *replaced* the user-level one outright, so
/// every key the project did not mention silently reverted to a built-in
/// default. See [`merge`] for how two layers combine.
#[derive(Debug, Clone, Default)]
pub struct ConfigSource {
    /// Lowest priority first.
    pub layers: Vec<PathBuf>,
    pub from_explicit: bool,
    /// The first layer is the user-level default, was not there when the chain
    /// was resolved, and another layer is.
    pub absent_base: bool,
}

impl ConfigSource {
    /// The highest-priority layer: the file `config edit` opens and the one a
    /// message means when it says "the config file".
    ///
    /// Falls back to the user-level default path for a default-constructed
    /// `ConfigSource` (tests), which has no layers.
    pub fn path(&self) -> PathBuf {
        self.layers
            .last()
            .cloned()
            .or_else(|| default_path().ok())
            .unwrap_or_default()
    }

    /// The layers a detached child must be given, lowest priority first, so it
    /// reconstructs the same configuration its parent is running under.
    ///
    /// The child gets them as `--config`, where a missing file is an error. That
    /// is right for a file this process has read, and wrong for the user-level
    /// one that never was there.
    pub fn chain(&self) -> &[PathBuf] {
        &self.layers[usize::from(self.absent_base)..]
    }
}

pub fn default_path() -> Result<PathBuf> {
    let base = dirs::config_dir()
        .ok_or_else(|| AppError::config("could not resolve user config directory"))?;
    Ok(base.join("agent-cli").join("config.toml"))
}

/// Project-local config file: `.agent-cli/config.toml` under the current
/// working directory. Returns it only when it exists, resolved to an absolute
/// path so a detached child launched with `--config <path>` reads the same file
/// regardless of the working directory it inherits.
pub fn local_path() -> Option<PathBuf> {
    local_path_in(&std::env::current_dir().ok()?)
}

/// Project-local config path under `dir`, returned only when it exists.
pub(super) fn local_path_in(dir: &Path) -> Option<PathBuf> {
    let path = dir.join(".agent-cli").join("config.toml");
    path.is_file().then_some(path)
}

/// The project-local persona *candidate* under `dir`: `.agent-cli/persona.md` —
/// the directory stating the role of the agent that runs in it. The path is
/// returned without testing whether it exists.
///
/// Mirrors [`local_path_in`] for `config.toml`, with one deliberate
/// difference: the existence test lives at the point of use, not here. A
/// session resolves this candidate once, at startup, and keeps it; existence
/// is re-tested at every resolution, so `/reload-persona` picks up a
/// `persona.md` written mid-session while the session can never resolve
/// against a directory it did not start in.
///
/// Consulted after `<agents_dir>/<name>.md` and before the built-in default;
/// see `persona::resolve`.
pub fn local_persona_candidate_in(dir: &Path) -> PathBuf {
    dir.join(".agent-cli").join("persona.md")
}

/// The project-local persona candidate under the current working directory,
/// absolute. `None` only when the working directory cannot be read.
pub fn local_persona_candidate() -> Option<PathBuf> {
    let dir = std::env::current_dir().ok()?;
    Some(local_persona_candidate_in(&dir))
}

/// Resolve the chain of config files to load, lowest priority first.
///
/// With no `--config`, the chain is the user-level
/// `~/.config/agent-cli/config.toml` followed by a project-local
/// `.agent-cli/config.toml` when one exists — so the project file overlays the
/// user file rather than hiding it.
///
/// `--config <path>` replaces the chain entirely: one occurrence means that
/// file alone, which is what keeps the flag usable for an isolated run. Several
/// occurrences layer left to right, which is how a detached child is handed the
/// chain its parent resolved.
pub fn resolve_path(explicit: &[PathBuf]) -> Result<ConfigSource> {
    if !explicit.is_empty() {
        let mut layers = Vec::with_capacity(explicit.len());
        for p in explicit {
            layers.push(expand_path(p.to_string_lossy().as_ref())?);
        }
        return Ok(ConfigSource {
            layers,
            from_explicit: true,
            absent_base: false,
        });
    }
    let mut layers = vec![default_path()?];
    let mut absent_base = false;
    if let Some(path) = local_path() {
        absent_base = !layers[0].exists();
        layers.push(path);
    }
    Ok(ConfigSource {
        layers,
        from_explicit: false,
        absent_base,
    })
}

/// Merge `overlay` onto `base`, `overlay` winning.
///
/// - **Tables merge recursively.** A project file that sets `[provider] kind`
///   must not discard the user's `[ui]`, `[runtime]` or `[provider.claude]`.
/// - **Scalars and arrays are replaced.** `[tools] enabled` in a project file
///   means "this tool set, here"; appending would make it impossible to
///   *narrow* a tool set locally, which is the more common intent.
/// - **`permissions.deny` and `permissions.allow` are unioned**, against the
///   array rule. Under replacement a project file could delete a user's deny
///   list simply by redefining it, and a project directory is exactly the thing
///   a user may not have written themselves. An `allow` can never beat a `deny`,
///   so unioning allow lists cannot widen the boundary either way.
pub fn merge(base: toml::Value, overlay: toml::Value) -> toml::Value {
    merge_at(base, overlay, &[])
}

fn merge_at(base: toml::Value, overlay: toml::Value, path: &[&str]) -> toml::Value {
    use toml::Value;
    match (base, overlay) {
        (Value::Table(mut b), Value::Table(o)) => {
            for (k, ov) in o {
                let next: Vec<&str> = path
                    .iter()
                    .copied()
                    .chain(std::iter::once(k.as_str()))
                    .collect();
                let merged = match b.remove(&k) {
                    Some(bv) => merge_at(bv, ov, &next),
                    None => ov,
                };
                b.insert(k, merged);
            }
            Value::Table(b)
        }
        (Value::Array(b), Value::Array(o)) if unions(path) => {
            let mut out = b;
            for item in o {
                if !out.contains(&item) {
                    out.push(item);
                }
            }
            Value::Array(out)
        }
        (_, overlay) => overlay,
    }
}

/// The two arrays that union rather than replace when layers combine.
fn unions(path: &[&str]) -> bool {
    matches!(path, ["permissions", "deny"] | ["permissions", "allow"])
}

/// The TOML spellings that deserialize to one field, and the canonical one.
///
/// Keep in step with the `#[serde(alias = ...)]` attributes on the config
/// structs — serde rejects a table carrying both spellings of one field, and
/// layering two files can produce exactly that: the merge matches keys by name
/// on `toml::Value`, so a base `[tools.bash]` plus an overlay `[tools.shell]`
/// deserialize as one table holding both (see doc/troubleshooting.md).
const ALIASES: &[(&str, &str, &str)] = &[
    // (table, legacy, canonical)
    ("tools", "shell", "bash"),
    ("permissions", "defaultMode", "default_mode"),
];

/// Rename a layer's legacy spellings to their canonical ones.
///
/// Applied to each layer right after its parse and before it enters
/// [`merge`], so layer precedence — the overlay winning — decides the outcome
/// for free, whatever spelling each layer used. Within one layer carrying both
/// spellings there is no order to consult, so the two tables combine: the
/// canonical spelling's keys win each conflict, the legacy table's keys fill
/// where the canonical one is absent. Every rename is reported, naming the
/// file — a rewrite nobody hears about is not a compatibility shim but a
/// surprise.
///
/// Only the aliased keys are touched; every other key passes through. The
/// returned strings are the report: one line per renamed key.
pub(super) fn canonicalize_aliases(value: toml::Value, file: &Path) -> (toml::Value, Vec<String>) {
    use toml::Value;

    let mut renames = Vec::new();
    let mut value = value;
    let Value::Table(root) = &mut value else {
        return (value, renames);
    };
    for (table, legacy, canonical) in ALIASES {
        let Some(Value::Table(t)) = root.get_mut(*table) else {
            continue;
        };
        let Some(legacy_value) = t.remove(*legacy) else {
            continue;
        };
        let combined = match (legacy_value, t.remove(*canonical)) {
            (Value::Table(lt), Some(Value::Table(mut ct))) => {
                for (k, v) in lt {
                    ct.entry(k).or_insert(v);
                }
                Value::Table(ct)
            }
            // A legacy value that is not a table cannot be merged into one:
            // the canonical spelling wins the conflict.
            (_, Some(c)) => c,
            (l, None) => l,
        };
        renames.push(format!(
            "renamed legacy key [{table}.{legacy}] → [{table}.{canonical}] in {}",
            file.display()
        ));
        t.insert((*canonical).to_string(), combined);
    }
    (value, renames)
}
