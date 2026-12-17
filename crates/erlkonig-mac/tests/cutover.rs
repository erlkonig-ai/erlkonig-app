#![cfg(target_os = "macos")]

const DESKTOP_BIN: &str = env!("CARGO_BIN_EXE_erlkonig-mac");

include!("../../desktop_cutover.rs");
