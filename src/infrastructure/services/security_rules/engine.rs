//! Compile rules (with limits) and evaluate them against a request.
//!
//! ## Compile-time checks
//!
//! Every check that can run at load time does, so a bad rule fails once,
//! loudly, instead of on every request:
//!
//! - parser recursion depth ≤ [`MAX_RECURSION_DEPTH`];
//! - only `request.<field>` and `instance.version` may be read, and each
//!   `request` field needs its input declared in `inputs`;
//! - only stdlib functions and the helpers below may be called, and
//!   input-reading helpers need their input declared;
//! - the condition must read the request — a constant `when` (`true`,
//!   `1 == 1`, `instance.version != ""`) refuses the WHOLE bundle, because
//!   it can only come from a compromised key or a broken render step;
//! - `cel` is run inside `catch_unwind`, so a parser panic (cel-rust #473)
//!   is a compile failure for that one rule, not a crashed loader.
//!
//! ## Evaluation
//!
//! One `cel::Context` per request (only when rules are active), shared by
//! every rule. Each rule gets its own iteration budget
//! ([`MAX_ITERATIONS`]) and wall-clock deadline ([`EVAL_DEADLINE`]). An
//! error, a non-bool result, a tripped limit or a panic counts as **no
//! match**: a bug in one rule must not block every request on every
//! instance. The caller logs `security_rule.eval_error` for each.
//!
//! Evaluation is synchronous on the request task. The worst case is
//! bounded by `MAX_ACTIVE_RULES × EVAL_DEADLINE` and is only reachable
//! while an emergency is active.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use cel::common::ast::{EntryExpr, Expr};
use cel::{Context, Env, IdedExpr, Interrupt, RuntimeOptions, Value};
use serde::Serialize;

use super::bundle::{Bundle, BundleError, MAX_ACTIVE_RULES, Rule, RuleInput, RuleMode, RulePhase};
use super::request::{InputSet, RequestView, urldecode};
use super::version::{InstanceVersion, parse_affects};

pub const MAX_RECURSION_DEPTH: u16 = 32;
pub const MAX_ITERATIONS: u64 = 10_000;
#[cfg(not(test))]
pub const EVAL_DEADLINE: Duration = Duration::from_millis(2);
/// Unit tests run a debug build, ~1,800 at once, beside whatever else the
/// machine is doing. A 2 ms wall clock there measures the scheduler, not
/// the rule, and a tripped deadline is "no match" — so a matching-rule
/// assertion failed once under load with nothing wrong in the rule. No
/// test exercises the deadline itself.
#[cfg(test)]
pub const EVAL_DEADLINE: Duration = Duration::from_millis(250);

/// The shared CEL environment: stdlib plus runtime limits. Helpers are
/// bound per request because they close over the request view.
static ENV: LazyLock<Arc<Env>> = LazyLock::new(|| {
    let mut env = Env::stdlib();
    env.set_options(RuntimeOptions::default().with_max_iterations(MAX_ITERATIONS));
    Arc::new(env)
});

/// Helper functions rules may call, and the input each one needs (`None`
/// for pure string helpers).
const HELPERS: &[(&str, Option<RuleInput>)] = &[
    ("header", Some(RuleInput::Headers)),
    ("query", Some(RuleInput::Query)),
    ("dav_destination", Some(RuleInput::Headers)),
    ("urldecode", None),
    ("b64decode", None),
    ("lower", None),
];

/// Body helpers exist in the spec's v1.1. Named so the error says why.
const BODY_HELPERS: &[&str] = &["body", "body_bytes", "form", "json_body"];

/// `request.<field>` → the input that binds it.
fn request_field_input(field: &str) -> Option<RuleInput> {
    Some(match field {
        "method" => RuleInput::Method,
        "path" | "raw_path" => RuleInput::Path,
        "query" => RuleInput::Query,
        "headers" | "body_size" => RuleInput::Headers,
        "client_ip" => RuleInput::ClientIp,
        _ => return None,
    })
}

// ─── Keys, overrides, status ─────────────────────────────────────────────

/// `<feed>/<id>@<revision>`. The audit `reason` on a match.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, utoipa::ToSchema)]
pub struct RuleKey {
    pub feed: String,
    pub id: String,
    pub revision: u32,
}

impl RuleKey {
    /// `<feed>/<id>` — what the 403 body and metrics name.
    pub fn public_id(&self) -> String {
        format!("{}/{}", self.feed, self.id)
    }
}

impl fmt::Display for RuleKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}@{}", self.feed, self.id, self.revision)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OverrideState {
    Disabled,
    Log,
}

