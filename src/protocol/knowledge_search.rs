//! Frozen MCP path to the shared knowledge-search engine.

#[cfg(test)]
pub(crate) use crate::knowledge::search::search_scoped;
#[cfg(all(test, feature = "server"))]
pub(crate) use crate::knowledge::search::select_scoped_sources;
pub(crate) use crate::knowledge::search::{
    KnowledgeSearchProjection, budget_summary, search_scoped_projection, validate_input,
};
