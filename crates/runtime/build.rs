use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

fn main() -> io::Result<()> {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let source = manifest_dir.join("../../web/dist");
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("web_assets");
    println!("cargo:rerun-if-changed={}", source.display());

    if output.is_dir() {
        fs::remove_dir_all(&output)?;
    }
    if source.is_dir() {
        copy_directory(&source, &output)?;
    } else if env::var("PROFILE").as_deref() == Ok("release") {
        panic!("build the web frontend before a release build with `pnpm build:web`");
    } else {
        fs::create_dir_all(&output)?;
        fs::write(
            output.join("index.html"),
            "<!doctype html><html><body>Build the web frontend with pnpm build:web.</body></html>",
        )?;
    }
    Ok(())
}

fn copy_directory(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_directory(&source_path, &destination_path)?;
        } else {
            fs::copy(source_path, destination_path)?;
        }
    }
    Ok(())
}
