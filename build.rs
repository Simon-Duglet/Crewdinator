//! Embeds the Crewdinator icon and version info in the Windows executable, for Explorer, pinned taskbar items and
//! shortcuts. Only a Windows host building for Windows does it (winresource runs the Windows SDK's rc.exe), so Linux
//! builds need nothing new; the window icon itself is set at runtime on every platform.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=res/logo.ico");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("res/logo.ico").set("ProductName", "Crewdinator").set("FileDescription", "Crewdinator");
        res.compile().expect("embedding the icon in the Windows executable");
    }
}
