use crate::csr::GraphCsr;
use vault_data::VaultGraph;

/// Core number of every node in the simple undirected graph underlying `csr`
/// (direction, parallel edges, and self-loops collapsed) by Batagelj–Zaversnik
/// bucket peeling in O(n + m).
pub(crate) fn kcore_from_csr(csr: &GraphCsr) -> Vec<usize> {
    let n = csr.n;
    if n == 0 {
        return Vec::new();
    }

    // Build a flat simple-undirected CSR (no self-loops, no parallel edges).
    let mut simple_offsets = Vec::with_capacity(n + 1);
    let mut simple_neighbors = Vec::with_capacity(csr.undir_neighbors.len());
    let mut deg = Vec::with_capacity(n);
    simple_offsets.push(0u32);
    for v in 0..n {
        let start = simple_neighbors.len();
        simple_neighbors.extend(
            csr.undir_neighbors(v)
                .iter()
                .copied()
                .filter(|&u| u as usize != v),
        );
        simple_neighbors[start..].sort_unstable();
        let mut write = start;
        for read in start..simple_neighbors.len() {
            if write == start || simple_neighbors[read] != simple_neighbors[write - 1] {
                simple_neighbors[write] = simple_neighbors[read];
                write += 1;
            }
        }
        simple_neighbors.truncate(write);
        deg.push(write - start);
        simple_offsets.push(write as u32);
    }

    // `order` holds nodes sorted by current degree; `bin_start[d]` is the
    // first slot of degree-d nodes and `pos[v]` is v's slot.
    let max_deg = deg.iter().copied().max().unwrap_or(0);
    let mut bin_start = vec![0usize; max_deg + 1];
    for &d in &deg {
        bin_start[d] += 1;
    }
    let mut start = 0;
    for slot in bin_start.iter_mut() {
        let count = *slot;
        *slot = start;
        start += count;
    }
    let mut pos = vec![0usize; n];
    let mut order = vec![0usize; n];
    {
        let mut next = bin_start.clone();
        for v in 0..n {
            pos[v] = next[deg[v]];
            order[pos[v]] = v;
            next[deg[v]] += 1;
        }
    }

    for i in 0..n {
        let v = order[i];
        let nb_start = simple_offsets[v] as usize;
        let nb_end = simple_offsets[v + 1] as usize;
        for &u_u32 in &simple_neighbors[nb_start..nb_end] {
            let u = u_u32 as usize;
            if deg[u] > deg[v] {
                let du = deg[u];
                let first = bin_start[du];
                let w = order[first];
                if w != u {
                    order.swap(pos[u], first);
                    pos[w] = pos[u];
                    pos[u] = first;
                }
                bin_start[du] += 1;
                deg[u] -= 1;
            }
        }
    }

    deg
}

pub fn compute_kcore(graph: &mut VaultGraph) {
    if graph.nodes.is_empty() {
        return;
    }
    let csr = GraphCsr::from_graph(graph);
    let deg = kcore_from_csr(&csr);
    for (i, node) in graph.nodes.values_mut().enumerate() {
        node.metrics.kcore = deg[i];
    }
}
