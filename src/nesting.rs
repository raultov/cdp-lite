//! Messages nested deeper than serde_json reads by default.
//!
//! serde_json refuses JSON nested 128 levels deep or more. Chrome sends up to
//! some 300, and answers a command whose reply would nest deeper with an error
//! of its own (`CBOR: stack limit exceeded`; measured on Chrome 158). A
//! message in between was dropped: a reply left its command to its timeout,
//! and an event was lost without a word. `DOM.getDocument` with `depth: -1`
//! nests two levels per level of the page, so one some 60 elements deep was
//! enough.

use crate::protocol::WsResponse;
use serde::Deserialize;

/// The depth from which serde_json refuses a message by default.
const SERDE_JSON_LIMIT: usize = 128;

/// The deepest message read, somewhat over what Chrome sends. Reading, cloning
/// and dropping one are recursive, so there has to be a limit: a page could
/// overflow the stack. This one takes under 600 KiB of it in a debug build and
/// 140 in a release one; the thread of a tokio worker has 2 MiB.
const MAX_LEVELS: usize = 320;

/// Parses `text`, a message nested up to [`MAX_LEVELS`] deep.
pub(crate) fn parse(text: &str) -> serde_json::Result<WsResponse> {
    serde_json::from_str(text).or_else(|error| {
        // It failed for another reason, or is too deep.
        if !(SERDE_JSON_LIMIT..=MAX_LEVELS).contains(&levels(text)) {
            return Err(error);
        }
        let mut parser = serde_json::Deserializer::from_str(text);
        parser.disable_recursion_limit();
        let response = WsResponse::deserialize(&mut parser)?;
        parser.end()?;
        Ok(response)
    })
}

/// How deep the objects and arrays of `text` nest. Never less than a parser
/// goes into it, even when it is not valid JSON: both read it alike up to the
/// first error, where the parser stops.
fn levels(text: &str) -> usize {
    let (mut depth, mut deepest) = (0_usize, 0);
    let (mut in_string, mut escaped) = (false, false);
    for byte in text.bytes() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            _ if in_string => {}
            b'{' | b'[' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply shaped as `DOM.getDocument`'s, `levels` (an even number) deep:
    /// each node is an object and its array of children.
    fn document(levels: usize) -> String {
        let nodes = (levels - 2) / 2;
        let open = r#"{"nodeName":"DIV","children":["#.repeat(nodes);
        let close = "]}".repeat(nodes);
        format!(r#"{{"id":7,"result":{{"root":{open}{close}}}}}"#)
    }

    /// NE-01: A message is read whole up to the limit, past serde_json's own,
    /// and refused from there on, however deep it goes.
    #[test]
    fn messages_are_read_up_to_the_limit() {
        // Given messages on both sides of serde_json's limit and of this one
        for read in [4, 126, 128, 300, MAX_LEVELS] {
            // When one is parsed / Then it is read whole, up to the limit
            let response = parse(&document(read)).expect("a message within the limit");
            assert_eq!(response.id, Some(7));
            let result = response.result.expect("its result").to_string();
            assert_eq!(levels(&result) + 1, read);
        }
        for refused in [MAX_LEVELS + 2, 1_000_000] {
            // Or refused for its depth, past it
            let error = parse(&document(refused)).expect_err("a message past the limit");
            assert!(error.to_string().starts_with("recursion limit exceeded"));
        }
    }

    /// NE-02: Reading, cloning, writing and dropping the deepest message fit
    /// in 1 MiB of stack, half of what a tokio worker has. An overflow aborts
    /// the tests.
    #[test]
    fn the_deepest_message_fits_in_the_stack() {
        let handling = || {
            let response = parse(&document(MAX_LEVELS)).expect("a message within the limit");
            let copy = response.clone();
            assert_eq!(copy.result, response.result);
            format!("{copy:?}").len()
        };
        let thread = std::thread::Builder::new().stack_size(1 << 20);
        assert!(thread.spawn(handling).unwrap().join().unwrap() > 0);
    }

    /// NE-03: Only brackets out of strings are levels, and invalid JSON has
    /// at least as many as a parser finds before its error.
    #[test]
    fn brackets_in_strings_are_not_levels() {
        let cases = [
            (r#"{"a":[1,{"b":[]}],"c":[[]]}"#, 4),
            (r#"{"a":"[[[","b\"[[":"\\","c":[]}"#, 2),
            (r#""\u005b[[""#, 0),
            ("[[[", 3),
            ("]]}}[", 1),
            ("not json", 0),
        ];
        for (text, wanted) in cases {
            assert_eq!(levels(text), wanted, "{text}");
        }
    }

    /// NE-04: A message that is wrong for another reason keeps its error,
    /// whether it is flat or deep.
    #[test]
    fn other_errors_are_kept() {
        for tree in ["[]", &("[".repeat(200) + &"]".repeat(200))] {
            let cut = format!(r#"{{"id":7,"result":{tree}"#);
            assert!(parse(&cut).expect_err("a message cut short").is_eof());
            let trailing = format!(r#"{{"id":7,"result":{tree}}} x"#);
            let error = parse(&trailing).expect_err("text after the message");
            assert!(error.to_string().starts_with("trailing characters"));
        }
    }
}
