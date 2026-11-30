use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use crate::discover::RepoFile;
use crate::imports::{ResolvedImport, extract_imports};
use crate::index::{RepoIndex, ResolvedEdge};
use crate::layers::{LayersConfig, check_edge, module_bucket};
use crate::model::{CheckDirection, Finding, Severity};

pub const DEFAULT_MAX_FANOUT: usize = 5;

fn build_prod_adj<'a>(index: &'a RepoIndex) -> HashMap<&'a str, Vec<(&'a str, usize)>> {
    let mut adj: HashMap<&'a str, Vec<(&'a str, usize)>> = HashMap::new();
    for (from_rel, edges) in &index.forward {
        if index.files.get(from_rel).is_some_and(|rf| rf.is_test) {
            continue;
        }
        let list = adj.entry(from_rel.as_str()).or_default();
        for edge in edges {
            if edge.is_type_only {
                continue;
            }
            if index.files.get(&edge.target).is_some_and(|rf| rf.is_test) {
                continue;
            }
            list.push((edge.target.as_str(), edge.line));
        }
        list.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
    }
    adj
}

fn canonical_cycle(nodes: &[String]) -> Vec<String> {
    if nodes.is_empty() {
        return Vec::new();
    }
    let min_pos = nodes
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| a.cmp(b))
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let mut out = Vec::with_capacity(nodes.len() + 1);
    for offset in 0..nodes.len() {
        out.push(nodes[(min_pos + offset) % nodes.len()].clone());
    }
    out.push(out[0].clone());
    out
}

fn shortest_cycle_from_edge<'a>(
    adj: &HashMap<&'a str, Vec<(&'a str, usize)>>,
    start: &'a str,
    first_next: &'a str,
    allowed_nodes: Option<&HashSet<&'a str>>,
) -> Option<Vec<String>> {
    if first_next == start {
        return Some(vec![start.to_string(), start.to_string()]);
    }
    if let Some(allowed) = allowed_nodes
        && !allowed.contains(first_next)
    {
        return None;
    }
    let mut parent: HashMap<&'a str, &'a str> = HashMap::new();
    let mut visited: HashSet<&'a str> = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(first_next);
    parent.insert(first_next, start);
    queue.push_back(first_next);

    while let Some(cur) = queue.pop_front() {
        let Some(nexts) = adj.get(cur) else {
            continue;
        };
        for &(nxt, _) in nexts {
            if nxt == start {
                let mut rev = vec![cur];
                let mut walk = cur;
                while let Some(&prev) = parent.get(walk) {
                    if prev == start {
                        break;
                    }
                    rev.push(prev);
                    walk = prev;
                }
                rev.push(start);
                rev.reverse();
                let owned: Vec<String> = rev.into_iter().map(str::to_string).collect();
                return Some(canonical_cycle(&owned));
            }
            if let Some(allowed) = allowed_nodes
                && !allowed.contains(nxt)
            {
                continue;
            }
            if visited.insert(nxt) {
                parent.insert(nxt, cur);
                queue.push_back(nxt);
            }
        }
    }
    None
}

fn check_edges_for_file(
    config: Option<&LayersConfig>,
    index: &RepoIndex,
    from_rel: &str,
    edges: &[ResolvedEdge],
    out: &mut Vec<Finding>,
) {
    for edge in edges {
        if index.files.get(&edge.target).is_some_and(|rf| rf.is_test) {
            out.push(Finding {
                direction: CheckDirection::Deps,
                rule: "deps.prod_imports_test".to_string(),
                severity: Severity::Error,
                file: from_rel.to_string(),
                line: edge.line,
                end_line: edge.line,
                message: format!("production file imports test module `{}`", edge.target),
                related: vec![edge.target.clone()],
            });
        }
        if let Some(cfg) = config
            && let Some(msg) = check_edge(cfg, from_rel, &edge.target)
        {
            out.push(Finding {
                direction: CheckDirection::Deps,
                rule: "deps.layer_violation".to_string(),
                severity: Severity::Error,
                file: from_rel.to_string(),
                line: edge.line,
                end_line: edge.line,
                message: msg,
                related: vec![edge.target.clone()],
            });
        }
    }
}

fn base_resolved_targets(
    index: &RepoIndex,
    rel: &str,
    lang: &str,
    base_src: &str,
) -> HashSet<String> {
    let mut out = HashSet::new();
    for raw in extract_imports(base_src, lang, rel) {
        if raw.is_type_only {
            continue;
        }
        if let ResolvedImport::Internal(target) = index.resolver.resolve_import(rel, lang, &raw)
            && target != rel
        {
            out.insert(target);
        }
    }
    out
}

