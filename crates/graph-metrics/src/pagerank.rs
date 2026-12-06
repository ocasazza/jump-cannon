use crate::csr::GraphCsr;
use vault_data::VaultGraph;

pub(crate) fn pagerank_from_csr(csr: &GraphCsr, damping: f64, iters: usize) -> Vec<f64> {
    let n = csr.n;
    if n == 0 {
        return Vec::new();
    }

    let mut scores = vec![1.0 / n as f64; n];
    let mut new_scores = vec![0.0f64; n];

    for _ in 0..iters {
        // Dangling nodes spread their rank uniformly; fold that into the base.
        let mut dangling = 0.0f64;
        for (i, &s) in scores.iter().enumerate() {
            if csr.out_neighbors(i).is_empty() {
                dangling += s;
            }
        }
        new_scores.fill(((1.0 - damping) + damping * dangling) / n as f64);
        for (i, &s) in scores.iter().enumerate() {
            let neighbors = csr.out_neighbors(i);
            if !neighbors.is_empty() {
                let share = damping * s / neighbors.len() as f64;
                for &j in neighbors {
                    new_scores[j as usize] += share;
                }
            }
        }
        std::mem::swap(&mut scores, &mut new_scores);
    }

    scores
}

pub fn compute_pagerank(graph: &mut VaultGraph, damping: f64, iters: usize) {
    if graph.nodes.is_empty() {
        return;
    }
    let csr = GraphCsr::from_graph(graph);
    let scores = pagerank_from_csr(&csr, damping, iters);
    for (i, node) in graph.nodes.values_mut().enumerate() {
        node.metrics.pagerank = scores[i];
    }
}
