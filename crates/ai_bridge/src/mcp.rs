//! MCP read-only server over stdio (#149, ADR-0107).
//!
//! Local stdio only, newline-delimited JSON-RPC 2.0.
//! The shell binds one authenticated connection to one
//! live session + one capability (#144/#148) at
//! construction; identity is never read from tool
//! parameters — identity-shaped arguments are rejected
//! outright, so a client cannot name another agent,
//! session, or capability into existence.
//!
//! Exactly two tools exist, both read-only:
//! - `tabs.list`: tab IDs owned by the connection's
//!   agent only (no cross-agent enumeration), gated on
//!   the capability being live for this session.
//! - `page.observe`: one owned tab's snapshot, gated
//!   on a capability `Read` authorization against the
//!   snapshot's canonical origin, returned only as
//!   `NonceFramer`-framed untrusted data (password
//!   values redacted, URL userinfo stripped).
//!
//! Everything else — `cookies.export`,
//! `credentials.read`, `javascript.eval`, any unknown
//! tool, any action — is denied with one generic
//! message. A foreign tab, a nonexistent tab, a
//! revoked/expired/out-of-origin capability, and a
//! stale snapshot are indistinguishable to the client.
//! Actions are #150; this slice cannot mutate.
//!
//! Time is shell-supplied per request (`now_unix` /
//! the `serve_stdio` clock): the client never supplies
//! the clock its capability expiry is judged against.
//! Human-confirmation capabilities never allow here:
//! read-only MCP has no confirmation channel, so
//! `RequireConfirmation` denies.

use std::io::{self, BufRead, Read, Write};

use ipc_proto::types::{ObservedSnapshot, TabId};
use serde_json::{json, Value};

use crate::capability::{
    CapabilityAction, CapabilityDecision, CapabilityEngine, CapabilityId, CapabilityRequest,
};
use crate::framing::NonceFramer;
use crate::identity::{IdentityRegistry, SessionId, TabOp};

/// Hard cap on one newline-delimited JSON-RPC line.
pub const MAX_MCP_LINE_BYTES: usize = 64 * 1024;
/// Byte budget for one framed `page.observe` result.
pub const MAX_OBSERVE_BYTES: usize = 32 * 1024;

const PROTOCOL_VERSION: &str = "2024-11-05";
const DENIED: &str = "denied";

/// Shell-side snapshot source. The server calls this
/// only after tab ownership is proven, and withholds
/// the snapshot unless the capability then authorizes
/// `Read` against its origin. The shell implements
/// this over live tabs; tests use synthetic snapshots.
/// No real accounts are reachable through this slice.
pub trait McpObserveSource {
    fn observe(&mut self, tab: TabId) -> Option<ObservedSnapshot>;
}

/// One authenticated MCP connection: exactly one
/// session and one capability, both shell-issued.
pub struct McpReadOnlyServer<S: McpObserveSource> {
    registry: IdentityRegistry,
    engine: CapabilityEngine,
    session: SessionId,
    capability: CapabilityId,
    source: S,
    initialized: bool,
}

impl<S: McpObserveSource> McpReadOnlyServer<S> {
    /// Bind a connection. Fails closed (`None`) if the
    /// session is not live; capability liveness is
    /// rechecked against shell time on every call.
    pub fn new(
        registry: IdentityRegistry,
        engine: CapabilityEngine,
        session: SessionId,
        capability: CapabilityId,
        source: S,
    ) -> Option<Self> {
        registry.session_agent(session)?;
        Some(Self {
            registry,
            engine,
            session,
            capability,
            source,
            initialized: false,
        })
    }

    /// Shell-only access to the trusted registry/engine
    /// (issue tabs, revoke grants). Never reachable
    /// from MCP tool parameters.
    pub fn registry_mut(&mut self) -> &mut IdentityRegistry {
        &mut self.registry
    }

