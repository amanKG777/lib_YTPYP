fn main() {
    let mut b = cc::Build::new();
    b.files(["quickjs.c", "libregexp.c", "libunicode.c", "dtoa.c"].map(|f| format!("vendor/quickjs/{f}")))
        .file("csrc/js_shim.c")
        .include("vendor/quickjs")
        .define("WIN32_LEAN_AND_MEAN", None)
        .define("_GNU_SOURCE", None)
        .define("NDEBUG", None)
        // The solver is unusably slow without optimisation, even in debug builds.
        .opt_level(2)
        .warnings(false);
    if b.get_compiler().is_like_msvc() {
        b.flag("/std:c11").flag("/experimental:c11atomics");
    } else {
        b.flag("-std=c11");
    }
    b.compile("ytpipe_quickjs");
    println!("cargo:rerun-if-changed=csrc");
    println!("cargo:rerun-if-changed=vendor/quickjs");
}
