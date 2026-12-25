//! Test routing: tiered depth partitioning, baseline hit-probe per-test coverage routing,
//! and fastest-killer-first ordering across workers.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use crate::path_util::{relative_posix, resolve_path};
use crate::probe::ProbePlan;
use crate::sources::DiscoverProvider;
use crate::vitest::{RouteSpec, SpecDiag, TestCaseDiag};

/// Spec files partitioned by import-graph distance from the mutated target file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TieredSpecs {
    /// Depth-1 co-located or stem-matching direct spec(s) (e.g. `foo.spec.ts` for `foo.ts` / `foo.helpers.ts`).
    pub tier0_colocated: Vec<String>,
    /// Other depth-1 direct importer specs.
    pub tier1_direct: Vec<String>,
    /// Depth == 2 importer specs (1 hop through a direct importer).
    pub tier2_depth2: Vec<String>,
    /// Depth >= 3 transitive importer specs (often app-wide integration suites).
    pub tier3_deep: Vec<String>,
}

impl TieredSpecs {
    /// Return ordered non-empty escalation tiers up to unbounded depth: `[Tier0, Tier1, Tier2+Tier3]`.
    pub fn escalation_tiers(&self) -> Vec<Vec<String>> {
        let mut tiers = self.depth2_tiers();
        if !self.tier3_deep.is_empty() {
            if let Some(last) = tiers.last_mut()
                && !self.tier2_depth2.is_empty()
            {
                last.extend(self.tier3_deep.iter().cloned());
            } else {
                tiers.push(self.tier3_deep.clone());
            }
        }
        tiers
    }

    /// Return ordered non-empty escalation tiers capped at depth <= 2: `[Tier0, Tier1, Tier2(depth==2)]`.
    pub fn depth2_tiers(&self) -> Vec<Vec<String>> {
        let mut tiers = self.direct_tiers();
        if !self.tier2_depth2.is_empty() {
            tiers.push(self.tier2_depth2.clone());
        }
        tiers
    }

    /// Return ordered non-empty escalation tiers capped at depth <= 1: `[Tier0, Tier1]`.
    /// Falls back to depth==2 / deep if depth-1 is completely empty.
    pub fn direct_tiers(&self) -> Vec<Vec<String>> {
        let mut tiers = Vec::new();
        if !self.tier0_colocated.is_empty() {
            tiers.push(self.tier0_colocated.clone());
        }
        if !self.tier1_direct.is_empty() {
            tiers.push(self.tier1_direct.clone());
        }
        if tiers.is_empty() {
            if !self.tier2_depth2.is_empty() {
                tiers.push(self.tier2_depth2.clone());
            } else if !self.tier3_deep.is_empty() {
                tiers.push(self.tier3_deep.clone());
            }
        }
        tiers
    }
}

fn canonical_stem(path_str: &str) -> String {
    let file_name = path_str.rsplit('/').next().unwrap_or(path_str);
    let lower = file_name.to_ascii_lowercase();
    let no_ext = [
        ".spec.tsx",
        ".spec.ts",
        ".spec.jsx",
        ".spec.js",
        ".spec.mts",
        ".spec.mjs",
        ".test.tsx",
        ".test.ts",
        ".test.jsx",
        ".test.js",
        ".test.mts",
        ".test.mjs",
        ".tsx",
        ".ts",
        ".jsx",
        ".js",
        ".mts",
        ".mjs",
        ".vue",
    ]
    .iter()
    .find_map(|ext| lower.strip_suffix(ext))
    .unwrap_or(&lower);
    no_ext.to_string()
}

fn is_colocated_stem_match(source_rel: &str, spec_rel: &str) -> bool {
    let src_stem = canonical_stem(source_rel);
    let spec_stem = canonical_stem(spec_rel);
    if src_stem.is_empty() || spec_stem.is_empty() {
        return false;
    }
    if spec_stem == src_stem {
        return true;
    }
    // Match `foo.helpers.ts` -> `foo.spec.ts` or `foo.utils.ts` -> `foo.spec.ts`
    for suffix in [".helpers", ".helper", ".utils", ".util", "-helpers", "-utils"] {
        if let Some(base) = src_stem.strip_suffix(suffix)
            && spec_stem == base
        {
            return true;
        }
    }
    false
}