/// An admin override. Tied to a revision: when upstream changes the rule,
/// the override no longer applies and the rule is enforced again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleOverride {
    pub revision: u32,
    pub state: OverrideState,
}

/// Per-rule outcome of a load, kept for the admin panel and startup log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RuleStatus {
    /// Evaluated on every request in this mode.
    Active { mode: RuleMode },
    /// Disabled by an admin override for this revision.
    Disabled,
    /// An override names an older revision. The new revision is enforced
    /// until an admin reviews it — leaving a fixed rule off silently is
    /// the worse failure.
    NeedsReview {
        mode: RuleMode,
        override_revision: u32,
    },
    /// This instance's version is outside `affects`.
    NotAffected,
    /// The rule needs an engine feature this build doesn't have.
    Unsupported { reason: String },
    /// The rule failed to compile; the rest of the bundle still loads.
    CompileError { error: String },
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct RuleReport {
    pub key: RuleKey,
    pub title: String,
    pub affects: String,
    /// As the bundle wrote them: `{"cve": "…"}`, `{"ghsa": "…"}`, a URL.
    #[schema(value_type = Vec<Object>)]
    pub references: Vec<serde_json::Value>,
    pub declared_mode: RuleMode,
    #[serde(flatten)]
    pub status: RuleStatus,
}

// ─── Compiled rules ──────────────────────────────────────────────────────

pub struct CompiledRule {
    pub key: RuleKey,
    pub title: String,
    /// Mode after overrides.
    pub mode: RuleMode,
    inputs: InputSet,
    when: IdedExpr,
}

impl fmt::Debug for CompiledRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledRule")
            .field("key", &self.key)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

/// One feed's bundle after version filtering, compilation and overrides.
#[derive(Debug)]
pub struct CompiledBundle {
    pub feed: String,
    pub serial: u64,
    pub rules: Vec<CompiledRule>,
    pub reports: Vec<RuleReport>,
}

/// Compile one verified bundle for this instance.
///
/// Whole-bundle refusals (the caller keeps the previous set): more than
/// [`MAX_ACTIVE_RULES`] rules affect this version, or a rule's condition
/// is constant. Everything else is per-rule and reported.
pub fn compile_bundle(
    bundle: &Bundle,
    version: &InstanceVersion,
    overrides: &HashMap<String, RuleOverride>,
) -> Result<CompiledBundle, BundleError> {
    let mut rules = Vec::new();
    let mut reports = Vec::with_capacity(bundle.rules.len());
    let mut affected = 0usize;

    for rule in &bundle.rules {
        let key = RuleKey {
            feed: bundle.feed.clone(),
            id: rule.id.clone(),
            revision: rule.revision,
        };
        let report = |status| RuleReport {
            key: key.clone(),
            title: rule.title.clone(),
            affects: rule.affects.clone(),
            references: rule.references.clone(),
            declared_mode: rule.mode,
            status,
        };

        let range = match parse_affects(&rule.affects) {
            Ok(r) => r,
            Err(error) => {
                reports.push(report(RuleStatus::CompileError { error }));
                continue;
            }
        };
        if !version.is_affected(&range) {
            reports.push(report(RuleStatus::NotAffected));
            continue;
        }
        affected += 1;
        if affected > MAX_ACTIVE_RULES {
            return Err(BundleError::TooManyRules(affected));
        }

        if let Some(reason) = unsupported_reason(rule) {
            reports.push(report(RuleStatus::Unsupported { reason }));
            continue;
        }

        let compiled = match compile_condition(rule) {
            Ok(c) => c,
            Err(CompileError::Constant) => {
                return Err(BundleError::ConstantRule(key.to_string()));
            }
            Err(CompileError::Invalid(error)) => {
                reports.push(report(RuleStatus::CompileError { error }));
                continue;
            }
        };

        let (mode, status) = match overrides.get(&rule.id) {
            Some(o) if o.revision == rule.revision => match o.state {
                OverrideState::Disabled => {
                    reports.push(report(RuleStatus::Disabled));
                    continue;
                }
                OverrideState::Log => (
                    RuleMode::Log,
                    RuleStatus::Active {
                        mode: RuleMode::Log,
                    },
                ),
            },
            Some(o) => (
                rule.mode,
                RuleStatus::NeedsReview {
                    mode: rule.mode,
                    override_revision: o.revision,
                },
            ),
            None => (rule.mode, RuleStatus::Active { mode: rule.mode }),
        };
        reports.push(report(status));
        rules.push(CompiledRule {
            key,
            title: rule.title.clone(),
            mode,
            inputs: compiled.inputs,
            when: compiled.expr,
        });
    }

    Ok(CompiledBundle {
        feed: bundle.feed.clone(),
        serial: bundle.serial,
        rules,
        reports,
    })
}

