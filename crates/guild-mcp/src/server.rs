use std::path::PathBuf;

use guild_hands::BoxFuture;
use guild_hands::WaylandPortalBackend;
use guild_hands::a11y::{A11yBackend, A11ySession, UiSnapshotOptions, default_a11y_backend};
use guild_hands::hands::{GuiActionOutcome, GuiBackend, HandsConfig, HandsSessionState};
use guild_hands::{
    call_tool, is_a11y_tool, parse_ui_act_args, parse_ui_snapshot_args, tool_definitions,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

pub trait BackendProvider: Send {
    type Backend: GuiBackend;

    fn ensure_connected(&mut self) -> BoxFuture<'_, Result<&Self::Backend, String>>;
    fn is_healthy(&self) -> bool {
        true
    }
    fn reset(&mut self) {}
    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

pub struct WaylandPortalProvider {
    app_id: String,
    token_path: PathBuf,
    backend: Option<WaylandPortalBackend>,
}

impl WaylandPortalProvider {
    pub fn new(app_id: String, token_path: PathBuf) -> Self {
        Self {
            app_id,
            token_path,
            backend: None,
        }
    }
}

impl BackendProvider for WaylandPortalProvider {
    type Backend = WaylandPortalBackend;

    fn ensure_connected(&mut self) -> BoxFuture<'_, Result<&Self::Backend, String>> {
        Box::pin(async move {
            let needs_connect = match self.backend.as_ref() {
                None => true,
                Some(b) => !b.is_healthy(),
            };
            if needs_connect {
                if let Some(old) = self.backend.take() {
                    old.close().await;
                }
                let connected = WaylandPortalBackend::connect(&self.app_id, &self.token_path)
                    .await
                    .map_err(|err| err.to_string())?;
                self.backend = Some(connected);
            }
            Ok(self.backend.as_ref().expect("connected just above"))
        })
    }

    fn is_healthy(&self) -> bool {
        self.backend
            .as_ref()
            .is_some_and(WaylandPortalBackend::is_healthy)
    }

    fn reset(&mut self) {
        self.backend = None;
    }

    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(backend) = self.backend.take() {
                backend.close().await;
            }
        })
    }
}

pub struct McpServer<P: BackendProvider> {
    provider: P,
    a11y: Box<dyn A11yBackend>,
    a11y_session: A11ySession,
    state: HandsSessionState,
    config: HandsConfig,
    cancel: CancellationToken,
}

impl<P: BackendProvider> McpServer<P> {
    pub fn new(provider: P, config: HandsConfig, cancel: CancellationToken) -> Self {
        Self {
            provider,
            a11y: default_a11y_backend(),
            a11y_session: A11ySession::new(),
            state: HandsSessionState::default(),
            config,
            cancel,
        }
    }

    #[cfg(test)]
    pub fn with_a11y(mut self, a11y: Box<dyn A11yBackend>) -> Self {
        self.a11y = a11y;
        self
    }

