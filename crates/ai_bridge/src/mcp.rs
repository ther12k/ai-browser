//! MCP server over stdio (#149 read-only, #150
//! capability-scoped actions; ADR-0107/0108).
//!
//! Local stdio only, newline-delimited JSON-RPC 2.0.
//! The shell binds one authenticated connection to one
//! live session + one capability (#144/#148) + one
//! [`PolicyEngine`] at construction; identity is never
//! read from tool parameters — identity-shaped (and
//! confirmation-shaped) arguments are rejected
//! outright, so a client cannot name another agent,
//! session, or capability into existence, nor confirm
//! its own risky action.
//!
//! Six tools exist:
//! - `tabs.list`: tab IDs owned by the connection's
//!   agent only (no cross-agent enumeration), gated on
//!   the capability being live for this session and
//!   restricted to the grant's tab scope.
//! - `page.observe`: one owned tab's snapshot, gated
//!   on a capability `Read` authorization against the
//!   snapshot's canonical origin, returned only as
//!   `NonceFramer`-framed untrusted data (password
//!   values redacted, URL userinfo stripped).
//! - `page.navigate` / `page.click` / `page.type` /
//!   `page.submit`: actions bound to the exact
//!   DOM+layout epoch pair the client observed. Every
//!   action passes, in order, tab-ownership and
//!   capability preflight (before any shell source is
//!   invoked), epoch/content freshness against the
//!   live snapshot, capability authorization against
//!   the canonical origin(s) the action affects
//!   (effect-based: a form-control click also needs
//!   `Submit` for the form destination, a link click
//!   also needs `Navigate` for the link destination),
//!   and `PolicyEngine` evaluation. Anything the
//!   capability or policy marks confirmation-required
//!   — human-confirmation grants, form submission
//!   (always: `page.submit` is the highest-risk tool),
//!   high-impact labels, cross-origin destinations,
//!   sensitive typed payloads — executes only after
//!   the shell-supplied confirmer approves that exact
//!   operation (action + tab + epoch pair + node);
//!   the default confirmer denies everything, and a
//!   policy hard-deny can never be confirmed away.
//!   Immediately before dispatch the snapshot is
//!   re-observed and must be identical to the decided
//!   snapshot (page URL, nodes, and sidecars, not only
//!   the epoch pair), and capability is revalidated
//!   against fresh shell time, so a same-epoch mutation
//!   or expiry during confirmation denies with zero
//!   side-effect. A trusted revalidation clock is
//!   mandatory for `page.observe` and every action:
//!   without one they fail closed rather than reuse
//!   request-start time. Confirmation requests list
//!   every material destination with its kind (page,
//!   navigate, submit), each with its complete
//!   canonical origin; only the path may truncate.
//!
//! Everything else — `cookies.export`,
//! `credentials.read`, `javascript.eval`,
//! `session.create`, `session.destroy`, any unknown
//! tool — is denied with one generic message. Session
//! lifecycle is shell-only explicit grant: there is
//! deliberately no MCP tool to create or destroy a
//! session (ADR-0108); teardown is `disconnect()`,
//! also guaranteed on stdio EOF/error and on drop.
//! A foreign tab, a nonexistent tab, a
//! revoked/expired/out-of-origin capability, and a
//! stale epoch are indistinguishable to the client,
//! and the action source is never invoked on any
//! denial. Audit is complete: every capability
//! preflight/authorization and every policy
//! allow/deny/confirmation outcome is recorded in the
//! respective redacted audit logs.
//!
//! Time is shell-supplied (`now_unix` for the initial
//! check, plus a mandatory trusted revalidation clock
//! — `set_clock` or the `serve_stdio` clock — for
//! observe output and pre-dispatch expiry): the client
//! never supplies the clock its capability expiry is
//! judged against, and missing fresh time fails closed.
//!
//! One shell, many connections (#151): the identity
//! registry and capability engine are shared shell
//! state (`Arc<Mutex<..>>`, [`McpServer::new_shared`]),
//! so two agents connected to the same browser are
//! authorized against the same tabs, sessions, and
//! grants — revoking or disconnecting one connection
//! is visible to every subsequent authorization
//! check on the other, and neither can reach the
//! other's tab through a stale private copy. Locks
//! are held only for the authorization decision
//! itself, never across a shell source or confirmer
//! call; a poisoned lock fails closed (generic
//! denial) rather than authorizing against possibly
//! torn state. The shell must not hold a
//! registry/engine guard across a `handle_line` call
//! or across connection teardown (`disconnect` /
//! drop), which acquires the same mutexes.
//!
//! Revocation ordering contract: final authorization
//! and source dispatch are separate steps, so an
//! action that has passed its final authorization
//! may still dispatch if a revocation lands after
//! that check. This slice therefore requires the
//! shell to serialize lifecycle operations (revoke /
//! disconnect / retire) with dispatch admission —
//! the proven case is the serialized one. Before
//! concurrent/live wiring claims immediate
//! revocation, it must define a single trusted
//! dispatch admission point ordered with revocation
//! (without holding these locks through callbacks).

use std::io::{self, BufRead, Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};

use ipc_proto::messages::{AgentAction, MouseButton};
use ipc_proto::types::{AgentNodeId, ObservedSnapshot, SnapshotEpochs, TabId};
use serde_json::{json, Value};

use crate::audit::{ApprovalSource, AuditOutcome};
use crate::capability::{
    CapabilityAction, CapabilityDecision, CapabilityEngine, CapabilityId, CapabilityRequest,
};
use crate::framing::NonceFramer;
use crate::identity::{IdentityRegistry, SessionId, TabOp};
use crate::policy::{PolicyDecision, PolicyEngine, RiskReason};

/// Hard cap on one newline-delimited JSON-RPC line.
pub const MAX_MCP_LINE_BYTES: usize = 64 * 1024;
/// Byte budget for one framed `page.observe` result.
pub const MAX_OBSERVE_BYTES: usize = 32 * 1024;
/// Byte cap on a `page.navigate` target URL.
pub const MAX_MCP_URL_BYTES: usize = 2048;
/// Byte cap on `page.type` text.
pub const MAX_MCP_TYPE_BYTES: usize = 4096;

const PROTOCOL_VERSION: &str = "2024-11-05";
const DENIED: &str = "denied";

/// Shell-side snapshot source. The server calls this
/// only after tab ownership + capability preflight
/// pass, and withholds the snapshot unless the
/// capability then authorizes `Read` against its
/// origin. The shell implements this over live tabs;
/// tests use synthetic snapshots. No real accounts
/// are reachable through this slice.
pub trait McpObserveSource {
    fn observe(&mut self, tab: TabId) -> Option<ObservedSnapshot>;
}

/// One authorized action handed to the shell for
/// dispatch at the exact epoch pair it was approved
/// against. The shell/renderer must recheck the
/// epochs at dispatch; `false` means not dispatched.
#[derive(Clone, PartialEq, Eq)]
pub enum McpAction {
    Navigate { url: String },
    Click { node: AgentNodeId },
    Type { node: AgentNodeId, text: String },
    Submit { node: AgentNodeId },
}

/// Redacted `Debug` (#183 Astra P3): a stray log of a
/// dispatch action must never expose the typed text or
/// the full navigation URL (query secrets included).
impl std::fmt::Debug for McpAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Navigate { .. } => f
                .debug_struct("Navigate")
                .field("url", &"[redacted]")
                .finish(),
            Self::Click { node } => f.debug_struct("Click").field("node", node).finish(),
            Self::Type { node, text } => f
                .debug_struct("Type")
                .field("node", node)
                .field("text", &format_args!("[redacted {} bytes]", text.len()))
                .finish(),
            Self::Submit { node } => f.debug_struct("Submit").field("node", node).finish(),
        }
    }
}

/// Shell-side action dispatch. Invoked only after
/// ownership, capability, epoch, origin, policy, and
/// any required confirmation all pass — never on a
/// denial, so a denied action has zero side-effect.
pub trait McpActionSource {
    fn perform(&mut self, tab: TabId, epochs: SnapshotEpochs, action: &McpAction) -> bool;
}

/// One operation-bound confirmation request, shown by
/// the shell to the human approver. Bound to the
/// exact action, tab, epoch pair, and node; an
/// approval cannot replay against a mutated page
/// (epoch revalidation runs after confirmation).
/// `summary` is the policy engine's sanitized wording
/// when policy required confirmation; page-authored
/// labels inside it are marked untrusted there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpConfirmationRequest {
    pub action: CapabilityAction,
    pub tab: TabId,
    pub epochs: SnapshotEpochs,
    pub node: Option<AgentNodeId>,
    pub summary: String,
    /// Every material destination with its kind,
    /// `page -> …; submit -> …; navigate -> …` as
    /// applicable, each sanitized (complete canonical
    /// origin + path, query/fragment redacted, never
    /// userinfo or typed text; only the path may
    /// truncate). Confirmation is never requested when
    /// a material destination cannot be displayed, so
    /// this is always `Some` on a live request; the
    /// shell must show it to the approver.
    pub destination: Option<String>,
    pub policy_reasons: Vec<RiskReason>,
    pub capability_confirmation: bool,
    pub policy_confirmation: bool,
}

type Confirmer = Box<dyn FnMut(&McpConfirmationRequest) -> bool>;
type Clock = Box<dyn FnMut() -> u64>;

/// One authenticated MCP connection: exactly one
/// session and one capability, both shell-issued,
/// plus the shell's policy engine for this session.
/// The registry and capability engine are the shell's
/// shared state (see module docs): every connection
/// of one browser authorizes against the same tabs,
/// sessions, and grants.
pub struct McpServer<S: McpObserveSource + McpActionSource> {
    registry: Arc<Mutex<IdentityRegistry>>,
    engine: Arc<Mutex<CapabilityEngine>>,
    policy: PolicyEngine,
    session: SessionId,
    capability: CapabilityId,
    source: S,
    confirmer: Confirmer,
    clock: Option<Clock>,
    initialized: bool,
}

impl<S: McpObserveSource + McpActionSource> McpServer<S> {
    /// Bind a connection over shell-owned registry and
    /// engine values (single-connection shell; the
    /// values are wrapped as shared state). Fails
    /// closed (`None`) if the session is not live;
    /// capability liveness is rechecked against shell
    /// time on every call. Confirmation defaults to
    /// deny-all. Until the shell installs a trusted
    /// revalidation clock (`set_clock` /
    /// `serve_stdio`), `page.observe` and every action
    /// fail closed — request-start time is never
    /// reused as fresh time.
    pub fn new(
        registry: IdentityRegistry,
        engine: CapabilityEngine,
        policy: PolicyEngine,
        session: SessionId,
        capability: CapabilityId,
        source: S,
    ) -> Option<Self> {
        Self::new_shared(
            Arc::new(Mutex::new(registry)),
            Arc::new(Mutex::new(engine)),
            policy,
            session,
            capability,
            source,
        )
    }

