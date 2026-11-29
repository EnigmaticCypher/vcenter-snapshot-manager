use std::path::Path;
use std::process::Command;

fn main() {
    // Fluent is the native-looking style on Windows and renders fine with the software renderer.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint UI compilation failed");

    // Commit the build comes from, e.g. `8c3564f`, or `8c3564f-dirty` when there are uncommitted
    // changes (the hash alone would then claim code that isn't in that commit).
    let hash = git(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_else(|| "nogit".into());
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    let hash = if dirty { format!("{hash}-dirty") } else { hash };
    println!("cargo:rustc-env=GIT_HASH={hash}");

    // Re-run when the commit or the working tree changes, so the hash/dirty flag stay accurate.
    for p in ["src", "Cargo.toml", "build.rs", ".git/HEAD", ".git/index"] {
        println!("cargo:rerun-if-changed={p}");
    }
    if let Some(r) = std::fs::read_to_string(".git/HEAD").ok().and_then(|h| h.strip_prefix("ref: ").map(|r| r.trim().to_string())) {
        let path = format!(".git/{r}");
        if Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}
