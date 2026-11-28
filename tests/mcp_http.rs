//! The MCP server over real HTTP: bearer auth, loopback bind and a real rmcp client.

use std::io::{Read, Write};
use std::net::TcpStream;

use orrery::mcp::McpServer;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ClientConfig};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

const INIT_BODY: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;

/// POSTs an initialize request by hand and returns the HTTP status code.
fn post_initialize(server: &McpServer, auth: Option<&str>) -> u16 {
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    let auth = auth
        .map(|a| format!("Authorization: {a}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\n{auth}Content-Length: {}\r\n\
         Connection: close\r\n\r\n{INIT_BODY}",
        server.port,
        INIT_BODY.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut head = [0u8; 12];
    stream.read_exact(&mut head).unwrap();
    std::str::from_utf8(&head[9..12]).unwrap().parse().unwrap()
}

fn server() -> (tempfile::TempDir, McpServer) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello.txt"), "hola orrery\n").unwrap();
    let server = McpServer::start(dir.path().to_path_buf()).unwrap();
    (dir, server)
}

#[test]
fn no_token_is_401() {
    let (_dir, server) = server();
    assert_eq!(post_initialize(&server, None), 401);
}

#[test]
fn wrong_token_is_401() {
    let (_dir, server) = server();
    let wrong = "0".repeat(64);
    assert_eq!(
        post_initialize(&server, Some(&format!("Bearer {wrong}"))),
        401
    );
    assert_eq!(post_initialize(&server, Some(&server.token.clone())), 401);
    // Sanity: the right token gets past the gate.
    assert_eq!(
        post_initialize(&server, Some(&format!("Bearer {}", server.token))),
        200
    );
}

#[test]
fn binds_loopback_only() {
    let (_dir, server) = server();
    let url = server.url();
    assert_eq!(url, format!("http://127.0.0.1:{}/mcp", server.port));
    assert!(server.port != 0);
    assert_eq!(server.token.len(), 64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_tools_and_calls_read_file() {
    let (_dir, server) = server();
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(server.url())
            .auth_header(server.token.clone()),
    );
    let client = ClientConfig::default().serve(transport).await.unwrap();

    let tools = client.list_all_tools().await.unwrap();
    let mut names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "edit_file",
            "grep",
            "list_files",
            "read_file",
            "run_command",
            "write_file"
        ]
    );

    let args = serde_json::json!({"path": "hello.txt"});
    let result = client
        .call_tool(
            CallToolRequestParams::new("read_file")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let text = serde_json::to_value(&result).unwrap();
    assert_ne!(text["isError"], true, "{text}");
    assert_eq!(text["content"][0]["text"], "hola orrery\n", "{text}");

    // Escapes come back as tool errors, not transport errors.
    let args = serde_json::json!({"path": "../outside.txt"});
    let result = client
        .call_tool(
            CallToolRequestParams::new("read_file")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["isError"], true, "{value}");
    assert!(
        value["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("escapes")
    );

    client.cancel().await.unwrap();
    // Drop the server off the async runtime: Drop joins its thread.
    tokio::task::spawn_blocking(move || drop(server))
        .await
        .unwrap();
}
