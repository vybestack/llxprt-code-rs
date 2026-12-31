//! llxprt-code-rs: a headless, process-per-request coding agent built on SerdesAI.

#![deny(rustdoc::broken_intra_doc_links)]

#[cfg(test)]
extern crate self as llxprt_code_rs;
#[cfg(test)]
mod log_fixture;

mod allocation_counters;
#[global_allocator]
static GLOBAL_ALLOCATOR: allocation_counters::CountingAllocator =
    allocation_counters::CountingAllocator;

pub mod adapter;
pub mod agent;
mod app_paths;
pub mod cache_output;
pub mod cli;
pub mod config;
pub mod connections;
pub mod context_eval;
pub mod context_kernel;
pub mod envelope;
pub mod grade;
pub mod harness;
pub mod jsonl;
mod jsonl_sink;
#[cfg(target_os = "macos")]
mod keychain;
pub mod limits;
pub mod memory_profile;
pub mod model;
mod model_api;
pub mod models_list;
pub mod preview;
pub mod process;
pub mod profile;
pub mod profiles_ui;
pub mod provider_keys;
pub mod reasoning;
pub mod redact;
pub mod request_source;
mod safe_file;
pub mod session;
mod session_location;
pub mod settings;
pub mod telemetry;
pub mod tools;
pub mod transcript;
pub mod transport;
pub mod ui;
pub(crate) mod ui_prefs;
pub mod ui_turn;

pub mod target;

pub mod context_ingress;
pub mod context_policy;
pub mod context_store;
pub mod context_txn;

pub mod context_management;

pub mod context_gateway;

#[cfg(test)]
mod test_loopback;

#[cfg(test)]
mod test_retry_clock;
