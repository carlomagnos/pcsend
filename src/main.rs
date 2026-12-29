#[cfg(not(windows))]
compile_error!("pcsend v1 only supports Windows");

mod app;
mod cli;
mod clip;
mod config;
mod delta;
mod door;
mod error;
mod files;
mod look;
mod menu;
mod net;
mod old;
mod pair;
mod paths;
mod phone;
mod picker;
mod proto;
mod send;
mod service;
mod staging;
mod text;
mod tls;
mod transfer;
mod view;

fn main() {
    std::process::exit(cli::main());
}
