// The window icon is set at runtime on every platform. Windows Explorer uses the icon
// compiled into the .exe, which only the Windows resource compiler can do.
fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon/nvrlink.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").ok().as_deref() == Some("windows") {
        let mut res = winres::WindowsResource::new();
        res.set_icon("../../assets/icon/nvrlink.ico");
        res.compile().expect("embedding nvrlink.ico");
    }
}
