//! Gives the programs their icon and the details that Windows shows in Properties.

fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=assets/pcsend.ico");
    // The name that the taskbar and Task Manager show.
    winresource::WindowsResource::new()
        .set_icon("assets/pcsend.ico")
        .set("ProductName", "pcsend")
        .set("FileDescription", "pcsend")
        .compile()
}
