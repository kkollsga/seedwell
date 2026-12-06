//! All of this crate's integration tests in one binary (one link, one launch): each former
//! `tests/<name>.rs` is a module here. Tests that measure the process (memory) keep their own binary.

#[allow(unused_imports)]
#[path = "../common/mod.rs"]
mod common;

mod crash;
mod docs;
mod legacy;
mod perf;
mod props;
mod redb4;
mod store;
