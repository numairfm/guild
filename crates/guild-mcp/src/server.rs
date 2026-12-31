use std::path::PathBuf;

use guild_hands::BoxFuture;
use guild_hands::a11y::{A11yBackend, A11ySession, UiSnapshotOptions, default_a11y_backend};
use guild_hands::hands::{GuiActionOutcome, GuiBackend, HandsConfig, HandsSessionState};
use guild_hands::{
    execute_parsed_act_json, execute_parsed_plan_json, execute_see, execute_timeline_json,
    is_a11y_tool, parse_act_args, parse_observe_args, parse_plan_args, tool_definitions,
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

#[cfg(target_os = "linux")]
pub struct DefaultPlatformProvider {
    app_id: String,
    token_path: PathBuf,
    backend: Option<guild_hands::WaylandPortalBackend>,
}

#[cfg(target_os = "linux")]
impl DefaultPlatformProvider {
    pub fn new(app_id: String, token_path: PathBuf) -> Self {
        Self {
            app_id,
            token_path,
            backend: None,
        }
    }
}

#[cfg(target_os = "linux")]
impl BackendProvider for DefaultPlatformProvider {
    type Backend = guild_hands::WaylandPortalBackend;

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
                let connected = guild_hands::WaylandPortalBackend::connect(
                    &self.app_id,
                    &self.token_path,
                )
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
            .is_some_and(guild_hands::WaylandPortalBackend::is_healthy)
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

#[cfg(not(target_os = "linux"))]
pub struct UnsupportedGuiBackend;

#[cfg(not(target_os = "linux"))]
impl GuiBackend for UnsupportedGuiBackend {
    fn screen_size(&self) -> (u32, u32) {
        (0, 0)
    }
    fn capture_frame<'a>(
        &'a self,
    ) -> BoxFuture<'a, Result<guild_hands::RawFrame, guild_hands::GuiBackendError>> {
        Box::pin(async {
            Err(guild_hands::GuiBackendError::Capture(
                "platform backend unsupported".into(),
            ))
        })
    }
    fn execute<'a>(
        &'a self,
        _op: guild_hands::BackendOp<'a>,
    ) -> BoxFuture<'a, Result<(), guild_hands::GuiBackendError>> {
        Box::pin(async {
            Err(guild_hands::GuiBackendError::Input(
                "platform backend unsupported".into(),
            ))
        })
    }
}

#[cfg(not(target_os = "linux"))]
pub struct DefaultPlatformProvider;

#[cfg(not(target_os = "linux"))]
impl DefaultPlatformProvider {
    pub fn new(_app_id: String, _token_path: PathBuf) -> Self {
        Self
    }
}

#[cfg(not(target_os = "linux"))]
impl BackendProvider for DefaultPlatformProvider {
    type Backend = UnsupportedGuiBackend;

    fn ensure_connected(&mut self) -> BoxFuture<'_, Result<&Self::Backend, String>> {
        Box::pin(async {
            Err("Desktop capture/input backend is not implemented on this OS yet.".into())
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
            let parsed = match parse_observe_args(&args) {
                Ok(p) => p,
                Err(msg) => {
                    return Ok(format_json_result(json!({
                        "status": "invalid_argument",
                        "error": msg,
                        "retryable": false
                    })));
                }
            };
            let screen_size = self.state.last_frame.as_ref().map(|f| (f.width, f.height));
            let encoded_size = screen_size
                .map(|s| guild_hands::encoded_size_for_screen(s, self.config.max_width_px));
            let opts = UiSnapshotOptions {
                app: parsed.app,
                query: parsed.query,
                max_elements: parsed.max_elements,
                full: parsed.full,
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

        match name {
            "see" => {
                let outcome = match self.provider.ensure_connected().await {
                    Ok(backend) => {
                        execute_see(&self.cancel, backend, &mut self.state, &args, &self.config)
                            .await
                    }
                    Err(err) => GuiActionOutcome::failed(err, true),
                };
                if !self.provider.is_healthy() {
                    self.provider.reset();
                }
                Ok(format_outcome(outcome))
            }
            "act" => {
                let parsed = match parse_act_args(&args, true) {
                    Ok(p) => p,
                    Err(msg) => {
                        return Ok(format_json_result(json!({
                            "status": "invalid_argument",
                            "error": msg,
                            "retryable": false
                        })));
                    }
                };
                let needs_pixel = parsed.needs_pixel_backend();
                let val = if needs_pixel {
                    match self.provider.ensure_connected().await {
                        Ok(backend) => {
                            execute_parsed_act_json(
                                &self.cancel,
                                Some(backend),
                                Some(self.a11y.as_ref()),
                                Some(&mut self.a11y_session),
                                &mut self.state,
                                parsed,
                                &self.config,
                            )
                            .await
                        }
                        Err(err) => json!({ "status": "failed", "error": err, "retryable": true }),
                    }
                } else {
                    execute_parsed_act_json(
                        &self.cancel,
                        None,
                        Some(self.a11y.as_ref()),
                        Some(&mut self.a11y_session),
                        &mut self.state,
                        parsed,
                        &self.config,
                    )
                    .await
                };
                if needs_pixel && !self.provider.is_healthy() {
                    self.provider.reset();
                }
                Ok(format_json_result(val))
            }
            "plan" => {
                let parsed = match parse_plan_args(&args, true) {
                    Ok(p) => p,
                    Err(msg) => {
                        return Ok(format_json_result(json!({
                            "status": "invalid_argument",
                            "error": msg,
                            "retryable": false
                        })));
                    }
                };
                let needs_pixel = parsed.needs_pixel_backend();
                let val = if needs_pixel {
                    match self.provider.ensure_connected().await {
                        Ok(backend) => {
                            execute_parsed_plan_json(
                                &self.cancel,
                                Some(backend),
                                Some(self.a11y.as_ref()),
                                Some(&mut self.a11y_session),
                                &mut self.state,
                                parsed,
                                &self.config,
                            )
                            .await
                        }
                        Err(err) => json!({ "status": "failed", "error": err, "retryable": true }),
                    }
                } else {
                    execute_parsed_plan_json(
                        &self.cancel,
                        None,
                        Some(self.a11y.as_ref()),
                        Some(&mut self.a11y_session),
                        &mut self.state,
                        parsed,
                        &self.config,
                    )
                    .await
                };
                if needs_pixel && !self.provider.is_healthy() {
                    self.provider.reset();
                }
                Ok(format_json_result(val))
            }
            "timeline" => {
                let val = match self.provider.ensure_connected().await {
                    Ok(backend) => {
                        execute_timeline_json(
                            &self.cancel,
                            backend,
                            &mut self.state,
                            &args,
                            &self.config,
                        )
                        .await
                    }
                    Err(err) => json!({ "status": "failed", "error": err, "retryable": true }),
                };
                if !self.provider.is_healthy() {
                    self.provider.reset();
                }
                Ok(format_json_result(val))
            }
            other => Ok(format_json_result(json!({
                "status": "failed",
                "error": format!("unknown tool '{other}'"),
                "retryable": false
            }))),
        }
    }
}

fn jsonrpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

fn format_json_result(mut val: Value) -> Value {
    let is_error = val.get("status").and_then(Value::as_str) != Some("ok");
    let mut image_block = None;
    if let Some(obj) = val.as_object_mut()
        && let Some(b64) = obj
            .remove("image_base64")
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|s| !s.is_empty())
    {
        let mime = obj
            .remove("mime_type")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "image/jpeg".to_owned());
        image_block = Some(json!({
            "type": "image",
            "data": b64,
            "mimeType": mime,
        }));
    }
    let mut content = vec![json!({
        "type": "text",
        "text": serde_json::to_string(&val).unwrap_or_default(),
    })];
    if let Some(img) = image_block {
        content.push(img);
    }
    json!({
        "isError": is_error,
        "content": content,
    })
}

