use std::error::Error;
use vergen_gitcl::{Emitter, Gitcl};

pub fn main() -> Result<(), Box<dyn Error>> {
    // Describe from release tags only; a non-version tag would otherwise
    // become the reported version.
    let git = Gitcl::builder()
        .describe(true, true, Some("v[0-9]*"))
        .build();
    Emitter::default().add_instructions(&git)?.emit()?;
    // SignPath Foundation signs only binaries whose version metadata names the
    // product and its version; SignPath checks both before signing. The
    // resource compiler is a dependency only on Windows hosts, and only
    // Windows targets take a resource.
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS")? == "windows" {
        winresource::WindowsResource::new()
            .set("ProductName", "Worktrunk")
            .compile()?;
    }
    Ok(())
}
