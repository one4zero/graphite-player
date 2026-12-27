fn main() {
    println!("cargo:rerun-if-changed=assets");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/player.ico")
        .set_manifest_file("assets/player.manifest")
        .set_language(0x0419)
        .set("FileDescription", "Плеер")
        .set("ProductName", "Плеер");
    res.compile().expect("ресурсы");
}