fn format_outcome(outcome: GuiActionOutcome) -> Value {
    match outcome {
        GuiActionOutcome::Ok(res) => {
            let mut val = serde_json::to_value(&res).unwrap_or_else(|_| json!({}));
            if let Some(obj) = val.as_object_mut() {
                obj.insert("status".to_owned(), json!("ok"));
            }
            format_json_result(val)
        }
        other => {
            let val = serde_json::to_value(&other)
                .unwrap_or_else(|_| json!({ "status": "failed", "error": format!("{other:?}") }));
            format_json_result(val)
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
        let mut server =
            McpServer::new(MockProvider { backend }, fast_cfg(), CancellationToken::new());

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
    async fn stdio_calls_see_and_act() {
        let f1 = RawFrame::solid_rgba(64, 36, [20, 40, 60, 255]);
        let f2 = RawFrame::solid_rgba(64, 36, [200, 100, 50, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1, f2]);
        let mut server =
            McpServer::new(MockProvider { backend }, fast_cfg(), CancellationToken::new());

        let shot = server
            .handle_raw_line(
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"see","arguments":{}}})
                    .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(shot["result"]["isError"], false);
        assert_eq!(shot["result"]["content"][1]["type"], "image");

        let act = server
            .handle_raw_line(
                &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"act","arguments":{"steps":[{"op":"click","x":10,"y":20}]}}})
                    .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(act["result"]["isError"], false);
        let meta: Value =
            serde_json::from_str(act["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(meta["changed"], true);
        assert_eq!(meta["steps_completed"], 1);
    }

    #[tokio::test]
    async fn stdio_observe_and_semantic_act_skip_portal_connection() {
        struct PanicProvider;
        impl BackendProvider for PanicProvider {
            type Backend = MockGuiHandsBackend;
            fn ensure_connected(&mut self) -> BoxFuture<'_, Result<&Self::Backend, String>> {
                panic!("semantic tools must never connect the portal backend");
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
                depth: 0,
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
                value: None,
                checked: None,
                selected: None,
                expanded: None,
                enabled: true,
                focused: true,
                handle: guild_hands::A11yTargetHandle::Mock("krunner-search".into()),
            }],
            Some((1920, 1080)),
        );
        let mut server = McpServer::new(PanicProvider, fast_cfg(), CancellationToken::new())
            .with_a11y(Box::new(mock_a11y));

        let resp = server
            .handle_raw_line(
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"observe","arguments":{}}})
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
                &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"act","arguments":{"steps":[{"op":"set","ref":"e1","text":"firefox"}]}}})
                    .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(act["result"]["isError"], false);
        let act_json: Value =
            serde_json::from_str(act["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(act_json["status"], "ok");
        assert_eq!(act_json["steps_completed"], 1);

        let stale = server
            .handle_raw_line(
                &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"act","arguments":{"steps":[{"op":"press","ref":"e999"}]}}})
                    .to_string(),
            )
            .await
            .unwrap();
        let stale_json: Value =
            serde_json::from_str(stale["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(stale_json["status"], "failed");
        assert_eq!(stale_json["a11y_status"], "stale_ref");
    }
}
