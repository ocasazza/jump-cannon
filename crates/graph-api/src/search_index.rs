//! Source-neutral full-text index built from importer discovery documents.
//!
//! The importer owns the schema and emitted values; graph-api owns indexing.
//! This keeps source authority separate from pure host-side discovery and lets
//! graph, search, and facets publish atomically under one graph revision.

use std::collections::HashMap;

use anyhow::{Context, Result};
use data_loader::{DiscoveryField, DiscoveryFieldType, ImporterSchema, SearchDocument};
use tantivy::{
    collector::{Collector, Count, SegmentCollector, TopDocs},
    columnar::Column,
    directory::MmapDirectory,
    doc,
    query::{Query, QueryParser, TermQuery},
    schema::{
        Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value as TantivyValue,
        FAST, STORED, STRING,
    },
    DocId, Index, IndexReader, IndexSettings, ReloadPolicy, Score, Searcher, SegmentOrdinal,
    SegmentReader, SnippetGenerator, TantivyDocument, Term,
};

const WRITER_MEMORY_BYTES: usize = 50_000_000;
const NODE_IDX_FIELD: &str = "_node_idx";

#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub id: String,
    pub score: f32,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResults {
    pub total: usize,
    pub hits: Vec<SearchHit>,
}

#[derive(Clone)]
struct IndexedField {
    field: Field,
    descriptor: DiscoveryField,
}

/// Immutable Tantivy index associated with one `GraphSnapshot`.
/// Backed by an OS-pageable `MmapDirectory` in a private temp dir so cold
/// segments do not stay pinned in heap; falls back to RAM if tempdir fails.
pub struct SearchIndex {
    // Field drop order matters: close reader and index before removing temp dir.
    reader: IndexReader,
    _index: Index,
    _temp_dir: Option<tempfile::TempDir>,
    node_id: Field,
    fields: Vec<IndexedField>,
    /// Non-title `Text` fields stored in Tantivy and stripped from
    /// `VaultNode.meta.frontmatter` to avoid duplicating large bodies in RAM.
    offloaded_fields: Vec<(String, Field)>,
}

impl SearchIndex {
    pub fn build(schema: &ImporterSchema, documents: &[SearchDocument]) -> Result<Self> {
        Self::build_inner(schema, documents, None::<fn(&str) -> Option<u32>>)
    }

    pub fn build_with_indices(
        schema: &ImporterSchema,
        documents: &[SearchDocument],
        id_to_idx: impl Fn(&str) -> Option<u32>,
    ) -> Result<Self> {
        Self::build_inner(schema, documents, Some(id_to_idx))
    }

    fn build_inner<F>(
        schema: &ImporterSchema,
        documents: &[SearchDocument],
        id_to_idx: Option<F>,
    ) -> Result<Self>
    where
        F: Fn(&str) -> Option<u32>,
    {
        schema.validate().map_err(anyhow::Error::msg)?;

        let mut builder = Schema::builder();
        let node_id = builder.add_text_field("_node_id", STRING | STORED);
        let node_idx = builder.add_u64_field(NODE_IDX_FIELD, FAST);
        let text_indexing = TextFieldIndexing::default()
            .set_tokenizer("en_stem")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions);
        let text_indexed = TextOptions::default().set_indexing_options(text_indexing);
        let text_stored = text_indexed.clone().set_stored();

        let mut fields = Vec::new();
        let mut offloaded_fields = Vec::new();
        for descriptor in schema.searchable_fields() {
            let offload =
                descriptor.field_type == DiscoveryFieldType::Text && descriptor.key != "title";
            let options = match descriptor.field_type {
                DiscoveryFieldType::Text => {
                    if descriptor.snippet || offload {
                        text_stored.clone()
                    } else {
                        text_indexed.clone()
                    }
                }
                DiscoveryFieldType::Keyword
                | DiscoveryFieldType::KeywordList
                | DiscoveryFieldType::Number
                | DiscoveryFieldType::Boolean
                | DiscoveryFieldType::Date
                | DiscoveryFieldType::Url => {
                    if descriptor.snippet {
                        STRING | STORED
                    } else {
                        STRING
                    }
                }
            };
            let field = builder.add_text_field(&descriptor.key, options);
            if offload {
                offloaded_fields.push((descriptor.key.clone(), field));
            }
            fields.push(IndexedField {
                field,
                descriptor: descriptor.clone(),
            });
        }

