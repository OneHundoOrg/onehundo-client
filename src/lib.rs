// Both panic when the reader of our output is gone; use log_line! / out_line! (daemon/core/log.rs).
#![deny(clippy::print_stderr, clippy::print_stdout)]

pub mod daemon_main;

#[path = "../daemon/core/mod.rs"]
pub mod core;

#[path = "../daemon/diagnostics/mod.rs"]
pub mod diagnostics;

#[path = "../daemon/evaluation/mod.rs"]
pub mod evaluation;

#[path = "../daemon/icons/mod.rs"]
pub mod icons;

#[path = "../daemon/ipc/mod.rs"]
pub mod ipc;

#[path = "../daemon/observation/mod.rs"]
pub mod observation;

#[path = "../daemon/packs/mod.rs"]
pub mod packs;

#[path = "../daemon/storage/mod.rs"]
pub mod storage;

#[path = "../daemon/sync/mod.rs"]
pub mod sync;

#[path = "../ui/mod.rs"]
pub mod ui;
