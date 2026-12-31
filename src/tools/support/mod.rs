//! Internal support utilities for tool implementations.
//!
//! These modules are not MCP tools themselves; they provide shared plumbing
//! (HTTP client, serde deserializers, parsing helpers) used by the tool
//! modules alongside this one.

pub mod account;
pub mod arg_bounds;
pub mod confirm;
pub mod dry_run;
pub mod enum_args;
pub mod exchange_time;
pub mod fundamental_labels;
pub mod http_client;
pub mod iso_date;
pub mod language;
pub mod legacy_params;
pub mod order_task;
pub mod output_contract;
pub mod parse;
pub mod response_limit;
pub mod scalar_args;
pub mod skills;
pub mod symbol_alias;
pub mod text;
pub mod tolerant;
pub mod us_align;
pub mod us_market;
pub mod us_normalize;
