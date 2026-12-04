use std::env;

fn main() -> std::io::Result<()> {
    let schema = "proto/term41.proto";
    println!("cargo:rerun-if-changed={schema}");
    println!("cargo:rerun-if-env-changed=PROTOC");
    let mut config = prost_build::Config::new();
    // Honor an explicit compiler, and use the system compiler on hosts without
    // a bundled binary.
    if env::var_os("PROTOC").is_none()
        && let Ok(protoc) = protoc_bin_vendored::protoc_bin_path()
    {
        config.protoc_executable(protoc);
    }
    config.compile_protos(&[schema], &["proto"])
}
