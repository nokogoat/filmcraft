//! Property-level patches between two serialized documents.
//!
//! Objects are compared key by key. A list whose elements all carry a distinct numeric `id`
//! (tracks, track items, transitions, markers) is compared element by element **by id**, so two
//! people changing different clips of one track produce patches that do not touch each other.
//! Every other list (effects, keyframes, bin children) is one value: the last writer wins it whole.
//!
//! A list of id-carrying elements that all have a `start` is kept sorted by it, as the engine
//! keeps track items: its order follows from the data and is never sent.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One step of a path: an object key, or the id of an element of an id-keyed list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Seg {
    Key(String),
    Id(u64),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Op {
    /// Set the value at `path`; an element of an id-keyed list is replaced, or added when missing.
    Set { path: Vec<Seg>, value: Value },
    /// Remove the key or the element at `path`.
    Del { path: Vec<Seg> },
    /// Reorder the id-keyed list at `path` (elements the list does not name keep their order, after).
    Order { path: Vec<Seg>, ids: Vec<u64> },
}

pub type Patch = Vec<Op>;

/// The ids of an id-keyed list, in order; `None` when `list` is not one.
fn ids(list: &[Value]) -> Option<Vec<u64>> {
    let mut out = Vec::with_capacity(list.len());
    for e in list {
        out.push(e.as_object()?.get("id")?.as_u64()?);
    }
    let mut seen = out.clone();
    seen.sort_unstable();
    seen.windows(2).all(|w| w[0] != w[1]).then_some(out)
}

fn start_of(e: &Value) -> Option<i64> {
    e.get("start")?.as_i64()
}

/// Keep a list of id-carrying elements with a `start` in time order (stable).
fn sort_by_start(list: &mut [Value]) {
    if !list.is_empty() && list.iter().all(|e| start_of(e).is_some()) {
        list.sort_by_key(|e| start_of(e).unwrap_or(0));
    }
}

/// The operations that turn `a` into `b`, skipping the top-level `skip` keys.
pub fn diff(a: &Value, b: &Value, skip: &[&str]) -> Patch {
    let mut out = Vec::new();
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let keep = |k: &String| !skip.contains(&k.as_str());
            for k in x.keys().filter(|k| keep(k) && !y.contains_key(*k)) {
                out.push(Op::Del { path: vec![Seg::Key(k.clone())] });
            }
            for (k, v) in y.iter().filter(|(k, _)| keep(k)) {
                let mut path = vec![Seg::Key(k.clone())];
                match x.get(k) {
                    Some(old) => walk(old, v, &mut path, &mut out),
                    None => out.push(Op::Set { path, value: v.clone() }),
                }
            }
        }
        _ => walk(a, b, &mut Vec::new(), &mut out),
    }
    out
}

fn walk(a: &Value, b: &Value, path: &mut Vec<Seg>, out: &mut Patch) {
    if a == b {
        return;
    }
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for k in x.keys().filter(|k| !y.contains_key(*k)) {
                path.push(Seg::Key(k.clone()));
                out.push(Op::Del { path: path.clone() });
                path.pop();
            }
            for (k, v) in y {
                path.push(Seg::Key(k.clone()));
                match x.get(k) {
                    Some(old) => walk(old, v, path, out),
                    None => out.push(Op::Set { path: path.clone(), value: v.clone() }),
                }
                path.pop();
            }
        }
        (Value::Array(x), Value::Array(y)) => match (ids(x), ids(y)) {
            (Some(xi), Some(yi)) => walk_keyed(x, y, &xi, &yi, path, out),
            _ => out.push(Op::Set { path: path.clone(), value: b.clone() }),
        },
        _ => out.push(Op::Set { path: path.clone(), value: b.clone() }),
    }
}

fn walk_keyed(x: &[Value], y: &[Value], xi: &[u64], yi: &[u64], path: &mut Vec<Seg>, out: &mut Patch) {
    for id in xi.iter().filter(|id| !yi.contains(id)) {
        path.push(Seg::Id(*id));
        out.push(Op::Del { path: path.clone() });
        path.pop();
    }
    for (id, v) in yi.iter().zip(y) {
        path.push(Seg::Id(*id));
        match xi.iter().position(|i| i == id) {
            Some(at) => walk(&x[at], v, path, out),
            None => out.push(Op::Set { path: path.clone(), value: v.clone() }),
        }
        path.pop();
    }
    // The order `apply` arrives at on its own: kept elements stay, new ones go last, and a list
    // with starts is sorted. Only another order has to be sent.
    let mut order: Vec<u64> = xi.iter().copied().filter(|id| yi.contains(id)).chain(yi.iter().copied().filter(|id| !xi.contains(id))).collect();
    if y.iter().all(|e| start_of(e).is_some()) {
        let start = |id: &u64| yi.iter().position(|i| i == id).and_then(|at| start_of(&y[at])).unwrap_or(0);
        order.sort_by_key(start);
    }
    if order != yi {
        out.push(Op::Order { path: path.clone(), ids: yi.to_vec() });
    }
}

/// Apply `patch` to `doc`. An operation whose target is gone (someone else removed the clip) is
/// skipped: that is what makes concurrent patches safe to apply in any one order everywhere.
/// Returns how many operations applied.
pub fn apply(doc: &mut Value, patch: &[Op]) -> usize {
    patch.iter().filter(|op| apply_op(doc, op)).count()
}

fn apply_op(doc: &mut Value, op: &Op) -> bool {
    let path = match op {
        Op::Set { path, .. } | Op::Del { path } | Op::Order { path, .. } => path.as_slice(),
    };
    step(doc, path, op)
}

fn step(node: &mut Value, path: &[Seg], op: &Op) -> bool {
    let Some((seg, rest)) = path.split_first() else {
        return match op {
            Op::Order { ids: order, .. } => reorder(node, order),
            // a patch for the whole document
            Op::Set { value, .. } => {
                *node = value.clone();
                true
            }
            Op::Del { .. } => false,
        };
    };
    let last = rest.is_empty() && !matches!(op, Op::Order { .. });
    match (seg, node) {
        (Seg::Key(k), Value::Object(map)) => match (last, op) {
            (true, Op::Set { value, .. }) => {
                map.insert(k.clone(), value.clone());
                true
            }
            (true, _) => map.remove(k).is_some(),
            (false, _) => map.get_mut(k).is_some_and(|child| step(child, rest, op)),
        },
        (Seg::Id(id), Value::Array(list)) => {
            let at = list.iter().position(|e| e.get("id").and_then(Value::as_u64) == Some(*id));
            let done = match (last, op, at) {
                (true, Op::Set { value, .. }, Some(at)) => {
                    list[at] = value.clone();
                    true
                }
                (true, Op::Set { value, .. }, None) => {
                    list.push(value.clone());
                    true
                }
                (true, _, Some(at)) => {
                    list.remove(at);
                    true
                }
                (false, _, Some(at)) => step(&mut list[at], rest, op),
                _ => false,
            };
            if done {
                sort_by_start(list);
            }
            done
        }
        _ => false,
    }
}

fn reorder(node: &mut Value, order: &[u64]) -> bool {
    let Value::Array(list) = node else { return false };
    // the first place an id is named at; a list of any length is sorted in one pass over `order`
    let mut place: std::collections::HashMap<u64, usize> = std::collections::HashMap::with_capacity(order.len());
    for (at, id) in order.iter().enumerate() {
        place.entry(*id).or_insert(at);
    }
    list.sort_by_key(|e| e.get("id").and_then(Value::as_u64).and_then(|id| place.get(&id).copied()).unwrap_or(usize::MAX));
    true
}
