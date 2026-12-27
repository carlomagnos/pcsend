#[cfg(not(windows))]
compile_error!("agentsend v1 only supports Windows");

mod apply;
mod cli;
mod client;
mod config;
mod delta;
mod error;
mod folder;
mod git;
mod gitfiles;
mod handoff;
mod menu;
mod net;
mod pair;
mod paths;
mod plan;
mod proto;
mod quick;
mod scan;
mod send;
mod server;
mod service;
mod tls;
mod watch;

fn main() {
    std::process::exit(cli::main());
}
