// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! HTTP route handlers for the indexer service. `docs/Routes.md` lists the routes and
//! `crate::service::router` registers them. Paid queries pass through [`crate::middleware`]
//! first, while `/status` needs no payment but answers only allowlisted fields.

pub mod cost;
pub mod dips_info;
mod health;
mod healthz;
mod reply;
mod request_handler;
mod static_subgraph;
mod status;

pub use dips_info::{dips_info, DipsInfoState};
pub use health::health;
pub use healthz::{healthz, HealthzState};
pub use request_handler::request_handler;
pub use static_subgraph::static_subgraph_request_handler;
pub use status::status;
