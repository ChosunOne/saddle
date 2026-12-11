use std::env;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use saddle_cap::manifest::Manifest;
use saddle_wit::precompile_component;
use sha2::{Digest, Sha256};
use wit_component::ComponentEncoder;

const GUEST_PROFILE: &str = "standard-guest";

const NAMES: &[&str] = &[
    "read",
    "write",
    "edit",
    "patch",
    "ls",
    "find",
    "grep",
    "bash",
    "run_binary",
    "tasks",
    "fetch",
    "websearch",
    "agent",
    "swarm",
    "session_query",
    "config_help",
    "plugin_help",
    "ask",
    "goal",
    "saddle_check",
    "turn_status",
    "decide",
];

const EXAMPLES: &[&str] = &["reader", "hooks", "event_listener", "features"];

struct Built {
    file: String,
    id: Option<String>,
    manifest: Option<String>,
    sha256: String,
    wasm: Vec<u8>,
    native: Vec<u8>,
}

fn main() -> Result<(), Box<dyn Error>> {
    let crate_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let artifacts = crate_dir.join("artifacts");
    let out = PathBuf::from(env::var("OUT_DIR")?);
    let workspace = crate_dir.join("../..").canonicalize().ok();
    let sources = workspace.filter(|dir| dir.join("crates/saddle-tools/Cargo.toml").is_file());
    match sources {
        Some(workspace) => from_source(&workspace, &artifacts, &out)?,
        None => {
            println!("cargo:rerun-if-changed=artifacts");
            fs::copy(artifacts.join("artifacts.rs"), out.join("artifacts.rs"))?;
        }
    }
    Ok(())
}

fn from_source(workspace: &Path, artifacts: &Path, out: &Path) -> Result<(), Box<dyn Error>> {
    for source in [
        "Cargo.toml",
        "Cargo.lock",
        "crates/saddle-sdk",
        "crates/saddle-wit",
        "crates/saddle-tools",
        "crates/saddle-limits",
        "crates/saddle-ignore",
    ] {
        println!(
            "cargo:rerun-if-changed={}",
            workspace.join(source).display()
        );
    }
    println!("cargo:rerun-if-env-changed=SADDLE_STANDARD_SNAPSHOT");
    let guests = workspace.join("target/standard-guests");
    let status = Command::new(env::var_os("CARGO").ok_or("CARGO is unavailable")?)
        .current_dir(workspace)
        .args([
            "build",
            "--locked",
            "-p",
            "saddle-tools",
            "-p",
            "saddle-sdk",
            "--examples",
            "--profile",
            GUEST_PROFILE,
            "--target",
            "wasm32-unknown-unknown",
        ])
        .env("CARGO_TARGET_DIR", &guests)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTFLAGS")
        .status()?;
    if !status.success() {
        return Err(
            "standard guest build failed; install the wasm32-unknown-unknown Rust target".into(),
        );
    }
    let built = guests.join(format!("wasm32-unknown-unknown/{GUEST_PROFILE}/examples"));
    let target = env::var("TARGET")?;
    let mut tools = Vec::with_capacity(NAMES.len());
    for name in NAMES {
        let wasm = componentize(&built.join(format!("{name}.wasm")))?;
        let manifest = Manifest::parse(&fs::read_to_string(
            workspace.join(format!("crates/saddle-tools/plugins/{name}/plugin.toml")),
        )?)?;
        let id = format!("standard-{}", name.replace('_', "-"));
        let mut scopes = String::new();
        for (index, scope) in manifest.scopes.iter().enumerate() {
            if index != 0 {
                scopes.push(',');
            }
            let _ = write!(scopes, "\"{scope}\"");
        }
        tools.push(Built {
            file: (*name).to_string(),
            id: Some(id.clone()),
            manifest: Some(format!(
                "id='{id}'\nversion='{}'\ncomponent='{name}.component.wasm'\nscopes=[{scopes}]\n",
                manifest.version
            )),
            sha256: digest(&wasm),
            native: precompile_component(&wasm, &target)
                .map_err(|error| format!("precompiling {name}: {error}"))?,
            wasm,
        });
    }
    let mut examples = Vec::with_capacity(EXAMPLES.len());
    for example in EXAMPLES {
        let wasm = componentize(&built.join(format!("{example}.wasm")))?;
        examples.push(Built {
            file: format!("sdk-{}", example.replace('_', "-")),
            id: None,
            manifest: None,
            sha256: digest(&wasm),
            native: Vec::new(),
            wasm,
        });
    }
    publish(&tools, &examples, out)?;
    match env::var_os("SADDLE_STANDARD_SNAPSHOT").as_deref() {
        Some(value) if value == "write" => snapshot(&tools, &examples, artifacts)?,
        _ => stale(&tools, &examples, artifacts),
    }
    Ok(())
}

