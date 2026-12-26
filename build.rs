fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut r = winresource::WindowsResource::new();
        r.set_icon("assets/app.ico")
            .set("ProductName", "VSEM WinRAR")
            .set(
                "FileDescription",
                "VSEM WinRAR — Independent archive manager",
            )
            .set("OriginalFilename", "VSEM-WinRAR.exe")
            .set("CompanyName", "VSEM");
        r.compile().expect("Cannot embed application icon");
    }
}
