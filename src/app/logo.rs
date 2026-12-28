//! The startup logo: the face, its layouts by the terminal's width, the
//! colours of its themes, and the plain rows every other rendering starts from.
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

/// The one-line form for a terminal that cannot draw the face.
pub fn one_line(utf8: bool) -> &'static str {
    if utf8 {
        ONE_LINE_UTF8
    } else {
        ONE_LINE_ASCII
    }
}

/// The rows of the face in the layout for `width`, each indented by
/// [`INDENT`]; without UTF-8 the one-line form. Every row fits the width.
pub fn plain_rows(width: usize, utf8: bool) -> Vec<String> {
    if !utf8 {
        return vec![format!("{INDENT}{}", one_line(false))];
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

/// The three stops of a theme's gradient, each as red, green and blue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub name: &'static str,
    pub stops: [(u8, u8, u8); 3],
}

/// The themes of the script, in the order it names them.
pub const THEMES: [Theme; 3] = [
    Theme {
        name: "ocean",
        stops: [(0, 245, 212), (0, 150, 255), (150, 90, 255)],
    },
    Theme {
        name: "ember",
        stops: [(255, 214, 70), (255, 110, 50), (235, 40, 110)],
    },
    Theme {
        name: "matrix",
        stops: [(190, 255, 120), (40, 220, 110), (0, 140, 120)],
    },
];

/// The names of the three themes, in the order the script names them.
pub fn theme_names() -> [&'static str; 3] {
    [THEMES[0].name, THEMES[1].name, THEMES[2].name]
}

/// The theme named `name`; an unknown name is the first theme.
pub fn theme(name: &str) -> Theme {
    *THEMES.iter().find(|t| t.name == name).unwrap_or(&THEMES[0])
}

/// How many colours the terminal shows: true colour, the 256 palette, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Depth {
    None,
    Palette256,
    TrueColor,
}

/// One colour position along the diagonal gradient of the script: `pos` runs
/// from the top left (0) to the bottom right (`span`), and the colour runs
/// from the first stop through the second to the third, each half by linear
/// interpolation with integer arithmetic, as the script computes it.
pub fn gradient(pos: usize, span: usize, stops: [(u8, u8, u8); 3]) -> (u8, u8, u8) {
    let span = span.max(1);
    let t = (pos.min(span) * 2000 / span) as u32;
    let (k, t) = if t >= 1000 { (1, t - 1000) } else { (0, t) };
    let (a, b) = (&stops[k], &stops[k + 1]);
    let mix =
        |x: u8, y: u8| -> u8 { ((u32::from(x) * (1000 - t) + u32::from(y) * t) / 1000) as u8 };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// The gradient's length for a logo of `rows` rows whose widest row is
/// `width` cells: the diagonal from the top left to the bottom right, as the
/// script counts it.
pub fn span(width: usize, rows: usize) -> usize {
    width + rows * 2
}

/// A colour as the terminal is sent it: true colour or the nearest of the 256
/// palette, the script's conversion. `Depth::None` writes nothing.
pub fn escape(color: (u8, u8, u8), depth: Depth) -> String {
    let (r, g, b) = color;
    match depth {
        Depth::TrueColor => format!("\x1b[38;2;{r};{g};{b}m"),
        Depth::Palette256 => {
            let q = |v: u8| (i32::from(v) * 5 + 127) / 255;
            let idx = 16 + 36 * q(r) + 6 * q(g) + q(b);
            format!("\x1b[38;5;{idx}m")
        }
        Depth::None => String::new(),
    }
}

/// Darken a colour to 45 %, as the script darkens the frame of the face.
pub fn darken(color: (u8, u8, u8)) -> (u8, u8, u8) {
    let d = |v: u8| (u32::from(v) * 45 / 100) as u8;
    (d(color.0), d(color.1), d(color.2))
}

/// The frame glyphs of the face, drawn darker than the letters.
const FRAME: &str = "╔╗╚╝═║";

/// The colour of one glyph of the face at `row` and `column` of a logo whose
/// widest row is `width` cells and which has `rows` rows: the gradient at the
/// diagonal position `column + 2 * row`, darkened for a frame glyph.
pub fn cell_color(
    glyph: char,
    row: usize,
    column: usize,
    width: usize,
    rows: usize,
    theme: Theme,
) -> (u8, u8, u8) {
    let color = gradient(column + 2 * row, span(width, rows), theme.stops);
    if FRAME.contains(glyph) {
        darken(color)
    } else {
        color
    }
}

/// The coloured rows of the logo: each row erased to its end and indented,
/// each glyph in the colour of its cell with the colour written only when it
/// changes, the row ended by a reset. Byte for byte the rows of the script.
pub fn colored_rows(rows: &[String], depth: Depth, theme: Theme) -> Vec<String> {
    if depth == Depth::None {
        return Vec::new();
    }
    let widest = rows
        .iter()
        .map(|r| crate::editor::str_display_width(r))
        .max()
        .unwrap_or(0);
    let count = rows.len();
    rows.iter()
        .enumerate()
        .map(|(y, row)| {
            let mut out = String::from("\x1b[K");
            out.push_str(INDENT);
            let mut last: Option<String> = None;
            for (x, glyph) in row.chars().enumerate() {
                if glyph == ' ' {
                    out.push(' ');
                    continue;
                }
                let esc = escape(cell_color(glyph, y, x, widest, count, theme), depth);
                if last.as_deref() != Some(&esc) {
                    out.push_str(&esc);
                    last = Some(esc);
                }
                out.push(glyph);
            }
            out.push_str("\x1b[0m");
            out
        })
        .collect()
}

/// The whole logo, line by line, as the script prints it: a blank line, the
/// rows (coloured when the depth allows it, else plain), a blank line, the
/// version (dim with colour), a blank line. The tag line carries the version
/// unless `tag` says otherwise.
pub fn block(width: usize, utf8: bool, depth: Depth, theme: Theme) -> Vec<String> {
    let rows = Layout::for_width(width, utf8).rows();
    let mut lines = vec![String::new()];
    match depth {
        Depth::None => lines.extend(plain_rows(width, utf8)),
        _ => lines.extend(colored_rows(&rows, depth, theme)),
    }
    lines.push(String::new());
    let tag = tag_line();
    if depth == Depth::None {
        lines.push(tag);
    } else {
        lines.push(format!("{}\x1b[2m{}\x1b[0m", INDENT, tag.trim_start()));
    }
    lines.push(String::new());
    lines
}

/// The four animation styles of the script, in the order it names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Decode,
    Sweep,
    Glitch,
    Flow,
}

