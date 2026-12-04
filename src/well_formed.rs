//! Frames made parseable before they are routed.
//!
//! A page can hold a string with half of a UTF-16 surrogate pair (`'a\ud800'`
//! in JavaScript), and Chrome writes it in its JSON as the escape `\ud800`
//! (it escapes every character outside ASCII). serde_json refuses a lone
//! surrogate escape (a Rust `String` cannot hold one), so the whole message
//! was unreadable, and the reader ended the connection on it: every pending
//! command failed with `Disconnected`, whether the message was a reply or an
//! event (a console message). Each lone surrogate escape becomes `\ufffd`
//! (U+FFFD, the replacement character) instead, as
//! `String.prototype.toWellFormed` does in the page.

use std::borrow::Cow;

/// The escape of U+FFFD, which takes a lone surrogate escape's place.
const REPLACEMENT: &str = "\\ufffd";

/// Bytes of a `\uXXXX` escape.
const ESCAPE_LEN: usize = 6;

/// What a backslash starts in a JSON string.
enum Escape {
    /// A surrogate pair, `\uD83D\uDE00`: kept.
    Pair,
    /// Half of a pair with no other half: replaced.
    Lone,
    /// Anything else (`\n`, `\\`, `\u00e9`): kept.
    Other,
}

/// `text`, a JSON message, with every `\uXXXX` escape of a lone surrogate
/// replaced by `\ufffd`. A surrogate pair (an emoji) and an escaped
/// backslash followed by `ud800` are left alone. Borrowed when nothing is
/// replaced: a message without a surrogate escape is not even walked.
pub(crate) fn well_formed(text: &str) -> Cow<'_, str> {
    if !text.contains("\\ud") && !text.contains("\\uD") {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let (mut copied, mut at) = (0, 0);
    while let Some(offset) = bytes[at..].iter().position(|byte| *byte == b'\\') {
        let start = at + offset;
        at = match escape_at(bytes, start) {
            Escape::Pair => start + 2 * ESCAPE_LEN,
            Escape::Other => start + 2,
            Escape::Lone => {
                let out = out.get_or_insert_with(|| String::with_capacity(text.len()));
                out.push_str(&text[copied..start]);
                out.push_str(REPLACEMENT);
                copied = start + ESCAPE_LEN;
                copied
            }
        };
        if at >= bytes.len() {
            break;
        }
    }
    match out {
        None => Cow::Borrowed(text),
        Some(mut out) => {
            out.push_str(&text[copied..]);
            Cow::Owned(out)
        }
    }
}

/// What the backslash at `start` of `bytes` starts.
fn escape_at(bytes: &[u8], start: usize) -> Escape {
    match unit_at(bytes, start) {
        Some(0xD800..=0xDBFF) => match unit_at(bytes, start + ESCAPE_LEN) {
            Some(0xDC00..=0xDFFF) => Escape::Pair,
            _ => Escape::Lone,
        },
        Some(0xDC00..=0xDFFF) => Escape::Lone,
        _ => Escape::Other,
    }
}

/// The UTF-16 code unit of the `\uXXXX` escape at `start`, if there is one.
fn unit_at(bytes: &[u8], start: usize) -> Option<u16> {
    let escape = bytes.get(start..start + ESCAPE_LEN)?;
    let (prefix, digits) = escape.split_at(2);
    if prefix != b"\\u" || !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WF-01: A lone high or low surrogate escape becomes `\ufffd`, and the
    /// message parses with U+FFFD in its place.
    #[test]
    fn lone_surrogates_become_the_replacement_character() {
        // Given messages holding a lone high and a lone low surrogate escape
        let high = r#"{"value":"a\ud800b"}"#;
        let low = r#"{"value":"\uDC00z","k\udbff":1}"#;
        // When they are made well-formed
        let (high, low) = (well_formed(high), well_formed(low));
        // Then each lone escape is the replacement character's
        assert_eq!(high, r#"{"value":"a\ufffdb"}"#);
        assert_eq!(low, r#"{"value":"\ufffdz","k\ufffd":1}"#);
        let parsed: serde_json::Value = serde_json::from_str(&high).unwrap();
        assert_eq!(parsed["value"], "a\u{FFFD}b");
    }

    /// WF-02: A surrogate pair, an escaped backslash before `ud800`, and
    /// other escapes are left as they are, borrowed.
    #[test]
    fn pairs_and_other_escapes_are_kept() {
        // Given messages with an emoji's pair (in either case), an escaped
        // backslash followed by "ud800", and other escapes
        let kept = [
            r#"{"value":"\ud83d\ude00"}"#,
            r#"{"value":"\uD83D\uDE00 ok"}"#,
            r#"{"value":"\\ud800"}"#,
            r#"{"value":"\"\n\u00e9\t"}"#,
            r#"{"value":"plain"}"#,
        ];
        for text in kept {
            // When it is made well-formed
            let out = well_formed(text);
            // Then it is the same text, not copied
            assert!(matches!(out, Cow::Borrowed(t) if t == text), "{text}");
        }
    }

    /// WF-03: A high surrogate followed by something other than a low one
    /// (another high one, a cut escape, the end) is lone, and the second
    /// half of a valid pair after it is kept.
    #[test]
    fn a_high_surrogate_needs_its_low_one_right_after() {
        // Given high surrogates followed by a high one, a cut escape, the end
        let cases = [
            (r#""\ud800\ud83d\ude00""#, r#""\ufffd\ud83d\ude00""#),
            (r#""\ud800\u00""#, r#""\ufffd\u00""#),
            (r#""\ud800"#, r#""\ufffd"#),
            (r#""\ud800\\ude00""#, r#""\ufffd\\ude00""#),
        ];
        for (text, wanted) in cases {
            // When it is made well-formed / Then only the lone half changes
            assert_eq!(well_formed(text), wanted, "{text}");
        }
    }
}
