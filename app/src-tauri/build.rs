fn main() {
    // Without these, a new logo keeps the old icon inside the exe until a clean build.
    println!("cargo:rerun-if-changed=icons/icon.ico");
    println!("cargo:rerun-if-changed=icons/icon.png");
    tauri_build::build();
}
