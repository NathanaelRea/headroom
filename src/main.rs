//! hr: Headroom client, daemon (`hr _daemon`), job entrypoint (`hr _exec`) and completion hook (`hr _record`).
//! Module ownership during the port is listed in docs/scheduler-redesign.md.
#![allow(dead_code)]

mod admission;
mod client;
mod config;
mod control;
mod daemon;
mod db;
mod exec;
mod history_model;
mod host;
mod outside_work;
mod paths;
mod profile;
mod proto;
mod status;
mod suggest;
mod systemd;
mod timeline;
mod user_work;

fn main() {
    std::process::exit(client::main(std::env::args().skip(1).collect()));
}
