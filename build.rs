// Embeds the LAVENDEL icon, version info and the app manifest into LAVENDEL.exe.
fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut r = winresource::WindowsResource::new();
        r.set_icon("assets/app.ico")
            .set_manifest_file("assets/app.manifest")
            .set("ProductName", "LAVENDEL")
            .set("FileDescription", "LAVENDEL Live Wallpaper")
            .set("CompanyName", "LAVENDEL")
            .set("LegalCopyright", "© 2026 Nader Alzghoul (NJ-Wallpaper, original). LAVENDEL is an independent derivative.")
            .set("OriginalFilename", "LAVENDEL.exe");
        r.compile().expect("embed resources");
    }
}
