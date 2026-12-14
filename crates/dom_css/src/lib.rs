//! DOM arena + CSS ownership for A Browser: the arena-backed
//! `Document`, HTML parsing, the simple-selector grammar, and
//! semantic role inference. Split into modules in PR #71;
//! the public API is unchanged (`Document`, `DomNode`,
//! `DomNodeId`, `NodeKind` re-exported at the crate root).

mod arena;
pub mod diagnostics;
mod element;
mod html_parser;
pub mod selector;
mod semantic;
pub mod style_parser;
mod traversal;

pub use arena::{Document, DomNode, DomNodeId, NodeKind};
pub use diagnostics::{CssDiagnostics, Diag, DiagKind};
pub use element::{
    EffectiveSubmitter, FormDataEntry, FormMethod, FormSubmission, InvalidDatasetName,
};
pub use selector::CssSelector;
pub use style_parser::Rgba;

#[cfg(test)]
mod tests;
pub use html_parser::{MAX_HTML_ARENA_NODES, MAX_HTML_ATTACHED_NODES, MAX_HTML_DEPTH};
