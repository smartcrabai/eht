//! A local MCP server over stdio with one tool, `echo`.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

/// The argument with which the test binary serves as this MCP server.
pub const FLAG: &str = "--fake-mcp-server";

pub fn serve() {
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { return };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // Notifications have no id and get no answer.
        let Some(id) = message.get("id") else {
            continue;
        };
        let result = match message["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake-mcp", "version": "1.0"},
            }),
            Some("tools/list") => json!({"tools": [{
                "name": "echo",
                "description": "Say it back",
                "inputSchema": {"type": "object"},
            }]}),
            _ => json!({}),
        };
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
        if writeln!(out, "{reply}").and_then(|()| out.flush()).is_err() {
            return;
        }
    }
}
