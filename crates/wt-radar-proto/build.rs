use std::path::Path;
use std::process::Command;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto/wt_radar.proto");
    println!("cargo:rerun-if-env-changed=PROTOC");

    ensure_protoc();

    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&["proto/wt_radar.proto"], &["proto"])?;

    Ok(())
}

fn ensure_protoc() {
    if std::env::var_os("PROTOC").is_some() {
        return;
    }

    // Prefer system `protoc` when available on PATH or standard Homebrew prefix.
    if Command::new("protoc")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        return;
    }

    let homebrew_protoc = Path::new("/opt/homebrew/bin/protoc");
    if homebrew_protoc.is_file() {
        std::env::set_var("PROTOC", homebrew_protoc);
        return;
    }

    // Hermetic fallback using the vendored protoc binary.
    if let Ok(vendored) = protoc_bin_vendored::protoc_bin_path() {
        std::env::set_var("PROTOC", vendored);
    }
}
