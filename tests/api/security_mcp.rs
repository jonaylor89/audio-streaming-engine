//! End-to-end MCP security coverage using the actual Node stdio server and live engine.
//! Opt in with `cargo test --test api security_mcp -- --ignored` after installing MCP dependencies.

use std::{path::Path, process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout, Command},
    time::timeout,
};

use crate::{helpers::spawn_app_with_unsafe, security::SECRET};

async fn send(input: &mut ChildStdin, message: Value) {
    input
        .write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
    input.flush().await.unwrap();
}

async fn rpc(
    input: &mut ChildStdin,
    output: &mut Lines<BufReader<ChildStdout>>,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    send(
        input,
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .await;
    timeout(Duration::from_secs(30), async {
        loop {
            let line = output
                .next_line()
                .await
                .unwrap()
                .expect("MCP exited before replying");
            let response: Value =
                serde_json::from_str(&line).expect("MCP must emit JSON-RPC, not logs, on stdout");
            if response["id"] == id {
                return response;
            }
        }
    })
    .await
    .expect("MCP request must finish")
}

/// All audio tools must sign real engine requests, while traversal inputs remain refused.
#[tokio::test]
#[ignore = "requires Node.js and npm ci --prefix mcp-server"]
async fn signed_tools_work_without_unsafe_urls_and_refuse_traversal() {
    let app = spawn_app_with_unsafe(false).await;
    let mut child = Command::new("node")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("mcp-server/index.js"))
        .env("STREAMING_ENGINE_SERVER_URL", &app.address)
        .env("STREAMING_ENGINE_HMAC_SECRET", SECRET)
        .env("NO_PROXY", "localhost,127.0.0.1")
        .env("no_proxy", "localhost,127.0.0.1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("Node.js must be installed for MCP integration tests");
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let response = rpc(
        &mut input,
        &mut output,
        1,
        "initialize",
        json!({
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "security-integration-tests", "version": "1"},
        }),
    )
    .await;
    assert!(
        response.get("result").is_some(),
        "MCP initialization failed"
    );
    send(
        &mut input,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
    )
    .await;
    let response = rpc(&mut input, &mut output, 2, "tools/list", json!({})).await;
    let tools = response["result"]["tools"]
        .as_array()
        .expect("MCP must advertise tools");
    for (index, name) in [
        "process_audio",
        "preview_audio_params",
        "get_audio_metadata",
    ]
    .iter()
    .enumerate()
    {
        assert!(
            tools.iter().any(|tool| tool["name"] == *name),
            "missing tool: {name}"
        );
        let response = rpc(
            &mut input,
            &mut output,
            index as u64 + 3,
            "tools/call",
            json!({
                "name": name, "arguments": {"audio_name": "sample1.mp3"},
            }),
        )
        .await;
        assert!(response.get("error").is_none(), "tool failed: {name}");
        assert!(
            response.get("result").is_some(),
            "tool returned no result: {name}"
        );
        assert_ne!(
            response["result"]["isError"], true,
            "tool could not access the strict engine: {name}"
        );
    }
    let response = rpc(
        &mut input,
        &mut output,
        20,
        "tools/call",
        json!({
            "name": "process_audio", "arguments": {"audio_name": "../Cargo.toml"},
        }),
    )
    .await;
    assert!(
        response.get("error").is_some() || response["result"]["isError"] == true,
        "MCP must reject traversal before forwarding the source"
    );
    child.kill().await.unwrap();
    child.wait().await.unwrap();
}
