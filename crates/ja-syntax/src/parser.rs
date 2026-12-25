//! Thread-local cached `tree-sitter-java` parser for zero-overhead incremental parsing.

use std::cell::RefCell;
use tree_sitter::{Parser, Tree};

thread_local! {
    static JAVA_PARSER: RefCell<Parser> = RefCell::new({
        let mut p = Parser::new();
        p.set_language(&tree_sitter_java::LANGUAGE.into())
            .expect("failed to load tree-sitter-java grammar");
        p
    });
}

/// Parse Java source text into a `tree_sitter::Tree`.
pub fn parse_java(source: &str) -> Option<Tree> {
    JAVA_PARSER.with(|cell| cell.borrow_mut().parse(source, None))
}

/// Incrementally re-parse Java source text using a previous `Tree`.
pub fn parse_java_with_old(source: &str, old_tree: Option<&Tree>) -> Option<Tree> {
    JAVA_PARSER.with(|cell| cell.borrow_mut().parse(source, old_tree))
}
