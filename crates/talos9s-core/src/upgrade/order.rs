//! The order nodes roll in

/// What ordering needs to know about a node
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Orderable<'a> {
    pub name: &'a str,
    pub control_plane: bool,
    pub etcd_leader: bool,
}

/// Node names in rollout order: the names in `explicit` first, in that
/// order, then the rest by default: workers first (a canary that hurts
/// least), then control plane with the etcd leader last, by name within
/// each. `Err` names an `explicit` entry that isn't one of `nodes`.
pub fn rollout_order(nodes: &[Orderable<'_>], explicit: &[String]) -> Result<Vec<String>, String> {
    if let Some(unknown) = explicit
        .iter()
        .find(|n| !nodes.iter().any(|o| o.name == n.as_str()))
    {
        return Err(format!(
            "order names `{unknown}`, which isn't a node of this rollout"
        ));
    }
    let mut rest: Vec<&Orderable<'_>> = nodes
        .iter()
        .filter(|o| !explicit.iter().any(|n| n == o.name))
        .collect();
    rest.sort_by_key(|o| (o.control_plane, o.etcd_leader, o.name));
    let mut order: Vec<String> = Vec::new();
    for name in explicit
        .iter()
        .map(String::as_str)
        .chain(rest.iter().map(|o| o.name))
    {
        if !order.iter().any(|n| n == name) {
            order.push(name.to_string());
        }
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, control_plane: bool, etcd_leader: bool) -> Orderable<'_> {
        Orderable {
            name,
            control_plane,
            etcd_leader,
        }
    }

    #[test]
    fn workers_first_leader_last() {
        let nodes = [
            node("prod-cp1", true, true),
            node("prod-w2", false, false),
            node("prod-cp2", true, false),
            node("prod-w1", false, false),
            node("prod-cp3", true, false),
        ];
        assert_eq!(
            rollout_order(&nodes, &[]).unwrap(),
            ["prod-w1", "prod-w2", "prod-cp2", "prod-cp3", "prod-cp1"]
        );
    }

    #[test]
    fn explicit_order_then_the_rest() {
        let nodes = [
            node("prod-cp1", true, false),
            node("prod-w1", false, false),
            node("prod-w4", false, false),
        ];
        let explicit = ["prod-w4".to_string(), "prod-w4".to_string()];
        assert_eq!(
            rollout_order(&nodes, &explicit).unwrap(),
            ["prod-w4", "prod-w1", "prod-cp1"]
        );
        assert!(
            rollout_order(&nodes, &["prod-w9".to_string()])
                .unwrap_err()
                .contains("prod-w9")
        );
    }
}
