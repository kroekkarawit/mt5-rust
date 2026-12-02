//! Compiling a script, reading its meta/inputs contract, and running its calls with validated
//! decisions.

use std::sync::{Arc, Mutex};

use rhai::{CallFnOptions, Dynamic, Engine, Map, Scope, AST, INT};
use serde::{Deserialize, Serialize};
use serde_json::Value as J;
use sha2::{Digest, Sha256};

use crate::engine::{from_json, number, sandbox, to_json, Ctx, Shared};
use crate::limits::*;
use crate::{Bars, ScriptError, Timeframe};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn dir(self) -> i8 {
        match self {
            Side::Buy => 1,
            Side::Sell => -1,
        }
    }
}

/// The EA's open position, as the host knows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Position {
    pub side: Side,
    pub entry: f64,
    pub sl: Option<f64>,
    pub tp: Option<f64>,
    /// open time, unix ms (broker clock)
    pub opened_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Symbol {
    pub name: String,
    pub digits: u32,
    pub point: f64,
}

/// What the script sees in one call. `closed` = how many of `bars` (from the start) are closed;
/// later ones are ignored, so a backtest can pass the whole history without lookahead. The
/// script sees the newest `meta.history` of the closed bars, live and in backtests alike.
#[derive(Debug, Clone)]
pub struct Snapshot<'a> {
    pub bars: &'a Bars,
    pub closed: usize,
    /// time of the tick being handled, unix ms (broker clock)
    pub now_ms: i64,
    pub bid: f64,
    pub ask: f64,
    pub position: Option<Position>,
    pub equity: f64,
    /// the host would accept an entry now (flat, no cooldown / daily lock); scripts use it to
    /// keep "first signal only" memory the way the MQL5 original did
    pub can_open: bool,
}

/// A validated decision. The host still applies its own rules (volume, daily loss, spread,
/// stop level, rounding to digits) before sending anything.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Decision {
    None,
    /// Market entry with a mandatory stop loss; the host chooses the volume.
    Open {
        side: Side,
        sl: f64,
        tp: Option<f64>,
    },
    Close,
    Modify {
        sl: Option<f64>,
        tp: Option<f64>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub name: String,
    pub version: String,
    pub author: Option<String>,
    pub description: Option<String>,
    pub timeframe: Timeframe,
    /// symbols the script was made for (empty = any)
    pub symbols: Vec<String>,
    /// closed bars of history the script wants (a hint for how much the runner loads)
    pub history: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum InputKind {
    Int {
        default: i64,
        min: Option<i64>,
        max: Option<i64>,
        step: Option<i64>,
    },
    Float {
        default: f64,
        min: Option<f64>,
        max: Option<f64>,
        step: Option<f64>,
    },
    Bool {
        default: bool,
    },
    Enum {
        default: String,
        options: Vec<String>,
    },
}

/// One user setting, in the order the script declares them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputSpec {
    pub name: String,
    pub label: String,
    pub help: Option<String>,
    #[serde(flatten)]
    pub kind: InputKind,
}

/// A compiled, contract-checked script. Cheap to clone and to instantiate many times.
#[derive(Clone)]
pub struct Script {
    ast: Arc<AST>,
    pub meta: Meta,
    pub inputs: Vec<InputSpec>,
    /// hex SHA-256 of the exact source, to pin the reviewed file
    pub sha256: String,
    pub has_manage: bool,
}