    pub fn engine_mut(&mut self) -> &mut CapabilityEngine {
        &mut self.engine
    }

    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    /// Teardown (#181 P3): explicitly revoke every
    /// grant bound to this session, then disconnect
    /// it, so disconnected grants release engine
    /// capacity at the next issue instead of lingering
    /// until TTL. Returns how many grants were
    /// revoked. Every later call on this connection
    /// denies.
    pub fn disconnect(&mut self) -> usize {
        let revoked = self.engine.revoke_session(self.session);
        self.registry.disconnect(self.session);
        self.initialized = false;
        revoked
    }

    /// Handle one newline-delimited JSON-RPC line.
    /// `now_unix` is the shell's clock. Returns the
    /// response line (no trailing newline), or `None`
    /// for notifications and blank lines.
    pub fn handle_line(&mut self, line: &str, now_unix: u64) -> Option<String> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        if line.len() > MAX_MCP_LINE_BYTES {
            return Some(error_response(Value::Null, -32600, "request too large"));
        }
        let request: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => return Some(error_response(Value::Null, -32700, "parse error")),
        };
        let Some(object) = request.as_object() else {
            return Some(error_response(Value::Null, -32600, "invalid request"));
        };
        let id = object.get("id").cloned();
        if let Some(id) = &id {
            if !(id.is_string() || id.is_number() || id.is_null()) {
                return Some(error_response(Value::Null, -32600, "invalid request"));
            }
        }
        let is_notification = id.is_none();
        let id = id.unwrap_or(Value::Null);
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return (!is_notification).then(|| error_response(id, -32600, "invalid request"));
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return (!is_notification).then(|| error_response(id, -32600, "invalid request"));
        };
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" => {
                if is_notification {
                    return None;
                }
                if self.initialized {
                    return Some(error_response(id, -32600, "already initialized"));
                }
                self.initialized = true;
                Some(result_response(
                    id,
                    json!({
                        "protocolVersion": PROTOCOL_VERSION,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": {
                            "name": "a-browser",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                    }),
                ))
            }
            "notifications/initialized" | "notifications/cancelled" => None,
            "ping" => (!is_notification).then(|| result_response(id, json!({}))),
            "tools/list" | "tools/call" => {
                if is_notification {
                    return None;
                }
                if !self.initialized {
                    return Some(error_response(id, -32002, "not initialized"));
                }
                if method == "tools/list" {
                    Some(result_response(id, tools_list()))
                } else {
                    Some(self.tools_call(id, &params, now_unix))
                }
            }
            _ => (!is_notification).then(|| error_response(id, -32601, "method not found")),
        }
    }

    fn tools_call(&mut self, id: Value, params: &Value, now_unix: u64) -> String {
        let Some(params) = params.as_object() else {
            return error_response(id, -32602, "invalid params");
        };
        // Strict shape: only name + arguments. Identity
        // is the connection's, never a parameter.
        if params.keys().any(|key| key != "name" && key != "arguments") {
            return error_response(id, -32602, "invalid params");
        }
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return error_response(id, -32602, "invalid params");
        };
        let empty = json!({});
        let arguments = params.get("arguments").unwrap_or(&empty);
        let Some(arguments) = arguments.as_object() else {
            return error_response(id, -32602, "invalid params");
        };
        match name {
            "tabs.list" => {
                if !arguments.is_empty() {
                    return error_response(id, -32602, "invalid params");
                }
                self.tabs_list(id, now_unix)
            }
            "page.observe" => {
                if arguments.len() != 1 {
                    return error_response(id, -32602, "invalid params");
                }
                let Some(tab) = arguments
                    .get("tab_id")
                    .and_then(Value::as_u64)
                    .filter(|tab| *tab >= 1)
                else {
                    return error_response(id, -32602, "invalid params");
                };
                self.page_observe(id, TabId(tab), now_unix)
            }
            // cookies.export, credentials.read,
            // javascript.eval, and every unknown tool:
            // one generic denial, no existence oracle.
            _ => result_response(id, tool_error()),
        }
    }

    fn tabs_list(&mut self, id: Value, now_unix: u64) -> String {
        // Enumeration is restricted to the grant's tab
        // scope, not the session's whole tab set.
        let owned = self.registry.owned_tabs(self.session);
        let Some(readable) = self.engine.authorize_session_read_tabs(
            &self.registry,
            self.capability,
            self.session,
            owned,
            now_unix,
        ) else {
            return result_response(id, tool_error());
        };
        let tabs: Vec<Value> = readable
            .iter()
            .map(|tab| json!({ "tab_id": tab.0 }))
            .collect();
        let structured = json!({ "tabs": tabs });
        result_response(
            id,
            json!({
                "content": [{ "type": "text", "text": structured.to_string() }],
                "structuredContent": structured,
                "isError": false,
            }),
        )
    }

    fn page_observe(&mut self, id: Value, tab: TabId, now_unix: u64) -> String {
        // Ownership + capability preflight first: the
        // source is never even asked about a foreign
        // or nonexistent tab, nor under a revoked,
        // expired, out-of-scope, ungranted-action, or
        // confirmation-required grant. Only the
        // snapshot-bound origin check waits until
        // after the snapshot exists, before output.
        if !self
            .registry
            .authorize_tab_op(self.session, tab, TabOp::Read)
        {
            return result_response(id, tool_error());
        }
        let preflight = self.engine.authorize_read_preflight(
            &self.registry,
            self.capability,
            self.session,
            tab,
            now_unix,
        );
        if preflight != CapabilityDecision::Allow {
            return result_response(id, tool_error());
        }
        let Some(observed) = self.source.observe(tab) else {
            return result_response(id, tool_error());
        };
        if !observed.content_valid {
            return result_response(id, tool_error());
        }
        // Capability second, against the snapshot's own
        // origin: content is withheld unless the grant
        // independently authorizes this origin/action.
        let decision = self.engine.authorize(
            &self.registry,
            self.capability,
            CapabilityRequest {
                session: self.session,
                tab,
                action: CapabilityAction::Read,
                target: &observed.snapshot.url,
                now_unix,
                human_confirmed: false,
            },
        );
        if decision != CapabilityDecision::Allow {
            return result_response(id, tool_error());
        }
        let framed =
            NonceFramer::new_for_turn(MAX_OBSERVE_BYTES).frame_observed_snapshot(&observed);
        result_response(
            id,
            json!({
                "content": [{ "type": "text", "text": framed }],
                "isError": false,
            }),
        )
    }

    /// Serve newline-delimited JSON-RPC until EOF.
    /// Framing is byte-bounded and separate from
    /// decoding: a physical line over
    /// [`MAX_MCP_LINE_BYTES`] is rejected before
    /// dispatch (the remainder drained in bounded
    /// chunks), and invalid UTF-8 answers one parse
    /// error — neither aborts the serving loop.
    /// `clock` is the shell's trusted time source.
    pub fn serve_stdio<R: BufRead, W: Write>(
        &mut self,
        mut reader: R,
        mut writer: W,
        mut clock: impl FnMut() -> u64,
    ) -> io::Result<usize> {
        let mut responses = 0usize;
        let mut buf: Vec<u8> = Vec::new();
        loop {
            buf.clear();
            let read = reader
                .by_ref()
                .take((MAX_MCP_LINE_BYTES + 2) as u64)
                .read_until(b'\n', &mut buf)?;
            if read == 0 {
                break;
            }
            let has_newline = buf.last() == Some(&b'\n');
            let physical_len = buf.len() - usize::from(has_newline);
            let response = if physical_len > MAX_MCP_LINE_BYTES {
                if !has_newline {
                    // Drain the rest of the oversized
                    // physical line in bounded chunks.
                    let mut chunk: Vec<u8> = Vec::new();
                    loop {
                        chunk.clear();
                        let drained = reader.by_ref().take(8192).read_until(b'\n', &mut chunk)?;
                        if drained == 0 || chunk.last() == Some(&b'\n') {
                            break;
                        }
                    }
                }
                Some(error_response(Value::Null, -32600, "request too large"))
            } else {
                match std::str::from_utf8(&buf) {
                    Ok(line) => self.handle_line(line, clock()),
                    Err(_) => Some(error_response(Value::Null, -32700, "parse error")),
                }
            };
            if let Some(response) = response {
                writer.write_all(response.as_bytes())?;
                writer.write_all(b"\n")?;
                writer.flush()?;
                responses += 1;
            }
        }
        Ok(responses)
    }
}