/// The names of the four styles, in the order the script names them.
pub const STYLE_NAMES: [&str; 4] = ["decode", "sweep", "glitch", "flow"];

/// Every value `[ui] logo_animation` accepts: the four styles, `random` and
/// `none`.
pub const ANIMATION_SETTINGS: [&str; 6] = ["decode", "sweep", "glitch", "flow", "random", "none"];

impl Style {
    /// The style named `name`; `None` for any other word.
    pub fn from_name(name: &str) -> Option<Style> {
        match name {
            "decode" => Some(Style::Decode),
            "sweep" => Some(Style::Sweep),
            "glitch" => Some(Style::Glitch),
            "flow" => Some(Style::Flow),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Style::Decode => "decode",
            Style::Sweep => "sweep",
            Style::Glitch => "glitch",
            Style::Flow => "flow",
        }
    }
}

/// The characters the script's noise is drawn from: the block shades need a
/// UTF-8 terminal.
pub const NOISE_UTF8: &str = "01<>/\\|#$%&*+=?░▒▓▚▞";
pub const NOISE_ASCII: &str = "01<>/\\|#$%&*+=?";

/// A tiny deterministic generator for the frames' noise: the same seed gives
/// the same frames, so a test can pin them and the animation of a start differs
/// from one run to the next. Xorshift64*.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        // Zero is the one fixed point of the generator.
        Rng(seed | 1)
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A number in `0..bound`.
    pub fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        (self.next() % bound as u64) as usize
    }
}

/// The step of every frame of `style` for a logo whose gradient is `span` long,
/// exactly the loop bounds of the script.
pub fn steps(style: Style, span: usize) -> Vec<usize> {
    match style {
        Style::Sweep => (0..span + 7).step_by(5).collect(),
        Style::Decode => (2..span + 24).step_by(4).collect(),
        Style::Glitch => vec![12, 12, 11, 10, 9, 8, 7, 0, 0, 0, 9, 6, 0, 0, 4, 2],
        Style::Flow => (0..span * 2).step_by(5).collect(),
    }
}

/// How long a frame of `style` is held, in milliseconds: the script's own
/// pauses.
pub fn frame_delay_ms(style: Style) -> u64 {
    match style {
        Style::Glitch => 40,
        _ => 20,
    }
}

