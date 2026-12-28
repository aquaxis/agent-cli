//! Tests of the startup logo against the reference script `agent-cli-logo.sh`.

use super::*;

fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// The complete plain block as one string, each line ended by `\n`.
fn plain_text(width: usize, utf8: bool) -> String {
    let mut out = String::new();
    for line in block(width, utf8, Depth::None, theme("ocean")) {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// A copy of the script's output, captured from the script itself: a blank
/// line, the rows, a blank line, the tag line, a blank line. When the script
/// is in the repository it is run again and has to give the same bytes.
fn fixture(name: &str) -> String {
    match name {
        "plain_120" => include_str!("../../../tests/logo/fixtures/plain_120.txt"),
        "plain_70" => include_str!("../../../tests/logo/fixtures/plain_70.txt"),
        "plain_69" => include_str!("../../../tests/logo/fixtures/plain_69.txt"),
        "plain_48" => include_str!("../../../tests/logo/fixtures/plain_48.txt"),
        "plain_47" => include_str!("../../../tests/logo/fixtures/plain_47.txt"),
        "plain_ascii" => include_str!("../../../tests/logo/fixtures/plain_ascii.txt"),
        _ => panic!("no fixture named {name}"),
    }
    .to_string()
}

#[test]
fn the_face_has_six_rows_per_word_of_single_width_glyphs() {
    let stacked = Layout::Stacked.rows();
    assert_eq!(stacked.len(), 12, "six rows for each word: {stacked:?}");
    for (i, row) in stacked.iter().enumerate() {
        assert_eq!(
            crate::editor::str_display_width(row),
            if i < 6 { 44 } else { 19 },
            "row {i} has the width of its word: {row:?}"
        );
        assert_eq!(
            row.chars().count(),
            crate::editor::str_display_width(row),
            "every glyph is one cell: {row:?}"
        );
    }
    // Every row of a word is drawn with block glyphs; the last row of each
    // word is its frame's base, drawn with `═`.
    for (word, rows) in [("AGENT", &stacked[..6]), ("CLI", &stacked[6..])] {
        assert!(
            rows.iter().all(|r| r.contains('█') || r.contains('═')),
            "{word} is drawn: {rows:?}"
        );
        assert!(rows[..rows.len() - 1].iter().all(|r| r.contains('█')));
        assert!(rows[rows.len() - 1].contains('═'));
    }
}

#[test]
fn the_layout_follows_the_width_at_the_bounds_of_the_script() {
    assert_eq!(Layout::for_width(70, true), Layout::SideBySide);
    assert_eq!(Layout::for_width(69, true), Layout::Stacked);
    assert_eq!(Layout::for_width(48, true), Layout::Stacked);
    assert_eq!(Layout::for_width(47, true), Layout::OneLine);
    assert_eq!(Layout::for_width(120, false), Layout::OneLine);
    assert_eq!(Layout::for_width(120, true), Layout::SideBySide);

    let side = Layout::SideBySide.rows();
    assert_eq!(side.len(), 6, "one row per face row: {side:?}");
    for row in &side {
        assert_eq!(
            crate::editor::str_display_width(row),
            66,
            "both words and three spaces: {row:?}"
        );
    }
    assert_eq!(side[0], format!("{}   {}", AGENT[0], CLI[0]));
    assert_eq!(crate::editor::str_display_width(&side[0]), 66);
    assert!(
        Layout::for_width(66, true) == Layout::Stacked,
        "too narrow for side by side: stacked"
    );
}

#[test]
fn the_one_line_forms_are_those_of_the_script() {
    assert_eq!(plain_rows(47, true), vec![format!("{INDENT}▌▌ AGENT CLI")]);
    assert_eq!(
        plain_rows(120, false),
        vec![format!("{INDENT}>_ AGENT CLI")]
    );
    assert_eq!(plain_rows(40, false), vec![format!("{INDENT}>_ AGENT CLI")]);
}

#[test]
fn the_plain_rows_are_byte_for_byte_those_of_the_script() {
    // Captured from the script on a terminal of each size with colour off.
    for (width, name) in [
        (120, "plain_120"),
        (70, "plain_70"),
        (69, "plain_69"),
        (48, "plain_48"),
        (47, "plain_47"),
    ] {
        assert_eq!(
            plain_text(width, true),
            fixture(name),
            "width {width}: the plain logo differs from the script's"
        );
    }
    assert_eq!(
        plain_text(120, false),
        fixture("plain_ascii"),
        "without UTF-8 the logo differs from the script's"
    );
}

#[test]
fn the_script_itself_gives_the_same_plain_rows_when_it_is_present() {
    // The reference run against the rows, when the script is in the tree; a
    // checkout without it still has the stored copies above.
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("agent-cli-logo.sh");
    if !script.exists() {
        return;
    }
    let out = std::process::Command::new("bash")
        .arg(&script)
        .args(["--no-anim", "--tagline", &format!("v{}", version())])
        .env("NO_COLOR", "1")
        .env("LC_ALL", "C.UTF-8")
        .env("LANG", "C.UTF-8")
        .output()
        .expect("the script runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Without a terminal the script assumes 80 columns: both words side by side.
    assert_eq!(
        String::from_utf8(out.stdout).expect("UTF-8"),
        plain_text(80, true),
        "the script's plain output and the rendered logo differ"
    );
}

#[test]
fn the_tag_line_carries_the_version() {
    assert_eq!(tag_line(), format!("  v{}", version()));
    assert!(block(120, true, Depth::None, theme("ocean")).contains(&tag_line()));
}

#[test]
fn every_layout_row_fits_its_terminal() {
    for width in [47usize, 48, 60, 69, 70, 80, 120] {
        let rows = plain_rows(width, true);
        assert!(
            rows.iter()
                .all(|r| crate::editor::str_display_width(r) <= width),
            "a row wraps at width {width}: {rows:?}"
        );
    }
}

#[test]
fn the_locale_rule_is_that_of_the_script() {
    assert!(locale_is_utf8(Some("ja_JP.UTF-8"), None, None));
    assert!(locale_is_utf8(None, Some("C.utf8"), None));
    assert!(locale_is_utf8(None, None, Some("en_US.UTF-8")));
    assert!(
        locale_is_utf8(Some(""), Some(""), Some("ja_JP.UTF-8")),
        "an empty value is skipped"
    );
    assert!(
        !locale_is_utf8(Some("C"), Some("ja_JP.UTF-8"), None),
        "LC_ALL decides"
    );
    assert!(
        !locale_is_utf8(None, Some("C"), Some("ja_JP.UTF-8")),
        "LC_CTYPE decides before LANG"
    );
    assert!(!locale_is_utf8(None, None, Some("C")));
    assert!(!locale_is_utf8(None, None, None));
}

fn color_fixture(theme: &str) -> String {
    match theme {
        "ocean" => include_str!("../../../tests/logo/fixtures/color_ocean_120.txt"),
        "ember" => include_str!("../../../tests/logo/fixtures/color_ember_120.txt"),
        "matrix" => include_str!("../../../tests/logo/fixtures/color_matrix_120.txt"),
        _ => panic!("no colour fixture for {theme}"),
    }
    .to_string()
}

/// The logo block as one string, each line ended by `\n`.
fn block_text(width: usize, utf8: bool, depth: Depth, theme: Theme) -> String {
    let mut out = String::new();
    for line in block(width, utf8, depth, theme) {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

#[test]
fn the_colored_logo_is_byte_for_byte_that_of_the_script_in_true_color() {
    // Captured from the script on a true-colour terminal of 120 columns.
    for t in THEMES {
        assert_eq!(
            block_text(120, true, Depth::TrueColor, t),
            color_fixture(t.name),
            "theme {}: the coloured logo differs from the script's",
            t.name
        );
    }
}

#[test]
fn the_themes_are_the_three_of_the_script_and_the_default_is_ocean() {
    assert_eq!(
        THEMES.iter().map(|t| t.name).collect::<Vec<_>>(),
        ["ocean", "ember", "matrix"]
    );
    assert_eq!(
        theme("ember").stops,
        [(255, 214, 70), (255, 110, 50), (235, 40, 110)]
    );
    assert_eq!(
        theme("matrix").stops,
        [(190, 255, 120), (40, 220, 110), (0, 140, 120)]
    );
    assert_eq!(
        theme("ocean").stops,
        [(0, 245, 212), (0, 150, 255), (150, 90, 255)]
    );
    assert_eq!(
        theme("no such theme"),
        theme("ocean"),
        "an unknown name is the default"
    );
}

#[test]
fn the_gradient_runs_through_the_three_stops_with_the_script_s_arithmetic() {
    let stops = theme("ocean").stops;
    // The ends are the outer stops; the middle is the second stop.
    assert_eq!(gradient(0, 100, stops), (0, 245, 212));
    assert_eq!(gradient(100, 100, stops), (150, 90, 255));
    let (r, g, b) = gradient(50, 100, stops);
    assert_eq!((r, g, b), (0, 150, 255), "half way is the second stop");
    // A quarter of the way: first to second stop, 500 of 1000, with integer division.
    assert_eq!(gradient(25, 100, stops), (0, 197, 233));
    // Three quarters: second to third stop.
    assert_eq!(gradient(75, 100, stops), (75, 120, 255));
    // Beyond the end the colour stays at the last stop.
    assert_eq!(gradient(150, 100, stops), (150, 90, 255));
}

#[test]
fn the_frame_is_darkened_to_45_percent() {
    assert_eq!(darken((100, 200, 255)), (45, 90, 114));
    let t = theme("ocean");
    // The frame glyph at the top left corner of the face.
    assert_eq!(
        cell_color('╗', 0, 6, 66, 6, t),
        darken(gradient(6, span(66, 6), t.stops))
    );
    // A letter glyph is not darkened.
    assert_eq!(
        cell_color('█', 0, 0, 66, 6, t),
        gradient(0, span(66, 6), t.stops)
    );
}

#[test]
fn the_escape_sequences_are_those_of_the_script() {
    assert_eq!(
        escape((0, 245, 212), Depth::TrueColor),
        "\x1b[38;2;0;245;212m"
    );
    // The 256-palette conversion: each component to 0..=5, the 6 x 6 x 6 cube from index 16.
    assert_eq!(escape((0, 245, 212), Depth::Palette256), "\x1b[38;5;50m");
    assert_eq!(escape((255, 255, 255), Depth::Palette256), "\x1b[38;5;231m");
    assert_eq!(escape((0, 0, 0), Depth::Palette256), "\x1b[38;5;16m");
    assert_eq!(escape((1, 2, 3), Depth::None), "");
}

#[test]
fn the_256_color_rows_use_the_palette_and_no_true_color() {
    let rows = colored_rows(
        &Layout::SideBySide.rows(),
        Depth::Palette256,
        theme("ocean"),
    );
    assert_eq!(rows.len(), 6);
    assert!(rows
        .iter()
        .all(|r| r.contains("\x1b[38;5;") && !r.contains("38;2;")));
    assert!(rows.iter().all(|r| r.ends_with("\x1b[0m")));
    assert!(rows.iter().all(|r| r.starts_with("\x1b[K  ")));
}

#[test]
fn without_colour_the_block_is_the_plain_one() {
    assert_eq!(
        block_text(120, true, Depth::None, theme("ember")),
        plain_text(120, true)
    );
}

#[test]
fn the_color_is_written_only_when_it_changes() {
    // In a row, two neighbouring glyphs of one colour share one sequence.
    let rows = colored_rows(&Layout::SideBySide.rows(), Depth::TrueColor, theme("ocean"));
    let seqs = rows[0].matches("\x1b[38;2;").count();
    let glyphs = rows[0].chars().filter(|c| *c != ' ').count() - 2; // minus the K and 0m markers' digits
    assert!(
        seqs < glyphs,
        "fewer sequences than glyphs: {seqs} < {glyphs}"
    );
}

fn side_rows() -> (Vec<String>, usize) {
    let rows = Layout::SideBySide.rows();
    let widest = rows
        .iter()
        .map(|r| crate::editor::str_display_width(r))
        .max()
        .unwrap_or(0);
    (rows, widest)
}

#[test]
fn the_setting_switches_the_standard_animation_on_or_off() {
    assert_eq!(ANIMATION_SETTINGS, ["decode", "none"]);
    assert!(animation_enabled("decode"));
    assert!(!animation_enabled("none"));
    // Any other word plays the standard animation too (the default).
    assert!(animation_enabled("sparkle"));
}

#[test]
fn the_standard_animation_is_decode_and_then_sweep() {
    let (rows, widest) = side_rows();
    let frames = standard_animation(&rows, widest, Depth::TrueColor, theme("ocean"), true, 3);
    let decode = animation(
        Style::Decode,
        &rows,
        widest,
        Depth::TrueColor,
        theme("ocean"),
        true,
        3,
    );
    let sweep = animation(
        Style::Sweep,
        &rows,
        widest,
        Depth::TrueColor,
        theme("ocean"),
        true,
        3 ^ 0xA5A5_A5A5_A5A5_A5A5,
    );
    assert_eq!(frames.len(), decode.len() + sweep.len());
    assert_eq!(&frames[..decode.len()], &decode[..]);
    assert_eq!(&frames[decode.len()..], &sweep[..]);
    // The last frame of each part is the logo itself.
    let logo = colored_rows(&rows, Depth::TrueColor, theme("ocean"));
    assert_eq!(frames[decode.len() - 1].0, logo);
    assert_eq!(frames.last().unwrap().0, logo);
}

#[test]
fn the_frame_schedule_is_that_of_the_script() {
    // The script's loop bounds: sweep h = 0..span+7 step 5, decode 2..span+24
    // step 4, flow 0..span*2 step 5, glitch its fixed list.
    let span = 66 + 12; // the side-by-side face at 120 columns: 66 wide, 6 rows
    assert_eq!(
        steps(Style::Sweep, span),
        (0..span + 7).step_by(5).collect::<Vec<_>>()
    );
    assert_eq!(
        steps(Style::Decode, span),
        (2..span + 24).step_by(4).collect::<Vec<_>>()
    );
    assert_eq!(
        steps(Style::Flow, span),
        (0..span * 2).step_by(5).collect::<Vec<_>>()
    );
    assert_eq!(
        steps(Style::Glitch, span),
        [12, 12, 11, 10, 9, 8, 7, 0, 0, 0, 9, 6, 0, 0, 4, 2]
    );
    assert_eq!(frame_delay_ms(Style::Glitch), 40);
    for style in [Style::Decode, Style::Sweep, Style::Flow] {
        assert_eq!(frame_delay_ms(style), 20);
    }
}

#[test]
fn the_last_frame_of_every_animation_is_the_logo_itself() {
    let (rows, widest) = side_rows();
    for style in [Style::Decode, Style::Sweep, Style::Glitch, Style::Flow] {
        let frames = animation(
            style,
            &rows,
            widest,
            Depth::TrueColor,
            theme("ocean"),
            true,
            7,
        );
        let (last, delay) = frames.last().unwrap();
        assert_eq!(*delay, 0, "{style:?}: the last frame is held");
        assert_eq!(
            last,
            &colored_rows(&rows, Depth::TrueColor, theme("ocean")),
            "{style:?}: the last frame is the coloured logo"
        );
        assert!(
            frames.len() > 1,
            "{style:?}: the animation has frames before the logo"
        );
    }
}

#[test]
fn the_first_frame_of_decode_and_glitch_differs_from_the_logo() {
    let (rows, widest) = side_rows();
    let logo = colored_rows(&rows, Depth::TrueColor, theme("ocean"));
    for style in [Style::Decode, Style::Glitch] {
        let frames = animation(
            style,
            &rows,
            widest,
            Depth::TrueColor,
            theme("ocean"),
            true,
            11,
        );
        assert_ne!(
            &frames[0].0, &logo,
            "{style:?}: the first frame shows noise, not the logo"
        );
    }
}

#[test]
fn the_sweep_and_flow_frames_are_those_of_the_script() {
    // Captured from the script on a true-colour terminal of 120 columns; the
    // concatenated frames (each row ended by CR+LF) equal the script's bytes
    // for the two styles whose frames carry no random noise.
    let (rows, widest) = side_rows();
    for (style, name) in [
        (Style::Sweep, "anim_sweep_120"),
        (Style::Flow, "anim_flow_120"),
    ] {
        let frames = animation(
            style,
            &rows,
            widest,
            Depth::TrueColor,
            theme("ocean"),
            true,
            1,
        );
        let mut out = Vec::new();
        for (frame_rows, _) in &frames {
            for r in frame_rows {
                out.extend_from_slice(r.as_bytes());
                out.extend_from_slice(b"\r\n");
            }
        }
        let stored: &[u8] = match name {
            "anim_sweep_120" => include_bytes!("../../../tests/logo/fixtures/anim_sweep_120.bin"),
            _ => include_bytes!("../../../tests/logo/fixtures/anim_flow_120.bin"),
        };
        assert_eq!(
            out.as_slice(),
            stored,
            "{name}: the frames differ from the script's"
        );
    }
}

#[test]
fn the_animation_plays_only_where_the_script_plays_it() {
    let (_, widest) = side_rows();
    // The script's rule: lines > rows + 3, columns >= width + 4, colour on.
    assert!(animation_fits(120, 40, widest, 6, Depth::TrueColor));
    assert!(!animation_fits(120, 40, widest, 6, Depth::None));
    assert!(!animation_fits(widest + 3, 40, widest, 6, Depth::TrueColor));
    assert!(animation_fits(widest + 4, 40, widest, 6, Depth::TrueColor));
    assert!(!animation_fits(120, 9, widest, 6, Depth::TrueColor));
    assert!(animation_fits(120, 10, widest, 6, Depth::TrueColor));
}

#[test]
fn the_noise_is_the_scripts_alphabet_with_the_block_shades_only_in_utf8() {
    assert!(NOISE_UTF8.starts_with(NOISE_ASCII));
    assert_eq!(NOISE_ASCII, "01<>/\\|#$%&*+=?");
    assert!(NOISE_UTF8.chars().count() > NOISE_ASCII.chars().count());
}