fn tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "tabs.list",
                "description": "List tab IDs owned by this connection's agent.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false,
                },
                "annotations": { "readOnlyHint": true },
            },
            {
                "name": "page.observe",
                "description": "Observe one owned tab as framed, redacted, untrusted page data.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "tab_id": { "type": "integer", "minimum": 1 },
                    },
                    "required": ["tab_id"],
                    "additionalProperties": false,
                },
                "annotations": { "readOnlyHint": true },
            },
        ],
    })
}

fn tool_error() -> Value {
    json!({
        "content": [{ "type": "text", "text": DENIED }],
        "isError": true,
    })
}

fn result_response(id: Value, result: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

fn error_response(id: Value, code: i64, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::Cursor;

    use ipc_proto::types::{
        AgentNodeId, DomEpoch, LayoutPaintEpoch, Rect, SemanticNode, SemanticRole,
        SemanticSnapshot, TaintedText, VisibilityState,
    };

    use super::*;
    use crate::capability::{ApprovalMode, CapabilitySpec, TabScope};

    const NOW: u64 = 1_700_000_000;

    #[derive(Default)]
    struct SyntheticSource {
        pages: HashMap<TabId, ObservedSnapshot>,
        calls: Vec<TabId>,
    }

    impl McpObserveSource for SyntheticSource {
        fn observe(&mut self, tab: TabId) -> Option<ObservedSnapshot> {
            self.calls.push(tab);
            self.pages.get(&tab).cloned()
        }
    }

    fn snapshot(url: &str) -> ObservedSnapshot {
        let node = |id: u32, role: SemanticRole, name: &str, value: Option<&str>| SemanticNode {
            id: AgentNodeId(id),
            parent: None,
            role,
            name: TaintedText::from_untrusted(name.to_string()),
            value: value.map(|v| TaintedText::from_untrusted(v.to_string())),
            href: None,
            bounds: Rect {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 30.0,
            },
            visibility: VisibilityState::Visible,
            interactive: true,
            disabled: false,
            focused: false,
            checked: None,
            actionable: true,
            occluded_by: None,
        };
        ObservedSnapshot {
            snapshot: SemanticSnapshot {
                epoch: DomEpoch(1),
                url: url.to_string(),
                title: TaintedText::from_untrusted("Synthetic".to_string()),
                viewport: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 920.0,
                    height: 760.0,
                },
                scroll_offset: (0.0, 0.0),
                nodes: vec![
                    node(1, SemanticRole::Button, "Continue", None),
                    node(
                        2,
                        SemanticRole::TextInput { is_password: true },
                        "Password",
                        Some("hunter2-secret"),
                    ),
                ],
                has_opaque_canvas_or_webgl: false,
            },
            layout_epoch: LayoutPaintEpoch(1),
            content_valid: true,
            readonly_nodes: Vec::new(),
            form_actions: Vec::new(),
            form_post_bodies: Vec::new(),
            form_post_field_lens: Vec::new(),
            link_destinations: Vec::new(),
        }
    }

    struct Fixture {
        server: McpReadOnlyServer<SyntheticSource>,
        own_tab: TabId,
        second_own_tab: TabId,
        foreign_tab: TabId,
        capability: CapabilityId,
    }

    fn fixture(approval: ApprovalMode) -> Fixture {
        fixture_scoped(approval, false)
    }

    fn fixture_scoped(approval: ApprovalMode, explicit_scope: bool) -> Fixture {
        let mut registry = IdentityRegistry::new().expect("registry");
        let (agent, _) = registry.register_agent().expect("agent");
        let (other, _) = registry.register_agent().expect("other");
        let session = registry.connect(agent).expect("session");
        let own_tab = registry.issue_tab(agent).expect("own tab");
        let second_own_tab = registry.issue_tab(agent).expect("second own tab");
        let foreign_tab = registry.issue_tab(other).expect("foreign tab");
        let mut engine = CapabilityEngine::new().expect("engine");
        let capability = engine
            .issue(
                &registry,
                CapabilitySpec {
                    agent,
                    session,
                    tab_scope: if explicit_scope {
                        TabScope::Tabs(vec![own_tab])
                    } else {
                        TabScope::OwnedTabs
                    },
                    origins: vec!["https://example.test".to_string()],
                    actions: vec![CapabilityAction::Read],
                    expires_at_unix: NOW + 3600,
                    approval,
                },
                NOW,
            )
            .expect("capability");
        let mut source = SyntheticSource::default();
        source
            .pages
            .insert(own_tab, snapshot("https://user:pass@example.test/account"));
        source
            .pages
            .insert(foreign_tab, snapshot("https://example.test/foreign-secret"));
        source
            .pages
            .insert(second_own_tab, snapshot("https://example.test/second"));
        let server =
            McpReadOnlyServer::new(registry, engine, session, capability, source).expect("server");
        Fixture {
            server,
            own_tab,
            second_own_tab,
            foreign_tab,
            capability,
        }
    }

    fn rpc(server: &mut McpReadOnlyServer<SyntheticSource>, line: Value) -> Value {
        let response = server
            .handle_line(&line.to_string(), NOW)
            .expect("response");
        serde_json::from_str(&response).expect("json response")
    }

    fn initialize(server: &mut McpReadOnlyServer<SyntheticSource>) {
        let response = rpc(
            server,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        );
        assert_eq!(response["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert!(server
            .handle_line(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                NOW
            )
            .is_none());
    }

    fn call(
        server: &mut McpReadOnlyServer<SyntheticSource>,
        name: &str,
        arguments: Value,
    ) -> Value {
        rpc(
            server,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments },
            }),
        )
    }

    #[test]
    fn mcp_tools_list_exposes_only_two_read_only_tools() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        // Before initialize, tools are refused.
        let early = rpc(
            &mut fx.server,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        );
        assert_eq!(early["error"]["code"], -32002);
        initialize(&mut fx.server);
        let listed = rpc(
            &mut fx.server,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        );
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, vec!["tabs.list", "page.observe"]);
        for tool in listed["result"]["tools"].as_array().expect("tools") {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        }
    }

    #[test]
    fn mcp_tabs_list_owned_only_no_cross_agent_enumeration() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        let listed = call(&mut fx.server, "tabs.list", json!({}));
        assert_eq!(listed["result"]["isError"], false);
        assert_eq!(
            listed["result"]["structuredContent"],
            json!({ "tabs": [
                { "tab_id": fx.own_tab.0 },
                { "tab_id": fx.second_own_tab.0 },
            ] })
        );
    }

    #[test]
    fn mcp_identity_parameters_rejected_never_trusted() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        for arguments in [
            json!({ "agent_id": 2 }),
            json!({ "session_id": 1 }),
            json!({ "capability_id": 1 }),
            json!({ "tab_id": fx.own_tab.0, "agent": "other" }),
        ] {
            let name = if arguments.get("tab_id").is_some() {
                "page.observe"
            } else {
                "tabs.list"
            };
            let response = call(&mut fx.server, name, arguments);
            assert_eq!(response["error"]["code"], -32602);
        }
        // The connection still sees only its own tab.
        let listed = call(&mut fx.server, "tabs.list", json!({}));
        assert_eq!(
            listed["result"]["structuredContent"]["tabs"]
                .as_array()
                .expect("tabs")
                .len(),
            2
        );
    }

    #[test]
    fn mcp_page_observe_own_tab_framed_and_redacted() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        let observed = call(
            &mut fx.server,
            "page.observe",
            json!({ "tab_id": fx.own_tab.0 }),
        );
        assert_eq!(observed["result"]["isError"], false);
        let text = observed["result"]["content"][0]["text"]
            .as_str()
            .expect("text");
        assert!(text.contains("untrusted_page_data_"), "{text}");
        assert!(text.contains("Continue"), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
        assert!(!text.contains("hunter2-secret"), "{text}");
        assert!(!text.contains("user:pass"), "{text}");
    }

    #[test]
    fn mcp_page_observe_foreign_and_missing_tabs_indistinguishable() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        let foreign = call(
            &mut fx.server,
            "page.observe",
            json!({ "tab_id": fx.foreign_tab.0 }),
        );
        let missing = call(&mut fx.server, "page.observe", json!({ "tab_id": 9999 }));
        assert_eq!(foreign["result"], missing["result"]);
        assert_eq!(foreign["result"]["isError"], true);
        assert!(!foreign.to_string().contains("foreign-secret"));
        // Source was never asked about either tab.
        assert!(fx.server.source_mut().calls.is_empty());
    }

    #[test]
    fn mcp_denied_and_unknown_tools_generic_denial() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        let mut results = Vec::new();
        for name in [
            "cookies.export",
            "credentials.read",
            "javascript.eval",
            "page.click",
            "tabs.close",
            "nope",
        ] {
            let response = call(&mut fx.server, name, json!({}));
            assert_eq!(response["result"]["isError"], true, "{name}");
            results.push(response["result"].clone());
        }
        assert!(results.windows(2).all(|pair| pair[0] == pair[1]));
    }

    #[test]
    fn mcp_revoked_or_expired_capability_denies_list_and_observe() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        assert!(fx.server.engine_mut().revoke(fx.capability));
        assert_eq!(
            call(&mut fx.server, "tabs.list", json!({}))["result"]["isError"],
            true
        );
        let observed = call(
            &mut fx.server,
            "page.observe",
            json!({ "tab_id": fx.own_tab.0 }),
        );
        assert_eq!(observed["result"]["isError"], true);
        assert!(!observed.to_string().contains("Continue"));
        // Preflight denial never invokes the source.
        assert!(fx.server.source_mut().calls.is_empty());

        // Expiry is exclusive and judged by shell time.
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        let response = fx
            .server
            .handle_line(
                &json!({
                    "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": { "name": "tabs.list", "arguments": {} },
                })
                .to_string(),
                NOW + 3600,
            )
            .expect("response");
        let response: Value = serde_json::from_str(&response).expect("json");
        assert_eq!(response["result"]["isError"], true);
    }

    #[test]
    fn mcp_observe_out_of_origin_or_stale_content_withheld() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        fx.server
            .source_mut()
            .pages
            .insert(fx.own_tab, snapshot("https://other.test/account"));
        let observed = call(
            &mut fx.server,
            "page.observe",
            json!({ "tab_id": fx.own_tab.0 }),
        );
        assert_eq!(observed["result"]["isError"], true);
        assert!(!observed.to_string().contains("Continue"));

        let mut stale = snapshot("https://example.test/account");
        stale.content_valid = false;
        fx.server.source_mut().pages.insert(fx.own_tab, stale);
        let observed = call(
            &mut fx.server,
            "page.observe",
            json!({ "tab_id": fx.own_tab.0 }),
        );
        assert_eq!(observed["result"]["isError"], true);
    }

    #[test]
    fn mcp_human_confirmation_capability_never_allows_read_only() {
        let mut fx = fixture(ApprovalMode::HumanConfirmationRequired);
        initialize(&mut fx.server);
        assert_eq!(
            call(&mut fx.server, "tabs.list", json!({}))["result"]["isError"],
            true
        );
        assert_eq!(
            call(
                &mut fx.server,
                "page.observe",
                json!({ "tab_id": fx.own_tab.0 })
            )["result"]["isError"],
            true
        );
        assert!(fx.server.source_mut().calls.is_empty());
    }

    #[test]
    fn mcp_explicit_tab_scope_restricts_list_and_observe() {
        let mut fx = fixture_scoped(ApprovalMode::AutoAllow, true);
        initialize(&mut fx.server);
        // Enumeration is grant-scoped, not session-wide.
        let listed = call(&mut fx.server, "tabs.list", json!({}));
        assert_eq!(
            listed["result"]["structuredContent"],
            json!({ "tabs": [{ "tab_id": fx.own_tab.0 }] })
        );
        // The unscoped owned tab denies at preflight;
        // the source is never asked about it.
        let observed = call(
            &mut fx.server,
            "page.observe",
            json!({ "tab_id": fx.second_own_tab.0 }),
        );
        assert_eq!(observed["result"]["isError"], true);
        assert!(fx.server.source_mut().calls.is_empty());
        // The scoped tab still observes.
        let observed = call(
            &mut fx.server,
            "page.observe",
            json!({ "tab_id": fx.own_tab.0 }),
        );
        assert_eq!(observed["result"]["isError"], false);
    }

    #[test]
    fn mcp_disconnect_revokes_grants_and_kills_connection() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        assert_eq!(fx.server.disconnect(), 1);
        // Re-initialize cannot resurrect authority: the
        // session is disconnected and grants revoked.
        initialize(&mut fx.server);
        assert_eq!(
            call(&mut fx.server, "tabs.list", json!({}))["result"]["isError"],
            true
        );
        assert_eq!(
            call(
                &mut fx.server,
                "page.observe",
                json!({ "tab_id": fx.own_tab.0 })
            )["result"]["isError"],
            true
        );
        assert_eq!(fx.server.disconnect(), 0);
    }

    #[test]
    fn mcp_protocol_errors_and_strict_arguments() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        let parse = fx.server.handle_line("{nope", NOW).expect("response");
        let parse: Value = serde_json::from_str(&parse).expect("json");
        assert_eq!(parse["error"]["code"], -32700);
        let unknown = rpc(
            &mut fx.server,
            json!({"jsonrpc":"2.0","id":"x","method":"resources/list"}),
        );
        assert_eq!(unknown["error"]["code"], -32601);
        assert_eq!(unknown["id"], "x");
        initialize(&mut fx.server);
        for arguments in [
            json!({}),
            json!({ "tab_id": 0 }),
            json!({ "tab_id": "1" }),
            json!({ "tab_id": 1.5 }),
            json!({ "tab_id": fx.own_tab.0, "extra": true }),
        ] {
            let response = call(&mut fx.server, "page.observe", arguments);
            assert_eq!(response["error"]["code"], -32602);
        }
        let oversized = "x".repeat(MAX_MCP_LINE_BYTES + 1);
        let response = fx.server.handle_line(&oversized, NOW).expect("response");
        let response: Value = serde_json::from_str(&response).expect("json");
        assert_eq!(response["error"]["code"], -32600);
    }

    #[test]
    fn mcp_serve_stdio_roundtrip_synthetic() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        let input = format!(
            "{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "tabs.list", "arguments": {} },
            }),
        );
        let mut output: Vec<u8> = Vec::new();
        let responses = fx
            .server
            .serve_stdio(Cursor::new(input.into_bytes()), &mut output, || NOW)
            .expect("serve");
        assert_eq!(responses, 2);
        let text = String::from_utf8(output).expect("utf8");
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("json line"))
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[1]["result"]["structuredContent"]["tabs"][0]["tab_id"],
            fx.own_tab.0
        );
    }

    #[test]
    fn mcp_serve_stdio_rejects_oversized_and_invalid_utf8_then_recovers() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        let mut input: Vec<u8> = Vec::new();
        // Oversized physical line (padding around a
        // small request still counts physically).
        input.extend_from_slice(b" ".repeat(MAX_MCP_LINE_BYTES + 10).as_slice());
        input.extend_from_slice(b"{}\n");
        // Invalid UTF-8 line.
        input.extend_from_slice(&[0xff, 0xfe, b'\n']);
        // Serving recovers for the next valid request.
        input.extend_from_slice(
            json!({"jsonrpc":"2.0","id":7,"method":"ping"})
                .to_string()
                .as_bytes(),
        );
        input.push(b'\n');
        let mut output: Vec<u8> = Vec::new();
        let responses = fx
            .server
            .serve_stdio(Cursor::new(input), &mut output, || NOW)
            .expect("serve");
        assert_eq!(responses, 3);
        let text = String::from_utf8(output).expect("utf8");
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("json line"))
            .collect();
        assert_eq!(lines[0]["error"]["code"], -32600);
        assert_eq!(lines[1]["error"]["code"], -32700);
        assert_eq!(lines[2]["id"], 7);
        assert_eq!(lines[2]["result"], json!({}));
    }
}
