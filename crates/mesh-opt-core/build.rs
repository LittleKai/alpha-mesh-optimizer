fn main() {
    println!("cargo:rerun-if-changed=vendor/ufbx/ufbx.h");
    println!("cargo:rerun-if-changed=vendor/ufbx/ufbx.c");
    println!("cargo:rerun-if-changed=vendor/ufbx/ufbx_bridge.h");
    println!("cargo:rerun-if-changed=vendor/ufbx/ufbx_bridge.c");

    let mut build = cc::Build::new();
    build
        .file("vendor/ufbx/ufbx.c")
        .file("vendor/ufbx/ufbx_bridge.c")
        .include("vendor/ufbx")
        .define("UFBX_REAL_IS_FLOAT", Some("1"))
        .warnings(false);

    if !build.get_compiler().is_like_msvc() {
        build.flag("-std=c99");
    }

    build.compile("ufbx_bridge");
}
