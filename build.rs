fn main() {
    // Expose the Cargo target triple (e.g. aarch64-apple-darwin) to the binary,
    // used by `lac install` / `doctor` / `help` for display and package naming.
    println!(
        "cargo:rustc-env=LAC_TARGET={}",
        std::env::var("TARGET").unwrap_or_default()
    );
    println!("cargo:rerun-if-changed=build.rs");
}
