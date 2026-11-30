fn main() {
    let source = "vendor/uxplay/lib/playfair";
    let mut build = cc::Build::new();
    build
        .include(source)
        .file(format!("{source}/playfair.c"))
        .file(format!("{source}/omg_hax.c"))
        .file(format!("{source}/sap_hash.c"))
        .file(format!("{source}/hand_garble.c"))
        .file(format!("{source}/modified_md5.c"))
        .file(format!("{source}/rust_bridge.c"))
        .warnings(false)
        .flag_if_supported("-std=c99")
        .flag_if_supported("-fno-strict-aliasing");
    build.compile("playfair_compat");
    for file in [
        "playfair.c",
        "playfair.h",
        "omg_hax.c",
        "omg_hax.h",
        "sap_hash.c",
        "hand_garble.c",
        "modified_md5.c",
        "rust_bridge.c",
    ] {
        println!("cargo:rerun-if-changed={source}/{file}");
    }
    if let Ok(family) = std::env::var("CARGO_CFG_TARGET_FAMILY") {
        if family == "unix" {
            println!("cargo:rustc-link-lib=m");
        }
    }
}
