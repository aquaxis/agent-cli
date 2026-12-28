//! Tests of the startup logo against the reference script `agent-cli-logo.sh`.

use super::*;

fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// The complete plain block as one string, each line ended by `\n`.
fn plain_text(width: usize, utf8: bool) -> String {
    let mut out = String::new();
    for line in plain_block(width, utf8) {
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
    assert!(plain_block(120, true).contains(&tag_line()));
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