fn unsupported_reason(rule: &Rule) -> Option<String> {
    if rule.phase != RulePhase::PreAuth {
        return Some("post_auth rules need a newer Enoiko".into());
    }
    if rule.inputs.contains(&RuleInput::Body) || rule.pre.is_some() {
        return Some("body rules need a newer Enoiko".into());
    }
    if rule.inputs.contains(&RuleInput::Caller) {
        return Some("caller-aware rules need a newer Enoiko".into());
    }
    None
}

enum CompileError {
    Constant,
    Invalid(String),
}

struct Compiled {
    expr: IdedExpr,
    inputs: InputSet,
}

fn compile_condition(rule: &Rule) -> Result<Compiled, CompileError> {
    let src = rule.when.as_str();
    let parsed = catch_unwind(AssertUnwindSafe(|| {
        ENV.parser()
            .max_recursion_depth(MAX_RECURSION_DEPTH)
            .parse(src)
    }))
    .map_err(|_| CompileError::Invalid("CEL parser panicked".into()))?
    .map_err(|e| CompileError::Invalid(format!("parse error: {e}")))?;

    let declared: HashSet<RuleInput> = rule.inputs.iter().copied().collect();

    for var in parsed.references().variables() {
        if var != "request" && var != "instance" {
            return Err(CompileError::Invalid(format!("unknown variable `{var}`")));
        }
    }

    let mut walk = Walk {
        declared: &declared,
        reads_request: false,
        errors: Vec::new(),
    };
    walk.expr(&parsed);
    if let Some(first) = walk.errors.into_iter().next() {
        return Err(CompileError::Invalid(first));
    }
    if !walk.reads_request {
        return Err(CompileError::Constant);
    }

    let mut inputs = InputSet::default();
    for i in &declared {
        inputs.insert(*i);
    }
    Ok(Compiled {
        expr: parsed,
        inputs,
    })
}

/// AST walk enforcing the field/function allowlists. `references()` only
/// reports `request`, not which fields are read, so field access needs
/// its own pass.
struct Walk<'a> {
    declared: &'a HashSet<RuleInput>,
    reads_request: bool,
    errors: Vec<String>,
}

impl Walk<'_> {
    fn require(&mut self, input: RuleInput, what: &str) {
        if !self.declared.contains(&input) {
            let name = serde_json::to_value(input)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            self.errors
                .push(format!("`{what}` needs `{name}` in `inputs`"));
        }
    }

    fn expr(&mut self, e: &IdedExpr) {
        match &e.expr {
            Expr::Select(sel) => {
                if let Expr::Ident(root) = &sel.operand.expr {
                    match root.as_str() {
                        "request" => {
                            match request_field_input(&sel.field) {
                                Some(input) => {
                                    self.require(input, &format!("request.{}", sel.field));
                                    self.reads_request = true;
                                }
                                None => self
                                    .errors
                                    .push(format!("unknown field `request.{}`", sel.field)),
                            }
                            return;
                        }
                        "instance" => {
                            if sel.field != "version" {
                                self.errors
                                    .push(format!("unknown field `instance.{}`", sel.field));
                            }
                            return;
                        }
                        _ => {}
                    }
                }
                self.expr(&sel.operand);
            }
            Expr::Ident(name) => {
                if name == "request" || name == "instance" {
                    self.errors.push(format!(
                        "`{name}` may only be read by field, e.g. `{name}.x`"
                    ));
                }
            }
            Expr::Call(call) => {
                self.function(&call.func_name);
                if let Some(t) = &call.target {
                    self.expr(t);
                }
                for a in &call.args {
                    self.expr(a);
                }
            }
            Expr::Comprehension(c) => {
                for part in [
                    &c.iter_range,
                    &c.accu_init,
                    &c.loop_cond,
                    &c.loop_step,
                    &c.result,
                ] {
                    self.expr(part);
                }
            }
            Expr::List(l) => l.elements.iter().for_each(|x| self.expr(x)),
            Expr::Map(m) => {
                for entry in &m.entries {
                    if let EntryExpr::MapEntry(me) = &entry.expr {
                        self.expr(&me.key);
                        self.expr(&me.value);
                    }
                }
            }
            Expr::Struct(_) => self.errors.push("struct literals are not allowed".into()),
            Expr::Literal(_) | Expr::Unspecified => {}
        }
    }

    fn function(&mut self, name: &str) {
        // Operators (`_&&_`, `!_`, `@in`, …) are never identifiers.
        if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
            return;
        }
        if let Some((_, input)) = HELPERS.iter().find(|(h, _)| *h == name) {
            if let Some(input) = input {
                self.require(*input, &format!("{name}()"));
                self.reads_request = true;
            }
            return;
        }
        if BODY_HELPERS.contains(&name) {
            self.errors.push(format!(
                "`{name}()` is a body helper; body rules need a newer Enoiko"
            ));
            return;
        }
        if ENV.function(name).is_none() {
            self.errors.push(format!("unknown function `{name}`"));
        }
    }
}

