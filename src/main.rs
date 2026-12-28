#[cfg(not(windows))]
compile_error!("agentsend v1 only supports Windows");

mod cli;
mod config;
mod delta;
mod error;
mod files;
mod menu;
mod net;
mod pair;
mod paths;
mod proto;
mod send;
mod service;
mod staging;
mod tls;
mod transfer;

fn main() {
    std::process::exit(cli::main());
}
