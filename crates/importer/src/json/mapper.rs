//! Pure projection from decoded JSON documents into the canonical graph.
//!
//! The mapper holds no authority to perform I/O. It reads the package's
//! collection rules and turns the documents the connector fetched into nodes,
//! edges, and discovery documents. Two passes are deliberate: every node
//! collection is materialized before any edge rule runs, so record order
//! never changes the result and an edge can reference a collection declared
//! after it.

use std::collections::{BTreeMap, HashMap, HashSet};

use data_loader::{
    identity::Namespace, DecodedRecord, GraphMapper, ImportError, LoadResult, SearchDocument,
};
use serde_json::Value;
use vault_data::{NodeMeta, VaultEdge, VaultGraph, VaultNode};

use super::config::{
    Collection, Dedupe, EdgeListRules, EdgeRule, FieldRule, JsonEngineConfig, MatchOn, NodeRules,
    Pagination, Predicate, Produces, TitleRule, Transform,
};
use super::RECORD_COLLECTION_KEY;
use crate::ValidatedPackage;

/// Projects decoded documents according to one validated package.
pub struct ManifestMapper {
    package: ValidatedPackage,
    namespace: Namespace,
}

/// A node the first pass materialized, indexed so edge rules can resolve
/// against either its local identifier or its title.
struct MappedNode {
    node_id: String,
}

impl ManifestMapper {
    /// `build_importer_with_transport` rejects non-json packages before
    /// constructing the mapper, so the engine configuration always exists.
    pub fn new(package: ValidatedPackage, namespace: Namespace) -> Self {
        Self { package, namespace }
    }

    fn config(&self) -> &JsonEngineConfig {
        self.package
            .json_config()
            .expect("mapper is only built for json packages")
    }

    /// Documents belonging to `collection`, in fetch order.
    ///
    /// The connector tags every record with its collection; that tag rides
    /// through decoding untouched (see [`data_loader::DecodedRecord`]).
    fn documents<'a>(
        &self,
        records: &'a [DecodedRecord],
        collection: &Collection,
    ) -> Result<Vec<&'a Value>, ImportError> {
        let mut documents = Vec::new();
        for record in records.iter().filter(|record| {
            record
                .metadata
                .get(RECORD_COLLECTION_KEY)
                .and_then(Value::as_str)
                == Some(collection.name.as_str())
        }) {
            let items = record
                .value
                .pointer(&collection.items_pointer)
                .ok_or_else(|| ImportError::Map {
                    message: format!(
                        "collection {:?}: response from {} has nothing at {:?}",
                        collection.name, record.origin, collection.items_pointer
                    ),
                })?;
            let items = items.as_array().ok_or_else(|| ImportError::Map {
                message: format!(
                    "collection {:?}: {:?} in {} is not an array",
                    collection.name, collection.items_pointer, record.origin
                ),
            })?;
            documents.extend(items.iter());
        }
        Ok(documents)
    }
}

