fn main() {
    // Ruby's symbols are provided by the process that loads the extension, not at link time.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-undefined,dynamic_lookup");
        // Drops local symbols. `strip = "symbols"` in the profile leaves a library recent macOS versions refuse to load.
        println!("cargo:rustc-cdylib-link-arg=-Wl,-x");
    }
}
