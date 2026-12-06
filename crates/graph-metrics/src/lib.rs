mod csr;
mod degree;
mod pagerank;
mod betweenness;
mod kcore;
mod wcc;
mod louvain;
mod edge_strength;
pub mod edge_anomaly;

pub use degree::compute_degree;
pub use pagerank::compute_pagerank;
pub use betweenness::compute_betweenness;
pub use kcore::compute_kcore;
pub use wcc::compute_wcc;
pub use louvain::compute_louvain;
pub use edge_strength::{compute_edge_strength, EdgeStrength, EdgeStrengthKind};
pub use edge_anomaly::{detect_anomalous_edges, EdgeAnomaly};

use vault_data::VaultGraph;

/// Run all metrics in dependency order and write them into graph.nodes[*].metrics.
pub fn compute_all(graph: &mut VaultGraph) {
    if graph.nodes.is_empty() {
        graph.num_wcc = 0;
        graph.num_communities = 0;
        graph.community_levels = vec![Vec::new()];
        return;
    }

    let csr = csr::GraphCsr::from_graph(graph);
    let pr = pagerank::pagerank_from_csr(&csr, 0.85, 50);
    let bc = betweenness::betweenness_from_csr(&csr, 500);
    let kc = kcore::kcore_from_csr(&csr);
    let (wcc, num_wcc) = wcc::wcc_from_csr(&csr);
    let louv = louvain::louvain_from_csr(&csr, 10);

    for (i, node) in graph.nodes.values_mut().enumerate() {
        node.metrics.indegree = csr.in_deg[i];
        node.metrics.outdegree = csr.out_deg[i];
        node.metrics.degree = csr.in_deg[i] + csr.out_deg[i];
        node.metrics.pagerank = pr[i];
        node.metrics.betweenness = bc[i];
        node.metrics.kcore = kc[i];
        node.metrics.wcc = wcc[i];
        node.metrics.community = louv.community[i];
    }

    graph.num_wcc = num_wcc;
    graph.num_communities = louv.num_communities;
    graph.community_levels = louv.community_levels;
}

#[cfg(test)]
mod tests;
