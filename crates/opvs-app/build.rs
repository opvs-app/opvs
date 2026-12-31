fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(windows)]
    embed_windows_resources();
}

#[cfg(windows)]
fn embed_windows_resources() {
    use std::path::PathBuf;

    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is not set"));
    let ico_path = manifest_dir
        .join("..")
        .join("..")
        .join("assets")
        .join("opvs.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    let mut res = winresource::WindowsResource::new();
    res.set("ProductName", "OPVS");
    res.set(
        "FileDescription",
        "OPVS — Studio Media Player & Watch Party",
    );
    res.set("CompanyName", "OPVS");
    res.set("InternalName", "opvs");
    res.set("OriginalFilename", "opvs.exe");

    if ico_path.is_file() {
        let ico_str = ico_path.to_string_lossy().into_owned();
        res.set_icon_with_id(&ico_str, "1");
    }

    res.set_manifest(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="1.0.0.0" processorArchitecture="*" name="OPVS.Player" type="win32"/>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>"#,
    );

    res.compile().expect("Failed to compile Windows resources");
}
