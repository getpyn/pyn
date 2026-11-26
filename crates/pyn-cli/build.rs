//! Windows only: embeds the PYN icon into pyn.exe. No manifest: the CLI runs with the caller's rights
//! (an elevated terminal), and the service runs as SYSTEM.

fn main() {
    println!("cargo:rerun-if-changed=../../assets/logo.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut resource = winresource::WindowsResource::new();
    resource
        .set_icon("../../assets/logo.ico")
        .set("ProductName", "PYN")
        .set("FileDescription", "PYN process manager");
    if let Err(e) = resource.compile_for("pyn") {
        panic!("failed to embed the Windows icon (is the Windows SDK installed?): {}", e);
    }
}
