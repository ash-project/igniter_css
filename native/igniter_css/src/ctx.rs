// SPDX-FileCopyrightText: 2025 igniter_css contributors <https://github.com/ash-project/igniter_css/graphs/contributors>
//
// SPDX-License-Identifier: MIT

//! `ParseCtx` owns the source string and its lossless parse, plus the handful
//! of formatting facts every codemod needs so that inserted text looks like the
//! text the user already wrote.
//!
//! This module and `locate` are the only two places allowed to name Biome
//! types, so an upgrade touches two files rather than twenty.

use biome_css_parser::{parse_css, CssParse, CssParserOptions};
use biome_css_syntax::{CssLanguage, CssSyntaxKind, CssSyntaxNode, CssSyntaxToken};
use biome_diagnostics::Diagnostic;
use biome_languages::CssFileSource;
use biome_rowan::TextRange;
use std::collections::BTreeMap;

pub const BOM: &str = "\u{feff}";

/// Maximum nesting we are willing to hand to the parser.
///
/// Biome's CSS parser is recursive descent and rowan's tree drop recurses too,
/// so deeply nested input overflows the stack. That is an abort, not a panic:
/// `catch_unwind` cannot intercept it, and inside a NIF it would take the whole
/// VM down rather than raise in the calling process.
///
/// Measured on a 2 MB test-thread stack, both `{` nesting and `:not(` nesting
/// survive 1000 levels and abort at 2000. A BEAM dirty scheduler thread may
/// have less, so this sits an order of magnitude below the observed failure --
/// and still far above real CSS, which rarely exceeds ten.
pub const MAX_NESTING_DEPTH: usize = 256;

/// Deepest `{` or `(` nesting in `source`, ignoring strings and comments.
///
/// A plain byte scan: it must be cheap and, above all, must not itself recurse.
pub fn nesting_depth(source: &str) -> usize {
    let bytes = source.as_bytes();
    let (mut depth, mut max) = (0usize, 0usize);
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b'{' | b'(' => {
                depth += 1;
                max = max.max(depth);
            }
            b'}' | b')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    max
}

/// Refuse input nested deeply enough to risk a stack overflow in the parser.
pub fn check_nesting(source: &str) -> crate::error::Result<()> {
    let depth = nesting_depth(source);
    if depth > MAX_NESTING_DEPTH {
        return Err(crate::error::CssError::Unparseable(format!(
            "nested {depth} levels deep, limit is {MAX_NESTING_DEPTH}; \
             refusing to parse input that could overflow the stack"
        )));
    }
    Ok(())
}

/// One error the parser raised: what it said, and the byte range it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Newline {
    Lf,
    CrLf,
}

impl Newline {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseOptions {
    /// Treat `//` as a comment. Off by default, matching Biome.
    pub allow_wrong_line_comments: bool,
    pub css_modules: bool,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            // css-in-js habits leak `//` into real .css files often enough that
            // tolerating them by default is the friendlier behaviour, and it
            // cannot lose data: with the flag off those bytes become bogus
            // nodes, with it on they become comments. Either way they survive.
            allow_wrong_line_comments: true,
            css_modules: false,
        }
    }
}

impl ParseOptions {
    pub fn strict() -> Self {
        Self {
            allow_wrong_line_comments: false,
            css_modules: false,
        }
    }

    fn to_biome(self) -> CssParserOptions {
        let mut o = CssParserOptions::default().allow_tailwind_directives();
        if self.allow_wrong_line_comments {
            o = o.allow_wrong_line_comments();
        }
        if self.css_modules {
            o = o.allow_css_modules();
        }
        o
    }
}

pub struct ParseCtx {
    source: String,
    /// The text `parse` was made from, when it is not `source` -- see
    /// [`ParseCtx::new`]. The same length, so an offset is one in both.
    read_as: Option<String>,
    parse: CssParse,
    newline: Newline,
    indent: String,
    has_final_newline: bool,
    has_bom: bool,
}