// ─── The active set ──────────────────────────────────────────────────────

/// Everything the middleware evaluates, across all feeds.
#[derive(Debug, Default)]
pub struct ActiveRuleSet {
    rules: Vec<CompiledRule>,
    inputs: InputSet,
    /// Per-feed `(feed, serial, reports)` for the admin panel.
    pub feeds: Vec<(String, u64, Vec<RuleReport>)>,
}

impl ActiveRuleSet {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_bundles(bundles: Vec<CompiledBundle>) -> Self {
        let mut set = Self::default();
        for b in bundles {
            for r in &b.rules {
                set.inputs = set.inputs.union(r.inputs);
            }
            set.rules.extend(b.rules);
            set.feeds.push((b.feed, b.serial, b.reports));
        }
        set
    }

    /// The hot-path check.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// The lowest release that retires every rule this set evaluates —
    /// what the admin banner tells the operator to upgrade to. `None` when
    /// nothing is active, or when an active rule's `affects` has no
    /// exclusive upper bound (see [`super::version::upgrade_target`]).
    pub fn upgrade_target(&self) -> Option<String> {
        let ranges: Vec<_> = self
            .feeds
            .iter()
            .flat_map(|(_, _, reports)| reports)
            .filter(|r| {
                matches!(
                    r.status,
                    RuleStatus::Active { .. } | RuleStatus::NeedsReview { .. }
                )
            })
            .filter_map(|r| parse_affects(&r.affects).ok())
            .collect();
        if ranges.is_empty() {
            return None;
        }
        super::version::upgrade_target(&ranges).map(|v| v.to_string())
    }

    pub fn rules(&self) -> &[CompiledRule] {
        &self.rules
    }

    /// Union of inputs declared by active rules — the only ones the
    /// middleware materialises.
    pub fn inputs(&self) -> InputSet {
        self.inputs
    }

    /// Evaluate every rule in order, stopping at the first `block` match.
    pub fn evaluate(&self, view: Arc<RequestView>) -> Evaluation<'_> {
        let mut out = Evaluation::default();
        if self.rules.is_empty() {
            return out;
        }
        let deadline = ResettableDeadline::new();
        let mut ctx = Context::with_env(Arc::clone(&ENV));
        ctx.set_interrupt(&deadline);
        bind_request(&mut ctx, &view, self.inputs);

        for rule in &self.rules {
            deadline.reset(EVAL_DEADLINE);
            let result = catch_unwind(AssertUnwindSafe(|| ctx.resolve(&rule.when)));
            match result {
                Ok(Ok(Value::Bool(true))) => match rule.mode {
                    RuleMode::Block => {
                        out.blocked_by = Some(rule);
                        return out;
                    }
                    RuleMode::Log => out.logged.push(rule),
                },
                Ok(Ok(Value::Bool(false))) => {}
                Ok(Ok(other)) => out.errors.push((
                    rule,
                    format!("condition returned {:?}, not a bool", other.type_of()),
                )),
                Ok(Err(e)) => {
                    let msg = if deadline.tripped() {
                        format!("deadline of {EVAL_DEADLINE:?} exceeded")
                    } else {
                        e.to_string()
                    };
                    out.errors.push((rule, msg));
                }
                Err(_) => out.errors.push((rule, "evaluation panicked".into())),
            }
        }
        out
    }
}

#[derive(Debug, Default)]
pub struct Evaluation<'a> {
    pub blocked_by: Option<&'a CompiledRule>,
    pub logged: Vec<&'a CompiledRule>,
    pub errors: Vec<(&'a CompiledRule, String)>,
}

/// One interrupt object shared by every rule in a request; re-armed before
/// each rule so each gets its own deadline.
struct ResettableDeadline {
    start: Instant,
    limit_nanos: AtomicU64,
}

