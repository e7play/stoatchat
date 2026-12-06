//! e7 rooms: networking providers (EasyTier / Headscale), relay nodes
//! (official + community), runtime manifest and the /node, /runtime commands.
//!
//! Design: docs/networking-design.md. This crate is pure logic (no HTTP, no
//! Mongo yet); revolt-e7 mounts it and persists the models.

pub mod commands;
pub mod easytier;
pub mod headscale;
pub mod model;
pub mod pool;
pub mod provider;
