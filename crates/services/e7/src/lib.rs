//! e7 platform additions on top of Stoat.
//!
//! - slash-command interaction framework (`commands`, `routes`)
//! - the official @systembot (`systembot`)
//! - reserved-name rules against impersonation (`reserved`)
//!
//! Everything lives in this crate; upstream files only get one-line hooks
//! (route mounting, friend-route exemptions, reserved-name checks).

#[macro_use]
extern crate rocket;

pub mod admin;
pub mod commands;
pub mod config;
pub mod crypto;
pub mod reserved;
pub mod mesh;
pub mod store;
pub mod routes;
pub mod systembot;

pub use commands::{ApplicationCommand, InteractionRequest, InteractionResponse};
