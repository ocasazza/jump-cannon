use crate::csr::GraphCsr;
use std::collections::VecDeque;
use vault_data::VaultGraph;

pub(crate) fn betweenness_from_csr(csr: &GraphCsr, k_sources: usize) -> Vec<f64> {
    let n = csr.n;
    if n == 0 {
        return Vec::new();
    }

    let k = k_sources.min(n);
    let mut betweenness = vec![0.0f64; n];

    // Hoisted Brandes buffers reused across all k iterations; each visited node
    // is reset as it is popped from `stack` so reset cost is O(visited).
    let mut stack: Vec<u32> = Vec::with_capacity(n);
    let mut pred: Vec<Vec<u32>> = vec![Vec::new(); n];
    let mut sigma = vec![0.0f64; n];
    let mut dist = vec![-1i64; n];
    let mut delta = vec![0.0f64; n];
    let mut queue: VecDeque<u32> = VecDeque::with_capacity(n);

    for s in 0..k {
        let s_u32 = s as u32;
        sigma[s] = 1.0;
        dist[s] = 0;
        queue.push_back(s_u32);

        while let Some(v_u32) = queue.pop_front() {
            let v = v_u32 as usize;
            stack.push(v_u32);
            let next_dist = dist[v] + 1;
            let sigma_v = sigma[v];
            for &w_u32 in csr.undir_neighbors(v) {
                let w = w_u32 as usize;
                if dist[w] < 0 {
                    queue.push_back(w_u32);
                    dist[w] = next_dist;
                }
                if dist[w] == next_dist {
                    sigma[w] += sigma_v;
                    pred[w].push(v_u32);
                }
            }
        }

        while let Some(w_u32) = stack.pop() {
            let w = w_u32 as usize;
            let delta_w = delta[w];
            let sigma_w = sigma[w];
            for &v_u32 in &pred[w] {
                let v = v_u32 as usize;
                delta[v] += (sigma[v] / sigma_w) * (1.0 + delta_w);
            }
            if w != s {
                betweenness[w] += delta_w;
            }
            pred[w].clear();
            sigma[w] = 0.0;
            dist[w] = -1;
            delta[w] = 0.0;
        }
    }

    let scale = if n > 2 {
        1.0 / ((n - 1) as f64 * (n - 2) as f64)
    } else {
        1.0
    };
    let sample_scale = n as f64 / k as f64;
    let factor = scale * sample_scale;
    for b in &mut betweenness {
        *b *= factor;
    }
    betweenness
}

pub fn compute_betweenness(graph: &mut VaultGraph, k_sources: usize) {
    if graph.nodes.is_empty() {
        return;
    }
    let csr = GraphCsr::from_graph(graph);
    let scores = betweenness_from_csr(&csr, k_sources);
    for (i, node) in graph.nodes.values_mut().enumerate() {
        node.metrics.betweenness = scores[i];
    }
}