impl GraphMapper for ManifestMapper {
    fn map(&self, records: Vec<DecodedRecord>) -> Result<LoadResult, ImportError> {
        let mut graph = VaultGraph::new();
        let mut search_documents = Vec::new();
        let mut unresolved: Vec<String> = Vec::new();
        // collection -> local id -> node, plus a title index for `match_on = title`.
        let mut by_local: HashMap<&str, HashMap<String, MappedNode>> = HashMap::new();
        let mut by_title: HashMap<&str, HashMap<String, String>> = HashMap::new();
        let mut by_title_ci: HashMap<&str, HashMap<String, String>> = HashMap::new();

        // --- pass 1: nodes ----------------------------------------------------
        // local -> collapse_value map, populated alongside nodes when
        // collapse_on is declared, so we do not re-iterate the documents.
        let mut collapse_values: HashMap<&str, HashMap<String, String>> = HashMap::new();

        for collection in &self.config().collections {
            let Produces::Nodes(rules) = &collection.produces else {
                continue;
            };
            let folder = rules.folder.clone().unwrap_or_else(|| collection.name.clone());
            let locals = by_local.entry(collection.name.as_str()).or_default();
            let titles = by_title.entry(collection.name.as_str()).or_default();
            let titles_ci = by_title_ci.entry(collection.name.as_str()).or_default();

            for document in self.documents(&records, collection)? {
                if !predicate_holds(rules.skip_unless.as_ref(), document) {
                    continue;
                }
                let raw_id = pointer_str(document, &rules.id_pointer).ok_or_else(|| {
                    ImportError::Map {
                        message: format!(
                            "collection {:?}: document has no identifier at {:?}",
                            collection.name, rules.id_pointer
                        ),
                    }
                })?;
                let local = format!("{}{raw_id}", rules.local_prefix);
                if locals.contains_key(&local)
                    && matches!(
                        collection.paginate,
                        Pagination::LimitOffset | Pagination::PageNumber { .. }
                    )
                {
                    // Multi-request walks against a live-mutating remote
                    // list can re-observe the same record when items shift
                    // between fetches - an offset walk re-covering a
                    // Hindsight memory mid-extraction, or a page window
                    // re-covering an OpenAlex work whose relevance moved
                    // mid-walk. That is the same record by id, not a real
                    // collision -- the graph's strict `try_add_node`
                    // hard-fail below stays in force for
                    // `Pagination::None` collections, where a duplicate
                    // id can only mean a genuine package/data bug.
                    tracing::debug!(
                        collection = %collection.name,
                        id = %raw_id,
                        "duplicate node id from paginated re-fetch; keeping first occurrence"
                    );
                    continue;
                }
                let node_id = self.namespace.node_id(&local)?;
                // Record the collapse key value if this collection collapses.
                if let Some(collapse) = &rules.collapse_on {
                    if let Some(collapse_value) = pointer_str(document, &collapse.pointer) {
                        collapse_values
                            .entry(collection.name.as_str())
                            .or_default()
                            .insert(node_id.clone(), collapse_value);
                    }
                }
                let title = title_for(&rules.title, document, &raw_id);
                let tags = tags_for(rules, document);
                let node_type = doctype_for(rules, document);
                let path = format!("{}/{raw_id}", collection.name);

                let mut frontmatter = BTreeMap::new();
                for rule in &rules.fields {
                    if let Some(value) = field_value(rule, document) {
                        frontmatter.insert(rule.key.clone(), value);
                    }
                }

                graph
                    .try_add_node(VaultNode {
                        id: node_id.clone(),
                        meta: NodeMeta {
                            tags: tags.clone(),
                            frontmatter: frontmatter.clone().into_iter().collect(),
                            mtime: 0,
                            path: path.clone(),
                            doctype: Some(node_type.clone()),
                            folder: folder.clone(),
                            content_type: None,
                            content_readable: false,
                            content_writable: false,
                            ..NodeMeta::new(self.namespace.source_id().to_string(), title.clone())
                        },
                        ..VaultNode::default()
                    })
                    .map_err(|error| ImportError::Map {
                        message: format!("collection {:?}: {error}", collection.name),
                    })?;

                let mut search = SearchDocument::new(&node_id)
                    .with("id", node_id.clone())
                    .with("title", title.clone())
                    .with("tags", serde_json::json!(tags))
                    .with("path", path)
                    .with("type", node_type)
                    .with("folder", folder.clone());
                for (key, value) in frontmatter {
                    search.insert(key, value);
                }
                search_documents.push(search);

                locals.insert(
                    local,
                    MappedNode {
                        node_id: node_id.clone(),
                    },
                );
                titles.entry(title.clone()).or_insert_with(|| node_id.clone());
                titles_ci
                    .entry(title.to_lowercase())
                    .or_insert_with(|| node_id.clone());
            }
        }

        // --- collapse: one node per shared value -------------------------------
        // Canonical node per group is the smallest node_id, so the choice does
        // not depend on page order. Duplicates are remapped in pass 2.
        let mut collapse_remap: HashMap<String, String> = HashMap::new();
        let mut collapsed_counts: HashMap<String, usize> = HashMap::new();

        for collection in &self.config().collections {
            let Produces::Nodes(rules) = &collection.produces else {
                continue;
            };
            if rules.collapse_on.is_none() {
                continue;
            }
            let Some(values) = collapse_values.get(collection.name.as_str()) else {
                continue;
            };
            let mut groups: HashMap<&str, Vec<&str>> = HashMap::new();
            for (node_id, value) in values {
                groups
                    .entry(value.as_str())
                    .or_default()
                    .push(node_id.as_str());
            }
            for node_ids in groups.values().filter(|ids| ids.len() > 1) {
                let canonical = *node_ids.iter().min().expect("group has >1 member");
                collapsed_counts.insert(canonical.to_string(), node_ids.len());
                for dup in node_ids.iter().filter(|id| **id != canonical) {
                    collapse_remap.insert((*dup).to_string(), canonical.to_string());
                }
            }
        }
        if !collapse_remap.is_empty() {
            graph.nodes.retain(|id, _| !collapse_remap.contains_key(id));
            search_documents.retain(|d| !collapse_remap.contains_key(&d.node_id));
            for (id, count) in &collapsed_counts {
                if let Some(node) = graph.nodes.get_mut(id) {
                    node.meta
                        .frontmatter
                        .insert("collapsed_count".to_string(), serde_json::json!(count));
                }
            }
            for doc in &mut search_documents {
                if let Some(count) = collapsed_counts.get(&doc.node_id) {
                    doc.insert("collapsed_count".to_string(), serde_json::json!(count));
                }
            }
        }

        // --- pass 2: edges ----------------------------------------------------
        // One dedupe set across every edge source, so a package rule cannot
        // duplicate an API-provided link (or vice versa). Identity is the
        // endpoints alone; the first kind seen for a pair wins.
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut push_edge = |graph: &mut VaultGraph,
                             source: String,
                             target: String,
                             kind: Option<String>,
                             dedupe: Dedupe| {
            let (source, target) =
                match (collapse_remap.get(&source), collapse_remap.get(&target)) {
                    (None, None) => (source, target),
                    (s, t) => {
                        let source = s.cloned().unwrap_or(source);
                        let target = t.cloned().unwrap_or(target);
                        // Collapsing both endpoints onto one node is not a relation.
                        if source == target {
                            return;
                        }
                        (source, target)
                    }
                };
            let key = match dedupe {
                Dedupe::None => None,
                Dedupe::Ordered => Some((source.clone(), target.clone())),
                Dedupe::Unordered => Some(if source <= target {
                    (source.clone(), target.clone())
                } else {
                    (target.clone(), source.clone())
                }),
            };
            if let Some(key) = key {
                if !seen.insert(key) {
                    return;
                }
            }
            graph.add_edge(VaultEdge {
                source,
                target,
                kind,
            });
        };

        for collection in &self.config().collections {
            match &collection.produces {
                Produces::Nodes(rules) => {
                    if rules.edges.is_empty() {
                        continue;
                    }
                    for document in self.documents(&records, collection)? {
                        if !predicate_holds(rules.skip_unless.as_ref(), document) {
                            continue;
                        }
                        let Some(raw_id) = pointer_str(document, &rules.id_pointer) else {
                            continue;
                        };
                        let local = format!("{}{raw_id}", rules.local_prefix);
                        let Some(source_id) = by_local
                            .get(collection.name.as_str())
                            .and_then(|nodes| nodes.get(&local))
                            .map(|node| node.node_id.clone())
                        else {
                            continue;
                        };
                        for rule in &rules.edges {
                            self.apply_edge_rule(
                                rule,
                                document,
                                &source_id,
                                &raw_id,
                                &by_local,
                                &by_title,
                                &by_title_ci,
                                &mut graph,
                                &mut push_edge,
                                &mut unresolved,
                            );
                        }
                    }
                }
                Produces::Edges(rules) => {
                    for document in self.documents(&records, collection)? {
                        self.apply_edge_list(
                            rules,
                            document,
                            &by_local,
                            &mut graph,
                            &mut push_edge,
                        );
                    }
                }
            }
        }

        let isolated_collections: Vec<&str> = self
            .config()
            .collections
            .iter()
            .filter_map(|c| match &c.produces {
                Produces::Nodes(rules) if rules.drop_isolated => Some(c.name.as_str()),
                _ => None,
            })
            .collect();
        if !isolated_collections.is_empty() {
            let connected: std::collections::HashSet<&str> = graph
                .edges
                .iter()
                .flat_map(|e| [e.source.as_str(), e.target.as_str()])
                .collect();
            let drop: std::collections::HashSet<String> = isolated_collections
                .iter()
                .filter_map(|name| by_local.get(name))
                .flat_map(|nodes| nodes.values())
                .map(|node| node.node_id.clone())
                .filter(|id| !connected.contains(id.as_str()))
                .collect();
            graph.nodes.retain(|id, _| !drop.contains(id));
            search_documents.retain(|d| !drop.contains(&d.node_id));
        }

        Ok(LoadResult {
            graph,
            search_documents,
            unresolved,
        })
    }
}

