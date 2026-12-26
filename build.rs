//! Puts the icon into the Windows executable. The window uses it as well: GPUI
//! looks for the resource with number 1.

fn main() {
    println!("cargo:rerun-if-changed=assets/adiff.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    embed_resource::compile("assets/adiff.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
