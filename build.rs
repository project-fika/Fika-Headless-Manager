fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        if std::path::Path::new("FIKA_TOOLS_LOGO.ico").exists() {
            res.set_icon("FIKA_TOOLS_LOGO.ico");
        }
        res.set("ProductName", "Fika Headless Manager");
        res.set("FileDescription", "Fika Headless Manager");
        if let Err(e) = res.compile() {
            println!("cargo:warning=Failed to embed Windows icon resource: {e}");
        }
    }
}