impl ManifestMapper {
    /// The `local_prefix` a node collection stamps onto its local ids.
    /// Validation guarantees an edge rule's target is a node collection.
    fn local_prefix_of(&self, collection: &str) -> String {
        self.config()
            .collections
            .iter()
            .find(|candidate| candidate.name == collection)
            .and_then(|candidate| match &candidate.produces {
                Produces::Nodes(rules) => Some(rules.local_prefix.clone()),
                Produces::Edges(_) => None,
            })
            .unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_edge_rule(
        &self,
        rule: &EdgeRule,
        document: &Value,
        source_id: &str,
        owner: &str,
        by_local: &HashMap<&str, HashMap<String, MappedNode>>,
        by_title: &HashMap<&str, HashMap<String, String>>,
        by_title_ci: &HashMap<&str, HashMap<String, String>>,
        graph: &mut VaultGraph,
        push_edge: &mut impl FnMut(&mut VaultGraph, String, String, Option<String>, Dedupe),
        unresolved: &mut Vec<String>,
    ) {
        let target_collection = rule.target_collection.as_str();
        for value in rule_values(rule.transform, document, &rule.value_pointer) {
            let lower = value.to_lowercase();
            if rule.exclude_values.iter().any(|v| v.to_lowercase() == lower)
                || rule
                    .exclude_prefixes
                    .iter()
                    .any(|p| lower.starts_with(&p.to_lowercase()))
            {
                continue;
            }
            let resolved = match rule.match_on {
                MatchOn::Id => {
                    // Stored keys are prefixed local ids; the referencing
                    // document carries the bare id, so rebuild the exact key
                    // from the target collection's own prefix. A suffix scan
                    // would resolve `doc-1` against `doc-11`.
                    let key = format!("{}{value}", self.local_prefix_of(target_collection));
                    by_local
                        .get(target_collection)
                        .and_then(|nodes| nodes.get(&key))
                        .map(|node| node.node_id.clone())
                }
                MatchOn::Title => by_title
                    .get(target_collection)
                    .and_then(|titles| titles.get(&value).cloned())
                    .or_else(|| {
                        by_title_ci
                            .get(target_collection)
                            .and_then(|titles| titles.get(&value.to_lowercase()).cloned())
                    }),
            };
            match resolved {
                Some(target) => {
                    push_edge(
                        graph,
                        source_id.to_string(),
                        target,
                        Some(rule.kind.clone()),
                        Dedupe::Unordered,
                    );
                }
                None => unresolved.push(format!(
                    "{} {value:?} referenced by {owner}",
                    rule.target_collection
                )),
            }
        }
    }

    fn apply_edge_list(
        &self,
        rules: &EdgeListRules,
        document: &Value,
        by_local: &HashMap<&str, HashMap<String, MappedNode>>,
        graph: &mut VaultGraph,
        push_edge: &mut impl FnMut(&mut VaultGraph, String, String, Option<String>, Dedupe),
    ) {
        // The API's own link kind rides along when the package declares it
        // in `[[schema.edge_types]]`; like `doctype_for`, undeclared values
        // fall back (to an untyped edge) so the vocabulary stays the
        // package's.
        let kind = rules
            .kind_pointer
            .as_deref()
            .and_then(|pointer| pointer_str(document, pointer));
        if !rules.include_kinds.is_empty()
            && !rules
                .include_kinds
                .iter()
                .any(|allowed| Some(allowed) == kind.as_ref())
        {
            return;
        }
        let kind = kind.filter(|kind| {
            self.package
                .manifest()
                .schema
                .edge_types
                .iter()
                .any(|edge_type| edge_type.key == *kind)
        });
        let (Some(source), Some(target)) = (
            pointer_str(document, &rules.source_pointer),
            pointer_str(document, &rules.target_pointer),
        ) else {
            return;
        };
        if rules.drop_self_loops && source == target {
            return;
        }
        let endpoints = by_local.get(rules.endpoints_collection.as_str());
        let (Some(source), Some(target)) = (
            endpoints.and_then(|nodes| nodes.get(&source)).map(|node| node.node_id.clone()),
            endpoints.and_then(|nodes| nodes.get(&target)).map(|node| node.node_id.clone()),
        ) else {
            // An endpoint outside the imported set (a filtered-out document):
            // the link has nothing to attach to.
            return;
        };
        push_edge(graph, source, target, kind, rules.dedupe);
    }
}

/// Read a pointer as a trimmed, non-empty string. Numbers and booleans render
/// through their JSON form so an id may be numeric.
fn pointer_str(document: &Value, pointer: &str) -> Option<String> {
    scalar_str(document.pointer(pointer)?)
}

/// A scalar rendered as a trimmed, non-empty string; arrays and objects have
/// no string form.
fn scalar_str(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(text) => text.trim().to_string(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

fn predicate_holds(predicate: Option<&Predicate>, document: &Value) -> bool {
    let Some(predicate) = predicate else {
        return true;
    };
    match pointer_str(document, &predicate.pointer) {
        Some(value) => value.eq_ignore_ascii_case(&predicate.equals),
        None => predicate.missing_matches,
    }
}

/// First line of the pointed-to text, truncated at a word boundary. Falls back
/// to `{prefix} {short id}` so a title is never empty — `validate_output`
/// rejects blank titles.
fn title_for(rule: &TitleRule, document: &Value, raw_id: &str) -> String {
    let raw = pointer_str(document, &rule.pointer).unwrap_or_default();
    let first_line = raw.lines().next().unwrap_or_default().trim();
    if first_line.is_empty() {
        let short: String = raw_id.chars().take(8).collect();
        return format!("{} {short}", rule.fallback_prefix);
    }
    if first_line.chars().count() <= rule.max_chars {
        return first_line.to_string();
    }
    let truncated: String = first_line.chars().take(rule.max_chars).collect();
    match truncated.rfind(' ') {
        Some(space) if space > rule.max_chars / 2 => format!("{}…", &truncated[..space]),
        _ => format!("{truncated}…"),
    }
}

/// The record's type: the `doctype` rule's (optionally mapped) value, else
/// the collection-wide `node_type`. Non-string values and, when a map is
/// declared, undeclared values fall back — the `type` facet stays within the
/// package's vocabulary.
fn doctype_for(rules: &NodeRules, document: &Value) -> String {
    let Some(rule) = &rules.doctype else {
        return rules.node_type.clone();
    };
    let Some(raw) = pointer_str(document, &rule.pointer) else {
        return rules.node_type.clone();
    };
    if rule.map.is_empty() {
        return raw;
    }
    rule.map
        .get(&raw)
        .cloned()
        .unwrap_or_else(|| rules.node_type.clone())
}

/// Canonical tags: trimmed, blanks dropped, deduplicated, order preserved.
/// `meta.tags` and the indexed `tags` must agree exactly.
fn tags_for(rules: &NodeRules, document: &Value) -> Vec<String> {
    let Some(pointer) = &rules.tags_pointer else {
        return Vec::new();
    };
    let Some(Value::Array(items)) = document.pointer(pointer) else {
        return Vec::new();
    };
    let mut seen = HashSet::with_capacity(items.len());
    items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .filter(|tag| seen.insert(tag.to_string()))
        .map(str::to_string)
        .collect()
}

/// One discovery field value, or `None` when the document omits it. Absent is
/// omitted rather than emitted blank: `validate_output` rejects empty keyword
/// and date values.
fn field_value(rule: &FieldRule, document: &Value) -> Option<Value> {
    match rule.transform {
        Transform::SplitCsv => {
            let items = split_csv(document.pointer(&rule.pointer));
            (!items.is_empty()).then(|| serde_json::json!(items))
        }
        // JSON APIs routinely ship numbers as strings (ChEMBL's `full_mwt`
        // is `"383.41"`); a `number` discovery field must still receive a
        // number, so parse here instead of weakening the schema.
        Transform::ParseNumber => match document.pointer(&rule.pointer)? {
            Value::Number(number) => Some(Value::Number(number.clone())),
            Value::String(text) => text
                .trim()
                .parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number),
            _ => None,
        },
        Transform::None => match document.pointer(&rule.pointer)? {
            Value::String(text) => {
                let text = text.trim();
                (!text.is_empty()).then(|| Value::String(text.to_string()))
            }
            value @ (Value::Number(_) | Value::Bool(_)) => Some(value.clone()),
            Value::Array(items) => {
                let items: Vec<String> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_string)
                    .collect();
                (!items.is_empty()).then(|| serde_json::json!(items))
            }
            _ => None,
        },
    }
}

/// Values an edge rule references, after its transform. An array-valued
/// pointer (OpenAlex `/referenced_works`) names one target per element.
fn rule_values(transform: Transform, document: &Value, pointer: &str) -> Vec<String> {
    match transform {
        Transform::SplitCsv => split_csv(document.pointer(pointer)),
        // Edge targets are ids, never numeric measurements; a numeric id is
        // already stringified by `pointer_str`.
        Transform::ParseNumber | Transform::None => match document.pointer(pointer) {
            Some(Value::Array(items)) => items.iter().filter_map(scalar_str).collect(),
            _ => pointer_str(document, pointer).into_iter().collect(),
        },
    }
}

/// `"tofu, Hydra"` becomes `["tofu", "Hydra"]`, deduplicated.
fn split_csv(value: Option<&Value>) -> Vec<String> {
    let Some(Value::String(raw)) = value else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .filter(|item| seen.insert(item.to_string()))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests;
