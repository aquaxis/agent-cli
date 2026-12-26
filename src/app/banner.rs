//! What an interactive start prints first: the logo and the session's data.

use super::*;

pub(super) fn print_header(
    id: &AgentId,
    name: Option<&str>,
    provider: &str,
    model: &str,
    persona: &crate::persona::Persona,
    caps: crate::ai::Capabilities,
    theme: &Theme,
) {
    let display_name = name.unwrap_or("(unnamed)");
    // The banner carries the brand colour; the startup information beneath it
    // stays in the terminal's default foreground, so it reads as plain text.
    // Through the writer seam, so the banner is part of the session log the
    // wheel scrolls back to. Raw mode is not on yet, so the bytes are the same
    // as a plain `println!`.
    let detail = |line: String| raw_println(false, &theme.out(Role::BannerDetail, &line));
    // The startup logo: an ASCII-art "AGENT CLI" block in the banner colour,
    // the spark glyph leading its first row and the running version riding the
    // last one (R6, D7). The block is emitted whole or not at all: the rows are
    // measured against the terminal's width and one overflowing row withholds
    // the entire logo, so a narrow terminal never sees it wrap or truncate.
    let logo_rows = banner_logo_lines();
    let width = PromptRenderer::terminal_width();
    if logo_fits(&logo_rows, width) {
        for line in &logo_rows {
            raw_println(false, &theme.out(Role::Banner, line));
        }
    }
    detail(format!("  id        : {id}"));
    detail(format!("  name      : {display_name}"));
    detail(format!("  provider  : {provider} ({model})"));
    detail(format!(
        "  features  : streaming={} tool_use={} thinking={}",
        caps.streaming, caps.tool_use, caps.thinking
    ));
    detail(format!("  role      : {}", persona.frontmatter.role));
    if !persona.frontmatter.skills.is_empty() {
        detail(format!(
            "  skills    : {}",
            persona.frontmatter.skills.join(", ")
        ));
    }
    detail("type /help for commands. /quit, /exit, or ^D to terminate.".to_string());
}

/// The startup banner logo (R6, D7): an ASCII-art "AGENT CLI" block in a
/// Gemini-CLI style - a spark glyph leading the first row, the running
/// version riding the last one. Pure and constant, so the pins can bind the
/// rows without a terminal and non-TTY output renders the same block.
pub(super) fn banner_logo_lines() -> Vec<String> {
    // The block-letter face: five fixed-width rows per letter, full blocks on
    // a blank ground (single-width glyphs, so every terminal renders the same
    // shape and a row never wraps mid-glyph).
    const A: [&str; 5] = ["█████", "█   █", "█████", "█   █", "█   █"];
    const G: [&str; 5] = [" ████", "█    ", "█  ██", "█   █", " ████"];
    const E: [&str; 5] = ["█████", "█    ", "████ ", "█    ", "█████"];
    const N: [&str; 5] = ["█   █", "██  █", "█ █ █", "█  ██", "█   █"];
    const T: [&str; 5] = ["█████", "  █  ", "  █  ", "  █  ", "  █  "];
    const C: [&str; 5] = [" ████", "█    ", "█    ", "█    ", " ████"];
    const L: [&str; 5] = ["█    ", "█    ", "█    ", "█    ", "█████"];
    const I: [&str; 5] = ["█████", "  █  ", "  █  ", "  █  ", "█████"];
    const AGENT: [&[&str; 5]; 5] = [&A, &G, &E, &N, &T];
    const CLI: [&[&str; 5]; 3] = [&C, &L, &I];
    let rows = |sets: &[&[&str; 5]], sep: &str| -> Vec<String> {
        (0..5)
            .map(|r| {
                sets.iter()
                    .map(|letter| letter[r])
                    .collect::<Vec<_>>()
                    .join(sep)
            })
            .collect()
    };
    let agent = rows(&AGENT, " ");
    let cli = rows(&CLI, " ");
    let spark = "✦";
    (0..5)
        .map(|r| {
            let head = if r == 0 {
                format!("{spark} ")
            } else {
                "  ".to_string()
            };
            let tail = if r == 4 {
                format!("   v{}", env!("CARGO_PKG_VERSION"))
            } else {
                String::new()
            };
            format!("{head}{}   {}{tail}", agent[r], cli[r])
        })
        .collect()
}

/// The logo displays only when every row fits the fetched width
/// (all-or-nothing per the display-site gate: one overflowing row withholds
/// the whole block — no partial rows, no wrapping, no truncation). The bound
/// is derived from the composer's actual rows at display time, not
/// hard-coded, so a longer version tail widens it automatically.
pub(super) fn logo_fits(rows: &[String], width: usize) -> bool {
    rows.iter()
        .all(|r| crate::editor::str_display_width(r) <= width)
}
