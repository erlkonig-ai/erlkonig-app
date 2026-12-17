#![cfg(target_os = "linux")]

const DESKTOP_BIN: &str = env!("CARGO_BIN_EXE_erlkonig-linux");

include!("../../desktop_cutover.rs");