/// One frame of `style` at step `n`: the rows as the script's `draw` composes
/// them, each row erased to its end and indented by the pad the mode gives it,
/// each glyph in its colour with the colour written only when it changes, the
/// row ended by a reset. `rows` are the unindented rows of the layout, `widest`
/// the widest of them.
#[allow(clippy::too_many_arguments)]
pub fn frame(
    style: Style,
    n: usize,
    rows: &[String],
    widest: usize,
    depth: Depth,
    theme: Theme,
    utf8: bool,
    rng: &mut Rng,
) -> Vec<String> {
    let count = rows.len();
    let span = span(widest, count);
    let noise = if utf8 { NOISE_UTF8 } else { NOISE_ASCII };
    let noise_chars: Vec<char> = noise.chars().collect();
    rows.iter()
        .enumerate()
        .map(|(y, line)| {
            let mut out = String::from("\x1b[K");
            let mut pad = INDENT.to_string();
            if style == Style::Glitch && rng.below(12) < n {
                pad = " ".repeat(rng.below(5));
            }
            out.push_str(&pad);
            let mut last: Option<String> = None;
            for (x, glyph) in line.chars().enumerate() {
                if glyph == ' ' {
                    out.push(' ');
                    continue;
                }
                let p = x + y * 2;
                let q = if style == Style::Flow {
                    let q = (p + n) % (span * 2).max(1);
                    if q > span {
                        span * 2 - q
                    } else {
                        q
                    }
                } else {
                    p
                };
                let (mut r, mut g, mut b) = gradient(q, span, theme.stops);
                if FRAME.contains(glyph) {
                    let (r2, g2, b2) = darken((r, g, b));
                    r = r2;
                    g = g2;
                    b = b2;
                }
                let mut glyph = glyph;
                match style {
                    Style::Sweep => {
                        let d = n.abs_diff(p);
                        if d < 7 {
                            let w = (7 - d) * 12;
                            let lift = |c: u8| -> u8 {
                                (i32::from(c) + (255 - i32::from(c)) * w as i32 / 100) as u8
                            };
                            r = lift(r);
                            g = lift(g);
                            b = lift(b);
                        }
                    }
                    Style::Decode => {
                        if n < p {
                            out.push(' ');
                            continue;
                        }
                        let d = n - p;
                        if d < 18 {
                            glyph = noise_chars[rng.below(noise_chars.len())];
                            let (r2, g2, b2) = gradient(p, span, theme.stops);
                            r = r2;
                            g = g2;
                            b = b2;
                            if d < 4 {
                                let light = |c: u8| ((i32::from(c) + 510) / 3) as u8;
                                r = light(r);
                                g = light(g);
                                b = light(b);
                            }
                        } else if d < 24 {
                            let half = |c: u8| ((i32::from(c) + 255) / 2) as u8;
                            r = half(r);
                            g = half(g);
                            b = half(b);
                        }
                    }
                    Style::Glitch => {
                        if rng.below(40) < n {
                            glyph = noise_chars[rng.below(noise_chars.len())];
                            r = 255;
                            g = 255;
                            b = 255;
                        } else if pad.chars().count() < 2 {
                            r = 255;
                            g = 60;
                            b = 110;
                        } else if pad.chars().count() > 2 {
                            r = 60;
                            g = 240;
                            b = 255;
                        }
                    }
                    Style::Flow => {}
                }
                let esc = escape((r, g, b), depth);
                if last.as_deref() != Some(&esc) {
                    out.push_str(&esc);
                    last = Some(esc);
                }
                out.push(glyph);
            }
            out.push_str("\x1b[0m");
            out
        })
        .collect()
}

/// The frames of an animation of `style`: every step of the script's schedule
/// as a frame, and the last frame the logo itself, as the script's `final`
/// draw gives it.
pub fn animation(
    style: Style,
    rows: &[String],
    widest: usize,
    depth: Depth,
    theme: Theme,
    utf8: bool,
    seed: u64,
) -> Vec<(Vec<String>, u64)> {
    let mut rng = Rng::new(seed);
    let span = span(widest, rows.len());
    let mut frames: Vec<(Vec<String>, u64)> = steps(style, span)
        .into_iter()
        .map(|n| {
            (
                frame(style, n, rows, widest, depth, theme, utf8, &mut rng),
                frame_delay_ms(style),
            )
        })
        .collect();
    frames.push((colored_rows(rows, depth, theme), 0));
    frames
}

/// Which style an animation setting asks for: `None` for `none`, a random one
/// of the four for `random`, the named one otherwise; an unknown word is the
/// default `decode`.
pub fn style_of(setting: &str, seed: u64) -> Option<Style> {
    match setting {
        "none" => None,
        "random" => {
            let names = STYLE_NAMES;
            Some(
                Style::from_name(names[Rng::new(seed).below(names.len())]).unwrap_or(Style::Decode),
            )
        }
        other => Some(Style::from_name(other).unwrap_or(Style::Decode)),
    }
}

/// Whether the animation plays, by the script's rule for its own frames: a
/// terminal with colour and a screen wide and tall enough for the layout
/// (`rows + 4` lines, `width + 4` columns). Pure, so the condition is a unit
/// test; the caller reads the terminal and the depth.
pub fn animation_fits(
    width: usize,
    height: usize,
    widest: usize,
    rows: usize,
    depth: Depth,
) -> bool {
    depth != Depth::None && height > rows + 3 && width >= widest + 4
}

#[cfg(test)]
mod tests;