        let tantivy_schema = builder.build();
        let (index, temp_dir) = open_mmap_or_ram_index(tantivy_schema);
        let mut writer = index
            .writer(WRITER_MEMORY_BYTES)
            .context("create importer search index writer")?;
        let descriptors: HashMap<&str, &DiscoveryField> = schema
            .fields
            .iter()
            .map(|descriptor| (descriptor.key.as_str(), descriptor))
            .collect();

        for (doc_pos, source) in documents.iter().enumerate() {
            let dense_idx = match &id_to_idx {
                Some(lookup) => lookup(&source.node_id).with_context(|| {
                    format!(
                        "search document {:?} is absent from graph node index map",
                        source.node_id
                    )
                })?,
                None => doc_pos as u32,
            };
            let mut document = doc!(
                node_id => source.node_id.clone(),
                node_idx => u64::from(dense_idx),
            );
            for indexed in &fields {
                let descriptor = descriptors
                    .get(indexed.descriptor.key.as_str())
                    .expect("indexed fields come from the validated schema");
                let value = source
                    .fields
                    .get(&descriptor.key)
                    .or(descriptor.default_value.as_ref());
                if let Some(value) = value {
                    add_value(&mut document, indexed.field, descriptor.field_type, value);
                }
            }
            writer
                .add_document(document)
                .context("add importer search document")?;
        }
        writer.commit().context("commit importer search index")?;
        drop(writer);

        let reader: IndexReader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .context("open importer search reader")?;
        reader.reload().context("load importer search reader")?;

