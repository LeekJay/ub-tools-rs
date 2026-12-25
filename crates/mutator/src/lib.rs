//! Pure Rust mutation testing library replacing Python `mutator` and `crapper_link.py`.

#![forbid(unsafe_code)]

pub mod aliases;
pub mod cache;
pub mod cli;
pub mod coverage;
pub mod crapper_bridge;
pub mod edn;
pub mod engine;
pub mod functions;
pub mod import_graph;
pub mod killer_cache;
pub mod metrics;
pub mod model;
pub(crate) mod overlay;
pub mod path_util;
pub mod probe;
pub(crate) mod python_runner;
pub mod python_schemata;
pub mod report;
pub mod routing;
pub mod runner;
pub(crate) mod rust_runner;
pub mod rust_schemata;
pub mod schemata;
pub(crate) mod schemata_runner;
pub mod sites;
pub mod sources;
pub(crate) mod vitest;
pub(crate) mod vitest_session;
pub mod workers;