pub(crate) fn sha256_hex(src: &str) -> String {
    Sha256::digest(src.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Characters that make code read differently from how it runs ("Trojan Source"), and
/// control characters other than tab / newline.
pub(crate) fn hidden_chars(src: &str) -> Option<(usize, char)> {
    src.lines().enumerate().find_map(|(i, l)| {
        l.chars()
            .find(|&c| (c.is_control() && c != '\t' && c != '\r') || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200B}'..='\u{200F}' | '\u{2028}' | '\u{2029}' | '\u{FEFF}'))
            .map(|c| (i + 1, c))
    })
}

fn invalid(m: impl Into<String>) -> ScriptError {
    ScriptError::Invalid(m.into())
}

fn err_text(e: &rhai::EvalAltResult) -> String {
    match e {
        // only the wall-clock check in `on_progress` terminates a call
        rhai::EvalAltResult::ErrorTerminated(..) => {
            format!("time limit of {MAX_CALL_MS} ms exceeded")
        }
        _ => e.to_string(),
    }
}

/// Parse + structural checks shared by [`Script::compile`] and [`crate::check`].
pub(crate) fn parse(src: &str) -> Result<(AST, bool), ScriptError> {
    if src.len() > MAX_SOURCE_BYTES {
        return Err(invalid(format!(
            "source is {} bytes, the limit is {MAX_SOURCE_BYTES}",
            src.len()
        )));
    }
    if let Some((line, c)) = hidden_chars(src) {
        return Err(invalid(format!(
            "line {line}: hidden or control character U+{:04X}",
            c as u32
        )));
    }
    let sh = Shared::new();
    let e = sandbox(&sh);
    let mut ast = e
        .compile(src)
        .map_err(|e| invalid(format!("syntax: {e}")))?;
    if has_top_level_code(&ast) {
        return Err(invalid(
            "only `fn` definitions are allowed at the top level (put constants inside functions)",
        ));
    }
    ast.clear_statements();
    let arity = |name: &str| {
        ast.iter_functions()
            .filter(|f| f.name == name)
            .map(|f| f.params.len())
            .collect::<Vec<_>>()
    };
    for (name, n) in [("meta", 0), ("inputs", 0), ("on_bar", 1)] {
        if !arity(name).contains(&n) {
            return Err(invalid(format!(
                "missing required function `fn {name}({})`",
                if n == 1 { "ctx" } else { "" }
            )));
        }
    }
    let manage = arity("manage");
    if !manage.is_empty() && !manage.contains(&1) {
        return Err(invalid(
            "`manage` must take exactly one parameter: `fn manage(ctx)`",
        ));
    }
    Ok((ast, manage.contains(&1)))
}

// Top-level statements would run on every call; detect them by running only the statements
// and aborting at the first operation, so nothing of them ever executes.
fn has_top_level_code(ast: &AST) -> bool {
    let mut e = Engine::new_raw();
    e.on_progress(|_| Some(Dynamic::UNIT));
    let stmts = ast.clone_statements_only();
    e.run_ast(&stmts).is_err()
}

impl Script {
    pub fn compile(src: &str) -> Result<Script, ScriptError> {
        let (ast, has_manage) = parse(src)?;
        let ast = Arc::new(ast);
        let sh = Shared::new();
        let e = sandbox(&sh);
        let meta = parse_meta(&call0(&e, &sh, &ast, "meta")?)?;
        let inputs = parse_inputs(&call0(&e, &sh, &ast, "inputs")?)?;
        Ok(Script {
            ast,
            meta,
            inputs,
            sha256: sha256_hex(src),
            has_manage,
        })
    }

    /// Default value of every input, as JSON.
    pub fn default_inputs(&self) -> serde_json::Map<String, J> {
        self.inputs
            .iter()
            .map(|i| (i.name.clone(), default_json(&i.kind)))
            .collect()
    }

    /// An instance with the user's input values (missing ones take their defaults).
    pub fn instantiate(
        &self,
        values: &serde_json::Map<String, J>,
        symbol: Symbol,
    ) -> Result<Instance, ScriptError> {
        let resolved = resolve_inputs(&self.inputs, values)?;
        let mut m = Map::new();
        for (k, v) in &resolved {
            m.insert(
                k.as_str().into(),
                from_json(v, 0).map_err(ScriptError::Inputs)?,
            );
        }
        let sh = Shared::new();
        Ok(Instance {
            engine: sandbox(&sh),
            sh,
            ast: self.ast.clone(),
            tf: self.meta.timeframe,
            has_manage: self.has_manage,
            inputs: Arc::new(m),
            resolved,
            state: Arc::new(Mutex::new(Map::new())),
            sym: Arc::new(symbol),
            window: self.meta.history,
            last_entry_bar: None,
        })
    }
}

fn call0(e: &Engine, sh: &Shared, ast: &AST, f: &'static str) -> Result<Dynamic, ScriptError> {
    sh.begin_call();
    e.call_fn_with_options::<Dynamic>(
        CallFnOptions::new().eval_ast(false),
        &mut Scope::new(),
        ast,
        f,
        (),
    )
    .map_err(|x| ScriptError::Runtime {
        func: f,
        msg: err_text(&x),
    })
}

fn as_map(v: &Dynamic, what: &str) -> Result<Map, ScriptError> {
    v.clone().try_cast::<Map>().ok_or_else(|| {
        invalid(format!(
            "{what} must be a map `#{{...}}`, found {}",
            v.type_name()
        ))
    })
}

fn get_str(m: &Map, k: &str, what: &str, max: usize) -> Result<Option<String>, ScriptError> {
    match m.get(k) {
        None => Ok(None),
        Some(v) if v.is_unit() => Ok(None),
        Some(v) => {
            let s = v
                .clone()
                .into_string()
                .map_err(|t| invalid(format!("{what}.{k} must be a string, found {t}")))?;
            if s.chars().count() > max {
                return Err(invalid(format!(
                    "{what}.{k} is longer than {max} characters"
                )));
            }
            Ok(Some(s))
        }
    }
}

fn known_keys(m: &Map, allowed: &[&str], what: &str) -> Result<(), ScriptError> {
    match m.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(invalid(format!(
            "unknown key `{k}` in {what} (allowed: {})",
            allowed.join(", ")
        ))),
        None => Ok(()),
    }
}

fn parse_meta(v: &Dynamic) -> Result<Meta, ScriptError> {
    let m = as_map(v, "meta()")?;
    known_keys(
        &m,
        &[
            "name",
            "version",
            "author",
            "description",
            "timeframe",
            "symbols",
            "history",
        ],
        "meta()",
    )?;
    let name = get_str(&m, "name", "meta", 64)?
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("meta.name is required"))?;
    let version = get_str(&m, "version", "meta", 32)?
        .ok_or_else(|| invalid("meta.version is required (a string like \"1.0\")"))?;
    let tf = get_str(&m, "timeframe", "meta", 8)?
        .ok_or_else(|| invalid("meta.timeframe is required"))?;
    let timeframe = Timeframe::parse(&tf).ok_or_else(|| {
        invalid(format!(
            "meta.timeframe {tf:?} is not one of M1, M5, M15, M30, H1, H4, D1"
        ))
    })?;
    let symbols = match m.get("symbols") {
        None => vec![],
        Some(v) => {
            let a = v
                .clone()
                .try_cast::<rhai::Array>()
                .ok_or_else(|| invalid("meta.symbols must be an array of strings"))?;
            if a.len() > 50 {
                return Err(invalid("meta.symbols has more than 50 entries"));
            }
            a.into_iter()
                .map(|s| {
                    s.into_string()
                        .map_err(|_| invalid("meta.symbols must be an array of strings"))
                })
                .collect::<Result<_, _>>()?
        }
    };
    let history = match m.get("history") {
        None => 500,
        Some(v) => match v.as_int() {
            Ok(n) if (1..=crate::MAX_BARS as INT).contains(&n) => n as usize,
            _ => {
                return Err(invalid(format!(
                    "meta.history must be an integer between 1 and {}",
                    crate::MAX_BARS
                )))
            }
        },
    };
    Ok(Meta {
        name,
        version,
        author: get_str(&m, "author", "meta", 64)?,
        description: get_str(&m, "description", "meta", 2000)?,
        timeframe,
        symbols,
        history,
    })
}