        Ok(Self {
            reader,
            _index: index,
            _temp_dir: temp_dir,
            node_id,
            fields,
            offloaded_fields,
        })
    }

    /// Keys of text fields stored in this index that may be stripped from
    /// `VaultNode.meta.frontmatter` and fetched on demand in `/node/*id`.
    pub fn offloaded_field_keys(&self) -> impl Iterator<Item = &str> {
        self.offloaded_fields.iter().map(|(key, _)| key.as_str())
    }

    /// Retrieve stored offloaded text fields for a single node id on demand.
    pub fn stored_offloaded_fields(&self, node_id: &str) -> HashMap<String, String> {
        let mut out = HashMap::new();
        if self.offloaded_fields.is_empty() {
            return out;
        }
        let searcher = self.reader.searcher();
        let query = TermQuery::new(
            Term::from_field_text(self.node_id, node_id),
            IndexRecordOption::Basic,
        );
        let Ok(top) = searcher.search(&query, &TopDocs::with_limit(1)) else {
            return out;
        };
        let Some((_, address)) = top.into_iter().next() else {
            return out;
        };
        let Ok(doc) = searcher.doc::<TantivyDocument>(address) else {
            return out;
        };
        for (key, field) in &self.offloaded_fields {
            if let Some(val) = doc.get_first(*field).and_then(|v| v.as_str()) {
                out.insert(key.clone(), val.to_owned());
            }
        }
        out
    }

    pub fn search(&self, query: &str, limit: usize, snippets: bool) -> Result<SearchResults> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(SearchResults {
                total: 0,
                hits: Vec::new(),
            });
        }

        let searcher = self.reader.searcher();
        let parsed = self.parse_query(&searcher, query)?;

        let (mut top, mut total) = searcher
            .search(&parsed, &(TopDocs::with_limit(limit), Count))
            .context("search importer discovery index")?;

        // Exact parsing is conjunctive and term-exact, so a typo or a partial
        // word ("aspirn", "aspir") scores nothing at all. When it finds
        // nothing, retry the same terms as a fuzzy/prefix disjunction over
        // every searchable field. Precision first: this never dilutes a query
        // that already matched.
        let mut fuzzy_query = None;
        if top.is_empty() {
            if let Some(fallback) = self.fuzzy_query(query) {
                let (fuzzy_top, fuzzy_total) = searcher
                    .search(&fallback, &(TopDocs::with_limit(limit), Count))
                    .context("fuzzy search importer discovery index")?;
                top = fuzzy_top;
                total = fuzzy_total;
                fuzzy_query = Some(fallback);
            }
        }
        let scoring: &dyn tantivy::query::Query = match &fuzzy_query {
            Some(fallback) => fallback.as_ref(),
            None => &*parsed,
        };

        let snippet_generators = if snippets {
            self.fields
                .iter()
                .filter(|field| field.descriptor.snippet)
                .map(|field| {
                    SnippetGenerator::create(&searcher, scoring, field.field)
                        .map(|generator| (field.field, generator))
                })
                .collect::<tantivy::Result<Vec<_>>>()?
        } else {
            Vec::new()
        };

        let mut hits = Vec::with_capacity(top.len());
        for (score, address) in top {
            let document: TantivyDocument = searcher
                .doc(address)
                .context("load importer search result")?;
            let Some(id) = document
                .get_first(self.node_id)
                .and_then(|value| value.as_str())
            else {
                continue;
            };
            let snippet = snippet_generators
                .iter()
                .map(|(_, generator)| generator.snippet_from_doc(&document).to_html())
                .find(|html| html.contains("<b>"))
                .unwrap_or_default();
            hits.push(SearchHit {
                id: id.to_string(),
                score,
                snippet,
            });
        }

        Ok(SearchResults { total, hits })
    }

    /// Return sorted, deduplicated dense node indices matching `query` by
    /// reading the `_node_idx` fast field directly without scoring or loading
    /// stored documents.
    pub fn search_match_indices(&self, query: &str) -> Result<Vec<u32>> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }

        let searcher = self.reader.searcher();
        let parsed = self.parse_query(&searcher, query)?;
        let collector = NodeIdxCollector {
            field_name: NODE_IDX_FIELD,
        };
        let mut indices = searcher
            .search(&parsed, &collector)
            .context("search importer discovery index for match indices")?;

        if indices.is_empty() {
            if let Some(fallback) = self.fuzzy_query(query) {
                indices = searcher
                    .search(&fallback, &collector)
                    .context("fuzzy search importer discovery index for match indices")?;
            }
        }

        indices.sort_unstable();
        indices.dedup();
        Ok(indices)
    }

    fn parse_query(&self, searcher: &Searcher, query: &str) -> Result<Box<dyn Query>> {
        let default_fields = self.fields.iter().map(|field| field.field).collect();
        let index = searcher.index();
        let mut parser = QueryParser::for_index(index, default_fields);
        parser.set_conjunction_by_default();
        for indexed in &self.fields {
            parser.set_field_boost(indexed.field, f32::from(indexed.descriptor.boost));
        }
        // A query that is exactly a node id finds that node. Namespaced ids
        // (`pest:<package>:<local>`) would otherwise parse as a query on a
        // field named after the source kind and be rejected as unknown.
        let exact_id: Box<dyn Query> = Box::new(TermQuery::new(
            Term::from_field_text(self.node_id, query),
            IndexRecordOption::Basic,
        ));
        if searcher
            .search(&exact_id, &Count)
            .context("look up discovery node id")?
            > 0
        {
            Ok(exact_id)
        } else {
            parser
                .parse_query(query)
                .with_context(|| format!("parse discovery query {query:?}"))
        }
    }

    /// Build the typo/prefix-tolerant fallback for a query that matched
    /// nothing exactly: every whitespace term becomes a Levenshtein match
    /// (distance scaled by term length) plus a prefix match, `Should`-joined
    /// across every searchable field so a hit on any field counts.
    ///
    /// Returns `None` when there is nothing to fuzz (no usable terms, or the
    /// query used field-qualified syntax like `title:foo`, which the exact
    /// parser already handles precisely and whose `field:value` shape would
    /// otherwise be fuzzed as a literal term).
    fn fuzzy_query(&self, query: &str) -> Option<Box<dyn tantivy::query::Query>> {
        use tantivy::query::{BooleanQuery, FuzzyTermQuery, Occur};
        use tantivy::schema::Term;

        if query.contains(':') || self.fields.is_empty() {
            return None;
        }
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|term| term.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
            .filter(|term| term.len() >= 3)
            .collect();
        if terms.is_empty() {
            return None;
        }
        let mut clauses: Vec<(Occur, Box<dyn tantivy::query::Query>)> = Vec::new();
        for term_text in &terms {
            // Tantivy caps Levenshtein distance at 2; short words get 1 so
            // "gene" cannot fuzz into every four-letter token.
            let distance = if term_text.len() <= 5 { 1 } else { 2 };
            for indexed in &self.fields {
                if !indexed.descriptor.searchable {
                    continue;
                }
                let term = Term::from_field_text(indexed.field, term_text);
                clauses.push((
                    Occur::Should,
                    Box::new(FuzzyTermQuery::new(term.clone(), distance, true)),
                ));
                clauses.push((
                    Occur::Should,
                    Box::new(FuzzyTermQuery::new_prefix(term, 0, true)),
                ));
            }
        }
        if clauses.is_empty() {
            return None;
        }
        Some(Box::new(BooleanQuery::new(clauses)))
    }
}