/// Partition test-file importers into Tier 0 (co-located direct), Tier 1 (other direct), and Tier 2 (transitive).
pub(crate) fn partition_tiered_specs<D: DiscoverProvider + ?Sized>(
    source_rel: &str,
    importers_depth: &HashMap<String, usize>,
    root: &Path,
    pkg_dir: &Path,
    discover: &D,
) -> TieredSpecs {
    let resolved_pkg = resolve_path(pkg_dir);
    let mut tier0 = BTreeSet::new();
    let mut tier1 = BTreeSet::new();
    let mut tier2 = BTreeSet::new();
    let mut tier3 = BTreeSet::new();

    for (rel, &depth) in importers_depth {
        let abs = root.join(rel);
        let Some(name) = abs.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !discover.is_test_filename(name) {
            continue;
        }
        let Some(pkg_rel) = relative_posix(&resolve_path(&abs), &resolved_pkg) else {
            continue;
        };
        if depth <= 1 {
            if is_colocated_stem_match(source_rel, &pkg_rel) {
                tier0.insert(pkg_rel);
            } else {
                tier1.insert(pkg_rel);
            }
        } else if depth == 2 {
            tier2.insert(pkg_rel);
        } else {
            tier3.insert(pkg_rel);
        }
    }

    TieredSpecs {
        tier0_colocated: tier0.into_iter().collect(),
        tier1_direct: tier1.into_iter().collect(),
        tier2_depth2: tier2.into_iter().collect(),
        tier3_deep: tier3.into_iter().collect(),
    }
}

/// Decision produced by `CoverageRouter` for executing one mutation site.
#[derive(Debug, Clone)]
pub(crate) enum SiteRoute {
    /// Run all specs in the current tier (shortest-first, with last-killer promoted).
    AllInTier,
    /// Probe confirmed zero tests in this tier reached this site -> skip execution (survived this tier).
    NotCoveredInTier,
    /// Sound infection probe confirmed zero tests in this tier infected this site -> skip (survived this tier).
    NotInfectedInTier,
    /// Run ONLY these specific covering specs / test IDs, ordered shortest-first + last-killer-first.
    Scoped(Vec<RouteSpec>),
}

/// Maximum number of disjoint mutants packed into a single Vitest run.
pub(crate) const MAX_PACKED_BATCH_SIZE: usize = 16;

#[derive(Debug, Clone, Default)]
struct SpecTouch {
    whole_spec: bool,
    test_ids: HashSet<String>,
}

/// One candidate site eligible for conflict-graph disjoint packing.
#[derive(Debug, Clone)]
pub(crate) struct PackedSiteEntry {
    pub local_idx: usize,
    pub orig_idx: usize,
    pub active_id: usize,
    pub routed: Vec<RouteSpec>,
}

/// Group of mutually non-interfering mutants executed together in one Vitest run.
#[derive(Debug, Clone)]
pub(crate) struct PackedBatch {
    pub sites: Vec<PackedSiteEntry>,
    pub union_routes: Vec<RouteSpec>,
}

/// Per-tier routing table built from baseline hit/infection-probe diagnostics + shared last-killer promotion.
pub(crate) struct CoverageRouter {
    /// Ordered shortest-first route per selected site index (or `None` = unprobed -> AllInTier).
    site_routes: Vec<Option<Vec<RouteSpec>>>,
    /// Whether `site_routes[idx]` came from a sound infection probe (empty => `NotInfectedInTier`).
    site_infection_sound: Vec<bool>,
    /// Full reachability (`hits` + `module_hits`) per selected site index for disjoint conflict checking.
    site_reach: Vec<Option<HashMap<String, SpecTouch>>>,
    /// Normalized rel paths of specs with `concurrent` tests (never packed).
    concurrent_specs: HashSet<String>,
    /// Shortest-first list of all specs observed in baseline (used when `AllInTier` has a promoted killer).
    all_specs_ordered: Vec<String>,
    /// Whether the probe collected at least one hit across the file (guards against broken/mocked probes).
    probe_active: bool,
    /// Last spec that killed a mutant in this tier (shared across parallel workers).
    last_killer_spec: Mutex<Option<String>>,
}

fn rel_key(path: &str) -> String {
    #[cfg(windows)]
    {
        path.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        path.to_string()
    }
}

