//! DOM arena + CSS ownership for A Browser: the arena-backed
//! `Document`, HTML parsing, the simple-selector grammar, and
//! semantic role inference. Split into modules in PR #71;
//! the public API is unchanged (`Document`, `DomNode`,
//! `DomNodeId`, `NodeKind` re-exported at the crate root).

mod arena;
mod element;
mod html_parser;
mod semantic;
mod selector;
mod traversal;

pub use arena::{Document, DomNode, DomNodeId, NodeKind};

#[cfg(test)]
mod tests;
