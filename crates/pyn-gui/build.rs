//! Windows only: embeds the PYN icon (taskbar, Start menu, search, Explorer) and the manifest that asks for
//! Administrator rights. The build script runs on the host, so the target is checked via Cargo's env vars.

fn main() {
    println!("cargo:rerun-if-changed=../../assets/logo.ico");
    println!("cargo:rerun-if-changed=pyn-gui.exe.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut resource = winresource::WindowsResource::new();
    resource
        .set_icon("../../assets/logo.ico")
        .set_manifest_file("pyn-gui.exe.manifest")
        .set("ProductName", "PYN")
        .set("FileDescription", "PYN Manager");
    // Only the pyn-gui binary: the test harness must stay runnable without elevation.
    if let Err(e) = resource.compile_for("pyn-gui") {
        // A missing resource compiler must fail the build: a GUI without its manifest cannot reach the daemon.
        panic!("failed to embed the Windows icon/manifest (is the Windows SDK installed?): {}", e);
    }
}