fn sort_spec_diags(diagnostics: &[SpecDiag]) -> Vec<&SpecDiag> {
    let mut sorted: Vec<&SpecDiag> = diagnostics.iter().collect();
    sorted.sort_by(|a, b| {
        a.duration_ms
            .partial_cmp(&b.duration_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    sorted
}

fn any_file_probe_hit(plan: &ProbePlan, sorted_diags: &[&SpecDiag]) -> bool {
    let owned_ids: HashSet<usize> = plan.site_probe_ids.iter().flatten().copied().collect();
    if owned_ids.is_empty() {
        return false;
    }
    sorted_diags.iter().any(|diag| {
        diag.module_hits.iter().any(|id| owned_ids.contains(id))
            || diag
                .tests
                .iter()
                .any(|t| t.hits.iter().any(|id| owned_ids.contains(id)))
    })
}

fn route_for_spec_diag_by(
    diag: &SpecDiag,
    probe_id: usize,
    use_infects: bool,
) -> Option<RouteSpec> {
    let module_list = if use_infects {
        &diag.module_infects
    } else {
        &diag.module_hits
    };
    let hit_at_module_load = module_list.contains(&probe_id);
    let mut matching_tests: Vec<(&str, f64)> = diag
        .tests
        .iter()
        .filter(|t| {
            let ids = if use_infects { &t.infects } else { &t.hits };
            !t.id.is_empty() && ids.contains(&probe_id)
        })
        .map(|t| (t.id.as_str(), t.duration_ms))
        .collect();
    if !hit_at_module_load && matching_tests.is_empty() {
        return None;
    }
    if diag.has_concurrent || hit_at_module_load {
        return Some(RouteSpec {
            rel_path: diag.rel_path.clone(),
            test_ids: Vec::new(),
        });
    }
    matching_tests.sort_by(|a, b| {
        a.1.partial_cmp(&b.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(b.0))
    });
    let all_tests_covered = !diag.tests.is_empty() && matching_tests.len() >= diag.tests.len();
    Some(RouteSpec {
        rel_path: diag.rel_path.clone(),
        test_ids: if all_tests_covered {
            Vec::new()
        } else {
            matching_tests
                .into_iter()
                .map(|(id, _)| id.to_string())
                .collect()
        },
    })
}

fn collect_hit_test_ids(tests: &[TestCaseDiag], probe_id: usize) -> (HashSet<String>, bool) {
    let mut test_ids = HashSet::new();
    let mut unnamed_hit = false;
    for t in tests {
        if !t.hits.contains(&probe_id) {
            continue;
        }
        if t.id.is_empty() {
            unnamed_hit = true;
        } else {
            test_ids.insert(t.id.clone());
        }
    }
    (test_ids, unnamed_hit)
}

fn touch_for_spec_diag(diag: &SpecDiag, probe_id: usize) -> Option<SpecTouch> {
    let hit_at_module_load = diag.module_hits.contains(&probe_id);
    let (test_ids, unnamed_hit) = collect_hit_test_ids(&diag.tests, probe_id);
    if !hit_at_module_load && !unnamed_hit && test_ids.is_empty() {
        return None;
    }
    let all_covered = !diag.tests.is_empty() && test_ids.len() >= diag.tests.len();
    let whole_spec = hit_at_module_load || unnamed_hit || diag.has_concurrent || all_covered;
    Some(SpecTouch {
        whole_spec,
        test_ids,
    })
}

fn build_site_reach(sorted_diags: &[&SpecDiag], probe_id: usize) -> HashMap<String, SpecTouch> {
    let mut reach = HashMap::new();
    for diag in sorted_diags {
        if let Some(touch) = touch_for_spec_diag(diag, probe_id) {
            reach.insert(rel_key(&diag.rel_path), touch);
        }
    }
    reach
}

impl CoverageRouter {
    /// Build a per-test shortest-first routing table from baseline `SpecDiag`s and `ProbePlan`.
    pub fn build(probe_plan: Option<&ProbePlan>, diagnostics: &[SpecDiag]) -> Self {
        let sorted_diags = sort_spec_diags(diagnostics);
        let all_specs_ordered: Vec<String> = sorted_diags.iter().map(|d| d.rel_path.clone()).collect();
        let concurrent_specs: HashSet<String> = sorted_diags
            .iter()
            .filter(|d| d.has_concurrent)
            .map(|d| rel_key(&d.rel_path))
            .collect();
        let Some(plan) = probe_plan else {
            return Self::inactive(Vec::new(), all_specs_ordered, concurrent_specs);
        };
        let probe_loaded = sorted_diags.iter().any(|d| d.probe_loaded);
        if sorted_diags.is_empty() || (!any_file_probe_hit(plan, &sorted_diags) && !probe_loaded) {
            return Self::inactive(
                vec![None; plan.site_probe_ids.len()],
                all_specs_ordered,
                concurrent_specs,
            );
        }
        let site_infection_sound: Vec<bool> = (0..plan.site_probe_ids.len())
            .map(|idx| plan.site_infection_sound.get(idx).copied().unwrap_or(false))
            .collect();
        let site_routes = plan
            .site_probe_ids
            .iter()
            .enumerate()
            .map(|(idx, &opt_id)| {
                let use_infects = site_infection_sound[idx];
                opt_id.map(|probe_id| {
                    sorted_diags
                        .iter()
                        .filter_map(|diag| route_for_spec_diag_by(diag, probe_id, use_infects))
                        .collect()
                })
            })
            .collect();
        let site_reach = plan
            .site_probe_ids
            .iter()
            .map(|&opt_id| opt_id.map(|probe_id| build_site_reach(&sorted_diags, probe_id)))
            .collect();
        Self {
            site_routes,
            site_infection_sound,
            site_reach,
            concurrent_specs,
            all_specs_ordered,
            probe_active: true,
            last_killer_spec: Mutex::new(None),
        }
    }

    fn inactive(
        site_routes: Vec<Option<Vec<RouteSpec>>>,
        all_specs_ordered: Vec<String>,
        concurrent_specs: HashSet<String>,
    ) -> Self {
        let len = site_routes.len();
        Self {
            site_routes,
            site_infection_sound: vec![false; len],
            site_reach: vec![None; len],
            concurrent_specs,
            all_specs_ordered,
            probe_active: false,
            last_killer_spec: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub fn is_probe_active(&self) -> bool {
        self.probe_active
    }

    /// Record the spec that killed a mutant so subsequent sites try it first (when it covers them).
    pub fn record_killer(&self, spec_rel: &str) {
        if let Ok(mut guard) = self.last_killer_spec.lock() {
            *guard = Some(spec_rel.to_string());
        }
    }

    fn route_when_probe_inactive(&self, killer: Option<String>) -> SiteRoute {
        let Some(k) = killer else {
            return SiteRoute::AllInTier;
        };
        if self.all_specs_ordered.len() <= 1
            || !self.all_specs_ordered.iter().any(|s| same_rel(s, &k))
        {
            return SiteRoute::AllInTier;
        }
        let mut ordered = Vec::with_capacity(self.all_specs_ordered.len());
        ordered.push(RouteSpec {
            rel_path: k.clone(),
            test_ids: Vec::new(),
        });
        for s in &self.all_specs_ordered {
            if !same_rel(s, &k) {
                ordered.push(RouteSpec {
                    rel_path: s.clone(),
                    test_ids: Vec::new(),
                });
            }
        }
        SiteRoute::Scoped(ordered)
    }

    fn promote_killer_in_routes(base_routes: &[RouteSpec], killer: Option<String>) -> Vec<RouteSpec> {
        let mut routes = base_routes.to_vec();
        if let Some(k) = killer
            && let Some(pos) = routes.iter().position(|r| same_rel(&r.rel_path, &k))
            && pos > 0
        {
            let picked = routes.remove(pos);
            routes.insert(0, picked);
        }
        routes
    }

    /// Compute the ordered route for site index `site_idx`, promoting `last_killer_spec` when applicable.
    pub fn route_for_site(&self, site_idx: usize) -> SiteRoute {
        let killer = self.last_killer_spec.lock().ok().and_then(|g| g.clone());
        if !self.probe_active {
            return self.route_when_probe_inactive(killer);
        }
        let Some(Some(base_routes)) = self.site_routes.get(site_idx) else {
            return SiteRoute::AllInTier;
        };
        if base_routes.is_empty() {
            return if self.site_infection_sound.get(site_idx).copied().unwrap_or(false) {
                SiteRoute::NotInfectedInTier
            } else {
                SiteRoute::NotCoveredInTier
            };
        }
        SiteRoute::Scoped(Self::promote_killer_in_routes(base_routes, killer))
    }
}

fn routes_overlap_reach(routed: &[RouteSpec], reach: &HashMap<String, SpecTouch>) -> bool {
    for route in routed {
        let Some(touch) = reach.get(&rel_key(&route.rel_path)) else {
            continue;
        };
        if route.test_ids.is_empty() || touch.whole_spec {
            return true;
        }
        if route.test_ids.iter().any(|tid| touch.test_ids.contains(tid)) {
            return true;
        }
    }
    false
}

fn sites_conflict(
    a: &PackedSiteEntry,
    b: &PackedSiteEntry,
    reach_by_site: &[Option<HashMap<String, SpecTouch>>],
) -> bool {
    let Some(reach_a) = reach_by_site.get(a.local_idx).and_then(Option::as_ref) else {
        return true;
    };
    let Some(reach_b) = reach_by_site.get(b.local_idx).and_then(Option::as_ref) else {
        return true;
    };
    routes_overlap_reach(&a.routed, reach_b) || routes_overlap_reach(&b.routed, reach_a)
}

fn is_packable_entry(entry: &PackedSiteEntry, router: &CoverageRouter) -> bool {
    if !router.probe_active || entry.active_id == 0 || entry.routed.is_empty() {
        return false;
    }
    if !router
        .site_reach
        .get(entry.local_idx)
        .is_some_and(Option::is_some)
    {
        return false;
    }
    !entry
        .routed
        .iter()
        .any(|r| router.concurrent_specs.contains(&rel_key(&r.rel_path)))
}

fn merge_route_specs(union: &mut Vec<RouteSpec>, incoming: &[RouteSpec]) {
    for inc in incoming {
        if let Some(existing) = union.iter_mut().find(|r| same_rel(&r.rel_path, &inc.rel_path)) {
            if existing.test_ids.is_empty() || inc.test_ids.is_empty() {
                existing.test_ids.clear();
                continue;
            }
            for tid in &inc.test_ids {
                if !existing.test_ids.contains(tid) {
                    existing.test_ids.push(tid.clone());
                }
            }
        } else {
            union.push(inc.clone());
        }
    }
}

fn build_packed_batch(sites: Vec<PackedSiteEntry>) -> PackedBatch {
    let mut union_routes = Vec::new();
    for entry in &sites {
        merge_route_specs(&mut union_routes, &entry.routed);
    }
    PackedBatch {
        sites,
        union_routes,
    }
}

/// Partition scoped candidate sites into conflict-free batches (max `MAX_PACKED_BATCH_SIZE` each)
/// using greedy graph coloring against FULL reachability (`hits` + `module_hits`).
pub(crate) fn pack_disjoint_sites(
    router: &CoverageRouter,
    candidates: Vec<PackedSiteEntry>,
) -> Vec<PackedBatch> {
    let mut batches: Vec<Vec<PackedSiteEntry>> = Vec::new();
    let mut singles: Vec<PackedSiteEntry> = Vec::new();
    for entry in candidates {
        if !is_packable_entry(&entry, router) {
            singles.push(entry);
            continue;
        }
        let target = batches.iter_mut().find(|group| {
            group.len() < MAX_PACKED_BATCH_SIZE
                && group
                    .iter()
                    .all(|other| !sites_conflict(&entry, other, &router.site_reach))
        });
        match target {
            Some(group) => group.push(entry),
            None => batches.push(vec![entry]),
        }
    }
    let mut out: Vec<PackedBatch> = batches.into_iter().map(build_packed_batch).collect();
    out.extend(singles.into_iter().map(|e| build_packed_batch(vec![e])));
    out
}

fn same_rel(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vitest::TestCaseDiag;

    struct DummyDiscover;
    impl DiscoverProvider for DummyDiscover {
        fn language_of(&self, _path: &Path) -> Option<&'static str> {
            Some("typescript")
        }
        fn is_test_filename(&self, file_name: &str) -> bool {
            file_name.ends_with(".spec.ts")
        }
        fn skip_dirs(&self) -> &[&str] {
            &[]
        }
        fn test_dirs(&self) -> &[&str] {
            &[]
        }
    }

    #[test]
    fn partitions_colocated_direct_and_transitive_specs() {
        let root = std::env::temp_dir().join(format!("mutator_routing_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut depths = HashMap::new();
        depths.insert("src/stores/__tests__/blacklist.spec.ts".into(), 1);
        depths.insert("src/composables/__tests__/other.spec.ts".into(), 1);
        depths.insert("src/pages/__tests__/app.spec.ts".into(), 3);
        depths.insert("src/composables/other.ts".into(), 1);

        let tiered = partition_tiered_specs(
            "src/stores/blacklist.ts",
            &depths,
            &root,
            &root,
            &DummyDiscover,
        );
        assert_eq!(tiered.tier0_colocated, vec!["src/stores/__tests__/blacklist.spec.ts"]);
        assert_eq!(tiered.tier1_direct, vec!["src/composables/__tests__/other.spec.ts"]);
        assert!(tiered.tier2_depth2.is_empty());
        assert_eq!(tiered.tier3_deep, vec!["src/pages/__tests__/app.spec.ts"]);
        assert_eq!(tiered.escalation_tiers().len(), 3);
        assert_eq!(tiered.depth2_tiers().len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn router_orders_shortest_first_and_promotes_last_killer() {
        let plan = ProbePlan {
            instrumented: vec![],
            site_probe_ids: vec![Some(0), Some(1), Some(2)],
            site_infection_sound: vec![false, false, false],
            probe_count: 3,
        };
        let diags = vec![
            SpecDiag {
                rel_path: "slow.spec.ts".into(),
                duration_ms: 500.0,
                has_concurrent: false,
                probe_loaded: false,
                module_hits: vec![],
                module_infects: vec![],
                tests: vec![
                    TestCaseDiag {
                        id: "s_0".into(),
                        duration_ms: 300.0,
                        hits: vec![0, 1],
                        infects: vec![],
                    },
                    TestCaseDiag {
                        id: "s_1".into(),
                        duration_ms: 200.0,
                        hits: vec![],
                        infects: vec![],
                    },
                ],
            },
            SpecDiag {
                rel_path: "fast.spec.ts".into(),
                duration_ms: 20.0,
                has_concurrent: false,
                probe_loaded: false,
                module_hits: vec![],
                module_infects: vec![],
                tests: vec![
                    TestCaseDiag {
                        id: "f_0".into(),
                        duration_ms: 15.0,
                        hits: vec![0],
                        infects: vec![],
                    },
                    TestCaseDiag {
                        id: "f_1".into(),
                        duration_ms: 5.0,
                        hits: vec![0],
                        infects: vec![],
                    },
                ],
            },
        ];

        let router = CoverageRouter::build(Some(&plan), &diags);
        assert!(router.is_probe_active());

        // Site 0 covered by fast (all tests -> empty test_ids) and slow (only s_0). Fast comes first!
        match router.route_for_site(0) {
            SiteRoute::Scoped(routes) => {
                assert_eq!(routes.len(), 2);
                assert_eq!(routes[0].rel_path, "fast.spec.ts");
                assert!(routes[0].test_ids.is_empty());
                assert_eq!(routes[1].rel_path, "slow.spec.ts");
                assert_eq!(routes[1].test_ids, vec!["s_0"]);
            }
            other => panic!("unexpected route: {other:?}"),
        }

        // Site 1 covered only by slow.spec.ts test s_0.
        match router.route_for_site(1) {
            SiteRoute::Scoped(routes) => {
                assert_eq!(routes.len(), 1);
                assert_eq!(routes[0].rel_path, "slow.spec.ts");
                assert_eq!(routes[0].test_ids, vec!["s_0"]);
            }
            other => panic!("unexpected route: {other:?}"),
        }

        // Site 2 never hit in baseline -> NotCoveredInTier!
        assert!(matches!(router.route_for_site(2), SiteRoute::NotCoveredInTier));

        // Promote slow.spec.ts as killer -> now site 0 tries slow.spec.ts first!
        router.record_killer("slow.spec.ts");
        match router.route_for_site(0) {
            SiteRoute::Scoped(routes) => {
                assert_eq!(routes[0].rel_path, "slow.spec.ts");
                assert_eq!(routes[1].rel_path, "fast.spec.ts");
            }
            other => panic!("unexpected route: {other:?}"),
        }
    }

    #[test]
    fn infection_routing_skips_uninfected_and_scopes_to_infecting_tests() {
        let plan = ProbePlan {
            instrumented: vec![],
            site_probe_ids: vec![Some(10), Some(11), Some(12)],
            site_infection_sound: vec![true, true, false],
            probe_count: 3,
        };
        let diags = vec![SpecDiag {
            rel_path: "a.spec.ts".into(),
            duration_ms: 10.0,
            has_concurrent: false,
            probe_loaded: false,
            module_hits: vec![],
            module_infects: vec![],
            tests: vec![
                TestCaseDiag {
                    id: "t1".into(),
                    duration_ms: 5.0,
                    hits: vec![10, 11, 12],
                    infects: vec![10],
                },
                TestCaseDiag {
                    id: "t2".into(),
                    duration_ms: 5.0,
                    hits: vec![10, 11, 12],
                    infects: vec![],
                },
            ],
        }];
        let router = CoverageRouter::build(Some(&plan), &diags);
        // Site 0: hit by t1 & t2, infected only by t1 -> Scoped(["t1"]).
        match router.route_for_site(0) {
            SiteRoute::Scoped(routes) => {
                assert_eq!(routes.len(), 1);
                assert_eq!(routes[0].test_ids, vec!["t1"]);
            }
            other => panic!("expected infecting test route, got {other:?}"),
        }
        // Site 1: sound probe, hit by t1 & t2, zero infections -> NotInfectedInTier.
        assert!(matches!(router.route_for_site(1), SiteRoute::NotInfectedInTier));
        // Site 2: unsound probe, hit by t1 & t2, zero infections -> still runs whole spec.
        match router.route_for_site(2) {
            SiteRoute::Scoped(routes) => {
                assert_eq!(routes.len(), 1);
                assert!(routes[0].test_ids.is_empty());
            }
            other => panic!("unsound site must use hit routing, got {other:?}"),
        }
    }

    #[test]
    fn pack_disjoint_sites_separates_reachability_conflicts_concurrent_and_caps_size() {
        // Site 0: hits t1, infects t1
        // Site 1: hits t2, infects t2  -> disjoint from 0 (packed together!)
        // Site 2: hits t1 & t2, infects t2 -> conflicts with 0 AND 1 via full reachability!
        // Site 3: concurrent spec -> never packed!
        let plan = ProbePlan {
            instrumented: vec![],
            site_probe_ids: vec![Some(1), Some(2), Some(3), Some(4)],
            site_infection_sound: vec![true, true, true, true],
            probe_count: 4,
        };
        let diags = vec![
            SpecDiag {
                rel_path: "same.spec.ts".into(),
                duration_ms: 10.0,
                has_concurrent: false,
                probe_loaded: false,
                module_hits: vec![],
                module_infects: vec![],
                tests: vec![
                    TestCaseDiag {
                        id: "t1".into(),
                        duration_ms: 1.0,
                        hits: vec![1, 3],
                        infects: vec![1],
                    },
                    TestCaseDiag {
                        id: "t2".into(),
                        duration_ms: 1.0,
                        hits: vec![2, 3],
                        infects: vec![2, 3],
                    },
                    TestCaseDiag {
                        id: "t3".into(),
                        duration_ms: 1.0,
                        hits: vec![],
                        infects: vec![],
                    },
                ],
            },
            SpecDiag {
                rel_path: "conc.spec.ts".into(),
                duration_ms: 5.0,
                has_concurrent: true,
                probe_loaded: false,
                module_hits: vec![],
                module_infects: vec![],
                tests: vec![TestCaseDiag {
                    id: "c1".into(),
                    duration_ms: 1.0,
                    hits: vec![4],
                    infects: vec![4],
                }],
            },
        ];
        let router = CoverageRouter::build(Some(&plan), &diags);
        let candidates: Vec<PackedSiteEntry> = (0..4)
            .map(|i| match router.route_for_site(i) {
                SiteRoute::Scoped(routed) => PackedSiteEntry {
                    local_idx: i,
                    orig_idx: i,
                    active_id: i + 1,
                    routed,
                },
                other => panic!("expected scoped route for site {i}, got {other:?}"),
            })
            .collect();
        let batches = pack_disjoint_sites(&router, candidates);
        // Batch 0: [0, 1] merged into same.spec.ts [t1, t2]
        // Batch 1: [2] (conflicts with both 0 and 1 via reachability)
        // Batch 2: [3] (concurrent spec)
        assert_eq!(batches.len(), 3);
        let ids0: Vec<usize> = batches[0].sites.iter().map(|e| e.orig_idx).collect();
        assert_eq!(ids0, vec![0, 1]);
        assert_eq!(batches[0].union_routes.len(), 1);
        assert_eq!(batches[0].union_routes[0].test_ids, vec!["t1", "t2"]);
        assert_eq!(batches[1].sites.iter().map(|e| e.orig_idx).collect::<Vec<_>>(), vec![2]);
        assert_eq!(batches[2].sites.iter().map(|e| e.orig_idx).collect::<Vec<_>>(), vec![3]);

        // Cap at MAX_PACKED_BATCH_SIZE (16): 18 disjoint specs -> batches of 16 and 2.
        let many_plan = ProbePlan {
            instrumented: vec![],
            site_probe_ids: (0..18).map(Some).collect(),
            site_infection_sound: vec![true; 18],
            probe_count: 18,
        };
        let many_diags: Vec<SpecDiag> = (0..18)
            .map(|i| SpecDiag {
                rel_path: format!("s{i}.spec.ts"),
                duration_ms: 1.0,
                has_concurrent: false,
                probe_loaded: false,
                module_hits: vec![],
                module_infects: vec![],
                tests: vec![TestCaseDiag {
                    id: format!("id{i}"),
                    duration_ms: 1.0,
                    hits: vec![i],
                    infects: vec![i],
                }],
            })
            .collect();
        let many_router = CoverageRouter::build(Some(&many_plan), &many_diags);
        let many_cands: Vec<PackedSiteEntry> = (0..18)
            .map(|i| match many_router.route_for_site(i) {
                SiteRoute::Scoped(routed) => PackedSiteEntry {
                    local_idx: i,
                    orig_idx: i,
                    active_id: i + 1,
                    routed,
                },
                other => panic!("expected scoped route for {i}, got {other:?}"),
            })
            .collect();
        let many_batches = pack_disjoint_sites(&many_router, many_cands);
        assert_eq!(many_batches.len(), 2);
        assert_eq!(many_batches[0].sites.len(), MAX_PACKED_BATCH_SIZE);
        assert_eq!(many_batches[1].sites.len(), 2);
    }

    #[test]
    fn inactive_router_promotes_killer_and_touch_handles_unnamed_module_and_unprobed() {
        let inactive = CoverageRouter::build(
            None,
            &[
                SpecDiag {
                    rel_path: "fast.spec.ts".into(),
                    duration_ms: 5.0,
                    ..SpecDiag::default()
                },
                SpecDiag {
                    rel_path: "slow.spec.ts".into(),
                    duration_ms: 50.0,
                    ..SpecDiag::default()
                },
            ],
        );
        assert!(matches!(inactive.route_for_site(0), SiteRoute::AllInTier));
        inactive.record_killer("slow.spec.ts");
        match inactive.route_for_site(0) {
            SiteRoute::Scoped(routes) => {
                assert_eq!(routes[0].rel_path, "slow.spec.ts");
                assert_eq!(routes[1].rel_path, "fast.spec.ts");
            }
            other => panic!("expected killer-promoted route, got {other:?}"),
        }

        let plan = ProbePlan {
            instrumented: vec![],
            site_probe_ids: vec![Some(1), None, Some(2)],
            site_infection_sound: vec![false, false, false],
            probe_count: 2,
        };
        let diags = vec![SpecDiag {
            rel_path: "edge.spec.ts".into(),
            duration_ms: 10.0,
            has_concurrent: false,
            probe_loaded: false,
            module_hits: vec![],
            module_infects: vec![],
            tests: vec![
                TestCaseDiag {
                    id: String::new(),
                    duration_ms: 1.0,
                    hits: vec![1],
                    infects: vec![],
                },
                TestCaseDiag {
                    id: "named".into(),
                    duration_ms: 2.0,
                    hits: vec![],
                    infects: vec![],
                },
            ],
        }];
        let router = CoverageRouter::build(Some(&plan), &diags);
        assert!(matches!(router.route_for_site(1), SiteRoute::AllInTier));
        assert!(matches!(router.route_for_site(2), SiteRoute::NotCoveredInTier));
        let touch = touch_for_spec_diag(&diags[0], 1).expect("unnamed hit touch");
        assert!(touch.whole_spec);
    }

    #[test]
    fn zero_hits_distinguishes_probe_loaded_mock_tier_from_inactive_probe() {
        let plan = ProbePlan {
            instrumented: vec![],
            site_probe_ids: vec![Some(1)],
            site_infection_sound: vec![false],
            probe_count: 1,
        };
        let mocked_diag = vec![SpecDiag {
            rel_path: "mocked.spec.ts".into(),
            duration_ms: 5.0,
            probe_loaded: true,
            ..SpecDiag::default()
        }];
        let active_router = CoverageRouter::build(Some(&plan), &mocked_diag);
        assert!(active_router.is_probe_active());
        assert!(matches!(
            active_router.route_for_site(0),
            SiteRoute::NotCoveredInTier
        ));

        let legacy_diag = vec![SpecDiag {
            rel_path: "legacy.spec.ts".into(),
            duration_ms: 5.0,
            probe_loaded: false,
            ..SpecDiag::default()
        }];
        let inactive_router = CoverageRouter::build(Some(&plan), &legacy_diag);
        assert!(!inactive_router.is_probe_active());
        assert!(matches!(
            inactive_router.route_for_site(0),
            SiteRoute::AllInTier
        ));
    }
}