fn componentize(module: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    Ok(ComponentEncoder::default()
        .module(&fs::read(module)?)?
        .validate(true)
        .encode()?)
}

fn publish(tools: &[Built], examples: &[Built], out: &Path) -> Result<(), Box<dyn Error>> {
    for built in tools.iter().chain(examples) {
        fs::write(out.join(format!("{}.wasm", built.file)), &built.wasm)?;
        if !built.native.is_empty() {
            fs::write(out.join(format!("{}.native", built.file)), &built.native)?;
        }
    }
    let rendered = render(tools, examples, "", true);
    fs::write(out.join("artifacts.rs"), rendered)?;
    Ok(())
}

fn snapshot(tools: &[Built], examples: &[Built], artifacts: &Path) -> Result<(), Box<dyn Error>> {
    if fs::create_dir_all(artifacts).is_err() {
        println!(
            "cargo:warning={} is not writable, so the committed standard artifacts were not refreshed",
            artifacts.display()
        );
        return Ok(());
    }
    for built in tools.iter().chain(examples) {
        fs::write(artifacts.join(format!("{}.wasm", built.file)), &built.wasm)?;
    }
    fs::write(
        artifacts.join("artifacts.rs"),
        render(tools, examples, "artifacts", false),
    )?;
    Ok(())
}

fn stale(tools: &[Built], examples: &[Built], artifacts: &Path) {
    let mut changed = Vec::new();
    for built in tools.iter().chain(examples) {
        let matched = match fs::read(artifacts.join(format!("{}.wasm", built.file))) {
            Ok(committed) => committed == built.wasm,
            Err(_) => false,
        };
        if !matched {
            changed.push(built.file.as_str());
        }
    }
    let rendered = render(tools, examples, "artifacts", false);
    let recorded = fs::read_to_string(artifacts.join("artifacts.rs")).unwrap_or_default();
    if recorded != rendered {
        changed.push("artifacts.rs");
    }
    if changed.is_empty() {
        return;
    }
    let shown = changed
        .iter()
        .take(6)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    let more = changed.len().saturating_sub(6);
    let note = match more {
        0 => shown,
        _ => format!("{shown} and {more} more"),
    };
    println!(
        "cargo:warning=the committed standard artifacts do not match this build ({note}); run `SADDLE_STANDARD_SNAPSHOT=write cargo build -p saddle-standard` and commit crates/saddle-standard/artifacts/"
    );
}

fn render(tools: &[Built], examples: &[Built], dir: &str, natives: bool) -> String {
    let mut rendered = String::from("pub static ARTIFACTS: &[Artifact] = &[\n");
    for built in tools {
        let native = if !natives || built.native.is_empty() {
            "&[]".to_string()
        } else {
            include(dir, &format!("{}.native", built.file))
        };
        let _ = writeln!(
            rendered,
            "Artifact {{ name: {:?}, id: {:?}, wasm: {}, native: {native}, manifest: {:?}, sha256: {:?} }},",
            built.file,
            built.id.as_deref().unwrap_or_default(),
            include(dir, &format!("{}.wasm", built.file)),
            built.manifest.as_deref().unwrap_or_default(),
            built.sha256,
        );
    }
    rendered.push_str("];\n");
    for built in examples {
        let constant = format!(
            "SDK_{}",
            built
                .file
                .trim_start_matches("sdk-")
                .replace('-', "_")
                .to_uppercase()
        );
        let _ = writeln!(
            rendered,
            "#[doc(hidden)]\npub const {constant}: &[u8] = {};",
            include(dir, &format!("{}.wasm", built.file))
        );
    }
    rendered
}

fn include(dir: &str, file: &str) -> String {
    if dir.is_empty() {
        format!("include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{file}\"))")
    } else {
        format!("include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/{dir}/{file}\"))")
    }
}

fn digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}
