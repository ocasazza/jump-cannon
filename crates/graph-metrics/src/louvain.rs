use crate::csr::GraphCsr;
use rand::{rngs::StdRng, Rng, SeedableRng};
use std::collections::{HashMap, HashSet};
use vault_data::VaultGraph;

pub(crate) struct LouvainResult {
    pub(crate) community: Vec<usize>,
    pub(crate) num_communities: usize,
    pub(crate) community_levels: Vec<Vec<u32>>,
}

pub(crate) fn louvain_from_csr(csr: &GraphCsr, max_outer_iter: usize) -> LouvainResult {
    let n_orig = csr.n;
    if n_orig == 0 {
        return LouvainResult {
            community: Vec::new(),
            num_communities: 0,
            community_levels: vec![Vec::new()],
        };
    }

    // 1. Build initial undirected weighted adjacency from shared CSR,
    //    dropping self-loops and collapsing parallel edges into summed weights.
    let mut adj: Vec<Vec<(usize, f64)>> = Vec::with_capacity(n_orig);
    let mut scratch: Vec<u32> = Vec::new();
    let mut total_weight = 0.0f64;
    for i in 0..n_orig {
        scratch.clear();
        scratch.extend(
            csr.undir_neighbors(i)
                .iter()
                .copied()
                .filter(|&j| j as usize != i),
        );
        scratch.sort_unstable();
        let mut row: Vec<(usize, f64)> = Vec::new();
        for &j in &scratch {
            let ju = j as usize;
            total_weight += 1.0;
            match row.last_mut() {
                Some((last, acc)) if *last == ju => *acc += 1.0,
                _ => row.push((ju, 1.0)),
            }
        }
        adj.push(row);
    }

    // Handle the no-edges case explicitly.
    if total_weight <= 0.0 {
        return LouvainResult {
            community: (0..n_orig).collect(),
            num_communities: n_orig,
            community_levels: vec![(0..n_orig as u32).collect()],
        };
    }

    // 2. Outer loop: alternate phase 1 + phase 2.
    let mut levels: Vec<Vec<usize>> = Vec::new();
    let mut current_adj = adj;

    for _outer in 0..max_outer_iter {
        let community = phase1_local_optimization(&current_adj);
        let unique = unique_count(&community);

        if unique == current_adj.len() {
            // Nothing improved this level — stop without recording a useless level.
            break;
        }

        let (super_adj, _compact) = phase2_aggregate(&current_adj, &community);

        // Push the compacted community vector so level-walking maps to 0..k indices.
        let compacted = compact_community(&community);
        levels.push(compacted);
        current_adj = super_adj;

        if current_adj.len() <= 1 {
            break;
        }
    }

    // 3. Walk the level chain, snapshotting cumulative communities per pass.
    let mut running: Vec<usize> = (0..n_orig).collect();
    let mut snapshots: Vec<Vec<usize>> = Vec::with_capacity(levels.len());
    for level in &levels {
        for c in running.iter_mut() {
            *c = level[*c];
        }
        snapshots.push(compact_community(&running));
    }

    // 4. Assemble `community_levels` coarsest-first.
    let community_levels: Vec<Vec<u32>> = if snapshots.is_empty() {
        vec![(0..n_orig as u32).collect()]
    } else {
        snapshots
            .iter()
            .rev()
            .map(|snap| snap.iter().map(|&c| c as u32).collect())
            .collect()
    };

    let community: Vec<usize> = community_levels[0].iter().map(|&c| c as usize).collect();
    let num_communities = community_levels[0]
        .iter()
        .copied()
        .max()
        .map(|m| m as usize + 1)
        .unwrap_or(0);

    LouvainResult {
        community,
        num_communities,
        community_levels,
    }
}

pub fn compute_louvain(graph: &mut VaultGraph, max_outer_iter: usize) {
    if graph.nodes.is_empty() {
        graph.community_levels = vec![Vec::new()];
        return;
    }
    let csr = GraphCsr::from_graph(graph);
    let result = louvain_from_csr(&csr, max_outer_iter);
    for (i, node) in graph.nodes.values_mut().enumerate() {
        node.metrics.community = result.community[i];
    }
    graph.num_communities = result.num_communities;
    graph.community_levels = result.community_levels;
}