/// Run `deps` in Incremental mode over changed production files.
pub fn run_incremental(
    index: &RepoIndex,
    changed_files: &[RepoFile],
    base_contents: &HashMap<String, String>,
    config: Option<&LayersConfig>,
    max_fanout: usize,
) -> (Vec<Finding>, usize) {
    let prod_changed: Vec<&RepoFile> = changed_files.iter().filter(|rf| !rf.is_test).collect();
    let mut out = Vec::new();
    let adj = build_prod_adj(index);

    let mut seen_cycles: HashSet<Vec<String>> = HashSet::new();
    for rf in &prod_changed {
        let rel = rf.rel_posix.as_str();
        let edges = index.forward.get(rel).map(Vec::as_slice).unwrap_or(&[]);
        check_edges_for_file(config, index, rel, edges, &mut out);

        let base_targets = base_contents
            .get(rel)
            .map(|src| base_resolved_targets(index, rel, rf.language, src));

        let head_buckets: BTreeSet<String> = edges
            .iter()
            .filter(|e| !index.files.get(&e.target).is_some_and(|t| t.is_test))
            .map(|e| module_bucket(&e.target))
            .filter(|b| b != &module_bucket(rel))
            .collect();
        let base_buckets: BTreeSet<String> = base_targets
            .as_ref()
            .map(|targets| {
                targets
                    .iter()
                    .filter(|t| !index.files.get(*t).is_some_and(|rf| rf.is_test))
                    .map(|t| module_bucket(t))
                    .filter(|b| b != &module_bucket(rel))
                    .collect()
            })
            .unwrap_or_default();
        let newly_added_buckets: Vec<String> =
            head_buckets.difference(&base_buckets).cloned().collect();
        if newly_added_buckets.len() > max_fanout {
            out.push(Finding {
                direction: CheckDirection::Deps,
                rule: "deps.fanout_spike".to_string(),
                severity: Severity::Warning,
                file: rel.to_string(),
                line: 1,
                end_line: 1,
                message: format!(
                    "adds {} new module bucket dependencies (limit: {max_fanout})",
                    newly_added_buckets.len()
                ),
                related: newly_added_buckets,
            });
        }

        if let Some(adj_edges) = adj.get(rel) {
            for &(target, line) in adj_edges {
                let is_new_edge = base_targets
                    .as_ref()
                    .is_none_or(|prev| !prev.contains(target));
                if !is_new_edge {
                    continue;
                }
                if let Some(cycle) = shortest_cycle_from_edge(&adj, rel, target, None)
                    && seen_cycles.insert(cycle.clone())
                {
                    out.push(Finding {
                        direction: CheckDirection::Deps,
                        rule: "deps.cycle".to_string(),
                        severity: Severity::Error,
                        file: rel.to_string(),
                        line,
                        end_line: line,
                        message: format!("introduces dependency cycle: {}", cycle.join(" -> ")),
                        related: cycle,
                    });
                }
            }
        }
    }

    (out, prod_changed.len())
}

fn tarjan_sccs<'a>(
    nodes: &[&'a str],
    adj: &HashMap<&'a str, Vec<(&'a str, usize)>>,
) -> Vec<Vec<&'a str>> {
    struct State<'a> {
        index: usize,
        indices: HashMap<&'a str, usize>,
        lowlink: HashMap<&'a str, usize>,
        on_stack: HashSet<&'a str>,
        stack: Vec<&'a str>,
        sccs: Vec<Vec<&'a str>>,
    }

    enum Frame<'a> {
        Enter(&'a str),
        AfterEdge { v: &'a str, w: &'a str, next_idx: usize },
    }

    let mut st = State {
        index: 0,
        indices: HashMap::with_capacity(nodes.len()),
        lowlink: HashMap::with_capacity(nodes.len()),
        on_stack: HashSet::with_capacity(nodes.len()),
        stack: Vec::new(),
        sccs: Vec::new(),
    };

    for &start in nodes {
        if st.indices.contains_key(start) {
            continue;
        }
        let mut frames = vec![Frame::Enter(start)];
        while let Some(frame) = frames.pop() {
            match frame {
                Frame::Enter(v) => {
                    st.indices.insert(v, st.index);
                    st.lowlink.insert(v, st.index);
                    st.index += 1;
                    st.stack.push(v);
                    st.on_stack.insert(v);
                    frames.push(Frame::AfterEdge {
                        v,
                        w: "",
                        next_idx: 0,
                    });
                }
                Frame::AfterEdge { v, w, next_idx } => {
                    if !w.is_empty() {
                        let w_low = st.lowlink[w];
                        let v_low = st.lowlink[v];
                        if w_low < v_low {
                            st.lowlink.insert(v, w_low);
                        }
                    }
                    let neighbors = adj.get(v).map(Vec::as_slice).unwrap_or(&[]);
                    let mut idx = next_idx;
                    let mut pushed_child = false;
                    while idx < neighbors.len() {
                        let candidate = neighbors[idx].0;
                        idx += 1;
                        if !st.indices.contains_key(candidate) {
                            frames.push(Frame::AfterEdge {
                                v,
                                w: candidate,
                                next_idx: idx,
                            });
                            frames.push(Frame::Enter(candidate));
                            pushed_child = true;
                            break;
                        } else if st.on_stack.contains(candidate) {
                            let cand_idx = st.indices[candidate];
                            let v_low = st.lowlink[v];
                            if cand_idx < v_low {
                                st.lowlink.insert(v, cand_idx);
                            }
                        }
                    }
                    if !pushed_child && st.lowlink[v] == st.indices[v] {
                        let mut comp = Vec::new();
                        while let Some(member) = st.stack.pop() {
                            st.on_stack.remove(member);
                            comp.push(member);
                            if member == v {
                                break;
                            }
                        }
                        if comp.len() >= 2 {
                            st.sccs.push(comp);
                        }
                    }
                }
            }
        }
    }

    st.sccs
}

