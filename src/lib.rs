//! Everything pcsend does, for the commands, the terminal app and the window.
#[cfg(not(windows))]
compile_error!("pcsend v1 only supports Windows");

pub mod app;
pub mod cli;
pub mod config;
pub mod delta;
pub mod door;
pub mod error;
pub mod files;
pub mod login;
pub mod look;
pub mod menu;
pub mod net;
pub mod old;
pub mod pair;
pub mod paths;
pub mod phone;
pub mod picker;
pub mod proto;
pub mod send;
pub mod service;
pub mod staging;
pub mod tls;
pub mod transfer;
pub mod view;
