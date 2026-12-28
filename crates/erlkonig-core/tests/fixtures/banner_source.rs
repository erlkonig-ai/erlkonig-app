pub fn banner_source(symbol: &str, tag: &str) -> String {
    include_str!("banner.rs")
        .replace("erlkonig_rust_calc", symbol)
        .replace("mod msg;", "")
        .replace(
            "msg::banner()",
            &format!(r#"format!("{}:{{}}", _in_len)"#, tag),
        )
}
