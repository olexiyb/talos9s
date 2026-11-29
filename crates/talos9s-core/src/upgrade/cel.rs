//! Declarative checks: CEL expressions over Kubernetes objects
//!
//! Variables: `object` (the object, redacted by the caller), `now`
//! (timestamp), `node` (the node a per-node check runs for, empty in a
//! plan-wide one) and `lastNodeReady` (the newest Ready transition of a node
//! in the rollout; null until a rollout runs).

use std::collections::HashMap;
use std::sync::Arc;

use cel::{Context, Program, Value};
use chrono::{DateTime, FixedOffset};
use serde_json::Value as Json;

/// A compiled expression
#[derive(Clone)]
pub struct Expr {
    source: String,
    program: Arc<Program>,
}

impl std::fmt::Debug for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Expr").field(&self.source).finish()
    }
}

impl PartialEq for Expr {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

impl Expr {
    /// Compile `source`; the error is the parser's message, for the config
    /// error at load
    pub fn compile(source: &str) -> Result<Self, String> {
        let program = Program::compile(source).map_err(|e| e.to_string())?;
        Ok(Expr {
            source: source.to_string(),
            program: Arc::new(program),
        })
    }

    /// Whether the expression reads `node`: then a plan evaluates it once
    /// per node
    pub fn uses_node(&self) -> bool {
        self.program.references().has_variable("node")
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// Evaluate against one object. `Err` when the expression fails (a
    /// missing field without `has()`, a type error) or isn't boolean: the
    /// caller reports that object as failing with the message.
    pub fn eval(&self, vars: &Vars<'_>) -> Result<bool, String> {
        let mut context = Context::default();
        context.add_variable_from_value("object", json_to_cel(vars.object));
        context.add_variable_from_value("now", Value::Timestamp(vars.now));
        context.add_variable_from_value("node", Value::String(Arc::new(vars.node.to_string())));
        context.add_variable_from_value(
            "lastNodeReady",
            vars.last_node_ready.map_or(Value::Null, Value::Timestamp),
        );
        match self.program.execute(&context) {
            Ok(Value::Bool(b)) => Ok(b),
            Ok(other) => Err(format!("expression gave {other:?}, not a boolean")),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// What an expression sees
pub struct Vars<'a> {
    pub object: &'a Json,
    pub now: DateTime<FixedOffset>,
    pub node: &'a str,
    pub last_node_ready: Option<DateTime<FixedOffset>>,
}

/// JSON to CEL, integers as `int` (so `x == 3` holds for a JSON 3), `uint`
/// only beyond `int`'s range
pub fn json_to_cel(json: &Json) -> Value {
    match json {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => n
            .as_i64()
            .map(Value::Int)
            .or_else(|| n.as_u64().map(Value::UInt))
            .unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(f64::NAN))),
        Json::String(s) => Value::String(Arc::new(s.clone())),
        Json::Array(items) => Value::List(Arc::new(items.iter().map(json_to_cel).collect())),
        Json::Object(map) => {
            let map: HashMap<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), json_to_cel(v)))
                .collect();
            Value::from(map)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-11-19T12:00:00Z").unwrap()
    }

    fn eval(expr: &str, object: &Json) -> Result<bool, String> {
        Expr::compile(expr).unwrap().eval(&Vars {
            object,
            now: now(),
            node: "lab1",
            last_node_ready: None,
        })
    }

    #[test]
    fn cnpg_ready_with_hibernation() {
        let expr = r#"(has(object.metadata.annotations) && "cnpg.io/hibernation" in object.metadata.annotations && object.metadata.annotations["cnpg.io/hibernation"] == "on") || object.status.readyInstances == object.spec.instances"#;
        let ready =
            json!({"metadata": {}, "spec": {"instances": 3}, "status": {"readyInstances": 3}});
        let degraded =
            json!({"metadata": {}, "spec": {"instances": 3}, "status": {"readyInstances": 2}});
        let hibernated = json!({"metadata": {"annotations": {"cnpg.io/hibernation": "on"}},
            "spec": {"instances": 3}, "status": {"readyInstances": 0}});
        assert_eq!(eval(expr, &ready), Ok(true));
        assert_eq!(eval(expr, &degraded), Ok(false));
        assert_eq!(eval(expr, &hibernated), Ok(true));
    }

    #[test]
    fn integers_compare_with_literals() {
        assert_eq!(
            eval("object.n == 3 && object.n > 2", &json!({"n": 3})),
            Ok(true)
        );
    }

    #[test]
    fn now_and_node() {
        let object =
            json!({"status": {"at": "2026-11-19T11:30:00Z"}, "spec": {"nodeName": "lab1"}});
        assert_eq!(
            eval(
                r#"now - timestamp(object.status.at) < duration("1h")"#,
                &object
            ),
            Ok(true)
        );
        assert_eq!(eval("object.spec.nodeName == node", &object), Ok(true));
        assert_eq!(eval("lastNodeReady == null", &object), Ok(true));
    }

    #[test]
    fn errors_are_not_verdicts() {
        assert!(Expr::compile("object.(").is_err());
        assert!(eval("object.missing.field == 1", &json!({})).is_err());
        assert!(eval("object.n", &json!({"n": 1})).is_err());
    }
}
