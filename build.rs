fn main() {
    println!("cargo:rerun-if-changed=assets/app-icon.rc");
    println!("cargo:rerun-if-changed=assets/altove.ico");
    let number = format!(
        "ALTOVE_VERSION_NUMBER={},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH"),
    );
    let text = format!("ALTOVE_VERSION_TEXT=\"{}\"", env!("CARGO_PKG_VERSION"));
    embed_resource::compile("assets/app-icon.rc", &[number.as_str(), text.as_str()])
        .manifest_required()
        .expect("compile the Altove application resources");
}