fn valid_name(s: &str) -> bool {
    let mut c = s.chars();
    c.next().is_some_and(|f| f.is_ascii_lowercase() || f == '_')
        && c.all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || x == '_')
        && s.len() <= 32
}

fn parse_inputs(v: &Dynamic) -> Result<Vec<InputSpec>, ScriptError> {
    let arr = v.clone().try_cast::<rhai::Array>().ok_or_else(|| {
        invalid(format!(
            "inputs() must return an array of maps, found {}",
            v.type_name()
        ))
    })?;
    if arr.len() > MAX_INPUTS {
        return Err(invalid(format!("more than {MAX_INPUTS} inputs")));
    }
    let mut out: Vec<InputSpec> = vec![];
    for (i, x) in arr.iter().enumerate() {
        let what = format!("inputs()[{i}]");
        let m = as_map(x, &what)?;
        // `default` is a reserved word in Rhai, so the default is `value`
        known_keys(
            &m,
            &[
                "name", "type", "value", "min", "max", "step", "options", "label", "help",
            ],
            &what,
        )?;
        let name = get_str(&m, "name", &what, 32)?
            .ok_or_else(|| invalid(format!("{what}.name is required")))?;
        let what = format!("input `{name}`");
        if !valid_name(&name) {
            return Err(invalid(format!(
                "{what}: name must be lower_snake_case, at most 32 characters"
            )));
        }
        if out.iter().any(|o| o.name == name) {
            return Err(invalid(format!("{what} is declared twice")));
        }
        let ty = get_str(&m, "type", &what, 8)?
            .ok_or_else(|| invalid(format!("{what}: type is required")))?;
        let def = m
            .get("value")
            .ok_or_else(|| invalid(format!("{what}: value (the default) is required")))?;
        let f = |k: &str| -> Result<Option<f64>, ScriptError> {
            match m.get(k) {
                None => Ok(None),
                Some(v) => number(v)
                    .filter(|x| x.is_finite())
                    .map(Some)
                    .ok_or_else(|| invalid(format!("{what}: {k} must be a finite number"))),
            }
        };
        let int = |k: &str| -> Result<Option<i64>, ScriptError> {
            match m.get(k) {
                None => Ok(None),
                Some(v) => v
                    .as_int()
                    .map(Some)
                    .map_err(|_| invalid(format!("{what}: {k} must be an integer"))),
            }
        };
        let only = |keys: &[&str]| -> Result<(), ScriptError> {
            match keys.iter().find(|k| m.contains_key(**k)) {
                Some(k) => Err(invalid(format!(
                    "{what}: `{k}` does not apply to type {ty}"
                ))),
                None => Ok(()),
            }
        };
        let kind = match ty.as_str() {
            "int" => {
                only(&["options"])?;
                let (default, min, max, step) = (
                    def.as_int()
                        .map_err(|_| invalid(format!("{what}: value must be an integer")))?,
                    int("min")?,
                    int("max")?,
                    int("step")?,
                );
                if min.is_some_and(|a| default < a)
                    || max.is_some_and(|b| default > b)
                    || min.zip(max).is_some_and(|(a, b)| a > b)
                    || step.is_some_and(|s| s <= 0)
                {
                    return Err(invalid(format!(
                        "{what}: value must lie within min..max and step must be positive"
                    )));
                }
                InputKind::Int {
                    default,
                    min,
                    max,
                    step,
                }
            }
            "float" => {
                only(&["options"])?;
                let default = number(def)
                    .filter(|x| x.is_finite())
                    .ok_or_else(|| invalid(format!("{what}: value must be a number")))?;
                let (min, max, step) = (f("min")?, f("max")?, f("step")?);
                if min.is_some_and(|a| default < a)
                    || max.is_some_and(|b| default > b)
                    || min.zip(max).is_some_and(|(a, b)| a > b)
                    || step.is_some_and(|s| s <= 0.0)
                {
                    return Err(invalid(format!(
                        "{what}: value must lie within min..max and step must be positive"
                    )));
                }
                InputKind::Float {
                    default,
                    min,
                    max,
                    step,
                }
            }
            "bool" => {
                only(&["min", "max", "step", "options"])?;
                InputKind::Bool {
                    default: def
                        .as_bool()
                        .map_err(|_| invalid(format!("{what}: value must be true or false")))?,
                }
            }
            "enum" => {
                only(&["min", "max", "step"])?;
                let opts = m
                    .get("options")
                    .and_then(|o| o.clone().try_cast::<rhai::Array>())
                    .ok_or_else(|| {
                        invalid(format!("{what}: options (array of strings) is required"))
                    })?;
                let options: Vec<String> = opts
                    .into_iter()
                    .map(|s| {
                        s.into_string()
                            .map_err(|_| invalid(format!("{what}: options must be strings")))
                    })
                    .collect::<Result<_, _>>()?;
                let default = def
                    .clone()
                    .into_string()
                    .map_err(|_| invalid(format!("{what}: value must be a string")))?;
                if options.is_empty() || options.len() > 50 || !options.contains(&default) {
                    return Err(invalid(format!(
                        "{what}: needs 1–50 options and value must be one of them"
                    )));
                }
                InputKind::Enum { default, options }
            }
            t => {
                return Err(invalid(format!(
                    "{what}: type {t:?} is not int, float, bool or enum"
                )))
            }
        };
        out.push(InputSpec {
            label: get_str(&m, "label", &what, 80)?.unwrap_or_else(|| name.clone()),
            help: get_str(&m, "help", &what, 500)?,
            name,
            kind,
        });
    }
    Ok(out)
}

