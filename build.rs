//! Packs the icons that may be missing from the system's icon theme.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=data/notebook.gresource.xml");
    println!("cargo::rerun-if-changed=data/icons");
    println!("cargo::rerun-if-changed=data/xyz.kyta.Notebook.svg");
    let target = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("notebook.gresource");
    let status = Command::new("glib-compile-resources")
        .args(["--sourcedir=data/icons", "--sourcedir=data", "data/notebook.gresource.xml", "--target"])
        .arg(target)
        .status()
        .expect("glib-compile-resources comes with the GLib development files");
    assert!(status.success(), "glib-compile-resources failed");
}
