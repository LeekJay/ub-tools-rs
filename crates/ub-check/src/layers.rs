use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::index::RepoIndex;

pub const DEFAULT_LAYERS_FILENAME: &str = ".ub-layers.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayerRule {
    pub name: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub allow: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DenyRule {
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayersConfig {
    pub version: u32,
    #[serde(default)]
    pub layers: Vec<LayerRule>,
    #[serde(default)]
    pub deny: Vec<DenyRule>,
}

fn match_segment_wildcard(pat: &[u8], txt: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star_p = None;
    let mut star_t = 0usize;
    while t < txt.len() {
        if p < pat.len() && pat[p] == txt[t] {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star_p = Some(p);
            star_t = t;
            p += 1;
        } else if let Some(sp) = star_p {
            p = sp + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star_p = None;
    let mut star_s = 0usize;
    while si < path.len() {
        if pi < pat.len() && pat[pi] == "**" {
            star_p = Some(pi);
            star_s = si;
            pi += 1;
        } else if pi < pat.len() && match_segment_wildcard(pat[pi].as_bytes(), path[si].as_bytes()) {
            pi += 1;
            si += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_s += 1;
            si = star_s;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == "**" {
        pi += 1;
    }
    pi == pat.len()
}

/// Glob match supporting `**` across segments and `*` within a segment on POSIX paths.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let norm_pat = pattern.replace('\\', "/");
    let norm_path = path.replace('\\', "/");
    let pat_segs: Vec<&str> = norm_pat.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = norm_path.split('/').filter(|s| !s.is_empty()).collect();
    match_segments(&pat_segs, &path_segs)
}

/// Load `.ub-layers.json` if present (or return an error if an explicit path is missing or invalid).
pub fn load_layers_config(
    root: &Path,
    explicit: Option<&Path>,
) -> Result<Option<LayersConfig>, String> {
    let path = match explicit {
        Some(p) => {
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                root.join(p)
            }
        }
        None => {
            let candidate = root.join(DEFAULT_LAYERS_FILENAME);
            if !candidate.exists() {
                return Ok(None);
            }
            candidate
        }
    };
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read layers config {}: {e}", path.display()))?;
    let cfg: LayersConfig = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid JSON in layers config {}: {e}", path.display()))?;
    Ok(Some(cfg))
}

/// Check if an edge violates either `deny` rules or `layers` allowlists.
pub fn check_edge(config: &LayersConfig, from_rel: &str, to_rel: &str) -> Option<String> {
    for deny in &config.deny {
        if glob_match(&deny.from, from_rel) && glob_match(&deny.to, to_rel) {
            return Some(deny.reason.clone().unwrap_or_else(|| {
                format!("denied dependency `{from_rel}` -> `{to_rel}`")
            }));
        }
    }

    let from_layer = config
        .layers
        .iter()
        .find(|layer| layer.paths.iter().any(|p| glob_match(p, from_rel)));
    let to_layer = config
        .layers
        .iter()
        .find(|layer| layer.paths.iter().any(|p| glob_match(p, to_rel)));

    if let (Some(src), Some(dst)) = (from_layer, to_layer)
        && src.name != dst.name
        && !src.allow.iter().any(|allowed| allowed == &dst.name)
    {
        return Some(format!(
            "layer `{}` cannot import layer `{}` ({} -> {})",
            src.name, dst.name, from_rel, to_rel
        ));
    }
    None
}

/// Assign a production file path to a coarse architectural bucket.
pub fn module_bucket(rel: &str) -> String {
    let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 && matches!(parts[0], "crates" | "packages" | "apps" | "libs") {
        return format!("{}/{}", parts[0], parts[1]);
    }
    if parts.len() >= 3 && parts[0] == "src" {
        return format!("src/{}", parts[1]);
    }
    if parts.len() >= 2 {
        return parts[0].to_string();
    }
    "root".to_string()
}

/// Generate a starter `.ub-layers.json` capturing observed module dependencies.
pub fn generate_starter_layers(index: &RepoIndex) -> LayersConfig {
    let mut buckets: BTreeSet<String> = BTreeSet::new();
    let mut allowed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for (rel, rf) in &index.files {
        if rf.is_test {
            continue;
        }
        let b = module_bucket(rel);
        buckets.insert(b.clone());
        allowed.entry(b.clone()).or_default().insert(b);
    }

    for (from_rel, edges) in &index.forward {
        if index.files.get(from_rel).is_some_and(|rf| rf.is_test) {
            continue;
        }
        let from_b = module_bucket(from_rel);
        for edge in edges {
            if index.files.get(&edge.target).is_some_and(|rf| rf.is_test) {
                continue;
            }
            let to_b = module_bucket(&edge.target);
            allowed.entry(from_b.clone()).or_default().insert(to_b);
        }
    }

    let layers = buckets
        .into_iter()
        .map(|bucket| {
            let paths = if bucket == "root" {
                vec!["*".to_string()]
            } else {
                vec![format!("{bucket}/**")]
            };
            let allow = allowed
                .get(&bucket)
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_else(|| vec![bucket.clone()]);
            LayerRule {
                name: bucket,
                paths,
                allow,
            }
        })
        .collect();

    LayersConfig {
        version: 1,
        layers,
        deny: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matcher_handles_double_and_single_stars() {
        assert!(glob_match("src/domain/**", "src/domain/order/calc.ts"));
        assert!(glob_match("src/domain/**", "src/domain/index.ts"));
        assert!(!glob_match("src/domain/**", "src/infra/db.ts"));
        assert!(glob_match("crates/*/src/*.rs", "crates/ub-check/src/lib.rs"));
        assert!(!glob_match("crates/*/src/*.rs", "crates/ub-check/src/sub/lib.rs"));
    }

    #[test]
    fn check_edge_catches_deny_and_layer_allow_violations() {
        let cfg = LayersConfig {
            version: 1,
            layers: vec![
                LayerRule {
                    name: "domain".to_string(),
                    paths: vec!["src/domain/**".to_string()],
                    allow: vec!["domain".to_string()],
                },
                LayerRule {
                    name: "infra".to_string(),
                    paths: vec!["src/infra/**".to_string()],
                    allow: vec!["infra".to_string(), "domain".to_string()],
                },
            ],
            deny: vec![DenyRule {
                from: "src/ui/**".to_string(),
                to: "src/db/**".to_string(),
                reason: Some("UI must call API, not DB".to_string()),
            }],
        };

        assert!(check_edge(&cfg, "src/infra/repo.ts", "src/domain/user.ts").is_none());
        assert!(check_edge(&cfg, "src/domain/user.ts", "src/infra/repo.ts").is_some());
        assert_eq!(
            check_edge(&cfg, "src/ui/page.tsx", "src/db/client.ts"),
            Some("UI must call API, not DB".to_string())
        );
    }
}