impl ParseCtx {
    /// Note on the BOM: Biome lexes a leading U+FEFF as part of the first
    /// identifier, which turns `.a` into a type selector named "\u{feff}" and
    /// would silently break every selector match on a BOM'd file. So we strip
    /// it here, work on BOM-less text throughout, and re-attach it in
    /// `restore_bom` on the way out. Every offset in this crate is therefore an
    /// offset into the BOM-less source.
    ///
    /// Note on Tailwind: Biome has a grammar for each of its at-rules, and what
    /// that grammar does not take -- `@variant hover:focus { }`, which Tailwind
    /// 4.3 does -- derails the parse of everything after it. A file with such an
    /// at-rule is parsed again with the first letter of its name hidden, there
    /// and in every other at-rule of that name. Biome then reads them as at-rules
    /// it does not know, whose prelude is any run of tokens, and the rest of the
    /// file as it should.
    /// A name is therefore read from `source`, never from its token.
    pub fn new(source: impl Into<String>, options: ParseOptions) -> Self {
        let raw = source.into();
        let has_bom = raw.starts_with(BOM);
        let source = if has_bom {
            raw[BOM.len()..].to_string()
        } else {
            raw
        };
        let read = |text: &str| parse_css(text, CssFileSource::css(), options.to_biome());
        let mut parse = read(&source);
        let mut read_as: Option<String> = None;
        // A name hidden is not refused again, so this ends.
        loop {
            let refused = refused_tailwind_names(&parse.syntax());
            if refused.is_empty() {
                break;
            }
            let text = hide_names(
                read_as.as_ref().unwrap_or(&source),
                &parse.syntax(),
                &refused,
            );
            parse = read(&text);
            read_as = Some(text);
        }
        let newline = detect_newline(&source);
        let indent = detect_indent(&source);
        let has_final_newline = source.ends_with('\n');
        Self {
            source,
            read_as,
            parse,
            newline,
            indent,
            has_final_newline,
            has_bom,
        }
    }

    pub fn parse_default(source: impl Into<String>) -> Self {
        Self::new(source, ParseOptions::default())
    }

