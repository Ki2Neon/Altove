fn main() {
    println!("cargo:rerun-if-changed=assets/app-icon.rc");
    println!("cargo:rerun-if-changed=assets/altove.ico");
    embed_resource::compile("assets/app-icon.rc", embed_resource::NONE)
        .manifest_required()
        .expect("compile the Altove application icon");
}
