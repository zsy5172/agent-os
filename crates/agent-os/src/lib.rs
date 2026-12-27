//! Agent OS 宿主服务。本 crate 目前实现管理端后端，见
//! `docs/implementation/admin-backend.md`。

pub mod addresses;
pub mod admin;
pub mod backend;
pub mod backup;
pub mod config;
pub mod db;
pub mod guest;
pub mod hardware;
pub mod im;
pub mod lifecycle;
pub mod machine;
pub mod manage;
pub mod memory;
pub mod node;
pub mod prompt;
pub mod protocol;
pub mod proxy;
pub mod relay;
pub mod render;
pub mod replay;
pub mod runtime;
pub mod safefs;
pub mod service;
pub mod store;
pub mod supervisor;
#[cfg(test)]
pub(crate) mod testutil;
pub mod tls;
pub mod util;
pub mod voice;
pub mod workspace_usage;

pub mod media;
