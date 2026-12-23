//! MCP Gateway: a stdio proxy between an MCP client and an MCP server.
//!
//! Stdout carries protocol messages only. Every log line goes to stderr.
#![deny(clippy::print_stdout)]

pub mod audit;
pub mod cache;
pub mod config;
pub mod framing;
pub mod message;
pub mod policy;
pub mod proxy;
pub mod runtime;
pub mod scan;
