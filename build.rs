//! Embed the app logo and version info into the Windows executable so the
//! taskbar button, Alt+Tab switcher and Explorer show the 投屏 MirrorDesk
//! logo instead of the default Rust icon.

fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/mirrordesk-v4.ico");
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/mirrordesk-v4.ico");
        res.set("ProductName", "投屏 MirrorDesk");
        res.set("FileDescription", "投屏 MirrorDesk - iPhone screen mirroring and control");
        if let Err(error) = res.compile() {
            // A missing resource compiler should not block development builds;
            // the app still runs, just with the default executable icon.
            println!("cargo:warning=failed to embed Windows icon: {error}");
        }
    }
}
