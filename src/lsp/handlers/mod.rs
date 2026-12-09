//! One file per feature; each adds `impl Server` methods that the router's table points at.

mod actions;
mod calls;
mod completion;
mod hierarchy;
mod hover;
mod links;
mod navigation;
mod rename;
mod semantic_tokens;
mod symbols;
mod text;

pub(super) use completion::parse_include_prefix;
#[cfg(test)]
pub(super) use completion::normalize_include_dir;
#[cfg(test)]
pub(super) use semantic_tokens::encode_semantic_tokens;
