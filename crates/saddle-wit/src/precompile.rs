use saddle_limits::{Budgets, DEFAULTS};
use wasmtime::{Config, Engine};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("selecting target ISA: {0}")]
    Target(String),
    #[error("creating component engine: {0}")]
    Engine(String),
    #[error("compiling bundled component: {0}")]
    Compile(String),
}

pub fn compiler_config(budgets: &Budgets, target: &str) -> Result<Config, Error> {
    let mut config = Config::new();
    config
        .wasm_component_model(true)
        .consume_fuel(true)
        .epoch_interruption(true);
    config.max_wasm_stack(budgets.plugin_stack_bytes);
    config
        .target(target)
        .map_err(|error| Error::Target(format!("{error:#}")))?;
    Ok(config)
}

pub fn precompile_component(bytes: &[u8], target: &str) -> Result<Vec<u8>, Error> {
    let engine = Engine::new(&compiler_config(&DEFAULTS, target)?)
        .map_err(|error| Error::Engine(format!("{error:#}")))?;
    engine
        .precompile_component(bytes)
        .map_err(|error| Error::Compile(format!("{error:#}")))
}