    /// Parse, converting a panic inside the parser into an error.
    ///
    /// Biome's CSS parser asserts that it keeps making progress and panics if
    /// it does not; fuzzing found inputs that trip it ("The parser is no longer
    /// progressing"). Rustler would turn that into an exception in the calling
    /// process, but this library promises `{:error, reason}` for input it
    /// cannot handle, so the panic is caught here and reported as one.
    ///
    /// `AssertUnwindSafe` is sound because nothing is shared: the closure owns
    /// its inputs and any half-built parser state is dropped with them.
    pub fn try_new(source: &str, options: ParseOptions) -> crate::error::Result<Self> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Self::new(source, options)))
            .map_err(|_| {
                crate::error::CssError::Unparseable(
                    "the CSS parser failed on this input and could not report where".to_string(),
                )
            })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn syntax(&self) -> CssSyntaxNode {
        self.parse.syntax()
    }

    pub fn diagnostics_count(&self) -> usize {
        self.parse.diagnostics().len()
    }

    pub fn has_errors(&self) -> bool {
        self.parse.has_errors()
    }

    /// Every error the parser raised, with the bytes it points at, in source
    /// order.
    ///
    /// Biome reports an error without a span only for a whole-file problem;
    /// that one is pinned to the end of the file, where the reader ran out.
    pub fn errors(&self) -> Vec<ParseError> {
        let end = self.source.len();
        let mut errors: Vec<ParseError> = self
            .parse
            .diagnostics()
            .iter()
            .filter(|d| d.is_error())
            .map(|d| {
                let (start, stop) = d
                    .location()
                    .span
                    .map(|r| (usize::from(r.start()), usize::from(r.end())))
                    .unwrap_or((end, end));
                let (start, end) = (start.min(end), stop.clamp(start.min(end), end));
                ParseError {
                    message: self.quoted_as_written(d.message.to_string(), start, end),
                    start,
                    end,
                }
            })
            .collect();
        errors.sort_by_key(|e| (e.start, e.end));
        errors
    }

    /// `message`, about `start..end`, quoting that text as the author wrote it
    /// rather than as it was read.
    fn quoted_as_written(&self, message: String, start: usize, end: usize) -> String {
        let read = self.read_as.as_ref().and_then(|text| text.get(start..end));
        match (read, self.source.get(start..end)) {
            (Some(read), Some(written)) if read != written => message.replace(read, written),
            _ => message,
        }
    }

    /// The parse is lossless by construction, but assert it before we let any
    /// codemod compute offsets against it. If this ever fails, the byte-range
    /// design's foundation is gone and we must refuse to patch rather than
    /// risk destroying the input.
    pub fn round_trips(&self) -> bool {
        self.parse.syntax().to_string() == *self.read_as.as_ref().unwrap_or(&self.source)
    }

    pub fn newline(&self) -> Newline {
        self.newline
    }

    pub fn nl(&self) -> &'static str {
        self.newline.as_str()
    }

    /// The file's indent unit -- one level, e.g. `"  "` or `"\t"`.
    pub fn indent(&self) -> &str {
        &self.indent
    }

    pub fn has_final_newline(&self) -> bool {
        self.has_final_newline
    }

    pub fn has_bom(&self) -> bool {
        self.has_bom
    }

    /// Put the BOM back on a result produced from `self.source()`.
    pub fn restore_bom(&self, out: String) -> String {
        if self.has_bom {
            let mut s = String::with_capacity(BOM.len() + out.len());
            s.push_str(BOM);
            s.push_str(&out);
            s
        } else {
            out
        }
    }

    /// Are `{` and `}` balanced across the whole file?
    ///
    /// Checked against the token stream, so braces inside strings and comments
    /// do not count. An unbalanced file cannot be patched safely: text inserted
    /// "at the top level" would land inside somebody's unterminated block, and
    /// a wrong patch is far worse than no patch.
    ///
    /// A brace Biome skipped is one an unclosed `@import "x" source(` ran over,
    /// with the rules around it: what is left does not balance, whatever it
    /// counts to.
    pub fn braces_are_balanced(&self) -> bool {
        let mut depth = 0i32;
        for token in self
            .parse
            .syntax()
            .descendants_tokens(biome_rowan::Direction::Next)
        {
            if skipped_pieces(&token).any(|p| matches!(p.text(), "{" | "}")) {
                return false;
            }
            match token.kind() {
                CssSyntaxKind::L_CURLY => depth += 1,
                CssSyntaxKind::R_CURLY => {
                    depth -= 1;
                    if depth < 0 {
                        return false;
                    }
                }
                _ => {}
            }
        }
        depth == 0
    }

    pub fn text(&self, range: TextRange) -> &str {
        let start = usize::from(range.start());
        let end = usize::from(range.end());
        self.source.get(start..end).unwrap_or("")
    }

    /// Byte offset of the start of the line containing `offset`.
    pub fn line_start(&self, offset: usize) -> usize {
        self.source[..offset]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0)
    }

    /// Byte offset just past the newline terminating the line containing
    /// `offset`, or EOF.
    pub fn line_end_inclusive(&self, offset: usize) -> usize {
        match self.source[offset..].find('\n') {
            Some(i) => offset + i + 1,
            None => self.source.len(),
        }
    }

    /// Leading whitespace of the line containing `offset` -- the indentation to
    /// copy when inserting a sibling next to it.
    pub fn indent_at(&self, offset: usize) -> &str {
        let start = self.line_start(offset);
        let line = &self.source[start..];
        let ws = line
            .find(|c: char| c != ' ' && c != '\t')
            .unwrap_or(line.len());
        &line[..ws]
    }

    /// Everything between the start of the line and `offset` is whitespace.
    pub fn is_at_line_start(&self, offset: usize) -> bool {
        self.source[self.line_start(offset)..offset]
            .chars()
            .all(|c| c == ' ' || c == '\t')
    }

    /// Everything between `offset` and the end of the line is whitespace.
    pub fn is_at_line_end(&self, offset: usize) -> bool {
        let rest = &self.source[offset..];
        let upto = rest.find('\n').unwrap_or(rest.len());
        rest[..upto]
            .chars()
            .all(|c| c == ' ' || c == '\t' || c == '\r')
    }
}

/// The pieces of source before `token` that the parser skipped. Biome has no
/// node for the options Tailwind adds to an `@import`, `source(none)` or
/// `prefix(tw)`, and hangs their tokens on the one after them.
pub fn skipped_pieces(
    token: &CssSyntaxToken,
) -> impl Iterator<Item = biome_rowan::SyntaxTriviaPiece<CssLanguage>> {
    token
        .leading_trivia()
        .pieces()
        .filter(|p| p.kind() == biome_rowan::TriviaPieceKind::Skipped)
}

