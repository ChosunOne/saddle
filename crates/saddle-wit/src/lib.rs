#[cfg(feature = "precompile")]
mod precompile;
#[cfg(feature = "precompile")]
pub use precompile::{Error, compiler_config, precompile_component};

#[cfg(feature = "host")]
wasmtime::component::bindgen!({
    path: "wit",
    world: "read-tool",
    imports: { default: trappable },
});

#[cfg(feature = "host")]
pub mod harness {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "harness-hook",
    });
}

#[cfg(feature = "host")]
pub mod events {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "plugin-event-handler",
    });
}

#[cfg(feature = "host")]
pub mod veto {
    wasmtime::component::bindgen!({ path: "wit", world: "veto-hook" });
}

#[cfg(feature = "host")]
pub mod ui {
    wasmtime::component::bindgen!({ path: "wit", world: "ui-hook", with: { "saddle:widgets/types@0.1.0": crate::saddle::widgets::types } });
}