fn open_mmap_or_ram_index(schema: Schema) -> (Index, Option<tempfile::TempDir>) {
    let dir = match tempfile::Builder::new()
        .prefix("jump-cannon-search-")
        .tempdir()
    {
        Ok(dir) => dir,
        Err(err) => {
            tracing::warn!(error = %err, "search tempdir unavailable; using RAM index");
            return (Index::create_in_ram(schema), None);
        }
    };
    let mmap_result = MmapDirectory::open(dir.path())
        .map_err(tantivy::TantivyError::from)
        .and_then(|mmap| Index::create(mmap, schema.clone(), IndexSettings::default()));
    match mmap_result {
        Ok(index) => (index, Some(dir)),
        Err(err) => {
            tracing::warn!(error = %err, "mmap Tantivy index failed; using RAM index");
            (Index::create_in_ram(schema), None)
        }
    }
}

struct NodeIdxCollector {
    field_name: &'static str,
}

impl Collector for NodeIdxCollector {
    type Fruit = Vec<u32>;
    type Child = NodeIdxSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let reader = segment.fast_fields().u64(self.field_name)?;
        Ok(NodeIdxSegmentCollector {
            reader,
            indices: Vec::new(),
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, segment_fruits: Vec<Self::Fruit>) -> tantivy::Result<Self::Fruit> {
        let total: usize = segment_fruits.iter().map(Vec::len).sum();
        let mut merged = Vec::with_capacity(total);
        for fruit in segment_fruits {
            merged.extend(fruit);
        }
        Ok(merged)
    }
}

struct NodeIdxSegmentCollector {
    reader: Column<u64>,
    indices: Vec<u32>,
}

impl SegmentCollector for NodeIdxSegmentCollector {
    type Fruit = Vec<u32>;

    fn collect(&mut self, doc: DocId, _score: Score) {
        if let Some(idx) = self.reader.first(doc) {
            self.indices.push(idx as u32);
        }
    }

