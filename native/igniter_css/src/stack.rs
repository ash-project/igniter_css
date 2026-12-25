// SPDX-FileCopyrightText: 2025 igniter_css contributors <https://github.com/ash-project/igniter_css/graphs/contributors>
//
// SPDX-License-Identifier: MIT

//! A stack that fits the text.
//!
//! Biome's parser, rowan's trees and the walks over them all recurse, once for
//! each level a text nests. How deep that is cannot be told before the text is
//! parsed: after a syntax error the parser may read each following block as a
//! child of the one before.
//!
//! What can be told is the most it could be: one level for each bracket that
//! opens and one, much smaller, for each other mark or space between words. So
//! every call runs on a thread of its own with room for that. The memory is
//! only reserved: the system hands out a page when it is touched.

use crate::error::{CssError, Result};

/// Room for the call itself, whatever the text.
const BASE: usize = 2 * 1024 * 1024;

/// Room for one open bracket. The costliest one measured on Biome 0.7.3, a
/// nested `@variant a:b {`, takes about 2.5 KiB in a release build.
const PER_BRACKET: usize = 8 * 1024;

/// Room for one link of a chain (`a > b`, `1 + 2`, `(a) and (b)`). The
/// costliest one measured, a term of a sum, takes about 0.4 KiB.
const PER_LINK: usize = 1024;

/// A debug build's frames are several times as large.
const SCALE: usize = if cfg!(debug_assertions) { 8 } else { 1 };

/// The stack `text` can need, counted in one pass that knows no CSS: a bracket
/// in a string or a comment counts too, so nothing can hide one. A space counts
/// after a word only, as any other one stands beside a mark that counted.
pub fn needed(text: &str) -> usize {
    let is_word =
        |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') || !byte.is_ascii();
    let (size, _) = text
        .bytes()
        .fold((BASE, false), |(size, after_word), byte| {
            let more = match byte {
                b'{' | b'(' | b'[' => PER_BRACKET * SCALE,
                _ if is_word(byte) => 0,
                _ if byte.is_ascii_whitespace() && !after_word => 0,
                _ => PER_LINK * SCALE,
            };
            (size.saturating_add(more), is_word(byte))
        });
    size
}

/// Run `work` on a thread with `size` bytes of stack.
///
/// A system that cannot give that much answers with an error, and so does a
/// panic in `work`.
pub fn with_stack<T: Send>(size: usize, work: impl FnOnce() -> T + Send) -> Result<T> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("igniter_css".to_string())
            .stack_size(size.min(isize::MAX as usize))
            .spawn_scoped(scope, work)
            .map_err(|_| {
                CssError::Unparseable("this text is too large to be read safely".to_string())
            })?
            .join()
            .map_err(|_| CssError::Unparseable("the CSS could not be read".to_string()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marks(text: &str) -> (usize, usize) {
        let room = (needed(text) - BASE) / SCALE;
        (room / PER_BRACKET, room % PER_BRACKET / PER_LINK)
    }

    #[test]
    fn a_bracket_counts_wherever_it_is_written() {
        assert_eq!(marks("a{b{}}"), (2, 2));
        assert_eq!(marks("/*{*/"), (1, 4));
        assert_eq!(marks("\"([\""), (2, 2));
    }

    #[test]
    fn a_space_counts_between_words_only() {
        assert_eq!(marks("a b  c"), (0, 2));
        assert_eq!(marks("a > b"), (0, 2));
        assert_eq!(marks("{\n    a;\n}\n"), (1, 2));
    }

    #[test]
    fn a_panic_and_a_stack_no_system_has_are_errors() {
        assert!(with_stack(BASE, || -> () { panic!("on purpose") }).is_err());
        assert!(with_stack(usize::MAX, || ()).is_err());
        assert_eq!(with_stack(BASE, || 1).unwrap(), 1);
    }
}
