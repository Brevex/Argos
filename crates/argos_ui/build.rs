//! Build script of the window.
//!
//! Besides what Tauri generates, it has the Windows program ask to run as
//! Administrator, which reading `\\.\PhysicalDrive0` takes. Windows grants that
//! only to a program whose manifest asks for it before it starts.

/// The application manifest inside the Windows program.
///
/// `requireAdministrator` makes Windows ask before there is a window, and the
/// engine inherits the answer. The Common Controls are what Tauri's own
/// manifest asks for, which this one replaces: without them the folder picker
/// looks like Windows 95.
const WINDOWS_MANIFEST: &str = r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="requireAdministrator" uiAccess="false" />
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#;

fn main() {
    let windows = tauri_build::WindowsAttributes::new().app_manifest(WINDOWS_MANIFEST);
    tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows))
        .unwrap_or_else(|err| panic!("the shell could not be built: {err}"));
}
