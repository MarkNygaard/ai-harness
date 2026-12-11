//! Topological scheduling for workflow DAGs.
//!
//! Nodes are partitioned into *layers* via Kahn's algorithm: layer 0 holds
//! nodes with no dependencies, layer N holds nodes whose dependencies all sit
//! in layers `0..N`. The executor runs layers in order and the nodes *within*
//! a layer in parallel. A remaining-nodes count after the sweep detects cycles.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::error::DagError;
use crate::model::{Node, Workflow};

/// Compute execution layers for a workflow.
///
/// Returns a vector of layers, each a vector of node indices into
/// [`Workflow::nodes`]. Indices (not ids) are returned so the executor can
/// borrow the nodes directly. Within a layer, node order matches declaration
/// order for deterministic display.
///
/// Errors with [`DagError::Cycle`] if the graph cannot be fully scheduled.
pub fn topological_layers(workflow: &Workflow) -> Result<Vec<Vec<usize>>, DagError> {
    let nodes = &workflow.nodes;
    let n = nodes.len();

    let index_of: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, node)| (node.id.as_str(), i))
        .collect();

    // in_degree[i] = number of unscheduled dependencies of node i.
    let mut in_degree = vec![0usize; n];
    for (i, node) in nodes.iter().enumerate() {
        // Dependencies are validated to exist during parsing; index_of is total.
        in_degree[i] = node.depends_on.len();
    }

    // Reverse adjacency: for each node, which nodes depend on it.
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, node) in nodes.iter().enumerate() {
        for dep in &node.depends_on {
            let d = index_of[dep.as_str()];
            dependents[d].push(i);
        }
    }

    let mut layers: Vec<Vec<usize>> = Vec::new();
    let mut scheduled = 0usize;

    // Seed with all zero-in-degree nodes, in declaration order.
    let mut current: Vec<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();

    while !current.is_empty() {
        scheduled += current.len();
        let mut next: Vec<usize> = Vec::new();
        for &i in &current {
            for &dependent in &dependents[i] {
                in_degree[dependent] -= 1;
                if in_degree[dependent] == 0 {
                    next.push(dependent);
                }
            }
        }
        layers.push(std::mem::take(&mut current));
        next.sort_unstable(); // keep declaration order within the layer
        current = next;
    }

    if scheduled != n {
        // The unscheduled nodes form (or feed) one or more cycles.
        let stuck: Vec<String> = (0..n)
            .filter(|&i| in_degree[i] > 0)
            .map(|i| nodes[i].id.clone())
            .collect();
        return Err(DagError::Cycle(stuck));
    }

    Ok(layers)
}

/// Check that every `group` can fold into one step.
///
/// Folding draws a group as a single step, with the edges of its members. That
/// only reads as a graph if nothing outside the group sits between two of its
/// steps: with `a -> x -> b` and `a`, `b` in a group, the folded step would
/// point at `x` and `x` back at it. So the graph with every group contracted
/// must still be acyclic, which also covers two groups that interleave. Any
/// subset of the groups can then be folded at once.
///
/// Dependencies must already resolve. A workflow that is itself cyclic passes
/// here: [`topological_layers`] reports that, and a cycle is not the group's
/// doing.
pub fn check_groups(nodes: &[Node]) -> Result<(), DagError> {
    if nodes.iter().all(|n| n.group.is_none()) {
        return Ok(());
    }
    let index_of: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();

    // Contract: a grouped node maps to its group's slot, any other to its own.
    let mut slot_of_group: HashMap<&str, usize> = HashMap::new();
    let mut labels: Vec<(bool, &str)> = Vec::new(); // (is a group, name)
    let mut slot: Vec<usize> = Vec::with_capacity(nodes.len());
    for n in nodes {
        let s = match n.group.as_deref() {
            Some(g) => *slot_of_group.entry(g).or_insert_with(|| {
                labels.push((true, g));
                labels.len() - 1
            }),
            None => {
                labels.push((false, n.id.as_str()));
                labels.len() - 1
            }
        };
        slot.push(s);
    }

    let mut after: Vec<HashSet<usize>> = vec![HashSet::new(); labels.len()];
    let mut plain_after: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    let mut plain_in = vec![0usize; nodes.len()];
    for (i, n) in nodes.iter().enumerate() {
        for dep in &n.depends_on {
            let Some(&d) = index_of.get(dep.as_str()) else {
                continue;
            };
            plain_after[d].push(i);
            plain_in[i] += 1;
            if slot[d] != slot[i] {
                after[slot[d]].insert(slot[i]);
            }
        }
    }

    // A cyclic workflow is reported as that, not as a group that won't fold.
    let mut ready: Vec<usize> = (0..nodes.len()).filter(|&i| plain_in[i] == 0).collect();
    let mut seen = 0;
    while let Some(i) = ready.pop() {
        seen += 1;
        for &j in &plain_after[i] {
            plain_in[j] -= 1;
            if plain_in[j] == 0 {
                ready.push(j);
            }
        }
    }
    if seen != nodes.len() {
        return Ok(());
    }

    // For each group, in declaration order: does anything right after it lead
    // back into it? `first` remembers which of its successors a slot was
    // reached through, to name it.
    for g in 0..labels.len() {
        if !labels[g].0 {
            continue;
        }
        let mut starts: Vec<usize> = after[g].iter().copied().collect();
        starts.sort_unstable();
        let mut first: HashMap<usize, usize> = starts.iter().map(|&s| (s, s)).collect();
        let mut queue: VecDeque<usize> = starts.into();
        while let Some(s) = queue.pop_front() {
            let origin = first[&s];
            let mut next: Vec<usize> = after[s].iter().copied().collect();
            next.sort_unstable();
            for t in next {
                if t == g {
                    let (is_group, name) = labels[origin];
                    return Err(DagError::GroupNotFoldable {
                        group: labels[g].1.to_string(),
                        between: if is_group {
                            format!("group `{name}`")
                        } else {
                            format!("step `{name}`")
                        },
                    });
                }
                if let std::collections::hash_map::Entry::Vacant(e) = first.entry(t) {
                    e.insert(origin);
                    queue.push_back(t);
                }
            }
        }
    }
    Ok(())
}