    fn harvest(self) -> Self::Fruit {
        self.indices
    }
}

fn add_value(
    document: &mut TantivyDocument,
    field: Field,
    field_type: DiscoveryFieldType,
    value: &serde_json::Value,
) {
    match field_type {
        DiscoveryFieldType::KeywordList => {
            if let Some(values) = value.as_array() {
                for value in values.iter().filter_map(serde_json::Value::as_str) {
                    document.add_text(field, value);
                }
            }
        }
        DiscoveryFieldType::Text
        | DiscoveryFieldType::Keyword
        | DiscoveryFieldType::Date
        | DiscoveryFieldType::Url => {
            if let Some(value) = value.as_str() {
                document.add_text(field, value);
            }
        }
        DiscoveryFieldType::Number | DiscoveryFieldType::Boolean => {
            document.add_text(field, value.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use data_loader::{
        DiscoveryField, EdgeTypeSchema, ImporterSchema, SearchDocument, TagHierarchySchema,
    };
    use serde_json::json;

    use super::*;

    fn schema() -> ImporterSchema {
        ImporterSchema::new(
            "okf",
            vec![
                DiscoveryField::new("id", DiscoveryFieldType::Keyword, true).searchable(2),
                DiscoveryField::new("title", DiscoveryFieldType::Text, true)
                    .searchable(4)
                    .snippet(),
                DiscoveryField::new("tags", DiscoveryFieldType::KeywordList, true)
                    .searchable(3)
                    .facetable(),
                DiscoveryField::new("kind", DiscoveryFieldType::Keyword, true)
                    .searchable(2)
                    .facetable(),
            ],
            vec![EdgeTypeSchema::directed("relationship", "test edge")],
            TagHierarchySchema::slash(),
        )
    }

    #[test]
    fn searches_declared_fields_and_preserves_namespaced_ids() {
        let documents = vec![
            SearchDocument::new("okf:catalog:alpha")
                .with("id", "okf:catalog:alpha")
                .with("title", "Customer orders")
                .with("tags", json!(["finance", "revenue"]))
                .with("kind", "BigQuery Table"),
            SearchDocument::new("okf:catalog:beta")
                .with("id", "okf:catalog:beta")
                .with("title", "Incident response")
                .with("tags", json!(["oncall"]))
                .with("kind", "Playbook"),
        ];
        let index = SearchIndex::build(&schema(), &documents).unwrap();

        let tag = index.search("tags:revenue", 10, true).unwrap();
        assert_eq!(tag.total, 1);
        assert_eq!(tag.hits[0].id, "okf:catalog:alpha");

        let kind = index.search("kind:Playbook", 10, false).unwrap();
        assert_eq!(kind.total, 1);
        assert_eq!(kind.hits[0].id, "okf:catalog:beta");

        // Keyword fields use Tantivy's raw tokenizer: partial values must not
        // silently acquire full-text/stemming semantics.
        assert_eq!(index.search("tags:rev", 10, false).unwrap().total, 0);
    }

    #[test]
    fn rejects_unknown_query_fields() {
        let documents = vec![SearchDocument::new("n1")
            .with("id", "n1")
            .with("title", "One")
            .with("tags", json!([]))
            .with("kind", "demo")];
        let index = SearchIndex::build(&schema(), &documents).unwrap();
        assert!(index.search("secret:value", 10, false).is_err());
    }

    /// Pasting a namespaced node id into search must find that node. The id's
    /// colons otherwise parse as a query on a field named after the source
    /// kind, which is rejected — while genuine unknown-field queries still are.
    #[test]
    fn an_exact_namespaced_id_finds_its_node() {
        let documents = vec![
            SearchDocument::new("pest:ocasazza.omp-auto-loop:s01a0d57a-8199")
                .with("id", "pest:ocasazza.omp-auto-loop:s01a0d57a-8199")
                .with("title", "nixos-config#01a0d57a")
                .with("tags", json!(["main"]))
                .with("kind", "session"),
            SearchDocument::new("pest:ocasazza.omp-auto-loop:s2")
                .with("id", "pest:ocasazza.omp-auto-loop:s2")
                .with("title", "other")
                .with("tags", json!([]))
                .with("kind", "session"),
        ];
        let index = SearchIndex::build(&schema(), &documents).unwrap();
        let hit = index
            .search("  pest:ocasazza.omp-auto-loop:s01a0d57a-8199 ", 10, true)
            .unwrap();
        assert_eq!(hit.total, 1);
        assert_eq!(hit.hits[0].id, "pest:ocasazza.omp-auto-loop:s01a0d57a-8199");
        assert!(index.search("secret:value", 10, false).is_err());
    }

    /// Exploring an imported corpus means typing a half-remembered name:
    /// "aspirn" (typo) and "aspir" (prefix) must find aspirin, while an exact
    /// match keeps its precision — a query that already hits must not be
    /// widened into everything that is merely similar.
    #[test]
    fn fuzzy_fallback_tolerates_typos_and_prefixes_without_diluting_exact_hits() {
        let documents = vec![
            SearchDocument::new("chembl:molecule:CHEMBL25")
                .with("id", "chembl:molecule:CHEMBL25")
                .with("title", "ASPIRIN")
                .with("tags", json!(["analgesic"]))
                .with("kind", "molecule"),
            SearchDocument::new("chembl:molecule:CHEMBL1201823")
                .with("id", "chembl:molecule:CHEMBL1201823")
                .with("title", "ADALIMUMAB")
                .with("tags", json!(["antibody"]))
                .with("kind", "molecule"),
        ];
        let index = SearchIndex::build(&schema(), &documents).unwrap();

        let typo = index.search("aspirn", 10, false).unwrap();
        assert_eq!(typo.hits.first().map(|hit| hit.id.as_str()), Some("chembl:molecule:CHEMBL25"), "one-edit typo finds aspirin: {typo:?}");

        let prefix = index.search("aspir", 10, false).unwrap();
        assert_eq!(prefix.hits.first().map(|hit| hit.id.as_str()), Some("chembl:molecule:CHEMBL25"), "prefix finds aspirin: {prefix:?}");

        // An exact hit stays exact: the fallback only runs on an empty result,
        // so "adalimumab" must not also drag in the unrelated molecule.
        let exact = index.search("adalimumab", 10, false).unwrap();
        assert_eq!(exact.total, 1);
        assert_eq!(exact.hits[0].id, "chembl:molecule:CHEMBL1201823");

        // Nonsense stays empty rather than matching the whole corpus.
        assert_eq!(index.search("zzzzqqqqxxxx", 10, false).unwrap().total, 0);
    }

    #[test]
    fn search_match_indices_matches_search_results_with_custom_dense_indices() {
        let documents = vec![
            SearchDocument::new("okf:catalog:alpha")
                .with("id", "okf:catalog:alpha")
                .with("title", "Customer aspirin orders")
                .with("tags", json!(["finance", "shared"]))
                .with("kind", "Table"),
            SearchDocument::new("okf:catalog:beta")
                .with("id", "okf:catalog:beta")
                .with("title", "Incident response")
                .with("tags", json!(["oncall", "shared"]))
                .with("kind", "Playbook"),
            SearchDocument::new("okf:catalog:gamma")
                .with("id", "okf:catalog:gamma")
                .with("title", "Revenue forecast")
                .with("tags", json!(["finance"]))
                .with("kind", "Table"),
        ];
        // Deliberately non-sequential dense indices to verify id_to_idx lookup.
        let id_to_idx: HashMap<String, u32> = HashMap::from([
            ("okf:catalog:alpha".to_string(), 42),
            ("okf:catalog:beta".to_string(), 7),
            ("okf:catalog:gamma".to_string(), 19),
        ]);
        let index =
            SearchIndex::build_with_indices(&schema(), &documents, |id| id_to_idx.get(id).copied())
                .unwrap();

        for query in [
            "tags:shared",
            "kind:Table",
            "okf:catalog:beta",
            "aspirn",
            "zzzzqqqqxxxx",
            "   ",
        ] {
            let expected: Vec<u32> = {
                let mut v: Vec<u32> = index
                    .search(query, documents.len(), false)
                    .unwrap()
                    .hits
                    .into_iter()
                    .map(|hit| id_to_idx[&hit.id])
                    .collect();
                v.sort_unstable();
                v.dedup();
                v
            };
            let actual = index.search_match_indices(query).unwrap();
            assert_eq!(actual, expected, "mismatch for query {query:?}");
        }

        assert!(index.search_match_indices("secret:value").is_err());
    }
}
