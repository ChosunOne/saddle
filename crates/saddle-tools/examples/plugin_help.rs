#![cfg(target_arch = "wasm32")]

use saddle_sdk::{self as bindings, export};
use saddle_tools::plugin_help::PluginHelp;

export!(PluginHelp with_types_in bindings);
