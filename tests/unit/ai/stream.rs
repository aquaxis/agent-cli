/// A character split across two chunks is decoded whole, never as U+FFFD.
#[test]
fn a_character_split_across_chunks_is_decoded_whole() {
    let text = "節末の演習";
    let bytes = text.as_bytes();
    let mut carry = super::Utf8Carry::default();
    let mut out = String::new();
    for chunk in bytes.chunks(2) {
        out.push_str(&carry.push(chunk));
    }
    assert_eq!(out, text);
    // Bytes that can never form a character still become one U+FFFD each.
    let mut carry = super::Utf8Carry::default();
    assert_eq!(carry.push(&[b'a', 0xFF, b'b']), "a\u{FFFD}b");
}

use super::*;

#[test]
fn sse_accumulator_extracts_frames() {
    let mut a = SseAccumulator::new();
    a.push("data: hello\n\ndata: world\n\n");
    let frames = a.drain_frames();
    assert_eq!(frames, vec!["hello".to_string(), "world".to_string()]);
}

/// The service may end a line with CRLF, LF or CR, and a chunk may end
/// anywhere.
#[test]
fn frames_are_separated_by_any_line_break() {
    for body in [
        "event: a\r\ndata: one\r\n\r\ndata: two\r\ndata: 2\r\n\r\n",
        "event: a\ndata: one\r\n\ndata: two\ndata: 2\n\r\n",
        "event: a\rdata: one\r\rdata: two\rdata: 2\r\r",
    ] {
        for size in 1..body.len() {
            let mut a = SseAccumulator::new();
            let mut frames = Vec::new();
            for chunk in body.as_bytes().chunks(size) {
                a.push(std::str::from_utf8(chunk).unwrap());
                frames.extend(a.drain_frames());
            }
            assert_eq!(frames, ["one", "two\n2"], "{body:?} in chunks of {size}");
        }
    }
}

#[test]
fn sse_accumulator_handles_partial() {
    let mut a = SseAccumulator::new();
    a.push("data: par");
    assert!(a.drain_frames().is_empty());
    a.push("tial\n\n");
    let frames = a.drain_frames();
    assert_eq!(frames, vec!["partial".to_string()]);
}

#[test]
fn sse_accumulator_strips_data_prefix_with_no_space() {
    let mut a = SseAccumulator::new();
    a.push("data:no-space\n\n");
    let frames = a.drain_frames();
    assert_eq!(frames, vec!["no-space".to_string()]);
}

#[test]
fn sse_accumulator_concatenates_multi_data_lines() {
    let mut a = SseAccumulator::new();
    a.push("data: foo\ndata: bar\n\n");
    let frames = a.drain_frames();
    assert_eq!(frames, vec!["foo\nbar".to_string()]);
}

#[test]
fn sse_accumulator_ignores_event_only_frames() {
    let mut a = SseAccumulator::new();
    a.push("event: ping\n\n");
    let frames = a.drain_frames();
    assert!(frames.is_empty());
}
