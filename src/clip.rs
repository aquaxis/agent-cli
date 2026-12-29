//! Putting text on the system clipboard.
//!
//! Two routes, in this order:
//!
//! * **OSC 52** (the default) — `\x1b]52;c;<base64>` written to the terminal,
//!   which puts it on the clipboard of whoever is *looking at* the session.
//!   That matters: agent-cli commonly runs over SSH or inside a container,
//!   where a helper binary would copy into a clipboard nobody can paste from,
//!   and often there is no helper binary at all. Inside tmux both the bare
//!   and the passthrough-wrapped form are written, because tmux delivers
//!   each under a different configuration (see [`osc52`]).
//! * **`[ui] copy_command`** — the text piped to a command's stdin
//!   (`wl-copy`, `xclip -selection clipboard`, …), for terminals that refuse
//!   OSC 52.
//!
//! OSC 52 is **fire-and-forget**: the terminal answers nothing, so a write can
//! be reported as sent but never as arrived. Everything user-facing here is
//! worded accordingly, and an over-sized selection is refused with its limit
//! named rather than truncated into a silent half-copy.

use std::io::Write;
use std::process::{Command, Stdio};

/// How the text was (or would be) delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Written to the terminal as OSC 52.
    Osc52,
    /// Piped to `[ui] copy_command`.
    Command(String),
}

impl Route {
    pub fn label(&self) -> String {
        match self {
            Route::Osc52 => "osc52".to_string(),
            Route::Command(cmd) => cmd.clone(),
        }
    }
}

/// What happened. Reported to the user in one line; the text itself never
/// appears in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Sent {
        bytes: usize,
        lines: usize,
        route: Route,
    },
    /// A click, or a selection that covered no characters.
    Empty,
    /// Larger than the terminal will accept; refused rather than truncated.
    TooLarge {
        bytes: usize,
        limit: usize,
    },
    Failed {
        route: Route,
        reason: String,
    },
}

/// The payload limit of an OSC 52 write, in bytes of the text being encoded.
///
/// Terminals cap the escape sequence itself; the common ceiling is 100 000
/// bytes of sequence, and base64 costs four bytes for every three. Staying
/// under three quarters of it leaves room for the prefix, the terminator and
/// tmux's wrapper.
pub const OSC52_LIMIT: usize = 74_000;

impl Outcome {
    /// The one line shown to the user.
    pub fn message(&self) -> String {
        match self {
            Outcome::Sent {
                bytes,
                lines,
                route,
            } => {
                let unit = if *lines == 1 { "line" } else { "lines" };
                format!(
                    "copied {lines} {unit} ({bytes} bytes) to the clipboard via {}",
                    route.label()
                )
            }
            Outcome::Empty => "nothing selected".to_string(),
            Outcome::TooLarge { bytes, limit } => format!(
                "selection too large to copy: {bytes} bytes, limit {limit}. \
                 Select less, or set `[ui] copy_command` to a clipboard command"
            ),
            Outcome::Failed { route, reason } => {
                format!("copy failed via {}: {reason}", route.label())
            }
        }
    }

    pub fn is_failure(&self) -> bool {
        matches!(self, Outcome::TooLarge { .. } | Outcome::Failed { .. })
    }

    /// A click that touched nothing (or a drag over no characters): nothing
    /// was copied and the REPL does not print a report for it — an outcome a
    /// mouse gesture produces on its own should not speak for itself.
    pub fn is_empty(&self) -> bool {
        matches!(self, Outcome::Empty)
    }
}

