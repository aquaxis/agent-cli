//! The startup logo: the face, its layouts by the terminal's width, and the
//! plain rows every other rendering starts from.
//!
//! The reference is the script `agent-cli-logo.sh` of the repository: the
//! same glyphs, the same bounds, the same indentation. Nothing here reads the
//! environment or the terminal; the caller passes the width and the flags, so
//! every part is a unit test without a terminal.

/// One row of the block face: a sequence of single-width glyphs.
const AGENT: [&str; 6] = [
    " █████╗  ██████╗ ███████╗███╗   ██╗████████╗",
    "██╔══██╗██╔════╝ ██╔════╝████╗  ██║╚══██╔══╝",
    "███████║██║  ███╗█████╗  ██╔██╗ ██║   ██║   ",
    "██╔══██║██║   ██║██╔══╝  ██║╚██╗██║   ██║   ",
    "██║  ██║╚██████╔╝███████╗██║ ╚████║   ██║   ",
    "╚═╝  ╚═╝ ╚═════╝ ╚══════╝╚═╝  ╚═══╝   ╚═╝   ",
];

/// The second word of the face.
const CLI: [&str; 6] = [
    " ██████╗██╗     ██╗",
    "██╔════╝██║     ██║",
    "██║     ██║     ██║",
    "██║     ██║     ██║",
    "╚██████╗███████╗██║",
    " ╚═════╝╚══════╝╚═╝",
];

/// The one-line forms when the face does not fit or the terminal cannot draw it.
const ONE_LINE_UTF8: &str = "▌▌ AGENT CLI";
const ONE_LINE_ASCII: &str = ">_ AGENT CLI";

/// From this width on, both words stand side by side.
pub const SIDE_BY_SIDE_MIN_WIDTH: usize = 70;

/// From this width on, the face is shown (one word under the other).
pub const STACKED_MIN_WIDTH: usize = 48;

/// The indentation of every logo row, as the script prints it.
pub const INDENT: &str = "  ";

/// How the face is laid out for a terminal of a given width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Both words side by side, from [`SIDE_BY_SIDE_MIN_WIDTH`] columns.
    SideBySide,
    /// "AGENT" over "CLI", from [`STACKED_MIN_WIDTH`] columns.
    Stacked,
    /// One line: the face does not fit, or the terminal is not UTF-8.
    OneLine,
}

impl Layout {
    /// The layout for a terminal `width` columns wide.
    pub fn for_width(width: usize, utf8: bool) -> Self {
        if !utf8 {
            Self::OneLine
        } else if width >= SIDE_BY_SIDE_MIN_WIDTH {
            Self::SideBySide
        } else if width >= STACKED_MIN_WIDTH {
            Self::Stacked
        } else {
            Self::OneLine
        }
    }

    /// The rows of the face in this layout, without indentation.
    pub fn rows(self) -> Vec<String> {
        match self {
            Self::SideBySide => AGENT
                .iter()
                .zip(CLI.iter())
                .map(|(a, c)| format!("{a}   {c}"))
                .collect(),
            Self::Stacked => AGENT
                .iter()
                .chain(CLI.iter())
                .map(|r| (*r).to_string())
                .collect(),
            Self::OneLine => vec![ONE_LINE_UTF8.to_string()],
        }
    }
}

/// The rows of the logo as the script prints them in its plain mode: the face
/// (or the one-line form) in the layout for `width`, each row indented by
/// [`INDENT`]. A terminal that cannot draw the face gets [`ONE_LINE_ASCII`].
pub fn plain_rows(width: usize, utf8: bool) -> Vec<String> {
    if !utf8 {
        return vec![format!("{INDENT}{ONE_LINE_ASCII}")];
    }
    Layout::for_width(width, utf8)
        .rows()
        .iter()
        .map(|r| format!("{INDENT}{r}"))
        .collect()
}

/// The tag line under the logo: the version, indented as the script prints it.
pub fn tag_line() -> String {
    format!("{INDENT}v{}", env!("CARGO_PKG_VERSION"))
}

/// Whether the terminal can draw the face, by the script's rule: the locale
/// names UTF-8. `LC_ALL` decides, then `LC_CTYPE`, then `LANG`; the first of
/// the three that is set and not empty is the one asked. Pure, so the
/// precedence is a unit test; the caller reads the environment.
pub fn locale_is_utf8(lc_all: Option<&str>, lc_ctype: Option<&str>, lang: Option<&str>) -> bool {
    let chosen = [lc_all, lc_ctype, lang]
        .into_iter()
        .flatten()
        .find(|v| !v.is_empty());
    matches!(chosen, Some(v) if v.to_ascii_lowercase().contains("utf-8") || v.to_ascii_lowercase().contains("utf8"))
}

/// The whole plain output of the logo, line by line, as the script's `--no-anim`
/// mode prints it: a blank line, the rows, a blank line, the version, a blank
/// line. Without the tag line, the caller joins the rows itself.
pub fn plain_block(width: usize, utf8: bool) -> Vec<String> {
    let mut lines = vec![String::new()];
    lines.extend(plain_rows(width, utf8));
    lines.push(String::new());
    lines.push(tag_line());
    lines.push(String::new());
    lines
}

#[cfg(test)]
mod tests;
