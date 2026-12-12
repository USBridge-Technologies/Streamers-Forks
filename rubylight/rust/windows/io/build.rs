fn main() {
    println!("cargo:rerun-if-env-changed=BUTTERPOLLO_OPUS_LIB_DIR");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if let Ok(dir) = std::env::var("BUTTERPOLLO_OPUS_LIB_DIR") {
        println!("cargo:rustc-link-search=native={dir}");
        println!("cargo:rustc-link-lib=static=opus");
    }
}
