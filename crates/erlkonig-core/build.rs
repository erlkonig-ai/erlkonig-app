//! Records the target triple this crate is compiled for, so the running host
//! can name its own target without asking a compiler.

fn main() {
    let target = std::env::var("TARGET").expect("cargo sets TARGET for build scripts");
    println!("cargo:rustc-env=ERLKONIG_HOST_TARGET={target}");
    println!("cargo:rerun-if-changed=build.rs");
}
