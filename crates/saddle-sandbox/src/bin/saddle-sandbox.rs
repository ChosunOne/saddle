use std::env;

use saddle_sandbox::{helper_main, host_listener_main};

fn main() {
    if env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "__sandbox_host_listener")
    {
        host_listener_main();
    }
    helper_main();
}
