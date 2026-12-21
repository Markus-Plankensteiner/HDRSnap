fn main() {
    println!("cargo:rerun-if-changed=assets/hdrsnap.ico");
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint UI failed to compile");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/hdrsnap.ico");
        res.set("ProductName", "HDRSnap");
        res.set("FileDescription", "HDRSnap");
        res.compile().expect("Windows resources failed to compile");
    }
}
