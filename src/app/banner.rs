//! What an interactive start prints first: the logo and the session's data.

use super::*;

pub(super) fn print_header(
    id: &AgentId,
    name: Option<&str>,
    provider: &str,
    model: &str,
    persona: &crate::persona::Persona,
    caps: crate::ai::Capabilities,
    colours: HeaderColours,
) {
    let HeaderColours { theme, logo_theme } = colours;
    let display_name = name.unwrap_or("(unnamed)");
    // The banner carries the brand colour; the startup information beneath it
    // stays in the terminal's default foreground, so it reads as plain text.
    // Through the writer seam, so the banner is part of the session log the
    // wheel scrolls back to. Raw mode is not on yet, so the bytes are the same
    // as a plain `println!`.
    let detail = |line: String| raw_println(false, &theme.out(Role::BannerDetail, &line));
    // The startup logo, as `agent-cli-logo.sh` draws it: the framed face in
    // the layout for the terminal's width, coloured by the theme when the
    // terminal has colour, then the version under it. The layout and the
    // colour depth are decided here, where the terminal is known; the rows
    // come from the pure module. Through the writer seam, so the logo is part
    // of the session log the wheel scrolls back to.
    let width = PromptRenderer::terminal_width();
    let utf8 = logo::locale_is_utf8(
        std::env::var("LC_ALL").ok().as_deref(),
        std::env::var("LC_CTYPE").ok().as_deref(),
        std::env::var("LANG").ok().as_deref(),
    );
    let depth = logo_depth(theme.stdout);
    for line in logo::block(width, utf8, depth, logo::theme(logo_theme)) {
        raw_println(false, &line);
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

/// The two colour inputs of the header: the `Theme` of the output (the
/// detail rows, and whether stdout has colour at all) and the name of the
/// logo's colour theme from `[ui] logo_theme`.
pub(super) struct HeaderColours<'a> {
    pub theme: &'a Theme,
    pub logo_theme: &'a str,
}

/// How many colours the logo may use, by the script's rule for its own
/// output: true colour where `COLORTERM` names it, else the 256 palette
/// where the terminal reports at least that many, else none. No colour at
/// all when the `Theme` writes none to stdout (`[ui] color`, `NO_COLOR`).
fn logo_depth(colour_on: bool) -> logo::Depth {
    if !colour_on {
        return logo::Depth::None;
    }
    if matches!(
        std::env::var("COLORTERM").ok().as_deref(),
        Some("truecolor") | Some("24bit")
    ) {
        return logo::Depth::TrueColor;
    }
    if crossterm::style::available_color_count() >= 256 {
        logo::Depth::Palette256
    } else {
        logo::Depth::None
    }
}