/// Is this the name of an at-rule Tailwind adds?
fn is_tailwind_name(kind: CssSyntaxKind) -> bool {
    matches!(
        kind,
        CssSyntaxKind::THEME_KW
            | CssSyntaxKind::UTILITY_KW
            | CssSyntaxKind::VARIANT_KW
            | CssSyntaxKind::CUSTOM_VARIANT_KW
            | CssSyntaxKind::APPLY_KW
            | CssSyntaxKind::SOURCE_KW
            | CssSyntaxKind::REFERENCE_KW
            | CssSyntaxKind::CONFIG_KW
            | CssSyntaxKind::PLUGIN_KW
            | CssSyntaxKind::SLOT_KW
    )
}

/// The names of the Tailwind at-rules Biome stopped reading before their end.
///
/// One it read whole ends with its `;` or its block, or was left unfinished at
/// the `}` of the block it is in or the end of the file.
fn refused_tailwind_names(root: &CssSyntaxNode) -> Vec<CssSyntaxKind> {
    let mut names: Vec<_> = root
        .descendants()
        .filter(|n| n.kind() == CssSyntaxKind::CSS_AT_RULE)
        .filter_map(|n| n.children().next())
        .filter(|at| at.first_token().is_some_and(|t| is_tailwind_name(t.kind())))
        .filter(|at| {
            let starts_with_brace = |block: &CssSyntaxNode| {
                block
                    .first_token()
                    .is_some_and(|t| t.kind() == CssSyntaxKind::L_CURLY)
            };
            let Some(last) = at.last_token() else {
                return false;
            };
            // A block with no `{` holds what followed the part it refused.
            let lost = at.children().any(|block| {
                block.kind() == CssSyntaxKind::CSS_BOGUS_BLOCK
                    && block.first_token().is_some()
                    && !starts_with_brace(&block)
            });
            let whole = last.kind() == CssSyntaxKind::SEMICOLON
                || at.children().any(|block| starts_with_brace(&block));
            let unfinished = last.next_token().is_none_or(|next| {
                matches!(next.kind(), CssSyntaxKind::R_CURLY | CssSyntaxKind::EOF)
            });
            // A class of an `@apply` is one token up to a space or a brace.
            let cut_short = at.kind() == CssSyntaxKind::TW_APPLY_AT_RULE
                && at
                    .descendants_tokens(biome_rowan::Direction::Next)
                    .any(|t| t.kind() == CssSyntaxKind::IDENT && opens_a_bracket(t.text_trimmed()));
            let refused = at.kind() == CssSyntaxKind::CSS_BOGUS_AT_RULE;
            refused || lost || cut_short || !(whole || unfinished)
        })
        .filter_map(|at| at.first_token())
        .map(|name| name.kind())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Does this class name have more brackets opened than closed, as the
/// `[@media(hover:hover){&:hover` of `[@media(hover:hover){&:hover}]:p-1` does?
fn opens_a_bracket(class: &str) -> bool {
    class.matches(['(', '[', '{']).count() > class.matches([')', ']', '}']).count()
}

/// `source`, whose syntax is `root`, with the first letter of each at-rule name
/// in `names` hidden.
fn hide_names(source: &str, root: &CssSyntaxNode, names: &[CssSyntaxKind]) -> String {
    let mut out = String::with_capacity(source.len());
    let mut done = 0;
    for at in root
        .descendants_tokens(biome_rowan::Direction::Next)
        .filter(|t| t.kind() == CssSyntaxKind::AT)
    {
        let Some(name) = at.next_token().filter(|name| names.contains(&name.kind())) else {
            continue;
        };
        let start = usize::from(name.text_trimmed_range().start());
        out.push_str(&source[done..start]);
        out.push('_');
        done = start + 1;
    }
    out.push_str(&source[done..]);
    out
}

fn detect_newline(source: &str) -> Newline {
    match (source.find("\r\n"), source.find('\n')) {
        // The first newline in the file wins. `find("\r\n")` points at the CR,
        // so an equal-or-earlier position means the first LF is part of a CRLF.
        (Some(crlf), Some(lf)) if crlf + 1 == lf => Newline::CrLf,
        _ => Newline::Lf,
    }
}

/// Infer one indent level from the file's own declarations.
///
/// We look at the leading whitespace of lines that sit inside a block and take
/// the most common non-empty prefix. Tabs win outright if any indented line
/// uses them, since mixing is worse than guessing the width wrong.
fn detect_indent(source: &str) -> String {
    let mut saw_tab = false;
    let mut widths: Vec<usize> = Vec::new();

    for line in source.lines() {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() {
            continue;
        }
        let ws = &line[..line.len() - trimmed.len()];
        if ws.is_empty() {
            continue;
        }
        if ws.contains('\t') {
            saw_tab = true;
        } else {
            widths.push(ws.len());
        }
    }

    if saw_tab {
        return "\t".to_string();
    }

    let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
    for w in widths {
        *counts.entry(w).or_default() += 1;
    }

    counts
        .into_iter()
        .max_by_key(|&(width, count)| (count, std::cmp::Reverse(width)))
        .map(|(width, _)| " ".repeat(width))
        .unwrap_or_else(|| "  ".to_string())
}

/// True for the kinds that make up a comment trivia piece.
pub fn is_comment_kind(kind: biome_rowan::TriviaPieceKind) -> bool {
    matches!(
        kind,
        biome_rowan::TriviaPieceKind::SingleLineComment
            | biome_rowan::TriviaPieceKind::MultiLineComment
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_lf() {
        assert_eq!(detect_newline(".a {\n  color: red;\n}\n"), Newline::Lf);
    }

    #[test]
    fn detects_crlf() {
        assert_eq!(
            detect_newline(".a {\r\n  color: red;\r\n}\r\n"),
            Newline::CrLf
        );
    }

    #[test]
    fn defaults_to_lf_when_there_are_no_newlines() {
        assert_eq!(detect_newline(".a{color:red}"), Newline::Lf);
    }

    #[test]
    fn a_lone_cr_later_in_the_file_does_not_make_it_crlf() {
        assert_eq!(detect_newline(".a {\n  content: \"\r\n\";\n}"), Newline::Lf);
    }

    #[test]
    fn detects_two_space_indent() {
        assert_eq!(detect_indent(".a {\n  color: red;\n}\n"), "  ");
    }

    #[test]
    fn detects_four_space_indent() {
        assert_eq!(detect_indent(".a {\n    color: red;\n}\n"), "    ");
    }

    #[test]
    fn detects_tab_indent() {
        assert_eq!(detect_indent(".a {\n\tcolor: red;\n}\n"), "\t");
    }

    #[test]
    fn falls_back_to_two_spaces_when_nothing_is_indented() {
        assert_eq!(detect_indent(".a{color:red}"), "  ");
        assert_eq!(detect_indent(""), "  ");
    }

    #[test]
    fn nested_indentation_still_reports_one_level() {
        let src = "@media (min-width: 1px) {\n  .a {\n    color: red;\n  }\n}\n";
        assert_eq!(detect_indent(src), "  ");
    }

    #[test]
    fn a_stray_shallow_line_does_not_decide_the_width() {
        let src = concat!(
            ".a {\n",
            "    color: red;\n",
            "    margin: 0;\n",
            "    padding: 0;\n",
            "}\n",
            "@media (min-width: 1px) {\n",
            "  .b {\n",
            "    color: blue;\n",
            "  }\n",
            "}\n"
        );
        assert_eq!(detect_indent(src), "    ");
    }

    #[test]
    fn a_tie_prefers_the_shallower_width() {
        assert_eq!(
            detect_indent(".a {\n  x: 1;\n}\n.b {\n    y: 2;\n}\n"),
            "  "
        );
    }

    #[test]
    fn balanced_braces_are_recognised() {
        assert!(ParseCtx::parse_default(".a { color: red; }\n").braces_are_balanced());
        assert!(ParseCtx::parse_default("").braces_are_balanced());
        assert!(ParseCtx::parse_default("@media print { .a { b: c; } }").braces_are_balanced());
    }

    #[test]
    fn unbalanced_braces_are_rejected() {
        assert!(!ParseCtx::parse_default(".a {\n  color: red;\n").braces_are_balanced());
        assert!(!ParseCtx::parse_default(".a {}\n}\n").braces_are_balanced());
        assert!(!ParseCtx::parse_default("}").braces_are_balanced());
    }

    #[test]
    fn braces_inside_strings_and_comments_do_not_count() {
        assert!(ParseCtx::parse_default(".a::after { content: \"{\"; }").braces_are_balanced());
        assert!(ParseCtx::parse_default("/* { */ .a { b: c; }").braces_are_balanced());
    }

    #[test]
    fn ctx_reports_file_shape() {
        let ctx = ParseCtx::parse_default(".a {\n  color: red;\n}\n");
        assert_eq!(ctx.nl(), "\n");
        assert_eq!(ctx.indent(), "  ");
        assert!(ctx.has_final_newline());
        assert!(!ctx.has_bom());
        assert!(ctx.round_trips());
    }

    #[test]
    fn ctx_detects_missing_final_newline_and_bom() {
        let ctx = ParseCtx::parse_default("\u{feff}.a { color: red; }");
        assert!(!ctx.has_final_newline());
        assert!(ctx.has_bom());
        assert!(ctx.round_trips());
    }

    #[test]
    fn the_bom_is_stripped_from_the_parsed_source_and_restored_on_output() {
        let ctx = ParseCtx::parse_default("\u{feff}.a { color: red; }\n");
        assert_eq!(ctx.source(), ".a { color: red; }\n");
        assert_eq!(
            ctx.restore_bom(ctx.source().to_string()),
            "\u{feff}.a { color: red; }\n"
        );
    }

    #[test]
    fn restore_bom_is_a_no_op_without_one() {
        let ctx = ParseCtx::parse_default(".a { color: red; }\n");
        assert_eq!(ctx.restore_bom("x".into()), "x");
    }

    #[test]
    fn indent_at_returns_the_line_prefix() {
        let src = ".a {\n    color: red;\n}\n";
        let ctx = ParseCtx::parse_default(src);
        let at = src.find("color").unwrap();
        assert_eq!(ctx.indent_at(at), "    ");
        assert!(ctx.is_at_line_start(at - 4));
    }

    #[test]
    fn line_helpers_agree_on_boundaries() {
        let src = "ab\ncd\n";
        let ctx = ParseCtx::parse_default(src);
        assert_eq!(ctx.line_start(4), 3);
        assert_eq!(ctx.line_end_inclusive(3), 6);
        assert_eq!(ctx.line_end_inclusive(0), 3);
    }

    #[test]
    fn line_comments_are_tolerated_by_default() {
        let ctx = ParseCtx::parse_default("// hi\n.a { color: red; }\n");
        assert!(ctx.round_trips());
        assert!(
            !ctx.has_errors(),
            "`//` should parse as a comment by default"
        );
    }

    #[test]
    fn strict_mode_rejects_line_comments_but_still_round_trips() {
        let ctx = ParseCtx::new("// hi\n.a { color: red; }\n", ParseOptions::strict());
        assert!(ctx.round_trips());
        assert!(ctx.has_errors());
    }

    // Tailwind 4.3 takes each of these; Biome's grammar for the at-rule does
    // not, and loses its place in the rest of the file.
    #[test]
    fn a_tailwind_at_rule_biome_refuses_does_not_derail_the_file() {
        for at_rule in [
            "@variant hover:focus { gap: 1px; }",
            "@variant hover, focus { gap: 1px; }",
            "@variant data-[x=y] { gap: 1px; }",
            "@utility p-1.5 { gap: 1px; }",
            "@custom-variant dark (&:where(.dark, .dark *));",
            "@source none;",
            "@plugin x;",
            ".b { @apply [@media(any-hover:hover){&:hover}]:p-1; }",
        ] {
            let src = format!("@theme {{ --x: red; }}\n{at_rule}\n.z {{ color: red; }}\n");
            let ctx = ParseCtx::parse_default(src.as_str());
            assert!(ctx.round_trips(), "{at_rule}");
            assert!(ctx.braces_are_balanced(), "{at_rule}");
            assert_eq!(ctx.source(), src);
            assert_eq!(ctx.errors().len(), 0, "{at_rule}: {:?}", ctx.errors());
            assert_eq!(crate::locate::top_level_nodes(&ctx).len(), 3, "{at_rule}");
            let theme = crate::locate::find_at_rules_named(&ctx, "theme");
            assert_eq!(theme.len(), 1, "{at_rule}");
        }
    }

    #[test]
    fn a_brace_an_unclosed_import_option_ran_over_is_not_balanced() {
        let ctx = ParseCtx::parse_default("@import \"x\" source(none;\n.a { color: red; }\n");
        assert!(!ctx.braces_are_balanced());
    }
}
