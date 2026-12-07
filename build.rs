use std::{fs, path::PathBuf};

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let manifest = root.join("DuoLink.manifest");
    let rc = root.join("assets/duolink.rc");
    println!("cargo:rerun-if-changed=DuoLink.manifest");
    println!("cargo:rerun-if-changed=assets/duolink.rc");
    println!("cargo:rerun-if-changed=assets/duolink.ico");

    let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let manifest_text = fs::read_to_string(&manifest).expect("read DuoLink.manifest");
    let expected_manifest = format!("version=\"{pkg_version}.0\"");
    assert!(
        manifest_text.contains(&expected_manifest),
        "DuoLink.manifest version must match CARGO_PKG_VERSION ({expected_manifest})"
    );
    let rc_text = fs::read_to_string(&rc).expect("read assets/duolink.rc");
    let expected_rc = format!("VALUE \"FileVersion\", \"{pkg_version}\"");
    assert!(
        rc_text.contains(&expected_rc),
        "assets/duolink.rc FileVersion must match CARGO_PKG_VERSION ({expected_rc})"
    );

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" {
        if target_env == "msvc" {
            println!("cargo:rustc-link-arg-bin=duolink=/MANIFEST:EMBED");
            println!(
                "cargo:rustc-link-arg-bin=duolink=/MANIFESTINPUT:{}",
                manifest.display()
            );
        }
        embed_resource::compile("assets/duolink.rc", embed_resource::NONE)
            .manifest_required()
            .unwrap();
    }
}
