fn main() {
    println!("cargo:rerun-if-env-changed=BUTTERPOLLO_FFMPEG_ROOT");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if let Ok(root) = std::env::var("BUTTERPOLLO_FFMPEG_ROOT") {
        println!("cargo:rustc-link-search=native={root}/lib");
        println!("cargo:rustc-link-lib=static=avcodec");
        println!("cargo:rustc-link-lib=static=avutil");
        println!("cargo:rustc-link-lib=bcrypt");
    }
}
