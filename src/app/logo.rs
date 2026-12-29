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
            colored_row(INDENT, row, depth, |x, glyph| {
                Some((glyph, cell_color(glyph, y, x, widest, count, theme)))
            })
        })
        .collect()
}

/// One coloured row: erased to its end, indented by `pad`, ended by a reset.
/// `cell` gives the glyph and the colour that stand for the glyph at a column,
/// or `None` for a blank; it is not asked about a space.
fn colored_row(
    pad: &str,
    line: &str,
    depth: Depth,
    mut cell: impl FnMut(usize, char) -> Option<(char, (u8, u8, u8))>,
) -> String {
    let mut out = String::from("\x1b[K");
    out.push_str(pad);
    let mut last: Option<String> = None;
    for (x, glyph) in line.chars().enumerate() {
        let drawn = if glyph == ' ' { None } else { cell(x, glyph) };
        let Some((glyph, color)) = drawn else {
            out.push(' ');
            continue;
        };
        let esc = escape(color, depth);
        if last.as_deref() != Some(&esc) {
            out.push_str(&esc);
            last = Some(esc);
        }
        out.push(glyph);
    }
    out.push_str("\x1b[0m");
    out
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

/// The animation styles of the script, in the order it names them. The
/// startup logo plays `Decode` and then `Sweep` (the standard sequence); the
/// other two are part of the frames the script defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Decode,
    Sweep,
    Glitch,
    Flow,
}

/// Every value `[ui] logo_animation` accepts: `"decode"` plays the standard
/// animation (decode, then sweep), `"none"` switches the animation off.
pub const ANIMATION_SETTINGS: [&str; 2] = ["decode", "none"];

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

/// What the frames of one animation have in common.
struct Frames<'a> {
    style: Style,
    /// The unindented rows of the layout.
    rows: &'a [String],
    /// The length of the gradient over them.
    span: usize,
    depth: Depth,
    theme: Theme,
    /// The characters of the noise.
    noise: Vec<char>,
}

impl Frames<'_> {
    /// The frame at step `n`: the rows as the script's `draw` composes them,
    /// each row erased to its end and indented by the pad the mode gives it,
    /// each glyph in its colour with the colour written only when it changes,
    /// the row ended by a reset.
    fn frame(&self, n: usize, rng: &mut Rng) -> Vec<String> {
        self.rows
            .iter()
            .enumerate()
            .map(|(y, line)| {
                let mut pad = INDENT.to_string();
                if self.style == Style::Glitch && rng.below(12) < n {
                    pad = " ".repeat(rng.below(5));
                }
                let pad_width = pad.chars().count();
                colored_row(&pad, line, self.depth, |x, glyph| {
                    let p = x + y * 2;
                    let mut color =
                        gradient(self.gradient_position(p, n), self.span, self.theme.stops);
                    if FRAME.contains(glyph) {
                        color = darken(color);
                    }
                    match self.style {
                        Style::Sweep => Some((glyph, sweep_color(color, n.abs_diff(p)))),
                        Style::Decode => self.decode_cell(glyph, color, p, n, rng),
                        Style::Glitch => Some(self.glitch_cell(glyph, color, n, pad_width, rng)),
                        Style::Flow => Some((glyph, color)),
                    }
                })
            })
            .collect()
    }

    /// Where in the gradient the diagonal position `p` takes its colour from: the
    /// colours of `Flow` move there and back.
    fn gradient_position(&self, p: usize, n: usize) -> usize {
        if self.style != Style::Flow {
            return p;
        }
        let q = (p + n) % (self.span * 2).max(1);
        if q > self.span {
            self.span * 2 - q
        } else {
            q
        }
    }

    fn noise_glyph(&self, rng: &mut Rng) -> char {
        self.noise[rng.below(self.noise.len())]
    }

    /// Blank before the front at `n` has reached the glyph, then noise, first
    /// lighter, then the glyph, at first lighter as well.
    fn decode_cell(
        &self,
        glyph: char,
        color: (u8, u8, u8),
        p: usize,
        n: usize,
        rng: &mut Rng,
    ) -> Option<(char, (u8, u8, u8))> {
        if n < p {
            return None;
        }
        let d = n - p;
        if d < 18 {
            let noise = self.noise_glyph(rng);
            // Noise is never darkened, whatever glyph it stands for.
            let mut color = gradient(p, self.span, self.theme.stops);
            if d < 4 {
                color = each_channel(color, |c| ((i32::from(c) + 510) / 3) as u8);
            }
            return Some((noise, color));
        }
        if d < 24 {
            let lighter = each_channel(color, |c| ((i32::from(c) + 255) / 2) as u8);
            return Some((glyph, lighter));
        }
        Some((glyph, color))
    }

    /// White noise here and there; a row that is moved to the left is red, one
    /// moved to the right cyan.
    fn glitch_cell(
        &self,
        glyph: char,
        color: (u8, u8, u8),
        n: usize,
        pad_width: usize,
        rng: &mut Rng,
    ) -> (char, (u8, u8, u8)) {
        if rng.below(40) < n {
            (self.noise_glyph(rng), (255, 255, 255))
        } else if pad_width < 2 {
            (glyph, (255, 60, 110))
        } else if pad_width > 2 {
            (glyph, (60, 240, 255))
        } else {
            (glyph, color)
        }
    }
}

/// The light of the sweep brightens a colour that is `d` positions away from it.
fn sweep_color(color: (u8, u8, u8), d: usize) -> (u8, u8, u8) {
    if d >= 7 {
        return color;
    }
    let w = (7 - d) * 12;
    each_channel(color, |c| {
        (i32::from(c) + (255 - i32::from(c)) * w as i32 / 100) as u8
    })
}

fn each_channel(color: (u8, u8, u8), change: impl Fn(u8) -> u8) -> (u8, u8, u8) {
    (change(color.0), change(color.1), change(color.2))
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
    let noise = if utf8 { NOISE_UTF8 } else { NOISE_ASCII };
    let look = Frames {
        style,
        rows,
        span: span(widest, rows.len()),
        depth,
        theme,
        noise: noise.chars().collect(),
    };
    let mut frames: Vec<(Vec<String>, u64)> = steps(style, look.span)
        .into_iter()
        .map(|n| (look.frame(n, &mut rng), frame_delay_ms(style)))
        .collect();
    frames.push((colored_rows(rows, depth, theme), 0));
    frames
}

/// Whether the setting lets the startup logo animate: `none` switches it off,
/// every other value plays the standard sequence (below).
pub fn animation_enabled(setting: &str) -> bool {
    setting != "none"
}

/// The standard animation of the startup logo: the decode animation followed
/// by the sweep animation, one after the other, as running the reference
/// script with `--anim decode` and then `--anim sweep` shows it. Each part
/// ends with the logo itself; the last frame of the sequence is the logo, so
/// the logo stands at the end of each part.
pub fn standard_animation(
    rows: &[String],
    widest: usize,
    depth: Depth,
    theme: Theme,
    utf8: bool,
    seed: u64,
) -> Vec<(Vec<String>, u64)> {
    let mut frames = animation(Style::Decode, rows, widest, depth, theme, utf8, seed);
    frames.extend(animation(
        Style::Sweep,
        rows,
        widest,
        depth,
        theme,
        utf8,
        seed ^ 0xA5A5_A5A5_A5A5_A5A5,
    ));
    frames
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
#[path = "../../tests/unit/app/logo.rs"]
mod tests;
