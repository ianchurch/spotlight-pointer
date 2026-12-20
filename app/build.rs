fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/icon.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "Spotlight Pointer");
        res.set(
            "FileDescription",
            "Red Laser Pointer, Magnifier & Clock for Logitech Spotlight",
        );
        if let Err(err) = res.compile() {
            println!("cargo:warning=Failed to embed Windows icon resource: {}", err);
        }
    }
}