/// Phase 1: each node is moved to the neighbor community that maximizes
/// modularity gain. Iterates until no node moves (or guard hit).
///
/// Modularity gain (Blondel et al. 2008), with m = total edge weight = m2/2:
///     ΔQ(v → C) = k_v_in_C / m - ki[v] * sigma_tot[C] / (2 m^2)
/// where k_v_in_C is the sum of weights from v to nodes in C, computed
/// AFTER v has been removed from its current community (so sigma_tot[cv]
/// excludes ki[v] when evaluating "stay in cv").
fn phase1_local_optimization(adj: &[Vec<(usize, f64)>]) -> Vec<usize> {
    let n = adj.len();
    let mut community: Vec<usize> = (0..n).collect();

    let ki: Vec<f64> = adj
        .iter()
        .map(|nbrs| nbrs.iter().map(|(_, w)| *w).sum())
        .collect();
    let m2: f64 = ki.iter().sum::<f64>(); // 2m for undirected
    let m: f64 = m2 / 2.0;

    if m <= 0.0 {
        return community;
    }

    let mut sigma_tot: Vec<f64> = ki.clone();
    let mut k_v_to_c = vec![0.0f64; n];
    let mut seen = vec![false; n];
    let mut touched: Vec<usize> = Vec::new();
    // Random tie-breaks find higher-modularity partitions than first-seen
    // ones; the fixed seed keeps the result identical across runs.
    let mut rng = StdRng::seed_from_u64(0x10_0b_a1);
    let mut changed = true;
    let mut guard = 0usize;
    while changed && guard < 50 {
        changed = false;
        guard += 1;

        for v in 0..n {
            let cv = community[v];

            // Sum of edge weights from v to each neighbor community.
            // Self-loops are stored with weight 2*w (doubled per the
            // undirected-adjacency convention used by ki); halve when
            // counting them as a single edge into v's own community.
            for &(u, w) in &adj[v] {
                let cu = community[u];
                let contrib = if u == v { w * 0.5 } else { w };
                if !seen[cu] {
                    seen[cu] = true;
                    touched.push(cu);
                }
                k_v_to_c[cu] += contrib;
            }

            // Remove v from its current community.
            sigma_tot[cv] -= ki[v];

            // Evaluate gain for each candidate community (including cv).
            // Default best = stay in cv with gain 0 (pre-move modularity reference).
            let mut best_c = cv;
            let mut best_gain = 0.0f64;
            let mut ties = 0u32;

            for &c in &touched {
                let gain = k_v_to_c[c] / m - ki[v] * sigma_tot[c] / (2.0 * m * m);
                if gain > best_gain {
                    best_gain = gain;
                    best_c = c;
                    ties = 1;
                } else if gain == best_gain && ties > 0 {
                    // Reservoir sampling: each tied community wins with p = 1/ties.
                    ties += 1;
                    if rng.gen_range(0..ties) == 0 {
                        best_c = c;
                    }
                }
            }
            for &c in &touched {
                k_v_to_c[c] = 0.0;
                seen[c] = false;
            }
            touched.clear();

            // Insert v into best community.
            sigma_tot[best_c] += ki[v];
            if best_c != cv {
                community[v] = best_c;
                changed = true;
            }
        }
    }

    community
}

/// Phase 2: aggregate `adj` into a super-graph where each community in
/// `community` becomes one node. Self-loops carry intra-community weight.
fn phase2_aggregate(
    adj: &[Vec<(usize, f64)>],
    community: &[usize],
) -> (Vec<Vec<(usize, f64)>>, HashMap<usize, usize>) {
    let mut compact: HashMap<usize, usize> = HashMap::new();
    let mut next_id = 0usize;
    let comm_compacted: Vec<usize> = community
        .iter()
        .map(|c| {
            *compact.entry(*c).or_insert_with(|| {
                let v = next_id;
                next_id += 1;
                v
            })
        })
        .collect();
    let k = next_id;

    let mut super_adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); k];
    for (i, nbrs) in adj.iter().enumerate() {
        let ci = comm_compacted[i];
        for &(j, w) in nbrs {
            let cj = comm_compacted[j];
            // Each undirected edge is present as (i,j) AND (j,i) in adj.
            // Halving here yields total edge weight for inter-community
            // pairs and intra-community weight for self-loops (standard
            // undirected self-loop convention: each loop contributes twice
            // to its endpoint's degree, so the halved-sum equals the
            // intra-community edge weight, and degree gets 2× back via
            // both nbr entries summing without halving — but we DO halve,
            // matching the undirected adjacency convention used by phase1
            // where ki = sum(w) over the doubled adjacency = 2m).
            super_adj[ci].push((cj, w * 0.5));
        }
    }
    let mut super_adj: Vec<Vec<(usize, f64)>> = super_adj.into_iter().map(merge_sorted).collect();

    // For phase1 to see ki = 2m at the next level, self-loops must be
    // counted twice in the per-node degree. Convert: store self-loop weight
    // s, but emit it as a single (i,i,2s) entry so iteration yields 2s for
    // ki. We've halved above; double self-loops to restore the "edge
    // appears twice" convention.
    for (i, nbrs) in super_adj.iter_mut().enumerate() {
        if let Some((_, w)) = nbrs.iter_mut().find(|(j, _)| *j == i) {
            *w *= 2.0;
        }
    }

    (super_adj, compact)
}

/// Sort a neighbour list by index and sum the weights of repeated neighbours.
fn merge_sorted(mut nbrs: Vec<(usize, f64)>) -> Vec<(usize, f64)> {
    nbrs.sort_by_key(|&(j, _)| j);
    let mut out: Vec<(usize, f64)> = Vec::with_capacity(nbrs.len());
    for (j, w) in nbrs {
        match out.last_mut() {
            Some((last, acc)) if *last == j => *acc += w,
            _ => out.push((j, w)),
        }
    }
    out
}

fn compact_community(community: &[usize]) -> Vec<usize> {
    let mut compact: HashMap<usize, usize> = HashMap::new();
    let mut next_id = 0usize;
    community
        .iter()
        .map(|c| {
            *compact.entry(*c).or_insert_with(|| {
                let v = next_id;
                next_id += 1;
                v
            })
        })
        .collect()
}

fn unique_count(community: &[usize]) -> usize {
    community.iter().copied().collect::<HashSet<_>>().len()
}