    pub async fn run_stdio<R, W>(&mut self, mut reader: R, mut writer: W) -> std::io::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut line = String::new();
        loop {
            line.clear();
            let n = tokio::select! {
                _ = self.cancel.cancelled() => break,
                res = reader.read_line(&mut line) => res?,
            };
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(resp) = self.handle_raw_line(trimmed).await {
                let mut out = serde_json::to_string(&resp).unwrap_or_else(|_| {
                    r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"serialization error"}}"#
                        .to_owned()
                });
                out.push('\n');
                writer.write_all(out.as_bytes()).await?;
                writer.flush().await?;
            }
        }
        self.provider.close().await;
        Ok(())
    }

    pub async fn handle_raw_line(&mut self, line: &str) -> Option<Value> {
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(err) => {
                return Some(jsonrpc_error(
                    Value::Null,
                    -32700,
                    format!("parse error: {err}"),
                ));
            }
        };
        let id = req.get("id").cloned();
        let method = match req.get("method").and_then(Value::as_str) {
            Some(m) => m,
            None => {
                return id.map(|id| jsonrpc_error(id, -32600, "invalid request: missing method"));
            }
        };
        let params = req.get("params").cloned().unwrap_or(Value::Null);

        let is_notification = id.is_none();
        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "guild-mcp",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            })),
            "notifications/initialized" | "notifications/cancelled" => return None,
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => self.handle_tool_call(&params).await,
            other => Err((-32601, format!("method not found: {other}"))),
        };

        if is_notification {
            return None;
        }
        let id = id.unwrap_or(Value::Null);
        Some(match result {
            Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
            Err((code, message)) => jsonrpc_error(id, code, message),
        })
    }

    async fn handle_tool_call(&mut self, params: &Value) -> Result<Value, (i32, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "tools/call requires string 'name'".to_owned()))?;
        let args = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(v) => v.clone(),
        };

        if is_a11y_tool(name) {
            if name == "ui_snapshot" {
                let (app, query, max_elements) = match parse_ui_snapshot_args(&args) {
                    Ok(parsed) => parsed,
                    Err(msg) => {
                        return Ok(json!({
                            "isError": true,
                            "content": [{ "type": "text", "text": serde_json::to_string(&json!({ "status": "invalid_argument", "message": msg })).unwrap_or_default() }]
                        }));
                    }
                };
                let screen_size = self.state.last_frame.as_ref().map(|f| (f.width, f.height));
                let encoded_size = screen_size
                    .map(|s| guild_hands::encoded_size_for_screen(s, self.config.max_width_px));
                let opts = UiSnapshotOptions {
                    app,
                    query,
                    max_elements,
                    screen_size,
                    encoded_size,
                    max_width_px: self.config.max_width_px,
                };
                let res = self
                    .a11y
                    .snapshot(&opts, &mut self.a11y_session, &self.cancel)
                    .await;
                return Ok(json!({
                    "isError": false,
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string(&res).unwrap_or_default(),
                    }],
                }));
            }
            if name == "ui_act" {
                let req = match parse_ui_act_args(&args) {
                    Ok(parsed) => parsed,
                    Err(msg) => {
                        return Ok(json!({
                            "isError": true,
                            "content": [{ "type": "text", "text": serde_json::to_string(&json!({ "status": "invalid_argument", "message": msg })).unwrap_or_default() }]
                        }));
                    }
                };
                let res = self.a11y.act(&req, &self.a11y_session, &self.cancel).await;
                return Ok(json!({
                    "isError": false,
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string(&res).unwrap_or_default(),
                    }],
                }));
            }
        }

        let outcome = match self.provider.ensure_connected().await {
            Ok(backend) => {
                call_tool(&self.cancel, backend, &mut self.state, name, &args, &self.config).await
            }
            Err(err) => GuiActionOutcome::failed(err, true),
        };

        if !self.provider.is_healthy() {
            self.provider.reset();
        }

        Ok(format_outcome(outcome))
    }
}

fn jsonrpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

