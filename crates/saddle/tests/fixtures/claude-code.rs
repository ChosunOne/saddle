use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process;

fn rpc(sock: &mut BufReader<UnixStream>, message: &str) -> String {
    writeln!(sock.get_mut(), "{message}").unwrap();
    let mut reply = String::new();
    sock.read_line(&mut reply).unwrap();
    reply
}

fn main() {
    let args: Vec<_> = env::args().collect();
    assert!(env::var_os("ANTHROPIC_API_KEY").is_none());
    if args.ends_with(&["auth".to_owned(), "status".to_owned()]) {
        if PathBuf::from(env::var_os("HOME").unwrap())
            .join("signed-in")
            .exists()
        {
            println!(r#"{{"loggedIn":true,"authMethod":"claude.ai"}}"#);
        } else {
            println!(r#"{{"loggedIn":false,"authMethod":"none"}}"#);
            process::exit(1);
        }
        return;
    }
    assert!(
        args.windows(2)
            .any(|a| a[0] == "--tools" && a[1].is_empty())
    );
    assert!(args.iter().any(|a| a == "--strict-mcp-config"));
    assert!(args.iter().any(|a| a == "--include-partial-messages"));
    assert!(
        args.windows(2)
            .any(|a| a[0] == "--effort" && a[1] == "high")
    );
    let mut prompt = String::new();
    io::stdin().read_to_string(&mut prompt).unwrap();
    assert!(prompt.contains("use the bridge"));
    let index = args.iter().position(|a| a == "--mcp-config").unwrap();
    let cfg = fs::read_to_string(&args[index + 1]).unwrap();
    if cfg == r#"{"mcpServers":{}}"# {
        println!(
            r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"streamed without tools"}}}}}}"#
        );
        println!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"streamed without tools"}}"#
        );
        return;
    }
    let socket = cfg
        .split('"')
        .find(|part| part.ends_with("/mcp.sock"))
        .unwrap();
    let mut conn = BufReader::new(UnixStream::connect(socket).unwrap());
    let reply = rpc(
        &mut conn,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
    );
    assert!(reply.contains("2025-06-18"));
    let reply = rpc(
        &mut conn,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    );
    assert!(reply.contains(r#""name":"read""#));
    assert!(!reply.contains(r#""name":"bash""#));
    let reply = rpc(
        &mut conn,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"bash","arguments":{"command":"false"}}}"#,
    );
    assert!(reply.contains("tool not exported"));
    let reply = rpc(
        &mut conn,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read","arguments":{"path":".env"}}}"#,
    );
    assert!(!reply.contains("TOKEN=1"));
    assert!(reply.contains(r#""isError":true"#));
    let reply = rpc(
        &mut conn,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"read","arguments":{"path":"README"}}}"#,
    );
    assert!(reply.contains("hello"));
    println!(
        r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"streamed after read"}}}}}}"#
    );
    println!(
        r#"{{"type":"result","subtype":"success","is_error":false,"result":"streamed after read"}}"#
    );
}
