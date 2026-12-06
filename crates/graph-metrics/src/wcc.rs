use crate::csr::GraphCsr;
use vault_data::VaultGraph;

fn find(parent: &mut [usize], mut x: usize) -> usize {
    let mut root = x;
    while parent[root] != root {
        root = parent[root];
    }
    while parent[x] != root {
        let next = parent[x];
        parent[x] = root;
        x = next;
    }
    root
}

pub(crate) fn wcc_from_csr(csr: &GraphCsr) -> (Vec<usize>, usize) {
    let n = csr.n;
    if n == 0 {
        return (Vec::new(), 0);
    }

    let mut parent: Vec<usize> = (0..n).collect();
    for u in 0..n {
        for &v_u32 in csr.out_neighbors(u) {
            let rs = find(&mut parent, u);
            let rt = find(&mut parent, v_u32 as usize);
            if rs != rt {
                parent[rs] = rt;
            }
        }
    }

    // Canonicalize component ids in node order without a HashMap.
    let mut root_to_comp = vec![usize::MAX; n];
    let mut wcc = vec![0usize; n];
    let mut next_id = 0usize;
    for (i, slot) in wcc.iter_mut().enumerate() {
        let root = find(&mut parent, i);
        let comp = if root_to_comp[root] == usize::MAX {
            let c = next_id;
            next_id += 1;
            root_to_comp[root] = c;
            c
        } else {
            root_to_comp[root]
        };
        *slot = comp;
    }

    (wcc, next_id)
}

pub fn compute_wcc(graph: &mut VaultGraph) {
    if graph.nodes.is_empty() {
        return;
    }
    let csr = GraphCsr::from_graph(graph);
    let (wcc, num_wcc) = wcc_from_csr(&csr);
    for (i, node) in graph.nodes.values_mut().enumerate() {
        node.metrics.wcc = wcc[i];
    }
    graph.num_wcc = num_wcc;
}
