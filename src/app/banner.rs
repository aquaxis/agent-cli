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
) -> Option<LogoAnimation> {
    let HeaderColours {
        theme,
        logo_theme,
        logo_animation,
    } = colours;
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
    let height = terminal_height();
    let utf8 = logo::locale_is_utf8(
        std::env::var("LC_ALL").ok().as_deref(),
        std::env::var("LC_CTYPE").ok().as_deref(),
        std::env::var("LANG").ok().as_deref(),
    );
    let depth = logo_depth(theme.stdout);
    let logo_theme = logo::theme(logo_theme);
    let block = logo::block(width, utf8, depth, logo_theme);
    let below_logo = block.len() - 1;
    for line in &block {
        raw_println(false, line);
    }
    let mut details = 0usize;
    let mut detail_counted = |line: String| {
        details += 1;
        detail(line);
    };
    // The animation locates the logo's first row from the cursor by counting
    // the rows the header printed from that row down; the count starts here.
    logo_tail_rows(0);
    detail_counted(format!("  id        : {id}"));
    detail_counted(format!("  name      : {display_name}"));
    detail_counted(format!("  provider  : {provider} ({model})"));
    detail_counted(format!(
        "  features  : streaming={} tool_use={} thinking={}",
        caps.streaming, caps.tool_use, caps.thinking
    ));
    detail_counted(format!("  role      : {}", persona.frontmatter.role));
    if !persona.frontmatter.skills.is_empty() {
        detail_counted(format!(
            "  skills    : {}",
            persona.frontmatter.skills.join(", ")
        ));
    }
    detail_counted("type /help for commands. /quit, /exit, or ^D to terminate.".to_string());
    let _ = detail_counted;
    let total = below_logo + details;
    logo_tail_rows(total);
    let rows = logo::Layout::for_width(width, utf8).rows();
    let widest = rows
        .iter()
        .map(|r| crate::editor::str_display_width(r))
        .max()
        .unwrap_or(0);
    // The animation plays where the script plays it: a terminal with colour
    // and a screen wide and tall enough for the layout; and only when the
    // setting names a style (`none` switches it off).
    if !logo::animation_fits(width, height, widest, rows.len(), depth) {
        return None;
    }
    let seed = logo_seed();
    let style = logo::style_of(logo_animation, seed)?;
    Some(LogoAnimation {
        rows,
        widest,
        depth,
        theme: logo_theme,
        utf8,
        style,
        seed,
    })
}

/// The animation of the startup logo as the header hands it to the task that
/// draws it: the rows of the layout, their colour, the style picked from
/// `[ui] logo_animation`, and how many rows the header printed from the logo's
/// first row to its end, so the task can find the logo's row again.
pub(super) struct LogoAnimation {
    pub rows: Vec<String>,
    pub widest: usize,
    pub depth: logo::Depth,
    pub theme: logo::Theme,
    pub utf8: bool,
    pub style: logo::Style,
    pub seed: u64,
}

/// A seed for the frames' noise: the clock, so two starts differ, and a fixed
/// value when the clock is not readable.
fn logo_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15)
}

/// The two colour inputs of the header: the `Theme` of the output (the
/// detail rows, and whether stdout has colour at all) and the name of the
/// logo's colour theme from `[ui] logo_theme`.
pub(super) struct HeaderColours<'a> {
    pub theme: &'a Theme,
    pub logo_theme: &'a str,
    pub logo_animation: &'a str,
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