fn default_json(k: &InputKind) -> J {
    match k {
        InputKind::Int { default, .. } => J::from(*default),
        InputKind::Float { default, .. } => J::from(*default),
        InputKind::Bool { default } => J::from(*default),
        InputKind::Enum { default, .. } => J::from(default.clone()),
    }
}

fn resolve_inputs(
    spec: &[InputSpec],
    values: &serde_json::Map<String, J>,
) -> Result<serde_json::Map<String, J>, ScriptError> {
    if let Some(k) = values.keys().find(|k| !spec.iter().any(|s| &s.name == *k)) {
        return Err(ScriptError::Inputs(format!(
            "the script has no input `{k}`"
        )));
    }
    let mut out = serde_json::Map::new();
    for s in spec {
        let bad = |why: &str| ScriptError::Inputs(format!("`{}`: {why}", s.name));
        let v = match values.get(&s.name) {
            None => default_json(&s.kind),
            Some(v) => match &s.kind {
                InputKind::Int { min, max, .. } => {
                    let x = v.as_i64().ok_or_else(|| bad("expected an integer"))?;
                    if min.is_some_and(|a| x < a) || max.is_some_and(|b| x > b) {
                        return Err(bad("out of range"));
                    }
                    J::from(x)
                }
                InputKind::Float { min, max, .. } => {
                    let x = v
                        .as_f64()
                        .filter(|x| x.is_finite())
                        .ok_or_else(|| bad("expected a number"))?;
                    if min.is_some_and(|a| x < a) || max.is_some_and(|b| x > b) {
                        return Err(bad("out of range"));
                    }
                    J::from(x)
                }
                InputKind::Bool { .. } => {
                    J::from(v.as_bool().ok_or_else(|| bad("expected true or false"))?)
                }
                InputKind::Enum { options, .. } => {
                    let x = v
                        .as_str()
                        .filter(|x| options.iter().any(|o| o == x))
                        .ok_or_else(|| bad("not one of the options"))?;
                    J::from(x)
                }
            },
        };
        out.insert(s.name.clone(), v);
    }
    Ok(out)
}

