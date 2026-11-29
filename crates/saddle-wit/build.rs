use std::env;

fn main() {
    if let Ok(dir) = env::var("CARGO_MANIFEST_DIR") {
        println!("cargo:wit={dir}/wit");
    }
    println!("cargo:rerun-if-changed=wit");
}
