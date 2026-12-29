use super::*;

/// Whether `s` contains any SGR sequence at all.
pub(crate) fn has_sgr(s: &str) -> bool {
    strip_sgr(s) != s
}

/// Every role, so the palette table itself is covered.
const ALL_ROLES: [Role; 17] = [
    Role::PromptSymbol,
    Role::InputText,
    Role::HistoryEntry,
    Role::AnswerMarker,
    Role::ToolName,
    Role::ToolArgs,
    Role::ToolOutput,
    Role::Thinking,
    Role::Progress,
    Role::Success,
    Role::Failure,
    Role::Info,
    Role::Confirm,
    Role::Hint,
    Role::Banner,
    Role::BannerDetail,
    Role::Scrolled,
];

#[test]
fn strip_sgr_removes_colours_and_keeps_the_drawing() {
    assert_eq!(strip_sgr(&paint(Role::Success, "✔ 1.0s")), "✔ 1.0s");
    assert_eq!(strip_sgr("plain"), "plain");
    // Cursor moves and erases are not colour and must survive.
    assert_eq!(strip_sgr("\u{1b}[2A\u{1b}[0Jx"), "\u{1b}[2A\u{1b}[0Jx");
    assert_eq!(
        strip_sgr(&format!("\u{1b}[0J{}", paint(Role::Info, "hi"))),
        "\u{1b}[0Jhi"
    );
    assert!(has_sgr(&paint(Role::Info, "hi")));
    assert!(!has_sgr("\u{1b}[2Aplain"));
}

#[test]
fn paint_renders_the_palette_entry_of_each_role() {
    assert_eq!(paint(Role::PromptSymbol, "> "), "\u{1b}[1;36m> \u{1b}[0m");
    assert_eq!(paint(Role::InputText, "hi"), "\u{1b}[1mhi\u{1b}[0m");
    assert_eq!(paint(Role::HistoryEntry, "hi"), "\u{1b}[2mhi\u{1b}[0m");
    assert_eq!(
        paint(Role::AnswerMarker, "[answer]"),
        "\u{1b}[1;35m[answer]\u{1b}[0m"
    );
    assert_eq!(paint(Role::ToolArgs, "{}"), "\u{1b}[90m{}\u{1b}[0m");
    // The secondary rows share one dark yellow, with no dim attribute:
    // they are meant to be readable, only less prominent.
    assert_eq!(paint(Role::ToolOutput, "x"), "\u{1b}[33mx\u{1b}[0m");
    assert_eq!(paint(Role::Progress, "⠹ 1.0s"), "\u{1b}[33m⠹ 1.0s\u{1b}[0m");
    assert_eq!(paint(Role::Hint, "/help"), "\u{1b}[33m/help\u{1b}[0m");
    assert_eq!(paint(Role::Success, "✔"), "\u{1b}[1;32m✔\u{1b}[0m");
    assert_eq!(paint(Role::Failure, "✗"), "\u{1b}[1;31m✗\u{1b}[0m");
    assert_eq!(paint(Role::Info, "i"), "\u{1b}[34mi\u{1b}[0m");
    // The scrolled-view marker is reverse video, like the selection
    // highlight: the label reads inverted, no colour of its own.
    assert_eq!(paint(Role::Scrolled, "x"), "\u{1b}[7mx\u{1b}[0m");
    assert_eq!(paint(Role::Confirm, "y/N"), "\u{1b}[1;33my/N\u{1b}[0m");
    assert_eq!(paint(Role::Banner, "b"), "\u{1b}[1;35mb\u{1b}[0m");
    // The startup detail rows carry the terminal's default foreground, so
    // nothing is written around them at all.
    assert_eq!(paint(Role::BannerDetail, "d"), "d");
}

#[test]
fn every_role_is_self_closing_and_uses_ansi_16_only() {
    for role in ALL_ROLES {
        let painted = paint(role, "x");
        let (color, attrs) = sgr(role);
        if color.is_none() && attrs.is_empty() {
            // A default-foreground role writes no sequence to close.
            assert_eq!(painted, "x", "{role:?} must be left unstyled");
            continue;
        }
        assert!(
            painted.starts_with("\u{1b}[") && painted.ends_with("\u{1b}[0m"),
            "{role:?} must open and close its sequence: {painted:?}"
        );
        if let Some(c) = color {
            assert!(
                (30..=37).contains(&c) || (90..=97).contains(&c),
                "{role:?} must use an ANSI 16 foreground colour, got {c}"
            );
        }
    }
}

#[test]
fn paint_of_empty_text_writes_nothing() {
    for role in ALL_ROLES {
        assert_eq!(paint(role, ""), "");
    }
}

#[test]
fn styling_never_changes_the_printable_width() {
    for role in ALL_ROLES {
        for s in ["", "hello", "日本語のテキスト", "⠹ 12.4s", "… +3 more"] {
            assert_eq!(
                crate::editor::str_display_width(&strip_sgr(&paint(role, s))),
                crate::editor::str_display_width(s),
                "{role:?} changed the printable width of {s:?}"
            );
        }
    }
}

#[test]
fn color_mode_parses_and_falls_back_to_auto() {
    assert_eq!(ColorMode::parse("auto"), ColorMode::Auto);
    assert_eq!(ColorMode::parse("always"), ColorMode::Always);
    assert_eq!(ColorMode::parse("never"), ColorMode::Never);
    assert_eq!(ColorMode::parse("ALWAYS"), ColorMode::Always);
    assert_eq!(ColorMode::parse(" never "), ColorMode::Never);
    assert_eq!(ColorMode::parse("rainbow"), ColorMode::Auto);
    assert_eq!(ColorMode::parse(""), ColorMode::Auto);
    assert_eq!(ColorMode::default(), ColorMode::Auto);
}

#[test]
fn resolve_always_and_never_ignore_the_environment() {
    let term = Some("xterm-256color");
    assert!(resolve(ColorMode::Always, false, Some("1"), Some("dumb")));
    assert!(!resolve(ColorMode::Never, true, None, term));
}

#[test]
fn resolve_auto_requires_a_terminal() {
    let term = Some("xterm-256color");
    assert!(resolve(ColorMode::Auto, true, None, term));
    assert!(!resolve(ColorMode::Auto, false, None, term));
}

#[test]
fn resolve_auto_honours_no_color_and_term() {
    let term = Some("xterm-256color");
    // NO_COLOR set to anything non-empty disables colour.
    assert!(!resolve(ColorMode::Auto, true, Some("1"), term));
    assert!(!resolve(ColorMode::Auto, true, Some("0"), term));
    // Set but empty is not a request to disable.
    assert!(resolve(ColorMode::Auto, true, Some(""), term));
    // A terminal that cannot do more than teletype output.
    assert!(!resolve(ColorMode::Auto, true, None, Some("dumb")));
    assert!(!resolve(ColorMode::Auto, true, None, Some("")));
    assert!(!resolve(ColorMode::Auto, true, None, None));
}

#[test]
fn a_plain_theme_returns_the_text_untouched() {
    let theme = Theme::plain();
    for role in ALL_ROLES {
        assert_eq!(theme.out(role, "text"), "text");
        assert_eq!(theme.err(role, "text"), "text");
        assert!(matches!(theme.out(role, "text"), Cow::Borrowed(_)));
    }
}

#[test]
fn the_streams_are_coloured_independently() {
    let theme = Theme {
        stdout: false,
        stderr: true,
    };
    assert_eq!(theme.out(Role::Info, "x"), "x");
    assert_eq!(theme.err(Role::Info, "x"), paint(Role::Info, "x"));
}
