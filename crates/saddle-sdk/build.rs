use std::env;

fn main() {
    match env::var("DEP_SADDLE_WIT_WIT") {
        Ok(dir) => println!("cargo:rustc-env=SADDLE_WIT_DIR={dir}"),
        Err(_) => println!("cargo:warning=saddle-wit did not report its WIT directory"),
    }
}