impl ResettableDeadline {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            limit_nanos: AtomicU64::new(u64::MAX),
        }
    }

    fn elapsed_nanos(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn reset(&self, budget: Duration) {
        let budget = u64::try_from(budget.as_nanos()).unwrap_or(u64::MAX);
        self.limit_nanos.store(
            self.elapsed_nanos().saturating_add(budget),
            Ordering::Relaxed,
        );
    }

    fn tripped(&self) -> bool {
        self.elapsed_nanos() > self.limit_nanos.load(Ordering::Relaxed)
    }
}

impl Interrupt for ResettableDeadline {
    fn is_interrupted(&self) -> bool {
        self.tripped()
    }
}

fn bind_request(ctx: &mut Context<'_, '_>, view: &Arc<RequestView>, inputs: InputSet) {
    let mut req: HashMap<String, Value> = HashMap::new();
    if inputs.method {
        req.insert("method".into(), view.method.clone().into());
    }
    if inputs.path {
        req.insert("path".into(), view.path.clone().into());
        req.insert("raw_path".into(), view.raw_path.clone().into());
    }
    if inputs.query {
        req.insert("query".into(), multimap(&view.query));
    }
    if inputs.headers {
        req.insert("headers".into(), multimap(&view.headers));
        req.insert("body_size".into(), Value::Int(view.body_size));
    }
    if inputs.client_ip {
        req.insert("client_ip".into(), view.client_ip.clone().into());
    }
    ctx.add_variable_from_value("request", req);

    let mut instance: HashMap<String, Value> = HashMap::new();
    instance.insert("version".into(), env!("OXICLOUD_VERSION").into());
    ctx.add_variable_from_value("instance", instance);

    // `add_function` only fails on a clash with a stdlib overload; the
    // helper names are fixed and covered by `helpers_do_not_clash`.
    let v = Arc::clone(view);
    let _ = ctx.add_function("header", move |name: Arc<String>| {
        v.header(&name).to_string()
    });
    let v = Arc::clone(view);
    let _ = ctx.add_function("query", move |name: Arc<String>| {
        v.query_param(&name).to_string()
    });
    let v = Arc::clone(view);
    let _ = ctx.add_function("dav_destination", move || v.dav_destination());
    let _ = ctx.add_function("urldecode", |s: Arc<String>| urldecode(&s));
    let _ = ctx.add_function("b64decode", |s: Arc<String>| b64decode(&s));
    let _ = ctx.add_function("lower", |s: Arc<String>| s.to_lowercase());
}

fn multimap(m: &std::collections::BTreeMap<String, Vec<String>>) -> Value {
    let h: HashMap<String, Value> = m
        .iter()
        .map(|(k, v)| (k.clone(), Value::from(v.clone())))
        .collect();
    h.into()
}