/// Standard base64, no line breaks. Twenty lines rather than a dependency for
/// the one place the project needs it.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// The escape sequences that set the clipboard to `text`.
///
/// Outside tmux this is the one bare OSC 52 sequence. Inside tmux **both**
/// forms are written, with the same payload, because each is delivered under
/// a different tmux configuration and the defaults close them in opposite
/// directions (measured on tmux 3.6, delivery observed on the outer
/// terminal; tmux 3.6's `input_osc_52` returns unless `set-clipboard` is
/// `on`, so the default `external` never forwards a program's sequence):
///
/// | `allow-passthrough` (pane, default `off`) | `set-clipboard` (default `external`) | bare form | wrapped form |
/// |---|---|---|---|
/// | off | off or `external` | consumed | dropped |
/// | off | on | **forwarded** when tmux sees an `Ms` capability, else consumed | dropped |
/// | on | off or `external` | consumed | **forwarded** |
/// | on | on | **forwarded** when tmux sees an `Ms` capability | **forwarded** |
///
/// The bare form is the one tmux itself understands, and only `on` hands it
/// to the outer terminal; the re-emission additionally needs tmux to see an
/// `Ms` capability for that terminal, which its own terminfo table carries
/// for the common ones (`infocmp -x "$TERM" | grep Ms` — the `-x` matters,
/// plain `infocmp` omits extended capabilities). The DCS-passthrough form
/// bypasses tmux entirely, but only while the pane's `allow-passthrough` is
/// `on`. Under the stock defaults neither form arrives, which is why sending
/// only the wrapped form looked like a success and never arrived, and why
/// both are sent: one `set -g` either way puts a paste within reach. Where
/// both are forwarded the clipboard is set twice to the same text —
/// idempotent, and cheaper than a session where neither arrives.
pub fn osc52(text: &str, in_tmux: bool) -> String {
    let payload = base64(text.as_bytes());
    let bare = format!("\u{1b}]52;c;{payload}\u{7}");
    if in_tmux {
        format!("{bare}\u{1b}Ptmux;\u{1b}\u{1b}]52;c;{payload}\u{7}\u{1b}\\")
    } else {
        bare
    }
}

/// Whether this process is running inside tmux.
pub(crate) fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some()
}

/// Put `text` on the clipboard, by `copy_command` when one is configured and by
/// OSC 52 otherwise. `write` receives the escape sequence for the OSC 52 route;
/// it is the terminal in the REPL and a buffer in the tests.
pub fn copy(
    text: &str,
    copy_command: &str,
    write: impl FnOnce(&str) -> std::io::Result<()>,
) -> Outcome {
    if text.is_empty() {
        return Outcome::Empty;
    }
    let bytes = text.len();
    let lines = text.lines().count().max(1);
    let cmd = copy_command.trim();
    if !cmd.is_empty() {
        let route = Route::Command(cmd.to_string());
        return match pipe_to_command(cmd, text) {
            Ok(()) => Outcome::Sent {
                bytes,
                lines,
                route,
            },
            Err(reason) => Outcome::Failed { route, reason },
        };
    }
    if bytes > OSC52_LIMIT {
        return Outcome::TooLarge {
            bytes,
            limit: OSC52_LIMIT,
        };
    }
    match write(&osc52(text, in_tmux())) {
        Ok(()) => Outcome::Sent {
            bytes,
            lines,
            route: Route::Osc52,
        },
        Err(e) => Outcome::Failed {
            route: Route::Osc52,
            reason: e.to_string(),
        },
    }
}

/// Run `cmd` through the shell with `text` on its stdin. A failure is returned
/// rather than quietly retried through OSC 52: a `copy_command` that does not
/// work is a setting the user needs to hear about.
fn pipe_to_command(cmd: &str, text: &str) -> Result<(), String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(stdin) = child.stdin.as_mut() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    // Dropping stdin closes the pipe, which is what lets the command exit.
    drop(child.stdin.take());
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let detail = stderr.lines().next().unwrap_or("").trim().to_string();
    Err(if detail.is_empty() {
        format!("exited with {}", out.status)
    } else {
        format!("exited with {}: {detail}", out.status)
    })
}

#[cfg(test)]
#[path = "../tests/unit/clip.rs"]
mod tests;