/// A running script with fixed inputs and its own persistent state. `Send`, so a runner task
/// can own it; calls are synchronous and bounded by [`crate::limits`].
pub struct Instance {
    engine: Engine,
    sh: Arc<Shared>,
    ast: Arc<AST>,
    tf: Timeframe,
    has_manage: bool,
    inputs: Arc<Map>,
    resolved: serde_json::Map<String, J>,
    state: Arc<Mutex<Map>>,
    sym: Arc<crate::Symbol>,
    /// bars shown per call (meta.history), like a live runner that loads that much history
    window: usize,
    /// newest closed bar time at the last entry: at most one entry per bar
    last_entry_bar: Option<i64>,
}

impl Instance {
    pub fn has_manage(&self) -> bool {
        self.has_manage
    }

    pub fn timeframe(&self) -> Timeframe {
        self.tf
    }

    /// Input values in effect (defaults filled in).
    pub fn inputs(&self) -> &serde_json::Map<String, J> {
        &self.resolved
    }

    /// Persistent state as JSON (an object).
    pub fn state(&self) -> J {
        let m = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        to_json(&Dynamic::from_map(m), 0).unwrap_or(J::Null)
    }

    /// Restore state saved by [`Instance::state`]; `null` = empty.
    pub fn set_state(&mut self, v: &J) -> Result<(), ScriptError> {
        let m = match v {
            J::Null => Map::new(),
            J::Object(_) => {
                if serde_json::to_string(v).map_or(usize::MAX, |s| s.len()) > MAX_STATE_BYTES {
                    return Err(ScriptError::State(format!(
                        "larger than {MAX_STATE_BYTES} bytes"
                    )));
                }
                from_json(v, 0)
                    .map_err(ScriptError::State)?
                    .try_cast::<Map>()
                    .unwrap_or_default()
            }
            _ => return Err(ScriptError::State("must be a JSON object".into())),
        };
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = m;
        Ok(())
    }