/// Run `deps` across the entire repository index using Tarjan SCC cycle detection.
pub fn run_full(index: &RepoIndex, config: Option<&LayersConfig>) -> (Vec<Finding>, usize) {
    let mut out = Vec::new();
    let mut prod_nodes: Vec<&str> = Vec::new();

    for (rel, rf) in &index.files {
        if rf.is_test {
            continue;
        }
        prod_nodes.push(rel.as_str());
        let edges = index.forward.get(rel).map(Vec::as_slice).unwrap_or(&[]);
        check_edges_for_file(config, index, rel, edges, &mut out);
    }

    let adj = build_prod_adj(index);
    let mut seen_cycles: HashSet<Vec<String>> = HashSet::new();
    for scc in tarjan_sccs(&prod_nodes, &adj) {
        let mut sorted_scc = scc;
        sorted_scc.sort_unstable();
        let allowed: HashSet<&str> = sorted_scc.iter().copied().collect();
        let root = sorted_scc[0];
        if let Some(edges) = adj.get(root) {
            for &(nxt, line) in edges {
                if allowed.contains(nxt)
                    && let Some(cycle) = shortest_cycle_from_edge(&adj, root, nxt, Some(&allowed))
                    && seen_cycles.insert(cycle.clone())
                {
                    out.push(Finding {
                        direction: CheckDirection::Deps,
                        rule: "deps.cycle".to_string(),
                        severity: Severity::Error,
                        file: root.to_string(),
                        line,
                        end_line: line,
                        message: format!("dependency cycle: {}", cycle.join(" -> ")),
                        related: cycle,
                    });
                    break;
                }
            }
        }
    }

    (out, prod_nodes.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discover::walk_repo_files;

    #[test]
    fn incremental_reports_only_newly_introduced_cycles_and_fanout_spikes() {
        let dir = std::env::temp_dir().join(format!("ub_check_deps_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let a_base = "import { b } from './b';\nexport const a = () => b();\n";
        let b_base = "import { a } from './a';\nexport const b = () => 1;\n";
        let c_head = "import { a } from './a';\nexport const c = () => a();\n";
        std::fs::write(dir.join("src/a.ts"), format!("{a_base}import {{ c }} from './c';\n"))
            .unwrap();
        std::fs::write(dir.join("src/b.ts"), b_base).unwrap();
        std::fs::write(dir.join("src/c.ts"), c_head).unwrap();

        let files = walk_repo_files(&dir, &[]);
        let index = RepoIndex::build(&dir, files.clone(), false);

        let a_file = files.iter().find(|f| f.rel_posix == "src/a.ts").unwrap().clone();
        let mut base = HashMap::new();
        base.insert("src/a.ts".to_string(), a_base.to_string());

        let (inc_findings, _) = run_incremental(&index, &[a_file], &base, None, DEFAULT_MAX_FANOUT);
        let cycle_msgs: Vec<&str> = inc_findings
            .iter()
            .filter(|f| f.rule == "deps.cycle")
            .map(|f| f.message.as_str())
            .collect();
        assert_eq!(cycle_msgs.len(), 1);
        assert!(cycle_msgs[0].contains("src/c.ts"));
        assert!(!cycle_msgs[0].contains("src/b.ts"));

        let (full_findings, _) = run_full(&index, None);
        assert!(full_findings.iter().any(|f| f.rule == "deps.cycle"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
