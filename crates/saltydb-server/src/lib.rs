//! SalTyDB server: OData v4 REST API (the reference server REST compatible) over the engine.

/// Asks the running server to stop (the service manager's stop request,
/// or a process's `ServerShutDown`).
pub static STOP: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub mod admission;
pub mod annotations;
pub mod auth;
pub mod batch;
pub mod cellset;
pub mod chore;
pub mod clock;
pub mod cluster;
pub mod compat;
pub mod config;
pub mod configuration;
pub mod contents;
pub mod debug;
pub mod drill;
pub mod filter;
pub mod first_password;
pub mod jwt;
pub mod logs;
pub mod mail;
pub mod mdx;
pub mod metadata;
pub mod odata;
pub mod outbound_tls;
pub mod peer_wire;
pub mod process;
pub mod raft;
pub mod reports;
pub mod rest;
pub mod sandbox;
pub mod schema;
pub mod serve;
pub mod server;
pub mod session_subsets;
pub mod sessions;
pub mod snapshot;
#[cfg(feature = "test-support")]
pub mod testkit;
pub mod threads;
pub mod tls;

pub use server::{router, Registry};