    /// The script's `print`/`debug` lines and notes about ignored decisions since the last call.
    pub fn take_logs(&self) -> Vec<String> {
        self.sh.take_logs()
    }

    /// Call `on_bar(ctx)`: once per closed bar, at the first tick of the next bar.
    pub fn on_bar(&mut self, s: &Snapshot) -> Result<Decision, ScriptError> {
        let d = self.call("on_bar", s)?;
        self.validate("on_bar", d, s)
    }

    /// Call `manage(ctx)` (if the script has one) on a tick while a position is open. Only
    /// `Modify`, `Close` or `None` come back.
    pub fn manage(&mut self, s: &Snapshot) -> Result<Decision, ScriptError> {
        if !self.has_manage || s.position.is_none() {
            return Ok(Decision::None);
        }
        let d = self.call("manage", s)?;
        self.validate("manage", d, s)
    }

    fn call(&mut self, func: &'static str, s: &Snapshot) -> Result<Dynamic, ScriptError> {
        let closed = s.closed.min(s.bars.len());
        let len = closed.min(self.window);
        let ctx = Ctx {
            bars: s.bars.clone(),
            start: closed - len,
            len,
            now: s.now_ms.div_euclid(1000),
            bid: s.bid,
            ask: s.ask,
            equity: s.equity,
            can_open: s.can_open && s.position.is_none(),
            pos: s.position.clone(),
            sym: self.sym.clone(),
            tf: self.tf,
            inputs: self.inputs.clone(),
            state: self.state.clone(),
        };
        // state changes only stick when the call succeeds and the result can be stored
        let before = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        self.sh.begin_call();
        let r = self.engine.call_fn_with_options::<Dynamic>(
            CallFnOptions::new().eval_ast(false),
            &mut Scope::new(),
            &self.ast,
            func,
            (Dynamic::from(ctx),),
        );
        let fail = |me: &mut Self, msg: String| {
            *me.state.lock().unwrap_or_else(|e| e.into_inner()) = before.clone();
            Err(ScriptError::Runtime { func, msg })
        };
        let out = match r {
            Ok(v) => v,
            Err(e) => return fail(self, err_text(&e)),
        };
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match to_json(&Dynamic::from_map(st), 0).map(|j| j.to_string().len()) {
            Ok(n) if n <= MAX_STATE_BYTES => Ok(out),
            Ok(n) => fail(
                self,
                format!("state is {n} bytes as JSON, the limit is {MAX_STATE_BYTES}"),
            ),
            Err(e) => fail(self, format!("state: {e}")),
        }
    }