    /// Bind one connection of a multi-agent shell
    /// (#151): the registry and capability engine are
    /// shared with the shell's other connections, so
    /// tab ownership, session liveness, and grant
    /// revocation are one consistent state, never a
    /// per-connection copy. Fails closed (`None`) if
    /// the session is not live or the registry lock is
    /// poisoned.
    pub fn new_shared(
        registry: Arc<Mutex<IdentityRegistry>>,
        engine: Arc<Mutex<CapabilityEngine>>,
        policy: PolicyEngine,
        session: SessionId,
        capability: CapabilityId,
        source: S,
    ) -> Option<Self> {
        registry.lock().ok()?.session_agent(session)?;
        Some(Self {
            registry,
            engine,
            policy,
            session,
            capability,
            source,
            confirmer: Box::new(|_| false),
            clock: None,
            initialized: false,
        })
    }

    /// Shared-state guards. `None` (poisoned lock)
    /// fails closed at every call site: no
    /// authorization is ever decided against state a
    /// panicking holder may have torn. Guards are
    /// scoped to one decision and never held across a
    /// source or confirmer call. When both are held,
    /// the engine guard is taken before the registry
    /// guard (one lock order everywhere).
    fn registry_guard(&self) -> Option<MutexGuard<'_, IdentityRegistry>> {
        self.registry.lock().ok()
    }

    fn engine_guard(&self) -> Option<MutexGuard<'_, CapabilityEngine>> {
        self.engine.lock().ok()
    }

    fn tab_op_allowed(&self, tab: TabId, op: TabOp) -> bool {
        self.registry_guard()
            .is_some_and(|registry| registry.authorize_tab_op(self.session, tab, op))
    }

    fn session_read_tabs(&self, now_unix: u64) -> Option<Vec<TabId>> {
        let mut engine = self.engine_guard()?;
        let registry = self.registry_guard()?;
        engine.authorize_session_read_tabs(&registry, self.capability, self.session, now_unix)
    }

    fn read_preflight(&self, tab: TabId, now_unix: u64) -> Option<CapabilityDecision> {
        let mut engine = self.engine_guard()?;
        let registry = self.registry_guard()?;
        Some(engine.authorize_read_preflight(
            &registry,
            self.capability,
            self.session,
            tab,
            now_unix,
        ))
    }

    fn action_preflight(
        &self,
        action: CapabilityAction,
        tab: TabId,
        now_unix: u64,
    ) -> Option<CapabilityDecision> {
        let mut engine = self.engine_guard()?;
        let registry = self.registry_guard()?;
        Some(engine.authorize_action_preflight(
            &registry,
            self.capability,
            self.session,
            tab,
            action,
            now_unix,
        ))
    }

    fn authorize_capability(&self, request: CapabilityRequest<'_>) -> Option<CapabilityDecision> {
        let mut engine = self.engine_guard()?;
        let registry = self.registry_guard()?;
        Some(engine.authorize(&registry, self.capability, request))
    }

    /// Shell-only: install the human confirmation
    /// channel. Never reachable from MCP parameters;
    /// a client-supplied `confirmed` flag is rejected
    /// as an unexpected argument.
    pub fn set_confirmer(
        &mut self,
        confirmer: impl FnMut(&McpConfirmationRequest) -> bool + 'static,
    ) {
        self.confirmer = Box::new(confirmer);
    }

    /// Shell-only: install the trusted clock used to
    /// revalidate capability expiry immediately before
    /// dispatch / observe output, so a slow snapshot
    /// or confirmation cannot outlive the grant.
    pub fn set_clock(&mut self, clock: impl FnMut() -> u64 + 'static) {
        self.clock = Some(Box::new(clock));
    }

    /// Fresh trusted time for expiry revalidation,
    /// never earlier than the request-start floor (a
    /// clock step backwards cannot resurrect an expired
    /// grant). `None` when no clock is installed:
    /// callers must fail closed, never fall back to
    /// request-start time (#183 Astra P2).
    fn fresh_now(&mut self, floor: u64) -> Option<u64> {
        self.clock.as_mut().map(|clock| clock().max(floor))
    }

    /// Shell-only access to the trusted registry /
    /// engine / policy (issue tabs, revoke grants,
    /// reset the policy turn budget). Never reachable
    /// from MCP tool parameters. The registry/engine
    /// guards are the shared shell state: mutations
    /// are visible to every connection at once.
    /// `None` means the lock is poisoned (fail
    /// closed). Never hold a guard across a
    /// `handle_line` call.
    pub fn registry_mut(&mut self) -> Option<MutexGuard<'_, IdentityRegistry>> {
        self.registry_guard()
    }

    pub fn engine_mut(&mut self) -> Option<MutexGuard<'_, CapabilityEngine>> {
        self.engine_guard()
    }

    pub fn policy_mut(&mut self) -> &mut PolicyEngine {
        &mut self.policy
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
    /// denies. Idempotent; also run on stdio
    /// EOF/error and on drop.
    pub fn disconnect(&mut self) -> usize {
        // Poisoned locks fail closed without panicking
        // (this also runs from `Drop`): a poisoned
        // engine/registry authorizes nothing further
        // on any connection, so no grant can outlive
        // the teardown through another path.
        let revoked = self
            .engine_guard()
            .map(|mut engine| engine.revoke_session(self.session))
            .unwrap_or(0);
        if let Some(mut registry) = self.registry_guard() {
            registry.disconnect(self.session);
        }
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
                let Some(tab) = arg_tab(arguments) else {
                    return error_response(id, -32602, "invalid params");
                };
                self.page_observe(id, tab, now_unix)
            }
            "page.navigate" | "page.click" | "page.type" | "page.submit" => {
                let Some((tab, epochs, action)) = parse_action(name, arguments) else {
                    return error_response(id, -32602, "invalid params");
                };
                self.page_action(id, tab, epochs, action, now_unix)
            }
            // cookies.export, credentials.read,
            // javascript.eval, session.create/destroy,
            // and every unknown tool: one generic
            // denial, no existence oracle.
            _ => result_response(id, tool_error()),
        }
    }

    fn tabs_list(&mut self, id: Value, now_unix: u64) -> String {
        // Enumeration is restricted to the grant's tab
        // scope, not the session's whole tab set;
        // owned tabs are derived inside the engine.
        let Some(readable) = self.session_read_tabs(now_unix) else {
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
        // expired, stale-generation, out-of-scope,
        // ungranted-action, or confirmation-required
        // grant. Only the snapshot-bound origin check
        // waits until after the snapshot exists,
        // before output.
        if !self.tab_op_allowed(tab, TabOp::Read) {
            return result_response(id, tool_error());
        }
        // No trusted revalidation clock: fail closed
        // before invoking the source (#183 Astra P2).
        if self.clock.is_none() {
            return result_response(id, tool_error());
        }
        if self.read_preflight(tab, now_unix) != Some(CapabilityDecision::Allow) {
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
        // Revalidated against fresh shell time so a
        // slow snapshot cannot outlive the grant;
        // missing fresh time denies.
        let Some(fresh) = self.fresh_now(now_unix) else {
            return result_response(id, tool_error());
        };
        let decision = self.authorize_capability(CapabilityRequest {
            session: self.session,
            tab,
            action: CapabilityAction::Read,
            target: &observed.snapshot.url,
            now_unix: fresh,
            human_confirmed: false,
        });
        if decision != Some(CapabilityDecision::Allow) {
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

    /// Capability authorization for an action against
    /// every origin it affects: the main target plus
    /// effect destinations (form submission, link
    /// navigation). Returns the aggregate decision and
    /// the exact resolved effects authorized — the
    /// same effects the confirmation prompt is built
    /// from and that fresh effects must equal before
    /// dispatch (#183 Dot loop2 P2). `None` is a
    /// semantic denial (`page.submit` on a node with
    /// no form action, or an unresolvable effect
    /// destination). Every check is audited.
    fn authorize_action_origins(
        &mut self,
        tab: TabId,
        action: &ParsedAction,
        observed: &ObservedSnapshot,
        human_confirmed: bool,
        now_unix: u64,
    ) -> Option<(CapabilityDecision, Vec<(CapabilityAction, String)>)> {
        let effects = resolved_effects(action, observed)?;
        let main_target = match action {
            ParsedAction::Navigate { url } => url.as_str(),
            _ => observed.snapshot.url.as_str(),
        };
        // A poisoned shared-state lock is a semantic
        // denial (`None`): fail closed, zero dispatch.
        let mut decision = self.authorize_capability(CapabilityRequest {
            session: self.session,
            tab,
            action: action.capability_action(),
            target: main_target,
            now_unix,
            human_confirmed,
        })?;
        if matches!(decision, CapabilityDecision::Deny(_)) {
            return Some((decision, effects));
        }
        // Effect-based escalation: the grant must cover
        // what the action actually does, not only the
        // tool name it arrived under.
        for (effect_action, resolved) in &effects {
            let effect_decision = self.authorize_capability(CapabilityRequest {
                session: self.session,
                tab,
                action: *effect_action,
                target: resolved,
                now_unix,
                human_confirmed,
            })?;
            match effect_decision {
                CapabilityDecision::Deny(_) => return Some((effect_decision, effects)),
                CapabilityDecision::RequireConfirmation => {
                    decision = CapabilityDecision::RequireConfirmation;
                }
                CapabilityDecision::Allow => {}
            }
        }
        Some((decision, effects))
    }

    fn evaluate_policy(
        &mut self,
        epochs: SnapshotEpochs,
        action: &ParsedAction,
        observed: &ObservedSnapshot,
    ) -> PolicyDecision {
        match action {
            ParsedAction::Navigate { url } => {
                self.policy.evaluate_navigate(url, Some(&observed.snapshot))
            }
            ParsedAction::Click { node } | ParsedAction::Submit { node } => {
                self.policy.evaluate_action_epochs(
                    epochs,
                    &AgentAction::Click {
                        node_id: *node,
                        button: MouseButton::Left,
                    },
                    observed,
                )
            }
            ParsedAction::Type { node, text } => self.policy.evaluate_action_epochs(
                epochs,
                &AgentAction::TypeText {
                    node_id: *node,
                    text: text.clone(),
                    clear_first: true,
                    press_enter: false,
                },
                observed,
            ),
        }
    }

    fn page_action(
        &mut self,
        id: Value,
        tab: TabId,
        epochs: SnapshotEpochs,
        action: ParsedAction,
        now_unix: u64,
    ) -> String {
        let kind = action.kind();
        // Ownership + capability preflight first: a
        // foreign/missing tab or a revoked, expired,
        // stale-generation, out-of-scope, or
        // ungranted-action grant never invokes any
        // shell source. RequireConfirmation proceeds
        // to evaluation but never to dispatch without
        // the shell confirmer (below).
        if !self.tab_op_allowed(tab, TabOp::Control) {
            // Terminal denial audit (#183 Astra P3):
            // every action outcome is accounted, even
            // before capability preflight runs.
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        }
        // No trusted revalidation clock: an actionable
        // configuration without fresh time fails closed
        // before preflight, source, or confirmation —
        // delayed dispatch can never reuse request-start
        // time past expiry (#183 Astra P2).
        if self.clock.is_none() {
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        }
        let preflight = self.action_preflight(action.capability_action(), tab, now_unix);
        if matches!(preflight, Some(CapabilityDecision::Deny(_))) {
            return result_response(id, tool_error());
        }
        if preflight.is_none() {
            // Poisoned shared-state lock: terminal
            // denial audit, zero source invocation.
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        }
        let Some(observed) = self.source.observe(tab) else {
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        };
        // Epoch + content freshness: the action binds
        // the exact observed state; any mutation since
        // denies with zero side-effect.
        if !observed.content_valid || observed.epochs() != epochs {
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        }
        let Some((capability_decision, approved_effects)) =
            self.authorize_action_origins(tab, &action, &observed, false, now_unix)
        else {
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        };
        if matches!(capability_decision, CapabilityDecision::Deny(_)) {
            return result_response(id, tool_error());
        }
        let capability_confirmation =
            capability_decision == CapabilityDecision::RequireConfirmation;
        let policy_decision = self.evaluate_policy(epochs, &action, &observed);
        let policy_request = match policy_decision {
            PolicyDecision::AutoAllow => {
                if !capability_confirmation {
                    self.policy.record_audit(
                        ApprovalSource::AgentAutoAllow,
                        AuditOutcome::AutoAllowed,
                        kind,
                    );
                }
                None
            }
            PolicyDecision::HardDeny(_) => {
                // Confirmation can never override a
                // policy hard-deny (password field,
                // blocked origin, userinfo, budget...).
                self.policy.record_audit(
                    ApprovalSource::PolicyHardDeny,
                    AuditOutcome::Denied,
                    kind,
                );
                return result_response(id, tool_error());
            }
            PolicyDecision::RequireConfirmation(request) => Some(request),
        };
        let confirmed = if capability_confirmation || policy_request.is_some() {
            // Every material destination, with kinds,
            // must be displayable before a human is asked
            // (#183 Astra P2): an undisplayable origin
            // denies instead of confirming blind.
            let Some(destination) = confirmation_destination(&action, &observed, &approved_effects)
            else {
                self.policy.record_audit(
                    ApprovalSource::PolicyHardDeny,
                    AuditOutcome::Denied,
                    kind,
                );
                return result_response(id, tool_error());
            };
            let request = McpConfirmationRequest {
                action: action.capability_action(),
                tab,
                epochs,
                node: action.node(),
                summary: policy_request.as_ref().map_or_else(
                    || {
                        let node = action
                            .node()
                            .map_or_else(String::new, |node| format!(" node #{}", node.0));
                        let payload = match &action {
                            ParsedAction::Type { text, .. } => {
                                format!(" ({} bytes of text, not shown)", text.len())
                            }
                            _ => String::new(),
                        };
                        format!(
                            "MCP {kind} on tab {}{node} at epoch {}/{} -> {destination}{payload}",
                            tab.0, epochs.dom.0, epochs.layout.0,
                        )
                    },
                    // Policy wording plus the same complete
                    // destination list, so the summary alone
                    // never omits a material effect.
                    |request| format!("{} Destination(s): {destination}", request.summary),
                ),
                destination: Some(destination),
                policy_reasons: policy_request
                    .as_ref()
                    .map_or_else(Vec::new, |request| request.reasons.clone()),
                capability_confirmation,
                policy_confirmation: policy_request.is_some(),
            };
            if !(self.confirmer)(&request) {
                self.policy
                    .record_confirmation(AuditOutcome::Rejected, kind);
                return result_response(id, tool_error());
            }
            self.policy
                .record_confirmation(AuditOutcome::Approved, kind);
            // The policy approval is deliberately NOT
            // recorded yet (#150 Dot P2): recording it
            // before the freshness/final-authorization
            // checks below would leave a reusable
            // approval behind if this operation aborts.
            true
        } else {
            false
        };
        // Freshness revalidation immediately before
        // dispatch (#182 P3): re-observe, require the
        // identical epoch pair and valid content, and
        // re-authorize every affected origin against
        // fresh shell time. A mutation, origin change,
        // revocation, or expiry during confirmation
        // denies here with zero side-effect.
        let Some(fresh_observed) = self.source.observe(tab) else {
            // Approved-then-aborted must still record a
            // terminal denial (#183 Astra P3).
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        };
        // Full snapshot binding (#183 Astra P1): the
        // fresh snapshot must be identical to the one
        // capability/policy/confirmation decided on —
        // page URL, nodes, and sidecars included — so
        // a same-epoch origin or node-state change
        // cannot carry an auto-allow (or capability-
        // only confirmation) into a different context.
        if fresh_observed != observed {
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        }
        if !fresh_observed.content_valid || fresh_observed.epochs() != epochs {
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        }
        let Some(fresh) = self.fresh_now(now_unix) else {
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        };
        let Some((final_decision, fresh_effects)) =
            self.authorize_action_origins(tab, &action, &fresh_observed, confirmed, fresh)
        else {
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        };
        if final_decision != CapabilityDecision::Allow {
            return result_response(id, tool_error());
        }
        // The dispatched effects must be exactly the
        // effects that were authorized and shown to the
        // confirmer; a sidecar swap at the same epoch
        // denies (#183 Dot loop2 P2).
        if fresh_effects != approved_effects {
            self.policy
                .record_audit(ApprovalSource::PolicyHardDeny, AuditOutcome::Denied, kind);
            return result_response(id, tool_error());
        }
        if let Some(request) = &policy_request {
            // Only now, after every abortable check has
            // passed, record the single-use epoch+node
            // approval and consume it against the fresh
            // snapshot; discard it afterwards regardless
            // so no approval can survive this operation.
            self.policy
                .record_user_approval(request.approval_key.clone());
            let decision = self.evaluate_policy(epochs, &action, &fresh_observed);
            self.policy.discard_user_approval(&request.approval_key);
            if decision != PolicyDecision::AutoAllow {
                self.policy.record_audit(
                    ApprovalSource::PolicyHardDeny,
                    AuditOutcome::Denied,
                    kind,
                );
                return result_response(id, tool_error());
            }
        }
        if !self.source.perform(tab, epochs, &action.to_mcp_action()) {
            self.policy.record_audit(
                ApprovalSource::ChannelUnavailable,
                AuditOutcome::Denied,
                kind,
            );
            return result_response(id, tool_error());
        }
        let structured = json!({
            "ok": true,
            "action": kind,
            "tab_id": tab.0,
            "dom_epoch": epochs.dom.0,
            "layout_epoch": epochs.layout.0,
        });
        result_response(
            id,
            json!({
                "content": [{ "type": "text", "text": structured.to_string() }],
                "structuredContent": structured,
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
    /// `clock` is the shell's trusted time source and
    /// also drives pre-dispatch expiry revalidation.
    /// Teardown is guaranteed: `disconnect()` runs on
    /// EOF and on any transport error (#182 P3); a
    /// stalled peer is bounded by the shell's read
    /// timeout on the underlying pipe/socket plus the
    /// line cap, and drop also disconnects.
    pub fn serve_stdio<R: BufRead, W: Write>(
        &mut self,
        reader: R,
        writer: W,
        clock: impl FnMut() -> u64 + 'static,
    ) -> io::Result<usize> {
        self.clock = Some(Box::new(clock));
        let result = self.serve_loop(reader, writer);
        self.disconnect();
        result
    }

    fn serve_loop<R: BufRead, W: Write>(
        &mut self,
        mut reader: R,
        mut writer: W,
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
                    Ok(line) => {
                        // `serve_stdio` always installs the
                        // clock; if it were ever absent, judge
                        // expiry at end-of-time (fail closed),
                        // never at request-start time.
                        let now = self.fresh_now(0).unwrap_or(u64::MAX);
                        self.handle_line(line, now)
                    }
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

impl<S: McpObserveSource + McpActionSource> Drop for McpServer<S> {
    fn drop(&mut self) {
        // A dropped connection must not leave live
        // grants behind (#182 P3 teardown guarantee).
        self.disconnect();
    }
}

/// Strictly parsed action arguments. Every field is
/// bounded and typed; unexpected keys (identity,
/// confirmation flags, anything) fail parsing.
enum ParsedAction {
    Navigate { url: String },
    Click { node: AgentNodeId },
    Type { node: AgentNodeId, text: String },
    Submit { node: AgentNodeId },
}

impl ParsedAction {
    fn capability_action(&self) -> CapabilityAction {
        match self {
            Self::Navigate { .. } => CapabilityAction::Navigate,
            Self::Click { .. } => CapabilityAction::Click,
            Self::Type { .. } => CapabilityAction::Type,
            Self::Submit { .. } => CapabilityAction::Submit,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Navigate { .. } => "navigate",
            Self::Click { .. } => "click",
            Self::Type { .. } => "type",
            Self::Submit { .. } => "submit",
        }
    }

    fn node(&self) -> Option<AgentNodeId> {
        match self {
            Self::Navigate { .. } => None,
            Self::Click { node } | Self::Type { node, .. } | Self::Submit { node } => Some(*node),
        }
    }

    fn to_mcp_action(&self) -> McpAction {
        match self {
            Self::Navigate { url } => McpAction::Navigate { url: url.clone() },
            Self::Click { node } => McpAction::Click { node: *node },
            Self::Type { node, text } => McpAction::Type {
                node: *node,
                text: text.clone(),
            },
            Self::Submit { node } => McpAction::Submit { node: *node },
        }
    }
}

fn arg_tab(arguments: &serde_json::Map<String, Value>) -> Option<TabId> {
    arguments
        .get("tab_id")
        .and_then(Value::as_u64)
        .filter(|tab| *tab >= 1)
        .map(TabId)
}

fn arg_epochs(arguments: &serde_json::Map<String, Value>) -> Option<SnapshotEpochs> {
    Some(SnapshotEpochs {
        dom: ipc_proto::types::DomEpoch(arguments.get("dom_epoch")?.as_u64()?),
        layout: ipc_proto::types::LayoutPaintEpoch(arguments.get("layout_epoch")?.as_u64()?),
    })
}

fn arg_node(arguments: &serde_json::Map<String, Value>) -> Option<AgentNodeId> {
    let node = arguments.get("node_id")?.as_u64()?;
    if node == 0 {
        return None;
    }
    u32::try_from(node).ok().map(AgentNodeId)
}

fn parse_action(
    name: &str,
    arguments: &serde_json::Map<String, Value>,
) -> Option<(TabId, SnapshotEpochs, ParsedAction)> {
    let tab = arg_tab(arguments)?;
    let epochs = arg_epochs(arguments)?;
    let action = match name {
        "page.navigate" => {
            if arguments.len() != 4 {
                return None;
            }
            let url = arguments.get("url")?.as_str()?;
            if url.is_empty() || url.len() > MAX_MCP_URL_BYTES {
                return None;
            }
            ParsedAction::Navigate {
                url: url.to_string(),
            }
        }
        "page.click" | "page.submit" => {
            if arguments.len() != 4 {
                return None;
            }
            let node = arg_node(arguments)?;
            if name == "page.click" {
                ParsedAction::Click { node }
            } else {
                ParsedAction::Submit { node }
            }
        }
        "page.type" => {
            if arguments.len() != 5 {
                return None;
            }
            let node = arg_node(arguments)?;
            let text = arguments.get("text")?.as_str()?;
            if text.len() > MAX_MCP_TYPE_BYTES {
                return None;
            }
            ParsedAction::Type {
                node,
                text: text.to_string(),
            }
        }
        _ => return None,
    };
    Some((tab, epochs, action))
}

/// Resolve a page-authored destination (possibly
/// relative) against the snapshot URL for capability
/// origin authorization. Unresolvable denies.
fn resolve_destination(snapshot_url: &str, destination: &str) -> Option<String> {
    url::Url::parse(snapshot_url)
        .ok()?
        .join(destination)
        .ok()
        .map(|resolved| resolved.to_string())
}

/// Exact resolved effects of an action: form
/// submission and/or link navigation destinations
/// (sidecar first, node `href` fallback for links),
/// resolved against the page URL. This single source
/// feeds capability authorization, the confirmation
/// prompt, and the pre-dispatch equality check, so
/// they can never disagree (#183 Dot loop2 P2).
/// `None` denies: `page.submit` without a form
/// action, or an unresolvable destination.
fn resolved_effects(
    action: &ParsedAction,
    observed: &ObservedSnapshot,
) -> Option<Vec<(CapabilityAction, String)>> {
    let mut effects: Vec<(CapabilityAction, String)> = Vec::new();
    if let Some(node) = action.node() {
        let form_action = observed
            .form_actions
            .iter()
            .find(|(node_id, _)| *node_id == node)
            .map(|(_, target)| target.as_untrusted_str());
        match action {
            ParsedAction::Submit { .. } => {
                let target = form_action?;
                effects.push((CapabilityAction::Submit, target.to_string()));
            }
            ParsedAction::Click { .. } => {
                if let Some(target) = form_action {
                    effects.push((CapabilityAction::Submit, target.to_string()));
                }
                let link = observed
                    .link_destinations
                    .iter()
                    .find(|(node_id, _)| *node_id == node)
                    .map(|(_, target)| target.as_untrusted_str())
                    .or_else(|| {
                        observed
                            .snapshot
                            .nodes
                            .iter()
                            .find(|candidate| candidate.id == node)
                            .and_then(|candidate| candidate.href.as_ref())
                            .map(|href| href.as_untrusted_str())
                    });
                if let Some(target) = link {
                    effects.push((CapabilityAction::Navigate, target.to_string()));
                }
            }
            _ => {}
        }
    }
    let mut resolved = Vec::with_capacity(effects.len());
    for (effect_action, raw_target) in effects {
        resolved.push((
            effect_action,
            resolve_destination(&observed.snapshot.url, &raw_target)?,
        ));
    }
    Some(resolved)
}

/// Every material destination of an action for the
/// confirmation request, built from the same resolved
/// effects authorization used, each labeled with its
/// kind (#183 Astra P2): the navigate target, or the
/// page location plus every effect destination (form
/// submission and/or link navigation) — never only
/// the first effect. `None` when any material
/// destination cannot be displayed safely; the caller
/// denies instead of asking for blind confirmation.
/// Query and fragment are redacted, userinfo is never
/// shown, typed text is never included.
fn confirmation_destination(
    action: &ParsedAction,
    observed: &ObservedSnapshot,
    effects: &[(CapabilityAction, String)],
) -> Option<String> {
    let mut entries: Vec<(&str, &str)> = Vec::new();
    match action {
        ParsedAction::Navigate { url } => entries.push(("navigate", url.as_str())),
        _ => {
            entries.push(("page", observed.snapshot.url.as_str()));
            for (effect_action, target) in effects {
                let label = match effect_action {
                    CapabilityAction::Submit => "submit",
                    CapabilityAction::Navigate => "navigate",
                    CapabilityAction::Click => "click",
                    CapabilityAction::Type => "type",
                    CapabilityAction::Read => "read",
                };
                entries.push((label, target.as_str()));
            }
        }
    }
    let mut shown = Vec::with_capacity(entries.len());
    for (label, raw) in entries {
        shown.push(format!("{label} -> {}", sanitized_destination(raw)?));
    }
    Some(shown.join("; "))
}

/// One destination for display: the complete canonical
/// origin, always whole, plus the path truncated only
/// past 160 chars. An origin too long to display whole
/// (over the 512-char origin cap) is `None`, never a
/// truncated origin whose suffix the approver cannot
/// see (#183 Astra P2).
fn sanitized_destination(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    if origin.chars().count() > 512 {
        return None;
    }
    let path = url.path();
    let mut out = if path.chars().count() > 160 {
        format!("{origin}{}...", path.chars().take(160).collect::<String>())
    } else {
        format!("{origin}{path}")
    };
    if url.query().is_some() || url.fragment().is_some() {
        out.push_str("?[redacted]");
    }
    Some(out)
}

fn tools_list() -> Value {
    let epoch_props = json!({
        "tab_id": { "type": "integer", "minimum": 1 },
        "dom_epoch": { "type": "integer", "minimum": 0 },
        "layout_epoch": { "type": "integer", "minimum": 0 },
    });
    let mut navigate_props = epoch_props.clone();
    navigate_props["url"] = json!({ "type": "string", "maxLength": MAX_MCP_URL_BYTES });
    let mut node_props = epoch_props.clone();
    node_props["node_id"] = json!({ "type": "integer", "minimum": 1 });
    let mut type_props = node_props.clone();
    type_props["text"] = json!({ "type": "string", "maxLength": MAX_MCP_TYPE_BYTES });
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
            {
                "name": "page.navigate",
                "description": "Navigate one owned tab to a granted-origin URL, bound to the observed epoch pair.",
                "inputSchema": {
                    "type": "object",
                    "properties": navigate_props,
                    "required": ["tab_id", "dom_epoch", "layout_epoch", "url"],
                    "additionalProperties": false,
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": true },
            },
            {
                "name": "page.click",
                "description": "Click a node in one owned tab, bound to the observed epoch pair.",
                "inputSchema": {
                    "type": "object",
                    "properties": node_props,
                    "required": ["tab_id", "dom_epoch", "layout_epoch", "node_id"],
                    "additionalProperties": false,
                },
                "annotations": { "readOnlyHint": false },
            },
            {
                "name": "page.type",
                "description": "Replace a field's text in one owned tab (never password fields, never submits), bound to the observed epoch pair.",
                "inputSchema": {
                    "type": "object",
                    "properties": type_props,
                    "required": ["tab_id", "dom_epoch", "layout_epoch", "node_id", "text"],
                    "additionalProperties": false,
                },
                "annotations": { "readOnlyHint": false },
            },
            {
                "name": "page.submit",
                "description": "Submit a form via its submit control in one owned tab; always requires shell human confirmation, bound to the observed epoch pair.",
                "inputSchema": {
                    "type": "object",
                    "properties": node_props,
                    "required": ["tab_id", "dom_epoch", "layout_epoch", "node_id"],
                    "additionalProperties": false,
                },
                "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": true },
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
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::rc::Rc;

    use ipc_proto::types::{
        AgentNodeId, DomEpoch, LayoutPaintEpoch, Rect, SemanticNode, SemanticRole,
        SemanticSnapshot, TaintedText, VisibilityState,
    };

    use super::*;
    use crate::capability::{ApprovalMode, CapabilitySpec, TabScope};
    use crate::identity::AgentId;
    use crate::policy::SessionPolicy;

    const NOW: u64 = 1_700_000_000;

    #[derive(Default)]
    struct SyntheticSource {
        pages: HashMap<TabId, ObservedSnapshot>,
        observe_calls: Vec<TabId>,
        perform_calls: Vec<(TabId, SnapshotEpochs, McpAction)>,
        perform_result: bool,
        bump_epoch_after_observe: bool,
        swap_form_action_after_observe: bool,
        swap_url_after_observe: bool,
        disable_first_node_after_observe: bool,
        drop_page_after_observe: bool,
        mutate_after_observe: Option<fn(&mut ObservedSnapshot)>,
    }

    impl McpObserveSource for SyntheticSource {
        fn observe(&mut self, tab: TabId) -> Option<ObservedSnapshot> {
            self.observe_calls.push(tab);
            let page = self.pages.get(&tab).cloned();
            if self.bump_epoch_after_observe {
                self.bump_epoch_after_observe = false;
                if let Some(stored) = self.pages.get_mut(&tab) {
                    stored.snapshot.epoch = DomEpoch(stored.snapshot.epoch.0 + 1);
                }
            }
            if self.swap_url_after_observe {
                self.swap_url_after_observe = false;
                if let Some(stored) = self.pages.get_mut(&tab) {
                    stored.snapshot.url = "https://other.test/account".to_string();
                }
            }
            if self.disable_first_node_after_observe {
                self.disable_first_node_after_observe = false;
                if let Some(stored) = self.pages.get_mut(&tab) {
                    if let Some(node) = stored.snapshot.nodes.first_mut() {
                        node.disabled = true;
                    }
                }
            }
            if self.drop_page_after_observe {
                self.drop_page_after_observe = false;
                self.pages.remove(&tab);
            }
            if let Some(mutate) = self.mutate_after_observe.take() {
                if let Some(stored) = self.pages.get_mut(&tab) {
                    mutate(stored);
                }
            }
            if self.swap_form_action_after_observe {
                self.swap_form_action_after_observe = false;
                if let Some(stored) = self.pages.get_mut(&tab) {
                    stored.form_actions = vec![(
                        AgentNodeId(6),
                        TaintedText::from_untrusted(
                            "https://example.test/other-submit".to_string(),
                        ),
                    )];
                }
            }
            page
        }
    }

    impl McpActionSource for SyntheticSource {
        fn perform(&mut self, tab: TabId, epochs: SnapshotEpochs, action: &McpAction) -> bool {
            self.perform_calls.push((tab, epochs, action.clone()));
            self.perform_result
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
        let mut link = node(5, SemanticRole::Link, "Next", None);
        link.href = Some(TaintedText::from_untrusted(
            "https://example.test/next".to_string(),
        ));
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
                    node(
                        3,
                        SemanticRole::TextInput { is_password: false },
                        "Name",
                        None,
                    ),
                    node(4, SemanticRole::Button, "Pay now", None),
                    link,
                    node(6, SemanticRole::Button, "Send", None),
                ],
                has_opaque_canvas_or_webgl: false,
            },
            layout_epoch: LayoutPaintEpoch(1),
            content_valid: true,
            readonly_nodes: Vec::new(),
            form_actions: vec![(
                AgentNodeId(6),
                TaintedText::from_untrusted("https://example.test/submit".to_string()),
            )],
            form_post_bodies: Vec::new(),
            form_post_field_lens: Vec::new(),
            link_destinations: vec![(
                AgentNodeId(5),
                TaintedText::from_untrusted("https://example.test/next".to_string()),
            )],
        }
    }

    struct Fixture {
        server: McpServer<SyntheticSource>,
        agent: AgentId,
        own_tab: TabId,
        second_own_tab: TabId,
        foreign_tab: TabId,
        capability: CapabilityId,
    }

    fn fixture(approval: ApprovalMode) -> Fixture {
        fixture_with(
            approval,
            false,
            vec![CapabilityAction::Read],
            vec!["https://example.test".to_string()],
        )
    }

    fn fixture_scoped(approval: ApprovalMode, explicit_scope: bool) -> Fixture {
        fixture_with(
            approval,
            explicit_scope,
            vec![CapabilityAction::Read],
            vec!["https://example.test".to_string()],
        )
    }

    fn fixture_actions() -> Fixture {
        fixture_with(
            ApprovalMode::AutoAllow,
            false,
            vec![
                CapabilityAction::Read,
                CapabilityAction::Navigate,
                CapabilityAction::Click,
                CapabilityAction::Type,
                CapabilityAction::Submit,
            ],
            vec!["https://example.test".to_string()],
        )
    }

    fn fixture_with(
        approval: ApprovalMode,
        explicit_scope: bool,
        actions: Vec<CapabilityAction>,
        origins: Vec<String>,
    ) -> Fixture {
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
                    origins,
                    actions,
                    expires_at_unix: NOW + 3600,
                    approval,
                },
                NOW,
            )
            .expect("capability");
        let mut source = SyntheticSource {
            perform_result: true,
            ..SyntheticSource::default()
        };
        source
            .pages
            .insert(own_tab, snapshot("https://user:pass@example.test/account"));
        source
            .pages
            .insert(foreign_tab, snapshot("https://example.test/foreign-secret"));
        source
            .pages
            .insert(second_own_tab, snapshot("https://example.test/second"));
        let mut server = McpServer::new(
            registry,
            engine,
            PolicyEngine::new(SessionPolicy::default()),
            session,
            capability,
            source,
        )
        .expect("server");
        // Trusted revalidation clock is mandatory for
        // observe/actions (#183 Astra P2); fixtures
        // install one pinned at NOW unless a test
        // overrides or removes it.
        server.set_clock(|| NOW);
        Fixture {
            server,
            agent,
            own_tab,
            second_own_tab,
            foreign_tab,
            capability,
        }
    }

    fn rpc(server: &mut McpServer<SyntheticSource>, line: Value) -> Value {
        rpc_at(server, line, NOW)
    }

    fn rpc_at(server: &mut McpServer<SyntheticSource>, line: Value, now: u64) -> Value {
        let response = server
            .handle_line(&line.to_string(), now)
            .expect("response");
        serde_json::from_str(&response).expect("json response")
    }

    fn initialize(server: &mut McpServer<SyntheticSource>) {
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

    fn call(server: &mut McpServer<SyntheticSource>, name: &str, arguments: Value) -> Value {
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

    fn action_args(tab: TabId) -> Value {
        json!({ "tab_id": tab.0, "dom_epoch": 1, "layout_epoch": 1 })
    }

    fn with_node(mut args: Value, node: u32) -> Value {
        args["node_id"] = json!(node);
        args
    }

    #[test]
    fn mcp_tools_list_exposes_exactly_six_tools() {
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
        let tools = listed["result"]["tools"].as_array().expect("tools");
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("name"))
            .collect();
        assert_eq!(
            names,
            vec![
                "tabs.list",
                "page.observe",
                "page.navigate",
                "page.click",
                "page.type",
                "page.submit"
            ]
        );
        for tool in tools {
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        }
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[1]["annotations"]["readOnlyHint"], true);
        for tool in &tools[2..] {
            assert_eq!(tool["annotations"]["readOnlyHint"], false);
        }
        assert_eq!(tools[5]["annotations"]["destructiveHint"], true);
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
        let mut fx = fixture_actions();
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
        // A client can never confirm its own action.
        let mut args = with_node(action_args(fx.own_tab), 6);
        args["confirmed"] = json!(true);
        let response = call(&mut fx.server, "page.submit", args);
        assert_eq!(response["error"]["code"], -32602);
        assert!(fx.server.source_mut().perform_calls.is_empty());
        // The connection still sees only its own tabs.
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
        assert!(fx.server.source_mut().observe_calls.is_empty());
    }

    #[test]
    fn mcp_denied_and_unknown_tools_generic_denial() {
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let mut results = Vec::new();
        for name in [
            "cookies.export",
            "credentials.read",
            "javascript.eval",
            "session.create",
            "session.destroy",
            "tabs.create",
            "tabs.close",
            "nope",
        ] {
            let response = call(&mut fx.server, name, json!({}));
            assert_eq!(response["result"]["isError"], true, "{name}");
            results.push(response["result"].clone());
        }
        assert!(results.windows(2).all(|pair| pair[0] == pair[1]));
        assert!(fx.server.source_mut().perform_calls.is_empty());
        assert!(fx.server.source_mut().observe_calls.is_empty());
    }

    #[test]
    fn mcp_revoked_or_expired_capability_denies_list_and_observe() {
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        assert!(fx
            .server
            .engine_mut()
            .expect("engine lock")
            .revoke(fx.capability));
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
        assert!(fx.server.source_mut().observe_calls.is_empty());

        // Expiry is exclusive and judged by shell time;
        // the source is not invoked on expiry either.
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        let response = rpc_at(
            &mut fx.server,
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "tabs.list", "arguments": {} },
            }),
            NOW + 3600,
        );
        assert_eq!(response["result"]["isError"], true);
        let observed = rpc_at(
            &mut fx.server,
            json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": { "name": "page.observe",
                            "arguments": { "tab_id": fx.own_tab.0 } },
            }),
            NOW + 3600,
        );
        assert_eq!(observed["result"]["isError"], true);
        assert!(fx.server.source_mut().observe_calls.is_empty());
    }

    #[test]
    fn mcp_stale_generation_and_missing_read_deny_before_source() {
        // Stale generation (#182 P3 assert).
        let mut fx = fixture(ApprovalMode::AutoAllow);
        initialize(&mut fx.server);
        assert!(fx
            .server
            .engine_mut()
            .expect("engine lock")
            .revoke_agent_generation(fx.agent));
        assert_eq!(
            call(
                &mut fx.server,
                "page.observe",
                json!({ "tab_id": fx.own_tab.0 })
            )["result"]["isError"],
            true
        );
        assert!(fx.server.source_mut().observe_calls.is_empty());

        // Missing Read action (#182 P3 assert): a
        // navigate-only grant reads nothing.
        let mut fx = fixture_with(
            ApprovalMode::AutoAllow,
            false,
            vec![CapabilityAction::Navigate],
            vec!["https://example.test".to_string()],
        );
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
        assert!(fx.server.source_mut().observe_calls.is_empty());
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
        assert!(fx.server.source_mut().observe_calls.is_empty());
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
        assert!(fx.server.source_mut().observe_calls.is_empty());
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
        let mut fx = fixture_actions();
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
                "page.click",
                with_node(action_args(fx.own_tab), 1)
            )["result"]["isError"],
            true
        );
        assert!(fx.server.source_mut().perform_calls.is_empty());
        assert_eq!(fx.server.disconnect(), 0);
    }

    #[test]
    fn mcp_protocol_errors_and_strict_arguments() {
        let mut fx = fixture_actions();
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
        // Action argument strictness + bounds.
        let tab = fx.own_tab;
        let bad: Vec<(&str, Value)> = vec![
            ("page.click", json!({ "tab_id": tab.0, "node_id": 1 })),
            ("page.click", with_node(action_args(tab), 0)),
            (
                "page.click",
                json!({ "tab_id": tab.0, "dom_epoch": 1, "layout_epoch": 1,
                        "node_id": "1" }),
            ),
            (
                "page.navigate",
                json!({ "tab_id": tab.0, "dom_epoch": 1, "layout_epoch": 1,
                        "url": "" }),
            ),
            (
                "page.navigate",
                json!({ "tab_id": tab.0, "dom_epoch": 1, "layout_epoch": 1,
                        "url": format!("https://example.test/{}", "a".repeat(MAX_MCP_URL_BYTES)) }),
            ),
            (
                "page.type",
                json!({ "tab_id": tab.0, "dom_epoch": 1, "layout_epoch": 1,
                        "node_id": 3, "text": "a".repeat(MAX_MCP_TYPE_BYTES + 1) }),
            ),
            (
                "page.type",
                json!({ "tab_id": tab.0, "dom_epoch": 1, "layout_epoch": 1,
                        "node_id": 3, "text": "hi", "press_enter": true }),
            ),
        ];
        for (name, arguments) in bad {
            let response = call(&mut fx.server, name, arguments);
            assert_eq!(response["error"]["code"], -32602, "{name}");
        }
        assert!(fx.server.source_mut().perform_calls.is_empty());
        assert!(fx.server.source_mut().observe_calls.is_empty());
        let oversized = "x".repeat(MAX_MCP_LINE_BYTES + 1);
        let response = fx.server.handle_line(&oversized, NOW).expect("response");
        let response: Value = serde_json::from_str(&response).expect("json");
        assert_eq!(response["error"]["code"], -32600);
    }

    #[test]
    fn mcp_actions_allowed_paths_dispatch_exactly_once() {
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        // Navigate same-origin, click neutral button,
        // click same-origin link (Navigate effect),
        // type into a plain field: no confirmation.
        let confirmations = Rc::new(Cell::new(0usize));
        let counter = Rc::clone(&confirmations);
        fx.server.set_confirmer(move |_| {
            counter.set(counter.get() + 1);
            true
        });
        let mut nav = action_args(tab);
        nav["url"] = json!("https://example.test/other");
        let response = call(&mut fx.server, "page.navigate", nav);
        assert_eq!(response["result"]["isError"], false, "{response}");
        assert_eq!(
            response["result"]["structuredContent"]["action"],
            "navigate"
        );
        for (name, args) in [
            ("page.click", with_node(action_args(tab), 1)),
            ("page.click", with_node(action_args(tab), 5)),
        ] {
            let response = call(&mut fx.server, name, args);
            assert_eq!(response["result"]["isError"], false, "{response}");
        }
        let mut typing = with_node(action_args(tab), 3);
        typing["text"] = json!("hello");
        let response = call(&mut fx.server, "page.type", typing);
        assert_eq!(response["result"]["isError"], false, "{response}");
        assert_eq!(confirmations.get(), 0);
        let epochs = SnapshotEpochs {
            dom: DomEpoch(1),
            layout: LayoutPaintEpoch(1),
        };
        assert_eq!(
            fx.server.source_mut().perform_calls,
            vec![
                (
                    tab,
                    epochs,
                    McpAction::Navigate {
                        url: "https://example.test/other".to_string()
                    }
                ),
                (
                    tab,
                    epochs,
                    McpAction::Click {
                        node: AgentNodeId(1)
                    }
                ),
                (
                    tab,
                    epochs,
                    McpAction::Click {
                        node: AgentNodeId(5)
                    }
                ),
                (
                    tab,
                    epochs,
                    McpAction::Type {
                        node: AgentNodeId(3),
                        text: "hello".to_string()
                    }
                ),
            ]
        );
        // Audit: capability allows + policy auto-allows
        // are recorded, redacted.
        let capability_audit = fx.server.engine_mut().expect("engine lock").audit_records();
        assert!(capability_audit
            .iter()
            .any(|record| record.action_kind == "navigate"
                && record.decision == CapabilityDecision::Allow));
        let policy_audit = fx.server.policy_mut().audit_log().records();
        assert_eq!(
            policy_audit
                .iter()
                .filter(|record| record.outcome == AuditOutcome::AutoAllowed)
                .count(),
            4
        );
    }

    #[test]
    fn mcp_submit_always_confirms_and_approval_is_single_use() {
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        // Default confirmer denies: submit never runs.
        let response = call(
            &mut fx.server,
            "page.submit",
            with_node(action_args(tab), 6),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());
        // Shell confirmer approves once, then denies:
        // the first approval must not replay.
        let approvals = Rc::new(Cell::new(0usize));
        let seen: Rc<std::cell::RefCell<Vec<McpConfirmationRequest>>> =
            Rc::new(std::cell::RefCell::new(Vec::new()));
        let counter = Rc::clone(&approvals);
        let recorder = Rc::clone(&seen);
        fx.server.set_confirmer(move |request| {
            recorder.borrow_mut().push(request.clone());
            let count = counter.get() + 1;
            counter.set(count);
            count == 1
        });
        let response = call(
            &mut fx.server,
            "page.submit",
            with_node(action_args(tab), 6),
        );
        assert_eq!(response["result"]["isError"], false, "{response}");
        let response = call(
            &mut fx.server,
            "page.submit",
            with_node(action_args(tab), 6),
        );
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(fx.server.source_mut().perform_calls.len(), 1);
        assert_eq!(
            fx.server.source_mut().perform_calls[0].2,
            McpAction::Submit {
                node: AgentNodeId(6)
            }
        );
        // Confirmation was operation-bound.
        let seen = seen.borrow();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].action, CapabilityAction::Submit);
        assert_eq!(seen[0].tab, tab);
        assert_eq!(seen[0].node, Some(AgentNodeId(6)));
        assert_eq!(seen[0].epochs.dom, DomEpoch(1));
        assert!(seen[0].policy_confirmation);
        assert!(!seen[0].capability_confirmation);
        assert!(seen[0].policy_reasons.contains(&RiskReason::FormSubmission));
        assert_eq!(
            seen[0].destination.as_deref(),
            Some(
                "page -> https://example.test/account; \
                 submit -> https://example.test/submit"
            )
        );
        // Policy audit records reject/approve/reject.
        let outcomes: Vec<AuditOutcome> = fx
            .server
            .policy_mut()
            .audit_log()
            .records()
            .iter()
            .filter(|record| record.action_kind == "submit")
            .map(|record| record.outcome)
            .collect();
        assert_eq!(
            outcomes,
            vec![
                AuditOutcome::Rejected,
                AuditOutcome::Approved,
                AuditOutcome::Rejected
            ]
        );
    }

    #[test]
    fn mcp_action_denials_zero_side_effect_and_indistinguishable() {
        // Each case: fresh fixture, one denied action,
        // generic denial, perform never invoked.
        let denied = |fx: &mut Fixture, name: &str, args: Value| {
            initialize(&mut fx.server);
            let response = call(&mut fx.server, name, args);
            assert_eq!(response["result"]["isError"], true, "{name} {response}");
            assert_eq!(response["result"]["content"][0]["text"], DENIED);
            assert!(
                fx.server.source_mut().perform_calls.is_empty(),
                "{name} dispatched on denial"
            );
            response["result"].clone()
        };

        // Foreign and missing tabs: identical, and the
        // source is never even asked to observe.
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        let foreign = denied(
            &mut fx,
            "page.click",
            with_node(action_args(_foreign_tab), 1),
        );
        assert!(fx.server.source_mut().observe_calls.is_empty());
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        let missing = denied(
            &mut fx,
            "page.click",
            with_node(action_args(TabId(9999)), 1),
        );
        assert_eq!(foreign, missing);
        assert!(fx.server.source_mut().observe_calls.is_empty());

        // Revoked, expired, stale-generation, missing
        // action: preflight denies before any source.
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        assert!(fx
            .server
            .engine_mut()
            .expect("engine lock")
            .revoke(fx.capability));
        denied(&mut fx, "page.click", with_node(action_args(_own_tab), 1));
        assert!(fx.server.source_mut().observe_calls.is_empty());

        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        initialize(&mut fx.server);
        let response = rpc_at(
            &mut fx.server,
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "page.click",
                            "arguments": with_node(action_args(_own_tab), 1) },
            }),
            NOW + 3600,
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().observe_calls.is_empty());
        assert!(fx.server.source_mut().perform_calls.is_empty());

        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        assert!(fx
            .server
            .engine_mut()
            .expect("engine lock")
            .revoke_agent_generation(fx.agent));
        denied(&mut fx, "page.click", with_node(action_args(_own_tab), 1));
        assert!(fx.server.source_mut().observe_calls.is_empty());

        // Read-only grant cannot act.
        let mut fx = fixture(ApprovalMode::AutoAllow);
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        denied(&mut fx, "page.click", with_node(action_args(_own_tab), 1));
        assert!(fx.server.source_mut().observe_calls.is_empty());

        // Out-of-origin navigate target and
        // out-of-origin current page.
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        let mut nav = action_args(_own_tab);
        nav["url"] = json!("https://other.test/");
        denied(&mut fx, "page.navigate", nav);
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        fx.server
            .source_mut()
            .pages
            .insert(fx.own_tab, snapshot("https://other.test/account"));
        denied(&mut fx, "page.click", with_node(action_args(_own_tab), 1));

        // Non-http(s) and userinfo navigate targets.
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        let mut nav = action_args(_own_tab);
        nav["url"] = json!("file:///etc/passwd");
        denied(&mut fx, "page.navigate", nav);
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        let mut nav = action_args(_own_tab);
        nav["url"] = json!("https://user:pass@example.test/other");
        denied(&mut fx, "page.navigate", nav);

        // Stale DOM epoch and stale layout epoch.
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        let mut args = with_node(action_args(_own_tab), 1);
        args["dom_epoch"] = json!(99);
        denied(&mut fx, "page.click", args);
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        let mut args = with_node(action_args(_own_tab), 1);
        args["layout_epoch"] = json!(99);
        denied(&mut fx, "page.click", args);

        // Unknown node, password typing (policy hard
        // deny — confirmer approval cannot override),
        // submit on a non-form node.
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        denied(&mut fx, "page.click", with_node(action_args(_own_tab), 42));
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        fx.server.set_confirmer(|_| true);
        let mut typing = with_node(action_args(_own_tab), 2);
        typing["text"] = json!("hunter2");
        denied(&mut fx, "page.type", typing);
        let mut fx = fixture_actions();
        let _own_tab = fx.own_tab;
        let _foreign_tab = fx.foreign_tab;
        fx.server.set_confirmer(|_| true);
        denied(&mut fx, "page.submit", with_node(action_args(_own_tab), 1));
    }

    #[test]
    fn mcp_effect_escalation_click_cannot_bypass_submit_or_navigate_grants() {
        // Click-only grant: clicking the form control
        // needs Submit, clicking the link needs
        // Navigate — both deny even if the shell
        // confirmer would approve.
        let mut fx = fixture_with(
            ApprovalMode::AutoAllow,
            false,
            vec![CapabilityAction::Read, CapabilityAction::Click],
            vec!["https://example.test".to_string()],
        );
        initialize(&mut fx.server);
        fx.server.set_confirmer(|_| true);
        for node in [6, 5] {
            let response = call(
                &mut fx.server,
                "page.click",
                with_node(action_args(fx.own_tab), node),
            );
            assert_eq!(response["result"]["isError"], true, "node {node}");
        }
        assert!(fx.server.source_mut().perform_calls.is_empty());
        // A plain button click still works.
        let response = call(
            &mut fx.server,
            "page.click",
            with_node(action_args(fx.own_tab), 1),
        );
        assert_eq!(response["result"]["isError"], false);
        assert_eq!(fx.server.source_mut().perform_calls.len(), 1);
    }

    #[test]
    fn mcp_human_confirmation_grant_and_policy_risk_require_confirmer() {
        // Human-confirmation grant: deny-all default
        // blocks even a neutral click; shell approval
        // of the exact operation allows it.
        let mut fx = fixture_with(
            ApprovalMode::HumanConfirmationRequired,
            false,
            vec![CapabilityAction::Click],
            vec!["https://example.test".to_string()],
        );
        initialize(&mut fx.server);
        let response = call(
            &mut fx.server,
            "page.click",
            with_node(action_args(fx.own_tab), 1),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());
        fx.server.set_confirmer(|request| {
            request.capability_confirmation && !request.policy_confirmation
        });
        let response = call(
            &mut fx.server,
            "page.click",
            with_node(action_args(fx.own_tab), 1),
        );
        assert_eq!(response["result"]["isError"], false, "{response}");
        assert_eq!(fx.server.source_mut().perform_calls.len(), 1);

        // Policy risk: high-impact label click and
        // cross-origin navigate (origin granted, policy
        // still confirms) deny under deny-all.
        let mut fx = fixture_with(
            ApprovalMode::AutoAllow,
            false,
            vec![
                CapabilityAction::Navigate,
                CapabilityAction::Click,
                CapabilityAction::Type,
                CapabilityAction::Submit,
            ],
            vec![
                "https://example.test".to_string(),
                "https://other.test".to_string(),
            ],
        );
        initialize(&mut fx.server);
        let response = call(
            &mut fx.server,
            "page.click",
            with_node(action_args(fx.own_tab), 4),
        );
        assert_eq!(response["result"]["isError"], true);
        let mut nav = action_args(fx.own_tab);
        nav["url"] = json!("https://other.test/landing");
        let response = call(&mut fx.server, "page.navigate", nav);
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());
        // With shell approval both proceed.
        fx.server.set_confirmer(|_| true);
        let response = call(
            &mut fx.server,
            "page.click",
            with_node(action_args(fx.own_tab), 4),
        );
        assert_eq!(response["result"]["isError"], false, "{response}");
        let mut nav = action_args(fx.own_tab);
        nav["url"] = json!("https://other.test/landing");
        let response = call(&mut fx.server, "page.navigate", nav);
        assert_eq!(response["result"]["isError"], false, "{response}");
        assert_eq!(fx.server.source_mut().perform_calls.len(), 2);
    }

    #[test]
    fn mcp_freshness_revalidation_epoch_mutation_and_expiry_deny() {
        // Page mutates between evaluation and dispatch
        // (e.g. during confirmation): re-observe sees
        // a new epoch and denies, zero side-effect.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        fx.server.source_mut().bump_epoch_after_observe = true;
        let response = call(
            &mut fx.server,
            "page.click",
            with_node(action_args(fx.own_tab), 1),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());

        // Grant expires during confirmation: fresh
        // shell time revalidation denies even though
        // the confirmer approved.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        fx.server.set_confirmer(|_| true);
        fx.server.set_clock(|| NOW + 7200);
        let response = call(
            &mut fx.server,
            "page.submit",
            with_node(action_args(fx.own_tab), 6),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());
    }

    #[test]
    fn mcp_shell_dispatch_refusal_is_generic_denial() {
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        fx.server.source_mut().perform_result = false;
        let response = call(
            &mut fx.server,
            "page.click",
            with_node(action_args(fx.own_tab), 1),
        );
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(response["result"]["content"][0]["text"], DENIED);
    }

    #[test]
    fn mcp_aborted_approved_operation_leaves_no_reusable_approval() {
        // Dot #183 P2: approval is recorded only after
        // every abortable check, so an approved submit
        // that aborts on expiry revalidation leaves no
        // approval a later submit can consume silently.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        let clock = Rc::new(Cell::new(NOW + 7200));
        let clock_cell = Rc::clone(&clock);
        fx.server.set_clock(move || clock_cell.get());
        fx.server.set_confirmer(|_| true);
        let response = call(
            &mut fx.server,
            "page.submit",
            with_node(action_args(tab), 6),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());
        // Clock back inside the grant, confirmer now
        // denies: the retry must confirm afresh, not
        // replay the aborted operation's approval.
        clock.set(NOW);
        fx.server.set_confirmer(|_| false);
        let response = call(
            &mut fx.server,
            "page.submit",
            with_node(action_args(tab), 6),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());
        // Fresh approval still works exactly once.
        fx.server.set_confirmer(|_| true);
        let response = call(
            &mut fx.server,
            "page.submit",
            with_node(action_args(tab), 6),
        );
        assert_eq!(response["result"]["isError"], false, "{response}");
        assert_eq!(fx.server.source_mut().perform_calls.len(), 1);
    }

    #[test]
    fn mcp_capability_confirmation_carries_sanitized_destination() {
        // Dot #183 P2: capability-only confirmation
        // must say what is being approved — sanitized
        // destination, never query secrets or typed
        // text — and dispatch that same operation.
        let mut fx = fixture_with(
            ApprovalMode::HumanConfirmationRequired,
            false,
            vec![CapabilityAction::Navigate, CapabilityAction::Type],
            vec!["https://example.test".to_string()],
        );
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        let seen: Rc<std::cell::RefCell<Vec<McpConfirmationRequest>>> =
            Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorder = Rc::clone(&seen);
        fx.server.set_confirmer(move |request| {
            recorder.borrow_mut().push(request.clone());
            true
        });
        let mut nav = action_args(tab);
        nav["url"] = json!("https://example.test/landing?token=secret-value#frag");
        let response = call(&mut fx.server, "page.navigate", nav);
        assert_eq!(response["result"]["isError"], false, "{response}");
        let mut typing = with_node(action_args(tab), 3);
        typing["text"] = json!("s3cr3t-value");
        let response = call(&mut fx.server, "page.type", typing);
        assert_eq!(response["result"]["isError"], false, "{response}");
        let seen = seen.borrow();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].capability_confirmation);
        assert_eq!(
            seen[0].destination.as_deref(),
            Some("navigate -> https://example.test/landing?[redacted]")
        );
        assert!(seen[0].summary.contains("https://example.test/landing"));
        assert!(!seen[0].summary.contains("secret-value"));
        assert_eq!(
            seen[1].destination.as_deref(),
            Some("page -> https://example.test/account")
        );
        assert!(seen[1].summary.contains("12 bytes of text, not shown"));
        assert!(!seen[1].summary.contains("s3cr3t-value"));
        // Dispatch used the confirmed operations exactly.
        assert_eq!(
            fx.server.source_mut().perform_calls[0].2,
            McpAction::Navigate {
                url: "https://example.test/landing?token=secret-value#frag".to_string()
            }
        );
        assert_eq!(
            fx.server.source_mut().perform_calls[1].2,
            McpAction::Type {
                node: AgentNodeId(3),
                text: "s3cr3t-value".to_string()
            }
        );
    }

    #[test]
    fn mcp_confirmation_destination_uses_href_fallback_effect() {
        // Dot #183 loop2 P2: with no link sidecar, the
        // href fallback is the authorized effect, so it
        // is also the destination shown to the
        // confirmer — never the current page.
        let mut fx = fixture_with(
            ApprovalMode::HumanConfirmationRequired,
            false,
            vec![CapabilityAction::Click, CapabilityAction::Navigate],
            vec!["https://example.test".to_string()],
        );
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server
            .source_mut()
            .pages
            .get_mut(&tab)
            .expect("page")
            .link_destinations
            .clear();
        let seen: Rc<std::cell::RefCell<Vec<McpConfirmationRequest>>> =
            Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorder = Rc::clone(&seen);
        fx.server.set_confirmer(move |request| {
            recorder.borrow_mut().push(request.clone());
            true
        });
        let response = call(&mut fx.server, "page.click", with_node(action_args(tab), 5));
        assert_eq!(response["result"]["isError"], false, "{response}");
        let seen = seen.borrow();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].destination.as_deref(),
            Some(
                "page -> https://example.test/account; \
                 navigate -> https://example.test/next"
            )
        );
        assert!(seen[0].summary.contains("https://example.test/next"));
        assert_eq!(fx.server.source_mut().perform_calls.len(), 1);
    }

    #[test]
    fn mcp_fresh_effects_must_equal_approved_effects() {
        // Dot #183 loop2 P2: a form-action sidecar swap
        // at the same epoch between confirmation and
        // dispatch denies; the approved destination is
        // the only one that may be dispatched.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server.set_confirmer(|_| true);
        fx.server.source_mut().swap_form_action_after_observe = true;
        let response = call(
            &mut fx.server,
            "page.submit",
            with_node(action_args(tab), 6),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());
    }

    #[test]
    fn mcp_fresh_snapshot_must_equal_decided_snapshot() {
        // Astra #183 P1: same-epoch page-origin
        // change during an initially same-origin
        // (auto-allowed) navigation denies.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server.source_mut().swap_url_after_observe = true;
        let mut nav = action_args(tab);
        nav["url"] = json!("https://example.test/other");
        let response = call(&mut fx.server, "page.navigate", nav);
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());

        // Same-epoch node-state change after initial
        // auto-allow denies the click.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server.source_mut().disable_first_node_after_observe = true;
        let response = call(&mut fx.server, "page.click", with_node(action_args(tab), 1));
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());
    }

    #[test]
    fn mcp_terminal_denials_are_audited() {
        // Astra #183 P3: foreign-tab denial records
        // a redacted denial without invoking the source.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let response = call(
            &mut fx.server,
            "page.click",
            with_node(action_args(fx.foreign_tab), 1),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().observe_calls.is_empty());
        let audit = fx.server.policy_mut().audit_log().records();
        assert!(audit.iter().any(|record| {
            record.action_kind == "click" && record.outcome == AuditOutcome::Denied
        }));

        // Initial snapshot unavailable: denial record.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server.source_mut().pages.remove(&tab);
        let response = call(&mut fx.server, "page.click", with_node(action_args(tab), 1));
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());
        let audit = fx.server.policy_mut().audit_log().records();
        assert!(audit.iter().any(|record| {
            record.action_kind == "click" && record.outcome == AuditOutcome::Denied
        }));

        // Snapshot unavailable after approval: audit
        // shows approval then terminal denial, no
        // dispatch.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server.set_confirmer(|_| true);
        fx.server.source_mut().drop_page_after_observe = true;
        let response = call(
            &mut fx.server,
            "page.submit",
            with_node(action_args(tab), 6),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());
        let outcomes: Vec<AuditOutcome> = fx
            .server
            .policy_mut()
            .audit_log()
            .records()
            .iter()
            .filter(|record| record.action_kind == "submit")
            .map(|record| record.outcome)
            .collect();
        assert_eq!(outcomes, vec![AuditOutcome::Approved, AuditOutcome::Denied]);
    }

    #[test]
    fn mcp_same_epoch_context_change_denies_without_dispatch() {
        // Astra #183 P1: approval/auto-allow binds the
        // exact decided snapshot. Same epoch pair, any
        // policy-relevant change before dispatch denies
        // with zero perform() calls.

        // Capability-confirmed type: page origin swaps
        // to another granted origin after confirmation
        // for the first origin.
        let mut fx = fixture_with(
            ApprovalMode::HumanConfirmationRequired,
            false,
            vec![CapabilityAction::Type],
            vec![
                "https://example.test".to_string(),
                "https://other.test".to_string(),
            ],
        );
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server.set_confirmer(|_| true);
        fx.server.source_mut().mutate_after_observe = Some(|page| {
            page.snapshot.url = "https://other.test/account".to_string();
        });
        let mut typing = with_node(action_args(tab), 3);
        typing["text"] = json!("hello");
        let response = call(&mut fx.server, "page.type", typing);
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());

        // Ordinary input becomes a password input.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server.source_mut().mutate_after_observe = Some(|page| {
            page.snapshot.nodes[2].role = SemanticRole::TextInput { is_password: true };
        });
        let mut typing = with_node(action_args(tab), 3);
        typing["text"] = json!("hello");
        let response = call(&mut fx.server, "page.type", typing);
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());

        // Readonly sidecar appears for the typed node.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server.source_mut().mutate_after_observe = Some(|page| {
            page.readonly_nodes.push(AgentNodeId(3));
        });
        let mut typing = with_node(action_args(tab), 3);
        typing["text"] = json!("hello");
        let response = call(&mut fx.server, "page.type", typing);
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());

        // Actionability flips for the clicked node.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server.source_mut().mutate_after_observe = Some(|page| {
            page.snapshot.nodes[0].actionable = false;
        });
        let response = call(&mut fx.server, "page.click", with_node(action_args(tab), 1));
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());

        // Form destination unchanged, but the material
        // submission context (POST body size) changes
        // after confirmation.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server.set_confirmer(|_| true);
        fx.server.source_mut().mutate_after_observe = Some(|page| {
            page.form_post_bodies = vec![(AgentNodeId(6), 1_000_000)];
        });
        let response = call(
            &mut fx.server,
            "page.submit",
            with_node(action_args(tab), 6),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(fx.server.source_mut().perform_calls.is_empty());
    }

    #[test]
    fn mcp_missing_revalidation_clock_fails_closed() {
        // Astra #183 P2: no trusted clock means no
        // observe output and no dispatch — request-start
        // time is never reused as fresh time, so a
        // delayed dispatch cannot slip past expiry.
        let mut fx = fixture_actions();
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server.clock = None;
        let confirmations = Rc::new(Cell::new(0usize));
        let counter = Rc::clone(&confirmations);
        fx.server.set_confirmer(move |_| {
            counter.set(counter.get() + 1);
            true
        });
        let response = call(&mut fx.server, "page.observe", json!({ "tab_id": tab.0 }));
        assert_eq!(response["result"]["isError"], true);
        let response = call(&mut fx.server, "page.click", with_node(action_args(tab), 1));
        assert_eq!(response["result"]["isError"], true);
        let response = call(
            &mut fx.server,
            "page.submit",
            with_node(action_args(tab), 6),
        );
        assert_eq!(response["result"]["isError"], true);
        // Source and confirmer were never invoked.
        assert!(fx.server.source_mut().observe_calls.is_empty());
        assert!(fx.server.source_mut().perform_calls.is_empty());
        assert_eq!(confirmations.get(), 0);
        // Installing the clock restores normal service.
        fx.server.set_clock(|| NOW);
        let response = call(&mut fx.server, "page.click", with_node(action_args(tab), 1));
        assert_eq!(response["result"]["isError"], false, "{response}");
        assert_eq!(fx.server.source_mut().perform_calls.len(), 1);
    }

    #[test]
    fn mcp_confirmation_lists_every_material_effect() {
        // Astra #183 P2: a click that both submits a
        // form and navigates shows page + submit +
        // navigate destinations with kinds, redacted.
        let mut fx = fixture_with(
            ApprovalMode::HumanConfirmationRequired,
            false,
            vec![
                CapabilityAction::Click,
                CapabilityAction::Submit,
                CapabilityAction::Navigate,
            ],
            vec!["https://example.test".to_string()],
        );
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        fx.server
            .source_mut()
            .pages
            .get_mut(&tab)
            .expect("page")
            .link_destinations
            .push((
                AgentNodeId(6),
                TaintedText::from_untrusted(
                    "https://example.test/landing?token=secret-value".to_string(),
                ),
            ));
        let seen: Rc<std::cell::RefCell<Vec<McpConfirmationRequest>>> =
            Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorder = Rc::clone(&seen);
        fx.server.set_confirmer(move |request| {
            recorder.borrow_mut().push(request.clone());
            true
        });
        let response = call(&mut fx.server, "page.click", with_node(action_args(tab), 6));
        assert_eq!(response["result"]["isError"], false, "{response}");
        let seen = seen.borrow();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].destination.as_deref(),
            Some(
                "page -> https://example.test/account; \
                 submit -> https://example.test/submit; \
                 navigate -> https://example.test/landing?[redacted]"
            )
        );
        assert!(seen[0]
            .summary
            .contains("submit -> https://example.test/submit"));
        assert!(seen[0]
            .summary
            .contains("navigate -> https://example.test/landing"));
        assert!(!seen[0].summary.contains("secret-value"));
        assert_eq!(fx.server.source_mut().perform_calls.len(), 1);
    }

    #[test]
    fn mcp_confirmation_preserves_complete_long_origin() {
        // Astra #183 P2: a valid long hostname is shown
        // whole, suffix included; only the path
        // truncates, and the query stays redacted.
        let host = format!(
            "{}.{}.{}.example.test",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63)
        );
        let mut fx = fixture_with(
            ApprovalMode::HumanConfirmationRequired,
            false,
            vec![CapabilityAction::Navigate],
            vec![format!("https://{host}")],
        );
        initialize(&mut fx.server);
        let tab = fx.own_tab;
        let seen: Rc<std::cell::RefCell<Vec<McpConfirmationRequest>>> =
            Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorder = Rc::clone(&seen);
        fx.server.set_confirmer(move |request| {
            recorder.borrow_mut().push(request.clone());
            true
        });
        let mut nav = action_args(tab);
        nav["url"] = json!(format!(
            "https://{host}/{}?token=secret-value",
            "p".repeat(200)
        ));
        let response = call(&mut fx.server, "page.navigate", nav);
        assert_eq!(response["result"]["isError"], false, "{response}");
        let seen = seen.borrow();
        assert_eq!(seen.len(), 1);
        let destination = seen[0].destination.as_deref().expect("destination");
        assert!(
            destination.starts_with(&format!("navigate -> https://{host}/")),
            "{destination}"
        );
        assert!(destination.ends_with("...?[redacted]"), "{destination}");
        assert!(seen[0].summary.contains(&host));
        assert!(!seen[0].summary.contains("secret-value"));
        assert_eq!(fx.server.source_mut().perform_calls.len(), 1);
    }

    #[test]
    fn mcp_action_debug_is_redacted() {
        // Astra #183 P3: derived Debug must not leak
        // typed text or full navigation URLs.
        let typing = McpAction::Type {
            node: AgentNodeId(3),
            text: "s3cr3t-value".to_string(),
        };
        let shown = format!("{typing:?}");
        assert!(!shown.contains("s3cr3t-value"), "{shown}");
        assert!(shown.contains("redacted"), "{shown}");
        let navigate = McpAction::Navigate {
            url: "https://example.test/x?token=secret-value".to_string(),
        };
        let shown = format!("{navigate:?}");
        assert!(!shown.contains("secret-value"), "{shown}");
        assert!(!shown.contains("example.test"), "{shown}");
    }

    #[test]
    fn mcp_serve_stdio_roundtrip_and_eof_disconnects() {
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
        // EOF guaranteed teardown: grants revoked,
        // session disconnected, re-initialize cannot
        // resurrect authority.
        assert_eq!(fx.server.disconnect(), 0);
        initialize(&mut fx.server);
        assert_eq!(
            call(&mut fx.server, "tabs.list", json!({}))["result"]["isError"],
            true
        );
    }

    #[test]
    fn mcp_serve_stdio_transport_error_disconnects() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut fx = fixture(ApprovalMode::AutoAllow);
        let input = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
        );
        let result = fx
            .server
            .serve_stdio(Cursor::new(input.into_bytes()), FailingWriter, || NOW);
        assert!(result.is_err());
        // Error path also tore the connection down.
        assert_eq!(fx.server.disconnect(), 0);
        initialize(&mut fx.server);
        assert_eq!(
            call(&mut fx.server, "tabs.list", json!({}))["result"]["isError"],
            true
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

    #[test]
    fn mcp_shared_shell_state_two_connections_one_registry() {
        // #151 seam: two connections, one registry +
        // one capability engine. Cross-tab access is
        // denied against the shared state, and
        // revoking/disconnecting one agent is visible
        // to its connection immediately while the
        // other agent stays fully intact.
        let registry = Arc::new(Mutex::new(IdentityRegistry::new().expect("registry")));
        let engine = Arc::new(Mutex::new(CapabilityEngine::new().expect("engine")));
        let (agent_a, session_a, tab_a, agent_b, session_b, tab_b) = {
            let mut registry = registry.lock().expect("registry lock");
            let (agent_a, _) = registry.register_agent().expect("agent a");
            let (agent_b, _) = registry.register_agent().expect("agent b");
            let session_a = registry.connect(agent_a).expect("session a");
            let session_b = registry.connect(agent_b).expect("session b");
            let tab_a = registry.issue_tab(agent_a).expect("tab a");
            let tab_b = registry.issue_tab(agent_b).expect("tab b");
            (agent_a, session_a, tab_a, agent_b, session_b, tab_b)
        };
        let issue = |agent, session, tab| {
            // One lock order everywhere: engine, then
            // registry (matching McpServer).
            let mut engine = engine.lock().expect("engine lock");
            let registry = registry.lock().expect("registry lock");
            engine
                .issue(
                    &registry,
                    CapabilitySpec {
                        agent,
                        session,
                        tab_scope: TabScope::Tabs(vec![tab]),
                        origins: vec!["https://example.test".to_string()],
                        actions: vec![CapabilityAction::Read],
                        expires_at_unix: NOW + 3600,
                        approval: ApprovalMode::AutoAllow,
                    },
                    NOW,
                )
                .expect("capability")
        };
        let capability_a = issue(agent_a, session_a, tab_a);
        let capability_b = issue(agent_b, session_b, tab_b);
        let source = |own: TabId, foreign: TabId| {
            let mut source = SyntheticSource {
                perform_result: true,
                ..SyntheticSource::default()
            };
            source
                .pages
                .insert(own, snapshot("https://example.test/own"));
            source
                .pages
                .insert(foreign, snapshot("https://example.test/foreign"));
            source
        };
        let mut server_a = McpServer::new_shared(
            Arc::clone(&registry),
            Arc::clone(&engine),
            PolicyEngine::new(SessionPolicy::default()),
            session_a,
            capability_a,
            source(tab_a, tab_b),
        )
        .expect("server a");
        let mut server_b = McpServer::new_shared(
            Arc::clone(&registry),
            Arc::clone(&engine),
            PolicyEngine::new(SessionPolicy::default()),
            session_b,
            capability_b,
            source(tab_b, tab_a),
        )
        .expect("server b");
        server_a.set_clock(|| NOW);
        server_b.set_clock(|| NOW);
        initialize(&mut server_a);
        initialize(&mut server_b);
        // Each connection lists exactly its own tab.
        assert_eq!(
            call(&mut server_a, "tabs.list", json!({}))["result"]["structuredContent"],
            json!({ "tabs": [{ "tab_id": tab_a.0 }] })
        );
        assert_eq!(
            call(&mut server_b, "tabs.list", json!({}))["result"]["structuredContent"],
            json!({ "tabs": [{ "tab_id": tab_b.0 }] })
        );
        // Cross-observe denied both ways, source never
        // asked about the foreign tab.
        for (server, foreign) in [(&mut server_a, tab_b), (&mut server_b, tab_a)] {
            let response = call(server, "page.observe", json!({ "tab_id": foreign.0 }));
            assert_eq!(response["result"]["isError"], true);
            assert!(server.source_mut().observe_calls.is_empty());
        }
        // Revoking agent A's generation through the
        // shared engine kills A's read at once; B is
        // untouched.
        assert!(engine
            .lock()
            .expect("engine lock")
            .revoke_agent_generation(agent_a));
        let denied = call(&mut server_a, "page.observe", json!({ "tab_id": tab_a.0 }));
        assert_eq!(denied["result"]["isError"], true);
        let allowed = call(&mut server_b, "page.observe", json!({ "tab_id": tab_b.0 }));
        assert_eq!(allowed["result"]["isError"], false);
        // Disconnecting A (session + grants) likewise
        // leaves B fully intact.
        server_a.disconnect();
        let allowed = call(&mut server_b, "tabs.list", json!({}));
        assert_eq!(
            allowed["result"]["structuredContent"],
            json!({ "tabs": [{ "tab_id": tab_b.0 }] })
        );
        assert_eq!(
            registry
                .lock()
                .expect("registry lock")
                .session_agent(session_b),
            Some(agent_b)
        );
        // Poisoned shared state fails closed: generic
        // denial, source never asked, teardown does
        // not panic.
        let observe_calls_before = server_b.source_mut().observe_calls.len();
        let poisoned = Arc::clone(&engine);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().expect("engine lock");
            panic!("poison the engine lock");
        })
        .join();
        let denied = call(&mut server_b, "page.observe", json!({ "tab_id": tab_b.0 }));
        assert_eq!(denied["result"]["isError"], true);
        assert_eq!(
            server_b.source_mut().observe_calls.len(),
            observe_calls_before
        );
        let denied = call(&mut server_b, "tabs.list", json!({}));
        assert_eq!(denied["result"]["isError"], true);
        assert_eq!(server_b.disconnect(), 0);
        assert_eq!(
            registry
                .lock()
                .expect("registry lock")
                .session_agent(session_b),
            None
        );
    }
}
