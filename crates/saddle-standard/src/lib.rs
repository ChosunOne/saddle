pub struct Artifact {
    pub name: &'static str,
    pub id: &'static str,
    pub wasm: &'static [u8],
    pub native: &'static [u8],
    pub manifest: &'static str,
    pub sha256: &'static str,
}

include!(concat!(env!("OUT_DIR"), "/artifacts.rs"));

pub fn artifact(name: &str) -> Option<&'static Artifact> {
    ARTIFACTS.iter().find(|artifact| artifact.name == name)
}

pub const DEFAULT_PROFILES: &str = r#"
[standard-tools]
read = ["fs-read", "tool-read"]
ls = ["fs-read", "tool-read"]
find = ["fs-read", "tool-read"]
grep = ["fs-read", "tool-read"]
write = ["fs-read", "fs-write", "tool-read", "tool-write"]
edit = ["fs-read", "fs-write", "tool-read", "tool-write"]
patch = ["fs-read", "fs-write", "tool-read", "tool-write"]
bash = ["exec", "fs-read", "fs-write", "net"]
run_binary = ["run-binary", "net", "unix-sockets"]
tasks = ["exec"]
fetch = ["net"]
websearch = ["net"]
agent = ["transcript-read", "model-invoke", "fs-read", "fs-write"]
swarm = ["transcript-read", "model-invoke"]
session_query = ["transcript-read"]
config_help = []
plugin_help = []
ask = []
goal = []
saddle_check = []
turn_status = []
"#;