/// Standard or URL-safe alphabet, padded or not. Invalid input → `""`.
fn b64decode(s: &str) -> String {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    let s = s.trim();
    [STANDARD, URL_SAFE, STANDARD_NO_PAD, URL_SAFE_NO_PAD]
        .iter()
        .find_map(|e| e.decode(s).ok())
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::services::security_rules::request::RequestView;
    use axum::http::{HeaderMap, Method, Uri};

    fn rule(id: &str, inputs: &[RuleInput], when: &str) -> Rule {
        Rule {
            id: id.into(),
            revision: 1,
            title: format!("title {id}"),
            references: vec![],
            affects: ">=0.0.1, <99.0.0".into(),
            mode: RuleMode::Block,
            inputs: inputs.to_vec(),
            phase: RulePhase::PreAuth,
            when: when.into(),
            pre: None,
        }
    }

    fn bundle(rules: Vec<Rule>) -> Bundle {
        Bundle {
            format: 1,
            feed: "test".into(),
            serial: 1,
            issued_at: "2026-11-27T00:00:00Z".into(),
            rules,
        }
    }

    fn release(v: &str) -> InstanceVersion {
        InstanceVersion::parse(v)
    }

    fn set(rules: Vec<Rule>) -> ActiveRuleSet {
        let b = compile_bundle(&bundle(rules), &release("1.0.0"), &HashMap::new()).unwrap();
        ActiveRuleSet::from_bundles(vec![b])
    }

    fn view(
        set: &ActiveRuleSet,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> Arc<RequestView> {
        let mut h = HeaderMap::new();
        for (k, v) in headers {
            h.append(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        let uri: Uri = uri.parse().unwrap();
        Arc::new(RequestView::build(
            set.inputs(),
            &Method::from_bytes(method.as_bytes()).unwrap(),
            &uri,
            &h,
            || "203.0.113.9".into(),
        ))
    }

    fn status_of(b: &CompiledBundle, id: &str) -> RuleStatus {
        b.reports
            .iter()
            .find(|r| r.key.id == id)
            .unwrap()
            .status
            .clone()
    }

    const SPEC_EXAMPLE: &str = r#"request.method == "MOVE" &&
        request.path.startsWith("/webdav/") &&
        urldecode(header("destination")).contains("/../")"#;

    #[test]
    fn spec_example_blocks_traversal_and_allows_neighbours() {
        let s = set(vec![rule(
            "GHSA-1",
            &[RuleInput::Method, RuleInput::Path, RuleInput::Headers],
            SPEC_EXAMPLE,
        )]);
        let bad = view(
            &s,
            "MOVE",
            "/webdav/alice/report.pdf",
            &[("destination", "/webdav/alice/%2e%2e/%2e%2e/etc/passwd")],
        );
        // urldecode(header) gives `/webdav/alice/../../etc/passwd`.
        assert_eq!(s.evaluate(bad).blocked_by.unwrap().key.id, "GHSA-1");

        let ok = view(
            &s,
            "MOVE",
            "/webdav/alice/report.pdf",
            &[("destination", "/webdav/alice/archive/report.pdf")],
        );
        let e = s.evaluate(ok);
        assert!(e.blocked_by.is_none() && e.errors.is_empty());
        let get = view(&s, "GET", "/webdav/alice/report.pdf", &[]);
        assert!(s.evaluate(get).blocked_by.is_none());
    }

    #[test]
    fn normalised_path_defeats_encoding_bypass() {
        let s = set(vec![rule(
            "R",
            &[RuleInput::Path],
            r#"request.path.startsWith("/api/admin/")"#,
        )]);
        for uri in [
            "/api/admin/x",
            "/api//admin/x",
            "/api/./admin/x",
            "/api/x/%2e%2e/admin/x",
        ] {
            assert!(
                s.evaluate(view(&s, "GET", uri, &[])).blocked_by.is_some(),
                "{uri}"
            );
        }
    }

    /// The banner names one version to upgrade to. A disabled rule no
    /// longer protects anything, so its range must not push the target up.
    #[test]
    fn upgrade_target_counts_only_rules_being_enforced() {
        let mut a = rule("A", &[RuleInput::Method], r#"request.method == "PUT""#);
        a.affects = ">=0.1.0, <1.2.0".into();
        let mut b = rule("B", &[RuleInput::Method], r#"request.method == "MOVE""#);
        b.affects = ">=0.1.0, <1.5.0".into();
        let both = set(vec![a.clone(), b.clone()]);
        assert_eq!(both.upgrade_target().as_deref(), Some("1.5.0"));

        let overrides = HashMap::from([(
            "B".to_string(),
            RuleOverride {
                revision: 1,
                state: OverrideState::Disabled,
            },
        )]);
        let compiled = compile_bundle(&bundle(vec![a, b]), &release("1.0.0"), &overrides).unwrap();
        let only_a = ActiveRuleSet::from_bundles(vec![compiled]);
        assert_eq!(only_a.upgrade_target().as_deref(), Some("1.2.0"));
        assert_eq!(ActiveRuleSet::empty().upgrade_target(), None);
    }

    #[test]
    fn duplicate_headers_cannot_hide_a_value() {
        let s = set(vec![rule(
            "R",
            &[RuleInput::Headers],
            r#"request.headers["x-evil"].exists(v, v == "1")"#,
        )]);
        let v = view(&s, "GET", "/", &[("x-evil", "0"), ("X-Evil", "1")]);
        let e = s.evaluate(v);
        let errors: Vec<&str> = e.errors.iter().map(|(_, m)| m.as_str()).collect();
        assert!(e.blocked_by.is_some(), "no block; eval errors: {errors:?}");
    }

    #[test]
    fn log_mode_matches_without_blocking_and_continues() {
        let mut log = rule("L", &[RuleInput::Method], r#"request.method == "GET""#);
        log.mode = RuleMode::Log;
        let block = rule("B", &[RuleInput::Path], r#"request.path == "/x""#);
        let s = set(vec![log, block]);
        let e = s.evaluate(view(&s, "GET", "/x", &[]));
        assert_eq!(e.logged.len(), 1);
        assert_eq!(e.blocked_by.unwrap().key.id, "B");
    }

    #[test]
    fn undeclared_inputs_fail_compilation() {
        // Reads `request.path` but only declares `method`.
        let b = compile_bundle(
            &bundle(vec![
                rule("a", &[RuleInput::Method], r#"request.path == "/""#),
                rule("b", &[RuleInput::Method], r#"header("x") == "y""#),
                rule("c", &[RuleInput::Method], r#"request.cookies == "y""#),
                rule(
                    "d",
                    &[RuleInput::Method],
                    r#"secret == 1 && request.method == "X""#,
                ),
                rule("e", &[RuleInput::Method], r#"nope(request.method)"#),
                rule("f", &[RuleInput::Method], r#"size(request) > 0"#),
                rule("ok", &[RuleInput::Method], r#"request.method == "X""#),
            ]),
            &release("1.0.0"),
            &HashMap::new(),
        )
        .unwrap();
        for id in ["a", "b", "c", "d", "e", "f"] {
            assert!(
                matches!(status_of(&b, id), RuleStatus::CompileError { .. }),
                "{id}: {:?}",
                status_of(&b, id)
            );
        }
        // One bad rule doesn't disable the others.
        assert_eq!(b.rules.len(), 1);
        assert_eq!(b.rules[0].key.id, "ok");
    }

    #[test]
    fn constant_condition_refuses_the_whole_bundle() {
        // A compromised signing key's cheapest attack: block everything.
        for when in [
            "true",
            "1 == 1",
            r#"instance.version != """#,
            r#"lower("A") == "a""#,
        ] {
            let err = compile_bundle(
                &bundle(vec![
                    rule("ok", &[RuleInput::Method], r#"request.method == "X""#),
                    rule("evil", &[RuleInput::Method], when),
                ]),
                &release("1.0.0"),
                &HashMap::new(),
            )
            .unwrap_err();
            assert_eq!(err.reason(), "constant_rule", "{when}");
        }
    }

    #[test]
    fn too_many_affected_rules_refuses_the_bundle_but_unaffected_ones_dont_count() {
        let many: Vec<Rule> = (0..=MAX_ACTIVE_RULES)
            .map(|i| {
                rule(
                    &format!("r{i}"),
                    &[RuleInput::Method],
                    r#"request.method == "X""#,
                )
            })
            .collect();
        let err =
            compile_bundle(&bundle(many.clone()), &release("1.0.0"), &HashMap::new()).unwrap_err();
        assert_eq!(err.reason(), "too_many_rules");
        // Same rules, but this version is past all of them.
        let b = compile_bundle(&bundle(many), &release("99.0.0"), &HashMap::new()).unwrap();
        assert!(b.rules.is_empty());
    }

    #[test]
    fn version_scoping_retires_rules_after_upgrade() {
        let mut r = rule("R", &[RuleInput::Method], r#"request.method == "X""#);
        r.affects = ">=0.4.0, <0.5.3".into();
        let fixed =
            compile_bundle(&bundle(vec![r.clone()]), &release("0.5.3"), &HashMap::new()).unwrap();
        assert!(fixed.rules.is_empty());
        assert_eq!(status_of(&fixed, "R"), RuleStatus::NotAffected);
        let vuln =
            compile_bundle(&bundle(vec![r.clone()]), &release("0.5.2"), &HashMap::new()).unwrap();
        assert_eq!(vuln.rules.len(), 1);
        // A dev build is affected by everything.
        let dev = compile_bundle(
            &bundle(vec![r]),
            &release("v0.6.0-3-gabc-dirty"),
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(dev.rules.len(), 1);
    }

    #[test]
    fn overrides_apply_only_to_their_revision() {
        let r = rule("R", &[RuleInput::Method], r#"request.method == "X""#);
        let mut ov = HashMap::new();
        ov.insert(
            "R".to_string(),
            RuleOverride {
                revision: 1,
                state: OverrideState::Disabled,
            },
        );
        let b = compile_bundle(&bundle(vec![r.clone()]), &release("1.0.0"), &ov).unwrap();
        assert!(b.rules.is_empty());
        assert_eq!(status_of(&b, "R"), RuleStatus::Disabled);

        ov.insert(
            "R".to_string(),
            RuleOverride {
                revision: 1,
                state: OverrideState::Log,
            },
        );
        let b = compile_bundle(&bundle(vec![r.clone()]), &release("1.0.0"), &ov).unwrap();
        assert_eq!(b.rules[0].mode, RuleMode::Log);

        // Upstream bumped the revision: the old override no longer applies
        // and the new revision is enforced until an admin reviews it.
        let mut r2 = r;
        r2.revision = 2;
        ov.insert(
            "R".to_string(),
            RuleOverride {
                revision: 1,
                state: OverrideState::Disabled,
            },
        );
        let b = compile_bundle(&bundle(vec![r2]), &release("1.0.0"), &ov).unwrap();
        assert_eq!(b.rules.len(), 1);
        assert_eq!(b.rules[0].mode, RuleMode::Block);
        assert!(matches!(
            status_of(&b, "R"),
            RuleStatus::NeedsReview {
                override_revision: 1,
                ..
            }
        ));
    }

    #[test]
    fn unsupported_phases_and_inputs_are_dropped_and_reported() {
        let mut post = rule("post", &[RuleInput::Method], r#"request.method == "X""#);
        post.phase = RulePhase::PostAuth;
        let body = rule(
            "body",
            &[RuleInput::Method, RuleInput::Body],
            r#"request.method == "X""#,
        );
        let helper = rule(
            "helper",
            &[RuleInput::Method],
            r#"request.method == "X" && body().contains("x")"#,
        );
        let b = compile_bundle(
            &bundle(vec![post, body, helper]),
            &release("1.0.0"),
            &HashMap::new(),
        )
        .unwrap();
        assert!(b.rules.is_empty());
        assert!(matches!(
            status_of(&b, "post"),
            RuleStatus::Unsupported { .. }
        ));
        assert!(matches!(
            status_of(&b, "body"),
            RuleStatus::Unsupported { .. }
        ));
        assert!(matches!(
            status_of(&b, "helper"),
            RuleStatus::CompileError { .. }
        ));
    }

    #[test]
    fn eval_errors_and_limits_fail_open() {
        let rules = vec![
            // Runtime error: indexing a header that isn't there. (CEL's
            // heterogeneous `==` is `false`, not an error, so a type mix
            // wouldn't exercise this path.)
            rule(
                "type",
                &[RuleInput::Headers],
                r#"request.headers["absent"][0] == "x""#,
            ),
            // Not a bool.
            rule("notbool", &[RuleInput::Method], "request.method"),
            // Iteration budget: 200×200 comprehension steps > 10k.
            rule(
                "loop",
                &[RuleInput::Method],
                r#"request.method == "GET" && [1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20].all(a,
                   [1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20].all(b,
                   [1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20].all(c,
                   [1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20].all(d, a > 0))))"#,
            ),
        ];
        let s = set(rules);
        let e = s.evaluate(view(&s, "GET", "/", &[]));
        assert!(e.blocked_by.is_none());
        let failed: HashSet<&str> = e.errors.iter().map(|(r, _)| r.key.id.as_str()).collect();
        assert_eq!(
            failed,
            HashSet::from(["type", "notbool", "loop"]),
            "{:?}",
            e.errors
        );
    }

    #[test]
    fn deep_nesting_is_rejected_at_compile() {
        let when = format!(
            r#"request.method == {}"X"{}"#,
            "(".repeat(40),
            ")".repeat(40)
        );
        let b = compile_bundle(
            &bundle(vec![rule("deep", &[RuleInput::Method], &when)]),
            &release("1.0.0"),
            &HashMap::new(),
        )
        .unwrap();
        assert!(matches!(
            status_of(&b, "deep"),
            RuleStatus::CompileError { .. }
        ));
    }

    #[test]
    fn helpers_work_and_do_not_clash() {
        let mut ctx = Context::with_env(Arc::clone(&ENV));
        for (name, _) in HELPERS {
            assert!(
                ctx.add_function(name, |s: Arc<String>| s.to_string())
                    .is_ok(),
                "{name} clashes with a stdlib overload"
            );
        }
        let s = set(vec![rule(
            "R",
            &[RuleInput::Query, RuleInput::Headers, RuleInput::ClientIp],
            r#"b64decode(query("t")) == "../x" && lower(header("x-a")) == "é" &&
               request.client_ip == "203.0.113.9" && "t" in request.query &&
               dav_destination() == "/etc""#,
        )]);
        let v = view(
            &s,
            "GET",
            "/?t=Li4veA",
            &[("x-a", "É"), ("destination", "http://h/a/../etc")],
        );
        let e = s.evaluate(v);
        assert!(e.blocked_by.is_some(), "{:?}", e.errors);
    }

    #[test]
    fn empty_set_is_empty() {
        let s = ActiveRuleSet::empty();
        assert!(s.is_empty());
        assert!(
            s.evaluate(Arc::new(RequestView::default()))
                .blocked_by
                .is_none()
        );
    }
}
