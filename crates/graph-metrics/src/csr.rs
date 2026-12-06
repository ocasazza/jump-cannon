use std::collections::HashMap;
use vault_data::VaultGraph;

/// Shared compact directed + undirected CSR built once from a `VaultGraph`
/// without cloning node ID strings.
pub(crate) struct GraphCsr {
    pub(crate) n: usize,
    pub(crate) in_deg: Vec<usize>,
    pub(crate) out_deg: Vec<usize>,
    pub(crate) out_offsets: Vec<u32>,
    pub(crate) out_neighbors: Vec<u32>,
    pub(crate) undir_offsets: Vec<u32>,
    pub(crate) undir_neighbors: Vec<u32>,
}

impl GraphCsr {
    pub(crate) fn from_graph(graph: &VaultGraph) -> Self {
        let n = graph.nodes.len();
        if n == 0 {
            return Self {
                n: 0,
                in_deg: Vec::new(),
                out_deg: Vec::new(),
                out_offsets: vec![0],
                out_neighbors: Vec::new(),
                undir_offsets: vec![0],
                undir_neighbors: Vec::new(),
            };
        }

        let id_to_idx: HashMap<&str, u32> = graph
            .nodes
            .keys()
            .enumerate()
            .map(|(i, id)| (id.as_str(), i as u32))
            .collect();

        let mut in_deg = vec![0usize; n];
        let mut out_deg = vec![0usize; n];
        let mut dir_counts = vec![0u32; n];
        let mut undir_counts = vec![0u32; n];
        let mut resolved = Vec::with_capacity(graph.edges.len());

        for edge in &graph.edges {
            let s = id_to_idx.get(edge.source.as_str()).copied();
            let t = id_to_idx.get(edge.target.as_str()).copied();
            if let Some(si) = s {
                out_deg[si as usize] += 1;
            }
            if let Some(ti) = t {
                in_deg[ti as usize] += 1;
            }
            if let (Some(si), Some(ti)) = (s, t) {
                dir_counts[si as usize] += 1;
                undir_counts[si as usize] += 1;
                undir_counts[ti as usize] += 1;
                resolved.push((si, ti));
            }
        }

        let mut out_offsets = Vec::with_capacity(n + 1);
        let mut total_dir = 0u32;
        out_offsets.push(0);
        for &c in &dir_counts {
            total_dir += c;
            out_offsets.push(total_dir);
        }

        let mut undir_offsets = Vec::with_capacity(n + 1);
        let mut total_undir = 0u32;
        undir_offsets.push(0);
        for &c in &undir_counts {
            total_undir += c;
            undir_offsets.push(total_undir);
        }

        let mut out_neighbors = vec![0u32; total_dir as usize];
        let mut undir_neighbors = vec![0u32; total_undir as usize];
        let mut out_cursor = out_offsets[..n].to_vec();
        let mut undir_cursor = undir_offsets[..n].to_vec();

        for (si, ti) in resolved {
            let s = si as usize;
            let t = ti as usize;
            out_neighbors[out_cursor[s] as usize] = ti;
            out_cursor[s] += 1;

            undir_neighbors[undir_cursor[s] as usize] = ti;
            undir_cursor[s] += 1;
            undir_neighbors[undir_cursor[t] as usize] = si;
            undir_cursor[t] += 1;
        }

        Self {
            n,
            in_deg,
            out_deg,
            out_offsets,
            out_neighbors,
            undir_offsets,
            undir_neighbors,
        }
    }

    #[inline]
    pub(crate) fn out_neighbors(&self, u: usize) -> &[u32] {
        let start = self.out_offsets[u] as usize;
        let end = self.out_offsets[u + 1] as usize;
        &self.out_neighbors[start..end]
    }

    #[inline]
    pub(crate) fn undir_neighbors(&self, u: usize) -> &[u32] {
        let start = self.undir_offsets[u] as usize;
        let end = self.undir_offsets[u + 1] as usize;
        &self.undir_neighbors[start..end]
    }
}