    fn validate(
        &mut self,
        func: &'static str,
        v: Dynamic,
        s: &Snapshot,
    ) -> Result<Decision, ScriptError> {
        let bad = |msg: String| ScriptError::Decision { func, msg };
        if v.is_unit() {
            return Ok(Decision::None);
        }
        let m = v.clone().try_cast::<Map>().ok_or_else(|| {
            bad(format!(
                "expected () or a decision map, found {}",
                v.type_name()
            ))
        })?;
        let action = m
            .get("action")
            .and_then(|a| a.clone().into_string().ok())
            .ok_or_else(|| bad("decision map needs `action`".into()))?;
        let price = |k: &str| -> Result<Option<f64>, ScriptError> {
            match m.get(k) {
                None => Ok(None),
                Some(x) if x.is_unit() => Ok(None),
                Some(x) => match number(x) {
                    Some(p) if p.is_finite() && p > 0.0 => Ok(Some(p)),
                    _ => Err(bad(format!(
                        "`{k}` must be a positive finite price, got {x}"
                    ))),
                },
            }
        };
        let keys = |allowed: &[&str]| -> Result<(), ScriptError> {
            match m.keys().find(|k| !allowed.contains(&k.as_str())) {
                Some(k) => Err(bad(format!("unknown key `{k}` for action {action:?}"))),
                None => Ok(()),
            }
        };
        if let Some(note) = m.get("note") {
            self.sh.log(&format!("{func}: {action}: {note}"));
        }
        let d = match action.as_str() {
            "buy" | "sell" => {
                keys(&["action", "sl", "tp", "note"])?;
                if func != "on_bar" {
                    return Err(bad("entries may only be returned from on_bar".into()));
                }
                let side = if action == "buy" {
                    Side::Buy
                } else {
                    Side::Sell
                };
                let sl = price("sl")?.ok_or_else(|| {
                    bad("an entry needs `sl` (every trade has a stop loss)".into())
                })?;
                let tp = price("tp")?;
                let px = if side == Side::Buy { s.ask } else { s.bid };
                let d = side.dir() as f64;
                if d * (px - sl) <= 0.0 {
                    return Err(bad(format!(
                        "{action} at {px}: sl {sl} is on the wrong side of the price"
                    )));
                }
                if tp.is_some_and(|tp| d * (tp - px) <= 0.0) {
                    return Err(bad(format!(
                        "{action} at {px}: tp {} is on the wrong side of the price",
                        tp.unwrap_or_default()
                    )));
                }
                if s.position.is_some() {
                    return Err(bad(
                        "an entry while a position is open (one position at a time)".into(),
                    ));
                }
                let bar = s.bars.time_ms(s.closed.min(s.bars.len()).wrapping_sub(1));
                if bar.is_some() && self.last_entry_bar == bar {
                    return Err(bad("a second entry on the same bar".into()));
                }
                if !s.can_open {
                    self.sh.log(&format!(
                        "{func}: {action} ignored: the host is not taking entries now"
                    ));
                    return Ok(Decision::None);
                }
                self.last_entry_bar = bar;
                Decision::Open { side, sl, tp }
            }
            "close" => {
                keys(&["action", "note"])?;
                if s.position.is_none() {
                    self.sh.log(&format!("{func}: close ignored: no position"));
                    return Ok(Decision::None);
                }
                Decision::Close
            }
            "modify" => {
                keys(&["action", "sl", "tp", "note"])?;
                let Some(p) = &s.position else {
                    return Err(bad("modify without a position".into()));
                };
                let (sl, tp) = (price("sl")?, price("tp")?);
                if sl.is_none() && tp.is_none() {
                    return Err(bad("modify needs `sl` and/or `tp`".into()));
                }
                // stops are checked against the price the position would close at
                let (px, d) = if p.side == Side::Buy {
                    (s.bid, 1.0)
                } else {
                    (s.ask, -1.0)
                };
                if sl.is_some_and(|sl| d * (px - sl) <= 0.0) {
                    return Err(bad(format!(
                        "sl {} is on the wrong side of the price {px}",
                        sl.unwrap_or_default()
                    )));
                }
                if tp.is_some_and(|tp| d * (tp - px) <= 0.0) {
                    return Err(bad(format!(
                        "tp {} is on the wrong side of the price {px}",
                        tp.unwrap_or_default()
                    )));
                }
                Decision::Modify { sl, tp }
            }
            a => {
                return Err(bad(format!(
                    "unknown action {a:?} (buy, sell, close, modify)"
                )))
            }
        };
        Ok(d)
    }
}

#[allow(dead_code)]
fn _assert_send() {
    fn send<T: Send>() {}
    send::<Instance>();
    send::<Script>();
}
