//! Syntax-highlight vocabulary shared by the editor and the palette preview:
//! plain data, no toolkit. Color mapping is the renderer's job.

/// Semantic token classes a renderer maps onto theme colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Plain,
    Keyword,
    String,
    Comment,
    Number,
    Type,
    Function,
    Punctuation,
}

/// One highlighted region: byte offsets into the line's text (always on
/// char boundaries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSpan {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}
