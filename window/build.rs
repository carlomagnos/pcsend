//! Gives the window its icon and details, and tells Windows that it draws sharply on every screen.

const MANIFEST: &str = r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency><dependentAssembly><assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/></dependentAssembly></dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings>
    <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
  </windowsSettings></application>
</assembly>"#;

fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=../assets/pcsend.ico");
    winresource::WindowsResource::new()
        .set_icon("../assets/pcsend.ico")
        .set("ProductName", "pcsend")
        .set("FileDescription", "pcsend")
        .set_manifest(MANIFEST)
        .compile()
}