fn format_outcome(outcome: GuiActionOutcome) -> Value {
    match outcome {
        GuiActionOutcome::Ok(res) => {
            let mut meta = json!({
                "status": "ok",
                "frame_id": res.frame_id,
                "width": res.width,
                "height": res.height,
                "screen_width": res.screen_width,
                "screen_height": res.screen_height,
                "changed": res.changed,
                "changed_pct": res.changed_pct,
                "elapsed_ms": res.elapsed_ms,
            });
            if let Some(crop) = res.crop_region {
                meta["crop_region"] = serde_json::to_value(crop).unwrap_or(Value::Null);
            }
            let mut content = vec![json!({
                "type": "text",
                "text": serde_json::to_string(&meta).unwrap_or_default(),
            })];
            if !res.image_base64.is_empty() {
                content.push(json!({
                    "type": "image",
                    "data": res.image_base64,
                    "mimeType": res.mime_type,
                }));
            }
            json!({
                "isError": false,
                "content": content,
            })
        }
        other => {
            let text = serde_json::to_string(&other).unwrap_or_else(|_| format!("{other:?}"));
            json!({
                "isError": true,
                "content": [{ "type": "text", "text": text }]
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guild_hands::diff::RawFrame;
    use guild_hands::hands::MockGuiHandsBackend;

    struct MockProvider {
        backend: MockGuiHandsBackend,
    }

    impl BackendProvider for MockProvider {
        type Backend = MockGuiHandsBackend;

        fn ensure_connected(&mut self) -> BoxFuture<'_, Result<&Self::Backend, String>> {
            Box::pin(async { Ok(&self.backend) })
        }
    }

    fn fast_cfg() -> HandsConfig {
        HandsConfig {
            click_settle_ms: 0,
            type_settle_ms: 0,
            settle_poll_ms: 10,
            ..HandsConfig::default()
        }
    }

    #[tokio::test]
    async fn stdio_initialize_list_matches_guild_hands_tool_definitions() {
        let f1 = RawFrame::solid_rgba(64, 36, [20, 40, 60, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1]);
        let mut server = McpServer::new(MockProvider { backend }, fast_cfg(), CancellationToken::new());

        let input = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string(),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string(),
        ]
        .join("\n")
            + "\n";
        let mut output = Vec::new();
        server.run_stdio(input.as_bytes(), &mut output).await.unwrap();

        let lines: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "guild-mcp");
        assert_eq!(lines[1]["result"]["tools"], tool_definitions());
    }

    #[tokio::test]
    async fn stdio_calls_screenshot_and_click() {
        let f1 = RawFrame::solid_rgba(64, 36, [20, 40, 60, 255]);
        let f2 = RawFrame::solid_rgba(64, 36, [200, 100, 50, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1, f2]);
        let mut server = McpServer::new(MockProvider { backend }, fast_cfg(), CancellationToken::new());

        let shot = server
            .handle_raw_line(
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"screenshot","arguments":{}}})
                    .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(shot["result"]["isError"], false);
        assert_eq!(shot["result"]["content"][1]["type"], "image");

        let click = server
            .handle_raw_line(
                &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"click","arguments":{"x":10,"y":20}}})
                    .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(click["result"]["isError"], false);
        let meta: Value =
            serde_json::from_str(click["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(meta["changed"], true);
    }

    #[tokio::test]
    async fn stdio_ui_snapshot_and_ui_act_skip_portal_connection() {
        struct PanicProvider;
        impl BackendProvider for PanicProvider {
            type Backend = MockGuiHandsBackend;
            fn ensure_connected(&mut self) -> BoxFuture<'_, Result<&Self::Backend, String>> {
                panic!("a11y tools must never connect the portal backend");
            }
        }

        let mock_a11y = guild_hands::MockA11yBackend::new(
            Some(guild_hands::RawWindowCandidate {
                app: "krunner".into(),
                title: "KRunner".into(),
                role: "frame".into(),
                screen_bounds: guild_hands::RectPx {
                    x: 0,
                    y: 0,
                    width: 563,
                    height: 144,
                },
                window_bounds: guild_hands::RectPx {
                    x: 0,
                    y: 0,
                    width: 563,
                    height: 144,
                },
                active: true,
                showing: true,
                visible: true,
            }),
            vec![guild_hands::RawUiElement {
                role: guild_hands::UiRole::Input,
                name: "Search".into(),
                screen_bounds: guild_hands::RectPx {
                    x: 39,
                    y: 4,
                    width: 450,
                    height: 30,
                },
                actions: vec![
                    guild_hands::UiActionKind::SetText,
                    guild_hands::UiActionKind::Focus,
                ],
                focused: true,
                handle: guild_hands::A11yTargetHandle::Mock("krunner-search".into()),
            }],
            Some((1920, 1080)),
        );
        let mut server = McpServer::new(PanicProvider, fast_cfg(), CancellationToken::new())
            .with_a11y(Box::new(mock_a11y));

        let resp = server
            .handle_raw_line(
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ui_snapshot","arguments":{}}})
                    .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(resp["result"]["content"].as_array().unwrap().len(), 1);
        let parsed: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["status"], "ok");
        assert_eq!(parsed["snapshot_id"], 1);
        assert_eq!(parsed["elements"][0]["ref"], "e1");
        assert_eq!(parsed["elements"][0]["name"], "Search");

        let act = server
            .handle_raw_line(
                &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ui_act","arguments":{"ref":"e1","action":"set_text","text":"firefox"}}})
                    .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(act["result"]["isError"], false);
        let act_json: Value =
            serde_json::from_str(act["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(act_json["status"], "ok");

        let stale = server
            .handle_raw_line(
                &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ui_act","arguments":{"ref":"e999","action":"press"}}})
                    .to_string(),
            )
            .await
            .unwrap();
        let stale_json: Value =
            serde_json::from_str(stale["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(stale_json["status"], "stale_ref");
    }
}
